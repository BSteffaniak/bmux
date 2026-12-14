//! The gateway on this machine: `api.localhost:<port>` reaches the app
//! named `api`, and `api.desk.localhost:<port>` the app named `api` on the
//! saved host `desk`. Apps are named within their workspace
//! ([`bmux_ports_model::AppName`]): `api.work.localhost` is the `api` of the
//! workspace `work` here when no saved host is called `work` (saved hosts
//! come first), and `api.work.desk.localhost` the one on `desk`. A short
//! name several workspaces have reaches none of them: the page lists them.
//!
//! It listens on loopback only (IPv4, and IPv6 when available), so nothing
//! off this machine reaches it; paired devices reach apps through the
//! connections plugin's forwarded streams instead, which check their role.
//! Apps on saved hosts come the same way in reverse: the connections plugin
//! asks the host for the app and offers the stream on a one-shot loopback
//! port, which the gateway connects to as if the app ran here.
use crate::declaration::requires::forward_tunnels;
use crate::registry::{Lookup, Registry};
use crate::scan::Scanner;
use bmux_plugin_sdk::rt;
use bmux_ports_gateway::http1::Http1;
use bmux_ports_gateway::origin::{Screen, cross_site, is_loopback_host, refused};
use bmux_ports_gateway::{
    Admission, Connecting, Listing, Request, Router, Screened, Unreachable, Upstream, serve_any,
};
use bmux_ports_model::{AppName, Label, Route, Transport};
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
    /// The URL of the app named `name` on this machine, when the gateway
    /// listens.
    pub fn url(&self, name: &AppName) -> Option<String> {
        self.address
            .map(|address| Route::local(name).url(self.secure, address.port()))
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

/// What asking a saved host for an app came to.
enum Remote {
    Reached(Result<Upstream, Unreachable>),
    /// The host is this machine.
    ThisMachine,
    /// No saved host has that name.
    NoSuchHost,
}

impl Local {
    /// What `name` reaches on this machine, looking again once when it
    /// reaches nothing.
    async fn find(&self, name: &AppName) -> Lookup {
        match self.registry.find(name) {
            Lookup::Missing => {
                self.scanner.refresh().await;
                self.registry.find(name)
            }
            found => found,
        }
    }

    /// The app `name` on this machine.
    async fn local(&self, name: &AppName) -> Result<Upstream, Unreachable> {
        let endpoint = match self.find(name).await {
            Lookup::Found(endpoint) => endpoint,
            Lookup::Missing => return Err(Unreachable::NotFound),
            Lookup::Ambiguous(names) => return Err(ambiguous(name, &names)),
        };
        if endpoint.transport == Transport::Udp {
            return Err(udp_app(&endpoint.name));
        }
        // One that refuses may have moved or stopped: look again, once,
        // before answering.
        if let Ok(stream) = rt::net::TcpStream::connect(endpoint.connect_address()).await {
            return Ok(Box::new(stream) as Upstream);
        }
        self.scanner.refresh().await;
        let Some(endpoint) = self.registry.get(&endpoint.name) else {
            return Err(Unreachable::NotFound);
        };
        let stream = rt::net::TcpStream::connect(endpoint.connect_address())
            .await
            .map_err(|error| {
                Unreachable::Unavailable(format!("not accepting connections ({error})"))
            })?;
        Ok(Box::new(stream) as Upstream)
    }

    /// The app `name` on saved host `host`, through a tunnel the
    /// connections plugin offers.
    async fn remote(&self, host: &Label, name: &AppName) -> Remote {
        use forward_tunnels::TunnelError;
        let answer = self.tunnels.open(host.to_string(), name.to_string()).await;
        let tunnel = match answer {
            Ok(Ok(tunnel)) => tunnel,
            Ok(Err(TunnelError::ThisMachine)) => return Remote::ThisMachine,
            Ok(Err(TunnelError::HostNotFound)) => {
                if self.this_host.as_ref() == Some(host) {
                    return Remote::ThisMachine;
                }
                return Remote::NoSuchHost;
            }
            Ok(Err(TunnelError::NotFound)) => return Remote::Reached(Err(Unreachable::NotFound)),
            Ok(Err(TunnelError::Forbidden)) => {
                return Remote::Reached(Err(Unreachable::Forbidden));
            }
            Ok(Err(TunnelError::Unreachable { reason } | TunnelError::Unavailable { reason })) => {
                return Remote::Reached(Err(Unreachable::Unavailable(reason)));
            }
            Err(error) => {
                if self.this_host.as_ref() == Some(host) {
                    return Remote::ThisMachine;
                }
                // Without remote access, no saved host is known.
                switchy_log::debug!(error = %error, "ports.gateway.tunnel_failed");
                return Remote::NoSuchHost;
            }
        };
        if tunnel.datagrams {
            return Remote::Reached(Err(udp_app(name)));
        }
        Remote::Reached(connect_tunnel(&tunnel).await.map_err(|error| {
            Unreachable::Unavailable(format!("the tunnel to '{host}' closed ({error})"))
        }))
    }
}

/// Which hosts' pages are the apps' own: this machine by name, and its
/// network names (`<app>-<this>.local`).
fn trusted(this_host: Option<Label>) -> impl Fn(&str) -> bool + Send + 'static {
    move |host: &str| {
        is_loopback_host(host)
            || this_host.as_ref().is_some_and(|this| {
                host.strip_suffix(".local")
                    .and_then(|name| name.strip_suffix(this.as_str()))
                    .is_some_and(|app| app.ends_with('-'))
            })
    }
}

/// Why a short name reaches no app: several workspaces have one.
fn ambiguous(name: &AppName, names: &[AppName]) -> Unreachable {
    let full: Vec<String> = names
        .iter()
        .map(|name| Route::local(name).host_name())
        .collect();
    Unreachable::Unavailable(format!(
        "several workspaces have an app named {name}: {}",
        full.join(", ")
    ))
}

/// Why the gateway (HTTP) doesn't reach a UDP app, and what does.
fn udp_app(app: &AppName) -> Unreachable {
    Unreachable::Unavailable(format!(
        "{app} is a UDP app, which a browser can't reach; use `bmux ports forward {app}` for a local UDP port"
    ))
}

/// Connect to an offered tunnel and send its token.
pub async fn connect_tunnel(tunnel: &forward_tunnels::Tunnel) -> std::io::Result<Upstream> {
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
            let Some(host) = &route.host else {
                return self.local(&route.name()).await;
            };
            match self.remote(host, &route.name()).await {
                Remote::Reached(reached) => reached,
                Remote::ThisMachine => self.local(&route.name()).await,
                // `api.<label>.localhost`, with no saved host `<label>`: the
                // app in workspace `<label>` here.
                Remote::NoSuchHost => match route.as_workspace() {
                    Some(here) => match self.local(&here.name()).await {
                        Err(Unreachable::NotFound) => Err(Unreachable::Unavailable(format!(
                            "no saved host or workspace here is named '{host}'; \
                             `bmux connect --pair` saves a host"
                        ))),
                        reached => reached,
                    },
                    None => Err(Unreachable::Unavailable(format!(
                        "no saved host is named '{host}'; `bmux connect --pair` saves one"
                    ))),
                },
            }
        })
    }

    // Requests other sites' pages make reach no app, here or on a saved
    // host: only the apps' own pages (and this machine's network names)
    // count, links followed, and programs that aren't browsers.
    fn screen(&self, request: &Request<'_>) -> Screened {
        if cross_site(request.head, &trusted(self.this_host.clone())) {
            Screened::Answer(refused())
        } else {
            Screened::Pass(None)
        }
    }

    // And every later request on the kept-alive connection.
    fn wrap(&self, _route: &Route, _peer: Option<SocketAddr>, upstream: Upstream) -> Upstream {
        Box::new(Http1::new(
            upstream,
            Screen::new(trusted(self.this_host.clone()), None),
        ))
    }

    // The app list only for this machine's own names.
    fn serves_index(&self, host: Option<&str>) -> bool {
        host.is_none_or(is_loopback_host)
    }

    fn apps(&self) -> Listing<'_> {
        Box::pin(async {
            self.scanner.refresh().await;
            self.registry
                .endpoints()
                .into_iter()
                .map(|endpoint| Route::local(&endpoint.name))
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

/// The routers connections are served through: this machine's, and, when
/// the gateway serves the network too, other machines'.
#[derive(Clone)]
struct Routers {
    local: Arc<dyn Router>,
    lan: Option<Arc<dyn Router>>,
    /// The connections held, across both listeners.
    admission: Admission,
}

impl Routers {
    /// The router for a connection from `peer`: another machine's goes to
    /// the network router, or is refused when there is none.
    fn for_peer(&self, peer: SocketAddr) -> Option<&Arc<dyn Router>> {
        let local = match peer.ip() {
            IpAddr::V4(ip) => ip.is_loopback(),
            IpAddr::V6(ip) => {
                ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|ip| ip.is_loopback())
            }
        };
        if local {
            Some(&self.local)
        } else if bmux_ports_model::forwarded::is_nearby(peer.ip()) {
            // Only machines on a network this one is on: private, shared
            // (CGNAT), link-local and unique-local addresses.
            self.lan.as_ref()
        } else {
            None
        }
    }
}

/// Listen on `port` and serve connections until the activation ends: HTTP,
/// and HTTPS on the same port when `https` is given. On loopback only,
/// unless `lan` is given: then on every interface, with connections from
/// other machines served through it.
pub async fn run(
    port: u16,
    router: Local,
    status: Arc<Shared>,
    https: Option<Https>,
    lan: Option<crate::lan::Lan>,
) {
    let (v4_ip, v6_ip): (IpAddr, IpAddr) = if lan.is_some() {
        (Ipv4Addr::UNSPECIFIED.into(), Ipv6Addr::UNSPECIFIED.into())
    } else {
        (Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into())
    };
    let v4 = match rt::net::TcpListener::bind(SocketAddr::new(v4_ip, port)).await {
        Ok(listener) => listener,
        Err(error) => {
            switchy_log::warn!(port, error = %error, "ports.gateway.bind_failed");
            status.set(Status {
                address: None,
                error: Some(format!("could not listen on {v4_ip}:{port}: {error}")),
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
    let routers = Routers {
        local: Arc::new(router),
        lan: lan.map(|lan| Arc::new(lan) as Arc<dyn Router>),
        admission: Admission::default(),
    };
    let tls = https.map(|https| https.config);
    // Browsers try `::1` for `*.localhost` too; serve it when this machine has
    // IPv6 loopback, and fall back to IPv4 alone otherwise.
    // (On a dual-stack system the unspecified IPv4 bind may already take
    // IPv6 too; the second bind then fails and the first serves both.)
    let v6 = rt::net::TcpListener::bind(SocketAddr::new(v6_ip, port))
        .await
        .ok();
    if let Some(v6) = v6 {
        drop(rt::spawn_named(
            "ports-gateway-v6",
            accept(v6, routers.clone(), port, tls.clone()),
        ));
    }
    accept(v4, routers, port, tls).await;
}

async fn accept(
    listener: rt::net::TcpListener,
    routers: Routers,
    port: u16,
    tls: Option<Arc<bmux_ports_tls::rustls::ServerConfig>>,
) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                // Another machine, with the network not served: close.
                let Some(router) = routers.for_peer(peer).map(Arc::clone) else {
                    continue;
                };
                // As many held as may be: close.
                let Some(admitted) = routers.admission.admit(peer.ip()) else {
                    switchy_log::debug!(peer = %peer, "ports.gateway.connection_refused");
                    continue;
                };
                let tls = tls.clone();
                drop(rt::spawn_named("ports-gateway-connection", async move {
                    let _admitted = admitted;
                    if let Err(error) =
                        serve_any(stream, router.as_ref(), port, tls.as_ref(), Some(peer)).await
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
