//! Iroh (QUIC) transport.
//!
//! The ALPNs, endpoint construction, and path reporting. [`manager`] keeps one
//! endpoint per connecting process and one connection per host; [`delegation`]
//! proves a device on a connection dialed from a key of the process's own.
//! Accepting connections (the host's listener) belongs to whoever serves them.
pub mod delegation;
pub mod forward;
pub mod manager;
pub mod tunnel;

use crate::relay::RelayPolicy;
use bmux_error::Result;
use std::net::SocketAddr;
use std::time::Duration;

/// Paired devices' bmux streams. The peer's endpoint key must be an active
/// device. Kept for devices from before `bmux/session/2`.
pub const SESSION_ALPN: &[u8] = b"bmux/session/1";
/// Paired devices' bmux streams from an endpoint key of the connecting
/// process's own, which an active device vouches for first (see
/// [`delegation`]).
pub const SESSION_V2_ALPN: &[u8] = b"bmux/session/2";
/// The pairing exchange, accepted only while a pairing session is open.
pub const PAIR_ALPN: &[u8] = b"bmux/pair/1";
/// Byte streams to services on the host (see [`forward`]), from an endpoint
/// key a paired device vouches for, as on `bmux/session/2`.
pub const FORWARD_ALPN: &[u8] = b"bmux/forward/1";

/// Application close codes on QUIC connections.
pub mod close {
    /// The device key is not an active paired device.
    pub const NOT_PAIRED: u32 = 401;
    /// The device was revoked while connected.
    pub const REVOKED: u32 = 403;
    /// No pairing session is open.
    pub const NO_PAIRING: u32 = 404;
    /// The host is at a connection or stream limit; try again later.
    pub const BUSY: u32 = 429;
    /// Hosting stopped.
    pub const STOPPING: u32 = 503;
    /// Normal close.
    pub const DONE: u32 = 0;
}

/// An endpoint builder for `secret` under the relay policy, bound only to
/// `bind_addr` when set, advertising `external_addrs`.
///
/// # Errors
///
/// Fails when a custom relay URL doesn't parse or iroh rejects `bind_addr`.
pub fn builder(
    secret: &iroh::SecretKey,
    relay: &RelayPolicy,
    bind_addr: Option<SocketAddr>,
    external_addrs: &[SocketAddr],
) -> Result<iroh::endpoint::Builder> {
    let builder = iroh::Endpoint::builder(iroh::endpoint::presets::N0).secret_key(secret.clone());
    let mut builder = relay.apply(builder)?;
    if let Some(addr) = bind_addr {
        builder = builder.clear_ip_transports().bind_addr(addr)?;
    }
    for addr in external_addrs {
        builder = builder.external_addr(*addr);
    }
    Ok(builder)
}

/// Where to dial a host: its pinned key plus address and relay hints.
///
/// # Errors
///
/// Fails when `relay` isn't a valid relay URL.
pub fn endpoint_addr(
    host_key: iroh::PublicKey,
    addrs: &[SocketAddr],
    relay: Option<&str>,
) -> Result<iroh::EndpointAddr> {
    let mut addr = iroh::EndpointAddr::new(host_key);
    for direct in addrs {
        addr = addr.with_ip_addr(*direct);
    }
    if let Some(relay) = relay {
        addr = addr.with_relay_url(relay.parse()?);
    }
    Ok(addr)
}

/// `direct` or `relay` for the selected path, with its RTT.
///
/// iroh records the selection from the transmit addresses, which the
/// accepting side may never match to one of its paths; with no selection the
/// open path is reported instead, a direct one first.
pub fn path_of(connection: &iroh::endpoint::Connection) -> (&'static str, Option<Duration>) {
    let paths = connection.paths();
    paths
        .iter()
        .find(iroh::endpoint::Path::is_selected)
        .or_else(|| paths.iter().find(iroh::endpoint::Path::is_ip))
        .or_else(|| paths.iter().next())
        .map_or(("unknown", None), |path| {
            (
                if path.is_relay() { "relay" } else { "direct" },
                Some(path.rtt()),
            )
        })
}

/// One open network path of a connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathInfo {
    /// `direct` or `relay`.
    pub kind: &'static str,
    /// The peer's address on this path: an IP socket address or a relay URL.
    pub remote: String,
    /// QUIC's smoothed RTT estimate for this path.
    pub rtt: Duration,
    /// Whether application data uses this path.
    pub selected: bool,
}

/// Every open path of `connection`, the selected one first, then by RTT.
///
/// iroh sends data on a direct path whenever one works and keeps the relay as
/// a backup, even when the relay's RTT is lower; this shows both.
#[must_use]
pub fn paths_of(connection: &iroh::endpoint::Connection) -> Vec<PathInfo> {
    let mut paths: Vec<_> = connection
        .paths()
        .iter()
        .map(|path| PathInfo {
            kind: if path.is_relay() { "relay" } else { "direct" },
            remote: match path.remote_addr() {
                iroh::TransportAddr::Ip(addr) => addr.to_string(),
                iroh::TransportAddr::Relay(url) => url.to_string(),
                other => format!("{other:?}"),
            },
            rtt: path.rtt(),
            selected: path.is_selected(),
        })
        .collect();
    paths.sort_by_key(|path| (!path.selected, path.rtt));
    paths
}

/// One line per path: `direct 192.0.2.7:7443 rtt 41ms (selected)`.
#[must_use]
pub fn describe_paths(paths: &[PathInfo]) -> Vec<String> {
    paths
        .iter()
        .map(|path| {
            format!(
                "{} {} rtt {}ms{}",
                path.kind,
                path.remote,
                path.rtt.as_millis(),
                if path.selected { " (selected)" } else { "" }
            )
        })
        .collect()
}
