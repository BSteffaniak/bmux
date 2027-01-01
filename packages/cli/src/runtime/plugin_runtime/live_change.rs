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
use super::event_queue::{AskLimits, EventTarget as _, Stuck, ask_plugin_until};
use super::started::{Start, Told};
use super::{
    LOADED_PLUGIN_CACHE, LiveFacts, LivePlugins, MISSING, PluginLoading, PluginSnapshot,
    ProductionPlugin, STARTING_WAIT, activate_loaded_plugins, backend_enabled_plugins,
    deactivate_loaded_plugins, dispatch_event, dispatch_stopping_event,
    install_typed_service_registry, installed, missing_enabled_plugins, needs_missing,
    plugin_system_event, replace_server_command_state, scan_plugins,
};
use crate::runtime::plugin_kernel::{
    HostFacts, available_capability_providers, register_plugin_routes, unregister_plugin_routes,
};
use bmux_config::live::LiveSettings;
use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_config_composition::{Subscription, Update, dotted};
use bmux_error::{Context, Result};
use bmux_plugin::{PluginRegistry, RegisteredPlugin};
use bmux_plugin_sdk::PluginEvent;
use bmux_plugin_sdk::host_points::host_plugin_problems::PluginProblem;
use bmux_plugin_sdk::host_points::host_plugin_settings::RefusedSettings;
use bmux_plugin_sdk::host_points::host_plugins_events::{self, PluginSet};
use bmux_plugin_sdk::host_points::host_plugins_types::{Change, RunningPlugin};
use bmux_server::BmuxServer;
use std::collections::BTreeMap;
use std::time::Duration;
use switchy_async::sync::{mpsc, oneshot, watch};
use switchy_log::{info, warn};
use switchy_thread::sync::{Arc, Mutex, PoisonError};
use switchy_time::Instant;

/// How long running calls may finish by themselves before a stopping plugin
/// cancels them. Longer than an ordinary call, shorter than a person waits.
const CALL_GRACE: Duration = Duration::from_secs(5);
/// How long a plugin may take over its changed settings, and over each event
/// before them: a busy one is not a stuck one. The host does nothing else for
/// its plugins and its configuration meanwhile, unless it stops.
const SETTINGS_LIMITS: AskLimits = AskLimits {
    earlier: Duration::from_secs(60),
    asked: Duration::from_secs(10),
};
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

/// How a running host follows its configuration.
pub(in crate::runtime) struct ConfigChanges {
    pub changes: Subscription<BmuxConfig>,
    pub settings: LiveSettings,
    /// What the host adds to the configuration, such as settings it derives
    /// for a plugin from its own.
    pub adapt: Box<dyn Fn(BmuxConfig) -> Result<BmuxConfig> + Send + Sync>,
}

/// A server's plugins with everything needed to change them.
pub(in crate::runtime) struct PluginHost<'a> {
    pub server: &'a BmuxServer,
    /// The configuration in effect, as [`ConfigChanges`] last changed it.
    config: Arc<BmuxConfig>,
    config_changes: ConfigChanges,
    pub paths: &'a ConfigPaths,
    pub loading: Arc<PluginLoading>,
    pub live: LivePlugins,
    pub facts: LiveFacts,
    requests: mpsc::UnboundedReceiver<ChangeRequest>,
    changes: PluginChanges,
    announced: watch::Sender<Arc<PluginSet>>,
    /// Plugins whose instance did not stop: why, and the instance itself,
    /// whose work may still run.
    stuck: BTreeMap<String, (String, ProductionPlugin)>,
    /// Plugins that did not start, or that run but did not handle that.
    failed: installed::Problems,
    problems: PluginProblems,
    refusals: SettingsRefusals,
    /// What the running plugins that refused their settings go on with. The
    /// configuration has the refused ones.
    accepted: BTreeMap<String, Option<bmux_toml::Value>>,
}

/// The plugins a host does not run although it should, and those that run with
/// a problem, and why.
#[derive(Clone, Default)]
pub(in crate::runtime) struct PluginProblems(Arc<Mutex<installed::Problems>>);

impl PluginProblems {
    pub fn list(&self) -> Vec<PluginProblem> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(id, reason)| PluginProblem {
                id: id.clone(),
                reason: reason.clone(),
            })
            .collect()
    }
}

/// The plugins that did not take their settings, and why.
#[derive(Clone, Default)]
pub(in crate::runtime) struct SettingsRefusals(Arc<Mutex<BTreeMap<String, RefusedSettings>>>);

impl SettingsRefusals {
    pub fn list(&self) -> Vec<RefusedSettings> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    fn add(&self, refused: RefusedSettings) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(refused.id.clone(), refused);
    }

    /// Forget that `plugin_id` refused its settings.
    fn take(&self, plugin_id: &str) -> Option<RefusedSettings> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(plugin_id)
    }
}

/// The event that says the server started.
const STARTED: &str = "server_started";

fn not_handled(event: &str, reason: &str) -> String {
    format!("it failed to handle '{event}': {reason}")
}

/// When a plugin starts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Moment {
    /// While the host starts: it runs every plugin's startup steps later.
    Startup,
    Running,
}

impl<'a> PluginHost<'a> {
    pub fn new(
        server: &'a BmuxServer,
        (config, config_changes): (BmuxConfig, ConfigChanges),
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
            config: Arc::new(config),
            config_changes,
            paths,
            loading: Arc::new(loading),
            live,
            facts,
            requests,
            changes,
            announced,
            stuck: BTreeMap::new(),
            failed: installed::Problems::new(),
            problems: PluginProblems::default(),
            refusals: SettingsRefusals::default(),
            accepted: BTreeMap::new(),
        })
    }

    pub fn problems(&self) -> PluginProblems {
        self.problems.clone()
    }

    /// Go on without the plugins startup could not activate. They have no
    /// process and no work of their own any more.
    pub fn leave_out(&mut self, plugins: installed::Problems) {
        for (plugin_id, reason) in plugins {
            if let Some(plugin) = self.live.get(&plugin_id) {
                self.forget(&plugin_id);
                plugin.queue().close();
                self.server.extension_points().withdraw(&plugin_id);
                if let Err(error) = unregister_plugin_routes(self.server, &plugin.declaration) {
                    warn!(plugin_id, error = %format!("{error:#}"), "routes of a plugin left out remain");
                }
            }
            self.failed.insert(plugin_id, reason);
        }
    }

    pub fn refusals(&self) -> SettingsRefusals {
        self.refusals.clone()
    }

    /// Start the installed plugins while the host starts, after all others.
    /// One that does not start is left out, with the ones that need it.
    ///
    /// # Errors
    /// The host's own state could not be brought in line.
    pub async fn start_installed(&mut self) -> Result<()> {
        let (registry, left_out) = scan_plugins(&self.config, self.paths)?;
        let plan = self.plan(&registry)?;
        for id in &plan.order {
            let Some(plugin) = registry
                .get(id)
                .filter(|plugin| plugin.installed && installed::has_backend(plugin))
            else {
                continue;
            };
            let missing = plugin.declaration.dependencies.iter().find(|dependency| {
                dependency.required
                    && registry
                        .get(dependency.plugin_id.as_str())
                        .is_some_and(installed::has_backend)
                    && self.live.get(dependency.plugin_id.as_str()).is_none()
            });
            let started = match missing {
                Some(dependency) => Err(bmux_error::err!(
                    "{}",
                    needs_missing(dependency.plugin_id.as_str())
                )),
                None => match self.load(plugin, &plan).await {
                    Ok(instance) => self.start(instance, &plan, Moment::Startup).await,
                    Err(error) => Err(error),
                },
            };
            match started {
                Ok(None) => {}
                Ok(Some(problem)) => {
                    self.failed.insert(id.clone(), problem);
                }
                Err(error) => {
                    let error = format!("{error:#}");
                    warn!(plugin_id = id, error, "installed plugin did not start");
                    self.failed.insert(id.clone(), error);
                }
            }
        }
        self.report_problems(left_out, &registry);
        self.settle(&plan)?;
        self.announce();
        Ok(())
    }

    /// Tell every plugin that the server started.
    async fn tell_started(&mut self) {
        let running = self.live.snapshot();
        let event = plugin_system_event(STARTED);
        for failure in dispatch_event(&running, event, STARTING_WAIT).await {
            // What the host was built with is not among the problems of what
            // was installed; the log has it.
            if self
                .live
                .get(&failure.plugin_id)
                .is_none_or(|plugin| plugin.registered.bundled_static)
            {
                continue;
            }
            let mut reasons: Vec<_> = self
                .failed
                .get(&failure.plugin_id)
                .cloned()
                .into_iter()
                .collect();
            reasons.push(not_handled(STARTED, &failure.reason));
            self.runs(&failure.plugin_id, Some(reasons.join("; ")));
        }
    }

    fn report_problems(&self, left_out: installed::Problems, registry: &PluginRegistry) {
        let mut problems = left_out;
        for id in missing_enabled_plugins(&self.config, registry) {
            problems
                .entry(id.clone())
                .or_insert_with(|| MISSING.to_owned());
        }
        for (id, reason) in &self.failed {
            problems.insert(id.clone(), reason.clone());
        }
        *self
            .problems
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = problems;
    }

    /// The configuration in effect now.
    pub fn config(&self) -> Arc<BmuxConfig> {
        Arc::clone(&self.config)
    }

    pub fn changes(&self) -> PluginChanges {
        self.changes.clone()
    }

    /// Carry out changes, of plugins and of the configuration, until
    /// `stopping` turns true. A change under way is completed first, so the
    /// caller finds every instance either running or stopped.
    pub async fn serve(&mut self, start: &Start, stopping: &mut watch::Receiver<bool>) {
        if *stopping.borrow() {
            return;
        }
        // No plugin changes before that, so that each hears of the start once.
        switchy_async::select! {
            _ = stopping.changed() => return,
            told = start.time_to_tell() => {
                if told == Told::Early {
                    warn!("startup steps still run; plugins hear now that the server started");
                }
                self.tell_started().await;
                start.told(told);
            }
        }
        while !*stopping.borrow() {
            let request = switchy_async::select! {
                changed = stopping.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    continue;
                }
                update = self.config_changes.changes.changed() => {
                    self.take_config(update, stopping).await;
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

    /// Go on with a changed configuration: the server's own settings, what
    /// commands and services see of it, and the running plugins whose
    /// settings are different.
    async fn take_config(&mut self, update: Update<BmuxConfig>, stopping: &watch::Receiver<bool>) {
        if let Some(problem) = &update.problem {
            warn!(%problem, "configuration change refused; the last good one stays");
        } else if !update.is_new {
            info!("configuration files are valid again");
        }
        if !update.is_new {
            return;
        }
        let snapshot = update.snapshot;
        for setting in snapshot.awaiting_restart() {
            info!(setting = dotted(setting), "changed setting needs a restart");
        }
        let next = match (self.config_changes.adapt)(snapshot.value().clone()) {
            Ok(next) => Arc::new(next),
            Err(error) => {
                warn!(error = %format!("{error:#}"), "configuration change refused");
                return;
            }
        };
        let before = std::mem::replace(&mut self.config, next);
        self.server.configuration_changed(&before, &self.config);
        // The installed plugins stay what they are, so they are not scanned.
        let registry = Arc::clone(&self.facts.get().command_state.registry);
        match self.plan(&registry) {
            Ok(plan) => self.adopt_facts(&plan),
            Err(error) => {
                warn!(error = %format!("{error:#}"), "commands keep the previous configuration");
            }
        }
        info!(number = snapshot.number(), "configuration changed");
        let (was, now) = (
            before.plugin_settings_map(),
            self.config.plugin_settings_map(),
        );
        let mut told = false;
        for plugin in self.live.snapshot().iter() {
            // A plugin that goes away needs no settings.
            if *stopping.borrow() {
                break;
            }
            let id = plugin.declaration.id.as_str();
            if was.get(id) == now.get(id) || !plugin.declaration.lifecycle.live_settings {
                continue;
            }
            told = true;
            let event = PluginEvent::settings_changed(now.get(id));
            let answer = ask_plugin_until(stopping.clone(), plugin, event, SETTINGS_LIMITS).await;
            // The host stops: the plugin hears of that next, like the others.
            let Some(answer) = answer else { break };
            match answer {
                Ok(Ok(())) => {
                    info!(plugin_id = id, "plugin took its changed settings");
                    self.refusals.take(id);
                    self.accepted.remove(id);
                }
                Ok(Err(error)) => {
                    warn!(plugin_id = id, error, "plugin refused its changed settings");
                    let kept = self
                        .accepted
                        .entry(id.to_owned())
                        .or_insert_with(|| was.get(id).cloned());
                    self.refusals.add(RefusedSettings {
                        id: id.to_owned(),
                        reason: refusal(&error),
                        runs: true,
                        kept: Some(kept_document(kept.as_ref())),
                    });
                }
                Err(stuck) => self.give_up(plugin.clone(), &stuck),
            }
        }
        if told {
            self.announce();
        }
    }

    /// `plugin` does not answer: its handler may work on, or wait, for as long
    /// as the host runs. So nothing is asked of it any more, not even to stop,
    /// and no other instance takes its place.
    fn give_up(&mut self, plugin: ProductionPlugin, stuck: &Stuck) {
        let plugin_id = plugin.declaration.id.as_str().to_owned();
        let reason = match stuck {
            Stuck::Asked => format!(
                "it did not take its changed settings within {} seconds",
                SETTINGS_LIMITS.asked.as_secs()
            ),
            Stuck::Earlier => format!(
                "it worked on an event before its changed settings for more than {} seconds",
                SETTINGS_LIMITS.earlier.as_secs()
            ),
        };
        self.forget(&plugin_id);
        plugin.queue().close();
        // Its shutdown step would be another call.
        let _ = self.server.shutdown_registry().take(&plugin_id);
        self.server.extension_points().withdraw(&plugin_id);
        for error in self.unroute(&plugin) {
            warn!(plugin_id, error, "plugin that does not answer");
        }
        self.accepted.remove(&plugin_id);
        self.refusals.add(RefusedSettings {
            id: plugin_id.clone(),
            reason: reason.clone(),
            runs: false,
            kept: None,
        });
        self.keep_stuck(plugin, reason.clone());
        if let Err(error) = self.nothing_runs(&plugin_id, &reason) {
            warn!(plugin_id, error = %format!("{error:#}"), "plugin that does not answer");
        }
    }

    /// Send no more calls to `plugin`, and nothing it publishes to clients.
    /// Returns what went wrong.
    fn unroute(&self, plugin: &ProductionPlugin) -> Vec<String> {
        let mut failures = Vec::new();
        if let Err(error) = unregister_plugin_routes(self.server, &plugin.declaration) {
            failures.push(format!("{error:#}"));
        }
        for publication in &plugin.declaration.event_publications {
            if let Err(error) = self.server.stop_plugin_bus_forwarder(&publication.kind) {
                failures.push(format!("{error:#}"));
            }
        }
        failures
    }

    /// The configuration as `plugin_id` runs with it: without settings it refused.
    fn accepted_config(&self, plugin_id: &str) -> Arc<BmuxConfig> {
        let Some(settings) = self.accepted.get(plugin_id) else {
            return Arc::clone(&self.config);
        };
        let mut config = BmuxConfig::clone(&self.config);
        match settings {
            Some(settings) => config
                .plugins
                .settings
                .insert(plugin_id.to_owned(), settings.clone()),
            None => config.plugins.settings.remove(plugin_id),
        };
        Arc::new(config)
    }

    async fn sync(&mut self, plugin_id: &str, reload: bool) -> Result<Change> {
        let running = self
            .live
            .get(plugin_id)
            .map(|plugin| ProductionPlugin::clone(&plugin));
        let (registry, left_out) = scan_plugins(&self.config, self.paths)?;
        let refused = left_out.get(plugin_id).cloned();
        self.report_problems(left_out, &registry);
        if let Some(reason) = refused {
            bmux_error::bail!("the installed plugin cannot run: {reason}");
        }
        let installed = backend_enabled_plugins(&self.config, &registry)?
            .iter()
            .any(|id| id == plugin_id)
            .then(|| registry.get(plugin_id))
            .flatten();
        if let (Some(running), Some(installed)) = (&running, installed)
            && !reload
            && running.registered.manifest_path == installed.manifest_path
            && running.registered.manifest == installed.manifest
        {
            let library = |plugin: &RegisteredPlugin| {
                let frontend = plugin.frontend.as_ref();
                frontend.map(|frontend| frontend.manifest_path.clone())
            };
            if library(&running.registered) != library(installed) {
                // Only the clients' part changed.
                let plan = self.plan(&registry)?;
                self.adopt_facts(&plan);
                self.announce();
            }
            return Ok(Change::Unchanged);
        }
        if let Some((reason, _)) = self.stuck.get(plugin_id) {
            return Ok(Change::NeedsRestart {
                reason: reason.clone(),
            });
        }
        // Any plugin may start in a running host; only one that says so may be
        // replaced or removed there.
        if let Some(running) = &running
            && !running.declaration.lifecycle.allow_hot_reload
        {
            return Ok(Change::NeedsRestart {
                reason: format!(
                    "version {} does not support being changed while bmux runs",
                    running.declaration.plugin_version
                ),
            });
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
                self.accepted.remove(plugin_id);
                if let Err(reason) = self.stop(&running).await {
                    return Ok(self.keep_stuck(running, reason));
                }
                self.runs(plugin_id, None);
                self.settle(&plan)?;
                self.announce();
                Ok(Change::Stopped)
            }
            (None, Some(installed)) => {
                let next = self.load(installed, &plan).await?;
                let started = next.clone();
                let hold = self.live.held_events().hold(plugin_id);
                match self.start(next, &plan, Moment::Running).await {
                    Ok(problem) => {
                        hold.release(&started);
                        self.runs(plugin_id, problem);
                        self.announce();
                        Ok(Change::Started)
                    }
                    Err(error) => {
                        drop(started);
                        self.nothing_runs(plugin_id, &format!("{error:#}"))
                    }
                }
            }
            (Some(running), Some(installed)) => {
                Box::pin(self.replace(plugin_id, running, installed, &plan)).await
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
        let next = self.load(installed, plan).await?;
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
        let accepted = self.accepted_config(plugin_id);
        let refused = self.refusals.take(plugin_id);
        // From here on nothing is lost: whichever version runs in the end gets
        // what the running one had not begun with, and what comes meanwhile.
        let hold = self.live.held_events().hold(plugin_id);
        hold.take_over(&running);
        if let Err(reason) = self.stop(&running).await {
            return Ok(self.keep_stuck(running, reason));
        }
        drop(running);
        let started = next.clone();
        let error = match self.start(next, plan, Moment::Running).await {
            Ok(problem) => {
                hold.release(&started);
                // With the settings of the configuration.
                self.accepted.remove(plugin_id);
                self.runs(plugin_id, problem);
                self.announce();
                return Ok(Change::Replaced);
            }
            Err(error) => {
                // Nothing of it may be left when the one before starts again.
                drop(started);
                error
            }
        };
        let error = format!("{error:#}");
        if self.stuck.contains_key(plugin_id) {
            return self.nothing_runs(plugin_id, &error);
        }
        warn!(
            plugin_id,
            error, "plugin did not start; starting the one before it again"
        );
        let current = std::mem::replace(&mut self.config, accepted);
        let restored = match self.load(&previous, &before).await {
            Ok(instance) => {
                let again = instance.clone();
                let restored = self.start(instance, &before, Moment::Running).await;
                restored.map(|problem| (problem, again))
            }
            Err(failed) => Err(failed),
        };
        self.config = current;
        match restored {
            Ok((problem, again)) => {
                hold.release(&again);
                self.runs(plugin_id, problem);
                if let Some(refused) = refused {
                    self.refusals.add(refused);
                }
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
            &self.config,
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
            capabilities: available_capability_providers(&self.config, registry)?,
        })
    }

    /// Load `plugin` beside this task, which also accepts connections: an
    /// operating system may take a minute to check a library it has not seen.
    async fn load(&self, plugin: &RegisteredPlugin, plan: &Plan) -> Result<ProductionPlugin> {
        let loading = Arc::clone(&self.loading);
        let (registered, config, paths, capabilities) = (
            plugin.clone(),
            self.config.clone(),
            self.paths.clone(),
            plan.capabilities.clone(),
        );
        let loaded = switchy_async::task::spawn_blocking(move || {
            loading
                .create(&registered, &config, &paths, &capabilities)
                .map_err(Box::new)
        })
        .await
        .context("plugin loading worker failed")?
        .with_context(|| format!("failed loading plugin '{}'", plugin.declaration.id.as_str()))?;
        PluginLoading::remember(&loaded);
        Ok(loaded)
    }

    /// Resolve `plugin_id` no more.
    fn forget(&self, plugin_id: &str) {
        self.live.remove(plugin_id);
        LOADED_PLUGIN_CACHE.with(|cache| cache.borrow_mut().remove(plugin_id));
        bmux_plugin::global_service_locations().mark_remote(plugin_id);
    }

    /// Stop `plugin` for good and remove everything it registered. When this
    /// fails its routes are gone, but its work may still run.
    async fn stop(&self, plugin: &ProductionPlugin) -> std::result::Result<(), String> {
        let plugin_id = plugin.declaration.id.as_str();
        self.forget(plugin_id);
        // Another instance starts with the settings of that time.
        self.refusals.take(plugin_id);
        let alone = Arc::new(vec![plugin.clone()]);
        dispatch_stopping_event(&alone).await;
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
                    &self.config,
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
        failures.extend(self.unroute(plugin));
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
    /// again, or kept as stuck when that fails too. Returns what a running
    /// plugin made of being started, if that was a problem.
    async fn start(
        &mut self,
        plugin: ProductionPlugin,
        plan: &Plan,
        moment: Moment,
    ) -> Result<Option<String>> {
        let error = match self.bring_up(&plugin, plan, moment).await {
            Ok(problem) => return Ok(problem),
            Err(error) => error,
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
    async fn bring_up(
        &self,
        plugin: &ProductionPlugin,
        plan: &Plan,
        moment: Moment,
    ) -> Result<Option<String>> {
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
        let left_out =
            activate_loaded_plugins(&alone, &self.live.snapshot(), &self.config, self.paths)
                .await?;
        if let Some(reason) = left_out.get(plugin_id) {
            bmux_error::bail!("{reason}");
        }
        plugin
            .contribute_extensions(&points)
            .await
            .with_context(|| format!("plugin '{plugin_id}' extension contributions"))?;
        let mut problems = Vec::new();
        for event in ["server_starting", STARTED] {
            if event == STARTED {
                if moment == Moment::Startup {
                    // With the others, after the host's startup steps.
                    break;
                }
                bmux_plugin::host_lifecycle::join(
                    &points,
                    plugin_id,
                    &self.server.shutdown_registry(),
                )
                .await?;
            }
            // As at startup, an event it does not handle does not end it.
            let failures = dispatch_event(&alone, plugin_system_event(event), STARTING_WAIT).await;
            problems.extend(
                failures
                    .iter()
                    .map(|failure| not_handled(event, &failure.reason)),
            );
        }
        crate::runtime::bootstrap::forward_plugin_publications(self.server, &plugin.declaration);
        Ok((!problems.is_empty()).then(|| problems.join("; ")))
    }

    /// Let the host's facts and in-process lookups follow a plugin's removal.
    fn settle(&self, plan: &Plan) -> Result<()> {
        self.adopt_facts(plan);
        install_typed_service_registry(&self.live.snapshot(), &self.config, self.paths)
    }

    fn adopt_facts(&self, plan: &Plan) {
        self.facts.set(Arc::clone(&plan.facts));
        // Running plugins may call a service that appeared after them.
        let services = plan.facts.services();
        for plugin in self.live.snapshot().iter() {
            plugin.advertise(&services);
        }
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

    /// `plugin_id` runs now, maybe with a `problem`; forget what was before.
    fn runs(&mut self, plugin_id: &str, problem: Option<String>) {
        self.failed.remove(plugin_id);
        let mut problems = self
            .problems
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        problems.remove(plugin_id);
        if let Some(problem) = problem {
            problems.insert(plugin_id.to_string(), problem.clone());
            drop(problems);
            self.failed.insert(plugin_id.to_string(), problem);
        }
    }

    /// The outcome when no instance of `plugin_id` runs after a failed start.
    fn nothing_runs(&mut self, plugin_id: &str, error: &str) -> Result<Change> {
        self.accepted.remove(plugin_id);
        install_typed_service_registry(&self.live.snapshot(), &self.config, self.paths)?;
        self.failed.insert(plugin_id.to_string(), error.to_string());
        self.problems
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(plugin_id.to_string(), error.to_string());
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
        let running = self.live.snapshot();
        self.config_changes.settings.hold_plugins(
            running
                .iter()
                .filter(|plugin| !plugin.declaration.lifecycle.live_settings)
                .map(|plugin| plugin.declaration.id.as_str()),
        );
        let plugins = running_plugins(&running);
        self.announced.send_modify(|set| {
            *set = Arc::new(PluginSet {
                revision: set.revision + 1,
                plugins,
            });
        });
    }
}

/// What a plugin said when it refused its settings, without the host's words
/// around it.
fn refusal(error: &str) -> String {
    error
        .split_once("plugin outcome ")
        .and_then(|(_, outcome)| outcome.split_once(": "))
        .map_or(error, |(_, reason)| reason)
        .to_owned()
}

/// A checked set of plugins the host can move to.
struct Plan {
    facts: Arc<HostFacts>,
    /// The enabled plugins in activation order.
    order: Vec<String>,
    capabilities: BTreeMap<bmux_plugin_sdk::HostScope, bmux_plugin::CapabilityProvider>,
}

/// `settings` as [`RefusedSettings::kept`] has them.
pub(in crate::runtime) fn kept_document(settings: Option<&bmux_toml::Value>) -> String {
    settings.map_or_else(String::new, |settings| format!("settings = {settings}"))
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
