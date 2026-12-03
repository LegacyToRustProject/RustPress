//! Client IP resolution with a trusted-proxy allowlist.
//!
//! `X-Forwarded-For` and `X-Real-IP` are plain request headers: any client can
//! send them. They are only meaningful when the request reached us through a
//! reverse proxy we operate, which overwrites or appends to them. Trusting them
//! unconditionally lets an attacker pick a fresh "client IP" per request and
//! walk around per-IP rate limiting and login lockout.
//!
//! The rule implemented here:
//!
//! 1. Start from the TCP peer address.
//! 2. If the peer is not a trusted proxy, that is the client. Headers are ignored.
//! 3. If the peer is a trusted proxy, walk `X-Forwarded-For` from right to left
//!    (the rightmost entry was appended by the proxy closest to us) and return
//!    the first address that is not itself a trusted proxy.
//! 4. If that yields nothing, use `X-Real-IP`; failing that, the peer.
//!
//! Trusted proxies come from the `TRUSTED_PROXIES` environment variable, a
//! comma-separated list of IPs or CIDR ranges. When unset, only loopback is
//! trusted (a reverse proxy on the same host). Set it to an empty string to
//! trust nothing.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use axum::{
    extract::{ConnectInfo, Request, State},
    http::HeaderMap,
    middleware::Next,
    response::Response,
};

/// The resolved client IP for a request, stored in request extensions by
/// [`resolve_client_ip`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientIp(pub IpAddr);

/// An IP network in CIDR form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IpNet {
    addr: IpAddr,
    prefix: u8,
}

impl IpNet {
    /// Parse `"10.0.0.0/8"`, `"fd00::/8"`, or a bare address (a /32 or /128).
    fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let (addr_part, prefix_part) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (s, None),
        };
        let addr = canonical(addr_part.trim().parse().ok()?);
        let max = match addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        let prefix = match prefix_part {
            Some(p) => p.trim().parse::<u8>().ok().filter(|p| *p <= max)?,
            None => max,
        };
        Some(Self { addr, prefix })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, canonical(ip)) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

/// Map IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to plain IPv4, so a peer
/// seen through a dual-stack listener compares equal to its IPv4 form.
fn canonical(ip: IpAddr) -> IpAddr {
    ip.to_canonical()
}

/// The set of proxy addresses whose forwarding headers we believe.
#[derive(Clone, Debug, Default)]
pub struct TrustedProxies {
    nets: Vec<IpNet>,
}

impl TrustedProxies {
    /// Trust nothing: forwarding headers are always ignored.
    pub fn none() -> Self {
        Self::default()
    }

    /// Trust only loopback (`127.0.0.0/8` and `::1`).
    pub fn loopback() -> Self {
        Self {
            nets: vec![
                IpNet {
                    addr: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 0)),
                    prefix: 8,
                },
                IpNet {
                    addr: IpAddr::V6(Ipv6Addr::LOCALHOST),
                    prefix: 128,
                },
            ],
        }
    }

    /// Parse a comma-separated list of IPs / CIDR ranges.
    ///
    /// Entries that do not parse are skipped with a warning rather than
    /// widening trust.
    pub fn parse(list: &str) -> Self {
        let mut nets = Vec::new();
        for entry in list.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            match IpNet::parse(entry) {
                Some(net) => nets.push(net),
                None => tracing::warn!(entry, "ignoring invalid TRUSTED_PROXIES entry"),
            }
        }
        Self { nets }
    }

    /// Read `TRUSTED_PROXIES`. Unset means loopback only; an empty value means
    /// no proxy is trusted.
    pub fn from_env() -> Self {
        match std::env::var("TRUSTED_PROXIES") {
            Ok(list) => Self::parse(&list),
            Err(_) => Self::loopback(),
        }
    }

    pub fn is_trusted(&self, ip: IpAddr) -> bool {
        self.nets.iter().any(|net| net.contains(ip))
    }

    /// Resolve the client IP for a connection from `peer` carrying `headers`.
    pub fn resolve(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        let peer = canonical(peer);
        if !self.is_trusted(peer) {
            return peer;
        }

        // A request may carry several X-Forwarded-For headers; together they
        // form one list, in order.
        let forwarded = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(str::trim)
            .collect::<Vec<_>>();

        for entry in forwarded.iter().rev() {
            match entry.parse::<IpAddr>() {
                Ok(ip) => {
                    let ip = canonical(ip);
                    if !self.is_trusted(ip) {
                        return ip;
                    }
                }
                // An entry we cannot parse breaks the chain of custody:
                // everything to its left is unverifiable.
                Err(_) => return peer,
            }
        }

        headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<IpAddr>().ok())
            .map(canonical)
            .unwrap_or(peer)
    }
}

/// Middleware: resolve the client IP once per request and store it as a
/// [`ClientIp`] extension for later middleware and handlers.
///
/// Requires the server to be started with
/// `into_make_service_with_connect_info::<SocketAddr>()`. If the peer address
/// is unavailable no extension is inserted.
pub async fn resolve_client_ip(
    State(trusted): State<Arc<TrustedProxies>>,
    mut request: Request,
    next: Next,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());

    if let Some(peer) = peer {
        let ip = trusted.resolve(peer, request.headers());
        request.extensions_mut().insert(ClientIp(ip));
    }

    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (name, value) in pairs {
            h.append(*name, value.parse().unwrap());
        }
        h
    }

    #[test]
    fn untrusted_peer_ignores_forwarding_headers() {
        let trusted = TrustedProxies::loopback();
        let h = headers(&[("x-forwarded-for", "1.2.3.4"), ("x-real-ip", "5.6.7.8")]);
        assert_eq!(trusted.resolve(ip("203.0.113.9"), &h), ip("203.0.113.9"));
    }

    #[test]
    fn spoofed_header_cannot_change_identity_of_direct_client() {
        let trusted = TrustedProxies::loopback();
        let peer = ip("198.51.100.7");
        let a = trusted.resolve(peer, &headers(&[("x-forwarded-for", "10.0.0.1")]));
        let b = trusted.resolve(peer, &headers(&[("x-forwarded-for", "10.0.0.2")]));
        assert_eq!(a, b);
        assert_eq!(a, peer);
    }

    #[test]
    fn trusted_peer_uses_forwarded_for() {
        let trusted = TrustedProxies::loopback();
        let h = headers(&[("x-forwarded-for", "203.0.113.50")]);
        assert_eq!(trusted.resolve(ip("127.0.0.1"), &h), ip("203.0.113.50"));
    }

    #[test]
    fn rightmost_untrusted_entry_wins_over_client_supplied_prefix() {
        // The client sent "X-Forwarded-For: 1.1.1.1"; our proxy appended the
        // address it actually saw. Only the appended entry is trustworthy.
        let trusted = TrustedProxies::loopback();
        let h = headers(&[("x-forwarded-for", "1.1.1.1, 203.0.113.50")]);
        assert_eq!(trusted.resolve(ip("127.0.0.1"), &h), ip("203.0.113.50"));
    }

    #[test]
    fn trusted_hops_in_chain_are_skipped() {
        let trusted = TrustedProxies::parse("127.0.0.1, 10.0.0.0/8");
        let h = headers(&[("x-forwarded-for", "203.0.113.50, 10.1.2.3")]);
        assert_eq!(trusted.resolve(ip("127.0.0.1"), &h), ip("203.0.113.50"));
    }

    #[test]
    fn multiple_forwarded_for_headers_are_one_list() {
        let trusted = TrustedProxies::loopback();
        let h = headers(&[
            ("x-forwarded-for", "1.1.1.1"),
            ("x-forwarded-for", "203.0.113.50"),
        ]);
        assert_eq!(trusted.resolve(ip("127.0.0.1"), &h), ip("203.0.113.50"));
    }

    #[test]
    fn unparseable_entry_falls_back_to_peer() {
        let trusted = TrustedProxies::loopback();
        let h = headers(&[("x-forwarded-for", "203.0.113.50, garbage")]);
        assert_eq!(trusted.resolve(ip("127.0.0.1"), &h), ip("127.0.0.1"));
    }

    #[test]
    fn trusted_peer_falls_back_to_real_ip_then_peer() {
        let trusted = TrustedProxies::loopback();
        let h = headers(&[("x-real-ip", "198.51.100.1")]);
        assert_eq!(trusted.resolve(ip("127.0.0.1"), &h), ip("198.51.100.1"));
        assert_eq!(
            trusted.resolve(ip("127.0.0.1"), &HeaderMap::new()),
            ip("127.0.0.1")
        );
    }

    #[test]
    fn none_trusts_nothing_even_loopback() {
        let trusted = TrustedProxies::parse("");
        let h = headers(&[("x-forwarded-for", "203.0.113.50")]);
        assert_eq!(trusted.resolve(ip("127.0.0.1"), &h), ip("127.0.0.1"));
        assert!(!TrustedProxies::none().is_trusted(ip("::1")));
    }

    #[test]
    fn ipv4_mapped_ipv6_peer_matches_ipv4_rule() {
        let trusted = TrustedProxies::loopback();
        let h = headers(&[("x-forwarded-for", "203.0.113.50")]);
        assert_eq!(
            trusted.resolve(ip("::ffff:127.0.0.1"), &h),
            ip("203.0.113.50")
        );
    }

    #[test]
    fn cidr_matching() {
        let trusted = TrustedProxies::parse("10.0.0.0/8, 192.168.1.10, fd00::/8, 0.0.0.0/0");
        assert!(trusted.is_trusted(ip("10.255.0.1")));
        assert!(trusted.is_trusted(ip("192.168.1.10")));
        assert!(trusted.is_trusted(ip("fd12::1")));
        // 0.0.0.0/0 covers all IPv4 but no IPv6
        assert!(trusted.is_trusted(ip("8.8.8.8")));
        assert!(!trusted.is_trusted(ip("2001:db8::1")));

        let narrow = TrustedProxies::parse("192.168.1.10");
        assert!(!narrow.is_trusted(ip("192.168.1.11")));
    }

    #[test]
    fn invalid_entries_do_not_widen_trust() {
        let trusted = TrustedProxies::parse("not-an-ip, 10.0.0.0/33, 10.0.0.1");
        assert!(trusted.is_trusted(ip("10.0.0.1")));
        assert!(!trusted.is_trusted(ip("10.0.0.2")));
    }

    /// End-to-end over a real socket: the middleware must see the TCP peer via
    /// `ConnectInfo` and apply the trust rule to request headers.
    async fn client_ip_seen_by_handler(trusted: TrustedProxies, forwarded_for: &str) -> String {
        use axum::{routing::get, Extension, Router};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let app = Router::new()
            .route(
                "/",
                get(|Extension(ip): Extension<ClientIp>| async move { ip.0.to_string() }),
            )
            .layer(axum::middleware::from_fn_with_state(
                Arc::new(trusted),
                resolve_client_ip,
            ));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "GET / HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: {forwarded_for}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "response: {response}");
        response
            .rsplit("\r\n\r\n")
            .next()
            .unwrap()
            .trim()
            .to_string()
    }

    #[tokio::test]
    async fn served_request_ignores_spoofed_header_from_untrusted_peer() {
        // The test client connects from 127.0.0.1; with no trusted proxies its
        // X-Forwarded-For must be ignored.
        let seen = client_ip_seen_by_handler(TrustedProxies::none(), "203.0.113.50").await;
        assert_eq!(seen, "127.0.0.1");
    }

    #[tokio::test]
    async fn served_request_honours_header_from_trusted_peer() {
        let seen = client_ip_seen_by_handler(TrustedProxies::loopback(), "203.0.113.50").await;
        assert_eq!(seen, "203.0.113.50");
    }
}
