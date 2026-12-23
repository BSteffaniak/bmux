//! Host-owned plugin instances.
//!
//! A host program (for example one attachment) declares what it offers the
//! instances it keeps through one trusted `ActivationBinder`. A plugin gets
//! exactly one kept instance per host, activated once with that binder and
//! kept for the host's lifetime, so work it starts from a command (an open
//! prompt or picker awaiting the user) outlives that command and is still
//! joined by that activation. The owner deactivates every instance when it
//! ends; whatever the binder minted from those activations is revoked with
//! them.
//!
//! The host keeps an instance of every frontend-only plugin it runs, of any
//! plugin for a command that declares `host_instance` (a dual-role plugin's
//! command whose work outlives it), and, from its start, of every plugin
//! that contributes a presentation to it ([`OwnedFrontends::keep_presentation`]). Other commands keep their
//! fresh command-local instance: many caller-process commands are written
//! for one (a client created only for that command, an activation that
//! starts per-process work or publishes into whatever registry it is handed).
//! A kept instance is the plugin's frontend component when it declares one,
//! so it is never mistaken for the plugin's server-side backend.
//!
//! Activation-binder capabilities are live in-process values. A dynamic
//! library is kept too, with the owner's event bus, and receives the
//! frontend prompt and action ports as plug-rt activation services
//! (`bmux_plugin::activation_ports`), so its prompts and actions reach this
//! host exactly as a bundled plugin's do. Other binder values are not
//! supplied to it: a component that needs one fails its activation
//! explicitly ("not supplied by host"). Process-packaged plugins cannot be
//! host-owned and are refused explicitly.
#[cfg(test)]
#[path = "owned_frontends_tests.rs"]
mod tests;
use super::{ProductionPlugin, RuntimeCommandState};
use bmux_error::{Context, Result};
use bmux_plugin_sdk::NativeCommandContext;
use bmux_plugin_sdk::definition::ComponentRole;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

pub struct OwnedFrontends {
    binder: Arc<bmux_plugin::ActivationBinder>,
    host_handles: Option<HostHandles>,
    instances: Mutex<BTreeMap<String, Kept>>,
}

/// One kept instance, with what its deactivation needs.
struct Kept {
    plugin: ProductionPlugin,
    lifecycle: bmux_plugin_sdk::NativeLifecycleContext,
    /// The runtime that deactivates it when its owner is dropped without
    /// [`OwnedFrontends::deactivate_all`].
    runtime: Option<crate::runtime_owner::WeakRuntimeOwner>,
}

/// The owner's event bus and host ports, offered to each frontend activation
/// (the bus as a scoped view, as the server does for its plugins).
struct HostHandles {
    events: Arc<bmux_plugin::EventBus>,
    ports: Arc<bmux_plugin::ActivationBinder>,
}

impl OwnedFrontends {
    #[must_use]
    pub fn new(binder: Arc<bmux_plugin::ActivationBinder>) -> Self {
        Self {
            binder,
            host_handles: None,
            instances: Mutex::new(BTreeMap::new()),
        }
    }

    /// Also offer each frontend activation a scoped view of the owner's
    /// event bus, and its host ports (`ports`).
    #[must_use]
    pub fn with_host_handles(
        mut self,
        events: Arc<bmux_plugin::EventBus>,
        ports: Arc<bmux_plugin::ActivationBinder>,
    ) -> Self {
        self.host_handles = Some(HostHandles { events, ports });
        self
    }

    /// The owner's activated instance of `plugin` for `context`'s command,
    /// created on first use. Returns `None` when the host does not keep
    /// `plugin` for that command, which keeps its ordinary execution path.
    ///
    /// # Errors
    /// Loading, binding (including refusal of process-packaged plugins) and
    /// activation failures; a failed instance is never cached.
    pub(super) fn instance(
        &self,
        plugin: &bmux_plugin::RegisteredPlugin,
        state: &RuntimeCommandState,
        context: &NativeCommandContext,
    ) -> Result<Option<ProductionPlugin>> {
        let Some(role) = kept_role(plugin, &context.command) else {
            return Ok(None);
        };
        let id = plugin.declaration.id.as_str();
        // Commands from one owner are issued serially; holding the lock across
        // creation keeps one activation per plugin without a second owner.
        let mut instances = self
            .instances
            .lock()
            .map_err(|_| bmux_error::err!("owned frontend instances poisoned"))?;
        if let Some(existing) = instances.get(id) {
            return Ok(Some(existing.plugin.clone()));
        }
        let definitions = super::standalone_provider_definitions(state)?;
        let loaded = super::load_kept_component(plugin, state, &definitions, role)
            .with_context(|| format!("failed loading host-owned plugin '{id}'"))?;
        // A dynamic library receives the frontend ports over plug-rt (see
        // the module documentation).
        loaded
            .bind_activation_binder(self.binder.clone())
            .with_context(|| {
                format!(
                    "plugin '{id}' cannot receive this host's activation capabilities \
                     (a process-packaged plugin cannot be host-owned)"
                )
            })?;
        if let Some(handles) = &self.host_handles {
            loaded
                .bind_host_handles(&handles.events, &handles.ports)
                .with_context(|| format!("plugin '{id}' cannot receive this host's handles"))?;
        }
        if let Err(error) = loaded.activate_owned(context) {
            // Settle the failed activation's cleanup on this blocking worker so
            // it does not pin the runtime; report the activation failure.
            let lifecycle = super::command_lifecycle_context(state, &loaded.declaration);
            if let Err(cleanup) = super::settle_command_cleanup(loaded.deactivate_async(&lifecycle))
            {
                switchy_log::warn!(plugin_id = %id, %cleanup, "failed host-owned activation cleanup");
            }
            return Err(bmux_error::Error::from(error))
                .with_context(|| format!("host-owned plugin '{id}' activation failed"));
        }
        instances.insert(
            id.to_string(),
            Kept {
                plugin: loaded.clone(),
                lifecycle: super::command_lifecycle_context(state, &loaded.declaration),
                runtime: state.runtime_owner.clone(),
            },
        );
        drop(instances);
        Ok(Some(loaded))
    }

    /// Keep `plugin`'s instance for its presentation, created now if the
    /// owner does not keep one yet: its frontend component when it declares
    /// one, else the one component it has (a dynamic library exports one).
    /// `port` offers the instance its presentation port, before it
    /// activates. The returned instance is the one later commands of
    /// `plugin` run on when the owner keeps it for them.
    ///
    /// # Errors
    /// Loading, binding (process-packaged plugins are refused) and
    /// activation failures; a failed instance is never kept.
    pub(super) fn keep_presentation(
        &self,
        plugin: &bmux_plugin::RegisteredPlugin,
        state: &RuntimeCommandState,
        context: &NativeCommandContext,
        port: Arc<bmux_plugin::ActivationBinder>,
    ) -> Result<ProductionPlugin> {
        let id = plugin.declaration.id.as_str();
        let mut instances = self
            .instances
            .lock()
            .map_err(|_| bmux_error::err!("owned frontend instances poisoned"))?;
        if let Some(existing) = instances.get(id) {
            return Ok(existing.plugin.clone());
        }
        let role = if plugin.has_component(ComponentRole::Frontend) {
            ComponentRole::Frontend
        } else {
            ComponentRole::Backend
        };
        let definitions = super::standalone_provider_definitions(state)?;
        let loaded = super::load_kept_component(plugin, state, &definitions, role)
            .with_context(|| format!("failed loading presentation of plugin '{id}'"))?;
        for binder in [self.binder.clone(), port] {
            loaded.bind_activation_binder(binder).with_context(|| {
                format!(
                    "plugin '{id}' cannot receive this host's activation capabilities \
                     (a process-packaged plugin cannot be host-owned)"
                )
            })?;
        }
        if let Some(handles) = &self.host_handles {
            loaded
                .bind_host_handles(&handles.events, &handles.ports)
                .with_context(|| format!("plugin '{id}' cannot receive this host's handles"))?;
        }
        if let Err(error) = loaded.activate_owned(context) {
            let lifecycle = super::command_lifecycle_context(state, &loaded.declaration);
            if let Err(cleanup) = super::settle_command_cleanup(loaded.deactivate_async(&lifecycle))
            {
                switchy_log::warn!(plugin_id = %id, %cleanup, "failed presentation activation cleanup");
            }
            return Err(bmux_error::Error::from(error))
                .with_context(|| format!("presentation of plugin '{id}' failed to activate"));
        }
        instances.insert(
            id.to_string(),
            Kept {
                plugin: loaded.clone(),
                lifecycle: super::command_lifecycle_context(state, &loaded.declaration),
                runtime: state.runtime_owner.clone(),
            },
        );
        drop(instances);
        Ok(loaded)
    }

    /// Give up the instances of `plugin_ids`: a later use creates new ones.
    pub fn take(&self, plugin_ids: &std::collections::BTreeSet<String>) -> EndingFrontends {
        let mut instances = self
            .instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        EndingFrontends(
            plugin_ids
                .iter()
                .filter_map(|id| instances.remove_entry(id))
                .collect(),
        )
    }

    /// Deactivate every owned instance, releasing their activation capabilities.
    ///
    /// # Errors
    /// Returns the first deactivation failure after attempting all instances.
    pub async fn deactivate_all(&self) -> Result<()> {
        let instances = std::mem::take(
            &mut *self
                .instances
                .lock()
                .map_err(|_| bmux_error::err!("owned frontend instances poisoned"))?,
        );
        deactivate(instances).await
    }

    #[cfg(test)]
    pub(super) fn contains(&self, plugin_id: &str) -> bool {
        self.instances
            .lock()
            .is_ok_and(|instances| instances.contains_key(plugin_id))
    }
}

/// The component a host keeps of `plugin` for `command`, or `None` when the
/// command runs on a fresh command-local instance.
fn kept_role(plugin: &bmux_plugin::RegisteredPlugin, command: &str) -> Option<ComponentRole> {
    let kept = !plugin.has_component(ComponentRole::Backend)
        || plugin
            .declaration
            .commands
            .iter()
            .any(|declared| declared.name == command && declared.host_instance);
    kept.then(|| {
        if plugin.has_component(ComponentRole::Frontend) {
            ComponentRole::Frontend
        } else {
            ComponentRole::Backend
        }
    })
}

/// Instances their owner gave up, which still have to end.
#[must_use = "the instances run until they are deactivated"]
pub struct EndingFrontends(BTreeMap<String, Kept>);

impl EndingFrontends {
    /// End them. Returns the plugins whose instance did not.
    pub async fn deactivate(self) -> std::collections::BTreeSet<String> {
        let mut stuck = std::collections::BTreeSet::new();
        for (id, kept) in self.0 {
            let plugin = kept.plugin.clone();
            // Work that outlasts its deactivation is only logged there.
            let _ = deactivate(BTreeMap::from([(id.clone(), kept)])).await;
            if let Some(reason) = plugin.unfinished() {
                switchy_log::warn!(plugin_id = %id, reason, "frontend did not end");
                stuck.insert(id);
            }
        }
        stuck
    }
}

/// Deactivate `instances`, attempting all of them.
async fn deactivate(instances: BTreeMap<String, Kept>) -> Result<()> {
    let mut first_error = None;
    for (id, kept) in instances {
        if let Err(error) = kept.plugin.deactivate_async(&kept.lifecycle).await {
            switchy_log::warn!(plugin_id = %id, %error, "host-owned instance deactivation failed");
            // Revoke what deactivation could not settle.
            let _ = kept.plugin.cancel_background_tasks();
            first_error.get_or_insert_with(|| {
                bmux_error::err!("host-owned plugin '{id}' deactivation failed: {error}")
            });
        }
    }
    first_error.map_or(Ok(()), Err)
}

impl Drop for OwnedFrontends {
    /// An owner that ended without [`Self::deactivate_all`] (its attachment
    /// was cancelled) still deactivates each instance, on the runtime that
    /// runs them. Merely closing an activation would leave its instance
    /// active, pinning that runtime until its shutdown gives up on it.
    fn drop(&mut self) {
        let instances = self
            .instances
            .get_mut()
            .map(std::mem::take)
            .unwrap_or_default();
        let runtime = instances
            .values()
            .find_map(|kept| kept.runtime.as_ref()?.upgrade());
        if let Some(runtime) = runtime {
            drop(runtime.handle().spawn(async move {
                if let Err(error) = deactivate(instances).await {
                    switchy_log::warn!(%error, "dropped host-owned instances deactivation failed");
                }
            }));
            return;
        }
        // Without a runtime nothing can deactivate them: revoke what they hold.
        for kept in instances.values() {
            let _ = kept.plugin.cancel_background_tasks();
        }
    }
}
