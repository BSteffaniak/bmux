//! A visitor's connection through the relay stays alive, and every request
//! and response on it is screened and rewritten, not only the first.

use bmux_plugin_runtime::background::BackgroundTasks;
use bmux_plugin_runtime::rt::io::HostIo;
use bmux_plugin_runtime::rt::quic;
use bmux_remote_transport::transport::forward::{Refusal, Resolve, Target};
use bmux_remote_transport::transport::share::{HostSession, RelayAddr, SECRET_LEN};
use bmux_share_relay::{Config, Running, start};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use switchy_share_relay::PublicBase;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// An HTTP/1.1 app that keeps its connections alive, answering each
/// request with its head (and a cookie for the whole domain).
async fn keep_alive_mirror() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0; 4096];
                loop {
                    while let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        let head: Vec<u8> = buffer.drain(..end + 4).collect();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nSet-Cookie: id=1; Domain=share.localhost\r\n\
                             Content-Length: {}\r\n\r\n",
                            head.len()
                        );
                        if socket.write_all(response.as_bytes()).await.is_err()
                            || socket.write_all(&head).await.is_err()
                        {
                            return;
                        }
                    }
                    match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                    }
                }
            });
        }
    });
    address
}

async fn relay(root: &std::path::Path) -> Running {
    start(&Config {
        public: PublicBase {
            scheme: "https".to_owned(),
            domain: "share.localhost".to_owned(),
            port: 8080,
        },
        http: "127.0.0.1:0".parse().unwrap(),
        quic: "127.0.0.1:0".parse().unwrap(),
        advertise: String::new(),
        key_file: root.join("relay.key"),
        tls: None,
        contact: None,
        blocked: None,
        relays: bmux_remote_transport::relay::RelayPolicy::Disabled,
        client_addr: switchy_share_relay::front::ClientAddr::Socket,
    })
    .await
    .unwrap()
}

/// A host sharing the keep-alive mirror as `api`; its slug.
async fn host(running: &Running) -> (Arc<HostSession>, String) {
    let relay: RelayAddr = running.address.parse().unwrap();
    let scope =
        BackgroundTasks::new().with_host_io([HostIo::Quic, HostIo::TcpConnect].iter().collect());
    let secret = quic::SecretKey::from_bytes(&[2; 32]);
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
    let (slug, _) = session
        .publish("api", &[7; SECRET_LEN])
        .await
        .unwrap()
        .unwrap();
    let mirror = keep_alive_mirror().await;
    let resolve: Resolve = Arc::new(move |slug: String| {
        Box::pin(async move {
            if slug.starts_with("api-") {
                Ok(Target::Tcp(mirror))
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
        drop(endpoint);
    }));
    (session, slug)
}

/// One response from `stream`: its head and a `Content-Length` body.
async fn response(stream: &mut tokio::net::TcpStream) -> String {
    let mut bytes = Vec::new();
    let mut byte = [0; 1];
    while !bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await.unwrap();
        bytes.push(byte[0]);
    }
    let head = String::from_utf8(bytes.clone()).unwrap();
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("Content-Length: "))
        .map_or(0, |length| length.trim().parse().unwrap());
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.unwrap();
    bytes.extend_from_slice(&body);
    String::from_utf8(bytes).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_message_on_a_kept_alive_connection_is_rewritten() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let running = relay(root.path()).await;
    let (_session, slug) = host(&running).await;
    let name = format!("{slug}.share.localhost:8080");
    let mut stream = tokio::net::TcpStream::connect(running.http).await.unwrap();
    for (path, forged) in [
        ("/one", "127.0.0.1"),
        ("/two", "::1"),
        ("/three", "10.0.0.1"),
    ] {
        stream
            .write_all(
                format!(
                    "GET {path} HTTP/1.1\r\nHost: {name}\r\nX-Forwarded-For: {forged}\r\n\
                     X-Real-IP: {forged}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(20), response(&mut stream))
            .await
            .expect("the relay answered on the same connection");
        // The request the app got: the visitor named by the relay alone.
        assert!(answer.contains(&format!("GET {path} HTTP/1.1")), "{answer}");
        assert!(
            answer.contains("X-Forwarded-For: 127.0.0.1\r\n"),
            "{answer}"
        );
        assert!(!answer.contains("X-Real-IP"), "{answer}");
        if forged != "127.0.0.1" {
            assert!(!answer.contains(forged), "{answer}");
        }
        // The response the browser got: scoped, and the connection kept.
        assert!(answer.contains("Set-Cookie: id=1\r\n"), "{answer}");
        assert!(answer.contains("Strict-Transport-Security"), "{answer}");
        assert!(
            !answer.to_ascii_lowercase().contains("connection: close"),
            "{answer}"
        );
    }
    // A navigation without consent would get the notice: the connection
    // ends instead, so the browser asks again on a new one.
    stream
        .write_all(
            format!("GET /page HTTP/1.1\r\nHost: {name}\r\nSec-Fetch-Mode: navigate\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut rest))
        .await
        .expect("the relay closed the connection")
        .unwrap();
    assert_eq!(rest, Vec::<u8>::new(), "{}", String::from_utf8_lossy(&rest));
    running.stop().await;
}
