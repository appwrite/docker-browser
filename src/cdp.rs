use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
}

struct PendingMap {
    pending: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
    sessions: HashMap<String, mpsc::UnboundedSender<CdpEvent>>,
}

pub struct CdpClient {
    next_id: AtomicU64,
    connected: AtomicBool,
    tx: mpsc::UnboundedSender<String>,
    state: Arc<Mutex<PendingMap>>,
    closed_tx: watch::Sender<bool>,
}

pub struct SessionSubscription {
    session_id: String,
    rx: mpsc::UnboundedReceiver<CdpEvent>,
    state: Arc<Mutex<PendingMap>>,
}

impl SessionSubscription {
    pub async fn recv(&mut self) -> Option<CdpEvent> {
        self.rx.recv().await
    }
}

impl Drop for SessionSubscription {
    fn drop(&mut self) {
        self.state.lock().unwrap().sessions.remove(&self.session_id);
    }
}

impl CdpClient {
    pub async fn connect(ws_url: &str) -> Result<Arc<Self>, String> {
        let (ws_stream, _) = connect_async(ws_url)
            .await
            .map_err(|e| format!("CDP WebSocket connect failed: {e}"))?;

        let (mut write, mut read) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let (closed_tx, _closed_rx) = watch::channel(false);

        let state = Arc::new(Mutex::new(PendingMap {
            pending: HashMap::new(),
            sessions: HashMap::new(),
        }));

        let client = Arc::new(Self {
            next_id: AtomicU64::new(1),
            connected: AtomicBool::new(true),
            tx,
            state: Arc::clone(&state),
            closed_tx,
        });

        let writer_client = Arc::clone(&client);
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if write.send(Message::Text(msg.into())).await.is_err() {
                    break;
                }
            }
            let _ = write.close().await;
            writer_client.mark_closed();
        });

        let reader_client = Arc::clone(&client);
        tokio::spawn(async move {
            while let Some(frame) = read.next().await {
                match frame {
                    Ok(Message::Text(text)) => {
                        let Ok(val) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        if let Some(id) = val.get("id").and_then(Value::as_u64) {
                            let waiter = reader_client.state.lock().unwrap().pending.remove(&id);
                            if let Some(tx) = waiter {
                                if let Some(err) = val.get("error") {
                                    let msg = err
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("CDP command failed")
                                        .to_string();
                                    let _ = tx.send(Err(msg));
                                } else {
                                    let _ = tx.send(Ok(val
                                        .get("result")
                                        .cloned()
                                        .unwrap_or(Value::Null)));
                                }
                            }
                        } else if let Some(method) = val.get("method").and_then(Value::as_str) {
                            let session_id = val.get("sessionId").and_then(Value::as_str);
                            if let Some(sid) = session_id {
                                let sender = reader_client
                                    .state
                                    .lock()
                                    .unwrap()
                                    .sessions
                                    .get(sid)
                                    .cloned();
                                if let Some(tx) = sender {
                                    let _ = tx.send(CdpEvent {
                                        method: method.to_string(),
                                        params: val.get("params").cloned().unwrap_or(Value::Null),
                                    });
                                }
                            }
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            reader_client.mark_closed();
        });

        Ok(client)
    }

    fn mark_closed(&self) {
        if self.connected.swap(false, Ordering::SeqCst) {
            let mut guard = self.state.lock().unwrap();
            for (_, tx) in guard.pending.drain() {
                let _ = tx.send(Err("Chromium disconnected.".to_string()));
            }
            guard.sessions.clear();
            let _ = self.closed_tx.send(true);
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn closed_rx(&self) -> watch::Receiver<bool> {
        self.closed_tx.subscribe()
    }

    pub fn subscribe_session(&self, session_id: &str) -> SessionSubscription {
        let (tx, rx) = mpsc::unbounded_channel();
        self.state
            .lock()
            .unwrap()
            .sessions
            .insert(session_id.to_string(), tx);
        SessionSubscription {
            session_id: session_id.to_string(),
            rx,
            state: Arc::clone(&self.state),
        }
    }

    pub async fn send(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        if !self.is_connected() {
            return Err("Chromium disconnected.".to_string());
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.state.lock().unwrap();
            if !self.is_connected() {
                return Err("Chromium disconnected.".to_string());
            }
            guard.pending.insert(id, tx);
        }

        let payload = match session_id {
            Some(sid) => json!({
                "id": id,
                "sessionId": sid,
                "method": method,
                "params": params,
            }),
            None => json!({
                "id": id,
                "method": method,
                "params": params,
            }),
        };

        if self.tx.send(payload.to_string()).is_err() {
            self.state.lock().unwrap().pending.remove(&id);
            return Err("Chromium disconnected.".to_string());
        }

        rx.await.map_err(|_| "Chromium disconnected.".to_string())?
    }

    /// Fire-and-forget CDP command (used inside event handlers like `Fetch.continueRequest`).
    pub fn send_nowait(&self, session_id: Option<&str>, method: &str, params: Value) {
        if !self.is_connected() {
            return;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = match session_id {
            Some(sid) => json!({
                "id": id,
                "sessionId": sid,
                "method": method,
                "params": params,
            }),
            None => json!({
                "id": id,
                "method": method,
                "params": params,
            }),
        };
        let _ = self.tx.send(payload.to_string());
    }

    pub fn close(&self) {
        self.mark_closed();
    }
}
