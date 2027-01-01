//! bmux contexts plugin — authoritative owner of context lifecycle and state.
//!
//! Provides typed services for other plugins and attach-side callers
//! to list, create, select, and close contexts. State lives in this
//! plugin's address space; server never names `ContextState`.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
#![allow(clippy::result_large_err)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_contexts_plugin_api::export_schema,
            crate_path: ::bmux_contexts_plugin_api,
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

pub mod context_state;
pub use context_state::ContextState;

use bmux_clients_plugin_api::clients_state;
use bmux_context_state::{
    ContextSelector as PrimitiveContextSelector, ContextStateReader, ContextStateSnapshot,
    ContextStateWriter, ContextSummary as PrimitiveContextSummary,
};
use bmux_contexts_plugin_api::contexts_bindings_events_v1::{self, BindingsEvent};
use bmux_contexts_plugin_api::contexts_cleared_selections_v1::{self, ClearedSelections};
use bmux_contexts_plugin_api::contexts_commands::{
    self, CloseContextError, ContextAck, CreateContextError, RenameContextError,
    SelectContextError, SetContextAttributesError,
};
use bmux_contexts_plugin_api::contexts_creation_events_v1::{self, CreationEvent};
use bmux_contexts_plugin_api::contexts_events::{self, ContextEvent};
use bmux_contexts_plugin_api::contexts_selection_events::{self, ClientSelectionEvent};
use bmux_contexts_plugin_api::contexts_state::{
    self, ContextQueryError, ContextSelector as StateContextSelector, ContextSummary,
};
use bmux_contexts_plugin_api::{
    contexts_activation_v1, contexts_adoption_v1, contexts_bindings_v1,
    contexts_client_selection_v1, contexts_client_view_v1, contexts_creation_order_v1,
    contexts_lost_selections_v1, contexts_selection_record_v1, contexts_selection_state_v1,
    contexts_session_removal_v1, contexts_spawn_v1, contexts_visits_v1,
};
use bmux_plugin::EventBus;
use bmux_plugin_sdk::author::{self, Activation, Call, Declarations, Plugin};
use bmux_plugin_sdk::host_points::extension_points::connections_v1 as connections;
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::{
    PluginEventKind, ServiceKind, StatefulPlugin, StatefulPluginError, StatefulPluginHandle,
    StatefulPluginResult, StatefulPluginSnapshot,
};
use bmux_session_models::{ClientId, SessionId};
use bmux_sessions_plugin_api::sessions_commands::{self, RenameSessionError};
use bmux_sessions_plugin_api::sessions_state::SessionSelector;
use bmux_snapshot_plugin_api::extension_points::participant_v1 as participant;
use bmux_snapshot_runtime::SavedState;
use std::collections::BTreeMap;
use std::future::Future;
use switchy_thread::sync::{Arc, RwLock};
use switchy_uuid::Uuid;

/// Why the neutral writer refuses to select for a client whose selection
/// was explicitly cleared.
const SELECTION_CLEARED: &str =
    "client selection was cleared; select through the contexts service to resume";

/// Adapter wrapping the plugin's `Arc<SavedState<ContextState>>` and
/// implementing the domain-agnostic [`ContextStateReader`] +
/// [`ContextStateWriter`] traits from `bmux_context_state`.
///
/// The snapshot participant saves and restores context state through it,
/// and a client's disconnection drops its selection through it.
///
/// Every removal through this surface (for example the session-death
/// teardown pane-runtime performs) is announced as `ContextEvent::Closed`
/// on the contexts plugin's own bus, so consumers observe confirmed deletion
/// no matter which path removed the context.
struct ContextStateAdapter {
    inner: Arc<SavedState<ContextState>>,
    events: ContextEvents,
}

impl ContextStateAdapter {
    fn with_read<T>(&self, f: impl FnOnce(&ContextState) -> T, fallback: T) -> T {
        self.inner.read().map_or(fallback, |guard| f(&guard))
    }

    fn with_write<T>(&self, f: impl FnOnce(&mut ContextState) -> T, fallback: T) -> T {
        self.inner
            .write()
            .map_or(fallback, |mut guard| f(&mut guard))
    }
}

impl ContextStateReader for ContextStateAdapter {
    fn list(&self) -> Vec<PrimitiveContextSummary> {
        self.with_read(ContextState::list, Vec::<PrimitiveContextSummary>::new())
    }

    fn current_for_client(&self, client_id: ClientId) -> Option<PrimitiveContextSummary> {
        self.with_read(|state| state.current_for_client(client_id), None)
    }

    fn current_session_for_client(&self, client_id: ClientId) -> Option<SessionId> {
        self.with_read(|state| state.current_session_for_client(client_id), None)
    }

    fn context_for_session(&self, session_id: SessionId) -> Option<Uuid> {
        self.with_read(|state| state.context_for_session(session_id), None)
    }

    fn resolve_id(
        &self,
        selector: &PrimitiveContextSelector,
    ) -> std::result::Result<Uuid, &'static str> {
        self.with_read(
            |state| state.resolve_id(selector),
            Err("context-state lock poisoned"),
        )
    }

    fn selection_cleared_for_client(&self, client_id: ClientId) -> bool {
        self.with_read(|state| state.selection_cleared(client_id), false)
    }
}

impl ContextStateAdapter {
    /// Announce removals after the state lock is released.
    fn announce_closed(&self, removed: impl IntoIterator<Item = Uuid>) {
        for context_id in removed {
            self.events.emit(ContextEvent::Closed { context_id });
        }
    }
}

impl ContextStateWriter for ContextStateAdapter {
    fn create(
        &self,
        client_id: ClientId,
        name: Option<String>,
        attributes: BTreeMap<String, String>,
    ) -> PrimitiveContextSummary {
        let fallback = PrimitiveContextSummary {
            id: Uuid::nil(),
            name: name.clone(),
            attributes: attributes.clone(),
        };
        let created = self.with_write(|state| state.create(client_id, name, attributes), fallback);
        self.events.bindings_changed();
        created
    }

    /// Other components use this neutral writer to re-assert a client's
    /// selection on its behalf (the server mirrors the client's remembered
    /// target on every request), so it never ends an explicit clear: only
    /// the contexts service's own selection operations do. Refused while
    /// the client's selection is cleared.
    fn select_for_client(
        &self,
        client_id: ClientId,
        selector: &PrimitiveContextSelector,
    ) -> std::result::Result<PrimitiveContextSummary, &'static str> {
        self.with_write(
            |state| {
                if state.selection_cleared(client_id) {
                    return Err(SELECTION_CLEARED);
                }
                state.select_for_client(client_id, selector)
            },
            Err("context-state lock poisoned"),
        )
    }

    fn rename(
        &self,
        selector: &PrimitiveContextSelector,
        name: String,
    ) -> std::result::Result<PrimitiveContextSummary, &'static str> {
        self.with_write(
            |state| state.rename(selector, name),
            Err("context-state lock poisoned"),
        )
    }

    fn set_attributes(
        &self,
        selector: &PrimitiveContextSelector,
        attributes: BTreeMap<String, String>,
    ) -> std::result::Result<PrimitiveContextSummary, &'static str> {
        let set = self.with_write(
            |state| state.set_attributes(selector, attributes),
            Err("context-state lock poisoned"),
        );
        self.events.bindings_changed();
        set
    }

    fn close(
        &self,
        client_id: ClientId,
        selector: &PrimitiveContextSelector,
        force: bool,
    ) -> std::result::Result<(Uuid, Option<SessionId>), &'static str> {
        let closed = self.with_write(
            |state| state.close(client_id, selector, force),
            Err("context-state lock poisoned"),
        );
        if let Ok((context_id, _)) = &closed {
            self.announce_closed([*context_id]);
        }
        closed
    }

    fn remove_contexts_for_session(&self, session_id: SessionId) -> Vec<Uuid> {
        let removed = self.with_write(
            |state| state.remove_contexts_for_session(session_id),
            Vec::new(),
        );
        self.announce_closed(removed.iter().copied());
        removed
    }

    fn bind_session(
        &self,
        context_id: Uuid,
        session_id: SessionId,
    ) -> std::result::Result<(), &'static str> {
        let bound = self.with_write(
            |state| state.bind_session(context_id, session_id),
            Err("context-state lock poisoned"),
        );
        self.events.bindings_changed();
        bound
    }

    fn disconnect_client(&self, client_id: ClientId) {
        self.with_write(|state| state.disconnect_client(client_id), ());
        self.events.publish_cleared_selections();
    }

    fn clear_selection_for_client(&self, client_id: ClientId) -> bool {
        let had_selection = self.with_write(|state| state.clear_selection(client_id), false);
        self.events.publish_cleared_selections();
        had_selection
    }

    fn remove_context_by_id(
        &self,
        context_id: Uuid,
        preferred_client: Option<ClientId>,
    ) -> Option<(Uuid, Option<SessionId>)> {
        let removed = self.with_write(
            |state| state.remove_context_by_id(context_id, preferred_client),
            None,
        );
        if let Some((context_id, _)) = &removed {
            self.announce_closed([*context_id]);
        }
        removed
    }

    fn snapshot(&self) -> ContextStateSnapshot {
        self.with_read(
            bmux_snapshot_runtime::Saved::saved,
            ContextStateSnapshot::default(),
        )
    }

    fn restore_snapshot(&self, snapshot: ContextStateSnapshot) {
        self.with_write(|state| state.restore(snapshot), ());
        // Restored bindings are announced by nothing else.
        self.events.bindings_changed();
    }
}

// ── StatefulPlugin participant for persistence ─────────────────────

/// Stable id for the context-state snapshot surface.
const CONTEXTS_STATEFUL_ID: PluginEventKind =
    PluginEventKind::from_static("bmux.contexts/context-state");

/// Current snapshot schema version for context-state.
const CONTEXTS_STATEFUL_VERSION: u32 = 1;

/// Snapshot participant that serializes the plugin's [`ContextState`]
/// via the domain-agnostic [`ContextStateWriter::snapshot`] /
/// [`ContextStateWriter::restore_snapshot`] hooks.
struct ContextsStatefulPlugin {
    writer: Arc<dyn ContextStateWriter>,
}

impl StatefulPlugin for ContextsStatefulPlugin {
    fn id(&self) -> PluginEventKind {
        CONTEXTS_STATEFUL_ID
    }

    fn restore_dependencies(&self) -> Vec<PluginEventKind> {
        vec![PluginEventKind::from_static(
            "bmux.sessions/session-manager",
        )]
    }

    fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
        let snap = self.writer.snapshot();
        let bytes =
            serde_json::to_vec(&snap).map_err(|err| StatefulPluginError::SnapshotFailed {
                plugin: CONTEXTS_STATEFUL_ID.as_str().to_string(),
                details: err.to_string(),
            })?;
        Ok(StatefulPluginSnapshot::new(
            CONTEXTS_STATEFUL_ID,
            CONTEXTS_STATEFUL_VERSION,
            bytes,
        ))
    }

    fn validate_snapshot(&self, snapshot: &StatefulPluginSnapshot) -> StatefulPluginResult<()> {
        decode_contexts_snapshot(snapshot).map(|_| ())
    }

    fn restore_snapshot(&self, snapshot: StatefulPluginSnapshot) -> StatefulPluginResult<()> {
        self.writer
            .restore_snapshot(decode_contexts_snapshot(&snapshot)?);
        Ok(())
    }
}

fn decode_contexts_snapshot(
    snapshot: &StatefulPluginSnapshot,
) -> StatefulPluginResult<ContextStateSnapshot> {
    if snapshot.version != CONTEXTS_STATEFUL_VERSION {
        return Err(StatefulPluginError::UnsupportedVersion {
            plugin: CONTEXTS_STATEFUL_ID.as_str().to_string(),
            version: snapshot.version,
            expected: vec![CONTEXTS_STATEFUL_VERSION],
        });
    }
    serde_json::from_slice(&snapshot.bytes).map_err(|err| StatefulPluginError::RestoreFailed {
        plugin: CONTEXTS_STATEFUL_ID.as_str().to_string(),
        details: err.to_string(),
    })
}

// ── Service selectors ─────────────────────────────────────────────────

fn primitive_selector(selector: &StateContextSelector) -> Option<PrimitiveContextSelector> {
    if let Some(id) = selector.id {
        return Some(PrimitiveContextSelector::ById(id));
    }
    selector
        .name
        .as_ref()
        .map(|name| PrimitiveContextSelector::ByName(name.clone()))
}

// ── Plugin entrypoint ────────────────────────────────────────────────

/// This activation's context event publisher and context state. Without a
/// host-supplied bus events are dropped; without an activation there is no
/// state. Neither ever falls back to process-wide state.
#[derive(Clone, Default)]
struct ContextEvents {
    bus: Option<Arc<EventBus>>,
    state: Option<Arc<SavedState<ContextState>>>,
    /// The cleared selections last published, held while publishing so
    /// publications never overtake one another.
    cleared_published: Arc<switchy_thread::sync::Mutex<Vec<Uuid>>>,
}

impl ContextEvents {
    fn new(bus: Option<Arc<EventBus>>, state: Option<Arc<SavedState<ContextState>>>) -> Self {
        Self {
            bus,
            state,
            cleared_published: Arc::default(),
        }
    }

    /// Publish the cleared selections on `contexts-cleared-selections-v1`
    /// when they differ from the last publication. Every change of
    /// selection is announced or follows one of the explicit calls, which
    /// all come after the state lock is released.
    fn publish_cleared_selections(&self) {
        let (Some(bus), Some(state)) = (&self.bus, &self.state) else {
            return;
        };
        let Ok(mut published) = self.cleared_published.lock() else {
            return;
        };
        let Ok(cleared) = state.read().map(|state| state.cleared_selections()) else {
            return;
        };
        if *published == cleared {
            return;
        }
        if bus
            .publish_state(
                &contexts_cleared_selections_v1::STATE_KIND,
                ClearedSelections {
                    client_ids: cleared.clone(),
                },
            )
            .is_ok()
        {
            *published = cleared;
        }
    }

    fn emit(&self, event: ContextEvent) {
        let rebinds = matches!(
            event,
            ContextEvent::Created { .. }
                | ContextEvent::Closed { .. }
                | ContextEvent::SessionActiveContextChanged { .. }
        );
        if let Some(bus) = &self.bus {
            let _ = bus.emit(&contexts_events::EVENT_KIND, event);
        }
        if rebinds {
            self.bindings_changed();
        }
        self.publish_cleared_selections();
    }

    /// Say the session bindings may have changed (see
    /// `contexts-bindings-events-v1`). Every context creation, close and
    /// selection announces it; other binding changes call it directly.
    fn bindings_changed(&self) {
        if let Some(bus) = &self.bus {
            let _ = bus.emit(
                &contexts_bindings_events_v1::EVENT_KIND,
                BindingsEvent::Changed,
            );
        }
        self.publish_cleared_selections();
    }

    /// Say that `client`, bound to `principal`, created `context`.
    fn created_by(&self, context: Uuid, client: ClientId, principal: Option<Uuid>) {
        if let (Some(bus), Some(principal_id)) = (&self.bus, principal) {
            let _ = bus.emit(
                &contexts_creation_events_v1::EVENT_KIND,
                CreationEvent::CreatedBy {
                    context_id: context,
                    client_id: client.0,
                    principal_id,
                },
            );
        }
    }

    fn emit_selection(&self, event: ClientSelectionEvent) {
        if let Some(bus) = &self.bus {
            let _ = bus.emit(&contexts_selection_events::EVENT_KIND, event);
        }
        self.publish_cleared_selections();
    }

    /// Retrieve the plugin-owned `ContextState` handle.
    ///
    /// Returns `Err` rather than panicking when there is none: the typical
    /// cause is a handler firing on an instance whose `activate` did not
    /// run (typed dispatch should forward to the activated provider).
    fn local_state(&self) -> Result<Arc<SavedState<ContextState>>, String> {
        self.state.clone().ok_or_else(|| {
            "contexts-plugin: no ContextState for this instance \
             (activate did not run here; typed dispatch should forward to the \
             activated provider)"
                .to_string()
        })
    }
}

#[derive(Default)]
pub struct ContextsPlugin {
    events: RwLock<ContextEvents>,
    /// The context state's snapshot participant.
    snapshot: bmux_snapshot_runtime::OwnParticipants,
}

impl ContextsPlugin {
    /// An instance over explicit context state, for hosts and tests that
    /// compose the plugin directly rather than through activation.
    #[must_use]
    pub fn with_state(state: Arc<SavedState<ContextState>>) -> Self {
        Self {
            events: RwLock::new(ContextEvents::new(None, Some(state))),
            snapshot: bmux_snapshot_runtime::OwnParticipants::new(),
        }
    }

    fn events(&self) -> ContextEvents {
        self.events.read().map_or_default(|events| events.clone())
    }

    /// Serve one service invocation through the generated dispatchers, the
    /// way the host serves an activated instance, for hosts and tests that
    /// compose the plugin directly (see [`Self::with_state`]). Onward
    /// calls use the context's host services; the caller's client is the
    /// context's.
    pub async fn serve(&self, context: NativeServiceContext) -> ServiceResponse {
        let call = Call::from_service(
            bmux_plugin_sdk::PluginCallContext {
                callback_execution: None,
                invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
                cancellation: bmux_plugin_sdk::ServiceCancellation::new(),
                host_services: context.host_service_port.clone(),
            },
            &context,
        );
        let interface = context.request.service.interface_id.clone();
        let served = match interface.as_str() {
            id if id == contexts_visits_v1::INTERFACE_ID.as_str() => {
                contexts_visits_v1::v1::dispatch(self, call, context).await
            }
            id if id == contexts_creation_order_v1::INTERFACE_ID.as_str() => {
                contexts_creation_order_v1::v1::dispatch(self, call, context).await
            }
            id if id == contexts_state::INTERFACE_ID.as_str() => {
                contexts_state::v1::dispatch(self, call, context).await
            }
            id if id == contexts_commands::INTERFACE_ID.as_str() => {
                contexts_commands::v1::dispatch(self, call, context).await
            }
            id if id == contexts_activation_v1::INTERFACE_ID.as_str() => {
                contexts_activation_v1::v1::dispatch(self, call, context).await
            }
            id if id == contexts_client_selection_v1::INTERFACE_ID.as_str() => {
                contexts_client_selection_v1::v1::dispatch(self, call, context).await
            }
            id if id == contexts_spawn_v1::INTERFACE_ID.as_str() => {
                contexts_spawn_v1::v1::dispatch(self, call, context).await
            }
            id if id == contexts_adoption_v1::INTERFACE_ID.as_str() => {
                contexts_adoption_v1::v1::dispatch(self, call, context).await
            }
            other => {
                return ServiceResponse::error(
                    "unsupported_service_interface",
                    format!("interface '{other}' is not served by bmux.contexts"),
                );
            }
        };
        served.unwrap_or_else(|error| author::error_response(&error))
    }
}

fn slot_mut<T>(
    slot: &switchy_thread::sync::RwLock<T>,
) -> std::result::Result<
    switchy_thread::sync::RwLockWriteGuard<'_, T>,
    bmux_plugin_sdk::PluginCommandError,
> {
    slot.write()
        .map_err(|_| bmux_plugin_sdk::PluginCommandError::failed("plugin state lock poisoned"))
}

impl Plugin for ContextsPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contexts_visits_v1::v1::ContextsVisitsV1>()
            .provide::<dyn contexts_creation_order_v1::v1::ContextsCreationOrderV1>()
            .provide::<dyn contexts_state::v1::ContextsState>()
            .provide::<dyn contexts_commands::v1::ContextsCommands>()
            .provide::<dyn contexts_activation_v1::v1::ContextsActivationV1>()
            .provide::<dyn contexts_client_selection_v1::v1::ContextsClientSelectionV1>()
            .provide::<dyn contexts_selection_record_v1::v1::ContextsSelectionRecordV1>()
            .provide::<dyn contexts_client_view_v1::v1::ContextsClientViewV1>()
            .provide::<dyn contexts_bindings_v1::v1::ContextsBindingsV1>()
            .provide::<dyn contexts_session_removal_v1::v1::ContextsSessionRemovalV1>()
            .provide::<dyn contexts_selection_state_v1::v1::ContextsSelectionStateV1>()
            .provide::<dyn contexts_lost_selections_v1::v1::ContextsLostSelectionsV1>()
            .provide::<dyn contexts_spawn_v1::v1::ContextsSpawnV1>()
            .provide::<dyn contexts_adoption_v1::v1::ContextsAdoptionV1>()
            // The snapshot plugin saves and restores this state through its
            // participant point, in either packaging mode.
            .extend::<participant::Point>()
            // A client whose connection ended loses its selection, in
            // either packaging mode.
            .extend::<connections::Point>();
    }

    // Activation only registers state and channels; nothing to await.
    fn activate(&self, cx: &mut Activation) -> impl Future<Output = author::Result<()>> + Send {
        std::future::ready(self.activate_with(&cx.native_with_capabilities(), cx.host().ok()))
    }
}

// The behaviors are async by signature; dropping a selection is a
// synchronous state change.
#[allow(clippy::unused_async_trait_impl)]
impl connections::Behavior for ContextsPlugin {
    async fn connected(
        &self,
        _cx: &Call,
        _client: ::switchy_uuid::Uuid,
        _principal: ::switchy_uuid::Uuid,
    ) -> author::Result<()> {
        Ok(())
    }

    async fn disconnected(&self, _cx: &Call, client: ::switchy_uuid::Uuid) -> author::Result<()> {
        let events = self.events();
        if let Some(inner) = events.state.clone() {
            ContextStateAdapter { inner, events }.disconnect_client(ClientId(client));
        }
        Ok(())
    }

    async fn attached(&self, _cx: &Call, _client: ::switchy_uuid::Uuid) -> author::Result<bool> {
        Ok(false)
    }
}

impl ContextsPlugin {
    fn activate_with(
        &self,
        context: &NativeLifecycleContext,
        host: Option<PluginHostServices>,
    ) -> std::result::Result<(), PluginCommandError> {
        let state: Arc<SavedState<ContextState>> = Arc::new(host.map_or_else(
            || SavedState::new(ContextState::default()),
            |host| {
                let changes = bmux_snapshot_runtime::changes_report!(
                    "contexts-snapshot-changes",
                    host.clone()
                );
                let removals =
                    bmux_snapshot_runtime::removals_report!("contexts-snapshot-removals", host);
                SavedState::reporting(ContextState::default(), move || changes.signal())
                    .reporting_removals(move || removals.signal())
            },
        ));
        *slot_mut(&self.events)? = ContextEvents::new(
            bmux_plugin::activation_event_bus(context),
            Some(Arc::clone(&state)),
        );

        // The snapshot plugin drives save and restore over context state
        // through this participant on its schedule.
        let writer_for_snapshot: Arc<dyn ContextStateWriter> = Arc::new(ContextStateAdapter {
            inner: state,
            events: self.events(),
        });
        let stateful = StatefulPluginHandle::new(ContextsStatefulPlugin {
            writer: writer_for_snapshot,
        });
        self.snapshot.install(stateful)?;

        // Register the typed event channel for `contexts-events` on this
        // activation's bus; consumers subscribe through their own views.
        if let Some(bus) = &self.events().bus {
            bus.register_channel::<ContextEvent>(contexts_events::EVENT_KIND);
            bus.register_channel::<ClientSelectionEvent>(contexts_selection_events::EVENT_KIND);
            bus.register_channel::<BindingsEvent>(contexts_bindings_events_v1::EVENT_KIND);
            bus.register_channel::<CreationEvent>(contexts_creation_events_v1::EVENT_KIND);
            // Nothing is cleared yet; restoring clears nothing either.
            bus.register_state_channel::<ClearedSelections>(
                contexts_cleared_selections_v1::STATE_KIND,
                ClearedSelections {
                    client_ids: Vec::new(),
                },
            );
        }
        Ok(())
    }
}

// ── Generated providers ──────────────────────────────────────────────
//
// Each provider method runs inside its invocation's callback entry, so the
// onward calls it awaits carry the invocation as their call-chain parent.
// Calls through the bundled direct fast path carry no caller client and
// resolve it through `clients-state`, as host-routed calls without one do.

impl contexts_visits_v1::v1::ContextsVisitsV1 for ContextsPlugin {
    async fn list_visits(&self, cx: &Call) -> author::Result<Result<Vec<Uuid>, String>> {
        Ok(list_visits_local(&self.events(), cx, cx.caller_client_id()).await)
    }
}

impl contexts_creation_order_v1::v1::ContextsCreationOrderV1 for ContextsPlugin {
    fn list_creation_order(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<Vec<contexts_creation_order_v1::ContextCreationOrder>>> + Send
    {
        std::future::ready(list_creation_order_local(&self.events()).map_err(author::Error::failed))
    }
}

impl contexts_state::v1::ContextsState for ContextsPlugin {
    fn list_contexts(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<Vec<ContextSummary>>> + Send {
        std::future::ready(list_contexts_local(&self.events()).map_err(author::Error::failed))
    }

    fn get_context(
        &self,
        _cx: &Call,
        selector: StateContextSelector,
    ) -> impl Future<Output = author::Result<Result<ContextSummary, ContextQueryError>>> + Send
    {
        std::future::ready(
            get_context_local(&self.events(), &selector).map_err(author::Error::failed),
        )
    }

    async fn current_context(&self, cx: &Call) -> author::Result<Option<ContextSummary>> {
        current_context_local(&self.events(), cx, cx.caller_client_id())
            .await
            .map_err(author::Error::failed)
    }
}

impl contexts_spawn_v1::v1::ContextsSpawnV1 for ContextsPlugin {
    async fn create_context(
        &self,
        cx: &Call,
        name: Option<String>,
        attributes: BTreeMap<String, String>,
        options: contexts_spawn_v1::InitialShellOptions,
    ) -> author::Result<Result<ContextAck, CreateContextError>> {
        Ok(create_context_with_options(
            &self.events(),
            cx,
            cx.caller_client_id(),
            name,
            attributes,
            Some(options),
        )
        .await)
    }
}

impl contexts_adoption_v1::v1::ContextsAdoptionV1 for ContextsPlugin {
    async fn create_context_for_session(
        &self,
        cx: &Call,
        session_id: Uuid,
        name: Option<String>,
        attributes: BTreeMap<String, String>,
        select: bool,
    ) -> author::Result<Result<ContextAck, CreateContextError>> {
        let session = SessionId(session_id);
        Ok(adopt_session(&self.events(), cx, session, name, attributes, select).await)
    }
}

impl contexts_commands::v1::ContextsCommands for ContextsPlugin {
    async fn create_context(
        &self,
        cx: &Call,
        name: Option<String>,
        attributes: BTreeMap<String, String>,
    ) -> author::Result<Result<ContextAck, CreateContextError>> {
        Ok(create_context_local(&self.events(), cx, cx.caller_client_id(), name, attributes).await)
    }

    async fn select_context(
        &self,
        cx: &Call,
        selector: StateContextSelector,
    ) -> author::Result<Result<ContextAck, SelectContextError>> {
        Ok(select_context_local(&self.events(), cx, cx.caller_client_id(), &selector).await)
    }

    async fn close_context(
        &self,
        cx: &Call,
        selector: StateContextSelector,
        force: bool,
    ) -> author::Result<Result<ContextAck, CloseContextError>> {
        Ok(close_context_local(&self.events(), cx, cx.caller_client_id(), &selector, force).await)
    }

    async fn rename_context(
        &self,
        cx: &Call,
        selector: StateContextSelector,
        name: String,
    ) -> author::Result<Result<ContextAck, RenameContextError>> {
        Ok(rename_context_local(&self.events(), cx, &selector, &name).await)
    }

    fn set_context_attributes(
        &self,
        _cx: &Call,
        selector: StateContextSelector,
        attributes: BTreeMap<String, String>,
    ) -> impl Future<Output = author::Result<Result<ContextAck, SetContextAttributesError>>> + Send
    {
        std::future::ready(Ok(set_context_attributes_local(
            &self.events(),
            &selector,
            attributes,
        )))
    }
}

impl contexts_activation_v1::v1::ContextsActivationV1 for ContextsPlugin {
    async fn activate(
        &self,
        cx: &Call,
        context_id: Uuid,
    ) -> author::Result<Result<ContextAck, SelectContextError>> {
        Ok(activate_context_exact(&self.events(), cx, cx.caller_client_id(), context_id).await)
    }
}

impl contexts_lost_selections_v1::v1::ContextsLostSelectionsV1 for ContextsPlugin {
    fn lost(
        &self,
        _cx: &Call,
        client_id: Uuid,
        context_id: Uuid,
    ) -> impl Future<Output = author::Result<bool>> + Send {
        let lost = self.events().local_state().and_then(|state| {
            Ok(state
                .read()
                .map_err(|_| "context state lock poisoned".to_string())?
                .lost(ClientId(client_id), context_id))
        });
        std::future::ready(lost.map_err(author::Error::failed))
    }
}

impl contexts_selection_state_v1::v1::ContextsSelectionStateV1 for ContextsPlugin {
    fn selection_cleared(
        &self,
        _cx: &Call,
        client_id: Uuid,
    ) -> impl Future<Output = author::Result<bool>> + Send {
        let cleared = self.events().local_state().and_then(|state| {
            Ok(state
                .read()
                .map_err(|_| "context state lock poisoned".to_string())?
                .selection_cleared(ClientId(client_id)))
        });
        std::future::ready(cleared.map_err(author::Error::failed))
    }
}

impl contexts_session_removal_v1::v1::ContextsSessionRemovalV1 for ContextsPlugin {
    fn close_for_session(
        &self,
        _cx: &Call,
        session_id: Uuid,
    ) -> impl Future<Output = author::Result<Vec<Uuid>>> + Send {
        let events = self.events();
        let closed = events.local_state().and_then(|state| {
            Ok(state
                .write()
                .map_err(|_| "context state lock poisoned".to_string())?
                .remove_contexts_for_session(SessionId(session_id)))
        });
        // Announced after the state lock is released.
        if let Ok(closed) = &closed {
            for context_id in closed {
                events.emit(ContextEvent::Closed {
                    context_id: *context_id,
                });
            }
        }
        std::future::ready(closed.map_err(author::Error::failed))
    }
}

impl contexts_bindings_v1::v1::ContextsBindingsV1 for ContextsPlugin {
    fn list_session_bindings(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<Vec<contexts_bindings_v1::ContextSessionBinding>>> + Send
    {
        let bindings = self.events().local_state().and_then(|state| {
            let state = state
                .read()
                .map_err(|_| "context state lock poisoned".to_string())?;
            Ok(state
                .session_by_context
                .iter()
                .map(
                    |(context_id, session_id)| contexts_bindings_v1::ContextSessionBinding {
                        context_id: *context_id,
                        session_id: session_id.0,
                    },
                )
                .collect())
        });
        std::future::ready(bindings.map_err(author::Error::failed))
    }

    fn selected_for_client(
        &self,
        _cx: &Call,
        client_id: Uuid,
    ) -> impl Future<Output = author::Result<Option<Uuid>>> + Send {
        let selected = self.events().local_state().and_then(|state| {
            Ok(state
                .read()
                .map_err(|_| "context state lock poisoned".to_string())?
                .current_for_client(ClientId(client_id))
                .map(|context| context.id))
        });
        std::future::ready(selected.map_err(author::Error::failed))
    }
}

impl contexts_client_selection_v1::v1::ContextsClientSelectionV1 for ContextsPlugin {
    fn select_for_client(
        &self,
        _cx: &Call,
        client_id: Uuid,
        context_id: Uuid,
    ) -> impl Future<Output = author::Result<Result<ContextAck, SelectContextError>>> + Send {
        std::future::ready(Ok(select_context_for_client(
            &self.events(),
            ClientId(client_id),
            context_id,
        )))
    }

    fn clear_for_client(
        &self,
        _cx: &Call,
        client_id: Uuid,
    ) -> impl Future<Output = author::Result<Result<bool, SelectContextError>>> + Send {
        std::future::ready(Ok(clear_selection_for_client(
            &self.events(),
            ClientId(client_id),
        )))
    }
}

impl contexts_selection_record_v1::v1::ContextsSelectionRecordV1 for ContextsPlugin {
    /// Silent: the client already shows the target, so nothing is
    /// announced, and it is no new visit.
    fn record_for_client(
        &self,
        _cx: &Call,
        client_id: Uuid,
        context_id: Uuid,
    ) -> impl Future<Output = author::Result<bool>> + Send {
        let recorded = self.events().local_state().is_ok_and(|state| {
            state
                .write()
                .is_ok_and(|mut state| state.record_selection(ClientId(client_id), context_id))
        });
        std::future::ready(Ok(recorded))
    }
}

impl contexts_client_view_v1::v1::ContextsClientViewV1 for ContextsPlugin {
    fn view_of(
        &self,
        _cx: &Call,
        client_id: Uuid,
    ) -> impl Future<Output = author::Result<contexts_client_view_v1::ClientView>> + Send {
        let client = ClientId(client_id);
        let view = self.events().local_state().and_then(|state| {
            let state = state
                .read()
                .map_err(|_| "context state lock poisoned".to_string())?;
            Ok(contexts_client_view_v1::ClientView {
                selected: state.selected_by(client),
                visits: visits_of(&state, client),
            })
        });
        std::future::ready(view.map_err(author::Error::failed))
    }
}

// ── Onward calls ─────────────────────────────────────────────────────

/// Host services for onward calls, or why the call carries none.
fn onward_host(cx: &Call, operation: &str) -> Result<PluginHostServices, String> {
    cx.require_host(operation)
        .cloned()
        .map_err(|error| error.to_string())
}

/// Best-effort warning through the host's log service: a failure to log is
/// never surfaced, so it cannot corrupt a TUI or fail the operation.
async fn log_warn(cx: &Call, message: String) {
    let Some(host) = cx.host() else {
        return;
    };
    let Ok(payload) = bmux_plugin_sdk::encode_service_message(&bmux_plugin_sdk::LogWriteRequest {
        level: bmux_plugin_sdk::LogWriteLevel::Warn,
        message,
        target: Some("bmux.contexts".to_string()),
    }) else {
        return;
    };
    let _ = host
        .call_service_async(bmux_plugin_sdk::HostServiceOwnedRequest::new(
            "bmux.logs.write",
            ServiceKind::Command,
            "logging-command/v1",
            "write",
            payload,
        ))
        .await;
}

/// Resolve the caller's `ClientId` from the invocation. Falls back to a
/// typed `clients-state::current-client` query when the call did not
/// carry a client id (e.g. the bundled direct fast path).
async fn resolve_caller_client_id(
    cx: &Call,
    caller_client_id: Option<::switchy_uuid::Uuid>,
) -> Result<ClientId, String> {
    if let Some(id) = caller_client_id {
        return Ok(ClientId(id));
    }
    let host = onward_host(cx, "clients-state/current-client")?;
    match clients_state::v1::Client::remote(host)
        .current_client()
        .await
    {
        Ok(Ok(summary)) => Ok(ClientId(summary.id)),
        Ok(Err(err)) => Err(format!("current-client query failed: {err:?}")),
        Err(err) => Err(err.to_string()),
    }
}

/// The principal bound to the calling client, if it has one.
async fn caller_principal(cx: &Call) -> Option<::switchy_uuid::Uuid> {
    let host = onward_host(cx, "clients-identity/current-principal").ok()?;
    let principal = bmux_clients_plugin_api::clients_identity::v1::Client::remote(host)
        .current_principal()
        .await
        .ok()?
        .ok()?;
    Some(principal.principal_id).filter(|id| !id.is_nil())
}

// ── Read handlers (state-local) ──────────────────────────────────────

fn list_contexts_local(events: &ContextEvents) -> Result<Vec<ContextSummary>, String> {
    let state = events.local_state()?;
    let guard = state
        .read()
        .map_err(|_| "context state lock poisoned".to_string())?;
    Ok(guard.list().into_iter().map(ipc_summary_to_typed).collect())
}

fn list_creation_order_local(
    events: &ContextEvents,
) -> Result<Vec<contexts_creation_order_v1::ContextCreationOrder>, String> {
    let state = events.local_state()?;
    let guard = state
        .read()
        .map_err(|_| "context state lock poisoned".to_string())?;
    Ok(guard
        .contexts
        .values()
        .map(|context| contexts_creation_order_v1::ContextCreationOrder {
            context_id: context.id,
            creation_order: context.creation_order,
        })
        .collect())
}

#[allow(clippy::significant_drop_tightening)]
fn get_context_local(
    events: &ContextEvents,
    selector: &StateContextSelector,
) -> Result<Result<ContextSummary, ContextQueryError>, String> {
    let Some(context_selector) = primitive_selector(selector) else {
        return Ok(Err(ContextQueryError::InvalidSelector {
            reason: "selector must specify either id or name".to_string(),
        }));
    };
    let state = events.local_state()?;
    let guard = state
        .read()
        .map_err(|_| "context state lock poisoned".to_string())?;
    let resolved = guard.resolve_id(&context_selector);
    Ok(resolved.map_or(Err(ContextQueryError::NotFound), |id| {
        guard
            .contexts
            .get(&id)
            .map(ContextState::to_summary)
            .map(ipc_summary_to_typed)
            .ok_or(ContextQueryError::NotFound)
    }))
}

async fn current_context_local(
    events: &ContextEvents,
    cx: &Call,
    caller_client_id: Option<::switchy_uuid::Uuid>,
) -> Result<Option<ContextSummary>, String> {
    let client_id = resolve_caller_client_id(cx, caller_client_id).await?;
    let state = events.local_state()?;
    let guard = state
        .read()
        .map_err(|_| "context state lock poisoned".to_string())?;
    Ok(guard
        .current_for_client(client_id)
        .map(ipc_summary_to_typed))
}

async fn list_visits_local(
    events: &ContextEvents,
    cx: &Call,
    caller_client_id: Option<Uuid>,
) -> Result<Vec<Uuid>, String> {
    let client = resolve_caller_client_id(cx, caller_client_id).await?;
    let state = events.local_state()?;
    let guard = state.read().map_err(|_| "context state lock poisoned")?;
    Ok(visits_of(&guard, client))
}

fn visits_of(state: &ContextState, client: ClientId) -> Vec<Uuid> {
    state
        .visited_by_client
        .get(&client)
        .map_or_else(Vec::new, |history| history.iter().copied().collect())
}

// ── Write handlers (state-local + cross-plugin orchestration) ────────

async fn create_context_local(
    events: &ContextEvents,
    cx: &Call,
    caller_client_id: Option<::switchy_uuid::Uuid>,
    name: Option<String>,
    attributes: BTreeMap<String, String>,
) -> Result<ContextAck, CreateContextError> {
    let span = switchy_log::span!(
        target: "bmux_contexts_plugin::lifecycle",
        switchy_log::Level::DEBUG,
        "create_context_local",
        caller_client_id = ?caller_client_id,
        name = %name.as_deref().unwrap_or("<unnamed>"),
        context_id = switchy_log::field::Empty,
        session_id = switchy_log::field::Empty,
    );
    switchy_log::Instrument::instrument(
        create_context_local_in_span(events, cx, caller_client_id, name, attributes),
        span,
    )
    .await
}

async fn create_context_local_in_span(
    events: &ContextEvents,
    cx: &Call,
    caller_client_id: Option<::switchy_uuid::Uuid>,
    name: Option<String>,
    attributes: BTreeMap<String, String>,
) -> Result<ContextAck, CreateContextError> {
    create_context_with_options(events, cx, caller_client_id, name, attributes, None).await
}

async fn create_context_with_options(
    events: &ContextEvents,
    cx: &Call,
    caller_client_id: Option<::switchy_uuid::Uuid>,
    name: Option<String>,
    mut attributes: BTreeMap<String, String>,
    options: Option<contexts_spawn_v1::InitialShellOptions>,
) -> Result<ContextAck, CreateContextError> {
    attributes
        .entry("workspace".to_string())
        .or_insert_with(|| "default".to_string());
    let client_id = resolve_caller_client_id(cx, caller_client_id)
        .await
        .map_err(|reason| CreateContextError::Failed { reason })?;
    // Pair this entry log with the `ContextState::create` debug log
    // emitted from the state layer. The entry log proves a plugin
    // command actually reached `create_context_local`; the state log
    // proves a context mutation actually happened. Their 1:1
    // relationship should hold; if not, the divergence points at the
    // bug.
    switchy_log::debug!(
        target: "bmux_contexts_plugin::lifecycle",
        client_id = %client_id.0,
        name = %name.as_deref().unwrap_or("<unnamed>"),
        "create_context_local begin",
    );

    // Cross-plugin orchestration: ask the sessions plugin to allocate
    // a session runtime for this context. We go via typed dispatch so
    // contexts-plugin doesn't know (or care) which plugin implements
    // `sessions-commands`.
    let fresh_creation = options.is_some();
    let session_id = if let Some(options) = options {
        let host = onward_host(cx, "sessions-spawn-v1/new-session")
            .map_err(|reason| CreateContextError::Failed { reason })?;
        let ack = bmux_sessions_plugin_api::sessions_spawn_v1::v1::Client::remote(host)
            .new_session(
                name.clone(),
                bmux_sessions_plugin_api::sessions_spawn_v1::InitialShellOptions {
                    cwd: options.cwd,
                },
            )
            .await
            .map_err(|error| CreateContextError::Failed {
                reason: error.to_string(),
            })?
            .map_err(|error| CreateContextError::Failed {
                reason: format!("{error:?}"),
            })?;
        SessionId(ack.id)
    } else {
        create_session_via_sessions_plugin(cx, name.clone()).await?
    };

    // Fresh creation must not publish a context whose execution could not be
    // selected. The legacy interface retains its historical best-effort behavior.
    if fresh_creation
        && let Err(reason) = require_created_session_selection(
            try_select_session_via_sessions_plugin(cx, session_id).await,
        )
    {
        return Err(compensate_created_session(
            cx,
            session_id,
            CreateContextError::Failed { reason },
        )
        .await);
    }

    let principal = caller_principal(cx).await;

    // Local state mutation: construct the context, bind it to the
    // freshly-created session, and emit the lifecycle event.
    let context_summary =
        match mutate_state_create(events, client_id, name.clone(), attributes, session_id) {
            Ok(summary) => summary,
            Err(error) => return Err(compensate_created_session(cx, session_id, error).await),
        };

    // Cross-plugin orchestration: atomic create-and-select. The
    // sessions-plugin tracks each client's selected session
    // independently from context state, so we mirror the selection
    // there too. Without this, followers / multi-client attach views
    // can see the new context in listings but cannot retarget to its
    // pane runtime.
    if !fresh_creation && let Err(reason) = select_session_via_sessions_plugin(cx, session_id).await
    {
        // Session select is best-effort; failing should not unwind
        // the context creation. Log through the host so the error is
        // observable without corrupting a TUI.
        log_warn(
            cx,
            format!(
                "contexts.create_context: failed to select created session (context_id={} session_id={}): {reason}",
                context_summary.id, session_id.0,
            ),
        )
        .await;
    }

    // Record the freshly-minted ids on the instrumentation span so
    // downstream log analysis can attribute events / retargets to the
    // specific create call that produced them.
    switchy_log::Span::current().record(
        "context_id",
        switchy_log::field::display(context_summary.id),
    );
    switchy_log::Span::current().record("session_id", switchy_log::field::display(session_id.0));

    // Event ordering: `Created` first (listings / catalog refresh),
    // then `Selected` (so subscribers observing the selection delta
    // retarget deterministically), then
    // `SessionActiveContextChanged` (multi-client focus broadcast
    // carrying enough context for attach runtimes to apply follow
    // policy).
    events.emit(ContextEvent::Created {
        context_id: context_summary.id,
        name,
    });
    events.created_by(context_summary.id, client_id, principal);
    events.emit(ContextEvent::Selected {
        context_id: context_summary.id,
    });
    events.emit(ContextEvent::SessionActiveContextChanged {
        session_id: session_id.0,
        context_id: context_summary.id,
        initiator_client_id: Some(client_id.0),
    });
    Ok(ContextAck {
        id: context_summary.id,
        session_id: Some(session_id.0),
    })
}

// Only call with the session allocated by this creation attempt, never a
// caller-supplied or previously bound execution.
async fn compensate_created_session(
    cx: &Call,
    session_id: SessionId,
    original: CreateContextError,
) -> CreateContextError {
    match kill_session_via_sessions_plugin(cx, session_id, false).await {
        Ok(()) => original,
        Err(cleanup) => CreateContextError::Failed {
            reason: format!("{original:?}; created-session cleanup failed: {cleanup}"),
        },
    }
}

fn mutate_state_create(
    events: &ContextEvents,
    client_id: ClientId,
    name: Option<String>,
    attributes: BTreeMap<String, String>,
    session_id: SessionId,
) -> Result<PrimitiveContextSummary, CreateContextError> {
    let state = events
        .local_state()
        .map_err(|reason| CreateContextError::Failed { reason })?;
    let mut guard = state.write().map_err(|_| CreateContextError::Failed {
        reason: "context state lock poisoned".to_string(),
    })?;
    let context = guard.create_bound(client_id, name, attributes, session_id);
    drop(guard);
    Ok(context)
}

/// `contexts-adoption-v1.create-context-for-session`.
async fn adopt_session(
    events: &ContextEvents,
    cx: &Call,
    session_id: SessionId,
    name: Option<String>,
    mut attributes: BTreeMap<String, String>,
    select: bool,
) -> Result<ContextAck, CreateContextError> {
    let failed = |reason: String| CreateContextError::Failed { reason };
    attributes
        .entry("workspace".to_string())
        .or_insert_with(|| "default".to_string());
    let selected_by = if select {
        Some(
            resolve_caller_client_id(cx, cx.caller_client_id())
                .await
                .map_err(failed)?,
        )
    } else {
        None
    };
    let exists = if select {
        try_select_session_via_sessions_plugin(cx, session_id).await
    } else {
        session_exists_in_sessions_plugin(cx, session_id).await
    };
    if !exists.map_err(failed)? {
        return Err(failed(format!("session {} not found", session_id.0)));
    }
    let context = events
        .local_state()
        .map_err(failed)?
        .write()
        .map_err(|_| failed("context state lock poisoned".into()))?
        .adopt(selected_by, name.clone(), attributes, session_id)
        .ok_or_else(|| failed(format!("session {} has a context", session_id.0)))?;
    let context_id = context.id;
    events.emit(ContextEvent::Created { context_id, name });
    if let Some(client_id) = selected_by {
        events.emit(ContextEvent::Selected { context_id });
        events.emit(ContextEvent::SessionActiveContextChanged {
            session_id: session_id.0,
            context_id,
            initiator_client_id: Some(client_id.0),
        });
    }
    Ok(ContextAck {
        id: context_id,
        session_id: Some(session_id.0),
    })
}

async fn activate_context_exact(
    events: &ContextEvents,
    cx: &Call,
    caller_client_id: Option<Uuid>,
    context_id: Uuid,
) -> Result<ContextAck, SelectContextError> {
    let span = switchy_log::span!(
        target: "bmux_contexts_plugin::lifecycle",
        switchy_log::Level::DEBUG,
        "activate_context_exact",
        caller_client_id = ?caller_client_id,
        context_id = switchy_log::field::Empty,
        session_id = switchy_log::field::Empty,
    );
    switchy_log::Instrument::instrument(
        activate_context_exact_in_span(events, cx, caller_client_id, context_id),
        span,
    )
    .await
}

async fn activate_context_exact_in_span(
    events: &ContextEvents,
    cx: &Call,
    caller_client_id: Option<Uuid>,
    context_id: Uuid,
) -> Result<ContextAck, SelectContextError> {
    let client_id = resolve_caller_client_id(cx, caller_client_id)
        .await
        .map_err(|reason| SelectContextError::Denied { reason })?;
    let state = events
        .local_state()
        .map_err(|reason| SelectContextError::Denied { reason })?;
    activate_context_exact_in_state(events, cx, &state, client_id, context_id).await
}

async fn activate_context_exact_in_state(
    events: &ContextEvents,
    cx: &Call,
    state: &SavedState<ContextState>,
    client_id: ClientId,
    context_id: Uuid,
) -> Result<ContextAck, SelectContextError> {
    let session_id = {
        let guard = state.read().map_err(|_| SelectContextError::Denied {
            reason: "context state lock poisoned".into(),
        })?;
        if !guard.contexts.contains_key(&context_id) {
            return Err(SelectContextError::NotFound);
        }
        guard
            .session_by_context
            .get(&context_id)
            .copied()
            .ok_or_else(|| SelectContextError::Denied {
                reason: "context execution unavailable; explicit recovery required".into(),
            })?
    };
    if !try_select_session_via_sessions_plugin(cx, session_id)
        .await
        .map_err(|reason| SelectContextError::Denied { reason })?
    {
        return Err(SelectContextError::Denied {
            reason: "context execution unavailable; explicit recovery required".into(),
        });
    }
    {
        let mut guard = state.write().map_err(|_| SelectContextError::Denied {
            reason: "context state lock poisoned".into(),
        })?;
        if guard.session_by_context.get(&context_id) != Some(&session_id) {
            return Err(SelectContextError::Denied {
                reason: "context execution changed during activation".into(),
            });
        }
        guard
            .select_for_client(client_id, &PrimitiveContextSelector::ById(context_id))
            .map_err(|_| SelectContextError::NotFound)?;
    }
    events.emit(ContextEvent::Selected { context_id });
    events.emit(ContextEvent::SessionActiveContextChanged {
        session_id: session_id.0,
        context_id,
        initiator_client_id: Some(client_id.0),
    });
    Ok(ContextAck {
        id: context_id,
        session_id: Some(session_id.0),
    })
}

/// `contexts-client-selection-v1.select-for-client`: select a context that
/// has an execution for another client, announcing it with that client as
/// the initiator so its attach retargets as after its own selection. The
/// client's session selection follows when its attach retargets; nothing is
/// allocated or repaired here.
fn select_context_for_client(
    events: &ContextEvents,
    client_id: ClientId,
    context_id: Uuid,
) -> Result<ContextAck, SelectContextError> {
    let state = events
        .local_state()
        .map_err(|reason| SelectContextError::Denied { reason })?;
    let session_id = {
        let mut guard = state.write().map_err(|_| SelectContextError::Denied {
            reason: "context state lock poisoned".into(),
        })?;
        if !guard.contexts.contains_key(&context_id) {
            return Err(SelectContextError::NotFound);
        }
        let session_id = guard
            .session_by_context
            .get(&context_id)
            .copied()
            .ok_or_else(|| SelectContextError::Denied {
                reason: "context execution unavailable; explicit recovery required".into(),
            })?;
        guard
            .select_for_client(client_id, &PrimitiveContextSelector::ById(context_id))
            .map_err(|_| SelectContextError::NotFound)?;
        drop(guard);
        session_id
    };
    events.emit(ContextEvent::Selected { context_id });
    events.emit(ContextEvent::SessionActiveContextChanged {
        session_id: session_id.0,
        context_id,
        initiator_client_id: Some(client_id.0),
    });
    Ok(ContextAck {
        id: context_id,
        session_id: Some(session_id.0),
    })
}

/// `contexts-client-selection-v1.clear-for-client`: leave a client with no
/// selection and announce it on `contexts-selection-events` (always, so a
/// repeated clear still reaches an attach that missed the first). Returns whether it had a selection.
fn clear_selection_for_client(
    events: &ContextEvents,
    client_id: ClientId,
) -> Result<bool, SelectContextError> {
    let state = events
        .local_state()
        .map_err(|reason| SelectContextError::Denied { reason })?;
    let had_selection = state
        .write()
        .map_err(|_| SelectContextError::Denied {
            reason: "context state lock poisoned".into(),
        })?
        .clear_selection(client_id);
    events.emit_selection(ClientSelectionEvent::Cleared {
        client_id: client_id.0,
    });
    Ok(had_selection)
}

async fn select_context_local(
    events: &ContextEvents,
    cx: &Call,
    caller_client_id: Option<::switchy_uuid::Uuid>,
    selector: &StateContextSelector,
) -> Result<ContextAck, SelectContextError> {
    let Some(context_selector) = primitive_selector(selector) else {
        return Err(SelectContextError::Denied {
            reason: "selector must specify either id or name".to_string(),
        });
    };
    let client_id = resolve_caller_client_id(cx, caller_client_id)
        .await
        .map_err(|reason| SelectContextError::Denied { reason })?;

    let (context, mut session_after_select) = resolve_selection_target(events, &context_selector)?;

    switchy_log::Span::current().record("context_id", switchy_log::field::display(context.id));
    if let Some(session_id) = session_after_select {
        switchy_log::Span::current()
            .record("session_id", switchy_log::field::display(session_id.0));
    }

    // If the newly-selected context is bound to a session, ask the
    // sessions plugin to make it the caller's selected session so the
    // attach view retargets properly. Older persisted context state may
    // point at sessions that no longer exist; repair that non-destructively
    // by creating a replacement runtime session and rebinding the existing
    // context id instead of deleting the tab.
    if let Some(session_id) = session_after_select {
        match try_select_session_via_sessions_plugin(cx, session_id).await {
            Ok(true) => {}
            Ok(false) => {
                let replacement_session_id =
                    create_session_for_select_repair(cx, context.name.clone()).await?;
                bind_context_session_for_select_repair(events, context.id, replacement_session_id)?;
                try_select_session_via_sessions_plugin(cx, replacement_session_id)
                    .await
                    .map_err(|reason| SelectContextError::Denied { reason })?;
                session_after_select = Some(replacement_session_id);
                switchy_log::Span::current().record(
                    "session_id",
                    switchy_log::field::display(replacement_session_id.0),
                );
                log_warn(
                    cx,
                    format!(
                        "contexts.select_context: repaired stale session binding (context_id={} old_session_id={} new_session_id={})",
                        context.id, session_id.0, replacement_session_id.0,
                    ),
                )
                .await;
            }
            Err(reason) => return Err(SelectContextError::Denied { reason }),
        }
    }

    {
        let state = events
            .local_state()
            .map_err(|reason| SelectContextError::Denied { reason })?;
        let mut guard = state.write().map_err(|_| SelectContextError::Denied {
            reason: "context state lock poisoned".into(),
        })?;
        guard
            .select_for_client(client_id, &PrimitiveContextSelector::ById(context.id))
            .map_err(|_| SelectContextError::NotFound)?;
    }
    events.emit(ContextEvent::Selected {
        context_id: context.id,
    });
    // Multi-client retarget broadcast: carries the session id so
    // other clients attached to the same session can decide whether
    // to follow the selection based on their local follow policy.
    if let Some(session_id) = session_after_select {
        events.emit(ContextEvent::SessionActiveContextChanged {
            session_id: session_id.0,
            context_id: context.id,
            initiator_client_id: Some(client_id.0),
        });
    }
    Ok(ContextAck {
        id: context.id,
        session_id: session_after_select.map(|s| s.0),
    })
}

#[allow(clippy::significant_drop_tightening)]
fn resolve_selection_target(
    events: &ContextEvents,
    context_selector: &PrimitiveContextSelector,
) -> Result<(PrimitiveContextSummary, Option<SessionId>), SelectContextError> {
    let state = events
        .local_state()
        .map_err(|reason| SelectContextError::Denied { reason })?;
    let guard = state.read().map_err(|_| SelectContextError::Denied {
        reason: "context state lock poisoned".to_string(),
    })?;
    let id = guard
        .resolve_id(context_selector)
        .map_err(|reason| SelectContextError::Denied {
            reason: reason.to_string(),
        })?;
    let context = guard
        .contexts
        .get(&id)
        .map(ContextState::to_summary)
        .ok_or(SelectContextError::NotFound)?;
    let session_id = guard.session_by_context.get(&id).copied();
    Ok((context, session_id))
}

/// Close a context for everyone.
///
/// Ordering rule: terminate, then forget. A context bound to a session is
/// removed only after that session has been terminated through the sessions
/// plugin. If termination fails the error is returned and nothing else
/// happens: the context stays listed, bound, selected by whoever had it and
/// retryable, so a failed close never reports success while leaving an
/// orphaned session behind. A session that is already gone (`not-found`)
/// counts as terminated.
///
/// `force` is forwarded unchanged as the session's `force-local` override;
/// the sessions plugin decides who may use it. Removing the context itself
/// has no forced variant.
///
/// Terminating a session can remove its contexts through the session-death
/// path, which announces `Closed` itself; the context is then neither removed
/// nor announced twice. Every client whose selection pointed at the closed
/// context moves to the most recently used remaining context, or to no
/// selection when none remain.
async fn close_context_local(
    events: &ContextEvents,
    cx: &Call,
    caller_client_id: Option<::switchy_uuid::Uuid>,
    selector: &StateContextSelector,
    force: bool,
) -> Result<ContextAck, CloseContextError> {
    let span = switchy_log::span!(
        target: "bmux_contexts_plugin::lifecycle",
        switchy_log::Level::DEBUG,
        "close_context_local",
        caller_client_id = ?caller_client_id,
        force,
        removed_id = switchy_log::field::Empty,
        replacement_context_id = switchy_log::field::Empty,
        replacement_session_id = switchy_log::field::Empty,
    );
    switchy_log::Instrument::instrument(
        close_context_local_in_span(events, cx, caller_client_id, selector, force),
        span,
    )
    .await
}

async fn close_context_local_in_span(
    events: &ContextEvents,
    cx: &Call,
    caller_client_id: Option<::switchy_uuid::Uuid>,
    selector: &StateContextSelector,
    force: bool,
) -> Result<ContextAck, CloseContextError> {
    let Some(context_selector) = primitive_selector(selector) else {
        return Err(CloseContextError::Failed {
            reason: "selector must specify either id or name".to_string(),
        });
    };
    let client_id = resolve_caller_client_id(cx, caller_client_id)
        .await
        .map_err(|reason| CloseContextError::Failed { reason })?;

    let (target_id, bound_session_id) = resolve_close_target(events, &context_selector)?;
    if let Some(session_id) = bound_session_id {
        kill_session_via_sessions_plugin(cx, session_id, force)
            .await
            .map_err(|reason| CloseContextError::Failed {
                reason: format!(
                    "terminating session {} of context {target_id} failed; the context was kept: {reason}",
                    session_id.0
                ),
            })?;
    }

    let CloseOutcome {
        removed_here,
        replacement,
    } = mutate_state_close(events, client_id, target_id)?;
    let removed_id = target_id;

    switchy_log::Span::current().record("removed_id", switchy_log::field::display(removed_id));
    if let Some((replacement_context_id, replacement_session_id)) = replacement {
        switchy_log::Span::current().record(
            "replacement_context_id",
            switchy_log::field::display(replacement_context_id),
        );
        if let Some(session_id) = replacement_session_id {
            switchy_log::Span::current().record(
                "replacement_session_id",
                switchy_log::field::display(session_id.0),
            );
        }
    }

    if removed_here {
        events.emit(ContextEvent::Closed {
            context_id: removed_id,
        });
    }

    // Auto-focus-sibling: if the caller had this context selected and
    // a replacement was chosen by `ContextState::close`, mirror the
    // selection into sessions-plugin and emit the same event pair
    // `select-context` would, so attach runtimes retarget
    // deterministically.
    if let Some((replacement_context_id, replacement_session_id)) = replacement {
        if let Some(session_id) = replacement_session_id
            && let Err(reason) = select_session_via_sessions_plugin(cx, session_id).await
        {
            log_warn(
                cx,
                format!(
                    "contexts.close_context: failed to select sibling session (context_id={replacement_context_id} session_id={}): {reason}",
                    session_id.0,
                ),
            )
            .await;
        }
        events.emit(ContextEvent::Selected {
            context_id: replacement_context_id,
        });
        if let Some(session_id) = replacement_session_id {
            events.emit(ContextEvent::SessionActiveContextChanged {
                session_id: session_id.0,
                context_id: replacement_context_id,
                initiator_client_id: Some(client_id.0),
            });
        }
    }

    Ok(ContextAck {
        id: removed_id,
        session_id: bound_session_id.map(|s| s.0),
    })
}

/// Result of `mutate_state_close`: whether this call removed the context
/// (rather than the session-death path having removed it already) and the
/// caller's selection afterwards, if any.
struct CloseOutcome {
    removed_here: bool,
    replacement: Option<(::switchy_uuid::Uuid, Option<SessionId>)>,
}

fn validate_context_rename_name(name: &str) -> Result<String, RenameContextError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(RenameContextError::InvalidName {
            reason: "name must not be empty".to_string(),
        });
    }
    Ok(trimmed.to_string())
}

fn set_context_attributes_local(
    events: &ContextEvents,
    selector: &StateContextSelector,
    attributes: BTreeMap<String, String>,
) -> Result<ContextAck, SetContextAttributesError> {
    let Some(context_selector) = primitive_selector(selector) else {
        return Err(SetContextAttributesError::Denied {
            reason: "selector must specify either id or name".to_string(),
        });
    };
    let state = events
        .local_state()
        .map_err(|reason| SetContextAttributesError::Failed { reason })?;
    let mut guard = state
        .write()
        .map_err(|_| SetContextAttributesError::Failed {
            reason: "context state lock poisoned".to_string(),
        })?;
    let context = guard
        .set_attributes(&context_selector, attributes)
        .map_err(|_| SetContextAttributesError::NotFound)?;
    let session_id = guard.session_by_context.get(&context.id).copied();
    drop(guard);
    // Attributes carry the bound session.
    events.bindings_changed();
    Ok(ContextAck {
        id: context.id,
        session_id: session_id.map(|id| id.0),
    })
}

async fn rename_context_local(
    events: &ContextEvents,
    cx: &Call,
    selector: &StateContextSelector,
    name: &str,
) -> Result<ContextAck, RenameContextError> {
    let span = switchy_log::span!(
        target: "bmux_contexts_plugin::lifecycle",
        switchy_log::Level::DEBUG,
        "rename_context_local",
        context_id = switchy_log::field::Empty,
        session_id = switchy_log::field::Empty,
        name = %name,
    );
    switchy_log::Instrument::instrument(
        rename_context_local_in_span(events, cx, selector, name),
        span,
    )
    .await
}

async fn rename_context_local_in_span(
    events: &ContextEvents,
    cx: &Call,
    selector: &StateContextSelector,
    name: &str,
) -> Result<ContextAck, RenameContextError> {
    let Some(context_selector) = primitive_selector(selector) else {
        return Err(RenameContextError::Denied {
            reason: "selector must specify either id or name".to_string(),
        });
    };
    let name = validate_context_rename_name(name)?;
    let RenameContextMutation {
        context_id,
        old_name,
        session_id,
    } = mutate_state_rename(events, &context_selector, name.clone())?;

    switchy_log::Span::current().record("context_id", switchy_log::field::display(context_id));
    if let Some(session_id) = session_id {
        switchy_log::Span::current()
            .record("session_id", switchy_log::field::display(session_id.0));
        if let Err(reason) = rename_session_via_sessions_plugin(cx, session_id, name.clone()).await
        {
            rollback_context_rename(events, context_id, old_name);
            return Err(RenameContextError::Failed { reason });
        }
    }

    events.emit(ContextEvent::Renamed { context_id, name });

    Ok(ContextAck {
        id: context_id,
        session_id: session_id.map(|id| id.0),
    })
}

struct RenameContextMutation {
    context_id: Uuid,
    old_name: Option<String>,
    session_id: Option<SessionId>,
}

#[allow(clippy::significant_drop_tightening)]
fn mutate_state_rename(
    events: &ContextEvents,
    context_selector: &PrimitiveContextSelector,
    name: String,
) -> Result<RenameContextMutation, RenameContextError> {
    let state = events
        .local_state()
        .map_err(|reason| RenameContextError::Failed { reason })?;
    let mut guard = state.write().map_err(|_| RenameContextError::Failed {
        reason: "context state lock poisoned".to_string(),
    })?;
    let context_id = guard
        .resolve_id(context_selector)
        .map_err(|_| RenameContextError::NotFound)?;
    let Some(context) = guard.contexts.get_mut(&context_id) else {
        return Err(RenameContextError::NotFound);
    };
    let old_name = context.name.clone();
    context.name = Some(name);
    let session_id = guard.session_by_context.get(&context_id).copied();
    Ok(RenameContextMutation {
        context_id,
        old_name,
        session_id,
    })
}

fn rollback_context_rename(events: &ContextEvents, context_id: Uuid, old_name: Option<String>) {
    let Ok(state) = events.local_state() else {
        return;
    };
    let Ok(mut guard) = state.write() else {
        return;
    };
    if let Some(context) = guard.contexts.get_mut(&context_id) {
        context.name = old_name;
    }
}

async fn rename_session_via_sessions_plugin(
    cx: &Call,
    session_id: SessionId,
    name: String,
) -> Result<(), String> {
    let selector = SessionSelector {
        id: Some(session_id.0),
        name: None,
    };
    let result = sessions_commands_client(cx, "rename-session")
        .map_err(|err| format!("sessions-commands/rename-session failed: {err}"))?
        .rename_session(selector, name)
        .await
        .map_err(|err| format!("sessions-commands/rename-session failed: {err}"))?;
    result.map(|_| ()).map_err(|err| match err {
        RenameSessionError::NotFound => "session not found".to_string(),
        RenameSessionError::InvalidName { reason } | RenameSessionError::Failed { reason } => {
            reason
        }
    })
}

/// Resolve the context a close targets, and its bound session, without
/// changing anything.
#[allow(clippy::significant_drop_tightening)]
fn resolve_close_target(
    events: &ContextEvents,
    context_selector: &PrimitiveContextSelector,
) -> Result<(Uuid, Option<SessionId>), CloseContextError> {
    let state = events
        .local_state()
        .map_err(|reason| CloseContextError::Failed { reason })?;
    let guard = state.read().map_err(|_| CloseContextError::Failed {
        reason: "context state lock poisoned".to_string(),
    })?;
    let id = guard
        .resolve_id(context_selector)
        .map_err(|_| CloseContextError::NotFound)?;
    Ok((id, guard.session_by_context.get(&id).copied()))
}

#[allow(clippy::significant_drop_tightening)]
fn mutate_state_close(
    events: &ContextEvents,
    client_id: ClientId,
    context_id: Uuid,
) -> Result<CloseOutcome, CloseContextError> {
    let state = events
        .local_state()
        .map_err(|reason| CloseContextError::Failed { reason })?;
    let mut guard = state.write().map_err(|_| CloseContextError::Failed {
        reason: "context state lock poisoned".to_string(),
    })?;
    let removed_here = guard
        .remove_context_by_id(context_id, Some(client_id))
        .is_some();
    // The caller's `selected_by_client` now either points at the
    // replacement (if ContextState picked one) or is absent (no
    // contexts remain). Read it back to drive the event emission.
    let replacement = guard
        .selected_by_client
        .get(&client_id)
        .copied()
        .map(|context_id| {
            let session_id = guard.session_by_context.get(&context_id).copied();
            (context_id, session_id)
        });
    Ok(CloseOutcome {
        removed_here,
        replacement,
    })
}

// ── Cross-plugin helpers: sessions-commands typed dispatch ───────────

/// The generated `sessions-commands` client over this call's host services.
fn sessions_commands_client(
    cx: &Call,
    operation: &str,
) -> Result<sessions_commands::v1::Client, String> {
    onward_host(cx, &format!("sessions-commands/{operation}"))
        .map(sessions_commands::v1::Client::remote)
}

async fn create_session_via_sessions_plugin(
    cx: &Call,
    name: Option<String>,
) -> Result<SessionId, CreateContextError> {
    use bmux_sessions_plugin_api::sessions_commands::NewSessionError;

    let failed = |err: String| CreateContextError::Failed {
        reason: format!("sessions-commands:new-session failed: {err}"),
    };
    let result = sessions_commands_client(cx, "new-session")
        .map_err(failed)?
        .new_session(name)
        .await
        .map_err(|err| failed(err.to_string()))?;
    match result {
        Ok(ack) => Ok(SessionId(ack.id)),
        Err(NewSessionError::InvalidName { reason }) => {
            Err(CreateContextError::InvalidName { reason })
        }
        Err(NewSessionError::Failed { reason }) => Err(CreateContextError::Failed { reason }),
    }
}

async fn kill_session_via_sessions_plugin(
    cx: &Call,
    session_id: SessionId,
    force_local: bool,
) -> Result<(), String> {
    use bmux_sessions_plugin_api::sessions_commands::KillSessionError;

    let failed = |err: String| format!("sessions-commands:kill-session failed: {err}");
    let result = sessions_commands_client(cx, "kill-session")
        .map_err(failed)?
        .kill_session(
            SessionSelector {
                id: Some(session_id.0),
                name: None,
            },
            force_local,
        )
        .await
        .map_err(|err| failed(err.to_string()))?;
    match result {
        Ok(_) | Err(KillSessionError::NotFound) => Ok(()),
        Err(KillSessionError::Failed { reason }) => Err(reason),
    }
}

async fn try_select_session_via_sessions_plugin(
    cx: &Call,
    session_id: SessionId,
) -> Result<bool, String> {
    use bmux_sessions_plugin_api::sessions_commands::SelectSessionError;

    let failed = |err: String| format!("sessions-commands:select-session failed: {err}");
    let result = sessions_commands_client(cx, "select-session")
        .map_err(failed)?
        .select_session(SessionSelector {
            id: Some(session_id.0),
            name: None,
        })
        .await
        .map_err(|err| failed(err.to_string()))?;
    match result {
        Ok(_) => Ok(true),
        Err(SelectSessionError::NotFound) => Ok(false),
        Err(SelectSessionError::Denied { reason }) => Err(reason),
    }
}

async fn session_exists_in_sessions_plugin(
    cx: &Call,
    session_id: SessionId,
) -> Result<bool, String> {
    let host = onward_host(cx, "sessions-state/list-sessions")?;
    let sessions = bmux_sessions_plugin_api::sessions_state::v1::Client::remote(host)
        .list_sessions()
        .await
        .map_err(|error| error.to_string())?;
    Ok(sessions.iter().any(|session| session.id == session_id.0))
}

async fn create_session_for_select_repair(
    cx: &Call,
    name: Option<String>,
) -> Result<SessionId, SelectContextError> {
    create_session_via_sessions_plugin(cx, name)
        .await
        .map_err(|error| {
            let reason = match error {
                CreateContextError::InvalidName { reason }
                | CreateContextError::Failed { reason } => reason,
            };
            SelectContextError::Denied { reason }
        })
}

fn bind_context_session_for_select_repair(
    events: &ContextEvents,
    context_id: Uuid,
    session_id: SessionId,
) -> Result<(), SelectContextError> {
    let state = events
        .local_state()
        .map_err(|reason| SelectContextError::Denied { reason })?;
    let mut guard = state.write().map_err(|_| SelectContextError::Denied {
        reason: "context state lock poisoned".to_string(),
    })?;
    let bound = guard
        .bind_session(context_id, session_id)
        .map_err(|reason| SelectContextError::Denied {
            reason: reason.to_string(),
        });
    drop(guard);
    events.bindings_changed();
    bound
}

fn require_created_session_selection(result: Result<bool, String>) -> Result<(), String> {
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err("newly created session disappeared before selection".into()),
        Err(reason) => Err(reason),
    }
}

async fn select_session_via_sessions_plugin(
    cx: &Call,
    session_id: SessionId,
) -> Result<(), String> {
    try_select_session_via_sessions_plugin(cx, session_id)
        .await
        .map(|_| ())
}

// ── Helpers ─────────────────────────────────────────────────────────

fn ipc_summary_to_typed(summary: PrimitiveContextSummary) -> ContextSummary {
    ContextSummary {
        id: summary.id,
        name: summary.name,
        attributes: summary.attributes,
    }
}

bmux_plugin_sdk::plugin!(ContextsPlugin);

bmux_snapshot_runtime::serve_own_participants!(ContextsPlugin, snapshot);

#[cfg(test)]
mod tests {
    #[derive(Clone)]
    struct InvocationTestHost(bmux_plugin::test_support::TestServiceRouter);

    struct InvocationTestDispatch {
        router: bmux_plugin::test_support::TestServiceRouter,
        caller: Option<Uuid>,
        plugin: &'static str,
    }

    impl bmux_plugin_sdk::HostServiceDispatch for InvocationTestDispatch {
        // The host dispatch contract requires the SDK's rich error type.
        #[allow(clippy::result_large_err)]
        fn invoke(
            &self,
            _: &bmux_plugin_runtime::InvocationScope,
            request: bmux_plugin_sdk::HostServiceRequest<'_>,
        ) -> bmux_plugin_sdk::Result<Vec<u8>> {
            (self.router)(
                self.plugin,
                self.caller,
                request.capability,
                request.kind,
                request.interface,
                request.operation,
                request.payload.to_vec(),
            )
        }

        // Generated clients call through the asynchronous host route.
        fn invoke_async(
            &self,
            _: &bmux_plugin_runtime::InvocationScope,
            request: bmux_plugin_sdk::HostServiceOwnedRequest,
        ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>>
        {
            let (router, caller, plugin) = (self.router.clone(), self.caller, self.plugin);
            Box::pin(async move {
                router(
                    plugin,
                    caller,
                    &request.capability,
                    request.kind,
                    &request.interface,
                    &request.operation,
                    request.payload,
                )
            })
        }
    }

    /// A provider call carrying `host`'s services for `client`, as the
    /// bundled direct path binds them.
    fn test_call(host: &InvocationTestHost, client: Uuid) -> Call {
        Call::detached().with_bound_host(Some(host.port("bmux.contexts", Some(client))))
    }

    impl InvocationTestHost {
        fn port(
            &self,
            plugin: &'static str,
            caller: Option<Uuid>,
        ) -> bmux_plugin_sdk::PluginHostServices {
            let instance = bmux_plugin_runtime::InstanceScope::new(
                bmux_plugin_runtime::PluginRuntimeScopeId::from_uuid(Uuid::new_v4()),
            );
            let activation = instance
                .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
                .unwrap();
            activation.mark_active().unwrap();
            let invocation = activation.begin_invocation().unwrap();
            bmux_plugin_sdk::PluginHostServices::from_bound(
                bmux_plugin_sdk::BoundHostServicePort::new(
                    invocation,
                    std::sync::Arc::new(InvocationTestDispatch {
                        router: self.0.clone(),
                        caller,
                        plugin,
                    }),
                ),
            )
        }
    }

    fn checked_test_router(
        router: bmux_plugin::test_support::TestServiceRouter,
    ) -> bmux_plugin::test_support::TestServiceRouter {
        std::sync::Arc::new(
            // The test router ABI returns PluginError by value.
            #[allow(clippy::result_large_err)]
            move |caller, client, capability, kind, interface, operation, payload| {
                if !bmux_plugin_sdk::service_contract::is_checked(&payload) {
                    return router(
                        caller, client, capability, kind, interface, operation, payload,
                    );
                }
                let contract = <bmux_sessions_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface)
                .or_else(|| <bmux_clients_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface))
                    .expect("mock service must have a declared generated contract");
                let request =
                    bmux_plugin_sdk::service_contract::decode_for(interface, contract, &payload)?
                        .to_vec();
                let response = router(
                    caller, client, capability, kind, interface, operation, request,
                )?;
                Ok(bmux_plugin_sdk::service_contract::encode_response(
                    &response,
                ))
            },
        )
    }

    /// A sessions host that allocates `session` but cannot select it,
    /// recording each cleanup kill.
    fn failed_fresh_selection_host(
        session: Uuid,
        cleanup: Arc<std::sync::Mutex<Vec<Uuid>>>,
    ) -> InvocationTestHost {
        let router: bmux_plugin::test_support::TestServiceRouter = Arc::new(
            // The test router ABI returns PluginError by value.
            #[allow(clippy::result_large_err)]
            move |_, _, _, _, interface, operation, payload| {
                use bmux_sessions_plugin_api::{sessions_commands, sessions_spawn_v1};
                match (interface, operation) {
                    ("sessions-spawn-v1", "new-session") => {
                        let request: sessions_spawn_v1::client::NewSessionRequest =
                            bmux_plugin_sdk::decode_service_message(&payload)?;
                        assert_eq!(request.options.cwd.as_deref(), Some("/execution/project"));
                        bmux_plugin_sdk::encode_service_message(&Ok::<
                            _,
                            sessions_commands::NewSessionError,
                        >(
                            sessions_commands::SessionAck { id: session },
                        ))
                    }
                    ("sessions-commands", "select-session") => {
                        let request: sessions_commands::client::SelectSessionRequest =
                            bmux_plugin_sdk::decode_service_message(&payload)?;
                        assert_eq!(request.selector.id, Some(session));
                        bmux_plugin_sdk::encode_service_message(&Err::<
                            sessions_commands::SessionAck,
                            _,
                        >(
                            sessions_commands::SelectSessionError::NotFound,
                        ))
                    }
                    ("sessions-commands", "kill-session") => {
                        let request: sessions_commands::client::KillSessionRequest =
                            bmux_plugin_sdk::decode_service_message(&payload)?;
                        assert_eq!(request.selector.id, Some(session));
                        cleanup.lock().unwrap().push(session);
                        bmux_plugin_sdk::encode_service_message(&Err::<
                            sessions_commands::SessionAck,
                            _,
                        >(
                            sessions_commands::KillSessionError::NotFound,
                        ))
                    }
                    _ => panic!("unexpected service {interface}/{operation}"),
                }
            },
        );
        InvocationTestHost(checked_test_router(router))
    }

    #[switchy_async::test]
    async fn fresh_context_missing_selection_compensates_exact_new_session_before_state_mutation() {
        let session = Uuid::new_v4();
        let cleanup = Arc::new(std::sync::Mutex::new(Vec::new()));
        let client = Uuid::new_v4();
        let host = failed_fresh_selection_host(session, Arc::clone(&cleanup));
        let error = create_context_with_options(
            &ContextEvents::default(),
            &test_call(&host, client),
            Some(client),
            None,
            BTreeMap::new(),
            Some(
                bmux_contexts_plugin_api::contexts_spawn_v1::InitialShellOptions {
                    cwd: Some("/execution/project".into()),
                },
            ),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, CreateContextError::Failed { reason } if reason.contains("disappeared"))
        );
        assert_eq!(*cleanup.lock().unwrap(), vec![session]);
    }

    #[test]
    fn fresh_creation_requires_positive_selection_acknowledgement() {
        assert!(super::require_created_session_selection(Ok(true)).is_ok());
        assert!(
            super::require_created_session_selection(Ok(false))
                .unwrap_err()
                .contains("disappeared")
        );
        assert_eq!(
            super::require_created_session_selection(Err("denied".into())),
            Err("denied".into())
        );
    }

    #[test]
    fn created_bound_context_has_one_coherent_session_identity() {
        let mut state = super::ContextState::default();
        let client = super::ClientId(switchy_uuid::Uuid::new_v4());
        let session = super::SessionId(switchy_uuid::Uuid::new_v4());
        let context = state.create_bound(client, None, std::collections::BTreeMap::new(), session);
        assert_eq!(state.session_by_context.get(&context.id), Some(&session));
        assert_eq!(
            context
                .attributes
                .get(bmux_context_state::CONTEXT_SESSION_ID_ATTRIBUTE),
            Some(&session.0.to_string())
        );
        assert_eq!(state.current_for_client(client).unwrap().id, context.id);
    }

    use super::*;
    use bmux_plugin_sdk::{ServiceKind as SdkServiceKind, encode_service_message};
    use std::collections::BTreeMap;

    /// A sessions host whose `select-session` finds `id` only while
    /// `available`.
    fn existing_session_host(id: SessionId, available: bool) -> InvocationTestHost {
        let router: bmux_plugin::test_support::TestServiceRouter = Arc::new(
            // The test router ABI returns PluginError by value.
            #[allow(clippy::result_large_err)]
            move |_, _, _, _, interface, operation, _payload| {
                assert_eq!(
                    (interface, operation),
                    ("sessions-commands", "select-session")
                );
                let result: Result<
                    bmux_sessions_plugin_api::sessions_commands::SessionAck,
                    bmux_sessions_plugin_api::sessions_commands::SelectSessionError,
                > = if available {
                    Ok(bmux_sessions_plugin_api::sessions_commands::SessionAck { id: id.0 })
                } else {
                    Err(bmux_sessions_plugin_api::sessions_commands::SelectSessionError::NotFound)
                };
                encode_service_message(&result)
            },
        );
        InvocationTestHost(checked_test_router(router))
    }

    #[switchy_async::test]
    async fn restored_non_default_context_activates_without_creating_replacement() {
        let client = ClientId::new();
        let session = SessionId::new();
        let workspace = Uuid::new_v4();
        let source = Arc::new(SavedState::new(ContextState::default()));
        let source_adapter = ContextStateAdapter {
            inner: source,
            events: ContextEvents::default(),
        };
        let default = source_adapter.create(client, Some("default".into()), BTreeMap::new());
        let target = source_adapter.create(
            client,
            Some("restored".into()),
            BTreeMap::from([("workspace".into(), workspace.to_string())]),
        );
        source_adapter.bind_session(target.id, session).unwrap();
        source_adapter
            .select_for_client(client, &PrimitiveContextSelector::ById(default.id))
            .unwrap();
        let restored = Arc::new(SavedState::new(ContextState::default()));
        let adapter = ContextStateAdapter {
            inner: restored.clone(),
            events: ContextEvents::default(),
        };
        adapter.restore_snapshot(source_adapter.snapshot());
        assert_eq!(adapter.context_for_session(session), Some(target.id));
        let missing = activate_context_exact_in_state(
            &ContextEvents::default(),
            &test_call(&existing_session_host(session, false), client.0),
            &restored,
            client,
            target.id,
        )
        .await;
        assert!(missing.is_err());
        assert_eq!(adapter.current_for_client(client).unwrap().id, default.id);
        let ack = activate_context_exact_in_state(
            &ContextEvents::default(),
            &test_call(&existing_session_host(session, true), client.0),
            &restored,
            client,
            target.id,
        )
        .await
        .unwrap();
        assert_eq!(ack.session_id, Some(session.0));
        assert_eq!(
            adapter
                .current_for_client(client)
                .unwrap()
                .attributes
                .get("workspace"),
            Some(&workspace.to_string())
        );
        assert_eq!(adapter.list().len(), 2);
    }

    /// A client is one connection: a file brings none back, and a restore
    /// asked for while clients are connected leaves them where they are.
    #[test]
    fn selections_are_of_live_connections_only() {
        let (gone, live) = (ClientId::new(), ClientId::new());
        let state = Arc::new(SavedState::new(ContextState::default()));
        let adapter = ContextStateAdapter {
            inner: Arc::clone(&state),
            events: ContextEvents::default(),
        };
        let kept = adapter.create(live, None, BTreeMap::new()).id;
        let mut file = adapter.snapshot();
        assert_eq!(file.selected_by_client, BTreeMap::new());

        // As an older version saved it.
        file.selected_by_client.insert(gone, kept);
        adapter.restore_snapshot(file.clone());
        assert_eq!(
            state.read().unwrap().selected_by_client,
            BTreeMap::from([(live, kept)])
        );

        // One made since the file was saved stays too, and stays selected.
        let later = adapter.create(live, None, BTreeMap::new()).id;
        adapter.restore_snapshot(file);
        assert_eq!(
            state.read().unwrap().selected_by_client,
            BTreeMap::from([(live, later)])
        );
        assert_eq!(state.read().unwrap().mru_contexts, [later, kept]);
    }

    #[test]
    fn remove_contexts_for_session_clears_mapping_and_reselects_client() {
        let client_id = ClientId::new();
        let mut context_state = ContextState::default();

        let first = context_state.create(client_id, Some("first".to_string()), BTreeMap::new());
        let first_session_id = SessionId::new();
        context_state
            .bind_session(first.id, first_session_id)
            .expect("first context should bind to session");

        let second = context_state.create(client_id, Some("second".to_string()), BTreeMap::new());
        let second_session_id = SessionId::new();
        context_state
            .bind_session(second.id, second_session_id)
            .expect("second context should bind to session");

        let _ = context_state
            .select_for_client(client_id, &PrimitiveContextSelector::ById(first.id))
            .expect("selecting first context should succeed");

        let removed = context_state.remove_contexts_for_session(first_session_id);
        assert_eq!(removed, vec![first.id]);
        assert!(
            context_state
                .context_for_session(first_session_id)
                .is_none()
        );
        assert_eq!(
            context_state
                .current_for_client(client_id)
                .map(|context| context.id),
            Some(second.id)
        );
        assert_eq!(
            context_state.current_session_for_client(client_id),
            Some(second_session_id)
        );
    }

    /// A session that starts while the saved ones are being restored keeps its
    /// context, and whoever made it stays there.
    #[test]
    fn a_restore_keeps_the_context_of_a_session_it_does_not_know() {
        let add = |state: &mut ContextState, client, name: &str| {
            let context = state.create(client, Some(name.into()), BTreeMap::new());
            let session = SessionId::new();
            state.bind_session(context.id, session).unwrap();
            (context.id, session)
        };
        let (client, other) = (ClientId::new(), ClientId::new());
        let mut saved = ContextState::default();
        let old = add(&mut saved, client, "old");
        add(&mut saved, other, "gone");
        // An older file also names what clients had selected that are gone.
        let selected_before = saved.selected_by_client.clone();
        let mut saved = bmux_snapshot_runtime::Saved::saved(&saved);
        saved.selected_by_client = selected_before;

        let mut state = ContextState::default();
        let new = add(&mut state, client, "new");
        let unbound = state.create(other, Some("not bound yet".into()), BTreeMap::new());
        state.restore(saved);
        assert_eq!(state.contexts.len(), 4);
        assert_eq!(state.context_for_session(new.1), Some(new.0));
        assert_eq!(state.context_for_session(old.1), Some(old.0));
        // What a connected client has selected stays.
        assert_eq!(
            state.selected_by_client,
            BTreeMap::from([(client, new.0), (other, unbound.id)])
        );
        assert_eq!(
            state
                .mru_contexts
                .iter()
                .take(2)
                .copied()
                .collect::<Vec<_>>(),
            [unbound.id, new.0]
        );
        assert_eq!(state.mru_contexts.len(), 4);
    }

    #[test]
    fn set_attributes_replaces_attributes_and_preserves_snapshot_round_trip() {
        let client_id = ClientId::new();
        let mut context_state = ContextState::default();
        let context = context_state.create(
            client_id,
            Some("tab".to_string()),
            BTreeMap::from([("old".to_string(), "value".to_string())]),
        );
        let session_id = SessionId::new();
        context_state
            .bind_session(context.id, session_id)
            .expect("context should bind");
        let attributes = BTreeMap::from([
            (
                bmux_context_state::CONTEXT_SESSION_ID_ATTRIBUTE.to_string(),
                session_id.0.to_string(),
            ),
            ("workspace".to_string(), "workspace-id".to_string()),
        ]);

        let updated = context_state
            .set_attributes(
                &PrimitiveContextSelector::ById(context.id),
                attributes.clone(),
            )
            .expect("attributes should update");
        assert_eq!(updated.attributes, attributes);

        let inner = Arc::new(SavedState::new(context_state));
        let adapter = ContextStateAdapter {
            inner: Arc::clone(&inner),
            events: ContextEvents::default(),
        };
        let snapshot = adapter.snapshot();
        let restored_inner = Arc::new(SavedState::new(ContextState::default()));
        let restored_adapter = ContextStateAdapter {
            inner: Arc::clone(&restored_inner),
            events: ContextEvents::default(),
        };
        restored_adapter.restore_snapshot(snapshot);
        let restored = restored_inner.read().expect("restored state should lock");
        let restored_context = restored
            .list()
            .into_iter()
            .find(|candidate| candidate.id == context.id)
            .expect("context should survive snapshot round trip");
        assert_eq!(restored_context.attributes, attributes);
        assert_eq!(restored.context_for_session(session_id), Some(context.id));
        drop(restored);
    }

    #[test]
    fn rename_context_updates_display_name() {
        let client_id = ClientId::new();
        let mut context_state = ContextState::default();
        let context = context_state.create(client_id, Some("old".to_string()), BTreeMap::new());

        let renamed = context_state
            .rename(
                &PrimitiveContextSelector::ById(context.id),
                "new".to_string(),
            )
            .expect("rename should succeed");

        assert_eq!(renamed.name.as_deref(), Some("new"));
        assert_eq!(
            context_state
                .contexts
                .get(&context.id)
                .and_then(|context| context.name.as_deref()),
            Some("new")
        );
    }

    #[switchy_async::test]
    async fn close_active_context_promotes_most_recent_active_context() {
        let client_id = ClientId::new();
        let mut context_state = ContextState::default();

        let first = context_state.create(client_id, Some("first".to_string()), BTreeMap::new());
        let first_id = first.id;
        context_state
            .bind_session(first_id, SessionId::new())
            .expect("first context should bind to session");

        let second = context_state.create(client_id, Some("second".to_string()), BTreeMap::new());
        let second_id = second.id;
        context_state
            .bind_session(second_id, SessionId::new())
            .expect("second context should bind to session");

        let _ = context_state
            .select_for_client(client_id, &PrimitiveContextSelector::ById(first_id))
            .expect("selecting first context should succeed");

        let (closed_id, _closed_session) = context_state
            .close(client_id, &PrimitiveContextSelector::ById(first_id), true)
            .expect("closing first context should succeed");
        assert_eq!(closed_id, first_id);

        let current = context_state
            .current_for_client(client_id)
            .expect("current context should exist after close");
        assert_eq!(current.id, second_id);
    }

    // ── Event emission tests ─────────────────────────────────────────
    //
    // These tests verify the attach-side retarget contract:
    // `create_context_local` must emit `Created` -> `Selected` ->
    // `SessionActiveContextChanged` in order, and
    // `close_context_local` must emit `Closed` followed by
    // `Selected` + `SessionActiveContextChanged` for the sibling the
    // caller was reseated onto. These event pairs are what the attach
    // runtime subscribes to for deterministic focus switching.

    /// Create a minimal invocation-bound cross-plugin test host that satisfies the
    /// sessions-commands and clients-state calls contexts-plugin
    /// makes from its create / close / select paths.
    fn install_contexts_test_router(fixed_client_id: Uuid) -> InvocationTestHost {
        use bmux_plugin::test_support::TestServiceRouter;
        let router: TestServiceRouter = std::sync::Arc::new(
            move |_caller_plugin,
                  _caller_client,
                  _capability,
                  _kind,
                  interface,
                  operation,
                  _payload| {
                match (interface, operation) {
                    ("sessions-commands", "new-session") => {
                        let ack: std::result::Result<
                            bmux_sessions_plugin_api::sessions_commands::SessionAck,
                            bmux_sessions_plugin_api::sessions_commands::NewSessionError,
                        > = Ok(bmux_sessions_plugin_api::sessions_commands::SessionAck {
                            id: Uuid::new_v4(),
                        });
                        encode_service_message(&ack)
                    }
                    ("sessions-commands", "select-session") => {
                        let ack: std::result::Result<
                            bmux_sessions_plugin_api::sessions_commands::SessionAck,
                            bmux_sessions_plugin_api::sessions_commands::SelectSessionError,
                        > = Ok(bmux_sessions_plugin_api::sessions_commands::SessionAck {
                            id: Uuid::new_v4(),
                        });
                        encode_service_message(&ack)
                    }
                    ("sessions-commands", "kill-session") => {
                        let ack: std::result::Result<
                            bmux_sessions_plugin_api::sessions_commands::SessionAck,
                            bmux_sessions_plugin_api::sessions_commands::KillSessionError,
                        > = Ok(bmux_sessions_plugin_api::sessions_commands::SessionAck {
                            id: Uuid::new_v4(),
                        });
                        encode_service_message(&ack)
                    }
                    ("clients-state", "current-client") => {
                        let summary: std::result::Result<
                            bmux_clients_plugin_api::clients_state::ClientSummary,
                            bmux_clients_plugin_api::clients_state::ClientQueryError,
                        > = Ok(bmux_clients_plugin_api::clients_state::ClientSummary {
                            id: fixed_client_id,
                            selected_session_id: None,
                            selected_context_id: None,
                            following_client_id: None,
                            following_global: false,
                        });
                        encode_service_message(&summary)
                    }
                    ("logging-command/v1", "write") => encode_service_message(&()),
                    _ => Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                        operation: "contexts_test_router",
                    }),
                }
            },
        );
        InvocationTestHost(checked_test_router(router))
    }

    #[switchy_async::test]
    async fn invocation_hosts_keep_generated_client_routes_isolated() {
        let first = Uuid::from_u128(501);
        let second = Uuid::from_u128(502);
        let first_host = install_contexts_test_router(first);
        let second_host = install_contexts_test_router(second);
        for (host, caller, expected) in
            [(&first_host, second, first), (&second_host, first, second)]
        {
            // A port bound for another caller must not replace the selected
            // host's answer.
            let resolved = resolve_caller_client_id(&test_call(host, caller), None)
                .await
                .unwrap();
            assert_eq!(resolved.0, expected);
        }
    }

    #[switchy_async::test]
    async fn served_create_context_decodes_the_generated_request_for_the_service_caller() {
        let state_handle = Arc::new(SavedState::new(ContextState::default()));
        let client = Uuid::new_v4();
        let host = install_contexts_test_router(Uuid::new_v4());
        let mut context = test_service_context(&host, client);
        context.request.payload =
            encode_service_message(&contexts_commands::client::CreateContextRequest {
                name: Some("served".into()),
                attributes: BTreeMap::new(),
            })
            .unwrap();

        let response = ContextsPlugin::with_state(Arc::clone(&state_handle))
            .serve(context)
            .await;
        assert!(response.error.is_none(), "{:?}", response.error);
        let ack: Result<ContextAck, CreateContextError> =
            bmux_plugin_sdk::decode_service_message(&response.payload).unwrap();
        let ack = ack.unwrap();
        let state = state_handle.read().unwrap();
        assert_eq!(state.contexts[&ack.id].name.as_deref(), Some("served"));
        // The service context's caller, not a current-client lookup, owns
        // the selection.
        assert_eq!(
            state.selected_by_client.get(&ClientId(client)),
            Some(&ack.id)
        );
        drop(state);
    }

    /// Minimal `NativeServiceContext` bound to the explicit host above.
    fn test_service_context(
        host: &InvocationTestHost,
        caller_client_id: Uuid,
    ) -> bmux_plugin_sdk::NativeServiceContext {
        bmux_plugin_sdk::NativeServiceContext {
            host_service_port: Some(host.port("bmux.contexts", Some(caller_client_id))),
            plugin_id: "bmux.contexts".to_string(),
            request: bmux_plugin_sdk::ServiceRequest {
                caller_plugin_id: "bmux.tabs".to_string(),
                service: bmux_plugin_sdk::RegisteredService {
                    capability: bmux_plugin_sdk::HostScope::new("bmux.contexts.write")
                        .expect("capability should parse"),
                    kind: SdkServiceKind::Command,
                    interface_id: "contexts-commands".to_string(),
                    provider: bmux_plugin_sdk::ProviderId::Plugin("bmux.contexts".to_string()),
                },
                operation: "create-context".to_string(),
                payload: Vec::new(),
            },
            required_capabilities: [
                "bmux.contexts.read".to_string(),
                "bmux.contexts.write".to_string(),
                "bmux.clients.read".to_string(),
                "bmux.sessions.write".to_string(),
                "bmux.logs.write".to_string(),
            ]
            .into(),
            provided_capabilities: ["bmux.contexts.read".to_string()].into(),
            services: [].into(),
            available_capabilities: [
                "bmux.contexts.read".to_string(),
                "bmux.contexts.write".to_string(),
                "bmux.clients.read".to_string(),
                "bmux.sessions.write".to_string(),
                "bmux.logs.write".to_string(),
            ]
            .into(),
            enabled_plugins: ["bmux.contexts".to_string()].into(),
            plugin_search_roots: [].into(),
            host: bmux_plugin_sdk::HostMetadata {
                product_name: "bmux".to_string(),
                product_version: env!("CARGO_PKG_VERSION").to_string(),
                plugin_api_version: bmux_plugin_sdk::ApiVersion::new(1, 0),
                plugin_abi_version: bmux_plugin_sdk::ApiVersion::new(1, 0),
            },
            connection: bmux_plugin_sdk::HostConnectionInfo {
                config_dir: "/config".to_string(),
                config_dir_candidates: vec!["/config".to_string()],
                runtime_dir: "/runtime".to_string(),
                data_dir: "/data".to_string(),
                state_dir: "/state".to_string(),
            },
            settings: None,
            plugin_settings_map: BTreeMap::new().into(),
            caller_client_id: Some(caller_client_id),
            cancellation: bmux_plugin_sdk::CancellationToken::default(),
            host_kernel_bridge: None,
        }
    }

    /// Subscribe to the contexts-events bus. Emission is synchronous: an
    /// event is in this receiver's buffer before the call that emits it
    /// returns, so tests read it without waiting.
    fn subscribe_events(
        bus: &EventBus,
    ) -> switchy_async::sync::broadcast::Receiver<Arc<ContextEvent>> {
        bus.subscribe::<ContextEvent>(&contexts_events::EVENT_KIND)
            .expect("event channel should be registered")
    }

    /// Every event emitted since the last drain, in order. Used to assert
    /// exact emitted sequences.
    fn drain_events(
        rx: &mut switchy_async::sync::broadcast::Receiver<Arc<ContextEvent>>,
    ) -> Vec<ContextEvent> {
        use switchy_async::sync::broadcast::error::TryRecvError;
        let mut out = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(event) => out.push((*event).clone()),
                Err(TryRecvError::Empty | TryRecvError::Closed) => return out,
                Err(TryRecvError::Lagged(missed)) => panic!("missed {missed} context events"),
            }
        }
    }

    /// Kill-session calls the close path made: `(session, force-local)`.
    type KillLog = Arc<std::sync::Mutex<Vec<(Uuid, bool)>>>;

    /// A sessions host whose `kill-session` fails while `fail` is set.
    fn install_kill_session_router(
        fail: Arc<std::sync::atomic::AtomicBool>,
        kills: KillLog,
    ) -> InvocationTestHost {
        use bmux_sessions_plugin_api::sessions_commands::{self, KillSessionError, SessionAck};
        let router: bmux_plugin::test_support::TestServiceRouter = Arc::new(
            // The test router ABI returns PluginError by value.
            #[allow(clippy::result_large_err)]
            move |_, _, _, _, interface, operation, payload| match (interface, operation) {
                ("sessions-commands", "kill-session") => {
                    let request: sessions_commands::client::KillSessionRequest =
                        bmux_plugin_sdk::decode_service_message(&payload)?;
                    let session = request.selector.id.expect("close kills by id");
                    kills.lock().unwrap().push((session, request.force_local));
                    let result: Result<SessionAck, KillSessionError> =
                        if fail.load(std::sync::atomic::Ordering::SeqCst) {
                            Err(KillSessionError::Failed {
                                reason: "session refused to stop".into(),
                            })
                        } else {
                            Ok(SessionAck { id: session })
                        };
                    encode_service_message(&result)
                }
                ("sessions-commands", "select-session") => {
                    let ack: Result<SessionAck, sessions_commands::SelectSessionError> =
                        Ok(SessionAck { id: Uuid::nil() });
                    encode_service_message(&ack)
                }
                ("logging-command/v1", "write") => encode_service_message(&()),
                _ => Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                    operation: "kill_session_router",
                }),
            },
        );
        InvocationTestHost(checked_test_router(router))
    }

    #[switchy_async::test]
    async fn close_terminates_the_session_before_forgetting_and_keeps_the_tab_on_failure() {
        let client = ClientId::new();
        let first_session = SessionId::new();
        let second_session = SessionId::new();
        let state_handle = Arc::new(SavedState::new(ContextState::default()));
        let (first, second) = {
            let mut state = state_handle.write().unwrap();
            let first = state
                .create_bound(client, Some("first".into()), BTreeMap::new(), first_session)
                .id;
            let second = state
                .create_bound(
                    client,
                    Some("second".into()),
                    BTreeMap::new(),
                    second_session,
                )
                .id;
            state
                .select_for_client(client, &PrimitiveContextSelector::ById(first))
                .unwrap();
            drop(state);
            (first, second)
        };
        let bus = Arc::new(EventBus::new());
        bus.register_channel::<ContextEvent>(contexts_events::EVENT_KIND);
        let events = ContextEvents::new(Some(Arc::clone(&bus)), Some(Arc::clone(&state_handle)));
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let kills = KillLog::default();
        let host = install_kill_session_router(Arc::clone(&fail), Arc::clone(&kills));
        let mut events_rx = subscribe_events(&bus);
        let ctx = test_call(&host, client.0);
        let target = StateContextSelector {
            id: Some(first),
            name: None,
        };

        // Termination failure is surfaced; the tab stays whole and selected.
        let error = close_context_local(&events, &ctx, Some(client.0), &target, true)
            .await
            .expect_err("a failed session termination must fail the close");
        assert!(
            matches!(&error, CloseContextError::Failed { reason } if reason.contains("session refused to stop")),
            "{error:?}"
        );
        {
            let state = state_handle.read().unwrap();
            assert!(state.contexts.contains_key(&first));
            assert_eq!(state.session_by_context.get(&first), Some(&first_session));
            assert_eq!(state.selected_by_client.get(&client), Some(&first));
            drop(state);
        }
        assert!(
            drain_events(&mut events_rx).is_empty(),
            "a failed close announced a change"
        );

        // Retry succeeds once the session can be terminated.
        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        let ack = close_context_local(&events, &ctx, Some(client.0), &target, false)
            .await
            .expect("retried close should succeed");
        assert_eq!(ack.id, first);
        assert_eq!(ack.session_id, Some(first_session.0));
        {
            let state = state_handle.read().unwrap();
            assert!(!state.contexts.contains_key(&first));
            assert_eq!(state.selected_by_client.get(&client), Some(&second));
            drop(state);
        }
        // `force` reached the session as its force-local override, each attempt.
        assert_eq!(
            *kills.lock().unwrap(),
            vec![(first_session.0, true), (first_session.0, false)]
        );
        let emitted = drain_events(&mut events_rx);
        assert_eq!(
            emitted
                .iter()
                .filter(|event| matches!(event, ContextEvent::Closed { .. }))
                .collect::<Vec<_>>(),
            vec![&ContextEvent::Closed { context_id: first }]
        );
        assert!(emitted.contains(&ContextEvent::Selected { context_id: second }));

        // Closing what is already gone is reported, not silently accepted.
        assert!(matches!(
            close_context_local(&events, &ctx, Some(client.0), &target, false).await,
            Err(CloseContextError::NotFound)
        ));
    }

    #[test]
    fn another_clients_selection_is_set_or_cleared_and_announced_for_that_client() {
        let invoker = ClientId::new();
        let other = ClientId::new();
        let session = SessionId::new();
        let state_handle = Arc::new(SavedState::new(ContextState::default()));
        let (bound, unbound) = {
            let mut state = state_handle.write().unwrap();
            let bound = state
                .create_bound(invoker, Some("bound".into()), BTreeMap::new(), session)
                .id;
            let unbound = state
                .create(invoker, Some("unbound".into()), BTreeMap::new())
                .id;
            drop(state);
            (bound, unbound)
        };
        let bus = Arc::new(EventBus::new());
        bus.register_channel::<ContextEvent>(contexts_events::EVENT_KIND);
        let events = ContextEvents::new(Some(Arc::clone(&bus)), Some(Arc::clone(&state_handle)));
        bus.register_channel::<ClientSelectionEvent>(contexts_selection_events::EVENT_KIND);
        let mut events_rx = subscribe_events(&bus);

        // Selecting for another client names that client as the initiator,
        // so only its attach retargets; the invoker's selection is untouched.
        let invoker_before = state_handle
            .read()
            .unwrap()
            .selected_by_client
            .get(&invoker)
            .copied();
        let ack = select_context_for_client(&events, other, bound).unwrap();
        assert_eq!((ack.id, ack.session_id), (bound, Some(session.0)));
        {
            let state = state_handle.read().unwrap();
            assert_eq!(state.selected_by_client.get(&other), Some(&bound));
            assert_eq!(
                state.selected_by_client.get(&invoker).copied(),
                invoker_before
            );
            drop(state);
        }
        assert_eq!(
            drain_events(&mut events_rx),
            vec![
                ContextEvent::Selected { context_id: bound },
                ContextEvent::SessionActiveContextChanged {
                    session_id: session.0,
                    context_id: bound,
                    initiator_client_id: Some(other.0),
                },
            ]
        );

        // No execution, or no context: refused, nothing announced.
        assert!(matches!(
            select_context_for_client(&events, other, unbound),
            Err(SelectContextError::Denied { .. })
        ));
        assert!(matches!(
            select_context_for_client(&events, other, Uuid::new_v4()),
            Err(SelectContextError::NotFound)
        ));
        assert_eq!(drain_events(&mut events_rx), Vec::new());

        // Clearing leaves the client with no selection, every time announced.
        let (cleared_tx, cleared_rx) = std::sync::mpsc::channel();
        let mut selection_rx = bus
            .subscribe::<ClientSelectionEvent>(&contexts_selection_events::EVENT_KIND)
            .expect("selection channel should be registered");
        assert_eq!(clear_selection_for_client(&events, other), Ok(true));
        assert_eq!(clear_selection_for_client(&events, other), Ok(false));
        while let Ok(event) = selection_rx.try_recv() {
            cleared_tx.send((*event).clone()).unwrap();
        }
        assert!(
            !state_handle
                .read()
                .unwrap()
                .selected_by_client
                .contains_key(&other)
        );
        assert_eq!(
            cleared_rx.try_iter().collect::<Vec<_>>(),
            vec![ClientSelectionEvent::Cleared { client_id: other.0 }; 2]
        );
        assert_eq!(drain_events(&mut events_rx), Vec::new());
    }

    #[test]
    fn only_an_explicit_clear_leaves_a_client_without_an_input_target_until_reselected() {
        let cleared = ClientId::new();
        let never_selected = ClientId::new();
        let state_handle = Arc::new(SavedState::new(ContextState::default()));
        let events = ContextEvents::new(None, Some(Arc::clone(&state_handle)));
        let adapter = ContextStateAdapter {
            inner: Arc::clone(&state_handle),
            events: events.clone(),
        };
        let first = adapter.create(cleared, Some("first".into()), BTreeMap::new());
        // The replacement a closer of `first` receives.
        let _second = adapter.create(cleared, Some("second".into()), BTreeMap::new());
        // The neutral reader surface pane-runtime gates input with.
        let handle = adapter;

        // No selection yet is not a clear: the MRU fallback still applies.
        assert!(!handle.selection_cleared_for_client(never_selected));
        assert!(!handle.selection_cleared_for_client(cleared));

        assert_eq!(clear_selection_for_client(&events, cleared), Ok(true));
        assert!(handle.selection_cleared_for_client(cleared));
        assert!(!handle.selection_cleared_for_client(never_selected));

        // The neutral writer only re-asserts selections for others (the
        // server mirrors each request's remembered target through it), so it
        // never ends a clear: the hidden tab stays unselected.
        assert_eq!(
            handle.select_for_client(cleared, &PrimitiveContextSelector::ById(first.id)),
            Err(SELECTION_CLEARED)
        );
        assert!(handle.selection_cleared_for_client(cleared));
        assert_eq!(
            state_handle
                .read()
                .unwrap()
                .selected_by_client
                .get(&cleared),
            None
        );

        // A selection through the contexts service ends the clear.
        state_handle
            .write()
            .unwrap()
            .select_for_client(cleared, &PrimitiveContextSelector::ById(first.id))
            .unwrap();
        assert!(!handle.selection_cleared_for_client(cleared));
        handle
            .select_for_client(cleared, &PrimitiveContextSelector::ById(first.id))
            .unwrap();

        // So does the replacement a closer receives, and a new context.
        assert_eq!(clear_selection_for_client(&events, cleared), Ok(true));
        assert!(
            handle
                .remove_context_by_id(first.id, Some(cleared))
                .is_some()
        );
        assert!(!handle.selection_cleared_for_client(cleared));
        assert_eq!(clear_selection_for_client(&events, cleared), Ok(true));
        handle.create(cleared, None, BTreeMap::new());
        assert!(!handle.selection_cleared_for_client(cleared));

        // The silent writer clear (restoring after a failed selection) gates
        // just the same.
        assert!(handle.clear_selection_for_client(cleared));
        assert!(handle.selection_cleared_for_client(cleared));

        // Disconnect forgets it; restoring a snapshot does not, for the
        // client is still connected.
        assert_eq!(clear_selection_for_client(&events, cleared), Ok(false));
        handle.disconnect_client(cleared);
        assert!(!handle.selection_cleared_for_client(cleared));
        assert_eq!(clear_selection_for_client(&events, cleared), Ok(false));
        let snapshot = handle.snapshot();
        handle.restore_snapshot(snapshot);
        assert!(handle.selection_cleared_for_client(cleared));
    }

    #[test]
    fn cleared_selections_are_published_as_they_change() {
        let cleared = ClientId::new();
        let other = ClientId::new();
        let state_handle = Arc::new(SavedState::new(ContextState::default()));
        let bus = Arc::new(EventBus::new());
        bus.register_channel::<ContextEvent>(contexts_events::EVENT_KIND);
        bus.register_channel::<ClientSelectionEvent>(contexts_selection_events::EVENT_KIND);
        bus.register_channel::<BindingsEvent>(contexts_bindings_events_v1::EVENT_KIND);
        bus.register_state_channel::<ClearedSelections>(
            contexts_cleared_selections_v1::STATE_KIND,
            ClearedSelections {
                client_ids: Vec::new(),
            },
        );
        let (_, published) = bus
            .subscribe_state::<ClearedSelections>(&contexts_cleared_selections_v1::STATE_KIND)
            .unwrap();
        let events = ContextEvents::new(Some(Arc::clone(&bus)), Some(Arc::clone(&state_handle)));
        let handle = ContextStateAdapter {
            inner: Arc::clone(&state_handle),
            events: events.clone(),
        };
        let current = || published.borrow().client_ids.clone();
        let context = handle.create(cleared, None, BTreeMap::new());
        handle.create(other, None, BTreeMap::new());
        assert_eq!(current(), Vec::<Uuid>::new());

        assert_eq!(clear_selection_for_client(&events, cleared), Ok(true));
        assert_eq!(current(), vec![cleared.0]);
        assert!(handle.clear_selection_for_client(other));
        let mut both = vec![cleared.0, other.0];
        both.sort_unstable();
        assert_eq!(current(), both);

        // A selection ends a clear; so does disconnecting.
        state_handle
            .write()
            .unwrap()
            .select_for_client(cleared, &PrimitiveContextSelector::ById(context.id))
            .unwrap();
        events.emit(ContextEvent::Selected {
            context_id: context.id,
        });
        assert_eq!(current(), vec![other.0]);
        handle.disconnect_client(other);
        assert_eq!(current(), Vec::<Uuid>::new());

        // Restoring a snapshot leaves the clients connected now as they are.
        assert_eq!(clear_selection_for_client(&events, cleared), Ok(true));
        assert_eq!(current(), vec![cleared.0]);
        handle.restore_snapshot(handle.snapshot());
        assert_eq!(current(), vec![cleared.0]);
    }

    #[test]
    fn session_death_removal_announces_confirmed_deletion() {
        let client = ClientId::new();
        let dead = SessionId::new();
        let bus = Arc::new(EventBus::new());
        bus.register_channel::<ContextEvent>(contexts_events::EVENT_KIND);
        let adapter = ContextStateAdapter {
            inner: Arc::new(SavedState::new(ContextState::default())),
            events: ContextEvents::new(Some(Arc::clone(&bus)), None),
        };
        let doomed = adapter.create(client, Some("doomed".into()), BTreeMap::new());
        adapter.bind_session(doomed.id, dead).unwrap();
        let survivor = adapter.create(client, Some("survivor".into()), BTreeMap::new());
        adapter.bind_session(survivor.id, SessionId::new()).unwrap();
        let mut events_rx = subscribe_events(&bus);

        // The neutral writer surface pane-runtime uses when a session dies.
        let handle = adapter;
        assert_eq!(handle.remove_contexts_for_session(dead), vec![doomed.id]);
        assert_eq!(handle.remove_contexts_for_session(dead), Vec::<Uuid>::new());

        assert_eq!(
            drain_events(&mut events_rx),
            vec![ContextEvent::Closed {
                context_id: doomed.id
            }]
        );
        assert_eq!(
            handle.current_for_client(client).map(|context| context.id),
            Some(survivor.id)
        );
    }

    #[switchy_async::test]
    async fn create_context_emits_created_selected_and_session_active_change_in_order() {
        // Ensure `ContextState` is registered for this test thread;
        // the plugin's `activate` normally does this during startup.
        let state_handle = std::sync::Arc::new(SavedState::new(ContextState::default()));
        // The contexts-events channel is registered during `activate` on
        // the activation's bus; inject an explicit bus here instead.
        let bus = Arc::new(EventBus::new());
        bus.register_channel::<ContextEvent>(contexts_events::EVENT_KIND);
        let events = ContextEvents::new(Some(Arc::clone(&bus)), Some(Arc::clone(&state_handle)));

        let client_id = Uuid::new_v4();
        let router_guard = install_contexts_test_router(client_id);
        let mut events_rx = subscribe_events(&bus);
        let ctx = test_call(&router_guard, client_id);

        let ack = create_context_local(
            &events,
            &ctx,
            Some(client_id),
            Some("test-context".to_string()),
            BTreeMap::new(),
        )
        .await
        .expect("create-context should succeed");
        let created = state_handle
            .read()
            .expect("context state should lock")
            .contexts
            .get(&ack.id)
            .cloned()
            .expect("created context should exist");
        assert_eq!(
            created.attributes.get("workspace").map(String::as_str),
            Some("default")
        );

        let emitted = drain_events(&mut events_rx);
        assert!(
            emitted.len() >= 3,
            "expected at least 3 events, got {emitted:?}"
        );

        // Find the triple of events for this context id and verify
        // their ordering and content.
        let context_id = ack.id;
        let positions: Vec<(usize, &ContextEvent)> = emitted
            .iter()
            .enumerate()
            .filter(|(_, ev)| match ev {
                ContextEvent::Created { context_id: id, .. }
                | ContextEvent::Selected { context_id: id }
                | ContextEvent::Renamed { context_id: id, .. }
                | ContextEvent::SessionActiveContextChanged { context_id: id, .. } => {
                    *id == context_id
                }
                ContextEvent::Closed { .. } => false,
            })
            .collect();
        assert_eq!(
            positions.len(),
            3,
            "expected Created+Selected+SessionActiveContextChanged for {context_id}, got {emitted:?}"
        );
        assert!(
            matches!(positions[0].1, ContextEvent::Created { .. }),
            "first event should be Created, got {:?}",
            positions[0].1
        );
        assert!(
            matches!(positions[1].1, ContextEvent::Selected { .. }),
            "second event should be Selected, got {:?}",
            positions[1].1
        );
        let ContextEvent::SessionActiveContextChanged {
            initiator_client_id,
            ..
        } = positions[2].1
        else {
            panic!(
                "third event should be SessionActiveContextChanged, got {:?}",
                positions[2].1
            );
        };
        assert_eq!(
            *initiator_client_id,
            Some(client_id),
            "SessionActiveContextChanged must carry the initiating client id",
        );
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
        assert_eq!(data.participants, [super::CONTEXTS_STATEFUL_ID.as_str()]);
    }
}
