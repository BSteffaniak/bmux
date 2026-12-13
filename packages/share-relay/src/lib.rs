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
//! [`run`] runs one relay: its QUIC endpoint (whose key is kept in a file, so
//! the address machines are configured with survives restarts) and its
//! public HTTP front, serving HTTPS itself from a wildcard certificate for
//! `*.<domain>` when given one, or plain HTTP for a TLS-terminating proxy in
//! front. The relay sees the traffic it carries, as any HTTPS proxy does.

use bmux_error::{Context, Result};
use bmux_plugin_runtime::background::BackgroundTasks;
use bmux_plugin_runtime::rt::io::{HostIo, HostIoSet};
use bmux_plugin_runtime::rt::quic;
pub mod screen;

use bmux_ports_gateway::{Connecting, Listing, Router, Screened, Unreachable, Upstream, serve_any};
use bmux_ports_model::{Label, Route};
use bmux_remote_transport::relay::RelayPolicy;
use bmux_remote_transport::transport::forward::Refusal;
use bmux_remote_transport::transport::share::{PublicBase, Relay, RelayAddr, SHARE_ALPN};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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
}

/// The endpoint keys in a blocklist file's text.
#[must_use]
pub fn parse_blocked(text: &str) -> std::collections::BTreeSet<quic::PublicKey> {
    text.lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.is_empty())
        .filter_map(|line| line.parse().ok())
        .collect()
}

/// The relay's endpoint key from `path`, created (readable by this user
/// only) when there is none.
///
/// # Errors
///
/// Fails when the file can't be read or written, or holds no key.
pub fn load_or_create_key(path: &Path) -> Result<quic::SecretKey> {
    if let Ok(text) = std::fs::read_to_string(path) {
        let bytes: Vec<u8> = (0..text.trim().len())
            .step_by(2)
            .filter_map(|at| u8::from_str_radix(text.trim().get(at..at + 2)?, 16).ok())
            .collect();
        let bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| bmux_error::err!("{} holds no relay key", path.display()))?;
        return Ok(quic::SecretKey::from_bytes(&bytes));
    }
    let key = quic::SecretKey::generate();
    let hex: String = key.to_bytes().iter().fold(String::new(), |mut hex, byte| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    std::io::Write::write_all(&mut file, hex.as_bytes())?;
    Ok(key)
}

/// Routes the public front's requests to shares.
struct Shares {
    relay: Arc<Relay>,
    contact: Option<String>,
}

impl Shares {
    fn secure(&self) -> bool {
        self.relay.base().scheme == "https"
    }
}

impl Router for Shares {
    fn connect<'a>(&'a self, route: &'a Route) -> Connecting<'a> {
        Box::pin(async move {
            match self.relay.open(route.app.as_str()).await {
                Ok(forwarded) if forwarded.datagrams => Err(Unreachable::Unavailable(
                    "this share is a UDP app, which a browser can't reach".to_owned(),
                )),
                Ok(forwarded) => Ok(Box::new(forwarded.stream) as Upstream),
                Err(Refusal::NotFound) => Err(Unreachable::NotFound),
                Err(Refusal::Forbidden) => Err(Unreachable::Forbidden),
                Err(Refusal::Busy) => Err(Unreachable::Unavailable(
                    "the machine sharing this app is busy; try again".to_owned(),
                )),
                Err(Refusal::Unavailable(reason)) => Err(Unreachable::Unavailable(reason)),
                // An application's own refusal, which bmux hosts never send.
                Err(refusal) => Err(Unreachable::Unavailable(refusal.to_string())),
            }
        })
    }

    fn apps(&self) -> Listing<'_> {
        // A relay never lists the shares it carries.
        Box::pin(async { Vec::new() })
    }

    fn route(&self, host: &str) -> Option<Route> {
        let slug = self.relay.base().slug_of(host)?;
        Some(Route {
            app: Label::new(&slug).ok()?,
            workspace: None,
            host: None,
        })
    }

    fn host_name(&self, route: &Route) -> String {
        format!("{}.{}", route.app, self.relay.base().domain)
    }

    fn index(&self) -> Option<(String, String)> {
        let contact = self.contact.as_deref().map_or_else(String::new, |contact| {
            format!("<p>Report abuse: <a href=\"mailto:{contact}\">{contact}</a></p>")
        });
        Some((
            "bmux share relay".to_owned(),
            format!(
                "<p>This relay carries links to apps shared from machines running bmux \
                 (<code>bmux ports share</code>). A link names its app; this page names none.</p>\
                 {contact}"
            ),
        ))
    }

    fn screen(&self, _route: &Route, head: &[u8]) -> Screened {
        screen::screen(head, self.secure(), self.contact.as_deref())
    }

    fn wrap(&self, upstream: Upstream) -> Upstream {
        Box::new(screen::ScopedResponse::new(upstream, self.secure()))
    }
}

/// A running relay: its address for machines, and its tasks.
pub struct Running {
    /// What machines are configured with: `<endpoint-key>@<host>:<port>`,
    /// and `?relay=<url>` when the relay homes on a fixed iroh relay.
    pub address: String,
    /// Where the public front listens.
    pub http: SocketAddr,
    pub relay: Arc<Relay>,
    endpoint: quic::Endpoint,
    scope: BackgroundTasks,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Running {
    /// Stop serving: every machine's connection closes.
    pub async fn stop(self) {
        for task in &self.tasks {
            task.abort();
        }
        self.scope.scoped(self.endpoint.close()).await;
    }
}

/// Accept machines on `endpoint` until it closes, serving each on `relay`.
async fn accept_hosts(endpoint: quic::Endpoint, relay: Arc<Relay>, scope: BackgroundTasks) {
    loop {
        // One failed accept (a stray or refused handshake) must not stop
        // the relay accepting: only the endpoint closing does.
        let incoming = match endpoint.accept().await {
            Ok(Some(incoming)) => incoming,
            Ok(None) => break,
            Err(error) => {
                switchy_log::warn!(error = %error, "share.relay.accept_failed");
                continue;
            }
        };
        let relay = Arc::clone(&relay);
        tokio::spawn(scope.scoped(async move {
                match incoming.accept().await {
                    Ok(connection) => {
                        switchy_log::info!(host = %connection.remote_id(), "share.relay.host_connected");
                        relay.serve_host(connection).await;
                        switchy_log::info!("share.relay.host_gone");
                    }
                    Err(error) => {
                        switchy_log::info!(error = %error, "share.relay.handshake_failed");
                    }
                }
            }));
    }
    switchy_log::warn!("share.relay.endpoint_closed");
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
    let relay = Relay::new(config.public.clone());
    let tls = config
        .tls
        .as_ref()
        .map(|(cert, key)| server_config(cert, key))
        .transpose()?;
    let listener = tokio::net::TcpListener::bind(config.http)
        .await
        .with_context(|| format!("listen on {}", config.http))?;
    let http = listener.local_addr()?;

    let accepting = endpoint.clone();
    let hosts = Arc::clone(&relay);
    let accept_scope = scope.clone();
    let quic = tokio::spawn(scope.scoped(accept_hosts(accepting, hosts, accept_scope)));
    let router: Arc<dyn Router> = Arc::new(Shares {
        relay: Arc::clone(&relay),
        contact: config.contact.clone(),
    });
    let mut tasks = Vec::new();
    if let Some(path) = config.blocked.clone() {
        let relay = Arc::clone(&relay);
        tasks.push(tokio::spawn(async move {
            loop {
                if let Ok(text) = std::fs::read_to_string(&path) {
                    relay.set_blocked(parse_blocked(&text));
                }
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        }));
    }
    let port = config.public.port;
    let visit_scope = scope.clone();
    let front = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            };
            let (router, tls) = (Arc::clone(&router), tls.clone());
            tokio::spawn(visit_scope.scoped(async move {
                let _ = serve_any(stream, router.as_ref(), port, tls.as_ref()).await;
            }));
        }
    });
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
        endpoint,
        scope,
        tasks: {
            tasks.extend([quic, front]);
            tasks
        },
    })
}

/// A TLS configuration serving the certificate chain at `cert` with `key`.
fn server_config(cert: &Path, key: &Path) -> Result<Arc<bmux_ports_tls::rustls::ServerConfig>> {
    use bmux_ports_tls::rustls;
    let chain = rustls_pemfile::certs(&mut std::io::BufReader::new(
        std::fs::File::open(cert).with_context(|| format!("open {}", cert.display()))?,
    ))
    .collect::<std::result::Result<Vec<_>, _>>()?;
    let key = rustls_pemfile::private_key(&mut std::io::BufReader::new(
        std::fs::File::open(key).with_context(|| format!("open {}", key.display()))?,
    ))?
    .ok_or_else(|| bmux_error::err!("no private key in {}", key.display()))?;
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(chain, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}
