//! The host listener. Session connections from active devices hand each
//! bidirectional stream straight to the server (B1 `StreamIngressHandle`)
//! with one revocable binding per connection; anything else is closed before
//! any bmux bytes are read. The device is the connection's endpoint key on
//! `bmux/session/1`, and the key vouching for it on `bmux/session/2` (see
//! [`super::delegation`]). `bmux/pair/1` is served only while a pairing
//! session is open. `bmux/forward/1` is served when the host can resolve
//! forward targets: its streams go to the resolver's targets, not to the
//! server (see [`bmux_remote_transport::transport::forward`]).
//!
//! With links, the host listens on one
//! endpoint per home of its relay policy, all with the host key, and every
//! endpoint also accepts the link ALPN
//! ([`bmux_remote_transport::transport::links::alpn`]). Each link channel is
//! admitted like a `bmux/session/2` connection (the delegation, an active
//! device, a connection slot) before it joins its link; a link's streams are
//! resumable streams, so a session survives the client's link moving
//! between routes. Each is dispatched by its kind: a session stream goes to
//! the server as one client, and a forward stream (when the host resolves
//! forward targets) to its target, answered exactly as on `bmux/forward/1`
//! (the same resolver, for the device the link was admitted for, within the
//! same limit of forwarded streams). Revoking a device closes its links as
//! it closes its connections, and ends every stream on them.
use super::{
    FORWARD_ALPN, PAIR_ALPN, PathInfo, SESSION_ALPN, SESSION_V2_ALPN, close, delegation, path_of,
    paths_of,
};
use crate::audit::{Event as AuditEvent, Kind as AuditKind, RefusalLimiter};
use crate::pairing::protocol::{self, DeviceMessage, HostMessage, Refusal};
use crate::pairing::{Decision, Sessions};
use crate::trust::{DeviceState, TrustChange, TrustStore};
use bmux_error::Result;
use bmux_plugin::stream_admission::{
    IngressPort, StreamAdmissionBinding, StreamIngressError, StreamRevocation,
};
use bmux_plugin_sdk::rt::{self, quic};
use bmux_remote_transport::transport::forward;
use bmux_remote_transport::transport::links;
use bmux_remote_transport::transport::links::StreamKind;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use switchy_async::sync::{Semaphore, broadcast, watch};
use switchy_uuid::Uuid;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Live session connections, every device together.
const MAX_CONNECTIONS: usize = 64;
/// QUIC handshakes in flight: the only work an unpaired peer can cause. They
/// are bounded apart from live sessions, so stalled handshakes never take a
/// paired device's slot. When every slot is taken, a new handshake evicts the
/// oldest one that has stalled (see [`STALLED_AFTER`]) rather than being
/// refused, so peers that open handshakes and never finish them cannot keep
/// everyone else out.
const MAX_HANDSHAKES: usize = 64;
/// Handshakes in flight from one source (an IP address, an IPv6 /64, or a
/// relayed peer's endpoint id), so one peer cannot hold every handshake slot.
const MAX_HANDSHAKES_PER_SOURCE: usize = 4;
/// Handshakes in flight through relays, every relayed source together: a
/// relayed source is an endpoint id its peer picks freely, so relayed peers
/// share at most this much of the table and never crowd out direct ones.
const MAX_RELAYED_HANDSHAKES: usize = MAX_HANDSHAKES * 3 / 4;
/// A handshake this old is stalled: a new one may evict it when slots run
/// out. Younger ones are never evicted, so a flood cannot cut every
/// handshake short.
const STALLED_AFTER: Duration = Duration::from_secs(1);
const MAX_PAIRING_CONNECTIONS: usize = 8;
/// Bidirectional streams a peer may have open on one connection. Each is one
/// server client; an attach uses three. Enforced by QUIC flow control, so a
/// client opening more waits instead of failing.
const MAX_STREAMS_PER_CONNECTION: u32 = 32;
// A link's stream limits are sized to the credit each of its routes gets.
const _: () = assert!(
    MAX_STREAMS_PER_CONNECTION as usize + 1 == links::ROUTE_STREAM_CREDIT,
    "links::ROUTE_STREAM_CREDIT must be the host's per-connection credit"
);
/// Remote streams served at once, every device together. The server's
/// connection limit is shared with local clients, so remote streams never
/// take all of it: past this, a new remote stream is reset.
pub const MAX_REMOTE_STREAMS: usize = 40;
/// Forwarded streams joined at once, every device together. Each holds a
/// socket to its target; browsers open several per page.
pub const MAX_FORWARD_STREAMS: usize = 256;
/// Bytes a peer may have unread in flight to the host on one connection.
const RECEIVE_WINDOW: u32 = 8 * 1024 * 1024;

/// The host's QUIC limits: no unidirectional streams (bmux uses none), a
/// bounded number of bidirectional ones, and a bounded receive window, so a
/// peer (paired or, during a pairing window, not) cannot make the host buffer
/// without bound.
const fn host_transport() -> quic::TransportLimits {
    quic::TransportLimits {
        max_idle_timeout: None,
        // One more for the `bmux/session/2` delegation stream: QUIC announces
        // its freed slot only once more streams have closed (an eighth of the
        // limit), so without it the delegation would hold one of the 32.
        max_concurrent_bidi_streams: Some(MAX_STREAMS_PER_CONNECTION + 1),
        max_concurrent_uni_streams: Some(0),
        receive_window: Some(RECEIVE_WINDOW),
    }
}

#[derive(Debug)]
pub struct BindFailure(pub bmux_error::Error);

impl std::fmt::Display for BindFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("remote listener bind failed")
    }
}

impl std::error::Error for BindFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// What the listener needs from the host.
#[derive(Clone)]
pub struct ListenerContext {
    pub trust: Arc<TrustStore>,
    pub sessions: Arc<Sessions>,
    pub ingress: IngressPort,
    /// The host key; pairing transcripts bind it.
    pub host_key: quic::PublicKey,
    /// The host key's secret, for the links' connector.
    pub host_secret: quic::SecretKey,
    /// Bounds refusals written to the audit log.
    pub refusals: Arc<RefusalLimiter>,
    /// What forward targets mean on this host; `bmux/forward/1` is offered
    /// only when set.
    pub forward: Option<Arc<dyn forward::Resolver>>,
    /// How quickly the host's links measure their routes.
    pub link_tuning: links::RoutePolicyOverrides,
}

/// Append `event` to the audit log off the runtime workers (a redb commit).
fn audit(trust: &Arc<TrustStore>, event: AuditEvent) {
    let trust = Arc::clone(trust);
    drop(rt::spawn_blocking_named("remote-audit", move || {
        trust.record(&event);
    }));
}

/// What carries a live device's streams.
#[derive(Clone)]
enum Carried {
    /// One plain QUIC connection.
    Connection(quic::Connection),
    /// A link, over any of the host's endpoints, with the host's links (for
    /// the connection under its current route) and the link's streams.
    Link(links::Link, Arc<links::LinkHost>),
}

impl Carried {
    fn close(&self, code: u32, reason: &[u8]) {
        match self {
            Self::Connection(connection) => connection.close(code, reason),
            Self::Link(link, ..) => link.close(u64::from(code), reason),
        }
    }

    fn path(&self) -> (&'static str, Option<Duration>) {
        match self {
            Self::Connection(connection) => path_of(connection),
            Self::Link(link, ..) => links::path_of(link),
        }
    }

    /// Every path, the selected one first: a connection's paths, or each
    /// route of a link (its current route selected).
    fn paths(&self) -> Vec<PathInfo> {
        match self {
            Self::Connection(connection) => paths_of(connection),
            Self::Link(link, ..) => {
                let mut paths: Vec<PathInfo> = link
                    .routes()
                    .into_iter()
                    .map(|route| PathInfo {
                        kind: if route.route.kind.is_relayed() {
                            "relay"
                        } else {
                            "direct"
                        },
                        remote: route.route.remote,
                        rtt: route.route.rtt.unwrap_or_default(),
                        selected: route.current,
                    })
                    .collect();
                paths.sort_by_key(|path| (!path.selected, path.rtt));
                paths
            }
        }
    }

    fn observation(&self) -> quic::Observation {
        match self {
            Self::Connection(connection) => connection.observation(),
            // The connection under its current route; the link's own
            // record is its report (`link_report`).
            Self::Link(link, link_host) => link_host
                .current_connection(link)
                .map(|connection| connection.observation())
                .unwrap_or_default(),
        }
    }

    /// A link's report (its routes and their scores, switches, throttling,
    /// traffic, recent events, and its streams by kind), as JSON; `None`
    /// for a plain connection.
    fn link_report(&self) -> Option<serde_json::Value> {
        match self {
            Self::Connection(_) => None,
            Self::Link(link, _) => Some(links::report_json(&link.report())),
        }
    }
}

struct LiveConnection {
    device_key: String,
    device_name: String,
    carried: Carried,
    revocation: StreamRevocation,
    since: Instant,
}

/// The ALPNs a host accepts: links when served, the session ones, newest
/// first, then forwarding when the host resolves targets and pairing while
/// a session is open.
fn alpns(links: bool, forwarding: bool, pairing: bool) -> Vec<Vec<u8>> {
    let mut alpns = Vec::new();
    if links {
        alpns.push(links::alpn());
    }
    alpns.extend([SESSION_V2_ALPN.to_vec(), SESSION_ALPN.to_vec()]);
    if forwarding {
        alpns.push(FORWARD_ALPN.to_vec());
    }
    if pairing {
        alpns.push(PAIR_ALPN.to_vec());
    }
    alpns
}

/// Live session connections by connection id.
#[derive(Default)]
pub struct LiveRegistry {
    connections: Mutex<HashMap<Uuid, LiveConnection>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveSummary {
    pub device_key: String,
    pub device_name: String,
    pub path: &'static str,
    pub rtt: Option<Duration>,
    pub connected_secs: u64,
    pub paths: Vec<PathInfo>,
    /// How the connection reached this host and its paths since.
    pub observation: quic::Observation,
    /// For a link: `switchy_connect`'s report of it, as JSON.
    pub link: Option<serde_json::Value>,
}

impl LiveRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, LiveConnection>> {
        self.connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// End every live connection of `device_key` now.
    pub fn revoke_device(&self, device_key: &str, code: u32, reason: &'static [u8]) -> usize {
        let mut connections = self.lock();
        let ids: Vec<_> = connections
            .iter()
            .filter(|(_, live)| live.device_key == device_key)
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            if let Some(live) = connections.remove(id) {
                live.revocation.revoke();
                live.carried.close(code, reason);
            }
        }
        ids.len()
    }

    /// End every live connection whose device is no longer active.
    pub fn revalidate(&self, trust: &TrustStore) {
        let keys: Vec<_> = self
            .lock()
            .values()
            .map(|live| live.device_key.clone())
            .collect();
        for key in keys {
            if trust.active_principal(&key).is_none() {
                self.revoke_device(&key, close::REVOKED, b"device revoked");
            }
        }
    }

    fn revoke_all(&self, code: u32, reason: &'static [u8]) {
        for (_, live) in self.lock().drain() {
            live.revocation.revoke();
            live.carried.close(code, reason);
        }
    }

    pub fn summaries(&self) -> Vec<LiveSummary> {
        let mut summaries: Vec<_> = self
            .lock()
            .values()
            .map(|live| {
                let (path, rtt) = live.carried.path();
                LiveSummary {
                    device_key: live.device_key.clone(),
                    device_name: live.device_name.clone(),
                    path,
                    rtt,
                    connected_secs: live.since.elapsed().as_secs(),
                    paths: live.carried.paths(),
                    observation: live.carried.observation(),
                    link: live.carried.link_report(),
                }
            })
            .collect();
        summaries.sort_by(|a, b| a.device_name.cmp(&b.device_name));
        summaries
    }
}

pub struct Listener {
    /// Every endpoint by home name, the primary first.
    endpoints: Vec<(&'static str, quic::Endpoint)>,
    forwarding: bool,
    links: bool,
    live: Arc<LiveRegistry>,
    link_host: Option<Arc<links::LinkHost>>,
    stop: watch::Sender<bool>,
    tasks: Option<rt::JoinHandle<()>>,
}

impl Listener {
    /// Bind every endpoint of `configs` (home name and configuration, the
    /// primary first; each carries the host key) and start accepting.
    /// `links` serves links on all of them.
    pub async fn start(
        configs: Vec<(&'static str, quic::EndpointConfig)>,
        context: ListenerContext,
        links: bool,
    ) -> Result<Self> {
        let forwarding = context.forward.is_some();
        let mut endpoints = Vec::with_capacity(configs.len());
        for (home, config) in configs {
            let config = quic::EndpointConfig {
                alpns: alpns(links, forwarding, false),
                transport: host_transport(),
                ..config
            };
            let endpoint = match quic::Endpoint::bind(&config).await {
                Ok(endpoint) => endpoint,
                Err(error) => {
                    for (_, bound) in &endpoints {
                        let bound: &quic::Endpoint = bound;
                        bound.close().await;
                    }
                    return Err(BindFailure(bmux_error::Error::new(error)).into());
                }
            };
            endpoints.push((home, endpoint));
        }
        bmux_error::ensure!(!endpoints.is_empty(), "no endpoint to host on");
        let link_host = links.then(|| {
            let named: Vec<(&str, quic::Endpoint)> = endpoints
                .iter()
                .map(|(home, endpoint)| (*home, endpoint.clone()))
                .collect();
            Arc::new(links::LinkHost::new(
                &context.host_secret,
                &named,
                &context.link_tuning,
                forwarding,
            ))
        });
        let live = Arc::new(LiveRegistry::default());
        let (stop, stopped) = watch::channel(false);
        // On the host runtime, in the activation scope when started from it.
        let tasks = rt::spawn_named(
            "remote-listener",
            run(
                endpoints.clone(),
                context,
                Arc::clone(&live),
                link_host.clone(),
                stopped,
            ),
        );
        Ok(Self {
            endpoints,
            forwarding,
            links,
            live,
            link_host,
            stop,
            tasks: Some(tasks),
        })
    }

    /// The primary endpoint (the one old clients and pairing links name).
    pub fn endpoint(&self) -> &quic::Endpoint {
        &self.endpoints[0].1
    }

    /// Every endpoint, the primary first (one per home with links).
    pub fn endpoints(&self) -> Vec<quic::Endpoint> {
        self.endpoints
            .iter()
            .map(|(_, endpoint)| endpoint.clone())
            .collect()
    }

    pub fn live(&self) -> &LiveRegistry {
        &self.live
    }

    /// `switchy_connect`'s report of the host's links (every endpoint as a
    /// backend, each link with its routes, counters), as JSON; `None` when
    /// links are not served.
    pub fn links_report(&self) -> Option<serde_json::Value> {
        if let Some(link_host) = &self.link_host {
            return serde_json::to_value(link_host.report()).ok();
        }
        None
    }

    /// Accept `bmux/pair/1` only while a pairing session is open.
    pub fn set_pairing(&self, open: bool) {
        for (_, endpoint) in &self.endpoints {
            if let Err(error) = endpoint.set_alpns(alpns(self.links, self.forwarding, open)) {
                switchy_log::warn!(error = %error, "connections.listener.alpns_failed");
            }
        }
    }

    /// Close every connection and link, and the endpoints.
    pub async fn stop(&mut self) {
        self.stop.send_replace(true);
        self.live
            .revoke_all(close::STOPPING, b"remote access stopped");
        if let Some(tasks) = self.tasks.take() {
            let _ = tasks.await;
        }
        if let Some(link_host) = &self.link_host {
            link_host.close().await;
        }
        for (_, endpoint) in &self.endpoints {
            endpoint.close().await;
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        self.live
            .revoke_all(close::STOPPING, b"remote access stopped");
        if let Some(tasks) = self.tasks.take() {
            tasks.abort();
        }
    }
}

/// Where a handshake comes from, for the per-source bound.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Source {
    /// An IPv4 address, or an IPv6 address's /64 (one host's usual share).
    Ip(std::net::IpAddr),
    Relayed([u8; 32]),
    Other,
}

impl Source {
    fn of(incoming: &quic::Incoming) -> Self {
        match incoming.remote_addr() {
            quic::IncomingAddr::Ip { addr } => Self::ip(addr.ip()),
            quic::IncomingAddr::Relay { endpoint_id } => Self::Relayed(*endpoint_id),
            quic::IncomingAddr::Other => Self::Other,
        }
    }

    /// `ip` as a source: an IPv4 address (IPv4-mapped IPv6 included) as
    /// itself, any other IPv6 address by its /64.
    fn ip(ip: std::net::IpAddr) -> Self {
        match ip {
            std::net::IpAddr::V4(v4) => Self::Ip(v4.into()),
            std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or_else(
                || {
                    let prefix = u128::from(v6) & !u128::from(u64::MAX);
                    Self::Ip(std::net::Ipv6Addr::from(prefix).into())
                },
                |v4| Self::Ip(v4.into()),
            ),
        }
    }

    const fn relayed(&self) -> bool {
        matches!(self, Self::Relayed(_))
    }

    /// The source as text, for bounds kept elsewhere (failed pairing proofs).
    fn label(&self) -> String {
        match self {
            Self::Ip(ip) => ip.to_string(),
            Self::Relayed(id) => format!("relayed:{}", data_hex(id)),
            Self::Other => "other".to_owned(),
        }
    }
}

fn data_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// One handshake in flight.
struct InFlight {
    id: u64,
    source: Source,
    started: Instant,
    evicted: Arc<switchy_async::sync::Notify>,
}

/// Handshakes in flight, oldest first.
#[derive(Default)]
struct Handshakes {
    table: Mutex<HandshakeTable>,
}

#[derive(Default)]
struct HandshakeTable {
    next_id: u64,
    in_flight: Vec<InFlight>,
}

/// One admitted handshake; dropping it frees its slot.
struct HandshakeSlot {
    handshakes: Arc<Handshakes>,
    id: u64,
    source: Source,
    evicted: Arc<switchy_async::sync::Notify>,
}

impl HandshakeSlot {
    /// Run one step of the handshake, unless a newer handshake evicts this
    /// one first (`None`).
    async fn step<T>(&self, step: impl std::future::Future<Output = T>) -> Option<T> {
        switchy_async::select! {
            output = step => Some(output),
            () = self.evicted.notified() => None,
        }
    }
}

impl Handshakes {
    fn lock(&self) -> std::sync::MutexGuard<'_, HandshakeTable> {
        self.table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A slot for a handshake from `source`, evicting the oldest stalled
    /// handshake when the table (or the relayed share of it, for a relayed
    /// source) is full. `None` when `source` already has its share in
    /// flight, or every handshake that would make room is still young.
    fn admit(self: &Arc<Self>, source: Source) -> Option<HandshakeSlot> {
        self.admit_at(source, Instant::now())
    }

    fn admit_at(self: &Arc<Self>, source: Source, now: Instant) -> Option<HandshakeSlot> {
        let mut table = self.lock();
        let from_source = table
            .in_flight
            .iter()
            .filter(|entry| entry.source == source)
            .count();
        if from_source >= MAX_HANDSHAKES_PER_SOURCE {
            return None;
        }
        let relayed = table
            .in_flight
            .iter()
            .filter(|entry| entry.source.relayed())
            .count();
        // What a new handshake may displace: a relayed one over the relayed
        // share displaces only relayed ones.
        let room = if source.relayed() && relayed >= MAX_RELAYED_HANDSHAKES {
            Some(true)
        } else if table.in_flight.len() >= MAX_HANDSHAKES {
            Some(false)
        } else {
            None
        };
        if let Some(relayed_only) = room {
            // Oldest first: the first match is the oldest.
            let index = table.in_flight.iter().position(|entry| {
                (!relayed_only || entry.source.relayed())
                    && now.saturating_duration_since(entry.started) >= STALLED_AFTER
            })?;
            let evicted = table.in_flight.remove(index);
            evicted.evicted.notify_one();
        }
        let id = table.next_id;
        table.next_id += 1;
        let evicted = Arc::new(switchy_async::sync::Notify::new());
        table.in_flight.push(InFlight {
            id,
            source: source.clone(),
            started: now,
            evicted: Arc::clone(&evicted),
        });
        drop(table);
        Some(HandshakeSlot {
            handshakes: Arc::clone(self),
            id,
            source,
            evicted,
        })
    }
}

impl Drop for HandshakeSlot {
    fn drop(&mut self) {
        self.handshakes
            .lock()
            .in_flight
            .retain(|entry| entry.id != self.id);
    }
}

/// Limits shared by every connection of one listener.
#[derive(Clone)]
struct Limits {
    pairing: Arc<Semaphore>,
    /// Live connections, session and forward together.
    sessions: Arc<Semaphore>,
    streams: Arc<Semaphore>,
    forwards: forward::Forwarding,
}

/// What every endpoint's accept loop shares.
#[derive(Clone)]
struct Shared {
    context: ListenerContext,
    live: Arc<LiveRegistry>,
    limits: Limits,
    handshakes: Arc<Handshakes>,
    /// Connection tasks, live and handshaking together: accepting waits
    /// for a slot, so a full listener leaves incoming connections queued in
    /// QUIC.
    slots: Arc<Semaphore>,
    connections: Arc<Mutex<Vec<rt::JoinHandle<()>>>>,
    link_host: Option<Arc<links::LinkHost>>,
    stopped: watch::Receiver<bool>,
}

async fn run(
    endpoints: Vec<(&'static str, quic::Endpoint)>,
    context: ListenerContext,
    live: Arc<LiveRegistry>,
    link_host: Option<Arc<links::LinkHost>>,
    mut stopped: watch::Receiver<bool>,
) {
    let mut changes = context.trust.subscribe();
    let shared = Shared {
        context: context.clone(),
        live: Arc::clone(&live),
        limits: Limits {
            pairing: Arc::new(Semaphore::new(MAX_PAIRING_CONNECTIONS)),
            sessions: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            streams: Arc::new(Semaphore::new(MAX_REMOTE_STREAMS)),
            forwards: forward::forwarding(MAX_FORWARD_STREAMS),
        },
        handshakes: Arc::new(Handshakes::default()),
        slots: Arc::new(Semaphore::new(MAX_CONNECTIONS + MAX_HANDSHAKES)),
        connections: Arc::default(),
        link_host: link_host.clone(),
        stopped: stopped.clone(),
    };
    let mut loops: Vec<rt::JoinHandle<()>> = endpoints
        .into_iter()
        .map(|(home, endpoint)| {
            rt::spawn_named(
                "remote-listener-accept",
                accept_loop(home, endpoint, shared.clone()),
            )
        })
        .collect();
    if let Some(link_host) = link_host {
        loops.push(rt::spawn_named(
            "remote-listener-links",
            serve_links(link_host, shared.clone()),
        ));
    }
    loop {
        switchy_async::select! {
            _ = stopped.changed() => break,
            change = changes.recv() => match change {
                Ok(TrustChange::Revoked { key }) => {
                    live.revoke_device(&key, close::REVOKED, b"device revoked");
                }
                // A role change applies to every later request through the
                // authorizer; the connection keeps running.
                Ok(TrustChange::RoleChanged { .. } | TrustChange::Activated { .. }) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    live.revalidate(&context.trust);
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
        }
    }
    for task in &loops {
        task.abort();
    }
    for task in loops {
        let _ = task.await;
    }
    let connections: Vec<_> = shared
        .connections
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain(..)
        .collect();
    for task in &connections {
        task.abort();
    }
    for task in connections {
        let _ = task.await;
    }
}

/// Accept `endpoint`'s connections (home `home`) until it closes.
// The connection slot permit is held across loop turns by design: it is
// taken before accepting and handed to the accepted connection's task.
#[allow(clippy::significant_drop_tightening)]
async fn accept_loop(home: &'static str, endpoint: quic::Endpoint, shared: Shared) {
    loop {
        let Ok(held) = Arc::clone(&shared.slots).acquire_owned().await else {
            return;
        };
        let Ok(Some(incoming)) = endpoint.accept().await else {
            return;
        };
        // Refusing costs one packet; a stalled handshake would hold a slot.
        let Some(handshake) = shared.handshakes.admit(Source::of(&incoming)) else {
            incoming.refuse();
            continue;
        };
        let shared_for_task = shared.clone();
        let mut connections = shared
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        connections.retain(|task| !task.is_finished());
        connections.push(rt::spawn_named("remote-connection", async move {
            let _ = accept(incoming, handshake, home, shared_for_task).await;
            drop(held);
        }));
    }
}

async fn accept(
    incoming: quic::Incoming,
    handshake: HandshakeSlot,
    home: &'static str,
    shared: Shared,
) -> Result<()> {
    let Shared {
        context,
        live,
        limits,
        stopped,
        ..
    } = &shared;
    let (context, live, limits, stopped) = (context, live, limits, stopped.clone());
    let source = handshake.source.label();
    let connection = handshake
        .step(rt::time::timeout(HANDSHAKE_TIMEOUT, incoming.accept()))
        .await
        .ok_or_else(|| bmux_error::err!("stalled handshake evicted"))?
        .map_err(|_| bmux_error::err!("handshake timed out"))??;
    let alpn = connection.alpn().to_vec();
    if alpn == links::alpn()
        && let Some(link_host) = &shared.link_host
    {
        admit_link_channel(connection, handshake, home, link_host, context, limits).await;
        return Ok(());
    }
    if alpn == SESSION_ALPN || alpn == SESSION_V2_ALPN {
        // The delegation is part of the handshake: an unproven peer holds a
        // handshake slot while it is read, never a live session's.
        let admission = if alpn == SESSION_V2_ALPN {
            let Some((device, answer)) =
                vouched(&handshake, &connection, context, Vouched::Session).await
            else {
                return Ok(());
            };
            (device, Some(answer))
        } else {
            (connection.remote_id(), None)
        };
        drop(handshake);
        let Ok(_slot) = limits.sessions.try_acquire() else {
            connection.close(close::BUSY, b"too many connections");
            return Ok(());
        };
        serve_session(
            connection,
            admission,
            context,
            live,
            &limits.streams,
            stopped,
        )
        .await;
    } else if alpn == FORWARD_ALPN
        && let Some(resolver) = context.forward.clone()
    {
        // Admitted like `bmux/session/2`: the device vouches for this
        // connection's endpoint key, read while a handshake slot is held.
        let Some(admission) = vouched(&handshake, &connection, context, Vouched::Forward).await
        else {
            return Ok(());
        };
        drop(handshake);
        let Ok(_slot) = limits.sessions.try_acquire() else {
            connection.close(close::BUSY, b"too many connections");
            return Ok(());
        };
        serve_forward(
            connection,
            admission,
            context,
            resolver,
            live,
            &limits.forwards,
            stopped,
        )
        .await;
    } else if alpn == PAIR_ALPN {
        drop(handshake);
        let Ok(_slot) = limits.pairing.try_acquire() else {
            connection.close(close::NO_PAIRING, b"too many pairing connections");
            return Ok(());
        };
        if !context.sessions.is_open() {
            connection.close(close::NO_PAIRING, b"no pairing session");
            return Ok(());
        }
        let result = serve_pairing(&connection, context, &source).await;
        connection.close(close::DONE, b"pairing done");
        result?;
    } else {
        drop(handshake);
        connection.close(close::NOT_PAIRED, b"unsupported protocol");
    }
    Ok(())
}

/// What a delegation is read for, for the log.
#[derive(Clone, Copy)]
enum Vouched {
    Session,
    Forward,
    Link,
}

/// Read the delegation on `connection` while `handshake` holds its slot: the
/// device vouching for the connection and where to tell it it was admitted.
/// `None` once the connection is closed: the delegation was invalid, or a
/// newer handshake evicted this stalled one.
async fn vouched(
    handshake: &HandshakeSlot,
    connection: &quic::Connection,
    context: &ListenerContext,
    kind: Vouched,
) -> Option<(quic::PublicKey, quic::SendStream)> {
    let Some(received) = handshake
        .step(delegation::receive(connection, &context.host_key))
        .await
    else {
        connection.close(close::BUSY, b"handshake evicted");
        return None;
    };
    match received {
        Ok(admission) => Some(admission),
        Err(error) => {
            let error = format!("{error:#}");
            match kind {
                Vouched::Session => {
                    switchy_log::debug!(%error, "connections.session.delegation_refused");
                }
                Vouched::Forward => {
                    switchy_log::debug!(%error, "connections.forward.delegation_refused");
                }
                Vouched::Link => switchy_log::debug!(%error, "connections.link.delegation_refused"),
            }
            connection.close(close::NOT_PAIRED, b"invalid session delegation");
            None
        }
    }
}

/// Close the connection of a key that is not an active device. A revoked
/// device learns that it was revoked (it knows its own key); any other key is
/// simply not paired.
fn refuse(connection: &quic::Connection, context: &ListenerContext, device_key: &str) {
    let (code, reason) = refusal(context, device_key);
    connection.close(code, reason);
}

/// How to refuse a key that is not an active device (the close code and
/// reason), with the refusal audited.
fn refusal(context: &ListenerContext, device_key: &str) -> (u32, &'static [u8]) {
    let known = context.trust.get(device_key);
    let revoked = known
        .as_ref()
        .is_some_and(|device| device.state == DeviceState::Revoked);
    if context.refusals.admit() {
        let event = known.as_ref().map_or_else(
            || AuditEvent::new(AuditKind::Refused).key(device_key),
            |device| AuditEvent::new(AuditKind::Refused).device(device),
        );
        audit(
            &context.trust,
            event.detail(if revoked {
                "revoked device"
            } else if known.is_some() {
                "device not active"
            } else {
                "unknown device"
            }),
        );
    }
    if revoked {
        (close::REVOKED, b"device revoked")
    } else {
        (close::NOT_PAIRED, b"device not paired")
    }
}

/// Admit one link channel the way a `bmux/session/2` connection is admitted
/// (its delegation read while a handshake slot is held, an active device, a
/// connection slot), then hand it to its link.
async fn admit_link_channel(
    connection: quic::Connection,
    handshake: HandshakeSlot,
    home: &'static str,
    link_host: &links::LinkHost,
    context: &ListenerContext,
    limits: &Limits,
) {
    let Some((device, answer)) = vouched(&handshake, &connection, context, Vouched::Link).await
    else {
        return;
    };
    drop(handshake);
    let device_key = device.to_string();
    // The only check before the link's own bytes: the key that signed for
    // this channel is an active device.
    if context.trust.active_principal(&device_key).is_none() {
        refuse(&connection, context, &device_key);
        return;
    }
    // Each channel holds a connection slot while it lives.
    let Ok(slot) = Arc::clone(&limits.sessions).try_acquire_owned() else {
        connection.close(close::BUSY, b"too many connections");
        return;
    };
    delegation::admit(answer).await;
    if let Err(refusal) = link_host.offer(home, connection.clone(), device, slot) {
        switchy_log::debug!(error = %refusal, "connections.link.channel_refused");
        let links::Refusal::Closed = refusal;
        connection.close(close::STOPPING, b"link refused");
    }
}

/// Serve every link clients open, each in its own task.
async fn serve_links(link_host: Arc<links::LinkHost>, shared: Shared) {
    while let Some(accepted) = link_host.accept().await {
        let shared_for_task = shared.clone();
        let mut connections = shared
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        connections.retain(|task| !task.is_finished());
        connections.push(rt::spawn_named(
            "remote-link",
            serve_link(accepted, shared_for_task),
        ));
    }
}

/// How a link answers its forward streams: the device's resolver, and the
/// host's limit of forwarded streams.
struct LinkForwards {
    resolve: forward::Resolve,
    streams: forward::Forwarding,
}

/// Serve each stream of `accepted` by its kind until the link closes, the
/// binding is revoked, or hosting stops: a session stream goes to the server
/// as one client, a forward stream to its target (taken only with
/// `forwards`). Every forward still joined then ends.
async fn serve_link_streams(
    accepted: &links::AcceptedLink,
    binding: &bmux_plugin::stream_admission::AdmissionBinding,
    remote_streams: &Arc<Semaphore>,
    forwards: Option<LinkForwards>,
    stopped: &mut watch::Receiver<bool>,
    changes: &mut broadcast::Receiver<TrustChange>,
    device_key: &str,
) {
    let mut streams = accepted.streams(forwards.is_some());
    let mut forwarding: Vec<rt::JoinHandle<()>> = Vec::new();
    loop {
        switchy_async::select! {
            _ = stopped.changed() => break,
            () = binding.revoked() => break,
            // Forwards joined under the old role end; the link stays, and
            // every later forward is resolved for the new role.
            () = role_changed(changes, device_key) => {
                for task in std::mem::take(&mut forwarding) {
                    task.abort();
                }
            }
            stream = streams.recv() => {
                let Some((kind, stream)) = stream else { break };
                if kind == StreamKind::Forward {
                    // The acceptor takes forwards only when there are some.
                    let Some(forwards) = &forwards else { continue };
                    forwarding.retain(|task| !task.is_finished());
                    let (resolve, streams) =
                        (Arc::clone(&forwards.resolve), forwards.streams.clone());
                    forwarding.push(rt::spawn_named("remote-link-forward", async move {
                        forward::serve_on(stream, resolve, &streams).await;
                    }));
                    continue;
                }
                let Ok(permit) = Arc::clone(remote_streams).try_acquire_owned() else {
                    // Too many remote streams: refuse this one (it ends), keep the link.
                    drop(stream);
                    continue;
                };
                // A dynamic plugin hands its in-process stream over through a
                // host pipe; bundled, the stream itself crosses.
                let stream = match rt::io::hand_off_local(stream).await {
                    Ok(stream) => stream,
                    Err(error) => {
                        // Hosting probed for pipes, so this is a scope
                        // closing or a host runtime that lost them.
                        switchy_log::warn!(
                            %error,
                            "connections.link.stream_hand_off_failed: the host runtime did not take the stream (does it predate stream hand-off pipes?)"
                        );
                        continue;
                    }
                };
                // While the server holds data back for the client (it paces
                // itself by what the client applied), the link measures its
                // route as under demand, so a throttled route is still caught.
                let hold_back = accepted.link.link().hold_back();
                let reporter: bmux_ipc::transport::HoldBackReporter =
                    Arc::new(move |held| hold_back.set(held));
                // The permit is held until the server releases the stream.
                match binding.admit_reporting(stream, permit, Some(reporter)).await {
                    // A full server refuses this stream (it is dropped); others go on.
                    Ok(()) | Err(StreamIngressError::AtCapacity) => {}
                    Err(StreamIngressError::Revoked | StreamIngressError::Unavailable) => break,
                }
            }
        }
    }
    // The link is done (or its device revoked): so is every forward on it.
    for task in forwarding {
        task.abort();
    }
}

/// Note `device_key`'s connection as `principal` off the runtime workers (a
/// redb commit).
fn touch(context: &ListenerContext, device_key: &str, principal: Uuid) {
    let trust = Arc::clone(&context.trust);
    let key = device_key.to_owned();
    drop(rt::spawn_blocking_named("remote-device-touch", move || {
        trust.touch(&key, principal);
    }));
}

/// Wait until `device_key`'s role changes, or changes may have been missed.
/// Never returns once the trust store is gone.
async fn role_changed(changes: &mut broadcast::Receiver<TrustChange>, device_key: &str) {
    loop {
        match changes.recv().await {
            Ok(TrustChange::RoleChanged { key }) if key == device_key => return,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => return,
            Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
        }
    }
}

/// How `device_key`'s forwards are answered, on a link or a `bmux/forward/1`
/// connection alike: the device is read from the trust store for each
/// stream, so a demoted device's later forwards get its new role, and one
/// revoked or paired again since `principal` was admitted gets none.
fn device_forwards(
    context: &ListenerContext,
    device_key: &str,
    principal: Uuid,
    resolver: Arc<dyn forward::Resolver>,
) -> forward::Resolve {
    forward::live_device_resolve(
        Arc::clone(&context.trust),
        device_key.to_owned(),
        principal,
        resolver,
    )
}

/// Serve a link from an admitted device: each resumable stream goes to the
/// server as one client, or to its forward target, until the link closes,
/// the device is revoked, or hosting stops.
async fn serve_link(accepted: links::AcceptedLink, shared: Shared) {
    let Shared {
        context,
        live,
        limits,
        mut stopped,
        link_host,
        ..
    } = shared;
    let Some(link_host) = link_host else {
        return;
    };
    let link = accepted.link.link().clone();
    let device_key = accepted.device.to_string();
    let Some(principal) = context.trust.active_principal(&device_key) else {
        let (code, reason) = refusal(&context, &device_key);
        link.close(u64::from(code), reason);
        return;
    };
    let connection_id = Uuid::new_v4();
    let Ok(binding) = context.ingress.bind(principal, connection_id).await else {
        link.close(u64::from(close::STOPPING), b"server unavailable");
        return;
    };
    let revocation = binding.revocation();
    let device = context.trust.get(&device_key);
    let device_name = device
        .as_ref()
        .map(|device| device.name.clone())
        .unwrap_or_default();
    let since = Instant::now();
    // Subscribed before any forward is joined, so a role change ends every
    // forward joined under the old role.
    let mut changes = context.trust.subscribe();
    let audited = |kind: AuditKind| {
        device.as_ref().map_or_else(
            || AuditEvent::new(kind).key(&device_key),
            |device| AuditEvent::new(kind).device(device),
        )
    };
    let (path, rtt) = links::path_of(&link);
    audit(
        &context.trust,
        audited(AuditKind::Connected).detail(format!(
            "via link, {path}{}",
            rtt.map_or_else(String::new, |rtt| format!(", rtt {}ms", rtt.as_millis()))
        )),
    );
    live.lock().insert(
        connection_id,
        LiveConnection {
            device_key: device_key.clone(),
            device_name,
            carried: Carried::Link(link.clone(), link_host),
            revocation: revocation.clone(),
            since,
        },
    );
    // A revocation between the check and registration must not be missed.
    if context.trust.active_principal(&device_key) != Some(principal) {
        live.revoke_device(&device_key, close::REVOKED, b"device revoked");
    }
    touch(&context, &device_key, principal);
    // Forwards on the link are answered as on a `bmux/forward/1` connection
    // from this device: the same resolver, for the device as it is now.
    let forwards = context.forward.clone().map(|resolver| LinkForwards {
        resolve: device_forwards(&context, &device_key, principal, resolver),
        streams: limits.forwards.clone(),
    });
    serve_link_streams(
        &accepted,
        &binding,
        &limits.streams,
        forwards,
        &mut stopped,
        &mut changes,
        &device_key,
    )
    .await;
    live.lock().remove(&connection_id);
    revocation.revoke();
    let device_revoked =
        binding.is_revoked() && context.trust.active_principal(&device_key).is_none();
    let reason = if device_revoked {
        "device revoked"
    } else if *stopped.borrow() {
        "remote access stopped"
    } else {
        "link closed"
    };
    if link.close_reason().is_none() {
        let code = if device_revoked {
            close::REVOKED
        } else {
            close::STOPPING
        };
        link.close(u64::from(code), b"closed");
    }
    audit(
        &context.trust,
        audited(AuditKind::Disconnected)
            .detail(format!("{reason} after {}s", since.elapsed().as_secs())),
    );
}

/// Serve a session connection from `device` (its endpoint key, or the device
/// that vouched for it, to be told on `answer` once admitted).
async fn serve_session(
    connection: quic::Connection,
    (device, answer): (quic::PublicKey, Option<quic::SendStream>),
    context: &ListenerContext,
    live: &Arc<LiveRegistry>,
    streams: &Arc<Semaphore>,
    mut stopped: watch::Receiver<bool>,
) {
    let device_key = device.to_string();
    // The only check before bmux bytes: the TLS-proven key, or the key that
    // signed for it, is an active device.
    let Some(principal) = context.trust.active_principal(&device_key) else {
        refuse(&connection, context, &device_key);
        return;
    };
    let connection_id = Uuid::new_v4();
    let Ok(binding) = context.ingress.bind(principal, connection_id).await else {
        connection.close(close::STOPPING, b"server unavailable");
        return;
    };
    let revocation = binding.revocation();
    if let Some(answer) = answer {
        delegation::admit(answer).await;
    }
    let device = context.trust.get(&device_key);
    let device_name = device
        .as_ref()
        .map(|device| device.name.clone())
        .unwrap_or_default();
    let since = Instant::now();
    let audited = |kind: AuditKind| {
        device.as_ref().map_or_else(
            || AuditEvent::new(kind).key(&device_key),
            |device| AuditEvent::new(kind).device(device),
        )
    };
    let (path, rtt) = path_of(&connection);
    audit(
        &context.trust,
        audited(AuditKind::Connected).detail(format!(
            "via {path}{}",
            rtt.map_or_else(String::new, |rtt| format!(", rtt {}ms", rtt.as_millis()))
        )),
    );
    live.lock().insert(
        connection_id,
        LiveConnection {
            device_key: device_key.clone(),
            device_name,
            carried: Carried::Connection(connection.clone()),
            revocation: revocation.clone(),
            since,
        },
    );
    // A revocation between the check and registration must not be missed.
    if context.trust.active_principal(&device_key) != Some(principal) {
        live.revoke_device(&device_key, close::REVOKED, b"device revoked");
    }
    touch(context, &device_key, principal);
    loop {
        switchy_async::select! {
            _ = stopped.changed() => break,
            () = binding.revoked() => break,
            stream = connection.accept_bi() => {
                let Ok((mut send, mut recv)) = stream else { break };
                let Ok(permit) = Arc::clone(streams).try_acquire_owned() else {
                    // Too many remote streams: refuse this one, keep the connection.
                    let _ = send.reset(close::BUSY);
                    let _ = recv.stop(close::BUSY);
                    continue;
                };
                let Ok(stream) = quic::hand_off(send, recv) else { break };
                // The permit is held until the server releases the stream.
                match binding.admit(stream, permit).await {
                    // A full server refuses this stream (it is dropped); others go on.
                    Ok(()) | Err(StreamIngressError::AtCapacity) => {}
                    Err(StreamIngressError::Revoked | StreamIngressError::Unavailable) => break,
                }
            }
        }
    }
    live.lock().remove(&connection_id);
    revocation.revoke();
    let device_revoked =
        binding.is_revoked() && context.trust.active_principal(&device_key).is_none();
    let reason = if device_revoked {
        "device revoked"
    } else if *stopped.borrow() {
        "remote access stopped"
    } else {
        "connection closed"
    };
    if connection.close_reason().is_none() {
        let code = if device_revoked {
            close::REVOKED
        } else {
            close::STOPPING
        };
        connection.close(code, b"closed");
    }
    audit(
        &context.trust,
        audited(AuditKind::Disconnected)
            .detail(format!("{reason} after {}s", since.elapsed().as_secs())),
    );
}

/// Serve a forward connection from `device` (the device that vouched for
/// it, told on `answer` once admitted): each stream goes to the target the
/// resolver names, until the connection closes, the device is revoked, or
/// hosting stops.
async fn serve_forward(
    connection: quic::Connection,
    (device, answer): (quic::PublicKey, quic::SendStream),
    context: &ListenerContext,
    resolver: Arc<dyn forward::Resolver>,
    live: &Arc<LiveRegistry>,
    forwards: &forward::Forwarding,
    mut stopped: watch::Receiver<bool>,
) {
    let device_key = device.to_string();
    let (Some(principal), Some(device)) = (
        context.trust.active_principal(&device_key),
        context.trust.get(&device_key),
    ) else {
        refuse(&connection, context, &device_key);
        return;
    };
    delegation::admit(answer).await;
    let connection_id = Uuid::new_v4();
    // Forwarded streams never reach the server, so nothing holds this
    // binding; its revocation only marks the connection revoked.
    let (_binding, revocation) = StreamAdmissionBinding::new(principal, connection_id);
    let since = Instant::now();
    audit(
        &context.trust,
        AuditEvent::new(AuditKind::Connected)
            .device(&device)
            .detail(format!("forwarding, via {}", path_of(&connection).0)),
    );
    live.lock().insert(
        connection_id,
        LiveConnection {
            device_key: device_key.clone(),
            device_name: device.name.clone(),
            carried: Carried::Connection(connection.clone()),
            revocation,
            since,
        },
    );
    // A revocation between the check and registration must not be missed.
    if context.trust.active_principal(&device_key) != Some(principal) {
        live.revoke_device(&device_key, close::REVOKED, b"device revoked");
    }
    let audited = AuditEvent::new(AuditKind::Disconnected).device(&device);
    let resolve = device_forwards(context, &device_key, principal, resolver);
    let mut changes = context.trust.subscribe();
    switchy_async::select! {
        () = forward::serve_requests(connection.clone(), resolve, forwards) => {}
        _ = stopped.changed() => {}
        // Streams joined under the old role end with the connection; the
        // device reconnects and its next streams get the new role.
        () = role_changed(&mut changes, &device_key) => {
            connection.close(close::STOPPING, b"device role changed");
        }
    }
    live.lock().remove(&connection_id);
    if connection.close_reason().is_none() {
        connection.close(close::STOPPING, b"closed");
    }
    audit(
        &context.trust,
        audited.detail(format!(
            "forwarding ended after {}s",
            since.elapsed().as_secs()
        )),
    );
}

/// Serve one pairing request from `source` (a [`Source::label`]).
async fn serve_pairing(
    connection: &quic::Connection,
    context: &ListenerContext,
    source: &str,
) -> Result<()> {
    let (mut send, mut recv) = rt::time::timeout(HANDSHAKE_TIMEOUT, connection.accept_bi())
        .await
        .map_err(|_| bmux_error::err!("pairing stream timed out"))??;
    let hello: DeviceMessage =
        rt::time::timeout(HANDSHAKE_TIMEOUT, protocol::read_frame(&mut recv))
            .await
            .map_err(|_| bmux_error::err!("pairing hello timed out"))??;
    let submitted =
        match context
            .sessions
            .submit(&context.host_key, connection.remote_id(), source, &hello)
        {
            Ok(submitted) => submitted,
            Err(reason) => {
                protocol::write_frame(&mut send, &HostMessage::Refused { reason }).await?;
                let _ = send.finish();
                let _ = rt::time::timeout(OUTCOME_DELIVERY, send.stopped()).await;
                return Ok(());
            }
        };
    protocol::write_frame(
        &mut send,
        &HostMessage::Pending {
            phrase: submitted.phrase.clone(),
        },
    )
    .await?;
    // The request expires on the session's clock; wait as long on the host's.
    let deadline = rt::time::Instant::now()
        + submitted
            .expires_at
            .saturating_duration_since(Instant::now());
    let decision = switchy_async::select! {
        decision = submitted.decision => decision.unwrap_or(Decision::Refused(Refusal::Expired)),
        () = rt::time::sleep_until(deadline) => {
            context.sessions.withdraw(&submitted.request_id);
            Decision::Refused(Refusal::Expired)
        }
        _ = connection.closed() => {
            context.sessions.withdraw(&submitted.request_id);
            return Ok(());
        }
    };
    let message = match decision {
        Decision::Approved {
            principal,
            host_name,
            role,
        } => HostMessage::Approved {
            principal,
            host_name,
            role,
        },
        Decision::Refused(reason) => HostMessage::Refused { reason },
    };
    protocol::write_frame(&mut send, &message).await?;
    let _ = send.finish();
    // The caller closes the connection when this returns, which discards anything the
    // device has not acknowledged: wait until it has the outcome (a lossy or slow path
    // can take seconds), then briefly for it to close first.
    let _ = rt::time::timeout(OUTCOME_DELIVERY, send.stopped()).await;
    let _ = rt::time::timeout(Duration::from_secs(2), connection.closed()).await;
    Ok(())
}

/// How long the host waits for a device to receive the pairing outcome.
const OUTCOME_DELIVERY: Duration = Duration::from_secs(15);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshakes_are_bounded_per_source_and_evict_the_oldest_stalled() {
        let handshakes = Arc::new(Handshakes::default());
        let source = |n: u8| Source::Ip(std::net::IpAddr::from([10, 0, n / 200, n % 200]));
        let start = Instant::now();
        let mut held: Vec<_> = (0..MAX_HANDSHAKES_PER_SOURCE)
            .map(|_| handshakes.admit_at(source(1), start).unwrap())
            .collect();
        assert!(handshakes.admit_at(source(1), start).is_none());
        let mut n = 2;
        while held.len() < MAX_HANDSHAKES {
            held.push(handshakes.admit_at(source(n), start).unwrap());
            n += 1;
        }
        // Full of young handshakes: a new one is refused.
        assert!(handshakes.admit_at(source(250), start).is_none());
        // Once they stall, a new one evicts the oldest instead.
        let later = start + STALLED_AFTER;
        let newcomer = handshakes.admit_at(source(250), later).unwrap();
        let ids: Vec<_> = handshakes
            .lock()
            .in_flight
            .iter()
            .map(|entry| entry.id)
            .collect();
        assert!(!ids.contains(&held[0].id));
        assert!(ids.contains(&held[1].id) && ids.contains(&newcomer.id));
        assert_eq!(ids.len(), MAX_HANDSHAKES);
        drop(newcomer);
        drop(held);
        assert!(handshakes.lock().in_flight.is_empty());
    }

    #[test]
    fn relayed_handshakes_share_part_of_the_table() {
        let handshakes = Arc::new(Handshakes::default());
        let start = Instant::now();
        let relayed = |n: usize| Source::Relayed([u8::try_from(n % 256).unwrap(); 32]);
        let _held: Vec<_> = (0..MAX_RELAYED_HANDSHAKES)
            .map(|n| handshakes.admit_at(relayed(n), start).unwrap())
            .collect();
        // The relayed share is full: a relayed newcomer waits for one to stall...
        assert!(handshakes.admit_at(relayed(999), start).is_none());
        // ...while direct peers still get the rest of the table.
        let direct = handshakes
            .admit_at(Source::Ip([192, 0, 2, 1].into()), start)
            .unwrap();
        // A stalled relayed handshake is evicted only for a relayed newcomer.
        let later = start + STALLED_AFTER;
        assert!(handshakes.admit_at(relayed(999), later).is_some());
        assert!(
            handshakes
                .lock()
                .in_flight
                .iter()
                .any(|entry| entry.id == direct.id)
        );
    }

    #[test]
    fn ipv6_sources_are_their_64() {
        let a: std::net::IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: std::net::IpAddr = "2001:db8:1:2:bbbb::2".parse().unwrap();
        let c: std::net::IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(Source::ip(a), Source::ip(b));
        assert_ne!(Source::ip(a), Source::ip(c));
        let mapped: std::net::IpAddr = "::ffff:192.0.2.7".parse().unwrap();
        assert_eq!(Source::ip(mapped), Source::Ip([192, 0, 2, 7].into()));
    }
}
