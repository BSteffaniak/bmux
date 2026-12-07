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

fn relay_urls(urls: &[String]) -> io::Result<Vec<iroh::RelayUrl>> {
    urls.iter()
        .map(|url| url.parse::<iroh::RelayUrl>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))
}

pub(crate) fn builder(config: &BindConfig) -> io::Result<iroh::endpoint::Builder> {
    let secret = iroh::SecretKey::from_bytes(&config.secret.0);
    let mut builder = iroh::Endpoint::builder(iroh::endpoint::presets::N0).secret_key(secret);
    builder = match &config.relay {
        RelayMode::Default => builder,
        // The fallback relays join only once the default ones fail
        // ([`bind`]); checked here so a bad URL fails the bind.
        RelayMode::Fallback { urls } => {
            relay_urls(urls)?;
            builder
        }
        RelayMode::Disabled => builder.clear_address_lookup().clear_relay_transports(),
        RelayMode::Custom { urls } => {
            builder
                .clear_address_lookup()
                .relay_mode(iroh::RelayMode::Custom(iroh::RelayMap::from_iter(
                    relay_urls(urls)?,
                )))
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

/// Bind an endpoint as `config` says, watching its relays when it has
/// fallback ones ([`RelayMode::Fallback`]).
pub(crate) async fn bind(config: &BindConfig) -> io::Result<iroh::Endpoint> {
    let endpoint = builder(config)?
        .bind()
        .await
        .map_err(|error| other(format_args!("{error:#}")))?;
    if let RelayMode::Fallback { urls } = &config.relay {
        let urls = relay_urls(urls)?;
        let watched = endpoint.clone();
        drop(switchy_async::task::spawn(async move {
            fall_back(&watched, urls, FALLBACK_AFTER).await;
        }));
    }
    Ok(endpoint)
}

/// How long an endpoint may go without a connected home relay before its
/// fallback relays join.
const FALLBACK_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// Whether the home relays fail the endpoint: none is connected.
fn unserved(relays: &[iroh::endpoint::RelayStatus]) -> bool {
    !relays.iter().any(iroh::endpoint::RelayStatus::is_connected)
}

/// Whether a home relay refuses the endpoint.
fn refused(relays: &[iroh::endpoint::RelayStatus]) -> bool {
    relays
        .iter()
        .any(|relay| relay.auth_denied_reason().is_some())
}

/// Add `fallback` to `endpoint`'s relays once its own fail it (it has had
/// no connected home relay for `after`, or one refuses it), and drop each
/// relay that refuses it; until the endpoint closes.
///
/// iroh makes the relay it measures as nearest its home among those that
/// answer, so with the fallback relays added it moves to them while the
/// default ones are unreachable, and may stay there after they return. A
/// relay that refuses the endpoint still answers its latency probes, so it
/// is dropped rather than outranked.
async fn fall_back(
    endpoint: &iroh::Endpoint,
    fallback: Vec<iroh::RelayUrl>,
    after: std::time::Duration,
) {
    let mut status = endpoint.home_relay_status();
    let mut added = false;
    // Relays that refused the endpoint, each reported once.
    let mut refusing = std::collections::BTreeSet::new();
    loop {
        let relays = status.get();
        for relay in &relays {
            let Some(reason) = relay.auth_denied_reason() else {
                continue;
            };
            if !refusing.insert(relay.url().clone()) {
                continue;
            }
            switchy_log::warn!(relay = %relay.url(), reason, "quic.relay.refused");
            if !fallback.contains(relay.url()) {
                endpoint.remove_relay(relay.url()).await;
            }
        }
        // Unreachable relays get a while to come back first.
        if !added
            && (refused(&relays) || (unserved(&relays) && !served_within(&mut status, after).await))
        {
            if endpoint.is_closed() {
                return;
            }
            for url in &fallback {
                let mut config = iroh::RelayConfig::from(url.clone());
                // Fallback relays need not run QUIC address discovery.
                config.quic = None;
                endpoint
                    .insert_relay(url.clone(), std::sync::Arc::new(config))
                    .await;
            }
            added = true;
            switchy_log::info!(relays = ?fallback, "quic.relay.fallback");
            continue;
        }
        if status.updated().await.is_err() {
            // The endpoint closed.
            return;
        }
    }
}

/// Whether a home relay connects within `after`; `false` as soon as one
/// refuses the endpoint, or the endpoint closes.
async fn served_within(
    status: &mut impl iroh::Watcher<Value = Vec<iroh::endpoint::RelayStatus>>,
    after: std::time::Duration,
) -> bool {
    switchy_async::time::timeout(after, async {
        loop {
            let relays = status.get();
            if refused(&relays) {
                return false;
            }
            if !unserved(&relays) {
                return true;
            }
            if status.updated().await.is_err() {
                return false;
            }
        }
    })
    .await
    .unwrap_or(false)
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

#[cfg(test)]
mod tests {
    use super::*;
    use iroh_relay::server::{
        Access, AccessControl, ClientRequest, RelayConfig, Server, ServerConfig,
    };
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::Arc;
    use std::time::Duration;

    /// A relay that refuses everyone.
    #[derive(Debug)]
    struct Refuse;

    impl AccessControl for Refuse {
        async fn on_connect(&self, _request: &ClientRequest) -> Access {
            Access::Deny {
                reason: Some("over the limit".to_owned()),
            }
        }
    }

    async fn relay(refuse: bool) -> (Server, iroh::RelayUrl) {
        let mut relay = RelayConfig::new(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
        if refuse {
            relay.access = Arc::new(Refuse);
        }
        let mut config = ServerConfig::default();
        config.relay = Some(relay);
        let server = Server::spawn(config).await.unwrap();
        let url = format!("http://{}", server.http_addr().unwrap())
            .parse()
            .unwrap();
        (server, url)
    }

    /// An endpoint whose own relays are `relays`, watched with `fallback`
    /// joining after `after` without one.
    async fn endpoint(
        relays: Vec<iroh::RelayUrl>,
        fallback: &iroh::RelayUrl,
        after: Duration,
    ) -> iroh::Endpoint {
        let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::N0)
            .clear_address_lookup()
            .relay_mode(iroh::RelayMode::Custom(iroh::RelayMap::from_iter(relays)))
            .bind()
            .await
            .unwrap();
        let watched = endpoint.clone();
        let fallback = vec![fallback.clone()];
        drop(switchy_async::task::spawn(async move {
            fall_back(&watched, fallback, after).await;
        }));
        endpoint
    }

    async fn home(endpoint: &iroh::Endpoint) -> Vec<String> {
        switchy_async::time::timeout(Duration::from_secs(20), endpoint.online())
            .await
            .expect("a home relay");
        endpoint
            .home_relay_status()
            .get()
            .iter()
            .map(|relay| relay.url().to_string())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refusing_relay_is_dropped_for_the_fallback() {
        let (_refusing, refusing_url) = relay(true).await;
        let (_fallback, fallback_url) = relay(false).await;
        // Refused: no waiting, however long the wait for an unreachable one.
        let endpoint = endpoint(
            vec![refusing_url.clone()],
            &fallback_url,
            Duration::from_secs(600),
        )
        .await;
        assert_eq!(home(&endpoint).await, [fallback_url.to_string()]);
        // Gone from its relays (removing it finds nothing).
        assert!(endpoint.remove_relay(&refusing_url).await.is_none());
        endpoint.close().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unreachable_relays_get_a_while_then_the_fallback_joins() {
        let (_fallback, fallback_url) = relay(false).await;
        // Nothing listens there.
        let dead: iroh::RelayUrl = "http://127.0.0.1:9".parse().unwrap();
        let endpoint = endpoint(vec![dead.clone()], &fallback_url, Duration::from_secs(1)).await;
        assert_eq!(home(&endpoint).await, [fallback_url.to_string()]);
        // Kept: it may come back.
        assert!(endpoint.remove_relay(&dead).await.is_some());
        endpoint.close().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_serving_relay_keeps_the_fallback_out() {
        let (_own, own_url) = relay(false).await;
        let (_fallback, fallback_url) = relay(false).await;
        // Longer than an endpoint takes to find its first home relay.
        let after = Duration::from_secs(5);
        let bound = std::time::Instant::now();
        let endpoint = endpoint(vec![own_url.clone()], &fallback_url, after).await;
        assert_eq!(home(&endpoint).await, [own_url.to_string()]);
        switchy_async::time::sleep(
            (after + Duration::from_secs(1)).saturating_sub(bound.elapsed()),
        )
        .await;
        assert!(endpoint.remove_relay(&fallback_url).await.is_none());
        endpoint.close().await;
    }
}
