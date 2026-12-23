//! The plugins one attachment shows, kept in step with what is installed.
//!
//! Everything the attachment derives from its plugins (what they present, the
//! frontend instances it keeps, their commands and keybindings) comes from
//! one scan. When the server announces another set of plugins, or a plugin of
//! this attachment says that this machine's installed plugins changed, the
//! scan is repeated and only the plugins that differ are stopped and started
//! again: the others, such as the screen an installation was started from,
//! notice nothing.
//!
//! The steps that take time run beside the attach loop, which polls them (see
//! [`AttachPlugins::next`]): a stopping frontend may wait for a prompt that
//! only the loop can take down. A plugin's new version starts only after the
//! instance of the old one ended.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_plugin::attach_presentation_port::AttachPresentationFacts;
use bmux_plugin::{AttachAlerts, AttachPresentationResources, PluginRegistry, RegisteredPlugin};
use bmux_plugin_sdk::definition::ComponentRole;
use bmux_plugin_sdk::host_points::{
    host_installed_events,
    host_plugins_events::{self, PluginSet},
};
use switchy_async::sync::{broadcast, watch};

use super::described_uis::{DescribedUis, Fired};
use super::kept_presentations::KeptPresentation;
use super::published_presentations::{AllocationFeedback, PublishedPresentations, Registries};
use super::published_streams::PublishedStreams;
use super::state::AttachViewState;
use crate::runtime::plugin_runtime::{
    AttachPresentationPlugins, attach_presentations_for_registry,
};

/// What one plugin shows here. Dropping it takes that down.
#[derive(Default)]
struct Shown {
    published: Option<PublishedPresentations>,
    streams: Option<PublishedStreams>,
    described: Option<DescribedUis>,
    kept: Option<KeptPresentation>,
}

/// Something [`AttachPlugins::advance`] acts on.
pub enum Step {
    /// The server announced its plugins.
    Announced(Arc<PluginSet>),
    /// A plugin changed what is installed on this machine.
    Installed,
    /// This machine's plugins were scanned; `None` when that failed.
    Scanned(Option<PluginRegistry>),
    /// The instances of the plugins that changed ended, but for `stuck`.
    Stopped {
        next: PluginRegistry,
        changed: BTreeSet<String>,
        stuck: BTreeSet<String>,
    },
    /// The instances that present something themselves started.
    Kept(Started),
}

/// Kept instances by plugin; `None` for one that did not start.
type Started = Vec<(String, Option<KeptPresentation>)>;

type RunningStep = Pin<Box<dyn Future<Output = Step> + Send>>;

/// What the attach loop takes over after a change.
pub struct Changed {
    pub registry: PluginRegistry,
    /// Changed plugins whose old instance did not end.
    pub stuck: BTreeSet<String>,
}

/// See the [module documentation](self).
pub struct AttachPlugins {
    config: BmuxConfig,
    paths: ConfigPaths,
    /// What is shown now; `None` when no scan succeeded.
    registry: Option<PluginRegistry>,
    resources: AttachPresentationResources,
    registries: Registries,
    alerts: Arc<RwLock<AttachAlerts>>,
    facts: Option<Arc<AttachPresentationFacts>>,
    fired: Arc<Fired>,
    shown: BTreeMap<String, Shown>,
    /// The server's plugins as last announced on this connection.
    server: Option<Arc<PluginSet>>,
    announcements: Option<watch::Receiver<Arc<PluginSet>>>,
    installations: Option<broadcast::Receiver<Arc<host_installed_events::EventPayload>>>,
    /// The step under way, and whether another change arrived meanwhile.
    step: Option<RunningStep>,
    again: bool,
}

impl AttachPlugins {
    /// Show the plugins of `registry` in `view`.
    pub async fn start(
        (config, paths): (&BmuxConfig, &ConfigPaths),
        registry: Option<PluginRegistry>,
        resources: &AttachPresentationResources,
        feedback: &Arc<RwLock<AllocationFeedback>>,
        alerts: &Arc<RwLock<AttachAlerts>>,
        view: &mut AttachViewState,
    ) -> Self {
        let facts = AttachPresentationFacts::new(Arc::clone(&resources.events))
            .map(Arc::new)
            .inspect_err(|error| {
                switchy_log::warn!(%error, "attach presentation facts unavailable");
            })
            .ok();
        let events = &resources.events;
        let _ = events.register_state_channel(
            host_plugins_events::STATE_KIND,
            PluginSet {
                revision: 0,
                plugins: Vec::new(),
            },
        );
        let _ = events.register_channel::<host_installed_events::EventPayload>(
            host_installed_events::EVENT_KIND,
        );
        let mut plugins = Self {
            announcements: events
                .subscribe_state::<PluginSet>(&host_plugins_events::STATE_KIND)
                .ok()
                .map(|(_, updates)| updates),
            installations: events.subscribe(&host_installed_events::EVENT_KIND).ok(),
            config: config.clone(),
            paths: paths.clone(),
            registry,
            resources: resources.clone(),
            registries: Registries::of(resources, feedback),
            alerts: Arc::clone(alerts),
            facts,
            fired: Arc::default(),
            shown: BTreeMap::new(),
            server: None,
            step: None,
            again: false,
        };
        let started = plugins.show(None, view).await;
        plugins.keep(started);
        plugins
    }

    /// The handler firings of described UIs, to send.
    #[must_use]
    pub fn fired(&self) -> Arc<Fired> {
        Arc::clone(&self.fired)
    }

    /// Whether `step` announces other plugins than the server had when this
    /// connection was attached.
    #[must_use]
    pub fn replaces_announced(&self, step: &Step) -> bool {
        matches!((step, &self.server), (Step::Announced(set), Some(previous))
            if previous.revision != set.revision)
    }

    /// The server runs `set` now. The first set announced on a connection may
    /// differ from what this attachment saw when it scanned.
    fn announced(&mut self, set: Arc<PluginSet>) {
        let changed = self
            .server
            .as_ref()
            .is_none_or(|previous| previous.revision != set.revision);
        self.server = Some(set);
        if changed {
            self.follow();
        }
    }

    /// Another connection replaced the one the last set came from.
    pub fn reconnected(&mut self) {
        self.server = None;
    }

    /// Look for changes to this machine's plugins.
    fn follow(&mut self) {
        if self.step.is_some() {
            self.again = true;
            return;
        }
        let (config, paths) = (self.config.clone(), self.paths.clone());
        self.step = Some(Box::pin(async move {
            Step::Scanned(super::runtime::scan_attach_plugins(&config, &paths).await)
        }));
    }

    /// The next step, for [`Self::advance`]. Waits forever while nothing
    /// changes; dropping the future loses nothing.
    pub async fn next(&mut self) -> Step {
        let running = async {
            match &mut self.step {
                Some(step) => step.await,
                None => std::future::pending().await,
            }
        };
        let announced = async {
            if let Some(updates) = &mut self.announcements
                && updates.changed().await.is_ok()
            {
                return updates.borrow_and_update().clone();
            }
            std::future::pending().await
        };
        let installed = async {
            if let Some(events) = &mut self.installations
                && !matches!(
                    events.recv().await,
                    Err(broadcast::error::RecvError::Closed)
                )
            {
                return;
            }
            std::future::pending::<()>().await;
        };
        let done = switchy_async::select! {
            done = running => done,
            set = announced => return Step::Announced(set),
            () = installed => return Step::Installed,
        };
        self.step = None;
        done
    }

    /// Go on after `step`. Returns what the attach loop has to take over once
    /// the plugins that changed are shown again.
    pub fn advance(&mut self, step: Step, view: &mut AttachViewState) -> Option<Changed> {
        match step {
            Step::Announced(set) => self.announced(set),
            Step::Installed => self.follow(),
            Step::Scanned(None) => self.finish(),
            Step::Scanned(Some(scanned)) => {
                let next = admissible(self.server.as_deref(), self.registry.as_ref(), scanned);
                let changed = changes(self.registry.as_ref(), &next);
                if changed.is_empty() {
                    self.finish();
                    return None;
                }
                switchy_log::info!(?changed, "attach.plugins.changed");
                self.shown.retain(|id, _| !changed.contains(id));
                let ending = view
                    .owned_frontends
                    .as_ref()
                    .map(|frontends| frontends.take(&changed));
                self.step = Some(Box::pin(async move {
                    let stuck = match ending {
                        Some(ending) => ending.deactivate().await,
                        None => BTreeSet::new(),
                    };
                    Step::Stopped {
                        next,
                        changed,
                        stuck,
                    }
                }));
            }
            Step::Stopped {
                next,
                mut changed,
                stuck,
            } => {
                let command_state = view.command_state.as_ref().and_then(|state| {
                    state
                        .with_registry(next.clone())
                        .inspect_err(|error| {
                            switchy_log::warn!(error = %format!("{error:#}"), "attach keeps its previous commands");
                        })
                        .ok()
                });
                if command_state.is_some() {
                    view.command_state = command_state;
                }
                changed.retain(|id| !stuck.contains(id));
                self.registry = Some(next.clone());
                let starting = self.show(Some(&changed), view);
                self.step = Some(Box::pin(async move { Step::Kept(starting.await) }));
                return Some(Changed {
                    registry: next,
                    stuck,
                });
            }
            Step::Kept(started) => {
                self.keep(started);
                self.finish();
            }
        }
        None
    }

    fn keep(&mut self, started: Started) {
        for (id, kept) in started {
            self.shown.entry(id).or_default().kept = kept;
        }
    }

    fn finish(&mut self) {
        if std::mem::take(&mut self.again) {
            self.follow();
        }
    }

    /// Show the plugins in `only`, or all of them. Those that keep an
    /// instance here start in the returned future, which can take long: it
    /// loads their libraries.
    fn show(
        &mut self,
        only: Option<&BTreeSet<String>>,
        view: &mut AttachViewState,
    ) -> impl Future<Output = Started> + Send + 'static {
        let AttachPresentationPlugins {
            kept,
            published,
            streamed,
            described,
        } = attach_presentations_for_registry(&self.config, self.registry.as_ref(), &self.paths);
        let wanted = |id: &String| only.is_none_or(|only| only.contains(id));
        for id in published.into_iter().filter(wanted) {
            let ids = std::slice::from_ref(&id);
            let shown = PublishedPresentations::install(ids, &self.resources, &self.registries);
            self.shown.entry(id).or_default().published = Some(shown);
        }
        for id in streamed.into_iter().filter(wanted) {
            let shown = PublishedStreams::install(
                std::slice::from_ref(&id),
                &self.resources,
                &self.registries,
                &view.stream_resyncs,
            );
            self.shown.entry(id).or_default().streams = Some(shown);
        }
        for id in described.into_iter().filter(wanted) {
            let shown = DescribedUis::install(
                std::slice::from_ref(&id),
                &self.resources,
                &view.stream_resyncs,
                &self.fired,
            );
            self.shown.entry(id).or_default().described = Some(shown);
        }
        let kinds = self
            .shown
            .values()
            .filter_map(|shown| shown.streams.as_ref())
            .flat_map(|streams| streams.resync_kinds().iter().cloned())
            .collect::<Vec<_>>();
        view.stream_hellos.follow(&kinds);
        let kept = kept
            .into_iter()
            .enumerate()
            .filter(|(_, id)| wanted(id))
            .collect::<Vec<_>>();
        let (state, frontends) = (view.command_state.clone(), view.owned_frontends.clone());
        let (config, paths) = (self.config.clone(), self.paths.clone());
        let (resources, alerts) = (self.resources.clone(), Arc::clone(&self.alerts));
        let facts = self.facts.clone();
        async move {
            let mut started = Vec::new();
            let Some(facts) = facts else { return started };
            for (order, id) in kept {
                let shown = KeptPresentation::start(
                    &id,
                    i64::try_from(order).unwrap_or(i64::MAX),
                    state.as_ref(),
                    frontends.as_ref(),
                    (&config, &paths),
                    &resources,
                    (&alerts, &facts),
                )
                .await;
                started.push((id, shown));
            }
            started
        }
    }
}

/// `scanned` without the changes an attachment that shows `shown` cannot make
/// yet: a plugin's frontend must match the backend the server runs, so while the
/// server runs another version (it needs a restart to change) or none, what is
/// shown stays.
fn admissible(
    server: Option<&PluginSet>,
    shown: Option<&PluginRegistry>,
    scanned: PluginRegistry,
) -> PluginRegistry {
    let Some(server) = server else {
        return scanned;
    };
    let held = |plugin: &RegisteredPlugin| {
        server
            .plugins
            .iter()
            .find(|running| running.id == plugin.manifest.id)
            .map_or_else(
                || plugin.has_component(ComponentRole::Backend),
                |running| running.version != plugin.manifest.version,
            )
    };
    let mut next = PluginRegistry::new();
    for plugin in scanned.iter() {
        let plugin = if held(plugin) {
            shown.and_then(|shown| shown.get(&plugin.manifest.id))
        } else {
            Some(plugin)
        };
        if let Some(plugin) = plugin {
            // The ids of a registry are unique.
            let _ = next.register(plugin.clone());
        }
    }
    next
}

/// The plugins that differ between what is `shown` and `next`.
fn changes(shown: Option<&PluginRegistry>, next: &PluginRegistry) -> BTreeSet<String> {
    let same = |left: &RegisteredPlugin, right: &RegisteredPlugin| {
        let library = |plugin: &RegisteredPlugin| {
            plugin
                .frontend
                .as_ref()
                .map(|frontend| frontend.manifest_path.clone())
        };
        left.manifest_path == right.manifest_path
            && left.manifest == right.manifest
            && library(left) == library(right)
    };
    let ids = |registry: &PluginRegistry| {
        registry
            .iter()
            .map(|plugin| plugin.manifest.id.clone())
            .collect::<BTreeSet<_>>()
    };
    let mut all = ids(next);
    all.extend(shown.map(ids).unwrap_or_default());
    all.retain(
        |id| match (shown.and_then(|shown| shown.get(id)), next.get(id)) {
            (Some(left), Some(right)) => !same(left, right),
            _ => true,
        },
    );
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin::PluginManifest;
    use bmux_plugin_sdk::host_points::host_plugins_types::RunningPlugin;

    fn registry(plugins: &[(&str, &str, &str)]) -> PluginRegistry {
        let mut registry = PluginRegistry::new();
        for (id, version, role) in plugins {
            let manifest = PluginManifest::from_toml_str(&format!(
                "id = {id:?}\nname = {id:?}\nversion = {version:?}\nentry = \"/lib.so\"\ncomponent_roles = [{role:?}]\n"
            ))
            .expect("manifest");
            registry
                .register(RegisteredPlugin {
                    search_root: "/".into(),
                    manifest_path: format!("/{id}/{version}").into(),
                    declaration: manifest.to_declaration().expect("declaration"),
                    manifest,
                    bundled_static: false,
                    installed: true,
                    frontend: None,
                })
                .expect("one plugin per id");
        }
        registry
    }

    fn server(plugins: &[(&str, &str)]) -> PluginSet {
        PluginSet {
            revision: 1,
            plugins: plugins
                .iter()
                .map(|(id, version)| RunningPlugin {
                    id: (*id).to_string(),
                    version: (*version).to_string(),
                    bundled: false,
                    live_reload: true,
                })
                .collect(),
        }
    }

    fn versions(registry: &PluginRegistry) -> Vec<(&str, &str)> {
        let mut all = registry
            .iter()
            .map(|plugin| (&plugin.manifest.id[..], &plugin.manifest.version[..]))
            .collect::<Vec<_>>();
        all.sort_unstable();
        all
    }

    #[test]
    fn only_what_differs_changes() {
        let shown = registry(&[
            ("a.same", "1.0.0", "frontend"),
            ("b.newer", "1.0.0", "frontend"),
            ("c.gone", "1.0.0", "frontend"),
        ]);
        let next = registry(&[
            ("a.same", "1.0.0", "frontend"),
            ("b.newer", "2.0.0", "frontend"),
            ("d.new", "1.0.0", "frontend"),
        ]);
        let changed = changes(Some(&shown), &next);
        assert_eq!(
            changed.iter().collect::<Vec<_>>(),
            ["b.newer", "c.gone", "d.new"]
        );
        assert_eq!(changes(None, &next).len(), 3);
    }

    #[test]
    fn a_version_the_server_does_not_run_is_held_back() {
        let shown = registry(&[("a.old", "1.0.0", "backend")]);
        let scanned = registry(&[
            ("a.old", "2.0.0", "backend"),
            ("b.here-only", "1.0.0", "frontend"),
            ("c.not-running", "1.0.0", "backend"),
            ("d.part", "2.0.0", "frontend"),
        ]);
        let running = server(&[("a.old", "1.0.0"), ("d.part", "1.0.0")]);
        let next = admissible(Some(&running), Some(&shown), scanned.clone());
        assert_eq!(
            versions(&next),
            [("a.old", "1.0.0"), ("b.here-only", "1.0.0")]
        );
        let running = server(&[("a.old", "2.0.0"), ("d.part", "2.0.0")]);
        let next = admissible(Some(&running), Some(&shown), scanned.clone());
        assert_eq!(versions(&next).len(), 3);
        // Before the server has said what it runs, nothing is held.
        assert_eq!(versions(&admissible(None, None, scanned)).len(), 4);
    }
}
