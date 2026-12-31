use crate::cdp::CdpClient;
use crate::egress::EGRESS_BROWSER_ARGS;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::Mutex as AsyncMutex;

const DEFAULT_IDLE_TIMEOUT_MS: u64 = 300_000;
const CHROMIUM_STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

/// Chromium flags chosen for headless containerized operation with minimal RSS.
const CHROMIUM_FLAGS: &[&str] = &[
    "--no-sandbox",
    "--disable-setuid-sandbox",
    "--disable-dev-shm-usage",
    "--disable-background-networking",
    "--disable-default-apps",
    "--disable-extensions",
    "--disable-sync",
    "--disable-translate",
    "--disable-background-timer-throttling",
    "--disable-renderer-backgrounding",
    "--disable-component-update",
    "--hide-scrollbars",
    "--mute-audio",
    "--no-first-run",
    "--metrics-recording-only",
];

pub fn parse_idle_timeout_ms(value: Option<&str>) -> Result<u64, String> {
    let Some(raw) = value.filter(|s| !s.is_empty()) else {
        return Ok(DEFAULT_IDLE_TIMEOUT_MS);
    };
    raw.parse::<u64>().map_err(|_| {
        format!("BROWSER_IDLE_TIMEOUT_MS must be a non-negative integer, got \"{raw}\".")
    })
}

pub struct BrowserConfig {
    pub executable_path: String,
    pub debug_port: u16,
    pub idle_timeout_ms: u64,
    pub fallback_proxy_server: String,
    pub fallback_proxy_bypass: String,
    pub start_sleeping: bool,
}

pub struct BrowserInstance {
    id: u64,
    pub cdp: Arc<CdpClient>,
    child: AsyncMutex<Option<Child>>,
    user_data_dir: PathBuf,
}

impl BrowserInstance {
    async fn shutdown(&self) {
        self.cdp.close();
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
        }
        let _ = std::fs::remove_dir_all(&self.user_data_dir);
    }
}

enum LifecycleState {
    Sleeping,
    Running(Arc<BrowserInstance>),
    Dead,
}

struct ManagerState {
    lifecycle: LifecycleState,
    active_captures: usize,
    idle_generation: u64,
}

pub struct BrowserManager {
    config: BrowserConfig,
    state: Mutex<ManagerState>,
    launch_lock: AsyncMutex<()>,
    next_instance_id: AtomicU64,
}

/// RAII handle keeping Chromium awake while a capture is active and arming the
/// idle sleep timer once the last active capture finishes.
pub struct CaptureActivityGuard {
    manager: Arc<BrowserManager>,
}

impl Drop for CaptureActivityGuard {
    fn drop(&mut self) {
        let schedule = {
            let mut st = self.manager.state.lock().unwrap();
            st.active_captures = st.active_captures.saturating_sub(1);
            if st.active_captures == 0 && self.manager.config.idle_timeout_ms > 0 {
                st.idle_generation += 1;
                Some(st.idle_generation)
            } else {
                None
            }
        };

        if let Some(generation) = schedule {
            let mgr = Arc::clone(&self.manager);
            let timeout = Duration::from_millis(self.manager.config.idle_timeout_ms);
            tokio::spawn(async move {
                tokio::time::sleep(timeout).await;
                let still_idle = {
                    let st = mgr.state.lock().unwrap();
                    st.active_captures == 0 && st.idle_generation == generation
                };
                if still_idle {
                    mgr.sleep_if_idle(&format!("idle for {}ms", timeout.as_millis()))
                        .await;
                }
            });
        }
    }
}

impl BrowserManager {
    pub async fn new(config: BrowserConfig) -> Result<Arc<Self>, String> {
        let initial_sleeping = config.start_sleeping;
        let manager = Arc::new(Self {
            config,
            state: Mutex::new(ManagerState {
                lifecycle: LifecycleState::Sleeping,
                active_captures: 0,
                idle_generation: 0,
            }),
            launch_lock: AsyncMutex::new(()),
            next_instance_id: AtomicU64::new(1),
        });

        if !initial_sleeping {
            println!("Chromium starting...");
            let _ = manager.get_browser().await?;
            println!("Chromium started!");
        }

        Ok(manager)
    }

    pub fn debug_port(&self) -> u16 {
        self.config.debug_port
    }

    /// True when Chromium is connected OR intentionally sleeping.
    /// False only when Chromium died unexpectedly while awake.
    pub fn is_healthy(&self) -> bool {
        let guard = self.state.lock().unwrap();
        match &guard.lifecycle {
            LifecycleState::Sleeping => true,
            LifecycleState::Running(inst) => inst.cdp.is_connected(),
            LifecycleState::Dead => false,
        }
    }

    pub fn begin_capture(self: &Arc<Self>) -> CaptureActivityGuard {
        let mut st = self.state.lock().unwrap();
        st.active_captures += 1;
        st.idle_generation += 1;
        CaptureActivityGuard {
            manager: Arc::clone(self),
        }
    }

    /// Returns a live Chromium instance, waking or relaunching it single-flight if needed.
    pub async fn get_browser(self: &Arc<Self>) -> Result<Arc<BrowserInstance>, String> {
        // Fast path: already running and connected.
        {
            let guard = self.state.lock().unwrap();
            if let LifecycleState::Running(inst) = &guard.lifecycle
                && inst.cdp.is_connected()
            {
                return Ok(Arc::clone(inst));
            }
        }

        let _lock = self.launch_lock.lock().await;

        let (prev_instance, was_sleeping) = {
            let guard = self.state.lock().unwrap();
            match &guard.lifecycle {
                LifecycleState::Running(inst) if inst.cdp.is_connected() => {
                    return Ok(Arc::clone(inst));
                }
                LifecycleState::Running(inst) => (Some(Arc::clone(inst)), false),
                LifecycleState::Sleeping => (None, true),
                LifecycleState::Dead => (None, false),
            }
        };

        if let Some(old) = prev_instance {
            old.shutdown().await;
        }

        if was_sleeping {
            println!("Chromium waking up...");
        } else {
            println!("Chromium disconnected, relaunching...");
        }

        self.launch_and_install().await
    }

    /// Sleeps Chromium only if no captures are currently active.
    /// Checking `active_captures == 0` and transitioning `Running -> Sleeping` happen
    /// atomically under `state` so a concurrent capture cannot obtain an instance being shut down.
    pub async fn sleep_if_idle(self: &Arc<Self>, reason: &str) {
        let _lock = self.launch_lock.lock().await;

        let running = {
            let mut guard = self.state.lock().unwrap();
            if guard.active_captures > 0 {
                return;
            }
            match &guard.lifecycle {
                LifecycleState::Running(inst) => {
                    let inst = Arc::clone(inst);
                    guard.lifecycle = LifecycleState::Sleeping;
                    Some(inst)
                }
                _ => None,
            }
        };

        if let Some(inst) = running {
            println!("Chromium sleeping ({reason})...");
            inst.shutdown().await;
        }
    }

    /// Called by MemoryGuard when the hard cgroup budget is exceeded.
    /// Kills Chromium and immediately relaunches it (logging the relaunch line).
    pub async fn restart_for_memory_budget(self: &Arc<Self>) {
        let _lock = self.launch_lock.lock().await;
        let running = {
            let mut guard = self.state.lock().unwrap();
            let prev = match &guard.lifecycle {
                LifecycleState::Running(inst) => Some(Arc::clone(inst)),
                _ => None,
            };
            guard.lifecycle = LifecycleState::Dead;
            prev
        };

        if let Some(inst) = running {
            inst.shutdown().await;
        }

        println!("Chromium disconnected, relaunching...");
        if let Err(err) = self.launch_and_install().await {
            eprintln!("Failed to relaunch Chromium after memory budget restart: {err}");
        }
    }

    pub async fn shutdown(&self) {
        let _lock = self.launch_lock.lock().await;
        let running = {
            let mut guard = self.state.lock().unwrap();
            let prev = match &guard.lifecycle {
                LifecycleState::Running(inst) => Some(Arc::clone(inst)),
                _ => None,
            };
            guard.lifecycle = LifecycleState::Sleeping;
            prev
        };
        if let Some(inst) = running {
            inst.shutdown().await;
        }
    }

    async fn launch_and_install(self: &Arc<Self>) -> Result<Arc<BrowserInstance>, String> {
        let id = self.next_instance_id.fetch_add(1, Ordering::SeqCst);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let user_data_dir = std::env::temp_dir().join(format!(
            "appwrite-browser-{}-{id}-{stamp}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&user_data_dir);

        let mut cmd = Command::new(&self.config.executable_path);
        cmd.arg(format!(
            "--remote-debugging-port={}",
            self.config.debug_port
        ))
        .arg("--remote-debugging-address=127.0.0.1")
        .arg(format!("--user-data-dir={}", user_data_dir.display()))
        .arg(format!(
            "--proxy-server={}",
            self.config.fallback_proxy_server
        ))
        .arg(format!(
            "--proxy-bypass-list={}",
            self.config.fallback_proxy_bypass
        ))
        .args(CHROMIUM_FLAGS)
        .args(EGRESS_BROWSER_ARGS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

        // Full Google Chrome binaries (used in local/CI integration tests) need `--headless=new`;
        // `headless-shell` is already headless-only and ignores/dislikes `--headless=new`.
        if !self.config.executable_path.contains("headless-shell") {
            cmd.arg("--headless=new");
        }

        let mut child = cmd.spawn().map_err(|e| {
            let _ = std::fs::remove_dir_all(&user_data_dir);
            format!(
                "Failed to spawn Chromium at '{}': {e}",
                self.config.executable_path
            )
        })?;

        let ws_url = match wait_for_cdp_ws_url(self.config.debug_port, &mut child).await {
            Ok(url) => url,
            Err(err) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let _ = std::fs::remove_dir_all(&user_data_dir);
                return Err(err);
            }
        };

        let cdp = match CdpClient::connect(&ws_url).await {
            Ok(client) => client,
            Err(err) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let _ = std::fs::remove_dir_all(&user_data_dir);
                return Err(err);
            }
        };

        let instance = Arc::new(BrowserInstance {
            id,
            cdp: Arc::clone(&cdp),
            child: AsyncMutex::new(Some(child)),
            user_data_dir,
        });

        {
            let mut guard = self.state.lock().unwrap();
            guard.lifecycle = LifecycleState::Running(Arc::clone(&instance));
        }

        // Watch for unexpected disconnects (e.g. OOM kill -9) so `/v1/health` flips to 503 immediately.
        let mgr = Arc::clone(self);
        let watched_id = id;
        let mut closed_rx = cdp.closed_rx();
        tokio::spawn(async move {
            while !*closed_rx.borrow() {
                if closed_rx.changed().await.is_err() {
                    break;
                }
            }
            let mut guard = mgr.state.lock().unwrap();
            if let LifecycleState::Running(current) = &guard.lifecycle
                && current.id == watched_id
            {
                guard.lifecycle = LifecycleState::Dead;
            }
        });

        Ok(instance)
    }
}

async fn wait_for_cdp_ws_url(port: u16, child: &mut Child) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + CHROMIUM_STARTUP_TIMEOUT;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("Chromium exited during startup with {status}."));
        }
        if let Ok(url) = fetch_ws_debugger_url(port).await {
            return Ok(url);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "Timed out waiting for Chromium CDP endpoint on port {port}."
            ));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn fetch_ws_debugger_url(port: u16) -> Result<String, String> {
    let mut stream = tokio::time::timeout(
        Duration::from_millis(500),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .map_err(|_| "connect timeout".to_string())?
    .map_err(|e| e.to_string())?;

    let req = format!(
        "GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| e.to_string())?;

    let mut raw = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let head_end;
    let content_length: Option<usize>;

    loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            head_end = pos + 4;
            let head = std::str::from_utf8(&raw[..pos]).unwrap_or("");
            content_length = head.lines().find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            });
            break;
        }
        let n = tokio::time::timeout(Duration::from_millis(500), stream.read(&mut tmp))
            .await
            .map_err(|_| "read timeout".to_string())?
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("incomplete HTTP response".to_string());
        }
        raw.extend_from_slice(&tmp[..n]);
    }

    if let Some(len) = content_length {
        while raw.len() < head_end + len {
            let n = tokio::time::timeout(Duration::from_millis(500), stream.read(&mut tmp))
                .await
                .map_err(|_| "read timeout".to_string())?
                .map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&tmp[..n]);
        }
    }

    let body = &raw[head_end..];
    let parsed: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("invalid /json/version JSON: {e}"))?;

    parsed
        .get("webSocketDebuggerUrl")
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| "missing webSocketDebuggerUrl".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_idle_timeout_ms() {
        assert_eq!(parse_idle_timeout_ms(None).unwrap(), 300_000);
        assert_eq!(parse_idle_timeout_ms(Some("")).unwrap(), 300_000);
        assert_eq!(parse_idle_timeout_ms(Some("0")).unwrap(), 0);
        assert_eq!(parse_idle_timeout_ms(Some("5000")).unwrap(), 5000);
        assert!(parse_idle_timeout_ms(Some("-1")).is_err());
        assert!(parse_idle_timeout_ms(Some("abc")).is_err());
    }
}
