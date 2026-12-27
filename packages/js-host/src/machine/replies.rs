//! What a server answers over a connection of a script that asks as a client.
//!
//! Nothing here reads or sends, or knows the time. The script gives what came, one piece after
//! the other, and gets what it means.

use switchy_http_wire::{
    BodyDecoder, BodyKind, Error, HeadReader, Headers, Limits, Parsed, Response, keep_alive,
    response_body,
};

/// What came.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    /// Also those before the answer, with a status below 200, which have nothing after them.
    Head(Box<Response>, Follows),
    Body(Vec<u8>),
    /// The answer is complete, with these trailers.
    End(Headers),
}

/// What follows a head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Follows {
    /// Another head: this was not the answer.
    Head,
    /// A body, maybe an empty one, then [`Reply::End`]. Whether the connection may be used again
    /// after it.
    Body { stays: bool },
    /// Something else than HTTP: [`Replies::rest`].
    Other,
}

enum Reading {
    /// Nothing was asked. Whatever comes is wrong.
    Nothing,
    /// For a request with this method.
    Head(String),
    Body(BodyDecoder),
    /// It is no longer HTTP.
    Other,
}

/// The answers of one connection.
pub struct Replies {
    limits: Limits,
    heads: HeadReader,
    reading: Reading,
    input: Vec<u8>,
    has_ended: bool,
}

impl Replies {
    pub const fn new(limits: Limits) -> Self {
        Self {
            limits,
            heads: HeadReader::new(limits),
            reading: Reading::Nothing,
            input: Vec::new(),
            has_ended: false,
        }
    }

    /// A request with `method` was sent.
    pub fn expect(&mut self, method: String) {
        self.reading = Reading::Head(method);
    }

    pub fn take(&mut self, bytes: &[u8]) {
        self.input.extend_from_slice(bytes);
    }

    /// The server sends no more.
    pub const fn end(&mut self) {
        self.has_ended = true;
    }

    /// What was sent after a head that ended HTTP.
    pub fn rest(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.input)
    }

    /// What came next.
    pub fn read(&mut self) -> Result<Option<Reply>, Error> {
        match &mut self.reading {
            Reading::Nothing if self.input.is_empty() => Ok(None),
            Reading::Nothing => Err(Error::InvalidStartLine),
            Reading::Other => Ok(None),
            Reading::Head(_) => self.head(),
            Reading::Body(_) => self.body(),
        }
    }

    fn head(&mut self) -> Result<Option<Reply>, Error> {
        let Reading::Head(method) = &self.reading else {
            return Ok(None);
        };
        let Parsed::Complete(response, length) = self.heads.response(&self.input)? else {
            return if self.has_ended && !self.input.is_empty() {
                Err(Error::IncompleteBody)
            } else {
                Ok(None)
            };
        };
        let kind = response_body(method, &response)?;
        // As Node, though it may be read: who sits between could read it in the other way.
        let has = |name| response.headers.contains(name);
        if has("transfer-encoding") && has("content-length") {
            return Err(Error::ConflictingFraming);
        }
        let follows = match response.status {
            101 => Follows::Other,
            100..200 => Follows::Head,
            200..300 if method == "CONNECT" => Follows::Other,
            _ => Follows::Body {
                stays: kind != BodyKind::CloseDelimited
                    && keep_alive(response.version, &response.headers),
            },
        };
        self.input.drain(..length);
        match follows {
            Follows::Head => {}
            Follows::Other => self.reading = Reading::Other,
            Follows::Body { .. } => {
                let decoder = BodyDecoder::new(kind, self.limits, None)?.keep_trailers();
                self.reading = Reading::Body(decoder);
            }
        }
        Ok(Some(Reply::Head(Box::new(response), follows)))
    }

    fn body(&mut self) -> Result<Option<Reply>, Error> {
        let Reading::Body(decoder) = &mut self.reading else {
            return Ok(None);
        };
        let mut piece = Vec::new();
        let used = decoder.decode(&self.input, &mut piece)?;
        self.input.drain(..used);
        if !piece.is_empty() {
            return Ok(Some(Reply::Body(piece)));
        }
        if self.has_ended {
            decoder.finish()?;
        }
        if !decoder.is_done() {
            return Ok(None);
        }
        let trailers = decoder.trailers().cloned().unwrap_or_default();
        self.reading = Reading::Nothing;
        if self.input.is_empty() {
            // A connection that waits for the next request holds nothing.
            self.input = Vec::new();
        }
        Ok(Some(Reply::End(trailers)))
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use switchy_http_wire::Limits;

    use super::{Replies, Reply};

    /// What comes of `sent` in pieces of `size`, in words, for requests with `methods`.
    fn told(methods: &[&str], sent: &str, size: usize) -> String {
        let mut replies = Replies::new(Limits::DEFAULT);
        let mut methods = methods.iter();
        let mut out = String::new();
        let mut body = String::new();
        let mut ask = |replies: &mut Replies| {
            if let Some(method) = methods.next() {
                replies.expect((*method).to_string());
            }
        };
        ask(&mut replies);
        let mut pieces = sent.as_bytes().chunks(size);
        loop {
            match replies.read() {
                Ok(Some(Reply::Head(head, follows))) => {
                    write!(out, "{} {} {follows:?};", head.status, head.reason).unwrap();
                }
                Ok(Some(Reply::Body(piece))) => body += std::str::from_utf8(&piece).unwrap(),
                Ok(Some(Reply::End(trailers))) => {
                    write!(out, "{body:?} {};", trailers.len()).unwrap();
                    body.clear();
                    ask(&mut replies);
                }
                Ok(None) => match pieces.next() {
                    Some(piece) => replies.take(piece),
                    None if replies.has_ended => break,
                    None => replies.end(),
                },
                Err(error) => {
                    write!(out, "{error:?}").unwrap();
                    break;
                }
            }
        }
        let rest = replies.rest();
        if !rest.is_empty() {
            write!(out, "rest {}", rest.escape_ascii()).unwrap();
        }
        out
    }

    #[track_caller]
    fn check(methods: &[&str], sent: &str, expected: &str) {
        for size in [1, 2, 3, 7, sent.len().max(1)] {
            assert_eq!(told(methods, sent, size), expected, "in pieces of {size}");
        }
    }

    #[test]
    fn answers_are_read_however_they_come() {
        let ok = "HTTP/1.1 200 OK\r\n";
        check(
            &["GET", "GET"],
            &format!(
                "{ok}Content-Length: 2\r\n\r\nab{ok}Content-Length: 0\r\nConnection: close\r\n\r\n"
            ),
            "200 OK Body { stays: true };\"ab\" 0;200 OK Body { stays: false };\"\" 0;",
        );
        check(
            &["POST"],
            &format!(
                "{ok}Transfer-Encoding: chunked\r\n\r\n2\r\nab\r\n1;x\r\nc\r\n0\r\nA: 1\r\n\r\n"
            ),
            "200 OK Body { stays: true };\"abc\" 1;",
        );
        // Until the end, with nothing that tells its length.
        check(
            &["GET"],
            &format!("{ok}\r\nabc"),
            "200 OK Body { stays: false };\"abc\" 0;",
        );
        check(
            &["HEAD", "GET"],
            &format!("{ok}Content-Length: 5\r\n\r\nHTTP/1.1 304 \r\nContent-Length: 5\r\n\r\n"),
            "200 OK Body { stays: true };\"\" 0;304  Body { stays: true };\"\" 0;",
        );
        check(
            &["GET"],
            &format!(
                "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: a\r\n\r\n{ok}Content-Length: 1\r\n\r\na"
            ),
            "100 Continue Head;103 Early Hints Head;200 OK Body { stays: true };\"a\" 0;",
        );
        check(
            &["GET"],
            "HTTP/1.1 101 Switching Protocols\r\n\r\nraw",
            "101 Switching Protocols Other;rest raw",
        );
        check(
            &["CONNECT"],
            &format!("{ok}Content-Length: 9\r\n\r\nraw"),
            "200 OK Other;rest raw",
        );
    }

    #[test]
    fn what_is_wrong_is_told() {
        let ok = "HTTP/1.1 200 OK\r\n";
        check(
            &["GET"],
            &format!("{ok}Content-Length: 5\r\n\r\nab"),
            "200 OK Body { stays: true };IncompleteBody",
        );
        check(&["GET"], "HTTP/1.1 20", "IncompleteBodyrest HTTP/1.1 20");
        check(&["GET"], "", "");
        let both = format!("{ok}Content-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n");
        assert!(told(&["GET"], &both, 9).starts_with("ConflictingFraming"));
        assert!(told(&["GET"], "SSH-2.0-x\r\n\r\n", 5).starts_with("InvalidStartLine"));
        // An answer that nobody asked for is never the answer of the next request.
        let two = format!("{ok}Content-Length: 0\r\n\r\n").repeat(2);
        let heard = told(&["GET"], &two, two.len());
        assert!(heard.starts_with("200 OK Body { stays: true };\"\" 0;InvalidStartLine"));
    }
}
