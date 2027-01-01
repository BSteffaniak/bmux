//! `switchy_p2p`'s peer-to-peer contract over plug-rt QUIC, the same in
//! both packaging modes, so code written against that contract
//! (`switchy_connect`'s `P2pBackend`, say) drives plug-rt endpoints.
//!
//! Wrap a bound [`Endpoint`] in a [`P2pEndpoint`]; its connections, incoming
//! connections and streams are [`P2pConnection`], [`P2pIncoming`],
//! [`P2pSendStream`] and [`P2pRecvStream`].
//!
//! - **Bundled:** the facade already holds `switchy_p2p`'s iroh objects, and
//!   every call reaches them directly (observers, routes, details, dial tags,
//!   refusal reasons and stream errors are the backend's own).
//! - **Dynamic:** every call is a host operation on the objects the host
//!   holds for the plugin's scope. The host runs the same iroh objects, so
//!   what it reports is the same: routes, the endpoint's status and stream
//!   errors cross in `switchy_p2p`'s serde forms, dial tags and refusal
//!   reasons travel with their operations, and a stream's
//!   `switchy_p2p::StreamError` is read back after a failure. Observers are
//!   mirrored: [`P2pEndpoint::observer`] and [`P2pConnection::observer`]
//!   return a local observer that a task on the host runtime fills from a
//!   host subscription to the real one (`OpenRequest::QuicObserveSubscribe`),
//!   so live readers see events as they happen and the history outlives the
//!   endpoint or connection. Mirrored events are numbered and stamped when
//!   they reach the plugin: their order, kinds and fields are the host's.
//!
//! Both modes keep the facade's own rules: a dial with default limits keeps
//! the limits the endpoint was bound with, replacing the ALPNs of a closed
//! endpoint is not an error, a reset or stop code QUIC cannot carry is
//! refused, and a close code QUIC cannot carry saturates. Neither carries
//! datagrams (`max_datagram_size` is `None`) or a per-stream receive window
//! (`TransportLimits::stream_receive_window` is ignored).
//!
//! A host from before this contract still serves it, with less: no live
//! observer events (each `observer()` call catches the history up), no dial
//! tags or refusal reasons in the events, stream errors as kinds and
//! messages only, and routes and status derived from plug-rt's own
//! endpoint and connection info.
//!
//! # `switchy_connect` in a dynamic plugin
//!
//! The adapter itself runs in a dynamic plugin (its only background work,
//! the observer mirror, is a plug-rt task on the host runtime). Code built
//! on it that spawns or sleeps through `switchy_async` directly, as
//! `switchy_connect`'s links, accept loop and multiplexer do, runs there too:
//! a dynamic plugin's image selects `switchy_async`'s injected backend, and
//! plug-rt installs an executor over the host table when the host installs
//! the table ([`crate::rt::guest::install`]), so those tasks and timers run
//! on the host's runtime like plug-rt's own. The image must not enable
//! `switchy_async/tokio` (or `simulator`), which would take precedence; the
//! install refuses such an image.
use super::{
    CloseReason as WireCloseReason, ConnectError as WireConnectError, ConnectStage, Connection,
    ConnectionInner, Detail as WireDetail, Endpoint, EndpointInner, Incoming,
    IncomingAddr as WireIncomingAddr, IncomingInner, Outcome, PathInfo, RecvInner, RecvStream,
    RelayInfo, Remote, SendInner, SendStream, TransportLimits as WireLimits, connection_outcome,
    decode, observe_remote, run, run_now, settle, settle_now, settled_unit, start,
};
use crate::rt::io::OpenRequest;
use crate::rt::quic_wire::{
    EndpointContract, MAX_CODE, ObserveBatch, ObservedEvent, QuicInfo, WireAddr, checked_code,
};
use crate::rt::remote_io::RemoteObject;
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use std::{
    fmt, io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
};
use switchy_async::io::{AsyncRead, AsyncWrite, ReadBuf};
use switchy_p2p::{
    AddrHint, CloseReason, ConnectError, ConnectionEvent, Detail, Details, DialOptions,
    EndpointEvent, EndpointStatus, IncomingAddr, Observer, PeerAddr, PeerId, Recorder, RelayStatus,
    RouteInfo, RouteKind, Stopped, TransportLimits,
};
use switchy_thread::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
};

#[cfg(bmux_quic_local)]
use super::quic_local;
#[cfg(bmux_quic_local)]
use switchy_p2p::Incoming as _;

// ---- Conversions ---------------------------------------------------------------

/// The `switchy_p2p` identity of a plug-rt key.
fn peer_id(key: &super::PublicKey) -> PeerId {
    PeerId::from_bytes(key.as_bytes()).expect("an iroh key is an Ed25519 public key")
}

fn close_reason(reason: WireCloseReason) -> CloseReason {
    match reason {
        WireCloseReason::ApplicationClosed { code, reason } => {
            CloseReason::ApplicationClosed { code, reason }
        }
        WireCloseReason::ConnectionClosed { code, reason } => {
            CloseReason::ConnectionClosed { code, reason }
        }
        WireCloseReason::TransportError { code, reason } => {
            CloseReason::TransportError { code, reason }
        }
        WireCloseReason::LocallyClosed => CloseReason::LocallyClosed,
        WireCloseReason::TimedOut => CloseReason::TimedOut,
        WireCloseReason::Reset => CloseReason::Reset,
        WireCloseReason::VersionMismatch => CloseReason::VersionMismatch,
        WireCloseReason::Other { message } => CloseReason::Other { message },
    }
}

fn connect_error(error: WireConnectError) -> ConnectError {
    let closed = error.closed.map(close_reason);
    match error.stage {
        ConnectStage::Dial => ConnectError {
            closed,
            ..ConnectError::dial(error.message)
        },
        ConnectStage::Handshake => ConnectError::handshake(error.message, closed),
    }
}

fn incoming_addr(addr: &WireIncomingAddr) -> IncomingAddr {
    match addr {
        WireIncomingAddr::Ip { addr } => IncomingAddr::Direct(*addr),
        WireIncomingAddr::Relay { endpoint_id } => PeerId::from_bytes(endpoint_id).map_or_else(
            |_| IncomingAddr::Other {
                description: "through a relay, from an invalid key".to_owned(),
            },
            |peer| IncomingAddr::Relayed { peer },
        ),
        WireIncomingAddr::Other => IncomingAddr::Other {
            description: "another transport".to_owned(),
        },
    }
}

/// The facade's limits for `limits` (which have no per-stream window).
const fn wire_limits(limits: &TransportLimits) -> WireLimits {
    WireLimits {
        max_idle_timeout: limits.max_idle_timeout,
        max_concurrent_bidi_streams: limits.max_concurrent_bidi_streams,
        max_concurrent_uni_streams: limits.max_concurrent_uni_streams,
        receive_window: limits.receive_window,
    }
}

fn wire_addr(addr: &PeerAddr) -> WireAddr {
    WireAddr {
        id: *addr.id.as_bytes(),
        ips: addr.direct().collect(),
        relays: addr.relays().map(ToOwned::to_owned).collect(),
    }
}

fn peer_addr(addr: &WireAddr) -> Option<PeerAddr> {
    let id = PeerId::from_bytes(&addr.id).ok()?;
    Some(
        addr.ips
            .iter()
            .map(|ip| AddrHint::Direct(*ip))
            .chain(addr.relays.iter().cloned().map(AddrHint::Relay))
            .fold(PeerAddr::new(id), PeerAddr::with_hint),
    )
}

fn detail(value: WireDetail) -> Detail {
    match value {
        WireDetail::Text(text) => Detail::Text(text),
        WireDetail::Flag(flag) => Detail::Flag(flag),
        WireDetail::Count(count) => Detail::Count(count),
        WireDetail::Number(number) => Detail::Number(number),
        WireDetail::Bytes(bytes) => Detail::Bytes(bytes),
        WireDetail::Rate(rate) => Detail::Rate(rate),
        WireDetail::Duration(duration) => Detail::Duration(duration),
        WireDetail::Addr(addr) => Detail::Addr(addr),
        WireDetail::List(items) => Detail::List(items.into_iter().map(detail).collect()),
        WireDetail::Map(entries) => Detail::Map(
            entries
                .into_iter()
                .map(|(name, value)| (name, detail(value)))
                .collect(),
        ),
    }
}

/// A host object's details in `switchy_p2p`'s form.
fn remote_details(remote: &Remote) -> Details {
    observe_remote(remote)
        .details
        .into_iter()
        .map(|(name, value)| (name, detail(value)))
        .collect()
}

/// An event as `switchy_p2p` serialized it: its fields, tagged with its kind.
fn decode_event<E: DeserializeOwned>(event: ObservedEvent) -> Option<E> {
    let mut fields = event.fields;
    fields.insert("event".to_owned(), serde_json::Value::String(event.kind));
    serde_json::from_value(serde_json::Value::Object(fields)).ok()
}

/// What an older host's relay info says, as `switchy_p2p` statuses.
fn relay_statuses(relay: &RelayInfo) -> Vec<RelayStatus> {
    let mut urls: Vec<&String> = relay
        .home
        .iter()
        .map(|(url, _)| url)
        .chain(relay.addr_relays.iter())
        .chain(relay.latencies.iter().map(|(url, _)| url))
        .chain(relay.preferred.iter())
        .collect();
    urls.sort();
    urls.dedup();
    urls.into_iter()
        .map(|url| {
            let home = relay.home.iter().find(|(home, _)| home == url);
            RelayStatus {
                url: url.clone(),
                home: home.is_some(),
                connected: home.is_some_and(|(_, connected)| *connected),
                latency: relay
                    .latencies
                    .iter()
                    .find(|(measured, _)| measured == url)
                    .map(|(_, latency)| *latency),
                preferred: relay.preferred.as_ref() == Some(url),
                refused: None,
            }
        })
        .collect()
}

/// What an older host's path info says, as `switchy_p2p` routes.
fn path_routes(paths: Vec<PathInfo>) -> Vec<RouteInfo> {
    paths
        .into_iter()
        .map(|path| RouteInfo {
            kind: if path.relay {
                RouteKind::Relayed {
                    relay: path.remote.clone(),
                }
            } else {
                RouteKind::Direct
            },
            remote: path.remote,
            rtt: Some(path.rtt),
            selected: path.selected,
            stats: None,
            details: Details::new(),
        })
        .collect()
}

fn lock<T>(mutex: &Mutex<T>) -> switchy_thread::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---- Mirrored observers -----------------------------------------------------------

/// A local observer filled from a host object's: the history caught up
/// whenever it is asked for, and live events through a host subscription.
struct Mirror<E> {
    recorder: Recorder<E>,
    state: Mutex<MirrorState>,
}

#[derive(Default)]
struct MirrorState {
    /// The host's number of the latest event recorded here.
    last: Option<u64>,
    /// Whether a subscription was tried (at most one per object).
    subscribed: bool,
}

impl<E: Clone + Send + DeserializeOwned + 'static> Mirror<E> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            recorder: Recorder::default(),
            state: Mutex::new(MirrorState::default()),
        })
    }

    fn last(&self) -> Option<u64> {
        lock(&self.state).last
    }

    /// Record the host's `events` not recorded yet, in order, and stop
    /// recording once the host's observer stopped.
    fn absorb(&self, events: Vec<ObservedEvent>, closed: bool) {
        let mut state = lock(&self.state);
        for event in events {
            if state.last.is_some_and(|last| event.seq <= last) {
                continue;
            }
            state.last = Some(event.seq);
            if let Some(decoded) = decode_event::<E>(event) {
                self.recorder.record(decoded);
            }
        }
        if closed {
            self.recorder.close();
        }
    }

    /// The observer of host object `remote`: its history caught up, and live
    /// events from then on when the host can subscribe.
    fn observer(self: &Arc<Self>, remote: &Remote) -> Observer<E> {
        self.absorb(observe_remote(remote).events, false);
        self.subscribe(remote);
        self.recorder.observer()
    }

    /// Subscribe to `remote`'s observer and fill this one from it on the
    /// host runtime, until the host's stops recording or the plugin's scope
    /// ends. A host that cannot subscribe leaves catching up to
    /// [`Self::observer`].
    fn subscribe(self: &Arc<Self>, remote: &Remote) {
        {
            let mut state = lock(&self.state);
            if state.subscribed {
                return;
            }
            state.subscribed = true;
        }
        let request = OpenRequest::QuicObserveSubscribe {
            object: remote.object.id(),
        };
        let Ok(Outcome::Object(subscription, _)) = run_now(remote.route, &request) else {
            return;
        };
        let mirror = Arc::clone(self);
        let route = remote.route;
        // Detached: it ends with the host's observer or the scope.
        drop(super::super::spawn_named("quic-observe", async move {
            mirror.fill(route, subscription).await;
        }));
    }

    async fn fill(&self, route: super::Route, subscription: RemoteObject) {
        loop {
            let request = OpenRequest::QuicObserveNext {
                observer: subscription.id(),
                after: self.last(),
            };
            let Ok(batch) = settle::<ObserveBatch>(route, &request).await else {
                return;
            };
            let closed = batch.closed;
            self.absorb(batch.events, closed);
            if closed {
                return;
            }
        }
    }
}

// ---- Endpoint -------------------------------------------------------------------

/// A plug-rt endpoint as a `switchy_p2p` endpoint. Clones share it.
#[derive(Clone)]
pub struct P2pEndpoint {
    endpoint: Endpoint,
    id: PeerId,
    mirror: Arc<Mirror<EndpointEvent>>,
    /// Closed through this adapter (for hosts that do not report it).
    closed: Arc<AtomicBool>,
}

impl fmt::Debug for P2pEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("P2pEndpoint")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl From<Endpoint> for P2pEndpoint {
    fn from(endpoint: Endpoint) -> Self {
        Self::new(endpoint)
    }
}

/// What a host reports about one of its endpoints.
struct RemoteEndpointInfo {
    addr: WireAddr,
    bound: Vec<SocketAddr>,
    relay: RelayInfo,
    contract: Option<EndpointContract>,
}

impl P2pEndpoint {
    /// `endpoint` under `switchy_p2p`'s contract.
    #[must_use]
    pub fn new(endpoint: Endpoint) -> Self {
        Self {
            id: peer_id(&endpoint.id()),
            endpoint,
            mirror: Mirror::new(),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The plug-rt endpoint underneath.
    #[must_use]
    pub const fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    fn remote_info(remote: &Remote) -> Option<RemoteEndpointInfo> {
        match remote.info().ok()? {
            QuicInfo::Endpoint {
                addr,
                bound,
                relay,
                contract,
                ..
            } => Some(RemoteEndpointInfo {
                addr,
                bound,
                relay,
                contract,
            }),
            _ => None,
        }
    }

    fn remote_contract(remote: &Remote) -> Option<EndpointContract> {
        Self::remote_info(remote).and_then(|info| info.contract)
    }
}

#[async_trait]
impl switchy_p2p::Endpoint for P2pEndpoint {
    type Connection = P2pConnection;
    type Incoming = P2pIncoming;

    fn id(&self) -> PeerId {
        self.id
    }

    fn addr(&self) -> PeerAddr {
        match &self.endpoint.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => endpoint.addr(),
            EndpointInner::Remote(remote, _) => Self::remote_info(remote)
                .and_then(|info| peer_addr(&info.addr))
                .unwrap_or_else(|| PeerAddr::new(self.id)),
        }
    }

    fn status(&self) -> EndpointStatus {
        match &self.endpoint.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => endpoint.status(),
            EndpointInner::Remote(remote, _) => {
                let Some(info) = Self::remote_info(remote) else {
                    return EndpointStatus {
                        addr: PeerAddr::new(self.id),
                        bound: Vec::new(),
                        relays: Vec::new(),
                    };
                };
                info.contract
                    .and_then(|contract| serde_json::from_value(contract.status).ok())
                    .unwrap_or_else(|| EndpointStatus {
                        addr: peer_addr(&info.addr).unwrap_or_else(|| PeerAddr::new(self.id)),
                        bound: info.bound,
                        relays: relay_statuses(&info.relay),
                    })
            }
        }
    }

    fn observer(&self) -> Observer<EndpointEvent> {
        match &self.endpoint.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => endpoint.observer(),
            EndpointInner::Remote(remote, _) => self.mirror.observer(remote),
        }
    }

    fn details(&self) -> Details {
        match &self.endpoint.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => endpoint.details(),
            EndpointInner::Remote(remote, _) => remote_details(remote),
        }
    }

    fn set_protocols(&self, protocols: Vec<Vec<u8>>) -> io::Result<()> {
        self.endpoint.set_alpns(protocols)
    }

    fn can_dial(&self, hint: &AddrHint) -> bool {
        match &self.endpoint.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => endpoint.can_dial(hint),
            EndpointInner::Remote(remote, _) => match Self::remote_contract(remote) {
                Some(contract) => match hint {
                    AddrHint::Direct(_) => true,
                    AddrHint::Relay(_) => contract.dials_relays,
                    _ => false,
                },
                // An older host: what the endpoint's address shows.
                None => self.addr().hints.iter().any(|own| {
                    matches!(
                        (own, hint),
                        (AddrHint::Direct(_), AddrHint::Direct(_))
                            | (AddrHint::Relay(_), AddrHint::Relay(_))
                    )
                }),
            },
        }
    }

    fn can_look_up(&self) -> bool {
        match &self.endpoint.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => endpoint.can_look_up(),
            EndpointInner::Remote(remote, _) => {
                Self::remote_contract(remote).is_some_and(|contract| contract.can_look_up)
            }
        }
    }

    async fn online(&self) {
        self.endpoint.online().await;
    }

    async fn connect_with(
        &self,
        addr: &PeerAddr,
        protocol: &[u8],
        limits: &TransportLimits,
        options: DialOptions,
    ) -> Result<P2pConnection, ConnectError> {
        let limits = wire_limits(limits);
        let connection = match &self.endpoint.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => {
                let connection =
                    quic_local::connect_with(endpoint, addr, protocol, &limits, options).await?;
                Connection::local(connection).map_err(connect_error)?
            }
            EndpointInner::Remote(remote, _) => {
                let request = OpenRequest::QuicConnect {
                    endpoint: remote.object.id(),
                    addr: wire_addr(addr),
                    alpn: protocol.to_vec(),
                    transport: limits,
                    tag: options.tag,
                };
                connection_outcome(remote.route, run(remote.route, &request).await)
                    .map_err(connect_error)?
            }
        };
        Ok(P2pConnection::new(connection))
    }

    async fn accept(&self) -> Option<P2pIncoming> {
        // A host that cannot accept any more has nothing to hand over.
        let incoming = self.endpoint.accept().await.ok().flatten()?;
        Some(P2pIncoming { incoming })
    }

    async fn close(&self) {
        self.endpoint.close().await;
        // Its last events are in the history by now, however late the subscription is.
        if let EndpointInner::Remote(remote, _) = &self.endpoint.inner {
            self.mirror.absorb(observe_remote(remote).events, false);
        }
        self.closed.store(true, Ordering::Release);
    }

    fn is_closed(&self) -> bool {
        match &self.endpoint.inner {
            #[cfg(bmux_quic_local)]
            EndpointInner::Local(endpoint, _) => endpoint.is_closed(),
            EndpointInner::Remote(remote, _) => {
                self.closed.load(Ordering::Acquire)
                    || Self::remote_info(remote)
                        .is_none_or(|info| info.contract.is_some_and(|contract| contract.closed))
            }
        }
    }
}

// ---- Incoming -------------------------------------------------------------------

/// An incoming connection before its handshake.
pub struct P2pIncoming {
    incoming: Incoming,
}

impl fmt::Debug for P2pIncoming {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("P2pIncoming")
            .field("remote", &self.incoming.remote)
            .finish_non_exhaustive()
    }
}

impl P2pIncoming {
    fn refuse_because(self, reason: Option<&str>) {
        match self.incoming.inner {
            #[cfg(bmux_quic_local)]
            IncomingInner::Local(incoming) => match reason {
                Some(reason) => incoming.refuse_with(reason),
                None => incoming.refuse(),
            },
            IncomingInner::Remote(remote) => {
                let request = OpenRequest::QuicIncomingRefuse {
                    incoming: remote.object.id(),
                    reason: reason.map(ToOwned::to_owned),
                };
                let _ = settle_now::<()>(remote.route, &request);
            }
        }
    }
}

#[async_trait]
impl switchy_p2p::Incoming for P2pIncoming {
    type Connection = P2pConnection;

    fn remote(&self) -> IncomingAddr {
        match &self.incoming.inner {
            #[cfg(bmux_quic_local)]
            IncomingInner::Local(incoming) => incoming.remote(),
            IncomingInner::Remote(_) => incoming_addr(&self.incoming.remote),
        }
    }

    async fn accept(self) -> Result<P2pConnection, ConnectError> {
        let connection = match self.incoming.inner {
            #[cfg(bmux_quic_local)]
            IncomingInner::Local(incoming) => {
                Connection::local(incoming.accept().await?).map_err(connect_error)?
            }
            IncomingInner::Remote(remote) => {
                let request = OpenRequest::QuicIncomingAccept {
                    incoming: remote.object.id(),
                };
                connection_outcome(remote.route, run(remote.route, &request).await)
                    .map_err(connect_error)?
            }
        };
        Ok(P2pConnection::new(connection))
    }

    fn refuse(self) {
        self.refuse_because(None);
    }

    fn refuse_with(self, reason: &str) {
        self.refuse_because(Some(reason));
    }

    fn ignore(self) {
        self.incoming.ignore();
    }
}

// ---- Connection -----------------------------------------------------------------

/// A plug-rt connection as a `switchy_p2p` connection. Clones share it.
#[derive(Clone)]
pub struct P2pConnection {
    connection: Connection,
    mirror: Arc<Mirror<ConnectionEvent>>,
    /// The bidirectional streams the peer may have open on it, when the
    /// caller knows the limit it bound the endpoint with.
    incoming_streams: Option<u32>,
}

impl P2pConnection {
    /// Record what the host's observer has seen so far. Once a close is done
    /// (or seen) the history holds it, as a local connection's does, instead of
    /// waiting for the mirror's subscription task to deliver it.
    fn catch_up(&self, remote: &Remote) {
        self.mirror.absorb(observe_remote(remote).events, false);
    }
}

impl fmt::Debug for P2pConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("P2pConnection")
            .field("connection", &self.connection)
            .finish_non_exhaustive()
    }
}

impl From<Connection> for P2pConnection {
    fn from(connection: Connection) -> Self {
        Self::new(connection)
    }
}

impl P2pConnection {
    /// `connection` under `switchy_p2p`'s contract.
    #[must_use]
    pub fn new(connection: Connection) -> Self {
        Self {
            connection,
            mirror: Mirror::new(),
            incoming_streams: None,
        }
    }

    /// This connection reporting that the peer may have `limit`
    /// bidirectional streams open on it at once (the limit its endpoint
    /// grants; see `switchy_p2p::Connection::incoming_stream_limit`).
    #[must_use]
    pub const fn with_incoming_stream_limit(mut self, limit: u32) -> Self {
        self.incoming_streams = Some(limit);
        self
    }

    /// The plug-rt connection underneath.
    #[must_use]
    pub const fn connection(&self) -> &Connection {
        &self.connection
    }

    fn pair(
        opened: Result<(SendStream, RecvStream), WireCloseReason>,
    ) -> Result<(P2pSendStream, P2pRecvStream), CloseReason> {
        opened
            .map(|(send, recv)| (P2pSendStream(send), P2pRecvStream(recv)))
            .map_err(close_reason)
    }
}

#[async_trait]
impl switchy_p2p::Connection for P2pConnection {
    type SendStream = P2pSendStream;
    type RecvStream = P2pRecvStream;

    fn remote_id(&self) -> PeerId {
        peer_id(&self.connection.remote_id())
    }

    fn incoming_stream_limit(&self) -> Option<u32> {
        self.incoming_streams
    }

    fn protocol(&self) -> Vec<u8> {
        self.connection.alpn().to_vec()
    }

    fn stable_id(&self) -> u64 {
        self.connection.stable_id()
    }

    fn routes(&self) -> Vec<RouteInfo> {
        match &self.connection.inner {
            #[cfg(bmux_quic_local)]
            ConnectionInner::Local(connection) => connection.routes(),
            ConnectionInner::Remote(remote) => match remote.info() {
                Ok(QuicInfo::Connection { paths, routes, .. }) => routes
                    .and_then(|routes| serde_json::from_value(routes).ok())
                    .unwrap_or_else(|| path_routes(paths)),
                _ => Vec::new(),
            },
        }
    }

    fn observer(&self) -> Observer<ConnectionEvent> {
        match &self.connection.inner {
            #[cfg(bmux_quic_local)]
            ConnectionInner::Local(connection) => connection.observer(),
            ConnectionInner::Remote(remote) => self.mirror.observer(remote),
        }
    }

    fn details(&self) -> Details {
        match &self.connection.inner {
            #[cfg(bmux_quic_local)]
            ConnectionInner::Local(connection) => connection.details(),
            ConnectionInner::Remote(remote) => remote_details(remote),
        }
    }

    async fn open_bi(&self) -> Result<(P2pSendStream, P2pRecvStream), CloseReason> {
        Self::pair(self.connection.open_bi().await)
    }

    async fn accept_bi(&self) -> Result<(P2pSendStream, P2pRecvStream), CloseReason> {
        Self::pair(self.connection.accept_bi().await)
    }

    fn close(&self, code: u64, reason: &[u8]) {
        // QUIC cannot carry a larger code: it saturates, as iroh's does.
        let code = code.min(MAX_CODE);
        match &self.connection.inner {
            #[cfg(bmux_quic_local)]
            ConnectionInner::Local(connection) => connection.close(code, reason),
            ConnectionInner::Remote(remote) => {
                let request = OpenRequest::QuicClose {
                    connection: remote.object.id(),
                    code,
                    reason: reason.to_vec(),
                };
                let _ = settle_now::<()>(remote.route, &request);
                self.catch_up(remote);
            }
        }
    }

    fn close_reason(&self) -> Option<CloseReason> {
        self.connection.close_reason().map(close_reason)
    }

    async fn closed(&self) -> CloseReason {
        let reason = close_reason(self.connection.closed().await);
        if let ConnectionInner::Remote(remote) = &self.connection.inner {
            self.catch_up(remote);
        }
        reason
    }
}

// ---- Streams --------------------------------------------------------------------

/// The sending half of a stream.
pub struct P2pSendStream(SendStream);

/// The receiving half of a stream.
pub struct P2pRecvStream(RecvStream);

impl fmt::Debug for P2pSendStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("P2pSendStream")
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for P2pRecvStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("P2pRecvStream")
            .finish_non_exhaustive()
    }
}

impl P2pSendStream {
    /// The plug-rt stream underneath.
    #[must_use]
    pub fn into_inner(self) -> SendStream {
        self.0
    }
}

impl P2pRecvStream {
    /// The plug-rt stream underneath.
    #[must_use]
    pub fn into_inner(self) -> RecvStream {
        self.0
    }
}

impl AsyncWrite for P2pSendStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, data)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }
}

impl AsyncRead for P2pRecvStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}

impl switchy_p2p::SendStream for P2pSendStream {
    fn finish(&mut self) -> io::Result<()> {
        self.0.finish()
    }

    fn reset(&mut self, code: u64) -> io::Result<()> {
        let code = checked_code(code)?;
        match &mut self.0.inner {
            #[cfg(bmux_quic_local)]
            SendInner::Local(stream) => stream.reset(code),
            SendInner::Remote(remote) => {
                let request = OpenRequest::QuicReset {
                    stream: remote.object.id(),
                    code,
                };
                settled_unit(remote, settle_now(remote.route, &request))
            }
        }
    }

    fn stopped(&self) -> Stopped {
        match &self.0.inner {
            #[cfg(bmux_quic_local)]
            SendInner::Local(stream) => stream.stopped(),
            SendInner::Remote(remote) => {
                let request = OpenRequest::QuicStopped {
                    stream: remote.object.id(),
                };
                // Started now, so it outlives this half.
                let stopped = start(remote.route, &request);
                Box::pin(async move {
                    let other = |error: io::Error| CloseReason::Other {
                        message: error.to_string(),
                    };
                    match stopped.await.map_err(other)? {
                        Outcome::Settled(value) => {
                            decode::<Result<Option<u64>, WireCloseReason>>(value)
                                .map_err(other)?
                                .map_err(close_reason)
                        }
                        Outcome::Object(..) => Err(other(super::unexpected())),
                    }
                })
            }
        }
    }
}

impl switchy_p2p::RecvStream for P2pRecvStream {
    fn stop(&mut self, code: u64) -> io::Result<()> {
        let code = checked_code(code)?;
        match &mut self.0.inner {
            #[cfg(bmux_quic_local)]
            RecvInner::Local(stream) => stream.stop(code),
            RecvInner::Remote(remote) => {
                let request = OpenRequest::QuicStop {
                    stream: remote.object.id(),
                    code,
                };
                settled_unit(remote, settle_now(remote.route, &request))
            }
        }
    }
}
