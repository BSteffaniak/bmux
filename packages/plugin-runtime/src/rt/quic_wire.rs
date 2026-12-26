//! Wire forms of plug-rt QUIC host IO, shared by both sides of the boundary.
//!
//! Every QUIC operation is an [`OpenRequest`](super::io::OpenRequest) naming
//! the objects it works on by id; its outcome is either a new host object (an
//! endpoint, an incoming connection, a connection) or a settled result, read
//! back as JSON through `io_info` ([`QuicInfo::Settled`]). Close reasons and
//! connect failures cross as the structured [`CloseReason`] and
//! [`ConnectError`], never as text to parse.
//!
//! These forms carry no Iroh types, so the boundary itself needs no QUIC
//! library: only the host's `quic` build drives real endpoints.
// The results and errors are read only by the `rt::quic` facade (the `quic`
// feature); the open requests are part of every build's boundary.
#![cfg_attr(not(feature = "quic"), allow(dead_code))]
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, net::SocketAddr, time::Duration};
// simulation-safe: carries the time of an event, and never reads the clock
use std::time::SystemTime;

/// The TLS alert `no_application_protocol`, as QUIC reports it in a
/// connection close (crypto errors are `0x100 | alert`).
pub const NO_APPLICATION_PROTOCOL: u64 = 0x100 | 120;

/// QUIC codes are variable-length integers below 2^62.
pub(crate) const MAX_CODE: u64 = (1 << 62) - 1;

/// `code`, refused when QUIC cannot carry it (`switchy_p2p` would saturate
/// it instead; an out-of-range code from a plugin stays an error).
pub(crate) fn checked_code(code: u64) -> std::io::Result<u64> {
    if code > MAX_CODE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "QUIC code out of range",
        ));
    }
    Ok(code)
}

/// An endpoint secret key on its way to the host. Never printed; zeroed when
/// dropped.
#[derive(Clone, Serialize, Deserialize)]
pub struct WireSecret(pub [u8; 32]);
impl fmt::Debug for WireSecret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("WireSecret([redacted])")
    }
}
impl Drop for WireSecret {
    fn drop(&mut self) {
        for byte in &mut self.0 {
            // SAFETY: `byte` is a valid, aligned `u8` of this value.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
    }
}

/// Which relays an endpoint may use.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub enum RelayMode {
    /// The library's default relays and address lookup.
    #[default]
    Default,
    /// Direct paths only: no relays, no address lookup.
    Disabled,
    /// Only these relays, without address lookup.
    Custom { urls: Vec<String> },
    /// The library's default relays and address lookup, adding these
    /// relays when the default ones fail the endpoint: when it has had no
    /// home relay for a while, or a relay refuses it (which drops that
    /// relay).
    Fallback { urls: Vec<String> },
}

/// QUIC transport limits; unset fields keep the library defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportLimits {
    pub max_idle_timeout: Option<Duration>,
    pub max_concurrent_bidi_streams: Option<u32>,
    pub max_concurrent_uni_streams: Option<u32>,
    pub receive_window: Option<u32>,
}

/// What the host binds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct BindConfig {
    pub(crate) secret: WireSecret,
    pub(crate) alpns: Vec<Vec<u8>>,
    pub(crate) relay: RelayMode,
    pub(crate) bind_addr: Option<SocketAddr>,
    pub(crate) external_addrs: Vec<SocketAddr>,
    pub(crate) transport: TransportLimits,
}

/// Where to dial: a peer's key plus address and relay hints.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireAddr {
    pub id: [u8; 32],
    pub ips: Vec<SocketAddr>,
    pub relays: Vec<String>,
}

/// Where an incoming connection comes from, before its handshake.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum IncomingAddr {
    /// A direct IP path.
    Ip { addr: SocketAddr },
    /// Through a relay, from the peer's endpoint id (not yet proven).
    Relay { endpoint_id: [u8; 32] },
    /// Another transport.
    Other,
}

/// Why a connection closed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum CloseReason {
    /// The peer's application closed it with `code`.
    ApplicationClosed { code: u64, reason: Vec<u8> },
    /// The peer's QUIC stack closed it with transport error `code`.
    ConnectionClosed { code: u64, reason: Vec<u8> },
    /// This side violated or detected a violation of QUIC (`code`).
    TransportError { code: u64, reason: String },
    /// This side closed it.
    LocallyClosed,
    /// No packets within the idle timeout.
    TimedOut,
    /// The peer reset it (it restarted, say).
    Reset,
    /// No QUIC version in common.
    VersionMismatch,
    /// Anything else, described.
    Other { message: String },
}
impl CloseReason {
    /// The application close code, when the peer's application closed it.
    #[must_use]
    pub fn application_code(&self) -> Option<u64> {
        match self {
            Self::ApplicationClosed { code, .. } => Some(*code),
            _ => None,
        }
    }

    /// Whether the peer offers none of the dialed ALPNs (TLS
    /// `no_application_protocol`).
    #[must_use]
    pub const fn is_no_application_protocol(&self) -> bool {
        matches!(
            self,
            Self::ConnectionClosed { code, .. } | Self::TransportError { code, .. }
                if *code == NO_APPLICATION_PROTOCOL
        )
    }
}
impl fmt::Display for CloseReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApplicationClosed { code, reason } => write!(
                formatter,
                "closed by peer: {code} ({})",
                String::from_utf8_lossy(reason)
            ),
            Self::ConnectionClosed { code, reason } => write!(
                formatter,
                "aborted by peer: {code:#x} ({})",
                String::from_utf8_lossy(reason)
            ),
            Self::TransportError { code, reason } => {
                write!(formatter, "transport error {code:#x}: {reason}")
            }
            Self::LocallyClosed => formatter.write_str("closed"),
            Self::TimedOut => formatter.write_str("timed out"),
            Self::Reset => formatter.write_str("reset by peer"),
            Self::VersionMismatch => {
                formatter.write_str("peer doesn't implement any supported version")
            }
            Self::Other { message } => formatter.write_str(message),
        }
    }
}
impl std::error::Error for CloseReason {}

/// Which part of a connect failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConnectStage {
    /// Starting the dial: the address, the ALPN or the endpoint was refused
    /// before any packet went out.
    Dial,
    /// The QUIC and TLS handshake (it proves the peer's key).
    Handshake,
}

/// A failed connect or accept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectError {
    pub stage: ConnectStage,
    /// Why the connection closed, when it did.
    pub closed: Option<CloseReason>,
    /// The library's description, its causes included.
    pub message: String,
}
impl ConnectError {
    /// Whether the peer offers none of the dialed ALPNs.
    #[must_use]
    pub fn is_no_application_protocol(&self) -> bool {
        self.closed
            .as_ref()
            .is_some_and(CloseReason::is_no_application_protocol)
    }
}
impl fmt::Display for ConnectError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}
impl std::error::Error for ConnectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.closed
            .as_ref()
            .map(|closed| closed as &(dyn std::error::Error + 'static))
    }
}

/// One open network path of a connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathInfo {
    /// Through a relay rather than a direct IP path.
    pub relay: bool,
    /// The peer's address on this path: an IP socket address or a relay URL.
    pub remote: String,
    /// QUIC's smoothed RTT estimate for this path.
    pub rtt: Duration,
    /// Whether application data uses this path.
    pub selected: bool,
}

/// An endpoint's relays: its home relays, the relays its address names, and
/// the latest network report's latencies.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayInfo {
    /// Home relays and whether each is connected.
    pub home: Vec<(String, bool)>,
    /// Relays in the endpoint's address.
    pub addr_relays: Vec<String>,
    /// Measured relay latencies.
    pub latencies: Vec<(String, Duration)>,
    /// The relay the network report prefers.
    pub preferred: Option<String>,
}

/// What an endpoint or connection did lately and what its backend knows
/// beyond the contract: `switchy_p2p`'s observer history and details.
///
/// An endpoint's events are relays connecting, refusing and falling back,
/// home relay changes, every dial and incoming connection with its outcome
/// and timing; a connection's are its paths opening, closing and being
/// selected (relayed to direct is a hole punch). The history is bounded:
/// the oldest events go first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    /// The latest events, oldest first.
    pub events: Vec<ObservedEvent>,
    /// What the backend knows beyond events, by name (for iroh: relay mode,
    /// relay map, refused relays, the network report, a connection's
    /// handshake time and congestion state).
    pub details: BTreeMap<String, Detail>,
}

/// One event an endpoint or connection recorded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedEvent {
    /// Its number; numbers have no gaps, so a jump shows events the history
    /// no longer holds.
    pub seq: u64,
    /// When it happened, by the wall clock.
    pub at: SystemTime,
    /// When it happened, since the endpoint or connection started.
    pub uptime: Duration,
    /// What happened, in `snake_case` (`dial_started`, `relay_refused`,
    /// `path_selected`, ...).
    pub kind: String,
    /// Its particulars, by name, as `switchy_p2p` serializes them.
    pub fields: serde_json::Map<String, serde_json::Value>,
}

/// One value in [`Observation::details`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Detail {
    Text(String),
    Flag(bool),
    Count(u64),
    Number(i64),
    /// A size in bytes.
    Bytes(u64),
    /// A rate in bytes per second.
    Rate(u64),
    Duration(Duration),
    Addr(SocketAddr),
    List(Vec<Self>),
    Map(BTreeMap<String, Self>),
}

impl fmt::Display for Detail {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => formatter.write_str(text),
            Self::Flag(flag) => write!(formatter, "{flag}"),
            Self::Count(count) => write!(formatter, "{count}"),
            Self::Number(number) => write!(formatter, "{number}"),
            Self::Bytes(bytes) => write!(formatter, "{bytes} B"),
            Self::Rate(rate) => write!(formatter, "{rate} B/s"),
            Self::Duration(duration) => write!(formatter, "{duration:?}"),
            Self::Addr(addr) => write!(formatter, "{addr}"),
            Self::List(items) => {
                formatter.write_str("[")?;
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{item}")?;
                }
                formatter.write_str("]")
            }
            Self::Map(entries) => {
                formatter.write_str("{")?;
                for (index, (name, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{name}: {value}")?;
                }
                formatter.write_str("}")
            }
        }
    }
}

/// What a host reports about an endpoint for `switchy_p2p`'s contract
/// beyond what every host reports. Hosts from before it send none, and
/// plugins from before it ignore it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct EndpointContract {
    /// Whether the endpoint is closed.
    pub(crate) closed: bool,
    /// Whether it finds peers from their id alone (address lookup).
    pub(crate) can_look_up: bool,
    /// Whether it dials relays a peer's address names.
    pub(crate) dials_relays: bool,
    /// Its `switchy_p2p::EndpointStatus`, in that type's serde form.
    pub(crate) status: serde_json::Value,
}

/// Events an endpoint's or connection's observer recorded after the ones a
/// plugin already read, and whether it stopped recording
/// ([`super::io::OpenRequest::QuicObserveNext`]).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ObserveBatch {
    pub(crate) events: Vec<ObservedEvent>,
    pub(crate) closed: bool,
}

/// What `io_info` reports about a QUIC object.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "object", rename_all = "kebab-case")]
pub(crate) enum QuicInfo {
    Endpoint {
        id: [u8; 32],
        addr: WireAddr,
        bound: Vec<SocketAddr>,
        relay: RelayInfo,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        contract: Option<EndpointContract>,
    },
    Incoming {
        remote: IncomingAddr,
    },
    Connection {
        alpn: Vec<u8>,
        remote_id: [u8; 32],
        stable_id: u64,
        close_reason: Option<CloseReason>,
        paths: Vec<PathInfo>,
        /// Its `switchy_p2p::RouteInfo`s, in that type's serde form (hosts
        /// from before them send none).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        routes: Option<serde_json::Value>,
    },
    /// A subscription to an endpoint's or connection's observer
    /// ([`super::io::OpenRequest::QuicObserveSubscribe`]).
    Observing,
    /// The outcome of an operation; the object only carries it.
    Settled {
        value: serde_json::Value,
    },
}

/// A new bidirectional stream's two halves.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct BiIds {
    pub(crate) send: u64,
    pub(crate) recv: u64,
}
