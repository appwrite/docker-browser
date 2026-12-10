use crate::browser::BrowserManager;
use crate::capture::{CaptureError, CdpPage, PageOptions};
use crate::egress::{EgressGuard, HostResolver};
use crate::memory::{MEMORY_BUDGET_EXCEEDED, MemoryGuard};
use crate::schema::{LighthouseRequest, ScreenshotRequest, Viewport};
use crate::semaphore::CaptureLimiter;
use crate::ssrf::assert_allowed_url;
use crate::test_page::{format_iso8601_utc, generate_test_html};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const AUDIT_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone)]
pub struct AppState {
    pub browser: Arc<BrowserManager>,
    pub memory: MemoryGuard,
    pub limiter: CaptureLimiter,
    pub allowed_hosts: Arc<HashSet<String>>,
    pub resolver: HostResolver,
    pub audit_script: String,
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/v1/health", get(handle_health))
        .route("/v1/test", get(handle_test))
        .route("/v1/screenshots", post(handle_screenshots))
        .route("/v1/reports", post(handle_reports))
        .fallback(handle_not_found)
        .method_not_allowed_fallback(handle_not_found)
        .with_state(state)
}

fn json_response(status: StatusCode, value: serde_json::Value) -> Response {
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        value.to_string(),
    )
        .into_response()
}

fn error_response(status: StatusCode, message: &str) -> Response {
    json_response(status, json!({ "error": message }))
}

async fn handle_not_found() -> Response {
    (StatusCode::NOT_FOUND, "Not Found").into_response()
}

async fn handle_health(State(state): State<AppState>) -> Response {
    let ok = state.browser.is_healthy();
    json_response(
        if ok {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        json!({ "status": if ok { "pass" } else { "fail" } }),
    )
}

async fn handle_test() -> Response {
    let ts = format_iso8601_utc(SystemTime::now());
    let html = generate_test_html(&ts);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, HeaderValue::from_static("text/html"))],
        html,
    )
        .into_response()
}

async fn handle_screenshots(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let body: ScreenshotRequest = match serde_json::from_slice(&body_bytes) {
        Ok(req) => req,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    };

    if let Err(err) = body.validate() {
        return error_response(StatusCode::BAD_REQUEST, &err);
    }

    let parsed_url = match assert_allowed_url(&body.url, &state.allowed_hosts).await {
        Ok(u) => u,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &err),
    };
    let target_origin = parsed_url.origin().ascii_serialization();

    let _permit = state.limiter.acquire().await;
    let _activity = state.browser.begin_capture();

    let guard = match EgressGuard::start(false, Arc::clone(&state.resolver)).await {
        Ok(g) => g,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    };

    let browser = match state.browser.get_browser().await {
        Ok(b) => b,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &err),
    };

    let mut tracked = state.memory.track();

    let initial_theme = body
        .themes
        .as_ref()
        .and_then(|t| t.first().copied())
        .unwrap_or(body.theme);

    let page_result = CdpPage::open_and_navigate(
        &browser,
        &guard,
        PageOptions {
            url: body.url.clone(),
            target_origin,
            viewport: body.viewport.clone().unwrap_or_default(),
            device_scale_factor: body.device_scale_factor,
            has_touch: body.has_touch,
            is_mobile: body.is_mobile,
            theme: initial_theme,
            user_agent: body.user_agent.clone(),
            locale: body.locale.clone(),
            timezone_id: body.timezone_id.clone(),
            geolocation: body.geolocation.clone(),
            permissions: body.permissions.clone(),
            headers: body.string_headers(),
            wait_until: body.wait_until,
            timeout_ms: body.timeout,
        },
    )
    .await;

    let page = match page_result {
        Ok(p) => p,
        Err(err) => {
            let exceeded = tracked.exceeded();
            tracked.release();
            return map_capture_error(exceeded, err);
        }
    };

    let outcome = capture_screenshot_inner(&page, &guard, &body).await;
    page.close().await;
    let exceeded = tracked.exceeded();
    tracked.release();
    guard.close();

    match outcome {
        Ok(resp) => resp,
        Err(err) => map_capture_error(exceeded, err),
    }
}

async fn capture_screenshot_inner(
    page: &CdpPage,
    guard: &EgressGuard,
    body: &ScreenshotRequest,
) -> Result<Response, CaptureError> {
    if body.sleep > 0 {
        tokio::time::sleep(Duration::from_millis(body.sleep)).await;
    }

    page.assert_allowed(guard)?;

    if let Some(ref themes) = body.themes {
        let mut screenshots: HashMap<&'static str, String> = HashMap::with_capacity(themes.len());
        for (idx, &theme) in themes.iter().enumerate() {
            if idx > 0 {
                page.set_color_scheme(theme).await?;
                page.wait_repaint().await?;
            }
            let b64 = page
                .capture_screenshot_base64(
                    body.format,
                    body.quality,
                    body.full_page,
                    body.clip.as_ref(),
                )
                .await?;
            screenshots.insert(theme.as_str(), b64);
        }
        page.assert_allowed(guard)?;
        return Ok(json_response(
            StatusCode::OK,
            json!({
                "format": body.format.as_str(),
                "screenshots": screenshots,
            }),
        ));
    }

    let bytes = page
        .capture_screenshot_bytes(
            body.format,
            body.quality,
            body.full_page,
            body.clip.as_ref(),
        )
        .await?;
    page.assert_allowed(guard)?;

    Ok((
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static(body.format.content_type()),
        )],
        bytes,
    )
        .into_response())
}

async fn handle_reports(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let body: LighthouseRequest = match serde_json::from_slice(&body_bytes) {
        Ok(req) => req,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    };

    if let Err(err) = body.validate() {
        return error_response(StatusCode::BAD_REQUEST, &err);
    }

    let parsed_url = match assert_allowed_url(&body.url, &state.allowed_hosts).await {
        Ok(u) => u,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &err),
    };
    let target_origin = parsed_url.origin().ascii_serialization();

    let _permit = state.limiter.acquire().await;
    let _activity = state.browser.begin_capture();

    let guard = match EgressGuard::start(false, Arc::clone(&state.resolver)).await {
        Ok(g) => g,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    };

    let browser = match state.browser.get_browser().await {
        Ok(b) => b,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &err),
    };

    let mut tracked = state.memory.track();

    let page_result = CdpPage::open_and_navigate(
        &browser,
        &guard,
        PageOptions {
            url: body.url.clone(),
            target_origin,
            viewport: Viewport::default(),
            device_scale_factor: 1.0,
            has_touch: false,
            is_mobile: false,
            theme: body.theme,
            user_agent: body.user_agent.clone(),
            locale: body.locale.clone(),
            timezone_id: body.timezone_id.clone(),
            geolocation: None,
            permissions: body.permissions.clone(),
            headers: body.string_headers(),
            wait_until: body.wait_until,
            timeout_ms: body.timeout,
        },
    )
    .await;

    let page = match page_result {
        Ok(p) => p,
        Err(err) => {
            let exceeded = tracked.exceeded();
            tracked.release();
            return map_capture_error(exceeded, err);
        }
    };

    let outcome = run_lighthouse_report(
        &page,
        &guard,
        &browser,
        &body,
        state.browser.debug_port(),
        &state.audit_script,
    )
    .await;

    page.close().await;
    let exceeded = tracked.exceeded();
    tracked.release();
    guard.close();

    match outcome {
        Ok(report) => (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )],
            report,
        )
            .into_response(),
        Err(err) => map_capture_error(exceeded, err),
    }
}

async fn run_lighthouse_report(
    page: &CdpPage,
    guard: &EgressGuard,
    browser: &crate::browser::BrowserInstance,
    body: &LighthouseRequest,
    debug_port: u16,
    audit_script: &str,
) -> Result<String, CaptureError> {
    page.assert_allowed(guard)?;

    let thresholds = body.thresholds.clone().unwrap_or_default();
    let page_url = {
        let cur = page.current_url();
        if cur.is_empty() {
            body.url.clone()
        } else {
            cur
        }
    };

    let input = json!({
        "url": page_url,
        "port": debug_port,
        "viewport": body.viewport.as_str(),
        "thresholds": thresholds,
        "formats": {
            "html": body.html,
            "json": body.json,
            "csv": body.csv,
        }
    })
    .to_string();

    let mut child = Command::new("bun")
        .arg(audit_script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| CaptureError::Other(format!("Failed to start Lighthouse audit: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }

    let mut closed_rx = browser.cdp.closed_rx();

    enum WaitOutcome {
        Done(std::io::Result<std::process::Output>),
        ChromiumClosed,
        TimedOut,
    }

    let waited = tokio::select! {
        res = child.wait_with_output() => WaitOutcome::Done(res),
        _ = async {
            while !*closed_rx.borrow() {
                if closed_rx.changed().await.is_err() {
                    break;
                }
            }
        } => WaitOutcome::ChromiumClosed,
        _ = tokio::time::sleep(AUDIT_TIMEOUT) => WaitOutcome::TimedOut,
    };

    match waited {
        WaitOutcome::ChromiumClosed => Err(CaptureError::Other(
            "Chromium closed during the report.".to_string(),
        )),
        WaitOutcome::TimedOut => Err(CaptureError::Other("Report timed out.".to_string())),
        WaitOutcome::Done(Ok(output)) => {
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let last_line = stderr
                    .trim()
                    .lines()
                    .last()
                    .unwrap_or("Report failed.")
                    .to_string();
                return Err(CaptureError::Other(last_line));
            }
            // Lighthouse reloads the page itself, so verify what that navigation did.
            page.assert_allowed(guard)?;
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        }
        WaitOutcome::Done(Err(e)) => Err(CaptureError::Other(format!("Report failed: {e}"))),
    }
}

fn map_capture_error(exceeded: bool, err: CaptureError) -> Response {
    if exceeded {
        return error_response(StatusCode::INSUFFICIENT_STORAGE, MEMORY_BUDGET_EXCEEDED);
    }
    let status = match err {
        CaptureError::BlockedNavigation(_) => StatusCode::FORBIDDEN,
        CaptureError::Other(_) => StatusCode::BAD_REQUEST,
    };
    error_response(status, err.message())
}
