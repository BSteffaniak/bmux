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
//! Iroh runs an endpoint's tasks on the runtime that binds it, and the shared
//! endpoint lives for the process, so it must only be used from the process's
//! host runtime: every plugin entry, and the CLI attach that dials through the
//! saved-host connector, runs there.
use super::{
    FORWARD_ALPN, SESSION_ALPN, SESSION_V2_ALPN, close, delegation, endpoint_addr, forward, path_of,
};
use crate::relay::RelayPolicy;
use bmux_error::{Context, Result};
use bmux_plugin_runtime::rt::{self, quic};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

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
struct LegacyHosts(Mutex<HashMap<quic::PublicKey, Instant>>);

impl LegacyHosts {
    /// Whether `host` is to be dialed on `bmux/session/1` at `now`.
    fn is_legacy(&self, host: &quic::PublicKey, now: Instant) -> bool {
        let mut hosts = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        hosts.retain(|_, until| now < *until);
        hosts.contains_key(host)
    }

    /// `host` refused `bmux/session/2` at `now`.
    fn mark(&self, host: quic::PublicKey, now: Instant) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    /// for example by this profile's own hosting listener).
    pub bind_addr: Option<SocketAddr>,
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
    connections: switchy_async::sync::Mutex<HashMap<(quic::PublicKey, Protocol), quic::Connection>>,
}

/// What a cached connection to a host carries. Each is its own QUIC
/// connection, since a connection speaks one ALPN.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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

type Shared = Mutex<HashMap<quic::PublicKey, Arc<ConnectionManager>>>;

/// Every device key's process-wide manager.
fn managers() -> std::sync::MutexGuard<'static, HashMap<quic::PublicKey, Arc<ConnectionManager>>> {
    static MANAGERS: OnceLock<Shared> = OnceLock::new();
    MANAGERS
        .get_or_init(Shared::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl ConnectionManager {
    /// The process-wide manager for this device key.
    #[must_use]
    pub fn shared(secret: &quic::SecretKey, transport: &ClientTransport) -> Arc<Self> {
        let mut managers = managers();
        Arc::clone(managers.entry(secret.public()).or_insert_with(|| {
            Arc::new(Self {
                device: secret.clone(),
                session: quic::SecretKey::generate(),
                transport: transport.clone(),
                endpoint: switchy_async::sync::OnceCell::new(),
                device_endpoint: switchy_async::sync::OnceCell::new(),
                legacy_hosts: LegacyHosts::default(),
                connections: switchy_async::sync::Mutex::default(),
            })
        }))
    }

    /// A manager of its own for `secret`, not shared with the rest of the
    /// process: its connections are separate from [`Self::shared`]'s, as
    /// another process of the same device would have.
    #[must_use]
    pub fn separate_process(secret: &quic::SecretKey, transport: &ClientTransport) -> Arc<Self> {
        Arc::new(Self {
            device: secret.clone(),
            session: quic::SecretKey::generate(),
            transport: transport.clone(),
            endpoint: switchy_async::sync::OnceCell::new(),
            device_endpoint: switchy_async::sync::OnceCell::new(),
            legacy_hosts: LegacyHosts::default(),
            connections: switchy_async::sync::Mutex::default(),
        })
    }

    /// This process's endpoint (its own key), bound on first use.
    ///
    /// # Errors
    ///
    /// Fails when a custom relay URL doesn't parse or the endpoint can't be
    /// bound (a taken `bind_addr` port falls back to any port on its IP).
    pub async fn endpoint(&self) -> Result<quic::Endpoint> {
        Self::bind_once(&self.endpoint, &self.session, &self.transport).await
    }

    /// The endpoint whose key is the device key (pairing, and hosts without
    /// `bmux/session/2`), bound on first use.
    ///
    /// # Errors
    ///
    /// Fails when a custom relay URL doesn't parse or the endpoint can't be
    /// bound (a taken `bind_addr` port falls back to any port on its IP).
    pub async fn device_endpoint(&self) -> Result<quic::Endpoint> {
        Self::bind_once(&self.device_endpoint, &self.device, &self.transport).await
    }

    async fn bind_once(
        cell: &switchy_async::sync::OnceCell<quic::Endpoint>,
        secret: &quic::SecretKey,
        transport: &ClientTransport,
    ) -> Result<quic::Endpoint> {
        let secret = secret.clone();
        let transport = transport.clone();
        cell.get_or_try_init(|| async move {
            let bind = |addr| {
                let config = super::config(&secret, &transport.relay, addr, &[]);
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

    /// A forwarded stream to `target` on `route`, over this process's shared
    /// forward connection to the host.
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
        let mut connections = self.connections.lock().await;
        if let Some(existing) = connections.get(&key) {
            if existing.close_reason().is_none() {
                return Ok(existing.clone());
            }
            // Dead: never hand it out again, even if the redial below fails.
            connections.remove(&key);
        }
        let connection = match protocol {
            Protocol::Session => self.dial_session(route, timeout).await?,
            Protocol::Forward => self.dial_forward(route, timeout).await?,
        };
        connections.insert(key, connection.clone());
        drop(connections);
        Ok(connection)
    }

    /// One new bidirectional stream to `route`, plus the path in use.
    ///
    /// # Errors
    ///
    /// Fails when no connection to the host can be made (see
    /// [`Self::connection`]), when the host refused this device, or when a
    /// stream can't be opened even on a freshly dialed connection.
    pub async fn open_stream(
        &self,
        route: &HostRoute,
        timeout: Duration,
    ) -> Result<(quic::SendStream, quic::RecvStream, &'static str)> {
        for attempt in 0..2 {
            let connection = self.connection(route, timeout).await?;
            let path = path_of(&connection).0;
            match connection.open_bi().await {
                Ok((send, recv)) => return Ok((send, recv, path)),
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

    /// Drop `connection` from the cache (if still cached) so the next use
    /// dials again instead of reusing a connection that failed.
    pub async fn forget(&self, route: &HostRoute, connection: &quic::Connection) {
        self.connections.lock().await.retain(|(host, _), cached| {
            *host != route.host_key || cached.stable_id() != connection.stable_id()
        });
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
        let released = managers().remove(&secret.public());
        async move {
            if let Some(manager) = released {
                manager.close().await;
            }
        }
    }

    async fn close(&self) {
        let connections: Vec<_> = self.connections.lock().await.drain().collect();
        for (_, connection) in connections {
            connection.close(super::close::DONE, b"released");
        }
        for endpoint in [&self.endpoint, &self.device_endpoint] {
            if let Some(endpoint) = endpoint.get() {
                endpoint.close().await;
            }
        }
    }

    /// Number of live cached connections.
    pub async fn live_connections(&self) -> usize {
        self.connections
            .lock()
            .await
            .values()
            .filter(|connection| connection.close_reason().is_none())
            .count()
    }
}

/// A host's refusal, from the application close code, as a user message.
#[must_use]
pub fn refusal(connection: &quic::Connection) -> Option<String> {
    let code = u32::try_from(connection.close_reason()?.application_code()?).ok()?;
    match code {
        close::NOT_PAIRED => Some(
            "the host does not accept this device: it is not paired or was revoked. Pair again with `bmux connect --pair`"
                .to_owned(),
        ),
        close::REVOKED => Some("this device's access was revoked on the host".to_owned()),
        close::STOPPING => Some("the host stopped remote access".to_owned()),
        close::BUSY => Some("the host is at its connection limit; try again shortly".to_owned()),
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
    let message = refusal(connection)?;
    let code = u32::try_from(connection.close_reason()?.application_code()?).ok()?;
    Some(Refused { code, message })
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

    #[tokio::test(flavor = "multi_thread")]
    async fn the_endpoint_key_is_the_process_own_and_the_device_endpoint_is_the_device() {
        crate::host_scope(async move {
            let secret = quic::SecretKey::generate();
            let transport = ClientTransport {
                relay: RelayPolicy::Disabled,
                bind_addr: Some("127.0.0.1:0".parse().unwrap()),
            };
            let manager = ConnectionManager::shared(&secret, &transport);
            let endpoint = manager.endpoint().await.unwrap();
            assert_ne!(endpoint.id(), secret.public());
            let device = manager.device_endpoint().await.unwrap();
            assert_eq!(device.id(), secret.public());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_manager_and_endpoint_per_device_key() {
        crate::host_scope(async move {
            let secret = quic::SecretKey::generate();
            let transport = ClientTransport {
                relay: RelayPolicy::Disabled,
                bind_addr: Some("127.0.0.1:0".parse().unwrap()),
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
