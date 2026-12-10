use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use url::Url;

/// Result of resolving a host for outbound egress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostResolution {
    Public(Vec<IpAddr>),
    Private,
    Unresolved,
}

const IPV4_BLOCKLIST: &[(Ipv4Addr, u8)] = &[
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 88, 99, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
    (Ipv4Addr::new(255, 255, 255, 255), 32),
];

const IPV6_BLOCKLIST: &[(Ipv6Addr, u8)] = &[
    (Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 1), 128), // ::1 Loopback
    (Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 0), 96),  // ::/96 Unspecified & IPv4-compatible
    (Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7), // fc00::/7 Unique local
    (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10), // fe80::/10 Link-local
    (Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8), // ff00::/8 Multicast
    (Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 0), 32), // 2001:db8::/32 Documentation
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 32), // 2001::/32 Teredo
    (Ipv6Addr::new(0x0100, 0, 0, 0, 0, 0, 0, 0), 64), // 100::/64 Discard
    (Ipv6Addr::new(0x0064, 0xff9b, 0, 0, 0, 0, 0, 0), 96), // 64:ff9b::/96 NAT64
    (Ipv6Addr::new(0x0064, 0xff9b, 1, 0, 0, 0, 0, 0), 48), // 64:ff9b:1::/48 Local NAT64
    (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16), // 2002::/16 6to4
];

fn ipv4_in_cidr(ip: Ipv4Addr, net: Ipv4Addr, prefix: u8) -> bool {
    let mask = if prefix == 0 {
        0u32
    } else {
        !0u32 << (32 - prefix)
    };
    (u32::from(ip) & mask) == (u32::from(net) & mask)
}

fn ipv6_in_cidr(ip: Ipv6Addr, net: Ipv6Addr, prefix: u8) -> bool {
    let mask = if prefix == 0 {
        0u128
    } else {
        !0u128 << (128 - prefix)
    };
    (u128::from(ip) & mask) == (u128::from(net) & mask)
}

/// Returns true only when the IP is a globally routable address.
pub fn is_public_ip_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !IPV4_BLOCKLIST
            .iter()
            .any(|&(net, prefix)| ipv4_in_cidr(v4, net, prefix)),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_ip_addr(IpAddr::V4(mapped));
            }
            !IPV6_BLOCKLIST
                .iter()
                .any(|&(net, prefix)| ipv6_in_cidr(v6, net, prefix))
        }
    }
}

/// Returns true only when the IP literal is a globally routable address.
pub fn is_public_ip(ip: &str) -> bool {
    ip.parse::<IpAddr>().is_ok_and(is_public_ip_addr)
}

fn strip_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

async fn resolve_with<F>(host: &str, permits: F) -> HostResolution
where
    F: Fn(IpAddr) -> bool,
{
    let hostname = strip_brackets(host);
    if hostname.is_empty() {
        return HostResolution::Unresolved;
    }

    if let Ok(ip) = hostname.parse::<IpAddr>() {
        return if permits(ip) {
            HostResolution::Public(vec![ip])
        } else {
            HostResolution::Private
        };
    }

    let lookup = match tokio::net::lookup_host((hostname, 0)).await {
        Ok(addrs) => addrs,
        Err(_) => return HostResolution::Unresolved,
    };

    let mut addresses: Vec<IpAddr> = Vec::new();
    for sock_addr in lookup {
        let ip = sock_addr.ip();
        if !addresses.contains(&ip) {
            addresses.push(ip);
        }
    }

    if addresses.is_empty() {
        return HostResolution::Unresolved;
    }

    if !addresses.iter().copied().all(permits) {
        return HostResolution::Private;
    }

    HostResolution::Public(addresses)
}

/// Resolves a hostname and returns its addresses only when every one of them
/// is publicly routable. IP literals are checked directly.
pub async fn resolve_host(host: &str) -> HostResolution {
    resolve_with(host, is_public_ip_addr).await
}

pub async fn is_public_host(host: &str) -> bool {
    matches!(resolve_host(host).await, HostResolution::Public(_))
}

/// Parses a comma-separated list of hostnames, as given in `ALLOWED_HOSTS`.
pub fn parse_allowed_hosts(value: Option<&str>) -> HashSet<String> {
    value
        .unwrap_or("")
        .split(',')
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .collect()
}

pub async fn is_allowed_host(host: &str, allowed: &HashSet<String>) -> bool {
    let normalized = strip_brackets(host).to_ascii_lowercase();
    if allowed.contains(&normalized) {
        return true;
    }
    is_public_host(host).await
}

/// Resolves like `resolve_host`, except that a host listed in `allowed` is
/// returned with whatever addresses it resolves to, private ones included.
pub async fn resolve_allowed_host(host: &str, allowed: &HashSet<String>) -> HostResolution {
    let normalized = strip_brackets(host).to_ascii_lowercase();
    if allowed.contains(&normalized) {
        return resolve_with(host, |_| true).await;
    }
    resolve_host(host).await
}

/// Rejects a URL that is not http(s) or whose host is neither allowed nor publicly routable.
pub async fn assert_allowed_url(raw_url: &str, allowed: &HashSet<String>) -> Result<Url, String> {
    let url = Url::parse(raw_url).map_err(|_| "Invalid URL.".to_string())?;

    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(format!("Scheme '{}:' is not allowed.", url.scheme()));
    }

    let hostname = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "Invalid URL.".to_string())?;

    if !is_allowed_host(hostname, allowed).await {
        return Err(format!("Host '{hostname}' is not publicly routable."));
    }

    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_public_ip_accepts_public_and_rejects_private() {
        assert!(is_public_ip("8.8.8.8"));
        assert!(is_public_ip("1.1.1.1"));
        assert!(is_public_ip("2606:4700:4700::1111"));

        for blocked in [
            "127.0.0.1",
            "10.0.0.5",
            "192.168.1.1",
            "172.16.0.1",
            "100.64.0.1",
            "169.254.169.254",
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:169.254.169.254",
            "::ffff:7f00:1",
            "::7f00:1",
            "64:ff9b:1::a00:1",
            "192.88.99.1",
            "not-an-ip",
            "",
        ] {
            assert!(!is_public_ip(blocked), "expected {blocked} to be blocked");
        }
    }

    #[tokio::test]
    async fn resolve_host_and_allowed_hosts() {
        assert_eq!(
            resolve_host("8.8.8.8").await,
            HostResolution::Public(vec![IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))])
        );
        assert_eq!(
            resolve_host("[2606:4700:4700::1111]").await,
            HostResolution::Public(vec!["2606:4700:4700::1111".parse().unwrap()])
        );
        assert_eq!(resolve_host("127.0.0.1").await, HostResolution::Private);
        assert_eq!(resolve_host("localhost").await, HostResolution::Private);
        assert_eq!(resolve_host("[::1]").await, HostResolution::Private);
        assert_eq!(
            resolve_host("a-host-that-does-not-exist.invalid").await,
            HostResolution::Unresolved
        );

        let allowed = parse_allowed_hosts(Some(" appwrite, Internal.Example ,,"));
        assert_eq!(allowed.len(), 2);
        assert!(allowed.contains("appwrite"));
        assert!(allowed.contains("internal.example"));
        assert!(parse_allowed_hosts(None).is_empty());

        assert!(is_allowed_host("appwrite", &allowed).await);
        assert!(is_allowed_host("INTERNAL.example", &allowed).await);
        assert!(
            assert_allowed_url("http://appwrite/?preview=1", &allowed)
                .await
                .is_ok()
        );
        assert!(!is_allowed_host("169.254.169.254", &allowed).await);
        assert!(is_allowed_host("8.8.8.8", &allowed).await);

        let err = assert_allowed_url("file:///etc/passwd", &HashSet::new())
            .await
            .unwrap_err();
        assert!(err.contains("is not allowed"), "got: {err}");

        let err = assert_allowed_url("http://169.254.169.254/latest/meta-data/", &allowed)
            .await
            .unwrap_err();
        assert!(err.contains("not publicly routable"), "got: {err}");

        let err = assert_allowed_url("not a url", &HashSet::new())
            .await
            .unwrap_err();
        assert!(err.contains("Invalid URL"), "got: {err}");

        let allowed_local = parse_allowed_hosts(Some("localhost,10.0.0.5"));
        assert_eq!(
            resolve_allowed_host("10.0.0.5", &allowed_local).await,
            HostResolution::Public(vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))])
        );
        assert!(matches!(
            resolve_allowed_host("LOCALHOST", &allowed_local).await,
            HostResolution::Public(_)
        ));
        assert_eq!(
            resolve_allowed_host("127.0.0.1", &allowed_local).await,
            HostResolution::Private
        );
        let unresolved_allowed = parse_allowed_hosts(Some("a-host-that-does-not-exist.invalid"));
        assert_eq!(
            resolve_allowed_host("a-host-that-does-not-exist.invalid", &unresolved_allowed).await,
            HostResolution::Unresolved
        );
    }
}
