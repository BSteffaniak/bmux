//! What a public relay does to the traffic it carries, beyond carrying it.
//!
//! * **A notice before a link's first page.** A browser navigating to a share
//!   for the first time gets the relay's own page: what a share link is, who
//!   runs the app (a machine running bmux, not the relay), and a button to
//!   continue, which sets a consent cookie for that link's host alone. Only
//!   the button's own click counts (`Sec-Fetch-Site: same-origin`): a link
//!   that already says "continue" shows the notice too. Over `https` the
//!   cookie is `__Host-` prefixed, which no other share can plant; the older
//!   name still counts, but only on a request from the share's own pages. API
//!   clients and scripts (anything that isn't a browser navigation) pass
//!   untouched, so a shared API stays an API. This is the main defence
//!   against a free relay being used for phishing.
//! * **Cookies stay with their share.** Until browsers treat every
//!   `<slug>.<domain>` as its own site (the Public Suffix List), a page on
//!   one share could set a cookie for the whole domain and plant it in every
//!   other share. The relay removes the `Domain` attribute from every cookie a
//!   share sets (through informational `1xx` heads up to the final one), so
//!   each cookie belongs to its own host, and drops any cookie an app sets
//!   under the relay's own `__bmux` names. A response head the relay can't
//!   rewrite is answered `502` instead of passed on.
//! * **No requests across shares with the visitor's cookies.** Shares are
//!   one site to a browser, so a page on one share could send requests to
//!   another with the visitor's cookies there. A request another share's
//!   page sent (its `Origin`, or a same-site `Referer`) reaches the app
//!   without its `Cookie` header, unless it is a plain link followed
//!   (a `GET` navigation).
//! * **HTTPS sticks.** A relay serving `https` links adds
//!   `Strict-Transport-Security` to responses that don't carry one.
//!
//! * **The app learns who visits, from the relay alone.** Every request
//!   relayed, WebSocket upgrades included, loses the forwarding headers a
//!   visitor could forge (`X-Forwarded-For`, `Forwarded`, `X-Real-IP`, ...)
//!   and gains ones naming the visitor's address as the relay saw it
//!   ([`bmux_ports_model::forwarded`]). A head the relay can't read is
//!   refused, not passed on.
//!
//! Connections stay alive: the stream to the app is followed message by
//! message ([`bmux_ports_gateway::http1`], with [`ShareRules`]), so every
//! request and response head on it is screened and rewritten, not only the
//! first. A later request the relay would have answered itself (a notice, a
//! consent redirect) or can't frame safely ends the connection instead,
//! and the browser asks again on a new one, which the relay screens.

use bmux_ports_gateway::http1::{Rules, Verdict};
use bmux_ports_model::forwarded::{Forwarded, UNKNOWN_CLIENT};
use std::fmt::Write as _;
use std::net::IpAddr;
use switchy_share_relay::front::Screened;

/// The consent cookie a link's notice sets on a relay with `http` links
/// (and did on every relay before [`SECURE_CONSENT_COOKIE`]).
pub const CONSENT_COOKIE: &str = "__bmux_share_seen";

/// The consent cookie a link's notice sets on a relay with `https` links:
/// a `__Host-` cookie belongs to its own host, so another share can't set
/// it for this one.
pub const SECURE_CONSENT_COOKIE: &str = "__Host-bmux_share_seen";

/// The query parameter the notice's button adds.
const CONTINUE_PARAMETER: &str = "__bmux_share=continue";

/// How long consent lasts: a week.
const CONSENT_SECONDS: u32 = 7 * 24 * 60 * 60;

/// A request head as the relay reads it.
struct Request {
    /// Just past the head's blank line.
    end: usize,
    method: String,
    path: String,
    /// `(lowercase name, value)`.
    headers: Vec<(String, String)>,
}

fn parse(head: &[u8]) -> Option<Request> {
    let mut headers = [httparse::EMPTY_HEADER; 128];
    let mut request = httparse::Request::new(&mut headers);
    let httparse::Status::Complete(end) = request.parse(head).ok()? else {
        return None;
    };
    let method = request.method?.to_owned();
    let path = request.path?.to_owned();
    let headers = request
        .headers
        .iter()
        .map(|header| {
            (
                header.name.to_ascii_lowercase(),
                String::from_utf8_lossy(header.value).into_owned(),
            )
        })
        .collect();
    Some(Request {
        end,
        method,
        path,
        headers,
    })
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// Whether a request carries consent for this link: over `https`, the
/// `__Host-` cookie, or the older one on a request the share's own pages
/// made (another share may have planted that one).
fn consented(headers: &[(String, String)], secure: bool) -> bool {
    let has = |cookie: &str| {
        headers
            .iter()
            .filter(|(name, _)| name == "cookie")
            .flat_map(|(_, value)| value.split(';'))
            .any(|pair| pair.trim() == format!("{cookie}=1"))
    };
    if !secure {
        return has(CONSENT_COOKIE);
    }
    has(SECURE_CONSENT_COOKIE) || (same_origin(headers) && has(CONSENT_COOKIE))
}

/// Whether the browser says the request came from the share's own pages.
fn same_origin(headers: &[(String, String)]) -> bool {
    header(headers, "sec-fetch-site") == Some("same-origin")
}

/// `path` as a path on this host: one leading `/`, so neither the notice's
/// link nor its redirect can name another host (`//evil.example/`,
/// `/\\evil.example/`, or an absolute URL).
fn local_path(path: &str) -> String {
    if !path.starts_with('/') {
        return "/".to_owned();
    }
    format!("/{}", path.trim_start_matches(['/', '\\']))
}

/// `path` without the notice's continue parameter, on this host.
fn without_continue(path: &str) -> String {
    let path = local_path(path);
    let path = path.as_str();
    let Some((base, query)) = path.split_once('?') else {
        return path.to_owned();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| *pair != CONTINUE_PARAMETER)
        .collect();
    if kept.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", kept.join("&"))
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// The notice a browser sees before a link's first page.
fn notice(path: &str, contact: Option<&str>) -> Vec<u8> {
    let separator = if path.contains('?') { '&' } else { '?' };
    let next = escape(&format!("{path}{separator}{CONTINUE_PARAMETER}"));
    let contact = contact.map_or_else(String::new, |contact| {
        format!(
            "<p class=\"small\">Report abuse: <a href=\"mailto:{0}\">{0}</a></p>",
            escape(contact)
        )
    });
    let page = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>A shared app</title><style>\
         body{{font:16px/1.55 system-ui,sans-serif;max-width:34em;margin:4em auto;padding:0 1em;color:#222}}\
         a.button{{display:inline-block;padding:.6em 1.2em;border-radius:.4em;background:#2457d6;color:#fff;text-decoration:none}}\
         .small{{font-size:85%;color:#666}}</style></head><body>\
         <h1>You're about to open an app someone shared</h1>\
         <p>This link reaches an app running on someone's own computer, shared with \
         <code>bmux ports share</code>. The relay that carries it doesn't run or check the app.</p>\
         <p>Continue only if you know who sent you this link and expect it. Don't enter \
         passwords or payment details you wouldn't give that person.</p>\
         <p><a class=\"button\" href=\"{next}\">Continue to the app</a></p>{contact}\
         </body></html>"
    );
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\n\
         cache-control: no-store\r\nx-robots-tag: noindex\r\nreferrer-policy: same-origin\r\n\
         connection: close\r\n\r\n{page}",
        page.len()
    )
    .into_bytes()
}

/// What the relay knows about a visit, for [`screen`].
#[derive(Clone, Copy, Debug)]
pub struct Visitor<'a> {
    /// Whether links are `https`.
    pub secure: bool,
    /// Where the visitor's connection came from, when known.
    pub peer: Option<IpAddr>,
    /// Where to report abuse, shown on the notice.
    pub contact: Option<&'a str>,
    /// The slug visited.
    pub slug: &'a str,
}

/// The host of a URL or origin (`https://a.example:8080/x` is
/// `a.example`), lowercase.
fn url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = if authority.starts_with('[') {
        authority.split_once(']').map(|(host, _)| &host[1..])?
    } else {
        authority.split(':').next()?
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Whether a request to `slug` came from a page on another share of the
/// same relay: its `Origin`, or a same-site request's `Referer`, names a
/// host under the relay's domain other than this share's.
fn from_another_share(headers: &[(String, String)], slug: &str) -> bool {
    let Some(host) = header(headers, "host") else {
        return false;
    };
    let host = host.trim().to_ascii_lowercase();
    let host = host.rsplit_once(':').map_or(host.as_str(), |(name, port)| {
        if port.bytes().all(|b| b.is_ascii_digit()) {
            name
        } else {
            host.as_str()
        }
    });
    let Some(domain) = host.strip_prefix(&format!("{slug}.")) else {
        return false;
    };
    let other = |url: &str| {
        url_host(url).is_some_and(|from| {
            from != host && (from == domain || from.ends_with(&format!(".{domain}")))
        })
    };
    if let Some(origin) = header(headers, "origin") {
        return other(origin);
    }
    header(headers, "sec-fetch-site") == Some("same-site")
        && header(headers, "referer").is_some_and(other)
}

/// What the relay does with a visitor's request (see the module docs);
/// `None` when the head isn't an HTTP request it can read, which the relay
/// refuses rather than passes on.
#[must_use]
pub fn screen(head: &[u8], visitor: &Visitor<'_>) -> Option<Screened> {
    let Request {
        end,
        method,
        path,
        headers,
    } = parse(head)?;
    let secure = visitor.secure;
    let browser_navigation = header(&headers, "sec-fetch-mode") == Some("navigate");
    // Only the notice's own button continues: a link that says so
    // elsewhere shows the notice.
    if method == "GET"
        && same_origin(&headers)
        && path
            .split('?')
            .nth(1)
            .is_some_and(|query| query.split('&').any(|pair| pair == CONTINUE_PARAMETER))
    {
        let (cookie, secure) = if secure {
            (SECURE_CONSENT_COOKIE, "; Secure")
        } else {
            (CONSENT_COOKIE, "")
        };
        return Some(Screened::Answer(
            format!(
                "HTTP/1.1 303 See Other\r\nlocation: {}\r\n\
                 set-cookie: {cookie}=1; Path=/; Max-Age={CONSENT_SECONDS}; HttpOnly; SameSite=Lax{secure}\r\n\
                 content-length: 0\r\ncache-control: no-store\r\nconnection: close\r\n\r\n",
                without_continue(&path)
            )
            .into_bytes(),
        ));
    }
    if browser_navigation && !consented(&headers, secure) {
        return Some(Screened::Answer(notice(
            &without_continue(&path),
            visitor.contact,
        )));
    }
    // A WebSocket upgrade's client waits for the answer before sending
    // more: bytes after its head are another request riding along.
    if bmux_ports_model::forwarded::is_websocket_upgrade(head) && head.len() > end {
        return None;
    }
    // Relayed as it is: the stream to the app rewrites every head on it
    // ([`ShareRules`]); one it couldn't is refused here.
    rewrite(head, visitor).map(|_| Screened::Pass(None))
}

/// `head` (a request head, and whatever followed it) as the app gets it.
///
/// The visitor is named by the relay alone, and without the visitor's cookies
/// when another share's page made it (see the module docs). `None` when it
/// isn't a request the relay can rewrite.
#[must_use]
pub fn rewrite(head: &[u8], visitor: &Visitor<'_>) -> Option<Vec<u8>> {
    let request = parse(head)?;
    let browser_navigation = header(&request.headers, "sec-fetch-mode") == Some("navigate");
    // A request another share's page made carries none of this share's
    // cookies, unless it is a link followed.
    let followed = browser_navigation && (request.method == "GET" || request.method == "HEAD");
    let drop: &[&str] = if !followed && from_another_share(&request.headers, visitor.slug) {
        &["cookie"]
    } else {
        &[]
    };
    bmux_ports_model::forwarded::rewrite_request(
        head,
        &Forwarded {
            client: visitor.peer.unwrap_or(UNKNOWN_CLIENT),
            proto: if visitor.secure { "https" } else { "http" },
            close: false,
            drop,
        },
    )
}

/// What a share's kept-alive stream to the app does to each message on it.
///
/// As [`bmux_ports_gateway::http1::Rules`]: every request is screened as the
/// first was ([`screen`]) and rewritten ([`rewrite`]); one the relay would
/// answer itself ends the connection, so the browser asks again on a new
/// one. Every response head is scoped ([`rewrite_response_head`]).
#[derive(Clone, Debug)]
pub struct ShareRules {
    secure: bool,
    peer: Option<IpAddr>,
    contact: Option<String>,
    slug: String,
}

impl ShareRules {
    #[must_use]
    pub fn new(visitor: &Visitor<'_>) -> Self {
        Self {
            secure: visitor.secure,
            peer: visitor.peer,
            contact: visitor.contact.map(ToOwned::to_owned),
            slug: visitor.slug.to_owned(),
        }
    }

    fn visitor(&self) -> Visitor<'_> {
        Visitor {
            secure: self.secure,
            peer: self.peer,
            contact: self.contact.as_deref(),
            slug: &self.slug,
        }
    }
}

impl Rules for ShareRules {
    fn request(&mut self, head: &[u8]) -> Verdict {
        let visitor = self.visitor();
        match screen(head, &visitor) {
            Some(Screened::Pass(_)) => {
                rewrite(head, &visitor).map_or(Verdict::Refuse, Verdict::Forward)
            }
            _ => Verdict::Refuse,
        }
    }

    fn response(&mut self, head: &[u8], status: u16) -> Option<Vec<u8>> {
        Some(
            rewrite_response_head(&String::from_utf8_lossy(head), self.secure, status).into_bytes(),
        )
    }
}

/// Whether a `Set-Cookie` value names one of the relay's own cookies,
/// which only the relay may set.
fn relay_cookie(value: &str) -> bool {
    let name = value
        .split(';')
        .next()
        .and_then(|pair| pair.split('=').next())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    ["__bmux", "__host-bmux", "__secure-bmux"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// A response head with every cookie's `Domain` attribute removed and the
/// relay's own cookies dropped; a final one (not `1xx`), for `https`
/// links, gains `Strict-Transport-Security` when missing. `status` is the
/// head's status code.
fn rewrite_response_head(head: &str, secure: bool, status: u16) -> String {
    let informational = status < 200;
    let mut out = String::with_capacity(head.len() + 96);
    let mut has_hsts = false;
    let mut lines = head
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !line.is_empty());
    if let Some(status) = lines.next() {
        out.push_str(status);
        out.push_str("\r\n");
    }
    for line in lines {
        let (name, value) = line.split_once(':').unwrap_or((line, ""));
        let name_trimmed = name.trim();
        if name_trimmed.eq_ignore_ascii_case("strict-transport-security") {
            has_hsts = true;
        }
        if name_trimmed.eq_ignore_ascii_case("set-cookie") {
            if relay_cookie(value) {
                continue;
            }
            let kept: Vec<&str> = value
                .split(';')
                .filter(|attribute| {
                    !attribute
                        .split('=')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .eq_ignore_ascii_case("domain")
                })
                .collect();
            let _ = write!(out, "{}:{}\r\n", name, kept.join(";"));
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    if !informational && secure && !has_hsts {
        out.push_str("Strict-Transport-Security: max-age=31536000; includeSubDomains\r\n");
    }
    out.push_str("\r\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(screened: Option<Screened>) -> String {
        match screened {
            Some(Screened::Answer(bytes)) => String::from_utf8(bytes).unwrap(),
            other => panic!("not answered: {other:?}"),
        }
    }

    /// `head` passes the screen; as the app gets it.
    fn passed(head: &[u8], visitor: &Visitor<'_>) -> String {
        assert_eq!(screen(head, visitor), Some(Screened::Pass(None)));
        String::from_utf8(rewrite(head, visitor).unwrap()).unwrap()
    }

    fn visitor(secure: bool, contact: Option<&str>) -> Visitor<'_> {
        Visitor {
            secure,
            peer: Some("8.8.8.8".parse().unwrap()),
            contact,
            slug: "a",
        }
    }

    #[test]
    fn a_browsers_first_visit_sees_the_notice_and_continuing_sets_consent() {
        let first = b"GET /docs?x=1 HTTP/1.1\r\nHost: a.share\r\nSec-Fetch-Mode: navigate\r\n\r\n";
        let notice = answer(screen(first, &visitor(true, Some("abuse@example.com"))));
        assert!(notice.starts_with("HTTP/1.1 200"), "{notice}");
        assert!(
            notice.contains("/docs?x=1&amp;__bmux_share=continue"),
            "{notice}"
        );
        assert!(notice.contains("abuse@example.com"));
        let go = b"GET /docs?x=1&__bmux_share=continue HTTP/1.1\r\nHost: a.share\r\n\
                   Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: navigate\r\n\r\n";
        let redirect = answer(screen(go, &visitor(true, None)));
        assert!(redirect.starts_with("HTTP/1.1 303"), "{redirect}");
        assert!(redirect.contains("location: /docs?x=1\r\n"), "{redirect}");
        assert!(
            redirect.contains("__Host-bmux_share_seen=1; Path=/"),
            "{redirect}"
        );
        assert!(redirect.contains("; Secure"));
        let plain = answer(screen(go, &visitor(false, None)));
        assert!(!plain.contains("Secure"), "{plain}");
        assert!(
            plain.contains("set-cookie: __bmux_share_seen=1;"),
            "{plain}"
        );
        // A link that says "continue" from elsewhere shows the notice, whose
        // button says it once.
        let baked = b"GET /docs?__bmux_share=continue HTTP/1.1\r\nHost: a.share\r\n\
                      Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: navigate\r\n\r\n";
        let notice = answer(screen(baked, &visitor(true, None)));
        assert!(
            notice.contains("href=\"/docs?__bmux_share=continue\""),
            "{notice}"
        );
        // With consent, the request passes, its connection kept alive.
        let again = b"GET /docs HTTP/1.1\r\nHost: a.share\r\nSec-Fetch-Mode: navigate\r\n\
                      Cookie: other=2; __Host-bmux_share_seen=1\r\nConnection: keep-alive\r\n\r\nbody";
        let head = passed(again, &visitor(true, None));
        assert!(head.contains("Connection: keep-alive\r\n"), "{head}");
        assert!(head.ends_with("\r\n\r\nbody"), "{head}");
        assert!(!head.contains("close"), "{head}");
    }

    #[test]
    fn the_older_consent_cookie_counts_only_from_the_shares_own_pages() {
        let planted = b"GET / HTTP/1.1\r\nHost: a.share\r\nSec-Fetch-Mode: navigate\r\n\
                        Sec-Fetch-Site: cross-site\r\nCookie: __bmux_share_seen=1\r\n\r\n";
        assert!(answer(screen(planted, &visitor(true, None))).contains("someone shared"));
        let own = b"GET / HTTP/1.1\r\nHost: a.share\r\nSec-Fetch-Mode: navigate\r\n\
                    Sec-Fetch-Site: same-origin\r\nCookie: __bmux_share_seen=1\r\n\r\n";
        passed(own, &visitor(true, None));
        // A relay without https links has only the older one.
        passed(planted, &visitor(false, None));
    }

    #[test]
    fn scripts_and_upgrades_pass_without_a_notice_naming_the_visitor() {
        let api = b"POST /api HTTP/1.1\r\nHost: a.share\r\nX-Forwarded-For: 127.0.0.1\r\n\
                    Content-Length: 2\r\n\r\n{}";
        let head = passed(api, &visitor(true, None));
        assert!(head.ends_with("\r\n\r\n{}"), "{head}");
        assert!(!head.contains("Connection"), "{head}");
        assert!(head.contains("X-Forwarded-For: 8.8.8.8\r\n"), "{head}");
        assert!(!head.contains("127.0.0.1"), "{head}");
        let socket = b"GET /ws HTTP/1.1\r\nHost: a.share\r\nConnection: Upgrade\r\n\
                       Upgrade: websocket\r\nX-Real-IP: ::1\r\n\r\n";
        let head = passed(socket, &visitor(true, None));
        assert!(head.contains("Upgrade: websocket\r\n"), "{head}");
        assert!(head.contains("X-Forwarded-For: 8.8.8.8\r\n"), "{head}");
        assert!(head.contains("Connection: Upgrade\r\n"), "{head}");
        assert!(!head.contains("::1"), "{head}");
        // Nothing may ride along with an upgrade, and unreadable heads stop.
        let mut riding = socket.to_vec();
        riding.extend_from_slice(b"GET /admin HTTP/1.1\r\n\r\n");
        assert_eq!(screen(&riding, &visitor(true, None)), None);
        assert_eq!(screen(b"NOT HTTP\r\n\r\n", &visitor(true, None)), None);
    }

    #[test]
    fn cookies_lose_their_domain_and_https_responses_gain_hsts() {
        let head = "HTTP/1.1 200 OK\r\nSet-Cookie: id=7; Domain=share.example; Path=/; HttpOnly\r\n\
                    set-cookie: x=1; domain=.share.example\r\nSet-Cookie: y=2; Domain =bmux.io\r\n\
                    Set-Cookie: __Host-bmux_share_seen=1; Path=/\r\nSet-Cookie: __bmux_share_seen=1\r\n\
                    Connection: keep-alive\r\nContent-Length: 0\r\n\r\n";
        let rewritten = rewrite_response_head(head, true, 200);
        assert!(rewritten.contains("Set-Cookie: y=2\r\n"), "{rewritten}");
        assert!(!rewritten.contains("bmux_share_seen"), "{rewritten}");
        assert!(
            rewritten.contains("Connection: keep-alive\r\n"),
            "{rewritten}"
        );
        assert!(!rewritten.contains("close"), "{rewritten}");
        assert!(
            rewritten.contains("Set-Cookie: id=7; Path=/; HttpOnly\r\n"),
            "{rewritten}"
        );
        assert!(rewritten.contains("set-cookie: x=1\r\n"), "{rewritten}");
        assert!(rewritten.contains("Strict-Transport-Security: max-age=31536000"));
        assert!(rewritten.ends_with("\r\n\r\n"));
        let kept = rewrite_response_head(
            "HTTP/1.1 200 OK\r\nStrict-Transport-Security: max-age=1\r\n\r\n",
            true,
            200,
        );
        assert_eq!(kept.matches("Strict-Transport-Security").count(), 1);
        assert!(!rewrite_response_head("HTTP/1.1 200 OK\r\n\r\n", false, 200).contains("Strict"));
        let upgraded = rewrite_response_head(
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
            true,
            101,
        );
        assert!(upgraded.contains("Connection: Upgrade\r\n"), "{upgraded}");
        assert!(!upgraded.contains("close"), "{upgraded}");
    }

    #[test]
    fn every_message_on_a_kept_alive_stream_is_screened_and_scoped() {
        use bmux_ports_gateway::http1::{Framer, bad_gateway};
        let rules = ShareRules::new(&visitor(true, None));
        let mut framer = Framer::new(rules.clone());
        let fed = framer.requests(
            b"GET / HTTP/1.1\r\nHost: a.share\r\nX-Forwarded-For: 127.0.0.1\r\n\r\n\
              GET /2 HTTP/1.1\r\nHost: a.share\r\nX-Real-IP: ::1\r\n\r\n",
        );
        let out = String::from_utf8(fed.out).unwrap();
        assert_eq!(out.matches("X-Forwarded-For: 8.8.8.8").count(), 2, "{out}");
        assert!(!out.contains("127.0.0.1") && !out.contains("::1"), "{out}");
        let out = String::from_utf8(framer.responses(
            b"HTTP/1.1 103 Early Hints\r\nSet-Cookie: a=1; Domain=bmux.io\r\n\r\n\
              HTTP/1.1 200 OK\nSet-Cookie: b=2; Domain=bmux.io\nContent-Length: 2\n\nhi\
              HTTP/1.1 200 OK\r\nSet-Cookie: __bmux_share_seen=1\r\nContent-Length: 0\r\n\r\n",
        ))
        .unwrap();
        assert!(!out.contains("Domain="), "{out}");
        assert!(!out.contains("bmux_share_seen"), "{out}");
        assert!(
            out.contains("HTTP/1.1 103 Early Hints\r\nSet-Cookie: a=1\r\n\r\n"),
            "{out}"
        );
        assert_eq!(out.matches("Strict-Transport-Security").count(), 2, "{out}");
        assert!(!out.contains("close"), "{out}");
        // A later navigation without consent would get the notice: it ends
        // the connection, and the browser asks again on a new one.
        let fed = framer
            .requests(b"GET /3 HTTP/1.1\r\nHost: a.share\r\nSec-Fetch-Mode: navigate\r\n\r\n");
        assert_eq!(fed.out, Vec::<u8>::new());
        assert!(framer.ended());
        // Response heads that can't be scoped are answered 502.
        let mut framer = Framer::new(rules);
        framer.requests(b"GET / HTTP/1.1\r\nHost: a.share\r\n\r\n");
        assert_eq!(framer.responses(b"garbage\r\n\r\n"), bad_gateway());
    }

    #[test]
    fn requests_from_another_shares_pages_lose_their_cookies() {
        let visitor = Visitor {
            secure: true,
            peer: None,
            contact: None,
            slug: "api-x",
        };
        let from = |extra: &str| {
            let head = format!(
                "POST /a HTTP/1.1\r\nHost: api-x.bmux.io\r\nCookie: id=1\r\n{extra}Content-Length: 0\r\n\r\n"
            );
            passed(head.as_bytes(), &visitor)
        };
        assert!(!from("Origin: https://evil-y.bmux.io\r\n").contains("id=1"));
        assert!(!from("Origin: https://bmux.io\r\n").contains("id=1"));
        assert!(
            !from("Sec-Fetch-Site: same-site\r\nReferer: https://evil-y.bmux.io/x\r\n")
                .contains("id=1")
        );
        assert!(from("Origin: https://api-x.bmux.io\r\n").contains("id=1"));
        assert!(from("Origin: https://accounts.example.com\r\n").contains("id=1"));
        assert!(from("").contains("id=1"));
        // A link followed from another share keeps them.
        let link =
            b"GET / HTTP/1.1\r\nHost: api-x.bmux.io\r\nCookie: __Host-bmux_share_seen=1; id=1\r\n\
                     Sec-Fetch-Mode: navigate\r\nSec-Fetch-Site: same-site\r\n\
                     Referer: https://evil-y.bmux.io/\r\n\r\n";
        assert!(passed(link, &visitor).contains("id=1"));
    }

    #[test]
    fn the_notice_never_leads_to_another_host() {
        for (path, local) in [
            ("//evil.example/?x", "/evil.example/?x"),
            ("/\\evil.example/", "/evil.example/"),
            ("///a", "/a"),
            ("http://evil.example/", "/"),
            ("*", "/"),
            ("/docs", "/docs"),
        ] {
            assert_eq!(local_path(path), local, "{path}");
        }
        let go = b"GET //evil.example/?__bmux_share=continue HTTP/1.1\r\nHost: a.share\r\n\
                   Sec-Fetch-Site: same-origin\r\n\r\n";
        let redirect = answer(screen(go, &visitor(true, None)));
        assert!(
            redirect.contains("location: /evil.example/\r\n"),
            "{redirect}"
        );
        let first =
            b"GET //evil.example/ HTTP/1.1\r\nHost: a.share\r\nSec-Fetch-Mode: navigate\r\n\r\n";
        let notice = answer(screen(first, &visitor(true, None)));
        assert!(
            notice.contains("href=\"/evil.example/?__bmux_share=continue\""),
            "{notice}"
        );
        assert!(
            notice.contains("referrer-policy: same-origin\r\n"),
            "{notice}"
        );
    }

    #[test]
    fn the_continue_parameter_alone_is_removed() {
        assert_eq!(without_continue("/a?__bmux_share=continue"), "/a");
        assert_eq!(
            without_continue("/a?x=1&__bmux_share=continue&y=2"),
            "/a?x=1&y=2"
        );
        assert_eq!(without_continue("/a"), "/a");
    }
}
