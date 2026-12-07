//! bmux clients plugin — typed owner of per-client identity and view state.
//!
//! Provides typed services that reach the server's client state
//! directly via the IPC kernel-bridge escape hatch
//! (`ServiceCaller::execute_kernel_request`).

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_clients_plugin_api::export_schema,
            crate_path: ::bmux_clients_plugin_api,
        },
    }
}

mod cli;
pub mod follow_state;
mod identity;
mod selection;
pub use follow_state::FollowState;
use follow_state::SelectionChange;

use bmux_client_state::{
    ClientSummary as PrimitiveClientSummary, FollowEntry, FollowStateHandle, FollowStateReader,
    FollowStateSnapshot, FollowStateWriter, FollowTargetGoneUpdate, FollowTargetUpdate,
};
use bmux_clients_plugin_api::clients_commands::{
    ClientAck, SetCurrentSessionError, SetFollowingError,
};
use bmux_clients_plugin_api::clients_events::{self, ClientEvent};
use bmux_clients_plugin_api::clients_follow_v1::FollowForError;
use bmux_clients_plugin_api::clients_identity::{IdentityError, LocalPrincipal, StreamProvenance};
use bmux_clients_plugin_api::clients_presence_commands_v1::PresenceError;
use bmux_clients_plugin_api::clients_presence_state_v1::Presence;
use bmux_clients_plugin_api::clients_selection_commands_v1;
use bmux_clients_plugin_api::clients_selection_state_v1::{Selection, SelectionError};
use bmux_clients_plugin_api::clients_state::{ClientQueryError, ClientSummary};
use bmux_plugin::{EventBus, PluginStateRegistry, ServiceCaller};
use bmux_plugin_sdk::author::{self, Activation, Call, Declarations, Plugin};
use bmux_plugin_sdk::host_points::extension_points::connections_v1 as connections;
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::{
    PluginEventKind, StatefulPlugin, StatefulPluginError, StatefulPluginHandle,
    StatefulPluginResult, StatefulPluginSnapshot, TypedDispatchClient,
};
use bmux_session_models::{ClientId, SessionId};
use bmux_snapshot_plugin_api::extension_points::participant_v1 as participant;
use declaration::provides::{
    clients_attachment_commands_v1, clients_attachments_v1, clients_commands, clients_follow_v1,
    clients_identity, clients_presence_commands_v1, clients_presence_state_v1,
    clients_selection_clear_v1, clients_selection_commands_v1 as selection_commands,
    clients_selection_state_v1, clients_session_removal_v1, clients_state,
};
use std::sync::{Arc, RwLock};
use switchy_uuid::Uuid;

/// The host services a provider body calls through: onward typed calls
/// (generated clients) and the synchronous host primitives it runs on the
/// blocking pool. `PluginHostServices` in production; tests supply fakes.
trait Host: ServiceCaller + TypedDispatchClient + Clone + Send + Sync + 'static {}

impl<T: ServiceCaller + TypedDispatchClient + Clone + Send + Sync + 'static> Host for T {}

/// Adapter wrapping the plugin's `Arc<RwLock<FollowState>>` and
/// implementing the domain-agnostic [`FollowStateReader`] +
/// [`FollowStateWriter`] traits from `bmux_client_state`.
///
/// Registered as a [`FollowStateHandle`] in the plugin state registry
/// alongside the concrete `Arc<RwLock<FollowState>>` so consumers can
/// read follow-state through the trait surface without naming the
/// concrete plugin-owned type.
struct FollowStateAdapter {
    inner: Arc<RwLock<FollowState>>,
    events: ClientEvents,
    /// Reports saved follow-state changes to the snapshot plugin.
    snapshot_changes: Option<bmux_plugin::coalesced_report::CoalescedReport>,
}

/// This activation's client event publisher. Without a host-supplied bus
/// (for example a dynamic artifact) events are dropped, never routed to a
/// process-wide bus.
#[derive(Clone)]
struct ClientEvents {
    bus: Option<Arc<EventBus>>,
    /// This activation's view of the host state registry; an empty private
    /// registry until activation supplies one, never a process-wide one.
    states: Arc<PluginStateRegistry>,
    /// The principals the host bound to its clients, when it offered them.
    principals: Option<bmux_plugin::connection_principals::PrincipalPort>,
    /// Applies selected-target changes in order, when the activation runs
    /// tasks.
    reconciler: Option<Reconciler>,
    /// The activation's own host services, for reads of the selection's
    /// owners (sessions, contexts) that must not join the caller's call
    /// chain: an attach selects through contexts, sessions and the pane
    /// runtime before it commits here, so those plugins are already on it.
    /// Each answers from state it reads and releases before replying.
    owners: Option<PluginHostServices>,
}

impl Default for ClientEvents {
    fn default() -> Self {
        Self::new(None, Arc::new(PluginStateRegistry::new()))
    }
}

impl ClientEvents {
    const fn new(bus: Option<Arc<EventBus>>, states: Arc<PluginStateRegistry>) -> Self {
        Self {
            bus,
            states,
            principals: None,
            reconciler: None,
            owners: None,
        }
    }

    fn with_reconciler(mut self, reconciler: Option<Reconciler>) -> Self {
        self.reconciler = reconciler;
        self
    }

    fn with_owners(mut self, owners: Option<PluginHostServices>) -> Self {
        self.owners = owners;
        self
    }

    /// Hand the selected-target changes made under `state`'s write guard
    /// to the reconciler, in the order they were made.
    fn hand_off(&self, state: &mut FollowState) -> Pending {
        Pending(
            state
                .take_changes()
                .into_iter()
                .map(|change| {
                    let settle = self
                        .reconciler
                        .as_ref()
                        .map_or(Settle::Inline, |reconciler| reconciler.queue(change));
                    (change, settle)
                })
                .collect(),
        )
    }

    fn with_principals(
        mut self,
        principals: Option<bmux_plugin::connection_principals::PrincipalPort>,
    ) -> Self {
        self.principals = principals;
        self
    }

    fn emit(&self, event: ClientEvent) {
        if let Some(bus) = &self.bus {
            let _ = bus.emit(&clients_events::EVENT_KIND, event);
        }
    }
}

// ── Selection reconciler ─────────────────────────────────────────────
//
// A client's selected target has effects other plugins own: its current
// context (contexts) and its session membership (sessions). Every change of
// a selected target is handed, while the follow state's write guard is
// still held, to one reconciler task, which applies them through their
// owners' typed services in the order they were made. No lock is held while
// it awaits them. A caller that must see its change applied awaits it
// (`Pending::settled`); a synchronous caller leaves it to the task.

/// One change waiting to be applied, and who learns that it was.
struct ReconcileJob {
    change: SelectionChange,
    done: switchy_async::sync::oneshot::Sender<Result<(), String>>,
}

/// The queue of this activation's reconciler task.
#[derive(Clone)]
struct Reconciler {
    jobs: switchy_async::sync::mpsc::UnboundedSender<ReconcileJob>,
}

impl Reconciler {
    /// Start the reconciler task in `tasks`, applying changes through
    /// `host`.
    fn spawn(
        tasks: &bmux_plugin_sdk::HostAsyncHandle,
        host: PluginHostServices,
    ) -> std::result::Result<Self, PluginCommandError> {
        let (jobs, mut queue) = switchy_async::sync::mpsc::unbounded_channel::<ReconcileJob>();
        tasks
            .spawn_background(
                "clients-selection-reconciler",
                move |mut cancellation| async move {
                    loop {
                        let job = switchy_async::select! {
                            () = cancellation.cancelled() => return Ok(()),
                            job = queue.recv() => job,
                        };
                        let Some(job) = job else {
                            return Ok(());
                        };
                        let result = apply_change(&host, job.change).await;
                        let _ = job.done.send(result);
                    }
                },
            )
            .map_err(PluginCommandError::failed)?;
        Ok(Self { jobs })
    }

    fn queue(&self, change: SelectionChange) -> Settle {
        let (done, applied) = switchy_async::sync::oneshot::channel();
        if self.jobs.send(ReconcileJob { change, done }).is_err() {
            return Settle::Inline;
        }
        Settle::Queued(applied)
    }
}

/// How one handed-off change is applied.
enum Settle {
    /// The reconciler task applies it; this learns when.
    Queued(switchy_async::sync::oneshot::Receiver<Result<(), String>>),
    /// No reconciler runs: whoever awaits it applies it.
    Inline,
}

/// Changes handed off by one state transition, in order.
#[must_use = "await `settled` when the caller must see the changes applied"]
struct Pending(Vec<(SelectionChange, Settle)>);

impl Pending {
    /// Wait until each change was applied, with its outcome. Without a
    /// reconciler the changes are applied here, in order, through `host`.
    async fn settled_each(
        self,
        host: Option<&impl Host>,
    ) -> Vec<(SelectionChange, Result<(), String>)> {
        let mut outcomes = Vec::with_capacity(self.0.len());
        for (change, settle) in self.0 {
            let outcome = match settle {
                Settle::Queued(applied) => applied
                    .await
                    .unwrap_or_else(|_| Err("the selection reconciler stopped".to_string())),
                Settle::Inline => match host {
                    Some(host) => apply_change(host, change).await,
                    None => Err("no host to apply the selection through".to_string()),
                },
            };
            outcomes.push((change, outcome));
        }
        outcomes
    }

    /// Wait until every change was applied; the first failure, if any.
    async fn settled(self, host: Option<&impl Host>) -> Result<(), String> {
        self.settled_each(host)
            .await
            .into_iter()
            .find_map(|(_, outcome)| outcome.err())
            .map_or(Ok(()), Err)
    }
}

/// Apply one change: record the client's new context as its selection
/// (silently: the client already shows that target) and move its session
/// membership. Both are attempted; the first failure is reported. A client
/// whose context selection was cleared keeps it cleared.
async fn apply_change(host: &impl Host, change: SelectionChange) -> Result<(), String> {
    let SelectionChange {
        client,
        previous,
        next,
    } = change;
    let selected = match next.0 {
        Some(context) if next.0 != previous.0 => record_context(host, client.0, context).await,
        _ => Ok(()),
    };
    let moved = if previous.1 == next.1 {
        Ok(())
    } else {
        reconcile_client_membership(
            host,
            client.0,
            previous.1.map(|session| session.0),
            next.1.map(|session| session.0),
        )
        .await
    };
    let outcome = selected.and(moved);
    if let Err(error) = &outcome {
        switchy_log::warn!(
            client = %client.0,
            %error,
            "a client's selection change was not applied"
        );
    }
    outcome
}

impl FollowStateAdapter {
    fn with_read<T>(&self, f: impl FnOnce(&FollowState) -> T, fallback: T) -> T {
        self.inner.read().map_or(fallback, |guard| f(&guard))
    }

    /// Change the follow state; the selection changes it makes are handed
    /// to the reconciler (this synchronous surface does not wait for them).
    fn with_write<T>(&self, f: impl FnOnce(&mut FollowState) -> T, fallback: T) -> T {
        self.inner.write().map_or(fallback, |mut guard| {
            let value = f(&mut guard);
            let _queued = self.events.hand_off(&mut guard);
            drop(guard);
            value
        })
    }
}

impl FollowStateReader for FollowStateAdapter {
    fn selected_session(&self, client_id: ClientId) -> Option<SessionId> {
        self.with_read(
            |state| {
                state
                    .selected_target(client_id)
                    .and_then(|(_, session)| session)
            },
            None,
        )
    }

    fn selected_context(&self, client_id: ClientId) -> Option<Uuid> {
        self.with_read(
            |state| {
                state
                    .selected_target(client_id)
                    .and_then(|(context, _)| context)
            },
            None,
        )
    }

    fn follow_target(&self, client_id: ClientId) -> Option<FollowEntry> {
        self.with_read(|state| state.follows.get(&client_id).copied(), None)
    }

    fn list_clients(&self) -> Vec<PrimitiveClientSummary> {
        self.with_read(FollowState::list_clients, Vec::new())
    }

    fn selected_target(&self, client_id: ClientId) -> Option<(Option<Uuid>, Option<SessionId>)> {
        self.with_read(|state| state.selected_target(client_id), None)
    }

    fn is_connected(&self, client_id: ClientId) -> bool {
        self.with_read(|state| state.connected_clients.contains(&client_id), false)
    }

    fn attached_stream_session(&self, client_id: ClientId) -> Option<SessionId> {
        self.with_read(|state| state.attached_stream_session(client_id), None)
    }

    fn attach_detach_allowed(&self, client_id: ClientId) -> bool {
        self.with_read(|state| state.attach_detach_allowed(client_id), true)
    }
}

impl FollowStateWriter for FollowStateAdapter {
    fn connect_client(&self, client_id: ClientId) {
        self.with_write(|state| state.connect_client(client_id), ());
    }

    fn disconnect_client(&self, client_id: ClientId) -> Vec<FollowTargetGoneUpdate> {
        let updates = self.with_write(|state| state.disconnect_client(client_id), Vec::new());
        // A disconnect changes the follow state the snapshot plugin saves.
        if let Some(changes) = &self.snapshot_changes {
            changes.signal();
        }
        for update in &updates {
            self.events.emit(ClientEvent::FollowTargetGone {
                follower_client_id: update.follower_client_id.0,
                former_leader_client_id: update.former_leader_client_id.0,
            });
        }
        updates
    }

    fn set_selected_target(
        &self,
        client_id: ClientId,
        context_id: Option<Uuid>,
        session_id: Option<SessionId>,
    ) {
        self.with_write(
            |state| state.set_selected_target(client_id, context_id, session_id),
            (),
        );
    }

    fn clear_all_selections(&self) {
        self.with_write(
            |state| {
                let clients: Vec<ClientId> = state.connected_clients.iter().copied().collect();
                for client_id in clients {
                    state.set_selected_target(client_id, None, None);
                }
            },
            (),
        );
    }

    fn sync_followers_from_leader(
        &self,
        leader_client_id: ClientId,
        selected_context: Option<Uuid>,
        selected_session: Option<SessionId>,
    ) -> Vec<FollowTargetUpdate> {
        self.with_write(
            |state| {
                state.sync_followers_from_leader(
                    leader_client_id,
                    selected_context,
                    selected_session,
                )
            },
            Vec::new(),
        )
    }

    fn start_follow(
        &self,
        follower_client_id: ClientId,
        leader_client_id: ClientId,
        global: bool,
    ) -> Result<(Option<Uuid>, Option<SessionId>), &'static str> {
        self.with_write(
            |state| state.start_follow(follower_client_id, leader_client_id, global),
            Err("follow-state lock poisoned"),
        )
    }

    fn stop_follow(&self, follower_client_id: ClientId) -> bool {
        self.with_write(|state| state.stop_follow(follower_client_id), false)
    }

    fn clear_all_follow_state(&self) {
        self.with_write(
            |state| {
                state.follows.clear();
                let clients: Vec<_> = state.connected_clients.iter().copied().collect();
                for client in clients {
                    state.set_selected_target(client, None, None);
                }
            },
            (),
        );
    }

    fn clear_selections_for_session(&self, session_id: SessionId) {
        self.with_write(
            |state| {
                let affected_clients: Vec<ClientId> = state
                    .selected_sessions
                    .iter()
                    .filter_map(|(client_id, selected)| {
                        (*selected == Some(session_id)).then_some(*client_id)
                    })
                    .collect();

                for client_id in &affected_clients {
                    state.set_selected_target(*client_id, None, None);
                }
                for client_id in affected_clients {
                    let _ = state.sync_followers_from_leader(client_id, None, None);
                }
            },
            (),
        );
    }

    fn snapshot(&self) -> FollowStateSnapshot {
        self.with_read(
            |state| FollowStateSnapshot {
                connected_clients: state.connected_clients.clone(),
                selected_contexts: state.selected_contexts.clone(),
                selected_sessions: state.selected_sessions.clone(),
                follows: state
                    .follows
                    .iter()
                    .map(|(id, entry)| (*id, (*entry).into()))
                    .collect(),
                attached_stream_sessions: state.attached_stream_sessions.clone(),
                attach_detach_allowed: state.attach_detach_allowed.clone(),
            },
            FollowStateSnapshot::default(),
        )
    }

    fn restore_snapshot(&self, snapshot: FollowStateSnapshot) {
        self.with_write(
            |state| {
                let restored_clients = snapshot
                    .connected_clients
                    .iter()
                    .copied()
                    .collect::<Vec<_>>();
                // Fence reservations before replacing their underlying target.
                for client in &restored_clients {
                    let revision = state.selection_revisions.entry(*client).or_default();
                    *revision = revision.saturating_add(1);
                }
                state.connected_clients = snapshot.connected_clients;
                state.selected_contexts = snapshot.selected_contexts;
                state.selected_sessions = snapshot.selected_sessions;
                state.follows = snapshot
                    .follows
                    .into_iter()
                    .map(|(id, entry)| (id, entry.into()))
                    .collect();
                state.attached_stream_sessions = snapshot.attached_stream_sessions;
                state.attach_detach_allowed = snapshot.attach_detach_allowed;
            },
            (),
        );
    }

    fn set_attached_stream_session(&self, client_id: ClientId, session_id: Option<SessionId>) {
        self.with_write(
            |state| state.set_attached_stream_session(client_id, session_id),
            (),
        );
    }

    fn set_attach_detach_allowed(&self, client_id: ClientId, allowed: bool) {
        self.with_write(
            |state| state.set_attach_detach_allowed(client_id, allowed),
            (),
        );
    }
}

// ── StatefulPlugin participant for persistence ─────────────────────

/// Stable id for the follow-state snapshot surface.
const CLIENTS_STATEFUL_ID: PluginEventKind =
    PluginEventKind::from_static("bmux.clients/follow-state");

/// Current snapshot schema version for follow-state. Increment when
/// the on-disk shape of [`FollowStateSnapshot`] changes in a way that
/// requires restore-path branching.
const CLIENTS_STATEFUL_VERSION: u32 = 1;

/// Snapshot participant that serializes the plugin's [`FollowState`]
/// via the domain-agnostic [`FollowStateWriter::snapshot`] /
/// [`FollowStateWriter::restore_snapshot`] hooks.
struct ClientsStatefulPlugin {
    writer: Arc<dyn FollowStateWriter>,
}

impl StatefulPlugin for ClientsStatefulPlugin {
    fn id(&self) -> PluginEventKind {
        CLIENTS_STATEFUL_ID
    }

    fn restore_dependencies(&self) -> Vec<PluginEventKind> {
        vec![
            PluginEventKind::from_static("bmux.sessions/session-manager"),
            PluginEventKind::from_static("bmux.contexts/context-state"),
        ]
    }

    fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
        let snap = self.writer.snapshot();
        let bytes =
            serde_json::to_vec(&snap).map_err(|err| StatefulPluginError::SnapshotFailed {
                plugin: CLIENTS_STATEFUL_ID.as_str().to_string(),
                details: err.to_string(),
            })?;
        Ok(StatefulPluginSnapshot::new(
            CLIENTS_STATEFUL_ID,
            CLIENTS_STATEFUL_VERSION,
            bytes,
        ))
    }

    fn validate_snapshot(&self, snapshot: &StatefulPluginSnapshot) -> StatefulPluginResult<()> {
        decode_clients_snapshot(snapshot).map(|_| ())
    }

    fn restore_snapshot(&self, snapshot: StatefulPluginSnapshot) -> StatefulPluginResult<()> {
        self.writer
            .restore_snapshot(decode_clients_snapshot(&snapshot)?);
        Ok(())
    }
}

fn decode_clients_snapshot(
    snapshot: &StatefulPluginSnapshot,
) -> StatefulPluginResult<FollowStateSnapshot> {
    if snapshot.version != CLIENTS_STATEFUL_VERSION {
        return Err(StatefulPluginError::UnsupportedVersion {
            plugin: CLIENTS_STATEFUL_ID.as_str().to_string(),
            version: snapshot.version,
            expected: vec![CLIENTS_STATEFUL_VERSION],
        });
    }
    serde_json::from_slice(&snapshot.bytes).map_err(|err| StatefulPluginError::RestoreFailed {
        plugin: CLIENTS_STATEFUL_ID.as_str().to_string(),
        details: err.to_string(),
    })
}

#[derive(Debug, Clone)]
struct SetFollowingArgs {
    target_client_id: Option<Uuid>,
    global: bool,
}

#[derive(Default)]
pub struct ClientsPlugin {
    events: std::sync::RwLock<ClientEvents>,
    /// The follow state's snapshot participant.
    snapshot: bmux_snapshot_runtime::OwnParticipants,
}

fn slot_mut<T>(
    slot: &std::sync::RwLock<T>,
) -> std::result::Result<std::sync::RwLockWriteGuard<'_, T>, bmux_plugin_sdk::PluginCommandError> {
    slot.write()
        .map_err(|_| bmux_plugin_sdk::PluginCommandError::failed("plugin state lock poisoned"))
}

impl ClientsPlugin {
    /// An instance bound to explicit host principals, as activation would
    /// bind them.
    #[cfg(test)]
    fn with_principals(principals: bmux_plugin::connection_principals::PrincipalPort) -> Self {
        Self {
            events: std::sync::RwLock::new(
                ClientEvents::new(None, Arc::new(PluginStateRegistry::new()))
                    .with_principals(Some(principals)),
            ),
            snapshot: bmux_snapshot_runtime::OwnParticipants::new(),
        }
    }

    /// `set-following` for an attachment's command (key binding or palette,
    /// run by the server's instance) against this instance's own follow
    /// state, or `None` for a standalone CLI invocation, which dispatches.
    async fn set_following_here(
        &self,
        host: &impl Host,
        ctx: &NativeCommandContext,
        follower: Option<Uuid>,
        target: Option<Uuid>,
        global: bool,
    ) -> Option<Result<ClientAck, FollowForError>> {
        if ctx.invocation_source.is_cli() {
            return None;
        }
        let events = self.events();
        events.states.get::<FollowState>()?;
        // An attachment acts for itself unless it names another client.
        let follower = follower.or(ctx.caller_client_id);
        Some(
            set_following_for(
                &events,
                host,
                ctx.caller_client_id,
                follower,
                &SetFollowingArgs {
                    target_client_id: target,
                    global,
                },
            )
            .await,
        )
    }

    fn events(&self) -> ClientEvents {
        self.events
            .read()
            .map(|events| events.clone())
            .unwrap_or_default()
    }
}

impl Plugin for ClientsPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn clients_identity::v1::ClientsIdentity>()
            .provide::<dyn clients_state::v1::ClientsState>()
            .provide::<dyn clients_commands::v1::ClientsCommands>()
            .provide::<dyn clients_follow_v1::v1::ClientsFollowV1>()
            .provide::<dyn clients_selection_state_v1::v1::ClientsSelectionStateV1>()
            .provide::<dyn clients_attachments_v1::v1::ClientsAttachmentsV1>()
            .provide::<dyn clients_attachment_commands_v1::v1::ClientsAttachmentCommandsV1>()
            .provide::<dyn clients_session_removal_v1::v1::ClientsSessionRemovalV1>()
            .provide::<dyn selection_commands::v1::ClientsSelectionCommandsV1>()
            .provide::<dyn clients_selection_clear_v1::v1::ClientsSelectionClearV1>()
            .provide::<dyn clients_presence_state_v1::v1::ClientsPresenceStateV1>()
            .provide::<dyn clients_presence_commands_v1::v1::ClientsPresenceCommandsV1>()
            .commands::<dyn declaration::Commands>()
            // The snapshot plugin saves and restores this state through its
            // participant point, in either packaging mode.
            .extend::<participant::Point>(participant::Data {
                participants: vec![CLIENTS_STATEFUL_ID.as_str().to_owned()],
            })
            // The host tells it of every connection and its end, and asks it
            // which clients show an attach stream, in either packaging mode.
            .extend::<connections::Point>(connections::Data {
                connected: true,
                disconnected: true,
                attachments: true,
            });
    }

    // `Plugin::activate` is async by signature; this one registers host
    // state synchronously and awaits nothing.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        let native = cx.native_with_capabilities();
        // Selection changes are applied by one task, in order.
        let reconciler = match (cx.tasks(), cx.host()) {
            (Some(tasks), Ok(host)) => Some(Reconciler::spawn(tasks, host)?),
            _ => None,
        };
        *slot_mut(&self.events)? = ClientEvents::new(
            bmux_plugin::activation_event_bus(&native),
            bmux_plugin::activation_state_registry(&native),
        )
        .with_principals(
            bmux_plugin::connection_principals::PrincipalPort::for_activation(&native.capabilities),
        )
        .with_reconciler(reconciler)
        .with_owners(cx.host().ok());
        let registry = Arc::clone(&self.events().states);
        // Register the follow-state handle on this activation's view of the
        // host registry; core server code and other plugins read it there.
        // Re-activation is a no-op: only the first `register` call
        // installs the handle; subsequent calls replace it (which is
        // fine because we create a fresh default state in each case
        // and there is exactly one bundled clients plugin per host).
        let state: Arc<RwLock<FollowState>> = Arc::new(RwLock::new(FollowState::default()));
        registry.register::<FollowState>(&state);

        // Register the trait-object handle so consumers can reach
        // follow state through the domain-agnostic reader/writer
        // surface without naming the concrete plugin-owned type.
        let adapter = FollowStateAdapter {
            inner: Arc::clone(&state),
            events: self.events(),
            snapshot_changes: cx.host().ok().map(|host| {
                bmux_plugin::coalesced_report::CoalescedReport::new(
                    "clients-snapshot-changes",
                    move || {
                        let changes =
                            bmux_snapshot_plugin_api::snapshot_changes_v1::v1::Client::remote(
                                host.clone(),
                            );
                        async move {
                            let _ = changes.mark_dirty().await;
                        }
                    },
                )
            }),
        };
        let handle = Arc::new(RwLock::new(FollowStateHandle::new(adapter)));
        registry.register::<FollowStateHandle>(&handle);

        // Register this plugin as a persistence participant so the
        // snapshot-orchestration plugin can drive save/restore over
        // follow-state on its schedule.
        let writer_for_snapshot: Arc<dyn FollowStateWriter> = {
            let guard = handle
                .read()
                .expect("freshly-created FollowStateHandle lock is poisoned");
            Arc::clone(&guard.0)
        };
        let stateful = StatefulPluginHandle::new(ClientsStatefulPlugin {
            writer: writer_for_snapshot,
        });
        self.snapshot.install(stateful)?;

        if let Some(bus) = &self.events().bus {
            bus.register_channel::<ClientEvent>(clients_events::EVENT_KIND);
            if let (Some(tasks), Ok(host)) = (cx.tasks(), cx.host()) {
                spawn_follow_observer(tasks, Arc::clone(bus), self.events(), host)?;
            }
        }
        Ok(())
    }
}

impl ClientsPlugin {
    /// This activation's follow state, as the adapter that announces what
    /// a change does.
    fn follow(&self) -> author::Result<FollowStateHandle> {
        self.events()
            .states
            .get::<FollowStateHandle>()
            .and_then(|handle| handle.read().ok().map(|handle| handle.clone()))
            .ok_or_else(|| author::Error::unavailable("follow state is not active"))
    }
}

// The behaviors are async by signature; each updates or reads the follow
// state synchronously and awaits nothing.
#[allow(clippy::unused_async_trait_impl)]
impl connections::Behavior for ClientsPlugin {
    async fn connected(&self, _cx: &Call, client: Uuid, _principal: Uuid) -> author::Result<()> {
        self.follow()?.0.connect_client(ClientId(client));
        Ok(())
    }

    async fn disconnected(&self, _cx: &Call, client: Uuid) -> author::Result<()> {
        let _ = self.follow()?.0.disconnect_client(ClientId(client));
        Ok(())
    }

    async fn attached(&self, _cx: &Call, client: Uuid) -> author::Result<bool> {
        Ok(self
            .follow()?
            .0
            .attached_stream_session(ClientId(client))
            .is_some())
    }
}

// Provider bodies run on the invocation that admitted them, inside its
// callback entry, with the caller the host attributed (`cx`). Onward calls
// go through the invocation's own host services.

impl clients_identity::v1::ClientsIdentity for ClientsPlugin {
    /// The kernel request runs from this body, which holds the invocation's
    /// callback entry while it awaits: the host's probe behind it (and any
    /// nested `@reentrant` provenance query) keeps this call chain.
    async fn current_stream_provenance(
        &self,
        cx: &Call,
    ) -> author::Result<Result<StreamProvenance, IdentityError>> {
        // Fail closed without a host bridge, as a missing kernel bridge does.
        let Some(host) = cx.host().cloned() else {
            return Ok(Err(IdentityError::UnsupportedContext));
        };
        author::blocking("clients-current-stream-provenance", move || {
            identity::current_stream_provenance(&host)
        })
        .await
    }

    // Async by signature; reads the principal registry synchronously.
    #[allow(clippy::unused_async_trait_impl)]
    async fn current_principal(
        &self,
        cx: &Call,
    ) -> author::Result<Result<LocalPrincipal, IdentityError>> {
        Ok(identity::current_principal(
            self.events().principals.as_ref(),
            cx.caller_client_id(),
        ))
    }
}

// Generated provider methods are `async fn` by signature; these bodies read
// plugin-owned state synchronously and await nothing.
#[allow(clippy::unused_async_trait_impl)]
impl clients_state::v1::ClientsState for ClientsPlugin {
    async fn list_clients(&self, _cx: &Call) -> author::Result<Vec<ClientSummary>> {
        list_clients_local(&self.events()).map_err(author::Error::failed)
    }

    async fn current_client(
        &self,
        cx: &Call,
    ) -> author::Result<Result<ClientSummary, ClientQueryError>> {
        Ok(current_client_local(&self.events(), cx.caller_client_id()))
    }
}

impl clients_commands::v1::ClientsCommands for ClientsPlugin {
    async fn set_current_session(
        &self,
        cx: &Call,
        session_id: Uuid,
    ) -> author::Result<Result<ClientAck, SetCurrentSessionError>> {
        let host = cx.require_host("set-current-session")?;
        Ok(
            set_current_session_local(&self.events(), host, cx.caller_client_id(), session_id)
                .await,
        )
    }

    async fn set_following(
        &self,
        cx: &Call,
        target_client_id: Option<Uuid>,
        global: bool,
    ) -> author::Result<Result<ClientAck, SetFollowingError>> {
        let host = cx.require_host("set-following")?;
        let caller = cx.caller_client_id();
        Ok(set_following_of(
            &self.events(),
            host,
            caller,
            &SetFollowingArgs {
                target_client_id,
                global,
            },
        )
        .await)
    }
}

impl clients_follow_v1::v1::ClientsFollowV1 for ClientsPlugin {
    async fn set_following_for(
        &self,
        cx: &Call,
        follower_client_id: Option<Uuid>,
        target_client_id: Option<Uuid>,
        global: bool,
    ) -> author::Result<Result<ClientAck, FollowForError>> {
        let host = cx.require_host("set-following-for")?;
        Ok(set_following_for(
            &self.events(),
            host,
            cx.caller_client_id(),
            follower_client_id,
            &SetFollowingArgs {
                target_client_id,
                global,
            },
        )
        .await)
    }
}

// A provider method is `async fn` by signature; this body updates
// plugin-owned state synchronously and awaits nothing.
#[allow(clippy::unused_async_trait_impl)]
impl clients_attachment_commands_v1::v1::ClientsAttachmentCommandsV1 for ClientsPlugin {
    async fn set_attached_stream(
        &self,
        _cx: &Call,
        client_id: Uuid,
        session_id: Option<Uuid>,
    ) -> author::Result<()> {
        let follow = self
            .events()
            .states
            .get::<FollowStateHandle>()
            .and_then(|handle| handle.read().ok().map(|handle| handle.clone()))
            .ok_or_else(|| author::Error::unavailable("follow state is not active"))?;
        follow
            .0
            .set_attached_stream_session(ClientId(client_id), session_id.map(SessionId));
        Ok(())
    }
}

// A provider method is `async fn` by signature; this body changes plugin-owned
// state synchronously and awaits nothing.
#[allow(clippy::unused_async_trait_impl)]
impl clients_session_removal_v1::v1::ClientsSessionRemovalV1 for ClientsPlugin {
    async fn clear_for_session(&self, _cx: &Call, session_id: Uuid) -> author::Result<()> {
        self.follow()?
            .0
            .clear_selections_for_session(SessionId(session_id));
        Ok(())
    }
}

// A provider method is `async fn` by signature; this body reads plugin-owned
// state synchronously and awaits nothing.
#[allow(clippy::unused_async_trait_impl)]
impl clients_attachments_v1::v1::ClientsAttachmentsV1 for ClientsPlugin {
    async fn list_attachments(
        &self,
        _cx: &Call,
    ) -> author::Result<Vec<clients_attachments_v1::Attachment>> {
        let Some(follow) = self
            .events()
            .states
            .get::<FollowStateHandle>()
            .and_then(|handle| handle.read().ok().map(|handle| handle.clone()))
        else {
            return Ok(Vec::new());
        };
        Ok(follow
            .0
            .list_clients()
            .into_iter()
            .map(|client| {
                let id = ClientId(client.id);
                clients_attachments_v1::Attachment {
                    client_id: client.id,
                    attached: follow.0.attached_stream_session(id).is_some(),
                    following_client_id: follow
                        .0
                        .follow_target(id)
                        .map(|entry| entry.leader_client_id.0),
                }
            })
            .collect())
    }
}

// Generated provider methods are `async fn` by signature; these bodies read
// plugin-owned state synchronously and await nothing.
#[allow(clippy::unused_async_trait_impl)]
impl clients_selection_state_v1::v1::ClientsSelectionStateV1 for ClientsPlugin {
    async fn current(&self, cx: &Call) -> author::Result<Result<Selection, SelectionError>> {
        Ok(
            selection_operation(&self.events(), cx.caller_client_id(), |state, client| {
                state.selection(client)
            })
            .0,
        )
    }
}

impl clients_selection_clear_v1::v1::ClientsSelectionClearV1 for ClientsPlugin {
    /// Returns once the cleared target is applied.
    async fn clear(&self, cx: &Call) -> author::Result<Result<Selection, SelectionError>> {
        Ok(settled_selection_operation(
            &self.events(),
            cx.host(),
            cx.caller_client_id(),
            FollowState::clear_selection,
        )
        .await)
    }
}

impl selection_commands::v1::ClientsSelectionCommandsV1 for ClientsPlugin {
    /// Recovery clears the selection; it returns once that is applied.
    async fn recover(
        &self,
        cx: &Call,
        expected_revision: u64,
    ) -> author::Result<Result<Selection, SelectionError>> {
        Ok(settled_selection_operation(
            &self.events(),
            cx.host(),
            cx.caller_client_id(),
            |state, client| state.recover_selection(client, expected_revision),
        )
        .await)
    }

    // Async by signature; a reservation changes no selected target.
    #[allow(clippy::unused_async_trait_impl)]
    async fn begin(
        &self,
        cx: &Call,
        expected_revision: u64,
    ) -> author::Result<Result<Selection, SelectionError>> {
        Ok(
            selection_operation(&self.events(), cx.caller_client_id(), |state, client| {
                state.begin_selection(client, expected_revision)
            })
            .0,
        )
    }

    async fn commit(
        &self,
        cx: &Call,
        expected_revision: u64,
        context_id: Option<Uuid>,
        session_id: Option<Uuid>,
    ) -> author::Result<Result<Selection, SelectionError>> {
        let host = cx.require_host("commit")?;
        Ok(commit_client_selection(
            &self.events(),
            host,
            cx.caller_client_id(),
            &clients_selection_commands_v1::client::CommitRequest {
                expected_revision,
                context_id,
                session_id,
            },
        )
        .await)
    }
}

// Generated provider methods are `async fn` by signature; these bodies read
// plugin-owned state synchronously and await nothing.
#[allow(clippy::unused_async_trait_impl)]
impl clients_presence_state_v1::v1::ClientsPresenceStateV1 for ClientsPlugin {
    async fn list_presence(&self, _cx: &Call) -> author::Result<Vec<Presence>> {
        Ok(list_presence(&self.events()))
    }
}

// Generated provider methods are `async fn` by signature; these bodies read
// plugin-owned state synchronously and await nothing.
#[allow(clippy::unused_async_trait_impl)]
impl clients_presence_commands_v1::v1::ClientsPresenceCommandsV1 for ClientsPlugin {
    async fn set_terminal_focus(
        &self,
        cx: &Call,
        focused: bool,
    ) -> author::Result<Result<(), PresenceError>> {
        Ok(set_terminal_focus(
            &self.events(),
            cx.caller_client_id(),
            focused,
        ))
    }
}

// Hand-declared commands (`plugin.toml`), run on this instance. They do not
// rely on holding the command's callback entry.
impl declaration::Commands for ClientsPlugin {
    async fn list_clients(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        cli::list(cx, &context).await
    }

    async fn follow(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        cli::follow(self, cx, &context).await
    }

    async fn unfollow(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        cli::unfollow(self, cx, &context).await
    }
}

/// What each attached client (one with an open attach stream) shows, and
/// whether its terminal has focus. A connected client that is not attached,
/// such as a CLI command, shows nothing.
fn list_presence(events: &ClientEvents) -> Vec<Presence> {
    let Some(state) = events.states.get::<FollowState>() else {
        return Vec::new();
    };
    let Ok(state) = state.read() else {
        return Vec::new();
    };
    state
        .connected_clients
        .iter()
        .filter(|client| state.attached_stream_session(**client).is_some())
        .map(|client| Presence {
            client_id: client.0,
            selected_context_id: state.selected_contexts.get(client).copied().flatten(),
            terminal_focused: !state.unfocused_terminals.contains(client),
        })
        .collect()
}

/// Record whether the calling client's terminal has focus.
fn set_terminal_focus(
    events: &ClientEvents,
    client: Option<Uuid>,
    focused: bool,
) -> Result<(), PresenceError> {
    let client = ClientId(client.ok_or(PresenceError::NoCurrentClient)?);
    let state = events
        .states
        .get::<FollowState>()
        .ok_or_else(|| PresenceError::Failed {
            reason: "clients state unavailable".into(),
        })?;
    let mut state = state.write().map_err(|_| PresenceError::Failed {
        reason: "clients state poisoned".into(),
    })?;
    if focused {
        state.unfocused_terminals.remove(&client);
    } else if state.connected_clients.contains(&client) {
        state.unfocused_terminals.insert(client);
    }
    drop(state);
    Ok(())
}

async fn commit_client_selection(
    events: &ClientEvents,
    host: &impl Host,
    client: Option<Uuid>,
    req: &clients_selection_commands_v1::client::CommitRequest,
) -> Result<Selection, SelectionError> {
    let client_id = client.ok_or(SelectionError::NoCurrentClient)?;
    if let Some(session) = req.session_id {
        authorize_selection(events, host, client_id, req.context_id, session).await?;
        if !session_exists(events, host, session)
            .await
            .map_err(|reason| SelectionError::Failed { reason })?
        {
            return Err(SelectionError::InvalidTarget);
        }
    }
    if let Some(context_id) = req.context_id {
        // The context must run the committed session. Contexts answers from
        // a read of its state it drops before replying; no clients lock is
        // held while this waits.
        let bound = context_session(events, host, context_id)
            .await
            .map_err(|reason| SelectionError::Failed { reason })?;
        if req.session_id.is_none() || bound != req.session_id {
            return Err(SelectionError::InvalidTarget);
        }
    }
    // The committed target's context and session membership are applied
    // before the commit returns.
    settled_selection_operation(events, Some(host), client, |state, client| {
        state.commit_selection(
            client,
            req.expected_revision,
            req.context_id,
            req.session_id,
        )
    })
    .await
}

/// The invocation's host-authenticated origin. A synchronous host query, run
/// on the blocking pool from the body that holds the invocation's entry.
async fn stream_origin(host: &impl Host) -> Result<bmux_plugin::StreamOrigin, String> {
    let host = host.clone();
    author::blocking("clients-stream-origin", move || {
        host.current_stream_origin()
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

async fn authorize_selection(
    events: &ClientEvents,
    host: &impl Host,
    client: Uuid,
    context: Option<Uuid>,
    session: Uuid,
) -> Result<(), SelectionError> {
    use bmux_plugin_sdk::TypedServiceEndpoint;
    use bmux_plugin_sdk::typed_dispatch::{SelectedServiceAvailability, ServiceAvailabilityKey};

    let descriptor =
        bmux_permissions_plugin_api::session_policy_state::client::CheckEndpoint::service_descriptor();
    let availability = ServiceCaller::selected_service_availability(
        host,
        ServiceAvailabilityKey {
            capability: descriptor.capability.to_string(),
            kind: descriptor.kind,
            interface_id: descriptor.interface_id.to_string(),
        },
    )
    .await
    .map_err(|error| SelectionError::Failed {
        reason: format!("selection policy availability failed: {error}"),
    })?;
    if availability == SelectedServiceAvailability::Absent {
        // Absence is not locality: only independently authenticated local input
        // retains the optional permissions plugin's single-user fallback.
        return match stream_origin(host).await {
            Ok(bmux_plugin::StreamOrigin::Local) => Ok(()),
            Ok(_) => Err(SelectionError::Failed {
                reason: "selection policy absent for non-local caller".into(),
            }),
            Err(error) => Err(SelectionError::Failed {
                reason: format!("selection caller origin unavailable: {error}"),
            }),
        };
    }
    let principal = client_principal(events, ClientId(client)).unwrap_or_else(Uuid::nil);
    let decision =
        match bmux_permissions_plugin_api::session_policy_state::v1::Client::remote(host.clone())
            .check(
                session,
                context,
                client,
                principal,
                "session.select".to_string(),
                None,
                None,
                None,
            )
            .await
        {
            Ok(decision) => decision,
            Err(error) => {
                return Err(SelectionError::Failed {
                    reason: format!("selection authorization failed: {error}"),
                });
            }
        };
    if !decision.allowed {
        return Err(SelectionError::Failed {
            reason: decision
                .reason
                .unwrap_or_else(|| "selection denied".to_string()),
        });
    }
    Ok(())
}

/// Run one selection transition for the calling client; the selection
/// changes it made are handed to the reconciler.
fn selection_operation(
    events: &ClientEvents,
    client: Option<Uuid>,
    operation: impl FnOnce(&mut FollowState, ClientId) -> Result<Selection, SelectionError>,
) -> (Result<Selection, SelectionError>, Pending) {
    let Some(client) = client.map(ClientId) else {
        return (Err(SelectionError::NoCurrentClient), Pending(Vec::new()));
    };
    let Some(state) = events.states.get::<FollowState>() else {
        return (
            Err(SelectionError::Failed {
                reason: "clients state unavailable".into(),
            }),
            Pending(Vec::new()),
        );
    };
    let Ok(mut guard) = state.write() else {
        return (
            Err(SelectionError::Failed {
                reason: "clients state poisoned".into(),
            }),
            Pending(Vec::new()),
        );
    };
    let result = operation(&mut guard, client);
    let pending = events.hand_off(&mut guard);
    drop(guard);
    (result, pending)
}

/// A selection transition whose changes the caller sees applied: it
/// returns once the reconciler applied them. An unapplied change fails the
/// transition, which still happened.
async fn settled_selection_operation(
    events: &ClientEvents,
    host: Option<&impl Host>,
    client: Option<Uuid>,
    operation: impl FnOnce(&mut FollowState, ClientId) -> Result<Selection, SelectionError>,
) -> Result<Selection, SelectionError> {
    let (result, pending) = selection_operation(events, client, operation);
    pending
        .settled(host)
        .await
        .map_err(|reason| SelectionError::Failed { reason })?;
    result
}

// ── Onward-call helpers ───────────────────────────────────────────────

async fn set_current_session_local(
    events: &ClientEvents,
    host: &impl Host,
    caller_client_id: Option<Uuid>,
    session_id: Uuid,
) -> Result<ClientAck, SetCurrentSessionError> {
    let Some(self_id) = caller_client_id else {
        return Err(SetCurrentSessionError::Denied {
            reason: "no current client identity".to_string(),
        });
    };
    let self_client_id = ClientId(self_id);
    let next_session = SessionId(session_id);

    if !session_exists(events, host, session_id)
        .await
        .map_err(|reason| SetCurrentSessionError::Denied { reason })?
    {
        return Err(SetCurrentSessionError::NotFound);
    }

    let Some(state_handle) = events.states.get::<FollowState>() else {
        return Err(SetCurrentSessionError::Denied {
            reason: "clients plugin state not registered".to_string(),
        });
    };

    let reservation = {
        let mut follow_state =
            state_handle
                .write()
                .map_err(|_| SetCurrentSessionError::Denied {
                    reason: "follow state lock poisoned".to_string(),
                })?;

        if !follow_state.connected_clients.contains(&self_client_id) {
            return Err(SetCurrentSessionError::NotFound);
        }

        let revision = follow_state
            .selection(self_client_id)
            .map_err(|error| SetCurrentSessionError::Denied {
                reason: format!("{error:?}"),
            })?
            .revision;
        let reservation = follow_state
            .begin_selection(self_client_id, revision)
            .map_err(|error| SetCurrentSessionError::Denied {
                reason: format!("{error:?}"),
            })?;
        drop(follow_state);
        reservation
    };

    // The commit moves the client's session membership before it returns.
    commit_client_selection(
        events,
        host,
        Some(self_id),
        &clients_selection_commands_v1::client::CommitRequest {
            expected_revision: reservation.revision,
            context_id: None,
            session_id: Some(session_id),
        },
    )
    .await
    .map_err(|error| SetCurrentSessionError::Denied {
        reason: format!("selection commit failed; input suspended: {error:?}"),
    })?;
    let (follower_updates, followers_moved) = {
        let mut follow_state =
            state_handle
                .write()
                .map_err(|_| SetCurrentSessionError::Denied {
                    reason: "follow state lock poisoned".into(),
                })?;
        let updates =
            follow_state.sync_followers_from_leader(self_client_id, None, Some(next_session));
        let moved = events.hand_off(&mut follow_state);
        drop(follow_state);
        (updates, moved)
    };
    // A follower that could not move is reported by the reconciler; the
    // leader's own selection stands.
    let _ = followers_moved.settled(Some(host)).await;

    events.emit(ClientEvent::SessionSelected {
        client_id: self_id,
        session_id,
    });

    for update in follower_updates {
        if let Some(update_session) = update.session_id {
            events.emit(ClientEvent::FollowTargetChanged {
                follower_client_id: update.follower_client_id.0,
                leader_client_id: update.leader_client_id.0,
                context_id: update.context_id,
                session_id: update_session.0,
            });
        }
    }

    Ok(ClientAck { client_id: self_id })
}

fn list_clients_local(events: &ClientEvents) -> Result<Vec<ClientSummary>, String> {
    let Some(state) = events.states.get::<FollowState>() else {
        return Err("clients plugin state not registered".to_string());
    };
    let follow_state = state
        .read()
        .map_err(|_| "follow state lock poisoned".to_string())?;
    Ok(follow_state
        .list_clients()
        .iter()
        .map(primitive_summary_to_typed)
        .collect())
}

fn current_client_local(
    events: &ClientEvents,
    caller_client_id: Option<Uuid>,
) -> Result<ClientSummary, ClientQueryError> {
    let Some(self_id) = caller_client_id else {
        return Err(ClientQueryError::NoCurrentClient);
    };
    let Some(state) = events.states.get::<FollowState>() else {
        return Err(ClientQueryError::NoCurrentClient);
    };
    let follow_state = state
        .read()
        .map_err(|_| ClientQueryError::NoCurrentClient)?;
    follow_state
        .list_clients()
        .iter()
        .find(|entry| entry.id == self_id)
        .map(primitive_summary_to_typed)
        .ok_or(ClientQueryError::NotFound)
}

/// The principal a client connected as, when the host recorded one.
fn client_principal(events: &ClientEvents, client: ClientId) -> Option<Uuid> {
    events.principals.as_ref()?.principal(client.0)
}

/// The client `set-following-for` acts on: `requested`, which must be the
/// caller or an attached client of the caller's principal, or, when absent,
/// the caller principal's only attached client other than the caller.
fn resolve_follower(
    events: &ClientEvents,
    caller_client_id: Option<Uuid>,
    requested: Option<Uuid>,
) -> Result<Uuid, FollowForError> {
    let denied = |reason: String| FollowForError::Denied { reason };
    let caller = caller_client_id.ok_or_else(|| denied("no current client identity".into()))?;
    if requested == Some(caller) {
        return Ok(caller);
    }
    let principal = client_principal(events, ClientId(caller))
        .ok_or_else(|| denied("the calling client has no principal".into()))?;
    let attached: Vec<ClientId> = {
        let state = events
            .states
            .get::<FollowState>()
            .ok_or_else(|| denied("clients plugin state not registered".into()))?;
        let state = state
            .read()
            .map_err(|_| denied("follow state lock poisoned".into()))?;
        state
            .connected_clients
            .iter()
            .copied()
            .filter(|client| state.attached_stream_session(*client).is_some())
            .collect()
    };
    // Only an attachment of the same principal: a person may redirect their
    // own terminals, never someone else's.
    let eligible = |client: ClientId| {
        client.0 != caller
            && attached.contains(&client)
            && client_principal(events, client) == Some(principal)
    };
    if let Some(follower) = requested {
        return if eligible(ClientId(follower)) {
            Ok(follower)
        } else {
            Err(denied(format!(
                "client {follower} is not an attached client of yours"
            )))
        };
    }
    let candidates: Vec<Uuid> = attached
        .iter()
        .copied()
        .filter(|client| eligible(*client))
        .map(|client| client.0)
        .collect();
    match candidates.as_slice() {
        [] => Err(FollowForError::NoAttachment),
        [follower] => Ok(*follower),
        _ => Err(FollowForError::Ambiguous { candidates }),
    }
}

/// `clients-follow-v1.set-following-for`.
async fn set_following_for(
    events: &ClientEvents,
    host: &impl Host,
    caller_client_id: Option<Uuid>,
    follower: Option<Uuid>,
    req: &SetFollowingArgs,
) -> Result<ClientAck, FollowForError> {
    let follower = resolve_follower(events, caller_client_id, follower)?;
    set_following_of(events, host, Some(follower), req)
        .await
        .map_err(|error| match error {
            SetFollowingError::TargetNotFound => FollowForError::TargetNotFound,
            SetFollowingError::Denied { reason } => FollowForError::Denied { reason },
        })
}

/// Set or stop following for `follower` (the calling client, or another
/// attachment of its principal).
#[allow(clippy::too_many_lines)]
async fn set_following_of(
    events: &ClientEvents,
    host: &impl Host,
    follower_client_id: Option<Uuid>,
    req: &SetFollowingArgs,
) -> Result<ClientAck, SetFollowingError> {
    // Determine self-id for the returned `ClientAck`.
    let Some(self_id) = follower_client_id else {
        return Err(SetFollowingError::Denied {
            reason: "no current client identity".to_string(),
        });
    };
    let self_client_id = ClientId(self_id);

    // Validate inputs.
    if (req.target_client_id, req.global) == (None, true) {
        return Err(SetFollowingError::Denied {
            reason: "global follow requires an explicit target client id".to_string(),
        });
    }

    // Acquire plugin-owned FollowState.
    let Some(state_handle) = events.states.get::<FollowState>() else {
        return Err(SetFollowingError::Denied {
            reason: "clients plugin state not registered".to_string(),
        });
    };

    // Disable-follow path: target_client_id == None && global == false.
    if req.target_client_id.is_none() {
        let removed = {
            let mut follow_state = state_handle
                .write()
                .map_err(|_| SetFollowingError::Denied {
                    reason: "follow state lock poisoned".to_string(),
                })?;
            follow_state.stop_follow(self_client_id)
        };
        if removed {
            events.emit(ClientEvent::FollowChanged {
                client_id: self_id,
                target_client_id: None,
                global: false,
            });
            events.emit(ClientEvent::FollowStopped {
                follower_client_id: self_id,
            });
        }
        return Ok(ClientAck { client_id: self_id });
    }

    // Enable-follow path.
    let target_client_id = req.target_client_id.expect("validated above");
    let leader_client_id = ClientId(target_client_id);

    let (initial_target_context, initial_target_session) = {
        let mut follow_state = state_handle
            .write()
            .map_err(|_| SetFollowingError::Denied {
                reason: "follow state lock poisoned".to_string(),
            })?;
        match follow_state.start_follow(self_client_id, leader_client_id, req.global) {
            Ok(initial) => initial,
            Err(reason) => {
                return Err(SetFollowingError::Denied {
                    reason: reason.to_string(),
                });
            }
        }
    };
    // The leader's tab is its contexts selection, which tab switches update;
    // the follow state's record of it is written only on session changes and
    // can be stale. Prefer the selection authority when it has one.
    let (initial_target_context, initial_target_session) = if req.global {
        leader_selection(events, host, leader_client_id)
            .await
            .unwrap_or((initial_target_context, initial_target_session))
    } else {
        (initial_target_context, initial_target_session)
    };

    // For global follow, mirror the leader's selection onto the follower.
    // The reconciler selects the leader's context for it and moves its
    // session membership before this returns.
    if req.global {
        let moved = {
            let mut follow_state = state_handle
                .write()
                .map_err(|_| SetFollowingError::Denied {
                    reason: "follow state lock poisoned".to_string(),
                })?;
            follow_state.set_selected_target(
                self_client_id,
                initial_target_context,
                initial_target_session,
            );
            let _ = follow_state.sync_followers_from_leader(
                leader_client_id,
                initial_target_context,
                initial_target_session,
            );
            let moved = events.hand_off(&mut follow_state);
            drop(follow_state);
            moved
        };
        let _ = moved.settled(Some(host)).await;
        // Announce the follower's new tab so its attach retargets.
        if let Some(context) = initial_target_context {
            let _ = select_for_client(host, self_id, context).await;
        }
    }

    // Emit event-bus events for plugin consumers and cross-process
    // attach-UI subscribers via the generic plugin-bus forwarder.
    events.emit(ClientEvent::FollowChanged {
        client_id: self_id,
        target_client_id: Some(target_client_id),
        global: req.global,
    });
    events.emit(ClientEvent::FollowStarted {
        follower_client_id: self_id,
        leader_client_id: target_client_id,
        global: req.global,
    });
    if let Some(session_id) = initial_target_session {
        events.emit(ClientEvent::FollowTargetChanged {
            follower_client_id: self_id,
            leader_client_id: target_client_id,
            context_id: initial_target_context,
            session_id: session_id.0,
        });
    }

    Ok(ClientAck { client_id: self_id })
}

/// Keep global followers on their leader's tab. Contexts announces every
/// change of a client's current tab as `session-active-context-changed`
/// naming that client as initiator (its own tab switch, or a plugin
/// selecting for it). When the client leads global followers, each of them
/// is selected onto the same tab for itself, so its attach retargets exactly
/// as for its own selection. Follow state alone changes only through
/// `set-current-session`, which tab switches never call.
fn spawn_follow_observer(
    tasks: &bmux_plugin_sdk::HostAsyncHandle,
    bus: Arc<EventBus>,
    events: ClientEvents,
    host: PluginHostServices,
) -> std::result::Result<(), PluginCommandError> {
    use bmux_contexts_plugin_api::contexts_events::{self, ContextEvent};
    use switchy_async::sync::broadcast::error::RecvError;
    tasks
        .spawn_background(
            "clients-follow-observer",
            move |mut cancellation| async move {
                let kind = contexts_events::EVENT_KIND;
                let mut receiver = switchy_async::select! {
                    () = cancellation.cancelled() => return Ok(()),
                    ready = bus.subscribe_when_registered::<ContextEvent>(&kind) => match ready {
                        Ok(receiver) => receiver,
                        // Deactivation closes the activation's bus view; that
                        // can win the race with this task's cancellation.
                        Err(bmux_plugin::EventBusError::Closed) => return Ok(()),
                        Err(error) => return Err(error.to_string()),
                    }
                };
                loop {
                    let event = switchy_async::select! {
                        () = cancellation.cancelled() => return Ok(()),
                        event = receiver.recv() => event,
                    };
                    let event = match event {
                        Ok(event) => event,
                        Err(RecvError::Lagged(_)) => continue,
                        Err(RecvError::Closed) => return Ok(()),
                    };
                    let ContextEvent::SessionActiveContextChanged {
                        session_id,
                        context_id,
                        initiator_client_id: Some(leader),
                    } = *event
                    else {
                        continue;
                    };
                    // Each step runs to completion, as a blocking step did. The
                    // activation's host services mint a fresh invocation per
                    // call and fail closed once teardown begins.
                    follow_leader(
                        &events,
                        &host,
                        ClientId(leader),
                        context_id,
                        SessionId(session_id),
                    )
                    .await;
                }
            },
        )
        .map_err(PluginCommandError::failed)
}

/// Move every global follower of `leader` to the leader's new tab: the
/// reconciler records it and moves the follower's session membership, then
/// the tab is selected for the follower, announced so its attach retargets.
/// A follower whose move failed is not announced.
async fn follow_leader(
    events: &ClientEvents,
    host: &impl Host,
    leader: ClientId,
    context_id: Uuid,
    session_id: SessionId,
) {
    let Some(state) = events.states.get::<FollowState>() else {
        return;
    };
    let (updates, moved) = {
        let Ok(mut state) = state.write() else {
            return;
        };
        let updates = state.sync_followers_from_leader(leader, Some(context_id), Some(session_id));
        (updates, events.hand_off(&mut state))
    };
    let failed: Vec<ClientId> = moved
        .settled_each(Some(host))
        .await
        .into_iter()
        .filter_map(|(change, outcome)| outcome.is_err().then_some(change.client))
        .collect();
    for update in updates {
        let follower = update.follower_client_id;
        if failed.contains(&follower) {
            continue;
        }
        // Announce the follower's new tab so its attach retargets.
        if let Err(error) = select_for_client(host, follower.0, context_id).await {
            switchy_log::warn!(
                follower = %follower.0,
                %error,
                "a follower could not follow its leader to tab {context_id}"
            );
            continue;
        }
        events.emit(ClientEvent::FollowTargetChanged {
            follower_client_id: follower.0,
            leader_client_id: leader.0,
            context_id: Some(context_id),
            session_id: session_id.0,
        });
    }
}

async fn select_for_client(
    host: &impl Host,
    client_id: Uuid,
    context_id: Uuid,
) -> Result<(), String> {
    bmux_contexts_plugin_api::contexts_client_selection_v1::v1::Client::remote(host.clone())
        .select_for_client(client_id, context_id)
        .await
        .map_err(|error| error.to_string())?
        .map(|_| ())
        .map_err(|error| format!("{error:?}"))
}

/// The leader's current tab and the session it runs, from the contexts
/// selection authority, when the leader has selected one.
async fn leader_selection(
    events: &ClientEvents,
    host: &impl Host,
    leader: ClientId,
) -> Option<(Option<Uuid>, Option<SessionId>)> {
    let selected = match &events.owners {
        Some(owners) => selected_for_client(owners, leader).await,
        None => selected_for_client(host, leader).await,
    };
    let context = selected.ok()??;
    let session = context_session(events, host, context).await.ok()?;
    Some((Some(context), session.map(SessionId)))
}

async fn selected_for_client(host: &impl Host, client: ClientId) -> Result<Option<Uuid>, String> {
    bmux_contexts_plugin_api::contexts_bindings_v1::v1::Client::remote(host.clone())
        .selected_for_client(client.0)
        .await
        .map_err(|error| error.to_string())
}

/// Whether the sessions plugin knows session `session`.
async fn session_exists(
    events: &ClientEvents,
    host: &impl Host,
    session: Uuid,
) -> Result<bool, String> {
    match &events.owners {
        Some(owners) => known_session(owners, session).await,
        None => known_session(host, session).await,
    }
}

async fn known_session(host: &impl Host, session: Uuid) -> Result<bool, String> {
    match bmux_sessions_plugin_api::sessions_state::v1::Client::remote(host.clone())
        .get_session(bmux_sessions_plugin_api::sessions_state::SessionSelector {
            id: Some(session),
            name: None,
        })
        .await
        .map_err(|error| error.to_string())?
    {
        Ok(_) => Ok(true),
        Err(bmux_sessions_plugin_api::sessions_state::SessionQueryError::NotFound) => Ok(false),
        Err(error) => Err(format!("{error:?}")),
    }
}

/// The session context `context` runs, if it runs one.
async fn context_session(
    events: &ClientEvents,
    host: &impl Host,
    context: Uuid,
) -> Result<Option<Uuid>, String> {
    match &events.owners {
        Some(owners) => bound_session(owners, context).await,
        None => bound_session(host, context).await,
    }
}

async fn bound_session(host: &impl Host, context: Uuid) -> Result<Option<Uuid>, String> {
    Ok(
        bmux_contexts_plugin_api::contexts_bindings_v1::v1::Client::remote(host.clone())
            .list_session_bindings()
            .await
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|binding| binding.context_id == context)
            .map(|binding| binding.session_id),
    )
}

/// Record `context` as `client`'s context selection, without announcing it.
async fn record_context(host: &impl Host, client: Uuid, context: Uuid) -> Result<(), String> {
    bmux_contexts_plugin_api::contexts_selection_record_v1::v1::Client::remote(host.clone())
        .record_for_client(client, context)
        .await
        .map(|_recorded| ())
        .map_err(|error| error.to_string())
}

async fn reconcile_client_membership(
    host: &impl Host,
    client_id: Uuid,
    previous: Option<Uuid>,
    next: Option<Uuid>,
) -> Result<(), String> {
    let result = bmux_sessions_plugin_api::sessions_commands::v1::Client::remote(host.clone())
        .reconcile_client_membership(client_id, previous, next)
        .await
        .map_err(|err| err.to_string())?;
    result.map(|_| ()).map_err(|err| format!("{err:?}"))
}

const fn primitive_summary_to_typed(summary: &PrimitiveClientSummary) -> ClientSummary {
    ClientSummary {
        id: summary.id,
        selected_session_id: summary.selected_session_id,
        selected_context_id: summary.selected_context_id,
        following_client_id: summary.following_client_id,
        following_global: summary.following_global,
    }
}

bmux_plugin_sdk::plugin!(ClientsPlugin);

bmux_snapshot_runtime::serve_own_participants!(ClientsPlugin, snapshot);

/// Request policy for this implementation's trusted application composition.
///
/// This function does not issue authority. The application must retain it against
/// the verified selected artifact and exact loaded instance, then run it inside
/// the admitted invocation before executing the request. Manifests and dynamic
/// plugin exports cannot select this policy or approve their own replacement.
/// Caller provenance is supplied by the host, never by the encoded request.
///
/// # Errors
/// Rejects malformed IPC and operations outside this implementation's needs.
// The composition callback contract uses the SDK's rich error type by value.
#[allow(clippy::result_large_err)]
pub fn authorize_kernel_request(encoded: &[u8]) -> bmux_plugin_sdk::Result<()> {
    let request: bmux_ipc::Request = bmux_ipc::decode(encoded).map_err(|error| {
        bmux_plugin_sdk::PluginError::ServiceProtocol {
            details: error.to_string(),
        }
    })?;
    if matches!(request, bmux_ipc::Request::CurrentStreamProvenance) {
        Ok(())
    } else {
        Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
            operation: "clients_kernel_request_policy",
        })
    }
}

#[cfg(test)]
mod kernel_request_policy_tests {
    #[test]
    fn composition_policy_is_narrow_and_rejects_invalid_requests() {
        let provenance = bmux_ipc::encode(&bmux_ipc::Request::CurrentStreamProvenance).unwrap();
        assert!(super::authorize_kernel_request(&provenance).is_ok());
        let unrelated = bmux_ipc::encode(&bmux_ipc::Request::Ping).unwrap();
        assert!(super::authorize_kernel_request(&unrelated).is_err());
        assert!(super::authorize_kernel_request(b"invalid IPC").is_err());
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

    #[test]
    fn embedded_declaration_carries_generated_reentrant_query_without_duplicate_route() {
        let definition = super::plugin_definition();
        let manifest = bmux_plugin::PluginManifest::from_toml_str(
            definition
                .metadata
                .manifest_toml
                .as_deref()
                .expect("definition embeds its manifest"),
        )
        .unwrap();
        let declaration = manifest.to_declaration().unwrap();
        let identity: Vec<_> = declaration
            .services
            .iter()
            .filter(|service| service.interface_id == "clients-identity/v1")
            .collect();
        // The explicit manifest route and the generated declaration merge
        // into one endpoint that keeps the BPDL reentrant set.
        assert_eq!(identity.len(), 1);
        assert!(identity[0].is_reentrant_query("current-stream-provenance"));
        assert!(!identity[0].is_reentrant_query("current-principal"));
    }
}

#[cfg(test)]
mod presence_tests {
    use super::*;

    fn events_with(clients: &[Uuid]) -> ClientEvents {
        let states = Arc::new(PluginStateRegistry::new());
        let mut follow = FollowState::default();
        for client in clients {
            follow.connect_client(ClientId(*client));
            follow
                .selected_contexts
                .insert(ClientId(*client), Some(*client));
            follow.set_attached_stream_session(ClientId(*client), Some(SessionId(*client)));
        }
        let state = Arc::new(RwLock::new(follow));
        states.register::<FollowState>(&state);
        ClientEvents::new(None, states)
    }

    fn focused(events: &ClientEvents) -> Vec<(Uuid, bool)> {
        list_presence(events)
            .into_iter()
            .map(|presence| (presence.client_id, presence.terminal_focused))
            .collect()
    }

    /// A client's terminal counts as focused until it reports otherwise;
    /// each client reports only its own, and disconnecting forgets it.
    #[test]
    fn terminal_focus_is_reported_per_client() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let events = events_with(&[a, b]);
        assert_eq!(focused(&events), [(a, true), (b, true)]);
        assert_eq!(
            list_presence(&events)[0].selected_context_id,
            Some(a),
            "with what it shows"
        );
        set_terminal_focus(&events, Some(a), false).unwrap();
        assert_eq!(focused(&events), [(a, false), (b, true)]);
        set_terminal_focus(&events, Some(a), true).unwrap();
        assert_eq!(focused(&events), [(a, true), (b, true)]);
        set_terminal_focus(&events, Some(b), false).unwrap();
        let state = events.states.get::<FollowState>().unwrap();
        state.write().unwrap().disconnect_client(ClientId(b));
        assert_eq!(focused(&events), [(a, true)]);
        assert!(state.read().unwrap().unfocused_terminals.is_empty());
        assert_eq!(
            set_terminal_focus(&events, None, false),
            Err(PresenceError::NoCurrentClient)
        );
    }

    /// A connected client without an attach stream (a CLI command) shows
    /// nothing, whatever it selected.
    #[test]
    fn only_attached_clients_are_present() {
        let (attached, command) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let events = events_with(&[attached, command]);
        let state = events.states.get::<FollowState>().unwrap();
        state
            .write()
            .unwrap()
            .set_attached_stream_session(ClientId(command), None);
        assert_eq!(focused(&events), [(attached, true)]);
    }
}

#[cfg(test)]
mod follow_for_tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Clients as `(id, principal, attached)`.
    fn events_with(clients: &[(Uuid, Uuid, bool)]) -> ClientEvents {
        let states = Arc::new(PluginStateRegistry::new());
        let mut follow = FollowState::default();
        let mut principals = BTreeMap::new();
        for (client, principal, attached) in clients {
            follow.connect_client(ClientId(*client));
            if *attached {
                follow.set_attached_stream_session(ClientId(*client), Some(SessionId(*client)));
            }
            principals.insert(*client, *principal);
        }
        states.register::<FollowState>(&Arc::new(RwLock::new(follow)));
        ClientEvents::new(None, states).with_principals(Some(
            bmux_plugin::connection_principals::PrincipalPort::local(Arc::new(move |client| {
                principals.get(&client).copied()
            })),
        ))
    }

    /// A command line acts for its principal's only attachment, refuses to
    /// guess between several, and never reaches another principal's
    /// attachment, nor a client of its own that is not attached.
    #[test]
    fn a_command_line_acts_only_for_an_unambiguous_attachment_of_its_principal() {
        let (me, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let (cli, a, b, theirs, idle) = (
            Uuid::from_u128(10),
            Uuid::from_u128(11),
            Uuid::from_u128(12),
            Uuid::from_u128(13),
            Uuid::from_u128(14),
        );
        let one = events_with(&[
            (cli, me, false),
            (a, me, true),
            (theirs, other, true),
            (idle, me, false),
        ]);
        assert_eq!(resolve_follower(&one, Some(cli), None), Ok(a));
        assert_eq!(resolve_follower(&one, Some(cli), Some(a)), Ok(a));
        assert_eq!(resolve_follower(&one, Some(cli), Some(cli)), Ok(cli));
        for refused in [theirs, idle, Uuid::from_u128(99)] {
            assert!(
                matches!(
                    resolve_follower(&one, Some(cli), Some(refused)),
                    Err(FollowForError::Denied { .. })
                ),
                "{refused} must be refused"
            );
        }
        assert!(matches!(
            resolve_follower(&one, None, None),
            Err(FollowForError::Denied { .. })
        ));

        let two = events_with(&[(cli, me, false), (a, me, true), (b, me, true)]);
        assert_eq!(
            resolve_follower(&two, Some(cli), None),
            Err(FollowForError::Ambiguous {
                candidates: vec![a, b]
            })
        );
        assert_eq!(resolve_follower(&two, Some(cli), Some(b)), Ok(b));

        let none = events_with(&[(cli, me, false), (theirs, other, true)]);
        assert_eq!(
            resolve_follower(&none, Some(cli), None),
            Err(FollowForError::NoAttachment)
        );
    }
}
