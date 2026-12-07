//! bmux control-catalog plugin — cross-cutting catalog aggregator.
//!
//! Subscribes to [`SessionEvent`], [`ContextEvent`], and [`ClientEvent`]
//! on the plugin event bus, maintains a monotonic revision counter,
//! and exposes a typed `control-catalog-state::snapshot` query that
//! returns an aggregate view over sessions, contexts, and
//! context-to-session bindings.
//!
//! Attach UIs use this plugin as a single-shot catalog snapshot source
//! (formerly `Request::ControlCatalogSnapshot` in `bmux_ipc`).

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_control_catalog_plugin_api::export_schema,
            crate_path: ::bmux_control_catalog_plugin_api,
        },
    }
}

use bmux_clients_plugin_api::clients_events::{self, ClientEvent};
use bmux_contexts_plugin_api::contexts_events::{self, ContextEvent};
use bmux_contexts_plugin_api::{contexts_bindings_v1, contexts_state};
use bmux_control_catalog_plugin_api::control_catalog_events::{self, CatalogEvent, CatalogScope};
use bmux_control_catalog_plugin_api::control_catalog_state::{
    ContextRow, ContextSessionBinding, SessionRow, Snapshot,
};
use bmux_plugin::EventBus;
use bmux_plugin_sdk::PluginCommandError;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_sessions_plugin_api::sessions_events::{self, SessionEvent};
use bmux_sessions_plugin_api::sessions_state;
use declaration::provides::control_catalog_state::v1::ControlCatalogState;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Revisions are local to the catalog authority, not shared across hosts.
struct CatalogState {
    revision: AtomicU64,
    stop: std::sync::atomic::AtomicBool,
    /// The bus this instance was composed with or its activation received.
    /// `None` until activation supplies one; there is no process-wide bus.
    events: std::sync::RwLock<Option<Arc<EventBus>>>,
    /// Whether the host composed this instance with an explicit bus, which
    /// activations never replace.
    composed: bool,
    disconnected: std::sync::atomic::AtomicBool,
}

impl CatalogState {
    fn events(&self) -> Option<Arc<EventBus>> {
        self.events.read().ok().and_then(|events| events.clone())
    }

    /// Adopt this activation's bus (replacing a previous activation's)
    /// unless the host composed this instance with an explicit one.
    fn adopt_activation_bus(&self, take: impl FnOnce() -> Option<Arc<EventBus>>) {
        if self.composed {
            return;
        }
        if let Ok(mut events) = self.events.write() {
            *events = take();
        }
    }

    fn bump(&self, scopes: Vec<CatalogScope>, full_resync: bool) {
        let revision = self
            .revision
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        let Some(events) = self.events() else {
            return;
        };
        let _ = events.emit(
            &control_catalog_events::EVENT_KIND,
            CatalogEvent::Changed {
                revision,
                scopes,
                full_resync,
            },
        );
    }
}

pub struct ControlCatalogPlugin {
    catalog: Arc<CatalogState>,
    subscriber: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Default for ControlCatalogPlugin {
    fn default() -> Self {
        Self::from_parts(None)
    }
}

impl Plugin for ControlCatalogPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn ControlCatalogState>();
    }

    // Lifecycle hooks are `async fn` by signature; activation only binds
    // host mechanisms and starts the subscriber, with nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        let context = cx.native_with_capabilities();
        self.catalog
            .adopt_activation_bus(|| bmux_plugin::activation_event_bus(&context));
        self.start_subscriber()
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        let worker = self.take_subscriber()?;
        author::blocking("control-catalog-stop-subscriber", move || {
            join_subscriber(worker)
        })
        .await?
    }
}

impl ControlCatalogState for ControlCatalogPlugin {
    // Provider methods are `async fn` by signature; a snapshot reads local
    // state only, with nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn snapshot(&self, cx: &Call, since_revision: Option<u64>) -> author::Result<Snapshot> {
        self.build_snapshot(cx.host(), since_revision)
            .await
            .map_err(PluginCommandError::failed)
    }
}

impl ControlCatalogPlugin {
    /// Bind explicit host mechanisms. Shared/native adapters must use this
    /// constructor rather than the legacy process-global default.
    pub fn with_host(events: Arc<EventBus>) -> Self {
        Self::from_parts(Some(events))
    }

    fn from_parts(events: Option<Arc<EventBus>>) -> Self {
        Self {
            catalog: Arc::new(CatalogState {
                revision: AtomicU64::new(1),
                stop: std::sync::atomic::AtomicBool::new(false),
                disconnected: std::sync::atomic::AtomicBool::new(false),
                composed: events.is_some(),
                events: std::sync::RwLock::new(events),
            }),
            subscriber: std::sync::Mutex::new(None),
        }
    }

    fn start_subscriber(&self) -> std::result::Result<(), PluginCommandError> {
        let mut worker = self
            .subscriber
            .lock()
            .map_err(|_| PluginCommandError::failed("catalog subscriber lock poisoned"))?;
        if worker.is_some() {
            return Err(PluginCommandError::failed("catalog already active"));
        }
        let Some(events) = self.catalog.events() else {
            // No host bus: snapshots still serve, revisions do not advance.
            return Ok(());
        };
        events.register_channel::<CatalogEvent>(control_catalog_events::EVENT_KIND);
        let mut sessions = events
            .subscribe::<SessionEvent>(&sessions_events::EVENT_KIND)
            .map_err(|error| PluginCommandError::failed(error.to_string()))?;
        let mut contexts = events
            .subscribe::<ContextEvent>(&contexts_events::EVENT_KIND)
            .map_err(|error| PluginCommandError::failed(error.to_string()))?;
        let mut clients = events
            .subscribe::<ClientEvent>(&clients_events::EVENT_KIND)
            .map_err(|error| PluginCommandError::failed(error.to_string()))?;
        self.catalog.stop.store(false, Ordering::Release);
        self.catalog.disconnected.store(false, Ordering::Release);
        let catalog = Arc::clone(&self.catalog);
        *worker = Some(
            std::thread::Builder::new()
                .name("control-catalog".into())
                .spawn(move || {
                    while !catalog.stop.load(Ordering::Acquire) {
                        // Bounded work per source per turn. Lag requests a complete
                        // resync rather than silently terminating the subscriber.
                        for (received, scopes) in [
                            (
                                sessions.try_recv().map(|_| ()),
                                vec![CatalogScope::Sessions, CatalogScope::Bindings],
                            ),
                            (
                                contexts.try_recv().map(|_| ()),
                                vec![CatalogScope::Contexts, CatalogScope::Bindings],
                            ),
                            (clients.try_recv().map(|_| ()), vec![CatalogScope::Sessions]),
                        ] {
                            match received {
                                Ok(()) => catalog.bump(scopes, false),
                                Err(
                                    switchy_async::sync::broadcast::error::TryRecvError::Lagged(_),
                                ) => {
                                    catalog.bump(scopes, true);
                                }
                                Err(
                                    switchy_async::sync::broadcast::error::TryRecvError::Closed,
                                ) => {
                                    catalog.bump(scopes, true);
                                    catalog.disconnected.store(true, Ordering::Release);
                                    catalog.stop.store(true, Ordering::Release);
                                }
                                Err(switchy_async::sync::broadcast::error::TryRecvError::Empty) => {
                                }
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                })
                .map_err(|error| PluginCommandError::failed(error.to_string()))?,
        );
        drop(worker);
        Ok(())
    }

    /// Signal the subscriber to stop and take its thread for joining.
    fn take_subscriber(
        &self,
    ) -> std::result::Result<Option<std::thread::JoinHandle<()>>, PluginCommandError> {
        self.catalog.stop.store(true, Ordering::Release);
        Ok(self
            .subscriber
            .lock()
            .map_err(|_| PluginCommandError::failed("catalog subscriber lock poisoned"))?
            .take())
    }

    #[cfg(test)]
    fn stop_subscriber(&self) -> std::result::Result<(), PluginCommandError> {
        join_subscriber(self.take_subscriber()?)
    }

    /// The catalog, read from the sessions and contexts plugins through
    /// `host` (none: an empty catalog at the current revision).
    async fn build_snapshot(
        &self,
        host: Option<&bmux_plugin_sdk::PluginHostServices>,
        _since_revision: Option<u64>,
    ) -> Result<Snapshot, String> {
        if self.catalog.disconnected.load(Ordering::Acquire) {
            return Err("catalog event source disconnected; reactivation required".into());
        }
        let revision = self.catalog.revision.load(Ordering::SeqCst);
        let (sessions, contexts, context_session_bindings) = match host {
            Some(host) => (
                read_sessions(host).await?,
                read_contexts(host).await?,
                read_bindings(host).await?,
            ),
            None => (Vec::new(), Vec::new(), Vec::new()),
        };
        Ok(Snapshot {
            revision,
            sessions,
            contexts,
            context_session_bindings,
        })
    }
}

fn join_subscriber(
    worker: Option<std::thread::JoinHandle<()>>,
) -> std::result::Result<(), PluginCommandError> {
    if let Some(worker) = worker {
        worker
            .join()
            .map_err(|_| PluginCommandError::failed("catalog subscriber panicked"))?;
    }
    Ok(())
}

impl Drop for ControlCatalogPlugin {
    fn drop(&mut self) {
        self.catalog.stop.store(true, Ordering::Release);
        if let Ok(worker) = self.subscriber.get_mut()
            && let Some(worker) = worker.take()
            && worker.join().is_err()
        {
            switchy_log::warn!("catalog subscriber panicked during destruction");
        }
    }
}

async fn read_sessions(
    host: &bmux_plugin_sdk::PluginHostServices,
) -> Result<Vec<SessionRow>, String> {
    let sessions = sessions_state::v1::Client::remote(host.clone())
        .list_sessions()
        .await
        .map_err(|error| error.to_string())?;
    Ok(sessions
        .into_iter()
        .map(|session| SessionRow {
            id: session.id,
            name: session.name,
            client_count: session.client_count,
        })
        .collect())
}

async fn read_contexts(
    host: &bmux_plugin_sdk::PluginHostServices,
) -> Result<Vec<ContextRow>, String> {
    let contexts = contexts_state::v1::Client::remote(host.clone())
        .list_contexts()
        .await
        .map_err(|error| error.to_string())?;
    Ok(contexts
        .into_iter()
        .map(|context| ContextRow {
            id: context.id,
            name: context.name,
        })
        .collect())
}

async fn read_bindings(
    host: &bmux_plugin_sdk::PluginHostServices,
) -> Result<Vec<ContextSessionBinding>, String> {
    let bindings = contexts_bindings_v1::v1::Client::remote(host.clone())
        .list_session_bindings()
        .await
        .map_err(|error| error.to_string())?;
    Ok(bindings
        .into_iter()
        .map(|binding| ContextSessionBinding {
            context_id: binding.context_id,
            session_id: binding.session_id,
        })
        .collect())
}

// The one definition both bundling and generated dynamic packaging use:
// fresh default author state per created instance.
bmux_plugin_sdk::plugin!(ControlCatalogPlugin);

/// Bind one host's neutral mechanisms before creating instances. The portable
/// adapter must translate its host handles into these same mechanisms; it must
/// not select the legacy global registry.
///
/// # Panics
/// Panics if the embedded plugin declaration is rejected.
pub fn plugin_definition_with_host(
    events: Arc<EventBus>,
) -> bmux_plugin_sdk::definition::PluginDefinition {
    bmux_plugin_sdk::author::definition::<ControlCatalogPlugin>(
        crate::declaration::PLUGIN_MANIFEST,
        crate::declaration::SERVICE_CONTRACTS,
        move |_| Ok(ControlCatalogPlugin::with_host(Arc::clone(&events))),
    )
    .expect("embedded control catalog declaration must be valid")
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[switchy_async::test]
    async fn catalog_revisions_do_not_cross_hosts() {
        let first = ControlCatalogPlugin::with_host(Arc::new(EventBus::new()));
        let second = ControlCatalogPlugin::with_host(Arc::new(EventBus::new()));
        first.catalog.bump(vec![CatalogScope::Sessions], false);
        assert_eq!(first.build_snapshot(None, None).await.unwrap().revision, 2);
        assert_eq!(second.build_snapshot(None, None).await.unwrap().revision, 1);
    }

    #[test]
    fn subscriber_is_joined_before_reactivation() {
        let events = Arc::new(EventBus::new());
        events.register_channel::<SessionEvent>(sessions_events::EVENT_KIND);
        events.register_channel::<ContextEvent>(contexts_events::EVENT_KIND);
        events.register_channel::<ClientEvent>(clients_events::EVENT_KIND);
        let plugin = ControlCatalogPlugin::with_host(events);
        plugin.start_subscriber().unwrap();
        assert!(plugin.start_subscriber().is_err());
        plugin.stop_subscriber().unwrap();
        assert!(plugin.subscriber.lock().unwrap().is_none());
        plugin.start_subscriber().unwrap();
        plugin.stop_subscriber().unwrap();
    }

    #[switchy_async::test]
    async fn snapshot_provider_reports_revision_and_disconnects() {
        let plugin = ControlCatalogPlugin::with_host(Arc::new(EventBus::new()));
        let snapshot = plugin.snapshot(&Call::detached(), None).await.unwrap();
        assert_eq!(snapshot.revision, 1);
        assert_eq!(snapshot.sessions.len(), 0);
        plugin.catalog.disconnected.store(true, Ordering::Release);
        let error = plugin
            .snapshot(&Call::detached(), Some(1))
            .await
            .unwrap_err();
        assert!(error.message.contains("disconnected"), "{error:?}");
    }

    #[switchy_async::test]
    async fn disconnected_catalog_is_not_a_healthy_empty_snapshot() {
        let plugin = ControlCatalogPlugin::with_host(Arc::new(EventBus::new()));
        plugin.catalog.disconnected.store(true, Ordering::Release);
        assert!(plugin.build_snapshot(None, None).await.is_err());
    }

    #[test]
    fn missing_dependency_channel_fails_activation_without_a_task() {
        let plugin = ControlCatalogPlugin::with_host(Arc::new(EventBus::new()));
        assert!(plugin.start_subscriber().is_err());
        assert!(plugin.subscriber.lock().unwrap().is_none());
    }
}

#[cfg(test)]
mod canonical_metadata_tests {
    #[test]
    fn embedded_manifest_matches_definition_metadata() {
        let definition = super::plugin_definition();
        definition
            .validate()
            .expect("canonical embedded identity must validate");
    }
}
