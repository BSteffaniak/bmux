//! QUIC endpoints on the host runtime, the same API in both packaging modes.
//!
//! An [`Endpoint`] is bound from a secret key (its identity: peers dial its
//! public key, and the TLS handshake proves it), the ALPNs it accepts, a
//! relay policy and transport limits. Connections carry bidirectional
//! streams that implement Tokio's runtime-agnostic [`AsyncRead`] and
//! [`AsyncWrite`].
//!
//! Bundled builds with the `quic` feature drive `switchy_p2p`'s iroh backend
//! in process (its simulated one with the `simulator` feature). Dynamic
//! builds hold host objects through the plug-rt table: the host binds and
//! drives every endpoint on its runtime (Iroh's tasks never run inside the
//! plugin), and every operation names its objects by id within the plugin's
//! own scope. Reads and writes are polled with the plugin task's waker.
//!
//! Binding needs [`super::io::HostIo::Quic`] (`Declarations::host_io`); an
//! undeclared bind fails with [`io::ErrorKind::PermissionDenied`]. A host
//! from before `rt::quic` answers with [`io::ErrorKind::Unsupported`].
//! Close reasons and connect failures are structured ([`CloseReason`],
//! [`ConnectError`]).
//!
//! [`p2p`] puts these types under `switchy_p2p`'s peer-to-peer contract, the
//! same in both packaging modes.
use super::io::OpenRequest;
use super::net::Route;
use super::quic_wire::{BiIds, BindConfig, QuicInfo, WireAddr, WireSecret};
use super::remote_io::RemoteObject;
use serde::de::DeserializeOwned;
use std::{
    fmt, io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
};
use switchy_async::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, ReadBuf};
use switchy_thread::sync::Arc;

pub use super::quic_wire::{
    CloseReason, ConnectError, ConnectStage, Detail, IncomingAddr, NO_APPLICATION_PROTOCOL,
    Observation, ObservedEvent, PathInfo, RelayInfo, RelayMode, TransportLimits,
};
pub use iroh_base::{EndpointAddr, EndpointId, PublicKey, RelayUrl, SecretKey, Signature};

#[path = "quic_p2p.rs"]
pub mod p2p;

#[cfg(bmux_quic_local)]
use super::quic_local::{self, backend};
#[cfg(bmux_quic_local)]
use switchy_p2p::{
    Connection as _, Endpoint as _, Incoming as _, RecvStream as _, SendStream as _,
};

/// What to bind.
#[derive(Clone)]
pub struct EndpointConfig {
    /// The endpoint's identity.
    pub secret: SecretKey,
    /// ALPNs accepted from peers; empty accepts none (a dialing-only endpoint).
    pub alpns: Vec<Vec<u8>>,
    pub relay: RelayMode,
    /// Bind only this address.
    pub bind_addr: Option<SocketAddr>,
    /// Addresses to advertise besides the bound ones.
    pub external_addrs: Vec<SocketAddr>,
    /// Limits for connections this endpoint accepts, and for the ones it
    /// dials with default limits.
    pub transport: TransportLimits,
}
impl fmt::Debug for EndpointConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EndpointConfig")
            .field("id", &self.secret.public())
            .field("relay", &self.relay)
            .field("bind_addr", &self.bind_addr)
            .finish_non_exhaustive()
    }
}
impl EndpointConfig {
    /// An endpoint for `secret` with default relays and no accepted ALPNs.
    #[must_use]
    pub fn new(secret: SecretKey) -> Self {
        Self {
            secret,
            alpns: Vec::new(),
            relay: RelayMode::Default,
            bind_addr: None,
            external_addrs: Vec::new(),
            transport: TransportLimits::default(),
        }
    }

    fn wire(&self) -> BindConfig {
        BindConfig {
            secret: WireSecret(self.secret.to_bytes()),
            alpns: self.alpns.clone(),
            relay: self.relay.clone(),
            bind_addr: self.bind_addr,
            external_addrs: self.external_addrs.clone(),
            transport: self.transport,
        }
    }
}

fn wire_addr(addr: &EndpointAddr) -> WireAddr {
    WireAddr {
        id: *addr.id.as_bytes(),
        ips: addr.ip_addrs().copied().collect(),
        relays: addr.relay_urls().map(ToString::to_string).collect(),
    }
}

fn endpoint_addr(addr: &WireAddr) -> io::Result<EndpointAddr> {
    let invalid = |error: String| io::Error::new(io::ErrorKind::InvalidData, error);
    let id = PublicKey::from_bytes(&addr.id).map_err(|error| invalid(error.to_string()))?;
    let mut out = EndpointAddr::new(id);
    for ip in &addr.ips {
        out = out.with_ip_addr(*ip);
    }
    for relay in &addr.relays {
        out = out.with_relay_url(
            relay
                .parse::<RelayUrl>()
                .map_err(|error| invalid(error.to_string()))?,
        );
    }
    Ok(out)
}

fn public_key(bytes: &[u8; 32]) -> io::Result<PublicKey> {
    PublicKey::from_bytes(bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
}

fn decode<T: DeserializeOwned>(value: serde_json::Value) -> io::Result<T> {
    serde_json::from_value(value).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// What an operation produced on the host: a new object, or its outcome.
enum Outcome {
    Object(RemoteObject, Box<QuicInfo>),
    Settled(serde_json::Value),
}

/// A host object plus the route of the scope that owns it; every operation
/// on it is made in that scope.
struct Remote {
    route: Route,
    object: RemoteObject,
}
impl Remote {
    fn info(&self) -> io::Result<QuicInfo> {
        serde_json::from_slice(&self.object.info_bytes()?)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

fn outcome(object: RemoteObject) -> io::Result<Outcome> {
    let info: QuicInfo = serde_json::from_slice(&object.info_bytes()?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(match info {
        // Dropping the object releases it on the host.
        QuicInfo::Settled { value } => Outcome::Settled(value),
        info => Outcome::Object(object, Box::new(info)),
    })
}

async fn run(route: Route, request: &OpenRequest) -> io::Result<Outcome> {
    outcome(route.open(request).await?)
}

fn run_now(route: Route, request: &OpenRequest) -> io::Result<Outcome> {
    outcome(route.open_now(request)?)
}

fn unexpected() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unexpected QUIC host answer")
}

/// The settled value of a synchronous operation.
fn settle_now<T: DeserializeOwned>(route: Route, request: &OpenRequest) -> io::Result<T> {
    match run_now(route, request)? {
        Outcome::Settled(value) => decode(value),
        Outcome::Object(..) => Err(unexpected()),
    }
}

async fn settle<T: DeserializeOwned>(route: Route, request: &OpenRequest) -> io::Result<T> {
    match run(route, request).await? {
        Outcome::Settled(value) => decode(value),
        Outcome::Object(..) => Err(unexpected()),
    }
}

/// Start `request` now and wait for its outcome later: the returned future
/// owns everything it needs, so it outlives whatever started it.
fn start(
    route: Route,
    request: &OpenRequest,
) -> impl std::future::Future<Output = io::Result<Outcome>> + Send + 'static {
    let opened = match route {
        Route::Remote {
            table,
            matched,
            scope,
        } => RemoteObject::open(table, matched, scope, request),
        #[cfg(not(bmux_plugin_dylib))]
        Route::Local => Err(unexpected()),
    };
    async move {
        let (object, ready) = opened?;
        if !ready {
            std::future::poll_fn(|cx| object.poll_open(cx)).await?;
        }
        outcome(object)
    }
}

/// `error` from a host stream, carrying the `switchy_p2p::StreamError` the
/// host recorded for it, as a bundled stream's errors do; unchanged when
/// the host recorded none or predates recording them.
fn stream_error(remote: &Remote, error: io::Error) -> io::Error {
    let request = OpenRequest::QuicStreamError {
        stream: remote.object.id(),
    };
    match settle_now::<Option<switchy_p2p::StreamError>>(remote.route, &request) {
        Ok(Some(stream_error)) => stream_error.into(),
        _ => error,
    }
}

/// A host stream's poll outcome with [`stream_error`]'s errors.
fn stream_polled<T>(remote: &Remote, polled: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
    match polled {
        Poll::Ready(Err(error)) => Poll::Ready(Err(stream_error(remote, error))),
        other => other,
    }
}

/// A host-owned object's observation; empty when the host cannot say.
fn observe_remote(remote: &Remote) -> Observation {
    let request = OpenRequest::QuicObserve {
        object: remote.object.id(),
    };
    settle_now(remote.route, &request).unwrap_or_default()
}

fn adopt(route: Route, id: u64) -> io::Result<RemoteObject> {
    match route {
        Route::Remote { table, matched, .. } => Ok(RemoteObject::adopt(table, matched, id)),
        #[cfg(not(bmux_plugin_dylib))]
        Route::Local => Err(unexpected()),
    }
}

fn remote_error(error: &io::Error) -> ConnectError {
    ConnectError {
        stage: ConnectStage::Dial,
        closed: None,
        message: error.to_string(),
    }
}

/// A connection outcome: the connection, or its failure.
fn connection_outcome(
    route: Route,
    outcome: io::Result<Outcome>,
) -> Result<Connection, ConnectError> {
    match outcome {
        Ok(Outcome::Object(object, info)) => {
            Connection::remote(route, object, *info).map_err(|error| remote_error(&error))
        }
        Ok(Outcome::Settled(value)) => {
            Err(decode::<ConnectError>(value).unwrap_or_else(|error| remote_error(&error)))
        }
        Err(error) => Err(remote_error(&error)),
    }
}

// ---- Endpoint ---------------------------------------------------------------

#[derive(Clone)]
enum EndpointInner {
    #[cfg(bmux_quic_local)]
    Local(quic_local::LocalEndpoint, PublicKey),
    Remote(Arc<Remote>, PublicKey),
}

/// A QUIC endpoint. Clones share it; it closes when [`Endpoint::close`] is
/// called or its last clone drops.
#[derive(Clone)]
pub struct Endpoint {
    inner: EndpointInner,
}
impl fmt::Debug for Endpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Endpoint")
            .field("id", &self.id())
            .finish_non_exhaustive()
    }
}

impl Endpoint {
    /// Bind an endpoint. Needs [`super::io::HostIo::Quic`].
    ///
    /// # Errors
    /// Undeclared use, a host without QUIC, an invalid relay URL or bind
    /// address, or a bind failure.
    pub async fn bind(config: &EndpointConfig) -> io::Result<Self> {
        Self::bind_via(Route::current()?, config).await
    }

    pub(crate) async fn bind_via(route: Route, config: &EndpointConfig) -> io::Result<Self> {
        let inner = match route {
            #[cfg(not(bmux_plugin_dylib))]
            Route::Local => {
                super::io::check_local(super::io::HostIo::Quic)?;
                Self::bind_local(config).await?
            }
            Route::Remote { .. } => {
                let request = OpenRequest::QuicBind(config.wire());
                let Outcome::Object(object, info) = run(route, &request).await? else {
                    return Err(unexpected());
                };
                let QuicInfo::Endpoint { id, .. } = *info else {
                    return Err(unexpected());
                };
                EndpointInner::Remote(Arc::new(Remote { route, object }), public_key(&id)?)
            }
        };
        Ok(Self { inner })
    }

    #[cfg(not(bmux_plugin_dylib))]
    async fn bind_local(config: &EndpointConfig) -> io::Result<EndpointInner> {
        #[cfg(bmux_quic_local)]
        {
            let endpoint = quic_local::bind(&config.wire()).await?;
            let id = quic_local::public_key(&endpoint.id())?;
            Ok(EndpointInner::Local(endpoint, id))
        }
        #[cfg(not(bmux_quic_local))]
        {
            let _ = config;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this build lacks QUIC",
            ))
        }
    }

    /// The host object behind a dynamic endpoint (tests).
    #[cfg(test)]
    pub(crate) fn object_id(&self) -> Option<u64> {
        match &self.inner {
            EndpointInner::Remote(remote, _) => Some(remote.object.id()),
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(..) => None,
        }
    }

    /// The endpoint's public key.
    #[must_use]
    pub fn id(&self) -> PublicKey {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(_, id) => *id,
            EndpointInner::Remote(_, id) => *id,
        }
    }

    fn remote_info(remote: &Remote) -> Option<(WireAddr, Vec<SocketAddr>, RelayInfo)> {
        match remote.info().ok()? {
            QuicInfo::Endpoint {
                addr, bound, relay, ..
            } => Some((addr, bound, relay)),
            _ => None,
        }
    }

    /// Where peers can reach this endpoint as far as it knows: its key plus
    /// address and relay hints.
    #[must_use]
    pub fn addr(&self) -> EndpointAddr {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, id) => {
                endpoint_addr(&quic_local::wire_addr(&endpoint.addr()))
                    .unwrap_or_else(|_| EndpointAddr::new(*id))
            }
            EndpointInner::Remote(remote, id) => Self::remote_info(remote)
                .and_then(|(addr, ..)| endpoint_addr(&addr).ok())
                .unwrap_or_else(|| EndpointAddr::new(*id)),
        }
    }

    /// The local socket addresses the endpoint is bound to.
    #[must_use]
    pub fn bound_sockets(&self) -> Vec<SocketAddr> {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => endpoint.status().bound,
            EndpointInner::Remote(remote, _) => {
                Self::remote_info(remote).map_or_else(Vec::new, |(_, bound, _)| bound)
            }
        }
    }

    /// The endpoint's relays right now.
    #[must_use]
    pub fn relay_info(&self) -> RelayInfo {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => quic_local::relay_info(endpoint),
            EndpointInner::Remote(remote, _) => {
                Self::remote_info(remote).map_or_else(RelayInfo::default, |(.., relay)| relay)
            }
        }
    }

    /// What the endpoint did lately (relays, dials, incoming connections)
    /// and what its backend knows beyond that; empty when the host cannot
    /// say.
    #[must_use]
    pub fn observation(&self) -> Observation {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => {
                quic_local::observation(&endpoint.observer(), endpoint.details())
            }
            EndpointInner::Remote(remote, _) => observe_remote(remote),
        }
    }

    /// Accept exactly these ALPNs from now on.
    ///
    /// # Errors
    /// The host refused the operation.
    pub fn set_alpns(&self, alpns: Vec<Vec<u8>>) -> io::Result<()> {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => quic_local::set_alpns(endpoint, alpns),
            EndpointInner::Remote(remote, _) => settle_now(
                remote.route,
                &OpenRequest::QuicSetAlpns {
                    endpoint: remote.object.id(),
                    alpns,
                },
            ),
        }
    }

    /// The next incoming connection, before its handshake; `None` once the
    /// endpoint closed.
    ///
    /// # Errors
    /// The host refused the operation.
    pub async fn accept(&self) -> io::Result<Option<Incoming>> {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => {
                Ok(endpoint.accept().await.map(|incoming| Incoming {
                    remote: quic_local::incoming_addr(&incoming),
                    inner: IncomingInner::Local(Box::new(incoming)),
                }))
            }
            EndpointInner::Remote(remote, _) => {
                let request = OpenRequest::QuicAccept {
                    endpoint: remote.object.id(),
                };
                match run(remote.route, &request).await? {
                    Outcome::Object(object, info) => match *info {
                        QuicInfo::Incoming { remote: addr } => Ok(Some(Incoming {
                            remote: addr,
                            inner: IncomingInner::Remote(Remote {
                                route: remote.route,
                                object,
                            }),
                        })),
                        _ => Err(unexpected()),
                    },
                    Outcome::Settled(_) => Ok(None),
                }
            }
        }
    }

    /// Dial `addr` on `alpn` and complete the handshake, which proves the
    /// peer holds `addr`'s key. Default `transport` limits keep the ones the
    /// endpoint was bound with ([`EndpointConfig::transport`]); any others
    /// replace them whole.
    ///
    /// # Errors
    /// The dial or the handshake failed (see [`ConnectError::stage`]).
    pub async fn connect(
        &self,
        addr: &EndpointAddr,
        alpn: &[u8],
        transport: TransportLimits,
    ) -> Result<Connection, ConnectError> {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => {
                quic_local::connect(endpoint, &wire_addr(addr), alpn, &transport, None)
                    .await
                    .and_then(Connection::local)
            }
            EndpointInner::Remote(remote, _) => {
                let request = OpenRequest::QuicConnect {
                    endpoint: remote.object.id(),
                    addr: wire_addr(addr),
                    alpn: alpn.to_vec(),
                    transport,
                    tag: None,
                };
                connection_outcome(remote.route, run(remote.route, &request).await)
            }
        }
    }

    /// Wait until the endpoint is connected to a home relay (or knows a
    /// direct address when relays are disabled).
    pub async fn online(&self) {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => endpoint.online().await,
            EndpointInner::Remote(remote, _) => {
                let request = OpenRequest::QuicOnline {
                    endpoint: remote.object.id(),
                };
                if settle::<()>(remote.route, &request).await.is_err() {
                    // The host cannot wait; never report online.
                    std::future::pending::<()>().await;
                }
            }
        }
    }

    /// Close every connection and the endpoint, and wait until they closed.
    pub async fn close(&self) {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => endpoint.close().await,
            EndpointInner::Remote(remote, _) => {
                let request = OpenRequest::QuicEndpointClose {
                    endpoint: remote.object.id(),
                };
                let _ = settle::<()>(remote.route, &request).await;
            }
        }
    }
}

// ---- Incoming ---------------------------------------------------------------

enum IncomingInner {
    #[cfg(bmux_quic_local)]
    Local(Box<backend::Incoming>),
    Remote(Remote),
}

/// An incoming connection before its handshake: accept, refuse (one
/// packet) or ignore it.
pub struct Incoming {
    remote: IncomingAddr,
    inner: IncomingInner,
}
impl fmt::Debug for Incoming {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Incoming")
            .field("remote", &self.remote)
            .finish_non_exhaustive()
    }
}

impl Incoming {
    /// Where it comes from (unproven until the handshake completes).
    #[must_use]
    pub const fn remote_addr(&self) -> &IncomingAddr {
        &self.remote
    }

    /// Complete the handshake.
    ///
    /// # Errors
    /// The handshake failed.
    pub async fn accept(self) -> Result<Connection, ConnectError> {
        match self.inner {
            #[cfg(bmux_quic_local)]
            IncomingInner::Local(incoming) => quic_local::accept(*incoming)
                .await
                .and_then(Connection::local),
            IncomingInner::Remote(remote) => {
                let request = OpenRequest::QuicIncomingAccept {
                    incoming: remote.object.id(),
                };
                connection_outcome(remote.route, run(remote.route, &request).await)
            }
        }
    }

    /// Refuse it with one packet.
    pub fn refuse(self) {
        match self.inner {
            #[cfg(bmux_quic_local)]
            IncomingInner::Local(incoming) => incoming.refuse(),
            IncomingInner::Remote(remote) => {
                let request = OpenRequest::QuicIncomingRefuse {
                    incoming: remote.object.id(),
                    reason: None,
                };
                let _ = settle_now::<()>(remote.route, &request);
            }
        }
    }

    /// Drop it without an answer.
    pub fn ignore(self) {
        match self.inner {
            #[cfg(bmux_quic_local)]
            IncomingInner::Local(incoming) => incoming.ignore(),
            IncomingInner::Remote(remote) => {
                let request = OpenRequest::QuicIncomingIgnore {
                    incoming: remote.object.id(),
                };
                let _ = settle_now::<()>(remote.route, &request);
            }
        }
    }
}

// ---- Connection -------------------------------------------------------------

#[derive(Clone)]
enum ConnectionInner {
    #[cfg(bmux_quic_local)]
    Local(backend::Connection),
    Remote(Arc<Remote>),
}

/// A QUIC connection. Clones share it.
#[derive(Clone)]
pub struct Connection {
    alpn: Arc<[u8]>,
    remote_id: PublicKey,
    stable_id: u64,
    inner: ConnectionInner,
}
impl fmt::Debug for Connection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Connection")
            .field("remote_id", &self.remote_id)
            .field("alpn", &String::from_utf8_lossy(&self.alpn))
            .finish_non_exhaustive()
    }
}

impl Connection {
    #[cfg(bmux_quic_local)]
    fn local(connection: backend::Connection) -> Result<Self, ConnectError> {
        // The handshake proved the key, so it is always a valid one.
        let remote_id =
            quic_local::public_key(&connection.remote_id()).map_err(|error| ConnectError {
                stage: ConnectStage::Handshake,
                closed: None,
                message: error.to_string(),
            })?;
        Ok(Self {
            alpn: connection.protocol().into(),
            remote_id,
            stable_id: connection.stable_id(),
            inner: ConnectionInner::Local(connection),
        })
    }

    fn remote(route: Route, object: RemoteObject, info: QuicInfo) -> io::Result<Self> {
        let QuicInfo::Connection {
            alpn,
            remote_id,
            stable_id,
            ..
        } = info
        else {
            return Err(unexpected());
        };
        Ok(Self {
            alpn: alpn.into(),
            remote_id: public_key(&remote_id)?,
            stable_id,
            inner: ConnectionInner::Remote(Arc::new(Remote { route, object })),
        })
    }

    /// The ALPN the handshake agreed on.
    #[must_use]
    pub fn alpn(&self) -> &[u8] {
        &self.alpn
    }

    /// The peer's key, proven by the handshake.
    #[must_use]
    pub const fn remote_id(&self) -> PublicKey {
        self.remote_id
    }

    /// An id unique among this process's live connections.
    #[must_use]
    pub const fn stable_id(&self) -> u64 {
        self.stable_id
    }

    /// Close the connection with an application `code` and `reason`.
    pub fn close(&self, code: u32, reason: &[u8]) {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            ConnectionInner::Local(connection) => connection.close(u64::from(code), reason),
            ConnectionInner::Remote(remote) => {
                let request = OpenRequest::QuicClose {
                    connection: remote.object.id(),
                    code: u64::from(code),
                    reason: reason.to_vec(),
                };
                let _ = settle_now::<()>(remote.route, &request);
            }
        }
    }

    /// Why the connection closed, or `None` while it is open.
    #[must_use]
    pub fn close_reason(&self) -> Option<CloseReason> {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            ConnectionInner::Local(connection) => {
                connection.close_reason().map(quic_local::close_reason)
            }
            ConnectionInner::Remote(remote) => match remote.info() {
                Ok(QuicInfo::Connection { close_reason, .. }) => close_reason,
                // The host released it: closed with its scope.
                _ => Some(CloseReason::LocallyClosed),
            },
        }
    }

    /// Wait until the connection closes.
    pub async fn closed(&self) -> CloseReason {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            ConnectionInner::Local(connection) => {
                quic_local::close_reason(connection.closed().await)
            }
            ConnectionInner::Remote(remote) => {
                let request = OpenRequest::QuicClosed {
                    connection: remote.object.id(),
                };
                settle(remote.route, &request)
                    .await
                    .unwrap_or_else(|error| CloseReason::Other {
                        message: error.to_string(),
                    })
            }
        }
    }

    /// What the connection did lately (paths opening, closing and being
    /// selected: relayed to direct is a hole punch) and what its backend
    /// knows beyond that; empty when the host cannot say.
    #[must_use]
    pub fn observation(&self) -> Observation {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            ConnectionInner::Local(connection) => {
                quic_local::observation(&connection.observer(), connection.details())
            }
            ConnectionInner::Remote(remote) => observe_remote(remote),
        }
    }

    /// Every open network path, as the library reports them.
    #[must_use]
    pub fn paths(&self) -> Vec<PathInfo> {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            ConnectionInner::Local(connection) => quic_local::paths(connection),
            ConnectionInner::Remote(remote) => match remote.info() {
                Ok(QuicInfo::Connection { paths, .. }) => paths,
                _ => Vec::new(),
            },
        }
    }

    /// Open a bidirectional stream.
    ///
    /// # Errors
    /// The connection closed.
    pub async fn open_bi(&self) -> Result<(SendStream, RecvStream), CloseReason> {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            ConnectionInner::Local(connection) => connection
                .open_bi()
                .await
                .map(|(send, recv)| (SendStream::local(send), RecvStream::local(recv)))
                .map_err(quic_local::close_reason),
            ConnectionInner::Remote(remote) => {
                let request = OpenRequest::QuicOpenBi {
                    connection: remote.object.id(),
                };
                Self::remote_pair(remote.route, &request).await
            }
        }
    }

    /// Accept the peer's next bidirectional stream.
    ///
    /// # Errors
    /// The connection closed.
    pub async fn accept_bi(&self) -> Result<(SendStream, RecvStream), CloseReason> {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            ConnectionInner::Local(connection) => connection
                .accept_bi()
                .await
                .map(|(send, recv)| (SendStream::local(send), RecvStream::local(recv)))
                .map_err(quic_local::close_reason),
            ConnectionInner::Remote(remote) => {
                let request = OpenRequest::QuicAcceptBi {
                    connection: remote.object.id(),
                };
                Self::remote_pair(remote.route, &request).await
            }
        }
    }

    async fn remote_pair(
        route: Route,
        request: &OpenRequest,
    ) -> Result<(SendStream, RecvStream), CloseReason> {
        let other = |error: io::Error| CloseReason::Other {
            message: error.to_string(),
        };
        let ids: Result<BiIds, CloseReason> = settle(route, request).await.map_err(other)?;
        let ids = ids?;
        let send = adopt(route, ids.send).map_err(other)?;
        let recv = adopt(route, ids.recv).map_err(other)?;
        Ok((
            SendStream {
                inner: SendInner::Remote(Remote {
                    route,
                    object: send,
                }),
            },
            RecvStream {
                inner: RecvInner::Remote(Remote {
                    route,
                    object: recv,
                }),
            },
        ))
    }
}

// ---- Streams ----------------------------------------------------------------

/// Hand a bidirectional stream over to the host (to be served as a
/// connection, say).
///
/// # Errors
/// The halves come from different packaging routes.
pub fn hand_off(send: SendStream, recv: RecvStream) -> io::Result<super::io::HandOff> {
    match (send.inner, recv.inner) {
        #[cfg(bmux_quic_local)]
        // Served through these halves, so its errors keep plug-rt's kinds.
        (send @ SendInner::Local(_), recv @ RecvInner::Local(_)) => {
            Ok(super::io::HandOff::Local(Box::new(
                switchy_async::io::join(RecvStream { inner: recv }, SendStream { inner: send }),
            )))
        }
        (SendInner::Remote(send), RecvInner::Remote(recv)) => {
            Ok(super::io::HandOff::Remote(super::io::HostObjects {
                read: recv.object,
                write: send.object,
            }))
        }
        #[cfg(bmux_quic_local)]
        _ => Err(unexpected()),
    }
}

enum SendInner {
    #[cfg(bmux_quic_local)]
    Local(backend::SendStream),
    Remote(Remote),
}

/// The sending half of a bidirectional stream. Shutting down writing
/// finishes it.
pub struct SendStream {
    inner: SendInner,
}

/// The receiving half of a bidirectional stream.
pub struct RecvStream {
    inner: RecvInner,
}

enum RecvInner {
    #[cfg(bmux_quic_local)]
    Local(backend::RecvStream),
    Remote(Remote),
}

impl fmt::Debug for SendStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("SendStream").finish_non_exhaustive()
    }
}
impl fmt::Debug for RecvStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("RecvStream").finish_non_exhaustive()
    }
}

fn settled_unit(remote: &Remote, result: io::Result<Result<(), String>>) -> io::Result<()> {
    result?.map_err(|message| {
        stream_error(remote, io::Error::new(io::ErrorKind::NotConnected, message))
    })
}

impl SendStream {
    #[cfg(bmux_quic_local)]
    const fn local(stream: backend::SendStream) -> Self {
        Self {
            inner: SendInner::Local(stream),
        }
    }

    /// Finish the stream: the peer reads to its end.
    ///
    /// # Errors
    /// The stream was already finished or reset.
    pub fn finish(&mut self) -> io::Result<()> {
        match &mut self.inner {
            #[cfg(bmux_quic_local)]
            SendInner::Local(stream) => stream.finish(),
            // Finishing never waits; a no-op waker serves the one poll.
            SendInner::Remote(remote) => {
                let polled = remote
                    .object
                    .poll_shutdown(&Context::from_waker(std::task::Waker::noop()));
                match stream_polled(remote, polled) {
                    Poll::Ready(result) => result,
                    Poll::Pending => Ok(()),
                }
            }
        }
    }

    /// Abandon the stream with an application `code`.
    ///
    /// # Errors
    /// The stream was already finished or reset.
    pub fn reset(&mut self, code: u32) -> io::Result<()> {
        match &mut self.inner {
            #[cfg(bmux_quic_local)]
            SendInner::Local(stream) => stream.reset(u64::from(code)),
            SendInner::Remote(remote) => settled_unit(
                remote,
                settle_now(
                    remote.route,
                    &OpenRequest::QuicReset {
                        stream: remote.object.id(),
                        code: u64::from(code),
                    },
                ),
            ),
        }
    }

    /// Wait until the peer stops reading (`Some(code)`) or has received
    /// everything (`None`).
    ///
    /// # Errors
    /// The connection closed first.
    pub async fn stopped(&self) -> Result<Option<u64>, CloseReason> {
        match &self.inner {
            #[cfg(bmux_quic_local)]
            SendInner::Local(stream) => quic_local::stopped_outcome(stream.stopped().await),
            SendInner::Remote(remote) => settle(
                remote.route,
                &OpenRequest::QuicStopped {
                    stream: remote.object.id(),
                },
            )
            .await
            .unwrap_or_else(|error| {
                Err(CloseReason::Other {
                    message: error.to_string(),
                })
            }),
        }
    }
}

impl RecvStream {
    #[cfg(bmux_quic_local)]
    const fn local(stream: backend::RecvStream) -> Self {
        Self {
            inner: RecvInner::Local(stream),
        }
    }

    /// Tell the peer to stop sending, with an application `code`.
    ///
    /// # Errors
    /// The stream was already stopped or finished.
    pub fn stop(&mut self, code: u32) -> io::Result<()> {
        match &mut self.inner {
            #[cfg(bmux_quic_local)]
            RecvInner::Local(stream) => stream.stop(u64::from(code)),
            RecvInner::Remote(remote) => settled_unit(
                remote,
                settle_now(
                    remote.route,
                    &OpenRequest::QuicStop {
                        stream: remote.object.id(),
                        code: u64::from(code),
                    },
                ),
            ),
        }
    }

    /// Read to the end of the stream, refusing more than `limit` bytes.
    ///
    /// # Errors
    /// The stream failed or is longer than `limit`.
    pub async fn read_to_end(&mut self, limit: usize) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let read = self.read(&mut chunk).await?;
            if read == 0 {
                return Ok(out);
            }
            if out.len() + read > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "stream too long",
                ));
            }
            out.extend_from_slice(&chunk[..read]);
        }
    }
}

impl AsyncRead for RecvStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            #[cfg(bmux_quic_local)]
            RecvInner::Local(stream) => Pin::new(stream).poll_read(cx, buf),
            RecvInner::Remote(remote) => stream_polled(remote, remote.object.poll_read(cx, buf)),
        }
    }
}

impl AsyncWrite for SendStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.get_mut().inner {
            #[cfg(bmux_quic_local)]
            SendInner::Local(stream) => AsyncWrite::poll_write(Pin::new(stream), cx, data),
            SendInner::Remote(remote) => stream_polled(remote, remote.object.poll_write(cx, data)),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            #[cfg(bmux_quic_local)]
            SendInner::Local(stream) => Pin::new(stream).poll_flush(cx),
            SendInner::Remote(remote) => stream_polled(remote, remote.object.poll_flush(cx)),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            #[cfg(bmux_quic_local)]
            SendInner::Local(stream) => Pin::new(stream).poll_shutdown(cx),
            SendInner::Remote(remote) => stream_polled(remote, remote.object.poll_shutdown(cx)),
        }
    }
}
