use crate::ssrf::{HostResolution, resolve_allowed_host};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OnceCell, watch};
use url::Url;

/// WebRTC sends UDP to STUN and TURN servers straight past the proxy unless told
/// to use proxied TCP only. headless-shell reads the first switch and Chrome the second.
pub const EGRESS_BROWSER_ARGS: &[&str] = &[
    "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
    "--webrtc-ip-handling-policy=disable_non_proxied_udp",
];

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_HEADER_BYTES: usize = 64 * 1024;

const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type HostResolver =
    Arc<dyn Fn(String) -> BoxFuture<Result<HostResolution, String>> + Send + Sync>;

pub fn default_resolver(allowed: Arc<HashSet<String>>) -> HostResolver {
    Arc::new(move |host: String| {
        let allowed = Arc::clone(&allowed);
        Box::pin(async move { Ok(resolve_allowed_host(&host, &allowed).await) })
    })
}

fn destination_key(hostname: &str, port: u16) -> String {
    let bare = hostname
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(hostname);
    format!("{}:{port}", bare.to_ascii_lowercase())
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    }
}

fn prefer_ipv4(mut addresses: Vec<IpAddr>) -> Vec<IpAddr> {
    addresses.sort_by_key(|ip| match ip {
        IpAddr::V4(_) => 0u8,
        IpAddr::V6(_) => 1u8,
    });
    addresses
}

async fn connect_to_any(addresses: &[IpAddr], port: u16) -> Result<TcpStream, std::io::Error> {
    let mut last_err = None;
    for &ip in addresses {
        let addr = SocketAddr::new(ip, port);
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Ok(Err(e)) => last_err = Some(e),
            Err(_) => {
                last_err = Some(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Connection timed out.",
                ))
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "No address to connect to.",
        )
    }))
}

fn parse_authority(authority: &str) -> Option<(String, u16)> {
    if authority.is_empty()
        || authority
            .bytes()
            .any(|b| matches!(b, b'/' | b'@' | b'?' | b'#') || b.is_ascii_whitespace())
    {
        return None;
    }
    let url = Url::parse(&format!("http://{authority}")).ok()?;
    let hostname = url.host_str()?.to_string();
    if hostname.is_empty() {
        return None;
    }
    let port = url.port().unwrap_or(80);
    if port == 0 {
        return None;
    }
    Some((hostname, port))
}

fn is_valid_reason_phrase(reason: &str) -> bool {
    reason
        .bytes()
        .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b))
}

fn is_valid_header_value(value: &[u8]) -> bool {
    value
        .iter()
        .all(|&b| b == b'\t' || (0x20..=0x7e).contains(&b) || b >= 0x80)
}

fn connection_listed_headers(headers: &[httparse::Header<'_>]) -> HashSet<String> {
    let mut listed = HashSet::new();
    for h in headers {
        if h.name.eq_ignore_ascii_case("connection")
            && let Ok(val) = std::str::from_utf8(h.value)
        {
            for item in val.split(',') {
                let trimmed = item.trim();
                if !trimmed.is_empty() {
                    listed.insert(trimmed.to_ascii_lowercase());
                }
            }
        }
    }
    listed
}

fn is_hop_by_hop(name: &str, listed: &HashSet<String>) -> bool {
    let lower = name.to_ascii_lowercase();
    HOP_BY_HOP_HEADERS.contains(&lower.as_str()) || listed.contains(&lower)
}

async fn read_http_head(stream: &mut TcpStream) -> Result<(Vec<u8>, usize), ()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok((buf, pos + 4));
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(());
        }
        let n = match tokio::time::timeout(IDLE_TIMEOUT, stream.read(&mut tmp)).await {
            Ok(Ok(0)) => return Err(()),
            Ok(Ok(n)) => n,
            _ => return Err(()),
        };
        buf.extend_from_slice(&tmp[..n]);
    }
}

async fn write_simple_response(stream: &mut TcpStream, status_line: &str, body: Option<&str>) {
    let payload = match body {
        Some(text) => format!(
            "{status_line}\r\nContent-Type: text/plain\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{text}",
            text.len()
        ),
        None => format!("{status_line}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"),
    };
    let _ = stream.write_all(payload.as_bytes()).await;
    let _ = stream.shutdown().await;
}

type ResolutionCache = Mutex<HashMap<String, Arc<OnceCell<Result<HostResolution, String>>>>>;

struct GuardState {
    shared: bool,
    resolver: HostResolver,
    blocked: Mutex<HashSet<String>>,
    resolutions: ResolutionCache,
}

impl GuardState {
    async fn resolve(&self, hostname: &str) -> Result<HostResolution, String> {
        let key = hostname.to_ascii_lowercase();
        if self.shared {
            return (self.resolver)(key).await;
        }
        let cell = {
            let mut map = self.resolutions.lock().unwrap();
            Arc::clone(
                map.entry(key.clone())
                    .or_insert_with(|| Arc::new(OnceCell::new())),
            )
        };
        cell.get_or_init(|| (self.resolver)(key)).await.clone()
    }

    fn refuse(&self, hostname: &str, port: u16) {
        if !self.shared {
            self.blocked
                .lock()
                .unwrap()
                .insert(destination_key(hostname, port));
        }
    }
}

/// Local forward HTTP + CONNECT proxy that pins DNS per capture and blocks
/// non-publicly-routable destinations.
pub struct EgressGuard {
    server: String,
    state: Arc<GuardState>,
    shutdown_tx: watch::Sender<bool>,
}

impl EgressGuard {
    pub async fn start(shared: bool, resolver: HostResolver) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let state = Arc::new(GuardState {
            shared,
            resolver,
            blocked: Mutex::new(HashSet::new()),
            resolutions: Mutex::new(HashMap::new()),
        });
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let accept_state = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                let conn_state = Arc::clone(&accept_state);
                                let mut conn_shutdown = shutdown_rx.clone();
                                tokio::spawn(async move {
                                    tokio::select! {
                                        _ = handle_connection(stream, conn_state) => {}
                                        _ = async {
                                            while conn_shutdown.changed().await.is_ok() {
                                                if *conn_shutdown.borrow() {
                                                    break;
                                                }
                                            }
                                        } => {}
                                    }
                                });
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        });

        Ok(Self {
            server: format!("http://127.0.0.1:{port}"),
            state,
            shutdown_tx,
        })
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    pub fn bypass(&self) -> &'static str {
        "<-loopback>"
    }

    pub fn was_blocked(&self, raw_url: &str) -> bool {
        let Ok(url) = Url::parse(raw_url) else {
            return false;
        };
        let Some(hostname) = url.host_str() else {
            return false;
        };
        let Some(port) = url.port().or_else(|| default_port(url.scheme())) else {
            return false;
        };
        self.state
            .blocked
            .lock()
            .unwrap()
            .contains(&destination_key(hostname, port))
    }

    pub fn close(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl Drop for EgressGuard {
    fn drop(&mut self) {
        self.close();
    }
}

async fn handle_connection(mut client: TcpStream, state: Arc<GuardState>) {
    let _ = client.set_nodelay(true);
    let Ok((buf, head_end)) = read_http_head(&mut client).await else {
        return;
    };

    let (method, path, headers_owned): (String, String, Vec<(String, Vec<u8>)>) = {
        let mut header_buf = [httparse::EMPTY_HEADER; 128];
        let mut req = httparse::Request::new(&mut header_buf);
        match req.parse(&buf[..head_end]) {
            Ok(httparse::Status::Complete(_)) => {
                let Some(method) = req.method else {
                    write_simple_response(&mut client, "HTTP/1.1 400 Bad Request", None).await;
                    return;
                };
                let Some(path) = req.path else {
                    write_simple_response(&mut client, "HTTP/1.1 400 Bad Request", None).await;
                    return;
                };
                let headers = req
                    .headers
                    .iter()
                    .map(|h| (h.name.to_string(), h.value.to_vec()))
                    .collect();
                (method.to_string(), path.to_string(), headers)
            }
            _ => {
                write_simple_response(&mut client, "HTTP/1.1 400 Bad Request", None).await;
                return;
            }
        }
    };

    let head_remainder = &buf[head_end..];

    if method.eq_ignore_ascii_case("CONNECT") {
        handle_connect(client, &path, head_remainder, state).await;
    } else {
        handle_http_forward(
            client,
            &method,
            &path,
            &headers_owned,
            head_remainder,
            state,
        )
        .await;
    }
}

async fn handle_connect(
    mut client: TcpStream,
    authority: &str,
    head_remainder: &[u8],
    state: Arc<GuardState>,
) {
    let Some((hostname, port)) = parse_authority(authority) else {
        write_simple_response(&mut client, "HTTP/1.1 400 Bad Request", None).await;
        return;
    };

    let resolution = match state.resolve(&hostname).await {
        Ok(res) => res,
        Err(_) => {
            write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
            return;
        }
    };

    let addresses = match resolution {
        HostResolution::Private => {
            state.refuse(&hostname, port);
            write_simple_response(&mut client, "HTTP/1.1 403 Forbidden", None).await;
            return;
        }
        HostResolution::Unresolved => {
            write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
            return;
        }
        HostResolution::Public(addrs) => prefer_ipv4(addrs),
    };

    let mut upstream = match connect_to_any(&addresses, port).await {
        Ok(s) => s,
        Err(_) => {
            write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
            return;
        }
    };

    if client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_err()
    {
        return;
    }

    if !head_remainder.is_empty() && upstream.write_all(head_remainder).await.is_err() {
        return;
    }

    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
}

async fn handle_http_forward(
    mut client: TcpStream,
    method: &str,
    raw_target: &str,
    req_headers: &[(String, Vec<u8>)],
    head_remainder: &[u8],
    state: Arc<GuardState>,
) {
    let Ok(target) = Url::parse(raw_target) else {
        write_simple_response(&mut client, "HTTP/1.1 400 Bad Request", None).await;
        return;
    };
    if target.scheme() != "http" {
        write_simple_response(&mut client, "HTTP/1.1 400 Bad Request", None).await;
        return;
    }
    let Some(hostname) = target.host_str() else {
        write_simple_response(&mut client, "HTTP/1.1 400 Bad Request", None).await;
        return;
    };
    let port = target.port().unwrap_or(80);

    let resolution = match state.resolve(hostname).await {
        Ok(res) => res,
        Err(_) => {
            write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
            return;
        }
    };

    let addresses = match resolution {
        HostResolution::Private => {
            state.refuse(hostname, port);
            write_simple_response(
                &mut client,
                "HTTP/1.1 403 Forbidden",
                Some("Destination is not publicly routable."),
            )
            .await;
            return;
        }
        HostResolution::Unresolved => {
            write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
            return;
        }
        HostResolution::Public(addrs) => prefer_ipv4(addrs),
    };

    let mut upstream = match connect_to_any(&addresses, port).await {
        Ok(s) => s,
        Err(_) => {
            write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
            return;
        }
    };

    // Determine request body framing (if any).
    let mut content_length: Option<u64> = None;
    let mut is_chunked = false;
    let mut listed = HashSet::new();
    for (name, val) in req_headers {
        if name.eq_ignore_ascii_case("connection") {
            if let Ok(s) = std::str::from_utf8(val) {
                for item in s.split(',') {
                    let t = item.trim();
                    if !t.is_empty() {
                        listed.insert(t.to_ascii_lowercase());
                    }
                }
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            if let Ok(s) = std::str::from_utf8(val) {
                content_length = s.trim().parse::<u64>().ok();
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && let Ok(s) = std::str::from_utf8(val)
            && s.to_ascii_lowercase().contains("chunked")
        {
            is_chunked = true;
        }
    }

    let host_header = match target.port() {
        Some(p) => format!("{hostname}:{p}"),
        None => hostname.to_string(),
    };
    let req_path = match target.query() {
        Some(q) => format!("{}?{q}", target.path()),
        None => target.path().to_string(),
    };

    let mut out = Vec::with_capacity(512);
    out.extend_from_slice(format!("{method} {req_path} HTTP/1.1\r\n").as_bytes());
    out.extend_from_slice(format!("Host: {host_header}\r\n").as_bytes());
    for (name, val) in req_headers {
        if name.eq_ignore_ascii_case("host") {
            continue;
        }
        if is_hop_by_hop(name, &listed) {
            // Preserve transfer-encoding if chunked request body is being streamed through.
            if !(is_chunked && name.eq_ignore_ascii_case("transfer-encoding")) {
                continue;
            }
        }
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(val);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");

    if upstream.write_all(&out).await.is_err() {
        write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
        return;
    }

    // Forward any request body if present.
    if let Some(len) = content_length {
        if !head_remainder.is_empty() {
            let take = (head_remainder.len() as u64).min(len) as usize;
            if upstream.write_all(&head_remainder[..take]).await.is_err() {
                write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
                return;
            }
            let remaining = len - take as u64;
            if remaining > 0 {
                let mut reader = (&mut client).take(remaining);
                if tokio::io::copy(&mut reader, &mut upstream).await.is_err() {
                    write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
                    return;
                }
            }
        } else if len > 0 {
            let mut reader = (&mut client).take(len);
            if tokio::io::copy(&mut reader, &mut upstream).await.is_err() {
                write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
                return;
            }
        }
    } else if is_chunked {
        if !head_remainder.is_empty() && upstream.write_all(head_remainder).await.is_err() {
            write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
            return;
        }
        // Best-effort chunked body forwarding until client closes write side or terminator.
        if !head_remainder.windows(5).any(|w| w == b"0\r\n\r\n") {
            let _ = tokio::time::timeout(
                IDLE_TIMEOUT,
                forward_until_chunk_end(&mut client, &mut upstream),
            )
            .await;
        }
    }

    // Read & validate upstream HTTP response head.
    let Ok((resp_buf, resp_head_end)) = read_http_head(&mut upstream).await else {
        write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
        return;
    };

    let sanitized_head = {
        let mut header_buf = [httparse::EMPTY_HEADER; 128];
        let mut resp = httparse::Response::new(&mut header_buf);
        match resp.parse(&resp_buf[..resp_head_end]) {
            Ok(httparse::Status::Complete(_)) => {
                let Some(code) = resp.code else {
                    write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
                    return;
                };
                if !(100..=999).contains(&code) {
                    write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
                    return;
                }
                let reason = resp.reason.unwrap_or("");
                if !is_valid_reason_phrase(reason) {
                    write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
                    return;
                }

                let listed = connection_listed_headers(resp.headers);
                let mut head_out = Vec::with_capacity(resp_head_end + 32);
                head_out.extend_from_slice(format!("HTTP/1.1 {code} {reason}\r\n").as_bytes());
                for h in resp.headers {
                    if !is_valid_header_value(h.value) {
                        write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
                        return;
                    }
                    // Preserve Transfer-Encoding on upstream response so chunked framing stays intact.
                    if is_hop_by_hop(h.name, &listed)
                        && !h.name.eq_ignore_ascii_case("transfer-encoding")
                    {
                        continue;
                    }
                    head_out.extend_from_slice(h.name.as_bytes());
                    head_out.extend_from_slice(b": ");
                    head_out.extend_from_slice(h.value);
                    head_out.extend_from_slice(b"\r\n");
                }
                head_out.extend_from_slice(b"Connection: close\r\n\r\n");
                head_out
            }
            _ => {
                write_simple_response(&mut client, "HTTP/1.1 502 Bad Gateway", None).await;
                return;
            }
        }
    };

    if client.write_all(&sanitized_head).await.is_err() {
        return;
    }

    let resp_body_start = &resp_buf[resp_head_end..];
    if !resp_body_start.is_empty() && client.write_all(resp_body_start).await.is_err() {
        return;
    }

    let _ = tokio::time::timeout(IDLE_TIMEOUT, tokio::io::copy(&mut upstream, &mut client)).await;
    let _ = client.shutdown().await;
}

async fn forward_until_chunk_end(client: &mut TcpStream, upstream: &mut TcpStream) {
    let mut tail = Vec::new();
    let mut tmp = [0u8; 4096];
    while let Ok(n) = client.read(&mut tmp).await {
        if n == 0 {
            break;
        }
        if upstream.write_all(&tmp[..n]).await.is_err() {
            break;
        }
        tail.extend_from_slice(&tmp[..n]);
        if tail.windows(5).any(|w| w == b"0\r\n\r\n") {
            break;
        }
        if tail.len() > 8 {
            let drain = tail.len() - 8;
            tail.drain(..drain);
        }
    }
}

/// Whether a request URL belongs to the target: its origin, or the same host and
/// port upgraded from HTTP to HTTPS (as a router forcing HTTPS redirects to).
pub fn is_target_url(raw_url: &str, target_origin: &str) -> bool {
    let Ok(request) = Url::parse(raw_url) else {
        return false;
    };
    let Ok(target) = Url::parse(target_origin) else {
        return false;
    };
    if request.origin() == target.origin() {
        return true;
    }
    target.scheme() == "http"
        && request.scheme() == "https"
        && request.host_str() == target.host_str()
        && request.port() == target.port()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn loopback_resolver() -> HostResolver {
        Arc::new(|_host| {
            Box::pin(async {
                Ok(HostResolution::Public(vec![IpAddr::V4(
                    Ipv4Addr::LOCALHOST,
                )]))
            })
        })
    }

    fn failing_resolver() -> HostResolver {
        Arc::new(|_host| Box::pin(async { Err("lookup failed".to_string()) }))
    }

    async fn serve_raw_once(response: &'static [u8]) -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let mut tmp = [0u8; 1024];
                let _ = s.read(&mut tmp).await;
                let _ = s.write_all(response).await;
                let _ = s.shutdown().await;
            }
        });
        port
    }

    async fn raw_request(proxy_url: &str, req: &str) -> String {
        let parsed = Url::parse(proxy_url).unwrap();
        let mut s = TcpStream::connect(("127.0.0.1", parsed.port().unwrap()))
            .await
            .unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out).await;
        String::from_utf8_lossy(&out).to_string()
    }

    #[tokio::test]
    async fn forwards_valid_http_and_rejects_malformed_upstream() {
        let guard = EgressGuard::start(false, loopback_resolver())
            .await
            .unwrap();

        let ok_port = serve_raw_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi").await;
        let resp = raw_request(
            guard.server(),
            &format!(
                "GET http://upstream.test:{ok_port}/ HTTP/1.1\r\nHost: upstream.test:{ok_port}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "got: {resp}");
        assert!(resp.ends_with("\r\n\r\nhi"), "got: {resp}");

        // Control byte in reason phrase -> 502
        let bad_reason_port =
            serve_raw_once(b"HTTP/1.1 200 OK\x01\r\nContent-Length: 2\r\n\r\nhi").await;
        let resp = raw_request(
            guard.server(),
            &format!(
                "GET http://upstream.test:{bad_reason_port}/ HTTP/1.1\r\nHost: upstream.test:{bad_reason_port}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 502 "), "got: {resp}");

        // Status code outside 100..=999 -> 502
        let bad_code_port =
            serve_raw_once(b"HTTP/1.1 099 Almost\r\nContent-Length: 0\r\n\r\n").await;
        let resp = raw_request(
            guard.server(),
            &format!(
                "GET http://upstream.test:{bad_code_port}/ HTTP/1.1\r\nHost: upstream.test:{bad_code_port}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 502 "), "got: {resp}");

        // Failing resolver -> 502
        let fail_guard = EgressGuard::start(false, failing_resolver()).await.unwrap();
        let resp = raw_request(
            fail_guard.server(),
            &format!(
                "GET http://upstream.test:{ok_port}/ HTTP/1.1\r\nHost: upstream.test:{ok_port}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 502 "), "got: {resp}");
    }

    #[tokio::test]
    async fn connect_tunnel_and_errors() {
        let target = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let target_port = target.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = target.accept().await {
                let _ = s.write_all(b"pong").await;
                let _ = s.shutdown().await;
            }
        });

        let guard = EgressGuard::start(false, loopback_resolver())
            .await
            .unwrap();
        let resp = raw_request(
            guard.server(),
            &format!("CONNECT upstream.test:{target_port} HTTP/1.1\r\nHost: upstream.test:{target_port}\r\n\r\n"),
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 200 Connection Established\r\n\r\npong"),
            "got: {resp:?}"
        );

        let fail_guard = EgressGuard::start(false, failing_resolver()).await.unwrap();
        let resp = raw_request(
            fail_guard.server(),
            "CONNECT upstream.test:443 HTTP/1.1\r\nHost: upstream.test:443\r\n\r\n",
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 502 Bad Gateway"),
            "got: {resp:?}"
        );
    }

    #[test]
    fn is_target_url_matches_origin_and_https_upgrade_only() {
        for (url, target, expected) in [
            ("http://site.test/page", "http://site.test", true),
            ("https://site.test/page", "http://site.test", true),
            ("https://site.test:8080/", "http://site.test:8080", true),
            ("https://site.test:8443/", "http://site.test", false),
            ("http://site.test/", "https://site.test", false),
            ("https://other.test/", "http://site.test", false),
            ("https://sub.site.test/", "http://site.test", false),
            ("http://site.test:8080/", "http://site.test", false),
        ] {
            assert_eq!(is_target_url(url, target), expected, "{url} vs {target}");
        }
    }
}
