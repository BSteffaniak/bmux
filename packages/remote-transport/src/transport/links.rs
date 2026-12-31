//! Links: one connection to a host over every route that reaches it.
//!
//! A host binds one endpoint per home of its relay policy
//! ([`Relays::relay_homes`](crate::relay::Relays::relay_homes)), all with the
//! host key; a connecting process binds one per home with its own key. A
//! [`switchy_connect`] link between them has a route through each home (n0's
//! relays and bmux's, under `auto`), scores the routes, and moves to a
//! better one make-before-break when the current one fails or is throttled.
//!
//! * **Protocol.** A link's channels use the ALPN [`alpn`]
//!   (`switchy-link/1:bmux/session/2`). A host without links refuses it, and
//!   the client falls back to the plain `bmux/session/2` (see the connection
//!   manager); hosts keep serving the plain ALPNs to clients without links.
//! * **Admission.** Every channel of a link is admitted on its own, the
//!   way a plain `bmux/session/2` connection is: the client's device key
//!   vouches for the channel's endpoint key ([`super::delegation`]) before
//!   the link's own handshake runs on it, and the host checks that the device
//!   is active. A channel the host has not admitted never joins a link, so no
//!   session byte crosses one; all channels of one link speak for the same
//!   device (the host refuses a channel whose device differs from the one
//!   already serving that client endpoint key: the host connector's
//!   `switchy_connect` admission, which also turns forwards off on the
//!   links of a host without forward targets before they answer a stream).
//! * **Dialing.** A process keeps one link per host (a `switchy_connect`
//!   link pool keyed by host key): concurrent dials of one host share one,
//!   a closed link is dialed again, and a host that refuses the link ALPN
//!   is reached on the plain ALPNs for [`LINKLESS_RECHECK`].
//! * **Streams.** Each session stream, and each forwarded stream
//!   ([`super::forward`]), is a `switchy_connect` resumable stream
//!   ([`switchy_connect::resume`], configured by [`resume_config`]) over
//!   the link, tagged with its [`StreamKind`]: it moves to the link's
//!   current route when the link switches, and resumes on another route
//!   when its route fails, without a byte lost or repeated. The host takes
//!   each kind up to its own limit ([`MAX_STREAMS_PER_LINK`],
//!   [`MAX_FORWARDS_PER_LINK`]), all within each route's stream credit; a
//!   client asks the host which kinds it takes ([`HostLink::accepts`])
//!   before it opens a forward on the link, and a host from before forwards
//!   on links (or one that forwards nothing) is reached on `bmux/forward/1`
//!   instead.
//! * **Observing.** [`Dialer::report`] and [`LinkHost::report`] are
//!   `switchy_connect`'s connector reports (backends, links with every route
//!   and its score, switches and why, throttling, counters), and each link's
//!   own [`Link::report`] (with this side's streams by kind under
//!   `resumable`); they serialize as they are ([`HostLink::report_json`]).
//!
//! Links spawn and sleep through `switchy_async` directly: on the host's
//! runtime in a host or bundled build, and on the executor plug-rt installs
//! (`switchy_async::injected`, over the host's runtime) in a dynamic plugin
//! build, so both packagings link the same way.
use super::delegation;
use super::manager::HostRoute;
use super::{SESSION_V2_ALPN, close};
use async_trait::async_trait;
use bmux_error::{Context as _, Result};
use bmux_plugin_runtime::rt::quic::p2p::{P2pConnection, P2pEndpoint};
use bmux_plugin_runtime::rt::{self, quic};
use std::collections::BTreeMap;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use switchy_async::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
use switchy_async::sync::mpsc;
pub use switchy_connect::Link;
use switchy_connect::admission::{
    Admission, Admitted, Credential, Credentialed, PeerInfo, Refusal as Refused,
};
use switchy_connect::fed::{FedBackend, Feed};
use switchy_connect::forward::{ForwardError, LinkForward};
use switchy_connect::homes::Homes;
use switchy_connect::logging::LinkLog;
use switchy_connect::node::{Node, NodeBuilder, Task};
use switchy_connect::observe::BackendReport;
pub use switchy_connect::observe::{ConnectorReport, LinkReport, ResumableReport};
use switchy_connect::p2p::P2pSession;
use switchy_connect::pool::{Dial, DialRefusal, PoolError};
use switchy_connect::resume::{KindId, ResumeConfig};
use switchy_connect::{Backend, Channel, DialContext};
use switchy_p2p::{
    AddrHint, CloseReason, ConnectError, EndpointEvent, Observer, PeerAddr, PeerId, TransportLimits,
};
use switchy_thread::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The ALPN of a link's channels: `switchy-link/1:bmux/session/2`.
#[must_use]
pub fn alpn() -> Vec<u8> {
    switchy_connect::link::link_protocol(SESSION_V2_ALPN)
}

/// Whether a link dial failed because the host refuses the link ALPN (a
/// host without links, or with them turned off), now or within
/// [`LINKLESS_RECHECK`] of last time.
#[must_use]
pub fn unsupported(error: &bmux_error::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<PoolError>()
            .is_some_and(PoolError::is_unsupported)
            || cause
                .downcast_ref::<ConnectError>()
                .is_some_and(ConnectError::is_no_application_protocol)
    })
}

/// How long a host found to refuse the link ALPN is reached on the plain
/// ALPNs before a link is dialed again.
///
/// The mark only saves a failed handshake per dial, so it expires: a host
/// that turns links on is soon reached over one, and a refusal forged on
/// the path (the QUIC Initial packets that carry it are not authenticated)
/// costs at most a few minutes without a link, never the process lifetime.
pub const LINKLESS_RECHECK: Duration = Duration::from_mins(5);

/// The application close code a link dial or a link ended with, when the
/// host closed it with one (a refusal, see [`close`]).
#[must_use]
pub fn close_code(error: &bmux_error::Error) -> Option<u64> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<ConnectError>()
            .and_then(|error| error.closed.as_ref())
            .and_then(CloseReason::application_code)
    })
}

/// A failed link dial as bmux reports it: a timeout in whole seconds of
/// `timeout`, anything else as not reaching the host.
#[must_use]
pub fn dial_error(error: PoolError, timeout: Duration) -> bmux_error::Error {
    match error {
        PoolError::TimedOut(_) => {
            bmux_error::err!("the host did not answer within {}s", timeout.as_secs())
        }
        error => bmux_error::Error::new(error).context("could not reach the host"),
    }
}

/// What a link's resumable streams carry, which decides who serves them on
/// the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StreamKind {
    /// A bmux session stream (`bmux/session/2`): one server client. An
    /// attach uses several. The default kind (what clients from before
    /// kinds open).
    Session,
    /// A forwarded stream (`bmux/forward/1`'s request and answer, then the
    /// target's bytes or datagrams; see [`super::forward`]).
    Forward,
}

impl StreamKind {
    /// Its id on the wire.
    #[must_use]
    pub const fn id(self) -> KindId {
        match self {
            Self::Session => 0,
            Self::Forward => 1,
        }
    }

    /// The kind of wire id `id`, when bmux knows it.
    #[must_use]
    pub const fn from_id(id: KindId) -> Option<Self> {
        match id {
            0 => Some(Self::Session),
            1 => Some(Self::Forward),
            _ => None,
        }
    }

    /// Its name in reports and logs.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Forward => "forward",
        }
    }
}

impl std::fmt::Display for StreamKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

/// The tag bmux's resumable streams start every carrier with.
pub const STREAM_TAG: [u8; 4] = *b"BRS1";

/// The most of its own bytes a session stream holds unacknowledged.
pub const SESSION_WINDOW: usize = 2 * 1024 * 1024;

/// The most of its own bytes a forward stream holds unacknowledged. A link
/// carries many more forwards than session streams (a browser opens several
/// per page), so each holds less.
pub const FORWARD_WINDOW: usize = 1024 * 1024;

/// Bidirectional streams a host lets a peer have open on one QUIC
/// connection: the stream credit of each route of a link.
///
/// It is the host's per-connection limit, 32, plus one for a delegation
/// stream. The host's routes report it
/// (`P2pConnection::with_incoming_stream_limit`).
pub const ROUTE_STREAM_CREDIT: usize = 33;

const ROUTE_STREAM_CREDIT_U32: u32 = 33;
const _: () = assert!(ROUTE_STREAM_CREDIT_U32 as usize == ROUTE_STREAM_CREDIT);

/// A link report as JSON (with this side's streams by kind under
/// `resumable`, once the link has used them).
#[must_use]
pub fn report_json(report: &LinkReport) -> serde_json::Value {
    serde_json::to_value(report).unwrap_or(serde_json::Value::Null)
}

/// Session streams one host link carries at once (six attaches and a few
/// commands beside them).
///
/// Every carrier of a link on one route shares that route's QUIC stream
/// credit ([`ROUTE_STREAM_CREDIT`]), and opening a stream past it waits for
/// credit instead of failing, so the per-kind limits together stay within
/// it ([`ResumeConfig::fits`]): a stream past its kind's limit is refused as
/// busy at once, and a stream within the limits always finds credit, also
/// when every stream reopens its carrier on a new route at once.
pub const MAX_STREAMS_PER_LINK: usize = 20;

/// Forwarded streams one host link carries at once.
///
/// A forward past it is refused as busy, and the client carries that one on its plain
/// `bmux/forward/1` connection (with a credit of its own) instead, so
/// however many a browser keeps open, an attach's session streams still
/// find credit.
pub const MAX_FORWARDS_PER_LINK: usize = 6;

/// How bmux's links run resumable streams: the `BRS1` tag, session streams
/// (the default kind) and forwards, each with its window and how many a
/// host takes at once on one link.
#[must_use]
pub fn resume_config() -> ResumeConfig {
    ResumeConfig::default()
        .with_tag(STREAM_TAG)
        .with_kinds(vec![
            switchy_connect::resume::StreamKind::new(StreamKind::Session.id(), "session")
                .with_window(SESSION_WINDOW)
                .with_accept(Some(MAX_STREAMS_PER_LINK)),
            switchy_connect::resume::StreamKind::new(StreamKind::Forward.id(), "forward")
                .with_window(FORWARD_WINDOW)
                .with_accept(Some(MAX_FORWARDS_PER_LINK)),
        ])
        .with_default_kind(StreamKind::Session.id())
}

fn peer_id(key: &quic::PublicKey) -> PeerId {
    // Both are Ed25519 public keys of 32 bytes; a valid one converts.
    PeerId::from_bytes(key.as_bytes()).unwrap_or_else(|_| unreachable!("a valid public key"))
}

fn public_key(id: &PeerId) -> Option<quic::PublicKey> {
    quic::PublicKey::from_bytes(id.as_bytes()).ok()
}

fn connector_secret(key: &quic::SecretKey) -> switchy_p2p::SecretKey {
    switchy_p2p::SecretKey::from_bytes(&key.to_bytes())
}

/// Where `route`'s host is: its addresses and its saved relay (unless
/// [`crate::relay::relay_hint_allowed`] refuses it).
#[must_use]
pub fn peer_addr(route: &HostRoute) -> PeerAddr {
    let addr = route
        .addrs
        .iter()
        .fold(PeerAddr::new(peer_id(&route.host_key)), |addr, direct| {
            addr.with_hint(AddrHint::Direct(*direct))
        });
    route
        .relay
        .iter()
        .filter(|relay| crate::relay::relay_hint_allowed(relay))
        .fold(addr, |addr, relay| addr.with_relay(relay.clone()))
}

/// How quickly links measure their routes and move off a throttled one:
/// overrides of [`RoutePolicy`](switchy_connect::policy::RoutePolicy)'s
/// timing and its throttle meter, every field left `None` keeping the
/// production default.
///
/// The defaults catch a relay's rate limit within seconds of load and
/// hold a caught route for a minute. Tests that throttle a relay on
/// purpose shorten them (`[remote.link_tuning]` in the connections
/// plugin's settings), on both sides: the side sending most bytes (the
/// host, for an attach) is the one that catches the throttle, and the
/// dialer moves the link.
pub use switchy_connect::policy::RoutePolicyOverrides;

/// How links' events are logged: what changes a link's routes (switches
/// with their reason, routes closed or refused, throttling; info), routes
/// added and each route decision with its scores (debug). The dialing side
/// leads the link; on the side that accepted it, the decisions the dialer
/// sent are logged too (`connections.link.peer_decided`: info for a
/// switch, with the routes it moved between and why, debug otherwise), so
/// a host's log says why its clients' links moved.
fn link_log() -> LinkLog {
    LinkLog::new()
        .with_target(module_path!())
        .with_prefix("connections.link")
}

/// What both sides' nodes share: the link log ([`link_log`]) following
/// every link until it closes, each on a `remote-link-events` task, and
/// resumable streams as [`resume_config`] says, over the policy `tuning`
/// overrides.
fn node<K>(secret: &quic::SecretKey, tuning: &RoutePolicyOverrides) -> NodeBuilder<K>
where
    K: Ord + Clone + Send + Sync + 'static,
{
    NodeBuilder::new(connector_secret(secret))
        .policy_overrides(*tuning)
        .resume(resume_config())
        .link_log(link_log())
        .spawner(|task: Task| drop(rt::spawn_named("remote-link-events", task)))
}

/// `direct`, `relay` or `unknown` for the link's current route, with its
/// RTT.
#[must_use]
pub fn path_of(link: &Link) -> (&'static str, Option<Duration>) {
    link.current_route().map_or(("unknown", None), |route| {
        (route.kind_label(), route.route.rtt)
    })
}

// ---- Connecting side ------------------------------------------------------------

/// One connecting home as a backend: a `switchy_p2p` backend over the home's
/// endpoint that dials only through its home's relays
/// ([`Homes::backend`]), and vouches for every channel with the device key
/// before the link uses it.
struct HomeBackend {
    inner: switchy_connect::P2pBackend<P2pEndpoint>,
    device: quic::SecretKey,
    endpoint_id: quic::PublicKey,
}

#[async_trait]
impl Backend for HomeBackend {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn can_reach(&self, addr: &PeerAddr) -> bool {
        self.inner.can_reach(addr)
    }

    fn local_hints(&self) -> Vec<AddrHint> {
        self.inner.local_hints()
    }

    fn reachability(&self, addr: &PeerAddr) -> std::result::Result<Vec<AddrHint>, String> {
        self.inner.reachability(addr)
    }

    fn observer(&self) -> Option<Observer<EndpointEvent>> {
        self.inner.observer()
    }

    fn report(&self) -> BackendReport {
        self.inner.report()
    }

    async fn dial(
        &self,
        addr: &PeerAddr,
        protocol: &[u8],
        limits: &TransportLimits,
        context: &DialContext,
    ) -> std::result::Result<Channel, ConnectError> {
        let channel = self.inner.dial(addr, protocol, limits, context).await?;
        let Channel::Session(session) = channel else {
            return Err(ConnectError::dial("a p2p backend produced a pipe"));
        };
        let Some(host) = public_key(&addr.id) else {
            session.close(u64::from(close::DONE), b"invalid host key");
            return Err(ConnectError::dial("invalid host key"));
        };
        let presented = async {
            let (send, recv) = session.open_bi().await.map_err(io::Error::other)?;
            delegation::present_on(send, recv, &self.device, &host, &self.endpoint_id)
                .await
                .map_err(|error| io::Error::other(format!("{error:#}")))
        };
        match rt::time::timeout(delegation::admission_timeout(), presented).await {
            Ok(Ok(())) => Ok(Channel::Session(session)),
            outcome => {
                let message = match outcome {
                    Ok(Err(error)) => format!("the host did not admit the channel: {error}"),
                    _ => "the host did not admit the channel in time".to_owned(),
                };
                // A refused device's channel closes with the reason.
                let closed = rt::time::timeout(Duration::from_secs(1), session.closed())
                    .await
                    .ok();
                session.close(u64::from(close::DONE), b"not admitted");
                Err(ConnectError::handshake(message, closed))
            }
        }
    }

    async fn accept(&self) -> Option<Channel> {
        // A connecting process accepts no channels.
        None
    }

    fn set_protocols(&self, _protocols: &[Vec<u8>]) -> io::Result<()> {
        // Its endpoint accepts nothing; the connector's list stays unused.
        Ok(())
    }

    async fn close(&self) {
        self.inner.close().await;
    }
}

/// A link to one host, with what its streams need. Its events are logged
/// ([`link_log`]) from when it is dialed or accepted until it closes.
#[derive(Debug)]
pub struct HostLink {
    link: Link,
}

/// A stream on a link, which stays up as long as it has one: a link closes when nobody holds it
/// any more, and whoever opened a stream may have given the link up since.
pub struct LinkStream {
    stream: DuplexStream,
    _link: Arc<HostLink>,
}

impl LinkStream {
    /// A new stream of `kind` on `link`.
    ///
    /// # Errors
    /// As [`HostLink::open_stream_of`].
    pub async fn open(link: &Arc<HostLink>, kind: StreamKind) -> io::Result<Self> {
        Ok(Self {
            stream: link.open_stream_of(kind).await?,
            _link: Arc::clone(link),
        })
    }
}

impl AsyncRead for LinkStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buffer)
    }
}

impl AsyncWrite for LinkStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl HostLink {
    const fn new(link: Link) -> Self {
        Self { link }
    }

    /// The link.
    #[must_use]
    pub const fn link(&self) -> &Link {
        &self.link
    }

    /// Whether the link closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.link.close_reason().is_some()
    }

    /// A new session stream on the link: resumable, so it follows the link
    /// from route to route.
    ///
    /// # Errors
    /// Fails when the link closed or the host refuses the stream.
    pub async fn open_stream(&self) -> io::Result<DuplexStream> {
        self.open_stream_of(StreamKind::Session).await
    }

    /// A new stream of `kind` on the link: resumable, so it follows the
    /// link from route to route.
    ///
    /// # Errors
    /// Fails when the link closed, or the host refuses the stream: as busy
    /// ([`io::ErrorKind::ConnectionRefused`]) at its limit for `kind`, as
    /// unsupported ([`io::ErrorKind::Unsupported`]) when it takes none.
    pub async fn open_stream_of(&self, kind: StreamKind) -> io::Result<DuplexStream> {
        self.link.open_resumable(kind.id()).await
    }

    /// Whether the other side takes streams of `kind` on this link; asked
    /// once per link (session streams are always taken). A host from before
    /// kinds takes session streams only.
    ///
    /// # Errors
    /// Fails when the question cannot be asked or answered (the link
    /// closed, or its route failed meanwhile).
    pub async fn accepts(&self, kind: StreamKind) -> io::Result<bool> {
        self.link.peer_accepts(kind.id()).await
    }

    /// The link's report ([`Self::report`]) as JSON, with this side's
    /// streams by kind under `resumable`.
    #[must_use]
    pub fn report_json(&self) -> serde_json::Value {
        report_json(&self.report())
    }

    /// The application code the host closed the link with, once it has.
    #[must_use]
    pub fn close_code(&self) -> Option<u64> {
        self.link
            .close_reason()
            .as_ref()
            .and_then(CloseReason::application_code)
    }

    /// Everything about the link now.
    #[must_use]
    pub fn report(&self) -> LinkReport {
        self.link.report()
    }

    /// Close it.
    pub fn close(&self, code: u32, reason: &[u8]) {
        self.link.close(u64::from(code), reason);
    }
}

/// The connecting side's links: one endpoint per home, and one link per
/// host over all of them (a `switchy_connect` node, its pool keyed by host
/// key).
pub struct Dialer {
    node: Node<quic::PublicKey>,
    limits: TransportLimits,
}

impl std::fmt::Debug for Dialer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Dialer")
            .field("connector", self.node.connector())
            .finish_non_exhaustive()
    }
}

impl Dialer {
    /// Links over `backends` (one per home of `homes`, each over an
    /// endpoint bound with the process's own key `session`: see
    /// [`Homes::bind`]), each channel vouched for by `device`, dialed with
    /// `limits` and measured as `tuning` says. A host that refuses the
    /// link ALPN is not dialed for a link again for [`LINKLESS_RECHECK`].
    /// Must be made on the host runtime.
    #[must_use]
    pub fn new(
        device: &quic::SecretKey,
        session: &quic::SecretKey,
        homes: Homes,
        backends: Vec<switchy_connect::P2pBackend<P2pEndpoint>>,
        limits: TransportLimits,
        tuning: &RoutePolicyOverrides,
    ) -> Self {
        // Routes are preferred by their home's place, the primary first.
        let node = node(session, tuning)
            .homes(homes)
            .backends(backends.into_iter().map(|inner| {
                Arc::new(HomeBackend {
                    inner,
                    device: device.clone(),
                    endpoint_id: session.public(),
                }) as Arc<dyn Backend>
            }))
            .forward_config(super::forward::config())
            .unsupported_memory(LINKLESS_RECHECK)
            .fallback(|host: &quic::PublicKey, refusal: &DialRefusal| {
                if matches!(refusal, DialRefusal::Unsupported) {
                    switchy_log::info!(host = %host.fmt_short(), "connections.dial.linkless_host");
                }
            })
            .build();
        Self { node, limits }
    }

    /// The link to `route`'s host, dialing one when there is none or the
    /// last one closed (concurrent callers share one dial): at its
    /// addresses, its saved relay, and every home's own relays (bmux's,
    /// under `auto`).
    ///
    /// # Errors
    /// Fails when no home reaches the host within `timeout`, the host
    /// refuses the link ALPN ([`unsupported`]) or this device
    /// ([`close_code`]).
    pub async fn link(&self, route: &HostRoute, timeout: Duration) -> Result<Arc<HostLink>> {
        let dial = Dial::new(peer_addr(route), SESSION_V2_ALPN)
            .with_limits(self.limits)
            .with_timeout(timeout);
        self.node
            .dial(route.host_key, dial)
            .await
            .map(|link| Arc::new(HostLink::new(link)))
            .map_err(|error| dial_error(error, timeout))
    }

    /// A forwarded stream to `target` on `route`'s host over its link
    /// (dialing one as [`Self::link`] does), or why it must go on a plain
    /// forward connection instead: the host refuses links, takes no
    /// forwards on them, or has no room for another on this one. A link
    /// found stale is dialed again once.
    ///
    /// # Errors
    /// See [`switchy_connect::forward::ForwardError`]; [`dial_error`] reads
    /// a failed dial as [`Self::link`] does.
    pub async fn forward(
        &self,
        route: &HostRoute,
        target: &str,
        timeout: Duration,
    ) -> std::result::Result<LinkForward, ForwardError> {
        let dial = Dial::new(peer_addr(route), SESSION_V2_ALPN)
            .with_limits(self.limits)
            .with_timeout(timeout);
        self.node
            .forward_over_link(route.host_key, dial, target.as_bytes())
            .await
    }

    /// Forget `route`'s link, when it is `link`.
    pub fn forget(&self, route: &HostRoute, link: &HostLink) {
        self.node.pool().forget(&route.host_key, &link.link);
    }

    /// Forget `host`'s link, whichever it is.
    pub fn forget_host(&self, host: &quic::PublicKey) {
        let pool = self.node.pool();
        if let Some(link) = pool.existing(host) {
            pool.forget(host, &link);
        }
    }

    /// The link to `route`'s host, if one is up.
    #[must_use]
    pub fn existing(&self, route: &HostRoute) -> Option<Arc<HostLink>> {
        self.node
            .pool()
            .existing(&route.host_key)
            .map(|link| Arc::new(HostLink::new(link)))
    }

    /// Live links.
    #[must_use]
    pub fn live_links(&self) -> usize {
        self.node.pool().live_links()
    }

    /// Everything about the connector now: each home's endpoint, every
    /// link with its routes and their scores, counters, recent events.
    #[must_use]
    pub fn report(&self) -> ConnectorReport {
        self.node.report()
    }

    /// Close every link and endpoint.
    pub async fn close(&self) {
        self.node.close(u64::from(close::DONE), b"released").await;
    }
}

// ---- Host side ------------------------------------------------------------------

/// One client endpoint key's channels: the device they speak for, and each
/// live channel's connection by the home it came in on.
struct Channels {
    device: quic::PublicKey,
    connections: Vec<(String, quic::Connection)>,
}

/// Which device each client endpoint key's channels speak for, while it has
/// channels.
#[derive(Default)]
struct Devices(Mutex<BTreeMap<PeerId, Channels>>);

impl Devices {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<PeerId, Channels>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Count `connection` (on `home`) as a channel of `peer` for `device`;
    /// `false` when `peer`'s other channels speak for another device.
    fn enter(
        &self,
        peer: PeerId,
        device: quic::PublicKey,
        home: &str,
        connection: &quic::Connection,
    ) -> bool {
        let mut devices = self.lock();
        let entry = devices.entry(peer).or_insert_with(|| Channels {
            device,
            connections: Vec::new(),
        });
        let same = entry.device == device;
        if same {
            entry
                .connections
                .push((home.to_owned(), connection.clone()));
        }
        drop(devices);
        same
    }

    fn leave(&self, peer: &PeerId, connection: &quic::Connection) {
        let mut devices = self.lock();
        if let Some(entry) = devices.get_mut(peer) {
            entry
                .connections
                .retain(|(_, known)| known.stable_id() != connection.stable_id());
            if entry.connections.is_empty() {
                devices.remove(peer);
            }
        }
    }

    fn device(&self, peer: &PeerId) -> Option<quic::PublicKey> {
        self.lock().get(peer).map(|channels| channels.device)
    }

    /// `peer`'s live channel on `home`.
    fn connection(&self, peer: &PeerId, home: &str) -> Option<quic::Connection> {
        self.lock().get(peer).and_then(|channels| {
            channels
                .connections
                .iter()
                .find(|(known, connection)| known == home && connection.close_reason().is_none())
                .map(|(_, connection)| connection.clone())
        })
    }
}

/// What the listener proved about a link channel before handing it over:
/// the device its delegation vouched for, and its connection. The host's
/// [`DeviceAdmission`] reads it.
struct ChannelProof {
    device: quic::PublicKey,
    connection: quic::Connection,
}

/// A channel counted in [`Devices`] until its session closes.
struct Entered {
    devices: Arc<Devices>,
    peer: PeerId,
    connection: quic::Connection,
}

impl Drop for Entered {
    fn drop(&mut self) {
        self.devices.leave(&self.peer, &self.connection);
    }
}

/// The host connector's admission: every channel of a client endpoint key
/// speaks for one device, and a link a host without forward targets
/// accepts never offers forwards.
struct DeviceAdmission {
    devices: Arc<Devices>,
    forwarding: bool,
}

impl DeviceAdmission {
    fn refused(error: &str, code: u32) -> Refused {
        switchy_log::debug!(error = %error, "connections.link.channel_refused");
        Refused::new(u64::from(code), "link refused")
    }
}

#[async_trait]
impl Admission for DeviceAdmission {
    async fn admit(&self, peer: &PeerInfo) -> std::result::Result<Admitted, Refused> {
        let Some(proof) = peer
            .credential
            .as_ref()
            .and_then(Credential::get::<ChannelProof>)
        else {
            // Only channels the listener admitted reach the connector.
            return Err(Self::refused(
                "a channel without a delegation",
                close::STOPPING,
            ));
        };
        if !self
            .devices
            .enter(peer.peer, proof.device, &peer.backend, &proof.connection)
        {
            return Err(Self::refused(
                "a channel for another device than the link's",
                close::NOT_PAIRED,
            ));
        }
        let mut admitted = Admitted::new()
            .holding(Entered {
                devices: Arc::clone(&self.devices),
                peer: peer.peer,
                connection: proof.connection.clone(),
            })
            .with_grant(proof.device);
        if !self.forwarding {
            admitted = admitted.with_accept_limit(StreamKind::Forward.id(), None);
        }
        Ok(admitted)
    }
}

/// Why the host would not take a link channel.
#[derive(Debug)]
pub enum Refusal {
    /// No endpoint of that name, or hosting is stopping.
    Closed,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Closed => "links are not being served",
        })
    }
}

impl std::error::Error for Refusal {}

/// The host side of links: a `switchy_connect` node over the host's
/// endpoints.
///
/// Each endpoint is a backend the listener feeds the link channels it
/// admitted (the listener owns the endpoint: its ALPNs, its accept loop and
/// admission), each put to [`DeviceAdmission`] before it joins a link.
pub struct LinkHost {
    node: Node,
    feeds: Vec<(String, Feed)>,
    devices: Arc<Devices>,
}

impl std::fmt::Debug for LinkHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LinkHost")
            .field("connector", self.node.connector())
            .finish_non_exhaustive()
    }
}

impl LinkHost {
    /// Links to `secret`'s host over `endpoints`, by home name, measured as
    /// `tuning` says (the dialer leads each link's choices; this side
    /// measures what it sends and reports a throttle it catches). Its links
    /// take forwards only with `forwarding`. Must be made on the host
    /// runtime.
    #[must_use]
    pub fn new(
        secret: &quic::SecretKey,
        endpoints: &[(&str, quic::Endpoint)],
        tuning: &RoutePolicyOverrides,
        forwarding: bool,
    ) -> Self {
        let devices = Arc::<Devices>::default();
        let mut feeds = Vec::with_capacity(endpoints.len());
        let mut node = node(secret, tuning)
            .protocol(SESSION_V2_ALPN)
            .admission(DeviceAdmission {
                devices: Arc::clone(&devices),
                forwarding,
            });
        for (name, endpoint) in endpoints {
            let (backend, feed) = FedBackend::over(*name, P2pEndpoint::new(endpoint.clone()));
            node = node.backend(backend);
            feeds.push(((*name).to_owned(), feed));
        }
        Self {
            node: node.build(),
            feeds,
            devices,
        }
    }

    /// Hand over a link channel the listener accepted on endpoint `home`,
    /// whose delegation proved `device` (which the listener checked is an
    /// active device). It joins its link, or starts one ([`Self::accept`]),
    /// once the connector's admission takes it: a channel whose client
    /// endpoint already speaks for another device is closed with
    /// `NOT_PAIRED` ("link refused"). `permit` is held as long as the
    /// channel lives.
    ///
    /// # Errors
    /// Refuses any channel while links are not served.
    pub fn offer(
        &self,
        home: &str,
        connection: quic::Connection,
        device: quic::PublicKey,
        permit: impl Send + 'static,
    ) -> std::result::Result<(), Refusal> {
        let (_, feed) = self
            .feeds
            .iter()
            .find(|(name, _)| name == home)
            .ok_or(Refusal::Closed)?;
        // The host's endpoints grant each connection this credit: the
        // link keeps its resumable streams within it.
        let session = P2pSession::new(
            P2pConnection::new(connection.clone())
                .with_incoming_stream_limit(ROUTE_STREAM_CREDIT_U32),
        );
        let proof = Credential::new(ChannelProof {
            device,
            connection: connection.clone(),
        });
        if feed
            .offer(Channel::Session(Box::new(Credentialed::new(
                Box::new(session),
                proof,
            ))))
            .is_err()
        {
            return Err(Refusal::Closed);
        }
        drop(rt::spawn_named("remote-link-channel", async move {
            let _permit = permit;
            connection.closed().await;
        }));
        Ok(())
    }

    /// The next new link; `None` once links are no longer served.
    pub async fn accept(&self) -> Option<AcceptedLink> {
        loop {
            let link = self.node.connector().accept().await?;
            let device = link
                .grant()
                .and_then(|grant| grant.get::<quic::PublicKey>().copied());
            let (Some(device), Some(_)) = (device, self.devices.device(&link.peer())) else {
                // Its channels closed before it was taken.
                link.close(u64::from(close::DONE), b"no channel left");
                continue;
            };
            self.node.watch(&link);
            return Some(AcceptedLink::new(link, device));
        }
    }

    /// The connection under `link`'s current route: what its transport
    /// recorded is the link's way to this host now.
    #[must_use]
    pub fn current_connection(&self, link: &Link) -> Option<quic::Connection> {
        let route = link.routes().into_iter().find(|route| route.current)?;
        self.devices.connection(&link.peer(), &route.backend)
    }

    /// Everything about the host's links now.
    #[must_use]
    pub fn report(&self) -> ConnectorReport {
        self.node.report()
    }

    /// Close every link (the endpoints stay the listener's).
    pub async fn close(&self) {
        self.node.close(u64::from(close::DONE), b"released").await;
    }
}

/// A link a client opened, with the device it speaks for.
pub struct AcceptedLink {
    pub link: HostLink,
    pub device: quic::PublicKey,
}

impl std::fmt::Debug for AcceptedLink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AcceptedLink")
            .field("link", &self.link)
            .field("device", &self.device)
            .finish()
    }
}

impl AcceptedLink {
    const fn new(link: Link, device: quic::PublicKey) -> Self {
        Self {
            link: HostLink::new(link),
            device,
        }
    }

    /// The streams the client opens, as they come, each with its kind:
    /// each a resumable stream, set up off the caller's task. Session
    /// streams are taken, and forwards when `forwarding`, each kind up to
    /// its limit ([`resume_config`]). The receiver ends when the link
    /// closes.
    #[must_use]
    pub fn streams(&self, forwarding: bool) -> mpsc::BoundedReceiver<(StreamKind, DuplexStream)> {
        let link = self.link.link.clone();
        if !forwarding {
            // Normally the admission already turned forwards off.
            link.set_accept_limit(StreamKind::Forward.id(), None);
        }
        let (streams, received) = mpsc::channel(4);
        drop(rt::spawn_named("remote-link-streams", async move {
            while let Some((kind, stream)) = link.accept_resumable().await {
                // The acceptor takes only bmux's kinds.
                let Some(kind) = StreamKind::from_id(kind) else {
                    continue;
                };
                if streams.send((kind, stream)).await.is_err() {
                    return;
                }
            }
        }));
        received
    }
}

/// Bind `home`'s endpoint for a connecting process (`secret`, accepting
/// nothing), on `bind_ip` with any port when given.
///
/// # Errors
/// Fails when the endpoint cannot be bound.
pub async fn bind_home(
    secret: &quic::SecretKey,
    home: &crate::relay::RelayHome,
    bind_ip: Option<std::net::IpAddr>,
) -> Result<quic::Endpoint> {
    let config = quic::EndpointConfig {
        relay: crate::relay::mode(home),
        bind_addr: bind_ip.map(|ip| std::net::SocketAddr::new(ip, 0)),
        ..quic::EndpointConfig::new(secret.clone())
    };
    quic::Endpoint::bind(&config)
        .await
        .map_err(bmux_error::Error::new)
        .with_context(|| format!("start the {} endpoint", home.name))
}

#[cfg(test)]
#[path = "links_tests.rs"]
mod tests;
