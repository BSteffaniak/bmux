//! A relay, a machine sharing an app through it, and a visitor opening the
//! link: all on loopback.

use bmux_plugin_runtime::background::BackgroundTasks;
use bmux_plugin_runtime::rt::io::HostIo;
use bmux_plugin_runtime::rt::quic;
use bmux_remote_transport::transport::forward::{Refusal, Resolve, Target};
use bmux_remote_transport::transport::share::{HostSession, RelayAddr, SECRET_LEN};
use bmux_share_relay::{Config, start};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use switchy_share_relay::PublicBase;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// An HTTP app answering every request with `body`.
async fn app(body: &'static str) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0; 1];
                while !head.ends_with(b"\r\n\r\n") && socket.read_exact(&mut byte).await.is_ok() {
                    head.push(byte[0]);
                }
                let _ = socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nSet-Cookie: id=1; Domain=share.localhost; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            });
        }
    });
    address
}

/// `GET /` with `host` through the relay's front at `front`.
async fn get(front: SocketAddr, host: &str) -> String {
    get_with(front, host, "").await
}

/// `GET /` with `host` and the `extra` header lines.
async fn get_with(front: SocketAddr, host: &str, extra: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(front).await.unwrap();
    stream
        .write_all(
            format!("GET / HTTP/1.1\r\nHost: {host}\r\n{extra}Connection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = String::new();
    tokio::time::timeout(
        Duration::from_secs(20),
        stream.read_to_string(&mut response),
    )
    .await
    .expect("the relay answered")
    .unwrap();
    response
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_app_is_reached_through_its_link() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let running = start(&Config {
        public: PublicBase {
            scheme: "http".to_owned(),
            domain: "share.localhost".to_owned(),
            port: 8080,
        },
        http: "127.0.0.1:0".parse().unwrap(),
        quic: "127.0.0.1:0".parse().unwrap(),
        advertise: String::new(),
        key_file: root.path().join("relay.key"),
        tls: None,
        contact: None,
        blocked: None,
        relays: bmux_remote_transport::relay::RelayPolicy::Disabled,
        client_addr: switchy_share_relay::front::ClientAddr::Socket,
    })
    .await
    .unwrap();
    let relay: RelayAddr = running.address.parse().unwrap();

    // The machine: dials the relay, publishes, and serves its share, in a
    // host scope that may use QUIC and reach its app.
    let scope =
        BackgroundTasks::new().with_host_io([HostIo::Quic, HostIo::TcpConnect].iter().collect());
    let secret = quic::SecretKey::generate();
    let endpoint = scope
        .scoped(quic::Endpoint::bind(
            &bmux_remote_transport::transport::config(
                &secret,
                &bmux_remote_transport::relay::RelayPolicy::Disabled,
                Some("127.0.0.1:0".parse().unwrap()),
                &[],
            ),
        ))
        .await
        .unwrap();
    let session = Arc::new(
        scope
            .scoped(HostSession::connect(
                &endpoint,
                &relay,
                Duration::from_secs(10),
            ))
            .await
            .unwrap(),
    );
    let target = app("hello from a shared app").await;
    let shared: Arc<Mutex<Option<String>>> = Arc::default();
    let live = Arc::clone(&shared);
    let resolve: Resolve = Arc::new(move |slug: String| {
        let live = Arc::clone(&live);
        Box::pin(async move {
            if live.lock().unwrap().as_deref() == Some(slug.as_str()) {
                Ok(Target::Tcp(target))
            } else {
                Err(Refusal::NotFound)
            }
        })
    });
    let serving = Arc::clone(&session);
    tokio::spawn(scope.scoped(async move {
        serving
            .serve(
                resolve,
                &bmux_remote_transport::transport::forward::forwarding(8),
            )
            .await;
    }));
    let (slug, url) = session
        .publish("api", &[3; SECRET_LEN])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(url, format!("http://{slug}.share.localhost:8080/"));
    *shared.lock().unwrap() = Some(slug.clone());

    let host = format!("{slug}.share.localhost:8080");
    let response = get(running.http, &host).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("hello from a shared app"), "{response}");
    // The app's cookie stays with its own host.
    assert!(
        response.contains("Set-Cookie: id=1; Path=/\r\n"),
        "{response}"
    );
    assert!(!response.contains("Domain="), "{response}");
    // A browser's first visit sees the notice; with consent it reaches the app.
    let browser = get_with(running.http, &host, "Sec-Fetch-Mode: navigate\r\n").await;
    assert!(browser.contains("someone shared"), "{browser}");
    let consented = get_with(
        running.http,
        &host,
        "Sec-Fetch-Mode: navigate\r\nCookie: __bmux_share_seen=1\r\n",
    )
    .await;
    assert!(
        consented.ends_with("hello from a shared app"),
        "{consented}"
    );
    // Many visitors, one connection.
    for _ in 0..3 {
        assert!(
            get(running.http, &host)
                .await
                .ends_with("hello from a shared app")
        );
    }

    let unknown = get(running.http, "nothing-aaaaaaaaaaaa.share.localhost").await;
    assert!(unknown.starts_with("HTTP/1.1 404"), "{unknown}");
    let index = get(running.http, "share.localhost:8080").await;
    assert!(index.contains("bmux share relay"), "{index}");
    assert!(
        !index.contains(&slug),
        "the relay must not list shares: {index}"
    );

    // A blocked machine's link goes offline, and it can't publish again.
    running.relay.set_blocked(
        std::iter::once(bmux_remote_transport::transport::share::peer_id(
            &secret.public(),
        ))
        .collect(),
    );
    let blocked = get(running.http, &host).await;
    assert!(blocked.starts_with("HTTP/1.1 404"), "{blocked}");
    assert!(
        session
            .publish("api", &[3; SECRET_LEN])
            .await
            .unwrap()
            .is_err()
    );
    running.relay.set_blocked(std::collections::BTreeSet::new());
    session
        .publish("api", &[3; SECRET_LEN])
        .await
        .unwrap()
        .unwrap();

    // The machine revokes the share on its side: the link stops at once.
    *shared.lock().unwrap() = None;
    let revoked = get(running.http, &host).await;
    assert!(revoked.starts_with("HTTP/1.1 404"), "{revoked}");

    // The relay keeps its key: the same address after a restart.
    let address = running.address.clone();
    running.stop().await;
    let key_again = bmux_share_relay::load_or_create_key(&root.path().join("relay.key")).unwrap();
    assert!(address.starts_with(&key_again.public().to_string()));
}
