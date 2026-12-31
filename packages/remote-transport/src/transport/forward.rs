//! Byte streams from a paired device to services on the host (`bmux/forward/1`).
//!
//! A device asks for a *target* by name on each bidirectional stream of a
//! forward connection; the host decides what the name means and whether this
//! device may reach it, then joins the stream to that service until either
//! side closes. Nothing here knows what targets are: the host's [`Resolver`]
//! names them (an app's port, for example), so the same streams serve any
//! feature that needs a device to reach something on the host.
//!
//! The protocol is `switchy_connect`'s forwarding
//! ([`switchy_connect::forward`]) with bmux's names on it ([`config`]):
//! `bmux/forward/1` connections, kind 1 (`forward`) on links, version 1,
//! UTF-8 targets of up to [`MAX_TARGET`] bytes. This module keeps what is
//! bmux's: targets resolved per paired device, the QUIC connections plain
//! forwards ride, and the text bmux reports.
//!
//! The copying happens next to the listener: bundled, in the process that
//! owns the QUIC connection, with no extra local socket; in a dynamic
//! plugin, between host streams the plugin polls. Only the decision crosses
//! to the resolver: once per stream, never per byte.
//!
//! A forward connection is admitted like a `bmux/session/2` one: the device
//! key vouches for the connection's endpoint key ([`super::delegation`]).
//! Admission is the listener's job; [`serve`] starts after it.
//!
//! **Over a link.** A device with a link to the host ([`super::links`])
//! carries each forwarded stream on it instead, as a resumable stream of
//! kind [`StreamKind::Forward`](super::links::StreamKind::Forward), so a
//! forwarded TCP connection survives the link moving between routes, with
//! no byte lost or repeated. The stream carries exactly what a
//! `bmux/forward/1` stream does (the request, the answer, then the bytes or
//! datagrams), and the host answers it the same way, with the same
//! resolver and the device its link was admitted for ([`serve_on`]). A host
//! that takes no forwards on its links (one from before them, or one that
//! forwards nothing) is reached on `bmux/forward/1` as before, and so is a
//! forward the link has no room for. UDP targets keep their length-prefixed
//! datagrams on the resumable stream: reliable and in order, as on a QUIC
//! stream, and they move with the link too.
//!
//! ```text
//! device -> host  version (1) | target length (u16 BE) | target (UTF-8)
//! host -> device  OPEN (0), then raw bytes both ways
//!                 or OPEN_DATAGRAMS (5), then datagrams both ways
//!                 or a refusal code | reason length (u16 BE) | reason, then finish
//! datagram        length (u16 BE) | payload
//! ```
//!
//! A TCP target joins the stream to a connection: finishing one direction
//! half-closes the joined service connection in that direction, as TCP does;
//! a stream reset or a closed connection ends both.
//!
//! A UDP target ([`Target::Udp`]) carries datagrams instead: each one
//! length-prefixed on the stream ([`encode_datagram`]), sent to the service
//! from a socket the host binds for this stream alone, so the service's
//! replies come back on the same stream. The stream ending ends the socket.
use crate::trust::Device;
use async_trait::async_trait;
use bmux_error::Result;
use bmux_plugin_runtime::rt::io::Duplex;
use bmux_plugin_runtime::rt::quic::p2p::P2pConnection;
use bmux_plugin_runtime::rt::{self, quic};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::time::Duration;
use switchy_async::io::DuplexStream;
use switchy_connect::admission::Credential;
use switchy_connect::forward::{
    DatagramSocket, Destination, ForwardConfig, ForwardLimits, ForwardRoute, Requester, ServeError,
};
use switchy_connect::p2p::P2pSession;
use switchy_thread::sync::Arc;

pub use switchy_connect::forward::{
    Forwarded, Forwarding, MAX_DATAGRAM, MAX_REASON, MAX_TARGET, OPEN, OPEN_DATAGRAMS, Refusal,
    encode_datagram, read_datagram,
};

/// How long the host waits to connect to a resolved target.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// What a [`Target::Served`] stream holds in each direction.
const SERVED_BUFFER: usize = 64 * 1024;

/// bmux's names on `switchy_connect`'s forwarding: `bmux/forward/1`
/// connections, kind 1 (`forward`) on links, version 1, and UTF-8 targets
/// of up to [`MAX_TARGET`] bytes.
#[must_use]
pub fn config() -> ForwardConfig {
    ForwardConfig::new()
        .with_protocol(super::FORWARD_ALPN)
        .with_kind(super::links::StreamKind::Forward.id(), "forward")
        .with_text_targets(true)
}

/// Where the host joins a forwarded stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// A TCP service, connected to from the host.
    Tcp(SocketAddr),
    /// A UDP service: the stream carries datagrams to and from it.
    Udp(SocketAddr),
    /// This process itself, on a stream in memory.
    Served(Serve),
    /// The target, its destination changed by the wrap once reached: a
    /// share's streams ended when it is withdrawn, say
    /// ([`Destination::stream_until`]).
    Wrapped(Box<Self>, Wrap),
}

/// What answers a [`Target::Served`], called once per stream: the stream ends
/// when the future does.
#[derive(Clone)]
pub struct Serve(Arc<dyn Fn(DuplexStream) -> Serving + Send + Sync>);

type Serving = Pin<Box<dyn Future<Output = ()> + Send>>;

impl Serve {
    /// Answer streams with `serve`.
    pub fn new<F: Future<Output = ()> + Send + 'static>(
        serve: impl Fn(DuplexStream) -> F + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(move |stream| Box::pin(serve(stream))))
    }
}

impl std::fmt::Debug for Serve {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Serve")
    }
}

/// Two are equal when they are the same one.
impl PartialEq for Serve {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Serve {}

/// A change to the destination a [`Target::Wrapped`] reaches, applied once
/// per stream.
#[derive(Clone)]
pub struct Wrap(Arc<dyn Fn(Destination) -> Destination + Send + Sync>);

impl Wrap {
    /// A wrap applying `wrap` to each reached destination.
    pub fn new(wrap: impl Fn(Destination) -> Destination + Send + Sync + 'static) -> Self {
        Self(Arc::new(wrap))
    }

    /// `destination`, wrapped.
    #[must_use]
    pub fn apply(&self, destination: Destination) -> Destination {
        (self.0)(destination)
    }
}

impl std::fmt::Debug for Wrap {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Wrap")
    }
}

/// Two wraps are equal when they are the same wrap.
impl PartialEq for Wrap {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Wrap {}

/// A boxed resolution, so resolvers can be shared as `dyn Resolver`.
pub type Resolution<'a> = Pin<Box<dyn Future<Output = Result<Target, Refusal>> + Send + 'a>>;

/// What a target name means on this host, and who may reach it.
pub trait Resolver: Send + Sync {
    /// Resolve `target` for `device`, an active paired device.
    ///
    /// Called once per forwarded stream, before any of its bytes are read.
    fn resolve<'a>(&'a self, device: &'a Device, target: &'a str) -> Resolution<'a>;
}

/// A forwarded stream on the device's side.
///
/// Write to reach the target, read what it sends back. Shutting down writing
/// finishes the stream. A QUIC stream of a `bmux/forward/1` connection, or a
/// resumable stream on a link.
pub type ForwardStream = switchy_connect::forward::ForwardStream;

/// What a request's target means, decided by whoever serves the requests: a
/// paired device's [`Resolver`] for [`serve`], a host's shares for
/// [`super::share`].
pub type Resolve = Arc<dyn Fn(String) -> Resolution<'static> + Send + Sync>;

/// `resolver`'s answers for `device`, as a [`Resolve`].
///
/// What [`serve`] answers a device's forward connection with, and what a
/// link from that device answers its forward streams with ([`serve_on`]).
#[must_use]
pub fn device_resolve(device: Device, resolver: Arc<dyn Resolver>) -> Resolve {
    let device = Arc::new(device);
    Arc::new(move |target: String| {
        let (device, resolver) = (Arc::clone(&device), Arc::clone(&resolver));
        Box::pin(async move { resolver.resolve(&device, &target).await })
    })
}

/// `resolver`'s answers for the device `key`, admitted as `principal`, with
/// the device read from `trust` for each stream, as a [`Resolve`].
///
/// A device that is no longer active as `principal` (revoked, or paired
/// again since) is refused [`Refusal::Forbidden`]; otherwise its stream is
/// resolved for the device as it is now, so a role change applies to every
/// later stream of a connection or link admitted before it. The answer does not
/// keep the store open: once hosting has closed it, streams are refused.
#[must_use]
pub fn live_device_resolve(
    trust: &Arc<crate::trust::TrustStore>,
    key: String,
    principal: switchy_uuid::Uuid,
    resolver: Arc<dyn Resolver>,
) -> Resolve {
    let trust = Arc::downgrade(trust);
    let key = Arc::new(key);
    Arc::new(move |target: String| {
        let device = trust
            .upgrade()
            .and_then(|trust| trust.get(&key))
            .filter(|device| {
                device.state == crate::trust::DeviceState::Active && device.principal == principal
            });
        let resolver = Arc::clone(&resolver);
        Box::pin(async move {
            let device = device.ok_or(Refusal::Forbidden)?;
            resolver.resolve(&device, &target).await
        })
    })
}

/// Forwards served `streams` at once, every route and device together.
///
/// A stream opened when none is left is answered [`Refusal::Busy`]. Each
/// request is resolved by the [`Resolve`] its requester carries
/// ([`serve`], [`serve_on`], [`serve_requests`]); the streams of plain
/// connections run on named host tasks.
#[must_use]
pub fn forwarding(streams: usize) -> Forwarding {
    Forwarding::new(
        Targets,
        config(),
        // Links' own limit is their resumable stream kind's
        // (`links::resume_config`).
        ForwardLimits::new().with_streams(streams),
    )
    .with_spawner(|task| drop(rt::spawn_named("remote-forward-stream", task)))
    .with_on_error(|error| {
        switchy_log::debug!(error = %error, "remote.forward.stream_ended");
    })
}

/// The requester of a stream whose target `resolve` decides, on `route`.
pub(crate) fn requester(resolve: Resolve, route: ForwardRoute) -> Requester {
    Requester::new(route).with_credential(Credential::new(resolve))
}

/// Resolves each target with the [`Resolve`] its requester carries, then
/// reaches it: a TCP connection or a connected UDP socket.
struct Targets;

#[async_trait]
impl switchy_connect::forward::Resolver for Targets {
    async fn resolve(
        &self,
        requester: &Requester,
        target: &[u8],
    ) -> std::result::Result<Destination, Refusal> {
        let resolve = requester
            .credential()
            .and_then(Credential::get::<Resolve>)
            .ok_or(Refusal::NotFound)?;
        // Targets are text (`config`): a request naming other bytes is
        // unreadable before it gets here.
        let target = String::from_utf8_lossy(target).into_owned();
        reach(resolve(target).await?).await
    }
}

/// Reach `target`: a TCP connection or a connected UDP socket, wrapped as
/// it says.
async fn reach(target: Target) -> std::result::Result<Destination, Refusal> {
    match target {
        Target::Wrapped(target, wrap) => Ok(wrap.apply(Box::pin(reach(*target)).await?)),
        Target::Served(serve) => {
            let (near, far) = switchy_async::io::duplex(SERVED_BUFFER);
            drop(rt::spawn_named("remote-forward-served", (serve.0)(far)));
            Ok(Destination::stream(near))
        }
        Target::Tcp(address) => {
            match rt::time::timeout(CONNECT_TIMEOUT, rt::net::TcpStream::connect(address)).await {
                Ok(Ok(service)) => Ok(Destination::stream(service)),
                Ok(Err(error)) => Err(Refusal::Unavailable(format!(
                    "not accepting connections ({error})"
                ))),
                Err(_) => Err(Refusal::Unavailable(
                    "did not accept the connection in time".to_owned(),
                )),
            }
        }
        Target::Udp(address) => match rt::net::UdpSocket::connect(address).await {
            Ok(socket) => Ok(Destination::datagrams(Udp(socket))),
            Err(error) => Err(Refusal::Unavailable(format!("can't send to it ({error})"))),
        },
    }
}

/// A UDP socket connected to one service, for one forwarded stream.
struct Udp(rt::net::UdpSocket);

#[async_trait]
impl DatagramSocket for Udp {
    async fn send(&self, datagram: &[u8]) -> std::io::Result<()> {
        self.0.send(datagram).await.map(drop)
    }

    async fn recv(&self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.recv(buffer).await
    }
}

/// Serve the forward streams of an admitted `connection` from `device` until
/// the connection closes.
///
/// Each stream holds one permit of `forwarding` while it is joined; a stream
/// opened when none is left is refused as [`Refusal::Busy`]. Closing the
/// connection (a revocation, say) ends every stream on it.
pub async fn serve(
    connection: quic::Connection,
    device: Device,
    resolver: Arc<dyn Resolver>,
    forwarding: &Forwarding,
) {
    serve_requests(connection, device_resolve(device, resolver), forwarding).await;
}

/// Serve the one forward request `stream` carries.
///
/// `stream` is a forward stream of a link (see [`super::links`]): its
/// request is resolved with `resolve` and the stream joined to its target
/// until either side ends, as [`serve_requests`] does for each stream of a
/// connection.
///
/// The stream holds one permit of `forwarding` while it is joined; when none
/// is left it is answered [`Refusal::Busy`].
pub async fn serve_on(stream: impl Duplex, resolve: Resolve, forwarding: &Forwarding) {
    let requester = requester(resolve, ForwardRoute::Link);
    if let Err(error) = forwarding.serve(stream, &requester).await {
        ended(&error);
    }
}

fn ended(error: &ServeError) {
    switchy_log::debug!(error = %error, "remote.forward.stream_ended");
}

/// Serve the forward requests the peer opens on `connection` until it closes.
///
/// Each is resolved by `resolve`: [`serve`] without a device, for streams
/// whose target names something other than a device's reach (a share,
/// opened by a relay). A stream whose request is unreadable is reset with
/// 400.
pub async fn serve_requests(
    connection: quic::Connection,
    resolve: Resolve,
    forwarding: &Forwarding,
) {
    let session = P2pSession::new(P2pConnection::new(connection));
    forwarding
        .serve_session(&session, &requester(resolve, ForwardRoute::Plain))
        .await;
}

/// `error` (a forward's, on a plain stream or a link), as bmux has always
/// reported it.
pub(crate) fn transport_error(error: std::io::Error) -> bmux_error::Error {
    if error.kind() == std::io::ErrorKind::TimedOut {
        return bmux_error::Error::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "deadline has elapsed",
        ))
        .context("the host did not answer the forward request in time");
    }
    bmux_error::Error::new(error)
}

/// Open a stream to `target` on an admitted forward `connection`.
///
/// The outer result is the transport; the inner one is the host's answer.
///
/// # Errors
///
/// Fails when `target` is empty or longer than [`MAX_TARGET`] bytes, when no
/// stream can be opened on `connection`, or when the host doesn't answer
/// within the answer timeout or answers with something unreadable.
pub async fn open(
    connection: &quic::Connection,
    target: &str,
) -> Result<std::result::Result<Forwarded, Refusal>> {
    config()
        .check_target(target.as_bytes())
        .map_err(bmux_error::Error::new)?;
    let (send, recv) =
        bmux_error::Context::context(connection.open_bi().await, "open a forward stream")?;
    request_on(switchy_async::io::join(recv, send), target).await
}

/// Ask for `target` on `stream`, a stream the host serves forward requests
/// on (a QUIC stream of a forward connection, or a forward stream of a
/// link), and wait for its answer.
///
/// The outer result is the transport; the inner one is the host's answer.
///
/// # Errors
///
/// Fails when `target` is not a valid name, or when the host doesn't
/// answer within the answer timeout or answers with something unreadable.
pub async fn request_on(
    stream: impl Duplex,
    target: &str,
) -> Result<std::result::Result<Forwarded, Refusal>> {
    switchy_connect::forward::request(stream, target.as_bytes(), &config())
        .await
        .map_err(transport_error)
}

// Not in simulator builds: its tests use real sockets (`cargo sim remote` runs this code there).
#[cfg(all(test, not(feature = "simulator")))]
#[path = "forward_wire_tests.rs"]
mod wire_tests;

// Not in simulator builds: its tests use real sockets (`cargo sim remote` runs this code there).
#[cfg(all(test, not(feature = "simulator")))]
mod tests {
    use super::*;
    use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[test]
    fn refusals_round_trip_and_open_answers_are_none() {
        for refusal in [
            Refusal::NotFound,
            Refusal::Forbidden,
            Refusal::Unavailable("connection refused".to_owned()),
            Refusal::Busy,
        ] {
            let reason = refusal.reason().to_owned();
            assert_eq!(Refusal::from_wire(refusal.code(), reason), Some(refusal));
        }
        assert_eq!(Refusal::from_wire(OPEN, String::new()), None);
        assert_eq!(Refusal::from_wire(OPEN_DATAGRAMS, String::new()), None);
        // Other codes are an application's own refusals.
        assert_eq!(
            Refusal::from_wire(200, String::new()),
            Refusal::other(200, "")
        );
    }

    use crate::relay::RelayPolicy;
    use crate::transport::FORWARD_ALPN;
    use crate::transport::manager::{ClientTransport, ConnectionManager, HostRoute};
    use crate::trust::{DeviceState, Role};

    /// `echo` reaches a TCP echo service, `udp-echo` a UDP one, `secret` is
    /// forbidden, `down` is a port nothing listens on, and anything else
    /// does not exist.
    struct Fixed {
        echo: SocketAddr,
        udp_echo: SocketAddr,
        down: SocketAddr,
    }

    impl Resolver for Fixed {
        fn resolve<'a>(&'a self, _device: &'a Device, target: &'a str) -> Resolution<'a> {
            Box::pin(async move {
                match target {
                    "echo" => Ok(Target::Tcp(self.echo)),
                    "udp-echo" => Ok(Target::Udp(self.udp_echo)),
                    "down" => Ok(Target::Tcp(self.down)),
                    "secret" => Err(Refusal::Forbidden),
                    _ => Err(Refusal::NotFound),
                }
            })
        }
    }

    async fn echo_service() -> SocketAddr {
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

    /// A UDP service answering each datagram with it, reversed.
    async fn udp_echo_service() -> SocketAddr {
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
        address
    }

    async fn closed_port() -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    }

    /// A host that admits `device` by delegation (and nothing else) and serves
    /// its forward streams with `permits` streams at once.
    async fn host(device: quic::PublicKey, permits: usize) -> HostRoute {
        let secret = quic::SecretKey::generate();
        let endpoint = quic::Endpoint::bind(&quic::EndpointConfig {
            alpns: vec![FORWARD_ALPN.to_vec()],
            ..super::super::config(
                &secret,
                &RelayPolicy::Disabled,
                Some("127.0.0.1:0".parse().unwrap()),
                &[],
            )
        })
        .await
        .unwrap();
        let route = HostRoute {
            host_key: secret.public(),
            addrs: endpoint.bound_sockets(),
            relay: None,
        };
        let resolver: Arc<dyn Resolver> = Arc::new(Fixed {
            echo: echo_service().await,
            udp_echo: udp_echo_service().await,
            down: closed_port().await,
        });
        let streams = forwarding(permits);
        drop(rt::spawn(async move {
            while let Ok(Some(incoming)) = endpoint.accept().await {
                let resolver = Arc::clone(&resolver);
                let streams = streams.clone();
                let host = secret.public();
                drop(rt::spawn(async move {
                    let connection = incoming.accept().await.unwrap();
                    let (vouched, answer) =
                        crate::transport::delegation::receive(&connection, &host)
                            .await
                            .unwrap();
                    assert_eq!(vouched, device);
                    crate::transport::delegation::admit(answer).await;
                    let device = Device {
                        key: vouched.to_string(),
                        principal: switchy_uuid::Uuid::new_v4(),
                        name: "laptop".to_owned(),
                        state: DeviceState::Active,
                        role: Role::Full,
                        revision: 1,
                        approved_at: None,
                        last_seen: None,
                        revoked_by: None,
                    };
                    serve(connection, device, resolver, &streams).await;
                }));
            }
        }));
        route
    }

    fn manager() -> (quic::SecretKey, Arc<ConnectionManager>) {
        let secret = quic::SecretKey::generate();
        let transport = ClientTransport {
            relay: RelayPolicy::Disabled,
            bind_addr: Some("127.0.0.1:0".parse().unwrap()),
            link_tuning: crate::transport::links::RoutePolicyOverrides::default(),
            links: false,
        };
        let manager = ConnectionManager::separate_process(&secret, &transport);
        (secret, manager)
    }

    const TIMEOUT: Duration = Duration::from_secs(10);

    #[tokio::test(flavor = "multi_thread")]
    async fn a_forwarded_stream_carries_bytes_both_ways_and_half_closes() {
        crate::host_scope(async move {
            let (secret, manager) = manager();
            let route = host(secret.public(), 8).await;
            // Several streams share one forward connection.
            for round in 0..3 {
                let mut stream = manager
                    .open_forward(&route, "echo", TIMEOUT)
                    .await
                    .unwrap()
                    .unwrap()
                    .stream;
                let message = format!("hello {round}");
                stream.write_all(message.as_bytes()).await.unwrap();
                // Finishing our direction half-closes the service's input; the
                // echo then ends its output, which ends our read.
                stream.shutdown().await.unwrap();
                let mut echoed = String::new();
                stream.read_to_string(&mut echoed).await.unwrap();
                assert_eq!(echoed, message);
            }
            assert_eq!(manager.live_connections().await, 1);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_udp_target_carries_datagrams_with_their_boundaries() {
        crate::host_scope(async move {
            let (secret, manager) = manager();
            let route = host(secret.public(), 8).await;
            let forwarded = manager
                .open_forward(&route, "udp-echo", TIMEOUT)
                .await
                .unwrap()
                .unwrap();
            assert!(forwarded.datagrams);
            let mut stream = forwarded.stream;
            // Two datagrams written at once arrive as two, each answered.
            let mut frames = encode_datagram(b"abc").unwrap();
            frames.extend(encode_datagram(b"hello").unwrap());
            stream.write_all(&frames).await.unwrap();
            for expected in [&b"cba"[..], b"olleh"] {
                let reply = rt::time::timeout(TIMEOUT, read_datagram(&mut stream))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(reply.as_deref(), Some(expected));
            }
            // Finishing our side ends the exchange; the host finishes its own.
            stream.shutdown().await.unwrap();
            let end = rt::time::timeout(TIMEOUT, read_datagram(&mut stream))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(end, None);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_host_answers_refusals_without_joining() {
        crate::host_scope(async move {
        let (secret, manager) = manager();
        let route = host(secret.public(), 8).await;
        let answer = |target: &'static str| {
            let manager = Arc::clone(&manager);
            let route = route.clone();
            async move {
                manager
                    .open_forward(&route, target, TIMEOUT)
                    .await
                    .unwrap()
                    .err()
            }
        };
        assert_eq!(answer("missing").await, Some(Refusal::NotFound));
        assert_eq!(answer("secret").await, Some(Refusal::Forbidden));
        assert!(matches!(
            answer("down").await,
            Some(Refusal::Unavailable(reason)) if reason.starts_with("not accepting connections")
        ));
        // Refusals leave the connection usable.
        assert!(answer("echo").await.is_none());
        // An invalid name never reaches the host.
        assert!(manager.open_forward(&route, "", TIMEOUT).await.is_err());
        let long = "x".repeat(MAX_TARGET + 1);
        assert!(manager.open_forward(&route, &long, TIMEOUT).await.is_err());
            })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_host_out_of_stream_permits_answers_busy() {
        crate::host_scope(async move {
            let (secret, manager) = manager();
            let route = host(secret.public(), 1).await;
            let held = manager
                .open_forward(&route, "echo", TIMEOUT)
                .await
                .unwrap()
                .unwrap();
            let refused = manager
                .open_forward(&route, "echo", TIMEOUT)
                .await
                .unwrap()
                .err();
            assert_eq!(refused, Some(Refusal::Busy));
            drop(held);
        })
        .await;
    }
}
