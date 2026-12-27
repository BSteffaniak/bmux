//! bmux sessions plugin — typed owner of session lifecycle.
//!
//! Provides typed services for other plugins and attach-side callers
//! to list, create, kill, and select sessions.
//!
//! The plugin's typed and byte-dispatch surfaces both reach the
//! server's session state directly via the IPC kernel-bridge escape
//! hatch (`ServiceCaller::execute_kernel_request`). This avoids a
//! cycle that would otherwise happen if the plugin's handlers tried
//! to reach their own state through the typed service layer.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_sessions_plugin_api::export_schema,
            crate_path: ::bmux_sessions_plugin_api,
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

// `SessionManager` is owned and constructed by this plugin, held by its
// activated instance; other plugins reach it only through the typed
// services below.
mod cli;
pub mod session_manager;
pub use session_manager::SessionManager;

use bmux_plugin::EventBus;
use bmux_plugin_sdk::author::{self, Activation, Call, Declarations, Plugin};
use bmux_plugin_sdk::host_points::extension_points::connections_v1 as connections;
use bmux_plugin_sdk::host_points::extension_points::lifecycle_v1 as lifecycle;
use bmux_plugin_sdk::host_points::host_lifecycle_types::ShutdownPhase;
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::{
    PluginEventKind, StatefulPlugin, StatefulPluginError, StatefulPluginHandle,
    StatefulPluginResult, StatefulPluginSnapshot,
};
use bmux_session_models::{
    ClientId, Session, SessionId, SessionInfo, SessionSelector as PrimitiveSessionSelector,
};
use bmux_session_state::{SessionManagerReader, SessionManagerSnapshot, SessionManagerWriter};
use bmux_sessions_plugin_api::sessions_commands::{
    self, KillSessionError, NewSessionError, ReconcileError, RenameSessionError,
    SelectSessionError, SessionAck,
};
use bmux_sessions_plugin_api::sessions_events::{self, SessionEvent};
use bmux_sessions_plugin_api::sessions_state::{
    self, SessionQueryError, SessionSelector as StateSessionSelector, SessionSummary,
};
use bmux_sessions_plugin_api::{sessions_program_v1, sessions_records_v1, sessions_spawn_v1};
use bmux_snapshot_plugin_api::extension_points::participant_v1 as participant;
use bmux_snapshot_runtime::SavedState;
use std::collections::BTreeMap;
use std::future::Future;
use switchy_thread::sync::{Arc, RwLock};

const COMMAND_OUTCOME_SELECTED_CONTEXT_ID_KEY: &str = "bmux.contexts.selected_context_id";

/// Adapter wrapping the plugin's `Arc<SavedState<SessionManager>>` and
/// implementing the domain-agnostic [`SessionManagerReader`] +
/// [`SessionManagerWriter`] traits from `bmux_session_state`, through
/// which the snapshot participant saves and restores it.
struct SessionManagerAdapter {
    inner: Arc<SavedState<SessionManager>>,
}

impl SessionManagerAdapter {
    fn with_read<T>(&self, f: impl FnOnce(&SessionManager) -> T, fallback: T) -> T {
        self.inner.read().map_or(fallback, |guard| f(&guard))
    }

    fn with_write<T>(&self, f: impl FnOnce(&mut SessionManager) -> T, fallback: T) -> T {
        self.inner
            .write()
            .map_or(fallback, |mut guard| f(&mut guard))
    }
}

impl SessionManagerReader for SessionManagerAdapter {
    fn list_sessions(&self) -> Vec<SessionInfo> {
        self.with_read(SessionManager::list_sessions, Vec::<SessionInfo>::new())
    }

    fn get_session(&self, session_id: SessionId) -> Option<Session> {
        self.with_read(|mgr| mgr.get_session(&session_id).cloned(), None)
    }

    fn contains(&self, session_id: SessionId) -> bool {
        self.with_read(|mgr| mgr.get_session(&session_id).is_some(), false)
    }
}

impl SessionManagerWriter for SessionManagerAdapter {
    fn create_session(&self, name: Option<String>) -> bmux_error::Result<SessionId> {
        self.inner
            .write()
            .map_err(|_| bmux_error::err!("session-manager lock poisoned"))?
            .create_session(name)
    }

    fn insert_session(&self, session: Session) -> bmux_error::Result<()> {
        self.inner
            .write()
            .map_err(|_| bmux_error::err!("session-manager lock poisoned"))?
            .insert_session(session)
    }

    fn rename_session(&self, session_id: SessionId, name: String) -> bmux_error::Result<()> {
        self.inner
            .write()
            .map_err(|_| bmux_error::err!("session-manager lock poisoned"))?
            .rename_session(session_id, name)
    }

    fn remove_session(&self, session_id: SessionId) -> bmux_error::Result<()> {
        self.inner
            .write()
            .map_err(|_| bmux_error::err!("session-manager lock poisoned"))?
            .remove_session(&session_id)
    }

    fn add_client(&self, session_id: SessionId, client_id: ClientId) {
        self.with_write(
            |mgr| {
                if let Some(session) = mgr.get_session_mut(&session_id) {
                    session.add_client(client_id);
                }
            },
            (),
        );
    }

    fn remove_client(&self, session_id: SessionId, client_id: &ClientId) {
        self.with_write(
            |mgr| {
                if let Some(session) = mgr.get_session_mut(&session_id) {
                    session.remove_client(client_id);
                }
            },
            (),
        );
    }

    fn snapshot(&self) -> SessionManagerSnapshot {
        self.with_read(
            |mgr| SessionManagerSnapshot(bmux_snapshot_runtime::Saved::saved(mgr)),
            SessionManagerSnapshot::default(),
        )
    }

    fn restore_snapshot(&self, snapshot: SessionManagerSnapshot) -> bmux_error::Result<()> {
        let mut manager = self
            .inner
            .write()
            .map_err(|_| bmux_error::err!("session-manager lock poisoned"))?;
        let running = manager.list_sessions().len();
        bmux_error::ensure!(
            running == 0,
            "{running} session(s) started meanwhile, and restoring would lose them"
        );
        manager.restore(snapshot.0);
        drop(manager);
        Ok(())
    }
}

// ── StatefulPlugin participant for persistence ─────────────────────

/// Stable id for the session-manager snapshot surface.
const SESSIONS_STATEFUL_ID: PluginEventKind =
    PluginEventKind::from_static("bmux.sessions/session-manager");

/// Current snapshot schema version for session-manager state.
const SESSIONS_STATEFUL_VERSION: u32 = 1;

/// Snapshot participant that serializes the plugin's [`SessionManager`]
/// via the domain-agnostic [`SessionManagerWriter::snapshot`] /
/// [`SessionManagerWriter::restore_snapshot`] hooks.
struct SessionsStatefulPlugin {
    writer: Arc<dyn SessionManagerWriter>,
}

impl StatefulPlugin for SessionsStatefulPlugin {
    fn id(&self) -> PluginEventKind {
        SESSIONS_STATEFUL_ID
    }

    fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
        let snap = self.writer.snapshot();
        let bytes =
            serde_json::to_vec(&snap).map_err(|err| StatefulPluginError::SnapshotFailed {
                plugin: SESSIONS_STATEFUL_ID.as_str().to_string(),
                details: err.to_string(),
            })?;
        Ok(StatefulPluginSnapshot::new(
            SESSIONS_STATEFUL_ID,
            SESSIONS_STATEFUL_VERSION,
            bytes,
        ))
    }

    fn validate_snapshot(&self, snapshot: &StatefulPluginSnapshot) -> StatefulPluginResult<()> {
        decode_sessions_snapshot(snapshot).map(|_| ())
    }

    fn restore_snapshot(&self, snapshot: StatefulPluginSnapshot) -> StatefulPluginResult<()> {
        self.writer
            .restore_snapshot(decode_sessions_snapshot(&snapshot)?)
            .map_err(|error| StatefulPluginError::RestoreFailed {
                plugin: SESSIONS_STATEFUL_ID.as_str().to_string(),
                details: format!("{error:#}"),
            })
    }
}

fn decode_sessions_snapshot(
    snapshot: &StatefulPluginSnapshot,
) -> StatefulPluginResult<SessionManagerSnapshot> {
    if snapshot.version != SESSIONS_STATEFUL_VERSION {
        return Err(StatefulPluginError::UnsupportedVersion {
            plugin: SESSIONS_STATEFUL_ID.as_str().to_string(),
            version: snapshot.version,
            expected: vec![SESSIONS_STATEFUL_VERSION],
        });
    }
    serde_json::from_slice(&snapshot.bytes).map_err(|err| StatefulPluginError::RestoreFailed {
        plugin: SESSIONS_STATEFUL_ID.as_str().to_string(),
        details: err.to_string(),
    })
}

fn primitive_selector(selector: &StateSessionSelector) -> Option<PrimitiveSessionSelector> {
    if let Some(id) = selector.id {
        return Some(PrimitiveSessionSelector::ById(id));
    }
    selector
        .name
        .as_ref()
        .map(|name| PrimitiveSessionSelector::ByName(name.clone()))
}

/// This activation's session event publisher. Without a host-supplied bus
/// (for example a dynamic artifact) events are dropped, never routed to a
/// process-wide bus.
#[derive(Clone, Default)]
struct SessionEvents(Option<Arc<EventBus>>);

impl SessionEvents {
    fn emit(&self, event: SessionEvent) {
        if let Some(bus) = &self.0 {
            let _ = bus.emit(&sessions_events::EVENT_KIND, event);
        }
    }
}

#[derive(Default)]
pub struct SessionsPlugin {
    /// The invoking CLI's terminal, when this activation runs its commands.
    terminal: RwLock<Option<bmux_plugin::host_ports::Route<bmux_session_terminal::TerminalClient>>>,
    events: RwLock<SessionEvents>,
    /// This activation's session records; none until activation.
    manager: RwLock<Option<Arc<SavedState<SessionManager>>>>,
    /// The session manager's snapshot participant.
    snapshot: bmux_snapshot_runtime::OwnParticipants,
}

impl Plugin for SessionsPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn sessions_state::v1::SessionsState>()
            .provide::<dyn sessions_commands::v1::SessionsCommands>()
            .provide::<dyn sessions_program_v1::v1::SessionsProgramV1>()
            .provide::<dyn sessions_spawn_v1::v1::SessionsSpawnV1>()
            .provide::<dyn sessions_records_v1::v1::SessionsRecordsV1>()
            .commands::<dyn declaration::Commands>()
            // The snapshot plugin saves and restores this state through its
            // participant point, in either packaging mode.
            .extend::<participant::Point>()
            // A client whose connection ended leaves every session, in
            // either packaging mode.
            .extend::<connections::Point>()
            // The host clears the session records once resources are
            // released, in either packaging mode.
            .extend::<lifecycle::Point>();
    }

    // Activation only creates state and channels; nothing to await.
    fn activate(&self, cx: &mut Activation) -> impl Future<Output = author::Result<()>> + Send {
        std::future::ready(self.activate_with(&cx.native_with_capabilities(), cx.host().ok()))
    }
}

// The behaviors are async by signature; leaving the sessions is a
// synchronous state change.
#[allow(clippy::unused_async_trait_impl)]
impl connections::Behavior for SessionsPlugin {
    async fn connected(
        &self,
        _cx: &Call,
        _client: ::switchy_uuid::Uuid,
        _principal: ::switchy_uuid::Uuid,
    ) -> author::Result<()> {
        Ok(())
    }

    async fn disconnected(&self, _cx: &Call, client: ::switchy_uuid::Uuid) -> author::Result<()> {
        let Some(state) = self.manager() else {
            return Ok(());
        };
        state
            .write()
            .map_err(|_| author::Error::failed("session manager lock poisoned"))?
            .remove_client_everywhere(&ClientId(client));
        Ok(())
    }

    async fn attached(&self, _cx: &Call, _client: ::switchy_uuid::Uuid) -> author::Result<bool> {
        Ok(false)
    }
}

// The behaviors are async by signature; clearing the records is a
// synchronous state change.
#[allow(clippy::unused_async_trait_impl)]
impl lifecycle::Behavior for SessionsPlugin {
    async fn startup(&self, _cx: &Call) -> author::Result<()> {
        Ok(())
    }

    /// Forget every session in the clear phase, after the runtimes that
    /// served them released their resources.
    async fn shutdown(&self, _cx: &Call, phase: ShutdownPhase) -> author::Result<()> {
        if phase != ShutdownPhase::Clear {
            return Ok(());
        }
        if let Some(state) = self.manager() {
            *state
                .write()
                .map_err(|_| author::Error::failed("session manager lock poisoned"))? =
                SessionManager::new();
        }
        Ok(())
    }
}

fn write<T>(
    slot: &RwLock<T>,
) -> std::result::Result<switchy_thread::sync::RwLockWriteGuard<'_, T>, PluginCommandError> {
    slot.write()
        .map_err(|_| PluginCommandError::failed("sessions plugin state lock poisoned"))
}

impl SessionsPlugin {
    fn events(&self) -> SessionEvents {
        self.events.read().map_or_default(|events| events.clone())
    }

    fn manager(&self) -> Option<Arc<SavedState<SessionManager>>> {
        self.manager.read().ok().and_then(|manager| manager.clone())
    }

    /// Create this activation's session state, persistence participant and
    /// event channel.
    fn activate_with(
        &self,
        context: &NativeLifecycleContext,
        host: Option<PluginHostServices>,
    ) -> std::result::Result<(), PluginCommandError> {
        *write(&self.events)? = SessionEvents(bmux_plugin::activation_event_bus(context));
        *write(&self.terminal)? = bmux_session_terminal::take(&context.capabilities);
        let state: Arc<SavedState<SessionManager>> = Arc::new(host.map_or_else(
            || SavedState::new(SessionManager::new()),
            |host| {
                let changes =
                    bmux_snapshot_runtime::changes_report!("sessions-snapshot-changes", host);
                SavedState::reporting(SessionManager::new(), move || changes.signal())
            },
        ));
        *write(&self.manager)? = Some(Arc::clone(&state));
        // The snapshot plugin drives save and restore over the records
        // through this participant on its schedule.
        let writer_for_snapshot: Arc<dyn SessionManagerWriter> =
            Arc::new(SessionManagerAdapter { inner: state });
        let stateful = StatefulPluginHandle::new(SessionsStatefulPlugin {
            writer: writer_for_snapshot,
        });
        self.snapshot.install(stateful)?;

        if let Some(bus) = &self.events().0 {
            bus.register_channel::<SessionEvent>(sessions_events::EVENT_KIND);
        }
        Ok(())
    }

    /// Run a standalone terminal command (attach, detach, kill) on the
    /// invoking CLI's terminal.
    async fn terminal_command(
        &self,
        name: &'static str,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        let terminal = self
            .terminal
            .read()
            .ok()
            .and_then(|terminal| terminal.clone());
        bmux_session_terminal::run(terminal, name, context).await
    }
}

// ── Generated command handlers ───────────────────────────────────────

impl declaration::Commands for SessionsPlugin {
    async fn new_session(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        run_new_session(cx, &context).await
    }

    async fn list_sessions(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        cli::list(cx, &context).await
    }

    async fn session_new(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        let name = context.arguments.first().cloned();
        cli::new(cx, &context, name).await
    }

    async fn kill_session(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.terminal_command("kill-session", context).await
    }

    async fn kill_all_sessions(
        &self,
        _cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.terminal_command("kill-all-sessions", context).await
    }

    async fn session_attach(
        &self,
        _cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.terminal_command("session-attach", context).await
    }

    async fn detach(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.terminal_command("detach", context).await
    }
}

async fn run_new_session(cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
    let name = option_value(&context.arguments, "name").or_else(|| {
        context
            .arguments
            .windows(2)
            .find_map(|v| (v[0] == "-n").then(|| v[1].clone()))
    });
    // With the plugin loaded the pre-migration top-level command
    // selected a context. Keep that behavior for omitted/flag names.
    if context.invocation_source.is_cli()
        && name.is_none()
        && let Some(positional) = context.arguments.first()
    {
        return cli::new(cx, context, Some(positional.clone())).await;
    }
    match new_session_with_context(cx, name).await {
        Ok(ack) => {
            record_selected_context_outcome(cx, ack.id);
            if context.invocation_source.is_cli() {
                println!("created session: {}", ack.id);
            }
            Ok(bmux_plugin_sdk::EXIT_OK)
        }
        Err(error) => Err(PluginCommandError::failed(format!(
            "new-session failed: {error:?}"
        ))),
    }
}

// ── Generated providers ──────────────────────────────────────────────
//
// Each provider method runs inside its invocation's callback entry, so the
// onward calls it awaits carry the invocation as their call-chain parent.

impl sessions_state::v1::SessionsState for SessionsPlugin {
    fn list_sessions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<Vec<SessionSummary>>> + Send {
        std::future::ready(
            list_sessions_local(self.manager().as_deref()).map_err(author::Error::failed),
        )
    }

    fn get_session(
        &self,
        _cx: &Call,
        selector: StateSessionSelector,
    ) -> impl Future<Output = author::Result<Result<SessionSummary, SessionQueryError>>> + Send
    {
        std::future::ready(
            get_session_local(self.manager().as_deref(), &selector).map_err(author::Error::failed),
        )
    }
}

impl sessions_commands::v1::SessionsCommands for SessionsPlugin {
    async fn new_session(
        &self,
        cx: &Call,
        name: Option<String>,
    ) -> author::Result<Result<SessionAck, NewSessionError>> {
        Ok(new_session_via_ipc(&self.events(), cx, name).await)
    }

    async fn kill_session(
        &self,
        cx: &Call,
        selector: StateSessionSelector,
        force_local: bool,
    ) -> author::Result<Result<SessionAck, KillSessionError>> {
        Ok(kill_session_via_ipc(
            &self.events(),
            self.manager().as_deref(),
            cx,
            &selector,
            force_local,
        )
        .await)
    }

    async fn select_session(
        &self,
        cx: &Call,
        selector: StateSessionSelector,
    ) -> author::Result<Result<SessionAck, SelectSessionError>> {
        Ok(select_session_via_ipc(&self.events(), self.manager().as_deref(), cx, &selector).await)
    }

    fn rename_session(
        &self,
        _cx: &Call,
        selector: StateSessionSelector,
        name: String,
    ) -> impl Future<Output = author::Result<Result<SessionAck, RenameSessionError>>> + Send {
        std::future::ready(Ok(rename_session_local(
            &self.events(),
            self.manager().as_deref(),
            &selector,
            &name,
        )))
    }

    fn reconcile_client_membership(
        &self,
        _cx: &Call,
        client_id: ::switchy_uuid::Uuid,
        previous: Option<::switchy_uuid::Uuid>,
        next: Option<::switchy_uuid::Uuid>,
    ) -> impl Future<Output = author::Result<Result<SessionAck, ReconcileError>>> + Send {
        std::future::ready(Ok(reconcile_client_membership_local(
            self.manager().as_deref(),
            client_id,
            previous,
            next,
        )))
    }
}

impl sessions_program_v1::v1::SessionsProgramV1 for SessionsPlugin {
    async fn new_program_session(
        &self,
        cx: &Call,
        name: Option<String>,
        options: sessions_program_v1::ProgramOptions,
    ) -> author::Result<Result<sessions_program_v1::ExecutionRef, sessions_program_v1::ProgramError>>
    {
        Ok(new_program_session(&self.events(), cx, name, options).await)
    }
}

impl sessions_spawn_v1::v1::SessionsSpawnV1 for SessionsPlugin {
    async fn new_session(
        &self,
        cx: &Call,
        name: Option<String>,
        options: sessions_spawn_v1::InitialShellOptions,
    ) -> author::Result<Result<SessionAck, NewSessionError>> {
        Ok(new_session_with_options(&self.events(), cx, name, options).await)
    }
}

impl sessions_records_v1::v1::SessionsRecordsV1 for SessionsPlugin {
    fn record_session(
        &self,
        _cx: &Call,
        id: ::switchy_uuid::Uuid,
        name: Option<String>,
    ) -> impl Future<Output = author::Result<Result<SessionAck, sessions_records_v1::RecordError>>> + Send
    {
        std::future::ready(Ok(self.with_records(|manager| {
            if manager.get_session(&SessionId(id)).is_some() {
                return Err(sessions_records_v1::RecordError::AlreadyExists);
            }
            manager
                .insert_session(Session::with_id(SessionId(id), name))
                .map(|()| SessionAck { id })
                .map_err(|error| sessions_records_v1::RecordError::Failed {
                    reason: error.to_string(),
                })
        })))
    }

    fn forget_session(
        &self,
        _cx: &Call,
        id: ::switchy_uuid::Uuid,
    ) -> impl Future<Output = author::Result<Result<SessionAck, sessions_records_v1::RecordError>>> + Send
    {
        std::future::ready(Ok(self.with_records(|manager| {
            manager
                .remove_session(&SessionId(id))
                .map(|()| SessionAck { id })
                .map_err(|_| sessions_records_v1::RecordError::NotFound)
        })))
    }
}

impl SessionsPlugin {
    /// Change the session records; fails when they are not active.
    fn with_records<T>(
        &self,
        change: impl FnOnce(&mut SessionManager) -> Result<T, sessions_records_v1::RecordError>,
    ) -> Result<T, sessions_records_v1::RecordError> {
        let failed = |reason: &str| sessions_records_v1::RecordError::Failed {
            reason: reason.to_string(),
        };
        let state = self
            .manager()
            .ok_or_else(|| failed("sessions plugin state not registered"))?;
        let mut manager = state
            .write()
            .map_err(|_| failed("session manager lock poisoned"))?;
        change(&mut manager)
    }
}

// ── State-local helpers ──────────────────────────────────────────────

fn list_sessions_local(
    manager: Option<&SavedState<SessionManager>>,
) -> Result<Vec<SessionSummary>, String> {
    let Some(state) = manager else {
        return Err("sessions plugin state not registered".to_string());
    };
    let manager = state
        .read()
        .map_err(|_| "session manager lock poisoned".to_string())?;
    Ok(manager
        .list_sessions()
        .into_iter()
        .map(session_info_to_typed)
        .collect())
}

fn get_session_local(
    manager: Option<&SavedState<SessionManager>>,
    selector: &StateSessionSelector,
) -> Result<Result<SessionSummary, SessionQueryError>, String> {
    let Some(session_selector) = primitive_selector(selector) else {
        return Ok(Err(SessionQueryError::InvalidSelector {
            reason: "selector must specify either id or name".to_string(),
        }));
    };
    let Some(state) = manager else {
        return Err("sessions plugin state not registered".to_string());
    };
    let manager = state
        .read()
        .map_err(|_| "session manager lock poisoned".to_string())?;
    Ok(manager
        .list_sessions()
        .into_iter()
        .find(|info| matches_session_info(info, &session_selector))
        .map(session_info_to_typed)
        .ok_or(SessionQueryError::NotFound))
}

fn matches_session_info(
    info: &bmux_session_models::SessionInfo,
    selector: &PrimitiveSessionSelector,
) -> bool {
    match selector {
        PrimitiveSessionSelector::ById(id) => info.id.0 == *id,
        PrimitiveSessionSelector::ByName(name) => info.name.as_deref() == Some(name.as_str()),
    }
}

fn session_info_to_typed(info: bmux_session_models::SessionInfo) -> SessionSummary {
    SessionSummary {
        id: info.id.0,
        name: info.name,
        client_count: u32::try_from(info.client_count).unwrap_or(u32::MAX),
    }
}

fn reconcile_client_membership_local(
    manager: Option<&SavedState<SessionManager>>,
    client_id: ::switchy_uuid::Uuid,
    previous: Option<::switchy_uuid::Uuid>,
    next: Option<::switchy_uuid::Uuid>,
) -> Result<SessionAck, ReconcileError> {
    let Some(state) = manager else {
        return Err(ReconcileError::Failed {
            reason: "sessions plugin state not registered".to_string(),
        });
    };
    let mut manager = state.write().map_err(|_| ReconcileError::Failed {
        reason: "session manager lock poisoned".to_string(),
    })?;

    let client_id = ClientId(client_id);

    if let Some(previous_uuid) = previous
        && let Some(session) = manager.get_session_mut(&SessionId(previous_uuid))
    {
        session.remove_client(&client_id);
    }

    if let Some(next_uuid) = next
        && let Some(session) = manager.get_session_mut(&SessionId(next_uuid))
    {
        session.add_client(client_id);
    }
    drop(manager);

    Ok(SessionAck {
        id: next.unwrap_or_else(::switchy_uuid::Uuid::nil),
    })
}

// ── Onward calls ─────────────────────────────────────────────────────

/// Host services for onward calls, or why the call carries none.
fn onward_host(cx: &Call, operation: &str) -> Result<PluginHostServices, String> {
    cx.require_host(operation)
        .cloned()
        .map_err(|error| error.to_string())
}

async fn new_session_with_context(
    cx: &Call,
    name: Option<String>,
) -> Result<SessionAck, NewSessionError> {
    // CLI callers do not own context state. Let the activated contexts provider
    // allocate, bind and select in the caller's target runtime; do not preallocate
    // a session here, which would orphan it if context creation cannot run.
    let failed = |error: String| NewSessionError::Failed {
        reason: format!("contexts-commands/create-context failed: {error}"),
    };
    let host = onward_host(cx, "contexts-commands/create-context").map_err(failed)?;
    let context = bmux_contexts_plugin_api::contexts_commands::v1::Client::remote(host)
        .create_context(
            name,
            BTreeMap::from([("workspace".to_string(), "default".to_string())]),
        )
        .await
        .map_err(|error| failed(error.to_string()))?
        .map_err(|error| NewSessionError::Failed {
            reason: format!("context creation failed: {error:?}"),
        })?;
    Ok(SessionAck { id: context.id })
}

fn record_selected_context_outcome(cx: &Call, context_id: ::switchy_uuid::Uuid) {
    cx.record_outcome(
        COMMAND_OUTCOME_SELECTED_CONTEXT_ID_KEY,
        serde_json::json!(context_id),
    );
}

async fn new_program_session(
    events: &SessionEvents,
    cx: &Call,
    name: Option<String>,
    options: sessions_program_v1::ProgramOptions,
) -> Result<sessions_program_v1::ExecutionRef, sessions_program_v1::ProgramError> {
    use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4 as execution;
    use sessions_program_v1::{ExecutionRef, ProgramError};
    let launch_failed = |reason: String| ProgramError::LaunchFailed { reason };
    let host =
        onward_host(cx, "pane-runtime-execution-v4/new-program-session").map_err(launch_failed)?;
    let result = execution::v1::Client::remote(host)
        .new_program_session(
            name.clone(),
            execution::TerminalProgramOptions {
                program: options.program,
                args: options.args,
                cwd: options.cwd,
                env: options.env,
                cols: options.cols,
                rows: options.rows,
            },
        )
        .await
        .map_err(|error| launch_failed(error.to_string()))?
        .map_err(|error| match error {
            execution::TerminalExecutionError::Unavailable => ProgramError::Unavailable,
            execution::TerminalExecutionError::Denied { reason } => ProgramError::Denied { reason },
            execution::TerminalExecutionError::InvalidOptions { reason } => {
                ProgramError::InvalidOptions { reason }
            }
            other => ProgramError::LaunchFailed {
                reason: format!("{other:?}"),
            },
        })?;
    events.emit(SessionEvent::Created {
        session_id: result.session_id,
        name,
    });
    Ok(ExecutionRef {
        session_id: result.session_id,
        pane_id: result.pane_id,
        execution_token: result.execution_token,
    })
}

async fn new_session_with_options(
    events: &SessionEvents,
    cx: &Call,
    name: Option<String>,
    options: sessions_spawn_v1::InitialShellOptions,
) -> Result<SessionAck, NewSessionError> {
    let failed = |reason: String| NewSessionError::Failed { reason };
    let host = onward_host(cx, "pane-runtime-spawn-commands-v1/new-session").map_err(failed)?;
    let result =
        bmux_pane_runtime_plugin_api::pane_runtime_spawn_commands_v1::v1::Client::remote(host)
            .new_session(
                name.clone(),
                bmux_pane_runtime_plugin_api::pane_runtime_spawn_v1::InitialShellOptions {
                    cwd: options.cwd,
                },
            )
            .await
            .map_err(|error| failed(error.to_string()))?
            .map_err(|error| NewSessionError::Failed {
                reason: format!("{error:?}"),
            })?;
    let session_id = result.session_id;
    events.emit(SessionEvent::Created { session_id, name });
    Ok(SessionAck { id: session_id })
}

/// The generated `pane-runtime-commands` client over this call's host services.
fn pane_runtime_commands(
    cx: &Call,
    operation: &str,
) -> Result<bmux_pane_runtime_plugin_api::pane_runtime_commands::v1::Client, String> {
    onward_host(cx, &format!("pane-runtime-commands/{operation}"))
        .map(bmux_pane_runtime_plugin_api::pane_runtime_commands::v1::Client::remote)
}

async fn new_session_via_ipc(
    events: &SessionEvents,
    cx: &Call,
    name: Option<String>,
) -> Result<SessionAck, NewSessionError> {
    let client = pane_runtime_commands(cx, "new-session-with-runtime")
        .map_err(|reason| NewSessionError::Failed { reason })?;
    match client.new_session_with_runtime(name.clone()).await {
        Ok(Ok(ack)) => {
            let session_id = ack.session_id;
            events.emit(SessionEvent::Created { session_id, name });
            Ok(SessionAck { id: session_id })
        }
        Ok(Err(err)) => Err(NewSessionError::Failed {
            reason: format!("{err:?}"),
        }),
        Err(err) => Err(NewSessionError::Failed {
            reason: err.to_string(),
        }),
    }
}

async fn kill_session_via_ipc(
    events: &SessionEvents,
    manager: Option<&SavedState<SessionManager>>,
    cx: &Call,
    selector: &StateSessionSelector,
    force_local: bool,
) -> Result<SessionAck, KillSessionError> {
    use bmux_pane_runtime_plugin_api::pane_runtime_commands::SessionRuntimeCommandError;
    // Name-based selection resolves to an id locally via the
    // plugin-owned `SessionManager` so the typed pane-runtime call
    // can receive a concrete uuid.
    let session_id = match selector {
        StateSessionSelector { id: Some(id), .. } => *id,
        StateSessionSelector {
            id: None,
            name: Some(name),
        } => {
            let Some(state) = manager else {
                return Err(KillSessionError::Failed {
                    reason: "sessions plugin state not registered".to_string(),
                });
            };
            let manager = state.read().map_err(|_| KillSessionError::Failed {
                reason: "session manager lock poisoned".to_string(),
            })?;
            match manager
                .list_sessions()
                .into_iter()
                .find(|info| info.name.as_deref() == Some(name.as_str()))
            {
                Some(info) => info.id.0,
                None => return Err(KillSessionError::NotFound),
            }
        }
        StateSessionSelector {
            id: None,
            name: None,
        } => {
            return Err(KillSessionError::Failed {
                reason: "selector must specify either id or name".to_string(),
            });
        }
    };

    let client = pane_runtime_commands(cx, "kill-session-runtime")
        .map_err(|reason| KillSessionError::Failed { reason })?;
    match client.kill_session_runtime(session_id, force_local).await {
        Ok(Ok(ack)) => {
            let id = ack.session_id;
            events.emit(SessionEvent::Removed { session_id: id });
            Ok(SessionAck { id })
        }
        Ok(Err(SessionRuntimeCommandError::SessionNotFound)) => Err(KillSessionError::NotFound),
        Ok(Err(err)) => Err(KillSessionError::Failed {
            reason: format!("{err:?}"),
        }),
        Err(err) => Err(KillSessionError::Failed {
            reason: err.to_string(),
        }),
    }
}

fn pane_runtime_session_selector(
    selector: PrimitiveSessionSelector,
) -> bmux_pane_runtime_plugin_api::attach_runtime_commands::SessionSelector {
    match selector {
        PrimitiveSessionSelector::ById(id) => {
            bmux_pane_runtime_plugin_api::attach_runtime_commands::SessionSelector {
                id: Some(id),
                name: None,
            }
        }
        PrimitiveSessionSelector::ByName(name) => {
            bmux_pane_runtime_plugin_api::attach_runtime_commands::SessionSelector {
                id: None,
                name: Some(name),
            }
        }
    }
}

fn validate_rename_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("name must not be empty".to_string());
    }
    Ok(trimmed.to_string())
}

fn rename_session_local(
    events: &SessionEvents,
    manager: Option<&SavedState<SessionManager>>,
    selector: &StateSessionSelector,
    name: &str,
) -> Result<SessionAck, RenameSessionError> {
    let name =
        validate_rename_name(name).map_err(|reason| RenameSessionError::InvalidName { reason })?;
    let Some(session_selector) = primitive_selector(selector) else {
        return Err(RenameSessionError::Failed {
            reason: "selector must specify either id or name".to_string(),
        });
    };
    let Some(state) = manager else {
        return Err(RenameSessionError::Failed {
            reason: "sessions plugin state not registered".to_string(),
        });
    };
    let mut manager = state.write().map_err(|_| RenameSessionError::Failed {
        reason: "session manager lock poisoned".to_string(),
    })?;
    let Some(session_id) = manager
        .list_sessions()
        .into_iter()
        .find(|info| matches_session_info(info, &session_selector))
        .map(|info| info.id)
    else {
        return Err(RenameSessionError::NotFound);
    };
    manager
        .rename_session(session_id, name.clone())
        .map_err(|error| RenameSessionError::Failed {
            reason: error.to_string(),
        })?;
    drop(manager);

    events.emit(SessionEvent::Renamed {
        session_id: session_id.0,
        name,
    });
    Ok(SessionAck { id: session_id.0 })
}

fn map_attach_session_error(
    error: bmux_pane_runtime_plugin_api::attach_runtime_commands::AttachCommandError,
) -> SelectSessionError {
    match error {
        bmux_pane_runtime_plugin_api::attach_runtime_commands::AttachCommandError::SessionNotFound => {
            SelectSessionError::NotFound
        }
        error => SelectSessionError::Denied {
            reason: format!("{error:?}"),
        },
    }
}

async fn select_session_via_ipc(
    events: &SessionEvents,
    manager: Option<&SavedState<SessionManager>>,
    cx: &Call,
    selector: &StateSessionSelector,
) -> Result<SessionAck, SelectSessionError> {
    let Some(mut session_selector) = primitive_selector(selector) else {
        return Err(SelectSessionError::Denied {
            reason: "selector must specify either id or name".to_string(),
        });
    };
    // Resolve and validate against our own `SessionManager` first when active:
    // unknown or stale selectors fail locally with `NotFound` without an IPC
    // round-trip into pane-runtime (which would otherwise call back into
    // `sessions-state/get-session`), and name selectors forward a concrete id.
    if let Some(state) = manager {
        let guard = state.read().map_err(|_| SelectSessionError::Denied {
            reason: "session manager lock poisoned".to_string(),
        })?;
        let Some(resolved_id) = guard
            .list_sessions()
            .into_iter()
            .find(|info| matches_session_info(info, &session_selector))
            .map(|info| info.id.0)
        else {
            return Err(SelectSessionError::NotFound);
        };
        drop(guard);
        session_selector = PrimitiveSessionSelector::ById(resolved_id);
    }
    let host = onward_host(cx, "attach-runtime-commands/attach-session")
        .map_err(|reason| SelectSessionError::Denied { reason })?;
    let result = bmux_pane_runtime_plugin_api::attach_runtime_commands::v1::Client::remote(host)
        .attach_session(pane_runtime_session_selector(session_selector), true)
        .await;
    match result {
        Ok(Ok(grant)) => {
            events.emit(SessionEvent::Selected {
                session_id: grant.session_id,
            });
            Ok(SessionAck {
                id: grant.session_id,
            })
        }
        Ok(Err(err)) => Err(map_attach_session_error(err)),
        Err(err) => Err(SelectSessionError::Denied {
            reason: err.to_string(),
        }),
    }
}

// ── Helpers ─────────────────────────────────────────────────────────

/// Extract the value of a `--<long_name> <value>` option from a
/// flattened argument vector. Mirrors the helper used by other
/// plugins for keybinding-dispatched commands.
fn option_value(arguments: &[String], long_name: &str) -> Option<String> {
    let long_flag = format!("--{long_name}");
    arguments
        .windows(2)
        .find_map(|chunk| (chunk[0] == long_flag).then(|| chunk[1].clone()))
}

bmux_plugin_sdk::plugin!(SessionsPlugin);

bmux_snapshot_runtime::serve_own_participants!(SessionsPlugin, snapshot);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Activate one instance with no host handles.
    fn activated_instance() -> SessionsPlugin {
        let context: NativeLifecycleContext = serde_json::from_value(serde_json::json!({
            "plugin_id": "bmux.sessions",
            "host": {"product_name": "test", "product_version": "1",
                "plugin_api_version": {"major": 1, "minor": 0},
                "plugin_abi_version": {"major": 2, "minor": 0}},
            "connection": {"config_dir": "", "runtime_dir": "", "data_dir": "", "state_dir": ""}
        }))
        .expect("lifecycle context");
        let plugin = SessionsPlugin::default();
        plugin.activate_with(&context, None).expect("activate");
        plugin
    }

    fn session_names(plugin: &SessionsPlugin) -> Vec<Option<String>> {
        list_sessions_local(plugin.manager().as_deref())
            .expect("session state created by activation")
            .into_iter()
            .map(|session| session.name)
            .collect()
    }

    /// One that started since the restore was found possible is not lost, nor
    /// are its programs left without it.
    #[test]
    fn saved_sessions_are_not_restored_over_running_ones() {
        let participant = |plugin: &SessionsPlugin| SessionsStatefulPlugin {
            writer: Arc::new(SessionManagerAdapter {
                inner: plugin.manager().unwrap(),
            }),
        };
        let (saved, running) = (activated_instance(), activated_instance());
        for (plugin, name) in [(&saved, "saved"), (&running, "running")] {
            plugin
                .manager()
                .unwrap()
                .write()
                .unwrap()
                .create_session(Some(name.into()))
                .unwrap();
        }
        let snapshot = participant(&saved).snapshot().unwrap();
        let refused = participant(&running)
            .restore_snapshot(snapshot.clone())
            .unwrap_err()
            .to_string();
        assert!(refused.contains("started meanwhile"), "{refused}");
        assert_eq!(session_names(&running), [Some("running".to_string())]);

        let empty = activated_instance();
        participant(&empty).restore_snapshot(snapshot).unwrap();
        assert_eq!(session_names(&empty), [Some("saved".to_string())]);
    }

    #[test]
    fn instances_share_no_session_state() {
        let first = activated_instance();
        let second = activated_instance();
        first
            .manager()
            .expect("first instance created its manager")
            .write()
            .unwrap()
            .create_session(Some("first-only".into()))
            .unwrap();
        assert_eq!(session_names(&first), [Some("first-only".to_string())]);
        assert_eq!(session_names(&second), Vec::<Option<String>>::new());
    }

    #[switchy_async::test]
    async fn the_clear_shutdown_phase_forgets_every_session() {
        use lifecycle::Behavior;
        let plugin = activated_instance();
        plugin
            .manager()
            .unwrap()
            .write()
            .unwrap()
            .create_session(Some("kept".into()))
            .unwrap();
        let cx = Call::detached();
        plugin.shutdown(&cx, ShutdownPhase::Release).await.unwrap();
        assert_eq!(session_names(&plugin), [Some("kept".to_string())]);
        plugin.shutdown(&cx, ShutdownPhase::Clear).await.unwrap();
        assert_eq!(session_names(&plugin), Vec::<Option<String>>::new());
    }

    #[switchy_async::test]
    async fn provided_state_round_trips_through_the_generated_providers() {
        use sessions_commands::v1::SessionsCommands;
        use sessions_state::v1::SessionsState;
        let plugin = activated_instance();
        let created = plugin
            .manager()
            .unwrap()
            .write()
            .unwrap()
            .create_session(Some("before".into()))
            .unwrap();
        let cx = Call::detached();
        let by_name = |name: &str| StateSessionSelector {
            id: None,
            name: Some(name.to_string()),
        };
        let ack = plugin
            .rename_session(&cx, by_name("before"), " after ".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ack.id, created.0);
        let summary = plugin
            .get_session(&cx, by_name("after"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!((summary.id, summary.client_count), (created.0, 0));

        let client = ::switchy_uuid::Uuid::new_v4();
        let ack = plugin
            .reconcile_client_membership(&cx, client, None, Some(created.0))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ack.id, created.0);
        let listed = SessionsState::list_sessions(&plugin, &cx).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].client_count, 1);

        assert!(matches!(
            plugin
                .rename_session(&cx, by_name("missing"), "x".into())
                .await
                .unwrap(),
            Err(RenameSessionError::NotFound)
        ));
        assert!(matches!(
            plugin
                .get_session(
                    &cx,
                    StateSessionSelector {
                        id: None,
                        name: None
                    }
                )
                .await
                .unwrap(),
            Err(SessionQueryError::InvalidSelector { .. })
        ));
        // Name selection resolves locally; an unknown name never reaches
        // the pane runtime (this call has no host services).
        assert!(matches!(
            plugin
                .kill_session(&cx, by_name("missing"), false)
                .await
                .unwrap(),
            Err(KillSessionError::NotFound)
        ));
        assert!(matches!(
            plugin
                .select_session(&cx, by_name("missing"))
                .await
                .unwrap(),
            Err(SelectSessionError::NotFound)
        ));
        assert!(matches!(
            plugin
                .select_session(
                    &cx,
                    StateSessionSelector {
                        id: Some(::switchy_uuid::Uuid::new_v4()),
                        name: None,
                    }
                )
                .await
                .unwrap(),
            Err(SelectSessionError::NotFound)
        ));
    }

    /// Answers one plugin's onward host calls in a test.
    type Route = Arc<
        dyn Fn(&str, ServiceKind, &str, &str, Vec<u8>) -> bmux_plugin_sdk::Result<Vec<u8>>
            + Send
            + Sync,
    >;

    struct RouteDispatch(Route);

    impl bmux_plugin_sdk::HostServiceDispatch for RouteDispatch {
        // The host dispatch contract requires the SDK's rich error type.
        #[allow(clippy::result_large_err)]
        fn invoke(
            &self,
            _: &bmux_plugin_runtime::InvocationScope,
            request: bmux_plugin_sdk::HostServiceRequest<'_>,
        ) -> bmux_plugin_sdk::Result<Vec<u8>> {
            (self.0)(
                request.capability,
                request.kind,
                request.interface,
                request.operation,
                request.payload.to_vec(),
            )
        }

        fn invoke_async(
            &self,
            _: &bmux_plugin_runtime::InvocationScope,
            request: bmux_plugin_sdk::HostServiceOwnedRequest,
        ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>>
        {
            let route = Arc::clone(&self.0);
            Box::pin(async move {
                route(
                    &request.capability,
                    request.kind,
                    &request.interface,
                    &request.operation,
                    request.payload,
                )
            })
        }
    }

    /// A call whose onward host calls are answered by `route`.
    fn routed_call(route: Route) -> Call {
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::from_uuid(::switchy_uuid::Uuid::new_v4()),
        );
        let activation = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        activation.mark_active().unwrap();
        let invocation = activation.begin_invocation().unwrap();
        Call::detached().with_bound_host(Some(PluginHostServices::from_bound(
            bmux_plugin_sdk::BoundHostServicePort::new(invocation, Arc::new(RouteDispatch(route))),
        )))
    }

    fn context_creation_route(
        expected_name: Option<String>,
        result: Result<
            bmux_contexts_plugin_api::contexts_commands::ContextAck,
            bmux_contexts_plugin_api::contexts_commands::CreateContextError,
        >,
        transport_failure: bool,
        calls: Arc<AtomicUsize>,
    ) -> Route {
        Arc::new(
            // This mock preserves the host dispatch error ABI by value.
            #[allow(clippy::result_large_err)]
            move |capability, kind, interface, operation, payload| {
                use bmux_contexts_plugin_api::contexts_commands;
                let payload = bmux_plugin_sdk::service_contract::decode_for(
                    interface,
                    <bmux_contexts_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface)
                        .expect("generated mock contract"),
                    &payload,
                )?
                .to_vec();
                // Any preallocation/current-client lookup fails these assertions. The
                // generated client must reach just the target's contexts provider.
                assert_eq!(
                    capability,
                    bmux_contexts_plugin_api::capabilities::CONTEXTS_WRITE.as_str()
                );
                assert_eq!(kind, ServiceKind::Command);
                assert_eq!(interface, contexts_commands::INTERFACE_ID.as_str());
                assert_eq!(operation, contexts_commands::OP_CREATE_CONTEXT.as_str());
                let request: contexts_commands::client::CreateContextRequest =
                    bmux_plugin_sdk::decode_service_message(&payload)?;
                assert_eq!(request.name, expected_name);
                assert_eq!(
                    request.attributes,
                    BTreeMap::from([("workspace".to_string(), "default".to_string())])
                );
                calls.fetch_add(1, Ordering::Relaxed);
                if transport_failure {
                    return Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                        details: "target contexts unavailable".into(),
                    });
                }
                let response = bmux_plugin_sdk::encode_service_message(&result)?;
                Ok(bmux_plugin_sdk::service_contract::encode_response(
                    &response,
                ))
            },
        )
    }

    #[switchy_async::test]
    async fn cli_new_session_dispatches_context_creation_without_local_state_or_preallocation() {
        use bmux_contexts_plugin_api::contexts_commands::ContextAck;
        let context_id = ::switchy_uuid::Uuid::from_u128(123);
        let session_id = ::switchy_uuid::Uuid::from_u128(456);
        for name in [None, Some("remote-work".to_string())] {
            let calls = Arc::new(AtomicUsize::new(0));
            // No activation or registry setup: the CLI is a remote caller only.
            let cx = routed_call(context_creation_route(
                name.clone(),
                Ok(ContextAck {
                    id: context_id,
                    session_id: Some(session_id),
                }),
                false,
                Arc::clone(&calls),
            ))
            .with_outcome();
            let ack = new_session_with_context(&cx, name).await.unwrap();
            assert_eq!(ack.id, context_id);
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            // The CLI outcome path must publish the returned context, not the
            // different underlying session id.
            record_selected_context_outcome(&cx, ack.id);
            let expected = context_id.to_string();
            assert_eq!(
                cx.outcome_metadata()
                    .get(COMMAND_OUTCOME_SELECTED_CONTEXT_ID_KEY)
                    .and_then(serde_json::Value::as_str),
                Some(expected.as_str())
            );
        }
    }

    #[switchy_async::test]
    async fn cli_context_creation_failure_has_no_preallocated_session_or_fallback() {
        use bmux_contexts_plugin_api::contexts_commands::CreateContextError;
        for transport_failure in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let name = Some("unavailable-target".to_string());
            let cx = routed_call(context_creation_route(
                name.clone(),
                Err(CreateContextError::Failed {
                    reason: "creation denied".into(),
                }),
                transport_failure,
                Arc::clone(&calls),
            ));
            let error = new_session_with_context(&cx, name).await.unwrap_err();
            let expected = if transport_failure {
                "target contexts unavailable"
            } else {
                "creation denied"
            };
            assert!(
                matches!(&error, NewSessionError::Failed { reason } if reason.contains(expected)),
                "{error:?}"
            );
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
    }

    #[switchy_async::test]
    async fn context_creation_without_host_services_fails_without_fallback() {
        let error = new_session_with_context(&Call::detached(), None)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, NewSessionError::Failed { reason } if reason.contains("contexts-commands/create-context")),
            "{error:?}"
        );
    }

    #[test]
    fn missing_attach_session_maps_to_select_not_found() {
        let error = map_attach_session_error(
            bmux_pane_runtime_plugin_api::attach_runtime_commands::AttachCommandError::SessionNotFound,
        );

        assert!(matches!(error, SelectSessionError::NotFound));
    }

    #[test]
    fn attach_session_denial_remains_select_denial() {
        let error = map_attach_session_error(
            bmux_pane_runtime_plugin_api::attach_runtime_commands::AttachCommandError::Denied {
                reason: "blocked".to_string(),
            },
        );

        assert!(matches!(
            error,
            SelectSessionError::Denied { reason } if reason.contains("blocked")
        ));
    }

    #[switchy_async::test]
    async fn fresh_session_forwards_generated_options_without_legacy_fallback() {
        let route: Route = Arc::new(
            // This mock preserves the host dispatch error ABI by value.
            #[allow(clippy::result_large_err)]
            |capability, _kind, interface, operation, payload| {
                let payload = bmux_plugin_sdk::service_contract::decode_for(
                    interface,
                    <bmux_pane_runtime_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface)
                        .expect("generated mock contract"),
                    &payload,
                )?
                .to_vec();
                assert_eq!(capability, "bmux.pane_runtime.spawn.v1");
                assert_eq!(interface, "pane-runtime-spawn-commands-v1");
                assert_eq!(operation, "new-session");
                let request: bmux_pane_runtime_plugin_api::pane_runtime_spawn_commands_v1::client::NewSessionRequest =
                    bmux_plugin_sdk::decode_service_message(&payload)?;
                assert_eq!(request.name.as_deref(), Some("fresh"));
                assert_eq!(
                    request.options.cwd.as_deref(),
                    Some("/execution-host/project")
                );
                Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: "spawn capability unavailable".into(),
                })
            },
        );
        let error = new_session_with_options(
            &SessionEvents::default(),
            &routed_call(route),
            Some("fresh".into()),
            sessions_spawn_v1::InitialShellOptions {
                cwd: Some("/execution-host/project".into()),
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&error, NewSessionError::Failed { reason } if reason.contains("spawn capability unavailable")),
            "{error:?}"
        );
    }

    #[test]
    fn selected_context_outcome_records_new_context_id() {
        let context_id = ::switchy_uuid::Uuid::from_u128(42);
        let cx = Call::detached().with_outcome();
        record_selected_context_outcome(&cx, context_id);

        let expected = context_id.to_string();
        assert_eq!(
            cx.outcome_metadata()
                .get(COMMAND_OUTCOME_SELECTED_CONTEXT_ID_KEY)
                .and_then(serde_json::Value::as_str),
            Some(expected.as_str())
        );
    }

    #[test]
    fn pane_runtime_session_selector_converts_id_to_bpdl_record_shape() {
        let id = switchy_uuid::Uuid::new_v4();
        let selector = pane_runtime_session_selector(PrimitiveSessionSelector::ById(id));

        assert_eq!(selector.id, Some(id));
        assert_eq!(selector.name, None);
    }

    #[test]
    fn pane_runtime_session_selector_converts_name_to_bpdl_record_shape() {
        let selector =
            pane_runtime_session_selector(PrimitiveSessionSelector::ByName("target".to_string()));

        assert_eq!(selector.id, None);
        assert_eq!(selector.name.as_deref(), Some("target"));
    }

    #[test]
    fn attach_session_request_uses_generated_bpdl_struct_shape() {
        let id = switchy_uuid::Uuid::new_v4();
        let request =
            bmux_pane_runtime_plugin_api::attach_runtime_commands::client::AttachSessionRequest {
                selector: pane_runtime_session_selector(PrimitiveSessionSelector::ById(id)),
                can_write: true,
            };

        let encoded = bmux_plugin_sdk::encode_service_message(&request)
            .expect("generated attach-session request should encode");
        let decoded: bmux_pane_runtime_plugin_api::attach_runtime_commands::client::AttachSessionRequest =
            bmux_plugin_sdk::decode_service_message(&encoded)
                .expect("generated attach-session request should decode");

        assert_eq!(decoded.selector.id, Some(id));
        assert_eq!(decoded.selector.name, None);
        assert!(decoded.can_write);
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
        assert_eq!(data.participants, [super::SESSIONS_STATEFUL_ID.as_str()]);
    }
}
