#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The share relay: public links to apps on machines that dial it.
//!
//! A machine running bmux shares an app (`bmux ports share api`) by dialing
//! a relay over QUIC (`bmux/share/1`, see
//! [`bmux_remote_transport::transport::share`]) and publishing the share;
//! the relay answers with its link, `https://<slug>.<domain>/`. Anyone who
//! opens the link reaches the relay's public port, which routes the request
//! by its host name to the machine's connection, opens a stream to the
//! share there, and relays bytes both ways. The machine decides on every
//! stream whether the share still reaches anything, so expiry and
//! revocation take effect at once.
//!
//! [`start`] runs one relay: its QUIC endpoint (whose key is kept in a file,
//! so the address machines are configured with survives restarts) and its
//! public HTTP front, serving HTTPS itself from a wildcard certificate for
//! `*.<domain>` when given one, or plain HTTP for a TLS-terminating proxy in
//! front. The relay sees the traffic it carries, as any HTTPS proxy does.
//!
//! The relay itself is `switchy_share_relay`'s, speaking bmux's names
//! ([`bmux_remote_transport::transport::share::config`]); this crate keeps
//! what is bmux's: the pages and their text ([`BmuxSite`]), the notice
//! before a link's first page and the response scoping ([`screen`]), which
//! slugs it routes (bmux labels), the QUIC endpoint on bmux's transport, and
//! the command line.

use bmux_error::{Context, Result};
use bmux_plugin_runtime::background::BackgroundTasks;
use bmux_plugin_runtime::rt::io::{HostIo, HostIoSet};
use bmux_plugin_runtime::rt::quic;
use bmux_plugin_runtime::rt::quic::p2p::P2pEndpoint;
pub mod screen;

use bmux_ports_model::Label;
use bmux_remote_transport::relay::RelayPolicy;
use bmux_remote_transport::transport::share::{self, RelayAddr, SHARE_ALPN};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use switchy_share_relay::front::{
    ClientAddr, Page, PageText, Screened, Site, Upstream, Visit, escape,
};
use switchy_share_relay::server::{BLOCKLIST_INTERVAL, Server};
use switchy_share_relay::{PublicBase, ShareRelay};

/// One relay's configuration.
#[derive(Clone, Debug)]
pub struct Config {
    /// How links are written: scheme, domain and public port.
    pub public: PublicBase,
    /// Where the public front listens (HTTP, or HTTPS with `tls`).
    pub http: SocketAddr,
    /// Where machines dial the relay (QUIC, UDP).
    pub quic: SocketAddr,
    /// `host:port` machines dial, as printed in the relay's address.
    pub advertise: String,
    /// The relay's endpoint key, created there when missing.
    pub key_file: PathBuf,
    /// A certificate chain and key (PEM) for `*.<domain>`: serve HTTPS.
    pub tls: Option<(PathBuf, PathBuf)>,
    /// Where to report abuse, shown on the relay's pages.
    pub contact: Option<String>,
    /// A file of blocked machines' endpoint keys, one per line (`#`
    /// comments), re-read every 30 seconds.
    pub blocked: Option<PathBuf>,
    /// The iroh relays machines may reach this relay through when their UDP
    /// doesn't (blocked networks, or a host whose UDP drops large packets);
    /// direct paths are still preferred.
    pub relays: RelayPolicy,
    /// Where visitors' addresses come from: their connections, unless the
    /// relay runs behind a proxy that names them (and that every visitor
    /// must come through: otherwise a visitor could name any address).
    pub client_addr: ClientAddr,
}

/// The endpoint keys in a blocklist file's text.
#[must_use]
pub fn parse_blocked(text: &str) -> std::collections::BTreeSet<quic::PublicKey> {
    switchy_share_relay::parse_blocked(text)
        .iter()
        .filter_map(|peer| quic::PublicKey::from_bytes(peer.as_bytes()).ok())
        .collect()
}

/// The relay's endpoint key from `path`, created (readable by this user
/// only) when there is none.
///
/// # Errors
///
/// Fails when the file can't be read or written, or holds no key.
pub fn load_or_create_key(path: &Path) -> Result<quic::SecretKey> {
    let key = switchy_share_relay::load_or_create_key(path).map_err(bmux_error::Error::new)?;
    Ok(quic::SecretKey::from_bytes(&key.to_bytes()))
}

/// The share relay's site: bmux's pages, the notice before a link's first
/// page and the response scoping ([`screen`]), for slugs that are bmux
/// labels.
pub struct BmuxSite {
    /// Where to report abuse, shown on the index page and the notice.
    pub contact: Option<String>,
}

impl BmuxSite {
    fn visitor<'a>(&'a self, visit: &Visit<'a>) -> screen::Visitor<'a> {
        screen::Visitor {
            secure: visit.secure,
            peer: visit.peer.map(|peer| peer.ip().to_canonical()),
            contact: self.contact.as_deref(),
            slug: visit.slug,
        }
    }
}

impl Site for BmuxSite {
    fn accepts(&self, slug: &str) -> bool {
        Label::new(slug).is_ok()
    }

    fn screen(&self, visit: &Visit<'_>, head: &[u8]) -> Screened {
        screen::screen(head, &self.visitor(visit)).unwrap_or_else(|| {
            let page = Page::BadRequest;
            Screened::Answer(self.render(&page, &self.page(&page)))
        })
    }

    // Every message on the kept-alive stream to the app is screened and
    // rewritten, not just the first.
    fn wrap(&self, visit: &Visit<'_>, upstream: Upstream) -> Upstream {
        let visitor = self.visitor(visit);
        Box::new(bmux_ports_gateway::http1::Http1::new(
            upstream,
            screen::ShareRules::new(&visitor),
        ))
    }

    fn page(&self, page: &Page<'_>) -> PageText {
        match page {
            Page::NotFound { host } => PageText::new(
                "No such app",
                format!(
                    "<p>No app is called <b>{}</b>.</p><p><i>None yet. Start a server in a bmux \
                     pane, or name a port with <code>bmux ports expose</code>.</i></p>",
                    escape(host)
                ),
            ),
            Page::Forbidden { host } => PageText::new(
                "Not shared with this device",
                format!("<p>This device may not reach <b>{}</b>.</p>", escape(host)),
            ),
            Page::Unavailable { host, reason } => PageText::new(
                "App unreachable",
                format!(
                    "<p><b>{}</b> could not be reached: {}</p>",
                    escape(host),
                    escape(reason)
                ),
            ),
            Page::BadRequest => PageText::new(
                "Bad request",
                "<p>That isn't an HTTP request the gateway can read.</p>",
            ),
            Page::TooLarge => {
                PageText::new("Request too large", "<p>The request head is too large.</p>")
            }
            Page::Overloaded => PageText::new(
                "Relay busy",
                "<p>The share relay has too many visitors right now. Try again in a moment.</p>",
            ),
            _ => {
                let contact = self.contact.as_deref().map_or_else(String::new, |contact| {
                    let contact = escape(contact);
                    format!("<p>Report abuse: <a href=\"mailto:{contact}\">{contact}</a></p>")
                });
                PageText::new(
                    "bmux share relay",
                    format!(
                        "<p>This relay carries links to apps shared from machines running bmux \
                         (<code>bmux ports share</code>). A link names its app; this page names none.</p>\
                         {contact}"
                    ),
                )
            }
        }
    }
}

/// The public front's TCP listener, as the relay's server takes it.
struct Visitors(tokio::net::TcpListener);

#[async_trait::async_trait]
impl switchy_connect::forward::tunnel::Listener for Visitors {
    type Stream = tokio::net::TcpStream;

    async fn accept(&self) -> std::io::Result<Self::Stream> {
        self.0.accept().await.map(|(stream, _)| stream)
    }

    // The visitor's address, so each visit knows where it came from.
    async fn accept_from(&self) -> std::io::Result<(Self::Stream, Option<SocketAddr>)> {
        self.0
            .accept()
            .await
            .map(|(stream, peer)| (stream, Some(peer)))
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

/// A running relay: its address for machines, and its tasks.
pub struct Running {
    /// What machines are configured with: `<endpoint-key>@<host>:<port>`,
    /// and `?relay=<url>` when the relay homes on a fixed iroh relay.
    pub address: String,
    /// Where the public front listens.
    pub http: SocketAddr,
    pub relay: Arc<ShareRelay>,
    server: switchy_share_relay::server::Running<P2pEndpoint>,
    scope: BackgroundTasks,
}

impl Running {
    /// Stop serving: every machine's connection closes.
    pub async fn stop(self) {
        self.scope.scoped(self.server.stop()).await;
    }
}

/// Start a relay with `config` on the current Tokio runtime.
///
/// # Errors
///
/// Fails when the key can't be loaded, either port can't be bound, or the
/// TLS certificate or key can't be read.
pub async fn start(config: &Config) -> Result<Running> {
    let key = load_or_create_key(&config.key_file)?;
    // A relay is a host process: its own scope holds the QUIC grant, and
    // every task that touches the endpoint runs in it.
    let scope = BackgroundTasks::new().with_host_io(HostIoSet::NONE.with(HostIo::Quic));
    let endpoint = scope
        .scoped(quic::Endpoint::bind(&quic::EndpointConfig {
            alpns: vec![SHARE_ALPN.to_vec()],
            ..bmux_remote_transport::transport::config(&key, &config.relays, Some(config.quic), &[])
        }))
        .await
        .context("bind the relay's QUIC endpoint")?;
    let advertise = if config.quic.port() == 0 {
        // A test's ephemeral port: advertise where it actually bound.
        endpoint
            .bound_sockets()
            .first()
            .map_or_else(|| config.advertise.clone(), ToString::to_string)
    } else {
        config.advertise.clone()
    };
    let relay = ShareRelay::new(config.public.clone(), share::config());
    let listener = tokio::net::TcpListener::bind(config.http)
        .await
        .with_context(|| format!("listen on {}", config.http))?;
    let http = listener.local_addr()?;
    let site = Arc::new(BmuxSite {
        contact: config.contact.clone(),
    });
    let tasks = scope.clone();
    let mut server = Server::new(Arc::clone(&relay), site)
        .with_client_addr(config.client_addr.clone())
        .with_spawner(move |task| drop(tokio::spawn(tasks.scoped(task))));
    if let Some((cert, key)) = &config.tls {
        server = server.with_tls(
            switchy_share_relay::front::load_tls(cert, key).map_err(bmux_error::Error::new)?,
        );
    }
    if let Some(path) = &config.blocked {
        server = server.with_blocklist(path, BLOCKLIST_INTERVAL);
    }
    let running = server.start(P2pEndpoint::new(endpoint), Visitors(listener))?;
    let address = RelayAddr {
        key: key.public(),
        address: advertise,
        relay: bmux_remote_transport::relay::fixed_relays(&config.relays)
            .into_iter()
            .next(),
    };
    Ok(Running {
        address: address.to_string(),
        http,
        relay,
        server: running,
        scope,
    })
}
