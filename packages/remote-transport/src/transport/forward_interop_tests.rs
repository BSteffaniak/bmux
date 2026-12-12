//! Old and new `bmux/forward/1` together, both ways: bmux's own protocol code
//! from before `switchy_connect` took it over ([`super::legacy`]) against
//! the code that replaced it, on in-memory streams, on plain `bmux/forward/1`
//! QUIC connections, and over links (resumable streams of kind 1 on bmux's
//! resumable stream configuration).
use super::legacy;
use super::*;
use crate::relay::RelayPolicy;
use crate::transport::links::resume_config;
use crate::transport::{FORWARD_ALPN, SESSION_V2_ALPN, endpoint_addr};
use bmux_plugin_runtime::rt::quic::p2p::P2pEndpoint;
use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};
use switchy_connect::forward::LinkForward;
use switchy_connect::node::{Node, NodeBuilder};
use switchy_connect::pool::Dial;
use switchy_p2p::{AddrHint, PeerAddr, PeerId};

const GUARD: Duration = Duration::from_secs(20);

/// The services both sides' resolvers name: `echo` a TCP echo, `udp` a UDP
/// service answering each datagram reversed, `secret` forbidden, `down`
/// unavailable with a reason, and nothing else.
#[derive(Clone, Copy)]
struct Services {
    echo: SocketAddr,
    udp: SocketAddr,
}

impl Services {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (mut read, mut write) = socket.split();
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                    let _ = write.shutdown().await;
                });
            }
        });
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = vec![0; MAX_DATAGRAM];
            while let Ok((length, peer)) = socket.recv_from(&mut buffer).await {
                let mut reply = buffer[..length].to_vec();
                reply.reverse();
                let _ = socket.send_to(&reply, peer).await;
            }
        });
        Self { echo, udp }
    }

    fn new_resolve(self) -> Resolve {
        Arc::new(move |target: String| {
            Box::pin(async move {
                match target.as_str() {
                    "echo" => Ok(Target::Tcp(self.echo)),
                    "udp" => Ok(Target::Udp(self.udp)),
                    "secret" => Err(Refusal::Forbidden),
                    "down" => Err(Refusal::Unavailable("down".to_owned())),
                    _ => Err(Refusal::NotFound),
                }
            })
        })
    }

    fn old_resolve(self) -> legacy::Resolve {
        Arc::new(move |target: String| {
            Box::pin(async move {
                match target.as_str() {
                    "echo" => Ok(legacy::Target::Tcp(self.echo)),
                    "udp" => Ok(legacy::Target::Udp(self.udp)),
                    "secret" => Err(legacy::Refusal::Forbidden),
                    "down" => Err(legacy::Refusal::Unavailable("down".to_owned())),
                    _ => Err(legacy::Refusal::NotFound),
                }
            })
        })
    }
}

/// What a forward came to, the same on both sides of the change.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Bytes echoed back.
    Echoed(Vec<u8>),
    /// Datagrams answered, reversed.
    Datagrams(Vec<Vec<u8>>),
    /// Refused, as the refusal's text.
    Refused(String),
}

/// Use an opened stream: echo a message, or exchange two datagrams.
async fn exercise<S>(mut stream: S, datagrams: bool) -> Outcome
where
    S: switchy_async::io::AsyncRead + switchy_async::io::AsyncWrite + Unpin,
{
    if datagrams {
        let mut frames = encode_datagram(b"abc").unwrap();
        frames.extend(encode_datagram(b"hello").unwrap());
        stream.write_all(&frames).await.unwrap();
        let mut replies = Vec::new();
        for _ in 0..2 {
            let reply = rt::time::timeout(GUARD, read_datagram(&mut stream))
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            replies.push(reply);
        }
        stream.shutdown().await.unwrap();
        let end = rt::time::timeout(GUARD, read_datagram(&mut stream))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(end, None);
        return Outcome::Datagrams(replies);
    }
    stream.write_all(b"interop").await.unwrap();
    stream.shutdown().await.unwrap();
    let mut echoed = Vec::new();
    rt::time::timeout(GUARD, stream.read_to_end(&mut echoed))
        .await
        .unwrap()
        .unwrap();
    Outcome::Echoed(echoed)
}

async fn new_outcome(answer: Result<std::result::Result<Forwarded, Refusal>>) -> Outcome {
    match answer.unwrap() {
        Ok(forwarded) => exercise(forwarded.stream, forwarded.datagrams).await,
        Err(refusal) => Outcome::Refused(refusal.to_string()),
    }
}

async fn old_outcome(
    answer: Result<std::result::Result<legacy::Forwarded, legacy::Refusal>>,
) -> Outcome {
    match answer.unwrap() {
        Ok(forwarded) => exercise(forwarded.stream, forwarded.datagrams).await,
        Err(refusal) => Outcome::Refused(refusal.to_string()),
    }
}

const TARGETS: [&str; 5] = ["echo", "udp", "secret", "down", "missing"];

fn expected(target: &str) -> Outcome {
    match target {
        "echo" => Outcome::Echoed(b"interop".to_vec()),
        "udp" => Outcome::Datagrams(vec![b"cba".to_vec(), b"olleh".to_vec()]),
        "secret" => Outcome::Refused("this device may not reach that target".to_owned()),
        "down" => Outcome::Refused("the target is unavailable: down".to_owned()),
        _ => Outcome::Refused("no such target on the host".to_owned()),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn old_and_new_interoperate_on_a_stream() {
    crate::host_scope(async {
        let services = Services::start().await;
        for target in TARGETS {
            // An old device, a new host.
            let (near, far) = tokio::io::duplex(64 * 1024);
            let host = forwarding(4);
            let served = tokio::spawn(crate::host_scope(async move {
                serve_on(far, services.new_resolve(), &host).await;
            }));
            let outcome = old_outcome(legacy::request_on(near, target).await).await;
            assert_eq!(outcome, expected(target), "old device, new host: {target}");
            served.await.unwrap();

            // A new device, an old host.
            let (near, far) = tokio::io::duplex(64 * 1024);
            let permits = Arc::new(switchy_async::sync::Semaphore::new(4));
            let served = tokio::spawn(crate::host_scope(legacy::serve_on(
                far,
                services.old_resolve(),
                permits,
            )));
            let outcome = new_outcome(request_on(near, target).await).await;
            assert_eq!(outcome, expected(target), "new device, old host: {target}");
            served.await.unwrap();
        }
        // Busy, both ways.
        let (near, far) = tokio::io::duplex(1024);
        let host = forwarding(0);
        tokio::spawn(crate::host_scope(async move {
            serve_on(far, services.new_resolve(), &host).await;
        }));
        assert_eq!(
            legacy::request_on(near, "echo").await.unwrap().err(),
            Some(legacy::Refusal::Busy)
        );
        let (near, far) = tokio::io::duplex(1024);
        tokio::spawn(crate::host_scope(legacy::serve_on(
            far,
            services.old_resolve(),
            Arc::new(switchy_async::sync::Semaphore::new(0)),
        )));
        assert_eq!(
            request_on(near, "echo").await.unwrap().err(),
            Some(Refusal::Busy)
        );
    })
    .await;
}

/// A `bmux/forward/1` endpoint on loopback, and a client endpoint.
async fn endpoints() -> (quic::Endpoint, quic::Endpoint) {
    let bind = |alpns: Vec<Vec<u8>>| async move {
        let secret = quic::SecretKey::generate();
        quic::Endpoint::bind(&quic::EndpointConfig {
            alpns,
            ..super::super::config(
                &secret,
                &RelayPolicy::Disabled,
                Some("127.0.0.1:0".parse().unwrap()),
                &[],
            )
        })
        .await
        .unwrap()
    };
    (
        bind(vec![FORWARD_ALPN.to_vec()]).await,
        bind(Vec::new()).await,
    )
}

/// A plain `bmux/forward/1` connection from `client` to `host`, and the
/// host's side of it.
async fn plain_connection(
    host: &quic::Endpoint,
    client: &quic::Endpoint,
) -> (quic::Connection, quic::Connection) {
    let addr = endpoint_addr(host.id(), &host.bound_sockets(), None).unwrap();
    let dialed = client.connect(&addr, FORWARD_ALPN, quic::TransportLimits::default());
    let accepted = async {
        let incoming = host.accept().await.unwrap().unwrap();
        incoming.accept().await.unwrap()
    };
    let (dialed, accepted) = tokio::join!(dialed, accepted);
    (dialed.unwrap(), accepted)
}

#[tokio::test(flavor = "multi_thread")]
async fn old_and_new_interoperate_on_a_plain_connection() {
    crate::host_scope(async {
        let services = Services::start().await;
        let (host, client) = endpoints().await;

        // A new host serving an old device's connection.
        let (dialed, accepted) = plain_connection(&host, &client).await;
        let forwards = forwarding(8);
        let serving = tokio::spawn(crate::host_scope(async move {
            serve_requests(accepted, services.new_resolve(), &forwards).await;
        }));
        for target in TARGETS {
            let outcome = old_outcome(legacy::open(&dialed, target).await).await;
            assert_eq!(outcome, expected(target), "old device, new host: {target}");
        }
        // An unreadable request: the new host resets the stream, as the
        // old one did.
        let (mut send, mut recv) = dialed.open_bi().await.unwrap();
        send.write_all(&[9, 0, 1, b'x']).await.unwrap();
        assert!(recv.read_to_end(16).await.is_err());
        dialed.close(0, b"done");
        rt::time::timeout(GUARD, serving).await.unwrap().unwrap();

        // An old host serving a new device's connection.
        let (dialed, accepted) = plain_connection(&host, &client).await;
        let permits = Arc::new(switchy_async::sync::Semaphore::new(8));
        let serving = tokio::spawn(crate::host_scope(legacy::serve_requests(
            accepted,
            services.old_resolve(),
            permits,
        )));
        for target in TARGETS {
            let outcome = new_outcome(open(&dialed, target).await).await;
            assert_eq!(outcome, expected(target), "new device, old host: {target}");
        }
        dialed.close(0, b"done");
        rt::time::timeout(GUARD, serving).await.unwrap().unwrap();
    })
    .await;
}

/// A node over one loopback endpoint, with bmux's resumable streams (and
/// its forward names, for the new code's [`Node::forward_over_link`]).
async fn node() -> (Node, PeerAddr) {
    let secret = quic::SecretKey::generate();
    let endpoint = quic::Endpoint::bind(&quic::EndpointConfig {
        alpns: vec![SESSION_V2_ALPN.to_vec()],
        ..super::super::config(
            &secret,
            &RelayPolicy::Disabled,
            Some("127.0.0.1:0".parse().unwrap()),
            &[],
        )
    })
    .await
    .unwrap();
    let addr = endpoint.bound_sockets().into_iter().fold(
        PeerAddr::new(PeerId::from_bytes(secret.public().as_bytes()).unwrap()),
        |addr, socket| addr.with_hint(AddrHint::Direct(socket)),
    );
    let node = NodeBuilder::new(switchy_p2p::SecretKey::from_bytes(&secret.to_bytes()))
        .protocol(SESSION_V2_ALPN)
        .resume(resume_config())
        .forward_config(config())
        .backend(switchy_connect::P2pBackend::new(P2pEndpoint::new(endpoint)))
        .build();
    (node, addr)
}

/// Serve every link `host` accepts: its forward streams with the new code
/// (`new`) or the old.
fn serve_links(host: Arc<Node>, services: Services, new: bool) {
    let forwards = forwarding(8);
    tokio::spawn(crate::host_scope(async move {
        while let Some(link) = host.accept().await {
            let forwards = forwards.clone();
            tokio::spawn(crate::host_scope(async move {
                while let Some((kind, stream)) = link.accept_resumable().await {
                    assert_eq!(kind, 1);
                    let forwards = forwards.clone();
                    tokio::spawn(crate::host_scope(async move {
                        if new {
                            serve_on(stream, services.new_resolve(), &forwards).await;
                        } else {
                            legacy::serve_on(
                                stream,
                                services.old_resolve(),
                                Arc::new(switchy_async::sync::Semaphore::new(8)),
                            )
                            .await;
                        }
                    }));
                }
            }));
        }
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn old_and_new_interoperate_over_a_link() {
    crate::host_scope(async {
        let services = Services::start().await;
        for new_host in [true, false] {
            let (host, host_addr) = node().await;
            let host = Arc::new(host);
            serve_links(Arc::clone(&host), services, new_host);
            let (device, _) = node().await;
            let dial = || Dial::new(host_addr.clone(), SESSION_V2_ALPN).with_timeout(GUARD);
            for target in TARGETS {
                let outcome = if new_host {
                    // An old device: a kind-1 stream, then the old request.
                    let link = device.dial(host_addr.id, dial()).await.unwrap();
                    let stream = link.open_resumable(1).await.unwrap();
                    old_outcome(legacy::request_on(stream, target).await).await
                } else {
                    // A new device: switchy_connect's forward over the link.
                    match device
                        .forward_over_link(host_addr.id, dial(), target.as_bytes())
                        .await
                    {
                        Ok(LinkForward::Forwarded(forwarded)) => {
                            assert_eq!(
                                forwarded.route(),
                                switchy_connect::forward::ForwardRoute::Link
                            );
                            exercise(forwarded.stream, forwarded.datagrams).await
                        }
                        Err(switchy_connect::forward::ForwardError::Refused(refusal)) => {
                            Outcome::Refused(refusal.to_string())
                        }
                        other => panic!("{target}: {other:?}"),
                    }
                };
                let who = if new_host {
                    "old device, new host"
                } else {
                    "new device, old host"
                };
                assert_eq!(outcome, expected(target), "{who} over a link: {target}");
            }
            device.close(0, b"done").await;
            host.close(0, b"done").await;
        }
    })
    .await;
}
