#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The gateway: one local port that reaches every app by host name.
//!
//! A browser asks for `http://api.desk.localhost:1355/`; `*.localhost`
//! resolves to loopback, so the request arrives here. [`serve`] reads only
//! the request head, takes the app from its `Host` header ([`Route`]), asks
//! the embedder's [`Router`] for a stream to that app, replays the head on
//! it, and then relays bytes both ways until either side closes. Keep-alive
//! and WebSocket upgrades work without the gateway understanding them:
//! browsers only reuse a connection for the same host, so one connection is
//! always one app.
//!
//! The gateway owns no sockets or tasks, and speaks `switchy_async`'s I/O
//! traits, which plug-rt's sockets implement. The embedder accepts
//! connections (plug-rt sockets in a plugin, a runtime's own elsewhere),
//! holds no more than an [`Admission`] lets it, and decides in its router
//! what a route reaches: an app on this machine, or one on a paired host
//! through a forwarded stream. A client has [`HEAD_TIMEOUT`] to send its
//! request head (and its TLS handshake, before it), and a router
//! [`CONNECT_TIMEOUT`] to reach the app; what is relayed after that (a
//! WebSocket, say) is not timed. So the same gateway runs in the bmux server, bundled
//! or as a dynamic library, and in a standalone process.
//!
//! Requests the gateway can't route get a small HTML page: bare
//! `localhost:<port>` lists the apps, an unknown app is 404 with that list, a
//! forbidden one 403, and an unreachable one 502 with the reason.

pub mod admission;
pub mod http1;
pub mod origin;
mod tls;

pub use admission::{Admission, Admitted};
pub use tls::{Prefixed, serve_any};

use bmux_ports_model::Route;
use std::fmt::Write as _;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::time::Duration;
use switchy_async::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use switchy_async::time::Instant;

/// How long a client has, from when the gateway starts serving its
/// connection, for its TLS handshake (when it is HTTPS) and request head.
pub const HEAD_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a router has to reach the app a request names.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest request head read before routing. Real heads are a few KiB; a
/// longer one is refused rather than buffered.
pub const MAX_HEAD: usize = 32 * 1024;

/// A byte stream the gateway relays: a client connection, or the stream to
/// an app.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// A stream to an app, opened by the router.
pub type Upstream = Box<dyn Stream>;

/// Why a route reaches no app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unreachable {
    /// No app by that name (on that host).
    NotFound,
    /// The app exists, but this device may not reach it.
    Forbidden,
    /// The app could not be reached, for the reason given.
    Unavailable(String),
}

/// A boxed connection attempt, so routers can be shared as `dyn Router`.
pub type Connecting<'a> = Pin<Box<dyn Future<Output = Result<Upstream, Unreachable>> + Send + 'a>>;

/// A boxed listing of apps, so routers can be shared as `dyn Router`.
pub type Listing<'a> = Pin<Box<dyn Future<Output = Vec<Route>> + Send + 'a>>;

/// What routes reach, supplied by the embedder.
pub trait Router: Send + Sync {
    /// Open a stream to the app `route` names.
    fn connect<'a>(&'a self, route: &'a Route) -> Connecting<'a>;

    /// Every app currently reachable, for the index and not-found pages.
    /// Asked only for those pages, so a router may look before answering.
    fn apps(&self) -> Listing<'_>;

    /// The route a request's `Host` names, or `None` for the index page:
    /// [`Route::parse`] unless the router names apps otherwise (on a
    /// network, say).
    fn route(&self, host: &str) -> Option<Route> {
        Route::parse(host)
    }

    /// The host name that reaches `route` through this router, for pages:
    /// [`Route::host_name`] unless the router names apps otherwise.
    fn host_name(&self, route: &Route) -> String {
        route.host_name()
    }

    /// The index page's title and HTML body, when the router has its own
    /// (a public relay, say, which lists nothing); `None` lists the apps.
    fn index(&self) -> Option<(String, String)> {
        None
    }

    /// Whether a request naming `host` (`None`: no `Host` header) that
    /// routes to no app gets the index page, which lists the apps; any
    /// other is told no app has that name. A router serving only names it
    /// gives keeps the list from pages that reach it under another name (a
    /// DNS rebinding attack).
    fn serves_index(&self, host: Option<&str>) -> bool {
        let _ = host;
        true
    }

    /// Look at a request before it is relayed: let it through (its head
    /// unchanged, or replaced), or answer it here. The request's head is
    /// the request head and whatever arrived with it; a replacement must
    /// keep what follows the head.
    fn screen(&self, request: &Request<'_>) -> Screened {
        let _ = request;
        Screened::Pass(None)
    }

    /// The stream the gateway relays to the app for a connection from
    /// `peer` routed to `route`: `upstream` itself, or a wrapper that changes
    /// what passes. A router that screens or rewrites requests wraps it in
    /// [`http1::Http1`], so every request on a kept-alive connection gets
    /// the same treatment as the first ([`Self::screen`]).
    fn wrap(&self, route: &Route, peer: Option<SocketAddr>, upstream: Upstream) -> Upstream {
        let _ = (route, peer);
        upstream
    }
}

/// A request routed to an app, as [`Router::screen`] sees it.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Request<'a> {
    /// The app it is routed to.
    pub route: &'a Route,
    /// The request head and whatever arrived with it.
    pub head: &'a [u8],
    /// Where the connection came from, when known.
    pub peer: Option<SocketAddr>,
}

/// What [`Router::screen`] decides about a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Screened {
    /// Relay it, with its head (and what arrived with it) replaced when
    /// given.
    Pass(Option<Vec<u8>>),
    /// Answer with this complete HTTP response, then close.
    Answer(Vec<u8>),
}

/// The gateway's own address, for links on its pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listening {
    pub port: u16,
    pub secure: bool,
}

/// Serve one client connection: route its first request and relay the
/// connection to the app, or answer with a page.
///
/// Returns when either side closes. The request head must arrive within
/// [`HEAD_TIMEOUT`], and the app be reached within [`CONNECT_TIMEOUT`].
///
/// # Errors
///
/// Fails when reading from or writing to either stream fails, or when the
/// client sends a request head the gateway can't read (more than
/// [`MAX_HEAD`] bytes or not HTTP), after answering it with 400 when possible.
pub async fn serve<C: Stream>(
    client: C,
    router: &dyn Router,
    listening: Listening,
    peer: Option<SocketAddr>,
) -> std::io::Result<()> {
    serve_by(
        client,
        router,
        listening,
        peer,
        Instant::now() + HEAD_TIMEOUT,
    )
    .await
}

/// [`serve`], the request head due by `deadline`.
pub(crate) async fn serve_by<C: Stream>(
    mut client: C,
    router: &dyn Router,
    listening: Listening,
    peer: Option<SocketAddr>,
    deadline: Instant,
) -> std::io::Result<()> {
    let Some(head) = within(deadline, read_head(&mut client)).await?? else {
        return Ok(());
    };
    let Ok(host) = host_of(&head) else {
        respond(
            &mut client,
            400,
            "Bad request",
            "<p>That isn't an HTTP request the gateway can read.</p>",
        )
        .await?;
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "malformed request head",
        ));
    };
    let Some(route) = host.as_deref().and_then(|host| router.route(host)) else {
        if !router.serves_index(host.as_deref()) {
            return respond(
                &mut client,
                404,
                "No such app",
                "<p>This gateway answers <code>localhost</code> names only.</p>",
            )
            .await;
        }
        return index(&mut client, router, listening).await;
    };
    let request = Request {
        route: &route,
        head: &head,
        peer,
    };
    let head = match router.screen(&request) {
        Screened::Pass(None) => head,
        Screened::Pass(Some(replaced)) => replaced,
        Screened::Answer(response) => {
            client.write_all(&response).await?;
            return client.shutdown().await;
        }
    };
    let connected = switchy_async::time::timeout(CONNECT_TIMEOUT, router.connect(&route))
        .await
        .unwrap_or_else(|_| {
            Err(Unreachable::Unavailable(
                "it did not answer in time".to_owned(),
            ))
        });
    let upstream = match connected {
        Ok(upstream) => upstream,
        Err(Unreachable::NotFound) => {
            let body = format!(
                "<p>No app is called <b>{}</b>.</p>{}",
                escape(&router.host_name(&route)),
                app_list(router, listening).await
            );
            return respond(&mut client, 404, "No such app", &body).await;
        }
        Err(Unreachable::Forbidden) => {
            let body = format!(
                "<p>This device may not reach <b>{}</b>.</p>",
                escape(&router.host_name(&route))
            );
            return respond(&mut client, 403, "Not shared with this device", &body).await;
        }
        Err(Unreachable::Unavailable(reason)) => {
            let body = format!(
                "<p><b>{}</b> could not be reached: {}</p>",
                escape(&router.host_name(&route)),
                escape(&reason)
            );
            return respond(&mut client, 502, "App unreachable", &body).await;
        }
    };
    let mut upstream = router.wrap(&route, peer, upstream);
    upstream.write_all(&head).await?;
    relay(client, upstream).await
}

/// `future`, unless `deadline` passes first ([`std::io::ErrorKind::TimedOut`]).
pub(crate) async fn within<F: Future>(deadline: Instant, future: F) -> std::io::Result<F::Output> {
    switchy_async::time::timeout_at(deadline, future)
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the request head took too long",
            )
        })
}

/// Copy bytes both ways until both directions end, finishing each side's
/// writing when its input ends (a half-close carries over).
async fn relay<A: Stream, B: Stream>(a: A, b: B) -> std::io::Result<()> {
    let (mut a_read, mut a_write) = switchy_async::io::split(a);
    let (mut b_read, mut b_write) = switchy_async::io::split(b);
    let forward = async {
        let copied = switchy_async::io::copy(&mut a_read, &mut b_write).await;
        let finished = b_write.shutdown().await;
        copied.and(finished)
    };
    let backward = async {
        let copied = switchy_async::io::copy(&mut b_read, &mut a_write).await;
        let finished = a_write.shutdown().await;
        copied.and(finished)
    };
    let (forward, backward) = switchy_async::join!(forward, backward);
    forward.and(backward)
}

/// The request head (up to and including the blank line) plus whatever
/// arrived with it, or `None` when the client closed before sending any.
async fn read_head<C: Stream>(client: &mut C) -> std::io::Result<Option<Vec<u8>>> {
    let mut head = Vec::with_capacity(4096);
    let mut chunk = [0; 4096];
    loop {
        let read = client.read(&mut chunk).await?;
        if read == 0 {
            if head.is_empty() {
                return Ok(None);
            }
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        // Search only where the end could be: the new bytes and the three
        // before them.
        let from = head.len().saturating_sub(3);
        head.extend_from_slice(&chunk[..read]);
        if head[from..].windows(4).any(|window| window == b"\r\n\r\n") {
            return Ok(Some(head));
        }
        if head.len() > MAX_HEAD {
            respond(
                client,
                431,
                "Request too large",
                "<p>The request head is too large.</p>",
            )
            .await?;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "request head too large",
            ));
        }
    }
}

/// A head that isn't an HTTP request.
struct Malformed;

/// The `Host` header of a complete request head; `None` when it has none.
fn host_of(head: &[u8]) -> Result<Option<String>, Malformed> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut headers);
    match request.parse(head) {
        Ok(httparse::Status::Complete(_)) => {}
        Ok(httparse::Status::Partial) | Err(_) => return Err(Malformed),
    }
    let host = request
        .headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case("host"))
        .map(|header| std::str::from_utf8(header.value).map_err(|_| Malformed))
        .transpose()?;
    Ok(host.map(|host| host.trim().to_owned()))
}

/// The index page: every app, linked.
async fn index<C: Stream>(
    client: &mut C,
    router: &dyn Router,
    listening: Listening,
) -> std::io::Result<()> {
    if let Some((title, body)) = router.index() {
        return respond(client, 200, &title, &body).await;
    }
    let body = format!(
        "<p>Apps reachable through this gateway:</p>{}",
        app_list(router, listening).await
    );
    respond(client, 200, "bmux ports", &body).await
}

async fn app_list(router: &dyn Router, listening: Listening) -> String {
    let mut apps = router.apps().await;
    if apps.is_empty() {
        return "<p><i>None yet. Start a server in a bmux pane, or name a port with <code>bmux ports expose</code>.</i></p>".to_owned();
    }
    apps.sort_by_key(|route| router.host_name(route));
    let mut list = String::from("<ul>");
    for route in &apps {
        let (scheme, default) = if listening.secure {
            ("https", 443)
        } else {
            ("http", 80)
        };
        let name = router.host_name(route);
        let url = escape(&if listening.port == default {
            format!("{scheme}://{name}/")
        } else {
            format!("{scheme}://{name}:{}/", listening.port)
        });
        let _ = write!(list, "<li><a href=\"{url}\">{url}</a></li>");
    }
    list.push_str("</ul>");
    list
}

/// Answer with a small HTML page and close.
async fn respond<C: Stream>(
    client: &mut C,
    status: u16,
    title: &str,
    body: &str,
) -> std::io::Result<()> {
    client.write_all(&page(status, title, body)).await?;
    client.shutdown().await
}

/// A small HTML page as a whole response with `status`, closing the
/// connection: `title` is text, `body` HTML.
#[must_use]
pub fn page(status: u16, title: &str, body: &str) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        431 => "Request Header Fields Too Large",
        _ => "Bad Gateway",
    };
    let page = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title>\
         <style>body{{font:15px/1.5 system-ui,sans-serif;max-width:40em;margin:3em auto;padding:0 1em}}\
         code{{font-size:90%}}</style></head><body><h1>{title}</h1>{body}</body></html>",
        title = escape(title),
    );
    format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: text/html; charset=utf-8\r\n\
         content-length: {}\r\ncache-control: no-store\r\nconnection: close\r\n\r\n{page}",
        page.len()
    )
    .into_bytes()
}

/// `text` safe inside HTML text and double-quoted attributes.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            c => escaped.push(c),
        }
    }
    escaped
}

#[cfg(test)]
mod tests;
