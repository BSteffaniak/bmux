//! Connection manager for the connecting side.
//!
//! One Iroh endpoint per process (per device key) and one QUIC connection per
//! host, shared by every client in the process. Each `BmuxClient` is one
//! bidirectional stream on it.
//!
//! The endpoint's key is the process's own, never the device key: a relay
//! serves one connection per endpoint id, so processes sharing one (two
//! attaches to two hosts) would displace each other. The device key vouches
//! for each connection instead (`bmux/session/2`, see [`super::delegation`]).
//! Only pairing, and hosts from before `bmux/session/2`, see the device key as
//! the endpoint key, on a second endpoint bound when one of them needs it.
//!
//! With links on (`ClientTransport::links`),
//! session streams go over one link per host instead (see [`super::links`]):
//! the process binds one endpoint per home of its relay policy, all with its
//! own key, and each stream is resumable, so it survives the link moving
//! between routes. A host that refuses the link ALPN is dialed on the plain
//! ALPNs as before, and marked for a while so the next dial goes there first.
//! Forwarded streams go over the same link when the host takes them there
//! (see [`super::forward`]), and over a `bmux/forward/1` connection
//! otherwise.
//!
//! Iroh runs an endpoint's tasks on the runtime that binds it, and the shared
//! endpoint lives for the process, so it must only be used from the process's
//! host runtime: every plugin entry, and the CLI attach that dials through the
//! saved-host connector, runs there.
use super::links::StreamKind;
use super::{
    FORWARD_ALPN, SESSION_ALPN, SESSION_V2_ALPN, close, delegation, endpoint_addr, forward, path_of,
};
use crate::relay::RelayPolicy;
use bmux_error::{Context, Result};
use bmux_plugin_runtime::rt::io::Duplex;
use bmux_plugin_runtime::rt::quic::p2p::P2pEndpoint;
use bmux_plugin_runtime::rt::{self, quic};
use bmux_plugin_runtime::run_shared::RunShared;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;
use switchy_thread::sync::{Arc, Mutex, PoisonError};
use switchy_time::Instant;

/// How long a host found without `bmux/session/2` is dialed on
/// `bmux/session/1` before `bmux/session/2` is tried again.
const LEGACY_RECHECK: Duration = Duration::from_mins(5);

/// Hosts found not to speak `bmux/session/2`, each until its recheck.
///
/// The mark only saves a failed handshake per dial, so it expires: a host that
/// upgrades is soon dialed on `bmux/session/2`, and a refusal forged on the
/// path (the QUIC Initial packets that carry it are not authenticated) costs
/// at most a few minutes of `bmux/session/1`, never the process lifetime.
#[derive(Default)]
struct LegacyHosts(Mutex<BTreeMap<quic::PublicKey, Instant>>);

impl LegacyHosts {
    /// Whether `host` is to be dialed on `bmux/session/1` at `now`.
    fn is_legacy(&self, host: &quic::PublicKey, now: Instant) -> bool {
        let mut hosts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        hosts.retain(|_, until| now < *until);
        hosts.contains_key(host)
    }

    /// `host` refused `bmux/session/2` at `now`.
    fn mark(&self, host: quic::PublicKey, now: Instant) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(host, now + LEGACY_RECHECK);
    }
}

/// Idle timeout of session connections.
///
/// Iroh sends a QUIC keep-alive every 5 s on an otherwise idle connection (its
/// default heartbeat), so an idle session costs only those keep-alives on the
/// wire, and three missed in a row mean the path is gone. QUIC's default of
/// 30 s equals the client's request timeout, so a dead path raced the
/// in-flight request; at 15 s the connection (and every stream on it) closes
/// first, which ends an attachment as a drop that reconnects. The effective
/// timeout is the lower of both peers', so the host also releases a vanished
/// client sooner. QUIC migration (a Wi-Fi switch) still resumes within it.
pub const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

/// Session and forward connections' limits (see [`SESSION_IDLE_TIMEOUT`]).
fn session_limits() -> quic::TransportLimits {
    quic::TransportLimits {
        max_idle_timeout: Some(SESSION_IDLE_TIMEOUT),
        ..quic::TransportLimits::default()
    }
}

/// How long a greeting on a connection from before may stay unanswered until the host is greeted
/// on a new one as well (see [`ConnectionManager::greet`]). A round trip takes a small part of it.
const GREETING_PATIENCE: Duration = Duration::from_secs(1);

/// A session stream to a host: one QUIC stream of a plain connection, or a
/// resumable stream over a link.
pub type SessionStream = Box<dyn Duplex>;

/// What session streams are opened on.
enum Carrier {
    Link(Arc<super::links::HostLink>),
    Connection(quic::Connection),
}

/// How to reach one host.
#[derive(Clone, Debug)]
pub struct HostRoute {
    pub host_key: quic::PublicKey,
    pub addrs: Vec<SocketAddr>,
    pub relay: Option<String>,
}

/// The connecting side's endpoint settings.
#[derive(Clone, Debug, Default)]
pub struct ClientTransport {
    pub relay: RelayPolicy,
    /// Bind only this address (its IP with any port when the port is taken,
    /// for example by this profile's own hosting listener). Endpoints of
    /// further homes bind its IP with any port.
    pub bind_addr: Option<SocketAddr>,
    /// Dial session streams over links ([`super::links`]) when the host
    /// has them.
    pub links: bool,
    /// How quickly links measure and move routes (production defaults
    /// unless set).
    pub link_tuning: super::links::RoutePolicyOverrides,
}

pub struct ConnectionManager {
    /// The device key: vouches for this process's connections, and is the
    /// endpoint key only for pairing and hosts without `bmux/session/2`.
    device: quic::SecretKey,
    /// This process's own endpoint key.
    session: quic::SecretKey,
    transport: ClientTransport,
    endpoint: switchy_async::sync::OnceCell<quic::Endpoint>,
    device_endpoint: switchy_async::sync::OnceCell<quic::Endpoint>,
    /// Hosts found not to speak `bmux/session/2`.
    legacy_hosts: LegacyHosts,
    /// Never locked over a dial, so that a look at them does not wait for one.
    connections:
        switchy_async::sync::Mutex<BTreeMap<(quic::PublicKey, Protocol), quic::Connection>>,
    /// Held while [`Self::connections`] gets another, so that one dial serves
    /// everyone who wants that host.
    dialing: switchy_async::sync::Mutex<()>,
    /// Links to hosts, over one endpoint per home (the first is
    /// [`Self::endpoint`]).
    dialer: switchy_async::sync::OnceCell<super::links::Dialer>,
}

/// What a cached connection to a host carries. Each is its own QUIC
/// connection, since a connection speaks one ALPN.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Protocol {
    /// bmux sessions (`bmux/session/2`, or `/1` for an older host).
    Session,
    /// Forwarded byte streams (`bmux/forward/1`).
    Forward,
}

impl std::fmt::Debug for ConnectionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionManager")
            .field("device", &self.device.public())
            .field("endpoint", &self.session.public())
            .finish_non_exhaustive()
    }
}

/// Whether a dial failed because the host offers none of the ALPNs dialed (a
/// host from before `bmux/session/2`): TLS's `no_application_protocol`.
#[must_use]
pub fn unsupported_protocol(error: &bmux_error::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<quic::ConnectError>()
            .is_some_and(quic::ConnectError::is_no_application_protocol)
    })
}

type Managers = BTreeMap<quic::PublicKey, Arc<ConnectionManager>>;

/// What `read` makes of every device key's process-wide manager.
fn with_managers<R>(read: impl FnOnce(&mut Managers) -> R) -> R {
    // simulation-safe: one per run
    static MANAGERS: RunShared<Mutex<Managers>> = RunShared::new(Mutex::default);
    MANAGERS.with(|managers| read(&mut managers.lock().unwrap_or_else(PoisonError::into_inner)))
}

impl ConnectionManager {
    /// The process-wide manager for this device key.
    #[must_use]
    pub fn shared(secret: &quic::SecretKey, transport: &ClientTransport) -> Arc<Self> {
        with_managers(|managers| {
            Arc::clone(
                managers
                    .entry(secret.public())
                    .or_insert_with(|| Self::new(secret, transport)),
            )
        })
    }

    fn new(secret: &quic::SecretKey, transport: &ClientTransport) -> Arc<Self> {
        Arc::new(Self {
            device: secret.clone(),
            session: crate::randomness::secret_key(),
            transport: transport.clone(),
            endpoint: switchy_async::sync::OnceCell::new(),
            device_endpoint: switchy_async::sync::OnceCell::new(),
            legacy_hosts: LegacyHosts::default(),
            connections: switchy_async::sync::Mutex::default(),
            dialing: switchy_async::sync::Mutex::default(),
            dialer: switchy_async::sync::OnceCell::new(),
        })
    }

    /// A manager of its own for `secret`, not shared with the rest of the
    /// process: its connections are separate from [`Self::shared`]'s, as
    /// another process of the same device would have.
    #[must_use]
    pub fn separate_process(secret: &quic::SecretKey, transport: &ClientTransport) -> Arc<Self> {
        Self::new(secret, transport)
    }

    /// This device's homes (its relay policy's): pairing retries through
    /// the standby home (bmux's relays under `auto`) when the primary
    /// route fails.
    #[must_use]
    pub fn homes(&self) -> switchy_connect::homes::Homes {
        crate::relay::relays(&self.transport.relay).homes()
    }

    /// Whether session streams go over links when the host has them.
    #[must_use]
    pub const fn links_enabled(&self) -> bool {
        self.transport.links
    }

    /// The relays of this process's own endpoint: the policy's primary home
    /// with links (the other homes have endpoints of their own, and two
    /// endpoints of one key must not share a relay), else the policy's own
    /// mode.
    fn primary_relay(&self) -> quic::RelayMode {
        if self.links_enabled()
            && let Some(home) = crate::relay::relays(&self.transport.relay)
                .relay_homes()
                .into_iter()
                .next()
        {
            return crate::relay::mode(&home);
        }
        crate::relay::endpoint_mode(&self.transport.relay)
    }

    /// This process's endpoint (its own key), bound on first use.
    ///
    /// # Errors
    ///
    /// Fails when a custom relay URL doesn't parse or the endpoint can't be
    /// bound (a taken `bind_addr` port falls back to any port on its IP).
    pub async fn endpoint(&self) -> Result<quic::Endpoint> {
        Self::bind_once(
            &self.endpoint,
            &self.session,
            &self.transport,
            self.primary_relay(),
        )
        .await
    }

    /// The endpoint whose key is the device key (pairing, and hosts without
    /// `bmux/session/2`), bound on first use.
    ///
    /// # Errors
    ///
    /// Fails when a custom relay URL doesn't parse or the endpoint can't be
    /// bound (a taken `bind_addr` port falls back to any port on its IP).
    pub async fn device_endpoint(&self) -> Result<quic::Endpoint> {
        Self::bind_once(
            &self.device_endpoint,
            &self.device,
            &self.transport,
            crate::relay::endpoint_mode(&self.transport.relay),
        )
        .await
    }

    async fn bind_once(
        cell: &switchy_async::sync::OnceCell<quic::Endpoint>,
        secret: &quic::SecretKey,
        transport: &ClientTransport,
        relay: quic::RelayMode,
    ) -> Result<quic::Endpoint> {
        let secret = secret.clone();
        let transport = transport.clone();
        cell.get_or_try_init(|| async move {
            let bind = |addr| {
                let config = quic::EndpointConfig {
                    relay: relay.clone(),
                    bind_addr: addr,
                    ..quic::EndpointConfig::new(secret.clone())
                };
                async move {
                    quic::Endpoint::bind(&config)
                        .await
                        .map_err(bmux_error::Error::new)
                }
            };
            match transport.bind_addr {
                Some(addr) if addr.port() != 0 => match bind(Some(addr)).await {
                    Ok(endpoint) => Ok(endpoint),
                    Err(_) => bind(Some(SocketAddr::new(addr.ip(), 0))).await,
                },
                addr => bind(addr).await,
            }
            .context("start the connecting endpoint")
        })
        .await
        .cloned()
    }

    /// Dial `route` on `alpn` as the device itself, without caching (pairing
    /// uses this: the host pairs the key it reads from the connection).
    ///
    /// # Errors
    ///
    /// Fails when the device endpoint can't be bound, the route's relay URL
    /// is invalid, or the host can't be reached within `timeout`.
    pub async fn dial(
        &self,
        route: &HostRoute,
        alpn: &'static [u8],
        timeout: Duration,
    ) -> Result<quic::Connection> {
        let endpoint = self.device_endpoint().await?;
        Self::dial_with(
            &endpoint,
            route,
            alpn,
            timeout,
            quic::TransportLimits::default(),
        )
        .await
    }

    async fn dial_with(
        endpoint: &quic::Endpoint,
        route: &HostRoute,
        alpn: &'static [u8],
        timeout: Duration,
        limits: quic::TransportLimits,
    ) -> Result<quic::Connection> {
        let addr = endpoint_addr(route.host_key, &route.addrs, route.relay.as_deref())?;
        rt::time::timeout(timeout, endpoint.connect(&addr, alpn, limits))
            .await
            .map_err(|_| bmux_error::err!("the host did not answer within {}s", timeout.as_secs()))?
            .map_err(|error| bmux_error::Error::new(error).context("could not reach the host"))
    }

    /// A new session connection to `route`, admitted as this device:
    /// `bmux/session/2` from this process's endpoint, or `bmux/session/1` from
    /// the device endpoint for a host without it.
    async fn dial_session(&self, route: &HostRoute, timeout: Duration) -> Result<quic::Connection> {
        let options = session_limits;
        if !self.legacy_hosts.is_legacy(&route.host_key, Instant::now()) {
            let endpoint = self.endpoint().await?;
            match Self::dial_with(&endpoint, route, SESSION_V2_ALPN, timeout, options()).await {
                Ok(connection) => {
                    return match delegation::present(
                        &connection,
                        &self.device,
                        &route.host_key,
                        &endpoint.id(),
                    )
                    .await
                    {
                        Ok(()) => Ok(connection),
                        Err(error) => {
                            // A refused device's connection closes with the reason.
                            let _ = rt::time::timeout(Duration::from_secs(1), connection.closed())
                                .await;
                            Err(refused(&connection).map_or(error, Into::into))
                        }
                    };
                }
                Err(error) if unsupported_protocol(&error) => {
                    switchy_log::info!(host = %route.host_key.fmt_short(), "connections.dial.legacy_host");
                    self.legacy_hosts.mark(route.host_key, Instant::now());
                }
                Err(error) => return Err(error),
            }
        }
        let endpoint = self.device_endpoint().await?;
        Self::dial_with(&endpoint, route, SESSION_ALPN, timeout, options()).await
    }

    /// A new forward connection to `route`, admitted as this device the way
    /// `bmux/session/2` is: from this process's endpoint, vouched for by the
    /// device key. A host without `bmux/forward/1` refuses the ALPN.
    async fn dial_forward(&self, route: &HostRoute, timeout: Duration) -> Result<quic::Connection> {
        let options = session_limits();
        let endpoint = self.endpoint().await?;
        let connection = Self::dial_with(&endpoint, route, FORWARD_ALPN, timeout, options)
            .await
            .map_err(|error| {
                if unsupported_protocol(&error) {
                    error.context("the host does not forward streams (update bmux on the host)")
                } else {
                    error
                }
            })?;
        if let Err(error) =
            delegation::present(&connection, &self.device, &route.host_key, &endpoint.id()).await
        {
            // A refused device's connection closes with the reason.
            let _ = rt::time::timeout(Duration::from_secs(1), connection.closed()).await;
            return Err(refused(&connection).map_or(error, Into::into));
        }
        Ok(connection)
    }

    /// A forwarded stream to `target` on `route`: over the host's link when
    /// links are on and the host takes forwards on it (so the stream
    /// survives the link moving between routes), else over this process's
    /// shared forward connection to the host.
    ///
    /// The outer result is the transport; the inner one is the host's answer
    /// (see [`forward::open`]).
    ///
    /// # Errors
    ///
    /// Fails when no forward connection to the host can be made (the host is
    /// unreachable, refuses this device, or doesn't forward streams), when
    /// `target` is invalid, or when a stream can't be opened or answered even
    /// on a freshly dialed connection.
    pub async fn open_forward(
        &self,
        route: &HostRoute,
        target: &str,
        timeout: Duration,
    ) -> Result<std::result::Result<forward::Forwarded, forward::Refusal>> {
        if self.links_enabled()
            && let Some(answer) = self.open_link_forward(route, target, timeout).await?
        {
            return Ok(answer);
        }
        for attempt in 0..2 {
            let connection = self.cached(route, Protocol::Forward, timeout).await?;
            match forward::open(&connection, target).await {
                Ok(answer) => return Ok(answer),
                Err(error) => {
                    if let Some(refused) = refused(&connection) {
                        return Err(refused.into());
                    }
                    if connection.close_reason().is_none() {
                        // The connection is fine; the request itself failed.
                        return Err(error);
                    }
                    self.forget(route, &connection).await;
                    // A stale cached connection: dial again once.
                    if attempt == 1 {
                        return Err(error);
                    }
                }
            }
        }
        unreachable!("loop returns")
    }

    /// A forwarded stream to `target` over the host's link, when the host
    /// takes forwards there and has room for one more; `None` to carry it
    /// on a plain forward connection instead (the host refuses links, takes
    /// no forwards on them, or its link is full).
    async fn open_link_forward(
        &self,
        route: &HostRoute,
        target: &str,
        timeout: Duration,
    ) -> Result<Option<std::result::Result<forward::Forwarded, forward::Refusal>>> {
        use switchy_connect::forward::{FallbackReason, ForwardError, LinkForward};
        match self.dialer().await?.forward(route, target, timeout).await {
            Ok(LinkForward::Forwarded(forwarded)) => Ok(Some(Ok(forwarded))),
            Ok(LinkForward::Elsewhere(reason)) => {
                match reason {
                    FallbackReason::Unknown(error) => {
                        switchy_log::debug!(error = %error, "connections.forward.link_kinds_unknown");
                    }
                    FallbackReason::Busy(error) => {
                        // The link has no room for another forward (or no
                        // longer takes them): this one goes on a plain
                        // connection.
                        switchy_log::debug!(
                            error = %format!("open a forward stream to the host: {error}"),
                            "connections.forward.link_busy"
                        );
                    }
                    _ => {}
                }
                Ok(None)
            }
            Ok(_) => Ok(None),
            Err(ForwardError::Refused(refusal)) => Ok(Some(Err(refusal))),
            Err(ForwardError::Link(error)) => {
                let error = super::links::dial_error(error, timeout);
                Err(super::links::close_code(&error)
                    .and_then(refused_code)
                    .map_or(error, Into::into))
            }
            Err(ForwardError::LinkClosed(reason)) => Err(reason
                .application_code()
                .and_then(refused_code)
                .map_or_else(
                    || bmux_error::err!("open a stream to the host: the link closed ({reason})"),
                    Into::into,
                )),
            Err(ForwardError::InvalidTarget(error) | ForwardError::Io(error)) => {
                Err(forward::transport_error(error))
            }
            Err(error) => Err(bmux_error::Error::new(error)),
        }
    }

    /// The shared session connection to `route`, dialing when there is none.
    ///
    /// # Errors
    ///
    /// Fails when an endpoint can't be bound, the route's relay URL is
    /// invalid, the host can't be reached within `timeout`, or the host
    /// doesn't admit this device.
    pub async fn connection(
        &self,
        route: &HostRoute,
        timeout: Duration,
    ) -> Result<quic::Connection> {
        self.cached(route, Protocol::Session, timeout).await
    }

    /// The cached `protocol` connection to `route`, dialing when there is
    /// none or it closed.
    async fn cached(
        &self,
        route: &HostRoute,
        protocol: Protocol,
        timeout: Duration,
    ) -> Result<quic::Connection> {
        let key = (route.host_key, protocol);
        let dialing = self.dialing.lock().await;
        {
            let mut connections = self.connections.lock().await;
            if let Some(existing) = connections.get(&key) {
                if existing.close_reason().is_none() {
                    return Ok(existing.clone());
                }
                // Dead: never hand it out again, even if the redial below fails.
                connections.remove(&key);
            }
        }
        let connection = match protocol {
            Protocol::Session => self.dial_session(route, timeout).await?,
            Protocol::Forward => self.dial_forward(route, timeout).await?,
        };
        self.connections
            .lock()
            .await
            .insert(key, connection.clone());
        drop(dialing);
        Ok(connection)
    }

    /// One new session stream to `route`, plus the path in use: over the
    /// host's link when links are on and the host has them, else one
    /// bidirectional stream of the shared plain connection.
    ///
    /// # Errors
    ///
    /// Fails when the host can't be reached (see [`Self::connection`]),
    /// when it refused this device, or when a stream can't be opened even
    /// on a freshly dialed link or connection.
    pub async fn open_stream(
        &self,
        route: &HostRoute,
        timeout: Duration,
    ) -> Result<(SessionStream, &'static str)> {
        if let Some(link) = self.link(route, timeout).await? {
            return self.open_link_stream(route, link, timeout).await;
        }
        for attempt in 0..2 {
            let connection = self.connection(route, timeout).await?;
            let path = path_of(&connection).0;
            match connection.open_bi().await {
                Ok((send, recv)) => {
                    return Ok((Box::new(switchy_async::io::join(recv, send)), path));
                }
                Err(error) => {
                    if let Some(refused) = refused(&connection) {
                        return Err(refused.into());
                    }
                    self.forget(route, &connection).await;
                    // A stale cached connection: dial again once.
                    if attempt == 1 {
                        return Err(
                            bmux_error::Error::new(error).context("open a stream to the host")
                        );
                    }
                }
            }
        }
        unreachable!("loop returns")
    }

    /// What `route`'s host answers to `greet`, which greets it over a new session stream, and the
    /// path in use.
    ///
    /// A host process that was killed leaves a connection that looks open until
    /// [`SESSION_IDLE_TIMEOUT`]. The process that took its place does not know the connection, and
    /// answers nothing on it, to a new stream either. So a host that leaves a greeting unanswered
    /// on a connection from before is greeted on a new one as well, and the first answer counts:
    /// `greet` may reach the host twice.
    ///
    /// # Errors
    ///
    /// As [`Self::open_stream`]. The inner result is that of `greet`.
    pub async fn greet<T, E, G>(
        &self,
        route: &HostRoute,
        timeout: Duration,
        greet: impl Fn(SessionStream) -> G + Send + Sync,
    ) -> Result<(std::result::Result<T, E>, &'static str)>
    where
        G: Future<Output = std::result::Result<T, E>> + Send,
        T: Send,
        E: Send,
    {
        let attempt = || async {
            let (stream, path) = self.open_stream(route, timeout).await?;
            Ok((greet(stream).await, path))
        };
        let from_before = self.open_carrier(route).await;
        let mut first = std::pin::pin!(attempt());
        let Some(carrier) = from_before else {
            return first.await;
        };
        if let Ok(answer) = rt::time::timeout(GREETING_PATIENCE, &mut first).await {
            return answer;
        }
        switchy_log::debug!(host = %route.host_key.fmt_short(), "connections.greeting.unanswered");
        match &carrier {
            Carrier::Link(link) => self.dialer().await?.forget(route, link),
            Carrier::Connection(connection) => self.forget(route, connection).await,
        }
        let mut second = std::pin::pin!(attempt());
        // The other one may still be answered when one fails.
        switchy_async::select! {
            answer = &mut first => match answer {
                Ok((Ok(_), _)) => answer,
                failed => match second.await {
                    Ok((Ok(answer), path)) => Ok((Ok(answer), path)),
                    _ => failed,
                },
            },
            answer = &mut second => match answer {
                Ok((Ok(_), _)) => answer,
                _ => first.await,
            },
        }
    }

    /// What there is open to `route`'s host now, which asks nobody.
    async fn open_carrier(&self, route: &HostRoute) -> Option<Carrier> {
        let link = self.dialer.get().and_then(|dialer| dialer.existing(route));
        if let Some(link) = link.filter(|link| !link.is_closed()) {
            return Some(Carrier::Link(link));
        }
        let connection = self
            .connections
            .lock()
            .await
            .get(&(route.host_key, Protocol::Session))
            .cloned();
        connection
            .filter(|connection| connection.close_reason().is_none())
            .map(Carrier::Connection)
    }

    /// The links of this process, binding an endpoint for every home after
    /// the first on first use.
    ///
    /// # Errors
    ///
    /// Fails when an endpoint can't be bound.
    pub async fn dialer(&self) -> Result<&super::links::Dialer> {
        self.dialer
            .get_or_try_init(|| async {
                let relays = crate::relay::relays(&self.transport.relay);
                let homes = relays.relay_homes();
                let connect_homes = relays.homes();
                let bind_ip = self.transport.bind_addr.map(|addr| addr.ip());
                let homes = &homes;
                let backends = connect_homes
                    .bind(|index, _| async move {
                        let endpoint = if index == 0 {
                            self.endpoint().await?
                        } else {
                            super::links::bind_home(&self.session, &homes[index], bind_ip).await?
                        };
                        Ok::<_, bmux_error::Error>(P2pEndpoint::new(endpoint))
                    })
                    .await?;
                Ok::<_, bmux_error::Error>(super::links::Dialer::new(
                    &self.device,
                    &self.session,
                    connect_homes,
                    backends,
                    switchy_p2p::TransportLimits {
                        max_idle_timeout: Some(SESSION_IDLE_TIMEOUT),
                        ..switchy_p2p::TransportLimits::default()
                    },
                    &self.transport.link_tuning,
                ))
            })
            .await
    }

    /// The link to `route`'s host, dialing one when there is none; `None`
    /// when links are off or the host was found to refuse them (it is then
    /// reached on the plain ALPNs).
    ///
    /// # Errors
    ///
    /// Fails when endpoints can't be bound, the host can't be reached within
    /// `timeout`, or it refuses this device ([`Refused`]).
    pub async fn link(
        &self,
        route: &HostRoute,
        timeout: Duration,
    ) -> Result<Option<Arc<super::links::HostLink>>> {
        if !self.links_enabled() {
            return Ok(None);
        }
        // The dialer remembers a host that refused links (and logs it).
        match self.dialer().await?.link(route, timeout).await {
            Ok(link) => Ok(Some(link)),
            Err(error) if super::links::unsupported(&error) => Ok(None),
            Err(error) => Err(super::links::close_code(&error)
                .and_then(refused_code)
                .map_or(error, Into::into)),
        }
    }

    async fn open_link_stream(
        &self,
        route: &HostRoute,
        link: Arc<super::links::HostLink>,
        timeout: Duration,
    ) -> Result<(SessionStream, &'static str)> {
        let (stream, path) = self
            .open_link_stream_of(route, link, StreamKind::Session, timeout)
            .await?;
        Ok((Box::new(stream), path))
    }

    /// A new stream of `kind` on `route`'s link, dialing the link again
    /// once when the cached one turns out stale. A host at its limit for
    /// `kind` refuses the stream, not the link: that error is returned with
    /// the link kept.
    async fn open_link_stream_of(
        &self,
        route: &HostRoute,
        mut link: Arc<super::links::HostLink>,
        kind: StreamKind,
        timeout: Duration,
    ) -> Result<(super::links::LinkStream, &'static str)> {
        let dialer = self.dialer().await?;
        for attempt in 0..2 {
            let path = super::links::path_of(link.link()).0;
            match super::links::LinkStream::open(&link, kind).await {
                Ok(stream) => return Ok((stream, path)),
                Err(error) => {
                    if let Some(refused) = link.close_code().and_then(refused_code) {
                        return Err(refused.into());
                    }
                    if !link.is_closed()
                        && matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::Unsupported
                        )
                    {
                        // The host refused this stream; the link is fine.
                        return Err(bmux_error::Error::new(error)
                            .context(format!("open a {kind} stream to the host")));
                    }
                    dialer.forget(route, &link);
                    if attempt == 1 {
                        return Err(
                            bmux_error::Error::new(error).context("open a stream to the host")
                        );
                    }
                    // A stale cached link: dial again once.
                    link = dialer.link(route, timeout).await.map_err(|error| {
                        super::links::close_code(&error)
                            .and_then(refused_code)
                            .map_or(error, Into::into)
                    })?;
                }
            }
        }
        unreachable!("loop returns")
    }

    /// Whether `route`'s host answers now, and how: the path of its link
    /// (dialing one when links are on), else of its plain connection.
    ///
    /// # Errors
    ///
    /// Fails when the host can't be reached within `timeout`, or refuses
    /// this device ([`Refused`] is in the error's chain).
    pub async fn reach(
        &self,
        route: &HostRoute,
        timeout: Duration,
    ) -> Result<(&'static str, Option<Duration>)> {
        if let Some(link) = self.link(route, timeout).await? {
            return Ok(super::links::path_of(link.link()));
        }
        let connection = self.connection(route, timeout).await?;
        // A host that refuses this device closes right after the handshake.
        let _ = rt::time::timeout(Duration::from_millis(300), connection.closed()).await;
        if let Some(refused) = refused(&connection) {
            return Err(refused.into());
        }
        Ok(path_of(&connection))
    }

    /// Drop `connection` from the cache (if still cached) so the next use
    /// dials again instead of reusing a connection that failed.
    pub async fn forget(&self, route: &HostRoute, connection: &quic::Connection) {
        self.connections.lock().await.retain(|(host, _), cached| {
            *host != route.host_key || cached.stable_id() != connection.stable_id()
        });
    }

    /// Reach `host` anew from now on: this device was just paired with it, and
    /// what it has open was let in under the pairing before. If that one was
    /// revoked, its connections say so whenever their close arrives, which is
    /// no answer to the next caller. Streams open on them are left as they are.
    pub async fn paired(&self, host: &quic::PublicKey) {
        if let Some(dialer) = self.dialer.get() {
            dialer.forget_host(host);
        }
        // A dial under way was let in under the pairing before, too.
        let _dialing = self.dialing.lock().await;
        self.connections
            .lock()
            .await
            .retain(|(cached, _), _| cached != host);
    }

    /// Release this device key's process-wide manager: the next
    /// [`Self::shared`] starts afresh at once, and the returned future closes
    /// the released manager's cached connections and endpoints (streams still
    /// open on them end). A process that reaches hosts only now and then (a
    /// phone's app) releases it once nothing uses them: until then an idle
    /// connection exchanges keep-alives, and an idle endpoint keeps up its
    /// relay connection, which hold a phone's radio awake.
    #[must_use = "the released manager closes only when the future runs"]
    pub fn release_shared(secret: &quic::SecretKey) -> impl Future<Output = ()> + Send + use<> {
        let released = with_managers(|managers| managers.remove(&secret.public()));
        async move {
            if let Some(manager) = released {
                manager.close().await;
            }
        }
    }

    async fn close(&self) {
        let _dialing = self.dialing.lock().await;
        let connections = std::mem::take(&mut *self.connections.lock().await);
        for (_, connection) in connections {
            connection.close(super::close::DONE, b"released");
        }
        if let Some(dialer) = self.dialer.get() {
            dialer.close().await;
        }
        for endpoint in [&self.endpoint, &self.device_endpoint] {
            if let Some(endpoint) = endpoint.get() {
                endpoint.close().await;
            }
        }
    }

    /// Whether there is a live connection or link to `route`'s host now, which
    /// asks nobody.
    pub async fn connected(&self, route: &HostRoute) -> bool {
        self.dialer
            .get()
            .is_some_and(|dialer| dialer.existing(route).is_some_and(|link| !link.is_closed()))
            || self
                .connections
                .lock()
                .await
                .iter()
                .any(|((host, _), connection)| {
                    *host == route.host_key && connection.close_reason().is_none()
                })
    }

    /// Number of live cached connections and links.
    pub async fn live_connections(&self) -> usize {
        let connections = self
            .connections
            .lock()
            .await
            .values()
            .filter(|connection| connection.close_reason().is_none())
            .count();
        if let Some(dialer) = self.dialer.get() {
            return connections + dialer.live_links();
        }
        connections
    }
}

/// A host's refusal, from the application close code, as a user message.
#[must_use]
pub fn refusal(connection: &quic::Connection) -> Option<String> {
    refusal_message(u32::try_from(connection.close_reason()?.application_code()?).ok()?)
}

/// What a host's application close `code` means for this device, when it
/// is a refusal.
fn refusal_message(code: u32) -> Option<String> {
    match code {
        close::NOT_PAIRED => Some(
            "the host does not accept this device: it is not paired or was revoked. Pair again with `bmux connect --pair`"
                .to_owned(),
        ),
        close::REVOKED => Some("this device's access was revoked on the host".to_owned()),
        close::STOPPING => Some("the host stopped remote access".to_owned()),
        close::BUSY => Some("the host is at its connection limit; try again shortly".to_owned()),
        close::LATE => Some(
            "the connection is too slow: the host did not hear which device this is in time; try again"
                .to_owned(),
        ),
        close::NO_PAIRING => Some(
            "the host has no pairing open; run `bmux remote pair` on the host and use the new link"
                .to_owned(),
        ),
        _ => None,
    }
}

/// A host's refusal of this device, read from the connection's close code.
#[derive(Debug)]
pub struct Refused {
    code: u32,
    message: String,
}

impl Refused {
    /// Whether the host refuses this device itself (never paired, or
    /// revoked): connecting again cannot succeed until it is paired again.
    #[must_use]
    pub const fn is_permanent(&self) -> bool {
        matches!(self.code, close::NOT_PAIRED | close::REVOKED)
    }

    /// Whether the host revoked this device (as opposed to never pairing it).
    #[must_use]
    pub const fn is_revoked(&self) -> bool {
        self.code == close::REVOKED
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

/// The host's refusal, if `connection` was closed with one.
#[must_use]
pub fn refused(connection: &quic::Connection) -> Option<Refused> {
    refused_code(connection.close_reason()?.application_code()?)
}

/// The host's refusal, if it closed a connection or link with `code`.
#[must_use]
pub fn refused_code(code: u64) -> Option<Refused> {
    let code = u32::try_from(code).ok()?;
    Some(Refused {
        code,
        message: refusal_message(code)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_legacy_host_mark_expires() {
        let hosts = LegacyHosts::default();
        let host = quic::SecretKey::generate().public();
        let other = quic::SecretKey::generate().public();
        let start = Instant::now();
        assert!(!hosts.is_legacy(&host, start));
        hosts.mark(host, start);
        assert!(hosts.is_legacy(&host, start));
        assert!(
            !hosts.is_legacy(&other, start),
            "only the host that refused"
        );
        let almost = start + LEGACY_RECHECK.saturating_sub(Duration::from_secs(1));
        assert!(hosts.is_legacy(&host, almost));
        // Then `bmux/session/2` is tried again, and the mark is gone.
        assert!(!hosts.is_legacy(&host, start + LEGACY_RECHECK));
        assert!(!hosts.is_legacy(&host, almost));
    }

    // Not in simulator builds: endpoints on real sockets.
    #[cfg(not(feature = "simulator"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn the_endpoint_key_is_the_process_own_and_the_device_endpoint_is_the_device() {
        crate::host_scope(async move {
            let secret = quic::SecretKey::generate();
            let transport = ClientTransport {
                relay: RelayPolicy::Disabled,
                bind_addr: Some("127.0.0.1:0".parse().unwrap()),
                link_tuning: crate::transport::links::RoutePolicyOverrides::default(),
                links: false,
            };
            let manager = ConnectionManager::shared(&secret, &transport);
            let endpoint = manager.endpoint().await.unwrap();
            assert_ne!(endpoint.id(), secret.public());
            let device = manager.device_endpoint().await.unwrap();
            assert_eq!(device.id(), secret.public());
        })
        .await;
    }

    // Not in simulator builds: endpoints on real sockets.
    #[cfg(not(feature = "simulator"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_look_at_the_connections_waits_for_no_dial() {
        crate::host_scope(async move {
            // It takes what is sent to it, and never answers.
            let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let route = HostRoute {
                host_key: quic::SecretKey::generate().public(),
                addrs: vec![silent.local_addr().unwrap()],
                relay: None,
            };
            let transport = ClientTransport {
                relay: RelayPolicy::Disabled,
                bind_addr: Some("127.0.0.1:0".parse().unwrap()),
                link_tuning: crate::transport::links::RoutePolicyOverrides::default(),
                links: false,
            };
            let manager =
                ConnectionManager::separate_process(&quic::SecretKey::generate(), &transport);
            let dial = {
                let (manager, route) = (Arc::clone(&manager), route.clone());
                rt::spawn(async move { manager.connection(&route, Duration::from_mins(1)).await })
            };
            while manager.dialing.try_lock().is_ok() {
                rt::time::sleep(Duration::from_millis(1)).await;
            }
            let look = rt::time::timeout(Duration::from_secs(10), manager.connected(&route));
            assert!(!look.await.expect("it waits for the dial"));
            assert!(manager.dialing.try_lock().is_err(), "the dial goes on");
            dial.abort();
        })
        .await;
    }

    // Not in simulator builds: endpoints on real sockets.
    #[cfg(not(feature = "simulator"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn one_manager_and_endpoint_per_device_key() {
        crate::host_scope(async move {
            let secret = quic::SecretKey::generate();
            let transport = ClientTransport {
                relay: RelayPolicy::Disabled,
                bind_addr: Some("127.0.0.1:0".parse().unwrap()),
                link_tuning: crate::transport::links::RoutePolicyOverrides::default(),
                links: false,
            };
            let first = ConnectionManager::shared(&secret, &transport);
            let second = ConnectionManager::shared(&secret, &transport);
            assert!(Arc::ptr_eq(&first, &second));
            let endpoint = first.endpoint().await.unwrap();
            assert!(
                endpoint
                    .bound_sockets()
                    .iter()
                    .all(|addr| addr.ip().is_loopback())
            );
            assert_eq!(
                second.endpoint().await.unwrap().bound_sockets(),
                endpoint.bound_sockets()
            );
            assert!(!Arc::ptr_eq(
                &first,
                &ConnectionManager::shared(&quic::SecretKey::generate(), &transport)
            ));
            assert_eq!(first.live_connections().await, 0);
        })
        .await;
    }
}
