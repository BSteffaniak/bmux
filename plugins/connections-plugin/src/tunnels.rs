//! `forward-tunnels.open`: a target a saved host forwards, offered to a local
//! program as a one-shot loopback port (see
//! [`bmux_remote_transport::transport::tunnel`]).
//!
//! The stream is dialed with this machine's client device key, the one
//! `bmux connect` uses, over the process-wide connection to the host, so a
//! busy page opens many streams on one QUIC connection.
use crate::cli::CLIENT_PROFILE;
use crate::connector::{SavedHostConnector, client_transport, explain};
use crate::identity::DeviceKey;
use crate::transport::manager::{ConnectionManager, HostRoute};
use bmux_connections_plugin_api::forward_tunnels::{Tunnel, TunnelError};
use bmux_remote_transport::transport::forward::{Forwarded, Refusal};
use bmux_remote_transport::transport::tunnel;
use std::fmt::Write as _;
use std::time::Duration;

/// How long reaching the host and asking it for the target may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// How long an offered port waits for its one connection.
const OFFER_WAIT: Duration = Duration::from_secs(10);

fn unreachable(alias: &str, error: bmux_error::Error) -> TunnelError {
    TunnelError::Unreachable {
        reason: format!("{:#}", explain(alias, error)),
    }
}

/// Ask saved host `alias` for `target`: the stream it opens, over this
/// process's connection to it. With a `key`, only if the host has that one: the
/// record that is checked is the one that is dialed, and QUIC holds the host to it.
pub async fn forwarded(
    paths: &bmux_config::ConfigPaths,
    alias: &str,
    key: Option<&str>,
    target: &str,
) -> Result<Forwarded, TunnelError> {
    let connector = SavedHostConnector::new(paths.clone());
    let unreachable = |error| unreachable(alias, error);
    let known = match connector.saved(alias) {
        Ok(Some(known)) if key.is_none_or(|key| key == known.host_key) => known,
        Ok(_) => return Err(TunnelError::HostNotFound),
        Err(error) => return Err(unreachable(error)),
    };
    if connector.is_this_machine(&known) {
        return Err(TunnelError::ThisMachine);
    }
    let host_key = known
        .host_key
        .parse()
        .map_err(|_| unreachable(bmux_error::err!("the saved host key is invalid")))?;
    let device =
        DeviceKey::load_or_create(&paths.state_dir, CLIENT_PROFILE).map_err(unreachable)?;
    let manager = ConnectionManager::shared(
        device.secret(),
        &client_transport(paths).map_err(unreachable)?,
    );
    let route = HostRoute {
        host_key,
        addrs: known.addrs,
        relay: known.relay,
    };
    match manager
        .open_forward(&route, target, CONNECT_TIMEOUT)
        .await
        .map_err(unreachable)?
    {
        Ok(forwarded) => Ok(forwarded),
        Err(Refusal::NotFound) => Err(TunnelError::NotFound),
        Err(Refusal::Forbidden) => Err(TunnelError::Forbidden),
        Err(Refusal::Unavailable(reason)) => Err(TunnelError::Unavailable {
            reason: remote_text(&reason),
        }),
        Err(Refusal::Busy) => Err(TunnelError::Unavailable {
            reason: "the host is serving as many forwarded streams as it allows".to_owned(),
        }),
        // An application's own refusal, which bmux hosts never send.
        Err(refusal) => Err(TunnelError::Unavailable {
            reason: remote_text(&refusal.to_string()),
        }),
    }
}

/// As [`forwarded`], and offer the stream.
pub async fn open(
    paths: &bmux_config::ConfigPaths,
    alias: &str,
    key: Option<&str>,
    target: &str,
) -> Result<Tunnel, TunnelError> {
    let forwarded = forwarded(paths, alias, key, target).await?;
    let datagrams = forwarded.datagrams;
    let (offer, relay) = tunnel::offer(forwarded.stream, OFFER_WAIT)
        .await
        .map_err(|error| unreachable(alias, error))?;
    drop(bmux_plugin_sdk::rt::spawn_named(
        "connections-tunnel",
        relay,
    ));
    Ok(Tunnel {
        address: offer.address.to_string(),
        token: offer.token.iter().fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        }),
        datagrams,
    })
}

/// Text the host chose, safe for the terminal it is eventually printed to.
fn remote_text(text: &str) -> String {
    bmux_cli_output::printable_line(text).into_owned()
}
