//! `share-links`: this machine's shares on relays (see
//! [`bmux_remote_transport::transport::share`]).
//!
//! Each relay gets one keeper task while anything is shared on it: it dials
//! the relay with this machine's device key (so a share's link is the same
//! after every reconnect and restart), republishes every share, serves the
//! visitors' streams until the connection drops, and dials again with
//! backoff. Visitors' streams are resolved through `share-targets`, whose
//! provider (the owner of the shares) decides on every stream what a link
//! still reaches. Withdrawing a share ends the visitors' streams already
//! joined to it, and a share's streams end at its expiry; withdrawing the
//! last share on a relay closes its connection.
use crate::cli::CLIENT_PROFILE;
use crate::connector::client_transport;
use crate::declaration::requires::{forward_targets, share_targets};
use crate::identity::DeviceKey;
use crate::transport::manager::ConnectionManager;
use bmux_connections_plugin_api::share_links::{Published, ShareError};
use bmux_plugin_sdk::PluginHostServices;
use bmux_remote_transport::transport::forward::{self, Refusal, Resolve, Target, Wrap};
use bmux_remote_transport::transport::share::{HostSession, RelayAddr, SECRET_LEN};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use switchy_connect::forward::Destination;

/// How long dialing a relay may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// The first wait before dialing a lost relay again, doubled up to
/// [`MAX_BACKOFF`].
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Visitor streams one relay connection serves at once.
const MAX_STREAMS: usize = 256;

type Session = Option<Arc<HostSession>>;

/// One relay: what is shared on it, and its current connection.
struct Relay {
    address: RelayAddr,
    /// Slug to `(app, secret)`.
    published: Mutex<BTreeMap<String, (String, [u8; SECRET_LEN])>>,
    session: switchy_async::sync::watch::Sender<Session>,
    /// The keeper's last dial error, for a publish that waited in vain.
    last_error: Mutex<Option<String>>,
    /// Slug to the signal that ends its joined streams: set (or dropped)
    /// when the share is withdrawn.
    stops: Mutex<BTreeMap<String, Stop>>,
}

/// The stop signal of one share's joined streams.
type Stop = switchy_async::sync::watch::Sender<bool>;

impl Relay {
    fn stops(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Stop>> {
        self.stops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The share `slug`'s stop signal, created when it has none.
    fn stop_of(&self, slug: &str) -> switchy_async::sync::watch::Receiver<bool> {
        self.stops()
            .entry(slug.to_owned())
            .or_insert_with(|| switchy_async::sync::watch::channel(false).0)
            .subscribe()
    }

    /// End every stream joined to `slug`.
    fn stop(&self, slug: &str) {
        let stop = self.stops().remove(slug);
        if let Some(stop) = stop {
            stop.send_replace(true);
        }
    }

    fn published(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, (String, [u8; SECRET_LEN])>> {
        self.published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// This machine's shares, on every relay.
pub struct Shares {
    host: PluginHostServices,
    paths: bmux_config::ConfigPaths,
    relays: Mutex<BTreeMap<String, Arc<Relay>>>,
}

fn secret_from_hex(text: &str) -> Option<[u8; SECRET_LEN]> {
    if text.len() != SECRET_LEN * 2 {
        return None;
    }
    let mut secret = [0; SECRET_LEN];
    for (slot, at) in secret.iter_mut().zip((0..text.len()).step_by(2)) {
        *slot = u8::from_str_radix(text.get(at..at + 2)?, 16).ok()?;
    }
    Some(secret)
}

impl Shares {
    pub fn new(host: PluginHostServices, paths: bmux_config::ConfigPaths) -> Arc<Self> {
        Arc::new(Self {
            host,
            paths,
            relays: Mutex::default(),
        })
    }

    fn relays(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Arc<Relay>>> {
        self.relays
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The relay at `address`, with its keeper started when it is new.
    fn relay(self: &Arc<Self>, address: &RelayAddr) -> Arc<Relay> {
        let key = address.to_string();
        let mut relays = self.relays();
        if let Some(relay) = relays.get(&key) {
            return Arc::clone(relay);
        }
        let relay = Arc::new(Relay {
            address: address.clone(),
            published: Mutex::default(),
            session: switchy_async::sync::watch::channel(None).0,
            last_error: Mutex::default(),
            stops: Mutex::default(),
        });
        relays.insert(key.clone(), Arc::clone(&relay));
        drop(relays);
        let shares = Arc::clone(self);
        let kept = Arc::clone(&relay);
        drop(bmux_plugin_sdk::rt::spawn_named(
            "connections-share-relay",
            async move {
                shares.keep(&kept).await;
                shares.relays().remove(&key);
            },
        ));
        relay
    }

    /// Keep `relay` connected while anything is shared on it.
    async fn keep(self: &Arc<Self>, relay: &Arc<Relay>) {
        let mut backoff = FIRST_BACKOFF;
        loop {
            match self.connect(&relay.address).await {
                Ok(session) => {
                    backoff = FIRST_BACKOFF;
                    let shares: Vec<(String, [u8; SECRET_LEN])> =
                        relay.published().values().cloned().collect();
                    for (app, secret) in shares {
                        if let Ok(Err(reason)) = session.publish(&app, &secret).await {
                            switchy_log::warn!(app = %app, reason = %reason, "connections.share.republish_refused");
                        }
                    }
                    relay.session.send_replace(Some(Arc::clone(&session)));
                    session
                        .serve(self.resolve(relay), &forward::forwarding(MAX_STREAMS))
                        .await;
                    relay.session.send_replace(None);
                }
                Err(error) => {
                    switchy_log::debug!(relay = %relay.address, error = %format!("{error:#}"), "connections.share.dial_failed");
                    *relay
                        .last_error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(bmux_cli_output::printable_line(&format!("{error:#}")).into_owned());
                }
            }
            if relay.published().is_empty() {
                return;
            }
            bmux_plugin_sdk::rt::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    async fn connect(&self, address: &RelayAddr) -> bmux_error::Result<Arc<HostSession>> {
        let device = DeviceKey::load_or_create(&self.paths.state_dir, CLIENT_PROFILE)?;
        let manager = ConnectionManager::shared(device.secret(), &client_transport(&self.paths)?);
        let endpoint = manager.device_endpoint().await?;
        Ok(Arc::new(
            HostSession::connect(&endpoint, address, CONNECT_TIMEOUT).await?,
        ))
    }

    /// Visitors' streams, resolved by the shares' owner, each joined until
    /// its share is withdrawn or expires.
    fn resolve(&self, relay: &Arc<Relay>) -> Resolve {
        let host = self.host.clone();
        let relay = Arc::clone(relay);
        Arc::new(move |slug: String| {
            let host = host.clone();
            let relay = Arc::clone(&relay);
            Box::pin(async move {
                let answer = share_targets::v1::Client::remote(host)
                    .resolve(slug.clone())
                    .await;
                let share = match answer {
                    Ok(Ok(share)) => share,
                    Ok(Err(forward_targets::ForwardRefusal::Forbidden)) => {
                        return Err(Refusal::Forbidden);
                    }
                    Ok(Err(forward_targets::ForwardRefusal::Unavailable { reason })) => {
                        return Err(Refusal::Unavailable(reason));
                    }
                    // Not shared, or nobody owns shares here (so nothing is).
                    Ok(Err(forward_targets::ForwardRefusal::NotFound)) | Err(_) => {
                        return Err(Refusal::NotFound);
                    }
                };
                let target = match share.target {
                    forward_targets::ForwardTarget::Tcp { address } => address
                        .parse()
                        .map(Target::Tcp)
                        .map_err(|_| Refusal::Unavailable("invalid address".into()))?,
                    forward_targets::ForwardTarget::Udp { address } => address
                        .parse()
                        .map(Target::Udp)
                        .map_err(|_| Refusal::Unavailable("invalid address".into()))?,
                };
                let stop = relay.stop_of(&slug);
                let expires_at = share.expires_at;
                Ok(Target::Wrapped(
                    Box::new(target),
                    Wrap::new(move |destination| {
                        until_stopped(destination, stop.clone(), expires_at)
                    }),
                ))
            })
        })
    }

    /// Publish `app`'s share made with `secret` on `relay`.
    pub async fn publish(
        self: &Arc<Self>,
        relay: &str,
        app: &str,
        secret: &str,
    ) -> Result<Published, ShareError> {
        let address: RelayAddr =
            relay
                .parse()
                .map_err(|error: bmux_error::Error| ShareError::Invalid {
                    reason: format!("{error:#}"),
                })?;
        let secret = secret_from_hex(secret).ok_or_else(|| ShareError::Invalid {
            reason: "a share secret is 32 hex digits".to_owned(),
        })?;
        let relay = self.relay(&address);
        let mut sessions = relay.session.subscribe();
        let session =
            bmux_plugin_sdk::rt::time::timeout(CONNECT_TIMEOUT, sessions.wait_for(Option::is_some))
                .await
                .ok()
                .and_then(Result::ok)
                .and_then(|session| session.clone())
                .ok_or_else(|| ShareError::Unreachable {
                    reason: relay
                        .last_error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                        .unwrap_or_else(|| "the relay did not answer in time".to_owned()),
                })?;
        match session.publish(app, &secret).await {
            Ok(Ok((slug, url))) => {
                relay
                    .published()
                    .insert(slug.clone(), (app.to_owned(), secret));
                drop(relay.stop_of(&slug));
                Ok(Published { slug, url })
            }
            Ok(Err(reason)) => {
                // Nothing else shared here: don't keep the relay for nothing.
                if relay.published().is_empty() {
                    session.close();
                }
                // The relay's own words: printed by whoever asked.
                Err(ShareError::Refused {
                    reason: bmux_cli_output::printable_line(&reason).into_owned(),
                })
            }
            Err(error) => Err(ShareError::Unreachable {
                reason: bmux_cli_output::printable_line(&format!("{error:#}")).into_owned(),
            }),
        }
    }

    /// Withdraw the share `slug` from `relay`.
    pub async fn withdraw(&self, relay: &str, slug: &str) -> Result<(), ShareError> {
        let address: RelayAddr =
            relay
                .parse()
                .map_err(|error: bmux_error::Error| ShareError::Invalid {
                    reason: format!("{error:#}"),
                })?;
        let relay = self.relays().get(&address.to_string()).cloned();
        let Some(relay) = relay else {
            return Ok(());
        };
        let empty = {
            let mut published = relay.published();
            published.remove(slug);
            published.is_empty()
        };
        // Streams already joined end now, whatever the relay does.
        relay.stop(slug);
        let session = relay.session.borrow().clone();
        if let Some(session) = session {
            let _ = session.withdraw(slug).await;
            if empty {
                // The keeper sees nothing shared and stops.
                session.close();
            }
        }
        Ok(())
    }
}

/// `destination` until `stop` is set (or its share's signal is gone) or
/// `expires_at` (Unix seconds) passes.
fn until_stopped(
    destination: Destination,
    stop: switchy_async::sync::watch::Receiver<bool>,
    expires_at: Option<u64>,
) -> Destination {
    let signal = async move {
        let mut stop = stop;
        let stopped = async move {
            let _ = stop.wait_for(|stopped| *stopped).await;
        };
        let Some(expires_at) = expires_at else {
            return stopped.await;
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let left = Duration::from_secs(expires_at.saturating_sub(now));
        switchy_async::select! {
            () = stopped => {}
            () = bmux_plugin_sdk::rt::time::sleep(left) => {}
        }
    };
    match destination {
        Destination::Stream(stream) => {
            Destination::stream_until(RewrittenHead::new(stream), signal)
        }
        Destination::Datagrams(socket) => Destination::datagrams_until(Datagrams(socket), signal),
    }
}

/// A visitor's stream to an app, its request head rewritten on this machine
/// ([`bmux_ports_model::forwarded::rewrite_relayed`]) before the app sees
/// it: a share relay speaks HTTP, and only this machine decides what the
/// app is told about the visitor.
struct RewrittenHead<S> {
    inner: S,
    /// The head so far, until it is complete.
    head: Vec<u8>,
    /// The rewritten head (and what followed it), being written.
    out: Vec<u8>,
    at: usize,
    /// Bytes of the caller's write taken into a rewritten head that is
    /// still being written: the write's result, once it is.
    owed: Option<usize>,
    passing: bool,
}

impl<S> RewrittenHead<S> {
    const fn new(inner: S) -> Self {
        Self {
            inner,
            head: Vec::new(),
            out: Vec::new(),
            at: 0,
            owed: None,
            passing: false,
        }
    }
}

impl<S: switchy_async::io::AsyncWrite + Unpin> RewrittenHead<S> {
    /// Write what is left of the rewritten head.
    fn drain(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        use std::task::Poll;
        while self.at < self.out.len() {
            match std::pin::Pin::new(&mut self.inner).poll_write(cx, &self.out[self.at..]) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(std::io::ErrorKind::WriteZero.into()));
                }
                Poll::Ready(Ok(written)) => self.at += written,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        }
        self.out = Vec::new();
        self.at = 0;
        Poll::Ready(Ok(()))
    }
}

impl<S: switchy_async::io::AsyncRead + Unpin> switchy_async::io::AsyncRead for RewrittenHead<S> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut switchy_async::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: switchy_async::io::AsyncWrite + Unpin> switchy_async::io::AsyncWrite for RewrittenHead<S> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        use bmux_ports_model::forwarded::{Relayed, rewrite_relayed};
        use std::task::Poll;
        let this = self.get_mut();
        if let Some(owed) = this.owed {
            // The caller's retry of the write the head was completed by.
            std::task::ready!(this.drain(cx))?;
            this.owed = None;
            this.passing = true;
            return Poll::Ready(Ok(owed));
        }
        if this.passing {
            return std::pin::Pin::new(&mut this.inner).poll_write(cx, data);
        }
        this.head.extend_from_slice(data);
        match rewrite_relayed(&this.head) {
            Relayed::Partial => Poll::Ready(Ok(data.len())),
            Relayed::Refused => Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "not an HTTP request this machine passes on",
            ))),
            Relayed::Rewritten(out) => {
                this.head = Vec::new();
                this.out = out;
                this.at = 0;
                match this.drain(cx) {
                    Poll::Ready(Ok(())) => {
                        this.passing = true;
                        Poll::Ready(Ok(data.len()))
                    }
                    Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
                    Poll::Pending => {
                        this.owed = Some(data.len());
                        Poll::Pending
                    }
                }
            }
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.drain(cx))?;
        std::pin::Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.drain(cx))?;
        std::pin::Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

/// A boxed datagram socket, as a [`switchy_connect::forward::DatagramSocket`].
struct Datagrams(Box<dyn switchy_connect::forward::DatagramSocket>);

#[async_trait::async_trait]
impl switchy_connect::forward::DatagramSocket for Datagrams {
    async fn send(&self, datagram: &[u8]) -> std::io::Result<()> {
        self.0.send(datagram).await
    }

    async fn recv(&self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.recv(buffer).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};

    fn stream(destination: Destination) -> Box<dyn switchy_connect::forward::ByteStream> {
        match destination {
            Destination::Stream(stream) => stream,
            Destination::Datagrams(_) => panic!("not a stream"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn withdrawing_a_share_ends_its_joined_streams() {
        let relay = Relay {
            address: PUBLIC_TEST_RELAY.parse().unwrap(),
            published: Mutex::default(),
            session: switchy_async::sync::watch::channel(None).0,
            last_error: Mutex::default(),
            stops: Mutex::default(),
        };
        let (near, mut far) = switchy_async::io::duplex(64);
        let mut joined = stream(until_stopped(
            Destination::stream(near),
            relay.stop_of("api-x"),
            None,
        ));
        // Another share's withdrawal leaves it be.
        relay.stop("web-y");
        far.write_all(b"hi").await.unwrap();
        let mut buffer = [0; 2];
        joined.read_exact(&mut buffer).await.unwrap();
        relay.stop("api-x");
        let error = joined.read(&mut buffer).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_app_is_told_who_visits_by_this_machine() {
        let (near, mut app) = switchy_async::io::duplex(4096);
        let mut joined = RewrittenHead::new(near);
        // In pieces, the relay claiming the visitor is local.
        joined
            .write_all(b"GET / HTTP/1.1\r\nHost: a\r\nX-Forwarded-For: ")
            .await
            .unwrap();
        joined
            .write_all(b"127.0.0.1\r\nConnection: keep-alive\r\n\r\nrest")
            .await
            .unwrap();
        joined.write_all(b" and more").await.unwrap();
        joined.shutdown().await.unwrap();
        let mut seen = String::new();
        app.read_to_string(&mut seen).await.unwrap();
        assert_eq!(
            seen,
            "GET / HTTP/1.1\r\nHost: a\r\nX-Forwarded-For: 192.0.2.1\r\nX-Forwarded-Proto: https\r\n\
             X-Forwarded-Host: a\r\nForwarded: for=192.0.2.1;proto=https;host=\"a\"\r\n\
             Connection: close\r\n\r\nrest and more"
        );
        let (near, _app) = switchy_async::io::duplex(64);
        let mut joined = RewrittenHead::new(near);
        assert!(
            joined
                .write_all(b"\x16\x03\x01 not http\r\n\r\n")
                .await
                .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_share_s_streams_end_at_its_expiry() {
        let (_sender, stop) = switchy_async::sync::watch::channel(false);
        let (near, _far) = switchy_async::io::duplex(64);
        let past = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 1;
        let mut joined = stream(until_stopped(Destination::stream(near), stop, Some(past)));
        let mut buffer = [0; 1];
        let error = joined.read(&mut buffer).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
    }

    const PUBLIC_TEST_RELAY: &str =
        "18298d32eaaf394f9694a681907631f5d8d61aab6f2d4193b1db497567a5aceb@relay.example.com:4433";
}
