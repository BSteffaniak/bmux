//! Every HTTP/1.1 message on a kept-alive connection, rewritten.
//!
//! A proxy that rewrites request or response heads (forwarding headers,
//! cookie scoping, a per-request check) has to find every head on the
//! connection, not just the first, or a second request on a kept-alive
//! connection passes untouched. [`Http1`] wraps the stream to the app (its
//! writes are requests, its reads responses) and follows HTTP/1.1 message
//! framing in both directions ([`Framer`]):
//!
//! * a request body is `Content-Length` bytes or `chunked` (with
//!   trailers); a request with neither has none;
//! * a response to `HEAD`, a `1xx`, `204` or `304` has no body; otherwise
//!   `chunked`, `Content-Length`, or everything until the app closes;
//! * informational (`1xx`) responses come before the final one; a `101`
//!   after an upgrade request turns the connection into a tunnel, carried
//!   as is both ways;
//! * pipelined requests are paired with their responses in order.
//!
//! Each request head goes through [`Rules::request`] (rewritten, or
//! refused) and each response head through [`Rules::response`].
//!
//! Whatever can't be framed safely is never passed on unrewritten: a
//! request head that doesn't parse or is too long, conflicting framing
//! (`Content-Length` with `Transfer-Encoding`, several `Content-Length`s,
//! any transfer coding but plain `chunked`: request smuggling), malformed
//! chunks, too many requests in flight, or a refused request. Then no more
//! requests reach the app and the connection closes once the responses
//! already asked for are done (the browser opens a new one). A response
//! head that can't be read is answered `502` and the connection closed.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use switchy_async::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Longest request or response head followed.
pub const MAX_HEAD: usize = 64 * 1024;

/// Requests at most in flight (sent, not yet answered) on one connection.
const MAX_PENDING: usize = 16;

/// Longest chunk-size line.
const MAX_CHUNK_LINE: usize = 4096;

/// Most bytes of trailers after a chunked body.
const MAX_TRAILERS: usize = 64 * 1024;

/// Most headers in a head.
const MAX_HEADERS: usize = 128;

/// What [`Rules::request`] decides about a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Send this head (the request's, rewritten) to the app.
    Forward(Vec<u8>),
    /// Don't send it: no more requests reach the app on this connection.
    Refuse,
}

/// What a connection's heads become (see the [module documentation](self)).
pub trait Rules: Send + Unpin + 'static {
    /// The head to send for `head`, a complete request head (up to and
    /// including its blank line), or a refusal. A rewrite must not change
    /// the request's framing (`Content-Length`, `Transfer-Encoding`).
    fn request(&mut self, head: &[u8]) -> Verdict;

    /// The head to send for `head`, a complete response head with
    /// `status`; `None` when it can't be passed on (answered `502`).
    fn response(&mut self, head: &[u8], status: u16) -> Option<Vec<u8>> {
        let _ = status;
        Some(head.to_vec())
    }
}

/// The `502` a browser gets for a response head that can't be passed on.
#[must_use]
pub fn bad_gateway() -> Vec<u8> {
    let body = "The app's response could not be relayed.\n";
    format!(
        "HTTP/1.1 502 Bad Gateway\r\ncontent-type: text/plain; charset=utf-8\r\n\
         content-length: {}\r\ncache-control: no-store\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// How far into a message body.
#[derive(Debug)]
enum Body {
    Length(u64),
    Chunked(Chunked),
    UntilClose,
}

/// How far into a chunked body.
#[derive(Debug, Default)]
struct Chunked {
    state: ChunkState,
    line: Vec<u8>,
    trailers: usize,
}

#[derive(Debug, Default)]
enum ChunkState {
    #[default]
    Size,
    Data(u64),
    DataEnd,
    Trailer,
}

/// Where a body stands after some bytes.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    More,
    Done,
    Invalid,
}

/// A chunk size: 1 to 16 hex digits, then optional extensions after `;`.
fn chunk_size(line: &[u8]) -> Option<u64> {
    let digits = line.split(|byte| *byte == b';').next()?;
    if digits.is_empty() || digits.len() > 16 || !digits.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u64::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
}

impl Chunked {
    /// Follow `input`: the bytes used, and where the body stands.
    fn feed(&mut self, input: &[u8]) -> (usize, Step) {
        let mut at = 0;
        while at < input.len() {
            if let ChunkState::Data(left) = &mut self.state {
                let take = usize::try_from(*left)
                    .map_or(input.len() - at, |left| left.min(input.len() - at));
                at += take;
                *left -= take as u64;
                if *left == 0 {
                    self.state = ChunkState::DataEnd;
                }
                continue;
            }
            let byte = input[at];
            at += 1;
            if byte != b'\n' {
                self.line.push(byte);
                if matches!(self.state, ChunkState::Trailer) {
                    self.trailers += 1;
                    if self.trailers > MAX_TRAILERS {
                        return (at, Step::Invalid);
                    }
                } else if self.line.len() > MAX_CHUNK_LINE {
                    return (at, Step::Invalid);
                }
                continue;
            }
            let line = std::mem::take(&mut self.line);
            let line = line.strip_suffix(b"\r").unwrap_or(&line);
            match self.state {
                ChunkState::Size => match chunk_size(line) {
                    Some(0) => self.state = ChunkState::Trailer,
                    Some(size) => self.state = ChunkState::Data(size),
                    None => return (at, Step::Invalid),
                },
                ChunkState::DataEnd => {
                    if !line.is_empty() {
                        return (at, Step::Invalid);
                    }
                    self.state = ChunkState::Size;
                }
                ChunkState::Trailer => {
                    if line.is_empty() {
                        return (at, Step::Done);
                    }
                }
                ChunkState::Data(_) => unreachable!("data is taken above"),
            }
        }
        (at, Step::More)
    }
}

impl Body {
    fn feed(&mut self, input: &[u8]) -> (usize, Step) {
        match self {
            Self::Length(left) => {
                let take = usize::try_from(*left).map_or(input.len(), |left| left.min(input.len()));
                *left -= take as u64;
                (take, if *left == 0 { Step::Done } else { Step::More })
            }
            Self::Chunked(chunked) => chunked.feed(input),
            Self::UntilClose => (input.len(), Step::More),
        }
    }
}

/// The values of the headers named `name`.
fn values<'h>(headers: &[httparse::Header<'h>], name: &str) -> Vec<&'h [u8]> {
    headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case(name))
        .map(|header| header.value)
        .collect()
}

/// `value` without surrounding spaces and tabs.
fn trim(value: &[u8]) -> &[u8] {
    let start = value
        .iter()
        .position(|b| *b != b' ' && *b != b'\t')
        .unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|b| *b != b' ' && *b != b'\t')
        .map_or(start, |at| at + 1);
    &value[start..end]
}

/// A `Content-Length` value: digits only.
fn content_length(value: &[u8]) -> Option<u64> {
    let value = trim(value);
    if value.is_empty() || value.len() > 19 || !value.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(value).ok()?.parse().ok()
}

/// Whether `headers` ask to upgrade the connection.
fn upgrade(headers: &[httparse::Header<'_>]) -> bool {
    let token = values(headers, "connection").iter().any(|value| {
        value
            .split(|byte| *byte == b',')
            .any(|token| trim(token).eq_ignore_ascii_case(b"upgrade"))
    });
    token && !values(headers, "upgrade").is_empty()
}

/// A request head as far as framing goes.
struct RequestHead {
    end: usize,
    is_head: bool,
    upgrade: bool,
    /// `None`: no body. `Err`: framing that can't be trusted.
    body: Result<Option<Body>, ()>,
}

enum Parsed<T> {
    Partial,
    Invalid,
    Complete(T),
}

fn parse_request(buffer: &[u8]) -> Parsed<RequestHead> {
    let mut storage = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut storage);
    let end = match request.parse(buffer) {
        Ok(httparse::Status::Complete(end)) => end,
        Ok(httparse::Status::Partial) => return Parsed::Partial,
        Err(_) => return Parsed::Invalid,
    };
    let (Some(method), Some(version)) = (request.method, request.version) else {
        return Parsed::Invalid;
    };
    let headers = &*request.headers;
    let encodings = values(headers, "transfer-encoding");
    let lengths = values(headers, "content-length");
    let body = if !encodings.is_empty() {
        // Only one plain `chunked`, on HTTP/1.1, without a length: anything
        // else is how requests are smuggled past a proxy.
        if !lengths.is_empty()
            || encodings.len() != 1
            || version != 1
            || !trim(encodings[0]).eq_ignore_ascii_case(b"chunked")
        {
            Err(())
        } else {
            Ok(Some(Body::Chunked(Chunked::default())))
        }
    } else if lengths.is_empty() {
        Ok(None)
    } else if lengths.len() != 1 {
        Err(())
    } else {
        match content_length(lengths[0]) {
            Some(0) => Ok(None),
            Some(length) => Ok(Some(Body::Length(length))),
            None => Err(()),
        }
    };
    Parsed::Complete(RequestHead {
        end,
        is_head: method == "HEAD",
        upgrade: upgrade(headers),
        body,
    })
}

/// A response head as far as framing goes.
struct ResponseHead {
    end: usize,
    status: u16,
    /// Every `Content-Length` and `Transfer-Encoding`, in order.
    lengths: Vec<Vec<u8>>,
    encodings: Vec<Vec<u8>>,
}

fn parse_response(buffer: &[u8]) -> Parsed<ResponseHead> {
    let mut storage = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut response = httparse::Response::new(&mut storage);
    let end = match response.parse(buffer) {
        Ok(httparse::Status::Complete(end)) => end,
        Ok(httparse::Status::Partial) => return Parsed::Partial,
        Err(_) => return Parsed::Invalid,
    };
    let Some(status) = response.code else {
        return Parsed::Invalid;
    };
    let headers = &*response.headers;
    Parsed::Complete(ResponseHead {
        end,
        status,
        lengths: values(headers, "content-length")
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect(),
        encodings: values(headers, "transfer-encoding")
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect(),
    })
}

impl ResponseHead {
    /// The body of a final response to a request (`HEAD` when
    /// `to_head`), and whether the connection must close after it;
    /// `Err` when it can't be framed.
    fn body(&self, to_head: bool) -> Result<(Option<Body>, bool), ()> {
        if to_head || self.status == 204 || self.status == 304 {
            return Ok((None, false));
        }
        if !self.encodings.is_empty() {
            // Chunked when it is the last coding; a length beside it is
            // ignored (as browsers do), and the connection ends after.
            let last = self
                .encodings
                .iter()
                .flat_map(|value| value.split(|byte| *byte == b','))
                .map(trim)
                .rfind(|token| !token.is_empty());
            let chunked = last.is_some_and(|token| token.eq_ignore_ascii_case(b"chunked"));
            let close = !self.lengths.is_empty();
            return Ok(if chunked {
                (Some(Body::Chunked(Chunked::default())), close)
            } else {
                (Some(Body::UntilClose), true)
            });
        }
        let mut length = None;
        for value in &self.lengths {
            for part in value.split(|byte| *byte == b',') {
                let part = content_length(part).ok_or(())?;
                if length.is_some_and(|length| length != part) {
                    return Err(());
                }
                length = Some(part);
            }
        }
        Ok(match length {
            Some(0) => (None, false),
            Some(length) => (Some(Body::Length(length)), false),
            None => (Some(Body::UntilClose), true),
        })
    }
}

/// The request side.
#[derive(Debug)]
enum Requests {
    Head(Vec<u8>),
    Body {
        body: Body,
        upgrade: bool,
    },
    /// An upgrade request is out: nothing more until its answer.
    AwaitUpgrade,
    Tunnel,
    /// No more requests reach the app.
    Refused,
}

/// The response side.
#[derive(Debug)]
enum Responses {
    Head(Vec<u8>),
    Body {
        body: Body,
        close: bool,
    },
    Tunnel,
    /// Nothing more reaches the browser.
    Ended,
}

/// A request sent and not yet answered.
#[derive(Clone, Copy, Debug)]
struct InFlight {
    is_head: bool,
    upgrade: bool,
}

/// HTTP/1.1 framing of one connection, both ways, without I/O (see the
/// [module documentation](self)).
#[derive(Debug)]
pub struct Framer<R> {
    rules: R,
    requests: Requests,
    responses: Responses,
    in_flight: VecDeque<InFlight>,
    /// End the connection once the requests in flight are answered.
    closing: bool,
}

/// What some request bytes came to.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Fed {
    /// How many of the bytes were taken (the rest wait for an upgrade's
    /// answer).
    pub consumed: usize,
    /// What to send to the app.
    pub out: Vec<u8>,
}

impl<R: Rules> Framer<R> {
    /// A new connection's framing, its heads rewritten by `rules`.
    pub const fn new(rules: R) -> Self {
        Self {
            rules,
            requests: Requests::Head(Vec::new()),
            responses: Responses::Head(Vec::new()),
            in_flight: VecDeque::new(),
            closing: false,
        }
    }

    /// No more requests: the connection ends after the ones in flight.
    fn refuse(&mut self) {
        self.requests = Requests::Refused;
        self.closing = true;
    }

    /// Whether the request side waits for an upgrade's answer.
    #[must_use]
    pub const fn awaiting_upgrade(&self) -> bool {
        matches!(self.requests, Requests::AwaitUpgrade)
    }

    /// Whether nothing more reaches the browser (the connection ends).
    pub fn ended(&mut self) -> bool {
        if self.closing
            && self.in_flight.is_empty()
            && matches!(&self.responses, Responses::Head(buffer) if buffer.is_empty())
        {
            self.responses = Responses::Ended;
        }
        matches!(self.responses, Responses::Ended)
    }

    /// Follow bytes the browser sent: what to send the app.
    pub fn requests(&mut self, input: &[u8]) -> Fed {
        let mut fed = Fed::default();
        while fed.consumed < input.len() {
            let rest = &input[fed.consumed..];
            match &mut self.requests {
                Requests::Tunnel => {
                    fed.out.extend_from_slice(rest);
                    fed.consumed = input.len();
                }
                Requests::Refused => fed.consumed = input.len(),
                Requests::AwaitUpgrade => break,
                Requests::Body { body, upgrade } => {
                    let upgrade = *upgrade;
                    let (used, step) = body.feed(rest);
                    fed.out.extend_from_slice(&rest[..used]);
                    fed.consumed += used;
                    match step {
                        Step::More => {}
                        Step::Done => {
                            self.requests = if upgrade {
                                Requests::AwaitUpgrade
                            } else {
                                Requests::Head(Vec::new())
                            };
                        }
                        Step::Invalid => self.refuse(),
                    }
                }
                Requests::Head(buffer) => {
                    let mut buffer = std::mem::take(buffer);
                    let before = buffer.len();
                    buffer.extend_from_slice(rest);
                    let head = match parse_request(&buffer) {
                        Parsed::Partial => {
                            fed.consumed = input.len();
                            if buffer.len() > MAX_HEAD {
                                self.refuse();
                            } else {
                                self.requests = Requests::Head(buffer);
                            }
                            continue;
                        }
                        Parsed::Invalid => {
                            self.refuse();
                            continue;
                        }
                        Parsed::Complete(head) => head,
                    };
                    fed.consumed += head.end - before;
                    let Ok(body) = head.body else {
                        self.refuse();
                        continue;
                    };
                    if self.closing || self.in_flight.len() >= MAX_PENDING {
                        self.refuse();
                        continue;
                    }
                    let Verdict::Forward(rewritten) = self.rules.request(&buffer[..head.end])
                    else {
                        self.refuse();
                        continue;
                    };
                    // The rewrite may drop an upgrade, never add one.
                    let upgrade = head.upgrade
                        && matches!(parse_request(&rewritten), Parsed::Complete(again) if again.upgrade);
                    fed.out.extend_from_slice(&rewritten);
                    self.in_flight.push_back(InFlight {
                        is_head: head.is_head,
                        upgrade,
                    });
                    self.requests = match body {
                        Some(body) => Requests::Body { body, upgrade },
                        None if upgrade => Requests::AwaitUpgrade,
                        None => Requests::Head(Vec::new()),
                    };
                }
            }
        }
        fed
    }

    /// Answer `502` and end (at a response's head, so nothing of it was
    /// sent yet).
    fn fail(&mut self, out: &mut Vec<u8>) {
        out.extend_from_slice(&bad_gateway());
        self.responses = Responses::Ended;
        self.requests = Requests::Refused;
        self.closing = true;
    }

    /// A final response is complete.
    fn answered(&mut self, close: bool) {
        self.closing |= close;
        self.responses = Responses::Head(Vec::new());
    }

    /// Follow bytes the app sent: what to send the browser.
    pub fn responses(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < input.len() {
            if self.ended() {
                break;
            }
            let rest = &input[at..];
            match &mut self.responses {
                Responses::Ended => break,
                Responses::Tunnel => {
                    out.extend_from_slice(rest);
                    at = input.len();
                }
                Responses::Body { body, close } => {
                    let close = *close;
                    let (used, step) = body.feed(rest);
                    out.extend_from_slice(&rest[..used]);
                    at += used;
                    match step {
                        Step::More => {}
                        Step::Done => self.answered(close),
                        // Part of it was sent: all that is left is to stop.
                        Step::Invalid => {
                            self.responses = Responses::Ended;
                            self.requests = Requests::Refused;
                            self.closing = true;
                        }
                    }
                }
                Responses::Head(buffer) => {
                    let mut buffer = std::mem::take(buffer);
                    let before = buffer.len();
                    buffer.extend_from_slice(rest);
                    let head = match parse_response(&buffer) {
                        Parsed::Partial => {
                            at = input.len();
                            if buffer.len() > MAX_HEAD {
                                self.fail(&mut out);
                            } else {
                                self.responses = Responses::Head(buffer);
                            }
                            continue;
                        }
                        Parsed::Invalid => {
                            self.fail(&mut out);
                            continue;
                        }
                        Parsed::Complete(head) => head,
                    };
                    at += head.end - before;
                    // A response nothing asked for.
                    let Some(asked) = self.in_flight.front().copied() else {
                        self.responses = Responses::Ended;
                        self.closing = true;
                        continue;
                    };
                    let informational = (100..200).contains(&head.status) && head.status != 101;
                    let framing = if informational || head.status == 101 {
                        Ok((None, false))
                    } else {
                        head.body(asked.is_head)
                    };
                    let rewritten = if head.status == 101 && !asked.upgrade {
                        None
                    } else {
                        self.rules.response(&buffer[..head.end], head.status)
                    };
                    let (Ok((body, close)), Some(rewritten)) = (framing, rewritten) else {
                        self.fail(&mut out);
                        continue;
                    };
                    out.extend_from_slice(&rewritten);
                    if informational {
                        continue;
                    }
                    self.in_flight.pop_front();
                    if head.status == 101 {
                        self.responses = Responses::Tunnel;
                        self.requests = Requests::Tunnel;
                        continue;
                    }
                    if asked.upgrade && matches!(self.requests, Requests::AwaitUpgrade) {
                        // Declined: requests go on as before.
                        self.requests = Requests::Head(Vec::new());
                    }
                    match body {
                        None => self.answered(close),
                        Some(body) => {
                            // The connection ends with this response: no
                            // more requests to the app meanwhile.
                            self.closing |= close;
                            self.responses = Responses::Body { body, close };
                        }
                    }
                }
            }
        }
        out
    }

    /// The app closed its side: what to send the browser last.
    pub fn app_closed(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if matches!(&self.responses, Responses::Head(buffer) if !buffer.is_empty()) {
            self.fail(&mut out);
        }
        self.responses = Responses::Ended;
        self.requests = Requests::Refused;
        self.closing = true;
        out
    }
}

/// A stream to an app with every HTTP/1.1 message on it framed and its
/// heads rewritten (see the [module documentation](self)): writes are the
/// browser's requests, reads the app's responses.
pub struct Http1<S, R> {
    inner: S,
    framer: Framer<R>,
    to_app: Vec<u8>,
    to_app_at: usize,
    /// A write taken whose output is still being sent: its result.
    owed: Option<usize>,
    to_browser: Vec<u8>,
    to_browser_at: usize,
    app_closed: bool,
    reader: Option<Waker>,
    writer: Option<Waker>,
}

impl<S, R: Rules> Http1<S, R> {
    /// `inner`, its messages rewritten by `rules`.
    pub const fn new(inner: S, rules: R) -> Self {
        Self {
            inner,
            framer: Framer::new(rules),
            to_app: Vec::new(),
            to_app_at: 0,
            owed: None,
            to_browser: Vec::new(),
            to_browser_at: 0,
            app_closed: false,
            reader: None,
            writer: None,
        }
    }
}

impl<S: AsyncWrite + Unpin, R> Http1<S, R> {
    /// Send what is waiting for the app.
    fn drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.to_app_at < self.to_app.len() {
            match Pin::new(&mut self.inner).poll_write(cx, &self.to_app[self.to_app_at..]) {
                Poll::Ready(Ok(0)) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Poll::Ready(Ok(written)) => self.to_app_at += written,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        }
        self.to_app.clear();
        self.to_app_at = 0;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin, R: Rules> AsyncRead for Http1<S, R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.to_browser_at < this.to_browser.len() {
                let taken = (this.to_browser.len() - this.to_browser_at).min(buf.remaining());
                buf.put_slice(&this.to_browser[this.to_browser_at..this.to_browser_at + taken]);
                this.to_browser_at += taken;
                return Poll::Ready(Ok(()));
            }
            this.to_browser.clear();
            this.to_browser_at = 0;
            if this.app_closed || this.framer.ended() {
                return Poll::Ready(Ok(()));
            }
            let mut chunk = [0; 16 * 1024];
            let mut read = ReadBuf::new(&mut chunk);
            match Pin::new(&mut this.inner).poll_read(cx, &mut read) {
                Poll::Pending => {
                    this.reader = Some(cx.waker().clone());
                    return Poll::Pending;
                }
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) => {}
            }
            let awaiting = this.framer.awaiting_upgrade();
            if read.filled().is_empty() {
                this.app_closed = true;
                this.to_browser = this.framer.app_closed();
            } else {
                this.to_browser = this.framer.responses(read.filled());
            }
            // An upgrade answered: requests may go on.
            if awaiting
                && !this.framer.awaiting_upgrade()
                && let Some(writer) = this.writer.take()
            {
                writer.wake();
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin, R: Rules> AsyncWrite for Http1<S, R> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if let Some(owed) = this.owed {
            std::task::ready!(this.drain(cx))?;
            this.owed = None;
            return Poll::Ready(Ok(owed));
        }
        std::task::ready!(this.drain(cx))?;
        let fed = this.framer.requests(data);
        // A refusal can end the connection now: tell the reader.
        if this.framer.ended()
            && let Some(reader) = this.reader.take()
        {
            reader.wake();
        }
        if fed.consumed == 0 {
            // Waiting for an upgrade's answer.
            this.writer = Some(cx.waker().clone());
            return Poll::Pending;
        }
        this.to_app = fed.out;
        this.to_app_at = 0;
        match this.drain(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(fed.consumed)),
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => {
                this.owed = Some(fed.consumed);
                Poll::Pending
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.drain(cx))?;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.drain(cx))?;
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests;
