//! Share links: an app reached from anywhere, by anyone with its link,
//! through a public relay (`bmux/share/1`).
//!
//! The host dials the relay (so NAT and firewalls don't matter) and keeps
//! one connection open while it shares anything. On a control stream it
//! opens first it publishes and withdraws shares; the relay answers each
//! publish with the share's public URL, `<scheme>://<slug>.<domain>/`. When a
//! browser asks the relay for that name, the relay opens a stream on the
//! host's connection naming the slug, exactly as a forwarded stream names a
//! target ([`super::forward`]): the host decides what the slug reaches (and
//! whether it still may: expiry and revocation are the host's), answers, and
//! the bytes flow. Nothing about the app crosses the control stream but its
//! name.
//!
//! A slug is `<app>-<token>`, the token a hash of the host's endpoint key and
//! a random secret the host keeps per share ([`slug`]). The relay checks it
//! on every publish, so only the host that made a share can publish its
//! slug again (after a reconnect, or after the relay restarted and forgot
//! it), and the same share keeps the same link for as long as it lives.
//!
//! ```text
//! host -> relay   control stream: messages, each a length (u32 BE) and JSON
//!                 {"op":"publish","app":"api","secret":"<32 hex>"}
//!                 {"op":"withdraw","slug":"api-..."}
//! relay -> host   answers in order: published {slug, url} | withdrawn | refused {reason}
//! relay -> host   one stream per visitor connection: a forward request for
//!                 the slug, answered and joined as in `bmux/forward/1`
//! ```
//!
//! The protocol is `switchy_connect`'s publishing
//! ([`switchy_connect::publish`]) with bmux's names on it ([`config`]):
//! `bmux/share/1` connections, slugs tagged `bmux-share-v1`, app names of
//! up to [`MAX_APP`] characters, [`MAX_SHARES_PER_HOST`] shares per host,
//! and visitors' streams asked for as `bmux/forward/1` requests. The relay's
//! side is `switchy_share_relay`'s, configured the same way
//! (`bmux-share-relay`). This module keeps what is bmux's: the relay's
//! address as bmux writes it ([`RelayAddr`]), dialing it over bmux's QUIC,
//! and the text bmux reports.
//!
//! The relay terminates the visitor's HTTPS (it needs a certificate for
//! `*.<domain>`), so it sees the traffic it carries, as any HTTPS proxy
//! does. Run your own relay (`bmux-share-relay`) to keep that in your hands.
use super::forward::{self, Resolve};
use bmux_error::{Context, Result, ensure};
use bmux_plugin_runtime::rt::quic::p2p::P2pConnection;
use bmux_plugin_runtime::rt::{self, quic};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use switchy_connect::Session;
use switchy_connect::forward::ForwardRoute;
use switchy_connect::p2p::P2pSession;
use switchy_connect::publish::{PublishConfig, Publisher, SlugScheme};

pub use switchy_connect::publish::SECRET_LEN;

/// Share links between a host and its relay.
pub const SHARE_ALPN: &[u8] = b"bmux/share/1";

/// What every slug's hash starts with.
const SLUG_TAG: &[u8] = b"bmux-share-v1\0";

/// Characters of a slug's token: 60 bits, so no other host can find a secret
/// that makes the same slug.
pub const TOKEN_LEN: usize = 12;

/// Characters of a long token, which a host asks for per share
/// ([`HostSession::publish_with_token_len`]): 100 bits, and the relay keeps
/// the slug for the host that made it. A relay that predates long tokens
/// answers with [`TOKEN_LEN`].
pub use switchy_connect::publish::LONG_TOKEN_LEN;

/// The token length of `slug` (`<app>-<token>`).
#[must_use]
pub fn token_len_of(slug: &str) -> usize {
    SlugScheme::token_len_of(slug)
}

/// Longest app name in a slug, so the slug stays one DNS label.
pub const MAX_APP: usize = 40;

/// Longest control message.
const MAX_MESSAGE: u32 = 16 * 1024;

/// Most shares one host may publish on a relay.
pub const MAX_SHARES_PER_HOST: usize = 64;

/// How long the relay waits for a host's answer on a visitor's stream.
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);

/// bmux's names on `switchy_connect`'s publishing, for hosts and relays.
///
/// `bmux/share/1` connections, slugs tagged `bmux-share-v1` with
/// 12-character tokens, app names of up to [`MAX_APP`] characters, control
/// messages of up to 16 KiB, [`MAX_SHARES_PER_HOST`] shares per host,
/// visitors' streams asked for as `bmux/forward/1` requests
/// ([`forward::config`]) answered within 20 seconds, and connections closed
/// with [`super::close::DONE`]. A relay is a `switchy_share_relay::ShareRelay`
/// with this configuration.
#[must_use]
pub fn config() -> PublishConfig {
    PublishConfig::new()
        .with_protocol(SHARE_ALPN)
        .with_slugs(
            SlugScheme::new()
                .with_tag(SLUG_TAG)
                .with_token_len(TOKEN_LEN)
                .with_max_name(MAX_APP),
        )
        .with_max_message(MAX_MESSAGE)
        .with_max_per_host(MAX_SHARES_PER_HOST)
        .with_forward(forward::config())
        .with_open_timeout(OPEN_TIMEOUT)
        .with_close(u64::from(super::close::DONE), b"done".to_vec())
}

/// `key` as `switchy_p2p` names peers.
///
/// # Panics
///
/// Never: an iroh key is a valid Ed25519 public key.
#[must_use]
pub fn peer_id(key: &quic::PublicKey) -> switchy_p2p::PeerId {
    switchy_p2p::PeerId::from_bytes(key.as_bytes()).expect("an iroh key is an Ed25519 public key")
}

/// A share connection (a host's to its relay, or the relay's to a host) as
/// a `switchy_connect` session.
#[must_use]
pub fn session(connection: quic::Connection) -> Arc<dyn Session> {
    Arc::new(P2pSession::new(P2pConnection::new(connection)))
}

/// The slug of the share of `app` that `host` made with `secret`.
#[must_use]
pub fn slug(app: &str, host: &quic::PublicKey, secret: &[u8; SECRET_LEN]) -> String {
    config().slugs.slug(app, &peer_id(host), secret)
}

/// Where a relay is: its endpoint key and where to dial it, written
/// `<endpoint-key>@<host>:<port>` (the relay prints it when it starts).
///
/// It may end with `?relay=<iroh relay URL>`: the iroh relay it
/// homes on, for machines whose UDP doesn't reach it (bmux.io's front drops
/// large datagrams), so their traffic goes through that relay rather than
/// whichever one address lookup finds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayAddr {
    pub key: quic::PublicKey,
    /// `host:port`, resolved when dialing.
    pub address: String,
    /// The iroh relay the relay homes on.
    pub relay: Option<String>,
}

impl std::str::FromStr for RelayAddr {
    type Err = bmux_error::Error;

    fn from_str(text: &str) -> Result<Self> {
        let usage = "a relay is <endpoint-key>@<host>:<port>[?relay=<iroh relay URL>]";
        let (text, relay) = match text.trim().split_once('?') {
            Some((text, query)) => {
                let url = query
                    .strip_prefix("relay=")
                    .ok_or_else(|| bmux_error::err!("{usage}"))?;
                ensure!(
                    url.parse::<quic::RelayUrl>().is_ok(),
                    "the relay's iroh relay URL is invalid"
                );
                (text, Some(url.to_owned()))
            }
            None => (text.trim(), None),
        };
        let (key, address) = text
            .split_once('@')
            .ok_or_else(|| bmux_error::err!("{usage}"))?;
        let key = key
            .parse()
            .map_err(|_| bmux_error::err!("the relay's endpoint key is invalid"))?;
        ensure!(
            address
                .rsplit_once(':')
                .is_some_and(|(_, port)| port.parse::<u16>().is_ok()),
            "{usage}"
        );
        Ok(Self {
            key,
            address: address.to_owned(),
            relay,
        })
    }
}

impl std::fmt::Display for RelayAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.key, self.address)?;
        if let Some(relay) = &self.relay {
            write!(f, "?relay={relay}")?;
        }
        Ok(())
    }
}

// ---- The host's side ---------------------------------------------------------

/// A host's connection to its relay: publish and withdraw on it, and serve
/// the visitors' streams the relay opens.
pub struct HostSession {
    publisher: Publisher,
}

impl HostSession {
    /// Dial `relay` from `endpoint` and open the control stream.
    ///
    /// # Errors
    ///
    /// Fails when the relay's address doesn't resolve, the relay can't be
    /// reached within `timeout`, or it refuses the connection.
    pub async fn connect(
        endpoint: &quic::Endpoint,
        relay: &RelayAddr,
        timeout: Duration,
    ) -> Result<Self> {
        // Through the named iroh relay alone: a direct path to bmux.io's
        // front opens (its small datagrams pass) and then stalls on the large
        // ones it drops. The relay's own addresses are private, so none is
        // found later either.
        let addrs: Vec<SocketAddr> = if relay.relay.is_some() {
            Vec::new()
        } else {
            let name = relay.address.clone();
            rt::spawn_blocking_named("share-relay-lookup", move || {
                std::net::ToSocketAddrs::to_socket_addrs(name.as_str()).map(Iterator::collect)
            })
            .await
            .map_err(|error| bmux_error::err!("resolve the share relay: {error}"))?
            .with_context(|| format!("resolve the share relay {}", relay.address))?
        };
        let target = super::endpoint_addr(relay.key, &addrs, relay.relay.as_deref())?;
        let connection = rt::time::timeout(
            timeout,
            endpoint.connect(&target, SHARE_ALPN, quic::TransportLimits::default()),
        )
        .await
        .context("the share relay did not answer in time")?
        .map_err(|error| bmux_error::err!("connect to the share relay: {error}"))?;
        let publisher = Publisher::open_shared(session(connection), config())
            .await
            .map_err(|error| bmux_error::err!("open the share control stream: {error}"))?;
        Ok(Self { publisher })
    }

    /// Publish `app`'s share made with `secret`. The outer result is the
    /// connection; the inner one is the relay's answer: the share's slug and
    /// URL, or why it refused.
    ///
    /// # Errors
    ///
    /// Fails when the control stream fails.
    pub async fn publish(
        &self,
        app: &str,
        secret: &[u8; SECRET_LEN],
    ) -> Result<std::result::Result<(String, String), String>> {
        self.publish_with_token_len(app, secret, None).await
    }

    /// Publish `app`'s share made with `secret`, its token `token_len`
    /// characters long (`None`, or [`TOKEN_LEN`]: the scheme's own, sent as
    /// the request always was). A longer token is a different link.
    ///
    /// # Errors
    ///
    /// Fails when the control stream fails.
    pub async fn publish_with_token_len(
        &self,
        app: &str,
        secret: &[u8; SECRET_LEN],
        token_len: Option<usize>,
    ) -> Result<std::result::Result<(String, String), String>> {
        let answer = match token_len.filter(|len| *len != TOKEN_LEN) {
            Some(len) => {
                self.publisher
                    .publish_with_token_len(app, secret, len)
                    .await
            }
            None => self.publisher.publish(app, secret).await,
        }
        .map_err(control)?;
        Ok(answer.map(|published| (published.slug, published.url)))
    }

    /// Withdraw the share `slug`: the relay forgets its link.
    ///
    /// # Errors
    ///
    /// Fails when the control stream fails.
    pub async fn withdraw(&self, slug: &str) -> Result<()> {
        self.publisher.withdraw(slug).await.map_err(control)
    }

    /// Serve the visitors' streams the relay opens, each resolved by
    /// `resolve` (with the slug as the target), within `streams`' permits,
    /// until the connection closes.
    pub async fn serve(&self, resolve: Resolve, streams: &forward::Forwarding) {
        let requester = forward::requester(resolve, ForwardRoute::Plain);
        self.publisher.serve_as(streams, &requester).await;
    }

    /// Whether the relay connection is gone.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.publisher.is_closed()
    }

    /// Close the connection: every share on it goes offline.
    pub fn close(&self) {
        self.publisher.close();
    }
}

/// A control stream's failure, as bmux has always reported it.
fn control(error: std::io::Error) -> bmux_error::Error {
    match error.kind() {
        std::io::ErrorKind::UnexpectedEof => {
            bmux_error::err!("the share relay closed the control stream")
        }
        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData
            if error.to_string() == "publish message is too long" =>
        {
            bmux_error::err!("share message is too long")
        }
        _ => bmux_error::Error::new(error),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod wire_tests;
