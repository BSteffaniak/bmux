//! The apps this machine has names for, looked up when asked: ports named
//! with `expose`, then processes listening with a name in `BMUX_PORT_NAME`.
//!
//! A lookup reads the machine's listening sockets and processes, so it runs
//! at most once per [`FRESH`]; a request for a name the last lookup didn't
//! have, or that no longer answers, looks again (within that bound). Names
//! are assigned with [`bmux_ports_model::names::assign`], so an exposed name
//! always wins and a process keeps its name while it runs.
use bmux_ports_gateway::http1::Http1;
use bmux_ports_gateway::origin::{Screen, cross_site, is_loopback_host, refused};
use bmux_ports_gateway::{Connecting, Listing, Request, Router, Screened, Unreachable, Upstream};
use bmux_ports_model::exposed::Store;
use bmux_ports_model::{Label, Route, names};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a lookup answers before the next one may run.
const FRESH: Duration = Duration::from_secs(1);

/// An app with a name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    pub name: Label,
    pub address: SocketAddr,
}

/// Who asks for a name: a port named by hand, or a listening process.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Exposed(Label),
    Process { pid: u32, port: u16 },
}

#[derive(Default)]
struct Looked {
    at: Option<Instant>,
    apps: Vec<App>,
    held: BTreeMap<Label, Key>,
}

/// The machine's named apps, and the gateway's router to them.
pub struct Apps {
    store: Store,
    looked: Mutex<Looked>,
}

impl Apps {
    pub fn new(state: &Path) -> Self {
        Self {
            store: Store::new(state),
            looked: Mutex::default(),
        }
    }

    /// The apps now, looking when the last lookup is older than [`FRESH`].
    pub fn look(&self) -> Vec<App> {
        let mut looked = self
            .looked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if looked.at.is_some_and(|at| at.elapsed() < FRESH) {
            return looked.apps.clone();
        }
        let (exposed, problems) = self.store.load();
        for problem in problems {
            eprintln!("bmux-ports: {problem}");
        }
        let found = bmux_ports_discovery::Snapshot::read()
            .map(|snapshot| snapshot.named())
            .unwrap_or_default();
        let mut addresses = BTreeMap::new();
        let mut requests = Vec::new();
        for entry in exposed {
            addresses.insert(Key::Exposed(entry.name.clone()), entry.address);
            requests.push((Key::Exposed(entry.name.clone()), entry.name));
        }
        for found in found {
            let Some(name) = found.name.as_deref().and_then(Label::derive) else {
                continue;
            };
            let key = Key::Process {
                pid: found.pid,
                port: found.address.port(),
            };
            addresses.insert(key.clone(), found.address);
            requests.push((key, name));
        }
        let assigned = names::assign(&requests, &looked.held);
        looked.held = assigned
            .iter()
            .map(|(key, name)| (name.clone(), key.clone()))
            .collect();
        let mut apps: Vec<App> = assigned
            .into_iter()
            .filter_map(|(key, name)| {
                Some(App {
                    address: *addresses.get(&key)?,
                    name,
                })
            })
            .collect();
        apps.sort_by(|a, b| a.name.cmp(&b.name));
        looked.apps.clone_from(&apps);
        looked.at = Some(Instant::now());
        drop(looked);
        apps
    }

    fn find(&self, name: &Label) -> Option<App> {
        self.look().into_iter().find(|app| &app.name == name)
    }

    /// Look again on the next [`Self::look`].
    fn stale(&self) {
        self.looked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .at = None;
    }
}

/// Where to connect for `address`: its own address, or loopback for one
/// listening on every interface.
fn connect_address(address: SocketAddr) -> SocketAddr {
    if address.ip().is_unspecified() {
        let loopback = if address.is_ipv4() {
            std::net::Ipv4Addr::LOCALHOST.into()
        } else {
            std::net::Ipv6Addr::LOCALHOST.into()
        };
        SocketAddr::new(loopback, address.port())
    } else {
        address
    }
}

async fn connect(app: &App) -> std::io::Result<Upstream> {
    let stream = switchy_async::net::TcpStream::connect(connect_address(app.address)).await?;
    Ok(Box::new(stream) as Upstream)
}

impl Router for Apps {
    // Requests other sites' pages make reach no app; the app list only for
    // this machine's own names.
    fn screen(&self, request: &Request<'_>) -> Screened {
        if cross_site(request.head, &is_loopback_host) {
            Screened::Answer(refused())
        } else {
            Screened::Pass(None)
        }
    }

    fn serves_index(&self, host: Option<&str>) -> bool {
        host.is_none_or(is_loopback_host)
    }

    // And every later request on the kept-alive connection.
    fn wrap(
        &self,
        _route: &Route,
        _peer: Option<std::net::SocketAddr>,
        upstream: Upstream,
    ) -> Upstream {
        Box::new(Http1::new(upstream, Screen::new(is_loopback_host, None)))
    }

    fn connect<'a>(&'a self, route: &'a Route) -> Connecting<'a> {
        Box::pin(async move {
            if route.host.is_some() {
                return Err(Unreachable::Unavailable(
                    "apps on other machines are reached through bmux and its paired hosts"
                        .to_owned(),
                ));
            }
            if let Some(app) = self.find(&route.app)
                && let Ok(stream) = connect(&app).await
            {
                return Ok(stream);
            }
            // Unknown, or it stopped answering: look again, once.
            self.stale();
            let app = self.find(&route.app).ok_or(Unreachable::NotFound)?;
            connect(&app).await.map_err(|error| {
                Unreachable::Unavailable(format!("not accepting connections ({error})"))
            })
        })
    }

    fn apps(&self) -> Listing<'_> {
        Box::pin(async move {
            self.look()
                .into_iter()
                .map(|app| Route {
                    app: app.name,
                    workspace: None,
                    host: None,
                })
                .collect()
        })
    }
}
