//! HTTP/1.1 as a server hears it, without sockets and clocks: bytes and times go in, what they
//! mean comes out.
//!
//! What it holds is bounded: a head, or one piece of a body. More is read from the connection only
//! while there is [`Exchange::room`], so that a client that sends faster than the script reads is
//! slowed down by TCP.

use std::time::Duration;

use switchy_http_wire::{
    BodyDecoder, BodyKind, Error, HeadReader, Headers, Limits, Parsed, Request, keep_alive,
    request_body,
};

/// The most bytes that wait here while a body is read, or while a request is answered.
pub const PIECE: usize = 64 * 1024;
/// How much of a body that nobody reads is thrown away to keep the connection.
const REST: usize = 64 * 1024;

/// What a server allows. A time of zero is no limit.
#[derive(Clone, Copy, Debug)]
pub struct Rules {
    pub limits: Limits,
    /// For a head, from the first byte on. For the first head of a connection, from its start.
    pub head_time: Duration,
    /// For a whole request.
    pub request_time: Duration,
    /// Between an answer and the next request.
    pub idle_time: Duration,
    /// Whether HTTP/1.1 may leave `Host` out.
    pub is_host_optional: bool,
}

/// What came.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Request(Box<Head>),
    /// A piece of the body.
    Body(Vec<u8>),
    /// The body is complete, with these trailers.
    End(Headers),
    /// Nothing more is read. If nobody answers the request, it gets the status of this.
    Trouble(Trouble),
    /// The client sends no more after a whole request, its last, and may be gone.
    Left,
}

/// The start of a request.
#[derive(Debug, PartialEq, Eq)]
pub struct Head {
    pub request: Request,
    /// Whether a body follows, which ends with [`Event::End`].
    pub has_body: bool,
    /// Whether the client allows another request after this one.
    pub stays: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// The client does not speak HTTP, or more than it may.
    Wire(Error),
    /// The head or the request took too long.
    Late,
    /// The client left in the middle of a request.
    Gone,
}

impl Trouble {
    /// The status that tells the client, if it can still hear it.
    pub const fn status(self) -> u16 {
        match self {
            Self::Wire(error) => error.status(),
            Self::Late => 408,
            Self::Gone => 400,
        }
    }
}

/// What becomes of a connection when a request is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum After {
    /// It waits for the next request, or has it already.
    Next,
    /// It closes.
    Close,
}

#[derive(Debug)]
enum Reading {
    Head,
    Body(BodyDecoder),
    /// The rest of a body that is thrown away: so many bytes more, at most.
    Rest(BodyDecoder, usize),
    /// The request is there, and not answered.
    Answering,
    /// Nothing more.
    Over,
}

/// One connection's requests.
#[derive(Debug)]
pub struct Exchange {
    rules: Rules,
    heads: HeadReader,
    reading: Reading,
    input: Vec<u8>,
    /// The client sends no more.
    has_ended: bool,
    /// Whether the client allows another request after this one.
    stays: bool,
    /// When the current head or request started; or the last answer ended, while `is_idle`.
    since: Duration,
    /// Nothing of the next request is there yet.
    is_idle: bool,
}

impl Exchange {
    /// A connection that starts at `now`.
    pub const fn new(rules: Rules, now: Duration) -> Self {
        let heads = HeadReader::new(rules.limits);
        Self {
            rules,
            heads: if rules.is_host_optional {
                heads.host_optional()
            } else {
                heads
            },
            reading: Reading::Head,
            input: Vec::new(),
            has_ended: false,
            stays: true,
            since: now,
            is_idle: false,
        }
    }

    /// How many bytes it takes now.
    pub const fn room(&self) -> usize {
        let most = match self.reading {
            Reading::Over => 0,
            Reading::Head => self.rules.limits.max_head_bytes,
            _ => PIECE,
        };
        if self.has_ended {
            return 0;
        }
        most.saturating_sub(self.input.len())
    }

    /// Takes what the client sent at `now`.
    pub fn take(&mut self, bytes: &[u8], now: Duration) {
        if bytes.is_empty() || matches!(self.reading, Reading::Over) {
            return;
        }
        if self.is_idle {
            (self.is_idle, self.since) = (false, now);
        }
        self.input.extend_from_slice(bytes);
    }

    /// The client sends no more.
    pub const fn end(&mut self) {
        self.has_ended = true;
    }

    /// Whether the client sends no more and all it sent was taken.
    pub const fn has_ended(&self) -> bool {
        self.has_ended
    }

    /// Whether this is between two requests, or before the first: closing it cuts nothing off.
    pub const fn is_idle(&self) -> bool {
        matches!(self.reading, Reading::Head) && self.input.is_empty()
    }

    /// What was sent after the request, for a connection that is no longer for HTTP.
    pub fn leave(&mut self) -> Vec<u8> {
        self.reading = Reading::Over;
        std::mem::take(&mut self.input)
    }

    /// What came next. A body comes only if somebody `reads` it.
    pub fn next(&mut self, reads: bool) -> Option<Event> {
        let next = match &mut self.reading {
            Reading::Head => self.head(),
            Reading::Body(_) if reads => self.body(),
            Reading::Rest(..) => self.rest(),
            Reading::Answering if self.has_ended && self.input.is_empty() => {
                self.leave();
                return Some(Event::Left);
            }
            _ => return None,
        };
        next.unwrap_or_else(|error| Some(self.trouble(Trouble::Wire(error))))
    }

    fn trouble(&mut self, trouble: Trouble) -> Event {
        self.reading = Reading::Over;
        self.input = Vec::new();
        Event::Trouble(trouble)
    }

    fn head(&mut self) -> Result<Option<Event>, Error> {
        let Parsed::Complete(request, length) = self.heads.request(&self.input)? else {
            if !self.has_ended {
                return Ok(None);
            }
            if self.input.is_empty() {
                self.reading = Reading::Over;
                return Ok(None);
            }
            return Ok(Some(self.trouble(Trouble::Gone)));
        };
        let kind = request_body(&request)?;
        self.input.drain(..length);
        self.stays = keep_alive(request.version, &request.headers);
        let has_body = kind != BodyKind::Empty;
        self.reading = if has_body {
            Reading::Body(BodyDecoder::new(kind, self.rules.limits, None)?.keep_trailers())
        } else {
            Reading::Answering
        };
        Ok(Some(Event::Request(Box::new(Head {
            request,
            has_body,
            stays: self.stays,
        }))))
    }

    fn body(&mut self) -> Result<Option<Event>, Error> {
        let Reading::Body(decoder) = &mut self.reading else {
            return Ok(None);
        };
        let mut piece = Vec::new();
        let used = decoder.decode(&self.input, &mut piece)?;
        self.input.drain(..used);
        if !piece.is_empty() {
            return Ok(Some(Event::Body(piece)));
        }
        if decoder.is_done() {
            let trailers = decoder.trailers().cloned().unwrap_or_default();
            self.reading = Reading::Answering;
            return Ok(Some(Event::End(trailers)));
        }
        Ok(self.has_ended.then(|| self.trouble(Trouble::Gone)))
    }

    /// Throws away what is left of a body.
    fn rest(&mut self) -> Result<Option<Event>, Error> {
        let Reading::Rest(decoder, most) = &mut self.reading else {
            return Ok(None);
        };
        let used = decoder.decode(&self.input, &mut Vec::new())?;
        self.input.drain(..used);
        *most = most.saturating_sub(used);
        if decoder.is_done() {
            self.reading = Reading::Head;
            return self.head();
        }
        if *most == 0 || self.has_ended {
            self.leave();
        }
        Ok(None)
    }

    /// The request is answered at `now`; whether the answer `stays`, allows another.
    pub fn answered(&mut self, stays: bool, now: Duration) -> After {
        if !(stays && self.stays) {
            self.leave();
            return After::Close;
        }
        self.reading = match std::mem::replace(&mut self.reading, Reading::Over) {
            Reading::Answering => Reading::Head,
            Reading::Body(decoder) => Reading::Rest(decoder, REST),
            _ => return After::Close,
        };
        self.since = now;
        self.is_idle = self.input.is_empty();
        if self.is_idle {
            // Many connections wait like this, and each holds nothing.
            self.input = Vec::new();
        }
        After::Next
    }

    /// Whether nothing more will come of it.
    pub const fn is_over(&self) -> bool {
        matches!(self.reading, Reading::Over)
    }

    /// When [`Self::late`] is to be asked, if the client sends nothing.
    pub fn deadline(&self) -> Option<Duration> {
        let Rules {
            head_time,
            request_time,
            idle_time,
            ..
        } = self.rules;
        let shorter = |one: Duration, other: Duration| match (one.is_zero(), other.is_zero()) {
            (true, _) => other,
            (_, true) => one,
            _ => one.min(other),
        };
        let time = match self.reading {
            Reading::Head if self.is_idle => idle_time,
            Reading::Head => shorter(head_time, request_time),
            Reading::Body(_) | Reading::Rest(..) => request_time,
            Reading::Answering | Reading::Over => return None,
        };
        (!time.is_zero()).then(|| self.since.saturating_add(time))
    }

    /// Ends it if its time is over at `now`: with trouble, or without a word if it was idle.
    pub fn late(&mut self, now: Duration) -> Option<Event> {
        if self.deadline().is_none_or(|deadline| now < deadline) {
            return None;
        }
        if self.is_idle || matches!(self.reading, Reading::Rest(..)) {
            self.leave();
            return None;
        }
        Some(self.trouble(Trouble::Late))
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::time::Duration;

    use switchy_http_wire::Limits;

    use super::{After, Event, Exchange, PIECE, REST, Rules, Trouble};

    const START: Duration = Duration::from_secs(100);

    fn rules() -> Rules {
        Rules {
            limits: Limits {
                max_head_bytes: 512,
                max_headers: 8,
                max_chunk_line_bytes: 32,
                max_trailer_bytes: 64,
            },
            head_time: Duration::from_secs(60),
            request_time: Duration::from_secs(300),
            idle_time: Duration::from_secs(5),
            is_host_optional: false,
        }
    }

    /// What `exchange` makes of `pieces`, each request answered when it is complete.
    fn heard<'a>(pieces: impl IntoIterator<Item = &'a [u8]>, ends: bool) -> String {
        let mut exchange = Exchange::new(rules(), START);
        let (mut out, mut body) = (String::new(), Vec::new());
        let mut hear = |exchange: &mut Exchange| {
            while let Some(event) = exchange.next(true) {
                let is_complete = match event {
                    Event::Request(head) => {
                        let (request, stays) = (&head.request, head.stays);
                        write!(out, "{} {} {stays}", request.method, request.target).unwrap();
                        !head.has_body
                    }
                    Event::Body(piece) => {
                        body.extend(piece);
                        false
                    }
                    Event::End(trailers) => {
                        let text = String::from_utf8(std::mem::take(&mut body)).unwrap();
                        write!(out, " {text:?}").unwrap();
                        for (name, value) in trailers.iter() {
                            write!(out, " {name}={}", value.escape_ascii()).unwrap();
                        }
                        true
                    }
                    Event::Left => unreachable!("it is answered at once"),
                    Event::Trouble(trouble) => {
                        write!(out, "{trouble:?} {}", trouble.status()).unwrap();
                        false
                    }
                };
                if is_complete {
                    out.push('\n');
                    exchange.answered(true, START);
                }
            }
        };
        for piece in pieces {
            for part in piece.chunks(512) {
                assert!(exchange.is_over() || exchange.room() > 0);
                exchange.take(part, START);
                hear(&mut exchange);
            }
        }
        if ends {
            exchange.end();
            hear(&mut exchange);
        }
        assert!(!ends || exchange.is_over());
        out
    }

    /// Streams of a client, and what is heard of them.
    const STREAMS: &[(&str, &str)] = &[
        ("", ""),
        ("GET / HTTP/1.1\r\nHost: a\r\n\r\n", "GET / true\n"),
        (
            "\r\nPOST /a HTTP/1.1\r\nHost: a\r\nContent-Length: 5\r\n\r\nhelloGET /b HTTP/1.1\r\nHost: a\r\n\r\n",
            "POST /a true \"hello\"\nGET /b true\n",
        ),
        (
            "POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x\r\nde\r\n0\r\nX: 1\r\n\r\nGET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\nGET /never HTTP/1.1\r\n",
            "POST / true \"abcde\" X=1\nGET / false\n",
        ),
        ("GET / HTTP/1.0\r\n\r\nGET", "GET / false\n"),
        ("GET / HTTP/1.1\r\n\r\n", "Wire(HostField) 400"),
        ("GET / HTTP/1.1\r\nHo", "Gone 400"),
        (
            "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 5\r\n\r\nhel",
            "POST / trueGone 400",
        ),
        (
            "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            "Wire(ConflictingFraming) 400",
        ),
        (
            "POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\nx\r\n",
            "POST / trueWire(InvalidChunk) 400",
        ),
        ("GET / HTTP/1.1\nHost: a\n\n", "Wire(BareLineEnding) 400"),
    ];

    #[test]
    fn every_cut_gives_the_same() {
        for (stream, expected) in STREAMS {
            let bytes = stream.as_bytes();
            assert_eq!(heard([bytes], true), *expected, "{stream:?}");
            assert_eq!(heard(bytes.chunks(1), true), *expected, "{stream:?}");
            for at in 0..bytes.len() {
                let cut = [&bytes[..at], &bytes[at..]];
                assert_eq!(heard(cut, true), *expected, "{stream:?} {at}");
            }
        }
    }

    #[test]
    fn no_bytes_are_too_much() {
        // (A generator of its own, for the same bytes each time.)
        let mut state = 1_u64;
        let mut random = |below: usize| {
            state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(11);
            usize::try_from(state >> 33).unwrap() % below
        };
        for _ in 0..3000 {
            let (stream, _) = STREAMS[random(STREAMS.len())];
            let mut bytes = stream.repeat(1 + random(3)).into_bytes();
            for _ in 0..random(4) {
                if !bytes.is_empty() {
                    let at = random(bytes.len());
                    match random(3) {
                        0 => bytes[at] = u8::try_from(random(256)).unwrap(),
                        1 => drop(bytes.remove(at)),
                        _ => bytes.insert(at, b"\r\n 0:"[random(5)]),
                    }
                }
            }
            let mut exchange = Exchange::new(rules(), START);
            let mut at = 0;
            while at < bytes.len() && !exchange.is_over() {
                let size = (1 + random(40)).min(bytes.len() - at).min(exchange.room());
                assert!(size > 0);
                exchange.take(&bytes[at..at + size], START);
                at += size;
                while let Some(event) = exchange.next(true) {
                    if matches!(&event, Event::Request(head) if !head.has_body)
                        || matches!(event, Event::End(_))
                    {
                        exchange.answered(true, START);
                    }
                }
            }
        }
    }

    #[test]
    fn what_waits_here_is_bounded() {
        let mut exchange = Exchange::new(rules(), START);
        assert_eq!(exchange.room(), 512);
        exchange.take(&[b'a'; 512], START);
        assert_eq!(exchange.room(), 0);
        let Some(Event::Trouble(trouble)) = exchange.next(true) else {
            panic!("no trouble");
        };
        assert_eq!(trouble.status(), 431);
        assert_eq!((exchange.room(), exchange.is_over()), (0, true));

        // A body that nobody reads.
        let mut exchange = Exchange::new(rules(), START);
        let head = b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 1000000\r\n\r\n";
        exchange.take(head, START);
        assert!(matches!(exchange.next(false), Some(Event::Request(_))));
        exchange.take(&vec![0; PIECE], START);
        assert_eq!((exchange.next(false), exchange.room()), (None, 0));
        // It is not worth it to throw all that away.
        assert_eq!(exchange.answered(true, START), After::Next);
        let mut thrown = 0;
        while !exchange.is_over() {
            assert_eq!(exchange.next(false), None);
            let room = exchange.room();
            exchange.take(&vec![0; room], START);
            thrown += room;
        }
        assert!(thrown <= REST);
    }

    #[test]
    fn a_rest_that_is_short_keeps_the_connection() {
        let mut exchange = Exchange::new(rules(), START);
        exchange.take(
            b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 9\r\n\r\nabc",
            START,
        );
        assert!(matches!(exchange.next(false), Some(Event::Request(_))));
        assert_eq!(exchange.answered(true, START), After::Next);
        assert_eq!(exchange.next(false), None);
        exchange.take(b"defghiGET /next HTTP/1.1\r\nHost: a\r\n\r\n", START);
        assert!(matches!(exchange.next(false), Some(Event::Request(_))));
        assert_eq!(exchange.answered(false, START), After::Close);
        assert!(exchange.is_over());
    }

    #[test]
    fn a_client_that_leaves_before_the_answer_is_noticed() {
        let mut exchange = Exchange::new(rules(), START);
        exchange.take(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n", START);
        assert!(matches!(exchange.next(false), Some(Event::Request(_))));
        assert_eq!(exchange.next(false), None);
        exchange.end();
        assert_eq!(exchange.next(false), Some(Event::Left));
        assert_eq!((exchange.next(false), exchange.is_over()), (None, true));
        assert_eq!(exchange.answered(true, START), After::Close);
    }

    #[test]
    fn a_client_that_leaves_gets_all_answers() {
        let mut exchange = Exchange::new(rules(), START);
        exchange.take(&b"GET / HTTP/1.1\r\nHost: a\r\n\r\n".repeat(2), START);
        exchange.end();
        assert!(matches!(exchange.next(false), Some(Event::Request(_))));
        assert_eq!(exchange.next(false), None);
        assert_eq!(exchange.answered(true, START), After::Next);
        assert!(matches!(exchange.next(false), Some(Event::Request(_))));
        assert_eq!(exchange.next(false), Some(Event::Left));
    }

    #[test]
    fn time_runs_out() {
        let at = |seconds| START + Duration::from_secs(seconds);
        // Nothing comes at all.
        let mut exchange = Exchange::new(rules(), START);
        assert_eq!(exchange.deadline(), Some(at(60)));
        assert_eq!(exchange.late(at(59)), None);
        assert_eq!(exchange.late(at(60)), Some(Event::Trouble(Trouble::Late)));
        assert!(exchange.is_over());

        // A body that does not end.
        let mut exchange = Exchange::new(rules(), START);
        exchange.take(
            b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 2\r\n\r\n",
            at(1),
        );
        assert!(matches!(exchange.next(true), Some(Event::Request(_))));
        assert_eq!(exchange.deadline(), Some(at(300)));
        exchange.take(b"ab", at(2));
        assert!(matches!(exchange.next(true), Some(Event::Body(_))));
        assert!(matches!(exchange.next(true), Some(Event::End(_))));
        // The script may take its time.
        assert_eq!(exchange.deadline(), None);
        assert_eq!(exchange.answered(true, at(1000)), After::Next);
        assert_eq!(exchange.deadline(), Some(at(1005)));
        // The next head has its own time.
        exchange.take(b"G", at(1004));
        assert_eq!(exchange.deadline(), Some(at(1064)));
        assert_eq!(exchange.late(at(1064)), Some(Event::Trouble(Trouble::Late)));

        // Between two requests it ends without a word.
        let mut exchange = Exchange::new(rules(), START);
        exchange.take(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n", START);
        assert!(matches!(exchange.next(true), Some(Event::Request(_))));
        assert_eq!(exchange.answered(true, START), After::Next);
        assert_eq!((exchange.late(at(5)), exchange.is_over()), (None, true));

        let none = Rules {
            head_time: Duration::ZERO,
            request_time: Duration::ZERO,
            ..rules()
        };
        assert_eq!(Exchange::new(none, START).deadline(), None);
    }
}
