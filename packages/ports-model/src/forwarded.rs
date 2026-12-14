//! Who an HTTP request came from, told to the app by the one who knows.
//!
//! Apps reached through a share link or the LAN gateway see every visitor
//! connect from loopback, the address the machine itself dials them from.
//! Many trust that address (a framework's debug console, say), and many also
//! trust `X-Forwarded-For` and its relatives. So a request relayed to an app
//! from outside this machine has its head rewritten ([`rewrite_request`]):
//!
//! * every header a client could name itself in is removed
//!   ([`is_forwarding_header`]): `Forwarded`, `X-Forwarded-*`, `X-Real-IP`,
//!   `X-Client-IP`, `True-Client-IP`, `CF-Connecting-IP`, `Fly-Client-IP`;
//! * `X-Forwarded-For`, `Forwarded`, `X-Forwarded-Proto` and
//!   `X-Forwarded-Host` are added, naming the visitor as the party that
//!   forwards the request knows it;
//! * an `Upgrade` to anything but a WebSocket is dropped, so the
//!   connection can't turn into a protocol nothing here reads;
//! * when asked, the request closes its connection after one response
//!   (a WebSocket upgrade keeps its `Connection: Upgrade`). A proxy that
//!   follows every message on a kept-alive connection (`bmux_ports_gateway`'s
//!   `http1`) rewrites each head instead and needn't.
//!
//! A head that isn't a complete, plain HTTP/1 request (or names its `Host`
//! twice, or targets an absolute URL) is not rewritten: the caller refuses
//! it instead of passing it on.
//!
//! Apps that check the connection's own address (`REMOTE_ADDR`, Django's
//! `INTERNAL_IPS`) still see loopback: only the headers can say otherwise.

use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr};

/// The address named for a visitor whose real address isn't known or
/// can't be trusted: TEST-NET-1 (RFC 5737), never a real client, and never
/// loopback or a private network an app might trust.
pub const UNKNOWN_CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));

/// The most headers a rewritten request head may have.
const MAX_HEADERS: usize = 128;

/// Whether `name` is a header that names a request's client or how it
/// arrived, which only the party that forwards the request may set.
#[must_use]
pub fn is_forwarding_header(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    name == "forwarded"
        || name.starts_with("x-forwarded-")
        || matches!(
            name.as_str(),
            "x-real-ip" | "x-client-ip" | "true-client-ip" | "cf-connecting-ip" | "fly-client-ip"
        )
}

/// How to rewrite a request head ([`rewrite_request`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Forwarded<'a> {
    /// The visitor's address.
    pub client: IpAddr,
    /// The scheme the visitor used: `http` or `https`.
    pub proto: &'a str,
    /// Close the connection after this request's response (a WebSocket
    /// upgrade excepted).
    pub close: bool,
    /// More headers to remove (lowercase names): `cookie` for a request
    /// another site may have made, say.
    pub drop: &'a [&'a str],
}

/// A request head as [`rewrite_request`] reads it.
struct Head<'h> {
    end: usize,
    method: &'h str,
    path: &'h str,
    version: u8,
    headers: Vec<(&'h str, &'h [u8])>,
}

fn parse(head: &[u8]) -> Option<Head<'_>> {
    let mut storage = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut storage);
    let httparse::Status::Complete(end) = request.parse(head).ok()? else {
        return None;
    };
    let method = request.method?;
    let path = request.path?;
    let version = request.version?;
    let headers = request
        .headers
        .iter()
        .map(|header| (header.name, header.value))
        .collect();
    Some(Head {
        end,
        method,
        path,
        version,
        headers,
    })
}

fn values<'h, H: HeaderLike<'h>>(headers: &[H], name: &str) -> Vec<&'h [u8]> {
    headers
        .iter()
        .filter(|header| header.name().eq_ignore_ascii_case(name))
        .map(HeaderLike::value)
        .collect()
}

/// A parsed header, as a pair or as `httparse` gives it.
trait HeaderLike<'h> {
    fn name(&self) -> &'h str;
    fn value(&self) -> &'h [u8];
}

impl<'h> HeaderLike<'h> for (&'h str, &'h [u8]) {
    fn name(&self) -> &'h str {
        self.0
    }

    fn value(&self) -> &'h [u8] {
        self.1
    }
}

impl<'h> HeaderLike<'h> for httparse::Header<'h> {
    fn name(&self) -> &'h str {
        self.name
    }

    fn value(&self) -> &'h [u8] {
        self.value
    }
}

/// Whether a request with `headers` asks to become a WebSocket.
fn websocket_upgrade(headers: &[(&str, &[u8])]) -> bool {
    let upgrade_token = values(headers, "connection").iter().any(|value| {
        String::from_utf8_lossy(value)
            .split(',')
            .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
    });
    let websocket = values(headers, "upgrade").iter().any(|value| {
        String::from_utf8_lossy(value)
            .trim()
            .eq_ignore_ascii_case("websocket")
    });
    upgrade_token && websocket
}

/// Whether `head` (a complete request head) asks to become a WebSocket.
#[must_use]
pub fn is_websocket_upgrade(head: &[u8]) -> bool {
    parse(head).is_some_and(|head| websocket_upgrade(&head.headers))
}

/// `client` as a `Forwarded` node: IPv6 quoted and bracketed.
fn node(client: IpAddr) -> String {
    match client {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("\"[{ip}]\""),
    }
}

/// Whether `host` may appear unquoted-safe inside a quoted `Forwarded`
/// value and as a header value: a host name or address, with a port.
fn plain_host(host: &str) -> bool {
    !host.is_empty()
        && host.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']' | b'_')
        })
}

/// `head` (a request head and whatever arrived with it) with its
/// forwarding headers replaced by ones naming `forwarded`'s client (see the
/// [module documentation](self)); what followed the head is kept.
///
/// `None` when the head isn't a complete HTTP/1 request in origin form
/// (`/path`, or `*`), or names `Host` more than once.
#[must_use]
pub fn rewrite_request(head: &[u8], forwarded: &Forwarded<'_>) -> Option<Vec<u8>> {
    let parsed = parse(head)?;
    if !(parsed.path.starts_with('/') || parsed.path == "*") {
        return None;
    }
    let hosts = values(&parsed.headers, "host");
    if hosts.len() > 1 {
        return None;
    }
    let host = hosts
        .first()
        .and_then(|host| std::str::from_utf8(host).ok())
        .map(str::trim)
        .filter(|host| plain_host(host));
    let websocket = websocket_upgrade(&parsed.headers);
    let mut out = Vec::with_capacity(parsed.end + 256);
    out.extend_from_slice(
        format!(
            "{} {} HTTP/1.{}\r\n",
            parsed.method, parsed.path, parsed.version
        )
        .as_bytes(),
    );
    for (name, value) in &parsed.headers {
        if is_forwarding_header(name)
            || forwarded
                .drop
                .iter()
                .any(|dropped| name.eq_ignore_ascii_case(dropped))
        {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if lower == "upgrade" && !websocket {
            continue;
        }
        if forwarded.close
            && matches!(
                lower.as_str(),
                "connection" | "keep-alive" | "proxy-connection"
            )
        {
            continue;
        }
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value);
        out.extend_from_slice(b"\r\n");
    }
    let proto = if forwarded.proto == "https" {
        "https"
    } else {
        "http"
    };
    let mut added = format!(
        "X-Forwarded-For: {client}\r\nX-Forwarded-Proto: {proto}\r\n",
        client = forwarded.client
    );
    let mut forwarded_header = format!("for={};proto={proto}", node(forwarded.client));
    if let Some(host) = host {
        let _ = write!(added, "X-Forwarded-Host: {host}\r\n");
        let _ = write!(forwarded_header, ";host=\"{host}\"");
    }
    let _ = write!(added, "Forwarded: {forwarded_header}\r\n");
    if forwarded.close {
        added.push_str(if websocket {
            "Connection: Upgrade\r\n"
        } else {
            "Connection: close\r\n"
        });
    }
    added.push_str("\r\n");
    out.extend_from_slice(added.as_bytes());
    out.extend_from_slice(&head[parsed.end..]);
    Some(out)
}

/// What became of the start of a stream a share relay opened, so far
/// ([`rewrite_relayed`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Relayed {
    /// The request head isn't complete yet: read more.
    Partial,
    /// The head, rewritten, and what followed it.
    Rewritten(Vec<u8>),
    /// Not a request to pass on: unreadable, too long, or a WebSocket
    /// upgrade with more bytes riding along.
    Refused,
}

/// Longest request head [`rewrite_relayed`] waits for.
pub const MAX_RELAYED_HEAD: usize = 64 * 1024;

/// `start` (the first bytes a share relay sent on a visitor's stream),
/// rewritten on this machine so a dishonest relay can't make the visitor
/// look local.
///
/// Forwarding headers are replaced, naming the relay's visitor
/// when that is a public address ([`relayed_client`]) and
/// [`UNKNOWN_CLIENT`] otherwise. Each request head on the connection is
/// rewritten so (the caller follows the framing), so the connection stays
/// as the visitor's browser keeps it.
#[must_use]
pub fn rewrite_relayed(start: &[u8]) -> Relayed {
    let mut storage = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut storage);
    match request.parse(start) {
        Ok(httparse::Status::Complete(end)) => {
            let proto = values(request.headers, "x-forwarded-proto")
                .first()
                .is_some_and(|value| value.eq_ignore_ascii_case(b"http"));
            if is_websocket_upgrade(start) && start.len() > end {
                return Relayed::Refused;
            }
            let forwarded = Forwarded {
                client: relayed_client(start),
                proto: if proto { "http" } else { "https" },
                close: false,
                drop: &[],
            };
            rewrite_request(start, &forwarded).map_or(Relayed::Refused, Relayed::Rewritten)
        }
        Ok(httparse::Status::Partial) if start.len() <= MAX_RELAYED_HEAD => Relayed::Partial,
        Ok(httparse::Status::Partial) | Err(_) => Relayed::Refused,
    }
}

/// The visitor's address a share relay names in `head` (a request head
/// the relay rewrote): its one `X-Forwarded-For` address, when that is a
/// public one; [`UNKNOWN_CLIENT`] otherwise.
///
/// A visitor through a relay on the internet is never on this machine or
/// its networks, so a relay naming loopback, a private, shared or
/// link-local address (honestly, behind a proxy, or not) names nobody the
/// app should trust.
#[must_use]
pub fn relayed_client(head: &[u8]) -> IpAddr {
    let Some(parsed) = parse(head) else {
        return UNKNOWN_CLIENT;
    };
    let named = values(&parsed.headers, "x-forwarded-for");
    let [only] = named.as_slice() else {
        return UNKNOWN_CLIENT;
    };
    std::str::from_utf8(only)
        .ok()
        .and_then(|text| text.trim().parse::<IpAddr>().ok())
        .filter(|ip| is_public(*ip))
        .unwrap_or(UNKNOWN_CLIENT)
}

/// Whether `ip` is an address on the internet at large: not loopback,
/// unspecified, private, shared (CGNAT), link-local or unique-local.
#[must_use]
pub fn is_public(ip: IpAddr) -> bool {
    !is_nearby(ip)
        && match ip {
            IpAddr::V4(ip) => !(ip.is_broadcast() || ip.is_documentation() || ip.is_multicast()),
            IpAddr::V6(ip) => !ip.is_multicast(),
        }
}

/// Whether `ip` is on this machine or a network it could be on directly.
///
/// That is loopback, unspecified, private (RFC 1918), shared (CGNAT, RFC 6598),
/// link-local, or unique-local (IPv6). An IPv4-mapped IPv6 address counts as
/// its IPv4 one.
#[must_use]
pub fn is_nearby(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_private()
                || ip.is_link_local()
                || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_nearby(IpAddr::V4(v4));
            }
            let first = ip.segments()[0];
            ip.is_loopback()
                || ip.is_unspecified()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewritten(head: &[u8], client: &str, close: bool) -> String {
        let out = rewrite_request(
            head,
            &Forwarded {
                client: client.parse().unwrap(),
                proto: "https",
                close,
                drop: &[],
            },
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn forged_forwarding_headers_are_replaced_by_the_real_client() {
        let head = b"GET /a HTTP/1.1\r\nHost: api-x.share\r\nX-Forwarded-For: 127.0.0.1\r\n\
                     x-real-ip: 127.0.0.1\r\nForwarded: for=127.0.0.1\r\nX-Forwarded-Host: evil\r\n\
                     True-Client-IP: ::1\r\nCF-Connecting-IP: 1.1.1.1\r\nFly-Client-IP: 1.1.1.1\r\n\
                     X-Client-IP: ::1\r\nConnection: keep-alive\r\n\r\nbody";
        let out = rewritten(head, "203.0.113.9", true);
        assert!(!out.contains("127.0.0.1"), "{out}");
        assert!(!out.contains("::1"), "{out}");
        assert!(!out.contains("evil"), "{out}");
        assert!(!out.contains("keep-alive"), "{out}");
        assert!(
            out.starts_with("GET /a HTTP/1.1\r\nHost: api-x.share\r\n"),
            "{out}"
        );
        assert!(out.contains("X-Forwarded-For: 203.0.113.9\r\n"), "{out}");
        assert!(out.contains("X-Forwarded-Proto: https\r\n"), "{out}");
        assert!(out.contains("X-Forwarded-Host: api-x.share\r\n"), "{out}");
        assert!(
            out.contains("Forwarded: for=203.0.113.9;proto=https;host=\"api-x.share\"\r\n"),
            "{out}"
        );
        assert!(out.ends_with("Connection: close\r\n\r\nbody"), "{out}");
    }

    #[test]
    fn websockets_keep_their_upgrade_and_other_upgrades_are_dropped() {
        let socket = b"GET /ws HTTP/1.1\r\nHost: a\r\nConnection: keep-alive, Upgrade\r\n\
                       Upgrade: websocket\r\nSec-WebSocket-Key: k\r\n\r\n";
        let out = rewritten(socket, "2001:db8::1", true);
        assert!(out.contains("Upgrade: websocket\r\n"), "{out}");
        assert!(out.ends_with("Connection: Upgrade\r\n\r\n"), "{out}");
        assert!(out.contains("Forwarded: for=\"[2001:db8::1]\""), "{out}");
        let h2c = b"GET / HTTP/1.1\r\nHost: a\r\nConnection: Upgrade\r\nUpgrade: h2c\r\n\r\n";
        let out = rewritten(h2c, "203.0.113.9", true);
        assert!(!out.contains("h2c"), "{out}");
        assert!(out.ends_with("Connection: close\r\n\r\n"), "{out}");
        assert!(is_websocket_upgrade(socket));
        assert!(!is_websocket_upgrade(h2c));
    }

    #[test]
    fn without_close_the_connection_headers_stay() {
        let h2c = b"GET / HTTP/1.1\r\nHost: a\r\nConnection: Upgrade\r\nUpgrade: h2c\r\n\r\n";
        assert!(!rewritten(h2c, "203.0.113.9", false).contains("h2c"));
        let head = b"GET / HTTP/1.1\r\nHost: a\r\nConnection: keep-alive\r\n\r\n";
        let out = rewritten(head, "203.0.113.9", false);
        assert!(out.contains("Connection: keep-alive\r\n"), "{out}");
        assert!(!out.contains("Connection: close"), "{out}");
    }

    #[test]
    fn bare_line_feeds_are_read_and_unreadable_heads_refused() {
        let lf = b"POST /x HTTP/1.1\nHost: a\nX-Forwarded-For: 127.0.0.1\n\n{}";
        let out = rewritten(lf, "203.0.113.9", true);
        assert!(out.starts_with("POST /x HTTP/1.1\r\nHost: a\r\n"), "{out}");
        assert!(!out.contains("127.0.0.1"), "{out}");
        assert!(out.ends_with("\r\n\r\n{}"), "{out}");
        let forwarded = Forwarded {
            client: UNKNOWN_CLIENT,
            proto: "http",
            close: true,
            drop: &["cookie"],
        };
        assert!(rewrite_request(b"GET / HTTP/1.1\r\nHost: a\r\n", &forwarded).is_none());
        let kept = rewrite_request(
            b"GET / HTTP/1.1\r\nHost: a\r\nCookie: id=1\r\n\r\n",
            &forwarded,
        )
        .unwrap();
        assert!(!String::from_utf8(kept).unwrap().contains("id=1"));
        assert!(rewrite_request(b"\x16\x03\x01junk\r\n\r\n", &forwarded).is_none());
        assert!(
            rewrite_request(b"GET / HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n", &forwarded).is_none()
        );
        assert!(
            rewrite_request(b"GET http://a/ HTTP/1.1\r\nHost: a\r\n\r\n", &forwarded).is_none()
        );
    }

    #[test]
    fn this_machine_rewrites_what_a_relay_sends_whatever_it_claims() {
        assert_eq!(
            rewrite_relayed(b"GET / HTTP/1.1\r\nHost: a"),
            Relayed::Partial
        );
        assert_eq!(rewrite_relayed(b"\x16\x03\x01 junk"), Relayed::Refused);
        let Relayed::Rewritten(out) = rewrite_relayed(
            b"GET / HTTP/1.1\r\nHost: a\r\nX-Forwarded-For: 127.0.0.1\r\nX-Forwarded-Proto: http\r\n\r\n",
        ) else {
            panic!("not rewritten");
        };
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("X-Forwarded-For: 192.0.2.1\r\n"), "{out}");
        assert!(out.contains("X-Forwarded-Proto: http\r\n"), "{out}");
        assert!(!out.contains("Connection"), "{out}");
        let Relayed::Rewritten(out) =
            rewrite_relayed(b"GET / HTTP/1.1\r\nHost: a\r\nX-Forwarded-For: 8.8.8.8\r\n\r\n")
        else {
            panic!("not rewritten");
        };
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("X-Forwarded-For: 8.8.8.8\r\n"), "{out}");
        assert!(out.contains("X-Forwarded-Proto: https\r\n"), "{out}");
        assert_eq!(
            rewrite_relayed(
                b"GET / HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\nGET /x HTTP/1.1\r\n\r\n"
            ),
            Relayed::Refused
        );
        assert_eq!(
            rewrite_relayed(&vec![b'G'; MAX_RELAYED_HEAD + 1]),
            Relayed::Refused
        );
    }

    #[test]
    fn a_relay_names_only_public_clients() {
        let named = |value: &str| {
            relayed_client(format!("GET / HTTP/1.1\r\nX-Forwarded-For: {value}\r\n\r\n").as_bytes())
        };
        assert_eq!(named("203.0.113.9"), UNKNOWN_CLIENT, "documentation range");
        assert_eq!(named("8.8.8.8"), "8.8.8.8".parse::<IpAddr>().unwrap());
        for nearby in [
            "127.0.0.1",
            "::1",
            "10.1.2.3",
            "192.168.1.1",
            "100.64.0.1",
            "fdaa::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "0.0.0.0",
            "8.8.8.8, 1.1.1.1",
        ] {
            assert_eq!(named(nearby), UNKNOWN_CLIENT, "{nearby}");
        }
        assert_eq!(relayed_client(b"GET / HTTP/1.1\r\n\r\n"), UNKNOWN_CLIENT);
        assert_eq!(
            relayed_client(
                b"GET / HTTP/1.1\r\nX-Forwarded-For: 8.8.8.8\r\nX-Forwarded-For: 8.8.4.4\r\n\r\n"
            ),
            UNKNOWN_CLIENT
        );
    }
}
