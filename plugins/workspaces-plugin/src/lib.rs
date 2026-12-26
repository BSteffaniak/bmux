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
        },
    }
}

mod snapshot;

use bmux_clients_plugin_api::clients_state;
use bmux_contexts_plugin_api::{contexts_activation_v1, contexts_commands, contexts_state};
use bmux_plugin::EventBus;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::definition::{PluginFuture, PluginHostServices};
use bmux_plugin_sdk::{
    EXIT_OK, HostServiceOwnedRequest, NativeCommandContext, PluginCommandError, ServiceKind,
    StorageGetRequest, StorageGetResponse, StorageKey, StorageSetRequest, TypedDispatchClient,
};
use bmux_snapshot_plugin_api::extension_points::participant_v1 as participant;
use bmux_tabs_plugin_api::tabs_placement_v1;
use bmux_workspaces_plugin_api::workspaces_commands::{WorkspaceAck, WorkspaceCommandError};
use bmux_workspaces_plugin_api::workspaces_events::{self, WorkspaceEvent};
use bmux_workspaces_plugin_api::workspaces_state::{
    WorkspaceQueryError, WorkspaceSelector, WorkspaceSummary,
};
use declaration::provides::{
    workspaces_activation_v1::v1::WorkspacesActivationV1,
    workspaces_commands::v1::WorkspacesCommands, workspaces_state::v1::WorkspacesState,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use switchy_uuid::Uuid;

const DEFAULT_WORKSPACE_NAME: &str = "default";
const DEFAULT_WORKSPACE_ATTRIBUTE: &str = "default";
const SELECTED_CONTEXT_OUTCOME_KEY: &str = "bmux.contexts.selected_context_id";
const ACTIVE_BY_CLIENT_KEY: &str = "workspaces.active_by_client";
const PREVIOUS_BY_CLIENT_KEY: &str = "workspaces.previous_by_client";

const HISTORY_KEY: &str = "workspaces.navigation_history.v1";

/// Debounce window for coalescing rapid workspace navigation history writes so
/// tab clicks and workspace switches never block on synchronous `fsync()`.
const HISTORY_PERSIST_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(300);

const STORAGE_CAPABILITY: &str = "bmux.storage";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NavigationHistory {
    version: u32,
    active_by_client: HashMap<Uuid, Uuid>,
    previous_by_client: HashMap<Uuid, Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct WorkspaceRecord {
    id: Uuid,
    name: String,
}

#[derive(Debug, Default)]
struct WorkspaceState {
    records: Vec<WorkspaceRecord>,
    active_by_client: HashMap<Uuid, Uuid>,
    previous_by_client: HashMap<Uuid, Uuid>,
    selected_context_by_client_workspace: HashMap<(Uuid, Uuid), Uuid>,
}

impl WorkspaceState {
    fn ensure_default(&mut self) {
        if self.records.is_empty() {
            self.records.push(WorkspaceRecord {
                id: Uuid::nil(),
                name: DEFAULT_WORKSPACE_NAME.to_string(),
            });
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

    fn active_id(&self, client_id: Uuid) -> Uuid {
        self.active_by_client
            .get(&client_id)
            .copied()
            .filter(|id| self.records.iter().any(|workspace| workspace.id == *id))
            .unwrap_or_else(Uuid::nil)
    }

    fn select(&mut self, client_id: Uuid, workspace_id: Uuid) -> bool {
        let current = self.active_id(client_id);
        if current != workspace_id {
            self.previous_by_client.insert(client_id, current);
            self.active_by_client.insert(client_id, workspace_id);
            return true;
        }
        false
    }

    fn remove(&mut self, workspace_id: Uuid) -> Uuid {
        let fallback_id = self
            .records
            .iter()
            .find(|record| record.id != workspace_id)
            .map(|record| record.id);
        let fallback_id = if let Some(fallback_id) = fallback_id {
            fallback_id
        } else {
            let replacement_id = Uuid::new_v4();
            self.records.push(WorkspaceRecord {
                id: replacement_id,
                name: DEFAULT_WORKSPACE_NAME.to_string(),
            });
            replacement_id
        };
        self.records.retain(|record| record.id != workspace_id);
        for active in self.active_by_client.values_mut() {
            if *active == workspace_id {
                *active = fallback_id;
            }
        }
        for previous in self.previous_by_client.values_mut() {
            if *previous == workspace_id {
                *previous = fallback_id;
            }
        }
        fallback_id
    }

    fn navigation_history(&self) -> NavigationHistory {
        NavigationHistory {
            version: 1,
            active_by_client: self.active_by_client.clone(),
            previous_by_client: self.previous_by_client.clone(),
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
        let history = {
            let guard = state.read().map_err(|_| lock_poisoned())?;
            guard.navigation_history()
        };
        save_navigation_history(host, &history).await?;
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
        let history = {
            let guard = state.read().map_err(|_| lock_poisoned())?;
            guard.navigation_history()
        };
        save_navigation_history(host, &history).await?;
        self.persisted_gen.fetch_max(target_gen, Ordering::Release);
        Ok(())
    }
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
            snapshot_changes: None,
        }
    }

    /// The stored catalog changed.
    fn catalog_changed(&self) {
        if let Some(changes) = &self.snapshot_changes {
            changes.signal();
        }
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
    events: std::sync::RwLock<WorkspaceEvents>,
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
    slot: &std::sync::RwLock<T>,
) -> std::result::Result<std::sync::RwLockWriteGuard<'_, T>, PluginCommandError> {
    slot.write()
        .map_err(|_| PluginCommandError::failed("plugin state lock poisoned"))
}

impl Plugin for WorkspacesPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn WorkspacesState>()
            .provide::<dyn WorkspacesCommands>()
            .provide::<dyn WorkspacesActivationV1>()
            .commands::<dyn declaration::Commands>()
            // The snapshot plugin saves and restores the workspace catalog
            // through its participant point, in either packaging mode.
            .extend::<participant::Point>();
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
        let records = load_catalog(&host)
            .await
            .map_err(PluginCommandError::failed)?;
        let history = load_navigation_history(&host)
            .await
            .map_err(PluginCommandError::failed)?;
        let mut state = WorkspaceState {
            records,
            active_by_client: history.active_by_client,
            previous_by_client: history.previous_by_client,
            selected_context_by_client_workspace: HashMap::new(),
        };
        state.ensure_default();
        save_catalog(&host, &state.records)
            .await
            .map_err(|error| PluginCommandError::failed(format!("{error:?}")))?;
        let state = Arc::new(RwLock::new(state));
        self.snapshot
            .install(snapshot::participant(&context, Arc::clone(&state)))?;
        events.states.install(&state);
        if let Some(bus) = &events.bus {
            bus.register_channel::<WorkspaceEvent>(workspaces_events::EVENT_KIND);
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
        events
            .persistence
            .flush_if_dirty(&state, &host)
            .await
            .map_err(|error| PluginCommandError::failed(format!("{error:?}")))?;
        Ok(())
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
        Ok(cycle_workspace(&self.events(), &host, 1).await)
    }

    async fn prev_workspace(&self, cx: &Call) -> CommandResult {
        let host = cx.require_host("prev-workspace")?.clone();
        Ok(cycle_workspace(&self.events(), &host, -1).await)
    }

    async fn last_workspace(&self, cx: &Call) -> CommandResult {
        let host = cx.require_host("last-workspace")?.clone();
        Ok(last_workspace(&self.events(), &host).await)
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

fn validate_name(name: Option<String>, ordinal: usize) -> Result<String, WorkspaceCommandError> {
    let name = name.unwrap_or_else(|| format!("workspace-{ordinal}"));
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
) -> Result<Uuid, WorkspaceCommandError> {
    contexts_commands::v1::Client::remote(host.clone())
        .create_context(
            Some("tab-1".to_string()),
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

fn effective_workspace(
    selection: Option<Uuid>,
    contexts: &[contexts_state::ContextSummary],
    history: Uuid,
) -> Result<Uuid, String> {
    selection.map_or(Ok(history), |id| {
        contexts
            .iter()
            .find(|context| context.id == id)
            .map(context_workspace_id)
            .ok_or_else(|| {
                "selected context is unavailable; workspace selection requires recovery".to_string()
            })
    })
}

async fn selected_workspace(
    host: &impl Host,
    contexts: &[contexts_state::ContextSummary],
    caller_client_id: Option<Uuid>,
    history: Uuid,
) -> Result<Uuid, String> {
    let Some(caller_id) = caller_client_id else {
        return Ok(history);
    };
    let summary = clients_state::v1::Client::remote(host.clone())
        .current_client()
        .await
        .map_err(|error| format!("reading authoritative client selection: {error}"))?
        .map_err(|error| format!("reading authoritative client selection: {error:?}"))?;
    if summary.id != caller_id {
        return Err("client selection identity mismatch".to_string());
    }
    effective_workspace(summary.selected_context_id, contexts, history)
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
            caller_client_id.map_or_else(Uuid::nil, |id| guard.active_id(id)),
        )
    };
    let active = selected_workspace(host, &contexts, caller_client_id, history).await?;
    if !records.iter().any(|record| record.id == active) {
        return Err("selected workspace is unavailable; recovery required".to_string());
    }
    Ok(records
        .iter()
        .map(|workspace| WorkspaceSummary {
            id: workspace.id,
            name: workspace.name.clone(),
            tab_ids: contexts
                .iter()
                .filter(|context| context_workspace_id(context) == workspace.id)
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
    let record = {
        let _writes = events.writes.lock().await;
        let name = {
            let guard = state.read().map_err(|_| lock_poisoned())?;
            validate_name(name, guard.records.len().saturating_add(1))?
        };
        let record = WorkspaceRecord {
            id: Uuid::new_v4(),
            name,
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
    let (id, name, records) = {
        let mut guard = state.write().map_err(|_| lock_poisoned())?;
        let id = guard
            .resolve(selector)
            .map(|record| record.id)
            .ok_or(WorkspaceCommandError::NotFound)?;
        let name = validate_name(Some(name), guard.records.len())?;
        let record = guard
            .records
            .iter_mut()
            .find(|record| record.id == id)
            .ok_or(WorkspaceCommandError::NotFound)?;
        record.name.clone_from(&name);
        (id, name, guard.records.clone())
    };
    save_catalog(host, &records).await?;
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

async fn kill_workspace(
    events: &WorkspaceEvents,
    host: &impl Host,
    selector: &WorkspaceSelector,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    let contexts = list_contexts(host)
        .await
        .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
    let state = events
        .state()
        .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
    let (id, fallback_id, records) = {
        let _writes = events.writes.lock().await;
        let (id, fallback_id, records) = {
            let mut guard = state.write().map_err(|_| lock_poisoned())?;
            let id = guard
                .resolve(selector)
                .map(|record| record.id)
                .ok_or(WorkspaceCommandError::NotFound)?;
            let fallback_id = guard.remove(id);
            (id, fallback_id, guard.records.clone())
        };
        events.persistence.mark_dirty();
        events.persistence.save_immediately(&state, host).await?;
        (id, fallback_id, records)
    };
    for context in contexts
        .iter()
        .filter(|context| context_workspace_id(context) == id)
    {
        set_context_workspace(host, context, fallback_id).await?;
    }
    save_catalog(host, &records).await?;
    events.catalog_changed();
    events.emit(WorkspaceEvent::Removed { workspace_id: id });
    Ok(WorkspaceAck {
        id,
        selected_context_id: None,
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
    workspace_id: Uuid,
) -> Option<Uuid> {
    contexts
        .iter()
        .find(|context| context_workspace_id(context) == workspace_id)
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
    let workspace_id = context_workspace_id(target);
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
    let current_context = contexts_state::v1::Client::remote(host.clone())
        .current_context()
        .await
        .ok()
        .flatten();
    let (workspace_id, remembered) = {
        let mut guard = state.write().map_err(|_| lock_poisoned())?;
        if let Some(context) = current_context {
            guard
                .selected_context_by_client_workspace
                .insert((client_id, context_workspace_id(&context)), context.id);
        }
        let workspace_id = guard
            .resolve(selector)
            .map(|record| record.id)
            .ok_or(WorkspaceCommandError::NotFound)?;
        let remembered = if exact_context_id.is_some() {
            None
        } else {
            guard
                .selected_context_by_client_workspace
                .get(&(client_id, workspace_id))
                .copied()
                .filter(|id| {
                    contexts.iter().any(|context| {
                        context.id == *id && context_workspace_id(context) == workspace_id
                    })
                })
        };
        (workspace_id, remembered)
    };
    let context_id = if let Some(id) = exact_context_id {
        if !contexts
            .iter()
            .any(|context| context.id == id && context_workspace_id(context) == workspace_id)
        {
            return Err(WorkspaceCommandError::NotFound);
        }
        id
    } else {
        match remembered.or_else(|| most_recent_context_in_workspace(&contexts, workspace_id)) {
            Some(id) => id,
            None => create_workspace_context(host, workspace_id).await?,
        }
    };
    if exact_context_id.is_some() {
        activate_exact_target(host, context_id).await?;
    } else {
        select_context(host, context_id).await?;
    }
    let history_changed = {
        let mut guard = state.write().map_err(|_| lock_poisoned())?;
        guard.select(client_id, workspace_id)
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

/// The workspace `offset` places away from the client's active one,
/// wrapping at either end.
fn cycle_target(events: &WorkspaceEvents, client_id: Uuid, offset: isize) -> Result<Uuid, String> {
    let state = events.state()?;
    let guard = state
        .read()
        .map_err(|_| "workspace state lock poisoned".to_string())?;
    let current = guard.active_id(client_id);
    let index = guard
        .records
        .iter()
        .position(|record| record.id == current)
        .unwrap_or(0);
    let len = guard.records.len();
    let target = if offset < 0 {
        index
            .checked_sub(1)
            .unwrap_or_else(|| len.saturating_sub(1))
    } else {
        index.saturating_add(1) % len
    };
    Ok(guard.records[target].id)
}

async fn cycle_workspace(
    events: &WorkspaceEvents,
    host: &impl Host,
    offset: isize,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    let client_id = client_id(resolve_client_id(host).await)?;
    let target = cycle_target(events, client_id, offset)
        .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
    switch_workspace_for_client(
        events,
        host,
        &WorkspaceSelector {
            id: Some(target),
            name: None,
        },
        client_id,
    )
    .await
}

fn previous_workspace(
    events: &WorkspaceEvents,
    client_id: Uuid,
) -> Result<Uuid, WorkspaceCommandError> {
    let state = events
        .state()
        .map_err(|reason| WorkspaceCommandError::Failed { reason })?;
    state
        .read()
        .map_err(|_| lock_poisoned())?
        .previous_by_client
        .get(&client_id)
        .copied()
        .ok_or(WorkspaceCommandError::NoPreviousWorkspace)
}

async fn last_workspace(
    events: &WorkspaceEvents,
    host: &impl Host,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
    let client_id = client_id(resolve_client_id(host).await)?;
    let previous = previous_workspace(events, client_id)?;
    switch_workspace_for_client(
        events,
        host,
        &WorkspaceSelector {
            id: Some(previous),
            name: None,
        },
        client_id,
    )
    .await
}

async fn move_tab(
    events: &WorkspaceEvents,
    host: &impl Host,
    context_id: Uuid,
    selector: &WorkspaceSelector,
) -> Result<WorkspaceAck, WorkspaceCommandError> {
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

async fn load_client_workspace_map(
    host: &impl Host,
    key: &str,
) -> Result<HashMap<Uuid, Uuid>, String> {
    storage_get(
        host,
        StorageKey::new(key).map_err(|error| error.to_string())?,
    )
    .await?
    .map_or_else(
        || Ok(HashMap::new()),
        |value| serde_json::from_slice(&value).map_err(|error| error.to_string()),
    )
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
    let ack = match context.command.as_str() {
        "list-workspaces" => {
            for workspace in
                list_workspaces_for_client(events, host, context.caller_client_id).await?
            {
                println!("{}\t{}", workspace.id, workspace.name);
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
        "next-workspace" => command_cycle(events, host, context, 1).await?,
        "prev-workspace" => command_cycle(events, host, context, -1).await?,
        "last-workspace" => {
            let client_id = command_client_id(context)?;
            let previous = previous_workspace(events, client_id).map_err(|error| match error {
                WorkspaceCommandError::NoPreviousWorkspace => "no previous workspace".to_string(),
                WorkspaceCommandError::Failed { reason } => reason,
                other => format!("{other:?}"),
            })?;
            switch_workspace_for_client(
                events,
                host,
                &WorkspaceSelector {
                    id: Some(previous),
                    name: None,
                },
                client_id,
            )
            .await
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
    .map_err(|error| format!("{error:?}"))?;
    record_outcome(cx, &ack);
    Ok(())
}

fn command_client_id(context: &NativeCommandContext) -> Result<Uuid, String> {
    context
        .caller_client_id
        .ok_or_else(|| "workspace operation requires caller client id".to_string())
}

async fn command_cycle(
    events: &WorkspaceEvents,
    host: &impl Host,
    context: &NativeCommandContext,
    offset: isize,
) -> Result<Result<WorkspaceAck, WorkspaceCommandError>, String> {
    let client_id = command_client_id(context)?;
    let target = cycle_target(events, client_id, offset)?;
    Ok(switch_workspace_for_client(
        events,
        host,
        &WorkspaceSelector {
            id: Some(target),
            name: None,
        },
        client_id,
    )
    .await)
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

fn record_outcome(cx: &Call, ack: &WorkspaceAck) {
    if let Some(context_id) = ack.selected_context_id {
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
        let state = std::sync::RwLock::new(state);
        let result = super::persist_new_workspace(
            &Transport(std::sync::Arc::new(FailingStorage)),
            &state,
            super::WorkspaceRecord {
                id: switchy_uuid::Uuid::new_v4(),
                name: "new".into(),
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
    use std::collections::BTreeMap;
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

    struct MockHost {
        current_client_id: Mutex<Uuid>,
        contexts: Mutex<Vec<contexts_state::ContextSummary>>,
        selected_contexts: Mutex<Vec<Uuid>>,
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
                            selected_context_id: None,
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
                        self.selected_contexts
                            .lock()
                            .unwrap()
                            .push(request.context_id);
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
                        self.selected_contexts
                            .lock()
                            .expect("selected contexts lock should succeed")
                            .push(id);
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
                        let mut contexts = self.contexts.lock().unwrap();
                        let context = contexts
                            .iter_mut()
                            .find(|context| context.id == request.context_id)
                            .unwrap();
                        context
                            .attributes
                            .insert("workspace".into(), request.workspace_id.to_string());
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
        });

        state.select(first_client, workspace_id);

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
            most_recent_context_in_workspace(&[first.clone(), second], workspace_id),
            Some(first.id)
        );
    }

    #[test]
    fn command_outcome_records_selected_context_for_attach() {
        let context_id = Uuid::from_u128(42);
        let call = Call::detached().with_outcome();
        record_outcome(
            &call,
            &WorkspaceAck {
                id: Uuid::from_u128(2),
                selected_context_id: Some(context_id),
            },
        );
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
            serde_json::to_vec(&HashMap::from([(Uuid::from_u128(1), Uuid::from_u128(4))])).unwrap();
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

    #[test]
    fn effective_workspace_follows_selected_context_not_saved_history() {
        let other = Uuid::from_u128(4);
        let target = context(100, other);
        assert_eq!(
            effective_workspace(Some(target.id), std::slice::from_ref(&target), Uuid::nil())
                .unwrap(),
            other
        );
        assert!(effective_workspace(Some(target.id), &[], Uuid::nil()).is_err());
        let moved = context(100, Uuid::nil());
        assert_eq!(
            effective_workspace(Some(target.id), &[moved], other).unwrap(),
            Uuid::nil()
        );
        assert_eq!(effective_workspace(None, &[], other).unwrap(), other);
    }

    #[test]
    fn client_selection_maps_round_trip_through_storage() {
        let client_id = Uuid::from_u128(1);
        let workspace_id = Uuid::from_u128(2);
        let values = HashMap::from([(client_id, workspace_id)]);
        let encoded = serde_json::to_vec(&values).expect("selection map should encode");
        let decoded: HashMap<Uuid, Uuid> =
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
            records: vec![
                WorkspaceRecord {
                    id: removed,
                    name: "removed".to_string(),
                },
                WorkspaceRecord {
                    id: fallback,
                    name: "fallback".to_string(),
                },
            ],
            active_by_client: HashMap::from([(first_client, removed), (second_client, fallback)]),
            previous_by_client: HashMap::from([(first_client, fallback), (second_client, removed)]),
            selected_context_by_client_workspace: HashMap::new(),
        };

        let actual_fallback = state.remove(removed);

        assert_eq!(actual_fallback, fallback);
        assert!(state.active_by_client.values().all(|id| *id == fallback));
        assert!(state.previous_by_client.values().all(|id| *id == fallback));
    }

    #[test]
    fn removing_only_workspace_creates_replacement_and_repairs_clients() {
        let removed = Uuid::from_u128(10);
        let client = Uuid::from_u128(1);
        let mut state = WorkspaceState {
            records: vec![WorkspaceRecord {
                id: removed,
                name: "only".to_string(),
            }],
            active_by_client: HashMap::from([(client, removed)]),
            previous_by_client: HashMap::from([(client, removed)]),
            selected_context_by_client_workspace: HashMap::new(),
        };
        let replacement = state.remove(removed);

        assert_ne!(replacement, removed);
        assert_eq!(state.records[0].id, replacement);
        assert_eq!(state.records[0].name, DEFAULT_WORKSPACE_NAME);
        assert_eq!(state.records.len(), 1);
        assert_eq!(state.active_id(client), replacement);
        assert_eq!(state.previous_by_client.get(&client), Some(&replacement));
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
                    },
                    WorkspaceRecord {
                        id: other,
                        name: "workspace-4".into(),
                    },
                ],
                selected_context_by_client_workspace: HashMap::from([(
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
                    },
                    WorkspaceRecord {
                        id: second_workspace,
                        name: "second".to_string(),
                    },
                ],
                active_by_client: HashMap::new(),
                previous_by_client: HashMap::new(),
                selected_context_by_client_workspace: HashMap::new(),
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
                    },
                    WorkspaceRecord {
                        id: removed_workspace,
                        name: "removed".to_string(),
                    },
                ],
                active_by_client: HashMap::from([
                    (deleting_client, fallback_workspace),
                    (viewing_client, removed_workspace),
                ]),
                previous_by_client: HashMap::from([
                    (deleting_client, removed_workspace),
                    (viewing_client, fallback_workspace),
                ]),
                selected_context_by_client_workspace: HashMap::new(),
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
                    },
                    WorkspaceRecord {
                        id: other_ws,
                        name: "other".into(),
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
                    },
                    WorkspaceRecord {
                        id: ws_b,
                        name: "b".into(),
                    },
                    WorkspaceRecord {
                        id: ws_c,
                        name: "c".into(),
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
