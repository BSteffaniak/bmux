//! `switchy_p2p` glue shared by the bundled `rt::quic` facade and the host
//! side of the boundary (only in images that drive endpoints themselves).
//!
//! Endpoints are `switchy_p2p`'s iroh backend ([`IrohEndpoint`]), which owns
//! the relay policies (fallback relays included), address and route
//! conversions and close reasons; this module only translates between its
//! neutral types and plug-rt's wire forms ([`super::quic_wire`]), which keep
//! their own shapes so the dynamic-plugin boundary does not change.
use super::quic_wire::{
    BindConfig, CloseReason, ConnectError, ConnectStage, Detail, IncomingAddr, Observation,
    ObservedEvent, PathInfo, RelayInfo, RelayMode, TransportLimits, WireAddr,
};
use std::{io, ops::Deref};
use switchy_p2p::iroh::{IrohConfig, IrohConnection, IrohEndpoint, IrohIncoming};
use switchy_p2p::{
    AddrHint, Connection as _, Endpoint as _, EndpointConfig, Incoming as _, PeerAddr, PeerId,
    SecretKey,
};

/// QUIC codes are variable-length integers below 2^62.
const MAX_CODE: u64 = (1 << 62) - 1;

/// `code`, refused when QUIC cannot carry it (`switchy_p2p` would saturate
/// it instead; a dynamic plugin's out-of-range code stays an error).
pub(crate) fn checked_code(code: u64) -> io::Result<u64> {
    if code > MAX_CODE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "QUIC code out of range",
        ));
    }
    Ok(code)
}

pub(crate) fn close_reason(reason: switchy_p2p::CloseReason) -> CloseReason {
    use switchy_p2p::CloseReason as P2p;
    match reason {
        P2p::ApplicationClosed { code, reason } => CloseReason::ApplicationClosed { code, reason },
        P2p::ConnectionClosed { code, reason } => CloseReason::ConnectionClosed { code, reason },
        P2p::TransportError { code, reason } => CloseReason::TransportError { code, reason },
        P2p::LocallyClosed => CloseReason::LocallyClosed,
        P2p::TimedOut => CloseReason::TimedOut,
        P2p::Reset => CloseReason::Reset,
        P2p::VersionMismatch => CloseReason::VersionMismatch,
        other => CloseReason::Other {
            message: other.to_string(),
        },
    }
}

pub(crate) fn connect_error(error: switchy_p2p::ConnectError) -> ConnectError {
    ConnectError {
        stage: match error.stage {
            switchy_p2p::ConnectStage::Dial => ConnectStage::Dial,
            switchy_p2p::ConnectStage::Handshake => ConnectStage::Handshake,
        },
        closed: error.closed.map(close_reason),
        message: error.message,
    }
}

fn dial_error(error: impl std::fmt::Display) -> ConnectError {
    ConnectError {
        stage: ConnectStage::Dial,
        closed: None,
        message: format!("{error:#}"),
    }
}

/// The library limits for `limits`. `switchy_p2p` never lets peers open
/// unidirectional streams (plug-rt has none), so `max_concurrent_uni_streams`
/// is always zero, whatever it says.
const fn limits(limits: &TransportLimits) -> switchy_p2p::TransportLimits {
    switchy_p2p::TransportLimits {
        max_idle_timeout: limits.max_idle_timeout,
        max_concurrent_bidi_streams: limits.max_concurrent_bidi_streams,
        receive_window: limits.receive_window,
        stream_receive_window: None,
    }
}

/// Check `config` without binding: a bad relay URL fails here.
pub(crate) fn check(config: &BindConfig) -> io::Result<()> {
    if let RelayMode::Custom { urls } | RelayMode::Fallback { urls } = &config.relay {
        for url in urls {
            url.parse::<iroh_base::RelayUrl>()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
        }
    }
    Ok(())
}

fn iroh_config(config: &BindConfig) -> IrohConfig {
    use switchy_p2p::iroh::RelayMode as P2pRelayMode;
    let mut base = EndpointConfig::new(SecretKey::from_bytes(&config.secret.0))
        .with_protocols(config.alpns.clone());
    base.limits = limits(&config.transport);
    let mut out = IrohConfig::new(base).with_relay(match &config.relay {
        RelayMode::Default => P2pRelayMode::Default,
        RelayMode::Disabled => P2pRelayMode::Disabled,
        RelayMode::Custom { urls } => P2pRelayMode::Custom { urls: urls.clone() },
        RelayMode::Fallback { urls } => P2pRelayMode::Fallback { urls: urls.clone() },
    });
    if let Some(addr) = config.bind_addr {
        out = out.with_bind_addr(addr);
    }
    out.external_addrs.clone_from(&config.external_addrs);
    out
}

/// A bound endpoint and the limits it was bound with, which its dials with
/// default limits keep (as iroh's endpoint-wide transport config always did).
#[derive(Clone)]
pub(crate) struct LocalEndpoint {
    endpoint: IrohEndpoint,
    transport: TransportLimits,
}

impl Deref for LocalEndpoint {
    type Target = IrohEndpoint;

    fn deref(&self) -> &IrohEndpoint {
        &self.endpoint
    }
}

/// Bind an endpoint as `config` says; with [`RelayMode::Fallback`] its
/// fallback relays join once its own fail it (`switchy_p2p` watches them).
pub(crate) async fn bind(config: &BindConfig) -> io::Result<LocalEndpoint> {
    check(config)?;
    Ok(LocalEndpoint {
        endpoint: IrohEndpoint::bind(&iroh_config(config)).await?,
        transport: config.transport,
    })
}

/// The limits a dial asking for `dial` runs with on an endpoint bound with
/// `bound`: default limits keep the bound ones, any others replace them
/// whole.
fn dial_limits(bound: &TransportLimits, dial: &TransportLimits) -> TransportLimits {
    if *dial == TransportLimits::default() {
        *bound
    } else {
        *dial
    }
}

/// Accept exactly `alpns` from now on. A closed endpoint has nothing to
/// accept, so replacing its ALPNs is not an error (even when it closes
/// while they are replaced).
pub(crate) fn set_alpns(endpoint: &IrohEndpoint, alpns: Vec<Vec<u8>>) -> io::Result<()> {
    match endpoint.set_protocols(alpns) {
        Err(error) if error.kind() == io::ErrorKind::NotConnected => Ok(()),
        other => other,
    }
}

/// The plug-rt key of a `switchy_p2p` peer.
pub(crate) fn public_key(id: &PeerId) -> io::Result<iroh_base::PublicKey> {
    iroh_base::PublicKey::from_bytes(id.as_bytes())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
}

pub(crate) fn peer_addr(addr: &WireAddr) -> Result<PeerAddr, ConnectError> {
    let id = PeerId::from_bytes(&addr.id).map_err(dial_error)?;
    Ok(addr
        .ips
        .iter()
        .map(|ip| AddrHint::Direct(*ip))
        .chain(addr.relays.iter().cloned().map(AddrHint::Relay))
        .fold(PeerAddr::new(id), PeerAddr::with_hint))
}

pub(crate) fn wire_addr(addr: &PeerAddr) -> WireAddr {
    WireAddr {
        id: *addr.id.as_bytes(),
        ips: addr.direct().collect(),
        relays: addr.relays().map(ToOwned::to_owned).collect(),
    }
}

pub(crate) fn relay_info(endpoint: &IrohEndpoint) -> RelayInfo {
    let status = endpoint.status();
    RelayInfo {
        home: status
            .relays
            .iter()
            .filter(|relay| relay.home)
            .map(|relay| (relay.url.clone(), relay.connected))
            .collect(),
        addr_relays: status.addr.relays().map(ToOwned::to_owned).collect(),
        latencies: status
            .relays
            .iter()
            .filter_map(|relay| Some((relay.url.clone(), relay.latency?)))
            .collect(),
        preferred: status
            .relays
            .iter()
            .find(|relay| relay.preferred)
            .map(|relay| relay.url.clone()),
    }
}

pub(crate) fn paths(connection: &IrohConnection) -> Vec<PathInfo> {
    connection
        .routes()
        .into_iter()
        .map(|route| PathInfo {
            relay: route.kind.is_relayed(),
            remote: route.remote,
            rtt: route.rtt.unwrap_or_default(),
            selected: route.selected,
        })
        .collect()
}

/// `observer`'s history and `details` in their wire form.
pub(crate) fn observation<E: Clone + Send + serde::Serialize + 'static>(
    observer: &switchy_p2p::observe::Observer<E>,
    details: switchy_p2p::observe::Details,
) -> Observation {
    Observation {
        events: observer.history().into_iter().map(observed_event).collect(),
        details: details
            .into_iter()
            .map(|(name, value)| (name, detail(value)))
            .collect(),
    }
}

/// An event as its name and fields: `switchy_p2p` tags each with `event`.
fn observed_event<E: serde::Serialize>(
    observed: switchy_p2p::observe::Observed<E>,
) -> ObservedEvent {
    let mut fields = match serde_json::to_value(&observed.event) {
        Ok(serde_json::Value::Object(fields)) => fields,
        Ok(value) => serde_json::Map::from_iter([("value".to_owned(), value)]),
        Err(error) => serde_json::Map::from_iter([("error".to_owned(), error.to_string().into())]),
    };
    let kind = match fields.remove("event") {
        Some(serde_json::Value::String(kind)) => kind,
        _ => "unknown".to_owned(),
    };
    ObservedEvent {
        seq: observed.seq,
        at: observed.at,
        uptime: observed.uptime,
        kind,
        fields,
    }
}

fn detail(value: switchy_p2p::observe::Detail) -> Detail {
    use switchy_p2p::observe::Detail as P2p;
    match value {
        P2p::Text(text) => Detail::Text(text),
        P2p::Flag(flag) => Detail::Flag(flag),
        P2p::Count(count) => Detail::Count(count),
        P2p::Number(number) => Detail::Number(number),
        P2p::Bytes(bytes) => Detail::Bytes(bytes),
        P2p::Rate(rate) => Detail::Rate(rate),
        P2p::Duration(duration) => Detail::Duration(duration),
        P2p::Addr(addr) => Detail::Addr(addr),
        P2p::List(items) => Detail::List(items.into_iter().map(detail).collect()),
        P2p::Map(entries) => Detail::Map(
            entries
                .into_iter()
                .map(|(name, value)| (name, detail(value)))
                .collect(),
        ),
        // A kind newer than this mapping still shows.
        other => Detail::Text(format!("{other:?}")),
    }
}

pub(crate) fn incoming_addr(incoming: &IrohIncoming) -> IncomingAddr {
    match incoming.remote() {
        switchy_p2p::IncomingAddr::Direct(addr) => IncomingAddr::Ip { addr },
        switchy_p2p::IncomingAddr::Relayed { peer } => IncomingAddr::Relay {
            endpoint_id: *peer.as_bytes(),
        },
        _ => IncomingAddr::Other,
    }
}

/// Dial `addr` on `alpn` from `endpoint` and complete the handshake, with
/// `transport` or, when it is the default, the endpoint's bound limits.
pub(crate) async fn connect(
    endpoint: &LocalEndpoint,
    addr: &WireAddr,
    alpn: &[u8],
    transport: &TransportLimits,
) -> Result<IrohConnection, ConnectError> {
    let transport = dial_limits(&endpoint.transport, transport);
    endpoint
        .connect(&peer_addr(addr)?, alpn, &limits(&transport))
        .await
        .map_err(connect_error)
}

/// Complete an incoming connection's handshake.
pub(crate) async fn accept(incoming: IrohIncoming) -> Result<IrohConnection, ConnectError> {
    incoming.accept().await.map_err(connect_error)
}

/// A send stream's `stopped` outcome.
pub(crate) fn stopped_outcome(
    outcome: Result<Option<u64>, switchy_p2p::CloseReason>,
) -> Result<Option<u64>, CloseReason> {
    outcome.map_err(close_reason)
}

/// A stream read or write failure with the [`io::ErrorKind`] plug-rt has
/// always reported (QUIC's own: a peer's reset or stop is `ConnectionReset`,
/// a lost connection or closed stream `NotConnected`) where `switchy_p2p`
/// reports others; its [`switchy_p2p::StreamError`] stays inside.
pub(crate) fn stream_error(error: io::Error) -> io::Error {
    use switchy_p2p::StreamError;
    let Some(stream) = StreamError::of(&error) else {
        return error;
    };
    let kind = match stream {
        StreamError::Reset { .. } | StreamError::Stopped { .. } => io::ErrorKind::ConnectionReset,
        _ => io::ErrorKind::NotConnected,
    };
    if kind == error.kind() {
        error
    } else {
        io::Error::new(kind, stream.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_default_dial_keeps_the_bound_limits_and_others_replace_them() {
        let bound = TransportLimits {
            max_concurrent_bidi_streams: Some(33),
            receive_window: Some(8 << 20),
            ..TransportLimits::default()
        };
        assert_eq!(dial_limits(&bound, &TransportLimits::default()), bound);
        let dial = TransportLimits {
            max_idle_timeout: Some(Duration::from_secs(5)),
            ..TransportLimits::default()
        };
        assert_eq!(dial_limits(&bound, &dial), dial);
        assert_eq!(
            dial_limits(&TransportLimits::default(), &TransportLimits::default()),
            TransportLimits::default()
        );
    }
}
