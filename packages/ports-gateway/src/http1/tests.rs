use super::*;

/// Marks every head it sees, so a test can tell which ones were rewritten;
/// refuses requests to `/refuse`.
#[derive(Default)]
struct Marking {
    requests: usize,
    responses: usize,
}

/// `head` with `name: n` inserted before its blank line.
fn mark(head: &[u8], name: &str, n: usize) -> Vec<u8> {
    let end = if head.ends_with(b"\r\n\r\n") {
        head.len() - 2
    } else {
        head.len() - 1
    };
    let mut out = head[..end].to_vec();
    out.extend_from_slice(format!("{name}: {n}\r\n").as_bytes());
    out.extend_from_slice(&head[end..]);
    out
}

impl Rules for Marking {
    fn request(&mut self, head: &[u8]) -> Verdict {
        if head.windows(8).any(|window| window == b"/refuse ") {
            return Verdict::Refuse;
        }
        self.requests += 1;
        Verdict::Forward(mark(head, "X-Req", self.requests))
    }

    fn response(&mut self, head: &[u8], _status: u16) -> Option<Vec<u8>> {
        self.responses += 1;
        Some(mark(head, "X-Res", self.responses))
    }
}

fn new_framer() -> Framer<Marking> {
    Framer::new(Marking::default())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Feed `input` one byte at a time, as the slowest network would.
fn requests_bytewise(framer: &mut Framer<Marking>, input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for byte in input {
        let fed = framer.requests(std::slice::from_ref(byte));
        out.extend(fed.out);
    }
    out
}

fn responses_bytewise(framer: &mut Framer<Marking>, input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for byte in input {
        out.extend(framer.responses(std::slice::from_ref(byte)));
    }
    out
}

#[test]
fn every_message_on_a_kept_alive_connection_is_rewritten() {
    let mut framer = new_framer();
    let first = b"POST /a HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhello";
    let fed = framer.requests(first);
    assert_eq!(fed.consumed, first.len());
    assert_eq!(
        text(&fed.out),
        "POST /a HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nX-Req: 1\r\n\r\nhello"
    );
    let out = framer.responses(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    assert_eq!(
        text(&out),
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-Res: 1\r\n\r\nok"
    );
    // The second request on the connection: rewritten too, and a body that
    // looks like a head is only a body.
    let body = "GET /admin HTTP/1.1\r\n\r\n";
    let second = format!(
        "POST /b HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let second = second.as_bytes();
    let out = framer.requests(&second[..second.len() - 4]).out;
    let out = [out, framer.requests(&second[second.len() - 4..]).out].concat();
    assert!(text(&out).contains("X-Req: 2"), "{}", text(&out));
    assert_eq!(text(&out).matches("X-Req").count(), 1, "{}", text(&out));
    let out = framer.responses(b"HTTP/1.1 204 No Content\r\n\r\n");
    assert!(text(&out).contains("X-Res: 2"));
    assert!(!framer.ended());
}

#[test]
fn heads_split_across_reads_are_found() {
    let mut framer = new_framer();
    let out = requests_bytewise(
        &mut framer,
        b"GET / HTTP/1.1\r\nHost: x\r\n\r\nGET /2 HTTP/1.1\nHost: x\n\n",
    );
    assert_eq!(text(&out).matches("X-Req").count(), 2, "{}", text(&out));
    let out = responses_bytewise(
        &mut framer,
        b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\naHTTP/1.1 200 OK\nContent-Length: 1\n\nb",
    );
    assert_eq!(text(&out).matches("X-Res").count(), 2, "{}", text(&out));
    assert!(text(&out).ends_with("\n\nb"), "{}", text(&out));
}

#[test]
fn chunked_bodies_with_trailers_are_followed_both_ways() {
    let mut framer = new_framer();
    let request = b"POST /up HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n\
                    5;ext=1\r\nhello\r\n10\r\nGET / HTTP/1.1\r\n\r\n0\r\nX-Trailer: GET / HTTP/1.1\r\n\r\n\
                    GET /next HTTP/1.1\r\nHost: x\r\n\r\n";
    let out = requests_bytewise(&mut framer, request);
    assert_eq!(text(&out).matches("X-Req").count(), 2, "{}", text(&out));
    assert!(
        text(&out).contains("GET /next HTTP/1.1\r\nHost: x\r\nX-Req: 2"),
        "{}",
        text(&out)
    );
    let response = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                     3\r\nabc\r\n0\r\nTrailer: x\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
    let out = responses_bytewise(&mut framer, response);
    assert_eq!(text(&out).matches("X-Res").count(), 2, "{}", text(&out));
}

#[test]
fn pipelined_requests_are_paired_with_their_responses() {
    let mut framer = new_framer();
    let fed =
        framer.requests(b"HEAD / HTTP/1.1\r\nHost: x\r\n\r\nGET / HTTP/1.1\r\nHost: x\r\n\r\n");
    assert_eq!(text(&fed.out).matches("X-Req").count(), 2);
    // The answer to HEAD has a length but no body: the next bytes are the
    // next response's head.
    let out = framer.responses(
        b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi",
    );
    assert_eq!(text(&out).matches("X-Res").count(), 2, "{}", text(&out));
    assert!(text(&out).ends_with("\r\n\r\nhi"));
}

#[test]
fn informational_responses_come_before_the_final_one() {
    let mut framer = new_framer();
    let fed = framer.requests(
        b"PUT /f HTTP/1.1\r\nHost: x\r\nExpect: 100-continue\r\nContent-Length: 3\r\n\r\n",
    );
    assert!(text(&fed.out).contains("X-Req: 1"));
    let out = framer.responses(b"HTTP/1.1 100 Continue\r\n\r\n");
    assert!(text(&out).contains("X-Res: 1"));
    assert_eq!(framer.requests(b"abc").out, b"abc");
    let out = framer.responses(
        b"HTTP/1.1 103 Early Hints\r\nLink: </s.css>\r\n\r\nHTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n",
    );
    assert_eq!(text(&out).matches("X-Res").count(), 2, "{}", text(&out));
    // Both answered the one request: a next one is the next request.
    let fed = framer.requests(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(text(&fed.out).contains("X-Req: 2"));
    let out = framer.responses(b"HTTP/1.1 304 Not Modified\r\nContent-Length: 50\r\n\r\n");
    assert!(text(&out).contains("X-Res: 4"));
    // 304 has no body, whatever its length says.
    let fed = framer.requests(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(text(&fed.out).contains("X-Req: 3"));
    let out = framer.responses(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
    assert!(text(&out).contains("X-Res: 5"));
}

#[test]
fn an_upgrade_after_kept_alive_requests_becomes_a_tunnel() {
    let mut framer = new_framer();
    framer.requests(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    framer.responses(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
    let upgrade =
        b"GET /ws HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n";
    let early = b"GET /admin HTTP/1.1\r\n\r\n";
    let fed = framer.requests(&[&upgrade[..], &early[..]].concat());
    // Nothing past the upgrade request is taken before its answer.
    assert_eq!(fed.consumed, upgrade.len());
    assert!(framer.awaiting_upgrade());
    assert_eq!(framer.requests(early).consumed, 0);
    let out = framer
        .responses(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n\x81\x02hi");
    assert!(text(&out).contains("X-Res: 2"));
    assert!(out.ends_with(b"\x81\x02hi"));
    // A tunnel now: bytes pass as they are.
    assert_eq!(framer.requests(early).out, early);
    assert_eq!(
        framer.responses(b"HTTP/1.1 200 OK\r\n\r\n"),
        b"HTTP/1.1 200 OK\r\n\r\n"
    );
}

#[test]
fn a_declined_upgrade_goes_back_to_requests() {
    let mut framer = new_framer();
    framer.requests(
        b"GET /ws HTTP/1.1\r\nHost: x\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\r\n",
    );
    assert!(framer.awaiting_upgrade());
    framer.responses(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
    assert!(!framer.awaiting_upgrade());
    let fed = framer.requests(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(text(&fed.out).contains("X-Req: 2"));
    // A 101 nobody asked for can't be relayed.
    let out = framer.responses(b"HTTP/1.1 101 Switching Protocols\r\n\r\n");
    assert_eq!(out, bad_gateway());
    assert!(framer.ended());
}

/// A request smuggled behind `first` would reach the app unrewritten if
/// the framer and the app disagreed on where `first` ends: so it must
/// refuse, passing nothing.
fn refused(first: &[u8]) {
    let mut framer = new_framer();
    let smuggled = b"GET /admin HTTP/1.1\r\nHost: x\r\n\r\n";
    let fed = framer.requests(&[first, &smuggled[..]].concat());
    assert_eq!(fed.out, Vec::<u8>::new(), "{}", text(&fed.out));
    assert!(framer.ended(), "{}", text(first));
    // Nothing more passes either.
    assert_eq!(framer.requests(smuggled).out, Vec::<u8>::new());
}

#[test]
fn ambiguous_framing_is_refused_never_passed() {
    // CL.TE and TE.CL.
    refused(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 6\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n");
    refused(b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nContent-Length: 3\r\n\r\n8\r\nSMUGGLED\r\n0\r\n\r\n");
    // Duplicate or odd lengths.
    refused(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\nContent-Length: 4\r\n\r\nabcd");
    refused(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\nContent-Length: 40\r\n\r\nabcd");
    refused(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 4, 4\r\n\r\nabcd");
    refused(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: +4\r\n\r\nabcd");
    refused(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 0x4\r\n\r\nabcd");
    // Obfuscated transfer codings.
    refused(b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: xchunked\r\n\r\n");
    refused(b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked, identity\r\n\r\n");
    refused(b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: identity\r\nTransfer-Encoding: chunked\r\n\r\n");
    refused(b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding : chunked\r\n\r\n");
    refused(b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding:\x0bchunked\r\n\r\n");
    refused(b"POST / HTTP/1.0\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n");
    // Malformed chunks: the head passed, nothing after it does.
    for body in [
        &b" 5\r\nhello\r\n0\r\n\r\n"[..],
        b"0x5\r\nhello\r\n0\r\n\r\n",
        b"3\r\nhello\r\n0\r\n\r\n",
    ] {
        let mut framer = new_framer();
        let head = b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n";
        let smuggled = b"GET /admin HTTP/1.1\r\nHost: x\r\n\r\n";
        let out = framer
            .requests(&[&head[..], body, &smuggled[..]].concat())
            .out;
        assert!(!text(&out).contains("/admin"), "{}", text(&out));
        assert_eq!(framer.requests(smuggled).out, Vec::<u8>::new());
    }
    // Not HTTP at all.
    refused(b"\x16\x03\x01\x02\x00junk\r\n\r\n");
}

#[test]
fn a_refusal_ends_the_connection_after_the_answers_in_flight() {
    let mut framer = new_framer();
    let fed = framer
        .requests(b"GET /slow HTTP/1.1\r\nHost: x\r\n\r\nGET /refuse HTTP/1.1\r\nHost: x\r\n\r\n");
    assert_eq!(text(&fed.out).matches("X-Req").count(), 1);
    assert!(!framer.ended(), "the first is still owed its answer");
    let out =
        framer.responses(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nokHTTP/1.1 200 OK\r\n\r\n");
    assert!(text(&out).ends_with("\r\n\r\nok"), "{}", text(&out));
    assert!(framer.ended());
}

#[test]
fn oversized_heads_close_and_unreadable_responses_are_502() {
    let mut framer = new_framer();
    let mut long = b"GET / HTTP/1.1\r\nX: ".to_vec();
    long.resize(MAX_HEAD + 1, b'a');
    assert_eq!(framer.requests(&long).out, Vec::<u8>::new());
    assert!(framer.ended());

    let mut framer = new_framer();
    framer.requests(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    let mut long = b"HTTP/1.1 200 OK\r\nX: ".to_vec();
    long.resize(MAX_HEAD + 1, b'a');
    assert_eq!(framer.responses(&long), bad_gateway());
    assert!(framer.ended());

    let mut framer = new_framer();
    framer.requests(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    assert_eq!(framer.responses(b"garbage\r\n\r\n"), bad_gateway());

    let mut framer = new_framer();
    framer.requests(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    framer.responses(b"HTTP/1.1 200 OK\r\nSet-Coo");
    assert_eq!(framer.app_closed(), bad_gateway());
}

#[test]
fn a_body_until_close_ends_the_connection() {
    let mut framer = new_framer();
    framer.requests(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    let out = framer.responses(b"HTTP/1.1 200 OK\r\n\r\nHTTP/1.1 200 OK\r\nX: not a head\r\n\r\n");
    // All of it is the first response's body.
    assert_eq!(text(&out).matches("X-Res").count(), 1);
    assert!(text(&out).ends_with("X: not a head\r\n\r\n"));
    // Later requests don't reach the app.
    assert_eq!(
        framer.requests(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").out,
        Vec::<u8>::new()
    );
    framer.app_closed();
    assert!(framer.ended());
}

#[test]
fn a_response_with_length_and_chunked_is_read_chunked_then_closed() {
    let mut framer = new_framer();
    framer.requests(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    let out = framer.responses(
        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\n\r\n",
    );
    assert!(text(&out).ends_with("0\r\n\r\n"));
    assert!(framer.ended());
}

#[test]
fn too_many_requests_in_flight_are_refused() {
    let mut framer = new_framer();
    let one = b"GET / HTTP/1.1\r\nHost: x\r\n\r\n";
    let out = framer.requests(&one.repeat(MAX_PENDING + 1)).out;
    assert_eq!(text(&out).matches("X-Req").count(), MAX_PENDING);
}

/// An app answering each request it reads with its request line, kept
/// alive.
async fn app<S: AsyncRead + AsyncWrite + Unpin>(mut socket: S) {
    use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut buffer = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        while let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let head: Vec<u8> = buffer.drain(..end + 4).collect();
            let line = text(&head).lines().next().unwrap_or("").to_owned();
            let seen = text(&head).contains("X-Req");
            let body = format!("{line} seen={seen}");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            if socket.write_all(response.as_bytes()).await.is_err() {
                return;
            }
        }
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
}

#[switchy_async::test]
async fn a_kept_alive_stream_rewrites_every_message() {
    use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let (near, far) = switchy_async::io::duplex(64 * 1024);
    let server = switchy_async::task::spawn(app(far));
    let mut stream = Http1::new(near, Marking::default());
    let mut seen = String::new();
    for path in ["/one", "/two", "/three"] {
        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut chunk = [0; 1024];
        let read = stream.read(&mut chunk).await.unwrap();
        seen.push_str(&text(&chunk[..read]));
    }
    assert_eq!(seen.matches("seen=true").count(), 3, "{seen}");
    assert_eq!(seen.matches("X-Res").count(), 3, "{seen}");
    // A refused request ends the stream.
    stream
        .write_all(b"GET /refuse HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).await.unwrap();
    assert_eq!(rest, Vec::<u8>::new(), "{}", text(&rest));
    drop(stream);
    server.await.unwrap();
}
