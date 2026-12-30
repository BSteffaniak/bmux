//! The plugins a running host executes, as a set that can change while it runs.
//!
//! Routes, commands and event delivery resolve a plugin by id each time they
//! run, so a changed set takes effect at the next call. A caller keeps the
//! snapshot it resolved from: work already started finishes on the instance it
//! started on, whatever the set becomes meanwhile.
use super::ProductionPlugin;
use super::event_queue::HeldEvents;
use crate::runtime::plugin_kernel::HostFacts;
use switchy_async::sync::watch;
use switchy_thread::sync::{Arc, PoisonError, RwLock};

/// One immutable generation of the set, in activation order.
pub(in crate::runtime) type PluginSnapshot = Arc<Vec<ProductionPlugin>>;

/// A host's current plugins, shared by everything that dispatches to them.
#[derive(Clone)]
pub(in crate::runtime) struct LivePlugins(watch::Sender<PluginSnapshot>, HeldEvents);

impl LivePlugins {
    pub fn new(plugins: Vec<ProductionPlugin>) -> Self {
        Self(watch::channel(Arc::new(plugins)).0, HeldEvents::default())
    }

    /// The events for those that are being changed.
    pub const fn held_events(&self) -> &HeldEvents {
        &self.1
    }

    /// The set as it is now. Later changes do not affect the snapshot.
    pub fn snapshot(&self) -> PluginSnapshot {
        Arc::clone(&self.0.borrow())
    }

    /// The running instance of `plugin_id`, or `None` when this host runs none.
    pub fn get(&self, plugin_id: &str) -> Option<LivePlugin> {
        let snapshot = self.snapshot();
        let index = snapshot
            .iter()
            .position(|plugin| plugin.declaration.id.as_str() == plugin_id)?;
        Some(LivePlugin { snapshot, index })
    }

    /// Stop resolving `plugin_id`. Calls that already resolved it go on.
    pub fn remove(&self, plugin_id: &str) {
        self.0.send_modify(|set| {
            *set = Arc::new(
                set.iter()
                    .filter(|plugin| plugin.declaration.id.as_str() != plugin_id)
                    .cloned()
                    .collect(),
            );
        });
    }

    /// Add `plugin` and put the set in `order` (plugin ids in activation
    /// order), which teardown walks backwards.
    pub fn insert(&self, plugin: ProductionPlugin, order: &[String]) {
        self.0.send_modify(|set| {
            let mut plugins = set.to_vec();
            plugins.push(plugin);
            plugins.sort_by_key(|plugin| {
                order
                    .iter()
                    .position(|id| id == plugin.declaration.id.as_str())
                    .unwrap_or(usize::MAX)
            });
            *set = Arc::new(plugins);
        });
    }
}

/// What a host tells its plugins about itself, replaced with the plugin set.
#[derive(Clone)]
pub(in crate::runtime) struct LiveFacts(Arc<RwLock<Arc<HostFacts>>>);

impl LiveFacts {
    pub fn new(facts: HostFacts) -> Self {
        Self(Arc::new(RwLock::new(Arc::new(facts))))
    }

    // Only a whole `Arc` is ever stored, so a poisoned lock holds complete
    // facts.
    pub fn get(&self) -> Arc<HostFacts> {
        Arc::clone(&self.0.read().unwrap_or_else(PoisonError::into_inner))
    }

    pub fn set(&self, facts: Arc<HostFacts>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = facts;
    }
}

/// One plugin of a snapshot, without copying its declaration.
pub(in crate::runtime) struct LivePlugin {
    snapshot: PluginSnapshot,
    index: usize,
}

impl std::ops::Deref for LivePlugin {
    type Target = ProductionPlugin;

    fn deref(&self) -> &ProductionPlugin {
        &self.snapshot[self.index]
    }
}
