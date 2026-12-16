//! The bytes `bmux/share/1` puts on the wire and the text it answers with,
//! pinned: the deployed relay (share.bmux.io) and every host that shares
//! through it must keep understanding each other, whichever side upgrades
//! first.
use super::*;
use crate::relay::RelayPolicy;
use crate::transport::forward::Refusal;
use crate::transport::forward::Target;
use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};
use switchy_share_relay::{PublicBase, ShareRelay as Relay};

/// A key that never changes, so the slugs it makes never do.
fn fixed_key(byte: u8) -> quic::SecretKey {
    quic::SecretKey::from_bytes(&[byte; 32])
}

async fn bind(secret: &quic::SecretKey, alpns: Vec<Vec<u8>>) -> quic::Endpoint {
    quic::Endpoint::bind(&quic::EndpointConfig {
        alpns,
        ..super::super::config(
            secret,
            &RelayPolicy::Disabled,
            Some("127.0.0.1:0".parse().unwrap()),
            &[],
        )
    })
    .await
    .unwrap()
}

/// A relay on loopback serving `http://<slug>.share.localhost:8000/` links.
async fn relay() -> (Arc<Relay>, quic::EndpointAddr) {
    let secret = quic::SecretKey::generate();
    let endpoint = bind(&secret, vec![SHARE_ALPN.to_vec()]).await;
    let relay = Relay::new(
        PublicBase {
            scheme: "http".to_owned(),
            domain: "share.localhost".to_owned(),
            port: 8000,
        },
        config(),
    );
    let address =
        super::super::endpoint_addr(secret.public(), &endpoint.bound_sockets(), None).unwrap();
    let serving = Arc::clone(&relay);
    drop(rt::spawn(async move {
        while let Ok(Some(incoming)) = endpoint.accept().await {
            let relay = Arc::clone(&serving);
            drop(rt::spawn(async move {
                if let Ok(connection) = incoming.accept().await {
                    relay.serve_host(session(connection)).await;
                }
            }));
        }
    }));
    (relay, address)
}

/// One control message as it crosses the wire: its length (u32 BE), then
/// its JSON.
fn framed(json: &str) -> Vec<u8> {
    let mut bytes = u32::try_from(json.len()).unwrap().to_be_bytes().to_vec();
    bytes.extend_from_slice(json.as_bytes());
    bytes
}

/// A host speaking raw bytes to a relay: its connection and control stream.
struct RawHost {
    connection: quic::Connection,
    send: quic::SendStream,
    recv: quic::RecvStream,
    _endpoint: quic::Endpoint,
}

impl RawHost {
    async fn connect(relay: &quic::EndpointAddr, key: &quic::SecretKey) -> Self {
        let endpoint = bind(key, Vec::new()).await;
        let connection = endpoint
            .connect(relay, SHARE_ALPN, quic::TransportLimits::default())
            .await
            .unwrap();
        let (send, recv) = connection.open_bi().await.unwrap();
        Self {
            connection,
            send,
            recv,
            _endpoint: endpoint,
        }
    }

    /// Send `json` and return the answer's bytes, framing included.
    async fn ask(&mut self, json: &str) -> Vec<u8> {
        self.send.write_all(&framed(json)).await.unwrap();
        let mut length = [0; 4];
        self.recv.read_exact(&mut length).await.unwrap();
        let mut answer = vec![0; u32::from_be_bytes(length) as usize];
        self.recv.read_exact(&mut answer).await.unwrap();
        let mut bytes = length.to_vec();
        bytes.extend_from_slice(&answer);
        bytes
    }
}

/// The slug a host keyed `[1; 32]` gets for `api` with the secret `[7; 16]`.
const API_SLUG: &str = "api-srxvgskifkisdr2jfq2w";
const SECRET_HEX: &str = "07070707070707070707070707070707";

#[test]
fn slugs_and_links_are_pinned() {
    let key = fixed_key(1).public();
    assert_eq!(
        key.to_string(),
        "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
    );
    assert_eq!(slug("api", &key, &[7; SECRET_LEN]), API_SLUG);
    assert_eq!(
        slug("api", &fixed_key(2).public(), &[7; SECRET_LEN]),
        "api-s5fgjwmxf7sj5kuoe65y"
    );
    assert_eq!(
        slug(&"a".repeat(MAX_APP), &key, &[0; SECRET_LEN]),
        format!("{}-ikcsn5frq2tzon3uu4x3", "a".repeat(MAX_APP))
    );
    assert_eq!(SHARE_ALPN, b"bmux/share/1");
    assert_eq!((SECRET_LEN, MAX_APP, MAX_SHARES_PER_HOST), (16, 40, 64));

    let https = PublicBase {
        scheme: "https".to_owned(),
        domain: "share.bmux.io".to_owned(),
        port: 443,
    };
    assert_eq!(
        https.url(API_SLUG),
        "https://api-srxvgskifkisdr2jfq2w.share.bmux.io/"
    );
    let odd_port = PublicBase {
        port: 8443,
        ..https.clone()
    };
    assert_eq!(
        odd_port.url(API_SLUG),
        "https://api-srxvgskifkisdr2jfq2w.share.bmux.io:8443/"
    );
    let http = PublicBase {
        scheme: "http".to_owned(),
        domain: "share.localhost".to_owned(),
        port: 80,
    };
    assert_eq!(http.url("x"), "http://x.share.localhost/");
    assert_eq!(
        PublicBase { port: 443, ..http }.url("x"),
        "http://x.share.localhost:443/"
    );
    for (host, slug) in [
        (
            "api-srxvgskifkisdr2jfq2w.share.bmux.io",
            Some("api-srxvgskifkisdr2jfq2w"),
        ),
        (
            "API-SRXVGSKIFKISDR2JFQ2W.Share.Bmux.Io.",
            Some("api-srxvgskifkisdr2jfq2w"),
        ),
        (
            "api-srxvgskifkisdr2jfq2w.share.bmux.io:443",
            Some("api-srxvgskifkisdr2jfq2w"),
        ),
        ("a.b.share.bmux.io", None),
        ("share.bmux.io", None),
        (".share.bmux.io", None),
        ("api.other.io", None),
    ] {
        assert_eq!(https.slug_of(host).as_deref(), slug, "{host}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_answers_each_control_message_with_these_bytes() {
    crate::host_scope(relay_answers()).await;
}

async fn relay_answers() {
    let (relay, address) = relay().await;
    let mut host = RawHost::connect(&address, &fixed_key(1)).await;
    let publish = format!(r#"{{"op":"publish","app":"api","secret":"{SECRET_HEX}"}}"#);
    assert_eq!(
        host.ask(&publish).await,
        framed(&format!(
            r#"{{"answer":"published","slug":"{API_SLUG}","url":"http://{API_SLUG}.share.localhost:8000/"}}"#
        ))
    );
    // The same publish again keeps the slug.
    assert_eq!(
        host.ask(&publish).await,
        framed(&format!(
            r#"{{"answer":"published","slug":"{API_SLUG}","url":"http://{API_SLUG}.share.localhost:8000/"}}"#
        ))
    );
    assert_eq!(relay.len(), 1);
    assert_eq!(
        host.ask(&format!(r#"{{"op":"withdraw","slug":"{API_SLUG}"}}"#))
            .await,
        framed(r#"{"answer":"withdrawn"}"#)
    );
    assert!(relay.is_empty());
    // Withdrawing what isn't published is answered the same.
    assert_eq!(
        host.ask(r#"{"op":"withdraw","slug":"nothing"}"#).await,
        framed(r#"{"answer":"withdrawn"}"#)
    );
    for (request, reason) in [
        (
            format!(r#"{{"op":"publish","app":"API","secret":"{SECRET_HEX}"}}"#),
            "an app name is 1 to 40 lowercase letters, digits and hyphens",
        ),
        (
            format!(r#"{{"op":"publish","app":"-api","secret":"{SECRET_HEX}"}}"#),
            "an app name is 1 to 40 lowercase letters, digits and hyphens",
        ),
        (
            format!(
                r#"{{"op":"publish","app":"{}","secret":"{SECRET_HEX}"}}"#,
                "a".repeat(41)
            ),
            "an app name is 1 to 40 lowercase letters, digits and hyphens",
        ),
        (
            r#"{"op":"publish","app":"api","secret":"0707"}"#.to_owned(),
            "a share secret is 32 hex digits",
        ),
        (
            r#"{"op":"publish","app":"api","secret":"zz070707070707070707070707070707"}"#
                .to_owned(),
            "a share secret is 32 hex digits",
        ),
    ] {
        assert_eq!(
            host.ask(&request).await,
            framed(&format!(r#"{{"answer":"refused","reason":"{reason}"}}"#)),
            "{request}"
        );
    }

    quota_and_blocklist(&relay, &mut host, &publish).await;

    // A message the relay can't read ends the connection, closed as done.
    host.send.write_all(&framed("not json")).await.unwrap();
    let closed = host.connection.closed().await;
    assert_eq!(
        format!("{closed:?}"),
        "ApplicationClosed { code: 0, reason: [100, 111, 110, 101] }"
    );
}

/// What `host` (keyed `[1; 32]`) is answered past its quota and while
/// blocked.
async fn quota_and_blocklist(relay: &Relay, host: &mut RawHost, publish: &str) {
    // A host may publish 64 shares; the 65th is refused, republishing one
    // it has is not.
    for index in 0..MAX_SHARES_PER_HOST {
        let answer = host
            .ask(&format!(
                r#"{{"op":"publish","app":"app{index}","secret":"{SECRET_HEX}"}}"#
            ))
            .await;
        assert!(
            String::from_utf8_lossy(&answer).contains(r#""answer":"published""#),
            "{index}"
        );
    }
    assert_eq!(
        host.ask(publish).await,
        framed(
            r#"{"answer":"refused","reason":"this host shares as many apps as the relay allows"}"#
        )
    );
    assert!(
        String::from_utf8_lossy(
            &host
                .ask(&format!(
                    r#"{{"op":"publish","app":"app0","secret":"{SECRET_HEX}"}}"#
                ))
                .await
        )
        .contains(r#""answer":"published""#)
    );

    // A blocked host is refused, and its shares go offline.
    relay.set_blocked(std::iter::once(peer_id(&fixed_key(1).public())).collect());
    assert!(relay.is_empty());
    assert_eq!(
        host.ask(publish).await,
        framed(r#"{"answer":"refused","reason":"this relay doesn't carry this machine's shares"}"#)
    );
    relay.set_blocked(std::collections::BTreeSet::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_asks_a_host_for_a_share_with_a_forward_request() {
    crate::host_scope(relay_asks_with_a_forward_request()).await;
}

async fn relay_asks_with_a_forward_request() {
    let (relay, address) = relay().await;
    let mut host = RawHost::connect(&address, &fixed_key(1)).await;
    host.ask(&format!(
        r#"{{"op":"publish","app":"api","secret":"{SECRET_HEX}"}}"#
    ))
    .await;
    // The host answers each visitor stream as a forward host would.
    let connection = host.connection.clone();
    let answering = rt::spawn(async move {
        let mut asked = Vec::new();
        for answer in [
            vec![1, 0, 0],
            vec![2, 0, 0],
            [&[3, 0, 4][..], b"down"].concat(),
            vec![4, 0, 0],
            [&[9, 0, 2][..], b"no"].concat(),
            vec![0],
        ] {
            let (mut send, mut recv) = connection.accept_bi().await.unwrap();
            let mut request = vec![0; 3 + API_SLUG.len()];
            recv.read_exact(&mut request).await.unwrap();
            asked.push(request);
            send.write_all(&answer).await.unwrap();
            if answer == [0] {
                send.write_all(b"joined").await.unwrap();
            }
            send.finish().unwrap();
        }
        asked
    });
    assert_eq!(relay.open(API_SLUG).await.unwrap_err(), Refusal::NotFound);
    assert_eq!(relay.open(API_SLUG).await.unwrap_err(), Refusal::Forbidden);
    assert_eq!(
        relay.open(API_SLUG).await.unwrap_err(),
        Refusal::Unavailable("down".to_owned())
    );
    assert_eq!(relay.open(API_SLUG).await.unwrap_err(), Refusal::Busy);
    assert_eq!(
        relay.open(API_SLUG).await.unwrap_err(),
        Refusal::other(9, "no").unwrap()
    );
    let mut opened = relay.open(API_SLUG).await.unwrap();
    assert!(!opened.datagrams);
    let mut joined = String::new();
    opened.stream.read_to_string(&mut joined).await.unwrap();
    assert_eq!(joined, "joined");
    let asked = answering.await.unwrap();
    let expected = [&[1, 0, 24][..], API_SLUG.as_bytes()].concat();
    assert!(
        asked.iter().all(|request| *request == expected),
        "{asked:?}"
    );
    // A slug nobody published is refused without asking anyone.
    assert_eq!(
        relay.open("api-aaaaaaaaaaaaaaaaaaaa").await.unwrap_err(),
        Refusal::NotFound
    );
}

/// A relay speaking raw bytes to a [`HostSession`]: it checks the requests
/// it reads and writes the answers given, then opens a visitor's stream for
/// [`API_SLUG`], checks the host's answer, and closes.
async fn raw_relay(
    exchanges: Vec<(Vec<u8>, Vec<u8>)>,
) -> (RelayAddr, impl std::future::Future<Output = ()>) {
    let secret = quic::SecretKey::generate();
    let endpoint = bind(&secret, vec![SHARE_ALPN.to_vec()]).await;
    let address = RelayAddr {
        key: secret.public(),
        address: endpoint.bound_sockets()[0].to_string(),
        relay: None,
    };
    let serving = rt::spawn(async move {
        let connection = endpoint
            .accept()
            .await
            .unwrap()
            .unwrap()
            .accept()
            .await
            .unwrap();
        let (mut send, mut recv) = connection.accept_bi().await.unwrap();
        for (request, answer) in exchanges {
            let mut read = vec![0; request.len()];
            recv.read_exact(&mut read).await.unwrap();
            assert_eq!(
                String::from_utf8_lossy(&read),
                String::from_utf8_lossy(&request)
            );
            send.write_all(&answer).await.unwrap();
        }
        let (mut visitor_send, mut visitor_recv) = connection.open_bi().await.unwrap();
        visitor_send
            .write_all(&[&[1, 0, 24][..], API_SLUG.as_bytes()].concat())
            .await
            .unwrap();
        let mut answer = [0; 3];
        visitor_recv.read_exact(&mut answer).await.unwrap();
        assert_eq!(answer, [1, 0, 0]);
        connection.close(0, b"done");
        drop(endpoint);
    });
    (address, async move { serving.await.unwrap() })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_sends_these_bytes_and_reads_these_answers() {
    crate::host_scope(host_sends_and_reads()).await;
}

async fn host_sends_and_reads() {
    let published = format!(
        r#"{{"answer":"published","slug":"{API_SLUG}","url":"https://{API_SLUG}.share.bmux.io/"}}"#
    );
    let (address, relay_done) = raw_relay(vec![
        (
            framed(&format!(
                r#"{{"op":"publish","app":"api","secret":"{SECRET_HEX}"}}"#
            )),
            framed(&published),
        ),
        (
            framed(&format!(
                r#"{{"op":"publish","app":"web","secret":"{SECRET_HEX}"}}"#
            )),
            framed(r#"{"answer":"refused","reason":"no room"}"#),
        ),
        (
            framed(&format!(
                r#"{{"op":"publish","app":"odd","secret":"{SECRET_HEX}"}}"#
            )),
            framed(r#"{"answer":"withdrawn"}"#),
        ),
        (
            framed(&format!(r#"{{"op":"withdraw","slug":"{API_SLUG}"}}"#)),
            framed(r#"{"answer":"withdrawn"}"#),
        ),
    ])
    .await;
    let endpoint = bind(&fixed_key(1), Vec::new()).await;
    let session = HostSession::connect(&endpoint, &address, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(
        session.publish("api", &[7; SECRET_LEN]).await.unwrap(),
        Ok((
            API_SLUG.to_owned(),
            format!("https://{API_SLUG}.share.bmux.io/")
        ))
    );
    assert_eq!(
        session.publish("web", &[7; SECRET_LEN]).await.unwrap(),
        Err("no room".to_owned())
    );
    assert_eq!(
        session.publish("odd", &[7; SECRET_LEN]).await.unwrap(),
        Err("the relay answered out of turn".to_owned())
    );
    session.withdraw(API_SLUG).await.unwrap();
    // The relay's visitor stream is a forward request the host answers;
    // serving ends when the relay closes the connection.
    let resolve: Resolve =
        Arc::new(|_: String| Box::pin(async { Err::<Target, _>(Refusal::NotFound) }));
    session
        .serve(resolve, &crate::transport::forward::forwarding(8))
        .await;
    relay_done.await;
    assert!(session.is_closed());
}
