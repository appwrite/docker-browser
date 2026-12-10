//! Chrome integration tests for EgressGuard + CdpPage (ported from tests/integration/egress.test.ts).
//! Uses PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH if set, otherwise locates system Chrome/Chromium.

use appwrite_browser::browser::{BrowserConfig, BrowserManager};
use appwrite_browser::capture::{CaptureError, CdpPage, PageOptions};
use appwrite_browser::egress::{EgressGuard, HostResolver};
use appwrite_browser::schema::{Theme, Viewport, WaitUntil};
use appwrite_browser::ssrf::{
    HostResolution, parse_allowed_hosts, resolve_allowed_host, resolve_host,
};
use axum::Router;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, TcpListener as StdTcpListener};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, UdpSocket};
use url::Url;

const PUBLIC_HOST: &str = "attacker.test";
const TARGET_HOST: &str = "target.test";

fn find_chrome_executable() -> Option<String> {
    if let Ok(p) = std::env::var("PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH")
        && !p.is_empty()
        && Path::new(&p).exists()
    {
        return Some(p);
    }
    for candidate in [
        "/headless-shell/headless-shell",
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ] {
        if Path::new(candidate).exists() {
            return Some(candidate.to_string());
        }
    }
    None
}

fn free_port() -> u16 {
    StdTcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn test_resolver(
    overrides: HashMap<String, Arc<dyn Fn() -> HostResolution + Send + Sync>>,
) -> HostResolver {
    let overrides = Arc::new(overrides);
    Arc::new(move |host: String| {
        let overrides = Arc::clone(&overrides);
        Box::pin(async move {
            if let Some(f) = overrides.get(&host) {
                return Ok(f());
            }
            if host == PUBLIC_HOST || host == TARGET_HOST {
                return Ok(HostResolution::Public(vec![IpAddr::V4(
                    Ipv4Addr::LOCALHOST,
                )]));
            }
            Ok(resolve_host(&host).await)
        })
    })
}

fn query_param(uri: &Uri, key: &str) -> String {
    Url::parse(&format!("http://localhost{uri}"))
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.into_owned())
        })
        .unwrap_or_default()
}

type KeyHits = Arc<Mutex<Vec<(String, Option<String>)>>>;

struct TestServers {
    internal_port: u16,
    attacker_port: u16,
    internal_hits: Arc<Mutex<Vec<String>>>,
    key_hits: KeyHits,
}

impl TestServers {
    async fn start() -> Self {
        let internal_hits: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let hits_clone = Arc::clone(&internal_hits);
        let internal_app = Router::new().fallback(move |uri: axum::http::Uri| {
            let hits = Arc::clone(&hits_clone);
            async move {
                hits.lock().unwrap().push(uri.to_string());
                Html("<!DOCTYPE html><html><body><h1>INTERNAL SECRET</h1></body></html>")
            }
        });
        let internal_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let internal_port = internal_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(internal_listener, internal_app).await;
        });

        let key_hits: KeyHits = Arc::new(Mutex::new(Vec::new()));
        let key_clone = Arc::clone(&key_hits);

        let attacker_app = Router::new()
            .route(
                "/key",
                get(move |headers: HeaderMap| {
                    let hits = Arc::clone(&key_clone);
                    async move {
                        let host = headers
                            .get(header::HOST)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .split(':')
                            .next()
                            .unwrap_or("")
                            .to_string();
                        let key = headers
                            .get("x-appwrite-key")
                            .and_then(|v| v.to_str().ok())
                            .map(String::from);
                        hits.lock().unwrap().push((host, key));
                        Html("<!DOCTYPE html><html><body><h1>key</h1></body></html>")
                    }
                }),
            )
            .route(
                "/redirect",
                get(|uri: Uri| async move {
                    let to = query_param(&uri, "to");
                    (StatusCode::FOUND, [(header::LOCATION, to)]).into_response()
                }),
            )
            .route(
                "/js",
                get(|uri: Uri| async move {
                    let to = serde_json::to_string(&query_param(&uri, "to")).unwrap();
                    Html(format!(
                        "<!DOCTYPE html><html><body><script>location.href = {to};</script></body></html>"
                    ))
                }),
            )
            .route(
                "/js-after-load",
                get(|uri: Uri| async move {
                    let to = serde_json::to_string(&query_param(&uri, "to")).unwrap();
                    Html(format!(
                        "<!DOCTYPE html><html><body><h1>harmless</h1><script>setTimeout(() => {{ location.replace({to}); }}, 200);</script></body></html>"
                    ))
                }),
            )
            .route(
                "/iframe",
                get(|uri: Uri| async move {
                    let to = serde_json::to_string(&query_param(&uri, "to")).unwrap();
                    Html(format!("<!DOCTYPE html><html><body><iframe src={to}></iframe></body></html>"))
                }),
            )
            .route(
                "/subresources",
                get(|uri: Uri| async move {
                    let to = serde_json::to_string(&query_param(&uri, "to")).unwrap();
                    Html(format!(
                        "<!DOCTYPE html><html><body><img src={to}><script src={to}></script><script>fetch({to}, {{ mode: 'no-cors' }}).catch(() => {{}});</script></body></html>"
                    ))
                }),
            )
            .route(
                "/websocket",
                get(|uri: Uri| async move {
                    let raw = query_param(&uri, "to");
                    let ws = raw.replacen("http", "ws", 1);
                    let to = serde_json::to_string(&ws).unwrap();
                    Html(format!(
                        "<!DOCTYPE html><html><body><script>new WebSocket({to});</script></body></html>"
                    ))
                }),
            )
            .route(
                "/popup",
                get(|uri: Uri| async move {
                    let to = serde_json::to_string(&query_param(&uri, "to")).unwrap();
                    Html(format!(
                        "<!DOCTYPE html><html><body><script>window.open({to});</script></body></html>"
                    ))
                }),
            )
            .route(
                "/themed",
                get(|| async {
                    Html(
                        "<!DOCTYPE html><html><head><style>body{background:#fff;color:#000}@media(prefers-color-scheme:dark){body{background:#111;color:#fff}}</style></head><body><h1>Theme test</h1></body></html>",
                    )
                }),
            )
            .fallback(|| async {
                Html("<!DOCTYPE html><html><body><h1>attacker page</h1></body></html>")
            });

        let attacker_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let attacker_port = attacker_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(attacker_listener, attacker_app).await;
        });

        Self {
            internal_port,
            attacker_port,
            internal_hits,
            key_hits,
        }
    }

    fn secret_url(&self) -> String {
        format!("http://127.0.0.1:{}/secret", self.internal_port)
    }

    fn attacker_url(&self, path: &str, to: Option<&str>) -> String {
        let mut url = Url::parse(&format!(
            "http://{PUBLIC_HOST}:{}{path}",
            self.attacker_port
        ))
        .unwrap();
        if let Some(dest) = to {
            url.query_pairs_mut().append_pair("to", dest);
        }
        url.to_string()
    }

    fn target_url(&self, path: &str, to: Option<&str>) -> String {
        let mut url = Url::parse(&format!(
            "http://{TARGET_HOST}:{}{path}",
            self.attacker_port
        ))
        .unwrap();
        if let Some(dest) = to {
            url.query_pairs_mut().append_pair("to", dest);
        }
        url.to_string()
    }
}

async fn run_capture(
    browser: &Arc<BrowserManager>,
    url: &str,
    resolver: HostResolver,
    headers: HashMap<String, String>,
    settle_ms: u64,
) -> (String, Result<(), CaptureError>, bool, String) {
    let guard = EgressGuard::start(false, resolver).await.unwrap();
    let inst = browser.get_browser().await.unwrap();
    let target_origin = Url::parse(url).unwrap().origin().ascii_serialization();
    let res = CdpPage::open_and_navigate(
        &inst,
        &guard,
        PageOptions {
            url: url.to_string(),
            target_origin,
            viewport: Viewport::default(),
            device_scale_factor: 1.0,
            has_touch: false,
            is_mobile: false,
            theme: Theme::Light,
            user_agent: None,
            locale: None,
            timezone_id: None,
            geolocation: None,
            permissions: None,
            headers,
            wait_until: WaitUntil::DomContentLoaded,
            timeout_ms: 10_000,
        },
    )
    .await;

    let (html, outcome, final_url) = match res {
        Ok(page) => {
            if settle_ms > 0 {
                tokio::time::sleep(Duration::from_millis(settle_ms)).await;
            }
            let check = page.assert_allowed(&guard);
            let html = page
                .evaluate_string("document.documentElement.outerHTML")
                .await
                .unwrap_or_default();
            let final_url = page.current_url();
            page.close().await;
            (html, check, final_url)
        }
        Err(err) => (String::new(), Err(err), String::new()),
    };

    let blocked_secret = guard.was_blocked(url);
    guard.close();
    (html, outcome, blocked_secret, final_url)
}

#[tokio::test]
async fn egress_and_cdp_integration_suite() {
    let Some(executable) = find_chrome_executable() else {
        eprintln!("No Chrome/Chromium binary found; skipping egress integration suite.");
        return;
    };

    let servers = TestServers::start().await;
    let allowed = Arc::new(parse_allowed_hosts(None));
    let fallback = EgressGuard::start(true, appwrite_browser::egress::default_resolver(allowed))
        .await
        .unwrap();

    let browser = BrowserManager::new(BrowserConfig {
        executable_path: executable,
        debug_port: free_port(),
        idle_timeout_ms: 0,
        fallback_proxy_server: fallback.server().to_string(),
        fallback_proxy_bypass: fallback.bypass().to_string(),
        start_sleeping: false,
    })
    .await
    .expect("failed to start Chromium for integration tests");

    let secret_url = servers.secret_url();

    // 1. Open redirects to private/loopback/link-local targets
    let private_targets = [
        secret_url.clone(),
        format!("http://localhost:{}/secret", servers.internal_port),
        format!("https://127.0.0.1:{}/secret", servers.internal_port),
        format!("http://[::1]:{}/secret", servers.internal_port),
        format!("http://[::ffff:127.0.0.1]:{}/secret", servers.internal_port),
        "http://169.254.169.254/latest/meta-data/".to_string(),
        "http://10.0.0.1/".to_string(),
    ];
    for target in &private_targets {
        servers.internal_hits.lock().unwrap().clear();
        let (text, outcome, _, _) = run_capture(
            &browser,
            &servers.attacker_url("/redirect", Some(target)),
            test_resolver(HashMap::new()),
            HashMap::new(),
            500,
        )
        .await;
        assert!(
            matches!(outcome, Err(CaptureError::BlockedNavigation(_))),
            "expected BlockedNavigation for {target}, got {outcome:?}"
        );
        assert!(
            !text.contains("INTERNAL SECRET"),
            "leaked secret for {target}"
        );
        assert!(
            servers.internal_hits.lock().unwrap().is_empty(),
            "hit internal for {target}"
        );
    }

    // 2. Redirect chain ending on private target
    servers.internal_hits.lock().unwrap().clear();
    let hop = servers.attacker_url("/redirect", Some(&secret_url));
    let (text, outcome, _, _) = run_capture(
        &browser,
        &servers.attacker_url("/redirect", Some(&hop)),
        test_resolver(HashMap::new()),
        HashMap::new(),
        500,
    )
    .await;
    assert!(matches!(outcome, Err(CaptureError::BlockedNavigation(_))));
    assert!(!text.contains("INTERNAL SECRET"));
    assert!(servers.internal_hits.lock().unwrap().is_empty());

    // 3. Target-origin header scoping across redirects
    let mut custom_headers = HashMap::new();
    custom_headers.insert("x-appwrite-key".to_string(), "secret".to_string());

    // Cross-origin redirect must NOT receive header
    servers.key_hits.lock().unwrap().clear();
    let (_, outcome, _, _) = run_capture(
        &browser,
        &servers.target_url("/redirect", Some(&servers.attacker_url("/key", None))),
        test_resolver(HashMap::new()),
        custom_headers.clone(),
        200,
    )
    .await;
    assert!(outcome.is_ok(), "cross-origin redirect failed: {outcome:?}");
    assert_eq!(
        *servers.key_hits.lock().unwrap(),
        vec![(PUBLIC_HOST.to_string(), None)]
    );

    // Redirect chain leaving origin must NOT receive header
    servers.key_hits.lock().unwrap().clear();
    let chain = servers.target_url("/redirect", Some(&servers.attacker_url("/key", None)));
    let (_, outcome, _, _) = run_capture(
        &browser,
        &servers.target_url("/redirect", Some(&chain)),
        test_resolver(HashMap::new()),
        custom_headers.clone(),
        200,
    )
    .await;
    assert!(outcome.is_ok());
    assert_eq!(
        *servers.key_hits.lock().unwrap(),
        vec![(PUBLIC_HOST.to_string(), None)]
    );

    // Same-origin redirect MUST retain header
    servers.key_hits.lock().unwrap().clear();
    let same_origin_dest = servers.target_url("/key", None);
    let (_, outcome, _, final_url) = run_capture(
        &browser,
        &servers.target_url("/redirect", Some(&same_origin_dest)),
        test_resolver(HashMap::new()),
        custom_headers.clone(),
        200,
    )
    .await;
    assert!(outcome.is_ok());
    assert_eq!(
        *servers.key_hits.lock().unwrap(),
        vec![(TARGET_HOST.to_string(), Some("secret".to_string()))]
    );
    assert_eq!(final_url, same_origin_dest);

    // 4. Script navigations (during load, after load, via redirect)
    for (path, dest) in [
        ("/js", secret_url.as_str()),
        ("/js-after-load", "http://169.254.169.254/latest/meta-data/"),
    ] {
        servers.internal_hits.lock().unwrap().clear();
        let (text, outcome, _, _) = run_capture(
            &browser,
            &servers.attacker_url(path, Some(dest)),
            test_resolver(HashMap::new()),
            HashMap::new(),
            1_000,
        )
        .await;
        assert!(
            matches!(outcome, Err(CaptureError::BlockedNavigation(_))),
            "expected BlockedNavigation for {path} -> {dest}, got {outcome:?}"
        );
        assert!(!text.contains("INTERNAL SECRET"));
        assert!(servers.internal_hits.lock().unwrap().is_empty());
    }

    servers.internal_hits.lock().unwrap().clear();
    let via_redir = servers.attacker_url("/redirect", Some(&secret_url));
    let (text, outcome, _, _) = run_capture(
        &browser,
        &servers.attacker_url("/js", Some(&via_redir)),
        test_resolver(HashMap::new()),
        HashMap::new(),
        1_000,
    )
    .await;
    assert!(matches!(outcome, Err(CaptureError::BlockedNavigation(_))));
    assert!(!text.contains("INTERNAL SECRET"));
    assert!(servers.internal_hits.lock().unwrap().is_empty());

    // 5. Subresources / iframe / websocket / popup must never reach internal server
    for path in ["/iframe", "/subresources", "/websocket", "/popup"] {
        servers.internal_hits.lock().unwrap().clear();
        let guard = EgressGuard::start(false, test_resolver(HashMap::new()))
            .await
            .unwrap();
        let inst = browser.get_browser().await.unwrap();
        let url = servers.attacker_url(path, Some(&secret_url));
        let page = CdpPage::open_and_navigate(
            &inst,
            &guard,
            PageOptions {
                url: url.clone(),
                target_origin: Url::parse(&url).unwrap().origin().ascii_serialization(),
                viewport: Viewport::default(),
                device_scale_factor: 1.0,
                has_touch: false,
                is_mobile: false,
                theme: Theme::Light,
                user_agent: None,
                locale: None,
                timezone_id: None,
                geolocation: None,
                permissions: None,
                headers: HashMap::new(),
                wait_until: WaitUntil::DomContentLoaded,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(800)).await;
        let text = page
            .evaluate_string("document.documentElement.outerHTML")
            .await
            .unwrap_or_default();
        page.close().await;
        assert!(!text.contains("INTERNAL SECRET"), "{path}");
        // Chrome blocks window.open popups by default (no network request made),
        // while iframe/subresources/websocket attempt connections that EgressGuard refuses.
        if path != "/popup" {
            assert!(
                guard.was_blocked(&secret_url),
                "expected guard to block {path}"
            );
        }
        assert!(servers.internal_hits.lock().unwrap().is_empty(), "{path}");
        guard.close();
    }

    // 6. WebRTC STUN UDP must send zero packets to private address
    {
        let udp = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        let udp_port = udp.local_addr().unwrap().port();
        let packets = Arc::new(AtomicUsize::new(0));
        let packets_bg = Arc::clone(&packets);
        let udp_task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            while udp.recv(&mut buf).await.is_ok() {
                packets_bg.fetch_add(1, Ordering::SeqCst);
            }
        });

        let guard = EgressGuard::start(false, test_resolver(HashMap::new()))
            .await
            .unwrap();
        let inst = browser.get_browser().await.unwrap();
        let url = servers.attacker_url("/", None);
        let page = CdpPage::open_and_navigate(
            &inst,
            &guard,
            PageOptions {
                url: url.clone(),
                target_origin: Url::parse(&url).unwrap().origin().ascii_serialization(),
                viewport: Viewport::default(),
                device_scale_factor: 1.0,
                has_touch: false,
                is_mobile: false,
                theme: Theme::Light,
                user_agent: None,
                locale: None,
                timezone_id: None,
                geolocation: None,
                permissions: None,
                headers: HashMap::new(),
                wait_until: WaitUntil::DomContentLoaded,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
        let _ = page
            .evaluate_string(&format!(
                r#"(async () => {{
                    const pc = new RTCPeerConnection({{ iceServers: [{{ urls: "stun:127.0.0.1:{udp_port}" }}] }});
                    pc.createDataChannel("probe");
                    await pc.setLocalDescription(await pc.createOffer());
                    await new Promise(r => setTimeout(r, 1500));
                    return "ok";
                }})()"#
            ))
            .await;
        page.close().await;
        guard.close();
        udp_task.abort();
        assert_eq!(packets.load(Ordering::SeqCst), 0);
    }

    // 7. DNS rebinding: pins first lookup for entire capture
    {
        let lookups = Arc::new(AtomicUsize::new(0));
        let lookups_cb = Arc::clone(&lookups);
        let mut overrides: HashMap<String, Arc<dyn Fn() -> HostResolution + Send + Sync>> =
            HashMap::new();
        overrides.insert(
            "rebind.test".to_string(),
            Arc::new(move || {
                let n = lookups_cb.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    HostResolution::Public(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
                } else {
                    HostResolution::Private
                }
            }),
        );
        let second = format!("http://rebind.test:{}/second-visit", servers.attacker_port);
        let mut url =
            Url::parse(&format!("http://rebind.test:{}/js", servers.attacker_port)).unwrap();
        url.query_pairs_mut().append_pair("to", &second);
        let (text, outcome, _, _) = run_capture(
            &browser,
            url.as_str(),
            test_resolver(overrides),
            HashMap::new(),
            800,
        )
        .await;
        assert!(outcome.is_ok(), "DNS pinning failed: {outcome:?}");
        assert!(text.contains("attacker page"));
        assert_eq!(lookups.load(Ordering::SeqCst), 1);
    }

    // 8. ALLOWED_HOSTS lets listed private host through and blocks unlisted
    {
        let allowed_ip = Arc::new(parse_allowed_hosts(Some("127.0.0.1")));
        let res_ip: HostResolver = Arc::new(move |host| {
            let a = Arc::clone(&allowed_ip);
            Box::pin(async move { Ok(resolve_allowed_host(&host, &a).await) })
        });
        let (text, outcome, _, _) =
            run_capture(&browser, &secret_url, res_ip, HashMap::new(), 200).await;
        assert!(outcome.is_ok());
        assert!(text.contains("INTERNAL SECRET"));

        let allowed_other = Arc::new(parse_allowed_hosts(Some("localhost")));
        let res_other: HostResolver = Arc::new(move |host| {
            let a = Arc::clone(&allowed_other);
            Box::pin(async move { Ok(resolve_allowed_host(&host, &a).await) })
        });
        let (_, outcome, _, _) =
            run_capture(&browser, &secret_url, res_other, HashMap::new(), 200).await;
        assert!(matches!(outcome, Err(CaptureError::BlockedNavigation(_))));
    }

    // 9. Public HTTPS & plain-HTTP sites still capture
    {
        let real_resolver: HostResolver =
            Arc::new(|host| Box::pin(async move { Ok(resolve_host(&host).await) }));
        for url in ["https://example.com", "http://example.com"] {
            let (text, outcome, _, _) = run_capture(
                &browser,
                url,
                Arc::clone(&real_resolver),
                HashMap::new(),
                200,
            )
            .await;
            assert!(outcome.is_ok(), "{url} failed: {outcome:?}");
            assert!(text.contains("Example Domain"), "{url} missing body");
        }
    }

    // 10. Dual-theme capture in a single page load produces distinct light and dark PNGs
    {
        let guard = EgressGuard::start(false, test_resolver(HashMap::new()))
            .await
            .unwrap();
        let inst = browser.get_browser().await.unwrap();
        let url = servers.attacker_url("/themed", None);
        let page = CdpPage::open_and_navigate(
            &inst,
            &guard,
            PageOptions {
                url: url.clone(),
                target_origin: Url::parse(&url).unwrap().origin().ascii_serialization(),
                viewport: Viewport::default(),
                device_scale_factor: 1.0,
                has_touch: false,
                is_mobile: false,
                theme: Theme::Light,
                user_agent: None,
                locale: None,
                timezone_id: None,
                geolocation: None,
                permissions: None,
                headers: HashMap::new(),
                wait_until: WaitUntil::DomContentLoaded,
                timeout_ms: 10_000,
            },
        )
        .await
        .unwrap();
        let light = page
            .capture_screenshot_bytes(appwrite_browser::schema::ImageFormat::Png, 90, false, None)
            .await
            .unwrap();
        page.set_color_scheme(Theme::Dark).await.unwrap();
        page.wait_repaint().await.unwrap();
        let dark = page
            .capture_screenshot_bytes(appwrite_browser::schema::ImageFormat::Png, 90, false, None)
            .await
            .unwrap();
        page.close().await;
        guard.close();
        assert!(light.starts_with(b"\x89PNG"));
        assert!(dark.starts_with(b"\x89PNG"));
        assert_ne!(light, dark, "light and dark screenshots should differ");
    }

    browser.shutdown().await;
    fallback.close();
}
