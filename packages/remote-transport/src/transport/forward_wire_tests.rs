//! The bytes `bmux/forward/1` puts on the wire and the text it reports,
//! pinned: every bmux release must read what older ones write, both ways,
//! on a plain forward connection and on a link's forward streams.
use super::*;
use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// A target `resolve` maps `name` to, or the refusal it answers with.
fn fixed(answers: Vec<(&'static str, std::result::Result<Target, Refusal>)>) -> Resolve {
    let answers = Arc::new(answers);
    Arc::new(move |target: String| {
        let answers = Arc::clone(&answers);
        Box::pin(async move {
            answers
                .iter()
                .find(|(name, _)| *name == target)
                .map_or(Err(Refusal::NotFound), |(_, answer)| answer.clone())
        })
    })
}

/// What a host serving `resolve` with `permits` streams writes back for
/// `request` (after which the client finishes its side).
async fn host_bytes(request: &[u8], resolve: Resolve, permits: usize) -> Vec<u8> {
    let (near, mut far) = tokio::io::duplex(64 * 1024);
    let streams = forwarding(permits);
    let served = crate::host_scope(serve_on(near, resolve, &streams));
    let client = async {
        // A busy host answers without reading the request.
        let _ = far.write_all(request).await;
        let _ = far.shutdown().await;
        let mut answer = Vec::new();
        far.read_to_end(&mut answer).await.unwrap();
        answer
    };
    let ((), answer) = tokio::join!(served, client);
    answer
}

/// What a client asking for `target` writes, and what it makes of `answer`.
async fn client_exchange(
    target: &str,
    answer: &[u8],
) -> (Vec<u8>, Result<std::result::Result<bool, Refusal>>) {
    let (near, mut far) = tokio::io::duplex(64 * 1024);
    far.write_all(answer).await.unwrap();
    far.shutdown().await.unwrap();
    let outcome = request_on(near, target)
        .await
        .map(|answer| answer.map(|forwarded| forwarded.datagrams));
    let mut request = Vec::new();
    far.read_to_end(&mut request).await.unwrap();
    (request, outcome)
}

async fn tcp_echo() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut read, mut write) = socket.split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
                let _ = write.shutdown().await;
            });
        }
    });
    address
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_is_its_version_its_length_and_its_name() {
    let (request, _) = client_exchange("echo", &[OPEN]).await;
    assert_eq!(request, [1, 0, 4, b'e', b'c', b'h', b'o']);
    let longest = "x".repeat(MAX_TARGET);
    let (request, _) = client_exchange(&longest, &[OPEN]).await;
    assert_eq!(&request[..3], [1, 1, 0]);
    assert_eq!(request.len(), 3 + MAX_TARGET);
    let (request, _) = client_exchange("é", &[OPEN]).await;
    assert_eq!(request, [1, 0, 2, 0xc3, 0xa9]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_reads_every_answer_the_host_writes() {
    let cases: Vec<(&[u8], std::result::Result<bool, Refusal>)> = vec![
        (&[0], Ok(false)),
        (&[5], Ok(true)),
        (&[1, 0, 0], Err(Refusal::NotFound)),
        (&[2, 0, 0], Err(Refusal::Forbidden)),
        (&[3, 0, 0], Err(Refusal::Unavailable(String::new()))),
        (
            &[3, 0, 4, b'd', b'o', b'w', b'n'],
            Err(Refusal::Unavailable("down".to_owned())),
        ),
        (&[4, 0, 0], Err(Refusal::Busy)),
        // An invalid reason is read lossily.
        (
            &[3, 0, 2, 0xff, b'x'],
            Err(Refusal::Unavailable("\u{fffd}x".to_owned())),
        ),
    ];
    for (answer, expected) in cases {
        let (_, outcome) = client_exchange("echo", answer).await;
        assert_eq!(outcome.unwrap(), expected, "answer {answer:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_rejects_answers_it_cannot_read() {
    let mut too_long = vec![3];
    too_long.extend_from_slice(&u16::try_from(MAX_REASON + 1).unwrap().to_be_bytes());
    too_long.extend(std::iter::repeat_n(b'x', MAX_REASON + 1));
    for (answer, error) in [
        (&too_long[..], "forward refusal reason is too long"),
        (&[], "unexpected end of file"),
        (&[3, 0][..], "unexpected end of file"),
    ] {
        let (_, outcome) = client_exchange("echo", answer).await;
        let message = format!("{:#}", outcome.unwrap_err());
        assert!(message.contains(error), "{message}");
    }
    // Names outside 1..=MAX_TARGET bytes never reach the host.
    for target in [String::new(), "x".repeat(MAX_TARGET + 1)] {
        let (request, outcome) = client_exchange(&target, &[OPEN]).await;
        assert_eq!(request, Vec::<u8>::new());
        assert_eq!(
            format!("{:#}", outcome.unwrap_err()),
            "forward target must be 1..=256 bytes"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_writes_each_answer() {
    let echo = tcp_echo().await;
    let closed = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    };
    let resolve = || {
        fixed(vec![
            ("echo", Ok(Target::Tcp(echo))),
            ("closed", Ok(Target::Tcp(closed))),
            ("secret", Err(Refusal::Forbidden)),
            ("down", Err(Refusal::Unavailable("down".to_owned()))),
            ("long", Err(Refusal::Unavailable("é".repeat(200)))),
        ])
    };
    // Joined: OPEN, then the target's bytes.
    let mut request = vec![1, 0, 4];
    request.extend_from_slice(b"echo");
    request.extend_from_slice(b"hello");
    assert_eq!(
        host_bytes(&request, resolve(), 1).await,
        [&[0][..], b"hello"].concat()
    );
    let refusal = |name: &str| {
        let mut request = vec![1, 0, u8::try_from(name.len()).unwrap()];
        request.extend_from_slice(name.as_bytes());
        request
    };
    assert_eq!(
        host_bytes(&refusal("nothing"), resolve(), 1).await,
        [1, 0, 0]
    );
    assert_eq!(
        host_bytes(&refusal("secret"), resolve(), 1).await,
        [2, 0, 0]
    );
    assert_eq!(
        host_bytes(&refusal("down"), resolve(), 1).await,
        [3, 0, 4, b'd', b'o', b'w', b'n']
    );
    // A reason is cut to MAX_REASON bytes on a character boundary.
    let long = host_bytes(&refusal("long"), resolve(), 1).await;
    assert_eq!(&long[..3], [3, 1, 0]);
    assert_eq!(long.len(), 3 + MAX_REASON);
    // A target nothing listens on is unavailable, with the reason.
    let closed_answer = host_bytes(&refusal("closed"), resolve(), 1).await;
    assert_eq!(closed_answer[0], 3);
    let reason = String::from_utf8(closed_answer[3..].to_vec()).unwrap();
    assert!(
        reason.starts_with("not accepting connections ("),
        "{reason}"
    );
    // Without a permit: busy, before the request is read.
    assert_eq!(host_bytes(&refusal("echo"), resolve(), 0).await, [4, 0, 0]);
    assert_eq!(host_bytes(&[], resolve(), 0).await, [4, 0, 0]);
    // A request the host can't read ends the stream unanswered.
    for unreadable in [
        &[2, 0, 4, b'e', b'c', b'h', b'o'][..],
        &[1, 0, 0],
        &[1, 1, 1],
        &[1, 0, 1, 0xff],
        &[1, 0, 4, b'e'],
    ] {
        assert_eq!(
            host_bytes(unreadable, resolve(), 1).await,
            Vec::<u8>::new(),
            "{unreadable:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_udp_target_is_answered_open_datagrams_and_framed() {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buffer = vec![0; MAX_DATAGRAM];
        while let Ok((length, peer)) = socket.recv_from(&mut buffer).await {
            let mut reply = buffer[..length].to_vec();
            reply.reverse();
            let _ = socket.send_to(&reply, peer).await;
        }
    });
    let resolve = fixed(vec![("udp", Ok(Target::Udp(address)))]);
    let (near, mut far) = tokio::io::duplex(64 * 1024);
    let streams = forwarding(1);
    let served = tokio::spawn(crate::host_scope(async move {
        serve_on(near, resolve, &streams).await;
    }));
    far.write_all(&[1, 0, 3, b'u', b'd', b'p']).await.unwrap();
    far.write_all(&[0, 3, b'a', b'b', b'c']).await.unwrap();
    let mut answer = [0; 6];
    far.read_exact(&mut answer).await.unwrap();
    assert_eq!(answer, [5, 0, 3, b'c', b'b', b'a']);
    far.shutdown().await.unwrap();
    let mut rest = Vec::new();
    far.read_to_end(&mut rest).await.unwrap();
    assert_eq!(rest, Vec::<u8>::new());
    served.await.unwrap();
}

#[test]
fn datagrams_are_framed_by_their_length() {
    assert_eq!(encode_datagram(b"abc").unwrap(), [0, 3, b'a', b'b', b'c']);
    assert_eq!(encode_datagram(b"").unwrap(), [0, 0]);
    let largest = vec![7; MAX_DATAGRAM];
    assert_eq!(&encode_datagram(&largest).unwrap()[..2], [0xff, 0xff]);
    assert_eq!(encode_datagram(&vec![0; MAX_DATAGRAM + 1]), None);
}

#[tokio::test]
async fn framed_datagrams_read_back_until_the_stream_ends() {
    let frames: &[u8] = &[0, 3, b'a', b'b', b'c', 0, 0, 0, 1, b'z'];
    let mut reader = frames;
    assert_eq!(read_datagram(&mut reader).await.unwrap().unwrap(), b"abc");
    assert_eq!(read_datagram(&mut reader).await.unwrap().unwrap(), b"");
    assert_eq!(read_datagram(&mut reader).await.unwrap().unwrap(), b"z");
    assert_eq!(read_datagram(&mut reader).await.unwrap(), None);
    // A stream ending inside a datagram fails.
    let mut cut: &[u8] = &[0, 3, b'a'];
    assert!(read_datagram(&mut cut).await.is_err());
}

#[test]
fn refusals_read_as_they_always_have() {
    assert_eq!(Refusal::NotFound.to_string(), "no such target on the host");
    assert_eq!(
        Refusal::Forbidden.to_string(),
        "this device may not reach that target"
    );
    assert_eq!(
        Refusal::Unavailable(String::new()).to_string(),
        "the target is unavailable"
    );
    assert_eq!(
        Refusal::Unavailable("down".to_owned()).to_string(),
        "the target is unavailable: down"
    );
    assert_eq!(
        Refusal::Busy.to_string(),
        "the host is forwarding too many streams; try again"
    );
}

#[test]
fn forwards_ride_links_as_kind_one() {
    use crate::transport::links::{StreamKind, resume_config};
    let config = resume_config();
    assert_eq!(config.tag, *b"BRS1");
    let kind = config.kind(1).unwrap();
    assert_eq!(StreamKind::Forward.id(), 1);
    assert_eq!(kind.name, "forward");
    assert_eq!(kind.window, 1024 * 1024);
    assert_eq!(kind.accept, Some(6));
    assert_eq!(crate::transport::FORWARD_ALPN, b"bmux/forward/1");
}
