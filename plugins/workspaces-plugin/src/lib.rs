//! Named workspace metadata and switching.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_workspaces_plugin_api::export_schema,
            crate_path: ::bmux_workspaces_plugin_api,
        },
        imports: {
            snapshot: {
                schema: ::bmux_snapshot_plugin_api::export_schema,
                crate_path: ::bmux_snapshot_plugin_api,
            },
            host: {
                schema: ::bmux_plugin_sdk::export_host_schema,
                crate_path: ::bmux_plugin_sdk::host_points,
            },
        },
    }
}

mod sessions;
mod snapshot;

use bmux_clients_plugin_api::clients_state;
use bmux_contexts_plugin_api::{contexts_activation_v1, contexts_commands, contexts_state};
use bmux_plugin::EventBus;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::definition::{PluginFuture, PluginHostServices};
use bmux_plugin_sdk::host_points::extension_points::connections_v1 as connections;
use bmux_plugin_sdk::{
    EXIT_OK, HostServiceOwnedRequest, NativeCommandContext, PluginCommandError, ServiceKind,
    StorageGetRequest, StorageGetResponse, StorageKey, StorageSetRequest, TypedDispatchClient,
};
use bmux_snapshot_plugin_api::extension_points::participant_v1 as participant;
use bmux_tabs_plugin_api::tabs_placement_v1;
use bmux_workspaces_plugin_api::whole_sessions_commands_v1::SessionAck;
use bmux_workspaces_plugin_api::whole_sessions_list_v1;
use bmux_workspaces_plugin_api::whole_sessions_state_v1::{SessionSelector, SessionSummary};
use bmux_workspaces_plugin_api::workspaces_commands::{WorkspaceAck, WorkspaceCommandError};
use bmux_workspaces_plugin_api::workspaces_events::{self, WorkspaceEvent};
use bmux_workspaces_plugin_api::workspaces_state::{
    WorkspaceQueryError, WorkspaceSelector, WorkspaceSummary,
};
use declaration::provides::{
    whole_sessions_commands_v1::v1::WholeSessionsCommandsV1,
    whole_sessions_state_v1::v1::WholeSessionsStateV1,
    workspaces_activation_v1::v1::WorkspacesActivationV1,
    workspaces_commands::v1::WorkspacesCommands, workspaces_state::v1::WorkspacesState,
};
use serde::{Deserialize, Serialize};
use sessions::Session;
use std::collections::{BTreeMap, BTreeSet};
use switchy_thread::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicU64, Ordering},
};
use switchy_uuid::Uuid;

const DEFAULT_WORKSPACE_NAME: &str = "default";
const DEFAULT_WORKSPACE_ATTRIBUTE: &str = "default";
const SELECTED_CONTEXT_OUTCOME_KEY: &str = "bmux.contexts.selected_context_id";
const ACTIVE_BY_CLIENT_KEY: &str = "workspaces.active_by_client";
const PREVIOUS_BY_CLIENT_KEY: &str = "workspaces.previous_by_client";

const HISTORY_KEY: &str = "workspaces.navigation_history.v1";
const PRINCIPAL_HISTORY_KEY: &str = "workspaces.principal_navigation.v1";

/// How often closing a workspace looks again for tabs that joined it while
/// its tabs were moving out.
const MOVE_OUT_PASSES: usize = 8;

/// Debounce window for coalescing rapid workspace navigation history writes so
/// tab clicks and workspace switches never block on synchronous `fsync()`.
const HISTORY_PERSIST_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(300);

const STORAGE_CAPABILITY: &str = "bmux.storage";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NavigationHistory {
    version: u32,
    active_by_client: BTreeMap<Uuid, Uuid>,
    previous_by_client: BTreeMap<Uuid, Uuid>,
}

/// The workspace one viewer was last recorded in, and the one before.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Navigation {
    active: Uuid,
    previous: Option<Uuid>,
}

/// Where each principal last was. Client ids are new for every connection,
/// so this is what lets a new attachment return to its previous workspace.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrincipalHistory {
    version: u32,
    by_principal: BTreeMap<Uuid, Navigation>,
}

/// A connected client the host announced.
#[derive(Debug)]
struct Connection {
    principal: Uuid,
    /// Where its principal was when it connected. It only answers
    /// `last-workspace`, until the client has navigation of its own.
    inherited: Option<Navigation>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct WorkspaceRecord {
    id: Uuid,
    name: String,
    /// The one it belongs to. Left out for the main one, as catalogs of
    /// before there were several are.
    #[serde(default, skip_serializing_if = "Session::is_unsaid")]
    session: Session,
}

#[derive(Debug, Default)]
struct WorkspaceState {
    records: Vec<WorkspaceRecord>,
    active_by_client: BTreeMap<Uuid, Uuid>,
    previous_by_client: BTreeMap<Uuid, Uuid>,
    selected_context_by_client_workspace: BTreeMap<(Uuid, Uuid), Uuid>,
    navigation_by_principal: BTreeMap<Uuid, Navigation>,
    connections: BTreeMap<Uuid, Connection>,
    replacement: Option<Replacement>,
}

/// The workspace added to take the tabs of the only one while that closes.
/// Kept when the close fails, so the next try finishes the same one.
#[derive(Debug)]
struct Replacement {
    closing: Uuid,
    record: WorkspaceRecord,
}

/// The workspace that stands in where none is known: the default one or,
/// when that was closed, the first.
fn home_workspace(records: &[WorkspaceRecord]) -> Uuid {
    if records.iter().any(|record| record.id.is_nil()) {
        return Uuid::nil();
    }
    records.first().map_or_else(Uuid::nil, |record| record.id)
}

/// The first name `workspace-N` no workspace has. The default one is the first.
fn free_name(records: &[WorkspaceRecord]) -> String {
    let mut number = 2_usize;
    loop {
        let name = format!("workspace-{number}");
        if records.iter().all(|record| record.name != name) {
            return name;
        }
        number += 1;
    }
}

/// The workspace `context` belongs to. A tab whose workspace is gone (new
/// sessions name the default one, closed or not) belongs to
/// [`home_workspace`].
fn membership(records: &[WorkspaceRecord], context: &contexts_state::ContextSummary) -> Uuid {
    let id = context_workspace_id(context);
    if records.iter().any(|record| record.id == id) {
        id
    } else {
        home_workspace(records)
    }
}

impl WorkspaceState {
    #[cfg(test)]
    fn ensure_default(&mut self) {
        if self.records.is_empty() {
            self.records.push(default_workspace());
        }
    }

    fn resolve(&self, selector: &WorkspaceSelector) -> Option<&WorkspaceRecord> {
        selector
            .id
            .and_then(|id| self.records.iter().find(|workspace| workspace.id == id))
            .or_else(|| {
                selector
                    .name
                    .as_deref()
                    .and_then(|name| self.records.iter().find(|workspace| workspace.name == name))
            })
    }

    fn has_workspace(&self, workspace_id: Uuid) -> bool {
        self.records.iter().any(|record| record.id == workspace_id)
    }

    /// The workspace recorded for a client that has no selected tab.
    fn active_id(&self, client_id: Uuid) -> Uuid {
        self.active_by_client
            .get(&client_id)
            .copied()
            .filter(|id| self.has_workspace(*id))
            .unwrap_or_else(|| home_workspace(&self.records))
    }

    /// The workspace a client is in, for navigation: its selected tab's, as
    /// listing answers. A selection that cannot be resolved falls back to the
    /// recorded one, so navigation can always leave it.
    fn current_id(
        &self,
        client_id: Uuid,
        selection: Option<Uuid>,
        contexts: &[contexts_state::ContextSummary],
    ) -> Uuid {
        let history = self.active_id(client_id);
        effective_workspace(selection, contexts, &self.records, history).unwrap_or(history)
    }

    /// Record that a client goes from `current` to `workspace_id`; returns
    /// whether anything recorded changed. When it is there already, it comes
    /// from the one it was recorded in: its tab moved, or it followed someone.
    fn select(&mut self, client_id: Uuid, current: Uuid, workspace_id: Uuid) -> bool {
        if current == workspace_id && self.active_id(client_id) == workspace_id {
            return false;
        }
        let from = if current == workspace_id {
            self.active_by_client.get(&client_id).copied()
        } else {
            Some(current)
        };
        if let Some(from) = from.filter(|id| *id != workspace_id && self.has_workspace(*id)) {
            self.previous_by_client.insert(client_id, from);
        }
        self.active_by_client.insert(client_id, workspace_id);
        self.remember_for_principal(client_id);
        true
    }

    /// The navigation recorded for a client itself.
    fn navigation(&self, client_id: Uuid) -> Option<Navigation> {
        Some(Navigation {
            active: *self.active_by_client.get(&client_id)?,
            previous: self.previous_by_client.get(&client_id).copied(),
        })
    }

    fn inherited(&self, client_id: Uuid) -> Option<Navigation> {
        self.connections.get(&client_id)?.inherited
    }

    /// The workspace a client was in before `current`. One it was recorded in
    /// but left another way (its tab moved, it follows someone) counts.
    fn previous_id(&self, client_id: Uuid, current: Uuid) -> Option<Uuid> {
        let left = |navigation: Navigation| {
            [Some(navigation.active), navigation.previous]
                .into_iter()
                .flatten()
                .find(|id| *id != current && self.has_workspace(*id))
        };
        match self.navigation(client_id) {
            Some(own) if own.previous.is_some() => left(own),
            // Its own record starts here: its principal's says what came before.
            own => own
                .and_then(left)
                .or_else(|| self.inherited(client_id).and_then(left)),
        }
    }

    fn remember_for_principal(&mut self, client_id: Uuid) {
        let Some(mut navigation) = self.navigation(client_id) else {
            return;
        };
        navigation.previous = self.previous_id(client_id, navigation.active);
        if let Some(connection) = self.connections.get(&client_id) {
            self.navigation_by_principal
                .insert(connection.principal, navigation);
        }
    }

    fn connect(&mut self, client_id: Uuid, principal: Uuid) {
        let inherited = self.navigation_by_principal.get(&principal).copied();
        self.connections.insert(
            client_id,
            Connection {
                principal,
                inherited,
            },
        );
    }

    /// Forget a client whose connection ended, after handing its navigation
    /// to its principal; returns whether anything recorded changed.
    fn disconnect(&mut self, client_id: Uuid) -> bool {
        self.remember_for_principal(client_id);
        self.connections.remove(&client_id);
        self.selected_context_by_client_workspace
            .retain(|(client, _), _| *client != client_id);
        let active = self.active_by_client.remove(&client_id);
        let previous = self.previous_by_client.remove(&client_id);
        active.is_some() || previous.is_some()
    }

    /// Forget every client that is not `connected`; returns whether there
    /// was one.
    fn retain_clients(&mut self, connected: &BTreeSet<Uuid>) -> bool {
        let before = self.active_by_client.len() + self.previous_by_client.len();
        self.active_by_client.retain(|id, _| connected.contains(id));
        self.previous_by_client
            .retain(|id, _| connected.contains(id));
        self.active_by_client.len() + self.previous_by_client.len() != before
    }

    /// The workspaces here, then the `saved` ones that are not: a restore into
    /// a running server changes none of those that are.
    fn with_saved(&self, saved: Vec<WorkspaceRecord>) -> Vec<WorkspaceRecord> {
        let mut records = self.records.clone();
        for mut record in saved {
            if records.iter().any(|here| here.id == record.id) {
                continue;
            }
            // Its name may have been given to another since.
            let name = record.name.clone();
            let mut number = 2_usize;
            while records.iter().any(|here| here.name == record.name) {
                record.name = format!("{name}-{number}");
                number += 1;
            }
            records.push(record);
        }
        records
    }

    /// Publish `records`, which no longer hold `workspace_id`, and point
    /// everything that named it to `fallback_id`.
    fn remove(&mut self, workspace_id: Uuid, fallback_id: Uuid, records: Vec<WorkspaceRecord>) {
        self.records = records;
        self.replacement = None;
        self.selected_context_by_client_workspace
            .retain(|(_, workspace), _| *workspace != workspace_id);
        let inherited = self
            .connections
            .values_mut()
            .filter_map(|connection| connection.inherited.as_mut());
        let navigation = self
            .navigation_by_principal
            .values_mut()
            .chain(inherited)
            .flat_map(|navigation| {
                std::iter::once(&mut navigation.active).chain(navigation.previous.as_mut())
            });
        for id in self
            .active_by_client
            .values_mut()
            .chain(self.previous_by_client.values_mut())
            .chain(navigation)
        {
            if *id == workspace_id {
                *id = fallback_id;
            }
        }
    }

    fn navigation_history(&self) -> NavigationHistory {
        NavigationHistory {
            version: 1,
            active_by_client: self.active_by_client.clone(),
            previous_by_client: self.previous_by_client.clone(),
        }
    }

    fn principal_history(&self) -> PrincipalHistory {
        PrincipalHistory {
            version: 1,
            by_principal: self.navigation_by_principal.clone(),
        }
    }
}

/// The workspace state one activation installed.
#[derive(Default)]
struct StateSlot(RwLock<Option<Arc<RwLock<WorkspaceState>>>>);

impl StateSlot {
    fn install(&self, state: &Arc<RwLock<WorkspaceState>>) {
        if let Ok(mut slot) = self.0.write() {
            *slot = Some(Arc::clone(state));
        }
    }

    fn get(&self) -> Option<Arc<RwLock<WorkspaceState>>> {
        self.0.read().ok().and_then(|slot| slot.clone())
    }
}

/// Coordinates debounced/coalesced background persistence of workspace
/// navigation history so tab clicks and workspace switches never block on
/// synchronous storage `fsync()` calls while still flushing cleanly on
/// deactivation.
#[derive(Default)]
struct HistoryPersistence {
    /// Monotonically incremented after every in-memory navigation history change.
    dirty_gen: AtomicU64,
    /// Highest generation durably written to `bmux.storage`.
    persisted_gen: AtomicU64,
    /// Wakes the background persistence writer.
    notify: switchy_async::sync::Notify,
    /// Serializes history writes so an older snapshot never overwrites a newer one.
    writes: switchy_async::sync::Mutex<()>,
}

impl HistoryPersistence {
    fn mark_dirty(&self) -> u64 {
        let generation = self
            .dirty_gen
            .fetch_add(1, Ordering::Release)
            .saturating_add(1);
        self.notify.notify_one();
        generation
    }

    fn is_dirty(&self) -> bool {
        self.dirty_gen.load(Ordering::Acquire) > self.persisted_gen.load(Ordering::Acquire)
    }

    async fn flush_if_dirty(
        &self,
        state: &RwLock<WorkspaceState>,
        host: &impl Host,
    ) -> Result<bool, WorkspaceCommandError> {
        let _guard = self.writes.lock().await;
        // Load the dirty generation BEFORE reading `state` so any mutation that
        // lands after we snapshot `state` advances `dirty_gen` beyond
        // `target_gen` and triggers another flush.
        let target_gen = self.dirty_gen.load(Ordering::Acquire);
        if target_gen <= self.persisted_gen.load(Ordering::Acquire) {
            return Ok(false);
        }
        save_history(state, host).await?;
        self.persisted_gen.fetch_max(target_gen, Ordering::Release);
        Ok(true)
    }

    async fn save_immediately(
        &self,
        state: &RwLock<WorkspaceState>,
        host: &impl Host,
    ) -> Result<(), WorkspaceCommandError> {
        let _guard = self.writes.lock().await;
        let target_gen = self.dirty_gen.load(Ordering::Acquire);
        save_history(state, host).await?;
        self.persisted_gen.fetch_max(target_gen, Ordering::Release);
        Ok(())
    }
}

/// Save the navigation of the connected clients and of every principal.
async fn save_history(
    state: &RwLock<WorkspaceState>,
    host: &impl Host,
) -> Result<(), WorkspaceCommandError> {
    let (history, principals) = {
        let guard = state.read().map_err(|_| lock_poisoned())?;
        (guard.navigation_history(), guard.principal_history())
    };
    // Principals first: what a client that left did is theirs before the
    // client is forgotten.
    if !principals.by_principal.is_empty() {
        save_principal_history(host, &principals).await?;
    }
    save_navigation_history(host, &history).await
}

/// This activation's workspace event publisher. Without a host-supplied bus
/// (for example a dynamic artifact) events are dropped, never routed to a
/// process-wide bus.
#[derive(Clone)]
struct WorkspaceEvents {
    bus: Option<Arc<EventBus>>,
    /// This activation's workspace state; empty until activation.
    states: Arc<StateSlot>,
    /// Serializes catalog mutations whose persistence is awaited, so two
    /// concurrent writers never persist lists that each miss the other's
    /// change. State queries never take it (they stay re-entrant).
    writes: Arc<switchy_async::sync::Mutex<()>>,
    /// Debounced background persistence for navigation history.
    persistence: Arc<HistoryPersistence>,
    /// Of the last published session list.
    revision: Arc<Mutex<u64>>,
    /// Reports changes of the catalog, which a snapshot contains.
    snapshot_changes: Option<bmux_plugin::coalesced_report::CoalescedReport>,
}

impl Default for WorkspaceEvents {
    fn default() -> Self {
        Self::new(None, Arc::default())
    }
}

impl WorkspaceEvents {
    fn new(bus: Option<Arc<EventBus>>, states: Arc<StateSlot>) -> Self {
        Self {
            bus,
            states,
            writes: Arc::default(),
            persistence: Arc::default(),
            revision: Arc::default(),
            snapshot_changes: None,
        }
    }

    /// The stored catalog changed.
    fn catalog_changed(&self) {
        self.publish_sessions();
        if let Some(changes) = &self.snapshot_changes {
            changes.signal();
        }
    }

    /// Tell which workspaces go together now.
    fn publish_sessions(&self) {
        let Some(bus) = &self.bus else { return };
        // One publisher at a time: the last one tells what is so last.
        let Ok(mut revision) = self.revision.lock() else {
            return;
        };
        let Some(state) = self.states.get() else {
            return;
        };
        let Ok(records) = state.read().map(|state| state.records.clone()) else {
            return;
        };
        *revision += 1;
        let _ = bus.publish_state(
            &whole_sessions_list_v1::STATE_KIND,
            sessions::snapshot(&records, *revision),
        );
    }

    fn state(&self) -> Result<Arc<RwLock<WorkspaceState>>, String> {
        self.states
            .get()
            .ok_or_else(|| "workspace state is not active".to_string())
    }

    fn emit(&self, event: WorkspaceEvent) {
        if let Some(bus) = &self.bus {
            let _ = bus.emit(&workspaces_events::EVENT_KIND, event);
        }
    }
}

#[derive(Default)]
pub struct WorkspacesPlugin {
    events: RwLock<WorkspaceEvents>,
    /// The workspace catalog's snapshot participant.
    snapshot: bmux_snapshot_runtime::OwnParticipants,
}

impl WorkspacesPlugin {
    fn events(&self) -> WorkspaceEvents {
        self.events.read().map_or_default(|events| events.clone())
    }

    /// Run one hand-declared command on this instance with the command's own
    /// host services.
    async fn run_command(&self, cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
        let host = cx.require_host(&context.command)?.clone();
        run_command(&self.events(), &host, cx, context)
            .await
            .map_err(PluginCommandError::failed)?;
        Ok(EXIT_OK)
    }
}

fn slot_mut<T>(
    slot: &RwLock<T>,
) -> std::result::Result<switchy_thread::sync::RwLockWriteGuard<'_, T>, PluginCommandError> {
    slot.write()
        .map_err(|_| PluginCommandError::failed("plugin state lock poisoned"))
}

impl Plugin for WorkspacesPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn WorkspacesState>()
            .provide::<dyn WorkspacesCommands>()
            .provide::<dyn WorkspacesActivationV1>()
            .provide::<dyn WholeSessionsStateV1>()
            .provide::<dyn WholeSessionsCommandsV1>()
            .commands::<dyn declaration::Commands>()
            // The snapshot plugin saves and restores the workspace catalog
            // through its participant point, in either packaging mode.
            .extend::<participant::Point>()
            // A client's navigation starts from its principal's and goes
            // with its connection, in either packaging mode.
            .extend::<connections::Point>();
    }

    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        let context = cx.native_with_capabilities();
        let host = cx.host()?;
        let events = WorkspaceEvents {
            snapshot_changes: Some(bmux_snapshot_runtime::changes_report!(
                "workspaces-snapshot-changes",
                host.clone()
            )),
            ..WorkspaceEvents::new(bmux_plugin::activation_event_bus(&context), Arc::default())
        };
        *slot_mut(&self.events)? = events.clone();
        let records = load_or_create_catalog(&host).await?;
        let history = load_navigation_history(&host)
            .await
            .map_err(PluginCommandError::failed)?;
        let navigation_by_principal = load_principal_history(&host)
            .await
            .map_err(PluginCommandError::failed)?;
        let mut state = WorkspaceState {
            records,
            active_by_client: history.active_by_client,
            previous_by_client: history.previous_by_client,
            navigation_by_principal,
            ..WorkspaceState::default()
        };
        // Client ids are new for each connection: the file holds clients of
        // earlier ones, unless this plugin starts beside connected clients.
        let cleaned = state.retain_clients(&connected_clients(&host).await);
        let state = Arc::new(RwLock::new(state));
        if cleaned {
            events
                .persistence
                .save_immediately(&state, &host)
                .await
                .map_err(|error| PluginCommandError::failed(format!("{error:?}")))?;
        }
        self.snapshot.install(snapshot::participant(
            &context,
            Arc::clone(&state),
            Arc::clone(&events.writes),
        ))?;
        events.states.install(&state);
        if let Some(bus) = &events.bus {
            bus.register_channel::<WorkspaceEvent>(workspaces_events::EVENT_KIND);
            let records = state
                .read()
                .map_err(|_| PluginCommandError::failed("workspace state lock poisoned"))?
                .records
                .clone();
            bus.register_state_channel::<whole_sessions_list_v1::SessionListSnapshot>(
                whole_sessions_list_v1::STATE_KIND,
                sessions::snapshot(&records, 0),
            );
        }
        if let Some(tasks) = cx.tasks() {
            spawn_history_writer(
                tasks,
                state,
                Arc::clone(&events.persistence),
                host,
                HISTORY_PERSIST_DEBOUNCE,
            )?;
        }
        Ok(())
    }

    async fn deactivate(&self, cx: &mut Deactivation) -> author::Result<()> {
        let events = self.events();
        let Ok(state) = events.state() else {
            return Ok(());
        };
        let Some(host) = cx.native().host_service_port.clone() else {
            return Ok(());
        };
        // Best effort: a dynamic library's host services are closed by now,
        // and the last switches' history is not worth a failed teardown.
        if let Err(error) = events.persistence.flush_if_dirty(&state, &host).await {
            switchy_log::warn!(?error, "workspace navigation history not saved");
        }
        Ok(())
    }
}

// The behaviors are async by signature; each changes this plugin's own state
// and awaits nothing.
#[allow(clippy::unused_async_trait_impl)]
impl connections::Behavior for WorkspacesPlugin {
    async fn connected(&self, _cx: &Call, client: Uuid, principal: Uuid) -> author::Result<()> {
        let state = self.events().state().map_err(author::Error::failed)?;
        state
            .write()
            .map_err(|_| author::Error::failed("workspace state lock poisoned"))?
            .connect(client, principal);
        Ok(())
    }

    async fn disconnected(&self, _cx: &Call, client: Uuid) -> author::Result<()> {
        let events = self.events();
        let state = events.state().map_err(author::Error::failed)?;
        let changed = state
            .write()
            .map_err(|_| author::Error::failed("workspace state lock poisoned"))?
            .disconnect(client);
        if changed {
            events.persistence.mark_dirty();
        }
        Ok(())
    }

    async fn attached(&self, _cx: &Call, _client: Uuid) -> author::Result<bool> {
        Ok(false)
    }
}

fn spawn_history_writer(
    tasks: &bmux_plugin_sdk::HostAsyncHandle,
    state: Arc<RwLock<WorkspaceState>>,
    persistence: Arc<HistoryPersistence>,
    host: PluginHostServices,
    debounce: std::time::Duration,
) -> author::Result<()> {
    tasks
        .spawn_background(
            "workspaces-history-writer",
            move |mut cancellation| async move {
                switchy_async::select! {
                    () = cancellation.cancelled() => {}
                    () = run_history_writer_loop(state, persistence, host, debounce) => {}
                }
                Ok(())
            },
        )
        .map_err(author::Error::failed)
}

async fn run_history_writer_loop<H: Host>(
    state: Arc<RwLock<WorkspaceState>>,
    persistence: Arc<HistoryPersistence>,
    host: H,
    debounce: std::time::Duration,
) {
    loop {
        if !persistence.is_dirty() {
            persistence.notify.notified().await;
        }
        bmux_plugin_sdk::rt::time::sleep(debounce).await;
        if persistence.flush_if_dirty(&state, &host).await.is_err() {
            // Keep `dirty_gen > persisted_gen` so the next mutation or
            // deactivation retries without spinning tightly on storage errors.
            persistence.notify.notified().await;
        }
    }
}

bmux_snapshot_runtime::serve_own_participants!(WorkspacesPlugin, snapshot);

/// Every manifest command is hand-declared (raw argv); each dispatches on
/// its name exactly as one shared body.
macro_rules! workspace_commands {
    ($($name:ident),* $(,)?) => {
        impl declaration::Commands for WorkspacesPlugin {
            $(
                async fn $name(
                    &self,
                    cx: &Call,
                    context: NativeCommandContext,
                ) -> author::Result<i32> {
                    self.run_command(cx, &context).await
                }
            )*
        }
    };
}

workspace_commands!(
    activate_tab,
    new_workspace,
    list_workspaces,
    switch_workspace,
    rename_workspace,
    kill_workspace,
    move_tab_to_workspace,
    next_workspace,
    prev_workspace,
    last_workspace,
    new_session,
    list_sessions,
    switch_session,
    rename_session,
    kill_session,
);

impl WorkspacesState for WorkspacesPlugin {
    async fn list_workspaces(&self, cx: &Call) -> author::Result<Vec<WorkspaceSummary>> {
        let host = cx.require_host("list-workspaces")?.clone();
        list_workspaces(&self.events(), &host)
            .await
            .map_err(PluginCommandError::failed)
    }

    async fn get_workspace(
        &self,
        cx: &Call,
        selector: WorkspaceSelector,
    ) -> author::Result<Result<WorkspaceSummary, WorkspaceQueryError>> {
        let host = cx.require_host("get-workspace")?.clone();
        Ok(get_workspace(&self.events(), &host, &selector).await)
    }

    async fn current_workspace(&self, cx: &Call) -> author::Result<Option<WorkspaceSummary>> {
        let host = cx.require_host("current-workspace")?.clone();
        current_workspace(&self.events(), &host)
            .await
            .map_err(PluginCommandError::failed)
    }
}

type CommandResult = author::Result<Result<WorkspaceAck, WorkspaceCommandError>>;

impl WorkspacesCommands for WorkspacesPlugin {
    async fn new_workspace(&self, cx: &Call, name: Option<String>) -> CommandResult {
        let host = cx.require_host("new-workspace")?.clone();
        Ok(new_workspace(&self.events(), &host, name).await)
    }

    async fn rename_workspace(
        &self,
        cx: &Call,
        selector: WorkspaceSelector,
        name: String,
    ) -> CommandResult {
        let host = cx.require_host("rename-workspace")?.clone();
        Ok(rename_workspace(&self.events(), &host, &selector, name).await)
    }

    async fn kill_workspace(&self, cx: &Call, selector: WorkspaceSelector) -> CommandResult {
        let host = cx.require_host("kill-workspace")?.clone();
        Ok(kill_workspace(&self.events(), &host, &selector).await)
    }

    async fn switch_workspace(&self, cx: &Call, selector: WorkspaceSelector) -> CommandResult {
        let host = cx.require_host("switch-workspace")?.clone();
        Ok(switch_workspace(&self.events(), &host, &selector).await)
    }

    async fn next_workspace(&self, cx: &Call) -> CommandResult {
        let host = cx.require_host("next-workspace")?.clone();
        Ok(step_current_client(&self.events(), &host, Step::Next).await)
    }

    async fn prev_workspace(&self, cx: &Call) -> CommandResult {
        let host = cx.require_host("prev-workspace")?.clone();
        Ok(step_current_client(&self.events(), &host, Step::Previous).await)
    }

    async fn last_workspace(&self, cx: &Call) -> CommandResult {
        let host = cx.require_host("last-workspace")?.clone();
        Ok(step_current_client(&self.events(), &host, Step::Last).await)
    }

    async fn move_tab_to_workspace(
        &self,
        cx: &Call,
        context_id: Uuid,
        workspace: WorkspaceSelector,
    ) -> CommandResult {
        let host = cx.require_host("move-tab-to-workspace")?.clone();
        Ok(move_tab(&self.events(), &host, context_id, &workspace).await)
    }
}

impl WorkspacesActivationV1 for WorkspacesPlugin {
    async fn activate_tab(&self, cx: &Call, context_id: Uuid) -> CommandResult {
        let host = cx.require_host("activate-tab")?.clone();
        // A host-routed invocation names its client; a direct in-process
        // call has none and resolves the current client through the host.
        let client = if cx.invocation().is_some() {
            client_id(cx.caller_client_id())
        } else {
            client_id(resolve_client_id(&host).await)
        };
        Ok(match client {
            Ok(client) => activate_tab_for_client(&self.events(), &host, context_id, client).await,
            Err(error) => Err(error),
        })
    }
}

impl WholeSessionsStateV1 for WorkspacesPlugin {
    async fn list_sessions(
        &self,
        cx: &Call,
    ) -> author::Result<Result<Vec<SessionSummary>, WorkspaceQueryError>> {
        let host = cx.require_host("list-sessions")?.clone();
        Ok(sessions::list(&self.events(), &host).await)
    }
}

type SessionResult = author::Result<Result<SessionAck, WorkspaceCommandError>>;

impl WholeSessionsCommandsV1 for WorkspacesPlugin {
    async fn new_session(&self, cx: &Call, name: Option<String>) -> SessionResult {
        let host = cx.require_host("new-session")?.clone();
        Ok(sessions::create(&self.events(), &host, name).await)
    }

    async fn switch_session(&self, cx: &Call, selector: SessionSelector) -> SessionResult {
        let host = cx.require_host("switch-session")?.clone();
        Ok(sessions::switch(&self.events(), &host, &selector).await)
    }

    async fn rename_session(
        &self,
        cx: &Call,
        selector: SessionSelector,
        name: String,
    ) -> SessionResult {
        let host = cx.require_host("rename-session")?.clone();
        Ok(sessions::rename(&self.events(), &host, &selector, &name).await)
    }

    async fn kill_session(
        &self,
        cx: &Call,
        selector: SessionSelector,
        force_local: bool,
    ) -> SessionResult {
        let host = cx.require_host("kill-session")?.clone();
        Ok(sessions::kill(&self.events(), &host, &selector, force_local).await)
    }
}

/// Onward host calls a workspace operation makes: generated typed clients
/// over the transport, and the host's key-value storage.
trait Host: TypedDispatchClient + Clone + Sync + 'static {
    fn call_host(
        &self,
        request: HostServiceOwnedRequest,
    ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>>;
}

impl Host for PluginHostServices {
    fn call_host(
        &self,
        request: HostServiceOwnedRequest,
    ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        self.call_service_async(request)
    }
}

async fn storage_get(host: &impl Host, key: StorageKey) -> Result<Option<Vec<u8>>, String> {
    let payload = bmux_plugin_sdk::encode_service_message(&StorageGetRequest::new(key))
        .map_err(|error| error.to_string())?;
    let response = host
        .call_host(HostServiceOwnedRequest::new(
            STORAGE_CAPABILITY,
            ServiceKind::Query,
            "storage-query/v1",
            "get",
            payload,
        ))
        .await
        .map_err(|error| error.to_string())?;
    bmux_plugin_sdk::decode_service_message::<StorageGetResponse>(&response)
        .map(|response| response.value)
        .map_err(|error| error.to_string())
}

async fn storage_set(host: &impl Host, key: StorageKey, value: Vec<u8>) -> Result<(), String> {
    let payload = bmux_plugin_sdk::encode_service_message(&StorageSetRequest::new(key, value))
        .map_err(|error| error.to_string())?;
    let response = host
        .call_host(HostServiceOwnedRequest::new(
            STORAGE_CAPABILITY,
            ServiceKind::Command,
            "storage-command/v1",
            "set",
            payload,
        ))
        .await
        .map_err(|error| error.to_string())?;
    bmux_plugin_sdk::decode_service_message::<()>(&response).map_err(|error| error.to_string())
}

fn client_id(caller_client_id: Option<Uuid>) -> Result<Uuid, WorkspaceCommandError> {
    caller_client_id.ok_or_else(|| WorkspaceCommandError::Failed {
        reason: "workspace operation requires a caller client id".to_string(),
    })
}

fn validate_name(name: &str) -> Result<String, WorkspaceCommandError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(WorkspaceCommandError::InvalidName {
            reason: "name must not be empty".to_string(),
        });
    }
    Ok(trimmed.to_string())
}

fn workspace_attribute(id: Uuid) -> String {
    if id.is_nil() {
        DEFAULT_WORKSPACE_ATTRIBUTE.to_string()
    } else {
        id.to_string()
    }
}

fn context_workspace_id(context: &contexts_state::ContextSummary) -> Uuid {
    context
        .attributes
        .get("workspace")
        .filter(|value| value.as_str() != DEFAULT_WORKSPACE_ATTRIBUTE)
        .and_then(|value| Uuid::parse_str(value).ok())
        .unwrap_or_else(Uuid::nil)
}

fn lock_poisoned() -> WorkspaceCommandError {
    WorkspaceCommandError::Failed {
        reason: "workspace state lock poisoned".to_string(),
    }
}

async fn list_contexts(host: &impl Host) -> Result<Vec<contexts_state::ContextSummary>, String> {
    contexts_state::v1::Client::remote(host.clone())
        .list_contexts()
        .await
        .map_err(|error| format!("contexts-state/list-contexts failed: {error}"))
}

async fn create_workspace_context(
    host: &impl Host,
    workspace_id: Uuid,
    name: &str,
) -> Result<Uuid, WorkspaceCommandError> {
    contexts_commands::v1::Client::remote(host.clone())
        .create_context(
            Some(name.to_string()),
            std::collections::BTreeMap::from([(
                "workspace".to_string(),
                workspace_attribute(workspace_id),
            )]),
        )
        .await
        .map_err(|error| WorkspaceCommandError::Failed {
            reason: format!("contexts-commands/create-context failed: {error}"),
        })?
        .map(|ack| ack.id)
        .map_err(|error| WorkspaceCommandError::Failed {
            reason: format!("create-context failed: {error:?}"),
        })
}

async fn select_context(host: &impl Host, context_id: Uuid) -> Result<(), WorkspaceCommandError> {
    contexts_commands::v1::Client::remote(host.clone())
        .select_context(contexts_state::ContextSelector {
            id: Some(context_id),
            name: None,
        })
        .await
        .map_err(|error| WorkspaceCommandError::Failed {
            reason: format!("contexts-commands/select-context failed: {error}"),
        })?
        .map(|_| ())
        .map_err(|error| WorkspaceCommandError::Failed {
            reason: format!("select-context failed: {error:?}"),
        })
}

async fn set_context_workspace(
    host: &impl Host,
    context: &contexts_state::ContextSummary,
    workspace_id: Uuid,
) -> Result<(), WorkspaceCommandError> {
    tabs_placement_v1::v1::Client::remote(host.clone())
        .place_tab(context.id, workspace_id)
        .await
        .map_err(|error| WorkspaceCommandError::Failed {
            reason: format!("tab placement unavailable: {error}"),
        })?
        .map_err(|reason| WorkspaceCommandError::Failed { reason })
}

/// The workspace of the selected tab, or `history` without one.
fn effective_workspace(
    selection: Option<Uuid>,
    contexts: &[contexts_state::ContextSummary],
    records: &[WorkspaceRecord],
    history: Uuid,
) -> Result<Uuid, String> {
    selection.map_or(Ok(history), |id| {
        contexts
            .iter()
            .find(|context| context.id == id)
            .map(|context| membership(records, context))
            .ok_or_else(|| {
                "selected context is unavailable; workspace selection requires recovery".to_string()
            })
    })
}

/// The tab the calling client has selected: what every answer about its
/// current workspace starts from.
async fn selected_tab(host: &impl Host, caller_id: Uuid) -> Result<Option<Uuid>, String> {
    let summary = clients_state::v1::Client::remote(host.clone())
        .current_client()
        .await
        .map_err(|error| format!("reading authoritative client selection: {error}"))?
        .map_err(|error| format!("reading authoritative client selection: {error:?}"))?;
    if summary.id != caller_id {
        return Err("client selection identity mismatch".to_string());
    }
    Ok(summary.selected_context_id)
}

/// The clients connected now. None when the clients plugin cannot answer:
/// at a server's start nothing is connected yet.
async fn connected_clients(host: &impl Host) -> BTreeSet<Uuid> {
    clients_state::v1::Client::remote(host.clone())
        .list_clients()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|client| client.id)
        .collect()
}

async fn list_workspaces(
    events: &WorkspaceEvents,
    host: &impl Host,
) -> Result<Vec<WorkspaceSummary>, String> {
    list_workspaces_for_client(events, host, resolve_client_id(host).await).await
}

async fn resolve_client_id(host: &impl Host) -> Option<Uuid> {
    clients_state::v1::Client::remote(host.clone())
        .current_client()
        .await
        .ok()
        .and_then(Result::ok)
        .map(|summary| summary.id)
}

/// Reads take the state lock only in a short block with no outbound call,
/// so tabs/contexts may query back (`@reentrant`) while a command runs.
async fn list_workspaces_for_client(
    events: &WorkspaceEvents,
    host: &impl Host,
    caller_client_id: Option<Uuid>,
) -> Result<Vec<WorkspaceSummary>, String> {
    let contexts = list_contexts(host).await?;
    let state = events.state()?;
    let (records, history) = {
        let guard = state
            .read()
            .map_err(|_| "workspace state lock poisoned".to_string())?;
        (
            guard.records.clone(),
            caller_client_id
                .map_or_else(|| home_workspace(&guard.records), |id| guard.active_id(id)),
        )
    };
    let selection = match caller_client_id {
        Some(id) => selected_tab(host, id).await?,
        None => None,
    };
    let active = effective_workspace(selection, &contexts, &records, history)?;
    Ok(records
        .iter()
        .map(|workspace| WorkspaceSummary {
            id: workspace.id,
            name: workspace.name.clone(),
            tab_ids: contexts
                .iter()
                .filter(|context| membership(&records, context) == workspace.id)
                .map(|context| context.id)
                .collect(),
            active: workspace.id == active,
        })
        .collect())
}

async fn get_workspace(
    events: &WorkspaceEvents,
    host: &impl Host,
    selector: &WorkspaceSelector,
) -> Result<WorkspaceSummary, WorkspaceQueryError> {
    list_workspaces(events, host)
        .await
        .map_err(|reason| WorkspaceQueryError::InvalidSelector { reason })?
        .into_iter()
        .find(|workspace| {
            selector.id == Some(workspace.id)
                || selector.name.as_deref() == Some(workspace.name.as_str())
        })
        .ok_or(WorkspaceQueryError::NotFound)
}

async fn current_workspace(
    events: &WorkspaceEvents,
    host: &impl Host,
) -> Result<Option<WorkspaceSummary>, String> {
    Ok(list_workspaces(events, host)
        .await?
        .into_iter()
        .find(|workspace| workspace.active))
}

async fn new_workspace(
    events: &WorkspaceEvents,
    host: &impl Host,
    name: Option<String>,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    let client_id = client_id(resolve_client_id(host).await)?;
    new_workspace_for_client(events, host, name, client_id).await
}

async fn new_workspace_for_client(
    events: &WorkspaceEvents,
    host: &impl Host,
    name: Option<String>,
    client_id: Uuid,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    let state = events
        .state()
        .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
    let contexts = list_contexts(host).await.unwrap_or_default();
    let selection = selected_tab(host, client_id).await.ok().flatten();
    let record = {
        let _writes = events.writes.lock().await;
        let name = match name {
            Some(name) => validate_name(&name)?,
            None => free_name(&state.read().map_err(|_| lock_poisoned())?.records),
        };
        // It joins the session its client is in.
        let session = {
            let guard = state.read().map_err(|_| lock_poisoned())?;
            sessions::of(
                &guard.records,
                guard.current_id(client_id, selection, &contexts),
            )
        };
        let record = WorkspaceRecord {
            id: Uuid::new_v4(),
            name,
            session,
        };
        persist_new_workspace(host, &state, record.clone()).await?;
        events.catalog_changed();
        record
    };
    events.emit(WorkspaceEvent::Created {
        workspace_id: record.id,
        name: record.name,
    });
    switch_workspace_for_client(
        events,
        host,
        &WorkspaceSelector {
            id: Some(record.id),
            name: None,
        },
        client_id,
    )
    .await
}

async fn rename_workspace(
    events: &WorkspaceEvents,
    host: &impl Host,
    selector: &WorkspaceSelector,
    name: String,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    let state = events
        .state()
        .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
    let (id, name) = {
        // A close saves the catalog late: without this lock either write
        // could undo the other.
        let _writes = events.writes.lock().await;
        let (id, mut proposed) = {
            let guard = state.read().map_err(|_| lock_poisoned())?;
            let id = guard
                .resolve(selector)
                .map(|record| record.id)
                .ok_or(WorkspaceCommandError::NotFound)?;
            (id, guard.records.clone())
        };
        let name = validate_name(&name)?;
        for record in proposed.iter_mut().filter(|record| record.id == id) {
            record.name.clone_from(&name);
        }
        save_catalog(host, &proposed).await?;
        state.write().map_err(|_| lock_poisoned())?.records = proposed;
        (id, name)
    };
    events.catalog_changed();
    events.emit(WorkspaceEvent::Renamed {
        workspace_id: id,
        name,
    });
    Ok(WorkspaceAck {
        id,
        selected_context_id: None,
    })
}

/// Close a workspace: its tabs move to another one first, then its record
/// goes and the catalog is saved. Until that save it stays a complete
/// workspace, so a failure on the way leaves one that can be closed again.
async fn kill_workspace(
    events: &WorkspaceEvents,
    host: &impl Host,
    selector: &WorkspaceSelector,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    let state = events
        .state()
        .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
    let (id, renamed) = {
        // Tabs calls back only for reads, which never take this lock.
        let _writes = events.writes.lock().await;
        let (id, other, others) = {
            let guard = state.read().map_err(|_| lock_poisoned())?;
            let id = guard
                .resolve(selector)
                .map(|record| record.id)
                .ok_or(WorkspaceCommandError::NotFound)?;
            let session = sessions::of(&guard.records, id).id;
            // Its tabs stay in its session.
            let (own, others): (Vec<_>, Vec<_>) = guard
                .records
                .iter()
                .filter(|record| record.id != id)
                .partition(|record| record.session.id == session);
            let other = own.first().map(|record| record.id);
            let others = others.first().map(|record| record.id);
            drop(guard);
            (id, other, others)
        };
        // A session without a tab ends with its last workspace.
        let ends = others.filter(|_| other.is_none());
        let ends = match ends {
            Some(others) => {
                let contexts = list_contexts(host)
                    .await
                    .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
                sessions::is_empty(&contexts, id).then_some(others)
            }
            None => None,
        };
        let fallback_id = match other.or(ends) {
            Some(other) => other,
            None => add_replacement(events, host, &state, id).await?,
        };
        let mut proposed = state.read().map_err(|_| lock_poisoned())?.records.clone();
        move_tabs(host, fallback_id, |context| {
            membership(&proposed, context) == id
        })
        .await?;
        proposed.retain(|record| record.id != id);
        let renamed = {
            let guard = state.read().map_err(|_| lock_poisoned())?;
            name_replacement(guard.replacement.as_ref(), id, &mut proposed)
        };
        save_catalog(host, &proposed).await?;
        state
            .write()
            .map_err(|_| lock_poisoned())?
            .remove(id, fallback_id, proposed);
        // A tab that joined after the last look names a workspace that is
        // gone now. Nothing new can join that.
        if let Err(error) = move_tabs(host, fallback_id, |context| {
            context_workspace_id(context) == id
        })
        .await
        {
            // The tabs plugin places what is left when it next publishes.
            switchy_log::warn!(?error, "tabs left in a closed workspace");
        }
        (id, renamed)
    };
    // The workspace is gone. History that fails to save stays dirty, and the
    // background writer or deactivation saves it.
    events.persistence.mark_dirty();
    let _ = events.persistence.save_immediately(&state, host).await;
    events.catalog_changed();
    events.emit(WorkspaceEvent::Removed { workspace_id: id });
    if let Some(record) = renamed {
        events.emit(WorkspaceEvent::Renamed {
            workspace_id: record.id,
            name: record.name,
        });
    }
    Ok(WorkspaceAck {
        id,
        selected_context_id: None,
    })
}

/// Add the workspace that takes the tabs of `closing`, the only one, while
/// that closes. Both exist until then and a snapshot takes no name twice, so
/// it only gets the default name once the other is gone
/// ([`name_replacement`]). The caller holds the writer lock.
async fn add_replacement(
    events: &WorkspaceEvents,
    host: &impl Host,
    state: &RwLock<WorkspaceState>,
    closing: Uuid,
) -> Result<Uuid, WorkspaceCommandError> {
    let name = {
        let guard = state.read().map_err(|_| lock_poisoned())?;
        let mut names = guard.records.iter().map(|record| &record.name);
        if names.any(|name| name == DEFAULT_WORKSPACE_NAME) {
            free_name(&guard.records)
        } else {
            DEFAULT_WORKSPACE_NAME.to_string()
        }
    };
    let session = sessions::of(&state.read().map_err(|_| lock_poisoned())?.records, closing);
    let record = WorkspaceRecord {
        id: Uuid::new_v4(),
        name,
        session,
    };
    persist_new_workspace(host, state, record.clone()).await?;
    events.catalog_changed();
    state.write().map_err(|_| lock_poisoned())?.replacement = Some(Replacement {
        closing,
        record: record.clone(),
    });
    let id = record.id;
    events.emit(WorkspaceEvent::Created {
        workspace_id: id,
        name: record.name,
    });
    Ok(id)
}

/// Give the replacement the default name when it is all that is left once
/// `closed` is gone, unless someone renamed it; returns it when that changed
/// its name.
fn name_replacement(
    replacement: Option<&Replacement>,
    closed: Uuid,
    left: &mut [WorkspaceRecord],
) -> Option<WorkspaceRecord> {
    let replacement = replacement.filter(|replacement| replacement.closing == closed)?;
    let [record] = left else {
        return None;
    };
    if *record != replacement.record || record.name == DEFAULT_WORKSPACE_NAME {
        return None;
    }
    DEFAULT_WORKSPACE_NAME.clone_into(&mut record.name);
    Some(record.clone())
}

/// Move every tab that is `leaving` to `fallback_id`, those that come to be
/// meanwhile included. A tab closed meanwhile needs no move.
async fn move_tabs(
    host: &impl Host,
    fallback_id: Uuid,
    leaving: impl Fn(&contexts_state::ContextSummary) -> bool,
) -> Result<(), WorkspaceCommandError> {
    let mut failure = None;
    for _ in 0..MOVE_OUT_PASSES {
        let mut tabs = list_contexts(host)
            .await
            .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
        tabs.retain(&leaving);
        if tabs.is_empty() {
            return Ok(());
        }
        // A tab that failed to move and is still here stops the close.
        if let Some((tab, error)) = failure.take()
            && tabs.iter().any(|context| context.id == tab)
        {
            return Err(error);
        }
        for context in &tabs {
            if let Err(error) = set_context_workspace(host, context, fallback_id).await {
                failure = Some((context.id, error));
                break;
            }
        }
    }
    Err(WorkspaceCommandError::Failed {
        reason: "tabs keep joining the workspace while it closes; try again".to_string(),
    })
}

async fn switch_workspace(
    events: &WorkspaceEvents,
    host: &impl Host,
    selector: &WorkspaceSelector,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    let client_id = client_id(resolve_client_id(host).await)?;
    switch_workspace_for_client(events, host, selector, client_id).await
}

fn most_recent_context_in_workspace(
    contexts: &[contexts_state::ContextSummary],
    records: &[WorkspaceRecord],
    workspace_id: Uuid,
) -> Option<Uuid> {
    contexts
        .iter()
        .find(|context| membership(records, context) == workspace_id)
        .map(|context| context.id)
}

async fn activate_tab_for_client(
    events: &WorkspaceEvents,
    host: &impl Host,
    context_id: Uuid,
    client_id: Uuid,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    let contexts = list_contexts(host)
        .await
        .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
    let target = contexts
        .iter()
        .find(|context| context.id == context_id)
        .ok_or(WorkspaceCommandError::NotFound)?;
    let workspace_id = {
        let state = events
            .state()
            .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
        let guard = state.read().map_err(|_| lock_poisoned())?;
        membership(&guard.records, target)
    };
    select_workspace_target_with_contexts(
        events,
        host,
        &WorkspaceSelector {
            id: Some(workspace_id),
            name: None,
        },
        client_id,
        Some(context_id),
        contexts,
    )
    .await
}

async fn switch_workspace_for_client(
    events: &WorkspaceEvents,
    host: &impl Host,
    selector: &WorkspaceSelector,
    client_id: Uuid,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    select_workspace_target(events, host, selector, client_id, None).await
}

async fn activate_exact_target(
    host: &impl Host,
    context_id: Uuid,
) -> Result<(), WorkspaceCommandError> {
    contexts_activation_v1::v1::Client::remote(host.clone())
        .activate(context_id)
        .await
        .map_err(|error| WorkspaceCommandError::Failed {
            reason: error.to_string(),
        })?
        .map_err(|error| WorkspaceCommandError::Failed {
            reason: format!("exact activation failed: {error:?}"),
        })?;
    Ok(())
}

async fn select_workspace_target(
    events: &WorkspaceEvents,
    host: &impl Host,
    selector: &WorkspaceSelector,
    client_id: Uuid,
    exact_context_id: Option<Uuid>,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    let contexts = list_contexts(host)
        .await
        .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
    select_workspace_target_with_contexts(
        events,
        host,
        selector,
        client_id,
        exact_context_id,
        contexts,
    )
    .await
}

async fn select_workspace_target_with_contexts(
    events: &WorkspaceEvents,
    host: &impl Host,
    selector: &WorkspaceSelector,
    client_id: Uuid,
    exact_context_id: Option<Uuid>,
    contexts: Vec<contexts_state::ContextSummary>,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    let state = events
        .state()
        .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
    // Navigation goes on when the selection cannot be read or resolved: it
    // is how a client leaves such a state.
    let selection = selected_tab(host, client_id).await.ok().flatten();
    let (workspace_id, current, target) = {
        let mut guard = state.write().map_err(|_| lock_poisoned())?;
        let current = guard.current_id(client_id, selection, &contexts);
        if let Some(id) = selection
            && contexts.iter().any(|context| context.id == id)
        {
            guard
                .selected_context_by_client_workspace
                .insert((client_id, current), id);
        }
        let workspace_id = guard
            .resolve(selector)
            .map(|record| record.id)
            .ok_or(WorkspaceCommandError::NotFound)?;
        let is_member = |id: Uuid| {
            contexts.iter().any(|context| {
                context.id == id && membership(&guard.records, context) == workspace_id
            })
        };
        let target = if let Some(id) = exact_context_id {
            if !is_member(id) {
                return Err(WorkspaceCommandError::NotFound);
            }
            Some(id)
        } else {
            guard
                .selected_context_by_client_workspace
                .get(&(client_id, workspace_id))
                .copied()
                .filter(|id| is_member(*id))
                .or_else(|| {
                    most_recent_context_in_workspace(&contexts, &guard.records, workspace_id)
                })
        };
        drop(guard);
        (workspace_id, current, target)
    };
    let context_id = match target {
        Some(id) => id,
        None => create_workspace_context(host, workspace_id, "tab-1").await?,
    };
    if exact_context_id.is_some() {
        activate_exact_target(host, context_id).await?;
    } else {
        select_context(host, context_id).await?;
    }
    let history_changed = {
        let mut guard = state.write().map_err(|_| lock_poisoned())?;
        guard.select(client_id, current, workspace_id)
    };
    if history_changed {
        events.persistence.mark_dirty();
    }
    events.emit(WorkspaceEvent::Selected {
        workspace_id,
        context_id,
        initiator_client_id: Some(client_id),
    });
    Ok(WorkspaceAck {
        id: workspace_id,
        selected_context_id: Some(context_id),
    })
}

/// Which workspace a client goes to from the one it is in.
#[derive(Debug, Clone, Copy)]
enum Step {
    Next,
    Previous,
    /// Back to the workspace it was in before.
    Last,
}

/// Go one step from the workspace the client's selected tab is in, which is
/// the one listing marks active.
async fn step_workspace(
    events: &WorkspaceEvents,
    host: &impl Host,
    client_id: Uuid,
    step: Step,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    let contexts = list_contexts(host)
        .await
        .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
    let selection = selected_tab(host, client_id).await.ok().flatten();
    let target = {
        let state = events
            .state()
            .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
        let guard = state.read().map_err(|_| lock_poisoned())?;
        step_target(&guard, client_id, selection, &contexts, step)?
    };
    select_workspace_target_with_contexts(
        events,
        host,
        &WorkspaceSelector {
            id: Some(target),
            name: None,
        },
        client_id,
        None,
        contexts,
    )
    .await
}

/// The workspace `step` leads to, wrapping at either end of the list.
fn step_target(
    state: &WorkspaceState,
    client_id: Uuid,
    selection: Option<Uuid>,
    contexts: &[contexts_state::ContextSummary],
    step: Step,
) -> Result<Uuid, WorkspaceCommandError> {
    let current = state.current_id(client_id, selection, contexts);
    // Those of its session.
    let session = sessions::of(&state.records, current).id;
    let records: Vec<_> = state
        .records
        .iter()
        .filter(|record| record.session.id == session)
        .collect();
    let index = records
        .iter()
        .position(|record| record.id == current)
        .ok_or(WorkspaceCommandError::NotFound)?;
    let len = records.len();
    let index = match step {
        Step::Next => (index + 1) % len,
        Step::Previous => index.checked_sub(1).unwrap_or(len - 1),
        Step::Last => {
            return state
                .previous_id(client_id, current)
                .ok_or(WorkspaceCommandError::NoPreviousWorkspace);
        }
    };
    Ok(records[index].id)
}

async fn step_current_client(
    events: &WorkspaceEvents,
    host: &impl Host,
    step: Step,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    let client_id = client_id(resolve_client_id(host).await)?;
    step_workspace(events, host, client_id, step).await
}

async fn move_tab(
    events: &WorkspaceEvents,
    host: &impl Host,
    context_id: Uuid,
    selector: &WorkspaceSelector,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    // The workspace must not close before the tab is in it. A close moves its
    // tabs without coming back here.
    let _writes = events.writes.lock().await;
    let workspace_id = {
        let state = events
            .state()
            .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
        let guard = state.read().map_err(|_| lock_poisoned())?;
        guard
            .resolve(selector)
            .map(|record| record.id)
            .ok_or(WorkspaceCommandError::NotFound)?
    };
    let context = list_contexts(host)
        .await
        .map_err(|reason| WorkspaceCommandError::Failed { reason })?
        .into_iter()
        .find(|context| context.id == context_id)
        .ok_or(WorkspaceCommandError::NotFound)?;
    set_context_workspace(host, &context, workspace_id).await?;
    Ok(WorkspaceAck {
        id: workspace_id,
        selected_context_id: Some(context_id),
    })
}

async fn load_navigation_history(host: &impl Host) -> Result<NavigationHistory, String> {
    let value = storage_get(
        host,
        StorageKey::new(HISTORY_KEY).map_err(|error| error.to_string())?,
    )
    .await?;
    if let Some(value) = value {
        let history: NavigationHistory =
            serde_json::from_slice(&value).map_err(|error| error.to_string())?;
        if history.version != 1 {
            return Err(format!(
                "unsupported workspace navigation history version {}",
                history.version
            ));
        }
        return Ok(history);
    }
    let history = NavigationHistory {
        version: 1,
        active_by_client: load_client_workspace_map(host, ACTIVE_BY_CLIENT_KEY).await?,
        previous_by_client: load_client_workspace_map(host, PREVIOUS_BY_CLIENT_KEY).await?,
    };
    save_navigation_history(host, &history)
        .await
        .map_err(|error| format!("{error:?}"))?;
    Ok(history)
}

async fn save_navigation_history(
    host: &impl Host,
    history: &NavigationHistory,
) -> Result<(), WorkspaceCommandError> {
    let value = serde_json::to_vec(history).map_err(|error| WorkspaceCommandError::Failed {
        reason: error.to_string(),
    })?;
    storage_set(
        host,
        bmux_plugin_sdk::storage_key!("workspaces.navigation_history.v1"),
        value,
    )
    .await
    .map_err(|reason| WorkspaceCommandError::Failed { reason })
}

async fn load_principal_history(host: &impl Host) -> Result<BTreeMap<Uuid, Navigation>, String> {
    let key = StorageKey::new(PRINCIPAL_HISTORY_KEY).map_err(|error| error.to_string())?;
    let Some(value) = storage_get(host, key).await? else {
        return Ok(BTreeMap::new());
    };
    let history: PrincipalHistory =
        serde_json::from_slice(&value).map_err(|error| error.to_string())?;
    if history.version != 1 {
        return Err(format!(
            "unsupported workspace principal navigation version {}",
            history.version
        ));
    }
    Ok(history.by_principal)
}

async fn save_principal_history(
    host: &impl Host,
    history: &PrincipalHistory,
) -> Result<(), WorkspaceCommandError> {
    let failed = |reason| WorkspaceCommandError::Failed { reason };
    let value = serde_json::to_vec(history).map_err(|error| failed(error.to_string()))?;
    let key = StorageKey::new(PRINCIPAL_HISTORY_KEY).map_err(|error| failed(error.to_string()))?;
    storage_set(host, key, value).await.map_err(failed)
}

async fn load_client_workspace_map(
    host: &impl Host,
    key: &str,
) -> Result<BTreeMap<Uuid, Uuid>, String> {
    storage_get(
        host,
        StorageKey::new(key).map_err(|error| error.to_string())?,
    )
    .await?
    .map_or_else(
        || Ok(BTreeMap::new()),
        |value| serde_json::from_slice(&value).map_err(|error| error.to_string()),
    )
}

fn default_workspace() -> WorkspaceRecord {
    WorkspaceRecord {
        id: Uuid::nil(),
        name: DEFAULT_WORKSPACE_NAME.to_string(),
        session: Session::default(),
    }
}

/// The workspaces to start with: the saved ones, or else the default one, which is then
/// saved. Saved ones are not written again: a write waits for the disk, at every server start.
async fn load_or_create_catalog(host: &impl Host) -> author::Result<Vec<WorkspaceRecord>> {
    let saved = load_catalog(host)
        .await
        .map_err(PluginCommandError::failed)?;
    if !saved.is_empty() {
        return Ok(saved);
    }
    let records = vec![default_workspace()];
    save_catalog(host, &records)
        .await
        .map_err(|error| PluginCommandError::failed(format!("{error:?}")))?;
    Ok(records)
}

async fn load_catalog(host: &impl Host) -> Result<Vec<WorkspaceRecord>, String> {
    storage_get(host, snapshot::catalog_key())
        .await?
        .map_or_else(
            || Ok(Vec::new()),
            |value| serde_json::from_slice(&value).map_err(|error| error.to_string()),
        )
}

/// Persist the catalog with `record` added, then publish it in `state`; a
/// failed write leaves the state unchanged. The caller holds the writer lock.
async fn persist_new_workspace(
    host: &impl Host,
    state: &RwLock<WorkspaceState>,
    record: WorkspaceRecord,
) -> Result<(), WorkspaceCommandError> {
    let mut proposed = state.read().map_err(|_| lock_poisoned())?.records.clone();
    proposed.push(record);
    save_catalog(host, &proposed).await?;
    state.write().map_err(|_| lock_poisoned())?.records = proposed;
    Ok(())
}

async fn save_catalog(
    host: &impl Host,
    records: &[WorkspaceRecord],
) -> Result<(), WorkspaceCommandError> {
    let value = serde_json::to_vec(records).map_err(|error| WorkspaceCommandError::Failed {
        reason: error.to_string(),
    })?;
    storage_set(host, snapshot::catalog_key(), value)
        .await
        .map_err(|reason| WorkspaceCommandError::Failed { reason })
}

fn option_value(arguments: &[String], option: &str) -> Option<String> {
    let long = format!("--{option}");
    arguments.windows(2).find_map(|pair| {
        (pair.first().map(String::as_str) == Some(long.as_str())).then(|| pair[1].clone())
    })
}

fn positional_value_at(arguments: &[String], target_index: usize) -> Option<String> {
    let mut positional_index = 0usize;
    let mut index = 0usize;
    while index < arguments.len() {
        if arguments[index].starts_with('-') {
            index = index.saturating_add(2);
            continue;
        }
        if positional_index == target_index {
            return Some(arguments[index].clone());
        }
        positional_index = positional_index.saturating_add(1);
        index = index.saturating_add(1);
    }
    None
}

async fn run_command(
    events: &WorkspaceEvents,
    host: &impl Host,
    cx: &Call,
    context: &NativeCommandContext,
) -> Result<(), String> {
    match sessions::run_command(events, host, context).await? {
        sessions::Ran::Another => {}
        sessions::Ran::Told => return Ok(()),
        sessions::Ran::Done(ack) => {
            record_selected(cx, ack.selected_context_id);
            return Ok(());
        }
    }
    let ack = match context.command.as_str() {
        "list-workspaces" => {
            for workspace in
                list_workspaces_for_client(events, host, context.caller_client_id).await?
            {
                switchy_process::println!("{}\t{}", workspace.id, workspace.name);
            }
            return Ok(());
        }
        "new-workspace" => {
            let client_id = command_client_id(context)?;
            new_workspace_for_client(
                events,
                host,
                option_value(&context.arguments, "name"),
                client_id,
            )
            .await
        }
        "activate-tab" => {
            let id = positional_value_at(&context.arguments, 0).ok_or("missing CONTEXT_ID")?;
            let id = Uuid::parse_str(&id).map_err(|error| error.to_string())?;
            let caller_id =
                client_id(context.caller_client_id).map_err(|error| format!("{error:?}"))?;
            activate_tab_for_client(events, host, id, caller_id).await
        }
        "switch-workspace" => {
            let selector = parse_selector_argument(context, 0)?;
            let client_id = command_client_id(context)?;
            switch_workspace_for_client(events, host, &selector, client_id).await
        }
        "next-workspace" => {
            step_workspace(events, host, command_client_id(context)?, Step::Next).await
        }
        "prev-workspace" => {
            step_workspace(events, host, command_client_id(context)?, Step::Previous).await
        }
        "last-workspace" => {
            step_workspace(events, host, command_client_id(context)?, Step::Last).await
        }
        "rename-workspace" => {
            let selector = parse_selector_argument(context, 0)?;
            let name = positional_value_at(&context.arguments, 1)
                .ok_or_else(|| "missing NAME".to_string())?;
            rename_workspace(events, host, &selector, name).await
        }
        "kill-workspace" => {
            let selector = parse_selector_argument(context, 0)?;
            kill_workspace(events, host, &selector).await
        }
        "move-tab-to-workspace" => {
            let context_id = positional_value_at(&context.arguments, 0)
                .ok_or_else(|| "missing CONTEXT_ID".to_string())
                .and_then(|value| Uuid::parse_str(&value).map_err(|error| error.to_string()))?;
            let selector = parse_selector_argument(context, 1)?;
            move_tab(events, host, context_id, &selector).await
        }
        command => return Err(format!("unsupported command '{command}'")),
    }
    .map_err(|error| match error {
        WorkspaceCommandError::NoPreviousWorkspace => "no previous workspace".to_string(),
        other => format!("{other:?}"),
    })?;
    record_selected(cx, ack.selected_context_id);
    Ok(())
}

fn command_client_id(context: &NativeCommandContext) -> Result<Uuid, String> {
    context
        .caller_client_id
        .ok_or_else(|| "workspace operation requires caller client id".to_string())
}

fn parse_selector_argument(
    context: &NativeCommandContext,
    index: usize,
) -> Result<WorkspaceSelector, String> {
    let target = positional_value_at(&context.arguments, index)
        .ok_or_else(|| "missing TARGET".to_string())?;
    Ok(Uuid::parse_str(&target).map_or(
        WorkspaceSelector {
            id: None,
            name: Some(target),
        },
        |id| WorkspaceSelector {
            id: Some(id),
            name: None,
        },
    ))
}

fn record_selected(cx: &Call, selected: Option<Uuid>) {
    if let Some(context_id) = selected {
        cx.record_outcome(SELECTED_CONTEXT_OUTCOME_KEY, serde_json::json!(context_id));
    }
}

bmux_plugin_sdk::plugin!(WorkspacesPlugin);

#[cfg(test)]
mod tests {
    #[switchy_async::test]
    async fn catalog_write_failure_does_not_publish_new_workspace() {
        struct FailingStorage;
        impl bmux_plugin::ServiceCaller for FailingStorage {
            fn execute_kernel_request(
                &self,
                _request: bmux_ipc::Request,
            ) -> bmux_plugin_sdk::Result<bmux_ipc::ResponsePayload> {
                panic!("catalog persistence must not invoke kernel execution")
            }

            fn call_service_raw(
                &self,
                _capability: &str,
                _kind: bmux_plugin_sdk::ServiceKind,
                _interface: &str,
                _operation: &str,
                _payload: Vec<u8>,
            ) -> bmux_plugin_sdk::Result<Vec<u8>> {
                Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: "injected storage failure".into(),
                })
            }
        }
        let mut state = super::WorkspaceState::default();
        state.ensure_default();
        let state = super::RwLock::new(state);
        let result = super::persist_new_workspace(
            &Transport(std::sync::Arc::new(FailingStorage)),
            &state,
            super::WorkspaceRecord {
                id: switchy_uuid::Uuid::new_v4(),
                name: "new".into(),
                session: Session::default(),
            },
        )
        .await;
        assert!(result.is_err());
        let state = state.into_inner().unwrap();
        assert_eq!(state.records.len(), 1);
        assert!(state.records[0].id.is_nil());
        assert!(state.active_by_client.is_empty());
    }
    #[test]
    fn a_restore_adds_missing_workspaces_and_changes_none() {
        let record = |id: u128, name: &str| super::WorkspaceRecord {
            id: switchy_uuid::Uuid::from_u128(id),
            name: name.into(),
            session: Session::default(),
        };
        let state = super::WorkspaceState {
            records: vec![record(1, "renamed"), record(2, "work"), record(3, "work-2")],
            ..super::WorkspaceState::default()
        };
        let saved = vec![record(4, "work"), record(1, "before"), record(5, "closed")];
        assert_eq!(
            state.with_saved(saved),
            [
                record(1, "renamed"),
                record(2, "work"),
                record(3, "work-2"),
                record(4, "work-3"),
                record(5, "closed"),
            ]
        );
    }

    #[test]
    fn manifest_declares_tab_placement_capability() {
        use bmux_plugin_sdk::TypedServiceEndpoint;
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .unwrap();
        let capability =
            bmux_tabs_plugin_api::tabs_placement_v1::client::PlaceTabEndpoint::CAPABILITY;
        assert!(
            manifest
                .required_capabilities
                .iter()
                .any(|value| value.as_str() == capability.as_str())
        );
    }
    use super::*;
    use bmux_clients_plugin_api::clients_state::{ClientQueryError, ClientSummary};
    use bmux_contexts_plugin_api::contexts_commands::{ContextAck, SetContextAttributesError};
    use bmux_plugin::ServiceCaller;
    use bmux_plugin_sdk::{
        PluginError, ServiceKind, StorageGetResponse, decode_service_message,
        encode_service_message,
    };
    use std::sync::{Arc, Mutex};

    /// Serves a workspace operation's onward calls from a synchronous mock
    /// caller: typed clients (checked frames) and storage alike.
    struct Transport<C: ?Sized>(Arc<C>);

    impl<C: ?Sized> Clone for Transport<C> {
        fn clone(&self) -> Self {
            Self(Arc::clone(&self.0))
        }
    }

    impl<C: ServiceCaller + Send + Sync + ?Sized + 'static> bmux_plugin_sdk::TypedDispatchClient
        for Transport<C>
    {
        fn requires_service_contracts(&self) -> bool {
            true
        }

        fn invoke_service_raw(
            &mut self,
            capability: &str,
            kind: bmux_ipc::InvokeServiceKind,
            interface_id: &str,
            operation: &str,
            payload: Vec<u8>,
        ) -> impl std::future::Future<
            Output = Result<Vec<u8>, bmux_plugin_sdk::TypedDispatchClientError>,
        > + Send {
            let kind = match kind {
                bmux_ipc::InvokeServiceKind::Query => ServiceKind::Query,
                bmux_ipc::InvokeServiceKind::Command => ServiceKind::Command,
            };
            let result = self
                .0
                .call_service_raw(capability, kind, interface_id, operation, payload)
                .map_err(|error| {
                    bmux_plugin_sdk::TypedDispatchClientError::from_host_error(
                        interface_id,
                        operation,
                        &error,
                    )
                });
            std::future::ready(result)
        }
    }

    impl<C: ServiceCaller + Send + Sync + ?Sized + 'static> Host for Transport<C> {
        fn call_host(
            &self,
            request: HostServiceOwnedRequest,
        ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
            let result = self.0.call_service_raw(
                &request.capability,
                request.kind,
                &request.interface,
                &request.operation,
                request.payload,
            );
            Box::pin(std::future::ready(result))
        }
    }

    /// Changes the tabs once, in the middle of an operation.
    type TabsHook = Box<dyn FnOnce(&mut Vec<contexts_state::ContextSummary>) + Send>;

    struct MockHost {
        current_client_id: Mutex<Uuid>,
        contexts: Mutex<Vec<contexts_state::ContextSummary>>,
        selected_contexts: Mutex<Vec<Uuid>>,
        /// Each client's selected tab, as the clients plugin records it.
        selections: Mutex<BTreeMap<Uuid, Uuid>>,
        /// A tab `place-tab` fails to move.
        unmovable: Mutex<Option<Uuid>>,
        /// What happens to the tabs just after `place-tab` moved one.
        on_place: Mutex<Option<TabsHook>>,
        /// What happens to the tabs just before the catalog is saved.
        on_save: Mutex<Option<TabsHook>>,
        storage: Mutex<BTreeMap<String, Vec<u8>>>,
        list_contexts_calls: std::sync::atomic::AtomicUsize,
        storage_set_calls: std::sync::atomic::AtomicUsize,
    }

    impl MockHost {
        fn new(current_client_id: Uuid, contexts: Vec<contexts_state::ContextSummary>) -> Self {
            Self {
                current_client_id: Mutex::new(current_client_id),
                contexts: Mutex::new(contexts),
                selected_contexts: Mutex::new(Vec::new()),
                selections: Mutex::new(BTreeMap::new()),
                unmovable: Mutex::new(None),
                on_place: Mutex::new(None),
                on_save: Mutex::new(None),
                storage: Mutex::new(BTreeMap::new()),
                list_contexts_calls: std::sync::atomic::AtomicUsize::new(0),
                storage_set_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn set_current_client(&self, client_id: Uuid) {
            *self
                .current_client_id
                .lock()
                .expect("current client lock should succeed") = client_id;
        }

        fn record_selection(&self, context_id: Uuid) {
            let client = *self.current_client_id.lock().unwrap();
            self.selections.lock().unwrap().insert(client, context_id);
            self.selected_contexts.lock().unwrap().push(context_id);
        }
    }

    impl ServiceCaller for MockHost {
        // Test router keeps the supported fake service operations together.
        #[allow(clippy::too_many_lines)]
        fn call_service_raw(
            &self,
            _capability: &str,
            _kind: ServiceKind,
            interface_id: &str,
            operation: &str,
            payload: Vec<u8>,
        ) -> bmux_plugin_sdk::Result<Vec<u8>> {
            let checked = bmux_plugin_sdk::service_contract::is_checked(&payload);
            let payload = if checked {
                let contract = <bmux_clients_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface_id).or_else(|| <bmux_contexts_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface_id)).or_else(|| <bmux_tabs_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface_id)).expect("generated mock contract");
                bmux_plugin_sdk::service_contract::decode_for(interface_id, contract, &payload)?
                    .to_vec()
            } else {
                payload
            };
            // This mock preserves the ServiceCaller error ABI by value.
            #[allow(clippy::result_large_err)]
            let mock_response = || -> bmux_plugin_sdk::Result<Vec<u8>> {
                match (interface_id, operation) {
                    ("clients-state", "current-client") => {
                        let id = *self
                            .current_client_id
                            .lock()
                            .expect("current client lock should succeed");
                        let result: Result<ClientSummary, ClientQueryError> = Ok(ClientSummary {
                            id,
                            selected_session_id: None,
                            selected_context_id: self.selections.lock().unwrap().get(&id).copied(),
                            following_client_id: None,
                            following_global: false,
                        });
                        encode_service_message(&result)
                    }
                    ("contexts-state", "list-contexts") => {
                        self.list_contexts_calls.fetch_add(1, Ordering::Relaxed);
                        encode_service_message(
                            &self
                                .contexts
                                .lock()
                                .expect("contexts lock should succeed")
                                .clone(),
                        )
                    }
                    ("contexts-activation-v1", "activate") => {
                        let request: bmux_contexts_plugin_api::contexts_activation_v1::client::ActivateRequest = decode_service_message(&payload)?;
                        self.record_selection(request.context_id);
                        let result: Result<
                            ContextAck,
                            bmux_contexts_plugin_api::contexts_commands::SelectContextError,
                        > = Ok(ContextAck {
                            id: request.context_id,
                            session_id: None,
                        });
                        encode_service_message(&result)
                    }
                    ("contexts-commands", "select-context") => {
                        #[derive(Deserialize)]
                        struct Args {
                            selector: contexts_state::ContextSelector,
                        }
                        let request: Args = decode_service_message(&payload)?;
                        let id =
                            request
                                .selector
                                .id
                                .ok_or_else(|| PluginError::ServiceProtocol {
                                    details: "test select requires an id".to_string(),
                                })?;
                        self.record_selection(id);
                        let result: Result<
                            ContextAck,
                            bmux_contexts_plugin_api::contexts_commands::SelectContextError,
                        > = Ok(ContextAck {
                            id,
                            session_id: None,
                        });
                        encode_service_message(&result)
                    }
                    ("tabs-placement-v1", "place-tab") => {
                        let request: bmux_tabs_plugin_api::tabs_placement_v1::client::PlaceTabRequest =
                        decode_service_message(&payload)?;
                        if *self.unmovable.lock().unwrap() == Some(request.context_id) {
                            return encode_service_message(&Err::<(), String>(
                                "injected placement failure".into(),
                            ));
                        }
                        let mut contexts = self.contexts.lock().unwrap();
                        let Some(context) = contexts
                            .iter_mut()
                            .find(|context| context.id == request.context_id)
                        else {
                            return encode_service_message(&Err::<(), String>(
                                "unknown tab".into(),
                            ));
                        };
                        context
                            .attributes
                            .insert("workspace".into(), request.workspace_id.to_string());
                        let hook = self.on_place.lock().unwrap().take();
                        if let Some(hook) = hook {
                            hook(&mut contexts);
                        }
                        drop(contexts);
                        encode_service_message(&Ok::<(), String>(()))
                    }
                    ("contexts-commands", "set-context-attributes") => {
                        #[derive(Deserialize)]
                        struct Args {
                            selector: contexts_state::ContextSelector,
                            attributes: BTreeMap<String, String>,
                        }
                        let request: Args = decode_service_message(&payload)?;
                        let id =
                            request
                                .selector
                                .id
                                .ok_or_else(|| PluginError::ServiceProtocol {
                                    details: "test attribute update requires an id".to_string(),
                                })?;
                        let mut contexts =
                            self.contexts.lock().expect("contexts lock should succeed");
                        let context = contexts
                            .iter_mut()
                            .find(|context| context.id == id)
                            .ok_or_else(|| PluginError::ServiceProtocol {
                                details: "test context not found".to_string(),
                            })?;
                        context.attributes = request.attributes;
                        drop(contexts);
                        let result: Result<ContextAck, SetContextAttributesError> =
                            Ok(ContextAck {
                                id,
                                session_id: None,
                            });
                        encode_service_message(&result)
                    }
                    ("storage-query/v1", "get") => {
                        let request: StorageGetRequest = decode_service_message(&payload)?;
                        let value = self
                            .storage
                            .lock()
                            .expect("storage lock should succeed")
                            .get(request.key.as_str())
                            .cloned();
                        encode_service_message(&StorageGetResponse { value })
                    }
                    ("storage-command/v1", "set") => {
                        self.storage_set_calls.fetch_add(1, Ordering::Relaxed);
                        let request: StorageSetRequest = decode_service_message(&payload)?;
                        if request.key == snapshot::catalog_key() {
                            let hook = self.on_save.lock().unwrap().take();
                            if let Some(hook) = hook {
                                hook(&mut self.contexts.lock().unwrap());
                            }
                        }
                        self.storage
                            .lock()
                            .expect("storage lock should succeed")
                            .insert(request.key.as_str().to_string(), request.value);
                        encode_service_message(&())
                    }
                    _ => Err(PluginError::UnsupportedHostOperation {
                        operation: "workspaces_test_host",
                    }),
                }
            };
            let response = mock_response()?;
            Ok(if checked {
                bmux_plugin_sdk::service_contract::encode_response(&response)
            } else {
                response
            })
        }

        fn execute_kernel_request(
            &self,
            _request: bmux_ipc::Request,
        ) -> bmux_plugin_sdk::Result<bmux_ipc::ResponsePayload> {
            Err(PluginError::UnsupportedHostOperation {
                operation: "workspaces_test_kernel",
            })
        }
    }

    fn context(id: u128, workspace_id: Uuid) -> contexts_state::ContextSummary {
        contexts_state::ContextSummary {
            id: Uuid::from_u128(id),
            name: Some(format!("tab-{id}")),
            attributes: BTreeMap::from([(
                "workspace".to_string(),
                workspace_attribute(workspace_id),
            )]),
        }
    }

    fn install_workspace_state(states: &StateSlot, state: WorkspaceState) {
        states.install(&Arc::new(RwLock::new(state)));
    }

    #[test]
    fn default_workspace_is_stable_and_selected() {
        let client_id = Uuid::from_u128(1);
        let mut state = WorkspaceState::default();
        state.ensure_default();

        assert_eq!(state.records.len(), 1);
        assert_eq!(state.records[0].id, Uuid::nil());
        assert_eq!(state.active_id(client_id), Uuid::nil());
    }

    #[test]
    fn selecting_workspace_tracks_previous_per_client() {
        let first_client = Uuid::from_u128(1);
        let second_client = Uuid::from_u128(2);
        let workspace_id = Uuid::from_u128(3);
        let mut state = WorkspaceState::default();
        state.ensure_default();
        state.records.push(WorkspaceRecord {
            id: workspace_id,
            name: "second".to_string(),
            session: Session::default(),
        });

        assert!(state.select(first_client, Uuid::nil(), workspace_id));

        assert_eq!(state.active_id(first_client), workspace_id);
        assert_eq!(
            state.previous_by_client.get(&first_client),
            Some(&Uuid::nil())
        );
        assert_eq!(state.active_id(second_client), Uuid::nil());
        assert!(!state.previous_by_client.contains_key(&second_client));
    }

    #[test]
    fn workspace_target_uses_first_context_from_mru_order() {
        let workspace_id = Uuid::from_u128(2);
        let first = contexts_state::ContextSummary {
            id: Uuid::from_u128(10),
            name: Some("recent".to_string()),
            attributes: std::collections::BTreeMap::from([(
                "workspace".to_string(),
                workspace_id.to_string(),
            )]),
        };
        let second = contexts_state::ContextSummary {
            id: Uuid::from_u128(11),
            name: Some("older".to_string()),
            attributes: first.attributes.clone(),
        };
        assert_eq!(
            most_recent_context_in_workspace(
                &[first.clone(), second],
                &[WorkspaceRecord {
                    id: workspace_id,
                    name: "second".into(),
                    session: Session::default(),
                }],
                workspace_id
            ),
            Some(first.id)
        );
    }

    #[test]
    fn command_outcome_records_selected_context_for_attach() {
        let context_id = Uuid::from_u128(42);
        let call = Call::detached().with_outcome();
        record_selected(&call, Some(context_id));
        let expected = context_id.to_string();
        assert_eq!(
            call.outcome_metadata()
                .get(SELECTED_CONTEXT_OUTCOME_KEY)
                .and_then(serde_json::Value::as_str),
            Some(expected.as_str())
        );
    }

    #[switchy_async::test]
    async fn navigation_history_migration_preserves_legacy_and_rejects_unknown_versions() {
        let host = Transport(Arc::new(MockHost::new(Uuid::from_u128(1), Vec::new())));
        let original =
            serde_json::to_vec(&BTreeMap::from([(Uuid::from_u128(1), Uuid::from_u128(4))]))
                .unwrap();
        host.0
            .storage
            .lock()
            .unwrap()
            .insert(ACTIVE_BY_CLIENT_KEY.into(), original.clone());
        let history = load_navigation_history(&host).await.unwrap();
        assert_eq!(
            history.active_by_client.get(&Uuid::from_u128(1)),
            Some(&Uuid::from_u128(4))
        );
        assert_eq!(
            host.0.storage.lock().unwrap()[ACTIVE_BY_CLIENT_KEY],
            original
        );
        host.0
            .storage
            .lock()
            .unwrap()
            .insert(ACTIVE_BY_CLIENT_KEY.into(), b"broken".to_vec());
        assert!(load_navigation_history(&host).await.is_ok());
        let mut future = history;
        future.version = 2;
        host.0
            .storage
            .lock()
            .unwrap()
            .insert(HISTORY_KEY.into(), serde_json::to_vec(&future).unwrap());
        assert!(
            load_navigation_history(&host)
                .await
                .unwrap_err()
                .contains("unsupported")
        );
        host.0.storage.lock().unwrap().remove(HISTORY_KEY);
        assert!(load_navigation_history(&host).await.is_err());
    }

    fn record(id: Uuid) -> WorkspaceRecord {
        WorkspaceRecord {
            id,
            name: format!("workspace-{id}"),
            session: Session::default(),
        }
    }

    #[test]
    fn effective_workspace_follows_selected_context_not_saved_history() {
        let other = Uuid::from_u128(4);
        let records = [record(Uuid::nil()), record(other)];
        let target = context(100, other);
        let of = |contexts: &[contexts_state::ContextSummary], history| {
            effective_workspace(Some(target.id), contexts, &records, history)
        };
        assert_eq!(
            of(std::slice::from_ref(&target), Uuid::nil()).unwrap(),
            other
        );
        assert!(of(&[], Uuid::nil()).is_err());
        assert_eq!(
            of(&[context(100, Uuid::nil())], other).unwrap(),
            Uuid::nil()
        );
        assert_eq!(
            effective_workspace(None, &[], &records, other).unwrap(),
            other
        );
        // A tab of a workspace that is gone belongs to one that is there.
        assert_eq!(
            effective_workspace(
                Some(target.id),
                std::slice::from_ref(&target),
                &records[..1],
                other
            )
            .unwrap(),
            Uuid::nil()
        );
        assert_eq!(membership(&records[1..], &context(1, Uuid::nil())), other);
    }

    #[test]
    fn unnamed_workspaces_take_the_first_free_number() {
        let named = |name: &str| WorkspaceRecord {
            id: Uuid::new_v4(),
            name: name.into(),
            session: Session::default(),
        };
        let mut records = vec![named("default")];
        assert_eq!(free_name(&records), "workspace-2");
        records.push(named("workspace-3"));
        assert_eq!(free_name(&records), "workspace-2");
        records.push(named("workspace-2"));
        assert_eq!(free_name(&records), "workspace-4");
    }

    #[test]
    fn last_workspace_never_leads_to_the_current_or_a_closed_one() {
        let (client, principal) = (Uuid::from_u128(1), Uuid::from_u128(9));
        let [a, b, closed] = [2, 3, 4].map(Uuid::from_u128);
        let mut state = WorkspaceState {
            records: vec![record(a), record(b)],
            navigation_by_principal: BTreeMap::from([(
                principal,
                Navigation {
                    active: closed,
                    previous: Some(b),
                },
            )]),
            ..WorkspaceState::default()
        };
        assert_eq!(state.previous_id(client, a), None);
        state.connect(client, principal);
        assert_eq!(state.previous_id(client, a), Some(b));
        assert_eq!(state.previous_id(client, b), None);
        // The client's first record is where it already is: what its
        // principal did before still counts, now and for the next client.
        assert!(state.select(client, b, b));
        assert_eq!(state.previous_id(client, a), Some(b));
        assert!(state.select(client, b, a));
        assert_eq!(state.previous_id(client, a), Some(b));
        assert!(state.disconnect(client));
        assert!(!state.disconnect(client));
        assert_eq!(
            state.navigation_by_principal[&principal],
            Navigation {
                active: a,
                previous: Some(b),
            }
        );
    }

    #[test]
    fn client_selection_maps_round_trip_through_storage() {
        let client_id = Uuid::from_u128(1);
        let workspace_id = Uuid::from_u128(2);
        let values = BTreeMap::from([(client_id, workspace_id)]);
        let encoded = serde_json::to_vec(&values).expect("selection map should encode");
        let decoded: BTreeMap<Uuid, Uuid> =
            serde_json::from_slice(&encoded).expect("selection map should decode");
        assert_eq!(decoded, values);
    }

    #[test]
    fn removing_workspace_repairs_all_client_pointers() {
        let removed = Uuid::from_u128(10);
        let fallback = Uuid::from_u128(20);
        let first_client = Uuid::from_u128(1);
        let second_client = Uuid::from_u128(2);
        let mut state = WorkspaceState {
            records: vec![record(removed), record(fallback)],
            active_by_client: BTreeMap::from([(first_client, removed), (second_client, fallback)]),
            previous_by_client: BTreeMap::from([
                (first_client, fallback),
                (second_client, removed),
            ]),
            navigation_by_principal: BTreeMap::from([(
                Uuid::from_u128(9),
                Navigation {
                    active: fallback,
                    previous: Some(removed),
                },
            )]),
            ..WorkspaceState::default()
        };
        state.connect(first_client, Uuid::from_u128(9));

        state.remove(removed, fallback, vec![record(fallback)]);

        assert!(state.active_by_client.values().all(|id| *id == fallback));
        assert!(state.previous_by_client.values().all(|id| *id == fallback));
        let repaired = Navigation {
            active: fallback,
            previous: Some(fallback),
        };
        assert_eq!(state.navigation_by_principal[&Uuid::from_u128(9)], repaired);
        assert_eq!(state.inherited(first_client), Some(repaired));
    }

    /// The tabs plugin fails on the second of three tabs. What moved stays
    /// moved, the workspace stays usable, and the next try finishes.
    #[switchy_async::test]
    async fn a_close_that_fails_between_tabs_can_be_tried_again() {
        let closing = Uuid::from_u128(20);
        let host = Arc::new(MockHost::new(
            Uuid::from_u128(1),
            vec![
                context(101, closing),
                context(102, closing),
                context(103, closing),
            ],
        ));
        *host.unmovable.lock().unwrap() = Some(Uuid::from_u128(102));
        let states = Arc::new(StateSlot::default());
        install_workspace_state(
            &states,
            WorkspaceState {
                records: vec![record(Uuid::nil()), record(closing)],
                ..WorkspaceState::default()
            },
        );
        let events = WorkspaceEvents::new(None, states);
        let transport = Transport(Arc::clone(&host));
        let selector = WorkspaceSelector {
            id: Some(closing),
            name: None,
        };
        let tabs = async || -> Vec<usize> {
            list_workspaces(&events, &transport)
                .await
                .unwrap()
                .iter()
                .map(|workspace| workspace.tab_ids.len())
                .collect()
        };

        assert_eq!(
            kill_workspace(&events, &transport, &selector).await,
            Err(WorkspaceCommandError::Failed {
                reason: "injected placement failure".into()
            })
        );
        assert_eq!(tabs().await, [1, 2]);
        *host.unmovable.lock().unwrap() = None;
        kill_workspace(&events, &transport, &selector)
            .await
            .unwrap();
        assert_eq!(tabs().await, [3]);
        assert_eq!(
            kill_workspace(&events, &transport, &selector).await,
            Err(WorkspaceCommandError::NotFound)
        );
    }

    /// A workspace plugin instance with `records`, on `host`.
    fn instance(
        host: &Arc<MockHost>,
        records: Vec<WorkspaceRecord>,
    ) -> (WorkspaceEvents, Transport<MockHost>) {
        let states = Arc::new(StateSlot::default());
        install_workspace_state(
            &states,
            WorkspaceState {
                records,
                ..WorkspaceState::default()
            },
        );
        (
            WorkspaceEvents::new(None, states),
            Transport(Arc::clone(host)),
        )
    }

    const fn selector(id: Uuid) -> WorkspaceSelector {
        WorkspaceSelector {
            id: Some(id),
            name: None,
        }
    }

    fn workspaces_of(host: &MockHost) -> Vec<(u128, Uuid)> {
        let contexts = host.contexts.lock().unwrap();
        contexts
            .iter()
            .map(|context| (context.id.as_u128(), context_workspace_id(context)))
            .collect()
    }

    /// The client's tab moves to another workspace, and the client selects
    /// another tab there. It still came from where it was before the move.
    #[switchy_async::test]
    async fn last_workspace_returns_to_the_one_the_tab_moved_out_of() {
        let client = Uuid::from_u128(1);
        let [home, a, b] = [0, 2, 3].map(Uuid::from_u128);
        let host = Arc::new(MockHost::new(
            client,
            vec![context(101, a), context(102, a), context(103, b)],
        ));
        let (events, transport) = instance(&host, vec![record(a), record(b), record(home)]);
        host.record_selection(Uuid::from_u128(101));
        activate_tab_for_client(&events, &transport, Uuid::from_u128(101), client)
            .await
            .unwrap();
        let last = async || step_workspace(&events, &transport, client, Step::Last).await;
        assert_eq!(
            last().await,
            Err(WorkspaceCommandError::NoPreviousWorkspace)
        );

        move_tab(&events, &transport, Uuid::from_u128(101), &selector(b))
            .await
            .unwrap();
        activate_tab_for_client(&events, &transport, Uuid::from_u128(103), client)
            .await
            .unwrap();
        assert_eq!(last().await.unwrap().id, a);
        assert_eq!(last().await.unwrap().id, b);
    }

    /// While the workspace closes, one tab joins it and another exits; one
    /// more joins after the last look, just before the record goes.
    #[switchy_async::test]
    async fn a_close_takes_along_tabs_that_come_and_go_meanwhile() {
        let closing = Uuid::from_u128(20);
        let host = Arc::new(MockHost::new(
            Uuid::from_u128(1),
            vec![context(101, closing), context(102, closing)],
        ));
        *host.on_place.lock().unwrap() = Some(Box::new(move |tabs| {
            tabs.retain(|tab| tab.id != Uuid::from_u128(102));
            tabs.push(context(103, closing));
        }));
        *host.on_save.lock().unwrap() = Some(Box::new(move |tabs| {
            tabs.push(context(104, closing));
        }));
        let (events, transport) = instance(&host, vec![record(Uuid::nil()), record(closing)]);
        kill_workspace(&events, &transport, &selector(closing))
            .await
            .unwrap();
        assert_eq!(
            workspaces_of(&host),
            [101, 103, 104].map(|tab| (tab, Uuid::nil()))
        );
    }

    /// A move that waits for a close finds the workspace gone.
    #[switchy_async::test]
    async fn a_tab_never_moves_into_a_workspace_that_is_closing() {
        let closing = Uuid::from_u128(20);
        let host = Arc::new(MockHost::new(
            Uuid::from_u128(1),
            vec![context(101, Uuid::nil())],
        ));
        let (events, transport) = instance(&host, vec![record(Uuid::nil()), record(closing)]);
        let target = selector(closing);
        let writes = events.writes.lock().await;
        let mut moving =
            std::pin::pin!(move_tab(&events, &transport, Uuid::from_u128(101), &target));
        let waits = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(moving.as_mut().poll(cx).is_pending())
        })
        .await;
        assert!(waits);
        let state = events.state().unwrap();
        state
            .write()
            .unwrap()
            .remove(closing, Uuid::nil(), vec![record(Uuid::nil())]);
        drop(writes);
        assert_eq!(moving.await, Err(WorkspaceCommandError::NotFound));
        assert_eq!(workspaces_of(&host), [(101, Uuid::nil())]);
    }

    /// The only workspace fails to close after one of its tabs moved to the
    /// replacement. The next try still leaves one named `default`.
    #[switchy_async::test]
    async fn the_only_workspace_leaves_a_default_one_after_a_second_try() {
        let host = Arc::new(MockHost::new(
            Uuid::from_u128(1),
            vec![context(101, Uuid::nil()), context(102, Uuid::nil())],
        ));
        *host.unmovable.lock().unwrap() = Some(Uuid::from_u128(102));
        let default = WorkspaceRecord {
            id: Uuid::nil(),
            name: DEFAULT_WORKSPACE_NAME.into(),
            session: Session::default(),
        };
        let (events, transport) = instance(&host, vec![default]);
        let names = || -> Vec<String> {
            let state = events.state().unwrap();
            let records = state.read().unwrap().records.clone();
            records.into_iter().map(|record| record.name).collect()
        };
        assert!(
            kill_workspace(&events, &transport, &selector(Uuid::nil()))
                .await
                .is_err()
        );
        assert_eq!(names(), ["default", "workspace-2"]);

        *host.unmovable.lock().unwrap() = None;
        kill_workspace(&events, &transport, &selector(Uuid::nil()))
            .await
            .unwrap();
        assert_eq!(names(), ["default"]);
        let tabs = workspaces_of(&host);
        assert!(tabs.iter().all(|(_, id)| !id.is_nil() && *id == tabs[0].1));
    }

    #[test]
    fn a_replacement_keeps_a_name_it_was_given_and_company() {
        let (closed, id) = (Uuid::nil(), Uuid::from_u128(7));
        let replacement = Replacement {
            closing: closed,
            record: record(id),
        };
        let named = |closed, mut left: Vec<WorkspaceRecord>| {
            name_replacement(Some(&replacement), closed, &mut left).map(|record| record.name)
        };
        assert_eq!(named(closed, vec![record(id)]), Some("default".into()));
        assert_eq!(named(id, vec![record(id)]), None);
        assert_eq!(
            named(closed, vec![record(id), record(Uuid::from_u128(8))]),
            None
        );
        let given = WorkspaceRecord {
            id,
            name: "mine".into(),
            session: Session::default(),
        };
        assert_eq!(named(closed, vec![given]), None);
    }

    #[switchy_async::test]
    async fn exact_activation_resolves_membership_without_fallback() {
        let client = Uuid::from_u128(1);
        let other = Uuid::from_u128(4);
        let target = context(102, other);
        let host = Arc::new(MockHost::new(
            client,
            vec![
                context(101, Uuid::nil()),
                target.clone(),
                context(103, other),
            ],
        ));
        let workspace_states = Arc::new(StateSlot::default());
        install_workspace_state(
            &workspace_states,
            WorkspaceState {
                records: vec![
                    WorkspaceRecord {
                        id: Uuid::nil(),
                        name: "default".into(),
                        session: Session::default(),
                    },
                    WorkspaceRecord {
                        id: other,
                        name: "workspace-4".into(),
                        session: Session::default(),
                    },
                ],
                selected_context_by_client_workspace: BTreeMap::from([(
                    (client, other),
                    Uuid::from_u128(103),
                )]),
                ..WorkspaceState::default()
            },
        );
        let ack = activate_tab_for_client(
            &WorkspaceEvents::new(None, Arc::clone(&workspace_states)),
            &Transport(Arc::clone(&host)),
            target.id,
            client,
        )
        .await
        .unwrap();
        assert_eq!(ack.id, other);
        assert_eq!(ack.selected_context_id, Some(target.id));
        assert_eq!(*host.selected_contexts.lock().unwrap(), vec![target.id]);
        host.contexts
            .lock()
            .unwrap()
            .retain(|context| context.id != target.id);
        assert_eq!(
            activate_tab_for_client(
                &WorkspaceEvents::new(None, Arc::clone(&workspace_states)),
                &Transport(Arc::clone(&host)),
                target.id,
                client
            )
            .await,
            Err(WorkspaceCommandError::NotFound)
        );
        assert_eq!(*host.selected_contexts.lock().unwrap(), vec![target.id]);
    }

    #[switchy_async::test]
    async fn service_switches_remain_isolated_per_client() {
        let first_client = Uuid::from_u128(1);
        let second_client = Uuid::from_u128(2);
        let first_workspace = Uuid::nil();
        let second_workspace = Uuid::from_u128(20);
        let first_context = context(101, first_workspace);
        let second_context = context(102, second_workspace);
        let host = Arc::new(MockHost::new(
            first_client,
            vec![first_context.clone(), second_context.clone()],
        ));
        let workspace_states = Arc::new(StateSlot::default());
        install_workspace_state(
            &workspace_states,
            WorkspaceState {
                records: vec![
                    WorkspaceRecord {
                        id: first_workspace,
                        name: DEFAULT_WORKSPACE_NAME.to_string(),
                        session: Session::default(),
                    },
                    WorkspaceRecord {
                        id: second_workspace,
                        name: "second".to_string(),
                        session: Session::default(),
                    },
                ],
                active_by_client: BTreeMap::new(),
                previous_by_client: BTreeMap::new(),
                ..WorkspaceState::default()
            },
        );

        let first_ack = switch_workspace(
            &WorkspaceEvents::new(None, Arc::clone(&workspace_states)),
            &Transport(Arc::clone(&host)),
            &WorkspaceSelector {
                id: Some(second_workspace),
                name: None,
            },
        )
        .await
        .expect("first client should switch");
        host.set_current_client(second_client);
        let second_ack = switch_workspace(
            &WorkspaceEvents::new(None, Arc::clone(&workspace_states)),
            &Transport(Arc::clone(&host)),
            &WorkspaceSelector {
                id: Some(first_workspace),
                name: None,
            },
        )
        .await
        .expect("second client should switch");

        assert_eq!(first_ack.selected_context_id, Some(second_context.id));
        assert_eq!(second_ack.selected_context_id, Some(first_context.id));
        let state = workspace_states
            .get()
            .expect("workspace state should exist");
        let guard = state.read().expect("workspace state lock should succeed");
        assert_eq!(guard.active_id(first_client), second_workspace);
        assert_eq!(guard.active_id(second_client), first_workspace);
        assert_eq!(
            guard.previous_by_client.get(&first_client),
            Some(&first_workspace)
        );
        assert!(!guard.previous_by_client.contains_key(&second_client));
        drop(guard);
        let selected_contexts = host
            .selected_contexts
            .lock()
            .expect("selected contexts lock should succeed")
            .clone();
        assert_eq!(selected_contexts, vec![second_context.id, first_context.id]);
    }

    #[switchy_async::test]
    async fn deleting_viewed_workspace_repairs_every_client_and_moves_tabs() {
        let deleting_client = Uuid::from_u128(1);
        let viewing_client = Uuid::from_u128(2);
        let removed_workspace = Uuid::from_u128(20);
        let fallback_workspace = Uuid::nil();
        let removed_context = context(101, removed_workspace);
        let fallback_context = context(102, fallback_workspace);
        let host = Arc::new(MockHost::new(
            deleting_client,
            vec![removed_context, fallback_context],
        ));
        let bus = Arc::new(EventBus::new());
        bus.register_channel::<WorkspaceEvent>(workspaces_events::EVENT_KIND);
        let workspace_states = Arc::new(StateSlot::default());
        let kill_events =
            WorkspaceEvents::new(Some(Arc::clone(&bus)), Arc::clone(&workspace_states));
        let mut events = bus
            .subscribe::<WorkspaceEvent>(&workspaces_events::EVENT_KIND)
            .expect("workspace event subscription should succeed");
        install_workspace_state(
            &workspace_states,
            WorkspaceState {
                records: vec![
                    WorkspaceRecord {
                        id: fallback_workspace,
                        name: DEFAULT_WORKSPACE_NAME.to_string(),
                        session: Session::default(),
                    },
                    WorkspaceRecord {
                        id: removed_workspace,
                        name: "removed".to_string(),
                        session: Session::default(),
                    },
                ],
                active_by_client: BTreeMap::from([
                    (deleting_client, fallback_workspace),
                    (viewing_client, removed_workspace),
                ]),
                previous_by_client: BTreeMap::from([
                    (deleting_client, removed_workspace),
                    (viewing_client, fallback_workspace),
                ]),
                ..WorkspaceState::default()
            },
        );

        let ack = kill_workspace(
            &kill_events,
            &Transport(Arc::clone(&host)),
            &WorkspaceSelector {
                id: Some(removed_workspace),
                name: None,
            },
        )
        .await
        .expect("workspace deletion should succeed");

        assert_eq!(ack.id, removed_workspace);
        let event = events
            .try_recv()
            .expect("workspace removal event should be emitted");
        assert_eq!(
            event.as_ref(),
            &WorkspaceEvent::Removed {
                workspace_id: removed_workspace,
            }
        );
        let state = workspace_states
            .get()
            .expect("workspace state should exist");
        let guard = state.read().expect("workspace state lock should succeed");
        assert_eq!(guard.active_id(deleting_client), fallback_workspace);
        assert_eq!(guard.active_id(viewing_client), fallback_workspace);
        assert_eq!(
            guard.previous_by_client.get(&deleting_client),
            Some(&fallback_workspace)
        );
        assert_eq!(
            guard.previous_by_client.get(&viewing_client),
            Some(&fallback_workspace)
        );
        drop(guard);
        let contexts = host.contexts.lock().expect("contexts lock should succeed");
        assert_eq!(context_workspace_id(&contexts[0]), fallback_workspace);
        drop(contexts);
        let storage = host.storage.lock().expect("storage lock should succeed");
        let history: NavigationHistory = serde_json::from_slice(
            storage
                .get(HISTORY_KEY)
                .expect("navigation history should persist"),
        )
        .expect("navigation history should decode");
        drop(storage);
        assert_eq!(
            history.active_by_client.get(&viewing_client),
            Some(&fallback_workspace)
        );
    }

    #[test]
    fn workspace_attribute_maps_default_and_uuid_values() {
        assert_eq!(workspace_attribute(Uuid::nil()), "default");
        let id = Uuid::from_u128(42);
        assert_eq!(workspace_attribute(id), id.to_string());
    }

    #[switchy_async::test]
    async fn activate_tab_avoids_duplicate_context_listing_and_blocking_history_write() {
        let client = Uuid::from_u128(1);
        let default_ws = Uuid::nil();
        let other_ws = Uuid::from_u128(4);
        let tab_a = context(101, default_ws);
        let tab_b = context(102, default_ws);
        let tab_c = context(103, other_ws);
        let host = Arc::new(MockHost::new(
            client,
            vec![tab_a.clone(), tab_b.clone(), tab_c.clone()],
        ));
        let workspace_states = Arc::new(StateSlot::default());
        install_workspace_state(
            &workspace_states,
            WorkspaceState {
                records: vec![
                    WorkspaceRecord {
                        id: default_ws,
                        name: DEFAULT_WORKSPACE_NAME.into(),
                        session: Session::default(),
                    },
                    WorkspaceRecord {
                        id: other_ws,
                        name: "other".into(),
                        session: Session::default(),
                    },
                ],
                ..WorkspaceState::default()
            },
        );
        let events = WorkspaceEvents::new(None, Arc::clone(&workspace_states));
        let transport = Transport(Arc::clone(&host));

        // Same-workspace tab switch: single `list-contexts`, zero storage writes,
        // and history is not even dirtied.
        activate_tab_for_client(&events, &transport, tab_b.id, client)
            .await
            .unwrap();
        assert_eq!(host.list_contexts_calls.load(Ordering::Relaxed), 1);
        assert_eq!(host.storage_set_calls.load(Ordering::Relaxed), 0);
        assert!(!events.persistence.is_dirty());

        // Cross-workspace tab switch: still only one `list-contexts`, zero
        // synchronous storage writes, and history is marked dirty for async flush.
        activate_tab_for_client(&events, &transport, tab_c.id, client)
            .await
            .unwrap();
        assert_eq!(host.list_contexts_calls.load(Ordering::Relaxed), 2);
        assert_eq!(host.storage_set_calls.load(Ordering::Relaxed), 0);
        assert!(events.persistence.is_dirty());

        // Explicit flush (as on deactivation) persists the latest navigation history.
        let state = workspace_states.get().unwrap();
        assert!(
            events
                .persistence
                .flush_if_dirty(&state, &transport)
                .await
                .unwrap()
        );
        assert_eq!(host.storage_set_calls.load(Ordering::Relaxed), 1);
        assert!(!events.persistence.is_dirty());
        let saved: NavigationHistory =
            serde_json::from_slice(&host.storage.lock().unwrap()[HISTORY_KEY]).unwrap();
        assert_eq!(saved.active_by_client.get(&client), Some(&other_ws));
        assert_eq!(saved.previous_by_client.get(&client), Some(&default_ws));

        // Repeated flush with no new changes is a no-op.
        assert!(
            !events
                .persistence
                .flush_if_dirty(&state, &transport)
                .await
                .unwrap()
        );
        assert_eq!(host.storage_set_calls.load(Ordering::Relaxed), 1);
    }

    #[switchy_async::test]
    async fn only_a_server_without_workspaces_writes_the_catalog_when_it_starts() {
        let host = Arc::new(MockHost::new(Uuid::from_u128(1), Vec::new()));
        let transport = Transport(Arc::clone(&host));

        let first = super::load_or_create_catalog(&transport).await.unwrap();
        assert_eq!(first, vec![super::default_workspace()]);
        assert_eq!(host.storage_set_calls.load(Ordering::Relaxed), 1);

        assert_eq!(
            super::load_or_create_catalog(&transport).await.unwrap(),
            first
        );
        assert_eq!(host.storage_set_calls.load(Ordering::Relaxed), 1);
    }

    /// A server that starts without its workspaces has just written the default one when the saved
    /// ones are restored into it: they join it, and the next start finds them all.
    #[switchy_async::test]
    async fn workspaces_restored_beside_a_new_default_one_are_there_at_the_next_start() {
        let host = Arc::new(MockHost::new(Uuid::from_u128(1), Vec::new()));
        let transport = Transport(Arc::clone(&host));
        let mut state = WorkspaceState {
            records: super::load_or_create_catalog(&transport).await.unwrap(),
            ..WorkspaceState::default()
        };
        let work = WorkspaceRecord {
            id: Uuid::from_u128(7),
            name: "work".into(),
            session: Session::default(),
        };
        state.records = state.with_saved(vec![work.clone(), super::default_workspace()]);
        assert_eq!(state.records, [super::default_workspace(), work]);

        super::save_catalog(&transport, &state.records)
            .await
            .unwrap();
        let writes = host.storage_set_calls.load(Ordering::Relaxed);
        let next = super::load_or_create_catalog(&transport).await.unwrap();
        assert_eq!(next, state.records);
        assert_eq!(host.storage_set_calls.load(Ordering::Relaxed), writes);
    }

    #[switchy_async::test]
    async fn background_history_writer_coalesces_rapid_workspace_switches() {
        let client = Uuid::from_u128(1);
        let ws_a = Uuid::nil();
        let ws_b = Uuid::from_u128(2);
        let ws_c = Uuid::from_u128(3);
        let host = Arc::new(MockHost::new(
            client,
            vec![context(10, ws_a), context(20, ws_b), context(30, ws_c)],
        ));
        let workspace_states = Arc::new(StateSlot::default());
        install_workspace_state(
            &workspace_states,
            WorkspaceState {
                records: vec![
                    WorkspaceRecord {
                        id: ws_a,
                        name: DEFAULT_WORKSPACE_NAME.into(),
                        session: Session::default(),
                    },
                    WorkspaceRecord {
                        id: ws_b,
                        name: "b".into(),
                        session: Session::default(),
                    },
                    WorkspaceRecord {
                        id: ws_c,
                        name: "c".into(),
                        session: Session::default(),
                    },
                ],
                ..WorkspaceState::default()
            },
        );
        let events = WorkspaceEvents::new(None, Arc::clone(&workspace_states));
        let transport = Transport(Arc::clone(&host));
        let state = workspace_states.get().unwrap();
        let (stop_tx, mut stop_rx) = switchy_async::sync::watch::channel(false);
        let writer = switchy_async::task::spawn({
            let state = Arc::clone(&state);
            let persistence = Arc::clone(&events.persistence);
            let transport = transport.clone();
            async move {
                switchy_async::select! {
                    _ = stop_rx.changed() => {}
                    () = run_history_writer_loop(
                        state,
                        persistence,
                        transport,
                        std::time::Duration::from_millis(40),
                    ) => {}
                }
            }
        });

        // Rapid burst of 3 workspace switches: none blocks on storage.
        for target in [20_u128, 30, 20] {
            activate_tab_for_client(&events, &transport, Uuid::from_u128(target), client)
                .await
                .unwrap();
        }
        assert_eq!(host.storage_set_calls.load(Ordering::Relaxed), 0);

        // After the debounce window, all 3 switches coalesce into a single write.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while events.persistence.is_dirty() && std::time::Instant::now() < deadline {
            switchy_async::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let _ = stop_tx.send(true);
        let _ = writer.await;

        assert!(!events.persistence.is_dirty());
        assert_eq!(host.storage_set_calls.load(Ordering::Relaxed), 1);
        let saved: NavigationHistory =
            serde_json::from_slice(&host.storage.lock().unwrap()[HISTORY_KEY]).unwrap();
        assert_eq!(saved.active_by_client.get(&client), Some(&ws_b));
        assert_eq!(saved.previous_by_client.get(&client), Some(&ws_c));
    }
}

#[cfg(test)]
mod definition_contract_tests {
    #[test]
    fn explicit_contract_versions_preserve_service_wire_routes() {
        let definition = super::plugin_definition();
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .unwrap();
        definition.validate().unwrap();
        assert_eq!(definition.metadata.plugin_id, manifest.id);
        assert_eq!(definition.metadata.version, manifest.version);
        assert_eq!(definition.metadata.roles, manifest.component_roles);
        let declared: std::collections::BTreeSet<_> = manifest
            .contracts
            .iter()
            .map(|contract| (&contract.interface_id, contract.major, contract.minor))
            .collect();
        let embedded: std::collections::BTreeSet<_> = definition
            .metadata
            .contracts
            .iter()
            .map(|contract| (&contract.interface_id, contract.major, contract.minor))
            .collect();
        assert_eq!(embedded, declared);
        let services = definition.declarations().unwrap().services;
        for service in services {
            let contract = definition
                .metadata
                .contracts
                .iter()
                .find(|contract| contract.interface_id == service.interface_id)
                .expect("every retained route requires explicit compatibility metadata");
            assert_eq!((contract.major, contract.minor), (1, 0));
        }
    }
}

#[cfg(test)]
mod participant_contribution_tests {
    use super::participant;

    /// The package's BPDL `contribute snapshot.participant@1` names the
    /// participants this plugin serves, so the snapshot plugin routes their
    /// payloads back to it.
    #[test]
    fn the_bpdl_contribution_names_the_served_participants() {
        let data = bmux_plugin_sdk::author::manifest_contribution::<participant::Point>(
            crate::declaration::PLUGIN_MANIFEST,
        )
        .expect("participant contribution");
        assert_eq!(data.participants, [crate::snapshot::ID.as_str()]);
    }
}
