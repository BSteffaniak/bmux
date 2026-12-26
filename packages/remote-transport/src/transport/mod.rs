//! Iroh (QUIC) transport.
//!
//! The ALPNs, endpoint configuration, and path reporting, over plug-rt's
//! QUIC endpoints (`bmux_plugin_runtime::rt::quic`). [`manager`] keeps one
//! endpoint per connecting process and one connection per host; [`delegation`]
//! proves a device on a connection dialed from a key of the process's own.
//! Accepting connections (the host's listener) belongs to whoever serves them.
pub mod delegation;
pub mod forward;
pub mod links;
pub mod manager;
pub mod share;
pub mod tunnel;

use crate::relay::RelayPolicy;
use bmux_error::Result;
use bmux_plugin_runtime::rt::quic;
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
    /// The device did not say who it is in time; try again. Devices from
    /// before this code take it for a connection that failed, and do.
    pub const LATE: u32 = 408;
    /// No pairing session is open.
    pub const NO_PAIRING: u32 = 404;
    /// The host is at a connection or stream limit; try again later.
    pub const BUSY: u32 = 429;
    /// Hosting stopped.
    pub const STOPPING: u32 = 503;
    /// Normal close.
    pub const DONE: u32 = 0;
}

/// The endpoint configuration for `secret` under the relay policy, bound
/// only to `bind_addr` when set, advertising `external_addrs`.
#[must_use]
pub fn config(
    secret: &quic::SecretKey,
    relay: &RelayPolicy,
    bind_addr: Option<SocketAddr>,
    external_addrs: &[SocketAddr],
) -> quic::EndpointConfig {
    quic::EndpointConfig {
        relay: crate::relay::endpoint_mode(relay),
        bind_addr,
        external_addrs: external_addrs.to_vec(),
        ..quic::EndpointConfig::new(secret.clone())
    }
}

/// Where to dial a host: its pinned key plus address and relay hints. A
/// relay hint [`crate::relay::relay_hint_allowed`] refuses is left out.
///
/// # Errors
///
/// Fails when `relay` isn't a valid relay URL.
pub fn endpoint_addr(
    host_key: quic::PublicKey,
    addrs: &[SocketAddr],
    relay: Option<&str>,
) -> Result<quic::EndpointAddr> {
    let mut addr = quic::EndpointAddr::new(host_key);
    for direct in addrs {
        addr = addr.with_ip_addr(*direct);
    }
    if let Some(relay) = relay {
        let url = relay.parse()?;
        if crate::relay::relay_hint_allowed(relay) {
            addr = addr.with_relay_url(url);
        }
    }
    Ok(addr)
}

/// `direct` or `relay` for the selected path, with its RTT.
///
/// iroh records the selection from the transmit addresses, which the
/// accepting side may never match to one of its paths; with no selection the
/// open path is reported instead, a direct one first.
#[must_use]
pub fn path_of(connection: &quic::Connection) -> (&'static str, Option<Duration>) {
    let paths = connection.paths();
    paths
        .iter()
        .find(|path| path.selected)
        .or_else(|| paths.iter().find(|path| !path.relay))
        .or_else(|| paths.first())
        .map_or(("unknown", None), |path| {
            (if path.relay { "relay" } else { "direct" }, Some(path.rtt))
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
pub fn paths_of(connection: &quic::Connection) -> Vec<PathInfo> {
    let mut paths: Vec<_> = connection
        .paths()
        .into_iter()
        .map(|path| PathInfo {
            kind: if path.relay { "relay" } else { "direct" },
            remote: path.remote,
            rtt: path.rtt,
            selected: path.selected,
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
