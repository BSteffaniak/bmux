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
//! The relay terminates the visitor's HTTPS (it needs a certificate for
//! `*.<domain>`), so it sees the traffic it carries, as any HTTPS proxy
//! does. Run your own relay (`bmux-share-relay`) to keep that in your hands.
use super::forward::{self, Forwarded, Refusal, Resolve};
use bmux_error::{Context, Result, ensure};
use bmux_plugin_runtime::rt::{self, quic};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Share links between a host and its relay.
pub const SHARE_ALPN: &[u8] = b"bmux/share/1";

/// Bytes of a share's secret.
pub const SECRET_LEN: usize = 16;

/// Characters of a slug's token: 60 bits, so no other host can find a secret
/// that makes the same slug.
const TOKEN_LEN: usize = 12;

/// Longest app name in a slug, so the slug stays one DNS label.
pub const MAX_APP: usize = 40;

/// Longest control message.
const MAX_MESSAGE: u32 = 16 * 1024;

/// Most shares one host may publish on a relay.
pub const MAX_SHARES_PER_HOST: usize = 64;

/// How long the relay waits for a host's answer on a visitor's stream.
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);

/// Lowercase RFC 4648 base32, without padding: DNS-safe.
fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
    let mut buffer = 0_u32;
    let mut bits = 0;
    for byte in bytes {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(ALPHABET[((buffer >> bits) & 31) as usize]));
        }
    }
    if bits > 0 {
        out.push(char::from(ALPHABET[((buffer << (5 - bits)) & 31) as usize]));
    }
    out
}

/// Whether `app` can lead a slug: 1 to [`MAX_APP`] lowercase letters, digits
/// and inner hyphens.
fn valid_app(app: &str) -> bool {
    (1..=MAX_APP).contains(&app.len())
        && app
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !app.starts_with('-')
        && !app.ends_with('-')
}

/// The slug of the share of `app` that `host` made with `secret`.
#[must_use]
pub fn slug(app: &str, host: &quic::PublicKey, secret: &[u8; SECRET_LEN]) -> String {
    let mut input = Vec::with_capacity(16 + 32 + SECRET_LEN);
    input.extend_from_slice(b"bmux-share-v1\0");
    input.extend_from_slice(host.as_bytes());
    input.extend_from_slice(secret);
    let token = base32(&switchy_digest::sha256(&input));
    format!("{app}-{}", &token[..TOKEN_LEN])
}

/// A secret as the control stream carries it: lowercase hex.
fn secret_hex(secret: &[u8; SECRET_LEN]) -> String {
    use std::fmt::Write as _;
    secret.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

fn secret_from_hex(text: &str) -> Option<[u8; SECRET_LEN]> {
    let mut secret = [0; SECRET_LEN];
    if text.len() != SECRET_LEN * 2 {
        return None;
    }
    for (slot, at) in secret.iter_mut().zip((0..text.len()).step_by(2)) {
        *slot = u8::from_str_radix(text.get(at..at + 2)?, 16).ok()?;
    }
    Some(secret)
}

/// What the host asks on the control stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Request {
    Publish { app: String, secret: String },
    Withdraw { slug: String },
}

/// The relay's answer to a [`Request`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "kebab-case")]
pub enum Answer {
    Published { slug: String, url: String },
    Withdrawn,
    Refused { reason: String },
}

async fn write_message<T: Serialize + Sync>(send: &mut quic::SendStream, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    let length = u32::try_from(bytes.len())
        .ok()
        .filter(|length| *length <= MAX_MESSAGE)
        .ok_or_else(|| bmux_error::err!("share message is too long"))?;
    send.write_all(&length.to_be_bytes()).await?;
    send.write_all(&bytes).await?;
    Ok(())
}

/// The next message, or `None` when the stream ended.
async fn read_message<T: for<'de> Deserialize<'de>>(
    recv: &mut quic::RecvStream,
) -> Result<Option<T>> {
    let mut length = [0; 4];
    match recv.read_exact(&mut length).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let length = u32::from_be_bytes(length);
    ensure!(length <= MAX_MESSAGE, "share message is too long");
    let mut bytes = vec![0; length as usize];
    recv.read_exact(&mut bytes).await?;
    Ok(Some(serde_json::from_slice(&bytes)?))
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
    connection: quic::Connection,
    control: switchy_async::sync::Mutex<(quic::SendStream, quic::RecvStream)>,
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
        let control = connection
            .open_bi()
            .await
            .map_err(|error| bmux_error::err!("open the share control stream: {error}"))?;
        Ok(Self {
            connection,
            control: switchy_async::sync::Mutex::new(control),
        })
    }

    async fn ask(&self, request: &Request) -> Result<Answer> {
        let mut control = self.control.lock().await;
        let (send, recv) = &mut *control;
        write_message(send, request).await?;
        let answer = read_message(recv).await?;
        drop(control);
        answer.ok_or_else(|| bmux_error::err!("the share relay closed the control stream"))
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
        let answer = self
            .ask(&Request::Publish {
                app: app.to_owned(),
                secret: secret_hex(secret),
            })
            .await?;
        Ok(match answer {
            Answer::Published { slug, url } => Ok((slug, url)),
            Answer::Refused { reason } => Err(reason),
            Answer::Withdrawn => Err("the relay answered out of turn".to_owned()),
        })
    }

    /// Withdraw the share `slug`: the relay forgets its link.
    ///
    /// # Errors
    ///
    /// Fails when the control stream fails.
    pub async fn withdraw(&self, slug: &str) -> Result<()> {
        self.ask(&Request::Withdraw {
            slug: slug.to_owned(),
        })
        .await
        .map(drop)
    }

    /// Serve the visitors' streams the relay opens, each resolved by
    /// `resolve` (with the slug as the target), within `streams`' permits,
    /// until the connection closes.
    pub async fn serve(&self, resolve: Resolve, streams: &forward::Forwarding) {
        forward::serve_requests(self.connection.clone(), resolve, streams).await;
    }

    /// Whether the relay connection is gone.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.connection.close_reason().is_some()
    }

    /// Close the connection: every share on it goes offline.
    pub fn close(&self) {
        self.connection.close(super::close::DONE, b"done");
    }
}

// ---- The relay's side ---------------------------------------------------------

/// How a relay's links are written: `<scheme>://<slug>.<domain>[:<port>]/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicBase {
    pub scheme: String,
    pub domain: String,
    /// Omitted from links when it is the scheme's default.
    pub port: u16,
}

impl PublicBase {
    /// The link of `slug`.
    #[must_use]
    pub fn url(&self, slug: &str) -> String {
        let default = match self.scheme.as_str() {
            "https" => 443,
            _ => 80,
        };
        if self.port == default {
            format!("{}://{slug}.{}/", self.scheme, self.domain)
        } else {
            format!("{}://{slug}.{}:{}/", self.scheme, self.domain, self.port)
        }
    }

    /// The slug an HTTP `Host` names under this domain.
    #[must_use]
    pub fn slug_of(&self, host: &str) -> Option<String> {
        let name = host
            .rsplit_once(':')
            .filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
            .map_or(host, |(name, _)| name)
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let slug = name.strip_suffix(&format!(".{}", self.domain))?;
        (!slug.is_empty() && !slug.contains('.')).then(|| slug.to_owned())
    }
}

struct Published {
    host: quic::PublicKey,
    connection: quic::Connection,
}

/// A relay's shares: which host's connection serves each slug.
pub struct Relay {
    base: PublicBase,
    shares: Mutex<BTreeMap<String, Published>>,
    /// Hosts whose shares the relay refuses (by endpoint key).
    blocked: Mutex<std::collections::BTreeSet<quic::PublicKey>>,
}

impl Relay {
    #[must_use]
    pub fn new(base: PublicBase) -> Arc<Self> {
        Arc::new(Self {
            base,
            shares: Mutex::default(),
            blocked: Mutex::default(),
        })
    }

    #[must_use]
    pub const fn base(&self) -> &PublicBase {
        &self.base
    }

    fn shares(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Published>> {
        self.shares
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// How many shares are published.
    #[must_use]
    pub fn len(&self) -> usize {
        self.shares().len()
    }

    /// Whether no share is published.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.shares().is_empty()
    }

    /// Refuse the shares of `hosts` from now on, and take the ones they
    /// published offline: an abuse report's answer.
    pub fn set_blocked(&self, hosts: std::collections::BTreeSet<quic::PublicKey>) {
        self.shares()
            .retain(|_, share| !hosts.contains(&share.host));
        *self
            .blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hosts;
    }

    fn is_blocked(&self, host: &quic::PublicKey) -> bool {
        self.blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(host)
    }

    fn publish(&self, connection: &quic::Connection, app: &str, secret: &str) -> Answer {
        let refused = |reason: &str| Answer::Refused {
            reason: reason.to_owned(),
        };
        if self.is_blocked(&connection.remote_id()) {
            return refused("this relay doesn't carry this machine's shares");
        }
        if !valid_app(app) {
            return refused("an app name is 1 to 40 lowercase letters, digits and hyphens");
        }
        let Some(secret) = secret_from_hex(secret) else {
            return refused("a share secret is 32 hex digits");
        };
        let host = connection.remote_id();
        let slug = slug(app, &host, &secret);
        let mut shares = self.shares();
        let hosted = shares.values().filter(|share| share.host == host).count();
        if !shares.contains_key(&slug) && hosted >= MAX_SHARES_PER_HOST {
            return refused("this host shares as many apps as the relay allows");
        }
        shares.insert(
            slug.clone(),
            Published {
                host,
                connection: connection.clone(),
            },
        );
        drop(shares);
        switchy_log::info!(slug = %slug, host = %host, "share.relay.published");
        Answer::Published {
            url: self.base.url(&slug),
            slug,
        }
    }

    fn withdraw(&self, host: &quic::PublicKey, slug: &str) -> Answer {
        let mut shares = self.shares();
        if shares.get(slug).is_some_and(|share| &share.host == host) {
            shares.remove(slug);
        }
        Answer::Withdrawn
    }

    /// Serve one host's connection: its control stream's requests, until it
    /// closes; then every share it published goes offline.
    pub async fn serve_host(self: Arc<Self>, connection: quic::Connection) {
        let host = connection.remote_id();
        if let Ok((mut send, mut recv)) = connection.accept_bi().await {
            while let Ok(Some(request)) = read_message::<Request>(&mut recv).await {
                let answer = match request {
                    Request::Publish { app, secret } => self.publish(&connection, &app, &secret),
                    Request::Withdraw { slug } => self.withdraw(&host, &slug),
                };
                if write_message(&mut send, &answer).await.is_err() {
                    break;
                }
            }
        }
        let mut shares = self.shares();
        shares.retain(|_, share| share.connection.stable_id() != connection.stable_id());
        drop(shares);
        connection.close(super::close::DONE, b"done");
    }

    /// Open a visitor's stream to the share `slug`.
    ///
    /// # Errors
    ///
    /// Refuses a slug no connected host published ([`Refusal::NotFound`]),
    /// and reports a host that doesn't answer as unavailable.
    pub async fn open(&self, slug: &str) -> std::result::Result<Forwarded, Refusal> {
        let connection = self
            .shares()
            .get(slug)
            .map(|share| share.connection.clone())
            .ok_or(Refusal::NotFound)?;
        let opened = match rt::time::timeout(OPEN_TIMEOUT, forward::open(&connection, slug)).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(error)) => Err(Refusal::Unavailable(format!(
                "the host is offline ({error:#})"
            ))),
            Err(_) => Err(Refusal::Unavailable(
                "the host did not answer in time".to_owned(),
            )),
        };
        if let Err(refusal) = &opened {
            switchy_log::info!(slug, refusal = %refusal, "share.relay.open_refused");
        }
        opened
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod wire_tests;
