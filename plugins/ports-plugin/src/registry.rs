//! The apps this machine has names for.
//!
//! Two sources feed it: ports found listening in panes (replaced wholesale
//! by every scan) and ports named by hand with `expose` (kept until
//! `unexpose`). Every change reassigns names with
//! [`bmux_ports_model::names::assign`]: exposed names first, so a name given
//! by hand always wins, then found ports, each keeping the name it held while
//! it still asks for it.
use bmux_ports_model::{AppProtocol, Endpoint, Label, Origin, Sharing, Transport, names};
use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::sync::RwLock;
use switchy_uuid::Uuid;

/// Who asks for a name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    /// A port named by hand, under that name.
    Exposed(Label),
    /// A port found listening in a pane.
    Found {
        session: Uuid,
        pane: Uuid,
        port: u16,
    },
}

/// A port found listening in a pane, and the name it would like.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub session: Uuid,
    pub pane: Uuid,
    pub address: SocketAddr,
    pub command: Option<String>,
    pub wish: Label,
}

/// A port named by hand.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Exposed {
    address: SocketAddr,
    sharing: Sharing,
    transport: Transport,
}

/// Why `expose` or `unexpose` was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Another port was already named this by hand.
    Taken,
    /// No port is named this by hand.
    NotExposed,
}

#[derive(Default)]
struct Inner {
    found: Vec<Found>,
    exposed: BTreeMap<Label, Exposed>,
    /// Each name and who holds it, from the last assignment.
    held: BTreeMap<Label, Key>,
    endpoints: BTreeMap<Label, Endpoint>,
}

/// The machine's named apps; shared by the scanner, the gateway and the
/// providers.
#[derive(Default)]
pub struct Registry {
    inner: RwLock<Inner>,
    /// Told after every change, with no lock held.
    changed: RwLock<Vec<Listener>>,
}

/// What [`Registry::on_change`] calls.
pub type Listener = std::sync::Arc<dyn Fn() + Send + Sync>;

impl Registry {
    /// Call `listener` after every change from now on, after the listeners
    /// added before it.
    pub fn on_change(&self, listener: Listener) {
        self.changed
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(listener);
    }

    fn notify(&self) {
        let listeners = self
            .changed
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for listener in listeners {
            listener();
        }
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Inner> {
        self.inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Inner> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Replace the ports found in the panes a lookup covered (`None`: every
    /// pane) with what it found there. Returns the app names when they
    /// changed.
    pub fn set_found(
        &self,
        panes: Option<&HashSet<(Uuid, Uuid)>>,
        found: Vec<Found>,
    ) -> Option<Vec<String>> {
        let mut inner = self.write();
        let mut next: Vec<Found> = inner
            .found
            .iter()
            .filter(|kept| panes.is_some_and(|panes| !panes.contains(&(kept.session, kept.pane))))
            .cloned()
            .chain(found)
            .collect();
        next.sort_by_key(|found| (found.session, found.pane, found.address.port()));
        if inner.found == next {
            return None;
        }
        let before: Vec<Label> = inner.endpoints.keys().cloned().collect();
        inner.found = next;
        inner.reassign();
        let after: Vec<Label> = inner.endpoints.keys().cloned().collect();
        drop(inner);
        self.notify();
        (before != after).then(|| after.iter().map(ToString::to_string).collect())
    }

    /// Name `address` by hand. A name given by hand outranks one found in a
    /// pane: the found port is renamed.
    ///
    /// # Errors
    ///
    /// Refuses a name already given to another port by hand.
    pub fn expose(
        &self,
        name: &Label,
        address: SocketAddr,
        sharing: Sharing,
        transport: Transport,
    ) -> Result<Endpoint, Refusal> {
        let mut inner = self.write();
        if inner
            .exposed
            .get(name)
            .is_some_and(|exposed| exposed.address != address || exposed.transport != transport)
        {
            return Err(Refusal::Taken);
        }
        inner.exposed.insert(
            name.clone(),
            Exposed {
                address,
                sharing,
                transport,
            },
        );
        inner.held.insert(name.clone(), Key::Exposed(name.clone()));
        inner.reassign();
        let endpoint = inner.endpoints[name].clone();
        drop(inner);
        self.notify();
        Ok(endpoint)
    }

    /// Every port named by hand, by name.
    pub fn exposed(&self) -> Vec<bmux_ports_model::exposed::Entry> {
        self.read()
            .exposed
            .iter()
            .map(|(name, exposed)| bmux_ports_model::exposed::Entry {
                name: name.clone(),
                transport: exposed.transport,
                address: exposed.address,
                sharing: exposed.sharing,
            })
            .collect()
    }

    /// Forget a name given by hand.
    ///
    /// # Errors
    ///
    /// Refuses a name no port was given by hand.
    pub fn unexpose(&self, name: &Label) -> Result<(), Refusal> {
        let mut inner = self.write();
        let removed = inner.exposed.remove(name).is_some();
        if removed {
            inner.reassign();
        }
        drop(inner);
        if removed {
            self.notify();
            Ok(())
        } else {
            Err(Refusal::NotExposed)
        }
    }

    /// The app named `name`.
    pub fn get(&self, name: &Label) -> Option<Endpoint> {
        self.read().endpoints.get(name).cloned()
    }

    /// Every named app, sorted by name.
    pub fn endpoints(&self) -> Vec<Endpoint> {
        self.read().endpoints.values().cloned().collect()
    }
}

impl Inner {
    fn reassign(&mut self) {
        let exposed_ports: Vec<u16> = self
            .exposed
            .values()
            .filter(|exposed| exposed.transport == Transport::Tcp)
            .map(|exposed| exposed.address.port())
            .collect();
        // A port named by hand is that app; the scan finding it too is not a
        // second one.
        let found: Vec<&Found> = self
            .found
            .iter()
            .filter(|found| !exposed_ports.contains(&found.address.port()))
            .collect();
        let requests: Vec<(Key, Label)> = self
            .exposed
            .keys()
            .map(|name| (Key::Exposed(name.clone()), name.clone()))
            .chain(found.iter().map(|found| {
                (
                    Key::Found {
                        session: found.session,
                        pane: found.pane,
                        port: found.address.port(),
                    },
                    found.wish.clone(),
                )
            }))
            .collect();
        let assigned = names::assign(&requests, &self.held);
        let mut endpoints = BTreeMap::new();
        for (name, exposed) in &self.exposed {
            if let Some(assigned) = assigned.get(&Key::Exposed(name.clone())) {
                endpoints.insert(
                    assigned.clone(),
                    Endpoint {
                        name: assigned.clone(),
                        transport: exposed.transport,
                        address: exposed.address,
                        protocol: AppProtocol::Unknown,
                        origin: Origin::Exposed,
                        sharing: exposed.sharing,
                    },
                );
            }
        }
        for found in found {
            let key = Key::Found {
                session: found.session,
                pane: found.pane,
                port: found.address.port(),
            };
            if let Some(assigned) = assigned.get(&key) {
                endpoints.insert(
                    assigned.clone(),
                    Endpoint {
                        name: assigned.clone(),
                        transport: Transport::Tcp,
                        address: found.address,
                        protocol: AppProtocol::Unknown,
                        origin: Origin::Pane {
                            session: found.session,
                            pane: found.pane,
                            command: found.command.clone(),
                        },
                        sharing: Sharing::default(),
                    },
                );
            }
        }
        self.held = assigned
            .into_iter()
            .map(|(key, name)| (name, key))
            .collect();
        self.endpoints = endpoints;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(text: &str) -> Label {
        Label::new(text).unwrap()
    }

    fn found(pane: u128, port: u16, wish: &str) -> Found {
        Found {
            session: Uuid::from_u128(1),
            pane: Uuid::from_u128(pane),
            address: SocketAddr::from(([127, 0, 0, 1], port)),
            command: Some("node".into()),
            wish: label(wish),
        }
    }

    fn names(registry: &Registry) -> Vec<(String, u16)> {
        registry
            .endpoints()
            .into_iter()
            .map(|endpoint| (endpoint.name.to_string(), endpoint.address.port()))
            .collect()
    }

    #[test]
    fn found_ports_keep_their_names_across_scans() {
        let registry = Registry::default();
        registry.set_found(None, vec![found(1, 3000, "web"), found(2, 5173, "web")]);
        assert_eq!(
            names(&registry),
            [("web".into(), 3000), ("web-2".into(), 5173)]
        );
        // The first app stops; the second keeps `web-2`.
        registry.set_found(None, vec![found(2, 5173, "web")]);
        assert_eq!(names(&registry), [("web-2".into(), 5173)]);
        assert_eq!(registry.get(&label("web")), None);
    }

    #[test]
    fn a_lookup_of_some_panes_keeps_the_others() {
        let registry = Registry::default();
        registry.set_found(None, vec![found(1, 3000, "web"), found(2, 5173, "docs")]);
        let pane_two = HashSet::from([(Uuid::from_u128(1), Uuid::from_u128(2))]);
        // Pane 2's server stopped; pane 1's is untouched.
        registry.set_found(Some(&pane_two), Vec::new());
        assert_eq!(names(&registry), [("web".into(), 3000)]);
        // Pane 2 starts another.
        registry.set_found(Some(&pane_two), vec![found(2, 8000, "docs")]);
        assert_eq!(
            names(&registry),
            [("docs".into(), 8000), ("web".into(), 3000)]
        );
    }

    #[test]
    fn exposed_names_outrank_found_ones_and_replace_their_port() {
        let registry = Registry::default();
        registry.set_found(None, vec![found(1, 3000, "api"), found(2, 8080, "admin")]);
        let exposed = registry
            .expose(
                &label("api"),
                SocketAddr::from(([127, 0, 0, 1], 9000)),
                Sharing::Local,
                Transport::Tcp,
            )
            .unwrap();
        assert_eq!(exposed.origin, Origin::Exposed);
        assert_eq!(exposed.sharing, Sharing::Local);
        // The found `api` moves aside.
        assert_eq!(
            names(&registry),
            [
                ("admin".into(), 8080),
                ("api".into(), 9000),
                ("api-2".into(), 3000)
            ]
        );
        // Exposing a found port names it once, under the given name.
        registry
            .expose(
                &label("dash"),
                SocketAddr::from(([127, 0, 0, 1], 8080)),
                Sharing::AllDevices,
                Transport::Tcp,
            )
            .unwrap();
        assert_eq!(
            names(&registry),
            [
                ("api".into(), 9000),
                ("api-2".into(), 3000),
                ("dash".into(), 8080)
            ]
        );
    }

    #[test]
    fn expose_and_unexpose_refuse_conflicts() {
        let registry = Registry::default();
        let address = SocketAddr::from(([127, 0, 0, 1], 9000));
        registry
            .expose(&label("api"), address, Sharing::default(), Transport::Tcp)
            .unwrap();
        // Re-exposing the same port (to change its sharing) is fine.
        registry
            .expose(&label("api"), address, Sharing::Local, Transport::Tcp)
            .unwrap();
        assert_eq!(
            registry.expose(
                &label("api"),
                SocketAddr::from(([127, 0, 0, 1], 9001)),
                Sharing::Local,
                Transport::Tcp
            ),
            Err(Refusal::Taken)
        );
        registry.unexpose(&label("api")).unwrap();
        assert_eq!(registry.unexpose(&label("api")), Err(Refusal::NotExposed));
        assert_eq!(registry.endpoints(), []);
    }
}
