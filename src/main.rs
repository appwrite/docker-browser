use appwrite_browser::browser::{BrowserConfig, BrowserManager, parse_idle_timeout_ms};
use appwrite_browser::egress::{EgressGuard, default_resolver};
use appwrite_browser::memory::{
    MemoryGuard, parse_memory_budget, parse_memory_idle_budget, read_cgroup_memory,
};
use appwrite_browser::semaphore::{CaptureLimiter, parse_max_concurrent_captures};
use appwrite_browser::server::{AppState, build_router};
use appwrite_browser::ssrf::parse_allowed_hosts;
use std::env;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("Fatal: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let port: u16 = env::var("PORT")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<u16>().map_err(|_| format!("Invalid PORT: {s}")))
        .transpose()?
        .unwrap_or(3000);

    let allowed_hosts = Arc::new(parse_allowed_hosts(
        env::var("ALLOWED_HOSTS").ok().as_deref(),
    ));
    let memory_budget = parse_memory_budget(env::var("MEMORY_BUDGET").ok().as_deref())?;
    let memory_idle_budget =
        parse_memory_idle_budget(env::var("MEMORY_IDLE_BUDGET").ok().as_deref())?;
    let idle_timeout_ms =
        parse_idle_timeout_ms(env::var("BROWSER_IDLE_TIMEOUT_MS").ok().as_deref())?;
    let max_concurrent =
        parse_max_concurrent_captures(env::var("MAX_CONCURRENT_CAPTURES").ok().as_deref())?;

    let executable_path = env::var("PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/headless-shell/headless-shell".to_string());

    let audit_script = env::var("AUDIT_SCRIPT")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/app/audit/run.ts".to_string());

    let resolver = default_resolver(Arc::clone(&allowed_hosts));
    let fallback_guard = EgressGuard::start(true, Arc::clone(&resolver))
        .await
        .map_err(|e| format!("Failed to start fallback egress guard: {e}"))?;

    let browser = BrowserManager::new(BrowserConfig {
        executable_path,
        debug_port: 9222,
        idle_timeout_ms,
        fallback_proxy_server: fallback_guard.server().to_string(),
        fallback_proxy_bypass: fallback_guard.bypass().to_string(),
        start_sleeping: true,
    })
    .await?;

    let restart_browser = Arc::clone(&browser);
    let sleep_browser = Arc::clone(&browser);
    let memory = MemoryGuard::new(
        Arc::new(read_cgroup_memory),
        memory_budget,
        memory_idle_budget,
        Arc::new(move || {
            let b = Arc::clone(&restart_browser);
            Box::pin(async move {
                b.restart_for_memory_budget().await;
            })
        }),
        Arc::new(move || {
            let b = Arc::clone(&sleep_browser);
            Box::pin(async move {
                b.sleep_if_idle("idle memory budget exceeded").await;
            })
        }),
    );

    let state = AppState {
        browser: Arc::clone(&browser),
        memory,
        limiter: CaptureLimiter::new(max_concurrent),
        allowed_hosts,
        resolver,
        audit_script,
    };

    let app = build_router(state);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("Failed to bind {addr}: {e}"))?;

    println!("Server running on http://0.0.0.0:{port}");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|e| format!("HTTP server error: {e}"))?;

    browser.shutdown().await;
    fallback_guard.close();
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
