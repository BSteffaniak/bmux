//! Host-declared extension points.
//!
//! A host program declares the extension points it offers
//! ([`ExtensionPoints::declare`], typed by a BPDL-generated
//! `bmux_plugin_sdk::author::ExtensionPoint`). Plugins contribute through
//! `Declarations::extend`, and the host collects the contributions from
//! each instance's registrations in both packaging modes
//! ([`ExtensionPoints::contribute_registrations`]). Consumers read an
//! [`ExtensionSet`]: a sorted snapshot plus a change stream, whose entries
//! call the contributor's behavior through the instance's extension port.
//!
//! A plugin may own points too: a host adopts a loaded plugin as an owner
//! ([`ExtensionPoints::adopt_owner`]), and every point whose id lies under
//! that plugin's id (`<plugin-id>.<name>/v<version>`) is then the plugin's
//! own. Only its owner reads it ([`ExtensionPoints::owned`]); the host
//! serves that read to the owner's activation in both packaging modes
//! (`crate::owned_extensions`). A point the host did not declare is a
//! plugin's: contributions to it are kept even while no loaded plugin owns
//! it (its owner may be optional, or not loaded yet), and nobody reads them
//! until one does.
//!
//! Nothing here knows what any point means. Ordering uses the point's
//! `order` with the plugin id as a stable tiebreak (a plugin-owned point,
//! whose data type only its owner knows, orders by plugin id). Data that
//! does not decode as a host point's type, and a duplicate key, are
//! rejected, and the error names the plugins involved.

use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use switchy_thread::sync::{Arc, Mutex};

use bmux_plugin_sdk::author::ExtensionPoint;
use bmux_plugin_sdk::definition::{InstanceRegistrations, PluginFuture};
use bmux_plugin_sdk::{PluginContribution, PluginError};
use switchy_async::sync::watch;

fn failure(details: impl Into<String>) -> PluginError {
    PluginError::ServiceProtocol {
        details: details.into(),
    }
}

/// Calls one plugin instance's contribution behavior (its extension port).
pub trait ExtensionInvoker: Send + Sync {
    /// Run one encoded behavior request against `extension_point`.
    fn invoke(
        &self,
        extension_point: &str,
        payload: Vec<u8>,
    ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>>;
}

/// Decoded ordering facts of one contribution, from the point's type.
type Inspect = fn(&[u8]) -> Result<(i64, Option<String>), String>;

fn inspect<E: ExtensionPoint>(data: &[u8]) -> Result<(i64, Option<String>), String> {
    let data: E::Data =
        bmux_plugin_sdk::decode_service_message(data).map_err(|error| error.to_string())?;
    Ok((E::order(&data), E::key(&data).map(str::to_owned)))
}

#[derive(Clone)]
struct Entry {
    plugin_id: String,
    order: i64,
    key: Option<String>,
    data: Vec<u8>,
    invoker: Arc<dyn ExtensionInvoker>,
}

struct Declared {
    version: u32,
    /// The point's data type, when the host knows it (host-declared points).
    inspect: Option<Inspect>,
    /// A plugin's point (owned by whichever adopted plugin it lies under),
    /// rather than one the host declared.
    plugin_owned: bool,
    entries: watch::Sender<Arc<[Entry]>>,
}

/// The extension points a host declares, and their contributions.
#[derive(Default)]
pub struct ExtensionPoints {
    points: Mutex<BTreeMap<String, Declared>>,
    /// Plugins whose own points accept contributions.
    owners: Mutex<BTreeSet<String>>,
}

/// One contribution to a plugin-owned point, as its owner reads it: the
/// contributor, its encoded data, and its behavior.
#[derive(Clone)]
pub struct OwnedContribution {
    pub plugin_id: String,
    pub data: Vec<u8>,
    invoker: Arc<dyn ExtensionInvoker>,
}

impl std::fmt::Debug for OwnedContribution {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OwnedContribution")
            .field("plugin_id", &self.plugin_id)
            .finish_non_exhaustive()
    }
}

impl OwnedContribution {
    /// Run one encoded behavior request against the contribution.
    pub fn invoke(
        &self,
        extension_point: &str,
        payload: Vec<u8>,
    ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        self.invoker.invoke(extension_point, payload)
    }
}

/// The plugin a point id lies under: `<plugin-id>.<name>/v<version>`.
fn under_owner(owner: &str, point: &str) -> bool {
    point
        .strip_prefix(owner)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|name| !name.is_empty() && !name.contains('.') && name.contains("/v"))
}

impl ExtensionPoints {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Offer extension point `E`.
    ///
    /// # Errors
    /// `E` is already declared.
    pub fn declare<E: ExtensionPoint>(&self) -> bmux_plugin_sdk::Result<()> {
        let mut points = self
            .points
            .lock()
            .map_err(|_| failure("extension points poisoned"))?;
        if points.contains_key(E::ID) {
            return Err(failure(format!(
                "extension point '{}' is declared twice",
                E::ID
            )));
        }
        points.insert(
            E::ID.to_owned(),
            Declared {
                version: E::VERSION,
                inspect: Some(inspect::<E>),
                plugin_owned: false,
                entries: watch::channel(Arc::from(Vec::new())).0,
            },
        );
        drop(points);
        Ok(())
    }

    /// Let `plugin_id` own the points under its id: contributions to them
    /// are accepted, and only it reads them ([`Self::owned`]).
    pub fn adopt_owner(&self, plugin_id: &str) {
        if let Ok(mut owners) = self.owners.lock() {
            owners.insert(plugin_id.to_owned());
        }
    }

    /// The adopted plugin that owns point `id`, if any.
    fn owner_of(&self, id: &str) -> Option<String> {
        self.owners
            .lock()
            .ok()?
            .iter()
            .find(|owner| under_owner(owner, id))
            .cloned()
    }

    /// The contributions to `owner`'s own point `extension_point`, in order.
    /// Empty while nothing contributes.
    ///
    /// # Errors
    /// `extension_point` is not a point of `owner`, or `owner` was not
    /// adopted: no plugin reads another's point or a host-declared one.
    pub fn owned(
        &self,
        owner: &str,
        extension_point: &str,
    ) -> bmux_plugin_sdk::Result<Vec<OwnedContribution>> {
        if self.owner_of(extension_point).as_deref() != Some(owner) {
            return Err(failure(format!(
                "plugin '{owner}' does not own extension point '{extension_point}'"
            )));
        }
        let points = self
            .points
            .lock()
            .map_err(|_| failure("extension points poisoned"))?;
        let Some(point) = points
            .get(extension_point)
            .filter(|point| point.plugin_owned)
        else {
            return Ok(Vec::new());
        };
        let entries = point.entries.borrow().clone();
        drop(points);
        Ok(entries
            .iter()
            .map(|entry| OwnedContribution {
                plugin_id: entry.plugin_id.clone(),
                data: entry.data.clone(),
                invoker: Arc::clone(&entry.invoker),
            })
            .collect())
    }

    /// Whether `id` is a declared extension point.
    #[must_use]
    pub fn declares(&self, id: &str) -> bool {
        self.points
            .lock()
            .is_ok_and(|points| points.get(id).is_some_and(|point| !point.plugin_owned))
    }

    /// Accept one contribution of `plugin_id`.
    ///
    /// # Errors
    /// The point is not declared, the data does not decode as its `Data`,
    /// or another contribution already holds its key.
    pub fn contribute(
        &self,
        plugin_id: &str,
        extension_point: &str,
        data: &[u8],
        invoker: Arc<dyn ExtensionInvoker>,
    ) -> bmux_plugin_sdk::Result<()> {
        let mut points = self
            .points
            .lock()
            .map_err(|_| failure("extension points poisoned"))?;
        // A point the host did not declare is a plugin's; it exists once
        // something contributes to it, whether or not its owner is loaded.
        let point = points
            .entry(extension_point.to_owned())
            .or_insert_with(|| Declared {
                version: 0,
                inspect: None,
                plugin_owned: true,
                entries: watch::channel(Arc::from(Vec::new())).0,
            });
        let (order, key) = match point.inspect {
            Some(inspect) => inspect(data).map_err(|error| {
                failure(format!(
                    "plugin '{plugin_id}' contributes data to '{extension_point}' (v{}) that does not decode: {error}",
                    point.version
                ))
            })?,
            None => (0, None),
        };
        let current = point.entries.borrow().clone();
        if let Some(key) = &key
            && let Some(holder) = current.iter().find(|entry| entry.key.as_ref() == Some(key))
        {
            return Err(failure(format!(
                "plugin '{plugin_id}' contributes '{key}' to '{extension_point}', which plugin '{}' already contributes",
                holder.plugin_id
            )));
        }
        let mut entries = current.to_vec();
        entries.push(Entry {
            plugin_id: plugin_id.to_owned(),
            order,
            key,
            data: data.to_vec(),
            invoker,
        });
        entries.sort_by(|left, right| {
            (left.order, &left.plugin_id).cmp(&(right.order, &right.plugin_id))
        });
        point.entries.send_replace(Arc::from(entries));
        drop(points);
        Ok(())
    }

    /// Accept every extension contribution in one instance's registrations,
    /// all or nothing.
    ///
    /// # Errors
    /// As [`Self::contribute`]; contributions accepted before the failure
    /// are withdrawn.
    pub fn contribute_registrations(
        &self,
        plugin_id: &str,
        registrations: &InstanceRegistrations,
        invoker: &Arc<dyn ExtensionInvoker>,
    ) -> bmux_plugin_sdk::Result<()> {
        for contribution in &registrations.contributions {
            if let PluginContribution::Extension {
                extension_point,
                payload,
                ..
            } = contribution
                && let Err(error) =
                    self.contribute(plugin_id, extension_point, payload, Arc::clone(invoker))
            {
                self.withdraw(plugin_id);
                return Err(error);
            }
        }
        Ok(())
    }

    /// Remove every contribution of `plugin_id` (its instance went away).
    pub fn withdraw(&self, plugin_id: &str) {
        let Ok(points) = self.points.lock() else {
            return;
        };
        for point in points.values() {
            point.entries.send_if_modified(|entries| {
                if !entries.iter().any(|entry| entry.plugin_id == plugin_id) {
                    return false;
                }
                *entries = entries
                    .iter()
                    .filter(|entry| entry.plugin_id != plugin_id)
                    .cloned()
                    .collect();
                true
            });
        }
    }

    /// The contributions to `E`.
    ///
    /// # Errors
    /// `E` is not declared.
    pub fn set<E: ExtensionPoint>(&self) -> bmux_plugin_sdk::Result<ExtensionSet<E>> {
        let points = self
            .points
            .lock()
            .map_err(|_| failure("extension points poisoned"))?;
        let point = points
            .get(E::ID)
            .filter(|point| !point.plugin_owned)
            .ok_or_else(|| failure(format!("extension point '{}' is not declared", E::ID)))?;
        let receiver = point.entries.subscribe();
        drop(points);
        Ok(ExtensionSet {
            receiver,
            point: PhantomData,
        })
    }
}

/// The contributions to one extension point: a sorted snapshot and a change
/// stream.
pub struct ExtensionSet<E> {
    receiver: watch::Receiver<Arc<[Entry]>>,
    point: PhantomData<fn() -> E>,
}

impl<E: ExtensionPoint> ExtensionSet<E> {
    /// The current contributions, in order.
    ///
    /// # Errors
    /// A contribution's data no longer decodes (it was checked on entry).
    pub fn snapshot(&self) -> bmux_plugin_sdk::Result<Vec<Extension<E>>> {
        let entries = self.receiver.borrow().clone();
        entries
            .iter()
            .map(|entry| {
                Ok(Extension {
                    plugin_id: entry.plugin_id.clone(),
                    data: bmux_plugin_sdk::decode_service_message(&entry.data)?,
                    invoker: Arc::clone(&entry.invoker),
                })
            })
            .collect()
    }

    /// Wait until the contributions change; `false` once the host dropped
    /// the point.
    pub async fn changed(&mut self) -> bool {
        self.receiver.changed().await.is_ok()
    }
}

/// One contribution: who made it, its declarative data, and its behavior.
pub struct Extension<E: ExtensionPoint> {
    pub plugin_id: String,
    pub data: E::Data,
    invoker: Arc<dyn ExtensionInvoker>,
}

impl<E: ExtensionPoint> Extension<E> {
    /// Call the contribution's behavior with one request of the point's
    /// generated `Request` type, decoding the response as `R`.
    ///
    /// # Errors
    /// The request does not encode, the instance failed, or the response
    /// does not decode.
    pub fn call<R: serde::de::DeserializeOwned>(
        &self,
        request: &impl serde::Serialize,
    ) -> impl std::future::Future<Output = bmux_plugin_sdk::Result<R>> + Send + 'static {
        let payload = bmux_plugin_sdk::encode_service_message(request);
        let invoker = Arc::clone(&self.invoker);
        async move {
            let response = invoker.invoke(E::ID, payload?).await?;
            bmux_plugin_sdk::decode_service_message(&response)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Item {
        id: String,
        order: u32,
    }

    struct Point;
    impl ExtensionPoint for Point {
        const ID: &'static str = "host.item/v1";
        const VERSION: u32 = 1;
        type Data = Item;
        fn order(data: &Item) -> i64 {
            i64::from(data.order)
        }
        fn key(data: &Item) -> Option<&str> {
            Some(&data.id)
        }
    }

    /// Answers with the plugin's own name.
    struct Echo(&'static str);
    impl ExtensionInvoker for Echo {
        fn invoke(
            &self,
            extension_point: &str,
            _: Vec<u8>,
        ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
            let reply = format!("{}@{extension_point}", self.0);
            Box::pin(async move { bmux_plugin_sdk::encode_service_message(&reply) })
        }
    }

    fn data(id: &str, order: u32) -> Vec<u8> {
        bmux_plugin_sdk::encode_service_message(&Item {
            id: id.into(),
            order,
        })
        .unwrap()
    }

    #[switchy_async::test]
    async fn contributions_sort_reject_duplicates_and_withdraw_with_their_plugin() {
        let points = ExtensionPoints::new();
        assert!(points.set::<Point>().is_err(), "undeclared");
        points.declare::<Point>().unwrap();
        assert!(points.declare::<Point>().is_err());
        let mut set = points.set::<Point>().unwrap();
        points
            .contribute(
                "b.plugin",
                Point::ID,
                &data("clock", 10),
                Arc::new(Echo("b")),
            )
            .unwrap();
        points
            .contribute(
                "a.plugin",
                Point::ID,
                &data("load", 10),
                Arc::new(Echo("a")),
            )
            .unwrap();
        points
            .contribute(
                "c.plugin",
                Point::ID,
                &data("first", 1),
                Arc::new(Echo("c")),
            )
            .unwrap();
        assert!(set.changed().await);
        let order = set
            .snapshot()
            .unwrap()
            .into_iter()
            .map(|entry| (entry.plugin_id, entry.data.id))
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            [
                ("c.plugin".to_owned(), "first".to_owned()),
                ("a.plugin".to_owned(), "load".to_owned()),
                ("b.plugin".to_owned(), "clock".to_owned()),
            ]
        );
        let duplicate = points
            .contribute(
                "d.plugin",
                Point::ID,
                &data("clock", 5),
                Arc::new(Echo("d")),
            )
            .unwrap_err()
            .to_string();
        assert!(
            duplicate.contains("d.plugin") && duplicate.contains("b.plugin"),
            "{duplicate}"
        );
        // An undeclared point is a plugin's, never a host point.
        points
            .contribute(
                "e.plugin",
                "host.other/v1",
                &data("x", 0),
                Arc::new(Echo("e")),
            )
            .unwrap();
        assert!(!points.declares("host.other/v1"));
        assert!(
            points
                .contribute("e.plugin", Point::ID, b"not data", Arc::new(Echo("e")))
                .is_err()
        );
        let first = &set.snapshot().unwrap()[0];
        let reply: String = first.call(&()).await.unwrap();
        assert_eq!(reply, "c@host.item/v1");
        points.withdraw("c.plugin");
        assert_eq!(set.snapshot().unwrap().len(), 2);
    }

    #[switchy_async::test]
    async fn only_the_owner_reads_its_own_points() {
        let points = ExtensionPoints::new();
        let own = "own.plugin.participant/v1";
        // Contributions wait for an owner that is optional or loads later.
        points
            .contribute("b.plugin", own, b"two", Arc::new(Echo("b")))
            .unwrap();
        assert!(points.owned("own.plugin", own).is_err());
        points.adopt_owner("own.plugin");
        points
            .contribute("a.plugin", own, b"one", Arc::new(Echo("a")))
            .unwrap();
        let owned = points.owned("own.plugin", own).unwrap();
        assert_eq!(
            owned
                .iter()
                .map(|entry| (entry.plugin_id.as_str(), entry.data.as_slice()))
                .collect::<Vec<_>>(),
            [("a.plugin", &b"one"[..]), ("b.plugin", &b"two"[..])]
        );
        let reply: String = bmux_plugin_sdk::decode_service_message(
            &owned[1].invoke(own, Vec::new()).await.unwrap(),
        )
        .unwrap();
        assert_eq!(reply, "b@own.plugin.participant/v1");
        // Nobody else reads it, the owner reads no other point, and a
        // host-declared view of it does not exist.
        assert!(points.owned("a.plugin", own).is_err());
        assert!(
            points
                .owned("own.plugin", "other.plugin.participant/v1")
                .is_err()
        );
        assert!(points.owned("own.plugin", Point::ID).is_err());
        assert!(!points.declares("own.plugin.x/v1"));
        // A deeper id is not under the owner's.
        points
            .contribute(
                "a.plugin",
                "own.plugin.nested.x/v1",
                b"",
                Arc::new(Echo("a")),
            )
            .unwrap();
        assert!(
            points
                .owned("own.plugin", "own.plugin.nested.x/v1")
                .is_err()
        );
        points.withdraw("a.plugin");
        assert_eq!(points.owned("own.plugin", own).unwrap().len(), 1);
    }
}
