//! Starting, replacing and stopping one plugin while its server runs.
//!
//! A change runs on the server's own task, never inside a plugin's call: a
//! plugin that asked for its own replacement would otherwise wait for itself.
//! Changes run one at a time, and at most one instance of a plugin is active
//! at any moment.
//!
//! Everything that can be checked is checked before the running instance is
//! touched, including loading the new library beside the old one. The old
//! instance then stops for good, and the new one starts. When the old one
//! does not stop cleanly, nothing takes its place: two instances could work
//! on the same state. When it stopped and the new one does not start, the old
//! plugin is started again.
use super::{
    LOADED_PLUGIN_CACHE, LiveFacts, LivePlugins, PluginLoading, PluginSnapshot, ProductionPlugin,
    activate_loaded_plugins, backend_enabled_plugins, deactivate_loaded_plugins,
    dispatch_loaded_plugin_event_off_runtime, install_typed_service_registry, plugin_system_event,
    replace_server_command_state, scan_available_plugins,
};
use crate::runtime::plugin_kernel::{
    HostFacts, available_capability_providers, register_plugin_routes, unregister_plugin_routes,
};
use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_error::{Context, Result};
use bmux_plugin::{PluginRegistry, RegisteredPlugin};
use bmux_plugin_sdk::host_points::host_plugins_events::{self, PluginSet};
use bmux_plugin_sdk::host_points::host_plugins_types::{Change, RunningPlugin};
use bmux_server::BmuxServer;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use switchy_async::sync::{mpsc, oneshot, watch};
use switchy_log::{info, warn};

/// How long running calls may finish by themselves before a stopping plugin
/// cancels them. Longer than an ordinary call, shorter than a person waits.
const CALL_GRACE: Duration = Duration::from_secs(5);
/// How often a stopping plugin's running calls are looked at.
const CALL_POLL: Duration = Duration::from_millis(10);

/// Asks a running host to bring one plugin in line with what is installed.
#[derive(Clone)]
pub(in crate::runtime) struct PluginChanges(mpsc::UnboundedSender<ChangeRequest>);

struct ChangeRequest {
    plugin_id: String,
    reload: bool,
    reply: oneshot::Sender<Result<Change>>,
}

impl PluginChanges {
    fn channel() -> (Self, mpsc::UnboundedReceiver<ChangeRequest>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        (Self(sender), receiver)
    }

    /// Start, replace or stop `plugin_id` as needed. Once asked, the change
    /// completes even when nobody waits for its result.
    ///
    /// # Errors
    /// Nothing was changed: the host is stopping, or the installed plugin
    /// cannot run beside the others.
    pub async fn sync(&self, plugin_id: String, reload: bool) -> Result<Change> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(ChangeRequest {
                plugin_id,
                reload,
                reply,
            })
            .ok()
            .context("the host is stopping")?;
        result.await.context("the host is stopping")?
    }
}

/// A server's plugins with everything needed to change them.
pub(in crate::runtime) struct PluginHost<'a> {
    pub server: &'a BmuxServer,
    pub config: &'a BmuxConfig,
    pub paths: &'a ConfigPaths,
    pub loading: PluginLoading,
    pub live: LivePlugins,
    pub facts: LiveFacts,
    requests: mpsc::UnboundedReceiver<ChangeRequest>,
    changes: PluginChanges,
    announced: watch::Sender<Arc<PluginSet>>,
    /// Plugins whose instance did not stop: why, and the instance itself,
    /// whose work may still run.
    stuck: BTreeMap<String, (String, ProductionPlugin)>,
}

impl<'a> PluginHost<'a> {
    pub fn new(
        server: &'a BmuxServer,
        config: &'a BmuxConfig,
        paths: &'a ConfigPaths,
        loading: PluginLoading,
        live: LivePlugins,
        facts: LiveFacts,
    ) -> Result<Self> {
        let (changes, requests) = PluginChanges::channel();
        let announced = server.plugin_event_bus().register_state_channel(
            host_plugins_events::STATE_KIND,
            PluginSet {
                revision: 0,
                plugins: running_plugins(&live.snapshot()),
            },
        );
        server.spawn_plugin_bus_state_forwarder::<PluginSet>(&host_plugins_events::STATE_KIND)?;
        Ok(Self {
            server,
            config,
            paths,
            loading,
            live,
            facts,
            requests,
            changes,
            announced,
            stuck: BTreeMap::new(),
        })
    }

    pub fn changes(&self) -> PluginChanges {
        self.changes.clone()
    }

    /// Carry out changes until `stopping` turns true. A change under way is
    /// completed first, so the caller finds every instance either running or
    /// stopped.
    pub async fn serve(&mut self, stopping: &mut watch::Receiver<bool>) {
        while !*stopping.borrow() {
            let request = switchy_async::select! {
                changed = stopping.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    continue;
                }
                request = self.requests.recv() => request,
            };
            let Some(request) = request else { return };
            let result = Box::pin(self.sync(&request.plugin_id, request.reload)).await;
            match &result {
                Ok(change) => info!(plugin_id = request.plugin_id, ?change, "plugin change"),
                Err(error) => {
                    warn!(plugin_id = request.plugin_id, error = %format!("{error:#}"), "plugin change refused");
                }
            }
            let _ = request.reply.send(result);
        }
    }

    async fn sync(&mut self, plugin_id: &str, reload: bool) -> Result<Change> {
        let running = self
            .live
            .get(plugin_id)
            .map(|plugin| ProductionPlugin::clone(&plugin));
        let registry = scan_available_plugins(self.config, self.paths)?;
        let installed = backend_enabled_plugins(self.config, &registry)?
            .iter()
            .any(|id| id == plugin_id)
            .then(|| registry.get(plugin_id))
            .flatten();
        if let (Some(running), Some(installed)) = (&running, installed)
            && !reload
            && running.registered.manifest_path == installed.manifest_path
            && running.registered.manifest == installed.manifest
        {
            return Ok(Change::Unchanged);
        }
        if let Some((reason, _)) = self.stuck.get(plugin_id) {
            return Ok(Change::NeedsRestart {
                reason: reason.clone(),
            });
        }
        for plugin in running
            .iter()
            .map(|plugin| &plugin.registered)
            .chain(installed)
        {
            if !plugin.declaration.lifecycle.allow_hot_reload {
                return Ok(Change::NeedsRestart {
                    reason: format!(
                        "version {} does not support changing while bmux runs",
                        plugin.declaration.plugin_version
                    ),
                });
            }
        }
        // Refused here, the new set of plugins does not work together, and
        // the running one is untouched.
        let plan = self.plan(&registry)?;
        match (running, installed) {
            (None, None) => {
                // No backend to run, but commands and clients may use what
                // the registry offers for this plugin (a frontend).
                self.adopt_facts(&plan);
                self.announce();
                Ok(Change::Unchanged)
            }
            (Some(running), None) => {
                if let Err(reason) = self.stop(&running).await {
                    return Ok(self.keep_stuck(running, reason));
                }
                self.settle(&plan)?;
                self.announce();
                Ok(Change::Stopped)
            }
            (None, Some(installed)) => {
                let next = self.load(installed, &plan)?;
                let result = self.start(next, &plan).await;
                if let Err(error) = result {
                    return self.nothing_runs(plugin_id, &format!("{error:#}"));
                }
                self.announce();
                Ok(Change::Started)
            }
            (Some(running), Some(installed)) => {
                self.replace(plugin_id, running, installed, &plan).await
            }
        }
    }

    async fn replace(
        &mut self,
        plugin_id: &str,
        running: ProductionPlugin,
        installed: &RegisteredPlugin,
        plan: &Plan,
    ) -> Result<Change> {
        let next = self.load(installed, plan)?;
        let before = Plan {
            facts: self.facts.get(),
            order: self.running_order(),
            capabilities: self
                .facts
                .get()
                .command_state
                .available_capability_providers
                .clone(),
        };
        let previous = running.registered.clone();
        if let Err(reason) = self.stop(&running).await {
            return Ok(self.keep_stuck(running, reason));
        }
        drop(running);
        let Err(error) = self.start(next, plan).await else {
            self.announce();
            return Ok(Change::Replaced);
        };
        let error = format!("{error:#}");
        if self.stuck.contains_key(plugin_id) {
            return self.nothing_runs(plugin_id, &error);
        }
        warn!(
            plugin_id,
            error, "plugin did not start; starting the one before it again"
        );
        let restored = match self.load(&previous, &before) {
            Ok(instance) => self.start(instance, &before).await,
            Err(failed) => Err(failed),
        };
        match restored {
            Ok(()) => {
                self.announce();
                Ok(Change::RolledBack { error })
            }
            Err(again) => self.nothing_runs(
                plugin_id,
                &format!("{error}; the version before it did not start again: {again:#}"),
            ),
        }
    }

    /// What the host amounts to with `registry`'s plugins.
    fn plan(&self, registry: &PluginRegistry) -> Result<Plan> {
        let facts = HostFacts::new(
            self.config,
            self.paths,
            registry,
            self.loading.runtime_owner.as_ref(),
        )?;
        let order = registry
            .activation_order_for(&facts.enabled_plugins)
            .context("the plugins' dependencies do not work together")?
            .into_iter()
            .map(|plugin| plugin.declaration.id.as_str().to_string())
            .collect();
        Ok(Plan {
            facts: Arc::new(facts),
            order,
            capabilities: available_capability_providers(self.config, registry)?,
        })
    }

    fn load(&self, plugin: &RegisteredPlugin, plan: &Plan) -> Result<ProductionPlugin> {
        self.loading
            .load(plugin, self.config, self.paths, &plan.capabilities)
            .with_context(|| format!("failed loading plugin '{}'", plugin.declaration.id.as_str()))
    }

    /// Stop `plugin` for good and remove everything it registered. When this
    /// fails its routes are gone, but its work may still run.
    async fn stop(&self, plugin: &ProductionPlugin) -> std::result::Result<(), String> {
        let plugin_id = plugin.declaration.id.as_str();
        self.live.remove(plugin_id);
        LOADED_PLUGIN_CACHE.with(|cache| cache.borrow_mut().remove(plugin_id));
        bmux_plugin::global_service_locations().mark_remote(plugin_id);
        let alone = Arc::new(vec![plugin.clone()]);
        if let Err(error) =
            dispatch_loaded_plugin_event_off_runtime(&alone, plugin_system_event("server_stopping"))
                .await
        {
            warn!(plugin_id, %error, "stopping plugin did not take its stopping event");
        }
        // Teardown cancels whatever still runs; give calls time to finish.
        let deadline = Instant::now() + CALL_GRACE;
        while plugin.has_running_calls() && Instant::now() < deadline {
            switchy_async::time::sleep(CALL_POLL).await;
        }
        let mut failures = Vec::new();
        if let Err(error) =
            bmux_plugin::host_lifecycle::leave(plugin_id, &self.server.shutdown_registry()).await
        {
            failures.push(format!("its shutdown step failed: {error}"));
        }
        // Each later step would wait as long again for work that did not end
        // by now, so only a drained instance goes on to deactivate.
        let points = self.server.extension_points();
        match plugin.drain_background_tasks().await {
            Ok(()) if plugin.background_work().is_empty() => {
                if let Err(error) = deactivate_loaded_plugins(
                    &alone,
                    &self.live.snapshot(),
                    &points,
                    self.config,
                    self.paths,
                    &bmux_plugin_runtime::shutdown_progress::ShutdownProgress::default(),
                )
                .await
                {
                    failures.push(format!("{error:#}"));
                }
            }
            result => {
                points.withdraw(plugin_id);
                failures.extend(result.err().map(|error| error.to_string()));
            }
        }
        if let Err(error) = unregister_plugin_routes(self.server, &plugin.declaration) {
            failures.push(format!("{error:#}"));
        }
        for publication in &plugin.declaration.event_publications {
            if let Err(error) = self.server.stop_plugin_bus_forwarder(&publication.kind) {
                failures.push(format!("{error:#}"));
            }
        }
        if plugin.declaration.lifecycle.activate_on_startup {
            failures.extend(plugin.unfinished());
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "the running version did not stop cleanly: {}",
                failures.join("; ")
            ))
        }
    }

    /// Start `plugin` among the running ones. On failure it is stopped
    /// again, or kept as stuck when that fails too.
    async fn start(&mut self, plugin: ProductionPlugin, plan: &Plan) -> Result<()> {
        let Err(error) = self.bring_up(&plugin, plan).await else {
            return Ok(());
        };
        if let Err(reason) = self.stop(&plugin).await {
            // A failed activation already tore the instance down, and doing it
            // twice fails; what counts is whether anything of it is left.
            if plugin.unfinished().is_some() {
                self.keep_stuck(plugin, reason);
            }
        }
        Err(error)
    }

    /// The steps the server's own startup takes for every plugin, for one.
    async fn bring_up(&self, plugin: &ProductionPlugin, plan: &Plan) -> Result<()> {
        let plugin_id = plugin.declaration.id.as_str();
        let points = self.server.extension_points();
        plugin.bind_owned_extensions(&points);
        plugin.bind_lifecycle_authority(self.server.host_service_context())?;
        plugin.bind_host_handles(
            &self.server.plugin_event_bus(),
            &self.server.host_port_binder(),
        )?;
        self.adopt_facts(plan);
        self.live.insert(plugin.clone(), &plan.order);
        // Routed before it activates, as at startup: what its activation
        // starts may be called back. Calls before then are refused.
        register_plugin_routes(self.server, &plugin.declaration, &self.live, &self.facts)?;
        let alone = Arc::new(vec![plugin.clone()]);
        activate_loaded_plugins(&alone, &self.live.snapshot(), self.config, self.paths).await?;
        plugin
            .contribute_extensions(&points)
            .await
            .with_context(|| format!("plugin '{plugin_id}' extension contributions"))?;
        for event in ["server_starting", "server_started"] {
            // The host's lifecycle steps run between the two, as at startup.
            if event == "server_started" {
                bmux_plugin::host_lifecycle::join(
                    &points,
                    plugin_id,
                    &self.server.shutdown_registry(),
                )
                .await?;
            }
            dispatch_loaded_plugin_event_off_runtime(&alone, plugin_system_event(event)).await?;
        }
        crate::runtime::bootstrap::forward_plugin_publications(self.server, &plugin.declaration);
        Ok(())
    }

    /// Let the host's facts and in-process lookups follow a plugin's removal.
    fn settle(&self, plan: &Plan) -> Result<()> {
        self.adopt_facts(plan);
        install_typed_service_registry(&self.live.snapshot(), self.config, self.paths)
    }

    fn adopt_facts(&self, plan: &Plan) {
        self.facts.set(Arc::clone(&plan.facts));
        replace_server_command_state(plan.facts.command_state.clone());
    }

    fn running_order(&self) -> Vec<String> {
        self.live
            .snapshot()
            .iter()
            .map(|plugin| plugin.declaration.id.as_str().to_string())
            .collect()
    }

    fn keep_stuck(&mut self, plugin: ProductionPlugin, reason: String) -> Change {
        let plugin_id = plugin.declaration.id.as_str().to_string();
        warn!(plugin_id, reason, "plugin kept until the host restarts");
        self.stuck.insert(plugin_id, (reason.clone(), plugin));
        self.announce();
        Change::NeedsRestart { reason }
    }

    /// The outcome when no instance of `plugin_id` runs after a failed start.
    fn nothing_runs(&self, plugin_id: &str, error: &str) -> Result<Change> {
        install_typed_service_registry(&self.live.snapshot(), self.config, self.paths)?;
        self.announce();
        Ok(self.stuck.get(plugin_id).map_or_else(
            || Change::Failed {
                error: error.to_string(),
            },
            |(reason, _)| Change::NeedsRestart {
                reason: format!("{error}; {reason}"),
            },
        ))
    }

    /// Tell attached clients which plugins run now.
    fn announce(&self) {
        let plugins = running_plugins(&self.live.snapshot());
        self.announced.send_modify(|set| {
            *set = Arc::new(PluginSet {
                revision: set.revision + 1,
                plugins,
            });
        });
    }
}

/// A checked set of plugins the host can move to.
struct Plan {
    facts: Arc<HostFacts>,
    /// The enabled plugins in activation order.
    order: Vec<String>,
    capabilities: BTreeMap<bmux_plugin_sdk::HostScope, bmux_plugin::CapabilityProvider>,
}

/// The running plugins as the host reports them.
pub(in crate::runtime) fn running_plugins(plugins: &PluginSnapshot) -> Vec<RunningPlugin> {
    plugins
        .iter()
        .map(|plugin| RunningPlugin {
            id: plugin.declaration.id.as_str().to_string(),
            version: plugin.declaration.plugin_version.clone(),
            bundled: plugin.registered.bundled_static,
            live_reload: plugin.declaration.lifecycle.allow_hot_reload,
        })
        .collect()
}
