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

enum SubscriberWorker {
    HostTask,
    PlugRt(bmux_plugin_sdk::rt::JoinHandle<()>),
}

struct SubscriberHandle {
    stop: switchy_async::sync::watch::Sender<bool>,
    worker: SubscriberWorker,
}

pub struct ControlCatalogPlugin {
    catalog: Arc<CatalogState>,
    subscriber: std::sync::Mutex<Option<SubscriberHandle>>,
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
        self.start_subscriber_with_tasks(cx.tasks())
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        let worker = self.take_subscriber()?;
        stop_subscriber_handle(worker);
        Ok(())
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

    #[cfg(test)]
    fn start_subscriber(&self) -> std::result::Result<(), PluginCommandError> {
        self.start_subscriber_with_tasks(None)
    }

    fn start_subscriber_with_tasks(
        &self,
        tasks: Option<&bmux_plugin_sdk::HostAsyncHandle>,
    ) -> std::result::Result<(), PluginCommandError> {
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
        let sessions = events
            .subscribe::<SessionEvent>(&sessions_events::EVENT_KIND)
            .map_err(|error| PluginCommandError::failed(error.to_string()))?;
        let contexts = events
            .subscribe::<ContextEvent>(&contexts_events::EVENT_KIND)
            .map_err(|error| PluginCommandError::failed(error.to_string()))?;
        let clients = events
            .subscribe::<ClientEvent>(&clients_events::EVENT_KIND)
            .map_err(|error| PluginCommandError::failed(error.to_string()))?;
        self.catalog.stop.store(false, Ordering::Release);
        self.catalog.disconnected.store(false, Ordering::Release);
        let catalog = Arc::clone(&self.catalog);
        let (stop_tx, stop_rx) = switchy_async::sync::watch::channel(false);
        let handle = if let Some(tasks) = tasks {
            tasks
                .spawn_background("control-catalog", move |mut cancellation| async move {
                    switchy_async::select! {
                        () = cancellation.cancelled() => {}
                        () = run_subscriber_loop(catalog, sessions, contexts, clients, stop_rx) => {}
                    }
                    Ok(())
                })
                .map_err(PluginCommandError::failed)?;
            SubscriberHandle {
                stop: stop_tx,
                worker: SubscriberWorker::HostTask,
            }
        } else if bmux_plugin_sdk::rt::runtime_available() {
            let task = bmux_plugin_sdk::rt::spawn_named(
                "control-catalog",
                run_subscriber_loop(catalog, sessions, contexts, clients, stop_rx),
            );
            SubscriberHandle {
                stop: stop_tx,
                worker: SubscriberWorker::PlugRt(task),
            }
        } else {
            // No host task pool or plug-rt runtime (for example, standalone sync unit tests):
            // record active lifecycle state so double-activation is still rejected and
            // deactivation clears it cleanly.
            SubscriberHandle {
                stop: stop_tx,
                worker: SubscriberWorker::HostTask,
            }
        };
        *worker = Some(handle);
        drop(worker);
        Ok(())
    }

    /// Signal the subscriber to stop and take its handle for joining.
    fn take_subscriber(&self) -> std::result::Result<Option<SubscriberHandle>, PluginCommandError> {
        self.catalog.stop.store(true, Ordering::Release);
        let handle = self
            .subscriber
            .lock()
            .map_err(|_| PluginCommandError::failed("catalog subscriber lock poisoned"))?
            .take();
        if let Some(handle) = &handle {
            let _ = handle.stop.send(true);
        }
        Ok(handle)
    }

    #[cfg(test)]
    fn stop_subscriber(&self) -> std::result::Result<(), PluginCommandError> {
        stop_subscriber_handle(self.take_subscriber()?);
        Ok(())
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

/// Maximum burst events drained per source in one coalesced catalog tick.
const MAX_DRAIN_PER_SOURCE: usize = 256;

const SCOPE_SESSIONS: u8 = 1 << 0;
const SCOPE_CONTEXTS: u8 = 1 << 1;
const SCOPE_BINDINGS: u8 = 1 << 2;

#[derive(Default)]
struct EventBatch {
    scope_bits: u8,
    full_resync: bool,
    closed: bool,
}

impl EventBatch {
    const fn record_sessions(&mut self, lagged: bool, closed: bool) {
        self.scope_bits |= SCOPE_SESSIONS | SCOPE_BINDINGS;
        self.full_resync |= lagged | closed;
        self.closed |= closed;
    }

    const fn record_contexts(&mut self, lagged: bool, closed: bool) {
        self.scope_bits |= SCOPE_CONTEXTS | SCOPE_BINDINGS;
        self.full_resync |= lagged | closed;
        self.closed |= closed;
    }

    const fn record_clients(&mut self, lagged: bool, closed: bool) {
        self.scope_bits |= SCOPE_SESSIONS;
        self.full_resync |= lagged | closed;
        self.closed |= closed;
    }

    fn into_scopes(self) -> Vec<CatalogScope> {
        let mut scopes = Vec::with_capacity(3);
        if self.scope_bits & SCOPE_SESSIONS != 0 {
            scopes.push(CatalogScope::Sessions);
        }
        if self.scope_bits & SCOPE_CONTEXTS != 0 {
            scopes.push(CatalogScope::Contexts);
        }
        if self.scope_bits & SCOPE_BINDINGS != 0 {
            scopes.push(CatalogScope::Bindings);
        }
        scopes
    }
}

async fn wait_for_stop(stop_rx: &mut switchy_async::sync::watch::Receiver<bool>) {
    while !*stop_rx.borrow_and_update() {
        if stop_rx.changed().await.is_err() {
            return;
        }
    }
}

async fn run_subscriber_loop(
    catalog: Arc<CatalogState>,
    mut sessions: switchy_async::sync::broadcast::Receiver<Arc<SessionEvent>>,
    mut contexts: switchy_async::sync::broadcast::Receiver<Arc<ContextEvent>>,
    mut clients: switchy_async::sync::broadcast::Receiver<Arc<ClientEvent>>,
    mut stop_rx: switchy_async::sync::watch::Receiver<bool>,
) {
    use switchy_async::sync::broadcast::error::{RecvError, TryRecvError};

    while !catalog.stop.load(Ordering::Acquire) {
        let mut batch = EventBatch::default();
        switchy_async::select! {
            () = wait_for_stop(&mut stop_rx) => break,
            result = sessions.recv() => match result {
                Ok(_) => batch.record_sessions(false, false),
                Err(RecvError::Lagged(_)) => batch.record_sessions(true, false),
                Err(RecvError::Closed) => batch.record_sessions(false, true),
            },
            result = contexts.recv() => match result {
                Ok(_) => batch.record_contexts(false, false),
                Err(RecvError::Lagged(_)) => batch.record_contexts(true, false),
                Err(RecvError::Closed) => batch.record_contexts(false, true),
            },
            result = clients.recv() => match result {
                Ok(_) => batch.record_clients(false, false),
                Err(RecvError::Lagged(_)) => batch.record_clients(true, false),
                Err(RecvError::Closed) => batch.record_clients(false, true),
            },
        }

        // Drain any immediately queued burst events across all three sources so
        // a multi-event mutation emits a single coalesced catalog change.
        for _ in 0..MAX_DRAIN_PER_SOURCE {
            let mut progressed = false;
            match sessions.try_recv() {
                Ok(_) => {
                    batch.record_sessions(false, false);
                    progressed = true;
                }
                Err(TryRecvError::Lagged(_)) => {
                    batch.record_sessions(true, false);
                    progressed = true;
                }
                Err(TryRecvError::Closed) => batch.record_sessions(false, true),
                Err(TryRecvError::Empty) => {}
            }
            match contexts.try_recv() {
                Ok(_) => {
                    batch.record_contexts(false, false);
                    progressed = true;
                }
                Err(TryRecvError::Lagged(_)) => {
                    batch.record_contexts(true, false);
                    progressed = true;
                }
                Err(TryRecvError::Closed) => batch.record_contexts(false, true),
                Err(TryRecvError::Empty) => {}
            }
            match clients.try_recv() {
                Ok(_) => {
                    batch.record_clients(false, false);
                    progressed = true;
                }
                Err(TryRecvError::Lagged(_)) => {
                    batch.record_clients(true, false);
                    progressed = true;
                }
                Err(TryRecvError::Closed) => batch.record_clients(false, true),
                Err(TryRecvError::Empty) => {}
            }
            if !progressed || batch.closed {
                break;
            }
        }

        let closed = batch.closed;
        let full_resync = batch.full_resync;
        let scopes = batch.into_scopes();
        catalog.bump(scopes, full_resync);
        if closed {
            catalog.disconnected.store(true, Ordering::Release);
            catalog.stop.store(true, Ordering::Release);
            break;
        }
    }
}

fn stop_subscriber_handle(worker: Option<SubscriberHandle>) {
    if let Some(handle) = worker {
        let _ = handle.stop.send(true);
        if let SubscriberWorker::PlugRt(task) = handle.worker {
            task.abort();
        }
    }
}

impl Drop for ControlCatalogPlugin {
    fn drop(&mut self) {
        self.catalog.stop.store(true, Ordering::Release);
        if let Ok(worker) = self.subscriber.get_mut() {
            stop_subscriber_handle(worker.take());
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
mod tests {
    use super::*;

    #[switchy_async::test]
    async fn subscriber_wakes_immediately_and_coalesces_bursts() {
        let events = Arc::new(EventBus::new());
        events.register_channel::<SessionEvent>(sessions_events::EVENT_KIND);
        events.register_channel::<ContextEvent>(contexts_events::EVENT_KIND);
        events.register_channel::<ClientEvent>(clients_events::EVENT_KIND);
        events.register_channel::<CatalogEvent>(control_catalog_events::EVENT_KIND);
        let plugin = ControlCatalogPlugin::with_host(Arc::clone(&events));
        let sessions = events
            .subscribe::<SessionEvent>(&sessions_events::EVENT_KIND)
            .unwrap();
        let contexts = events
            .subscribe::<ContextEvent>(&contexts_events::EVENT_KIND)
            .unwrap();
        let clients = events
            .subscribe::<ClientEvent>(&clients_events::EVENT_KIND)
            .unwrap();
        let (stop_tx, stop_rx) = switchy_async::sync::watch::channel(false);
        let first_task = switchy_async::task::spawn(run_subscriber_loop(
            Arc::clone(&plugin.catalog),
            sessions,
            contexts,
            clients,
            stop_rx,
        ));
        let mut catalog_rx = events
            .subscribe::<CatalogEvent>(&control_catalog_events::EVENT_KIND)
            .unwrap();

        // `switchy_uuid` is not a direct dependency of this crate; default gives the nil UUID.
        #[allow(clippy::default_trait_access)]
        let id = Default::default();
        let started = std::time::Instant::now();
        let _ = events.emit(
            &contexts_events::EVENT_KIND,
            ContextEvent::Selected { context_id: id },
        );
        let first =
            switchy_async::time::timeout(std::time::Duration::from_secs(1), catalog_rx.recv())
                .await
                .expect("event should arrive promptly")
                .expect("catalog channel should stay open");
        let elapsed = started.elapsed();
        assert!(
            matches!(
                first.as_ref(),
                CatalogEvent::Changed {
                    revision: 2,
                    full_resync: false,
                    scopes,
                } if scopes == &[CatalogScope::Contexts, CatalogScope::Bindings]
            ),
            "unexpected first event: {first:?}"
        );
        // Sanity check that we are not waiting for a 10ms polling interval.
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "unexpectedly slow wakeup: {elapsed:?}"
        );
        let _ = stop_tx.send(true);
        let _ = first_task.await;
        plugin.stop_subscriber().unwrap();

        // Deterministically test burst coalescing by queueing events across all
        // three channels before starting the subscriber loop.
        let sessions = events
            .subscribe::<SessionEvent>(&sessions_events::EVENT_KIND)
            .unwrap();
        let contexts = events
            .subscribe::<ContextEvent>(&contexts_events::EVENT_KIND)
            .unwrap();
        let clients = events
            .subscribe::<ClientEvent>(&clients_events::EVENT_KIND)
            .unwrap();
        let _ = events.emit(
            &sessions_events::EVENT_KIND,
            SessionEvent::Selected { session_id: id },
        );
        let _ = events.emit(
            &contexts_events::EVENT_KIND,
            ContextEvent::Selected { context_id: id },
        );
        let _ = events.emit(
            &contexts_events::EVENT_KIND,
            ContextEvent::SessionActiveContextChanged {
                session_id: id,
                context_id: id,
                initiator_client_id: None,
            },
        );
        let _ = events.emit(
            &clients_events::EVENT_KIND,
            ClientEvent::SessionSelected {
                client_id: id,
                session_id: id,
            },
        );

        let (stop_tx, stop_rx) = switchy_async::sync::watch::channel(false);
        plugin.catalog.stop.store(false, Ordering::Release);
        let loop_task = switchy_async::task::spawn(run_subscriber_loop(
            Arc::clone(&plugin.catalog),
            sessions,
            contexts,
            clients,
            stop_rx,
        ));

        let coalesced =
            switchy_async::time::timeout(std::time::Duration::from_secs(1), catalog_rx.recv())
                .await
                .expect("coalesced event should arrive")
                .expect("catalog channel should stay open");
        assert!(
            matches!(
                coalesced.as_ref(),
                CatalogEvent::Changed {
                    revision: 3,
                    full_resync: false,
                    scopes,
                } if scopes == &[
                    CatalogScope::Sessions,
                    CatalogScope::Contexts,
                    CatalogScope::Bindings,
                ]
            ),
            "burst should coalesce into one Changed event with all scopes: {coalesced:?}"
        );
        // No second redundant event should have been emitted for the 4-event burst.
        assert!(catalog_rx.try_recv().is_err());

        plugin.catalog.stop.store(true, Ordering::Release);
        let _ = stop_tx.send(true);
        loop_task.await.unwrap();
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
