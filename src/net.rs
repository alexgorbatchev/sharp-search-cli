use std::fmt;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use thiserror::Error;
use url::{Host, Url};
use wreq::dns::{Addrs, Name, Resolve, Resolving};

#[derive(Debug, Error)]
pub enum NetError {
    #[error("not an http(s) URL: {0}")]
    InvalidUrl(String),
    #[error("could not resolve {0}")]
    ResolveFailed(String),
    #[error("{0} is not a public address")]
    NonPublicAddress(String),
}

pub trait IpPolicy: Send + Sync + fmt::Debug {
    fn is_allowed(&self, ip: IpAddr) -> bool;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct PublicIpPolicy;

impl IpPolicy for PublicIpPolicy {
    fn is_allowed(&self, ip: IpAddr) -> bool {
        is_public_ip(ip)
    }
}

pub type ResolveFuture = Pin<Box<dyn Future<Output = Result<Vec<IpAddr>, std::io::Error>> + Send>>;

pub trait HostResolver: Send + Sync + fmt::Debug {
    fn resolve_host(&self, host: &str, port: u16) -> ResolveFuture;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemHostResolver;

impl HostResolver for SystemHostResolver {
    fn resolve_host(&self, host: &str, port: u16) -> ResolveFuture {
        let host = host.to_string();
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), port)).await?;
            Ok(addrs.map(|addr| addr.ip()).collect())
        })
    }
}

/// Returns true if `ip` is globally routable and not multicast, unwrapping
/// IPv4-mapped IPv6 and well-known NAT64 (64:ff9b::/96) prefixes.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, d] = ip.octets();
    // 0.0.0.0/8 ("this network")
    if a == 0 {
        return false;
    }
    // 10.0.0.0/8 (RFC 1918)
    if a == 10 {
        return false;
    }
    // 100.64.0.0/10 (Shared / CGNAT, RFC 6598)
    if a == 100 && (64..=127).contains(&b) {
        return false;
    }
    // 127.0.0.0/8 (Loopback)
    if a == 127 {
        return false;
    }
    // 169.254.0.0/16 (Link-local)
    if a == 169 && b == 254 {
        return false;
    }
    // 172.16.0.0/12 (RFC 1918)
    if a == 172 && (16..=31).contains(&b) {
        return false;
    }
    // 192.0.0.0/24 (IETF protocol assignments; 192.0.0.9 and .10 are globally reachable)
    if a == 192 && b == 0 && c == 0 && d != 9 && d != 10 {
        return false;
    }
    // 192.0.2.0/24 (TEST-NET-1)
    if a == 192 && b == 0 && c == 2 {
        return false;
    }
    // 192.168.0.0/16 (RFC 1918)
    if a == 192 && b == 168 {
        return false;
    }
    // 198.18.0.0/15 (Benchmarking)
    if a == 198 && (b == 18 || b == 19) {
        return false;
    }
    // 198.51.100.0/24 (TEST-NET-2)
    if a == 198 && b == 51 && c == 100 {
        return false;
    }
    // 203.0.113.0/24 (TEST-NET-3)
    if a == 203 && b == 0 && c == 113 {
        return false;
    }
    // 224.0.0.0/4 (Multicast) and 240.0.0.0/4 (Reserved + 255.255.255.255 broadcast)
    if a >= 224 {
        return false;
    }
    true
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    // IPv4-mapped (::ffff:0:0/96)
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }

    let s = ip.segments();

    // Well-known NAT64 prefix (64:ff9b::/96, RFC 6052)
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
        let v4 = Ipv4Addr::new(
            (s[6] >> 8) as u8,
            (s[6] & 0xff) as u8,
            (s[7] >> 8) as u8,
            (s[7] & 0xff) as u8,
        );
        return is_public_v4(v4);
    }

    // Local-use NAT64 (64:ff9b:1::/48, RFC 8215)
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001 {
        return false;
    }

    // Unspecified (::) and loopback (::1) and deprecated IPv4-compatible (::/96)
    if s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
        return false;
    }

    // Discard-only (100::/64)
    if s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0 {
        return false;
    }

    // Unique local (fc00::/7)
    if (s[0] & 0xfe00) == 0xfc00 {
        return false;
    }

    // Link-local unicast (fe80::/10) and deprecated site-local (fec0::/10)
    if (s[0] & 0xffc0) == 0xfe80 || (s[0] & 0xffc0) == 0xfec0 {
        return false;
    }

    // Multicast (ff00::/8)
    if (s[0] & 0xff00) == 0xff00 {
        return false;
    }

    // Documentation (2001:db8::/32)
    if s[0] == 0x2001 && s[1] == 0x0db8 {
        return false;
    }

    // Teredo (2001::/32), Benchmarking (2001:2::/48), ORCHIDv1/v2, non-global 2001::/23
    if s[0] == 0x2001 && s[1] < 0x0200 {
        // RFC 6890 globally reachable carve-outs inside 2001::/23:
        // 2001:1::1/128, 2001:1::2/128, 2001:3::/32, 2001:4:112::/48, 2001:20::/28, 2001:30::/28
        let global_carveout = (s == [0x2001, 1, 0, 0, 0, 0, 0, 1])
            || (s == [0x2001, 1, 0, 0, 0, 0, 0, 2])
            || s[1] == 0x0003
            || (s[1] == 0x0004 && s[2] == 0x0112)
            || (s[1] & 0xfff0) == 0x0020
            || (s[1] & 0xfff0) == 0x0030;
        if !global_carveout {
            return false;
        }
    }

    // 6to4 (2002::/16) — not considered global in Python ipaddress
    if s[0] == 0x2002 {
        return false;
    }

    // Globally routable IPv6 space is 2000::/3 (plus explicit global ranges above)
    (s[0] & 0xe000) == 0x2000
}

pub fn parse_http_url(address: &str) -> Result<(Url, String, u16), NetError> {
    let trimmed = address.trim();
    // Reject empty-authority URLs like `http:///path` that WHATWG URL parsers normalize to `http://path/`.
    let after_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .or_else(|| {
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("http://") {
                Some(&trimmed[7..])
            } else if lower.starts_with("https://") {
                Some(&trimmed[8..])
            } else {
                None
            }
        })
        .ok_or_else(|| NetError::InvalidUrl(address.to_string()))?;
    if after_scheme.is_empty() || after_scheme.starts_with('/') {
        return Err(NetError::InvalidUrl(address.to_string()));
    }
    let parsed = Url::parse(trimmed).map_err(|_| NetError::InvalidUrl(address.to_string()))?;
    let default_port = match parsed.scheme() {
        "http" => 80,
        "https" => 443,
        _ => return Err(NetError::InvalidUrl(address.to_string())),
    };
    let host = match parsed.host() {
        Some(Host::Domain(d)) if !d.is_empty() => d.to_string(),
        Some(Host::Ipv4(ip)) => ip.to_string(),
        Some(Host::Ipv6(ip)) => ip.to_string(),
        _ => return Err(NetError::InvalidUrl(address.to_string())),
    };
    let port = parsed.port().unwrap_or(default_port);
    Ok((parsed, host, port))
}

/// Resolves `address`, verifies the selected IP satisfies `policy`, and returns
/// the validated `(Url, hostname, pinned SocketAddr)`.
pub async fn resolve_and_check(
    address: &str,
    resolver: &dyn HostResolver,
    policy: &dyn IpPolicy,
) -> Result<(Url, String, SocketAddr), NetError> {
    let (url, host, port) = parse_http_url(address)?;

    let ips = match url.host() {
        Some(Host::Ipv4(v4)) => vec![IpAddr::V4(v4)],
        Some(Host::Ipv6(v6)) => vec![IpAddr::V6(v6)],
        Some(Host::Domain(domain)) => {
            let found = resolver
                .resolve_host(domain, port)
                .await
                .map_err(|_| NetError::ResolveFailed(host.clone()))?;
            if found.is_empty() {
                return Err(NetError::ResolveFailed(host.clone()));
            }
            found
        }
        None => return Err(NetError::InvalidUrl(address.to_string())),
    };

    // Prefer IPv4 over IPv6 (matching upstream: containers often lack an IPv6 route).
    let ip = ips
        .into_iter()
        .min_by_key(|addr| addr.is_ipv6())
        .ok_or_else(|| NetError::ResolveFailed(host.clone()))?;

    if !policy.is_allowed(ip) {
        return Err(NetError::NonPublicAddress(host));
    }

    Ok((url, host, SocketAddr::new(ip, port)))
}

/// A `wreq::dns::Resolve` implementation that returns only a single pre-validated
/// `SocketAddr` for the expected hostname, preventing DNS rebinding.
#[derive(Debug, Clone)]
pub struct PinnedResolver {
    host: Arc<str>,
    addr: SocketAddr,
}

impl PinnedResolver {
    pub fn new(host: impl Into<Arc<str>>, addr: SocketAddr) -> Self {
        Self {
            host: host.into(),
            addr,
        }
    }
}

impl Resolve for PinnedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let matches = name.as_str().eq_ignore_ascii_case(&self.host);
        let addr = self.addr;
        let expected = self.host.clone();
        Box::pin(async move {
            if matches {
                let addrs: Addrs = Box::new(std::iter::once(addr));
                Ok(addrs)
            } else {
                Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "unexpected DNS lookup for {} (pinned to {})",
                        name.as_str(),
                        expected
                    ),
                ))
                    as Box<dyn std::error::Error + Send + Sync>)
            }
        })
    }
}
