use crate::browser::BrowserInstance;
use crate::cdp::CdpClient;
use crate::egress::{EgressGuard, is_target_url};
use crate::schema::{Clip, Geolocation, ImageFormat, Permission, Theme, Viewport, WaitUntil};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

#[derive(Debug)]
pub enum CaptureError {
    BlockedNavigation(String),
    Other(String),
}

impl CaptureError {
    pub fn message(&self) -> &str {
        match self {
            CaptureError::BlockedNavigation(m) | CaptureError::Other(m) => m,
        }
    }
}

#[derive(Default)]
struct NavState {
    navigations: Vec<String>,
    current_url: String,
    committed: bool,
    dom_content_loaded: bool,
    loaded: bool,
    network_idle: bool,
    main_doc_failed: Option<String>,
}

pub struct PageOptions {
    pub url: String,
    pub target_origin: String,
    pub viewport: Viewport,
    pub device_scale_factor: f64,
    pub has_touch: bool,
    pub is_mobile: bool,
    pub theme: Theme,
    pub user_agent: Option<String>,
    pub locale: Option<String>,
    pub timezone_id: Option<String>,
    pub geolocation: Option<Geolocation>,
    pub permissions: Option<Vec<Permission>>,
    pub headers: HashMap<String, String>,
    pub wait_until: WaitUntil,
    pub timeout_ms: u64,
}

pub struct CdpPage {
    cdp: Arc<CdpClient>,
    browser_context_id: String,
    session_id: String,
    nav_state: Arc<Mutex<NavState>>,
    nav_tx: watch::Sender<u64>,
    event_task: Option<tokio::task::JoinHandle<()>>,
    disposed: bool,
}

impl CdpPage {
    pub async fn open_and_navigate(
        browser: &BrowserInstance,
        guard: &EgressGuard,
        opts: PageOptions,
    ) -> Result<Self, CaptureError> {
        let cdp = Arc::clone(&browser.cdp);

        let ctx_res = cdp
            .send(
                None,
                "Target.createBrowserContext",
                json!({
                    "disposeOnDetach": true,
                    "proxyServer": guard.server(),
                    "proxyBypassList": guard.bypass(),
                }),
            )
            .await
            .map_err(CaptureError::Other)?;

        let browser_context_id = ctx_res
            .get("browserContextId")
            .and_then(Value::as_str)
            .ok_or_else(|| CaptureError::Other("Missing browserContextId from CDP.".to_string()))?
            .to_string();

        // Construct a guard object early so any error below still disposes the browser context.
        let mut page = Self {
            cdp: Arc::clone(&cdp),
            browser_context_id: browser_context_id.clone(),
            session_id: String::new(),
            nav_state: Arc::new(Mutex::new(NavState::default())),
            nav_tx: watch::channel(0u64).0,
            event_task: None,
            disposed: false,
        };

        if let Some(ref perms) = opts.permissions {
            let cdp_perms: Vec<&str> = perms.iter().filter_map(|p| p.to_cdp_name()).collect();
            if !cdp_perms.is_empty() {
                let _ = cdp
                    .send(
                        None,
                        "Browser.grantPermissions",
                        json!({
                            "permissions": cdp_perms,
                            "origin": opts.target_origin,
                            "browserContextId": browser_context_id,
                        }),
                    )
                    .await;
            }
        }

        let target_res = cdp
            .send(
                None,
                "Target.createTarget",
                json!({
                    "url": "about:blank",
                    "browserContextId": browser_context_id,
                }),
            )
            .await
            .map_err(CaptureError::Other)?;

        let target_id = target_res
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| CaptureError::Other("Missing targetId from CDP.".to_string()))?
            .to_string();

        let attach_res = cdp
            .send(
                None,
                "Target.attachToTarget",
                json!({
                    "targetId": target_id,
                    "flatten": true,
                }),
            )
            .await
            .map_err(CaptureError::Other)?;

        let session_id = attach_res
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| CaptureError::Other("Missing sessionId from CDP.".to_string()))?
            .to_string();

        page.session_id = session_id.clone();

        // Enable domains & discover main frame ID before navigating.
        cdp.send(Some(&session_id), "Page.enable", json!({}))
            .await
            .map_err(CaptureError::Other)?;
        cdp.send(
            Some(&session_id),
            "Page.setLifecycleEventsEnabled",
            json!({ "enabled": true }),
        )
        .await
        .map_err(CaptureError::Other)?;
        cdp.send(Some(&session_id), "Network.enable", json!({}))
            .await
            .map_err(CaptureError::Other)?;

        let frame_tree = cdp
            .send(Some(&session_id), "Page.getFrameTree", json!({}))
            .await
            .map_err(CaptureError::Other)?;
        let main_frame_id = frame_tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        // Viewport & device emulation
        cdp.send(
            Some(&session_id),
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": opts.viewport.width,
                "height": opts.viewport.height,
                "deviceScaleFactor": opts.device_scale_factor,
                "mobile": opts.is_mobile,
            }),
        )
        .await
        .map_err(CaptureError::Other)?;

        if opts.has_touch {
            cdp.send(
                Some(&session_id),
                "Emulation.setTouchEmulationEnabled",
                json!({ "enabled": true }),
            )
            .await
            .map_err(CaptureError::Other)?;
        }

        // User-Agent & Locale
        if opts.user_agent.is_some() || opts.locale.is_some() {
            let ua = match opts.user_agent {
                Some(ua) => ua,
                None => cdp
                    .send(None, "Browser.getVersion", json!({}))
                    .await
                    .ok()
                    .and_then(|v| v.get("userAgent").and_then(Value::as_str).map(String::from))
                    .unwrap_or_default(),
            };
            let mut params = json!({ "userAgent": ua });
            if let Some(ref locale) = opts.locale {
                params["acceptLanguage"] = json!(locale);
            }
            cdp.send(Some(&session_id), "Emulation.setUserAgentOverride", params)
                .await
                .map_err(CaptureError::Other)?;
        }

        if let Some(ref locale) = opts.locale {
            let _ = cdp
                .send(
                    Some(&session_id),
                    "Emulation.setLocaleOverride",
                    json!({ "locale": locale }),
                )
                .await;
        }

        if let Some(ref tz) = opts.timezone_id {
            cdp.send(
                Some(&session_id),
                "Emulation.setTimezoneOverride",
                json!({ "timezoneId": tz }),
            )
            .await
            .map_err(CaptureError::Other)?;
        }

        if let Some(ref geo) = opts.geolocation {
            let mut params = json!({
                "latitude": geo.latitude,
                "longitude": geo.longitude,
            });
            if let Some(acc) = geo.accuracy {
                params["accuracy"] = json!(acc);
            } else {
                params["accuracy"] = json!(1.0);
            }
            cdp.send(
                Some(&session_id),
                "Emulation.setGeolocationOverride",
                params,
            )
            .await
            .map_err(CaptureError::Other)?;
        }

        // Initial color scheme
        page.set_color_scheme(opts.theme).await?;

        // Subscribe to session events BEFORE enabling Fetch / navigating so no event is missed.
        let mut sub = cdp.subscribe_session(&session_id);
        let nav_state = Arc::clone(&page.nav_state);
        let nav_tx = page.nav_tx.clone();
        let ev_cdp = Arc::clone(&cdp);
        let ev_sid = session_id.clone();
        let target_origin = opts.target_origin;
        let custom_headers = opts.headers;
        let intercept_headers = !custom_headers.is_empty();

        page.event_task = Some(tokio::spawn(async move {
            let mut seq = 0u64;
            while let Some(ev) = sub.recv().await {
                match ev.method.as_str() {
                    "Fetch.requestPaused" => {
                        let Some(req_id) = ev.params.get("requestId").and_then(Value::as_str)
                        else {
                            continue;
                        };
                        let req_url = ev
                            .params
                            .pointer("/request/url")
                            .and_then(Value::as_str)
                            .unwrap_or("");

                        let params = if intercept_headers && is_target_url(req_url, &target_origin)
                        {
                            let mut merged: HashMap<String, String> = HashMap::new();
                            if let Some(obj) = ev
                                .params
                                .pointer("/request/headers")
                                .and_then(Value::as_object)
                            {
                                for (k, v) in obj {
                                    if let Some(s) = v.as_str() {
                                        merged.insert(k.to_ascii_lowercase(), s.to_string());
                                    }
                                }
                            }
                            for (k, v) in &custom_headers {
                                merged.insert(k.to_ascii_lowercase(), v.clone());
                            }
                            let header_list: Vec<Value> = merged
                                .into_iter()
                                .map(|(name, value)| json!({ "name": name, "value": value }))
                                .collect();
                            json!({ "requestId": req_id, "headers": header_list })
                        } else {
                            json!({ "requestId": req_id })
                        };

                        ev_cdp.send_nowait(Some(&ev_sid), "Fetch.continueRequest", params);
                    }
                    "Network.requestWillBeSent" => {
                        let frame_id = ev.params.get("frameId").and_then(Value::as_str);
                        if frame_id == Some(main_frame_id.as_str()) {
                            let is_doc = ev.params.get("type").and_then(Value::as_str)
                                == Some("Document")
                                || ev.params.get("requestId") == ev.params.get("loaderId");
                            if is_doc
                                && let Some(url) =
                                    ev.params.pointer("/request/url").and_then(Value::as_str)
                            {
                                nav_state.lock().unwrap().navigations.push(url.to_string());
                            }
                        }
                    }
                    "Network.loadingFailed" => {
                        let is_doc =
                            ev.params.get("type").and_then(Value::as_str) == Some("Document");
                        let canceled = ev
                            .params
                            .get("canceled")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if is_doc && !canceled {
                            let err_text = ev
                                .params
                                .get("errorText")
                                .and_then(Value::as_str)
                                .unwrap_or("Navigation failed.")
                                .to_string();
                            nav_state.lock().unwrap().main_doc_failed = Some(err_text);
                            seq += 1;
                            let _ = nav_tx.send(seq);
                        }
                    }
                    "Page.frameRequestedNavigation" => {
                        if ev.params.get("frameId").and_then(Value::as_str)
                            == Some(main_frame_id.as_str())
                            && let Some(url) = ev.params.get("url").and_then(Value::as_str)
                        {
                            nav_state.lock().unwrap().navigations.push(url.to_string());
                        }
                    }
                    "Page.frameNavigated" => {
                        if ev.params.pointer("/frame/id").and_then(Value::as_str)
                            == Some(main_frame_id.as_str())
                        {
                            let url = ev
                                .params
                                .pointer("/frame/url")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            {
                                let mut st = nav_state.lock().unwrap();
                                st.current_url = url.clone();
                                st.navigations.push(url);
                                st.committed = true;
                            }
                            seq += 1;
                            let _ = nav_tx.send(seq);
                        }
                    }
                    "Page.domContentEventFired" => {
                        nav_state.lock().unwrap().dom_content_loaded = true;
                        seq += 1;
                        let _ = nav_tx.send(seq);
                    }
                    "Page.loadEventFired" => {
                        nav_state.lock().unwrap().loaded = true;
                        seq += 1;
                        let _ = nav_tx.send(seq);
                    }
                    "Page.lifecycleEvent" => {
                        if ev.params.get("frameId").and_then(Value::as_str)
                            == Some(main_frame_id.as_str())
                            && let Some(name) = ev.params.get("name").and_then(Value::as_str)
                        {
                            let mut changed = true;
                            {
                                let mut st = nav_state.lock().unwrap();
                                match name {
                                    "commit" => st.committed = true,
                                    "DOMContentLoaded" => st.dom_content_loaded = true,
                                    "load" => st.loaded = true,
                                    "networkIdle" => st.network_idle = true,
                                    _ => changed = false,
                                }
                            }
                            if changed {
                                seq += 1;
                                let _ = nav_tx.send(seq);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }));

        if intercept_headers {
            cdp.send(
                Some(&session_id),
                "Fetch.enable",
                json!({
                    "patterns": [{ "urlPattern": "*", "requestStage": "Request" }],
                }),
            )
            .await
            .map_err(CaptureError::Other)?;
        }

        // Navigate and wait for requested lifecycle event.
        let nav_result = page
            .navigate_and_wait(&opts.url, opts.wait_until, opts.timeout_ms)
            .await;

        if let Err(err) = nav_result {
            page.assert_allowed(guard)?;
            return Err(err);
        }

        Ok(page)
    }

    async fn navigate_and_wait(
        &self,
        url: &str,
        wait_until: WaitUntil,
        timeout_ms: u64,
    ) -> Result<(), CaptureError> {
        let mut rx = self.nav_tx.subscribe();
        let mut closed_rx = self.cdp.closed_rx();

        let nav_future = async {
            let res = self
                .cdp
                .send(
                    Some(&self.session_id),
                    "Page.navigate",
                    json!({ "url": url }),
                )
                .await
                .map_err(CaptureError::Other)?;

            if let Some(err_text) = res.get("errorText").and_then(Value::as_str)
                && !err_text.is_empty()
            {
                return Err(CaptureError::Other(format!(
                    "Navigation failed: {err_text}"
                )));
            }

            loop {
                {
                    let st = self.nav_state.lock().unwrap();
                    if st.current_url.starts_with("chrome-error://") {
                        return Err(CaptureError::Other("Navigation failed.".to_string()));
                    }
                    let ready = match wait_until {
                        WaitUntil::Commit => st.committed,
                        WaitUntil::DomContentLoaded => st.dom_content_loaded,
                        WaitUntil::Load => st.loaded,
                        WaitUntil::NetworkIdle => st.network_idle,
                    };
                    if ready {
                        return Ok(());
                    }
                    if let Some(ref fail) = st.main_doc_failed {
                        return Err(CaptureError::Other(format!("Navigation failed: {fail}")));
                    }
                }

                tokio::select! {
                    changed = rx.changed() => {
                        if changed.is_err() {
                            return Err(CaptureError::Other("Chromium disconnected.".to_string()));
                        }
                    }
                    _ = closed_rx.changed() => {
                        if *closed_rx.borrow() {
                            return Err(CaptureError::Other("Chromium disconnected.".to_string()));
                        }
                    }
                }
            }
        };

        if timeout_ms == 0 {
            nav_future.await
        } else {
            tokio::time::timeout(Duration::from_millis(timeout_ms), nav_future)
                .await
                .map_err(|_| {
                    CaptureError::Other(format!("Navigation timed out after {timeout_ms}ms."))
                })?
        }
    }

    pub async fn set_color_scheme(&self, theme: Theme) -> Result<(), CaptureError> {
        self.cdp
            .send(
                Some(&self.session_id),
                "Emulation.setEmulatedMedia",
                json!({
                    "features": [{
                        "name": "prefers-color-scheme",
                        "value": theme.as_str(),
                    }]
                }),
            )
            .await
            .map(|_| ())
            .map_err(CaptureError::Other)
    }

    /// Waits two animation frames so CSS media queries and matchMedia change listeners repaint.
    pub async fn wait_repaint(&self) -> Result<(), CaptureError> {
        let _ = self
            .cdp
            .send(
                Some(&self.session_id),
                "Runtime.evaluate",
                json!({
                    "expression": "new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)))",
                    "awaitPromise": true,
                }),
            )
            .await
            .map_err(CaptureError::Other)?;
        Ok(())
    }

    pub async fn evaluate_string(&self, expression: &str) -> Result<String, CaptureError> {
        let res = self
            .cdp
            .send(
                Some(&self.session_id),
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await
            .map_err(CaptureError::Other)?;
        Ok(res
            .pointer("/result/value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    }

    pub fn current_url(&self) -> String {
        self.nav_state.lock().unwrap().current_url.clone()
    }

    pub fn assert_allowed(&self, guard: &EgressGuard) -> Result<(), CaptureError> {
        let st = self.nav_state.lock().unwrap();
        if let Some(refused) = st.navigations.iter().find(|url| guard.was_blocked(url)) {
            return Err(CaptureError::BlockedNavigation(format!(
                "Navigation to '{refused}' was blocked: the destination is not publicly routable."
            )));
        }
        if st.current_url.starts_with("chrome-error://") {
            return Err(CaptureError::Other("Navigation failed.".to_string()));
        }
        Ok(())
    }

    pub async fn capture_screenshot_base64(
        &self,
        format: ImageFormat,
        quality: u8,
        full_page: bool,
        clip: Option<&Clip>,
    ) -> Result<String, CaptureError> {
        let mut params = json!({
            "format": format.as_str(),
            "fromSurface": true,
        });

        if format == ImageFormat::Jpeg {
            params["quality"] = json!(quality);
        }

        if let Some(c) = clip {
            params["clip"] = json!({
                "x": c.x,
                "y": c.y,
                "width": c.width,
                "height": c.height,
                "scale": 1,
            });
            params["captureBeyondViewport"] = json!(true);
        } else if full_page {
            let metrics = self
                .cdp
                .send(Some(&self.session_id), "Page.getLayoutMetrics", json!({}))
                .await
                .map_err(CaptureError::Other)?;

            let content = metrics
                .get("cssContentSize")
                .or_else(|| metrics.get("contentSize"));
            if let Some(size) = content {
                let width = size.get("width").and_then(Value::as_f64).unwrap_or(1280.0);
                let height = size.get("height").and_then(Value::as_f64).unwrap_or(720.0);
                params["clip"] = json!({
                    "x": 0,
                    "y": 0,
                    "width": width,
                    "height": height,
                    "scale": 1,
                });
                params["captureBeyondViewport"] = json!(true);
            }
        }

        let res = self
            .cdp
            .send(Some(&self.session_id), "Page.captureScreenshot", params)
            .await
            .map_err(CaptureError::Other)?;

        res.get("data")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| CaptureError::Other("Missing screenshot data from CDP.".to_string()))
    }

    pub async fn capture_screenshot_bytes(
        &self,
        format: ImageFormat,
        quality: u8,
        full_page: bool,
        clip: Option<&Clip>,
    ) -> Result<Vec<u8>, CaptureError> {
        let b64 = self
            .capture_screenshot_base64(format, quality, full_page, clip)
            .await?;
        BASE64
            .decode(b64)
            .map_err(|e| CaptureError::Other(format!("Invalid screenshot base64: {e}")))
    }

    pub async fn close(mut self) {
        self.disposed = true;
        if let Some(handle) = self.event_task.take() {
            handle.abort();
        }
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.cdp.send(
                None,
                "Target.disposeBrowserContext",
                json!({ "browserContextId": self.browser_context_id }),
            ),
        )
        .await;
    }
}

impl Drop for CdpPage {
    fn drop(&mut self) {
        if let Some(handle) = self.event_task.take() {
            handle.abort();
        }
        if !self.disposed && !self.browser_context_id.is_empty() {
            self.cdp.send_nowait(
                None,
                "Target.disposeBrowserContext",
                json!({ "browserContextId": self.browser_context_id }),
            );
        }
    }
}
