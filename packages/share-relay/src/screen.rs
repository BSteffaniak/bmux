//! What a public relay does to the traffic it carries, beyond carrying it.
//!
//! * **A notice before a link's first page.** A browser navigating to a share
//!   for the first time gets the relay's own page: what a share link is, who
//!   runs the app (a machine running bmux, not the relay), and a button to
//!   continue, which sets a consent cookie for that link's host alone. API
//!   clients and scripts (anything that isn't a browser navigation) pass
//!   untouched, so a shared API stays an API. This is the main defence
//!   against a free relay being used for phishing.
//! * **Cookies stay with their share.** Until browsers treat every
//!   `<slug>.<domain>` as its own site (the Public Suffix List), a page on
//!   one share could set a cookie for the whole domain and plant it in every
//!   other share. The relay removes the `Domain` attribute from every cookie a
//!   share sets, so each cookie belongs to its own host.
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
//! Rewriting responses needs to find each response's head, so a request is
//! relayed with `Connection: close` (a WebSocket upgrade keeps its
//! `Connection: Upgrade`, and any other upgrade is dropped): one response
//! per upstream connection, and only its head is read. Visitors' browsers keep their own connections to the
//! front end, so this costs a connection per request between the relay and
//! the machine's app, not between the browser and the relay.

use bmux_ports_model::forwarded::{Forwarded, UNKNOWN_CLIENT};
use std::fmt::Write as _;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use switchy_async::io::{AsyncRead, AsyncWrite, ReadBuf};
use switchy_share_relay::front::{Screened, Upstream};

/// The consent cookie a link's notice sets, for its own host only.
pub const CONSENT_COOKIE: &str = "__bmux_share_seen";

/// The query parameter the notice's button adds.
const CONTINUE_PARAMETER: &str = "__bmux_share=continue";

/// How long consent lasts: a week.
const CONSENT_SECONDS: u32 = 7 * 24 * 60 * 60;

/// Longest response head the relay rewrites; a longer one passes as is.
const MAX_RESPONSE_HEAD: usize = 64 * 1024;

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

fn consented(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .filter(|(name, _)| name == "cookie")
        .flat_map(|(_, value)| value.split(';'))
        .any(|pair| pair.trim() == format!("{CONSENT_COOKIE}=1"))
}

/// `path` without the notice's continue parameter.
fn without_continue(path: &str) -> String {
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
         cache-control: no-store\r\nx-robots-tag: noindex\r\nconnection: close\r\n\r\n{page}",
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
    if method == "GET"
        && path
            .split('?')
            .nth(1)
            .is_some_and(|query| query.split('&').any(|pair| pair == CONTINUE_PARAMETER))
    {
        let secure = if secure { "; Secure" } else { "" };
        return Some(Screened::Answer(
            format!(
                "HTTP/1.1 303 See Other\r\nlocation: {}\r\n\
                 set-cookie: {CONSENT_COOKIE}=1; Path=/; Max-Age={CONSENT_SECONDS}; HttpOnly; SameSite=Lax{secure}\r\n\
                 content-length: 0\r\ncache-control: no-store\r\nconnection: close\r\n\r\n",
                without_continue(&path)
            )
            .into_bytes(),
        ));
    }
    if browser_navigation && !consented(&headers) {
        return Some(Screened::Answer(notice(&path, visitor.contact)));
    }
    // A WebSocket upgrade's client waits for the answer before sending
    // more: bytes after its head are another request riding along.
    if bmux_ports_model::forwarded::is_websocket_upgrade(head) && head.len() > end {
        return None;
    }
    // The visitor named by the relay alone, and one response per upstream
    // connection unless it becomes a WebSocket.
    bmux_ports_model::forwarded::rewrite_request(
        head,
        &Forwarded {
            client: visitor.peer.unwrap_or(UNKNOWN_CLIENT),
            proto: if secure { "https" } else { "http" },
            close: true,
        },
    )
    .map(|replaced| Screened::Pass(Some(replaced)))
}

/// A response head with every cookie's `Domain` attribute removed and, for
/// `https` links, `Strict-Transport-Security` added when missing.
fn rewrite_response_head(head: &str, secure: bool) -> String {
    let mut out = String::with_capacity(head.len() + 64);
    let mut has_hsts = false;
    let mut lines = head.split("\r\n").filter(|line| !line.is_empty());
    if let Some(status) = lines.next() {
        out.push_str(status);
        out.push_str("\r\n");
    }
    for line in lines {
        let (name, value) = line.split_once(':').unwrap_or((line, ""));
        if name
            .trim()
            .eq_ignore_ascii_case("strict-transport-security")
        {
            has_hsts = true;
        }
        if name.trim().eq_ignore_ascii_case("set-cookie") {
            let kept: Vec<&str> = value
                .split(';')
                .filter(|attribute| !attribute.trim().to_ascii_lowercase().starts_with("domain="))
                .collect();
            let _ = write!(out, "{}:{}\r\n", name, kept.join(";"));
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    if secure && !has_hsts {
        out.push_str("Strict-Transport-Security: max-age=31536000\r\n");
    }
    out.push_str("\r\n");
    out
}

/// Wraps an app's stream: its first response head is rewritten
/// ([`rewrite_response_head`]); everything else passes as is.
pub struct ScopedResponse {
    inner: Upstream,
    secure: bool,
    head: Vec<u8>,
    ready: Vec<u8>,
    at: usize,
    done: bool,
}

impl ScopedResponse {
    #[must_use]
    pub fn new(inner: Upstream, secure: bool) -> Self {
        Self {
            inner,
            secure,
            head: Vec::new(),
            ready: Vec::new(),
            at: 0,
            done: false,
        }
    }
}

impl AsyncRead for ScopedResponse {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.at < this.ready.len() {
                let taken = (this.ready.len() - this.at).min(buf.remaining());
                buf.put_slice(&this.ready[this.at..this.at + taken]);
                this.at += taken;
                return Poll::Ready(Ok(()));
            }
            if this.done {
                return Pin::new(&mut this.inner).poll_read(cx, buf);
            }
            let mut chunk = [0; 8192];
            let mut read = ReadBuf::new(&mut chunk);
            match Pin::new(&mut this.inner).poll_read(cx, &mut read) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) => {}
            }
            let filled = read.filled();
            if filled.is_empty() {
                // The app ended before a whole head: pass what came.
                this.done = true;
                this.ready = std::mem::take(&mut this.head);
                this.at = 0;
                continue;
            }
            this.head.extend_from_slice(filled);
            if let Some(end) = this
                .head
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|at| at + 4)
            {
                let rest = this.head.split_off(end);
                let head = String::from_utf8_lossy(&this.head);
                let mut out = rewrite_response_head(&head, this.secure).into_bytes();
                out.extend_from_slice(&rest);
                this.ready = out;
                this.at = 0;
                this.head = Vec::new();
                this.done = true;
            } else if this.head.len() > MAX_RESPONSE_HEAD {
                this.ready = std::mem::take(&mut this.head);
                this.at = 0;
                this.done = true;
            }
        }
    }
}

impl AsyncWrite for ScopedResponse {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, data)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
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

    fn passed(screened: Option<Screened>) -> String {
        match screened {
            Some(Screened::Pass(Some(head))) => String::from_utf8(head).unwrap(),
            other => panic!("not rewritten: {other:?}"),
        }
    }

    fn visitor(secure: bool, contact: Option<&str>) -> Visitor<'_> {
        Visitor {
            secure,
            peer: Some("8.8.8.8".parse().unwrap()),
            contact,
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
        let go = b"GET /docs?x=1&__bmux_share=continue HTTP/1.1\r\nHost: a.share\r\n\r\n";
        let redirect = answer(screen(go, &visitor(true, None)));
        assert!(redirect.starts_with("HTTP/1.1 303"), "{redirect}");
        assert!(redirect.contains("location: /docs?x=1\r\n"), "{redirect}");
        assert!(
            redirect.contains("__bmux_share_seen=1; Path=/"),
            "{redirect}"
        );
        assert!(redirect.contains("; Secure"));
        assert!(!answer(screen(go, &visitor(false, None))).contains("Secure"));
        // With consent, the request passes (closed after one response).
        let again = b"GET /docs HTTP/1.1\r\nHost: a.share\r\nSec-Fetch-Mode: navigate\r\n\
                      Cookie: other=2; __bmux_share_seen=1\r\nConnection: keep-alive\r\n\r\nbody";
        let head = passed(screen(again, &visitor(true, None)));
        assert!(head.ends_with("Connection: close\r\n\r\nbody"), "{head}");
        assert!(!head.contains("keep-alive"), "{head}");
    }

    #[test]
    fn scripts_and_upgrades_pass_without_a_notice_naming_the_visitor() {
        let api = b"POST /api HTTP/1.1\r\nHost: a.share\r\nX-Forwarded-For: 127.0.0.1\r\n\
                    Content-Length: 2\r\n\r\n{}";
        let head = passed(screen(api, &visitor(true, None)));
        assert!(head.ends_with("Connection: close\r\n\r\n{}"), "{head}");
        assert!(head.contains("X-Forwarded-For: 8.8.8.8\r\n"), "{head}");
        assert!(!head.contains("127.0.0.1"), "{head}");
        let socket = b"GET /ws HTTP/1.1\r\nHost: a.share\r\nConnection: Upgrade\r\n\
                       Upgrade: websocket\r\nX-Real-IP: ::1\r\n\r\n";
        let head = passed(screen(socket, &visitor(true, None)));
        assert!(head.contains("Upgrade: websocket\r\n"), "{head}");
        assert!(head.contains("X-Forwarded-For: 8.8.8.8\r\n"), "{head}");
        assert!(head.ends_with("Connection: Upgrade\r\n\r\n"), "{head}");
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
                    set-cookie: x=1; domain=.share.example\r\nContent-Length: 0\r\n\r\n";
        let rewritten = rewrite_response_head(head, true);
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
        );
        assert_eq!(kept.matches("Strict-Transport-Security").count(), 1);
        assert!(!rewrite_response_head("HTTP/1.1 200 OK\r\n\r\n", false).contains("Strict"));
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
