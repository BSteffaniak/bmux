use super::*;
use crate::relay::RelayPolicy;
use crate::transport::forward::Refusal;
use crate::transport::forward::Target;
use std::sync::Mutex;
use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};
use switchy_share_relay::{PublicBase, ShareRelay as Relay};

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

/// A relay on loopback serving `localhost` links on port 8000.
async fn relay() -> (Arc<Relay>, RelayAddr) {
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
    let address = RelayAddr {
        key: secret.public(),
        address: endpoint.bound_sockets()[0].to_string(),
        relay: None,
    };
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

async fn echo_service() -> SocketAddr {
    use tokio::io::AsyncWriteExt as _;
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

/// A host whose shares named in `live` reach an echo service.
async fn host(
    relay: &RelayAddr,
    live: Arc<Mutex<Vec<String>>>,
) -> (Arc<HostSession>, quic::PublicKey, quic::Endpoint) {
    let secret = quic::SecretKey::generate();
    let endpoint = bind(&secret, Vec::new()).await;
    let session = Arc::new(
        HostSession::connect(&endpoint, relay, Duration::from_secs(10))
            .await
            .unwrap(),
    );
    let echo = echo_service().await;
    let resolve: Resolve = Arc::new(move |slug: String| {
        let live = Arc::clone(&live);
        Box::pin(async move {
            if live.lock().unwrap().contains(&slug) {
                Ok(Target::Tcp(echo))
            } else {
                Err(Refusal::NotFound)
            }
        })
    });
    let serving = Arc::clone(&session);
    drop(rt::spawn(async move {
        serving
            .serve(resolve, &crate::transport::forward::forwarding(8))
            .await;
    }));
    (session, secret.public(), endpoint)
}

async fn visit(relay: &Relay, slug: &str, message: &str) -> std::result::Result<String, Refusal> {
    let mut stream = relay.open(slug).await?.stream;
    stream.write_all(message.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
    let mut echoed = String::new();
    stream.read_to_string(&mut echoed).await.unwrap();
    Ok(echoed)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_published_share_reaches_its_app_until_withdrawn_or_offline() {
    crate::host_scope(published_share_reaches_its_app()).await;
}

async fn published_share_reaches_its_app() {
    let (relay, address) = relay().await;
    let live = Arc::new(Mutex::new(Vec::new()));
    let (session, key, _endpoint) = host(&address, Arc::clone(&live)).await;
    let secret = [7; SECRET_LEN];
    let (slug, url) = session.publish("api", &secret).await.unwrap().unwrap();
    assert_eq!(slug, super::slug("api", &key, &secret));
    assert!(slug.starts_with("api-"));
    assert_eq!(url, format!("http://{slug}.share.localhost:8000/"));
    assert_eq!(
        relay
            .links()
            .slug_of(&format!("{slug}.share.localhost:8000"))
            .as_deref(),
        Some(slug.as_str())
    );

    // The host decides what a slug reaches, every time.
    assert_eq!(visit(&relay, &slug, "early").await, Err(Refusal::NotFound));
    live.lock().unwrap().push(slug.clone());
    assert_eq!(visit(&relay, &slug, "hello").await.unwrap(), "hello");
    assert_eq!(visit(&relay, &slug, "again").await.unwrap(), "again");
    // Publishing again (after a reconnect, say) keeps the link, also when
    // the scheme's own length is asked for by name.
    let (same, _) = session.publish("api", &secret).await.unwrap().unwrap();
    assert_eq!(same, slug);
    let (named, _) = session
        .publish_with_token_len("api", &secret, Some(super::TOKEN_LEN))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(named, slug);
    assert_eq!(relay.len(), 1);

    // A long token is another link, from the same app and secret, which
    // publishing again with its length keeps.
    let (long, long_url) = session
        .publish_with_token_len("api", &secret, Some(super::LONG_TOKEN_LEN))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(long, slug);
    assert!(long.starts_with(&slug), "the same hash, cut longer");
    assert_eq!(super::token_len_of(&slug), super::TOKEN_LEN);
    assert_eq!(super::token_len_of(&long), super::LONG_TOKEN_LEN);
    assert_eq!(long_url, format!("http://{long}.share.localhost:8000/"));
    let (again, _) = session
        .publish_with_token_len("api", &secret, Some(super::token_len_of(&long)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again, long);
    live.lock().unwrap().push(long.clone());
    assert_eq!(visit(&relay, &long, "long").await.unwrap(), "long");
    session.withdraw(&long).await.unwrap();
    assert_eq!(relay.len(), 1);

    session.withdraw(&slug).await.unwrap();
    assert_eq!(visit(&relay, &slug, "gone").await, Err(Refusal::NotFound));

    // Shares go offline with their host's connection.
    session.publish("api", &secret).await.unwrap().unwrap();
    session.close();
    let deadline = std::time::Instant::now() + bmux_test_support::wait::HANG_GUARD;
    while !relay.is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "the share outlived its host"
        );
        rt::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        visit(&relay, &slug, "offline").await,
        Err(Refusal::NotFound)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_cannot_publish_another_hosts_slug_or_a_bad_name() {
    crate::host_scope(another_hosts_slug_is_refused()).await;
}

async fn another_hosts_slug_is_refused() {
    let (relay, address) = relay().await;
    let live = Arc::new(Mutex::new(Vec::new()));
    let (first, first_key, _first) = host(&address, Arc::clone(&live)).await;
    let (second, _, _second) = host(&address, live).await;
    let secret = [9; SECRET_LEN];
    let (slug, _) = first.publish("api", &secret).await.unwrap().unwrap();
    // The same secret from another host is another slug: the token binds the
    // host's key.
    let (other, _) = second.publish("api", &secret).await.unwrap().unwrap();
    assert_ne!(other, slug);
    assert_eq!(slug, super::slug("api", &first_key, &secret));
    // Withdrawing someone else's slug does nothing.
    second.withdraw(&slug).await.unwrap();
    assert_eq!(relay.len(), 2);
    for bad in ["", "API", "-api", "a.b", &"x".repeat(MAX_APP + 1)] {
        assert!(
            first.publish(bad, &secret).await.unwrap().is_err(),
            "{bad:?}"
        );
    }
}

#[test]
fn slugs_are_dns_labels_and_addresses_parse() {
    let key = quic::SecretKey::generate().public();
    let slug = slug(&"a".repeat(MAX_APP), &key, &[0; SECRET_LEN]);
    assert!(slug.len() <= 63, "{slug}");
    assert!(
        slug.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    );
    assert_eq!(switchy_connect::publish::base32(b"foobar"), "mzxw6ytboi");
    assert_eq!(
        switchy_connect::publish::decode_secret(&switchy_connect::publish::encode_secret(
            &[0xab; SECRET_LEN]
        )),
        Some([0xab; SECRET_LEN])
    );
    let text = format!("{key}@relay.example.com:4433");
    let parsed: RelayAddr = text.parse().unwrap();
    assert_eq!(parsed.to_string(), text);
    assert!("nokey".parse::<RelayAddr>().is_err());
    assert!(format!("{key}@noport").parse::<RelayAddr>().is_err());
    let hinted = format!("{key}@relay.example.com:4433?relay=https://use1.relay.example.com/");
    let parsed: RelayAddr = hinted.parse().unwrap();
    assert_eq!(
        parsed.relay.as_deref(),
        Some("https://use1.relay.example.com/")
    );
    assert_eq!(parsed.to_string(), hinted);
    assert!(
        format!("{text}?relay=not a url")
            .parse::<RelayAddr>()
            .is_err()
    );
    assert!(
        format!("{text}?via=https://relay.example.com")
            .parse::<RelayAddr>()
            .is_err()
    );
    let base = PublicBase {
        scheme: "https".to_owned(),
        domain: "share.example.com".to_owned(),
        port: 443,
    };
    assert_eq!(base.url("api-x"), "https://api-x.share.example.com/");
    assert_eq!(
        base.slug_of("API-X.share.example.com.").as_deref(),
        Some("api-x")
    );
    assert_eq!(base.slug_of("a.b.share.example.com"), None);
    assert_eq!(base.slug_of("share.example.com"), None);
}
