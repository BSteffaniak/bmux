//! Byte streams from a paired device to services on the host (`bmux/forward/1`).
//!
//! A device asks for a *target* by name on each bidirectional stream of a
//! forward connection; the host decides what the name means and whether this
//! device may reach it, then joins the stream to that service until either
//! side closes. Nothing here knows what targets are: the host's [`Resolver`]
//! names them (an app's port, for example), so the same streams serve any
//! feature that needs a device to reach something on the host.
//!
//! The copying happens here, next to the listener: bundled, in the process
//! that owns the QUIC connection, with no extra local socket; in a dynamic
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
//! stream, and they move with the link too (unreliable link datagrams would
//! neither resume nor keep their order, which a forward never promised to
//! lose).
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
//! Datagrams keep their order and are never lost on the way (the stream is
//! reliable); a UDP service sees them as any client's.
use crate::trust::Device;
use bmux_error::{Context, Result, ensure};
use bmux_plugin_runtime::rt::io::Duplex;
use bmux_plugin_runtime::rt::{self, quic};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use switchy_async::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// Wire version of a forward request.
const VERSION: u8 = 1;
/// Longest target name, in bytes.
pub const MAX_TARGET: usize = 256;
/// Longest refusal reason, in bytes; longer reasons are cut on a character
/// boundary.
pub const MAX_REASON: usize = 256;
/// The host's answer when the stream is joined to the target.
const OPEN: u8 = 0;
/// The host's answer when the stream carries datagrams to a UDP target.
const OPEN_DATAGRAMS: u8 = 5;
/// The largest datagram a stream carries (its length prefix's range).
pub const MAX_DATAGRAM: usize = u16::MAX as usize;
/// Stream reset code for a request the host could not read.
const MALFORMED_REQUEST: u32 = 400;
/// How long the host waits for a stream's request. A device sends it right
/// after opening the stream, so a silent stream is a stalled or hostile peer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a device waits for the host's answer: resolving the target and
/// connecting to it.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the host waits to connect to a resolved target.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Why the host would not join a stream to its target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No target by that name.
    NotFound,
    /// The target exists, but this device may not reach it.
    Forbidden,
    /// The target could not be reached, for the reason given.
    Unavailable(String),
    /// The host is serving as many forwarded streams as it allows.
    Busy,
}

impl Refusal {
    const fn code(&self) -> u8 {
        match self {
            Self::NotFound => 1,
            Self::Forbidden => 2,
            Self::Unavailable(_) => 3,
            Self::Busy => 4,
        }
    }

    fn reason(&self) -> &str {
        match self {
            Self::Unavailable(reason) => reason,
            Self::NotFound | Self::Forbidden | Self::Busy => "",
        }
    }

    fn from_wire(code: u8, reason: String) -> Option<Self> {
        Some(match code {
            1 => Self::NotFound,
            2 => Self::Forbidden,
            3 => Self::Unavailable(reason),
            4 => Self::Busy,
            _ => return None,
        })
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("no such target on the host"),
            Self::Forbidden => f.write_str("this device may not reach that target"),
            Self::Unavailable(reason) if reason.is_empty() => {
                f.write_str("the target is unavailable")
            }
            Self::Unavailable(reason) => write!(f, "the target is unavailable: {reason}"),
            Self::Busy => f.write_str("the host is forwarding too many streams; try again"),
        }
    }
}

/// Where the host joins a forwarded stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// A TCP service, connected to from the host.
    Tcp(SocketAddr),
    /// A UDP service: the stream carries datagrams to and from it.
    Udp(SocketAddr),
}

/// One datagram as a forward stream carries it: its length (u16 BE), then
/// it. `None` when it is longer than [`MAX_DATAGRAM`].
#[must_use]
pub fn encode_datagram(payload: &[u8]) -> Option<Vec<u8>> {
    let length = u16::try_from(payload.len()).ok()?;
    let mut frame = Vec::with_capacity(2 + payload.len());
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(payload);
    Some(frame)
}

/// Read one datagram from a forward stream; `None` at the end of the stream.
///
/// # Errors
///
/// Fails when the stream fails or ends inside a datagram.
pub async fn read_datagram<R: switchy_async::io::AsyncRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut length = [0; 2];
    match reader.read_exact(&mut length).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut payload = vec![0; usize::from(u16::from_be_bytes(length))];
    reader.read_exact(&mut payload).await?;
    Ok(Some(payload))
}

/// An opened forward stream, and whether it carries datagrams (a UDP
/// target) rather than bytes.
pub struct Forwarded {
    pub stream: ForwardStream,
    pub datagrams: bool,
}

impl std::fmt::Debug for Forwarded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Forwarded")
            .field("datagrams", &self.datagrams)
            .finish_non_exhaustive()
    }
}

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
pub type ForwardStream = Box<dyn Duplex>;

/// Serve the forward streams of an admitted `connection` from `device` until
/// the connection closes.
///
/// Each stream holds one permit of `streams` while it is joined; a stream
/// opened when none is left is refused as [`Refusal::Busy`]. Closing the
/// connection (a revocation, say) ends every stream on it.
pub async fn serve(
    connection: quic::Connection,
    device: Device,
    resolver: Arc<dyn Resolver>,
    streams: Arc<switchy_async::sync::Semaphore>,
) {
    serve_requests(connection, device_resolve(device, resolver), streams).await;
}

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

/// Serve the one forward request `stream` carries.
///
/// `stream` is a forward stream of a link (see [`super::links`]): its
/// request is resolved with `resolve` and the stream joined to its target
/// until either side ends, as [`serve_requests`] does for each stream of a
/// connection.
///
/// The stream holds one permit of `streams` while it is joined; when none
/// is left it is answered [`Refusal::Busy`].
pub async fn serve_on(
    stream: impl Duplex,
    resolve: Resolve,
    streams: Arc<switchy_async::sync::Semaphore>,
) {
    let (mut recv, mut send) = switchy_async::io::split(stream);
    let Ok(permit) = streams.try_acquire_owned() else {
        let _ = refuse(&mut send, &Refusal::Busy).await;
        return;
    };
    let served = async {
        // A request that never comes or can't be read ends the stream.
        let target = timed_request(&mut recv).await?;
        answer(recv, send, target, &resolve).await
    };
    if let Err(error) = served.await {
        switchy_log::debug!(error = %format!("{error:#}"), "remote.forward.stream_ended");
    }
    drop(permit);
}

/// What a request's target means, decided by whoever serves the requests: a
/// paired device's [`Resolver`] for [`serve`], a host's shares for
/// [`super::share`].
pub type Resolve = Arc<dyn Fn(String) -> Resolution<'static> + Send + Sync>;

/// Serve the forward requests the peer opens on `connection` until it closes.
///
/// Each is resolved by `resolve`: [`serve`] without a device, for streams
/// whose target names something other than a device's reach (a share,
/// opened by a relay).
pub async fn serve_requests(
    connection: quic::Connection,
    resolve: Resolve,
    streams: Arc<switchy_async::sync::Semaphore>,
) {
    let mut tasks = Vec::new();
    while let Ok((mut send, recv)) = connection.accept_bi().await {
        // Forget streams that ended, so a long connection holds no handles.
        tasks.retain(|task: &rt::JoinHandle<()>| !task.is_finished());
        let Ok(permit) = Arc::clone(&streams).try_acquire_owned() else {
            tasks.push(rt::spawn_named("remote-forward-busy", async move {
                let _ = refuse(&mut send, &Refusal::Busy).await;
                drop(recv);
            }));
            continue;
        };
        let resolve = Arc::clone(&resolve);
        tasks.push(rt::spawn_named("remote-forward-stream", async move {
            if let Err(error) = serve_stream(send, recv, &resolve).await {
                switchy_log::debug!(error = %format!("{error:#}"), "remote.forward.stream_ended");
            }
            drop(permit);
        }));
    }
    // The connection closed: every stream on it ends.
    for task in tasks {
        task.abort();
    }
}

/// Read one stream's request, resolve it, and join the stream to its target.
async fn serve_stream(
    mut send: quic::SendStream,
    mut recv: quic::RecvStream,
    resolve: &Resolve,
) -> Result<()> {
    let target = match timed_request(&mut recv).await {
        Ok(target) => target,
        Err(error) => {
            let _ = send.reset(MALFORMED_REQUEST);
            return Err(error);
        }
    };
    answer(recv, send, target, resolve).await
}

/// A stream's request, within the request timeout.
async fn timed_request<R: AsyncRead + Unpin>(recv: &mut R) -> Result<String> {
    rt::time::timeout(REQUEST_TIMEOUT, read_request(recv))
        .await
        .context("forward request timed out")
        .and_then(|request| request)
}

/// Resolve `target` and join the stream (`recv`, `send`) to it, or answer
/// why not.
async fn answer<R, W>(recv: R, mut send: W, target: String, resolve: &Resolve) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let address = match resolve(target).await {
        Ok(Target::Tcp(address)) => address,
        Ok(Target::Udp(address)) => return serve_datagrams(send, recv, address).await,
        Err(refusal) => return refuse(&mut send, &refusal).await,
    };
    let service = match rt::time::timeout(CONNECT_TIMEOUT, rt::net::TcpStream::connect(address))
        .await
    {
        Ok(Ok(service)) => service,
        Ok(Err(error)) => {
            let reason = Refusal::Unavailable(format!("not accepting connections ({error})"));
            return refuse(&mut send, &reason).await;
        }
        Err(_) => {
            let reason = Refusal::Unavailable("did not accept the connection in time".to_owned());
            return refuse(&mut send, &reason).await;
        }
    };
    send.write_all(&[OPEN]).await?;
    join(service, recv, send).await.context("forwarded stream")
}

/// Copy both ways between `service` and a stream until both directions
/// ended. Finishing one direction half-closes the other side's writing in
/// that direction, as TCP does; a failure in either ends both.
async fn join<R, W>(service: rt::net::TcpStream, mut recv: R, mut send: W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (mut from_service, mut to_service) = switchy_async::io::split(service);
    let inbound = async {
        switchy_async::io::copy(&mut recv, &mut to_service).await?;
        to_service.shutdown().await
    };
    let outbound = async {
        switchy_async::io::copy(&mut from_service, &mut send).await?;
        send.shutdown().await
    };
    switchy_async::try_join!(inbound, outbound).map(|_| ())
}

/// Join a stream to the UDP service at `address`: datagrams the device
/// sends go to the service from a socket bound for this stream alone, and
/// what the service sends back to that socket comes back on the stream.
/// The device finishing the stream ends it.
async fn serve_datagrams<R, W>(mut send: W, mut recv: R, address: SocketAddr) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let socket = match rt::net::UdpSocket::connect(address).await {
        Ok(socket) => socket,
        Err(error) => {
            let reason = Refusal::Unavailable(format!("can't send to it ({error})"));
            return refuse(&mut send, &reason).await;
        }
    };
    send.write_all(&[OPEN_DATAGRAMS]).await?;
    let inbound = async {
        while let Some(datagram) = read_datagram(&mut recv).await? {
            // A datagram the service can't take now is lost, as UDP's are.
            if let Err(error) = socket.send(&datagram).await
                && !transient(&error)
            {
                return Err(error);
            }
        }
        Ok(())
    };
    let outbound = async {
        let mut buffer = vec![0; MAX_DATAGRAM];
        loop {
            let length = match socket.recv(&mut buffer).await {
                Ok(length) => length,
                Err(error) if transient(&error) => continue,
                Err(error) => return Err(error),
            };
            let frame = encode_datagram(&buffer[..length]).expect("a UDP datagram fits a frame");
            send.write_all(&frame).await?;
        }
    };
    // The service never ends the exchange; the device does, or a failure.
    let ended: std::io::Result<()> = switchy_async::select! {
        ended = inbound => ended,
        ended = outbound => ended,
    };
    ended.context("forwarded datagrams")?;
    send.shutdown().await?;
    Ok(())
}

/// Whether a UDP send or receive failure is one datagram's, not the
/// socket's: a connected socket reports the service refusing a datagram
/// (nothing listening yet, or a restart) on its next call.
fn transient(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::Interrupted
    )
}

async fn read_request<R: AsyncRead + Unpin>(recv: &mut R) -> Result<String> {
    let version = recv.read_u8().await?;
    ensure!(version == VERSION, "unsupported forward request version");
    let length = usize::from(recv.read_u16().await?);
    ensure!(
        (1..=MAX_TARGET).contains(&length),
        "forward target must be 1..={MAX_TARGET} bytes"
    );
    let mut bytes = vec![0; length];
    recv.read_exact(&mut bytes).await?;
    String::from_utf8(bytes).map_err(|_| bmux_error::err!("forward target is not UTF-8"))
}

/// Answer with `refusal` and finish the stream.
async fn refuse<W: AsyncWrite + Unpin>(send: &mut W, refusal: &Refusal) -> Result<()> {
    let reason = truncate(refusal.reason(), MAX_REASON).as_bytes();
    let length = u16::try_from(reason.len()).expect("reason is at most MAX_REASON bytes");
    let mut frame = Vec::with_capacity(3 + reason.len());
    frame.push(refusal.code());
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(reason);
    send.write_all(&frame).await?;
    send.shutdown().await?;
    Ok(())
}

/// The longest prefix of `text` of at most `limit` bytes that ends on a
/// character boundary.
fn truncate(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `target`'s length as a request carries it, when it is a valid name.
fn target_length(target: &str) -> Result<u16> {
    u16::try_from(target.len())
        .ok()
        .filter(|length| (1..=MAX_TARGET).contains(&usize::from(*length)))
        .ok_or_else(|| bmux_error::err!("forward target must be 1..={MAX_TARGET} bytes"))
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
    target_length(target)?;
    let (send, recv) = connection
        .open_bi()
        .await
        .context("open a forward stream")?;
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
    mut stream: impl Duplex,
    target: &str,
) -> Result<std::result::Result<Forwarded, Refusal>> {
    let length = target_length(target)?;
    let mut request = Vec::with_capacity(3 + target.len());
    request.push(VERSION);
    request.extend_from_slice(&length.to_be_bytes());
    request.extend_from_slice(target.as_bytes());
    stream.write_all(&request).await?;
    let answer = async {
        let code = stream.read_u8().await?;
        if code == OPEN || code == OPEN_DATAGRAMS {
            return Ok(Ok(code == OPEN_DATAGRAMS));
        }
        let length = usize::from(stream.read_u16().await?);
        ensure!(length <= MAX_REASON, "forward refusal reason is too long");
        let mut reason = vec![0; length];
        stream.read_exact(&mut reason).await?;
        let reason = String::from_utf8_lossy(&reason).into_owned();
        Refusal::from_wire(code, reason)
            .map(Err)
            .ok_or_else(|| bmux_error::err!("unknown forward answer {code}"))
    };
    let answer = rt::time::timeout(ANSWER_TIMEOUT, answer)
        .await
        .context("the host did not answer the forward request in time")??;
    Ok(answer.map(|datagrams| Forwarded {
        stream: Box::new(stream) as ForwardStream,
        datagrams,
    }))
}

#[cfg(test)]
#[path = "forward_wire_tests.rs"]
mod wire_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_round_trip_and_unknown_codes_are_rejected() {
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
        assert_eq!(Refusal::from_wire(200, String::new()), None);
    }

    #[test]
    fn reasons_are_cut_on_a_character_boundary() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("aé", 2), "a");
        assert_eq!(truncate(&"x".repeat(300), MAX_REASON).len(), MAX_REASON);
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
        let streams = Arc::new(switchy_async::sync::Semaphore::new(permits));
        drop(rt::spawn(async move {
            while let Ok(Some(incoming)) = endpoint.accept().await {
                let resolver = Arc::clone(&resolver);
                let streams = Arc::clone(&streams);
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
                    };
                    serve(connection, device, resolver, streams).await;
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
