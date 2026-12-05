//! Iroh glue shared by the bundled `rt::quic` facade and the host side of
//! the boundary (only in images that drive endpoints themselves).
use super::quic_wire::{
    BindConfig, CloseReason, ConnectError, ConnectStage, IncomingAddr, PathInfo, RelayInfo,
    RelayMode, TransportLimits, WireAddr,
};
use iroh::Watcher as _;
use iroh::endpoint::{ConnectionError, VarInt};
use std::io;

pub(crate) fn other(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

pub(crate) fn varint(code: u64) -> io::Result<VarInt> {
    VarInt::from_u64(code)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "QUIC code out of range"))
}

pub(crate) fn close_reason(error: &ConnectionError) -> CloseReason {
    match error {
        ConnectionError::ApplicationClosed(close) => CloseReason::ApplicationClosed {
            code: close.error_code.into_inner(),
            reason: close.reason.to_vec(),
        },
        ConnectionError::ConnectionClosed(close) => CloseReason::ConnectionClosed {
            code: u64::from(close.error_code),
            reason: close.reason.to_vec(),
        },
        ConnectionError::TransportError(error) => CloseReason::TransportError {
            code: u64::from(error.code),
            reason: error.reason.clone(),
        },
        ConnectionError::LocallyClosed => CloseReason::LocallyClosed,
        ConnectionError::TimedOut => CloseReason::TimedOut,
        ConnectionError::Reset => CloseReason::Reset,
        ConnectionError::VersionMismatch => CloseReason::VersionMismatch,
        other => CloseReason::Other {
            message: other.to_string(),
        },
    }
}

pub(crate) fn connecting_error(error: &iroh::endpoint::ConnectingError) -> ConnectError {
    let closed = match error {
        iroh::endpoint::ConnectingError::ConnectionError { source, .. } => {
            Some(close_reason(source))
        }
        _ => None,
    };
    ConnectError {
        stage: ConnectStage::Handshake,
        closed,
        message: format!("{error:#}"),
    }
}

pub(crate) fn dial_error(error: impl std::fmt::Display) -> ConnectError {
    ConnectError {
        stage: ConnectStage::Dial,
        closed: None,
        message: format!("{error:#}"),
    }
}

pub(crate) fn transport_config(
    limits: &TransportLimits,
) -> Option<iroh::endpoint::QuicTransportConfig> {
    if *limits == TransportLimits::default() {
        return None;
    }
    let mut builder = iroh::endpoint::QuicTransportConfig::builder();
    if let Some(timeout) = limits.max_idle_timeout {
        builder = builder.max_idle_timeout(timeout.try_into().ok());
    }
    if let Some(count) = limits.max_concurrent_bidi_streams {
        builder = builder.max_concurrent_bidi_streams(VarInt::from_u32(count));
    }
    if let Some(count) = limits.max_concurrent_uni_streams {
        builder = builder.max_concurrent_uni_streams(VarInt::from_u32(count));
    }
    if let Some(window) = limits.receive_window {
        builder = builder.receive_window(VarInt::from_u32(window));
    }
    Some(builder.build())
}

pub(crate) fn builder(config: &BindConfig) -> io::Result<iroh::endpoint::Builder> {
    let secret = iroh::SecretKey::from_bytes(&config.secret.0);
    let mut builder = iroh::Endpoint::builder(iroh::endpoint::presets::N0).secret_key(secret);
    builder = match &config.relay {
        RelayMode::Default => builder,
        RelayMode::Disabled => builder.clear_address_lookup().clear_relay_transports(),
        RelayMode::Custom { urls } => {
            let urls = urls
                .iter()
                .map(|url| url.parse::<iroh::RelayUrl>())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
            builder
                .clear_address_lookup()
                .relay_mode(iroh::RelayMode::Custom(iroh::RelayMap::from_iter(urls)))
        }
    };
    if let Some(addr) = config.bind_addr {
        builder = builder
            .clear_ip_transports()
            .bind_addr(addr)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
    }
    for addr in &config.external_addrs {
        builder = builder.external_addr(*addr);
    }
    if !config.alpns.is_empty() {
        builder = builder.alpns(config.alpns.clone());
    }
    if let Some(transport) = transport_config(&config.transport) {
        builder = builder.transport_config(transport);
    }
    Ok(builder)
}

pub(crate) fn endpoint_addr(addr: &WireAddr) -> Result<iroh::EndpointAddr, String> {
    let id = iroh::PublicKey::from_bytes(&addr.id).map_err(|error| error.to_string())?;
    let mut out = iroh::EndpointAddr::new(id);
    for ip in &addr.ips {
        out = out.with_ip_addr(*ip);
    }
    for relay in &addr.relays {
        out = out.with_relay_url(relay.parse().map_err(|error| format!("{error}"))?);
    }
    Ok(out)
}

pub(crate) fn wire_addr(addr: &iroh::EndpointAddr) -> WireAddr {
    WireAddr {
        id: *addr.id.as_bytes(),
        ips: addr.ip_addrs().copied().collect(),
        relays: addr.relay_urls().map(ToString::to_string).collect(),
    }
}

pub(crate) fn relay_info(endpoint: &iroh::Endpoint) -> RelayInfo {
    let home = endpoint
        .home_relay_status()
        .get()
        .iter()
        .map(|relay| (relay.url().to_string(), relay.is_connected()))
        .collect();
    let report = endpoint.net_report().get();
    RelayInfo {
        home,
        addr_relays: endpoint
            .addr()
            .relay_urls()
            .map(ToString::to_string)
            .collect(),
        latencies: report.as_ref().map_or_else(Vec::new, |report| {
            report
                .relay_latency
                .iter()
                .map(|(_, url, latency)| (url.to_string(), latency))
                .collect()
        }),
        preferred: report
            .as_ref()
            .and_then(|report| report.preferred_relay.as_ref())
            .map(ToString::to_string),
    }
}

pub(crate) fn paths(connection: &iroh::endpoint::Connection) -> Vec<PathInfo> {
    connection
        .paths()
        .iter()
        .map(|path| PathInfo {
            relay: path.is_relay(),
            remote: match path.remote_addr() {
                iroh::TransportAddr::Ip(addr) => addr.to_string(),
                iroh::TransportAddr::Relay(url) => url.to_string(),
                other => format!("{other:?}"),
            },
            rtt: path.rtt(),
            selected: path.is_selected(),
        })
        .collect()
}

pub(crate) fn incoming_addr(incoming: &iroh::endpoint::Incoming) -> IncomingAddr {
    match incoming.remote_addr() {
        iroh::endpoint::IncomingAddr::Ip(addr) => IncomingAddr::Ip { addr },
        iroh::endpoint::IncomingAddr::Relay { endpoint_id, .. } => IncomingAddr::Relay {
            endpoint_id: *endpoint_id.as_bytes(),
        },
        _ => IncomingAddr::Other,
    }
}

/// Dial `addr` on `alpn` from `endpoint` and complete the handshake.
pub(crate) async fn connect(
    endpoint: &iroh::Endpoint,
    addr: &WireAddr,
    alpn: &[u8],
    transport: &TransportLimits,
) -> Result<iroh::endpoint::Connection, ConnectError> {
    let addr = endpoint_addr(addr).map_err(dial_error)?;
    let mut options = iroh::endpoint::ConnectOptions::new();
    if let Some(config) = transport_config(transport) {
        options = options.with_transport_config(config);
    }
    let connecting = endpoint
        .connect_with_opts(addr, alpn, options)
        .await
        .map_err(dial_error)?;
    connecting.await.map_err(|error| connecting_error(&error))
}

/// A send stream's `stopped` outcome.
pub(crate) fn stopped_outcome(
    outcome: Result<Option<VarInt>, iroh::endpoint::StoppedError>,
) -> Result<Option<u64>, CloseReason> {
    match outcome {
        Ok(code) => Ok(code.map(VarInt::into_inner)),
        Err(iroh::endpoint::StoppedError::ConnectionLost(error)) => Err(close_reason(&error)),
        Err(error) => Err(CloseReason::Other {
            message: error.to_string(),
        }),
    }
}
