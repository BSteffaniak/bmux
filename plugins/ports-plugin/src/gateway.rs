//! The gateway on this machine: `api.localhost:<port>` reaches the app
//! named `api`.
//!
//! It listens on loopback only (IPv4, and IPv6 when available), so nothing
//! off this machine reaches it; paired devices reach apps through the
//! connections plugin's forwarded streams instead, which check their role.
use crate::registry::Registry;
use crate::scan::Scanner;
use bmux_plugin_sdk::rt;
use bmux_ports_gateway::{Connecting, Listening, Listing, Router, Unreachable, Upstream, serve};
use bmux_ports_model::Route;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, RwLock};

/// Where the gateway listens, or why it doesn't.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub address: Option<SocketAddr>,
    pub error: Option<String>,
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
        });
    }

    fn set(&self, status: Status) {
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = status;
    }
}

/// Routes to apps on this machine.
struct Local {
    registry: Arc<Registry>,
    scanner: Arc<Scanner>,
}

impl Router for Local {
    fn connect<'a>(&'a self, route: &'a Route) -> Connecting<'a> {
        Box::pin(async move {
            if route.host.is_some() {
                return Err(Unreachable::Unavailable(
                    "apps on other hosts aren't reachable through this gateway yet".to_owned(),
                ));
            }
            // A name nobody knows yet may be a server that just started, and
            // one that refuses may have moved or stopped: look again, once,
            // before answering.
            if let Some(endpoint) = self.registry.get(&route.app)
                && let Ok(stream) = rt::net::TcpStream::connect(endpoint.connect_address()).await
            {
                return Ok(Box::new(stream) as Upstream);
            }
            self.scanner.refresh().await;
            let endpoint = self.registry.get(&route.app).ok_or(Unreachable::NotFound)?;
            let stream = rt::net::TcpStream::connect(endpoint.connect_address())
                .await
                .map_err(|error| {
                    Unreachable::Unavailable(format!("not accepting connections ({error})"))
                })?;
            Ok(Box::new(stream) as Upstream)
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

/// Listen on `port` on loopback and serve connections until the activation
/// ends.
pub async fn run(port: u16, registry: Arc<Registry>, scanner: Arc<Scanner>, status: Arc<Shared>) {
    let v4 =
        match rt::net::TcpListener::bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)).await {
            Ok(listener) => listener,
            Err(error) => {
                switchy_log::warn!(port, error = %error, "ports.gateway.bind_failed");
                status.set(Status {
                    address: None,
                    error: Some(format!("could not listen on 127.0.0.1:{port}: {error}")),
                });
                return;
            }
        };
    let address = v4.local_addr().ok();
    status.set(Status {
        address,
        error: None,
    });
    let port = address.map_or(port, |address| address.port());
    let router: Arc<dyn Router> = Arc::new(Local { registry, scanner });
    let listening = Listening {
        port,
        secure: false,
    };
    // Browsers try `::1` for `*.localhost` too; serve it when this machine has
    // IPv6 loopback, and fall back to IPv4 alone otherwise.
    let v6 = rt::net::TcpListener::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port))
        .await
        .ok();
    if let Some(v6) = v6 {
        let router = Arc::clone(&router);
        drop(rt::spawn_named(
            "ports-gateway-v6",
            accept(v6, router, listening),
        ));
    }
    accept(v4, router, listening).await;
}

async fn accept(listener: rt::net::TcpListener, router: Arc<dyn Router>, listening: Listening) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let router = Arc::clone(&router);
                drop(rt::spawn_named("ports-gateway-connection", async move {
                    if let Err(error) = serve(stream, router.as_ref(), listening).await {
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
