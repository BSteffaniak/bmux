//! The connecting side of `bmux/pair/1`.
use super::protocol::{self, DeviceMessage, HostMessage};
use crate::link::PairingLink;
use crate::transport::PAIR_ALPN;
use crate::transport::links;
use crate::transport::manager::{ConnectionManager, HostRoute, refusal, unsupported_protocol};
use crate::trust::Role;
use bmux_error::{Result, bail};
use std::time::Duration;
use switchy_connect::homes::{Dialed, Retried, RetryError};
use switchy_uuid::Uuid;

const DIAL_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paired {
    pub principal: Uuid,
    pub host_name: String,
    /// The role the owner granted.
    pub role: Role,
    /// How the pairing reached the host.
    pub route: PairRoute,
}

/// The route a pairing went over.
///
/// Pairing runs on a plain connection from the device key's endpoint, to
/// the addresses and relay the pairing link names (the host's primary
/// home). When that dial fails for the route (the host or its relay could
/// not be reached, not a refusal), it is tried once more through this
/// device's standby home: bmux's relays under `auto`, a custom policy's
/// `standby` relays, where the host homes an endpoint of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairRoute {
    /// `primary`, or the standby home's name (`bmux`, `standby`).
    pub home: String,
    /// The relay the dial named, when it named one.
    pub relay: Option<String>,
    /// Why the primary route failed, when the pairing went through the
    /// standby home.
    pub primary_failure: Option<String>,
}

impl PairRoute {
    /// The route as a sentence's object: `the primary route` or
    /// `bmux's relay https://...`.
    #[must_use]
    pub fn describe(&self) -> String {
        match (&self.primary_failure, &self.relay) {
            (None, _) => "the primary route".to_owned(),
            (Some(_), Some(relay)) => format!("the {} relay {relay}", self.home),
            (Some(_), None) => format!("the {} home", self.home),
        }
    }
}

/// Whether a failed pairing dial may go better over another route: the
/// host was not reached, rather than reached and refusing (the pairing
/// ALPN while no pairing is open, or a close code).
fn route_failure(error: &bmux_error::Error) -> bool {
    !unsupported_protocol(error) && links::close_code(error).is_none()
}

/// Dial the host for pairing: over the link's route, then once through
/// the standby home when that fails for the route
/// ([`Homes::dial_with_retry`](switchy_connect::homes::Homes::dial_with_retry)).
async fn dial(
    manager: &ConnectionManager,
    link: &PairingLink,
) -> Result<(bmux_plugin_runtime::rt::quic::Connection, PairRoute)> {
    let primary = HostRoute {
        host_key: link.host_key,
        addrs: link.addrs.clone(),
        relay: link.relay.clone(),
    };
    let dialed = manager
        .homes()
        .dial_with_retry(
            &links::peer_addr(&primary),
            |error, retry| {
                if !route_failure(error) {
                    return false;
                }
                switchy_log::info!(
                    host = %link.host_key.fmt_short(),
                    primary_relay = ?link.relay,
                    error = %format!("{error:#}"),
                    home = retry.home.as_str(),
                    relay = %retry.relay,
                    "connections.pair.retry_standby"
                );
                true
            },
            |addr| {
                let route = HostRoute {
                    addrs: addr.direct().collect(),
                    relay: addr.relays().next().map(ToOwned::to_owned),
                    ..primary.clone()
                };
                // Boxed: the dial's future (the device endpoint's bind, then
                // the QUIC connect) nests deep enough that inlining it into
                // the retry's future, and that into this function's, takes
                // its layout past the compiler's query depth limit.
                async move { Box::pin(manager.dial(&route, PAIR_ALPN, DIAL_TIMEOUT)).await }
            },
        )
        .await;
    match dialed {
        Ok(Dialed {
            value: connection,
            retried: None,
        }) => {
            switchy_log::info!(
                host = %link.host_key.fmt_short(),
                relay = ?link.relay,
                "connections.pair.route_primary"
            );
            Ok((
                connection,
                PairRoute {
                    home: "primary".to_owned(),
                    relay: link.relay.clone(),
                    primary_failure: None,
                },
            ))
        }
        Ok(Dialed {
            value: connection,
            retried: Some(Retried { retry, first }),
        }) => Ok((
            connection,
            PairRoute {
                home: retry.home,
                relay: Some(retry.relay),
                primary_failure: Some(format!("{first:#}")),
            },
        )),
        Err(RetryError::NotRetried(error)) => Err(error),
        Err(RetryError::Retried { retried, error }) => Err(error.context(format!(
            "could not pair through the {} relay {} either, after the primary route failed: {:#}",
            retried.retry.home, retried.retry.relay, retried.first
        ))),
    }
}

/// Prove the link secret, show the phrase through `show_phrase`, and wait
/// for the owner's decision (pushed by the host; no polling).
///
/// The host is dialed over the link's route, and once more through the
/// standby home when that fails for the route ([`PairRoute`]).
///
/// # Errors
///
/// Fails when the host can't be dialed on either route, the exchange fails or the stream
/// ends early, the host answers with a different phrase or an unexpected
/// message, or the host refuses the request.
pub async fn pair(
    manager: &ConnectionManager,
    device_key: bmux_plugin_runtime::rt::quic::PublicKey,
    link: &PairingLink,
    device_name: &str,
    role: Role,
    show_phrase: impl FnOnce(&str) + Send,
) -> Result<Paired> {
    let (connection, route) = dial(manager, link).await?;
    let transcript = protocol::transcript(&link.host_key, &device_key, &link.secret, role);
    let hello = DeviceMessage::Hello {
        version: protocol::VERSION,
        role,
        device_name: protocol::sanitize_name(device_name),
        proof: protocol::hex(&protocol::proof(&link.secret, &transcript)),
    };
    let expected_phrase = protocol::phrase(&link.secret, &transcript);
    let exchange = async {
        let (mut send, mut recv) = connection.open_bi().await?;
        protocol::write_frame(&mut send, &hello).await?;
        let first: HostMessage = protocol::read_frame(&mut recv).await?;
        Ok::<_, bmux_error::Error>((send, recv, first))
    };
    let (send, mut recv, first) = match exchange.await {
        Ok(result) => result,
        Err(error) => {
            if let Some(reason) = refusal(&connection) {
                return Err(bmux_error::Error::msg(reason));
            }
            return Err(error.context("pairing exchange failed"));
        }
    };
    match first {
        HostMessage::Pending { phrase } => {
            if phrase != expected_phrase {
                connection.close(0, b"phrase mismatch");
                bail!("the host answered with a different phrase; pairing stopped");
            }
            show_phrase(&phrase);
        }
        HostMessage::Refused { reason } => bail!("pairing refused: {}", reason.describe()),
        HostMessage::Approved { .. } => bail!("unexpected pairing message"),
    }
    let outcome = {
        let _send = send;
        protocol::read_frame::<HostMessage>(&mut recv).await
    };
    connection.close(0, b"done");
    match outcome? {
        HostMessage::Approved {
            principal,
            host_name,
            role,
        } => {
            manager.paired(&link.host_key).await;
            Ok(Paired {
                principal,
                host_name,
                role,
                route,
            })
        }
        HostMessage::Refused { reason } => bail!("pairing refused: {}", reason.describe()),
        HostMessage::Pending { .. } => bail!("unexpected pairing message"),
    }
}
