//! Ingress primitives for the public surface: rate limiters checked at two
//! points, and trusted-proxy-aware client-IP resolution. Both are small and
//! self-contained — the internal hub's equivalents are not shared.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ops::ControlFlow;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderName};
use eyre::Result;
use ipnetwork::IpNetwork;

use crate::config::ServerConfig;

/// Hard cap on tracked source IPs, so an unauthenticated spray of distinct
/// addresses can't grow the map without bound. An IPv6 client is tracked by
/// its /64 ([`TrustedProxies::limit_key`]), so a spray needs that many
/// networks, not addresses. Once full, a not-yet-seen IP is treated as
/// over-limit — bounding memory without affecting IPs already inside their
/// window.
const MAX_TRACKED_IPS: usize = 100_000;

/// Cap on tracked signed-in users.
///
/// Deliberately far above any real concurrent-user count, because the
/// over-limit-when-full rule is conservative for IPs and hostile for users: an
/// address spraying the map is an attacker, whereas a user who cannot get a key
/// is a paying customer locked out of the product. Every key here has already
/// passed token verification, so filling the map requires that many real
/// accounts — not a spray.
const MAX_TRACKED_USERS: usize = 1_000_000;

struct Buckets<K> {
    hits: HashMap<K, (Instant, u32)>,
    /// Next time an aged-out sweep is allowed. Amortizes the O(n) eviction to at
    /// most once per window rather than on every request when the map is large.
    next_sweep: Instant,
}

/// Fixed-window rate limiter over any key.
///
/// Keyed by IP it is cheap enough to call before the registry lookup or Keycloak
/// verification, so an unauthenticated flood can't burn signature-verifies or
/// agent runs. Keyed by the verified owner it bounds one customer's own usage —
/// which an IP cannot do, because a whole office reaches us from one address.
pub struct RateLimiter<K = IpAddr> {
    max_per_window: u32,
    window: Duration,
    max_tracked: usize,
    inner: Mutex<Buckets<K>>,
}

impl<K: Eq + Hash> RateLimiter<K> {
    /// A limiter keyed by client IP, bounded by [`MAX_TRACKED_IPS`].
    pub fn new(max_per_window: u32, window: Duration) -> Self {
        Self::with_capacity(max_per_window, window, MAX_TRACKED_IPS)
    }

    /// A limiter keyed by verified user, bounded by [`MAX_TRACKED_USERS`].
    pub fn per_user(max_per_window: u32, window: Duration) -> Self {
        Self::with_capacity(max_per_window, window, MAX_TRACKED_USERS)
    }

    fn with_capacity(max_per_window: u32, window: Duration, max_tracked: usize) -> Self {
        Self {
            max_per_window,
            window,
            max_tracked,
            inner: Mutex::new(Buckets {
                hits: HashMap::new(),
                next_sweep: Instant::now() + window,
            }),
        }
    }

    /// Record a hit for `key`; returns `true` while within the window budget,
    /// `false` once it is exceeded (or once the tracked-key cap is reached).
    pub fn check(&self, key: K) -> bool {
        let now = Instant::now();
        let mut b = self.inner.lock().expect("rate-limiter mutex poisoned");
        if now >= b.next_sweep {
            let window = self.window;
            b.hits
                .retain(|_, (seen, _)| now.duration_since(*seen) < window);
            b.next_sweep = now + window;
        }
        if !b.hits.contains_key(&key) && b.hits.len() >= self.max_tracked {
            return false;
        }
        let entry = b.hits.entry(key).or_insert((now, 0));
        if now.duration_since(entry.0) >= self.window {
            *entry = (now, 0);
        }
        entry.1 += 1;
        entry.1 <= self.max_per_window
    }
}

/// Which peers may say who the client is, and how they say it.
///
/// Forwarded addresses are believed only when the socket peer is one of the
/// `[server] trusted_proxies`. A proxy chain appends to `X-Forwarded-For`, so
/// its leftmost entries are whatever the client sent; the header is read right
/// to left and the first hop that is not a trusted proxy is the client. A
/// `client_address_header` (e.g. `CF-Connecting-IP`) is read before it. A
/// forwarded loopback or unspecified address is never believed.
#[derive(Debug, Clone, Default)]
pub struct TrustedProxies {
    networks: Vec<IpNetwork>,
    client_address_header: Option<HeaderName>,
}

impl TrustedProxies {
    /// The forwarding settings of the `[server]` table.
    pub fn from_server(server: &ServerConfig) -> Result<Self> {
        Ok(Self {
            networks: parse_trusted_proxies(&server.trusted_proxies),
            client_address_header: server.client_address_header_name()?,
        })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.networks.iter().any(|net| net.contains(ip))
    }

    /// The address the per-IP limiters key on: the client behind `peer`, with
    /// an IPv6 client widened to its /64, which one client holds whole.
    pub fn limit_key(&self, headers: &HeaderMap, peer: Option<IpAddr>) -> IpAddr {
        match self.client_ip(headers, peer) {
            IpAddr::V6(ip) if !ip.is_loopback() => {
                IpAddr::V6(Ipv6Addr::from(u128::from(ip) & (u128::MAX << 64)))
            }
            ip => ip,
        }
    }

    /// The client behind `peer`, the socket the request arrived on.
    ///
    /// An untrusted peer is the client, whatever its headers say. A trusted
    /// peer's `client_address_header` is taken when it holds one address;
    /// otherwise `X-Forwarded-For` is walked right to left past trusted hops.
    /// A hop that is not an address ends the walk at the nearest hop already
    /// vouched for, and a chain of trusted hops resolves to its leftmost.
    /// Without a peer every request shares the unspecified address.
    fn client_ip(&self, headers: &HeaderMap, peer: Option<IpAddr>) -> IpAddr {
        let peer = peer.map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |peer| {
            peer.to_canonical()
        });
        if !self.contains(peer) {
            return peer;
        }
        self.client_address_header
            .as_ref()
            .and_then(|name| single_address(headers, name))
            .unwrap_or_else(|| self.forwarded_client(headers, peer))
    }

    fn forwarded_client(&self, headers: &HeaderMap, peer: IpAddr) -> IpAddr {
        let walk = headers
            .get_all("x-forwarded-for")
            .iter()
            .rev()
            .flat_map(|line| match line.to_str() {
                Ok(line) => line.split(',').rev().map(parse_address).collect(),
                Err(_) => vec![None],
            })
            .try_fold(peer, |nearest, hop| match hop {
                Some(ip) if self.contains(ip) => ControlFlow::Continue(ip),
                Some(ip) => ControlFlow::Break(ip),
                None => ControlFlow::Break(nearest),
            });
        match walk {
            ControlFlow::Continue(ip) | ControlFlow::Break(ip) => ip,
        }
    }

    /// The hostname a request was addressed to, as the tenant registry keys
    /// it: lowercase, without a port. `X-Forwarded-Host` is honoured only when
    /// the socket peer is a trusted proxy — the same rule as the client
    /// address, so a direct client cannot pick its tenant by header. `None`
    /// when the request names no host at all.
    pub fn request_host(&self, headers: &HeaderMap, peer: Option<IpAddr>) -> Option<String> {
        let forwarded = peer
            .filter(|peer| self.contains(*peer))
            .and_then(|_| headers.get("x-forwarded-host"))
            .and_then(|v| v.to_str().ok())
            // A proxy chain appends; the first entry is the host the client asked for.
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|h| !h.is_empty());
        let raw = forwarded.or_else(|| {
            headers
                .get(axum::http::header::HOST)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|h| !h.is_empty())
        })?;
        let without_port = match raw.strip_prefix('[') {
            // An IPv6 literal keeps its brackets; only a port after them goes.
            Some(_) => raw.find(']').map_or(raw, |end| &raw[..=end]),
            None => raw.rsplit_once(':').map_or(raw, |(host, _port)| host),
        };
        Some(without_port.to_ascii_lowercase())
    }
}

fn single_address(headers: &HeaderMap, name: &HeaderName) -> Option<IpAddr> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (Some(value), None) => value.to_str().ok().and_then(parse_address),
        _ => None,
    }
}

fn parse_address(raw: &str) -> Option<IpAddr> {
    let raw = raw.trim();
    raw.parse::<IpAddr>()
        .or_else(|_| raw.parse::<SocketAddr>().map(|addr| addr.ip()))
        .ok()
        .map(|ip| ip.to_canonical())
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
}

/// The bearer from `Authorization: Bearer …`, falling back to a query-string
/// token (browsers can't set headers on some navigations). Empty ⇒ `None`.
pub fn bearer_token(headers: &HeaderMap, query_token: Option<&str>) -> Option<String> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(str::to_owned)
        .or_else(|| query_token.map(str::to_owned))
        .filter(|t| !t.is_empty())
}

/// The SHA-256 of a bearer token: what a guard keeps and compares, never the
/// token itself.
pub(crate) type TokenDigest = [u8; 32];

pub(crate) fn token_digest(token: &str) -> TokenDigest {
    use sha2::Digest;
    sha2::Sha256::digest(token.as_bytes()).into()
}

/// Whether two digests are equal, in time that does not depend on where
/// they first differ.
pub(crate) fn digests_match(a: &TokenDigest, b: &TokenDigest) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub use workforce_memory::edge_owner::{external_owner, is_customer_owner};

/// Parse the configured trusted-proxy CIDRs, skipping (with a warning) any that
/// don't parse so one typo can't silently disable proxy handling.
fn parse_trusted_proxies(values: &[String]) -> Vec<IpNetwork> {
    values
        .iter()
        .filter_map(|raw| match raw.parse::<IpNetwork>() {
            Ok(net) if net.prefix() == 0 => {
                tracing::warn!(
                    value = %raw,
                    "refusing a /0 trusted_proxy — it would trust every peer's X-Forwarded-For and defeat the rate limiter"
                );
                None
            }
            Ok(IpNetwork::V6(net)) if net.prefix() >= 96 && net.ip().to_ipv4_mapped().is_some() => {
                tracing::warn!(
                    value = %raw,
                    "ignoring a trusted_proxy written as an IPv4-mapped IPv6 network — peers are compared as IPv4, so write it as IPv4"
                );
                None
            }
            Ok(net) => Some(net),
            Err(e) => {
                tracing::warn!(value = %raw, error = %e, "ignoring invalid trusted_proxy CIDR");
                None
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn proxies(networks: &[&str], header: Option<&str>) -> TrustedProxies {
        TrustedProxies {
            networks: parse_trusted_proxies(
                &networks
                    .iter()
                    .map(|net| net.to_string())
                    .collect::<Vec<_>>(),
            ),
            client_address_header: header
                .map(|name| HeaderName::from_bytes(name.as_bytes()).unwrap()),
        }
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| (HeaderName::from_static(name), value.parse().unwrap()))
            .collect()
    }

    fn resolve(proxies: &TrustedProxies, peer: &str, pairs: &[(&'static str, &str)]) -> IpAddr {
        proxies.client_ip(&headers(pairs), Some(ip(peer)))
    }

    #[test]
    fn only_a_key_made_for_a_customer_is_a_customers() {
        assert!(is_customer_owner(&external_owner(
            "https://id.example",
            "sub-1"
        )));
        for other in [
            "ext:cust-9",
            "ext:\u{1f}sub-1",
            "ext:https://id.example\u{1f}",
            "hub:ext:https://id.example\u{1f}sub-1",
            "edge:lessons",
            "6f1c0d2e-9a5b-4c1d-8e7f-0a1b2c3d4e5f",
            "",
        ] {
            assert!(!is_customer_owner(other), "{other:?}");
        }
    }

    #[test]
    fn rate_limiter_allows_up_to_the_budget_then_denies() {
        let rl = RateLimiter::new(2, Duration::from_secs(60));
        let addr = ip("203.0.113.7");
        assert!(rl.check(addr));
        assert!(rl.check(addr));
        assert!(!rl.check(addr), "third hit exceeds the budget of 2");
        // A different IP has its own independent budget.
        assert!(rl.check(ip("203.0.113.8")));
    }

    #[test]
    fn no_trusted_proxies_means_the_peer_is_always_the_client() {
        let proxies = TrustedProxies::default();
        let pairs = [("x-forwarded-for", "203.0.113.7")];
        assert_eq!(resolve(&proxies, "10.0.0.1", &pairs), ip("10.0.0.1"));
    }

    #[test]
    fn an_untrusted_peer_is_the_client_whatever_its_headers_claim() {
        let proxies = proxies(&["10.0.0.0/8"], Some("cf-connecting-ip"));
        let pairs = [
            ("x-forwarded-for", "1.2.3.4, 10.0.0.1"),
            ("cf-connecting-ip", "5.6.7.8"),
        ];
        assert_eq!(
            resolve(&proxies, "198.51.100.5", &pairs),
            ip("198.51.100.5")
        );
    }

    #[test]
    fn a_forged_leftmost_hop_loses_to_the_address_the_proxy_appended() {
        let proxies = proxies(&["172.31.0.0/16"], None);
        let pairs = [("x-forwarded-for", "9.9.9.9, 203.0.113.7")];
        assert_eq!(resolve(&proxies, "172.31.8.9", &pairs), ip("203.0.113.7"));
    }

    #[test]
    fn a_multi_hop_chain_skips_every_trusted_hop_from_the_right() {
        let proxies = proxies(&["10.0.0.0/8", "172.31.0.0/16"], None);
        let pairs = [(
            "x-forwarded-for",
            "9.9.9.9, 203.0.113.7, 172.31.2.2, 10.1.1.1",
        )];
        assert_eq!(resolve(&proxies, "10.0.0.5", &pairs), ip("203.0.113.7"));
    }

    #[test]
    fn repeated_forwarded_lines_are_read_as_one_list_in_order() {
        let proxies = proxies(&["172.31.0.0/16"], None);
        let pairs = [
            ("x-forwarded-for", "9.9.9.9"),
            ("x-forwarded-for", "203.0.113.7, 172.31.2.2"),
        ];
        assert_eq!(resolve(&proxies, "172.31.8.9", &pairs), ip("203.0.113.7"));
        let appended = [
            ("x-forwarded-for", "9.9.9.9"),
            ("x-forwarded-for", "203.0.113.7"),
        ];
        assert_eq!(
            resolve(&proxies, "172.31.8.9", &appended),
            ip("203.0.113.7"),
            "a line a proxy appended is read before the line the client sent"
        );
    }

    #[test]
    fn a_garbled_hop_ends_the_walk_at_the_nearest_vouched_for_address() {
        let proxies = proxies(&["10.0.0.0/8"], None);
        let cases = [
            ("9.9.9.9, not-an-ip", "10.0.0.5"),
            ("9.9.9.9, , 10.2.2.2", "10.2.2.2"),
            ("9.9.9.9,", "10.0.0.5"),
            ("not-an-ip", "10.0.0.5"),
        ];
        for (xff, expected) in cases {
            let pairs = [("x-forwarded-for", xff)];
            assert_eq!(resolve(&proxies, "10.0.0.5", &pairs), ip(expected), "{xff}");
        }
    }

    #[test]
    fn a_line_that_is_not_text_is_a_garbled_hop() {
        let proxies = proxies(&["10.0.0.0/8"], None);
        let mut headers = headers(&[("x-forwarded-for", "9.9.9.9")]);
        headers.append(
            "x-forwarded-for",
            HeaderValue::from_bytes(b"\xff10.2.2.2").unwrap(),
        );
        headers.append("x-forwarded-for", "10.3.3.3".parse().unwrap());
        assert_eq!(
            proxies.client_ip(&headers, Some(ip("10.0.0.5"))),
            ip("10.3.3.3")
        );
    }

    #[test]
    fn a_chain_of_trusted_hops_resolves_to_its_leftmost() {
        let proxies = proxies(&["10.0.0.0/8"], None);
        let pairs = [("x-forwarded-for", "10.9.9.9, 10.1.1.1")];
        assert_eq!(resolve(&proxies, "10.0.0.5", &pairs), ip("10.9.9.9"));
        assert_eq!(resolve(&proxies, "10.0.0.5", &[]), ip("10.0.0.5"));
    }

    #[test]
    fn hops_with_ports_and_mapped_addresses_are_read_as_their_addresses() {
        let proxies = proxies(&["10.0.0.0/8"], None);
        let pairs = [(
            "x-forwarded-for",
            "203.0.113.7:51000, [::ffff:10.1.1.1]:443",
        )];
        assert_eq!(
            resolve(&proxies, "::ffff:10.0.0.5", &pairs),
            ip("203.0.113.7")
        );
        let pairs = [("x-forwarded-for", "[2001:db8::7]:51000")];
        assert_eq!(resolve(&proxies, "10.0.0.5", &pairs), ip("2001:db8::7"));
    }

    #[test]
    fn a_trusted_peers_client_address_header_wins_over_the_forwarded_chain() {
        let proxies = proxies(&["172.31.0.0/16"], Some("CF-Connecting-IP"));
        let pairs = [
            ("x-forwarded-for", "9.9.9.9, 203.0.113.7, 104.16.0.1"),
            ("cf-connecting-ip", " 203.0.113.7 "),
        ];
        assert_eq!(resolve(&proxies, "172.31.8.9", &pairs), ip("203.0.113.7"));
    }

    #[test]
    fn a_missing_repeated_or_garbled_client_address_header_falls_back_to_the_chain() {
        let proxies = proxies(&["172.31.0.0/16"], Some("cf-connecting-ip"));
        let xff = ("x-forwarded-for", "9.9.9.9, 198.51.100.5");
        let cases: [&[(&'static str, &str)]; 4] = [
            &[xff],
            &[
                xff,
                ("cf-connecting-ip", "1.1.1.1"),
                ("cf-connecting-ip", "2.2.2.2"),
            ],
            &[xff, ("cf-connecting-ip", "1.1.1.1, 2.2.2.2")],
            &[xff, ("cf-connecting-ip", "unknown")],
        ];
        for pairs in cases {
            assert_eq!(
                resolve(&proxies, "172.31.8.9", pairs),
                ip("198.51.100.5"),
                "{pairs:?}"
            );
        }
    }

    #[test]
    fn a_forwarded_loopback_or_unspecified_address_is_never_believed() {
        let proxies = proxies(&["10.0.0.0/8"], Some("cf-connecting-ip"));
        for forged in [
            "127.0.0.1",
            "127.8.8.8",
            "::1",
            "::ffff:127.0.0.1",
            "0.0.0.0",
            "::",
        ] {
            let xff = [("x-forwarded-for", forged)];
            assert_eq!(
                resolve(&proxies, "10.0.0.5", &xff),
                ip("10.0.0.5"),
                "{forged}"
            );
            let both = [
                ("x-forwarded-for", "203.0.113.7"),
                ("cf-connecting-ip", forged),
            ];
            assert_eq!(
                resolve(&proxies, "10.0.0.5", &both),
                ip("203.0.113.7"),
                "{forged}"
            );
        }
    }

    #[test]
    fn without_a_peer_every_request_shares_the_unspecified_address() {
        let proxies = proxies(&["10.0.0.0/8"], None);
        let headers = headers(&[("x-forwarded-for", "203.0.113.7")]);
        assert_eq!(
            proxies.limit_key(&headers, None),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        );
    }

    #[test]
    fn an_ipv6_client_is_limited_by_its_slash_64() {
        let proxies = proxies(&["10.0.0.0/8"], Some("cf-connecting-ip"));
        let key = |client: &str| {
            proxies.limit_key(
                &headers(&[("cf-connecting-ip", client)]),
                Some(ip("10.0.0.5")),
            )
        };
        assert_eq!(key("2001:db8:1:2:aaaa::1"), ip("2001:db8:1:2::"));
        assert_eq!(key("2001:db8:1:2:bbbb::9"), key("2001:db8:1:2:aaaa::1"));
        assert_ne!(key("2001:db8:1:3::1"), key("2001:db8:1:2::1"));
        assert_eq!(key("::ffff:203.0.113.7"), ip("203.0.113.7"));
        assert_eq!(
            proxies.limit_key(&HeaderMap::new(), Some(ip("2001:db8::7"))),
            ip("2001:db8::")
        );
        assert!(proxies
            .limit_key(&HeaderMap::new(), Some(ip("::1")))
            .is_loopback());
    }

    #[test]
    fn one_slash_64_shares_a_bucket_and_fills_one_tracked_slot() {
        let limiter = RateLimiter::with_capacity(1, Duration::from_secs(60), 1);
        let key =
            |peer: &str| TrustedProxies::default().limit_key(&HeaderMap::new(), Some(ip(peer)));
        assert!(limiter.check(key("2001:db8:1:2::1")));
        assert!(
            !limiter.check(key("2001:db8:1:2:ffff::9")),
            "a second address in the same /64 spends the same budget"
        );
        assert!(
            !limiter.check(key("2001:db8:1:3::1")),
            "another /64 needs a tracked slot of its own"
        );
    }

    #[test]
    fn a_mapped_peer_is_trusted_as_the_ipv4_address_it_carries() {
        let proxies = proxies(&["10.0.0.0/8"], None);
        let pairs = [
            ("x-forwarded-for", "203.0.113.7"),
            ("x-forwarded-host", "acme.example.com"),
        ];
        let peer = Some(ip("::ffff:10.0.0.5"));
        assert_eq!(proxies.limit_key(&headers(&pairs), peer), ip("203.0.113.7"));
        assert_eq!(
            proxies.request_host(&headers(&pairs), peer).as_deref(),
            Some("acme.example.com")
        );
    }

    #[test]
    fn a_slash_0_or_mapped_or_garbled_trusted_proxy_is_skipped() {
        let proxies = proxies(
            &[
                "0.0.0.0/0",
                "::/0",
                "::ffff:10.0.0.0/104",
                "::ffff:0.0.0.0/96",
                "not-a-cidr",
                "172.31.0.0/16",
                "10.0.0.7",
            ],
            None,
        );
        assert_eq!(
            proxies.networks,
            vec![
                "172.31.0.0/16".parse::<IpNetwork>().unwrap(),
                "10.0.0.7".parse().unwrap()
            ]
        );
    }

    #[test]
    fn request_host_is_lowercase_without_a_port() {
        let proxies = proxies(&["10.0.0.0/8"], None);
        let host = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("host", value.parse().unwrap());
            proxies.request_host(&headers, Some(ip("203.0.113.9")))
        };
        assert_eq!(
            host("Acme.Marrilo.com:443").as_deref(),
            Some("acme.marrilo.com")
        );
        assert_eq!(
            host("acme.marrilo.com").as_deref(),
            Some("acme.marrilo.com")
        );
        assert_eq!(host("[::1]:8080").as_deref(), Some("[::1]"));
        assert_eq!(host("   ").as_deref(), None);
        assert_eq!(
            proxies.request_host(&HeaderMap::new(), Some(ip("203.0.113.9"))),
            None,
            "no host header, no host"
        );
    }

    #[test]
    fn forwarded_host_is_honoured_only_from_a_trusted_proxy() {
        let proxies = proxies(&["10.0.0.0/8"], None);
        let mut headers = HeaderMap::new();
        headers.insert("host", "edge.internal:8080".parse().unwrap());
        headers.insert(
            "x-forwarded-host",
            "Acme.Marrilo.com, edge.internal".parse().unwrap(),
        );
        assert_eq!(
            proxies
                .request_host(&headers, Some(ip("10.0.0.5")))
                .as_deref(),
            Some("acme.marrilo.com"),
            "behind the proxy, the client's host is the first forwarded entry"
        );
        assert_eq!(
            proxies
                .request_host(&headers, Some(ip("203.0.113.9")))
                .as_deref(),
            Some("edge.internal"),
            "a direct client cannot pick its tenant by header"
        );
    }
}

#[cfg(test)]
mod rate_limit_tests {
    use super::*;

    #[test]
    fn a_user_key_gets_its_own_budget() {
        let limiter = RateLimiter::per_user(2, Duration::from_secs(60));
        assert!(limiter.check("alice".to_string()));
        assert!(limiter.check("alice".to_string()));
        assert!(
            !limiter.check("alice".to_string()),
            "alice is over her budget"
        );
        assert!(
            limiter.check("bob".to_string()),
            "bob must not be throttled by alice — that is the whole point of \
             keying on the user rather than a shared office address"
        );
    }

    #[test]
    fn the_ip_tier_still_bounds_what_it_tracks() {
        let limiter: RateLimiter<IpAddr> = RateLimiter::new(1, Duration::from_secs(60));
        let ip: IpAddr = "203.0.113.1".parse().unwrap();
        assert!(limiter.check(ip));
        assert!(!limiter.check(ip));
    }
}
