//! Links: one connection to a host over every route that reaches it.
//!
//! A host binds one endpoint per home of its relay policy
//! ([`RelayPolicy::homes`](crate::relay::RelayPolicy::homes)), all with the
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
//!   already serving that client endpoint key).
//! * **Streams.** Each session stream, and each forwarded stream
//!   ([`super::forward`]), is a resumable stream ([`super::resume`]) over
//!   the link, tagged with its [`StreamKind`]: it moves to the link's
//!   current route when the link switches, and resumes on another route
//!   when its route fails, without a byte lost or repeated. The host takes
//!   each kind up to its own limit ([`stream_limits`]); a client asks the
//!   host which kinds it takes ([`HostLink::accepts`]) before it opens a
//!   forward on the link, and a host from before forwards on links (or one
//!   that forwards nothing) is reached on `bmux/forward/1` instead.
//! * **Observing.** [`Dialer::report`] and [`LinkHost::report`] are
//!   `switchy_connect`'s connector reports (backends, links with every route
//!   and its score, switches and why, throttling, counters), and each link's
//!   own [`Link::report`]; they serialize as they are.
//!   [`HostLink::report_json`] adds each kind's streams and bytes on the
//!   link (this side's [`Ledger`]) under [`STREAMS_FIELD`].
//!
//! Links spawn and sleep through `switchy_async` directly: on the host's
//! runtime in a host or bundled build, and on the executor plug-rt installs
//! (`switchy_async::injected`, over the host's runtime) in a dynamic plugin
//! build, so both packagings link the same way.
use super::delegation;
use super::manager::HostRoute;
use super::resume::{self, Acceptor, Accepts, Carrier, Ledger, OpenFuture, Opener, StreamKind};
use super::{SESSION_V2_ALPN, close};
use crate::relay::Home;
use async_trait::async_trait;
use bmux_error::{Context as _, Result};
use bmux_plugin_runtime::rt::quic::p2p::{P2pConnection, P2pEndpoint};
use bmux_plugin_runtime::rt::{self, quic};
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use switchy_async::io::DuplexStream;
use switchy_async::sync::{Semaphore, mpsc, watch};
pub use switchy_connect::Link;
use switchy_connect::observe::{BackendReport, ConnectorEvent, DecisionOutcome, RouteDecision};
pub use switchy_connect::observe::{ConnectorReport, LinkReport};
use switchy_connect::p2p::P2pSession;
use switchy_connect::policy::{Criterion, RoutePolicy};
use switchy_connect::{Backend, Channel, Connector, ConnectorConfig, DialContext, LinkEvent};
use switchy_p2p::{
    AddrHint, CloseReason, ConnectError, Detail, Endpoint as _, EndpointEvent, Observer, PeerAddr,
    PeerId, TransportLimits,
};

/// The ALPN of a link's channels: `switchy-link/1:bmux/session/2`.
#[must_use]
pub fn alpn() -> Vec<u8> {
    switchy_connect::link::link_protocol(SESSION_V2_ALPN)
}

/// Whether a link dial failed because the host refuses the link ALPN (a
/// host without links, or with them turned off).
#[must_use]
pub fn unsupported(error: &bmux_error::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<ConnectError>()
            .is_some_and(ConnectError::is_no_application_protocol)
    })
}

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

/// How long a stream waits for its link to give it a carrier again.
pub const STREAM_RESUME_WINDOW: Duration = resume::RESUME_WINDOW;

/// Bidirectional streams a host lets a peer have open on one QUIC
/// connection: the stream credit of each route of a link (the host's
/// per-connection limit, 32, plus one for a delegation stream).
pub const ROUTE_STREAM_CREDIT: usize = 33;

/// Streams of a route's credit that no carrier may count on.
///
/// The link's own control stream, one question of which kinds the host
/// takes, and the slots QUIC announces late (it raises a peer's credit only
/// once an eighth of it has closed, so up to that many closed streams may
/// still count).
pub const ROUTE_STREAMS_RESERVED: usize = 2 + ROUTE_STREAM_CREDIT / 8;

/// Session streams one host link carries at once (six attaches and a few
/// commands beside them).
///
/// Every carrier of a link on one route shares that route's QUIC stream
/// credit ([`ROUTE_STREAM_CREDIT`]), and opening a stream past it waits for
/// credit instead of failing, so the per-kind limits together stay within
/// it: a stream past its kind's limit is refused as busy at once, and a
/// stream within the limits always finds credit, also when every stream
/// reopens its carrier on a new route at once.
pub const MAX_STREAMS_PER_LINK: usize = 20;

/// Forwarded streams one host link carries at once.
///
/// A forward past it is refused as busy, and the client carries that one on its plain
/// `bmux/forward/1` connection (with a credit of its own) instead, so
/// however many a browser keeps open, an attach's session streams still
/// find credit.
pub const MAX_FORWARDS_PER_LINK: usize = 6;

const _: () = assert!(
    MAX_STREAMS_PER_LINK + MAX_FORWARDS_PER_LINK + ROUTE_STREAMS_RESERVED <= ROUTE_STREAM_CREDIT,
    "a link's stream limits must fit one route's stream credit"
);

/// The field of [`HostLink::report_json`] (and the host's link reports)
/// that holds the link's streams by kind ([`resume::LedgerReport`]).
pub const STREAMS_FIELD: &str = "bmux_streams";

/// The kinds of stream a host's links take, each with how many at once:
/// session streams always, forwards when the host forwards streams.
#[must_use]
pub fn stream_limits(forwarding: bool) -> Vec<(StreamKind, usize)> {
    let mut limits = vec![(StreamKind::Session, MAX_STREAMS_PER_LINK)];
    if forwarding {
        limits.push((StreamKind::Forward, MAX_FORWARDS_PER_LINK));
    }
    limits
}

/// `report` as JSON, with `ledger`'s streams under [`STREAMS_FIELD`].
#[must_use]
pub fn report_with_streams(report: &LinkReport, ledger: &Ledger) -> serde_json::Value {
    let mut value = serde_json::to_value(report).unwrap_or(serde_json::Value::Null);
    if let serde_json::Value::Object(map) = &mut value {
        map.insert(
            STREAMS_FIELD.to_owned(),
            serde_json::to_value(ledger.report()).unwrap_or(serde_json::Value::Null),
        );
    }
    value
}

/// Carriers of one link being set up at once on the host.
const MAX_PENDING_CARRIERS: usize = 16;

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

/// Relay URLs compared as origins (`https://r.example` and
/// `https://r.example/` are one relay).
fn same_relay(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// How quickly links measure their routes and move off a throttled one.
///
/// Overrides of [`RoutePolicy`]'s timing and its throttle meter
/// ([`switchy_connect::MeterSettings`]). Every field left `None` keeps the
/// production default, which [`LinkTuning::default`] keeps entirely.
///
/// The defaults catch a relay's rate limit within seconds of load and
/// hold a caught route for a minute. Tests that throttle a relay on
/// purpose shorten them (`[remote.link_tuning]` in the connections
/// plugin's settings), on both sides: the side sending most bytes (the
/// host, for an attach) is the one that catches the throttle, and the
/// dialer moves the link.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LinkTuning {
    /// How often routes are measured and scored ([`RoutePolicy::interval`]).
    pub interval: Option<Duration>,
    /// How long a better route must keep winning ([`RoutePolicy::settle`]).
    pub settle: Option<Duration>,
    /// Demand intervals whose rates must plateau
    /// ([`switchy_connect::MeterSettings::plateau_intervals`]).
    pub plateau_intervals: Option<usize>,
    /// How far the plateau's rates may stray, as a fraction of their mean
    /// ([`switchy_connect::MeterSettings::plateau_band`]).
    pub plateau_band: Option<f64>,
    /// How long a caught route stays throttled
    /// ([`switchy_connect::MeterSettings::throttle_hold`]).
    pub throttle_hold: Option<Duration>,
}

impl LinkTuning {
    /// `policy` with these overrides.
    #[must_use]
    pub fn apply(&self, mut policy: RoutePolicy) -> RoutePolicy {
        if let Some(interval) = self.interval {
            policy.interval = interval;
        }
        if let Some(settle) = self.settle {
            policy.settle = settle;
        }
        let meter = &mut policy.meter;
        if let Some(intervals) = self.plateau_intervals {
            meter.plateau_intervals = intervals;
            meter.plateau_span = meter.plateau_span.min(intervals);
        }
        if let Some(band) = self.plateau_band {
            meter.plateau_band = band;
        }
        if let Some(hold) = self.throttle_hold {
            meter.throttle_hold = hold;
            meter.max_throttle_hold = meter.max_throttle_hold.max(hold);
        }
        policy
    }
}

/// The routes a policy prefers, in order: its homes, the primary first.
fn policy(homes: &[Home], tuning: &LinkTuning) -> RoutePolicy {
    let mut policy = tuning.apply(RoutePolicy::default());
    if homes.len() > 1 {
        policy.criteria.push(Criterion::Prefer {
            order: homes.iter().map(|home| home.name.to_owned()).collect(),
            weight: 1.0,
        });
    }
    policy
}

/// `backend kind remote` of a route, as logs name it.
fn describe_route(route: &switchy_connect::link::LinkRoute) -> String {
    let kind = if route.route.kind.is_relayed() {
        "relay"
    } else {
        "direct"
    };
    // A peer's routes carry names it chose: escape their control characters.
    format!(
        "{} {kind} {}",
        route.backend.escape_debug(),
        route.route.remote.escape_debug()
    )
}

/// `backend#route=total` of each candidate of a decision, best first (a
/// peer's decision names backends it chose: their control characters are
/// escaped).
fn decision_scores(decision: &RouteDecision) -> String {
    decision
        .candidates
        .iter()
        .map(|candidate| {
            format!(
                "{}#{}={:.3}",
                candidate.backend.escape_debug(),
                candidate.route,
                candidate.total
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Log what changes a link's routes: switches with their reason (info),
/// routes added, lost or refused, throttling, and each route decision
/// with its scores (debug). The dialing side leads the link; on the side
/// that accepted it, the decisions the dialer sent are logged too
/// (`connections.link.peer_decided`: info for a switch, with the routes it
/// moved between and why, debug otherwise), so a host's log says why its
/// clients' links moved.
fn log_link_event(link: u64, event: &LinkEvent) {
    match event {
        LinkEvent::Switched { from, to, reason } => switchy_log::info!(
            link,
            from = %from.as_ref().map_or_else(|| "none".to_owned(), describe_route),
            to = %describe_route(to),
            reason = ?reason,
            "connections.link.switched"
        ),
        LinkEvent::RouteAdded { route, standby } => switchy_log::debug!(
            link,
            route = %describe_route(route),
            standby,
            "connections.link.route_added"
        ),
        LinkEvent::RouteClosed { route, reason } => switchy_log::info!(
            link,
            route = %describe_route(route),
            reason = %reason,
            "connections.link.route_closed"
        ),
        LinkEvent::RouteRefused {
            backend, reason, ..
        } => switchy_log::info!(
            link,
            backend = %backend,
            reason = %reason,
            "connections.link.route_refused"
        ),
        LinkEvent::Throttled { route, evidence } => switchy_log::info!(
            link,
            route,
            evidence = ?evidence,
            "connections.link.throttled"
        ),
        LinkEvent::Unthrottled { route, source } => switchy_log::info!(
            link,
            route,
            source = ?source,
            "connections.link.unthrottled"
        ),
        LinkEvent::Decided { decision } => switchy_log::debug!(
            link,
            outcome = ?decision.outcome,
            chosen = ?decision.chosen,
            scores = %decision_scores(decision),
            "connections.link.decided"
        ),
        LinkEvent::PeerDecided { decision } => {
            if matches!(decision.outcome, DecisionOutcome::Switch { .. }) {
                switchy_log::info!(
                    link,
                    outcome = ?decision.outcome,
                    from = ?decision.current,
                    to = ?decision.chosen,
                    scores = %decision_scores(decision),
                    "connections.link.peer_decided"
                );
            } else {
                switchy_log::debug!(
                    link,
                    outcome = ?decision.outcome,
                    chosen = ?decision.chosen,
                    scores = %decision_scores(decision),
                    "connections.link.peer_decided"
                );
            }
        }
        LinkEvent::Closed { reason } => {
            switchy_log::info!(link, reason = %reason, "connections.link.closed");
        }
        _ => {}
    }
}

/// Every link event that changes which route streams should be on, and a
/// log of every event the link records (the diagnostic ones too:
/// throttling, decisions and the peer's decisions, which
/// [`Link::next_event`] does not queue; see [`log_link_event`]).
fn watch_link(link: Link) -> (watch::Receiver<u64>, rt::JoinHandle<()>) {
    let (sender, receiver) = watch::channel(0);
    let task = rt::spawn_named("remote-link-events", async move {
        let id = link.stable_id();
        let mut recorded = link.observer().subscribe();
        let changes = async {
            while let Ok(event) = link.next_event().await {
                if matches!(event, LinkEvent::Closed { .. }) {
                    break;
                }
                sender.send_modify(|count| *count += 1);
            }
        };
        let logged = async {
            while let Some(event) = recorded.next().await {
                match event {
                    Ok(observed) => log_link_event(id, &observed.event),
                    Err(missed) => switchy_log::debug!(
                        link = id,
                        missed = missed.count,
                        "connections.link.events_missed"
                    ),
                }
            }
        };
        // The log ends when the link's record closes, which it does once
        // the link closes: whichever ends first, the other is done.
        switchy_async::select! {
            () = changes => {}
            () = logged => {}
        }
        // Dropping the sender tells every stream the link closed.
        drop(sender);
        // What the link recorded up to its close, logged before leaving.
        while let Some(Ok(observed)) = recorded.try_next() {
            log_link_event(id, &observed.event);
        }
    });
    (receiver, task)
}

/// Opens carriers on a link's current route.
struct LinkOpener(Link);

impl Opener for LinkOpener {
    fn open(&self) -> OpenFuture {
        let link = self.0.clone();
        Box::pin(async move {
            let (route, send, recv) = link.open_bi_routed().await.map_err(|reason| {
                io::Error::new(io::ErrorKind::ConnectionAborted, reason.to_string())
            })?;
            Ok(Carrier {
                route,
                send: Box::pin(send),
                recv: Box::pin(recv),
            })
        })
    }

    fn current_route(&self) -> Option<u32> {
        self.0
            .routes()
            .into_iter()
            .find(|route| route.current)
            .map(|route| route.id)
    }
}

/// `direct`, `relay` or `unknown` for the link's current route, with its
/// RTT.
#[must_use]
pub fn path_of(link: &Link) -> (&'static str, Option<Duration>) {
    link.routes()
        .into_iter()
        .find(|route| route.current)
        .map_or(("unknown", None), |route| {
            let kind = if route.route.kind.is_relayed() {
                "relay"
            } else {
                "direct"
            };
            (kind, route.route.rtt)
        })
}

// ---- Connecting side ------------------------------------------------------------

/// One connecting home as a backend: a `switchy_p2p` backend over the home's
/// endpoint that dials only the hints it is homed for, and vouches for
/// every channel with the device key before the link uses it.
struct HomeBackend {
    inner: switchy_connect::P2pBackend<P2pEndpoint>,
    /// Relays this home dials through; empty for a home that finds peers
    /// itself (n0's), which takes every relay hint no other home claims.
    relays: Vec<String>,
    /// Relays other homes claim.
    others: Vec<String>,
    device: quic::SecretKey,
    endpoint_id: quic::PublicKey,
}

impl HomeBackend {
    /// `addr` with only the hints this home uses: every direct address, and
    /// its own relays.
    fn hints(&self, addr: &PeerAddr) -> PeerAddr {
        let hints = addr
            .hints
            .iter()
            .filter(|hint| match hint {
                AddrHint::Relay(url) => {
                    if self.relays.is_empty() {
                        !self.others.iter().any(|other| same_relay(other, url))
                    } else {
                        self.relays.iter().any(|own| same_relay(own, url))
                    }
                }
                _ => true,
            })
            .cloned()
            .collect();
        PeerAddr { id: addr.id, hints }
    }
}

#[async_trait]
impl Backend for HomeBackend {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn can_reach(&self, addr: &PeerAddr) -> bool {
        self.inner.can_reach(&self.hints(addr))
    }

    fn local_hints(&self) -> Vec<AddrHint> {
        self.inner.local_hints()
    }

    fn reachability(&self, addr: &PeerAddr) -> std::result::Result<Vec<AddrHint>, String> {
        self.inner.reachability(&self.hints(addr))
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
        let channel = self
            .inner
            .dial(&self.hints(addr), protocol, limits, context)
            .await?;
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

/// A link to one host, with what its streams need.
pub struct HostLink {
    link: Link,
    changes: watch::Receiver<u64>,
    watcher: rt::JoinHandle<()>,
    /// This side's streams on the link, by kind, and their buffered bytes.
    ledger: Arc<Ledger>,
    /// The kinds the other side takes, once it said (or left the question
    /// unanswered: session streams only).
    kinds: switchy_async::sync::Mutex<Option<Vec<StreamKind>>>,
}

impl std::fmt::Debug for HostLink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostLink")
            .field("link", &self.link)
            .finish_non_exhaustive()
    }
}

impl Drop for HostLink {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

impl HostLink {
    fn new(link: Link) -> Self {
        let (changes, watcher) = watch_link(link.clone());
        Self {
            link,
            changes,
            watcher,
            ledger: Arc::default(),
            kinds: switchy_async::sync::Mutex::new(None),
        }
    }

    /// This side's streams on the link, by kind.
    #[must_use]
    pub const fn ledger(&self) -> &Arc<Ledger> {
        &self.ledger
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
        resume::open(
            Arc::new(LinkOpener(self.link.clone())),
            self.changes.clone(),
            STREAM_RESUME_WINDOW,
            kind,
            Arc::clone(&self.ledger),
        )
        .await
    }

    /// Whether the other side takes streams of `kind` on this link; asked
    /// once per link (session streams are always taken).
    ///
    /// A host from before kinds closes the question unanswered: then only
    /// session streams are taken, once the route the question went on is
    /// still up (a question lost with its route says nothing, and is asked
    /// again next time).
    ///
    /// # Errors
    /// Fails when the question cannot be asked or answered (the link
    /// closed, or its route failed meanwhile).
    pub async fn accepts(&self, kind: StreamKind) -> io::Result<bool> {
        if kind == StreamKind::Session {
            return Ok(true);
        }
        let mut kinds = self.kinds.lock().await;
        if let Some(known) = kinds.as_ref() {
            return Ok(known.contains(&kind));
        }
        let known = match resume::accepted_kinds(&LinkOpener(self.link.clone())).await? {
            Accepts::Kinds(known) => known,
            Accepts::Unanswered { route } => {
                let up = self
                    .link
                    .routes()
                    .iter()
                    .any(|candidate| candidate.id == route && !candidate.draining);
                if !up || self.is_closed() {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "the route went away while asking which streams the host takes",
                    ));
                }
                switchy_log::info!(
                    link = self.link.stable_id(),
                    "connections.link.session_streams_only"
                );
                vec![StreamKind::Session]
            }
        };
        let accepted = known.contains(&kind);
        *kinds = Some(known);
        drop(kinds);
        Ok(accepted)
    }

    /// The link's report ([`Self::report`]) as JSON, with this side's
    /// streams by kind under [`STREAMS_FIELD`].
    #[must_use]
    pub fn report_json(&self) -> serde_json::Value {
        report_with_streams(&self.report(), &self.ledger)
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
/// host over all of them.
pub struct Dialer {
    connector: Connector,
    homes: Vec<Home>,
    limits: TransportLimits,
    links: switchy_async::sync::Mutex<HashMap<quic::PublicKey, Arc<HostLink>>>,
}

impl std::fmt::Debug for Dialer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Dialer")
            .field("connector", &self.connector)
            .finish_non_exhaustive()
    }
}

impl Dialer {
    /// Links from `endpoints` (one per home, bound with the process's own
    /// key `session`), each channel vouched for by `device`, dialed with
    /// `limits` and measured as `tuning` says. Must be made on the host
    /// runtime.
    #[must_use]
    pub fn new(
        device: &quic::SecretKey,
        session: &quic::SecretKey,
        endpoints: Vec<(Home, quic::Endpoint)>,
        limits: TransportLimits,
        tuning: &LinkTuning,
    ) -> Self {
        let homes: Vec<Home> = endpoints.iter().map(|(home, _)| home.clone()).collect();
        let backends: Vec<Arc<dyn Backend>> = endpoints
            .into_iter()
            .map(|(home, endpoint)| {
                let others = homes
                    .iter()
                    .filter(|other| other.name != home.name)
                    .flat_map(|other| other.hint_relays.iter().cloned())
                    .collect();
                Arc::new(HomeBackend {
                    inner: switchy_connect::P2pBackend::new(P2pEndpoint::new(endpoint))
                        .with_name(home.name),
                    relays: home.hint_relays,
                    others,
                    device: device.clone(),
                    endpoint_id: session.public(),
                }) as Arc<dyn Backend>
            })
            .collect();
        let connector = Connector::new(
            ConnectorConfig {
                secret: connector_secret(session),
                protocols: Vec::new(),
                policy: policy(&homes, tuning),
            },
            backends,
        );
        Self {
            connector,
            homes,
            limits,
            links: switchy_async::sync::Mutex::default(),
        }
    }

    /// Where to dial `route`'s host: its addresses, its saved relay, and
    /// every home's own relays (bmux's, under `auto`).
    fn addr(&self, route: &HostRoute) -> PeerAddr {
        let mut addr = PeerAddr::new(peer_id(&route.host_key));
        for direct in &route.addrs {
            addr = addr.with_hint(AddrHint::Direct(*direct));
        }
        let relays = route
            .relay
            .iter()
            .chain(self.homes.iter().flat_map(|home| home.hint_relays.iter()));
        let mut seen: Vec<&str> = Vec::new();
        for relay in relays {
            if !seen.iter().any(|known| same_relay(known, relay)) {
                seen.push(relay);
                addr = addr.with_hint(AddrHint::Relay(relay.clone()));
            }
        }
        addr
    }

    /// The link to `route`'s host, dialing one when there is none or the
    /// last one closed.
    ///
    /// # Errors
    /// Fails when no home reaches the host within `timeout`, the host
    /// refuses the link ALPN ([`unsupported`]) or this device
    /// ([`close_code`]).
    pub async fn link(&self, route: &HostRoute, timeout: Duration) -> Result<Arc<HostLink>> {
        let mut links = self.links.lock().await;
        if let Some(existing) = links.get(&route.host_key) {
            if !existing.is_closed() {
                return Ok(Arc::clone(existing));
            }
            links.remove(&route.host_key);
        }
        let addr = self.addr(route);
        let link = rt::time::timeout(
            timeout,
            connect_unless_refused(&self.connector, &addr, &self.limits),
        )
        .await
        .map_err(|_| bmux_error::err!("the host did not answer within {}s", timeout.as_secs()))?
        .map_err(|error| bmux_error::Error::new(error).context("could not reach the host"))?;
        let link = Arc::new(HostLink::new(link));
        links.insert(route.host_key, Arc::clone(&link));
        drop(links);
        Ok(link)
    }

    /// Forget `route`'s link, when it is `link`.
    pub async fn forget(&self, route: &HostRoute, link: &HostLink) {
        self.links.lock().await.retain(|host, cached| {
            *host != route.host_key || cached.link.stable_id() != link.link.stable_id()
        });
    }

    /// The link to `route`'s host, if one is up.
    pub async fn existing(&self, route: &HostRoute) -> Option<Arc<HostLink>> {
        self.links
            .lock()
            .await
            .get(&route.host_key)
            .filter(|link| !link.is_closed())
            .cloned()
    }

    /// Live links.
    pub async fn live_links(&self) -> usize {
        self.links
            .lock()
            .await
            .values()
            .filter(|link| !link.is_closed())
            .count()
    }

    /// Everything about the connector now: each home's endpoint, every
    /// link with its routes and their scores, counters, recent events.
    #[must_use]
    pub fn report(&self) -> ConnectorReport {
        self.connector.report()
    }

    /// Close every link and endpoint.
    pub async fn close(&self) {
        for (_, link) in self.links.lock().await.drain() {
            link.close(close::DONE, b"released");
        }
        self.connector.close().await;
    }
}

/// Connect a link to `addr`, ending the attempt as soon as any route's
/// dial is refused for the link ALPN.
///
/// `Connector::connect_with` waits for every route's dial before it
/// returns its best error, and a route through a home the host is not on
/// (bmux's relays, for an old `auto` host on n0's) only ends when the
/// handshake gives up. A refusal of the protocol is the host's answer for
/// every route, so it ends the attempt at once with that refusal, which
/// [`unsupported`] recognizes.
async fn connect_unless_refused(
    connector: &Connector,
    addr: &PeerAddr,
    limits: &TransportLimits,
) -> std::result::Result<Link, ConnectError> {
    // Subscribed before the connect starts, so its first event is seen.
    let mut events = connector.observer().subscribe();
    let peer = addr.id;
    let refused = async move {
        let mut attempt = None;
        loop {
            let Some(next) = events.next().await else {
                // The connector closed; the connect ends on its own.
                return std::future::pending().await;
            };
            // Missed events only delay the answer to the connect's own.
            let Ok(observed) = next else { continue };
            match observed.event {
                ConnectorEvent::ConnectStarted {
                    attempt: number,
                    link: None,
                    addr: started,
                    ..
                } if started.id == peer => attempt = Some(number),
                ConnectorEvent::DialFailed {
                    attempt: number,
                    error,
                    ..
                } if Some(number) == attempt && error.is_no_application_protocol() => {
                    return error;
                }
                _ => {}
            }
        }
    };
    switchy_async::select! {
        link = connector.connect_with(addr, SESSION_V2_ALPN, limits) => link,
        error = refused => Err(error),
    }
}

// ---- Host side ------------------------------------------------------------------

/// One host endpoint as a backend of the host's connector. The listener
/// owns the endpoint (its ALPNs, its accept loop and admission): it hands
/// each admitted link channel over, and the backend never dials.
struct HostBackend {
    name: String,
    endpoint: P2pEndpoint,
    channels: mpsc::UnboundedSender<Channel>,
    accepted: switchy_async::sync::Mutex<mpsc::UnboundedReceiver<Channel>>,
}

#[async_trait]
impl Backend for HostBackend {
    fn name(&self) -> &str {
        &self.name
    }

    fn can_reach(&self, _addr: &PeerAddr) -> bool {
        false
    }

    fn local_hints(&self) -> Vec<AddrHint> {
        self.endpoint.addr().hints
    }

    fn reachability(&self, _addr: &PeerAddr) -> std::result::Result<Vec<AddrHint>, String> {
        Err("a host does not dial".to_owned())
    }

    fn observer(&self) -> Option<Observer<EndpointEvent>> {
        Some(self.endpoint.observer())
    }

    fn report(&self) -> BackendReport {
        let status = self.endpoint.status();
        let mut details = self.endpoint.details();
        details.insert(
            "bound".to_owned(),
            Detail::List(status.bound.iter().copied().map(Detail::Addr).collect()),
        );
        BackendReport {
            name: self.name.clone(),
            hints: status.addr.hints,
            relays: status.relays,
            details,
            history: self.endpoint.observer().history(),
        }
    }

    async fn dial(
        &self,
        _addr: &PeerAddr,
        _protocol: &[u8],
        _limits: &TransportLimits,
        _context: &DialContext,
    ) -> std::result::Result<Channel, ConnectError> {
        Err(ConnectError::dial("a host does not dial"))
    }

    async fn accept(&self) -> Option<Channel> {
        self.accepted.lock().await.recv().await
    }

    fn set_protocols(&self, _protocols: &[Vec<u8>]) -> io::Result<()> {
        // The listener sets the endpoint's ALPNs.
        Ok(())
    }

    async fn close(&self) {
        self.accepted.lock().await.close();
    }
}

/// One client endpoint key's channels: the device they speak for, and each
/// live channel's connection by the home it came in on.
struct Channels {
    device: quic::PublicKey,
    connections: Vec<(String, quic::Connection)>,
}

/// Which device each client endpoint key's channels speak for, while it has
/// channels.
#[derive(Default)]
struct Devices(Mutex<HashMap<PeerId, Channels>>);

impl Devices {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<PeerId, Channels>> {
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

/// Why the host would not take a link channel.
#[derive(Debug)]
pub enum Refusal {
    /// The client endpoint's other channels speak for another device.
    OtherDevice,
    /// No endpoint of that name, or hosting is stopping.
    Closed,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::OtherDevice => "a channel for another device than the link's",
            Self::Closed => "links are not being served",
        })
    }
}

impl std::error::Error for Refusal {}

/// The host side of links: a connector over the host's endpoints, fed the
/// link channels the listener admitted.
pub struct LinkHost {
    connector: Connector,
    backends: Vec<Arc<HostBackend>>,
    devices: Arc<Devices>,
}

impl std::fmt::Debug for LinkHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LinkHost")
            .field("connector", &self.connector)
            .finish_non_exhaustive()
    }
}

impl LinkHost {
    /// Links to `secret`'s host over `endpoints`, by home name, measured as
    /// `tuning` says (the dialer leads each link's choices; this side
    /// measures what it sends and reports a throttle it catches). Must be
    /// made on the host runtime.
    #[must_use]
    pub fn new(
        secret: &quic::SecretKey,
        endpoints: &[(&str, quic::Endpoint)],
        tuning: &LinkTuning,
    ) -> Self {
        let backends: Vec<Arc<HostBackend>> = endpoints
            .iter()
            .map(|(name, endpoint)| {
                let (channels, accepted) = mpsc::unbounded_channel();
                Arc::new(HostBackend {
                    name: (*name).to_owned(),
                    endpoint: P2pEndpoint::new(endpoint.clone()),
                    channels,
                    accepted: switchy_async::sync::Mutex::new(accepted),
                })
            })
            .collect();
        let connector = Connector::new(
            ConnectorConfig {
                secret: connector_secret(secret),
                protocols: vec![SESSION_V2_ALPN.to_vec()],
                policy: tuning.apply(RoutePolicy::default()),
            },
            backends
                .iter()
                .map(|backend| Arc::clone(backend) as Arc<dyn Backend>)
                .collect(),
        );
        Self {
            connector,
            backends,
            devices: Arc::default(),
        }
    }

    /// Hand over a link channel the listener accepted on endpoint `home`,
    /// whose delegation proved `device` (which the listener checked is an
    /// active device). It joins its link, or starts one ([`Self::accept`]).
    /// `permit` is held as long as the channel lives.
    ///
    /// # Errors
    /// Refuses a channel whose client endpoint already speaks for another
    /// device, and any while links are not served.
    pub fn offer(
        &self,
        home: &str,
        connection: quic::Connection,
        device: quic::PublicKey,
        permit: impl Send + 'static,
    ) -> std::result::Result<(), Refusal> {
        let backend = self
            .backends
            .iter()
            .find(|backend| backend.name == home)
            .ok_or(Refusal::Closed)?;
        let peer = peer_id(&connection.remote_id());
        if !self.devices.enter(peer, device, home, &connection) {
            return Err(Refusal::OtherDevice);
        }
        let session = P2pSession::new(P2pConnection::new(connection.clone()));
        if backend
            .channels
            .send(Channel::Session(Box::new(session)))
            .is_err()
        {
            self.devices.leave(&peer, &connection);
            return Err(Refusal::Closed);
        }
        let devices = Arc::clone(&self.devices);
        drop(rt::spawn_named("remote-link-channel", async move {
            let _permit = permit;
            connection.closed().await;
            devices.leave(&peer, &connection);
        }));
        Ok(())
    }

    /// The next new link; `None` once links are no longer served.
    pub async fn accept(&self) -> Option<AcceptedLink> {
        loop {
            let link = self.connector.accept().await?;
            let Some(device) = self.devices.device(&link.peer()) else {
                // Its channels closed before it was taken.
                link.close(u64::from(close::DONE), b"no channel left");
                continue;
            };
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
        self.connector.report()
    }

    /// Close every link (the endpoints stay the listener's).
    pub async fn close(&self) {
        self.connector.close().await;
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
    fn new(link: Link, device: quic::PublicKey) -> Self {
        Self {
            link: HostLink::new(link),
            device,
        }
    }

    /// The streams the client opens, as they come, each with its kind:
    /// each a resumable stream, set up off the caller's task. Only the
    /// kinds in `limits` are taken, each at most its count at once (see
    /// [`stream_limits`]). The receiver ends when the link closes.
    #[must_use]
    pub fn streams(
        &self,
        limits: &[(StreamKind, usize)],
    ) -> mpsc::BoundedReceiver<(StreamKind, DuplexStream)> {
        let (streams, received) = mpsc::channel(4);
        let acceptor = Acceptor::new(
            self.link.changes.clone(),
            STREAM_RESUME_WINDOW,
            limits,
            Arc::clone(&self.link.ledger),
        );
        let link = self.link.link.clone();
        let pending = Arc::new(Semaphore::new(MAX_PENDING_CARRIERS));
        drop(rt::spawn_named("remote-link-streams", async move {
            loop {
                let Ok(permit) = Arc::clone(&pending).acquire_owned().await else {
                    return;
                };
                let Ok((route, send, recv)) = link.accept_bi_routed().await else {
                    return;
                };
                let carrier = Carrier {
                    route,
                    send: Box::pin(send),
                    recv: Box::pin(recv),
                };
                let (acceptor, streams) = (acceptor.clone(), streams.clone());
                drop(rt::spawn_named("remote-link-carrier", async move {
                    let _permit = permit;
                    match acceptor.accept(carrier).await {
                        Ok(Some(stream)) => {
                            let _ = streams.send(stream).await;
                        }
                        Ok(None) => {}
                        Err(error) => {
                            switchy_log::debug!(error = %error, "connections.link.carrier_refused");
                        }
                    }
                }));
            }
        }));
        received
    }
}

/// The endpoint of a dialed link's current route, as `direct`/`relay`.
#[must_use]
pub fn describe_link(report: &LinkReport) -> Vec<String> {
    report
        .routes
        .iter()
        .map(|route| {
            let link_route = &route.route;
            let mut line = format!(
                "{} {} {}{}",
                link_route.backend,
                if link_route.route.kind.is_relayed() {
                    "relay"
                } else {
                    "direct"
                },
                link_route.route.remote,
                link_route
                    .route
                    .rtt
                    .map_or_else(String::new, |rtt| format!(" rtt {}ms", rtt.as_millis()))
            );
            if link_route.current {
                line.push_str(" (current)");
            }
            if link_route.draining {
                line.push_str(" (draining)");
            }
            if link_route.throttled {
                line.push_str(" (throttled)");
            }
            line
        })
        .collect()
}

/// Bind `home`'s endpoint for a connecting process (`secret`, accepting
/// nothing), on `bind_ip` with any port when given.
///
/// # Errors
/// Fails when the endpoint cannot be bound.
pub async fn bind_home(
    secret: &quic::SecretKey,
    home: &Home,
    bind_ip: Option<std::net::IpAddr>,
) -> Result<quic::Endpoint> {
    let config = quic::EndpointConfig {
        relay: home.relay.clone(),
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
