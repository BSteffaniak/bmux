//! The plugins a running host executes, as a set that can change while it runs.
//!
//! Routes, commands and event delivery resolve a plugin by id each time they
//! run, so a changed set takes effect at the next call. A caller keeps the
//! snapshot it resolved from: work already started finishes on the instance it
//! started on, whatever the set becomes meanwhile.
use super::ProductionPlugin;
use std::sync::{Arc, PoisonError, RwLock};

/// One immutable generation of the set, in activation order.
pub(in crate::runtime) type PluginSnapshot = Arc<Vec<ProductionPlugin>>;

/// A host's current plugins, shared by everything that dispatches to them.
#[derive(Clone)]
pub(in crate::runtime) struct LivePlugins(Arc<RwLock<PluginSnapshot>>);

impl LivePlugins {
    pub fn new(plugins: Vec<ProductionPlugin>) -> Self {
        Self(Arc::new(RwLock::new(Arc::new(plugins))))
    }

    /// The set as it is now. Later changes do not affect the snapshot.
    pub fn snapshot(&self) -> PluginSnapshot {
        // Only a whole `Arc` is ever stored, so a poisoned lock holds a
        // complete set.
        Arc::clone(&self.0.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// The running instance of `plugin_id`, or `None` when this host runs none.
    pub fn get(&self, plugin_id: &str) -> Option<LivePlugin> {
        let snapshot = self.snapshot();
        let index = snapshot
            .iter()
            .position(|plugin| plugin.declaration.id.as_str() == plugin_id)?;
        Some(LivePlugin { snapshot, index })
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
