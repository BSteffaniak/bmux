//! Apps on the networks this machine is on, for devices that don't run bmux.
//!
//! With `[lan] enabled = true` the gateway listens on every interface, not
//! only loopback, and a connection from another machine is routed by [`Lan`]:
//! it reaches only apps shared with [`Sharing::Network`], by the name
//! `<app>-<host>.local`, over plain HTTP (the local CA vouches for
//! `localhost` names only, and other devices don't trust it anyway).
//! Connections from this machine keep the full local router.
//!
//! [`Announcer`] makes those names resolve on the network: for each shared
//! app it keeps one registration with the system's mDNS responder, through
//! its own tool (`dns-sd -P` with Bonjour on macOS, `avahi-publish` with
//! Avahi on Linux), which publishes the name at this machine's LAN address
//! (and, with Bonjour, an `_http._tcp` service a browser can find). A
//! registration ends when its app stops being shared or stops running, and
//! all of them when the plugin stops.
use crate::registry::Registry;
use bmux_plugin_sdk::rt;
use bmux_ports_gateway::http1::Http1;
use bmux_ports_gateway::origin::Screen;
use bmux_ports_gateway::{Connecting, Listing, Request, Router, Screened, Unreachable, Upstream};
use bmux_ports_model::forwarded::{Forwarded, UNKNOWN_CLIENT, rewrite_request};
use bmux_ports_model::{AppName, Endpoint, Label, Route, Sharing};
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

/// The network name of `app` on the machine named `host`.
pub fn lan_name(app: &Label, host: &Label) -> String {
    format!("{app}-{host}.local")
}

/// The apps shared with the network, by name.
fn shared(registry: &Registry) -> Vec<Endpoint> {
    registry
        .endpoints()
        .into_iter()
        // Only ports named by hand are shared with the network, and they are
        // named outside every workspace: `<app>-<host>.local` has room for no
        // more.
        .filter(|endpoint| {
            endpoint.sharing == Sharing::Network && endpoint.name.workspace.is_none()
        })
        .collect()
}

/// Routes connections from other machines: only apps shared with the
/// network, named `<app>-<host>.local`.
pub struct Lan {
    pub registry: Arc<Registry>,
    pub host: Label,
}

/// The address another machine's request is named as from.
fn client(peer: Option<SocketAddr>) -> std::net::IpAddr {
    peer.map_or(UNKNOWN_CLIENT, |peer| peer.ip().to_canonical())
}

impl Lan {
    /// The app a network name names: `<app>-<host>.local`, any case, with or
    /// without a port or a trailing dot.
    fn app(&self, authority: &str) -> Option<Label> {
        app_named(&self.host, authority)
    }
}

/// The app `authority` names on the machine named `host`
/// (`<app>-<host>.local`).
fn app_named(host: &Label, authority: &str) -> Option<Label> {
    let name = authority
        .rsplit_once(':')
        .filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
        .map_or(authority, |(name, _)| name);
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    let app = name
        .strip_suffix(".local")?
        .strip_suffix(&format!("-{host}"))?;
    Label::new(app).ok()
}

impl Router for Lan {
    fn connect<'a>(&'a self, route: &'a Route) -> Connecting<'a> {
        Box::pin(async move {
            // Not shared with the network is not there, as far as another
            // machine can tell.
            let endpoint = shared(&self.registry)
                .into_iter()
                .find(|endpoint| endpoint.name == AppName::bare(route.app.clone()))
                .ok_or(Unreachable::NotFound)?;
            let stream = rt::net::TcpStream::connect(endpoint.connect_address())
                .await
                .map_err(|error| {
                    Unreachable::Unavailable(format!("not accepting connections ({error})"))
                })?;
            Ok(Box::new(stream) as Upstream)
        })
    }

    fn apps(&self) -> Listing<'_> {
        Box::pin(async move {
            shared(&self.registry)
                .into_iter()
                .map(|endpoint| Route::local(&endpoint.name))
                .collect()
        })
    }

    fn route(&self, host: &str) -> Option<Route> {
        self.app(host).map(|app| Route::local(&AppName::bare(app)))
    }

    fn host_name(&self, route: &Route) -> String {
        lan_name(&route.app, &self.host)
    }

    // The app list only for this machine's network names and addresses.
    fn serves_index(&self, host: Option<&str>) -> bool {
        host.is_none_or(|host| {
            let name = host
                .rsplit_once(':')
                .filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
                .map_or(host, |(name, _)| name)
                .trim_end_matches('.')
                .to_ascii_lowercase();
            name.strip_suffix(".local").is_some()
                || name
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<std::net::IpAddr>()
                    .is_ok()
        })
    }

    // Another machine's request reaches the app from loopback: the app is
    // told who sent it, and nobody else may say. Requests other sites'
    // pages make are refused, as on this machine.
    fn screen(&self, request: &Request<'_>) -> Screened {
        let host = self.host.clone();
        if bmux_ports_gateway::origin::cross_site(request.head, &move |authority: &str| {
            app_named(&host, authority).is_some()
        }) {
            return Screened::Answer(bmux_ports_gateway::origin::refused());
        }
        let forwarded = Forwarded {
            client: client(request.peer),
            proto: "http",
            close: false,
            drop: &[],
        };
        // Rewritten on the stream ([`Router::wrap`]); one that can't be is
        // refused here.
        if rewrite_request(request.head, &forwarded).is_none() {
            return Screened::Answer(bmux_ports_gateway::page(
                400,
                "Bad request",
                "<p>That isn't an HTTP request the gateway can read.</p>",
            ));
        }
        Screened::Pass(None)
    }

    // Every request on the kept-alive connection, the first included, is
    // screened the same way and names its sender.
    fn wrap(&self, _route: &Route, peer: Option<SocketAddr>, upstream: Upstream) -> Upstream {
        let host = self.host.clone();
        Box::new(Http1::new(
            upstream,
            Screen::new(
                move |authority: &str| app_named(&host, authority).is_some(),
                Some(client(peer)),
            ),
        ))
    }
}

/// One app's registration with the mDNS responder.
struct Registration {
    address: Ipv4Addr,
    child: rt::process::Child,
}

/// Keeps one mDNS registration per app shared with the network.
pub struct Announcer {
    registry: Arc<Registry>,
    host: Label,
    port: u16,
    registrations: Mutex<BTreeMap<Label, Registration>>,
    /// Whether a failure to start the responder's tool was logged already.
    warned: std::sync::atomic::AtomicBool,
}

impl Announcer {
    pub fn new(registry: Arc<Registry>, host: Label, port: u16) -> Arc<Self> {
        Arc::new(Self {
            registry,
            host,
            port,
            registrations: Mutex::default(),
            warned: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The command registering `app` at `address`, on systems with a tool.
    fn command(&self, app: &Label, address: Ipv4Addr) -> Option<rt::process::Command> {
        let name = lan_name(app, &self.host);
        let mut command;
        if cfg!(target_os = "macos") {
            command = rt::process::Command::new("dns-sd");
            command.args([
                "-P".to_owned(),
                format!("{app} on {}", self.host),
                "_http._tcp".to_owned(),
                "local".to_owned(),
                self.port.to_string(),
                name,
                address.to_string(),
            ]);
        } else if cfg!(target_os = "linux") {
            command = rt::process::Command::new("avahi-publish");
            command.args(["-a".to_owned(), "-R".to_owned(), name, address.to_string()]);
        } else {
            return None;
        }
        command
            .stdin(rt::process::Stdio::null())
            .stdout(rt::process::Stdio::null())
            .stderr(rt::process::Stdio::null())
            .kill_on_drop(true);
        Some(command)
    }

    /// Bring the registrations in line with the apps shared now, at this
    /// machine's LAN address now.
    pub fn update(&self) {
        let address = bmux_ports_discovery::lan_addresses().first().copied();
        let wanted: Vec<Label> = shared(&self.registry)
            .into_iter()
            .map(|endpoint| endpoint.name.app)
            .collect();
        let mut registrations = self
            .registrations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Gone, or registered at an address this machine no longer has.
        registrations.retain(|app, registration| {
            let keep = wanted.contains(app)
                && Some(registration.address) == address
                && registration
                    .child
                    .try_wait()
                    .is_ok_and(|exited| exited.is_none());
            if !keep {
                let _ = registration.child.start_kill();
            }
            keep
        });
        let Some(address) = address else {
            return;
        };
        for app in wanted {
            if registrations.contains_key(&app) {
                continue;
            }
            let Some(mut command) = self.command(&app, address) else {
                return;
            };
            match command.spawn() {
                Ok(child) => {
                    switchy_log::info!(app = %app, name = %lan_name(&app, &self.host), "ports.lan.announced");
                    registrations.insert(app, Registration { address, child });
                }
                Err(error) => {
                    if !self.warned.swap(true, std::sync::atomic::Ordering::Relaxed) {
                        switchy_log::warn!(
                            error = %error,
                            "ports.lan.announce_failed: install Bonjour (macOS) or Avahi (Linux) for .local names"
                        );
                    }
                    return;
                }
            }
        }
        drop(registrations);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_names_name_this_hosts_apps_only() {
        let lan = Lan {
            registry: Arc::default(),
            host: Label::new("desk").unwrap(),
        };
        assert_eq!(lan.app("api-desk.local").unwrap().as_str(), "api");
        assert_eq!(lan.app("API-Desk.local.:1355").unwrap().as_str(), "api");
        assert_eq!(lan.app("my-app-desk.local").unwrap().as_str(), "my-app");
        assert!(lan.app("api-laptop.local").is_none());
        assert!(lan.app("api-desk.localhost").is_none());
        assert!(lan.app("desk.local").is_none());
        assert_eq!(
            lan_name(&Label::new("api").unwrap(), &Label::new("desk").unwrap()),
            "api-desk.local"
        );
    }
}
