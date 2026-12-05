//! The gateway on this machine: `api.localhost:<port>` reaches the app
//! named `api`, and `api.desk.localhost:<port>` the app named `api` on the
//! saved host `desk`.
//!
//! It listens on loopback only (IPv4, and IPv6 when available), so nothing
//! off this machine reaches it; paired devices reach apps through the
//! connections plugin's forwarded streams instead, which check their role.
//! Apps on saved hosts come the same way in reverse: the connections plugin
//! asks the host for the app and offers the stream on a one-shot loopback
//! port, which the gateway connects to as if the app ran here.
use crate::declaration::requires::forward_tunnels;
use crate::registry::Registry;
use crate::scan::Scanner;
use bmux_plugin_sdk::rt;
use bmux_ports_gateway::{Connecting, Listing, Router, Unreachable, Upstream, serve_any};
use bmux_ports_model::{Label, Route};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use switchy_async::io::AsyncWriteExt as _;

/// Where the gateway listens, or why it doesn't.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub address: Option<SocketAddr>,
    pub error: Option<String>,
    /// Whether app URLs are `https` (the gateway serves HTTPS and the
    /// settings prefer it).
    pub secure: bool,
}

impl Status {
    /// The URL of the app named `app` on this machine, when the gateway
    /// listens.
    pub fn url(&self, app: &Label) -> Option<String> {
        self.address.map(|address| {
            Route {
                app: app.clone(),
                host: None,
            }
            .url(self.secure, address.port())
        })
    }
}

/// The gateway's status, shared with the providers.
#[derive(Default)]
pub struct Shared(RwLock<Status>);

impl Shared {
    pub fn get(&self) -> Status {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub fn set_for_test(&self, address: SocketAddr) {
        self.set(Status {
            address: Some(address),
            error: None,
            secure: false,
        });
    }

    fn set(&self, status: Status) {
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = status;
    }
}

/// Routes to apps on this machine and on saved hosts.
pub struct Local {
    pub registry: Arc<Registry>,
    pub scanner: Arc<Scanner>,
    pub tunnels: forward_tunnels::v1::Client,
    /// This machine's own name as a label: `api.<it>.localhost` is local.
    pub this_host: Option<Label>,
}

/// This machine's name as a route label: its host name up to the first dot.
pub fn this_host() -> Option<Label> {
    bmux_ports_discovery::host_name()
        .and_then(|name| name.split('.').next().and_then(Label::derive))
}

impl Local {
    /// The app on this machine, looking again once when it isn't there.
    async fn local(&self, app: &Label) -> Result<Upstream, Unreachable> {
        // A name nobody knows yet may be a server that just started, and
        // one that refuses may have moved or stopped: look again, once,
        // before answering.
        if let Some(endpoint) = self.registry.get(app)
            && let Ok(stream) = rt::net::TcpStream::connect(endpoint.connect_address()).await
        {
            return Ok(Box::new(stream) as Upstream);
        }
        self.scanner.refresh().await;
        let endpoint = self.registry.get(app).ok_or(Unreachable::NotFound)?;
        let stream = rt::net::TcpStream::connect(endpoint.connect_address())
            .await
            .map_err(|error| {
                Unreachable::Unavailable(format!("not accepting connections ({error})"))
            })?;
        Ok(Box::new(stream) as Upstream)
    }

    /// The app on saved host `host`, through a tunnel the connections plugin
    /// offers; `None` when `host` turns out to be this machine.
    async fn remote(&self, host: &Label, app: &Label) -> Option<Result<Upstream, Unreachable>> {
        use forward_tunnels::TunnelError;
        let answer = self.tunnels.open(host.to_string(), app.to_string()).await;
        let tunnel = match answer {
            Ok(Ok(tunnel)) => tunnel,
            Ok(Err(TunnelError::ThisMachine)) => return None,
            Ok(Err(TunnelError::HostNotFound)) => {
                if self.this_host.as_ref() == Some(host) {
                    return None;
                }
                return Some(Err(Unreachable::Unavailable(format!(
                    "no saved host is named '{host}'; `bmux connect --pair` saves one"
                ))));
            }
            Ok(Err(TunnelError::NotFound)) => return Some(Err(Unreachable::NotFound)),
            Ok(Err(TunnelError::Forbidden)) => return Some(Err(Unreachable::Forbidden)),
            Ok(Err(TunnelError::Unreachable { reason } | TunnelError::Unavailable { reason })) => {
                return Some(Err(Unreachable::Unavailable(reason)));
            }
            Err(error) => {
                if self.this_host.as_ref() == Some(host) {
                    return None;
                }
                switchy_log::debug!(error = %error, "ports.gateway.tunnel_failed");
                return Some(Err(Unreachable::Unavailable(
                    "apps on other hosts need remote access (the bmux.connections plugin)"
                        .to_owned(),
                )));
            }
        };
        Some(connect_tunnel(&tunnel).await.map_err(|error| {
            Unreachable::Unavailable(format!("the tunnel to '{host}' closed ({error})"))
        }))
    }
}

/// Connect to an offered tunnel and send its token.
async fn connect_tunnel(tunnel: &forward_tunnels::Tunnel) -> std::io::Result<Upstream> {
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid tunnel offer");
    let address: SocketAddr = tunnel.address.parse().map_err(|_| invalid())?;
    let token = decode_hex(&tunnel.token).ok_or_else(invalid)?;
    let mut stream = rt::net::TcpStream::connect(address).await?;
    stream.write_all(&token).await?;
    Ok(Box::new(stream) as Upstream)
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    text.len().is_multiple_of(2).then_some(())?;
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

impl Router for Local {
    fn connect<'a>(&'a self, route: &'a Route) -> Connecting<'a> {
        Box::pin(async move {
            if let Some(host) = &route.host
                && let Some(remote) = self.remote(host, &route.app).await
            {
                return remote;
            }
            self.local(&route.app).await
        })
    }

    fn apps(&self) -> Listing<'_> {
        Box::pin(async {
            self.scanner.refresh().await;
            self.registry
                .endpoints()
                .into_iter()
                .map(|endpoint| Route {
                    app: endpoint.name,
                    host: None,
                })
                .collect()
        })
    }
}

/// How the gateway serves HTTPS, when it does.
pub struct Https {
    pub config: Arc<bmux_ports_tls::rustls::ServerConfig>,
    /// Whether app URLs use it.
    pub preferred: bool,
}

/// Listen on `port` on loopback and serve connections through `router`
/// until the activation ends: HTTP, and HTTPS on the same port when `https`
/// is given.
pub async fn run(port: u16, router: Local, status: Arc<Shared>, https: Option<Https>) {
    let v4 =
        match rt::net::TcpListener::bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)).await {
            Ok(listener) => listener,
            Err(error) => {
                switchy_log::warn!(port, error = %error, "ports.gateway.bind_failed");
                status.set(Status {
                    address: None,
                    error: Some(format!("could not listen on 127.0.0.1:{port}: {error}")),
                    secure: false,
                });
                return;
            }
        };
    let address = v4.local_addr().ok();
    status.set(Status {
        address,
        error: None,
        secure: https.as_ref().is_some_and(|https| https.preferred),
    });
    let port = address.map_or(port, |address| address.port());
    let router: Arc<dyn Router> = Arc::new(router);
    let tls = https.map(|https| https.config);
    // Browsers try `::1` for `*.localhost` too; serve it when this machine has
    // IPv6 loopback, and fall back to IPv4 alone otherwise.
    let v6 = rt::net::TcpListener::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port))
        .await
        .ok();
    if let Some(v6) = v6 {
        let router = Arc::clone(&router);
        drop(rt::spawn_named(
            "ports-gateway-v6",
            accept(v6, router, port, tls.clone()),
        ));
    }
    accept(v4, router, port, tls).await;
}

async fn accept(
    listener: rt::net::TcpListener,
    router: Arc<dyn Router>,
    port: u16,
    tls: Option<Arc<bmux_ports_tls::rustls::ServerConfig>>,
) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let router = Arc::clone(&router);
                let tls = tls.clone();
                drop(rt::spawn_named("ports-gateway-connection", async move {
                    if let Err(error) = serve_any(stream, router.as_ref(), port, tls.as_ref()).await
                    {
                        switchy_log::debug!(error = %error, "ports.gateway.connection_ended");
                    }
                }));
            }
            Err(error) => {
                switchy_log::debug!(error = %error, "ports.gateway.accept_failed");
                // Out of file descriptors, say: let it pass instead of spinning.
                rt::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
}
