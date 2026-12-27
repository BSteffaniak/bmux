#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_tabs_plugin_api::export_schema,
            crate_path: ::bmux_tabs_plugin_api,
        },
        imports: {
            attach_input: {
                schema: ::bmux_attach_input_protocol::export_schema,
                crate_path: ::bmux_attach_input_protocol,
            },
            snapshot: {
                schema: ::bmux_snapshot_plugin_api::export_schema,
                crate_path: ::bmux_snapshot_plugin_api,
            },
        },
    }
}

mod arrangements;
mod attention;
mod bells;
mod cwd;
mod durable_storage;
mod personal_views;
mod providers;
mod session_scope;
mod status;
mod storage_migration;
mod subject;

pub use bells::BellAlerts;

use api_contexts_state::{ContextSelector, ContextSummary};
use bmux_clients_plugin_api::clients_state as api_clients_state;
use bmux_contexts_plugin_api::{contexts_commands, contexts_state as api_contexts_state};
use bmux_pane_runtime_plugin_api::{
    pane_runtime_commands as api_pane_runtime_commands,
    pane_runtime_state as api_pane_runtime_state,
};
use bmux_plugin::{HostRuntimeApi, ServiceCaller};
use bmux_plugin_runtime::run_shared::RunShared;
use bmux_plugin_sdk::author::{self, Activation, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::definition::ComponentRole;
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::rt;
use bmux_plugin_sdk::rt::io::HostIo;
use bmux_plugin_sdk::{
    LogWriteLevel, LogWriteRequest, PluginEventKind, PromptPolicy, PromptRequest, PromptResponse,
    PromptValidation, PromptValue, StorageGetRequest, StorageSetRequest,
    perf_telemetry::{PhaseChannel, emit as emit_phase_timing},
};
use bmux_snapshot_plugin_api::extension_points::participant_v1 as participant;
use bmux_tabs_plugin_api::tabs_client_commands::ClientTabAck;
use bmux_tabs_plugin_api::tabs_commands::{
    FloatingPaneMoveDirection, PaneDirection, PaneResizeDirection, PaneZoomAck, Selector, TabAck,
    TabMovePlacement,
};
use bmux_tabs_plugin_api::tabs_notifications_v1;
use bmux_tabs_plugin_api::tabs_personal_attachment as personal_attachment;
use bmux_tabs_plugin_api::tabs_personal_views;
use bmux_tabs_plugin_api::tabs_state::{ActiveTabPaneQueryError, ActiveTabPaneSet, TabEntry};
use std::collections::{BTreeMap, BTreeSet};
use subject::Subject;
use switchy_thread::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use switchy_time::Instant;
use switchy_uuid::Uuid;

/// Retired storage keys of the former process-global "active tab" marker.
///
/// The marker recorded whichever client switched last and was preferred over
/// the caller's own selection, so it is no longer an authority: the current
/// tab is always the caller's contexts selection. These keys are only cleared,
/// once, by [`retire_global_active_marker`].
const RETIRED_ACTIVE_TAB_KEY: &str = "tabs.active_context_id";
const RETIRED_PREVIOUS_TAB_KEY: &str = "tabs.previous_context_id";
const COMMAND_OUTCOME_SELECTED_CONTEXT_ID_KEY: &str = "bmux.contexts.selected_context_id";

fn storage_key(key: &str) -> bmux_plugin_sdk::StorageKey {
    bmux_plugin_sdk::StorageKey::new(key).expect("tabs plugin storage key should be valid")
}

fn typed_service_error(operation: &'static str, err: impl std::fmt::Display) -> String {
    format!("{operation} failed: {err}")
}

/// What a tabs operation calls through: generated clients over the host's
/// asynchronous route, and host storage, which is synchronous and so runs on
/// the blocking pool ([`storage`]). `PluginHostServices` in production; tests
/// supply in-memory hosts.
pub(crate) trait Host: ServiceCaller + Clone + Send + Sync + 'static {}

impl<T: ServiceCaller + Clone + Send + Sync + 'static> Host for T {}

/// A generated-client transport over `caller`'s asynchronous host route.
const fn dispatch_client<C: ServiceCaller + Sync + ?Sized>(
    caller: &C,
) -> bmux_plugin::ServiceCallerDispatchClient<'_, C> {
    bmux_plugin::ServiceCallerDispatchClient::new_async(caller)
}

/// Run synchronous storage work (host storage, arrangement documents) on the
/// host's blocking pool with its own handle to `caller`.
async fn storage<H: Host, T: Send + 'static>(
    caller: &H,
    work: impl FnOnce(&H) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let caller = caller.clone();
    author::blocking("bmux.tabs.storage", move || work(&caller))
        .await
        .map_err(|error| error.to_string())?
}

const fn context_selector_by_id(id: Uuid) -> ContextSelector {
    ContextSelector {
        id: Some(id),
        name: None,
    }
}

struct LaunchPaneRequest {
    direction: PaneDirection,
    name: Option<String>,
    program: String,
    args: Vec<String>,
    cwd: Option<String>,
}

fn selector_matches_context(selector: &ContextSelector, context: &ContextSummary) -> bool {
    if let Some(id) = selector.id {
        return context.id == id;
    }
    selector
        .name
        .as_deref()
        .is_some_and(|name| context.name.as_deref() == Some(name))
}

async fn list_contexts(caller: &impl Host) -> Result<Vec<ContextSummary>, String> {
    let mut client = dispatch_client(caller);
    api_contexts_state::client::list_contexts(&mut client)
        .await
        .map_err(|err| typed_service_error("contexts-state/list-contexts", err))
}

/// Each context's position in creation order, as the contexts plugin records
/// it (`contexts-creation-order-v1`). A context without one (older state), or
/// a provider without the interface, falls back to id order.
#[derive(Clone, Debug, Default)]
pub(crate) struct CreationOrder(BTreeMap<Uuid, u64>);

impl CreationOrder {
    fn contains(&self, id: Uuid) -> bool {
        self.0.contains_key(&id)
    }

    /// Where `id` falls in creation order: contexts that predate creation
    /// order first, by id as before it existed, then by creation order.
    fn key(&self, id: Uuid) -> (bool, u64, u128) {
        let order = self.0.get(&id).copied();
        (order.is_some(), order.unwrap_or_default(), id.as_u128())
    }
}

pub(crate) async fn context_creation_order(caller: &impl Host) -> CreationOrder {
    let mut client = dispatch_client(caller);
    match bmux_contexts_plugin_api::contexts_creation_order_v1::client::list_creation_order(
        &mut client,
    )
    .await
    {
        Ok(entries) => CreationOrder(
            entries
                .into_iter()
                .filter_map(|entry| Some((entry.context_id, entry.creation_order?)))
                .collect(),
        ),
        Err(error) => {
            switchy_log::debug!(%error, "context creation order unavailable; ordering by id");
            CreationOrder::default()
        }
    }
}

/// [`context_creation_order`], asked only when `order` misses one of
/// `contexts` (only unordered contexts are placed by it).
async fn creation_order_of_unordered(
    caller: &impl Host,
    order: &[Uuid],
    contexts: &[ContextSummary],
) -> CreationOrder {
    if contexts.iter().all(|context| order.contains(&context.id)) {
        CreationOrder::default()
    } else {
        context_creation_order(caller).await
    }
}

async fn active_workspace_id(caller: &impl Host) -> Uuid {
    let mut client = dispatch_client(caller);
    bmux_workspaces_plugin_api::workspaces_state::client::current_workspace(&mut client)
        .await
        .ok()
        .flatten()
        .map_or_else(Uuid::nil, |workspace| workspace.id)
}

fn filter_contexts_for_workspace(
    contexts: Vec<ContextSummary>,
    workspace_id: Uuid,
) -> Vec<ContextSummary> {
    contexts
        .into_iter()
        .filter(|context| context_workspace_id(context) == workspace_id)
        .collect()
}

async fn list_contexts_in_active_workspace(
    caller: &impl Host,
) -> Result<Vec<ContextSummary>, String> {
    Ok(filter_contexts_for_workspace(
        list_contexts(caller).await?,
        active_workspace_id(caller).await,
    ))
}

async fn current_context(caller: &impl Host) -> Result<Option<ContextSummary>, String> {
    let mut client = dispatch_client(caller);
    api_contexts_state::client::current_context(&mut client)
        .await
        .map_err(|err| typed_service_error("contexts-state/current-context", err))
}

fn active_tab_pane_set(
    tab: &ContextSummary,
    selected_session_id: Option<Uuid>,
    panes: api_pane_runtime_state::SessionPaneList,
) -> Result<ActiveTabPaneSet, ActiveTabPaneQueryError> {
    let session_id = selected_session_id.ok_or(ActiveTabPaneQueryError::NoSelectedSession)?;
    if panes.session_id != session_id {
        return Err(ActiveTabPaneQueryError::Failed {
            reason: format!(
                "pane runtime returned session {} while active tab targets {session_id}",
                panes.session_id
            ),
        });
    }
    Ok(ActiveTabPaneSet {
        tab_id: tab.id,
        session_id,
        pane_ids: panes.panes.into_iter().map(|pane| pane.id).collect(),
    })
}

async fn active_tab_panes(caller: &impl Host) -> Result<ActiveTabPaneSet, ActiveTabPaneQueryError> {
    let tab = current_context(caller)
        .await
        .map_err(|reason| ActiveTabPaneQueryError::Failed { reason })?
        .ok_or(ActiveTabPaneQueryError::NoActiveTab)?;
    let mut client = dispatch_client(caller);
    let current_client = api_clients_state::client::current_client(&mut client)
        .await
        .map_err(|error| ActiveTabPaneQueryError::Failed {
            reason: typed_service_error("clients-state/current-client", error),
        })?
        .map_err(|error| ActiveTabPaneQueryError::Failed {
            reason: format!("current client unavailable: {error:?}"),
        })?;
    if current_client
        .selected_context_id
        .is_some_and(|id| id != tab.id)
    {
        return Err(ActiveTabPaneQueryError::Failed {
            reason: "active tab and current client context are temporarily inconsistent"
                .to_string(),
        });
    }
    let session_id = current_client
        .selected_session_id
        .ok_or(ActiveTabPaneQueryError::NoSelectedSession)?;
    let panes = list_panes(caller, Some(session_id))
        .await
        .map_err(|reason| ActiveTabPaneQueryError::Failed { reason })?;
    active_tab_pane_set(&tab, Some(session_id), panes)
}

async fn create_context(
    caller: &impl Host,
    name: Option<String>,
    attributes: BTreeMap<String, String>,
) -> Result<ContextSummary, String> {
    let mut client = dispatch_client(caller);
    let result =
        contexts_commands::client::create_context(&mut client, name.clone(), attributes.clone())
            .await
            .map_err(|err| typed_service_error("contexts-commands/create-context", err))?;
    let ack = result.map_err(|err| format!("create-context failed: {err:?}"))?;
    Ok(ContextSummary {
        id: ack.id,
        name,
        attributes,
    })
}

async fn rename_context(
    caller: &impl Host,
    selector: ContextSelector,
    name: String,
) -> Result<Uuid, String> {
    let mut client = dispatch_client(caller);
    let result = contexts_commands::client::rename_context(&mut client, selector, name)
        .await
        .map_err(|err| typed_service_error("contexts-commands/rename-context", err))?;
    result
        .map(|ack| ack.id)
        .map_err(|err| format!("rename-context failed: {err:?}"))
}

async fn select_context(caller: &impl Host, selector: ContextSelector) -> Result<Uuid, String> {
    let mut client = dispatch_client(caller);
    let result = contexts_commands::client::select_context(&mut client, selector)
        .await
        .map_err(|err| typed_service_error("contexts-commands/select-context", err))?;
    result
        .map(|ack| ack.id)
        .map_err(|err| format!("select-context failed: {err:?}"))
}

async fn close_context(
    caller: &impl Host,
    selector: ContextSelector,
    force: bool,
) -> Result<Uuid, String> {
    let mut client = dispatch_client(caller);
    let result = contexts_commands::client::close_context(&mut client, selector, force)
        .await
        .map_err(|err| typed_service_error("contexts-commands/close-context", err))?;
    result
        .map(|ack| ack.id)
        .map_err(|err| format!("close-context failed: {err:?}"))
}

/// The contexts selection authority, acting for attachments other than the
/// invoking one (`contexts-client-selection-v1`).
struct ContextsClientSelection<C>(C);

/// What the host knows about attached clients, from the clients and
/// contexts plugins' typed services and the host's principal port.
struct ServiceAttachmentHost<C> {
    caller: C,
    principals: Option<bmux_plugin::connection_principals::PrincipalPort>,
}

impl<C: Host> ServiceAttachmentHost<C> {
    /// Every connected client's attachment, or `None` when the clients
    /// plugin cannot tell.
    async fn attachments(
        &self,
    ) -> Option<Vec<bmux_clients_plugin_api::clients_attachments_v1::Attachment>> {
        let mut dispatch = dispatch_client(&self.caller);
        bmux_clients_plugin_api::clients_attachments_v1::client::list_attachments(&mut dispatch)
            .await
            .ok()
    }
}

impl<C: Host> personal_views::attachments::AttachmentHost for ServiceAttachmentHost<C> {
    fn attached_clients(&self) -> personal_views::attachments::HostFuture<'_, Option<Vec<Uuid>>> {
        Box::pin(async move {
            Some(
                self.attachments()
                    .await?
                    .into_iter()
                    .filter(|attachment| attachment.attached)
                    .map(|attachment| attachment.client_id)
                    .collect(),
            )
        })
    }

    fn is_attached(&self, client: Uuid) -> personal_views::attachments::HostFuture<'_, bool> {
        Box::pin(async move {
            self.attachments().await.is_some_and(|attachments| {
                attachments
                    .iter()
                    .any(|attachment| attachment.client_id == client && attachment.attached)
            })
        })
    }

    fn principal(&self, client: Uuid) -> Option<Uuid> {
        self.principals
            .as_ref()?
            .principal(client)
            .filter(|principal| !principal.is_nil())
    }

    fn selected_context(
        &self,
        client: Uuid,
    ) -> personal_views::attachments::HostFuture<'_, Option<Uuid>> {
        Box::pin(async move {
            let mut dispatch = dispatch_client(&self.caller);
            bmux_contexts_plugin_api::contexts_bindings_v1::client::selected_for_client(
                &mut dispatch,
                client,
            )
            .await
            .ok()
            .flatten()
        })
    }

    fn following(&self, client: Uuid) -> personal_views::attachments::HostFuture<'_, Option<Uuid>> {
        Box::pin(async move {
            self.attachments()
                .await?
                .into_iter()
                .find(|attachment| attachment.client_id == client)
                .and_then(|attachment| attachment.following_client_id)
        })
    }
}

impl<C: Host> personal_views::attachments::ClientSelection for ContextsClientSelection<C> {
    fn select_for(
        &self,
        client: Uuid,
        context: Uuid,
    ) -> personal_views::attachments::SelectionFuture<'_> {
        use bmux_contexts_plugin_api::contexts_client_selection_v1::client::select_for_client;
        Box::pin(async move {
            let mut dispatch = dispatch_client(&self.0);
            select_for_client(&mut dispatch, client, context)
                .await
                .map_err(|err| {
                    typed_service_error("contexts-client-selection-v1/select-for-client", err)
                })?
                .map(|_| ())
                .map_err(|err| format!("select-for-client failed: {err:?}"))
        })
    }

    fn clear_for(&self, client: Uuid) -> personal_views::attachments::SelectionFuture<'_> {
        use bmux_contexts_plugin_api::contexts_client_selection_v1::client::clear_for_client;
        Box::pin(async move {
            let mut dispatch = dispatch_client(&self.0);
            clear_for_client(&mut dispatch, client)
                .await
                .map_err(|err| {
                    typed_service_error("contexts-client-selection-v1/clear-for-client", err)
                })?
                .map(|_| ())
                .map_err(|err| format!("clear-for-client failed: {err:?}"))
        })
    }
}

async fn resolve_session_id(
    caller: &impl Host,
    selector: Option<&Selector>,
) -> Result<Uuid, String> {
    if let Some(selector) = selector {
        if let Some(id) = selector.id {
            return Ok(id);
        }
        if selector.name.is_some() {
            return session_scope::resolve(caller, selector).await;
        }
    }

    let mut client = dispatch_client(caller);
    let result = api_clients_state::client::current_client(&mut client)
        .await
        .map_err(|err| typed_service_error("clients-state/current-client", err))?;
    result
        .map_err(|err| format!("current client unavailable: {err:?}"))?
        .selected_session_id
        .ok_or_else(|| "current client has no selected session".to_string())
}

async fn list_panes(
    caller: &impl Host,
    session_id: Option<Uuid>,
) -> Result<api_pane_runtime_state::SessionPaneList, String> {
    let mut client = dispatch_client(caller);
    let result = api_pane_runtime_state::client::list_panes(&mut client, session_id)
        .await
        .map_err(|err| typed_service_error("pane-runtime-state/list-panes", err))?;
    result.map_err(|err| format!("list-panes failed: {err:?}"))
}

/// Every pane's retained signals; `None` when the pane runtime cannot say,
/// which is not the same as there being no panes.
async fn pane_signals(caller: &impl Host) -> Option<Vec<status::RetainedSignals>> {
    let mut client = dispatch_client(caller);
    let panes = api_pane_runtime_state::client::list_pane_signals(&mut client)
        .await
        .ok()?
        .ok()?;
    let signals = panes
        .into_iter()
        .map(|pane| status::RetainedSignals {
            pane_id: pane.pane_id,
            title: pane.title,
            working_directory: pane.working_directory,
            notifications: pane.notifications,
            last_notification: pane.last_notification,
            bells: pane.bells,
            exit_status: pane.exit_status,
            screen_revision: pane.screen_revision,
        })
        .collect();
    Some(signals)
}

/// The floating panes of the `requested` session, or of every session.
async fn list_floating_panes(
    caller: &impl Host,
    requested: Option<Uuid>,
) -> Result<Vec<(Uuid, api_pane_runtime_state::FloatingPaneSummary)>, String> {
    let session_ids = match requested {
        Some(session_id) => BTreeSet::from([session_id]),
        None => session_scope::with_tabs(caller).await?,
    };
    let mut panes = Vec::new();
    for session_id in session_ids {
        let mut client = dispatch_client(caller);
        let result = api_pane_runtime_state::client::list_floating_panes(&mut client, session_id)
            .await
            .map_err(|err| typed_service_error("pane-runtime-state/list-floating-panes", err))?;
        match result {
            Ok(list) => panes.extend(list.panes.into_iter().map(|pane| (session_id, pane))),
            // Of all sessions, one ended while they were listed.
            Err(api_pane_runtime_state::PaneStateError::SessionNotFound) if requested.is_none() => {
            }
            Err(err) => {
                return Err(format!(
                    "listing the floating panes of session {session_id} failed: {err:?}"
                ));
            }
        }
    }
    Ok(panes)
}

async fn resolve_target_pane_id(
    caller: &impl Host,
    session_id: Uuid,
    selector: Option<&Selector>,
) -> Result<Option<Uuid>, String> {
    let Some(selector) = selector else {
        return Ok(None);
    };
    if let Some(id) = selector.id {
        return Ok(Some(id));
    }
    let Some(index) = selector.index else {
        return Ok(None);
    };
    let panes = list_panes(caller, Some(session_id)).await?.panes;
    pane_at_index(&panes, index)
        .map(Some)
        .ok_or_else(|| format!("pane index '{index}' not found"))
}

/// The pane at an index of a selector, which counts from 1 as pane indexes do
/// everywhere. There is no pane 0.
fn pane_at_index(panes: &[api_pane_runtime_state::PaneSummary], index: u32) -> Option<Uuid> {
    let position = usize::try_from(index.checked_sub(1)?).ok()?;
    panes.get(position).map(|pane| pane.id)
}

async fn focus_pane(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    session: Option<&Selector>,
    target: Option<&Selector>,
    direction: &str,
) -> Result<api_pane_runtime_commands::PaneAck, String> {
    let session_id = resolve_session_id(caller, session).await?;
    let target = resolve_target_pane_id(caller, session_id, target).await?;
    let mut client = dispatch_client(caller);
    let result = api_pane_runtime_commands::client::focus_pane(
        &mut client,
        session_id,
        target,
        direction.to_string(),
    )
    .await
    .map_err(|err| typed_service_error("pane-runtime-commands/focus-pane", err))?;
    let ack = result.map_err(|err| format!("focus-pane failed: {err:?}"))?;
    emit_pane_event(
        runtime_state,
        bmux_tabs_plugin_api::tabs_events::PaneEvent::Focused {
            pane_id: ack.pane_id,
        },
    );
    Ok(ack)
}

async fn split_pane(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    session: Option<&Selector>,
    target: Option<&Selector>,
    direction: PaneDirection,
    ratio_pct: Option<u32>,
    settings: Option<&bmux_toml::Value>,
) -> Result<api_pane_runtime_commands::PaneAck, String> {
    let policy = cwd::CwdSettings::parse(settings)?.new_pane;
    split_pane_with_policy(
        caller,
        runtime_state,
        session,
        target,
        direction,
        ratio_pct,
        &policy,
    )
    .await
}

fn validate_directory_split_target(selector: Option<&Selector>) -> Result<(), String> {
    let Some(selector) = selector else {
        return Err("directory-aware split requires an explicit attachment-local target".into());
    };
    if selector.name.is_some() || selector.id.is_some() == selector.index.is_some() {
        return Err("directory-aware split requires exactly one target id or index".into());
    }
    Ok(())
}

async fn split_pane_with_policy(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    session: Option<&Selector>,
    target: Option<&Selector>,
    direction: PaneDirection,
    ratio_pct: Option<u32>,
    policy: &cwd::DirectoryPolicy,
) -> Result<api_pane_runtime_commands::PaneAck, String> {
    if *policy != cwd::DirectoryPolicy::RuntimeDefault {
        validate_directory_split_target(target)?;
    }
    let session_id = resolve_session_id(caller, session).await?;
    let target = resolve_target_pane_id(caller, session_id, target).await?;
    let ratio = ratio_pct.unwrap_or(50).clamp(10, 90) as u8;
    let mut client = dispatch_client(caller);
    let ack = if *policy == cwd::DirectoryPolicy::RuntimeDefault {
        api_pane_runtime_commands::client::split_pane(
            &mut client,
            session_id,
            target,
            pane_direction_name(direction).to_string(),
            ratio,
        )
        .await
        .map_err(|err| typed_service_error("pane-runtime-commands/split-pane", err))?
        .map_err(|err| format!("split-pane failed: {err:?}"))?
    } else {
        let target = target.ok_or_else(|| {
            "directory-aware split requires an explicit attachment-local target".to_string()
        })?;
        let options = cwd::resolve_split_options(caller, policy, session_id, Some(target)).await?;
        bmux_pane_runtime_plugin_api::pane_runtime_spawn_commands_v1::client::split_shell(
            &mut client,
            session_id,
            target,
            pane_direction_name(direction).to_string(),
            ratio,
            options,
        )
        .await
        .map_err(|err| typed_service_error("pane-runtime-spawn-commands-v1/split-shell", err))?
        .map_err(|err| format!("split-shell failed: {err:?}"))?
    };
    emit_pane_event(
        runtime_state,
        bmux_tabs_plugin_api::tabs_events::PaneEvent::Opened {
            pane_id: ack.pane_id,
            session_id: ack.session_id,
        },
    );
    Ok(ack)
}

async fn launch_pane(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    session: Option<&Selector>,
    target: Option<&Selector>,
    request: LaunchPaneRequest,
) -> Result<api_pane_runtime_commands::PaneAck, String> {
    let session_id = resolve_session_id(caller, session).await?;
    let target = resolve_target_pane_id(caller, session_id, target).await?;
    let mut client = dispatch_client(caller);
    let result = api_pane_runtime_commands::client::launch_pane(
        &mut client,
        session_id,
        target,
        pane_direction_name(request.direction).to_string(),
        50,
        request.name,
        request.program,
        request.args,
        request.cwd,
    )
    .await
    .map_err(|err| typed_service_error("pane-runtime-commands/launch-pane", err))?;
    let ack = result.map_err(|err| format!("launch-pane failed: {err:?}"))?;
    emit_pane_event(
        runtime_state,
        bmux_tabs_plugin_api::tabs_events::PaneEvent::Opened {
            pane_id: ack.pane_id,
            session_id: ack.session_id,
        },
    );
    Ok(ack)
}

async fn resize_pane(
    caller: &impl Host,
    session: Option<&Selector>,
    target: Option<&Selector>,
    direction: PaneResizeDirection,
    cells: u16,
) -> Result<api_pane_runtime_commands::SessionAck, String> {
    let session_id = resolve_session_id(caller, session).await?;
    let target = resolve_target_pane_id(caller, session_id, target).await?;
    let mut client = dispatch_client(caller);
    let result = api_pane_runtime_commands::client::resize_pane(
        &mut client,
        session_id,
        target,
        resize_direction_name(direction).to_string(),
        cells.max(1),
    )
    .await
    .map_err(|err| typed_service_error("pane-runtime-commands/resize-pane", err))?;
    result.map_err(|err| format!("resize-pane failed: {err:?}"))
}

async fn close_pane(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    session: Option<&Selector>,
    target: Option<&Selector>,
) -> Result<api_pane_runtime_commands::PaneAck, String> {
    let session_id = resolve_session_id(caller, session).await?;
    let target = resolve_target_pane_id(caller, session_id, target).await?;
    let mut client = dispatch_client(caller);
    let result = api_pane_runtime_commands::client::close_pane(&mut client, session_id, target)
        .await
        .map_err(|err| typed_service_error("pane-runtime-commands/close-pane", err))?;
    let ack = result.map_err(|err| format!("close-pane failed: {err:?}"))?;
    emit_pane_event(
        runtime_state,
        bmux_tabs_plugin_api::tabs_events::PaneEvent::Closed {
            pane_id: ack.pane_id,
        },
    );
    Ok(ack)
}

/// Kills whatever is running in the target pane and respawns a fresh
/// shell in the same layout slot. The pane-runtime primitive preserves
/// the pane id, name, and last-known cwd while dropping the recorded
/// active command, so the pane returns to a clean prompt without
/// disturbing the layout tree.
async fn restart_pane(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    session: Option<&Selector>,
    target: Option<&Selector>,
) -> Result<api_pane_runtime_commands::PaneAck, String> {
    let session_id = resolve_session_id(caller, session).await?;
    let target = resolve_target_pane_id(caller, session_id, target).await?;
    let mut client = dispatch_client(caller);
    let result = api_pane_runtime_commands::client::restart_pane(&mut client, session_id, target)
        .await
        .map_err(|err| typed_service_error("pane-runtime-commands/restart-pane", err))?;
    let ack = result.map_err(|err| format!("restart-pane failed: {err:?}"))?;
    // The tabs-plugin pane-event variant set has no dedicated
    // `restarted` case; a respawned pane is a lifecycle transition back
    // to running, which is exactly what `status-changed` models.
    emit_pane_event(
        runtime_state,
        bmux_tabs_plugin_api::tabs_events::PaneEvent::StatusChanged {
            pane_id: ack.pane_id,
        },
    );
    Ok(ack)
}

#[derive(Default)]
struct FloatingPaneCommandOptions {
    origin_x: Option<u16>,
    origin_y: Option<u16>,
    width: Option<u16>,
    height: Option<u16>,
    z_index: Option<i32>,
    layer: Option<String>,
    scope: Option<String>,
    program: Option<String>,
    args: Vec<String>,
}

impl FloatingPaneCommandOptions {
    fn overlay_cli_arguments(&mut self, arguments: &[String]) -> Result<(), String> {
        if let Some(value) = option_value(arguments, "x") {
            self.origin_x = Some(parse_u16_arg(&value, "x")?);
        }
        if let Some(value) = option_value(arguments, "y") {
            self.origin_y = Some(parse_u16_arg(&value, "y")?);
        }
        if let Some(value) = option_value(arguments, "w") {
            self.width = Some(parse_u16_arg(&value, "w")?);
        }
        if let Some(value) = option_value(arguments, "h") {
            self.height = Some(parse_u16_arg(&value, "h")?);
        }
        if let Some(value) = option_value(arguments, "z") {
            self.z_index = Some(parse_i32_arg(&value, "z")?);
        }
        if let Some(value) = option_value(arguments, "layer") {
            self.layer = Some(value);
        }
        if let Some(value) = option_value(arguments, "scope") {
            self.scope = Some(value);
        }
        if let Some(value) = option_value(arguments, "program") {
            self.program = Some(value);
        }
        Ok(())
    }
}

fn floating_pane_defaults(
    settings: Option<&bmux_toml::Value>,
) -> Result<FloatingPaneCommandOptions, String> {
    let Some(section) = floating_pane_defaults_section(settings) else {
        return Ok(FloatingPaneCommandOptions::default());
    };
    Ok(FloatingPaneCommandOptions {
        origin_x: toml_u16_field(section, "x")?,
        origin_y: toml_u16_field(section, "y")?,
        width: toml_u16_field(section, "w")?,
        height: toml_u16_field(section, "h")?,
        z_index: toml_i32_field(section, "z")?,
        layer: toml_string_field(section, "layer")?,
        scope: toml_string_field(section, "scope")?,
        program: toml_string_field(section, "program")?,
        args: toml_string_list_field(section, "args")?.unwrap_or_default(),
    })
}

fn floating_pane_defaults_section(
    settings: Option<&bmux_toml::Value>,
) -> Option<&bmux_toml::Value> {
    let settings = settings?;
    let floating = settings
        .get("floating_pane")
        .or_else(|| settings.get("floating-pane"))?;
    floating.get("defaults").or(Some(floating))
}

fn toml_u16_field(section: &bmux_toml::Value, key: &str) -> Result<Option<u16>, String> {
    let Some(value) = section.get(key) else {
        return Ok(None);
    };
    match value {
        bmux_toml::Value::Integer(raw) => u16::try_from(*raw)
            .map(Some)
            .map_err(|_| format!("invalid floating_pane.{key}: expected u16")),
        bmux_toml::Value::String(raw) => parse_u16_arg(raw, key).map(Some),
        _ => Err(format!("invalid floating_pane.{key}: expected integer")),
    }
}

fn toml_i32_field(section: &bmux_toml::Value, key: &str) -> Result<Option<i32>, String> {
    let Some(value) = section.get(key) else {
        return Ok(None);
    };
    match value {
        bmux_toml::Value::Integer(raw) => i32::try_from(*raw)
            .map(Some)
            .map_err(|_| format!("invalid floating_pane.{key}: expected i32")),
        bmux_toml::Value::String(raw) => parse_i32_arg(raw, key).map(Some),
        _ => Err(format!("invalid floating_pane.{key}: expected integer")),
    }
}

fn toml_string_field(section: &bmux_toml::Value, key: &str) -> Result<Option<String>, String> {
    let Some(value) = section.get(key) else {
        return Ok(None);
    };
    match value {
        bmux_toml::Value::String(raw) => Ok(Some(raw.clone())),
        _ => Err(format!("invalid floating_pane.{key}: expected string")),
    }
}

fn toml_string_list_field(
    section: &bmux_toml::Value,
    key: &str,
) -> Result<Option<Vec<String>>, String> {
    let Some(value) = section.get(key) else {
        return Ok(None);
    };
    match value {
        bmux_toml::Value::Array(values) => values
            .iter()
            .map(|value| match value {
                bmux_toml::Value::String(raw) => Ok(raw.clone()),
                _ => Err(format!(
                    "invalid floating_pane.{key}: expected string array"
                )),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        _ => Err(format!(
            "invalid floating_pane.{key}: expected string array"
        )),
    }
}

async fn create_floating_pane(
    caller: &impl Host,
    session: Option<&Selector>,
    target: Option<&Selector>,
    options: FloatingPaneCommandOptions,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let session_id = resolve_session_id(caller, session).await?;
    let target = resolve_target_pane_id(caller, session_id, target).await?;
    let context_id = current_context(caller)
        .await
        .ok()
        .flatten()
        .map(|context| context.id);
    let mut client = dispatch_client(caller);
    let result = api_pane_runtime_commands::client::create_floating_pane(
        &mut client,
        session_id,
        target,
        target,
        context_id,
        None,
        options.origin_x,
        options.origin_y,
        options.width,
        options.height,
        options.z_index,
        options.layer,
        options.scope,
        None,
        options.program,
        options.args,
        None,
    )
    .await
    .map_err(|err| typed_service_error("pane-runtime-commands/create-floating-pane", err))?;
    result.map_err(|err| format!("create-floating-pane failed: {err:?}"))
}

async fn create_floating_pane_command(
    caller: &impl Host,
    options: FloatingPaneCommandOptions,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    create_floating_pane(caller, None, None, options).await
}

async fn mutate_floating_pane(
    caller: &impl Host,
    session: Option<&Selector>,
    target: &Selector,
    command: &str,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let session_id = resolve_session_id(caller, session).await?;
    let pane_id = resolve_target_pane_id(caller, session_id, Some(target))
        .await?
        .ok_or_else(|| "floating pane target did not resolve".to_string())?;
    let mut client = dispatch_client(caller);
    let result = match command {
        "focus" => {
            api_pane_runtime_commands::client::focus_floating_pane(&mut client, session_id, pane_id)
                .await
        }
        "raise" => {
            api_pane_runtime_commands::client::raise_floating_pane(&mut client, session_id, pane_id)
                .await
        }
        "lower" => {
            api_pane_runtime_commands::client::lower_floating_pane(&mut client, session_id, pane_id)
                .await
        }
        "close" => {
            api_pane_runtime_commands::client::close_floating_pane(&mut client, session_id, pane_id)
                .await
        }
        other => return Err(format!("unknown floating pane command '{other}'")),
    }
    .map_err(|err| typed_service_error("pane-runtime-commands/floating-pane", err))?;
    result.map_err(|err| format!("{command}-floating-pane failed: {err:?}"))
}

async fn mutate_floating_pane_command(
    caller: &impl Host,
    command: &str,
    pane_id: Uuid,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    mutate_floating_pane(
        caller,
        None,
        &Selector {
            id: Some(pane_id),
            name: None,
            index: None,
        },
        command,
    )
    .await
}

async fn move_floating_pane(
    caller: &impl Host,
    session: Option<&Selector>,
    target: &Selector,
    origin_x: u16,
    origin_y: u16,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let session_id = resolve_session_id(caller, session).await?;
    let pane_id = resolve_target_pane_id(caller, session_id, Some(target))
        .await?
        .ok_or_else(|| "floating pane target did not resolve".to_string())?;
    let mut client = dispatch_client(caller);
    let result = api_pane_runtime_commands::client::move_floating_pane(
        &mut client,
        session_id,
        pane_id,
        origin_x,
        origin_y,
    )
    .await
    .map_err(|err| typed_service_error("pane-runtime-commands/move-floating-pane", err))?;
    result.map_err(|err| format!("move-floating-pane failed: {err:?}"))
}

async fn move_floating_pane_command(
    caller: &impl Host,
    pane_id: Uuid,
    origin_x: u16,
    origin_y: u16,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    move_floating_pane(
        caller,
        None,
        &Selector {
            id: Some(pane_id),
            name: None,
            index: None,
        },
        origin_x,
        origin_y,
    )
    .await
}

async fn resize_floating_pane(
    caller: &impl Host,
    session: Option<&Selector>,
    target: &Selector,
    width: u16,
    height: u16,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let session_id = resolve_session_id(caller, session).await?;
    let pane_id = resolve_target_pane_id(caller, session_id, Some(target))
        .await?
        .ok_or_else(|| "floating pane target did not resolve".to_string())?;
    let mut client = dispatch_client(caller);
    let result = api_pane_runtime_commands::client::resize_floating_pane(
        &mut client,
        session_id,
        pane_id,
        width,
        height,
    )
    .await
    .map_err(|err| typed_service_error("pane-runtime-commands/resize-floating-pane", err))?;
    result.map_err(|err| format!("resize-floating-pane failed: {err:?}"))
}

async fn resize_floating_pane_command(
    caller: &impl Host,
    pane_id: Uuid,
    width: u16,
    height: u16,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    resize_floating_pane(
        caller,
        None,
        &Selector {
            id: Some(pane_id),
            name: None,
            index: None,
        },
        width,
        height,
    )
    .await
}

const fn selector_by_id(id: Uuid) -> Selector {
    Selector {
        id: Some(id),
        name: None,
        index: None,
    }
}

async fn active_floating_pane(
    caller: &impl Host,
    session: Option<&Selector>,
) -> Result<(Selector, api_pane_runtime_state::FloatingPaneSummary), String> {
    let session_id = resolve_session_id(caller, session).await?;
    let mut panes = list_floating_panes(caller, Some(session_id)).await?;
    panes.sort_by_key(|(session_id, pane)| (*session_id, pane.z, pane.pane_id));
    let (session_id, pane) = panes
        .iter()
        .find(|(_, pane)| pane.cursor_owner)
        .or_else(|| panes.iter().find(|(_, pane)| pane.visible))
        .ok_or_else(|| "no floating panes found".to_string())?;
    Ok((selector_by_id(*session_id), pane.clone()))
}

async fn active_floating_pane_target(
    caller: &impl Host,
    session: Option<&Selector>,
) -> Result<(Selector, Selector), String> {
    let (session_id, pane) = active_floating_pane(caller, session).await?;
    Ok((session_id, selector_by_id(pane.pane_id)))
}

async fn next_floating_pane_target(
    caller: &impl Host,
    session: Option<&Selector>,
) -> Result<(Selector, Selector), String> {
    let session_id = resolve_session_id(caller, session).await?;
    let mut panes = list_floating_panes(caller, Some(session_id)).await?;
    panes.retain(|(_, pane)| pane.visible);
    panes.sort_by_key(|(session_id, pane)| (*session_id, pane.z, pane.pane_id));
    if panes.is_empty() {
        return Err("no floating panes found".to_string());
    }
    let current_index = panes
        .iter()
        .position(|(_, pane)| pane.cursor_owner)
        .unwrap_or_else(|| panes.len().saturating_sub(1));
    let (session_id, pane) = &panes[(current_index + 1) % panes.len()];
    Ok((
        Selector {
            id: Some(*session_id),
            name: None,
            index: None,
        },
        Selector {
            id: Some(pane.pane_id),
            name: None,
            index: None,
        },
    ))
}

async fn mutate_active_floating_pane(
    caller: &impl Host,
    session: Option<&Selector>,
    command: &str,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let (owner_session, target) = active_floating_pane_target(caller, session).await?;
    mutate_floating_pane(caller, Some(&owner_session), &target, command).await
}

async fn focus_next_floating_pane(
    caller: &impl Host,
    session: Option<&Selector>,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let (owner_session, target) = next_floating_pane_target(caller, session).await?;
    mutate_floating_pane(caller, Some(&owner_session), &target, "focus").await
}

async fn move_active_floating_pane(
    caller: &impl Host,
    session: Option<&Selector>,
    direction: FloatingPaneMoveDirection,
    cells: u16,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let (owner_session, pane) = active_floating_pane(caller, session).await?;
    let cells = cells.max(1);
    let (x, y) = match direction {
        FloatingPaneMoveDirection::Left => (pane.x.saturating_sub(cells), pane.y),
        FloatingPaneMoveDirection::Right => (pane.x.saturating_add(cells), pane.y),
        FloatingPaneMoveDirection::Up => (pane.x, pane.y.saturating_sub(cells)),
        FloatingPaneMoveDirection::Down => (pane.x, pane.y.saturating_add(cells)),
    };
    move_floating_pane(
        caller,
        Some(&owner_session),
        &selector_by_id(pane.pane_id),
        x,
        y,
    )
    .await
}

async fn resize_active_floating_pane(
    caller: &impl Host,
    session: Option<&Selector>,
    direction: PaneResizeDirection,
    cells: u16,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let (owner_session, pane) = active_floating_pane(caller, session).await?;
    let target = selector_by_id(pane.pane_id);
    let cells = cells.max(1);
    let (x, y, w, h) = floating_resize_geometry(&pane, direction, cells);
    if x != pane.x || y != pane.y {
        move_floating_pane(caller, Some(&owner_session), &target, x, y).await?;
    }
    resize_floating_pane(caller, Some(&owner_session), &target, w, h).await
}

fn floating_resize_geometry(
    pane: &api_pane_runtime_state::FloatingPaneSummary,
    direction: PaneResizeDirection,
    cells: u16,
) -> (u16, u16, u16, u16) {
    match direction {
        PaneResizeDirection::Increase => (
            pane.x,
            pane.y,
            pane.w.saturating_add(cells),
            pane.h.saturating_add(cells),
        ),
        PaneResizeDirection::Decrease => (
            pane.x,
            pane.y,
            pane.w.saturating_sub(cells).max(1),
            pane.h.saturating_sub(cells).max(1),
        ),
        PaneResizeDirection::Left => {
            let x = pane.x.saturating_sub(cells);
            let delta = pane.x.saturating_sub(x);
            (x, pane.y, pane.w.saturating_add(delta), pane.h)
        }
        PaneResizeDirection::Right => (pane.x, pane.y, pane.w.saturating_add(cells), pane.h),
        PaneResizeDirection::Up => {
            let y = pane.y.saturating_sub(cells);
            let delta = pane.y.saturating_sub(y);
            (pane.x, y, pane.w, pane.h.saturating_add(delta))
        }
        PaneResizeDirection::Down => (pane.x, pane.y, pane.w, pane.h.saturating_add(cells)),
    }
}

async fn set_floating_pane_z(
    caller: &impl Host,
    session: Option<&Selector>,
    target: &Selector,
    z: i32,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let session_id = resolve_session_id(caller, session).await?;
    let pane_id = resolve_target_pane_id(caller, session_id, Some(target))
        .await?
        .ok_or_else(|| "floating pane target did not resolve".to_string())?;
    let mut client = dispatch_client(caller);
    let result =
        api_pane_runtime_commands::client::set_floating_pane_z(&mut client, session_id, pane_id, z)
            .await
            .map_err(|err| typed_service_error("pane-runtime-commands/set-floating-pane-z", err))?;
    result.map_err(|err| format!("set-floating-pane-z failed: {err:?}"))
}

async fn set_floating_pane_z_command(
    caller: &impl Host,
    pane_id: Uuid,
    z: i32,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    set_floating_pane_z(
        caller,
        None,
        &Selector {
            id: Some(pane_id),
            name: None,
            index: None,
        },
        z,
    )
    .await
}

async fn set_floating_pane_layer(
    caller: &impl Host,
    session: Option<&Selector>,
    target: &Selector,
    layer: String,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let session_id = resolve_session_id(caller, session).await?;
    let pane_id = resolve_target_pane_id(caller, session_id, Some(target))
        .await?
        .ok_or_else(|| "floating pane target did not resolve".to_string())?;
    let mut client = dispatch_client(caller);
    let result = api_pane_runtime_commands::client::set_floating_pane_layer(
        &mut client,
        session_id,
        pane_id,
        layer,
    )
    .await
    .map_err(|err| typed_service_error("pane-runtime-commands/set-floating-pane-layer", err))?;
    result.map_err(|err| format!("set-floating-pane-layer failed: {err:?}"))
}

async fn set_floating_pane_layer_command(
    caller: &impl Host,
    pane_id: Uuid,
    layer: String,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    set_floating_pane_layer(
        caller,
        None,
        &Selector {
            id: Some(pane_id),
            name: None,
            index: None,
        },
        layer,
    )
    .await
}

async fn zoom_pane(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    session: Option<&Selector>,
) -> Result<PaneZoomAck, String> {
    let session_id = resolve_session_id(caller, session).await?;
    let mut client = dispatch_client(caller);
    let result = api_pane_runtime_commands::client::zoom_pane(&mut client, session_id)
        .await
        .map_err(|err| typed_service_error("pane-runtime-commands/zoom-pane", err))?;
    let ack = result.map_err(|err| format!("zoom-pane failed: {err:?}"))?;
    emit_pane_event(
        runtime_state,
        bmux_tabs_plugin_api::tabs_events::PaneEvent::Zoomed {
            pane_id: ack.pane_id,
        },
    );
    Ok(PaneZoomAck {
        pane_id: ack.pane_id,
        zoomed: zoomed_pane_id_for_session(runtime_state, session_id).is_some(),
    })
}

const fn pane_direction_name(direction: PaneDirection) -> &'static str {
    match direction {
        PaneDirection::Horizontal | PaneDirection::Left | PaneDirection::Right => "horizontal",
        PaneDirection::Vertical | PaneDirection::Up | PaneDirection::Down => "vertical",
    }
}

const fn focus_direction_name(direction: PaneDirection) -> Option<&'static str> {
    match direction {
        PaneDirection::Horizontal | PaneDirection::Vertical => None,
        PaneDirection::Left => Some("left"),
        PaneDirection::Right => Some("right"),
        PaneDirection::Up => Some("up"),
        PaneDirection::Down => Some("down"),
    }
}

const fn resize_direction_name(direction: PaneResizeDirection) -> &'static str {
    match direction {
        PaneResizeDirection::Increase => "increase",
        PaneResizeDirection::Decrease => "decrease",
        PaneResizeDirection::Left => "left",
        PaneResizeDirection::Right => "right",
        PaneResizeDirection::Up => "up",
        PaneResizeDirection::Down => "down",
    }
}

fn emit_attach_phase_timing(payload: &serde_json::Value) {
    emit_phase_timing(PhaseChannel::Attach, payload);
}

fn emit_pane_event(
    runtime_state: &TabRuntimeStateHandle,
    event: bmux_tabs_plugin_api::tabs_events::PaneEvent,
) {
    if let Some(events) = tab_events(runtime_state) {
        let _ = events.emit(&bmux_tabs_plugin_api::tabs_events::EVENT_KIND, event);
    }
}

#[derive(Debug, Default)]
struct TabRuntimeState {
    #[cfg(test)]
    tab_order_ids: Option<Vec<Uuid>>,
    #[cfg(test)]
    tab_order_dirty: bool,
    known_contexts: BTreeMap<Uuid, Option<String>>,
    /// The bus this activation received. `None` (a host that supplied no
    /// bus) drops tab events and snapshots; there is no process-wide bus.
    events: Option<Arc<bmux_plugin::EventBus>>,
    /// This activation's host ports and snapshot-change report; empty before
    /// activation.
    states: Arc<TabsHost>,
}

type TabRuntimeStateHandle = Arc<Mutex<TabRuntimeState>>;

fn tab_states(runtime_state: &TabRuntimeStateHandle) -> Arc<TabsHost> {
    runtime_state.lock().map_or_else(
        |_| Arc::new(TabsHost::default()),
        |state| Arc::clone(&state.states),
    )
}

fn tab_events(runtime_state: &TabRuntimeStateHandle) -> Option<Arc<bmux_plugin::EventBus>> {
    runtime_state
        .lock()
        .ok()
        .and_then(|state| state.events.clone())
}

type AttachmentsHandle = Arc<personal_views::attachments::Attachments>;

#[derive(Default)]
pub struct TabsPlugin {
    runtime_state: TabRuntimeStateHandle,
    /// Per-attachment personal view bindings; transient, never stored.
    attachments: AttachmentsHandle,
    /// The live activation's status board, for its last attention write at
    /// deactivation (the observer's task scope is closed by then).
    status_board: Arc<Mutex<Option<StatusBoardHandle>>>,
    /// The activation's `bmux.tabs` settings, read by providers.
    settings: Arc<switchy_thread::sync::RwLock<Option<bmux_toml::Value>>>,
    /// Wakes the catalog observer to complete pending placements (after an
    /// arrangement snapshot was restored).
    recovery: Arc<switchy_async::sync::Notify>,
    /// The frontend activation's prompt and action ports (an attachment's
    /// kept instance, which runs `rename-tab`).
    frontend: bmux_plugin::activation_ports::ActivationPorts,
    /// The arrangement and personal view snapshot participants.
    snapshot: Arc<bmux_snapshot_runtime::OwnParticipants>,
    /// The bell watch of the attachment that keeps this activation.
    bells: bmux_attach_input_protocol::kept::KeptSlot<BellAlerts>,
}

impl bmux_attach_input_protocol::kept::PresentationContributor for TabsPlugin {
    fn kept_presentation(&self) -> Option<Arc<bmux_attach_input_protocol::kept::KeptPresentation>> {
        self.bells.presentation()
    }
}

type StatusBoardHandle = Arc<Mutex<status::StatusBoard>>;

/// What one activation reaches of its host: the report of saved-state
/// changes to the snapshot plugin, the host's recipient-scoped wire sink, the
/// principals it bound to clients (each absent when not offered), and
/// per-activation write-through caches for arrangements and personal views.
#[derive(Default)]
pub(crate) struct TabsHost {
    changes: Option<bmux_plugin::coalesced_report::CoalescedReport>,
    sink: Option<Arc<dyn bmux_plugin_sdk::WireEventSink>>,
    principals: Option<bmux_plugin::connection_principals::PrincipalPort>,
    pub(crate) arrangement_cache: arrangements::ArrangementCache,
    pub(crate) personal_views_cache: personal_views::PersonalViewsCache,
    /// This instance's installation root, which its transactions lock; `None`
    /// until activation (and in unit tests, which use in-memory storage).
    pub(crate) durable_root: Option<std::path::PathBuf>,
    pub(crate) transactions: durable_storage::Transactions,
}

impl std::fmt::Debug for TabsHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TabsHost")
            .field("reports_changes", &self.changes.is_some())
            .field("sink", &self.sink.is_some())
            .field("principals", &self.principals.is_some())
            .finish_non_exhaustive()
    }
}

impl TabsHost {
    /// Report that saved tab state changed, if this activation reports any.
    pub(crate) fn signal_snapshot_change(&self) {
        if let Some(changes) = &self.changes {
            changes.signal();
        }
    }
}

/// A report of saved-state changes to the snapshot plugin through `host`.
fn snapshot_changes(
    host: bmux_plugin_sdk::PluginHostServices,
) -> bmux_plugin::coalesced_report::CoalescedReport {
    bmux_snapshot_runtime::changes_report!("tabs-snapshot-changes", host)
}

impl Plugin for TabsPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn declaration::provides::tabs_catalog_v1::v1::TabsCatalogV1>()
            .provide::<dyn declaration::provides::tabs_state::v1::TabsState>()
            .provide::<dyn declaration::provides::tabs_commands::v1::TabsCommands>()
            .provide::<dyn declaration::provides::tabs_placement_v1::v1::TabsPlacementV1>()
            .provide::<dyn declaration::provides::tabs_personal_views::v1::TabsPersonalViews>()
            .provide::<dyn declaration::provides::tabs_personal_commands::v1::TabsPersonalCommands>()
            .provide::<dyn declaration::provides::tabs_personal_attachment::v1::TabsPersonalAttachment>()
            .provide::<dyn declaration::provides::tabs_personal_actions::v1::TabsPersonalActions>()
            .provide::<dyn declaration::provides::tabs_personal_labels::v1::TabsPersonalLabels>()
            .provide::<dyn declaration::provides::tabs_session_commands::v1::TabsSessionCommands>()
            .provide::<dyn declaration::provides::tabs_client_commands::v1::TabsClientCommands>()
            .commands::<dyn declaration::Commands>()
            // `git status` and `hostname`, for each tab's status.
            .host_io(HostIo::Process)
            // The snapshot plugin saves and restores the shared arrangement
            // and the personal views through its participant point, in
            // either packaging mode.
            .extend::<participant::Point>()
            // Each attachment keeps an instance that rings its terminal for
            // pane bells.
            .extend::<bmux_attach_input_protocol::extension_points::presentation_v1::Point>();
    }

    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        // The instance an attachment keeps (its frontend component, or the
        // backend when tabs is packaged as a backend-only dynamic library)
        // is the one handed the attachment's prompt and action ports. It only
        // opens prompts for commands whose work outlives them (`rename-tab`);
        // the server's backend owns tabs.
        match self.frontend.activate(cx.lifecycle()) {
            Ok(()) => return self.keep_bells(cx),
            Err(error) if cx.lifecycle().scope.role == ComponentRole::Frontend => {
                return Err(error);
            }
            Err(_) => {}
        }
        let settings = cx.settings().cloned();
        cwd::CwdSettings::parse(settings.as_ref()).map_err(author::Error::invalid_arguments)?;
        attention::FailedClears::parse(settings.as_ref())
            .map_err(author::Error::invalid_arguments)?;
        let native = cx.native_with_capabilities();
        let data_dir = native.connection.data_dir.clone();
        let durable_root =
            durable_storage::activation_root(&data_dir).map_err(author::Error::failed)?;
        let host = cx.host()?;
        // The activation's bus: in-process, or the host's over plug-rt as a
        // dynamic library; both serve the typed channels below.
        let events = bmux_plugin::activation_event_bus(&native);
        // Tell the snapshot plugin when saved tab state changes, in either
        // packaging mode, and reach the host's ports.
        let states = Arc::new(TabsHost {
            changes: Some(snapshot_changes(host.clone())),
            sink: bmux_plugin::wire_events::WireEventPort::for_activation(&native.capabilities)
                .map(bmux_plugin::wire_events::WireEventPort::into_sink),
            principals: bmux_plugin::connection_principals::PrincipalPort::for_activation(
                &native.capabilities,
            ),
            durable_root,
            ..TabsHost::default()
        });
        {
            let mut runtime_state = self
                .runtime_state
                .lock()
                .map_err(|_| author::Error::failed("tab runtime state poisoned"))?;
            runtime_state.events.clone_from(&events);
            runtime_state.states = Arc::clone(&states);
        }
        self.settings
            .write()
            .map_err(|_| author::Error::failed("tabs settings lock poisoned"))?
            .clone_from(&settings);
        // Storage migration and the arrangement authority switch are
        // synchronous filesystem and storage work.
        let (activation_host, activation_states, recovery, snapshot) = (
            host.clone(),
            Arc::clone(&states),
            Arc::clone(&self.recovery),
            Arc::clone(&self.snapshot),
        );
        author::blocking("bmux.tabs.activate", move || {
            {
                let _migration = activation_states
                    .transactions
                    .order
                    .lock_blocking(activation_states.durable_root.as_deref())?;
                storage_migration::migrate(std::path::Path::new(&data_dir))?;
            }
            let arrangement = arrangements::activate(
                activation_host.clone(),
                &data_dir,
                Arc::clone(&activation_states),
                recovery,
            )?;
            snapshot
                .install(arrangement)
                .map_err(|error| error.message)?;
            snapshot
                .install(personal_views::participant(
                    activation_host,
                    activation_states,
                ))
                .map_err(|error| error.message)
        })
        .await?
        .map_err(author::Error::failed)?;
        if let Some(events) = &events {
            register_channels(events);
        } else {
            // Without an in-process bus (a dynamic artifact) the services and
            // commands work, but the tab list, status and bell snapshots and
            // pane events are not published, and catalog changes made
            // elsewhere are not observed.
            switchy_log::warn!(
                "bmux.tabs activated without an in-process event bus; tab snapshots, pane events \
                 and catalog observation are disabled"
            );
        }
        let shared = TabsSharedState {
            caller: host,
            settings,
            runtime_state: self.runtime_state.clone(),
            attachments: self.attachments.clone(),
        };
        let board = StatusBoardHandle::default();
        *self
            .status_board
            .lock()
            .map_err(|_| author::Error::failed("tabs status board lock poisoned"))? =
            Some(Arc::clone(&board));
        let Some(tasks) = cx.tasks() else {
            return Ok(());
        };
        spawn_status_observer(tasks, shared.clone(), board)?;
        spawn_attachment_refresher(tasks, shared.clone())?;
        spawn_catalog_observer(tasks, shared, Arc::clone(&self.recovery))
    }

    /// Write the attention changes the status observer has not written yet:
    /// it writes at most once per save interval, and by now teardown has
    /// stopped it and closed its task scope.
    async fn deactivate(&self, cx: &mut Deactivation) -> author::Result<()> {
        self.bells.clear();
        let kept = self.frontend.ports().is_ok();
        // The host aborted this activation's prompt tasks before this hook.
        self.frontend.close(cx.lifecycle())?;
        self.frontend.drained(cx.lifecycle())?;
        if kept {
            return Ok(());
        }
        match cx.native().host_service_port.clone() {
            Some(host) => self.flush_attention(&host).await,
            None => Ok(()),
        }
    }
}

/// Register the activation's typed event channels: pane events and the
/// retained tab list, status and bell snapshots. Subscribers (decoration, the
/// attach tab bar and sidebar) wait on them without racing the first publish;
/// the snapshots start empty until the catalog observer publishes.
fn register_channels(events: &bmux_plugin::EventBus) {
    events.register_channel::<bmux_tabs_plugin_api::tabs_events::PaneEvent>(
        bmux_tabs_plugin_api::tabs_events::EVENT_KIND,
    );
    events.register_state_channel::<bmux_tabs_plugin_api::tabs_list::TabListSnapshot>(
        bmux_tabs_plugin_api::tabs_list::STATE_KIND,
        bmux_tabs_plugin_api::tabs_list::TabListSnapshot {
            tabs: Vec::new(),
            revision: 0,
        },
    );
    events.register_state_channel::<bmux_tabs_plugin_api::tabs_status::TabStatusSnapshot>(
        bmux_tabs_plugin_api::tabs_status::STATE_KIND,
        bmux_tabs_plugin_api::tabs_status::TabStatusSnapshot {
            tabs: Vec::new(),
            now_ms: status::now_ms(),
            revision: 0,
        },
    );
    events.register_state_channel::<bmux_tabs_plugin_api::tabs_bells::TabBellsSnapshot>(
        bmux_tabs_plugin_api::tabs_bells::STATE_KIND,
        bmux_tabs_plugin_api::tabs_bells::TabBellsSnapshot {
            tabs: Vec::new(),
            revision: 0,
        },
    );
    events.register_state_channel::<tabs_notifications_v1::TabNotificationsSnapshot>(
        tabs_notifications_v1::STATE_KIND,
        tabs_notifications_v1::TabNotificationsSnapshot {
            tabs: Vec::new(),
            revision: 0,
        },
    );
}

/// The attachment environment of one operation: its host, the activation's
/// tabs host (attachment state and the recipient-scoped sink) and the
/// selection authority.
struct AttachmentScope<H> {
    caller: H,
    states: Arc<TabsHost>,
    host: ServiceAttachmentHost<H>,
    selection: ContextsClientSelection<H>,
    sink: Option<Arc<dyn bmux_plugin_sdk::WireEventSink>>,
}

impl<H: Host> AttachmentScope<H> {
    fn new(caller: &H, states: Arc<TabsHost>) -> Self {
        Self {
            caller: caller.clone(),
            host: ServiceAttachmentHost {
                caller: caller.clone(),
                principals: states.principals.clone(),
            },
            sink: states.sink.clone(),
            selection: ContextsClientSelection(caller.clone()),
            states,
        }
    }

    fn env(&self) -> personal_views::attachments::Env<'_, H> {
        personal_views::attachments::Env {
            caller: &self.caller,
            states: Some(Arc::clone(&self.states)),
            host: &self.host,
            selection: &self.selection,
            sink: self.sink.as_deref(),
            now_ms: status::now_ms(),
        }
    }
}

impl TabsPlugin {
    /// Ring the terminal of the attachment that keeps this activation (when
    /// one does) for pane bells and notifications.
    fn keep_bells(&self, cx: &Activation) -> author::Result<()> {
        let Some(presentation) = bmux_attach_input_protocol::kept::KeptPresentation::for_activation(
            cx.plugin_id(),
            cx.capabilities(),
        ) else {
            return Ok(());
        };
        let bells =
            BellAlerts::install(&presentation, &cx.host()?).map_err(author::Error::failed)?;
        self.bells.set(presentation, bells);
        Ok(())
    }
    /// Write the live activation's pending attention changes now.
    async fn flush_attention(&self, host: &impl Host) -> author::Result<()> {
        let board = self
            .status_board
            .lock()
            .map_err(|_| author::Error::failed("tabs status board lock poisoned"))?
            .take();
        if let Some(board) = board {
            save_attention_if_due(host, &board, status::now_ms(), true).await;
        }
        Ok(())
    }

    fn settings(&self) -> Option<bmux_toml::Value> {
        self.settings
            .read()
            .ok()
            .and_then(|settings| settings.clone())
    }

    fn attachment_scope<H: Host>(&self, caller: &H) -> AttachmentScope<H> {
        AttachmentScope::new(caller, tab_states(&self.runtime_state))
    }

    /// One `tabs-personal-commands/v1` operation for the invoking client.
    async fn personal_command(
        &self,
        caller: &impl Host,
        mutation_id: Uuid,
        command: personal_views::Command,
    ) -> Result<
        bmux_tabs_plugin_api::tabs_personal_commands::PersonalAck,
        bmux_tabs_plugin_api::tabs_personal_views::PersonalViewError,
    > {
        let result = personal_views::apply_for_caller(
            caller,
            tab_states(&self.runtime_state),
            mutation_id,
            command,
        )
        .await;
        if result.is_ok() {
            // Republish to every attachment bound to the edited view.
            self.attachments.schedule();
        }
        result
    }

    /// The caller's personal navigation ([`PersonalNavigation`]).
    const fn personal_navigation(&self, client: Option<Uuid>) -> PersonalNavigation<'_> {
        PersonalNavigation::Attachments {
            plugin: self,
            client,
        }
    }

    /// One `tabs-personal-actions/v1` edit of the invoking attachment's bound
    /// view. Removing the attachment's selected tab selects its neighbour
    /// through the ordinary tab switch; opening a tab activates it through the
    /// workspaces authority, crossing workspaces.
    async fn personal_action(
        &self,
        caller: &impl Host,
        client: Option<Uuid>,
        context_id: Uuid,
        action: PersonalAction,
    ) -> Result<
        bmux_tabs_plugin_api::tabs_personal_commands::PersonalAck,
        personal_attachment::PersonalAttachmentError,
    > {
        use personal_views::attachments::ViewEdit;
        let edit = match action {
            PersonalAction::Add | PersonalAction::Open => ViewEdit::Add,
            PersonalAction::Remove => ViewEdit::Remove,
            PersonalAction::Move { before } => ViewEdit::Move { before },
        };
        let scope = self.attachment_scope(caller);
        let ack = self
            .attachments
            .edit_view(&scope.env(), client, context_id, edit, |neighbour| {
                self.switch_for(caller, neighbour)
            })
            .await?;
        if action == PersonalAction::Open {
            activate_tab_anywhere(caller, context_id)
                .await
                .map_err(
                    |reason| personal_attachment::PersonalAttachmentError::Unavailable { reason },
                )?;
            self.attachments.schedule();
        }
        Ok(ack)
    }

    /// The ordinary tab switch to `context_id` for the invoking client. The
    /// contexts plugin records the visit that previous-tab navigation reads.
    async fn switch_for(&self, caller: &impl Host, context_id: Uuid) -> Result<(), String> {
        switch_tab(
            caller,
            &self.runtime_state,
            context_selector_by_id(context_id),
        )
        .await
        .map(|_| ())
    }

    /// Undo the invoking attachment's last removal from its view, selecting
    /// the tab again when it was the attachment's selected tab.
    async fn undo_removal(
        &self,
        caller: &impl Host,
        client: Option<Uuid>,
    ) -> Result<personal_views::attachments::Removal, personal_attachment::PersonalAttachmentError>
    {
        let scope = self.attachment_scope(caller);
        let (removal, _) = self.attachments.undo_removal(&scope.env(), client).await?;
        if removal.was_selected {
            activate_tab_anywhere(caller, removal.context_id)
                .await
                .map_err(
                    |reason| personal_attachment::PersonalAttachmentError::Unavailable { reason },
                )?;
            self.attachments.schedule();
        }
        Ok(removal)
    }

    /// Serve one service invocation through the generated dispatchers, the
    /// way the host serves an activated instance. Onward calls use the
    /// context's host services; the caller's client is the context's.
    #[cfg(test)]
    async fn serve(&self, context: NativeServiceContext) -> ServiceResponse {
        use declaration::provides::{
            tabs_catalog_v1, tabs_commands as commands, tabs_personal_actions,
            tabs_personal_attachment, tabs_personal_commands, tabs_personal_labels,
            tabs_personal_views as views, tabs_placement_v1, tabs_state as state,
        };
        let call = author::Call::from_service(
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
            id if id == tabs_catalog_v1::INTERFACE_ID.as_str() => {
                tabs_catalog_v1::v1::dispatch(self, call, context).await
            }
            id if id == state::INTERFACE_ID.as_str() => {
                state::v1::dispatch(self, call, context).await
            }
            id if id == commands::INTERFACE_ID.as_str() => {
                commands::v1::dispatch(self, call, context).await
            }
            id if id == tabs_placement_v1::INTERFACE_ID.as_str() => {
                tabs_placement_v1::v1::dispatch(self, call, context).await
            }
            id if id == views::INTERFACE_ID.as_str() => {
                views::v1::dispatch(self, call, context).await
            }
            id if id == tabs_personal_commands::INTERFACE_ID.as_str() => {
                tabs_personal_commands::v1::dispatch(self, call, context).await
            }
            id if id == tabs_personal_attachment::INTERFACE_ID.as_str() => {
                tabs_personal_attachment::v1::dispatch(self, call, context).await
            }
            id if id == tabs_personal_actions::INTERFACE_ID.as_str() => {
                tabs_personal_actions::v1::dispatch(self, call, context).await
            }
            id if id == tabs_personal_labels::INTERFACE_ID.as_str() => {
                tabs_personal_labels::v1::dispatch(self, call, context).await
            }
            other => {
                return ServiceResponse::error(
                    "unsupported_service_interface",
                    format!("interface '{other}' is not served by bmux.tabs"),
                );
            }
        };
        served.unwrap_or_else(|error| author::error_response(&error))
    }

    /// Use these settings, as activation would.
    #[cfg(test)]
    fn with_settings(self, settings: Option<bmux_toml::Value>) -> Self {
        if let Ok(mut slot) = self.settings.write() {
            *slot = settings;
        }
        self
    }
}

/// Where navigation finds the caller's personal tab order: given the active
/// workspace, the context ids of the caller's view arrangement of it in view
/// order, or `None` when personal order does not apply to this caller.
enum PersonalNavigation<'a> {
    /// The caller's personal view, through its attachment binding.
    Attachments {
        plugin: &'a TabsPlugin,
        client: Option<Uuid>,
    },
    /// A fixed answer for every workspace.
    #[cfg(test)]
    Fixed(Result<Option<Vec<Uuid>>, String>),
}

impl PersonalNavigation<'_> {
    /// The caller's personal navigation order in `workspace`
    /// ([`personal_views::attachments::Attachments::navigation_order`]).
    async fn order(
        &self,
        caller: &impl Host,
        workspace: Uuid,
    ) -> Result<Option<Vec<Uuid>>, String> {
        match self {
            Self::Attachments { plugin, client } => {
                let scope = plugin.attachment_scope(caller);
                plugin
                    .attachments
                    .navigation_order(&scope.env(), *client, workspace)
                    .await
                    .map_err(|error| format!("personal tab view unavailable: {error:?}"))
            }
            #[cfg(test)]
            Self::Fixed(order) => order.clone(),
        }
    }
}

/// Follow the contexts and workspaces catalogs and keep the shared tab order
/// and the tab list current; complete pending placements on startup, after an
/// arrangement snapshot restore, or whenever pending placements exist.
///
/// Its first step publishes the activation's tab list from storage, so
/// attach clients see the persisted order without waiting for a mutation.
fn spawn_catalog_observer(
    tasks: &bmux_plugin_sdk::HostAsyncHandle,
    shared: TabsSharedState,
    recovery: Arc<switchy_async::sync::Notify>,
) -> author::Result<()> {
    tasks
        .spawn_background("tabs-catalog-observer", move |mut cancellation| async move {
            initial_publish(&shared).await;
            let bus = tab_events(&shared.runtime_state);
            let mut contexts = None;
            let mut workspaces = None;
            loop {
                use bmux_contexts_plugin_api::contexts_events::{self, ContextEvent};
                use bmux_workspaces_plugin_api::workspaces_events::{self, WorkspaceEvent};
                let contexts_kind = contexts_events::EVENT_KIND;
                let workspaces_kind = workspaces_events::EVENT_KIND;
                let first = switchy_async::select! {
                    () = cancellation.cancelled() => return Ok(()),
                    () = recovery.notified() => CatalogStep::Recover,
                    ready = subscribe_catalog::<ContextEvent>(bus.as_deref(), &contexts_kind), if contexts.is_none() => {
                        contexts = Some(match ready {
                            Ok(receiver) => receiver,
                            // Deactivation closes the activation's bus view;
                            // that can win the race with cancellation.
                            Err(bmux_plugin::EventBusError::Closed) => return Ok(()),
                            Err(error) => return Err(error.to_string()),
                        });
                        // Nothing told of changes made before this.
                        CatalogStep::Publish
                    }
                    ready = subscribe_catalog::<WorkspaceEvent>(bus.as_deref(), &workspaces_kind), if workspaces.is_none() => {
                        workspaces = Some(match ready {
                            Ok(receiver) => receiver,
                            // Deactivation closes the activation's bus view;
                            // that can win the race with cancellation.
                            Err(bmux_plugin::EventBusError::Closed) => return Ok(()),
                            Err(error) => return Err(error.to_string()),
                        });
                        // Nothing told of changes made before this.
                        CatalogStep::Publish
                    }
                    event = receive_catalog_event(&mut contexts) => {
                        match event {
                            Ok(event) => CatalogStep::Context(event),
                            Err(switchy_async::sync::broadcast::error::RecvError::Lagged(_)) => CatalogStep::Publish,
                            Err(switchy_async::sync::broadcast::error::RecvError::Closed) => { contexts = None; continue; }
                        }
                    }
                    event = receive_catalog_event(&mut workspaces) => {
                        match event {
                            Ok(event) => workspace_event_step(&event),
                            Err(switchy_async::sync::broadcast::error::RecvError::Lagged(_)) => CatalogStep::Publish,
                            Err(switchy_async::sync::broadcast::error::RecvError::Closed) => { workspaces = None; continue; }
                        }
                    }
                };
                // Drain any immediately queued burst events from both channels
                // so a single tab switch (`ContextEvent::Selected` +
                // `SessionActiveContextChanged` + `WorkspaceEvent::Selected`)
                // publishes at most once and schedules attachment refreshes
                // at most once.
                let batch = drain_catalog_batch(first, &mut contexts, &mut workspaces);
                apply_catalog_batch(&shared, &batch).await;
            }
        })
        .map_err(author::Error::failed)
}

/// What the catalog observer does next.
enum CatalogStep {
    Context(Arc<bmux_contexts_plugin_api::contexts_events::ContextEvent>),
    /// A workspace catalog mutation occurred, or events were missed.
    Publish,
    /// A client switched workspaces without changing the shared catalog.
    AttachmentsOnly,
    /// An arrangement snapshot was restored.
    Recover,
}

const fn workspace_event_step(
    event: &bmux_workspaces_plugin_api::workspaces_events::WorkspaceEvent,
) -> CatalogStep {
    use bmux_workspaces_plugin_api::workspaces_events::WorkspaceEvent;
    match event {
        // Workspace selection is per client and never changes the shared
        // unmarked tab list snapshot; only personal attachment projections
        // may care.
        WorkspaceEvent::Selected { .. } => CatalogStep::AttachmentsOnly,
        WorkspaceEvent::Created { .. }
        | WorkspaceEvent::Renamed { .. }
        | WorkspaceEvent::Removed { .. } => CatalogStep::Publish,
    }
}

/// Maximum queued events drained per channel in one observer turn.
const MAX_CATALOG_BURST_DRAIN: usize = 256;

fn drain_catalog_batch(
    first: CatalogStep,
    contexts: &mut Option<
        switchy_async::sync::broadcast::Receiver<
            Arc<bmux_contexts_plugin_api::contexts_events::ContextEvent>,
        >,
    >,
    workspaces: &mut Option<
        switchy_async::sync::broadcast::Receiver<
            Arc<bmux_workspaces_plugin_api::workspaces_events::WorkspaceEvent>,
        >,
    >,
) -> Vec<CatalogStep> {
    use switchy_async::sync::broadcast::error::TryRecvError;

    let mut steps = vec![first];
    for _ in 0..MAX_CATALOG_BURST_DRAIN {
        let mut progressed = false;
        if let Some(rx) = contexts.as_mut() {
            match rx.try_recv() {
                Ok(event) => {
                    steps.push(CatalogStep::Context(event));
                    progressed = true;
                }
                Err(TryRecvError::Lagged(_)) => {
                    steps.push(CatalogStep::Publish);
                    progressed = true;
                }
                Err(TryRecvError::Closed) => *contexts = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = workspaces.as_mut() {
            match rx.try_recv() {
                Ok(event) => {
                    steps.push(workspace_event_step(&event));
                    progressed = true;
                }
                Err(TryRecvError::Lagged(_)) => {
                    steps.push(CatalogStep::Publish);
                    progressed = true;
                }
                Err(TryRecvError::Closed) => *workspaces = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if !progressed {
            break;
        }
    }
    steps
}

async fn apply_catalog_batch(shared: &TabsSharedState, steps: &[CatalogStep]) {
    let caller = &shared.caller;
    let states = tab_states(&shared.runtime_state);
    let force_recover = steps
        .iter()
        .any(|step| matches!(step, CatalogStep::Recover));
    // Only invoke placement recovery when a snapshot restore requested it or
    // the cache has pending transfers (or is still cold). On steady-state tab
    // switches with no pending transfers this avoids OS file locks, disk reads
    // and `list-contexts` IPC entirely.
    if (force_recover || states.arrangement_cache.has_pending() != Some(false))
        && let Err(error) = recover_tab_placements(&states, caller).await
    {
        log_tab_rename_error(caller, format!("tab placement recovery required: {error}")).await;
    }

    let mut should_publish = false;
    for step in steps {
        match step {
            CatalogStep::Context(event) => {
                if handle_context_event_mutation(shared, event).await {
                    should_publish = true;
                }
            }
            CatalogStep::Publish | CatalogStep::Recover => {
                should_publish = true;
            }
            CatalogStep::AttachmentsOnly => {}
        }
    }
    if should_publish {
        rehome_tabs(caller, &shared.runtime_state).await;
        publish_tab_list_snapshot(caller, &shared.runtime_state).await;
    }
    // Tab create/rename/close, selection and workspace changes can change
    // attachments' projections; schedule once per coalesced batch.
    shared.attachments.schedule();
}

/// Subscribe to a catalog channel once it is registered; pending forever
/// without a bus.
async fn subscribe_catalog<E: bmux_plugin_sdk::EventPayload>(
    bus: Option<&bmux_plugin::EventBus>,
    kind: &PluginEventKind,
) -> Result<switchy_async::sync::broadcast::Receiver<Arc<E>>, bmux_plugin::EventBusError> {
    match bus {
        Some(bus) => bus.subscribe_when_registered::<E>(kind).await,
        None => std::future::pending().await,
    }
}

/// The activation's first publication: retire the old global marker, recover
/// any interrupted tab placements from a previous run, place tabs whose
/// workspace is gone, and publish the tab list from the persisted order.
async fn initial_publish(shared: &TabsSharedState) {
    let caller = &shared.caller;
    if let Err(error) = retire_global_active_marker(caller).await {
        // Stale marker data is inert; retry on the next activation.
        log_tab_rename_error(
            caller,
            format!("retiring the global active-tab marker failed: {error}"),
        )
        .await;
    }
    if let Err(error) = recover_tab_placements(&tab_states(&shared.runtime_state), caller).await {
        log_tab_rename_error(caller, format!("tab placement recovery required: {error}")).await;
    }
    rehome_tabs(caller, &shared.runtime_state).await;
    publish_tab_list_snapshot(caller, &shared.runtime_state).await;
}

async fn receive_catalog_event<E: Send + Sync>(
    receiver: &mut Option<switchy_async::sync::broadcast::Receiver<Arc<E>>>,
) -> Result<Arc<E>, switchy_async::sync::broadcast::error::RecvError> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

/// Apply the state mutation of one `ContextEvent` and return whether the
/// shared `tabs-list` snapshot should be republished for this event.
async fn handle_context_event_mutation(
    shared: &TabsSharedState,
    event: &bmux_contexts_plugin_api::contexts_events::ContextEvent,
) -> bool {
    use bmux_contexts_plugin_api::contexts_events::ContextEvent;

    let caller = &shared.caller;
    match event {
        ContextEvent::Created { context_id, name } => {
            cache_known_context(&shared.runtime_state, *context_id, name.clone());
            let workspace_id = list_contexts(caller)
                .await
                .ok()
                .and_then(|contexts| {
                    contexts
                        .into_iter()
                        .find(|context| context.id == *context_id)
                })
                .map_or_else(Uuid::nil, |context| context_workspace_id(&context));
            if let Some(open) = OpenWorkspaces::list(caller).await
                && !open.ids.contains(&workspace_id)
            {
                rehome_tab(caller, &shared.runtime_state, *context_id, open.home).await;
                return false;
            }
            let _ = append_context_to_workspace_order(
                &tab_states(&shared.runtime_state),
                caller,
                workspace_id,
                *context_id,
            )
            .await;
            false
        }
        ContextEvent::Closed { context_id } => {
            remove_known_context(&shared.runtime_state, *context_id);
            let _ = remove_context_from_all_workspace_orders(
                &tab_states(&shared.runtime_state),
                caller,
                *context_id,
            )
            .await;
            // Attachments that showed the deleted tab move to their own
            // view's neighbour (or to no selection) before it is pruned.
            let scope = AttachmentScope::new(caller, tab_states(&shared.runtime_state));
            for failure in shared
                .attachments
                .reconcile_deleted(&scope.env(), *context_id)
                .await
            {
                switchy_log::warn!(%failure, "reconciling attachments after a tab closed");
            }
            // Confirmed deletion prunes every owner's personal views.
            if let Err(error) = personal_views::prune_deleted_context(
                caller,
                tab_states(&shared.runtime_state),
                *context_id,
            )
            .await
            {
                log_tab_rename_error(caller, error).await;
            }
            true
        }
        // Selection is per client and lives in the contexts plugin; it never
        // changes the shared catalog. `Selected` still requests a publish
        // because it closes the `Created` burst, which deliberately does not
        // publish.
        ContextEvent::Selected { .. } => true,
        ContextEvent::Renamed { context_id, name } => {
            cache_known_context(&shared.runtime_state, *context_id, Some(name.clone()));
            true
        }
        ContextEvent::SessionActiveContextChanged { .. } => false,
    }
}

/// The workspaces that exist, and the one for tabs that name another: a new
/// session's tab names the default workspace, which may be closed, and a
/// restored tab the one it was in.
struct OpenWorkspaces {
    ids: BTreeSet<Uuid>,
    home: Uuid,
}

impl OpenWorkspaces {
    /// `None` when the workspaces plugin cannot tell.
    async fn list(caller: &impl Host) -> Option<Self> {
        let mut client = dispatch_client(caller);
        let workspaces =
            bmux_workspaces_plugin_api::workspaces_state::client::list_workspaces(&mut client)
                .await
                .ok()?;
        // This runs for no client, so the active one is where tabs without a
        // workspace are listed.
        let home = workspaces.iter().find(|workspace| workspace.active)?.id;
        Some(Self {
            ids: workspaces.iter().map(|workspace| workspace.id).collect(),
            home,
        })
    }
}

async fn rehome_tab(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    context_id: Uuid,
    home: Uuid,
) {
    if let Err(error) = place_tab(caller, runtime_state, context_id, home).await {
        log_tab_rename_error(
            caller,
            format!("placing tab {context_id} in an open workspace failed: {error}"),
        )
        .await;
    }
}

/// Place every tab whose workspace is gone in an open one. Restored tabs are
/// announced by nothing, so the catalog observer looks before it publishes.
async fn rehome_tabs(caller: &impl Host, runtime_state: &TabRuntimeStateHandle) {
    // Tabs first: a workspace exists before a tab can name it, so one that
    // the later list misses was closed.
    let Ok(contexts) = list_contexts(caller).await else {
        return;
    };
    if contexts.is_empty() {
        return;
    }
    let Some(open) = OpenWorkspaces::list(caller).await else {
        return;
    };
    for context in contexts {
        if !open.ids.contains(&context_workspace_id(&context)) {
            rehome_tab(caller, runtime_state, context.id, open.home).await;
        }
    }
}

async fn place_tab(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    context_id: Uuid,
    workspace_id: Uuid,
) -> Result<(), String> {
    let mut client = dispatch_client(caller);
    let workspaces =
        bmux_workspaces_plugin_api::workspaces_state::client::list_workspaces(&mut client)
            .await
            .map_err(|error| error.to_string())?;
    if !workspaces
        .iter()
        .any(|workspace| workspace.id == workspace_id)
    {
        return Err(format!("unknown destination workspace {workspace_id}"));
    }
    let _context = list_contexts(caller)
        .await?
        .into_iter()
        .find(|context| context.id == context_id)
        .ok_or_else(|| format!("unknown tab {context_id}"))?;
    let states = tab_states(runtime_state);
    let _transfer = states
        .transactions
        .transfer
        .lock(states.durable_root.as_deref())
        .await?;
    {
        let _mutation = states
            .transactions
            .order
            .lock(states.durable_root.as_deref())
            .await?;
        let write_states = Arc::clone(&states);
        storage(caller, move |caller| {
            let mut state = arrangements::read_state_cached(&write_states, caller)?
                .ok_or("arrangement authority missing")?;
            if state
                .pending
                .get(&context_id)
                .is_some_and(|id| *id != workspace_id)
            {
                return Err("tab has an incomplete transfer to another workspace".into());
            }
            state.pending.insert(context_id, workspace_id);
            arrangements::write_state_cached(&write_states, caller, &state)
        })
        .await?;
    }
    complete_tab_placement(&states, caller, context_id, workspace_id).await?;
    publish_tab_list_snapshot(caller, runtime_state).await;
    Ok(())
}

async fn complete_tab_placement(
    states: &Arc<TabsHost>,
    caller: &impl Host,
    context_id: Uuid,
    workspace_id: Uuid,
) -> Result<(), String> {
    append_context_to_workspace_order(states, caller, workspace_id, context_id).await?;
    let mut client = dispatch_client(caller);
    // Re-read after the durable append: a retry must preserve unrelated
    // attributes updated since the transfer began.
    let context = list_contexts(caller)
        .await?
        .into_iter()
        .find(|context| context.id == context_id)
        .ok_or_else(|| format!("tab disappeared during placement: {context_id}"))?;
    // Before the tab leaves: a retry then still knows where it was. Views show
    // it once it has arrived. It keeps running and stays discoverable when
    // this fails.
    if let Err(error) = personal_views::join_moved_tab(
        caller,
        Arc::clone(states),
        context_id,
        context_workspace_id(&context),
        workspace_id,
    )
    .await
    {
        log_tab_rename_error(caller, error).await;
    }
    let mut attributes = context.attributes;
    attributes.insert("workspace".into(), workspace_id.to_string());
    contexts_commands::client::set_context_attributes(
        &mut client,
        context_selector_by_id(context_id),
        attributes,
    )
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| format!("{error:?}"))?;
    let _mutation = states
        .transactions
        .order
        .lock(states.durable_root.as_deref())
        .await?;
    let write_states = Arc::clone(states);
    storage(caller, move |caller| {
        let mut state = arrangements::read_state_cached(&write_states, caller)?
            .ok_or("arrangement authority missing")?;
        state.pending.remove(&context_id);
        arrangements::write_state_cached(&write_states, caller, &state)
    })
    .await
}

async fn recover_tab_placements(states: &Arc<TabsHost>, caller: &impl Host) -> Result<(), String> {
    if states.arrangement_cache.has_pending() == Some(false) {
        return Ok(());
    }
    let _transfer = states
        .transactions
        .transfer
        .lock(states.durable_root.as_deref())
        .await?;
    let read_states = Arc::clone(states);
    let Some(state) = storage(caller, move |caller| {
        arrangements::read_state_cached(&read_states, caller)
    })
    .await?
    else {
        return Ok(());
    };
    if state.pending.is_empty() {
        return Ok(());
    }
    let contexts = list_contexts(caller).await?;
    for (context_id, workspace_id) in state.pending {
        // An incomplete restore is not evidence that the resource was deleted.
        if contexts.iter().any(|context| context.id == context_id) {
            complete_tab_placement(states, caller, context_id, workspace_id).await?;
        }
    }
    Ok(())
}

async fn append_context_to_workspace_order(
    states: &Arc<TabsHost>,
    caller: &impl Host,
    workspace_id: Uuid,
    context_id: Uuid,
) -> Result<(), String> {
    let _mutation = states
        .transactions
        .order
        .lock(states.durable_root.as_deref())
        .await?;
    let mut order = stored_tab_order_cached(Some(states), caller, workspace_id).await?;
    // Seed pre-existing resources before appending, including installations
    // predating persisted order. Never let a new tab precede those resources.
    let mut contexts = filter_contexts_for_workspace(list_contexts(caller).await?, workspace_id);
    let creation = context_creation_order(caller).await;
    // Append every live tab missing from the order, this one among them, in
    // creation order: tabs that predate it stay ahead of it, and tabs created
    // after it (already listed when this append runs late) follow it. Without
    // its creation order (an older provider) this tab goes last.
    if !creation.contains(context_id) {
        contexts.retain(|context| context.id != context_id);
    }
    for id in project_tab_order_ids(order.clone(), &contexts, &creation) {
        if !order.contains(&id) {
            order.push(id);
        }
    }
    if !order.contains(&context_id) {
        order.push(context_id);
    }
    store_tab_order(states, caller, workspace_id, order).await
}

async fn remove_context_from_all_workspace_orders(
    states: &Arc<TabsHost>,
    caller: &impl Host,
    context_id: Uuid,
) -> Result<(), String> {
    let _mutation = states
        .transactions
        .order
        .lock(states.durable_root.as_deref())
        .await?;
    let write_states = Arc::clone(states);
    let migrated = storage(caller, move |caller| {
        let Some(mut state) = arrangements::read_state_cached(&write_states, caller)? else {
            return Ok(false);
        };
        for order in state.orders.values_mut() {
            order.retain(|id| *id != context_id);
        }
        state.pending.remove(&context_id);
        arrangements::write_state_cached(&write_states, caller, &state).map(|()| true)
    })
    .await?;
    if migrated {
        return Ok(());
    }
    let mut client = dispatch_client(caller);
    let workspaces =
        bmux_workspaces_plugin_api::workspaces_state::client::list_workspaces(&mut client)
            .await
            .map_err(|error| error.to_string())?;
    for workspace in workspaces {
        let mut order = stored_tab_order_cached(Some(states), caller, workspace.id).await?;
        let original_len = order.len();
        order.retain(|id| *id != context_id);
        if order.len() != original_len {
            store_tab_order(states, caller, workspace.id, order).await?;
        }
    }
    Ok(())
}

/// Append `context_id` to the persisted `tabs.order` list when it
/// is not already present. Preserves the existing order of every
/// already-known entry — new contexts land at the end, matching the
/// creation order of the `ContextEvent::Created` stream.
#[cfg(test)]
fn append_context_to_tab_order(
    caller: &impl HostRuntimeApi,
    runtime_state: &TabRuntimeStateHandle,
    context_id: Uuid,
) -> Result<(), String> {
    append_contexts_to_tab_order(caller, runtime_state, [context_id])
}

#[cfg(test)]
fn append_contexts_to_tab_order(
    caller: &impl HostRuntimeApi,
    runtime_state: &TabRuntimeStateHandle,
    context_ids: impl IntoIterator<Item = Uuid>,
) -> Result<(), String> {
    let Ok(mut state) = runtime_state.lock() else {
        return append_contexts_to_stored_tab_order(caller, context_ids);
    };
    let mut order_ids = if let Some(order_ids) = state.tab_order_ids.clone() {
        order_ids
    } else {
        let order_ids = get_stored_tab_order_ids(caller)?;
        state.tab_order_ids = Some(order_ids.clone());
        order_ids
    };
    let mut known_ids = order_ids.iter().copied().collect::<BTreeSet<_>>();
    let mut appended_ids = Vec::new();
    for context_id in context_ids {
        if known_ids.insert(context_id) {
            order_ids.push(context_id);
            appended_ids.push(context_id);
        }
    }
    if !appended_ids.is_empty() || state.tab_order_dirty {
        state.tab_order_ids = Some(order_ids.clone());
        set_stored_tab_order_ids(caller, &order_ids)?;
        state.tab_order_dirty = false;
    }
    Ok(())
}

#[cfg(test)]
fn append_contexts_to_stored_tab_order(
    caller: &impl HostRuntimeApi,
    context_ids: impl IntoIterator<Item = Uuid>,
) -> Result<(), String> {
    let mut order_ids = get_stored_tab_order_ids(caller)?;
    let mut known_ids = order_ids.iter().copied().collect::<BTreeSet<_>>();
    let mut changed = false;
    for context_id in context_ids {
        if known_ids.insert(context_id) {
            order_ids.push(context_id);
            changed = true;
        }
    }
    if changed {
        set_stored_tab_order_ids(caller, &order_ids)?;
    }
    Ok(())
}

/// Remove `context_id` from the persisted `tabs.order` list.
/// No-op when the id is not present.
#[cfg(test)]
fn remove_context_from_tab_order(
    caller: &impl HostRuntimeApi,
    runtime_state: &TabRuntimeStateHandle,
    context_id: Uuid,
) -> Result<(), String> {
    let mut order_ids = get_stored_tab_order_ids(caller)?;
    let len_before = order_ids.len();
    order_ids.retain(|id| *id != context_id);
    if order_ids.len() != len_before {
        set_stored_tab_order_ids(caller, &order_ids)?;
    }
    if let Ok(mut state) = runtime_state.lock() {
        state.tab_order_ids = Some(order_ids);
        state.tab_order_dirty = false;
    }
    Ok(())
}

/// Implement every manifest command through [`TabsPlugin::run_command`],
/// which dispatches on the invocation's command name.
macro_rules! tabs_command_handlers {
    ($($name:ident),* $(,)?) => {
        impl declaration::Commands for TabsPlugin {
            $(
                async fn $name(
                    &self,
                    cx: &author::Call,
                    context: NativeCommandContext,
                ) -> author::Result<i32> {
                    self.run_command(cx, &context).await
                }
            )*
        }
    };
}

tabs_command_handlers!(
    explain_spawn_directory,
    new_tab,
    rename_tab,
    rename_tab_by_id,
    list_tabs,
    kill_tab,
    kill_all_tabs,
    switch_tab,
    move_tab,
    next_tab,
    prev_tab,
    last_tab,
    goto_tab,
    close_current_tab,
    remove_from_view,
    undo_remove_from_view,
    open_tab,
    add_tab_to_view,
    list_views,
    create_view,
    switch_view,
    rename_view,
    delete_view,
    set_default_view,
    set_tab_label,
    clear_tab_label,
    reset_order,
    focus_pane_in_direction,
    split_pane,
    resize_pane,
    zoom_pane,
    list_floating_panes,
    create_floating_pane,
    focus_floating_pane,
    raise_floating_pane,
    lower_floating_pane,
    focus_next_floating_pane,
    raise_active_floating_pane,
    lower_active_floating_pane,
    close_active_floating_pane,
    move_floating_pane,
    resize_floating_pane,
    move_active_floating_pane,
    resize_active_floating_pane,
    set_floating_pane_z,
    set_floating_pane_layer,
    close_floating_pane,
    close_active_pane,
    restart_pane,
);

impl TabsPlugin {
    /// Run one manifest command on this instance with the invocation's host
    /// services; the selected-context outcome is recorded on `cx`.
    async fn run_command(
        &self,
        cx: &author::Call,
        context: &NativeCommandContext,
    ) -> author::Result<i32> {
        durable_storage::check_installation(
            tab_states(&self.runtime_state).durable_root.as_deref(),
            &context.connection.data_dir,
        )
        .map_err(author::Error::failed)?;
        let host = cx.require_host(&context.command)?.clone();
        handle_command(self, cx, &host, context).await?;
        Ok(EXIT_OK)
    }
}

#[allow(clippy::too_many_lines)]
async fn handle_command(
    plugin: &TabsPlugin,
    cx: &author::Call,
    caller: &impl Host,
    context: &NativeCommandContext,
) -> Result<(), String> {
    // Only emit confirmation text to stdout when invoked from a
    // standalone CLI (e.g. `bmux tab new`). When this plugin is
    // dispatched from an attach keybinding the host is rendering a
    // raw-mode TUI and `println!` would paint over pane content; the
    // attach runtime observes state changes (current context id,
    // context list) directly and refreshes from those, so silence is
    // correct there.
    let emit_to_stdout = context.invocation_source.is_cli();
    // Navigation walks the caller's personal view when it has one.
    let navigation = plugin.personal_navigation(context.caller_client_id);
    if let Some(ack) = subject::command(plugin, caller, context).await? {
        let ClientTabAck { client_id, tab_id } = ack;
        let command = context.command.as_str();
        if command != "close-current-tab" && context.caller_client_id == Some(client_id) {
            cx.record_outcome(
                COMMAND_OUTCOME_SELECTED_CONTEXT_ID_KEY,
                serde_json::json!(tab_id),
            );
        }
        if emit_to_stdout {
            match command {
                "close-current-tab" => println!("closed current tab context {tab_id}"),
                "switch-tab" => println!("active tab context: {tab_id}"),
                _ => println!("{command} selected context {tab_id}"),
            }
        }
        return Ok(());
    }
    match context.command.as_str() {
        "explain-spawn-directory" => {
            let operation = option_value(&context.arguments, "operation")
                .ok_or_else(|| "--operation pane|tab is required".to_string())?;
            let settings = cwd::CwdSettings::parse(context.settings.as_ref())?;
            let policy = match operation.as_str() {
                "pane" => settings.new_pane,
                "tab" => settings.new_tab,
                _ => return Err("--operation must be pane or tab".into()),
            };
            let policy = option_value(&context.arguments, "cwd")
                .map(cwd::DirectoryPolicy::explicit_path)
                .transpose()?
                .unwrap_or(policy);
            let source = match (
                option_value(&context.arguments, "source-session"),
                option_value(&context.arguments, "source-pane"),
            ) {
                (None, None) => None,
                (Some(session), Some(pane)) => Some((
                    Uuid::parse_str(&session).map_err(|error| error.to_string())?,
                    Uuid::parse_str(&pane).map_err(|error| error.to_string())?,
                )),
                _ => return Err("source-session and source-pane must be supplied together".into()),
            };
            let report = cwd::explain(caller, &operation, &policy, source, || {
                resolve_session_id(caller, None)
            })
            .await;
            if emit_to_stdout {
                println!("{report}");
            }
            Ok(())
        }
        "new-tab" => {
            let session = session_scope::of_arguments(caller, &context.arguments).await?;
            let name = option_value(&context.arguments, "name");
            let source = if let Some(pane) = option_value(&context.arguments, "source-pane") {
                let pane = Uuid::parse_str(&pane)
                    .map_err(|error| format!("invalid source-pane: {error}"))?;
                let session = option_value(&context.arguments, "source-session")
                    .ok_or_else(|| "source-pane requires source-session".to_string())?;
                let session = Uuid::parse_str(&session)
                    .map_err(|error| format!("invalid source-session: {error}"))?;
                Some((session, pane))
            } else {
                if option_value(&context.arguments, "source-session").is_some() {
                    return Err("source-session requires source-pane".into());
                }
                None
            };
            let policy = if let Some(path) = option_value(&context.arguments, "cwd") {
                cwd::DirectoryPolicy::explicit_path(path)?
            } else {
                cwd::CwdSettings::parse(context.settings.as_ref())?.new_tab
            };
            let bound = plugin.attachments.bound_view(context.caller_client_id);
            let ack = create_tab_with_policy(
                caller,
                &plugin.runtime_state,
                name,
                &policy,
                source,
                bound,
                session,
            )
            .await?;
            record_selected_context_outcome(cx, &ack);
            if emit_to_stdout && let Some(context_id) = ack.id {
                println!("created tab context: {context_id}");
            }
            Ok(())
        }
        "rename-tab" => {
            if let Some(name) = option_value(&context.arguments, "name") {
                let ack = rename_tab(caller, &plugin.runtime_state, &name).await?;
                if emit_to_stdout && let Some(context_id) = ack.id {
                    println!("renamed tab context: {context_id}");
                }
                return Ok(());
            }
            if !matches!(
                context.invocation_source,
                bmux_plugin_sdk::NativeCommandInvocationSource::AttachKeybinding
            ) {
                return Err("rename-tab requires --name when not invoked from attach".to_string());
            }
            // Resolve the target while this command's host route is live; the
            // prompt outlives the command and must not reuse its context.
            let ports = plugin
                .frontend
                .ports()
                .map_err(|error| format!("rename-tab prompt unavailable: {}", error.message))?;
            let target = current_tab(caller)
                .await?
                .ok_or_else(|| "no current tab to rename".to_string())?;
            spawn_rename_tab_prompt(ports, target)?;
            Ok(())
        }
        "rename-tab-by-id" => {
            let id = option_value(&context.arguments, "id")
                .ok_or_else(|| "rename-tab-by-id requires --id".to_string())?;
            let id = Uuid::parse_str(&id).map_err(|error| format!("invalid --id: {error}"))?;
            let name = option_value(&context.arguments, "name")
                .ok_or_else(|| "rename-tab-by-id requires --name".to_string())?;
            let ack = rename_tab_by_id(caller, &plugin.runtime_state, id, &name).await?;
            if emit_to_stdout && let Some(context_id) = ack.id {
                println!("renamed tab context: {context_id}");
            }
            Ok(())
        }
        "list-tabs" => {
            let session = session_scope::of_arguments(caller, &context.arguments).await?;
            let as_json = has_flag(&context.arguments, "json");
            let tabs = list_tabs_with_states(
                caller,
                Some(&tab_states(&plugin.runtime_state)),
                session,
                ActiveMarking::Caller,
            )
            .await?;
            if !emit_to_stdout {
                // Rendering list output is only meaningful from the
                // CLI; attach keybindings don't have a useful surface
                // for it here and the attach UI refreshes its own
                // state from the contexts/sessions catalogs.
                return Ok(());
            }
            if as_json {
                let output = serde_json::to_string_pretty(&serde_json::json!({ "tabs": tabs }))
                    .map_err(|error| error.to_string())?;
                println!("{output}");
            } else if tabs.is_empty() {
                println!("no tabs");
            } else {
                for tab in tabs {
                    println!(
                        "{}\t{}\t{}",
                        tab.id,
                        tab.name,
                        if tab.active { "active" } else { "inactive" }
                    );
                }
            }
            Ok(())
        }
        "kill-tab" => {
            let session = session_scope::of_arguments(caller, &context.arguments).await?;
            let (_, arguments) = session_scope::split_argument(&context.arguments)?;
            let target = positional_value(&arguments)
                .ok_or_else(|| "missing required TARGET argument".to_string())?;
            let selector = session_scope::target(caller, Subject::Caller, session, &target).await?;
            let force_local = has_flag(&context.arguments, "force-local");
            let closed_id = close_context(caller, selector, force_local).await?;
            if emit_to_stdout {
                println!("killed tab context: {closed_id}");
            }
            Ok(())
        }
        "kill-all-tabs" => {
            let session = session_scope::of_arguments(caller, &context.arguments).await?;
            let force_local = has_flag(&context.arguments, "force-local");
            let contexts = session_scope::tabs(caller, session).await?;
            if contexts.is_empty() {
                if emit_to_stdout {
                    println!("no tabs");
                }
                return Ok(());
            }
            for context_summary in contexts {
                let closed_id = close_context(
                    caller,
                    context_selector_by_id(context_summary.id),
                    force_local,
                )
                .await?;
                if emit_to_stdout {
                    println!("killed tab context: {closed_id}");
                }
            }
            Ok(())
        }
        "switch-tab" => {
            let session = session_scope::of_arguments(caller, &context.arguments).await?;
            let (_, arguments) = session_scope::split_argument(&context.arguments)?;
            let target = positional_value(&arguments)
                .ok_or_else(|| "missing required TARGET argument".to_string())?;
            let ack = switch_tab_in(
                caller,
                Subject::Caller,
                &plugin.runtime_state,
                session,
                &target,
            )
            .await?;
            let context_id = ack
                .id
                .ok_or_else(|| "switch-tab did not return selected context id".to_string())?;
            cx.record_outcome(
                COMMAND_OUTCOME_SELECTED_CONTEXT_ID_KEY,
                serde_json::json!(context_id),
            );
            Ok(())
        }
        "move-tab" => {
            let source = positional_value_at(&context.arguments, 0)
                .ok_or_else(|| "missing required SOURCE_CONTEXT_ID argument".to_string())?;
            let target = positional_value_at(&context.arguments, 1)
                .ok_or_else(|| "missing required TARGET_CONTEXT_ID argument".to_string())?;
            let placement = option_value(&context.arguments, "placement")
                .ok_or_else(|| "--placement is required".to_string())?;
            let source_id = Uuid::parse_str(&source)
                .map_err(|error| format!("invalid source context id '{source}': {error}"))?;
            let target_id = Uuid::parse_str(&target)
                .map_err(|error| format!("invalid target context id '{target}': {error}"))?;
            let placement = parse_tab_move_placement_arg(&placement)?;
            let ack = move_tab(
                caller,
                &plugin.runtime_state,
                source_id,
                target_id,
                placement,
            )
            .await?;
            if emit_to_stdout && let Some(id) = ack.id {
                println!("moved tab context: {id}");
            }
            Ok(())
        }
        "next-tab" => {
            let ack = cycle_tab_in_order(
                caller,
                Subject::Caller,
                &plugin.runtime_state,
                TabCycleDirection::Next,
                context.caller_client_id,
                Some(&navigation),
            )
            .await?;
            record_selected_context_outcome(cx, &ack);
            Ok(())
        }
        "prev-tab" => {
            let ack = cycle_tab_in_order(
                caller,
                Subject::Caller,
                &plugin.runtime_state,
                TabCycleDirection::Previous,
                context.caller_client_id,
                Some(&navigation),
            )
            .await?;
            record_selected_context_outcome(cx, &ack);
            Ok(())
        }
        "last-tab" => {
            let ack = cycle_tab_in_order(
                caller,
                Subject::Caller,
                &plugin.runtime_state,
                TabCycleDirection::Last,
                context.caller_client_id,
                Some(&navigation),
            )
            .await?;
            record_selected_context_outcome(cx, &ack);
            Ok(())
        }
        "goto-tab" => {
            let index = tab_index(&context.arguments)?;
            let ack = goto_tab_in_order(
                caller,
                Subject::Caller,
                &plugin.runtime_state,
                index,
                Some(&navigation),
            )
            .await?;
            record_selected_context_outcome(cx, &ack);
            Ok(())
        }
        "close-current-tab" => {
            close_current_tab_in_order(
                caller,
                Subject::Caller,
                &plugin.runtime_state,
                context.settings.as_ref(),
                Some(&navigation),
            )
            .await?;
            Ok(())
        }
        "remove-from-view" => {
            let target = current_context(caller)
                .await?
                .map(|tab| tab.id)
                .ok_or_else(|| "no current tab to remove from the view".to_string())?;
            plugin
                .personal_action(
                    caller,
                    context.caller_client_id,
                    target,
                    PersonalAction::Remove,
                )
                .await
                .map_err(|error| format!("remove-from-view failed: {error:?}"))?;
            if emit_to_stdout {
                println!("removed tab context {target} from the view");
            }
            Ok(())
        }
        "undo-remove-from-view" => {
            let removal = plugin
                .undo_removal(caller, context.caller_client_id)
                .await
                .map_err(|error| match error {
                    personal_attachment::PersonalAttachmentError::InvalidReference => {
                        "the removed tab no longer exists".to_string()
                    }
                    personal_attachment::PersonalAttachmentError::Unavailable { reason } => reason,
                    other => format!("undo-remove-from-view failed: {other:?}"),
                })?;
            if removal.was_selected {
                cx.record_outcome(
                    COMMAND_OUTCOME_SELECTED_CONTEXT_ID_KEY,
                    serde_json::json!(removal.context_id),
                );
            }
            if emit_to_stdout {
                println!("restored tab context {} to the view", removal.context_id);
            }
            Ok(())
        }
        "open-tab" | "add-tab-to-view" => {
            let target = positional_value(&context.arguments)
                .ok_or_else(|| "missing required TAB_ID argument".to_string())?;
            let target = Uuid::parse_str(&target)
                .map_err(|error| format!("invalid tab id '{target}': {error}"))?;
            let action = if context.command == "open-tab" {
                PersonalAction::Open
            } else {
                PersonalAction::Add
            };
            plugin
                .personal_action(caller, context.caller_client_id, target, action)
                .await
                .map_err(|error| format!("{} failed: {error:?}", context.command))?;
            if action == PersonalAction::Open {
                cx.record_outcome(
                    COMMAND_OUTCOME_SELECTED_CONTEXT_ID_KEY,
                    serde_json::json!(target),
                );
            }
            if emit_to_stdout {
                println!("{} tab context {target}", context.command);
            }
            Ok(())
        }
        "list-views" | "create-view" | "switch-view" | "rename-view" | "delete-view"
        | "set-default-view" | "set-tab-label" | "clear-tab-label" => {
            handle_view_command(plugin, caller, context, emit_to_stdout).await
        }
        "reset-order" => {
            let count = reset_tab_order(caller, &plugin.runtime_state).await?;
            if emit_to_stdout {
                println!("reset tab order; rebuilt {count} tabs");
            }
            Ok(())
        }
        // ── Pane-level commands (promoted from service handlers) ──
        //
        // Each of these dispatches to the same logic the `tabs-commands`
        // provider runs, but via a command-style
        // entry so keybindings can reach them through
        // `plugin:bmux.tabs:<name>`. The handlers forward to the
        // `HostRuntimeApi::pane_*` trait methods which ultimately
        // route through the tabs-plugin service boundary.
        //
        // Keybindings do not pass a `--session` arg (the attach
        // runtime always operates on the currently-attached session).
        // Without one the underlying request gets `session: None`, which
        // resolves to the caller's attached session.
        "focus-pane-in-direction" => {
            let direction = option_value(&context.arguments, "direction")
                .ok_or_else(|| "--direction is required".to_string())?;
            let focus_dir = parse_focus_direction_arg(&direction)?;
            let session = command_session(caller, context).await?;
            focus_pane(
                caller,
                &plugin.runtime_state,
                session.as_ref(),
                None,
                focus_dir,
            )
            .await?;
            Ok(())
        }
        "split-pane" => {
            let direction = option_value(&context.arguments, "direction")
                .ok_or_else(|| "--direction is required".to_string())?;
            let direction = parse_pane_direction_arg(&direction)?;
            let session = command_session(caller, context).await?;
            let target = option_value(&context.arguments, "pane-id")
                .map(|value| {
                    Uuid::parse_str(&value)
                        .map(selector_by_id)
                        .map_err(|error| format!("invalid pane UUID: {error}"))
                })
                .transpose()?;
            let policy = if let Some(path) = option_value(&context.arguments, "cwd") {
                cwd::DirectoryPolicy::explicit_path(path)?
            } else {
                cwd::CwdSettings::parse(context.settings.as_ref())?.new_pane
            };
            split_pane_with_policy(
                caller,
                &plugin.runtime_state,
                session.as_ref(),
                target.as_ref(),
                direction,
                None,
                &policy,
            )
            .await?;
            Ok(())
        }
        "resize-pane" => {
            let direction_arg = option_value(&context.arguments, "direction");
            let direction = direction_arg.as_deref().map_or(
                Ok(PaneResizeDirection::Increase),
                parse_pane_resize_direction_arg,
            )?;
            let session = command_session(caller, context).await?;
            resize_pane(caller, session.as_ref(), None, direction, 1).await?;
            Ok(())
        }
        "zoom-pane" => {
            let session = command_session(caller, context).await?;
            zoom_pane(caller, &plugin.runtime_state, session.as_ref()).await?;
            Ok(())
        }
        "create-floating-pane" => {
            let mut options = floating_pane_defaults(context.settings.as_ref())?;
            options.overlay_cli_arguments(&context.arguments)?;
            let ack = create_floating_pane_command(caller, options).await?;
            if emit_to_stdout {
                println!("created floating pane: {}", ack.pane_id);
            }
            Ok(())
        }
        "list-floating-panes" => {
            let session_id = session_scope::of_arguments(caller, &context.arguments).await?;
            let panes = list_floating_panes(caller, session_id).await?;
            if emit_to_stdout {
                for (session_id, pane) in panes {
                    println!(
                        "{} session={} scope={} layer={} z={} rect={}x{}+{}+{} visible={}",
                        pane.pane_id,
                        session_id,
                        pane.scope,
                        pane.layer,
                        pane.z,
                        pane.w,
                        pane.h,
                        pane.x,
                        pane.y,
                        pane.visible
                    );
                }
            }
            Ok(())
        }
        "focus-next-floating-pane" => {
            focus_next_floating_pane(caller, None).await?;
            Ok(())
        }
        "raise-active-floating-pane" => {
            mutate_active_floating_pane(caller, None, "raise").await?;
            Ok(())
        }
        "lower-active-floating-pane" => {
            mutate_active_floating_pane(caller, None, "lower").await?;
            Ok(())
        }
        "move-active-floating-pane" => {
            let direction = option_value(&context.arguments, "direction")
                .ok_or_else(|| "--direction is required".to_string())?;
            let direction = parse_floating_move_direction_arg(&direction)?;
            let cells = option_value(&context.arguments, "cells")
                .map(|value| parse_u16_arg(&value, "cells"))
                .transpose()?
                .unwrap_or(1);
            move_active_floating_pane(caller, None, direction, cells).await?;
            Ok(())
        }
        "resize-active-floating-pane" => {
            let direction = option_value(&context.arguments, "direction");
            let direction = direction.as_deref().map_or(
                Ok(PaneResizeDirection::Increase),
                parse_pane_resize_direction_arg,
            )?;
            let cells = option_value(&context.arguments, "cells")
                .map(|value| parse_u16_arg(&value, "cells"))
                .transpose()?
                .unwrap_or(1);
            resize_active_floating_pane(caller, None, direction, cells).await?;
            Ok(())
        }
        "close-active-floating-pane" => {
            mutate_active_floating_pane(caller, None, "close").await?;
            Ok(())
        }
        "focus-floating-pane"
        | "raise-floating-pane"
        | "lower-floating-pane"
        | "close-floating-pane" => {
            let pane_id = parse_pane_id_argument(&context.arguments)?;
            let command = context.command.trim_end_matches("-floating-pane");
            mutate_floating_pane_command(caller, command, pane_id).await?;
            Ok(())
        }
        "move-floating-pane" => {
            let pane_id = parse_pane_id_argument(&context.arguments)?;
            let origin_x = option_value(&context.arguments, "x")
                .ok_or_else(|| "--x is required".to_string())
                .and_then(|value| parse_u16_arg(&value, "x"))?;
            let origin_y = option_value(&context.arguments, "y")
                .ok_or_else(|| "--y is required".to_string())
                .and_then(|value| parse_u16_arg(&value, "y"))?;
            move_floating_pane_command(caller, pane_id, origin_x, origin_y).await?;
            Ok(())
        }
        "resize-floating-pane" => {
            let pane_id = parse_pane_id_argument(&context.arguments)?;
            let width = option_value(&context.arguments, "w")
                .ok_or_else(|| "--w is required".to_string())
                .and_then(|value| parse_u16_arg(&value, "w"))?;
            let height = option_value(&context.arguments, "h")
                .ok_or_else(|| "--h is required".to_string())
                .and_then(|value| parse_u16_arg(&value, "h"))?;
            resize_floating_pane_command(caller, pane_id, width, height).await?;
            Ok(())
        }
        "set-floating-pane-z" => {
            let pane_id = parse_pane_id_argument(&context.arguments)?;
            let z = option_value(&context.arguments, "z")
                .ok_or_else(|| "--z is required".to_string())
                .and_then(|value| parse_i32_arg(&value, "z"))?;
            set_floating_pane_z_command(caller, pane_id, z).await?;
            Ok(())
        }
        "set-floating-pane-layer" => {
            let pane_id = parse_pane_id_argument(&context.arguments)?;
            let layer = option_value(&context.arguments, "layer")
                .ok_or_else(|| "--layer is required".to_string())?;
            set_floating_pane_layer_command(caller, pane_id, layer).await?;
            Ok(())
        }
        "close-active-pane" => {
            let session = command_session(caller, context).await?;
            close_pane(caller, &plugin.runtime_state, session.as_ref(), None).await?;
            Ok(())
        }
        "restart-pane" => {
            // Mirrors `close-active-pane`: the target is the active pane of
            // `--session`, or else of the caller's selected session.
            let session = command_session(caller, context).await?;
            restart_pane(caller, &plugin.runtime_state, session.as_ref(), None).await?;
            Ok(())
        }
        _ => Err(format!("unsupported command '{}'", context.command)),
    }
}

/// The session a pane command's `--session` names, as pane operations take it.
async fn command_session(
    caller: &impl Host,
    context: &NativeCommandContext,
) -> Result<Option<Selector>, String> {
    session_scope::of_arguments(caller, &context.arguments)
        .await
        .map(session_scope::selector)
}

fn record_selected_context_outcome(cx: &author::Call, ack: &TabAck) {
    if let Some(context_id) = ack.id.as_deref() {
        cx.record_outcome(
            COMMAND_OUTCOME_SELECTED_CONTEXT_ID_KEY,
            serde_json::json!(context_id),
        );
    }
}

/// `goto-tab`'s INDEX: a position counted from 1.
fn tab_index(arguments: &[String]) -> Result<usize, String> {
    let value =
        positional_value(arguments).ok_or_else(|| "missing required INDEX argument".to_string())?;
    match value.parse() {
        Ok(0) => Err("tab index must be 1 or greater".to_string()),
        Ok(index) => Ok(index),
        Err(_) => Err(format!(
            "invalid tab index '{value}' (expected 1-based number)"
        )),
    }
}

/// The `n`th positional argument, skipping the values of `options`.
fn positional_skipping(arguments: &[String], options: &[&str], n: usize) -> Option<String> {
    let mut skip_next = false;
    arguments
        .iter()
        .filter(|argument| {
            if std::mem::take(&mut skip_next) {
                return false;
            }
            if let Some(name) = argument.strip_prefix("--") {
                skip_next = options.contains(&name);
                return false;
            }
            !argument.starts_with('-')
        })
        .nth(n)
        .cloned()
}

/// A user-facing message for a failed view command.
fn view_command_error(
    command: &str,
    error: personal_attachment::PersonalAttachmentError,
    invalid: &str,
) -> String {
    use personal_attachment::PersonalAttachmentError as E;
    match error {
        E::NoAttachment => format!("{command} needs an attached client"),
        E::NoPrincipal => "this client has no principal, so it has no tab views".into(),
        E::NotFound => "no such tab view".into(),
        E::InvalidReference => invalid.into(),
        E::RevisionConflict { .. } => "the tab view changed meanwhile; try again".into(),
        E::Unavailable { reason } => format!("{command} failed: {reason}"),
    }
}

/// The caller owner's views, for name lookup.
async fn caller_views(
    caller: &impl Host,
    states: Option<Arc<TabsHost>>,
) -> Result<Vec<tabs_personal_views::PersonalViewSummary>, String> {
    personal_views::list_views_for_caller_with_states(caller, states)
        .await
        .map_err(|error| match error {
            tabs_personal_views::PersonalViewError::NoPrincipal => {
                "this client has no principal, so it has no tab views".to_string()
            }
            other => format!("listing tab views failed: {other:?}"),
        })
}

/// A view named by id or by its exact name among the caller owner's views.
async fn resolve_view(
    caller: &impl Host,
    states: Option<Arc<TabsHost>>,
    selector: &str,
) -> Result<Uuid, String> {
    if let Ok(id) = Uuid::parse_str(selector) {
        return Ok(id);
    }
    let views = caller_views(caller, states).await?;
    let mut matches = views.iter().filter(|view| view.name == selector);
    match (matches.next(), matches.next()) {
        (Some(view), None) => Ok(view.view_id),
        (Some(_), Some(_)) => Err(format!(
            "more than one tab view is named '{selector}'; use its id (list-views)"
        )),
        (None, _) => Err(format!("no tab view named '{selector}'")),
    }
}

/// Refuse a name another of the caller owner's views already has, so views
/// stay addressable by name.
async fn require_unused_view_name(
    caller: &impl Host,
    states: Option<Arc<TabsHost>>,
    name: &str,
    except: Option<Uuid>,
) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("a tab view name must not be empty".into());
    }
    if caller_views(caller, states)
        .await?
        .iter()
        .any(|view| view.name == name && Some(view.view_id) != except)
    {
        return Err(format!("a tab view named '{name}' already exists"));
    }
    Ok(())
}

/// View management and personal label commands. Each acts on the caller's
/// view: the invoking attachment's bound view, or, for a caller without an
/// attachment (the CLI), its owner's default view.
#[allow(clippy::too_many_lines)] // One arm per view command keeps each rule beside its message.
async fn handle_view_command(
    plugin: &TabsPlugin,
    caller: &impl Host,
    context: &NativeCommandContext,
    emit_to_stdout: bool,
) -> Result<(), String> {
    let client = context.caller_client_id;
    let attachments = &plugin.attachments;
    let states = tab_states(&plugin.runtime_state);
    let command = context.command.as_str();
    let arguments = &context.arguments;
    let view_option = match option_value(arguments, "view") {
        Some(selector) => Some(resolve_view(caller, Some(Arc::clone(&states)), &selector).await?),
        None => None,
    };
    let scope = plugin.attachment_scope(caller);
    let env = scope.env();
    match command {
        "list-views" => {
            let views = caller_views(caller, Some(Arc::clone(&states))).await?;
            // Reading never creates a binding or a default view.
            let bound = attachments
                .current_binding(&env, client)
                .await
                .ok()
                .map(|binding| binding.view_id);
            if emit_to_stdout {
                for view in views {
                    println!(
                        "{}  {}{}{}",
                        view.view_id,
                        view.name,
                        if view.is_default { " (default)" } else { "" },
                        if bound == Some(view.view_id) {
                            " (current)"
                        } else {
                            ""
                        }
                    );
                }
            }
            Ok(())
        }
        "create-view" => {
            let name = positional_skipping(arguments, &["view"], 0)
                .ok_or_else(|| "missing required NAME argument".to_string())?;
            require_unused_view_name(caller, Some(Arc::clone(&states)), &name, None).await?;
            let copy = has_flag(arguments, "copy");
            let view = attachments
                .create_view(&env, client, &name, copy)
                .await
                .map_err(|error| view_command_error(command, error, "invalid tab view"))?;
            if emit_to_stdout {
                println!("created tab view {} ({})", view.name, view.view_id);
            }
            Ok(())
        }
        "switch-view" => {
            let selector = positional_skipping(arguments, &["view"], 0)
                .ok_or_else(|| "missing required VIEW argument".to_string())?;
            let view_id = resolve_view(caller, Some(Arc::clone(&states)), &selector).await?;
            attachments
                .switch_view(&env, client, view_id)
                .await
                .map_err(|error| view_command_error(command, error, "invalid tab view"))?;
            if emit_to_stdout {
                println!("switched to tab view {view_id}");
            }
            Ok(())
        }
        "rename-view" => {
            let name = positional_skipping(arguments, &["view"], 0)
                .ok_or_else(|| "missing required NAME argument".to_string())?;
            let target = match view_option {
                Some(view) => view,
                None => {
                    attachments
                        .caller_view(&env, client)
                        .await
                        .map_err(|error| view_command_error(command, error, "invalid tab view"))?
                        .1
                }
            };
            require_unused_view_name(caller, Some(Arc::clone(&states)), &name, Some(target))
                .await?;
            attachments
                .rename_view(&env, client, Some(target), &name)
                .await
                .map_err(|error| view_command_error(command, error, "invalid tab view"))?;
            if emit_to_stdout {
                println!("renamed tab view {target} to {name}");
            }
            Ok(())
        }
        "delete-view" | "set-default-view" => {
            let target = match positional_skipping(arguments, &["view"], 0) {
                Some(selector) => {
                    Some(resolve_view(caller, Some(Arc::clone(&states)), &selector).await?)
                }
                None => view_option,
            };
            if command == "delete-view" {
                let default = attachments.delete_view(&env, client, target)
                .await
                    .map_err(|error| {
                        view_command_error(
                            command,
                            error,
                            "the default tab view cannot be deleted; make another view the default first (set-default-view)",
                        )
                    })?;
                if emit_to_stdout {
                    println!(
                        "deleted the tab view; its attachments now use the default view {default}"
                    );
                }
            } else {
                let ack = attachments
                    .set_default_view(&env, client, target)
                    .await
                    .map_err(|error| view_command_error(command, error, "invalid tab view"))?;
                if emit_to_stdout {
                    println!("tab view {} is now the default", ack.view_id);
                }
            }
            Ok(())
        }
        "set-tab-label" | "clear-tab-label" => {
            let label = if command == "set-tab-label" {
                Some(
                    positional_skipping(arguments, &["tab", "view"], 0)
                        .ok_or_else(|| "missing required LABEL argument".to_string())?,
                )
            } else {
                None
            };
            let tab = match option_value(arguments, "tab") {
                Some(tab) => Uuid::parse_str(&tab)
                    .map_err(|error| format!("invalid tab id '{tab}': {error}"))?,
                None => current_context(caller)
                    .await?
                    .map(|tab| tab.id)
                    .ok_or_else(|| "no current tab; pass --tab TAB_ID".to_string())?,
            };
            attachments
                .set_label(&env, client, tab, label.as_deref())
                .await
                .map_err(|error| {
                    view_command_error(command, error, "the tab is not in this tab view")
                })?;
            if emit_to_stdout {
                match label {
                    Some(label) => println!("labelled tab context {tab} '{label}' in this view"),
                    None => println!("cleared the label of tab context {tab} in this view"),
                }
            }
            Ok(())
        }
        other => Err(format!("unknown view command '{other}'")),
    }
}

/// A tab-addressed edit of the invoking attachment's bound view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PersonalAction {
    /// Add without selecting.
    Add,
    /// Add when absent, then select (across workspaces).
    Open,
    /// Remove; the tab keeps running.
    Remove,
    /// Move before another member tab, or to the end.
    Move { before: Option<Uuid> },
}

/// Select `context_id` for the invoking client wherever it lives, switching
/// workspace when needed, through the workspaces authority.
async fn activate_tab_anywhere(caller: &impl Host, context_id: Uuid) -> Result<(), String> {
    let mut client = dispatch_client(caller);
    bmux_workspaces_plugin_api::workspaces_activation_v1::client::activate_tab(
        &mut client,
        context_id,
    )
    .await
    .map_err(|error| typed_service_error("workspaces-activation-v1/activate-tab", error))?
    .map(|_| ())
    .map_err(|error| format!("activating the tab failed: {error:?}"))
}

#[derive(Debug)]
enum TabCycleDirection {
    Next,
    Previous,
    Last,
}

fn context_workspace_id(context: &ContextSummary) -> Uuid {
    let attribute = context
        .attributes
        .get("workspace")
        .map_or("default", String::as_str);
    if attribute == "default" {
        return Uuid::nil();
    }
    Uuid::parse_str(attribute).unwrap_or_else(|_| Uuid::nil())
}

async fn workspace_names(caller: &impl Host) -> BTreeMap<Uuid, String> {
    let mut client = dispatch_client(caller);
    bmux_workspaces_plugin_api::workspaces_state::client::list_workspaces(&mut client)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|workspace| (workspace.id, workspace.name))
        .collect()
}

/// Which tab, if any, a tab listing marks `active`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveMarking {
    /// The invoking client's own current tab (its contexts selection).
    Caller,
    /// No tab. A listing broadcast to every client has no single viewer, so
    /// it marks nothing; each client reads its own selection from
    /// `tabs-local-view`.
    Unmarked,
}

async fn list_tabs(
    caller: &impl Host,
    session: Option<Uuid>,
    marking: ActiveMarking,
) -> Result<Vec<TabEntry>, String> {
    list_tabs_with_states(caller, None, session, marking).await
}

async fn list_tabs_with_states(
    caller: &impl Host,
    states: Option<&Arc<TabsHost>>,
    session: Option<Uuid>,
    marking: ActiveMarking,
) -> Result<Vec<TabEntry>, String> {
    let contexts = list_contexts(caller).await?;
    let contexts = order_contexts_for_navigation_with_states(caller, states, contexts).await?;
    let selected = match session {
        Some(session) => session_scope::retain(caller, contexts, session).await?,
        None => contexts,
    };
    let current_context = match marking {
        ActiveMarking::Caller => caller_current_tab(caller, &selected).await?,
        ActiveMarking::Unmarked => None,
    };

    let workspace_names = workspace_names(caller).await;
    Ok(selected
        .into_iter()
        .enumerate()
        .map(|(index, context)| {
            let workspace_id = context_workspace_id(&context);
            let workspace = workspace_names
                .get(&workspace_id)
                .cloned()
                .unwrap_or_else(|| "default".to_string());
            TabEntry {
                id: context.id.to_string(),
                name: context
                    .name
                    .unwrap_or_else(|| format!("tab-{}", index.saturating_add(1))),
                active: current_context == Some(context.id),
                workspace,
                workspace_id,
            }
        })
        .collect())
}

/// Follow pane signals and publish each tab's status once a second when it
/// changed (`tabs-status`). Without an in-process bus there is nothing to
/// follow or publish to, and the observer is not started.
fn spawn_status_observer(
    tasks: &bmux_plugin_sdk::HostAsyncHandle,
    shared: TabsSharedState,
    board: StatusBoardHandle,
) -> author::Result<()> {
    use bmux_pane_runtime_plugin_api::pane_runtime_events::{self, PaneEvent};
    use bmux_pane_runtime_plugin_api::pane_runtime_terminal_events::{self, TerminalEvent};
    let Some(bus) = tab_events(&shared.runtime_state) else {
        return Ok(());
    };
    tasks
        .spawn_background("tabs-status-observer", move |mut cancellation| async move {
            // Read once, before the first signals are: a directory a pane reports names a host.
            let local_host = status::hostname().await;
            if let Ok(mut board) = board.lock() {
                board.set_local_host(local_host);
            }
            let terminal_kind = pane_runtime_terminal_events::EVENT_KIND;
            let pane_kind = pane_runtime_events::EVENT_KIND;
            let agents_kind = bmux_agents_plugin_api::agent_states::STATE_KIND;
            let apps_kind = bmux_ports_plugin_api::ports_apps::STATE_KIND;
            let mut terminal = None;
            let mut panes = None;
            // Without the agents plugin this never registers, and tabs carry
            // no agent.
            let mut agents = None;
            // Likewise the ports plugin and each tab's apps. It publishes
            // serialized state (it may be a dynamic library), so this reads
            // the JSON form.
            let mut apps = None;
            // Late ticks are skipped (each tick resets its interval), not
            // caught up in a burst.
            let mut tick = rt::time::interval(std::time::Duration::from_secs(1));
            // How soon a change a pane signalled is shown, at most.
            let mut refresh = rt::time::interval(std::time::Duration::from_millis(250));
            let mut dirty = false;
            loop {
                switchy_async::select! {
                    // Deactivation writes what changed since the last write.
                    () = cancellation.cancelled() => return Ok(()),
                    ready = bus.subscribe_when_registered::<TerminalEvent>(&terminal_kind), if terminal.is_none() => {
                        terminal = ready.ok();
                    }
                    ready = bus.subscribe_when_registered::<PaneEvent>(&pane_kind), if panes.is_none() => {
                        panes = ready.ok();
                    }
                    ready = bus.subscribe_state_when_registered::<bmux_agents_plugin_api::agent_states::AgentSnapshot>(&agents_kind), if agents.is_none() => {
                        if let Ok((current, receiver)) = ready {
                            if let Ok(mut board) = board.lock() {
                                board.set_agents(&current);
                            }
                            agents = Some(receiver);
                        }
                    }
                    ready = bus.subscribe_state_json_when_registered(&apps_kind), if apps.is_none() => {
                        if let Ok((current, receiver)) = ready {
                            if let Ok(mut board) = board.lock() {
                                board.set_apps(&apps_snapshot(&current));
                            }
                            apps = Some(receiver);
                        }
                    }
                    changed = agents_changed(&mut apps) => {
                        let Some(receiver) = apps.as_ref().filter(|_| changed) else {
                            apps = None;
                            continue;
                        };
                        let snapshot = apps_snapshot(&receiver.borrow().clone());
                        if let Ok(mut board) = board.lock() {
                            board.set_apps(&snapshot);
                        }
                        publish_tab_status(&shared, &board).await;
                    }
                    changed = agents_changed(&mut agents) => {
                        let Some(receiver) = agents.as_ref().filter(|_| changed) else {
                            agents = None;
                            continue;
                        };
                        let snapshot = receiver.borrow().clone();
                        if let Ok(mut board) = board.lock() {
                            board.set_agents(&snapshot);
                        }
                        // Agent states change at their own pace: show them now.
                        publish_tab_status(&shared, &board).await;
                    }
                    // Events only say a pane may have changed: the status
                    // reads each pane's retained signals, so missing some
                    // (a lagged channel) costs nothing.
                    event = receive_catalog_event(&mut terminal) => {
                        if matches!(event, Err(switchy_async::sync::broadcast::error::RecvError::Closed)) {
                            terminal = None;
                        }
                        dirty = true;
                    },
                    event = receive_catalog_event(&mut panes) => {
                        if matches!(event, Err(switchy_async::sync::broadcast::error::RecvError::Closed)) {
                            panes = None;
                        }
                        if let Ok(event) = &event
                            && matches!(**event, PaneEvent::ClientAttached { .. } | PaneEvent::ClientDetached { .. })
                        {
                            // A client attached or detached: bind or retire it.
                            shared.attachments.schedule();
                        }
                        dirty = true;
                    },
                    _ = refresh.tick(), if dirty => {
                        refresh.reset();
                        dirty = false;
                        publish_tab_status(&shared, &board).await;
                    }
                    _ = tick.tick() => {
                        tick.reset();
                        publish_tab_status(&shared, &board).await;
                    }
                }
            }
        })
        .map_err(author::Error::failed)
}

/// Whether the agents channel changed (`false` once it closed); pending
/// while not subscribed.
/// The ports plugin's apps from its serialized state; none before its first
/// publication or from a payload that doesn't decode.
fn apps_snapshot(
    event: &bmux_plugin::JsonPluginEvent,
) -> bmux_ports_plugin_api::ports_apps::AppsSnapshot {
    serde_json::from_value(event.payload.clone()).unwrap_or_else(|_| {
        bmux_ports_plugin_api::ports_apps::AppsSnapshot {
            apps: Vec::new(),
            revision: 0,
        }
    })
}

async fn agents_changed<T: Send + Sync>(
    receiver: &mut Option<switchy_async::sync::watch::Receiver<Arc<T>>>,
) -> bool {
    match receiver {
        Some(receiver) => receiver.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// Keep every attachment's binding and projection current: on demand (tab,
/// selection, workspace, view and attach events) and once a second, which
/// also retires detached or disconnected attachments and picks up selection
/// changes that announce no event.
fn spawn_attachment_refresher(
    tasks: &bmux_plugin_sdk::HostAsyncHandle,
    shared: TabsSharedState,
) -> author::Result<()> {
    tasks
        .spawn_background(
            "tabs-personal-attachments",
            move |mut cancellation| async move {
                // Late ticks are skipped (each tick resets the interval).
                let mut tick = rt::time::interval(std::time::Duration::from_secs(1));
                loop {
                    switchy_async::select! {
                        () = cancellation.cancelled() => return Ok(()),
                        _ = tick.tick() => tick.reset(),
                        () = shared.attachments.woken() => {}
                    }
                    refresh_attachments(&shared).await;
                }
            },
        )
        .map_err(author::Error::failed)
}

async fn refresh_attachments(shared: &TabsSharedState) {
    let scope = AttachmentScope::new(&shared.caller, tab_states(&shared.runtime_state));
    for failure in shared.attachments.refresh(&scope.env()).await {
        switchy_log::warn!(%failure, "personal view projection not delivered");
    }
}

/// Every tab with its session's panes, as the pane runtime lists them; an
/// error when any part of the listing failed, so that a failed listing is
/// never taken for tabs or panes that are gone.
async fn tab_panes(caller: &impl Host) -> Result<Vec<status::TabPanes>, String> {
    let contexts = list_contexts(caller).await?;
    let mut sessions = std::collections::BTreeMap::new();
    let mut tabs = Vec::with_capacity(contexts.len());
    for context in contexts {
        let Some(session_id) = context
            .attributes
            .get("bmux.session_id")
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            continue;
        };
        let panes = match sessions.entry(session_id) {
            std::collections::btree_map::Entry::Occupied(panes) => panes.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                list_panes(caller, Some(session_id))
                    .await?
                    .panes
                    .into_iter()
                    .map(|pane| status::PaneInfo {
                        id: pane.id,
                        focused: pane.focused,
                        running_command: pane.active_command,
                        cwd: pane.cwd,
                    })
                    .collect::<Vec<_>>(),
            ),
        };
        tabs.push(status::TabPanes {
            tab_id: context.id,
            panes: panes.clone(),
        });
    }
    Ok(tabs)
}

/// The attention book saved in this plugin's storage, or why it could not
/// be read (to try again later).
async fn load_attention(caller: &impl Host) -> Result<attention::Loaded, String> {
    let key = bmux_plugin_sdk::StorageKey::new(attention::STORAGE_KEY)
        .map_err(|error| error.to_string())?;
    storage(caller, move |caller| {
        caller
            .storage_get(&bmux_plugin_sdk::StorageGetRequest::new(key))
            .map(|response| attention::Loaded::from_bytes(response.value.as_deref()))
            .map_err(|error| error.to_string())
    })
    .await
}

/// Save the attention book's `bytes` in this plugin's storage; returns
/// whether it was saved (a failure is logged).
async fn save_attention(caller: &impl Host, bytes: Vec<u8>) -> bool {
    let saved = match bmux_plugin_sdk::StorageKey::new(attention::STORAGE_KEY) {
        Ok(key) => {
            storage(caller, move |caller| {
                caller
                    .storage_set(&bmux_plugin_sdk::StorageSetRequest::new(key, bytes))
                    .map_err(|error| error.to_string())
            })
            .await
        }
        Err(error) => Err(error.to_string()),
    };
    if let Err(error) = &saved {
        switchy_log::warn!(%error, "tabs attention not saved; retrying");
    }
    saved.is_ok()
}

/// Write the attention book when a write is due (or now, with `flush`),
/// outside the board's lock.
async fn save_attention_if_due(
    caller: &impl Host,
    board: &Mutex<status::StatusBoard>,
    now_ms: u64,
    flush: bool,
) {
    let Some(bytes) = board
        .lock()
        .ok()
        .and_then(|mut board| board.attention_to_save(now_ms, flush))
    else {
        return;
    };
    let written = save_attention(caller, bytes.clone()).await;
    if let Ok(mut board) = board.lock() {
        board.attention_written(bytes, written);
    }
}

/// The tabs a person is looking at now: each shown by an attached client
/// whose terminal has focus. Looking at a tab marks what it signalled seen.
///
/// Without the clients plugin's presence, every client's selected tab
/// counts (as before terminal focus was known); without the clients plugin
/// at all, the current tab does.
async fn looked_at_tabs(caller: &impl Host) -> std::collections::BTreeSet<Uuid> {
    let mut client = dispatch_client(caller);
    if let Ok(clients) =
        bmux_clients_plugin_api::clients_presence_state_v1::client::list_presence(&mut client).await
    {
        return clients
            .into_iter()
            .filter(|client| client.terminal_focused)
            .filter_map(|client| client.selected_context_id)
            .collect();
    }
    if let Ok(clients) = api_clients_state::client::list_clients(&mut client).await {
        return clients
            .into_iter()
            .filter_map(|client| client.selected_context_id)
            .collect();
    }
    current_context(caller)
        .await
        .ok()
        .flatten()
        .map(|context| context.id)
        .into_iter()
        .collect()
}

static TAB_STATUS_REVISION: RunShared<AtomicU64> = RunShared::new(AtomicU64::default); // simulation-safe: one per run

/// The next revision of a state channel.
fn next_revision(channel: &'static RunShared<AtomicU64>) -> u64 {
    channel.with(|last| last.fetch_add(1, Ordering::Relaxed)) + 1
}

/// Read the saved attention book when the board has not yet; `None` when
/// it has, or when reading failed (tried again on the next publish, and
/// nothing is written until it is read).
async fn attention_to_load(
    caller: &impl Host,
    board: &Mutex<status::StatusBoard>,
) -> Option<attention::Loaded> {
    if !board.lock().is_ok_and(|board| board.attention_unloaded()) {
        return None;
    }
    load_attention(caller)
        .await
        .inspect_err(|error| switchy_log::warn!(%error, "tabs attention not loaded yet; retrying"))
        .ok()
        .inspect(|loaded| {
            if let attention::Loaded::Corrupt(error) = loaded {
                switchy_log::warn!(%error, "tabs attention unreadable; starting fresh");
            }
        })
}

async fn publish_tab_status(shared: &TabsSharedState, board: &StatusBoardHandle) {
    let caller = &shared.caller;
    // Everything the board needs from other plugins is read before it is
    // locked.
    let tabs = match tab_panes(caller).await {
        Ok(tabs) => tabs,
        Err(error) => {
            // Taking a failed listing for no tabs would forget them all.
            switchy_log::debug!(%error, "tabs status skipped: tabs not listed");
            return;
        }
    };
    let signals = pane_signals(caller).await;
    let looked_at = looked_at_tabs(caller).await;
    let loaded = attention_to_load(caller, board).await;
    let failed_clears =
        attention::FailedClears::parse(shared.settings.as_ref()).unwrap_or_default();

    let now_ms = status::now_ms();
    let stale = {
        let Ok(mut locked) = board.lock() else {
            return;
        };
        if let Some(loaded) = loaded {
            locked.load_attention(loaded);
        }
        locked.set_failed_clears(failed_clears);
        if let Some(signals) = &signals {
            locked.apply_signals(signals, now_ms);
        }
        locked.stale_git(&tabs)
    };
    // The board is not locked while git runs in the focused panes' directories.
    let mut probed = Vec::with_capacity(stale.len());
    for directory in stale {
        let status = status::git_status(&directory).await;
        probed.push((directory, status));
    }
    let (statuses, bells, notifications, changed) = {
        let Ok(mut locked) = board.lock() else {
            return;
        };
        for (directory, status) in probed {
            locked.record_git(directory, status);
        }
        let statuses = locked.build(&tabs, &looked_at, now_ms);
        let bells = locked.changed_bells(&tabs);
        let notifications = locked.changed_notifications(&tabs);
        let changed = locked.changed(&statuses);
        drop(locked);
        (statuses, bells, notifications, changed)
    };
    if let Some(bells) = bells
        && let Some(events) = tab_events(&shared.runtime_state)
    {
        let _ = events.publish_state(
            &bmux_tabs_plugin_api::tabs_bells::STATE_KIND,
            bmux_tabs_plugin_api::tabs_bells::TabBellsSnapshot {
                tabs: bells,
                revision: next_revision(&TAB_STATUS_REVISION),
            },
        );
    }
    if let Some(notifications) = notifications
        && let Some(events) = tab_events(&shared.runtime_state)
    {
        let _ = events.publish_state(
            &tabs_notifications_v1::STATE_KIND,
            tabs_notifications_v1::TabNotificationsSnapshot {
                tabs: notifications,
                revision: next_revision(&TAB_STATUS_REVISION),
            },
        );
    }
    save_attention_if_due(caller, board, now_ms, false).await;
    if !changed {
        return;
    }
    let snapshot = bmux_tabs_plugin_api::tabs_status::TabStatusSnapshot {
        tabs: statuses,
        now_ms: status::now_ms(),
        revision: next_revision(&TAB_STATUS_REVISION),
    };
    if let Some(events) = tab_events(&shared.runtime_state) {
        let _ = events.publish_state(&bmux_tabs_plugin_api::tabs_status::STATE_KIND, snapshot);
    }
}

/// Monotonic counter for the tabs-list state channel.
///
/// Advanced once per [`publish_tab_list_snapshot`] call so
/// subscribers can deduplicate or order updates without relying on
/// wall-clock time.
static TAB_LIST_REVISION: RunShared<AtomicU64> = RunShared::new(AtomicU64::default); // simulation-safe: one per run

/// Publish the current ordered tab list on the `tabs-list`
/// state channel.
///
/// Called by every tab-order-mutating code path (`create_tab`,
/// `switch_tab`, `kill_tab`, `kill_all_tabs`,
/// `goto_tab_by_index`, `cycle_tab`, `close_current_tab`) so
/// subscribers (the attach tab bar, future UI plugins) observe the
/// current order synchronously on `subscribe_state` and receive live
/// updates on every mutation — no polling.
///
/// Silently no-ops when the underlying `list_tabs` call fails or
/// when the state channel has not been registered (plugin not yet
/// activated). The channel is seeded empty in `activate`, so once the
/// plugin is active this publish always succeeds.
///
/// The snapshot reaches every client, so no entry is marked `active`
/// ([`ActiveMarking::Unmarked`]), whichever client triggered the publish.
async fn publish_tab_list_snapshot(caller: &impl Host, runtime_state: &TabRuntimeStateHandle) {
    let states = tab_states(runtime_state);
    let Ok(entries) =
        list_tabs_with_states(caller, Some(&states), None, ActiveMarking::Unmarked).await
    else {
        return;
    };
    publish_tab_list_entries(runtime_state, entries);
}

fn publish_tab_list_entries(runtime_state: &TabRuntimeStateHandle, entries: Vec<TabEntry>) {
    let tabs: Vec<bmux_tabs_plugin_api::tabs_list::TabListEntry> = entries
        .into_iter()
        .filter_map(|entry| {
            let id = Uuid::parse_str(&entry.id).ok()?;
            Some(bmux_tabs_plugin_api::tabs_list::TabListEntry {
                id,
                name: entry.name,
                active: entry.active,
                workspace: entry.workspace,
                workspace_id: entry.workspace_id,
            })
        })
        .collect();
    let revision = next_revision(&TAB_LIST_REVISION);
    let snapshot = bmux_tabs_plugin_api::tabs_list::TabListSnapshot { tabs, revision };
    if let Some(events) = tab_events(runtime_state) {
        let _ = events.publish_state(&bmux_tabs_plugin_api::tabs_list::STATE_KIND, snapshot);
    }
}

/// Clear persisted `tabs.order` and rebuild deterministically from
/// the current context list.
///
/// Serves as an escape hatch for users whose tabs.order got
/// scrambled by pre-event-driven code paths (legacy bug). Ordering is
/// reconstructed from the contexts' creation order; contexts that predate
/// it come first, by UUID, so every invocation produces the same result
/// given the same input.
///
/// Returns the count of contexts written to the new order.
async fn reset_tab_order(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
) -> Result<usize, String> {
    let states = tab_states(runtime_state);
    let _mutation = states
        .transactions
        .order
        .lock(states.durable_root.as_deref())
        .await?;
    let contexts = list_contexts_in_active_workspace(caller).await?;
    let creation = context_creation_order(caller).await;
    let mut ids: Vec<Uuid> = contexts.iter().map(|context| context.id).collect();
    ids.sort_by_key(|id| creation.key(*id));
    let count = ids.len();
    store_tab_order(
        &tab_states(runtime_state),
        caller,
        active_workspace_id(caller).await,
        ids,
    )
    .await?;
    publish_tab_list_snapshot(caller, runtime_state).await;
    Ok(count)
}

async fn active_workspace_attribute(caller: &impl Host) -> String {
    let mut client = dispatch_client(caller);
    let workspace =
        bmux_workspaces_plugin_api::workspaces_state::client::current_workspace(&mut client)
            .await
            .ok()
            .flatten();
    workspace_attribute(workspace.map_or_else(Uuid::nil, |workspace| workspace.id))
}

/// The `workspace` attribute of a context in `workspace_id`, as
/// [`context_workspace_id`] reads it.
fn workspace_attribute(workspace_id: Uuid) -> String {
    if workspace_id.is_nil() {
        "default".to_string()
    } else {
        workspace_id.to_string()
    }
}

#[cfg(test)]
async fn create_tab(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    name: Option<String>,
) -> Result<TabAck, String> {
    create_tab_with_settings(caller, runtime_state, name, None, None, None).await
}

/// The creating attachment's bound view, with the owner it was bound for.
type BoundView = Option<(personal_views::Owner, Uuid)>;

async fn create_tab_with_settings(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    name: Option<String>,
    settings: Option<&bmux_toml::Value>,
    bound: BoundView,
    session: Option<Uuid>,
) -> Result<TabAck, String> {
    let policy = cwd::CwdSettings::parse(settings)?.new_tab;
    create_tab_with_policy(caller, runtime_state, name, &policy, None, bound, session).await
}

async fn create_tab_with_policy(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    name: Option<String>,
    policy: &cwd::DirectoryPolicy,
    source: Option<(Uuid, Uuid)>,
    bound: BoundView,
    session: Option<Uuid>,
) -> Result<TabAck, String> {
    create_tab_joining_view(caller, runtime_state, name, policy, source, bound, session)
        .await
        .map(|(ack, _)| ack)
}

/// Create a tab, then add it to the creating attachment's bound view (or,
/// without one, the creating principal's default view).
///
/// The tab runs a session of its own. It is created in the workspace of
/// `session`'s tab, or in the caller's active workspace without a session or
/// for one that has no tab (`session new` makes those).
///
/// The tab exists once the context is created. A failed view update is
/// logged and returned beside the successful acknowledgement, never as a
/// failed creation: the tab keeps running and stays discoverable. A retry of
/// the view update finds the existing member instead of duplicating it.
async fn create_tab_joining_view(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    name: Option<String>,
    policy: &cwd::DirectoryPolicy,
    source: Option<(Uuid, Uuid)>,
    bound: BoundView,
    session: Option<Uuid>,
) -> Result<(TabAck, Result<personal_views::CreatedTabJoin, String>), String> {
    let beside = match session {
        Some(session) => session_scope::tabs(caller, Some(session))
            .await?
            .into_iter()
            .next(),
        None => None,
    };
    let (workspace, contexts) = if let Some(beside) = beside {
        let workspace_id = context_workspace_id(&beside);
        (
            workspace_attribute(workspace_id),
            filter_contexts_for_workspace(list_contexts(caller).await?, workspace_id),
        )
    } else {
        (
            active_workspace_attribute(caller).await,
            list_contexts_in_active_workspace(caller).await?,
        )
    };
    seed_known_contexts(runtime_state, &contexts);
    let resolved_name = name.or_else(|| Some(next_default_tab_name_for_contexts(&contexts)));
    let mut attributes = BTreeMap::new();
    attributes.insert("workspace".to_string(), workspace);
    let context = if *policy == cwd::DirectoryPolicy::RuntimeDefault {
        create_context(caller, resolved_name, attributes).await?
    } else {
        // Without a captured attachment-local pane, source-pane must take its
        // configured fallback, never borrow another attachment's global focus.
        let options = if let Some((session, pane)) = source {
            cwd::resolve_split_options(caller, policy, session, Some(pane)).await?
        } else {
            let session = session_scope::selector(session);
            cwd::resolve_without_source(caller, policy, || {
                resolve_session_id(caller, session.as_ref())
            })
            .await?
        };
        let mut client = dispatch_client(caller);
        let ack = bmux_contexts_plugin_api::contexts_spawn_v1::client::create_context(
            &mut client,
            resolved_name.clone(),
            attributes.clone(),
            bmux_contexts_plugin_api::contexts_spawn_v1::InitialShellOptions { cwd: options.cwd },
        )
        .await
        .map_err(|error| typed_service_error("contexts-spawn-v1/create-context", error))?
        .map_err(|error| format!("fresh context creation failed: {error:?}"))?;
        ContextSummary {
            id: ack.id,
            name: resolved_name,
            attributes,
        }
    };
    let context_id = context.id;
    cache_known_context(runtime_state, context_id, context.name.clone());
    append_context_to_workspace_order(
        &tab_states(runtime_state),
        caller,
        context_workspace_id(&context),
        context_id,
    )
    .await?;
    publish_tab_list_snapshot(caller, runtime_state).await;
    let joined = personal_views::join_created_tab_for_caller(
        caller,
        tab_states(runtime_state),
        context_id,
        context_workspace_id(&context),
        bound,
    )
    .await;
    if let Err(error) = &joined {
        log_tab_rename_error(caller, format!("tab {context_id} created; {error}")).await;
    }
    Ok((
        TabAck {
            ok: true,
            id: Some(context_id.to_string()),
        },
        joined,
    ))
}

fn normalize_tab_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("name must not be empty".to_string());
    }
    Ok(trimmed.to_string())
}

async fn rename_tab(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    name: &str,
) -> Result<TabAck, String> {
    let name = normalize_tab_name(name)?;
    let contexts = list_contexts_in_active_workspace(caller).await?;
    let context_id = caller_current_tab(caller, &contexts)
        .await?
        .ok_or_else(|| "no current tab to rename".to_string())?;
    rename_tab_context(caller, runtime_state, context_id, name).await
}

/// Rename a specific tab by id, regardless of which tab is current.
async fn rename_tab_by_id(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    id: Uuid,
    name: &str,
) -> Result<TabAck, String> {
    let name = normalize_tab_name(name)?;
    let contexts = list_contexts(caller).await?;
    if !contexts.iter().any(|context| context.id == id) {
        return Err(format!("unknown tab {id}"));
    }
    rename_tab_context(caller, runtime_state, id, name).await
}

/// Shared rename tail: apply the context rename, refresh the local cache, and
/// republish the tab list so subscribers (the attach tab bar) see the change.
async fn rename_tab_context(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    context_id: Uuid,
    name: String,
) -> Result<TabAck, String> {
    let renamed_id =
        rename_context(caller, context_selector_by_id(context_id), name.clone()).await?;
    cache_known_context(runtime_state, renamed_id, Some(name));
    publish_tab_list_snapshot(caller, runtime_state).await;
    Ok(TabAck {
        ok: true,
        id: Some(renamed_id.to_string()),
    })
}

/// The invoking client's current tab, as `(id, label)`.
async fn current_tab(caller: &impl Host) -> Result<Option<(Uuid, String)>, String> {
    list_tabs(caller, None, ActiveMarking::Caller)
        .await?
        .into_iter()
        .find(|tab| tab.active)
        .map(|tab| {
            Uuid::parse_str(&tab.id)
                .map(|id| (id, tab.name))
                .map_err(|error| format!("invalid tab id: {error}"))
        })
        .transpose()
}

/// Ask for the new name without holding any command-scoped host route.
///
/// The prompt resolves after the `rename-tab` command has returned, so its
/// context (and the dispatch route the attach loop serves only while the
/// command runs) is gone. The rename runs as its own command instead,
/// dispatched through the attachment's action port.
///
/// `rename-tab` runs on the attachment's kept instance (`host-instance`),
/// whose activation owns the prompt and action ports and
/// the plug-rt task awaiting the answer, so both outlive the command. The
/// prompt is submitted before the command returns, so a host that supplied
/// no ports refuses the command instead of dropping the prompt.
fn spawn_rename_tab_prompt(
    (prompt, actions): bmux_plugin::activation_ports::Ports,
    (id, initial): (Uuid, String),
) -> Result<(), String> {
    let response = prompt
        .submit(rename_tab_prompt(initial))
        .map_err(|error| format!("rename-tab prompt unavailable: {error}"))?;
    drop(rt::spawn_named("tabs-rename-prompt", async move {
        rename_after_prompt(&actions, id, response).await;
    }));
    Ok(())
}

fn rename_tab_prompt(initial: String) -> PromptRequest {
    PromptRequest::text_input("Rename tab")
        .message("Enter a new name for the current tab.")
        .submit_label("Rename")
        .owner_plugin_id("bmux.tabs")
        .modal_id("rename-tab")
        .policy(PromptPolicy::Enqueue)
        .input_initial(initial)
        .input_required(true)
        .input_validation(PromptValidation::NonEmpty)
}

async fn rename_after_prompt(
    actions: &bmux_plugin::action_dispatch::ActionDispatchPort,
    id: Uuid,
    response: switchy_async::sync::oneshot::Receiver<PromptResponse>,
) {
    let Ok(response) = response.await else {
        switchy_log::warn!("bmux.tabs: rename prompt closed without an answer");
        return;
    };
    let PromptResponse::Submitted(PromptValue::Text(name)) = response else {
        return;
    };
    if let Err(error) = actions.dispatch(rename_tab_by_id_action(id, &name)) {
        switchy_log::warn!(%error, "bmux.tabs: rename-tab dispatch failed");
    }
}

/// Keymap action renaming `id`; the name is double-quoted for the action parser.
fn rename_tab_by_id_action(id: Uuid, name: &str) -> String {
    let mut quoted = String::with_capacity(name.len() + 2);
    quoted.push('"');
    for ch in name.chars() {
        if matches!(ch, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    format!("plugin:bmux.tabs:rename-tab-by-id --id {id} --name {quoted}")
}

/// Write a warning to the host log, on the blocking pool; a failed write is
/// dropped.
async fn log_tab_rename_error(caller: &impl Host, message: String) {
    let _ = storage(caller, move |caller| {
        caller
            .log_write(&LogWriteRequest {
                level: LogWriteLevel::Warn,
                message,
                target: Some("bmux.tabs".to_string()),
            })
            .map_err(|error| error.to_string())
    })
    .await;
}

fn next_default_tab_name_for_contexts(contexts: &[ContextSummary]) -> String {
    let mut next = 1_u32;
    loop {
        let candidate = format!("tab-{next}");
        if contexts
            .iter()
            .all(|context| context.name.as_deref() != Some(candidate.as_str()))
        {
            return candidate;
        }
        next = next.saturating_add(1);
    }
}

async fn kill_tab(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    selector: ContextSelector,
    force_local: bool,
) -> Result<TabAck, String> {
    let context_id = close_context(caller, selector, force_local).await?;
    publish_tab_list_snapshot(caller, runtime_state).await;
    Ok(TabAck {
        ok: true,
        id: Some(context_id.to_string()),
    })
}

async fn kill_all_tabs(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    session: Option<Uuid>,
    force_local: bool,
) -> Result<TabAck, String> {
    let contexts = session_scope::tabs(caller, session).await?;
    for context in contexts {
        close_context(caller, context_selector_by_id(context.id), force_local).await?;
    }
    publish_tab_list_snapshot(caller, runtime_state).await;
    Ok(TabAck { ok: true, id: None })
}

/// Switch to the tab `target` means ([`session_scope::target`]). A session's
/// tab is reached in whatever workspace it is; without a session only the
/// subject's workspace is searched.
async fn switch_tab_in(
    caller: &impl Host,
    subject: Subject,
    runtime_state: &TabRuntimeStateHandle,
    session: Option<Uuid>,
    target: &str,
) -> Result<TabAck, String> {
    let selector = session_scope::target(caller, subject, session, target).await?;
    if session.is_some()
        && let Some(id) = selector.id
        && !subject_tabs(caller, subject)
            .await
            .is_ok_and(|tabs| tabs.iter().any(|tab| tab.id == id))
    {
        subject.select_anywhere(caller, id).await?;
        publish_tab_list_snapshot(caller, runtime_state).await;
        return Ok(TabAck {
            ok: true,
            id: Some(id.to_string()),
        });
    }
    switch_tab_of(caller, subject, runtime_state, &selector).await
}

/// The tabs of the workspace the subject is in.
async fn subject_tabs(caller: &impl Host, subject: Subject) -> Result<Vec<ContextSummary>, String> {
    let workspace = subject.workspace(caller).await?;
    Ok(filter_contexts_for_workspace(
        list_contexts(caller).await?,
        workspace,
    ))
}

#[allow(clippy::needless_pass_by_value)] // Plugin command dispatch passes owned selector from deserialized request
async fn switch_tab(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    selector: ContextSelector,
) -> Result<TabAck, String> {
    switch_tab_of(caller, Subject::Caller, runtime_state, &selector).await
}

async fn switch_tab_of(
    caller: &impl Host,
    subject: Subject,
    runtime_state: &TabRuntimeStateHandle,
    selector: &ContextSelector,
) -> Result<TabAck, String> {
    let total_started = Instant::now();
    let list_started = Instant::now();
    let contexts = subject_tabs(caller, subject).await?;
    let context_list_us = list_started.elapsed().as_micros();
    let states = tab_states(runtime_state);
    let contexts =
        order_contexts_for_navigation_with_states(caller, Some(&states), contexts).await?;
    switch_tab_with_contexts(
        caller,
        subject,
        runtime_state,
        selector,
        &contexts,
        SwitchTabTiming {
            context_list_us,
            total_started,
        },
    )
    .await
}

async fn switch_tab_with_contexts(
    caller: &impl Host,
    subject: Subject,
    runtime_state: &TabRuntimeStateHandle,
    selector: &ContextSelector,
    contexts: &[ContextSummary],
    timing: SwitchTabTiming,
) -> Result<TabAck, String> {
    let resolve_started = Instant::now();
    let previous_context = current_tab_among(caller, subject, contexts).await?;
    let context_id = resolve_context_id_from_contexts(contexts, selector)?;
    let resolve_us = resolve_started.elapsed().as_micros();
    let select_started = Instant::now();
    subject.select(caller, context_id).await?;
    let context_select_us = select_started.elapsed().as_micros();
    let publish_started = Instant::now();
    publish_tab_list_snapshot(caller, runtime_state).await;
    let publish_us = publish_started.elapsed().as_micros();
    emit_attach_phase_timing(&serde_json::json!({
        "phase": "tabs.switch_tab",
        "previous_context_id": previous_context,
        "selected_context_id": context_id,
        "context_count": contexts.len(),
        "context_list_us": timing.context_list_us,
        "resolve_us": resolve_us,
        "context_select_us": context_select_us,
        "publish_us": publish_us,
        "total_us": timing.total_started.elapsed().as_micros(),
    }));
    Ok(TabAck {
        ok: true,
        id: Some(context_id.to_string()),
    })
}

async fn move_tab(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    source: Uuid,
    target: Uuid,
    placement: TabMovePlacement,
) -> Result<TabAck, String> {
    if source == target {
        return Ok(TabAck {
            ok: true,
            id: Some(source.to_string()),
        });
    }

    let contexts = list_contexts_in_active_workspace(caller).await?;
    let live_ids = contexts
        .iter()
        .map(|context| context.id)
        .collect::<BTreeSet<_>>();
    if !live_ids.contains(&source) {
        return Err(format!("source tab context not found: {source}"));
    }
    if !live_ids.contains(&target) {
        return Err(format!("target tab context not found: {target}"));
    }

    let states = tab_states(runtime_state);
    let _mutation = states
        .transactions
        .order
        .lock(states.durable_root.as_deref())
        .await?;
    let workspace_id = active_workspace_id(caller).await;
    let mut order_ids = stored_tab_order_cached(Some(&states), caller, workspace_id).await?;
    for id in resolve_tab_order_ids_with_states(caller, Some(&states), &contexts).await? {
        if !order_ids.contains(&id) {
            order_ids.push(id);
        }
    }
    let Some(source_index) = order_ids.iter().position(|id| *id == source) else {
        return Err(format!("source tab context not in order: {source}"));
    };
    let source_id = order_ids.remove(source_index);
    let Some(target_index) = order_ids.iter().position(|id| *id == target) else {
        return Err(format!("target tab context not in order: {target}"));
    };
    let insert_index = match placement {
        TabMovePlacement::Before => target_index,
        TabMovePlacement::After => target_index.saturating_add(1),
    };
    order_ids.insert(insert_index.min(order_ids.len()), source_id);

    store_tab_order(&states, caller, workspace_id, order_ids).await?;
    publish_tab_list_snapshot(caller, runtime_state).await;
    Ok(TabAck {
        ok: true,
        id: Some(source.to_string()),
    })
}

#[derive(Clone, Copy)]
struct SwitchTabTiming {
    context_list_us: u128,
    total_started: Instant,
}

/// Where navigation finds the caller's personal tab order
/// ([`PersonalNavigation`]); `None` walks the shared canonical order.
type PersonalOrder<'a> = Option<&'a PersonalNavigation<'a>>;

/// The tabs navigation walks in the caller's active workspace, in order.
///
/// With a personal order these are the live members of the caller's view
/// arrangement of that workspace, in view order; tabs outside the view are
/// not walked. Without one (no attachment or principal, or a caller acting
/// for no client) they are every tab of the workspace in the shared
/// canonical order.
async fn navigation_contexts(
    caller: &impl Host,
    subject: Subject,
    runtime_state: &TabRuntimeStateHandle,
    personal: PersonalOrder<'_>,
) -> Result<Vec<ContextSummary>, String> {
    let workspace = subject.workspace(caller).await?;
    let contexts = filter_contexts_for_workspace(list_contexts(caller).await?, workspace);
    let order = match personal {
        Some(navigation) => navigation.order(caller, workspace).await?,
        None => None,
    };
    let Some(order) = order else {
        let states = tab_states(runtime_state);
        return order_contexts_for_navigation_with_states(caller, Some(&states), contexts).await;
    };
    let mut by_id = contexts
        .into_iter()
        .map(|context| (context.id, context))
        .collect::<BTreeMap<_, _>>();
    Ok(order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect())
}

#[cfg(test)]
async fn cycle_tab(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    direction: TabCycleDirection,
    caller_client_id: Option<Uuid>,
) -> Result<TabAck, String> {
    cycle_tab_in_order(
        caller,
        Subject::Caller,
        runtime_state,
        direction,
        caller_client_id,
        None,
    )
    .await
}

/// `next-tab`, `prev-tab` and `last-tab` over the caller's navigation order
/// ([`navigation_contexts`]). When the caller's tab is not in that order
/// (for example it was removed from the view), next selects the first tab
/// and previous the last.
#[allow(clippy::needless_pass_by_value)] // Plugin command dispatch passes owned direction from deserialized request
async fn cycle_tab_in_order(
    caller: &impl Host,
    subject: Subject,
    runtime_state: &TabRuntimeStateHandle,
    direction: TabCycleDirection,
    caller_client_id: Option<Uuid>,
    personal: PersonalOrder<'_>,
) -> Result<TabAck, String> {
    let total_started = Instant::now();
    let list_started = Instant::now();
    let contexts = navigation_contexts(caller, subject, runtime_state, personal).await?;
    let context_list_us = list_started.elapsed().as_micros();
    let resolve_started = Instant::now();
    let selected = subject.current_tab(caller).await?.map(|tab| tab.id);
    let current_index =
        selected.and_then(|current| contexts.iter().position(|context| context.id == current));
    // The caller's tab is outside the order (not in its view): next and
    // previous enter the order at its ends.
    let outside = selected.is_some() && current_index.is_none();
    if contexts.is_empty() || (!outside && contexts.len() < 2) {
        return Err("no alternate tab available".to_string());
    }
    let current_context = current_index.map(|index| contexts[index].id);
    let index = current_index.unwrap_or(0);
    let target_id = match direction {
        TabCycleDirection::Next if outside => contexts[0].id,
        TabCycleDirection::Previous if outside => contexts[contexts.len() - 1].id,
        TabCycleDirection::Next => contexts[(index + 1) % contexts.len()].id,
        TabCycleDirection::Previous => contexts[(index + contexts.len() - 1) % contexts.len()].id,
        TabCycleDirection::Last => {
            if caller_client_id.is_none() {
                return Err("no previously active tab available (no client)".to_string());
            }
            if outside {
                return Err("no previously active tab available".to_string());
            }
            let visits = subject.visits(caller).await?;
            previous_tab_in_workspace(&visits, &contexts, &contexts[index])
                .ok_or_else(|| "no previously active tab available".to_string())?
        }
    };
    let resolve_us = resolve_started.elapsed().as_micros();
    emit_attach_phase_timing(&serde_json::json!({
        "phase": "tabs.cycle_tab",
        "direction": format!("{direction:?}"),
        "current_context_id": current_context,
        "target_context_id": target_id,
        "context_count": contexts.len(),
        "context_list_us": context_list_us,
        "resolve_us": resolve_us,
        "pre_switch_us": total_started.elapsed().as_micros(),
    }));
    switch_tab_with_contexts(
        caller,
        subject,
        runtime_state,
        &context_selector_by_id(target_id),
        &contexts,
        SwitchTabTiming {
            context_list_us,
            total_started,
        },
    )
    .await
}

#[cfg(test)]
async fn goto_tab_by_index(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    index: usize,
) -> Result<TabAck, String> {
    goto_tab_in_order(caller, Subject::Caller, runtime_state, index, None).await
}

/// `goto-tab N`: the Nth tab (1-based) of the caller's navigation order
/// ([`navigation_contexts`]).
async fn goto_tab_in_order(
    caller: &impl Host,
    subject: Subject,
    runtime_state: &TabRuntimeStateHandle,
    index: usize,
    personal: PersonalOrder<'_>,
) -> Result<TabAck, String> {
    let total_started = Instant::now();
    if index == 0 {
        return Err("tab index must be 1 or greater".to_string());
    }
    let list_started = Instant::now();
    let contexts = navigation_contexts(caller, subject, runtime_state, personal).await?;
    let context_list_us = list_started.elapsed().as_micros();
    if contexts.is_empty() {
        return Err("no tabs available".to_string());
    }
    let zero_based = index - 1;
    if zero_based >= contexts.len() {
        return Err(format!(
            "tab index {index} out of range (have {} tab{})",
            contexts.len(),
            if contexts.len() == 1 { "" } else { "s" }
        ));
    }
    let target_id = contexts[zero_based].id;
    switch_tab_with_contexts(
        caller,
        subject,
        runtime_state,
        &context_selector_by_id(target_id),
        &contexts,
        SwitchTabTiming {
            context_list_us,
            total_started,
        },
    )
    .await
}

fn on_last_tab_closed_setting(settings: Option<&bmux_toml::Value>) -> Result<&'static str, String> {
    let Some(value) = settings.and_then(|settings| settings.get("on_last_tab_closed")) else {
        return Ok("delete");
    };
    match value.as_str() {
        Some("delete") => Ok("delete"),
        Some("keep_empty") => Ok("keep_empty"),
        Some(other) => Err(format!(
            "invalid on_last_tab_closed value '{other}' (expected delete or keep_empty)"
        )),
        None => Err("invalid on_last_tab_closed value (expected string)".to_string()),
    }
}

async fn kill_workspace(caller: &impl Host, workspace_id: Uuid) -> Result<(), String> {
    let mut client = dispatch_client(caller);
    let result = bmux_workspaces_plugin_api::workspaces_commands::client::kill_workspace(
        &mut client,
        bmux_workspaces_plugin_api::workspaces_state::WorkspaceSelector {
            id: Some(workspace_id),
            name: None,
        },
    )
    .await
    .map_err(|error| typed_service_error("workspaces-commands/kill-workspace", error))?;
    result
        .map(|_| ())
        .map_err(|error| format!("kill-workspace failed: {error:?}"))
}

#[cfg(test)]
async fn close_current_tab(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    settings: Option<&bmux_toml::Value>,
) -> Result<TabAck, String> {
    close_current_tab_in_order(caller, Subject::Caller, runtime_state, settings, None).await
}

/// `close-current-tab`: close the caller's tab for everyone, first moving the
/// caller to its neighbour in the caller's navigation order
/// ([`navigation_contexts`]): the next tab, else the previous one. When the
/// caller's tab is not in that order, the first tab of the order is the
/// neighbour.
///
/// `on_last_tab_closed` (tabs settings) applies when the closed tab was the
/// last tab of its workspace for everyone, never because it was the last tab
/// of one personal view: `"delete"` (default) also kills the workspace,
/// `"keep_empty"` keeps it.
async fn close_current_tab_in_order(
    caller: &impl Host,
    subject: Subject,
    runtime_state: &TabRuntimeStateHandle,
    settings: Option<&bmux_toml::Value>,
    personal: PersonalOrder<'_>,
) -> Result<TabAck, String> {
    // Asked before the close: a client without a tab left is in no particular
    // workspace.
    let workspace_id = subject.workspace(caller).await?;
    let workspace_tabs = filter_contexts_for_workspace(list_contexts(caller).await?, workspace_id);
    let current_id = current_tab_among(caller, subject, &workspace_tabs)
        .await?
        .ok_or_else(|| "no current tab to close".to_string())?;
    // The selected tab of a client that did not follow its selection is not the
    // one its person looks at.
    let not_closed = |why| format!("{why}; no tab was closed");
    let shown = subject.must_show(caller, current_id).await;
    shown.map_err(not_closed)?;
    let contexts = navigation_contexts(caller, subject, runtime_state, personal).await?;
    let fallback_id = contexts
        .iter()
        .position(|context| context.id == current_id)
        .map_or_else(
            || contexts.first().map(|context| context.id),
            |index| {
                contexts
                    .get(index + 1)
                    .or_else(|| index.checked_sub(1).and_then(|before| contexts.get(before)))
                    .map(|context| context.id)
            },
        );
    // Move to the neighbour before closing, so the subject never lands on an
    // arbitrary replacement.
    if let Some(fallback_id) = fallback_id {
        let moved = switch_tab_with_contexts(
            caller,
            subject,
            runtime_state,
            &context_selector_by_id(fallback_id),
            &contexts,
            SwitchTabTiming {
                context_list_us: 0,
                total_started: Instant::now(),
            },
        )
        .await;
        if moved.is_ok() {
            let shown = subject.must_show(caller, fallback_id).await;
            shown.map_err(not_closed)?;
        }
    }

    close_context(caller, context_selector_by_id(current_id), false).await?;
    if workspace_tabs.len() == 1 && on_last_tab_closed_setting(settings)? == "delete" {
        kill_workspace(caller, workspace_id).await?;
    }

    publish_tab_list_snapshot(caller, runtime_state).await;
    Ok(TabAck {
        ok: true,
        id: Some(current_id.to_string()),
    })
}

fn resolve_context_id_from_contexts(
    contexts: &[ContextSummary],
    selector: &ContextSelector,
) -> Result<Uuid, String> {
    contexts
        .iter()
        .find(|context| selector_matches_context(selector, context))
        .map(|context| context.id)
        .ok_or_else(|| "target context not found".to_string())
}

/// The invoking client's current tab among `contexts`.
///
/// "Current" is the caller's own selection in the contexts plugin
/// (`contexts-state/current-context`). The host scopes that query to the
/// client that issued this invocation (nested calls keep the original
/// caller), so two clients never resolve each other's tab. There is no
/// tabs-owned fallback: a host-internal invocation that acts for no client
/// has no current tab, and the contexts plugin rejects the query instead of
/// borrowing another client's selection. Broadcast listings never ask (see
/// [`ActiveMarking::Unmarked`]).
async fn caller_current_tab(
    caller: &impl Host,
    contexts: &[ContextSummary],
) -> Result<Option<Uuid>, String> {
    current_tab_among(caller, Subject::Caller, contexts).await
}

/// The subject's current tab, when it is one of `contexts`.
async fn current_tab_among(
    caller: &impl Host,
    subject: Subject,
    contexts: &[ContextSummary],
) -> Result<Option<Uuid>, String> {
    Ok(subject
        .current_tab(caller)
        .await?
        .map(|context| context.id)
        .filter(|id| contexts.iter().any(|context| context.id == *id)))
}

/// The invoking client's visit history, newest first.
///
/// The contexts plugin records a visit on every successful selection for a
/// client, whichever path made it: tab commands, the sidebar, the tab strip,
/// the finder, workspace switches, exact activation and selections made on
/// the client's behalf. Previous-tab navigation reads this one record instead
/// of keeping its own, so no switch path can bypass it. The query is scoped
/// to the client that issued this invocation.
async fn caller_visits(caller: &impl Host) -> Result<Vec<Uuid>, String> {
    let mut client = dispatch_client(caller);
    bmux_contexts_plugin_api::contexts_visits_v1::client::list_visits(&mut client)
        .await
        .map_err(|error| typed_service_error("contexts-visits-v1/list-visits", error))?
        .map_err(|reason| format!("visit history unavailable: {reason}"))
}

/// The tab `last-tab` returns to from `current`: the most recently visited
/// other tab of `current`'s workspace that is still in `contexts`.
///
/// History is per workspace: visits to other workspaces' tabs are skipped,
/// so a workspace round trip keeps each workspace's previous tab. Closed
/// tabs drop out of the visit history, and tabs outside `contexts` (moved
/// away or outside the caller's view) are never chosen.
fn previous_tab_in_workspace(
    visits: &[Uuid],
    contexts: &[ContextSummary],
    current: &ContextSummary,
) -> Option<Uuid> {
    let workspace_id = context_workspace_id(current);
    visits
        .iter()
        .copied()
        .filter(|id| *id != current.id)
        .find(|id| {
            contexts
                .iter()
                .any(|context| context.id == *id && context_workspace_id(context) == workspace_id)
        })
}

/// One-time migration: clear the durable mirror of the retired global
/// active-tab marker.
///
/// Plugin storage has no delete, so a retired key is cleared by writing an
/// empty value, which every reader treats as absent. Keys already empty (or
/// never written) are left untouched, so the migration is idempotent and an
/// interrupted run simply finishes on the next activation. Nothing reads these
/// keys as authority any more; clearing them only drops stale data.
async fn retire_global_active_marker(caller: &impl Host) -> Result<(), String> {
    storage(caller, |caller| {
        for key in [RETIRED_ACTIVE_TAB_KEY, RETIRED_PREVIOUS_TAB_KEY] {
            let stored = caller
                .storage_get(&StorageGetRequest::new(storage_key(key)))
                .map_err(|error| error.to_string())?
                .value;
            if stored.is_some_and(|value| !value.is_empty()) {
                caller
                    .storage_set(&StorageSetRequest::new(storage_key(key), Vec::new()))
                    .map_err(|error| error.to_string())?;
            }
        }
        Ok(())
    })
    .await
}

async fn order_contexts_for_navigation_with_states(
    caller: &impl Host,
    states: Option<&Arc<TabsHost>>,
    contexts: Vec<ContextSummary>,
) -> Result<Vec<ContextSummary>, String> {
    let order_ids = resolve_tab_order_ids_with_states(caller, states, &contexts).await?;
    let mut by_id = contexts
        .into_iter()
        .map(|context| (context.id, context))
        .collect::<BTreeMap<_, _>>();
    Ok(order_ids
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect())
}

#[cfg(test)]
async fn resolve_tab_order_ids(
    caller: &impl Host,
    contexts: &[ContextSummary],
) -> Result<Vec<Uuid>, String> {
    resolve_tab_order_ids_with_states(caller, None, contexts).await
}

async fn resolve_tab_order_ids_with_states(
    caller: &impl Host,
    states: Option<&Arc<TabsHost>>,
    contexts: &[ContextSummary],
) -> Result<Vec<Uuid>, String> {
    // A catalog can span workspaces. Never infer its authority from the first
    // (MRU-ordered) context, and never persist a possibly partial projection.
    let mut workspaces = BTreeMap::<Uuid, Vec<ContextSummary>>::new();
    for context in contexts {
        workspaces
            .entry(context_workspace_id(context))
            .or_default()
            .push(context.clone());
    }
    let mut ordered = Vec::with_capacity(contexts.len());
    for (workspace_id, contexts) in workspaces {
        let stored = stored_tab_order_cached(states, caller, workspace_id).await?;
        let creation = creation_order_of_unordered(caller, &stored, &contexts).await;
        ordered.extend(project_tab_order_ids(stored, &contexts, &creation));
    }
    Ok(ordered)
}

fn seed_known_contexts(runtime_state: &TabRuntimeStateHandle, contexts: &[ContextSummary]) {
    if let Ok(mut state) = runtime_state.lock() {
        for context in contexts {
            state
                .known_contexts
                .insert(context.id, context.name.clone());
        }
    }
}

fn cache_known_context(
    runtime_state: &TabRuntimeStateHandle,
    context_id: Uuid,
    name: Option<String>,
) {
    if let Ok(mut state) = runtime_state.lock() {
        state.known_contexts.insert(context_id, name);
    }
}

fn remove_known_context(runtime_state: &TabRuntimeStateHandle, context_id: Uuid) {
    if let Ok(mut state) = runtime_state.lock() {
        state.known_contexts.remove(&context_id);
    }
}

fn project_tab_order_ids(
    mut order_ids: Vec<Uuid>,
    contexts: &[ContextSummary],
    creation: &CreationOrder,
) -> Vec<Uuid> {
    let context_ids = contexts
        .iter()
        .map(|context| context.id)
        .collect::<BTreeSet<_>>();
    let mut seen = BTreeSet::new();
    order_ids.retain(|id| context_ids.contains(id) && seen.insert(*id));
    let mut known_ids = order_ids.iter().copied().collect::<BTreeSet<_>>();
    // Append missing contexts only in the returned projection, never
    // in persisted storage. `contexts` is MRU-first, so persisting
    // this fallback would reintroduce tab-order shuffling on every
    // selection. Creation/close event handlers own durable order
    // mutations; this branch is just a display safety net for contexts
    // that predate the tabs order stream. Missing contexts follow in
    // creation order, never MRU or id order (but see `CreationOrder`).
    let mut missing = contexts
        .iter()
        .filter(|context| !known_ids.contains(&context.id))
        .map(|context| context.id)
        .collect::<Vec<_>>();
    missing.sort_by_key(|id| creation.key(*id));
    for id in missing {
        if known_ids.insert(id) {
            order_ids.push(id);
        }
    }
    order_ids
}

fn workspace_order_storage_key(workspace_id: Uuid) -> bmux_plugin_sdk::StorageKey {
    storage_key(&format!("tabs.order.{}", workspace_id.simple()))
}

/// A workspace's stored order, served from the in-memory arrangement cache
/// when warm, otherwise read on the blocking pool.
async fn stored_tab_order_cached(
    states: Option<&Arc<TabsHost>>,
    caller: &impl Host,
    workspace_id: Uuid,
) -> Result<Vec<Uuid>, String> {
    if let Some(states) = states
        && let Some(order) = states.arrangement_cache.order_for_workspace(workspace_id)
    {
        return Ok(order);
    }
    let states = states.cloned();
    storage(caller, move |caller| {
        get_stored_tab_order_ids_for_workspace_cached(states.as_deref(), caller, workspace_id)
    })
    .await
}

/// Store a workspace's order, written on the blocking pool.
async fn store_tab_order(
    states: &Arc<TabsHost>,
    caller: &impl Host,
    workspace_id: Uuid,
    order_ids: Vec<Uuid>,
) -> Result<(), String> {
    let states = Arc::clone(states);
    storage(caller, move |caller| {
        set_stored_tab_order_ids_for_workspace(&states, caller, workspace_id, &order_ids)
    })
    .await
}

#[cfg(test)]
fn get_stored_tab_order_ids_for_workspace(
    caller: &impl HostRuntimeApi,
    workspace_id: Uuid,
) -> Result<Vec<Uuid>, String> {
    get_stored_tab_order_ids_for_workspace_cached(None, caller, workspace_id)
}

fn get_stored_tab_order_ids_for_workspace_cached(
    states: Option<&TabsHost>,
    caller: &impl HostRuntimeApi,
    workspace_id: Uuid,
) -> Result<Vec<Uuid>, String> {
    let orders = match states {
        Some(states) => arrangements::read_cached(states, caller)?,
        None => arrangements::read(caller)?,
    };
    if let Some(orders) = orders {
        return Ok(orders.get(&workspace_id).cloned().unwrap_or_default());
    }
    let response = caller
        .storage_get(&StorageGetRequest::new(workspace_order_storage_key(
            workspace_id,
        )))
        .map_err(|error| error.to_string())?;
    if let Some(value) = response.value {
        return parse_stored_tab_order_value(value);
    }
    if workspace_id.is_nil() {
        return get_stored_tab_order_ids(caller);
    }
    Ok(Vec::new())
}

fn parse_stored_tab_order_value(value: Vec<u8>) -> Result<Vec<Uuid>, String> {
    if let Ok(raw) = serde_json::from_slice::<Vec<String>>(&value) {
        return parse_stored_tab_order_entries(raw);
    }
    let text = String::from_utf8(value)
        .map_err(|error| format!("failed parsing stored tab order as utf8: {error}"))?;
    parse_stored_tab_order_entries(
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
    )
}

fn set_stored_tab_order_ids_for_workspace(
    states: &TabsHost,
    caller: &impl HostRuntimeApi,
    workspace_id: Uuid,
    order_ids: &[Uuid],
) -> Result<(), String> {
    if let Some(mut orders) = arrangements::read_cached(states, caller)? {
        orders.insert(workspace_id, order_ids.to_vec());
        return arrangements::write(states, caller, &orders);
    }
    caller
        .storage_set(&StorageSetRequest::new(
            workspace_order_storage_key(workspace_id),
            encode_stored_tab_order_lines(order_ids),
        ))
        .map_err(|error| error.to_string())
}

fn get_stored_tab_order_ids(caller: &impl HostRuntimeApi) -> Result<Vec<Uuid>, String> {
    let response = caller
        .storage_get(&StorageGetRequest::new(bmux_plugin_sdk::storage_key!(
            "tabs.order"
        )))
        .map_err(|error| error.to_string())?;
    let Some(value) = response.value else {
        return Ok(Vec::new());
    };
    if value.is_empty() {
        return Ok(Vec::new());
    }
    parse_stored_tab_order_value(value)
}

fn parse_stored_tab_order_entries(raw: Vec<String>) -> Result<Vec<Uuid>, String> {
    raw.into_iter()
        .map(|entry| {
            Uuid::parse_str(entry.trim())
                .map_err(|error| format!("failed parsing stored tab order UUID '{entry}': {error}"))
        })
        .collect()
}

#[cfg(test)]
fn set_stored_tab_order_ids(
    caller: &impl HostRuntimeApi,
    order_ids: &[Uuid],
) -> Result<(), String> {
    let value = encode_stored_tab_order_lines(order_ids);
    caller
        .storage_set(&StorageSetRequest::new(
            bmux_plugin_sdk::storage_key!("tabs.order"),
            value,
        ))
        .map_err(|error| error.to_string())
}

fn encode_stored_tab_order_lines(order_ids: &[Uuid]) -> Vec<u8> {
    if order_ids.is_empty() {
        return Vec::new();
    }
    let mut text = order_ids
        .iter()
        .map(Uuid::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    text.push('\n');
    text.into_bytes()
}

/// What the activation's background tasks share with the plugin: the
/// activation's host services, its settings, and the runtime state and
/// attachments providers use too.
#[derive(Clone)]
struct TabsSharedState {
    settings: Option<bmux_toml::Value>,
    caller: bmux_plugin_sdk::PluginHostServices,
    runtime_state: TabRuntimeStateHandle,
    attachments: AttachmentsHandle,
}

/// Read the zoomed pane for `session` from the pane-runtime plugin's
/// `pane-runtime-focus` state channel.
///
/// The channel is a state (watch) channel, so the current value is
/// available synchronously without a service round-trip. Returns `None`
/// when the pane-runtime plugin hasn't registered the channel yet or
/// the session isn't zoomed.
fn zoomed_pane_id_for_session(
    runtime_state: &TabRuntimeStateHandle,
    session: Uuid,
) -> Option<Uuid> {
    let (snapshot, _rx) = tab_events(runtime_state)?
        .subscribe_state::<bmux_pane_runtime_plugin_api::pane_runtime_focus::SessionFocusStateMap>(
            &bmux_pane_runtime_plugin_api::pane_runtime_focus::STATE_KIND,
        )
        .ok()?;
    snapshot.entries.get(&session)?.zoomed_pane_id
}

async fn list_catalog_with_states(
    caller: &impl Host,
    states: Option<&Arc<TabsHost>>,
) -> Result<Vec<TabEntry>, String> {
    let contexts = list_contexts(caller).await?;
    let active = current_context(caller).await?.map(|context| context.id);
    let mut client = dispatch_client(caller);
    let workspaces =
        bmux_workspaces_plugin_api::workspaces_state::client::list_workspaces(&mut client)
            .await
            .map_err(|error| error.to_string())?;
    let mut remaining: BTreeMap<_, _> = contexts
        .into_iter()
        .map(|context| (context.id, context))
        .collect();
    let mut ordered = Vec::new();
    for workspace in workspaces {
        let candidates: Vec<_> = remaining
            .values()
            .filter(|context| context_workspace_id(context) == workspace.id)
            .cloned()
            .collect();
        let stored = stored_tab_order_cached(states, caller, workspace.id).await?;
        let creation = creation_order_of_unordered(caller, &stored, &candidates).await;
        let ids = project_tab_order_ids(stored, &candidates, &creation);
        for id in ids {
            if let Some(context) = remaining.remove(&id) {
                ordered.push((context, workspace.name.clone()));
            }
        }
    }
    // Discovery must not lose live resources missing a workspace catalog entry.
    ordered.extend(remaining.into_values().map(|context| {
        let workspace = format!("unavailable-{}", context_workspace_id(&context));
        (context, workspace)
    }));
    Ok(ordered
        .into_iter()
        .enumerate()
        .map(|(index, (context, workspace))| {
            let workspace_id = context_workspace_id(&context);
            TabEntry {
                id: context.id.to_string(),
                name: context.name.unwrap_or_else(|| format!("tab-{}", index + 1)),
                active: active == Some(context.id),
                workspace,
                workspace_id,
            }
        })
        .collect())
}

#[cfg(test)]
#[allow(clippy::needless_pass_by_value)] // Test helper; owned selector from deserialized request
async fn resolve_context_selector_id(
    caller: &impl Host,
    selector: ContextSelector,
) -> Result<Uuid, String> {
    let contexts = list_contexts(caller).await?;
    resolve_context_id_from_contexts(&contexts, &selector)
}

fn parse_selector(value: &str) -> Result<ContextSelector, String> {
    if let Ok(id) = Uuid::parse_str(value) {
        return Ok(context_selector_by_id(id));
    }
    if value.trim().is_empty() {
        return Err("target must not be empty".to_string());
    }
    Ok(ContextSelector {
        id: None,
        name: Some(value.to_string()),
    })
}

fn option_value(arguments: &[String], long_name: &str) -> Option<String> {
    let long_flag = format!("--{long_name}");
    arguments
        .windows(2)
        .find_map(|chunk| (chunk[0] == long_flag).then(|| chunk[1].clone()))
}

fn has_flag(arguments: &[String], long_name: &str) -> bool {
    let long_flag = format!("--{long_name}");
    arguments.iter().any(|argument| argument == &long_flag)
}

fn positional_value(arguments: &[String]) -> Option<String> {
    positional_value_at(arguments, 0)
}

fn positional_value_at(arguments: &[String], position: usize) -> Option<String> {
    arguments
        .iter()
        .filter(|argument| !argument.starts_with('-'))
        .nth(position)
        .cloned()
}

fn parse_tab_move_placement_arg(value: &str) -> Result<TabMovePlacement, String> {
    match value.to_ascii_lowercase().as_str() {
        "before" => Ok(TabMovePlacement::Before),
        "after" => Ok(TabMovePlacement::After),
        other => Err(format!(
            "unknown move placement '{other}' (expected before/after)"
        )),
    }
}

/// Parse a `--direction` argument value from a keybinding-dispatched
/// plugin command into the `PaneDirection` enum understood by the
/// pane-runtime service requests.
fn parse_pane_direction_arg(value: &str) -> Result<PaneDirection, String> {
    match value.to_ascii_lowercase().as_str() {
        "horizontal" => Ok(PaneDirection::Horizontal),
        "vertical" => Ok(PaneDirection::Vertical),
        "left" => Ok(PaneDirection::Left),
        "right" => Ok(PaneDirection::Right),
        "up" => Ok(PaneDirection::Up),
        "down" => Ok(PaneDirection::Down),
        other => Err(format!("unknown direction '{other}'")),
    }
}

/// Parse the `--direction` of `focus-pane-in-direction` into the name the
/// pane-runtime `focus-pane` command takes: a side, or `next`/`prev` in order.
fn parse_focus_direction_arg(value: &str) -> Result<&'static str, String> {
    match value.to_ascii_lowercase().as_str() {
        "next" => Ok("next"),
        "prev" | "previous" => Ok("prev"),
        _ => focus_direction_name(parse_pane_direction_arg(value)?).ok_or_else(|| {
            "direction must be left/right/up/down/next/prev (horizontal/vertical are split-only)"
                .to_string()
        }),
    }
}

fn parse_pane_resize_direction_arg(value: &str) -> Result<PaneResizeDirection, String> {
    match value.to_ascii_lowercase().as_str() {
        "increase" => Ok(PaneResizeDirection::Increase),
        "decrease" => Ok(PaneResizeDirection::Decrease),
        "left" => Ok(PaneResizeDirection::Left),
        "right" => Ok(PaneResizeDirection::Right),
        "up" => Ok(PaneResizeDirection::Up),
        "down" => Ok(PaneResizeDirection::Down),
        other => Err(format!(
            "unknown resize direction '{other}' (expected increase/decrease/left/right/up/down)"
        )),
    }
}

fn parse_floating_move_direction_arg(value: &str) -> Result<FloatingPaneMoveDirection, String> {
    match value.to_ascii_lowercase().as_str() {
        "left" => Ok(FloatingPaneMoveDirection::Left),
        "right" => Ok(FloatingPaneMoveDirection::Right),
        "up" => Ok(FloatingPaneMoveDirection::Up),
        "down" => Ok(FloatingPaneMoveDirection::Down),
        other => Err(format!(
            "unknown floating pane move direction '{other}' (expected left/right/up/down)"
        )),
    }
}

fn parse_u16_arg(value: &str, name: &str) -> Result<u16, String> {
    value
        .parse::<u16>()
        .map_err(|_| format!("invalid --{name} value '{value}'"))
}

fn parse_i32_arg(value: &str, name: &str) -> Result<i32, String> {
    value
        .parse::<i32>()
        .map_err(|_| format!("invalid --{name} value '{value}'"))
}

fn parse_pane_id_argument(arguments: &[String]) -> Result<Uuid, String> {
    let raw = option_value(arguments, "pane-id")
        .or_else(|| option_value(arguments, "pane"))
        .or_else(|| positional_value(arguments))
        .ok_or_else(|| "missing floating pane id (pass --pane-id <uuid>)".to_string())?;
    raw.parse::<Uuid>()
        .map_err(|_| format!("invalid pane id '{raw}'"))
}

bmux_plugin_sdk::plugin!(TabsPlugin);

bmux_snapshot_runtime::serve_own_participants!(TabsPlugin, snapshot);

/// Serve a fake's synchronous `call_service_raw` through the asynchronous
/// route generated clients use: test fakes answer at once.
#[cfg(test)]
macro_rules! sync_test_service_route {
    () => {
        fn call_service_async(
            &self,
            request: bmux_plugin_sdk::HostServiceOwnedRequest,
        ) -> bmux_plugin_sdk::definition::PluginFuture<'_, bmux_plugin_sdk::Result<Vec<u8>>> {
            let response = bmux_plugin::ServiceCaller::call_service_raw(
                self,
                &request.capability,
                request.kind,
                &request.interface,
                &request.operation,
                request.payload,
            );
            Box::pin(std::future::ready(response))
        }
    };
}
#[cfg(test)]
pub(crate) use sync_test_service_route;

// The BPDL-generated interface ids exactly match the canonical strings the
// plugin manifest and typed-service dispatch expect. A regression in either
// side will surface immediately.
#[cfg(test)]
#[test]
fn interface_ids_match_bpdl_constants() {
    assert_eq!(
        bmux_tabs_plugin_api::tabs_state::INTERFACE_ID.as_str(),
        "tabs-state"
    );
    assert_eq!(
        bmux_tabs_plugin_api::tabs_commands::INTERFACE_ID.as_str(),
        "tabs-commands"
    );
    assert_eq!(
        bmux_tabs_plugin_api::tabs_personal_views::INTERFACE_ID.as_str(),
        "tabs-personal-views/v1"
    );
    assert_eq!(
        bmux_tabs_plugin_api::tabs_personal_commands::INTERFACE_ID.as_str(),
        "tabs-personal-commands/v1"
    );
    assert_eq!(
        bmux_tabs_plugin_api::tabs_personal_attachment::INTERFACE_ID.as_str(),
        "tabs-personal-attachment/v1"
    );
    assert_eq!(
        bmux_tabs_plugin_api::tabs_personal_actions::INTERFACE_ID.as_str(),
        "tabs-personal-actions/v1"
    );
    assert_eq!(
        bmux_tabs_plugin_api::tabs_personal_labels::INTERFACE_ID.as_str(),
        "tabs-personal-labels/v1"
    );
}

#[cfg(test)]
#[test]
fn rename_action_round_trips_names_through_the_action_parser() {
    let id = Uuid::from_u128(9);
    for name in [
        "plain",
        "two words",
        "quote \" and \\ slash",
        "it's",
        "--flag-like",
    ] {
        let action = bmux_keybind::parse_action(&rename_tab_by_id_action(id, name)).unwrap();
        let bmux_keybind::RuntimeAction::PluginCommand {
            plugin_id,
            command_name,
            args,
        } = action
        else {
            panic!("expected a plugin command for {name:?}");
        };
        assert_eq!(plugin_id, "bmux.tabs");
        assert_eq!(command_name, "rename-tab-by-id");
        assert_eq!(option_value(&args, "id"), Some(id.to_string()));
        assert_eq!(option_value(&args, "name").as_deref(), Some(name));
    }
}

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

        // The test router answers at once; the asynchronous route generated
        // clients use serves it the same way.
        fn invoke_async(
            &self,
            _: &bmux_plugin_runtime::InvocationScope,
            request: bmux_plugin_sdk::HostServiceOwnedRequest,
        ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>>
        {
            let response = (self.router)(
                self.plugin,
                self.caller,
                &request.capability,
                request.kind,
                &request.interface,
                &request.operation,
                request.payload,
            );
            Box::pin(std::future::ready(response))
        }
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
                let contract = <bmux_contexts_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface)
                    .or_else(|| <bmux_sessions_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface))
                    .or_else(|| <bmux_clients_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface))
                    .or_else(|| <bmux_pane_runtime_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface))
                    .or_else(|| <bmux_workspaces_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface))
                    .unwrap_or_else(|| panic!("mock service must have a declared generated contract: {interface}"));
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

    use super::*;
    use bmux_contexts_plugin_api::contexts_state::ContextSummary as SessionSummary;
    use bmux_plugin::ServiceCaller;
    use bmux_plugin_sdk::{
        ApiVersion, HostConnectionInfo, HostMetadata, HostScope, NativeServiceContext, ProviderId,
        RegisteredService, ServiceKind, ServiceRequest, decode_service_message,
        encode_service_message,
    };
    use bmux_tabs_plugin_api::tabs_commands::{self, PaneAck, PaneMutationError, TabError};
    use bmux_tabs_plugin_api::tabs_personal_commands as personal_commands;
    use bmux_tabs_plugin_api::tabs_state;
    use serde::Deserialize;
    use std::sync::Mutex;

    #[derive(Debug, Clone)]
    struct ContextCloseRequest {
        selector: ContextSelector,
        force: bool,
    }

    fn selector_by_name(name: &str) -> ContextSelector {
        ContextSelector {
            id: None,
            name: Some(name.to_string()),
        }
    }

    #[test]
    fn active_tab_pane_set_preserves_tab_session_and_pane_identity() {
        let tab_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let tab = ContextSummary {
            id: tab_id,
            name: Some("work".to_string()),
            attributes: BTreeMap::new(),
        };
        let panes = api_pane_runtime_state::SessionPaneList {
            session_id,
            panes: vec![
                api_pane_runtime_state::PaneSummary {
                    id: first,
                    name: None,
                    shell: "sh".to_string(),
                    active_command: None,
                    cwd: None,
                    focused: true,
                },
                api_pane_runtime_state::PaneSummary {
                    id: second,
                    name: None,
                    shell: "sh".to_string(),
                    active_command: None,
                    cwd: None,
                    focused: false,
                },
            ],
        };

        let result = active_tab_pane_set(&tab, Some(session_id), panes).unwrap();

        assert_eq!(result.tab_id, tab_id);
        assert_eq!(result.session_id, session_id);
        assert_eq!(result.pane_ids, vec![first, second]);
    }

    #[test]
    fn active_tab_pane_set_rejects_missing_or_mismatched_session() {
        let session_id = Uuid::new_v4();
        let tab = ContextSummary {
            id: Uuid::new_v4(),
            name: None,
            attributes: BTreeMap::new(),
        };
        let panes = api_pane_runtime_state::SessionPaneList {
            session_id,
            panes: Vec::new(),
        };

        assert_eq!(
            active_tab_pane_set(&tab, None, panes.clone()),
            Err(ActiveTabPaneQueryError::NoSelectedSession)
        );
        assert!(matches!(
            active_tab_pane_set(&tab, Some(Uuid::new_v4()), panes),
            Err(ActiveTabPaneQueryError::Failed { .. })
        ));
    }

    #[test]
    fn focus_directions_reach_the_runtime_as_sides_or_order() {
        assert_eq!(focus_direction_name(PaneDirection::Left), Some("left"));
        assert_eq!(focus_direction_name(PaneDirection::Up), Some("up"));
        assert_eq!(focus_direction_name(PaneDirection::Right), Some("right"));
        assert_eq!(focus_direction_name(PaneDirection::Down), Some("down"));
        assert_eq!(focus_direction_name(PaneDirection::Horizontal), None);
        assert_eq!(focus_direction_name(PaneDirection::Vertical), None);

        for direction in ["left", "right", "up", "down", "next", "prev"] {
            assert_eq!(parse_focus_direction_arg(direction), Ok(direction));
        }
        assert_eq!(parse_focus_direction_arg("Previous"), Ok("prev"));
        for direction in ["horizontal", "vertical", "sideways"] {
            assert!(parse_focus_direction_arg(direction).is_err());
        }
    }

    /// Create an explicit host fixture that answers the typed cross-
    /// plugin service calls tabs-plugin makes through
    /// `KernelOps`'s context/session helpers. Tests that exercise
    /// `invoke_service`-style service dispatch keep the returned
    /// guard alive for the duration of the test.
    ///
    /// The router captures `deny_close`/`deny_create` flags the tests
    /// use to simulate the contexts plugin rejecting a command.
    #[allow(
        clippy::too_many_lines,
        clippy::result_large_err,
        clippy::items_after_statements,
        clippy::redundant_clone
    )]
    fn install_context_test_router(deny_create: bool, deny_close: bool) -> InvocationTestHost {
        use bmux_plugin::test_support::TestServiceRouter;
        let selected = Mutex::new(Uuid::from_u128(1));
        let router: TestServiceRouter = std::sync::Arc::new(
            move |_caller_plugin,
                  _caller_client,
                  _capability,
                  _kind,
                  interface,
                  operation,
                  payload| {
                match (interface, operation) {
                    ("contexts-state", "list-contexts") => {
                        let contexts: Vec<
                            bmux_contexts_plugin_api::contexts_state::ContextSummary,
                        > = ["alpha", "beta"]
                            .into_iter()
                            .enumerate()
                            .map(|(index, name)| {
                                bmux_contexts_plugin_api::contexts_state::ContextSummary {
                                    id: Uuid::from_u128(index as u128 + 1),
                                    name: Some(name.to_string()),
                                    attributes: BTreeMap::new(),
                                }
                            })
                            .collect();
                        encode_service_message(&contexts)
                    }
                    ("contexts-state", "current-context") => {
                        let selected_id = *selected.lock().unwrap();
                        let context: Option<
                            bmux_contexts_plugin_api::contexts_state::ContextSummary,
                        > = Some(bmux_contexts_plugin_api::contexts_state::ContextSummary {
                            id: selected_id,
                            name: Some(
                                if selected_id == Uuid::from_u128(1) {
                                    "alpha"
                                } else {
                                    "beta"
                                }
                                .to_string(),
                            ),
                            attributes: BTreeMap::new(),
                        });
                        encode_service_message(&context)
                    }
                    ("contexts-commands", "create-context") => {
                        if deny_create {
                            let err: Result<
                                bmux_contexts_plugin_api::contexts_commands::ContextAck,
                                bmux_contexts_plugin_api::contexts_commands::CreateContextError,
                            > = Err(
                                bmux_contexts_plugin_api::contexts_commands::CreateContextError::Failed {
                                    reason: "session policy denied for this operation".to_string(),
                                },
                            );
                            return encode_service_message(&err);
                        }
                        #[derive(Deserialize)]
                        struct Args {
                            name: Option<String>,
                            #[serde(default)]
                            #[allow(dead_code)]
                            attributes: BTreeMap<String, String>,
                        }
                        let request: Args = decode_service_message(&payload)?;
                        let name_for_deny = request.name.as_deref();
                        if name_for_deny == Some("deny") {
                            let err: Result<
                                bmux_contexts_plugin_api::contexts_commands::ContextAck,
                                bmux_contexts_plugin_api::contexts_commands::CreateContextError,
                            > = Err(
                                bmux_contexts_plugin_api::contexts_commands::CreateContextError::Failed {
                                    reason: "session policy denied for this operation".to_string(),
                                },
                            );
                            return encode_service_message(&err);
                        }
                        let ok: Result<
                            bmux_contexts_plugin_api::contexts_commands::ContextAck,
                            bmux_contexts_plugin_api::contexts_commands::CreateContextError,
                        > = Ok(bmux_contexts_plugin_api::contexts_commands::ContextAck {
                            id: Uuid::new_v4(),
                            session_id: None,
                        });
                        encode_service_message(&ok)
                    }
                    ("contexts-commands", "close-context") => {
                        if deny_close {
                            let err: Result<
                                bmux_contexts_plugin_api::contexts_commands::ContextAck,
                                bmux_contexts_plugin_api::contexts_commands::CloseContextError,
                            > = Err(
                                bmux_contexts_plugin_api::contexts_commands::CloseContextError::Failed {
                                    reason: "session policy denied for this operation".to_string(),
                                },
                            );
                            return encode_service_message(&err);
                        }
                        let ok: Result<
                            bmux_contexts_plugin_api::contexts_commands::ContextAck,
                            bmux_contexts_plugin_api::contexts_commands::CloseContextError,
                        > = Ok(bmux_contexts_plugin_api::contexts_commands::ContextAck {
                            id: Uuid::new_v4(),
                            session_id: None,
                        });
                        encode_service_message(&ok)
                    }
                    ("contexts-commands", "select-context") => {
                        let request: contexts_commands::client::SelectContextRequest =
                            decode_service_message(&payload)?;
                        let id = request.selector.id.expect("switch resolves a context ID");
                        *selected.lock().unwrap() = id;
                        let ok: Result<
                            bmux_contexts_plugin_api::contexts_commands::ContextAck,
                            bmux_contexts_plugin_api::contexts_commands::SelectContextError,
                        > = Ok(bmux_contexts_plugin_api::contexts_commands::ContextAck {
                            id,
                            session_id: None,
                        });
                        encode_service_message(&ok)
                    }
                    // Storage operations for tests.
                    ("storage-query/v1", "get") => {
                        encode_service_message(&bmux_plugin_sdk::StorageGetResponse { value: None })
                    }
                    ("storage-command/v1", "set")
                    | ("volatile-state-command/v1", "set" | "clear") => encode_service_message(&()),
                    ("volatile-state-query/v1", "get") => {
                        encode_service_message(&bmux_plugin_sdk::VolatileStateGetResponse {
                            value: None,
                        })
                    }
                    _ => Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                        operation: "tabs_test_router",
                    }),
                }
            },
        );
        InvocationTestHost(checked_test_router(router))
    }

    fn service_test_context(
        host: Option<&InvocationTestHost>,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
        capability: &str,
        kind: ServiceKind,
    ) -> NativeServiceContext {
        let host_services = vec![
            RegisteredService {
                capability: HostScope::new("bmux.contexts.read").expect("capability should parse"),
                kind: ServiceKind::Query,
                interface_id: "contexts-state".to_string(),
                provider: ProviderId::Host,
            },
            RegisteredService {
                capability: HostScope::new("bmux.contexts.write").expect("capability should parse"),
                kind: ServiceKind::Command,
                interface_id: "contexts-commands".to_string(),
                provider: ProviderId::Host,
            },
            RegisteredService {
                capability: HostScope::new("bmux.clients.read").expect("capability should parse"),
                kind: ServiceKind::Query,
                interface_id: "clients-state".to_string(),
                provider: ProviderId::Host,
            },
            RegisteredService {
                capability: HostScope::new("bmux.storage").expect("capability should parse"),
                kind: ServiceKind::Query,
                interface_id: "storage-query/v1".to_string(),
                provider: ProviderId::Host,
            },
            RegisteredService {
                capability: HostScope::new("bmux.storage").expect("capability should parse"),
                kind: ServiceKind::Command,
                interface_id: "storage-command/v1".to_string(),
                provider: ProviderId::Host,
            },
            RegisteredService {
                capability: HostScope::new("bmux.storage").expect("capability should parse"),
                kind: ServiceKind::Query,
                interface_id: "volatile-state-query/v1".to_string(),
                provider: ProviderId::Host,
            },
            RegisteredService {
                capability: HostScope::new("bmux.storage").expect("capability should parse"),
                kind: ServiceKind::Command,
                interface_id: "volatile-state-command/v1".to_string(),
                provider: ProviderId::Host,
            },
        ];

        NativeServiceContext {
            host_service_port: host.map(|host| host.port("bmux.tabs", Some(Uuid::from_u128(99)))),
            plugin_id: "bmux.tabs".to_string(),
            request: ServiceRequest {
                caller_plugin_id: "test.caller".to_string(),
                service: RegisteredService {
                    capability: HostScope::new(capability).expect("capability should parse"),
                    kind,
                    interface_id: interface_id.to_string(),
                    provider: ProviderId::Plugin("bmux.tabs".to_string()),
                },
                operation: operation.to_string(),
                payload,
            },
            required_capabilities: [
                "bmux.commands".to_string(),
                "bmux.contexts.read".to_string(),
                "bmux.contexts.write".to_string(),
                "bmux.clients.read".to_string(),
                "bmux.storage".to_string(),
            ]
            .into(),
            provided_capabilities: ["bmux.tabs.read".to_string(), "bmux.tabs.write".to_string()]
                .into(),
            services: host_services.into(),
            available_capabilities: [
                "bmux.contexts.read".to_string(),
                "bmux.contexts.write".to_string(),
                "bmux.clients.read".to_string(),
                "bmux.storage".to_string(),
            ]
            .into(),
            enabled_plugins: ["bmux.tabs".to_string()].into(),
            plugin_search_roots: ["/plugins".to_string()].into(),
            host: HostMetadata {
                product_name: "bmux".to_string(),
                product_version: "0.1.0".to_string(),
                plugin_api_version: ApiVersion::new(1, 0),
                plugin_abi_version: ApiVersion::new(1, 0),
            },
            connection: HostConnectionInfo {
                config_dir: "/config".to_string(),
                config_dir_candidates: vec!["/config".to_string()],
                runtime_dir: "/runtime".to_string(),
                data_dir: "/data".to_string(),
                state_dir: "/state".to_string(),
            },
            settings: None,
            plugin_settings_map: BTreeMap::new().into(),
            caller_client_id: None,
            cancellation: bmux_plugin_sdk::CancellationToken::default(),
            host_kernel_bridge: None,
        }
    }

    /// A shared mock host: generated-client calls and storage work hold
    /// clones of it, so every clone records into the same state.
    #[derive(Clone)]
    struct MockHost(std::sync::Arc<MockHostState>);

    impl std::ops::Deref for MockHost {
        type Target = MockHostState;

        fn deref(&self) -> &MockHostState {
            &self.0
        }
    }

    struct MockHostState {
        sessions: Vec<SessionSummary>,
        fail_create: bool,
        fail_kill: bool,
        fail_current_client: bool,
        current_client_id: Uuid,
        selected_session_id: Mutex<Option<Uuid>>,
        /// The client's visit history, newest first, as the contexts
        /// plugin records it on every selection.
        visits: Mutex<Vec<Uuid>>,
        mru_context_ids: Mutex<Vec<Uuid>>,
        created_contexts: Mutex<Vec<SessionSummary>>,
        creates: Mutex<Vec<Option<String>>>,
        kills: Mutex<Vec<ContextCloseRequest>>,
        killed_workspaces: Mutex<Vec<Uuid>>,
        selects: Mutex<Vec<Uuid>>,
        renames: Mutex<Vec<(Uuid, String)>>,
        storage: Mutex<BTreeMap<String, Vec<u8>>>,
        creation_order: MockCreationOrder,
    }

    /// Whether the mock answers `contexts-creation-order-v1`.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum MockCreationOrder {
        /// Rejected, like a provider without it: ids order unordered tabs.
        Unreported,
        /// The sessions, then created contexts, in that order.
        Reported,
    }

    impl MockHost {
        fn with_sessions(sessions: Vec<SessionSummary>) -> Self {
            Self::from_state(MockHostState {
                current_client_id: Uuid::new_v4(),
                selected_session_id: Mutex::new(sessions.first().map(|session| session.id)),
                visits: Mutex::new(
                    sessions
                        .first()
                        .map(|session| session.id)
                        .into_iter()
                        .collect(),
                ),
                mru_context_ids: Mutex::new(sessions.iter().map(|session| session.id).collect()),
                created_contexts: Mutex::new(Vec::new()),
                sessions,
                fail_create: false,
                fail_kill: false,
                fail_current_client: false,
                creates: Mutex::new(Vec::new()),
                kills: Mutex::new(Vec::new()),
                killed_workspaces: Mutex::new(Vec::new()),
                selects: Mutex::new(Vec::new()),
                renames: Mutex::new(Vec::new()),
                storage: Mutex::new(BTreeMap::new()),
                creation_order: MockCreationOrder::Unreported,
            })
        }

        fn with_client_query_failure() -> Self {
            let sessions = sample_sessions();
            Self::from_state(MockHostState {
                current_client_id: Uuid::new_v4(),
                selected_session_id: Mutex::new(sessions.first().map(|session| session.id)),
                visits: Mutex::new(
                    sessions
                        .first()
                        .map(|session| session.id)
                        .into_iter()
                        .collect(),
                ),
                mru_context_ids: Mutex::new(sessions.iter().map(|session| session.id).collect()),
                created_contexts: Mutex::new(Vec::new()),
                sessions,
                fail_create: false,
                fail_kill: false,
                fail_current_client: true,
                creates: Mutex::new(Vec::new()),
                kills: Mutex::new(Vec::new()),
                killed_workspaces: Mutex::new(Vec::new()),
                selects: Mutex::new(Vec::new()),
                renames: Mutex::new(Vec::new()),
                storage: Mutex::new(BTreeMap::new()),
                creation_order: MockCreationOrder::Unreported,
            })
        }

        fn with_failures(fail_create: bool, fail_kill: bool, _fail_pane_list: bool) -> Self {
            let sessions = sample_sessions();
            Self::from_state(MockHostState {
                current_client_id: Uuid::new_v4(),
                selected_session_id: Mutex::new(sessions.first().map(|session| session.id)),
                visits: Mutex::new(
                    sessions
                        .first()
                        .map(|session| session.id)
                        .into_iter()
                        .collect(),
                ),
                mru_context_ids: Mutex::new(sessions.iter().map(|session| session.id).collect()),
                created_contexts: Mutex::new(Vec::new()),
                sessions,
                fail_create,
                fail_kill,
                fail_current_client: false,
                creates: Mutex::new(Vec::new()),
                kills: Mutex::new(Vec::new()),
                killed_workspaces: Mutex::new(Vec::new()),
                selects: Mutex::new(Vec::new()),
                renames: Mutex::new(Vec::new()),
                storage: Mutex::new(BTreeMap::new()),
                creation_order: MockCreationOrder::Unreported,
            })
        }

        /// [`Self::with_sessions`], answering creation order.
        fn reporting_creation_order(sessions: Vec<SessionSummary>) -> Self {
            let host = Self::with_sessions(sessions);
            let mut state = std::sync::Arc::try_unwrap(host.0)
                .unwrap_or_else(|_| unreachable!("a fresh mock host has one owner"));
            state.creation_order = MockCreationOrder::Reported;
            Self::from_state(state)
        }

        fn from_state(state: MockHostState) -> Self {
            Self(std::sync::Arc::new(state))
        }

        fn record_visit(&self, id: Uuid) {
            let mut visits = self.visits.lock().unwrap();
            visits.retain(|visit| *visit != id);
            visits.insert(0, id);
        }
    }

    impl ServiceCaller for MockHost {
        crate::sync_test_service_route!();

        #[allow(
            clippy::too_many_lines,
            clippy::items_after_statements,
            clippy::redundant_clone
        )]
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
                let contract = <bmux_contexts_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface_id).or_else(|| <bmux_sessions_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface_id)).or_else(|| <bmux_clients_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface_id)).or_else(|| <bmux_workspaces_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface_id)).expect("generated mock contract");
                bmux_plugin_sdk::service_contract::decode_for(interface_id, contract, &payload)?
                    .to_vec()
            } else {
                payload
            };
            // This mock preserves the ServiceCaller error ABI by value.
            #[allow(clippy::result_large_err)]
            let mock_response = || -> bmux_plugin_sdk::Result<Vec<u8>> {
                match (interface_id, operation) {
                    ("workspaces-commands", "kill-workspace") => {
                        use bmux_workspaces_plugin_api::workspaces_commands as commands;
                        let request: commands::client::KillWorkspaceRequest =
                            decode_service_message(&payload)?;
                        let id = request.selector.id.expect("closed by id");
                        self.killed_workspaces.lock().unwrap().push(id);
                        encode_service_message(&Ok::<_, commands::WorkspaceCommandError>(
                            commands::WorkspaceAck {
                                id,
                                selected_context_id: None,
                            },
                        ))
                    }
                    ("workspaces-state", "current-workspace") => {
                        let selected = *self.selected_session_id.lock().unwrap();
                        let workspace = self
                            .sessions
                            .iter()
                            .find(|entry| Some(entry.id) == selected)
                            .map(|context| {
                                bmux_workspaces_plugin_api::workspaces_state::WorkspaceSummary {
                                    id: context_workspace_id(context),
                                    name: "test workspace".to_string(),
                                    tab_ids: Vec::new(),
                                    active: true,
                                }
                            });
                        encode_service_message(&workspace)
                    }
                    // Typed contexts-plugin-api interfaces (the canonical
                    // cross-plugin dispatch path used by KernelOps after
                    // the `Request::*Context*` IPC variants were retired).
                    ("contexts-state", "list-contexts") => {
                        let mru_ids = self
                            .mru_context_ids
                            .lock()
                            .expect("mru context lock should succeed")
                            .clone();
                        let mut all_sessions = self.sessions.clone();
                        all_sessions.extend(
                            self.created_contexts
                                .lock()
                                .expect("created contexts lock should succeed")
                                .iter()
                                .cloned(),
                        );
                        let mut by_id = all_sessions
                            .iter()
                            .cloned()
                            .map(|context| (context.id, context))
                            .collect::<BTreeMap<_, _>>();
                        let mut contexts = Vec::with_capacity(by_id.len());
                        for context_id in mru_ids {
                            if let Some(context) = by_id.remove(&context_id) {
                                contexts.push(context);
                            }
                        }
                        contexts.extend(by_id.into_values());
                        let typed: Vec<bmux_contexts_plugin_api::contexts_state::ContextSummary> =
                            contexts;
                        encode_service_message(&typed)
                    }
                    ("contexts-visits-v1", "list-visits") => {
                        let visits: Result<Vec<Uuid>, String> =
                            Ok(self.visits.lock().unwrap().clone());
                        encode_service_message(&visits)
                    }
                    ("contexts-creation-order-v1", "list-creation-order")
                        if self.creation_order == MockCreationOrder::Reported =>
                    {
                        // Like the contexts plugin: the given sessions, then
                        // created ones, in the order they came to exist.
                        let created = self
                            .created_contexts
                            .lock()
                            .expect("created contexts lock should succeed")
                            .clone();
                        let orders: Vec<
                            bmux_contexts_plugin_api::contexts_creation_order_v1::ContextCreationOrder,
                        > = self
                            .sessions
                            .iter()
                            .chain(created.iter())
                            .zip(0..)
                            .map(|(context, creation_order)| {
                                bmux_contexts_plugin_api::contexts_creation_order_v1::ContextCreationOrder {
                                    context_id: context.id,
                                    creation_order: Some(creation_order),
                                }
                            })
                            .collect();
                        encode_service_message(&orders)
                    }
                    ("contexts-state", "current-context") => {
                        let current_context_id = *self
                            .selected_session_id
                            .lock()
                            .expect("selected context lock should succeed");
                        let typed: Option<
                            bmux_contexts_plugin_api::contexts_state::ContextSummary,
                        > = current_context_id.and_then(|id| {
                            self.sessions.iter().find(|entry| entry.id == id).cloned()
                        });
                        encode_service_message(&typed)
                    }
                    ("contexts-commands", "create-context") => {
                        if self.fail_create {
                            let err: Result<
                            bmux_contexts_plugin_api::contexts_commands::ContextAck,
                            bmux_contexts_plugin_api::contexts_commands::CreateContextError,
                        > = Err(
                            bmux_contexts_plugin_api::contexts_commands::CreateContextError::Failed {
                                reason: "mock create failure".to_string(),
                            },
                        );
                            return encode_service_message(&err);
                        }
                        #[derive(Deserialize)]
                        struct Args {
                            name: Option<String>,
                            #[serde(default)]
                            #[allow(dead_code)]
                            attributes: BTreeMap<String, String>,
                        }
                        let request: Args = decode_service_message(&payload)?;
                        self.creates
                            .lock()
                            .expect("create log lock should succeed")
                            .push(request.name.clone());
                        let created_id = Uuid::new_v4();
                        self.created_contexts
                            .lock()
                            .expect("created contexts lock should succeed")
                            .push(SessionSummary {
                                id: created_id,
                                name: request.name.clone(),
                                attributes: BTreeMap::new(),
                            });
                        {
                            let mut mru_context_ids = self
                                .mru_context_ids
                                .lock()
                                .expect("mru context lock should succeed");
                            mru_context_ids.retain(|id| *id != created_id);
                            mru_context_ids.insert(0, created_id);
                        }
                        *self
                            .selected_session_id
                            .lock()
                            .expect("selected session lock should succeed") = Some(created_id);
                        self.record_visit(created_id);
                        let ok: Result<
                            bmux_contexts_plugin_api::contexts_commands::ContextAck,
                            bmux_contexts_plugin_api::contexts_commands::CreateContextError,
                        > = Ok(bmux_contexts_plugin_api::contexts_commands::ContextAck {
                            id: created_id,
                            session_id: None,
                        });
                        encode_service_message(&ok)
                    }
                    ("contexts-commands", "close-context") => {
                        if self.fail_kill {
                            let err: Result<
                            bmux_contexts_plugin_api::contexts_commands::ContextAck,
                            bmux_contexts_plugin_api::contexts_commands::CloseContextError,
                        > = Err(
                            bmux_contexts_plugin_api::contexts_commands::CloseContextError::Failed {
                                reason: "mock kill failure".to_string(),
                            },
                        );
                            return encode_service_message(&err);
                        }
                        #[derive(Deserialize)]
                        struct SelectorPayload {
                            id: Option<Uuid>,
                            name: Option<String>,
                        }
                        #[derive(Deserialize)]
                        struct Args {
                            selector: SelectorPayload,
                            #[serde(default)]
                            force: bool,
                        }
                        let request: Args = decode_service_message(&payload)?;
                        let resolved_id = request
                            .selector
                            .id
                            .or_else(|| {
                                request.selector.name.as_ref().and_then(|name| {
                                    self.sessions
                                        .iter()
                                        .find(|session| {
                                            session.name.as_deref() == Some(name.as_str())
                                        })
                                        .map(|session| session.id)
                                })
                            })
                            .unwrap_or_else(Uuid::new_v4);
                        self.kills
                            .lock()
                            .expect("kill log lock should succeed")
                            .push(ContextCloseRequest {
                                selector: request
                                    .selector
                                    .id
                                    .map(context_selector_by_id)
                                    .or_else(|| {
                                        request.selector.name.clone().map(|name| ContextSelector {
                                            id: None,
                                            name: Some(name),
                                        })
                                    })
                                    .unwrap_or_else(|| context_selector_by_id(resolved_id)),
                                force: request.force,
                            });
                        let ok: Result<
                            bmux_contexts_plugin_api::contexts_commands::ContextAck,
                            bmux_contexts_plugin_api::contexts_commands::CloseContextError,
                        > = Ok(bmux_contexts_plugin_api::contexts_commands::ContextAck {
                            id: resolved_id,
                            session_id: None,
                        });
                        encode_service_message(&ok)
                    }
                    ("contexts-commands", "rename-context") => {
                        #[derive(Deserialize)]
                        struct RenameSelectorPayload {
                            id: Option<Uuid>,
                            name: Option<String>,
                        }
                        #[derive(Deserialize)]
                        struct RenameArgs {
                            selector: RenameSelectorPayload,
                            name: String,
                        }
                        let request: RenameArgs = decode_service_message(&payload)?;
                        let id = match (request.selector.id, request.selector.name.as_ref()) {
                            (Some(id), _) => id,
                            (None, Some(name)) => self
                                .sessions
                                .iter()
                                .find(|session| session.name.as_deref() == Some(name.as_str()))
                                .map(|session| session.id)
                                .ok_or_else(|| bmux_plugin_sdk::PluginError::ServiceProtocol {
                                    details: "mock rename target not found".to_string(),
                                })?,
                            (None, None) => {
                                return Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                                    details: "mock rename missing selector".to_string(),
                                });
                            }
                        };
                        self.renames
                            .lock()
                            .expect("renames lock should succeed")
                            .push((id, request.name.clone()));
                        let ok: Result<
                            bmux_contexts_plugin_api::contexts_commands::ContextAck,
                            bmux_contexts_plugin_api::contexts_commands::RenameContextError,
                        > = Ok(bmux_contexts_plugin_api::contexts_commands::ContextAck {
                            id,
                            session_id: None,
                        });
                        encode_service_message(&ok)
                    }
                    ("contexts-commands", "select-context") => {
                        if self.fail_kill {
                            let err: Result<
                            bmux_contexts_plugin_api::contexts_commands::ContextAck,
                            bmux_contexts_plugin_api::contexts_commands::SelectContextError,
                        > = Err(
                            bmux_contexts_plugin_api::contexts_commands::SelectContextError::Denied {
                                reason: "mock select failure".to_string(),
                            },
                        );
                            return encode_service_message(&err);
                        }
                        #[derive(Deserialize)]
                        struct SelectorPayload {
                            id: Option<Uuid>,
                            name: Option<String>,
                        }
                        #[derive(Deserialize)]
                        struct Args {
                            selector: SelectorPayload,
                        }
                        let request: Args = decode_service_message(&payload)?;
                        let selected = match (request.selector.id, request.selector.name.as_ref()) {
                            (Some(id), _) => {
                                let exists = self.sessions.iter().any(|session| session.id == id)
                                    || self
                                        .created_contexts
                                        .lock()
                                        .expect("created contexts lock should succeed")
                                        .iter()
                                        .any(|context| context.id == id);
                                if !exists {
                                    return Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                                        details: "mock select target not found".to_string(),
                                    });
                                }
                                id
                            }
                            (None, Some(name)) => self
                                .sessions
                                .iter()
                                .find(|session| session.name.as_deref() == Some(name.as_str()))
                                .map(|session| session.id)
                                .ok_or_else(|| bmux_plugin_sdk::PluginError::ServiceProtocol {
                                    details: "mock select target not found".to_string(),
                                })?,
                            (None, None) => {
                                return Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                                    details: "mock select missing selector".to_string(),
                                });
                            }
                        };
                        *self
                            .selected_session_id
                            .lock()
                            .expect("selected session lock should succeed") = Some(selected);
                        self.record_visit(selected);
                        {
                            let mut mru_context_ids = self
                                .mru_context_ids
                                .lock()
                                .expect("mru context lock should succeed");
                            mru_context_ids.retain(|id| *id != selected);
                            mru_context_ids.insert(0, selected);
                        }
                        self.selects
                            .lock()
                            .expect("select log lock should succeed")
                            .push(selected);
                        let ok: Result<
                            bmux_contexts_plugin_api::contexts_commands::ContextAck,
                            bmux_contexts_plugin_api::contexts_commands::SelectContextError,
                        > = Ok(bmux_contexts_plugin_api::contexts_commands::ContextAck {
                            id: selected,
                            session_id: None,
                        });
                        encode_service_message(&ok)
                    }
                    // Each of the mock's tabs runs a session of its own id.
                    ("sessions-state", "list-sessions") => {
                        let sessions: Vec<_> = self
                            .sessions
                            .iter()
                            .map(|session| {
                                bmux_sessions_plugin_api::sessions_state::SessionSummary {
                                    id: session.id,
                                    name: session.name.clone(),
                                    client_count: 0,
                                }
                            })
                            .collect();
                        encode_service_message(&sessions)
                    }
                    ("contexts-bindings-v1", "list-session-bindings") => {
                        let bindings: Vec<_> = self
                            .sessions
                            .iter()
                            .map(|session| {
                                bmux_contexts_plugin_api::contexts_bindings_v1::ContextSessionBinding {
                                    context_id: session.id,
                                    session_id: session.id,
                                }
                            })
                            .collect();
                        encode_service_message(&bindings)
                    }
                    ("clients-state", "current-client") => {
                        if self.fail_current_client {
                            return Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                                details: "mock current client failure".to_string(),
                            });
                        }
                        let selected_session_id = *self
                            .selected_session_id
                            .lock()
                            .expect("selected session lock should succeed");
                        let summary = bmux_clients_plugin_api::clients_state::ClientSummary {
                            id: self.current_client_id,
                            selected_session_id,
                            selected_context_id: None,
                            following_client_id: None,
                            following_global: false,
                        };
                        let result: Result<
                            bmux_clients_plugin_api::clients_state::ClientSummary,
                            bmux_clients_plugin_api::clients_state::ClientQueryError,
                        > = Ok(summary);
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
                        encode_service_message(&bmux_plugin_sdk::StorageGetResponse { value })
                    }
                    ("storage-command/v1", "set") => {
                        let request: StorageSetRequest = decode_service_message(&payload)?;
                        self.storage
                            .lock()
                            .expect("storage lock should succeed")
                            .insert(request.key.to_string(), request.value);
                        encode_service_message(&())
                    }
                    _ => Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                        operation: "mock_service",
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
            Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                operation: "mock_execute_kernel_request",
            })
        }
    }

    fn sample_sessions() -> Vec<SessionSummary> {
        vec![
            SessionSummary {
                id: Uuid::new_v4(),
                name: Some("alpha".to_string()),
                attributes: BTreeMap::new(),
            },
            SessionSummary {
                id: Uuid::new_v4(),
                name: Some("beta".to_string()),
                attributes: BTreeMap::new(),
            },
        ]
    }

    fn sample_sessions_three() -> Vec<SessionSummary> {
        vec![
            SessionSummary {
                id: Uuid::new_v4(),
                name: Some("alpha".to_string()),
                attributes: BTreeMap::new(),
            },
            SessionSummary {
                id: Uuid::new_v4(),
                name: Some("beta".to_string()),
                attributes: BTreeMap::new(),
            },
            SessionSummary {
                id: Uuid::new_v4(),
                name: Some("gamma".to_string()),
                attributes: BTreeMap::new(),
            },
        ]
    }

    fn seed_tab_order(host: &MockHost, sessions: &[SessionSummary]) {
        let ids = sessions
            .iter()
            .map(|session| session.id)
            .collect::<Vec<_>>();
        set_stored_tab_order_ids(host, &ids).expect("seed tab order should succeed");
    }

    fn runtime_state() -> TabRuntimeStateHandle {
        TabRuntimeStateHandle::default()
    }

    #[switchy_async::test]
    async fn ordering_reads_preserve_partial_restore_and_observe_durable_updates() {
        let sessions = sample_sessions_three();
        let host = MockHost::with_sessions(sessions.clone());
        seed_tab_order(&host, &sessions);

        let contexts = list_contexts(&host).await.unwrap();
        let original: Vec<_> = sessions.iter().map(|session| session.id).collect();
        let storage_before = host.storage.lock().unwrap().clone();
        assert_eq!(
            resolve_tab_order_ids(&host, &contexts[..1]).await.unwrap(),
            vec![contexts[0].id]
        );
        assert_eq!(
            resolve_tab_order_ids(&host, &[]).await.unwrap(),
            [] as [switchy_uuid::Uuid; 0]
        );
        assert_eq!(*host.storage.lock().unwrap(), storage_before);
        assert_eq!(
            resolve_tab_order_ids(&host, &contexts).await.unwrap(),
            original
        );
        let reversed: Vec<_> = original.into_iter().rev().collect();
        set_stored_tab_order_ids_for_workspace(
            &Arc::new(TabsHost::default()),
            &host,
            Uuid::nil(),
            &reversed,
        )
        .unwrap();
        assert_eq!(
            resolve_tab_order_ids(&host, &contexts).await.unwrap(),
            reversed
        );
    }

    #[switchy_async::test]
    async fn ordering_is_workspace_scoped_even_with_shared_runtime_and_mru_input() {
        let host = MockHost::with_sessions(sample_sessions_three());
        let mut contexts = list_contexts(&host).await.unwrap();
        let workspace = Uuid::from_u128(42);
        contexts[1]
            .attributes
            .insert("workspace".to_string(), workspace.to_string());
        let first = contexts[0].id;
        let second = contexts[1].id;
        let third = contexts[2].id;
        set_stored_tab_order_ids_for_workspace(
            &Arc::new(TabsHost::default()),
            &host,
            Uuid::nil(),
            &[third, first],
        )
        .unwrap();
        set_stored_tab_order_ids_for_workspace(
            &Arc::new(TabsHost::default()),
            &host,
            workspace,
            &[second],
        )
        .unwrap();

        contexts.reverse();
        assert_eq!(
            resolve_tab_order_ids(&host, &contexts).await.unwrap(),
            vec![third, first, second]
        );
        assert_eq!(
            resolve_tab_order_ids(&host, &contexts[1..2]).await.unwrap(),
            vec![second]
        );
        assert_eq!(
            resolve_tab_order_ids(&host, &contexts).await.unwrap(),
            vec![third, first, second]
        );
    }

    #[switchy_async::test]
    async fn create_preserves_manual_order_across_restart() {
        let sessions = sample_sessions_three();
        let host = MockHost::with_sessions(sessions.clone());
        let ids: Vec<_> = sessions.iter().rev().map(|session| session.id).collect();
        set_stored_tab_order_ids_for_workspace(
            &Arc::new(TabsHost::default()),
            &host,
            Uuid::nil(),
            &ids,
        )
        .unwrap();
        let ack = create_tab(&host, &runtime_state(), Some("new".to_string()))
            .await
            .unwrap();
        let new_id = Uuid::parse_str(ack.id.as_deref().unwrap()).unwrap();
        let mut expected = ids;
        expected.push(new_id);
        assert_eq!(
            get_stored_tab_order_ids_for_workspace(&host, Uuid::nil()).unwrap(),
            expected
        );
    }

    #[test]
    fn canonical_arrangements_override_legacy_and_round_trip_absent_resources() {
        let host = MockHost::with_sessions(sample_sessions());
        let absent = Uuid::from_u128(999);
        let workspace = Uuid::from_u128(42);
        let orders = BTreeMap::from([(workspace, vec![absent]), (Uuid::nil(), vec![])]);
        arrangements::write(&Arc::new(TabsHost::default()), &host, &orders).unwrap();
        set_stored_tab_order_ids(&host, &[Uuid::from_u128(1)]).unwrap();
        assert_eq!(
            get_stored_tab_order_ids_for_workspace(&host, Uuid::nil()).unwrap(),
            [] as [switchy_uuid::Uuid; 0]
        );
        assert_eq!(arrangements::read(&host).unwrap(), Some(orders));
        let replacement = BTreeMap::from([(workspace, vec![Uuid::from_u128(1000), absent])]);
        arrangements::write(&Arc::new(TabsHost::default()), &host, &replacement).unwrap();
        assert_eq!(arrangements::read(&host).unwrap(), Some(replacement));
    }

    #[switchy_async::test]
    async fn pending_transfer_survives_order_mutation_and_snapshot_round_trip() {
        let host = MockHost::with_sessions(sample_sessions());
        let context = Uuid::from_u128(99);
        let workspace = Uuid::from_u128(42);
        let state = arrangements::State {
            orders: BTreeMap::from([(workspace, vec![context])]),
            pending: BTreeMap::from([(context, workspace)]),
        };
        arrangements::write_state(&host, &state).unwrap();
        set_stored_tab_order_ids_for_workspace(
            &Arc::new(TabsHost::default()),
            &host,
            Uuid::nil(),
            &[],
        )
        .unwrap();
        let restored = arrangements::read_state(&host).unwrap().unwrap();
        assert_eq!(restored.pending, state.pending);
        assert_eq!(restored.orders[&workspace], vec![context]);
        // Missing resources during restore leave durable intent untouched.
        recover_tab_placements(&Arc::new(TabsHost::default()), &host)
            .await
            .unwrap();
        assert_eq!(
            arrangements::read_state(&host).unwrap().unwrap().pending,
            state.pending
        );
    }

    #[switchy_async::test]
    async fn canonical_close_removes_references_from_unlisted_workspaces() {
        let host = MockHost::with_sessions(sample_sessions());
        let id = Uuid::from_u128(99);
        arrangements::write(
            &Arc::new(TabsHost::default()),
            &host,
            &BTreeMap::from([(Uuid::from_u128(42), vec![id])]),
        )
        .unwrap();
        remove_context_from_all_workspace_orders(&Arc::new(TabsHost::default()), &host, id)
            .await
            .unwrap();
        assert_eq!(
            arrangements::read(&host).unwrap().unwrap()[&Uuid::from_u128(42)],
            Vec::<Uuid>::new()
        );
    }

    /// Taken for no panes, a failed read would be the status board's first
    /// one, and every bell rung before the next would look new.
    #[switchy_async::test]
    async fn a_failed_signals_read_is_not_an_empty_one() {
        type Reply = Result<Vec<api_pane_runtime_state::PaneSignals>, PaneStateError>;
        use api_pane_runtime_state::PaneStateError;
        let read = |reply: Reply| {
            let router: bmux_plugin::test_support::TestServiceRouter =
                Arc::new(move |_, _, _, _, _, _, _| encode_service_message(&reply));
            InvocationTestHost(checked_test_router(router)).port("bmux.tabs", None)
        };
        let no_panes = read(Ok(Vec::new()));
        assert_eq!(pane_signals(&no_panes).await, Some(Vec::new()));
        let not_ready = read(Err(PaneStateError::SessionNotFound));
        assert_eq!(pane_signals(&not_ready).await, None);
    }

    #[switchy_async::test]
    async fn list_tabs_projects_sessions_and_marks_first_active() {
        let sessions = sample_sessions();
        let host = MockHost::with_sessions(sessions.clone());

        seed_tab_order(&host, &sessions);
        let tabs = list_tabs(&host, None, ActiveMarking::Caller)
            .await
            .expect("list should succeed");

        assert_eq!(tabs.len(), 2);
        assert!(tabs[0].active);
        assert!(!tabs[1].active);
        assert_eq!(tabs[0].name, "alpha");
        assert_eq!(tabs[1].name, "beta");
    }

    #[switchy_async::test]
    async fn list_tabs_filters_by_session_selector() {
        let sessions = sample_sessions();
        let beta_id = sessions[1].id;
        let host = MockHost::with_sessions(sessions);

        let beta = session_scope::named(&host, "beta").await.unwrap();
        let by_name = list_tabs(&host, Some(beta), ActiveMarking::Caller)
            .await
            .expect("list by name should succeed");
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].name, "beta");

        let by_id = session_scope::named(&host, &beta_id.to_string())
            .await
            .unwrap();
        let by_id = list_tabs(&host, Some(by_id), ActiveMarking::Caller)
            .await
            .expect("list by id should succeed");
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].id, beta_id.to_string());
    }

    #[switchy_async::test]
    async fn rename_tab_by_id_targets_the_requested_tab() {
        let sessions = sample_sessions_three();
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);
        // Current tab is the first; rename the third instead.
        let target = sessions[2].id;

        let ack = rename_tab_by_id(&host, &runtime_state, target, "renamed")
            .await
            .expect("rename by id should succeed");

        assert!(ack.ok);
        let renames = host.renames.lock().expect("renames lock").clone();
        assert_eq!(renames.as_slice(), &[(target, "renamed".to_string())]);
    }

    #[switchy_async::test]
    async fn rename_tab_by_id_rejects_unknown_tab() {
        let sessions = sample_sessions();
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);

        let error = rename_tab_by_id(&host, &runtime_state, Uuid::new_v4(), "nope")
            .await
            .expect_err("unknown tab should fail");

        assert!(error.contains("unknown tab"), "{error}");
        assert!(
            host.renames.lock().expect("renames lock").is_empty(),
            "no rename should be issued"
        );
    }

    #[switchy_async::test]
    async fn rename_tab_by_id_rejects_blank_names() {
        let sessions = sample_sessions();
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);

        for blank in ["", "   ", "\t"] {
            let error = rename_tab_by_id(&host, &runtime_state, sessions[0].id, blank)
                .await
                .expect_err("blank name should fail");
            assert!(error.contains("must not be empty"), "{error}");
        }
        assert!(host.renames.lock().expect("renames lock").is_empty());
    }

    #[switchy_async::test]
    async fn rename_tab_by_id_trims_surrounding_whitespace() {
        let sessions = sample_sessions();
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);

        let _ = rename_tab_by_id(&host, &runtime_state, sessions[1].id, "  spaced  ")
            .await
            .expect("rename should succeed");

        let renames = host.renames.lock().expect("renames lock").clone();
        assert_eq!(
            renames.as_slice(),
            &[(sessions[1].id, "spaced".to_string())]
        );
    }

    #[switchy_async::test]
    async fn rename_tab_renames_the_current_tab() {
        let sessions = sample_sessions_three();
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);

        let _ = rename_tab(&host, &runtime_state, "current")
            .await
            .expect("rename should succeed");

        let renames = host.renames.lock().expect("renames lock").clone();
        assert_eq!(renames.len(), 1);
        assert_eq!(renames[0].1, "current");
    }

    #[switchy_async::test]
    async fn list_tabs_uses_tab_prefix_for_unnamed_contexts() {
        let sessions = vec![
            SessionSummary {
                id: Uuid::new_v4(),
                name: None,
                attributes: BTreeMap::new(),
            },
            SessionSummary {
                id: Uuid::new_v4(),
                name: None,
                attributes: BTreeMap::new(),
            },
        ];
        let host = MockHost::with_sessions(sessions.clone());

        seed_tab_order(&host, &sessions);

        let tabs = list_tabs(&host, None, ActiveMarking::Caller)
            .await
            .expect("list should succeed");
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].name, "tab-1");
        assert_eq!(tabs[1].name, "tab-2");
    }

    #[switchy_async::test]
    async fn resolve_session_id_finds_name_and_id() {
        let sessions = sample_sessions();
        let alpha_id = sessions[0].id;
        let host = MockHost::with_sessions(sessions);

        let resolved_name = resolve_context_selector_id(&host, selector_by_name("alpha"))
            .await
            .expect("resolve by name should succeed");
        assert_eq!(resolved_name, alpha_id);

        let resolved_id = resolve_context_selector_id(&host, context_selector_by_id(alpha_id))
            .await
            .expect("resolve by id should succeed");
        assert_eq!(resolved_id, alpha_id);
    }

    #[test]
    fn pane_indexes_count_from_one() {
        let ids = [Uuid::new_v4(), Uuid::new_v4()];
        let panes = ids.map(|id| api_pane_runtime_state::PaneSummary {
            id,
            name: None,
            shell: "sh".into(),
            active_command: None,
            cwd: None,
            focused: false,
        });
        assert_eq!(pane_at_index(&panes, 0), None);
        assert_eq!(pane_at_index(&panes, 1), Some(ids[0]));
        assert_eq!(pane_at_index(&panes, 2), Some(ids[1]));
        assert_eq!(pane_at_index(&panes, 3), None);
        assert_eq!(pane_at_index(&panes, u32::MAX), None);
    }

    #[switchy_async::test]
    async fn explicit_invalid_pane_selector_never_becomes_active_target() {
        let host = MockHost::with_sessions(Vec::new());
        let session = Uuid::new_v4();
        assert_eq!(
            resolve_target_pane_id(&host, session, None).await.unwrap(),
            None
        );
        for selector in [
            Selector {
                id: None,
                name: None,
                index: None,
            },
            Selector {
                id: None,
                name: Some("missing".into()),
                index: None,
            },
            Selector {
                id: Some(Uuid::new_v4()),
                name: None,
                index: Some(0),
            },
        ] {
            assert!(validate_directory_split_target(Some(&selector)).is_err());
        }
        let id = Uuid::new_v4();
        let empty = Selector {
            id: None,
            name: None,
            index: None,
        };
        assert_eq!(
            resolve_target_pane_id(&host, session, Some(&empty))
                .await
                .unwrap(),
            None
        );
        let legacy = Selector {
            id: Some(id),
            name: None,
            index: Some(0),
        };
        assert_eq!(
            resolve_target_pane_id(&host, session, Some(&legacy))
                .await
                .unwrap(),
            Some(id)
        );
        assert_eq!(
            resolve_target_pane_id(&host, session, Some(&selector_by_id(id)))
                .await
                .unwrap(),
            Some(id)
        );
    }

    #[switchy_async::test]
    async fn directory_aware_split_requires_target_before_resolving_directory() {
        let host = MockHost::with_sessions(Vec::new());
        let session = selector_by_id(Uuid::new_v4());
        for policy in [
            cwd::DirectoryPolicy::Home,
            cwd::DirectoryPolicy::SourcePane {
                fallback: cwd::DirectoryFallback::Home,
            },
        ] {
            let error = split_pane_with_policy(
                &host,
                &TabRuntimeStateHandle::default(),
                Some(&session),
                None,
                PaneDirection::Horizontal,
                None,
                &policy,
            )
            .await
            .expect_err("missing attachment-local target must fail before service lookup");
            assert_eq!(
                error,
                "directory-aware split requires an explicit attachment-local target"
            );
        }
    }

    #[test]
    fn parse_selector_rejects_blank_values() {
        let error = parse_selector("   ").expect_err("blank selector should fail");
        assert!(error.contains("must not be empty"));
    }

    #[test]
    fn normalize_tab_name_rejects_blank_values() {
        let error = normalize_tab_name("  \t  ").expect_err("blank names should be rejected");
        assert!(error.contains("must not be empty"));
    }

    #[switchy_async::test]
    async fn create_tab_calls_session_create() {
        let sessions = sample_sessions();
        let first_id = sessions[0].id;
        let host = MockHost::with_sessions(sessions);
        let runtime_state = runtime_state();
        let ack = create_tab(&host, &runtime_state, Some("dev".to_string()))
            .await
            .expect("create should succeed");
        assert!(ack.ok);
        let created_id = ack.id.expect("create should return context id");
        let created_id = Uuid::parse_str(&created_id).expect("created id should be uuid");
        let persisted_order = get_stored_tab_order_ids_for_workspace(&host, Uuid::nil())
            .expect("order should be durable");
        assert!(persisted_order.contains(&first_id));
        assert_eq!(persisted_order.last(), Some(&created_id));
        let creates: Vec<_> = host
            .creates
            .lock()
            .expect("create log lock should succeed")
            .clone();
        assert_eq!(creates.as_slice(), &[Some("dev".to_string())]);
    }

    #[switchy_async::test]
    async fn create_tab_seeds_current_context_before_new_context() {
        let sessions = sample_sessions();
        let first_id = sessions[0].id;
        let host = MockHost::with_sessions(sessions);
        let runtime_state = runtime_state();

        let ack = create_tab(&host, &runtime_state, None)
            .await
            .expect("create should succeed");
        let created_id =
            Uuid::parse_str(ack.id.as_deref().expect("create should return context id"))
                .expect("created id should be uuid");

        let persisted_order = get_stored_tab_order_ids_for_workspace(&host, Uuid::nil())
            .expect("order should be durable");
        assert!(persisted_order.contains(&first_id));
        assert_eq!(persisted_order.last(), Some(&created_id));

        let tabs = list_tabs(&host, None, ActiveMarking::Caller)
            .await
            .expect("list should succeed");
        let ids = tabs.iter().map(|tab| tab.id.as_str()).collect::<Vec<_>>();
        let first_text = first_id.to_string();
        let created_text = created_id.to_string();
        assert!(ids.contains(&first_text.as_str()));
        assert_eq!(ids.last(), Some(&created_text.as_str()));
    }

    #[switchy_async::test]
    async fn create_tab_assigns_next_tab_name_when_name_is_missing() {
        let sessions = vec![
            SessionSummary {
                id: Uuid::new_v4(),
                name: Some("tab-1".to_string()),
                attributes: BTreeMap::new(),
            },
            SessionSummary {
                id: Uuid::new_v4(),
                name: Some("tab-3".to_string()),
                attributes: BTreeMap::new(),
            },
        ];
        let host = MockHost::with_sessions(sessions);
        let runtime_state = runtime_state();

        let ack = create_tab(&host, &runtime_state, None)
            .await
            .expect("create should succeed");
        assert!(ack.ok);
        assert!(ack.id.is_some());
        let creates: Vec<_> = host
            .creates
            .lock()
            .expect("create log lock should succeed")
            .clone();
        assert_eq!(creates.as_slice(), &[Some("tab-2".to_string())]);
    }

    #[switchy_async::test]
    async fn kill_all_tabs_calls_kill_for_each_session() {
        let host = MockHost::with_sessions(sample_sessions());
        let runtime_state = runtime_state();
        let ack = kill_all_tabs(&host, &runtime_state, None, true)
            .await
            .expect("kill all should succeed");
        assert!(ack.ok);
        let (kill_count, all_force) = {
            let kills = host.kills.lock().expect("kill log lock should succeed");
            (kills.len(), kills.iter().all(|request| request.force))
        };
        assert_eq!(kill_count, 2);
        assert!(all_force);
    }

    #[switchy_async::test]
    async fn kill_tab_passes_selector_and_force_local() {
        let host = MockHost::with_sessions(sample_sessions());
        let target = host
            .sessions
            .first()
            .expect("sample sessions should exist")
            .id;

        let runtime_state = runtime_state();
        let ack = kill_tab(&host, &runtime_state, context_selector_by_id(target), true)
            .await
            .expect("kill should succeed");
        assert!(ack.ok);
        let target_text = target.to_string();
        assert_eq!(ack.id.as_deref(), Some(target_text.as_str()));

        let (kill_count, first_matches_target, first_force) = {
            let kills = host.kills.lock().expect("kill log lock should succeed");
            (
                kills.len(),
                kills.first().is_some_and(|k| k.selector.id == Some(target)),
                kills.first().is_some_and(|k| k.force),
            )
        };
        assert_eq!(kill_count, 1);
        assert!(first_matches_target);
        assert!(first_force);
    }

    #[switchy_async::test]
    async fn switch_tab_requires_target_context_to_exist() {
        let host = MockHost::with_sessions(sample_sessions());
        let runtime_state = runtime_state();
        let error = switch_tab(
            &host,
            &runtime_state,
            context_selector_by_id(Uuid::new_v4()),
        )
        .await
        .expect_err("switch should fail when context is missing");
        assert!(error.contains("not found"));
    }

    #[switchy_async::test]
    async fn switch_tab_returns_selected_session_id() {
        let sessions = sample_sessions();
        let target_id = sessions[1].id;
        let host = MockHost::with_sessions(sessions);
        let runtime_state = runtime_state();

        let ack = switch_tab(&host, &runtime_state, context_selector_by_id(target_id))
            .await
            .expect("switch should succeed");
        assert!(ack.ok);
        let target_text = target_id.to_string();
        assert_eq!(ack.id.as_deref(), Some(target_text.as_str()));

        let selects: Vec<_> = host
            .selects
            .lock()
            .expect("select log lock should succeed")
            .clone();
        assert_eq!(selects.as_slice(), &[target_id]);
    }

    #[switchy_async::test]
    async fn switch_tab_succeeds_when_current_client_query_fails() {
        let host = MockHost::with_client_query_failure();
        let target_id = host
            .sessions
            .get(1)
            .expect("sample sessions should include second item")
            .id;
        let runtime_state = runtime_state();

        let ack = switch_tab(&host, &runtime_state, context_selector_by_id(target_id))
            .await
            .expect("switch should succeed even if current client query fails");
        assert!(ack.ok);
        let target_text = target_id.to_string();
        assert_eq!(ack.id.as_deref(), Some(target_text.as_str()));
    }

    #[switchy_async::test]
    async fn next_tab_selects_second_session() {
        let sessions = sample_sessions();
        let target_id = sessions[1].id;
        let host = MockHost::with_sessions(sessions.clone());
        seed_tab_order(&host, &sessions);
        let runtime_state = runtime_state();

        let ack = cycle_tab(&host, &runtime_state, TabCycleDirection::Next, None)
            .await
            .expect("next tab should succeed");
        assert!(ack.ok);
        let target_text = target_id.to_string();
        assert_eq!(ack.id.as_deref(), Some(target_text.as_str()));
    }

    #[switchy_async::test]
    async fn prev_tab_selects_last_session() {
        let sessions = vec![
            SessionSummary {
                id: Uuid::new_v4(),
                name: Some("alpha".to_string()),
                attributes: BTreeMap::new(),
            },
            SessionSummary {
                id: Uuid::new_v4(),
                name: Some("beta".to_string()),
                attributes: BTreeMap::new(),
            },
            SessionSummary {
                id: Uuid::new_v4(),
                name: Some("gamma".to_string()),
                attributes: BTreeMap::new(),
            },
        ];
        let target_id = sessions[2].id;
        let host = MockHost::with_sessions(sessions.clone());
        seed_tab_order(&host, &sessions);
        let runtime_state = runtime_state();

        let ack = cycle_tab(&host, &runtime_state, TabCycleDirection::Previous, None)
            .await
            .expect("previous tab should succeed");
        assert!(ack.ok);
        let target_text = target_id.to_string();
        assert_eq!(ack.id.as_deref(), Some(target_text.as_str()));
    }

    #[switchy_async::test]
    async fn cycle_tab_follows_stable_order_when_mru_updates() {
        let sessions = sample_sessions_three();
        let first_id = sessions[0].id;
        let second_id = sessions[1].id;
        let third_id = sessions[2].id;
        let host = MockHost::with_sessions(sessions.clone());
        seed_tab_order(&host, &sessions);
        let runtime_state = runtime_state();

        let next = cycle_tab(&host, &runtime_state, TabCycleDirection::Next, None)
            .await
            .expect("next tab should succeed");
        let second_text = second_id.to_string();
        assert_eq!(next.id.as_deref(), Some(second_text.as_str()));

        let next_again = cycle_tab(&host, &runtime_state, TabCycleDirection::Next, None)
            .await
            .expect("second next tab should succeed");
        let third_text = third_id.to_string();
        assert_eq!(next_again.id.as_deref(), Some(third_text.as_str()));

        let previous = cycle_tab(&host, &runtime_state, TabCycleDirection::Previous, None)
            .await
            .expect("previous tab should succeed");
        assert_eq!(previous.id.as_deref(), Some(second_text.as_str()));

        let selects = host
            .selects
            .lock()
            .expect("select log lock should succeed")
            .clone();
        assert_eq!(selects, vec![second_id, third_id, second_id]);

        let stored_order = get_stored_tab_order_ids(&host).expect("order lookup should succeed");
        assert_eq!(stored_order, vec![first_id, second_id, third_id]);
    }

    #[switchy_async::test]
    async fn list_tabs_keeps_stable_order_after_switches() {
        let sessions = sample_sessions_three();
        let first_id = sessions[0].id;
        let second_id = sessions[1].id;
        let third_id = sessions[2].id;
        let host = MockHost::with_sessions(sessions.clone());
        seed_tab_order(&host, &sessions);
        let runtime_state = runtime_state();

        let _ = cycle_tab(&host, &runtime_state, TabCycleDirection::Next, None)
            .await
            .expect("next tab should succeed");

        let tabs = list_tabs(&host, None, ActiveMarking::Caller)
            .await
            .expect("list should succeed");
        assert_eq!(tabs.len(), 3);
        let tab_ids = tabs.iter().map(|tab| tab.id.as_str()).collect::<Vec<_>>();
        let first_text = first_id.to_string();
        let second_text = second_id.to_string();
        let third_text = third_id.to_string();
        assert_eq!(
            tab_ids,
            vec![
                first_text.as_str(),
                second_text.as_str(),
                third_text.as_str()
            ]
        );
        assert!(tabs.iter().any(|tab| tab.active && tab.id == second_text));
    }

    #[switchy_async::test]
    async fn empty_tab_order_initializes_to_deterministic_order_not_mru() {
        let first_id = Uuid::from_u128(1);
        let second_id = Uuid::from_u128(2);
        let third_id = Uuid::from_u128(3);
        let sessions = vec![
            SessionSummary {
                id: third_id,
                name: Some("gamma".to_string()),
                attributes: BTreeMap::new(),
            },
            SessionSummary {
                id: first_id,
                name: Some("alpha".to_string()),
                attributes: BTreeMap::new(),
            },
            SessionSummary {
                id: second_id,
                name: Some("beta".to_string()),
                attributes: BTreeMap::new(),
            },
        ];
        let host = MockHost::with_sessions(sessions);
        *host
            .mru_context_ids
            .lock()
            .expect("mru context lock should succeed") = vec![third_id, second_id, first_id];

        let tabs = list_tabs(&host, None, ActiveMarking::Caller)
            .await
            .expect("list should succeed");
        let ids = tabs.iter().map(|tab| tab.id.as_str()).collect::<Vec<_>>();
        let first_text = first_id.to_string();
        let second_text = second_id.to_string();
        let third_text = third_id.to_string();
        assert_eq!(
            ids,
            vec![
                first_text.as_str(),
                second_text.as_str(),
                third_text.as_str()
            ]
        );

        let stored_order = get_stored_tab_order_ids_for_workspace(&host, Uuid::nil())
            .expect("workspace order lookup should succeed");
        assert!(
            stored_order.is_empty(),
            "listing must not commit a projection"
        );

        *host
            .mru_context_ids
            .lock()
            .expect("mru context lock should succeed") = vec![second_id, third_id, first_id];

        let tabs = list_tabs(&host, None, ActiveMarking::Caller)
            .await
            .expect("second list should succeed");
        let ids = tabs.iter().map(|tab| tab.id.as_str()).collect::<Vec<_>>();
        assert_eq!(
            ids,
            vec![
                first_text.as_str(),
                second_text.as_str(),
                third_text.as_str()
            ]
        );
    }

    #[switchy_async::test]
    async fn last_tab_requires_alternate_session() {
        let sessions = vec![SessionSummary {
            id: Uuid::new_v4(),
            name: Some("solo".to_string()),
            attributes: BTreeMap::new(),
        }];
        let host = MockHost::with_sessions(sessions);
        let runtime_state = runtime_state();
        let error = cycle_tab(&host, &runtime_state, TabCycleDirection::Last, None)
            .await
            .expect_err("last tab should require alternate session");
        assert!(error.contains("no alternate tab"));
    }

    #[switchy_async::test]
    async fn last_tab_selects_recorded_previous_session() {
        let sessions = sample_sessions();
        let target_id = sessions[0].id;
        let host = MockHost::with_sessions(sessions);
        let runtime_state = runtime_state();
        let client = Some(Uuid::new_v4());

        let _ = cycle_tab(&host, &runtime_state, TabCycleDirection::Next, client)
            .await
            .expect("next tab should succeed");

        let ack = cycle_tab(&host, &runtime_state, TabCycleDirection::Last, client)
            .await
            .expect("last tab should use remembered selection");

        assert!(ack.ok);
        let target_text = target_id.to_string();
        assert_eq!(ack.id.as_deref(), Some(target_text.as_str()));
    }

    #[switchy_async::test]
    async fn caller_less_last_tab_has_no_previous_tab() {
        let host = MockHost::with_sessions(sample_sessions());
        let runtime_state = runtime_state();

        cycle_tab(&host, &runtime_state, TabCycleDirection::Next, None)
            .await
            .expect("a caller-less switch still switches");
        let error = cycle_tab(&host, &runtime_state, TabCycleDirection::Last, None)
            .await
            .expect_err("no client means no previous tab");
        assert!(error.contains("no previously active tab"));
    }

    #[switchy_async::test]
    async fn last_tab_history_survives_workspace_round_trips() {
        {
            let client = Uuid::new_v4();
            let client_id = Some(client);
            let workspace_a = Uuid::new_v4();
            let workspace_b = Uuid::new_v4();
            let sessions: Vec<_> = [workspace_a, workspace_a, workspace_b, workspace_b]
                .into_iter()
                .map(|workspace| SessionSummary {
                    id: Uuid::new_v4(),
                    name: None,
                    attributes: BTreeMap::from([("workspace".to_string(), workspace.to_string())]),
                })
                .collect();
            let ids: Vec<_> = sessions.iter().map(|session| session.id).collect();
            let host = MockHost::with_sessions(sessions);
            let runtime = runtime_state();

            // Workspace selection uses the contexts service directly; it does
            // not run a tab navigation command.
            let restore_workspace = async |target| {
                select_context(&host, context_selector_by_id(target))
                    .await
                    .unwrap();
            };
            for (target, workspace_switch) in [
                (ids[1], false),
                (ids[2], true),
                (ids[3], false),
                (ids[1], true),
            ] {
                if workspace_switch {
                    restore_workspace(target).await;
                } else {
                    switch_tab(&host, &runtime, context_selector_by_id(target))
                        .await
                        .unwrap();
                }
            }
            for expected in [ids[0], ids[1], ids[0]] {
                let ack = cycle_tab(&host, &runtime, TabCycleDirection::Last, client_id)
                    .await
                    .unwrap();
                assert_eq!(ack.id, Some(expected.to_string()));
            }
            restore_workspace(ids[3]).await;
            let ack = cycle_tab(&host, &runtime, TabCycleDirection::Last, client_id)
                .await
                .unwrap();
            assert_eq!(ack.id, Some(ids[2].to_string()));
        }
    }

    #[switchy_async::test]
    async fn create_tab_propagates_host_error() {
        let host = MockHost::with_failures(true, false, false);
        let runtime_state = runtime_state();
        let error = create_tab(&host, &runtime_state, Some("dev".to_string()))
            .await
            .expect_err("create should surface host failure");
        assert!(error.contains("mock create failure"), "error was: {error}");
    }

    #[switchy_async::test]
    async fn kill_tab_propagates_host_error() {
        let host = MockHost::with_failures(false, true, false);
        let runtime_state = runtime_state();
        let error = kill_tab(&host, &runtime_state, selector_by_name("alpha"), false)
            .await
            .expect_err("kill should surface host failure");
        assert!(error.contains("mock kill failure"));
    }

    #[switchy_async::test]
    async fn kill_all_tabs_propagates_host_error() {
        let host = MockHost::with_failures(false, true, false);
        let runtime_state = runtime_state();
        let error = kill_all_tabs(&host, &runtime_state, None, true)
            .await
            .expect_err("kill all should fail on host error");
        assert!(error.contains("mock kill failure"));
    }

    #[switchy_async::test]
    async fn switch_tab_propagates_context_select_error() {
        let host = MockHost::with_failures(false, true, false);
        let target = host
            .sessions
            .first()
            .expect("sample sessions should exist")
            .id;
        let runtime_state = runtime_state();
        let error = switch_tab(&host, &runtime_state, context_selector_by_id(target))
            .await
            .expect_err("switch should fail when select fails");
        assert!(error.contains("mock select failure"), "error was: {error}");
    }

    #[switchy_async::test]
    async fn served_new_returns_ack_with_id() {
        let router = install_context_test_router(false, false);
        let plugin = TabsPlugin::default();
        let context = service_test_context(
            Some(&router),
            "tabs-commands",
            "new-tab",
            encode_service_message(&tabs_commands::client::NewTabRequest {
                name: Some("ok".to_string()),
            })
            .expect("request should encode"),
            "bmux.tabs.write",
            ServiceKind::Command,
        );

        let response = plugin.serve(context).await;
        assert!(
            response.error.is_none(),
            "unexpected error: {:?}",
            response.error
        );
        let result: Result<TabAck, TabError> =
            decode_service_message(&response.payload).expect("result should decode");
        let ack = result.expect("new-tab should succeed");
        assert!(ack.ok);
        assert!(ack.id.is_some());
    }

    #[switchy_async::test]
    async fn served_new_tab_directory_requires_spawn_service_without_legacy_fallback() {
        let router = install_context_test_router(false, false);
        let plugin = TabsPlugin::default().with_settings(Some(
            bmux_toml::from_str("[cwd.new_tab]\nsource = 'path'\npath = '/execution/project'\n")
                .unwrap(),
        ));
        let context = service_test_context(
            Some(&router),
            "tabs-commands",
            "new-tab",
            encode_service_message(&tabs_commands::client::NewTabRequest {
                name: Some("directory-aware".into()),
            })
            .unwrap(),
            "bmux.tabs.write",
            ServiceKind::Command,
        );
        let response = plugin.serve(context).await;
        assert!(response.error.is_none(), "{:?}", response.error);
        let result: Result<TabAck, TabError> = decode_service_message(&response.payload).unwrap();
        assert!(
            matches!(result, Err(TabError::Failed { reason }) if reason.contains("contexts-spawn-v1"))
        );
    }

    #[switchy_async::test]
    async fn served_new_surfaces_denied_error() {
        let router = install_context_test_router(false, false);
        let plugin = TabsPlugin::default();
        let context = service_test_context(
            Some(&router),
            "tabs-commands",
            "new-tab",
            encode_service_message(&tabs_commands::client::NewTabRequest {
                name: Some("deny".to_string()),
            })
            .expect("request should encode"),
            "bmux.tabs.write",
            ServiceKind::Command,
        );

        let response = plugin.serve(context).await;
        assert!(response.error.is_none());
        let result: Result<TabAck, TabError> =
            decode_service_message(&response.payload).expect("result should decode");
        let error = result.expect_err("expected tab error");
        assert!(
            matches!(error, TabError::Failed { reason } if reason.contains("session policy denied"))
        );
    }

    #[switchy_async::test]
    async fn served_switch_returns_ack_with_selected_id() {
        let router = install_context_test_router(false, false);
        let plugin = TabsPlugin::default();
        let context = service_test_context(
            Some(&router),
            "tabs-commands",
            "switch-tab",
            encode_service_message(&tabs_commands::client::SwitchTabRequest {
                target: "alpha".to_string(),
            })
            .expect("request should encode"),
            "bmux.tabs.write",
            ServiceKind::Command,
        );

        let response = plugin.serve(context).await;
        assert!(
            response.error.is_none(),
            "unexpected error: {:?}",
            response.error
        );
        let result: Result<TabAck, TabError> =
            decode_service_message(&response.payload).expect("result should decode");
        let ack = result.expect("switch-tab should succeed");
        assert!(ack.ok);
        assert!(ack.id.is_some_and(|id| !id.is_empty()));
    }

    async fn installed_switch_request(
        resources: &bmux_plugin::AttachPresentationResources,
        target: Uuid,
    ) -> Vec<u8> {
        let endpoint = bmux_plugin::AttachInputEndpoint {
            capability: "bmux.tab_bar.input".into(),
            interface_id: "presentation-input".into(),
            operation: "handle-input".into(),
        };
        let mut event = bmux_plugin::AttachInputEvent {
            click_count: 0,
            target: Some(bmux_plugin::AttachInputTarget {
                surface: "strip".into(),
                region: format!("tab:{target}"),
                revision: 0,
                key: None,
            }),
            hook_id: format!("bmux.tab_bar:strip:tab:{target}"),
            event_kind: "pointer".into(),
            phase: "down".into(),
            button: Some("right".into()),
            key: None,
            col: None,
            row: None,
            wheel_delta: 0,
            modifiers: bmux_plugin::AttachInputModifiers::default(),
            focused_pane: None,
            hovered_pane: None,
            screen_col: None,
            screen_row: None,
            allocation: None,
        };
        assert!(
            resources
                .input
                .invoke(&endpoint, &event)
                .await
                .unwrap()
                .consumed
        );
        let revision = resources
            .surfaces
            .owner_snapshot("bmux.tab_bar")
            .unwrap()
            .revision;
        resources.input.committed(&endpoint, revision);
        event.event_kind = "key".into();
        event.phase = "press".into();
        event.key = Some("enter".into());
        let result = resources.input.invoke(&endpoint, &event).await.unwrap();
        assert!(result.consumed && result.release_capture);
        let invocation = result.service_invocation.unwrap();
        assert_eq!(invocation.endpoint.operation, "switch-tab");
        invocation.payload
    }

    fn installed_strip_ops(
        resources: &bmux_plugin::AttachPresentationResources,
    ) -> Vec<bmux_plugin::RenderOp> {
        // The strip publishes keyed items (and may publish plain ops).
        resources
            .surfaces
            .surfaces()
            .into_iter()
            .flat_map(|surface| {
                surface
                    .ops
                    .into_iter()
                    .chain(
                        surface
                            .items
                            .into_iter()
                            .filter_map(|item| match item.item {
                                bmux_plugin::RenderLayerItem::Op(op) => Some(op),
                                bmux_plugin::RenderLayerItem::Graphic(_)
                                | bmux_plugin::RenderLayerItem::Embed(_)
                                | bmux_plugin::RenderLayerItem::Picture(_) => None,
                            }),
                    )
            })
            .collect()
    }

    /// Serve one contexts invocation with a real contexts plugin over
    /// `state`. Routers run synchronously, so the plugin's async provider
    /// runs on a runtime of its own.
    fn serve_contexts(
        state: &Arc<bmux_snapshot_runtime::SavedState<bmux_contexts_plugin::ContextState>>,
        context: NativeServiceContext,
    ) -> bmux_plugin_sdk::ServiceResponse {
        let plugin = bmux_contexts_plugin::ContextsPlugin::with_state(Arc::clone(state));
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    switchy_async::runtime::Builder::new_current_thread()
                        .build()
                        .expect("contexts runtime")
                        .block_on(plugin.serve(context))
                })
                .join()
                .expect("contexts service thread")
        })
    }

    #[allow(clippy::result_large_err)] // TestServiceRouter requires the SDK's unboxed PluginError.
    fn real_context_router() -> (
        InvocationTestHost,
        Arc<bmux_snapshot_runtime::SavedState<bmux_contexts_plugin::ContextState>>,
        [Uuid; 2],
    ) {
        let client = bmux_session_models::ClientId(Uuid::from_u128(99));
        let mut state = bmux_contexts_plugin::ContextState::default();
        let alpha = state
            .create(client, Some("alpha".into()), BTreeMap::new())
            .id;
        let beta = state
            .create(client, Some("beta".into()), BTreeMap::new())
            .id;
        let state = Arc::new(bmux_snapshot_runtime::SavedState::new(state));
        let served_state = Arc::clone(&state);
        let router = InvocationTestHost(checked_test_router(Arc::new(
            move |_, _, capability, kind, interface, operation, payload| {
                if interface.starts_with("contexts-") {
                    let mut context =
                        service_test_context(None, interface, operation, payload, capability, kind);
                    context.plugin_id = "bmux.contexts".into();
                    context.caller_client_id = Some(client.0);
                    let response = serve_contexts(&served_state, context);
                    assert!(response.error.is_none(), "{:?}", response.error);
                    Ok(response.payload)
                } else if interface == "storage-query/v1" {
                    encode_service_message(&bmux_plugin_sdk::StorageGetResponse { value: None })
                } else if interface == "volatile-state-query/v1" {
                    encode_service_message(&bmux_plugin_sdk::VolatileStateGetResponse {
                        value: None,
                    })
                } else if matches!(
                    interface,
                    "storage-command/v1" | "volatile-state-command/v1"
                ) {
                    encode_service_message(&())
                } else {
                    Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                        operation: "real_context_router",
                    })
                }
            },
        )));
        (router, state, [alpha, beta])
    }

    fn assert_selected_context(
        state: &bmux_snapshot_runtime::SavedState<bmux_contexts_plugin::ContextState>,
        expected: Uuid,
    ) {
        assert_eq!(
            state
                .read()
                .unwrap()
                .selected_by_client
                .get(&bmux_session_models::ClientId(Uuid::from_u128(99))),
            Some(&expected)
        );
    }

    async fn dispatch_tab_over_transport(
        router: &InvocationTestHost,
        events: &Arc<bmux_plugin::EventBus>,
        payload: Vec<u8>,
    ) -> Vec<u8> {
        use bmux_ipc::transport::ErasedIpcStream;
        use bmux_ipc::{Envelope, EnvelopeKind, Request, Response, ResponsePayload};
        let (client_stream, server_stream) = switchy_async::io::duplex(8192);
        let server = async move {
            let mut stream = ErasedIpcStream::new(Box::new(server_stream));
            for step in 0..2 {
                let envelope = stream.recv_envelope().await.unwrap();
                let request: Request = bmux_ipc::decode(&envelope.payload).unwrap();
                let response = if step == 0 {
                    let Request::Hello { contract, .. } = request else {
                        panic!("expected hello")
                    };
                    ResponsePayload::HelloNegotiated {
                        negotiated: bmux_ipc::NegotiatedProtocol {
                            wire_epoch: contract.wire_epoch,
                            revision: contract.revisions.max,
                            capabilities: Vec::new(),
                        },
                    }
                } else {
                    let Request::InvokeService {
                        capability,
                        interface_id,
                        operation,
                        payload,
                        ..
                    } = request
                    else {
                        panic!("expected invocation")
                    };
                    // Mirror the checked export boundary: resolve the actual
                    // provider contract and accept it before decoding or effects.
                    let contract = <bmux_tabs_plugin_api::Contract as
                        bmux_plugin_sdk::PluginContract>::service_contract_for(&interface_id)
                        .expect("tabs provider declares the routed interface");
                    let payload = bmux_plugin_sdk::service_contract::decode_for(
                        &interface_id,
                        contract,
                        &payload,
                    )
                    .expect("provider must accept the action contract before invocation")
                    .to_vec();
                    let plugin = TabsPlugin::default();
                    plugin.runtime_state.lock().unwrap().events = Some(Arc::clone(events));
                    let response = plugin
                        .serve(service_test_context(
                            Some(router),
                            &interface_id,
                            &operation,
                            payload,
                            &capability,
                            ServiceKind::Command,
                        ))
                        .await;
                    assert!(response.error.is_none(), "{:?}", response.error);
                    ResponsePayload::ServiceInvoked {
                        payload: bmux_plugin_sdk::service_contract::encode_response(
                            &response.payload,
                        ),
                    }
                };
                stream
                    .send_envelope(&Envelope::new(
                        envelope.request_id,
                        EnvelopeKind::Response,
                        bmux_ipc::encode(&Response::Ok(response)).unwrap(),
                    ))
                    .await
                    .unwrap();
            }
        };
        let client = async move {
            let client = bmux_client::BmuxClient::connect_with_bridge_stream(
                ErasedIpcStream::new(Box::new(client_stream)),
                std::time::Duration::from_secs(2),
                "tab-integration",
                Uuid::from_u128(99),
                bmux_ipc::compression_policy::ConnectionLocality::Local,
            )
            .await
            .unwrap();
            let mut client = bmux_client::StreamingBmuxClient::from_client(client).unwrap();
            client
                .invoke_service_raw(
                    "bmux.tabs.write",
                    bmux_ipc::InvokeServiceKind::Command,
                    "tabs-commands",
                    "switch-tab",
                    payload,
                )
                .await
                .unwrap()
        };
        let ((), response) = switchy_async::join!(server, client);
        response
    }

    /// The tab bar shown on `resources` in this process, standing in for an
    /// attachment that keeps it, with what keeps it shown.
    fn installed_bar(
        resources: &bmux_plugin::AttachPresentationResources,
    ) -> (
        bmux_tab_bar_plugin::TabBarPresentation,
        Arc<bmux_attach_input_protocol::kept::KeptPresentation>,
        Arc<bmux_plugin::attach_presentation_port::RegistryPresentationHost>,
    ) {
        let settings: bmux_toml::Value =
            bmux_toml::from_str("preset = 'classic'\ntab_template = '{name}'").unwrap();
        let facts = Arc::new(
            bmux_plugin::attach_presentation_port::AttachPresentationFacts::new(
                resources.events.clone(),
            )
            .unwrap(),
        );
        let (presentation, host) = bmux_attach_input_protocol::kept::in_process(
            "bmux.tab_bar",
            resources,
            Arc::default(),
            facts,
        );
        let bar = bmux_tab_bar_plugin::TabBarPresentation::install(
            Some(&settings),
            &presentation,
            &bmux_attach_input_protocol::kept::BusSource(resources.events.clone()),
            None,
        )
        .unwrap();
        (bar, presentation, host)
    }

    #[test]
    fn service_switch_publication_reaches_installed_strip() {
        let runtime = switchy_async::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (router, context_state, [alpha, beta]) = real_context_router();
            let events = Arc::new(bmux_plugin::EventBus::new());
            events.register_state_channel(
                bmux_tabs_plugin_api::tabs_list::STATE_KIND,
                bmux_tabs_plugin_api::tabs_list::TabListSnapshot {
                    tabs: Vec::new(),
                    revision: 0,
                },
            );
            events.register_state_channel(
                bmux_plugin_sdk::PluginEventKind::from_static("bmux.attach/local-presentation"),
                bmux_attach_view_protocol::AttachLocalPresentationSnapshot {
                    viewport_cols: 80,
                    viewport_rows: 24,
                    ..bmux_attach_view_protocol::AttachLocalPresentationSnapshot::initial()
                },
            );
            events.register_state_channel(
                bmux_tabs_plugin_api::tabs_local_view::STATE_KIND,
                bmux_tabs_plugin_api::tabs_local_view::TabSelection { context_id: None },
            );
            let resources = bmux_plugin::AttachPresentationResources {
                events: events.clone(),
                ..bmux_plugin::AttachPresentationResources::isolated(64)
            };
            let _installation = installed_bar(&resources);
            for (target, expected_id) in [("alpha", alpha), ("beta", beta)] {
                let response = dispatch_tab_over_transport(
                    &router,
                    &events,
                    if expected_id == alpha {
                        let request = encode_service_message(
                            &bmux_tabs_plugin_api::tabs_commands::client::SwitchTabRequest {
                                target: target.into(),
                            },
                        )
                        .unwrap();
                        bmux_plugin_sdk::service_contract::encode(
                            bmux_tabs_plugin_api::tabs_commands::INTERFACE_ID.as_str(),
                            bmux_tabs_plugin_api::tabs_commands::SERVICE_CONTRACT,
                            &request,
                        )
                        .unwrap()
                    } else {
                        installed_switch_request(&resources, expected_id).await
                    },
                ).await;
                let accepted = bmux_plugin_sdk::service_contract::decode_response(&response)
                    .expect("checked action response carries provider acceptance");
                let result: Result<TabAck, TabError> = decode_service_message(accepted).unwrap();
                assert_eq!(result.unwrap().id, Some(expected_id.to_string()));
                let (catalog, _) = events
                    .subscribe_state::<bmux_tabs_plugin_api::tabs_list::TabListSnapshot>(
                        &bmux_tabs_plugin_api::tabs_list::STATE_KIND,
                    )
                    .unwrap();
                // The broadcast catalog marks no tab: each attachment shows its
                // own selection, which attach publishes on `tabs-local-view`.
                assert!(catalog.tabs.iter().all(|entry| !entry.active));
                assert_selected_context(&context_state, expected_id);
                events
                    .publish_state(
                        &bmux_tabs_plugin_api::tabs_local_view::STATE_KIND,
                        bmux_tabs_plugin_api::tabs_local_view::TabSelection {
                            context_id: Some(expected_id),
                        },
                    )
                    .unwrap();
                let expected = format!("({target})");
                for _ in 0..20 {
                    switchy_async::task::yield_now().await;
                    if installed_strip_ops(&resources).iter().any(|op| matches!(op, bmux_plugin::RenderOp::TextRun { text, .. } if text == &expected)) {
                        break;
                    }
                }
                let ops = installed_strip_ops(&resources);
                assert!(ops.iter().any(|op| matches!(op, bmux_plugin::RenderOp::TextRun { text, .. } if text == &expected)), "missing selected tab {expected}: {ops:?}");
                let inactive = if target == "alpha" { "(beta)" } else { "(alpha)" };
                assert!(!ops.iter().any(|op| matches!(op, bmux_plugin::RenderOp::TextRun { text, .. } if text == inactive)));
            }
        });
    }

    #[test]
    fn selected_context_ack_records_command_outcome_metadata() {
        let context_id = Uuid::from_u128(42);
        let cx = author::Call::detached().with_outcome();
        record_selected_context_outcome(
            &cx,
            &TabAck {
                ok: true,
                id: Some(context_id.to_string()),
            },
        );

        let metadata = cx.outcome_metadata();
        let expected = context_id.to_string();
        assert_eq!(
            metadata
                .get(COMMAND_OUTCOME_SELECTED_CONTEXT_ID_KEY)
                .and_then(serde_json::Value::as_str),
            Some(expected.as_str())
        );
    }

    #[switchy_async::test]
    async fn served_rejects_invalid_payload() {
        let router = install_context_test_router(false, false);
        let plugin = TabsPlugin::default();
        let context = service_test_context(
            Some(&router),
            "tabs-commands",
            "kill-tab",
            vec![1, 2, 3],
            "bmux.tabs.write",
            ServiceKind::Command,
        );

        let response = plugin.serve(context).await;
        let error = response.error.expect("expected service error");
        assert_eq!(error.code, "invalid_request");
    }

    #[switchy_async::test]
    async fn served_move_floating_pane_is_wired() {
        let router = install_context_test_router(false, false);
        let plugin = TabsPlugin::default();
        let context = service_test_context(
            Some(&router),
            "tabs-commands",
            "move-floating-pane",
            vec![1, 2, 3],
            "bmux.tabs.write",
            ServiceKind::Command,
        );

        let response = plugin.serve(context).await;
        let error = response.error.expect("expected invalid request");
        assert_eq!(error.code, "invalid_request");
    }

    /// `restart-pane` must reach the pane-runtime primitive rather than
    /// short-circuiting with the old `unsupported` stub. The test router
    /// does not serve `clients-state`, so session resolution fails and
    /// the error surfaces under the command's own `restart_failed` code —
    /// proof the request was dispatched instead of rejected up front.
    #[switchy_async::test]
    async fn served_restart_pane_is_wired() {
        let router = install_context_test_router(false, false);
        let plugin = TabsPlugin::default();
        let context = service_test_context(
            Some(&router),
            "tabs-commands",
            "restart-pane",
            encode_service_message(&tabs_commands::client::RestartPaneRequest {
                session: None,
                target: None,
            })
            .expect("request should encode"),
            "bmux.tabs.write",
            ServiceKind::Command,
        );

        let response = plugin.serve(context).await;
        assert!(
            response.error.is_none(),
            "modeled failures must use the BPDL result"
        );
        let result: Result<PaneAck, PaneMutationError> =
            decode_service_message(&response.payload).expect("typed restart result");
        assert!(matches!(result, Err(PaneMutationError::Failed { .. })));
    }

    #[switchy_async::test]
    async fn served_kill_surfaces_denied_error() {
        let router = install_context_test_router(false, true);
        let plugin = TabsPlugin::default();
        let context = service_test_context(
            Some(&router),
            "tabs-commands",
            "kill-tab",
            encode_service_message(&tabs_commands::client::KillTabRequest {
                target: "deny".to_string(),
                force_local: false,
            })
            .expect("request should encode"),
            "bmux.tabs.write",
            ServiceKind::Command,
        );

        let response = plugin.serve(context).await;
        assert!(response.error.is_none());
        let result: Result<TabAck, TabError> =
            decode_service_message(&response.payload).expect("result should decode");
        let error = result.expect_err("expected tab error");
        assert!(
            matches!(error, TabError::Failed { reason } if reason.contains("session policy denied"))
        );
    }

    #[switchy_async::test]
    async fn served_rejects_unsupported_operation() {
        let router = install_context_test_router(false, false);
        let plugin = TabsPlugin::default();
        let context = service_test_context(
            Some(&router),
            "tabs-commands",
            "unknown",
            Vec::new(),
            "bmux.tabs.write",
            ServiceKind::Command,
        );

        let response = plugin.serve(context).await;
        let error = response
            .error
            .expect("expected unsupported operation error");
        assert_eq!(error.code, "unsupported_service_operation");
    }

    #[test]
    fn workspace_filter_keeps_only_matching_contexts() {
        let default_context = ContextSummary {
            id: Uuid::from_u128(1),
            name: Some("default".to_string()),
            attributes: BTreeMap::from([("workspace".to_string(), "default".to_string())]),
        };
        let workspace_id = Uuid::from_u128(2);
        let workspace_context = ContextSummary {
            id: Uuid::from_u128(3),
            name: Some("project".to_string()),
            attributes: BTreeMap::from([("workspace".to_string(), workspace_id.to_string())]),
        };

        let filtered = filter_contexts_for_workspace(
            vec![default_context.clone(), workspace_context.clone()],
            workspace_id,
        );
        assert_eq!(filtered, vec![workspace_context]);
        assert_eq!(
            filter_contexts_for_workspace(vec![default_context.clone()], Uuid::nil()),
            vec![default_context]
        );
    }

    #[switchy_async::test]
    async fn goto_tab_by_index_selects_first_context() {
        let sessions = sample_sessions();
        let first_id = sessions[0].id;
        let host = MockHost::with_sessions(sessions.clone());
        seed_tab_order(&host, &sessions);
        let runtime_state = runtime_state();

        let ack = goto_tab_by_index(&host, &runtime_state, 1)
            .await
            .expect("goto index 1 should succeed");
        assert!(ack.ok);
        let first_text = first_id.to_string();
        assert_eq!(ack.id.as_deref(), Some(first_text.as_str()));
    }

    #[switchy_async::test]
    async fn goto_tab_by_index_selects_second_context() {
        let sessions = sample_sessions();
        let second_id = sessions[1].id;
        let host = MockHost::with_sessions(sessions.clone());
        seed_tab_order(&host, &sessions);
        let runtime_state = runtime_state();

        let ack = goto_tab_by_index(&host, &runtime_state, 2)
            .await
            .expect("goto index 2 should succeed");
        assert!(ack.ok);
        let second_text = second_id.to_string();
        assert_eq!(ack.id.as_deref(), Some(second_text.as_str()));
    }

    #[switchy_async::test]
    async fn goto_tab_by_index_rejects_zero() {
        let host = MockHost::with_sessions(sample_sessions());
        let runtime_state = runtime_state();

        let error = goto_tab_by_index(&host, &runtime_state, 0)
            .await
            .expect_err("index 0 should fail");
        assert!(error.contains("1 or greater"));
    }

    #[switchy_async::test]
    async fn goto_tab_by_index_rejects_out_of_range() {
        let host = MockHost::with_sessions(sample_sessions());
        let runtime_state = runtime_state();

        let error = goto_tab_by_index(&host, &runtime_state, 99)
            .await
            .expect_err("index 99 should fail");
        assert!(error.contains("out of range"));
    }

    #[test]
    fn last_tab_closed_setting_defaults_to_delete_and_accepts_keep_empty() {
        assert_eq!(on_last_tab_closed_setting(None).unwrap(), "delete");
        let keep_empty =
            bmux_toml::from_str::<bmux_toml::Table>(r#"on_last_tab_closed = "keep_empty""#)
                .unwrap()
                .into();
        assert_eq!(
            on_last_tab_closed_setting(Some(&keep_empty)).unwrap(),
            "keep_empty"
        );
        let invalid = bmux_toml::from_str::<bmux_toml::Table>(r#"on_last_tab_closed = "invalid""#)
            .unwrap()
            .into();
        assert!(on_last_tab_closed_setting(Some(&invalid)).is_err());
    }

    #[switchy_async::test]
    async fn close_current_tab_closes_and_switches() {
        let sessions = sample_sessions();
        let first_id = sessions[0].id;
        let host = MockHost::with_sessions(sessions);
        let runtime_state = runtime_state();

        let ack = close_current_tab(&host, &runtime_state, None)
            .await
            .expect("close current should succeed");
        assert!(ack.ok);
        let first_text = first_id.to_string();
        assert_eq!(ack.id.as_deref(), Some(first_text.as_str()));

        // Verify that a context select was issued (switch to fallback tab)
        let has_selects = !host
            .selects
            .lock()
            .expect("select log lock should succeed")
            .is_empty();
        assert!(has_selects, "should have switched to a fallback tab");

        // Verify that the current tab was closed
        let (kill_count, first_kill_matches) = {
            let kills = host.kills.lock().expect("kill log lock should succeed");
            (
                kills.len(),
                kills
                    .first()
                    .is_some_and(|k| k.selector.id == Some(first_id)),
            )
        };
        assert_eq!(kill_count, 1);
        assert!(first_kill_matches);
    }

    /// The client selects nothing once its last tab is closed, so the
    /// workspace to close is the one that tab was in.
    #[switchy_async::test]
    async fn closing_the_last_tab_closes_its_own_workspace() {
        let workspace = Uuid::from_u128(0x22);
        let mut sessions = sample_sessions();
        sessions.truncate(1);
        sessions[0]
            .attributes
            .insert("workspace".into(), workspace.to_string());
        let host = MockHost::with_sessions(sessions);

        close_current_tab(&host, &runtime_state(), None)
            .await
            .unwrap();
        assert_eq!(*host.killed_workspaces.lock().unwrap(), [workspace]);
    }

    #[switchy_async::test]
    async fn navigation_walks_the_callers_personal_order_when_one_applies() {
        let sessions = sample_sessions_three();
        let (alpha, beta, gamma) = (sessions[0].id, sessions[1].id, sessions[2].id);
        let fresh = || {
            let host = MockHost::with_sessions(sessions.clone());
            seed_tab_order(&host, &sessions);
            host
        };
        let selected = |ack: TabAck| Uuid::parse_str(&ack.id.unwrap()).unwrap();
        // The caller's view arranges gamma before alpha and leaves beta out;
        // the caller (the mock's selection) is on alpha.
        let view = PersonalNavigation::Fixed(Ok(Some(vec![gamma, alpha])));
        let shared = PersonalNavigation::Fixed(Ok(None));
        let runtime = runtime_state();
        let cycle = async |direction, order: &PersonalNavigation<'_>| {
            selected(
                cycle_tab_in_order(
                    &fresh(),
                    Subject::Caller,
                    &runtime,
                    direction,
                    None,
                    Some(order),
                )
                .await
                .unwrap(),
            )
        };
        assert_eq!(
            cycle(TabCycleDirection::Next, &view).await,
            gamma,
            "wraps in view order"
        );
        assert_eq!(cycle(TabCycleDirection::Previous, &view).await, gamma);
        assert_eq!(
            cycle(TabCycleDirection::Next, &shared).await,
            beta,
            "shared order"
        );
        let goto = async |index, order: &PersonalNavigation<'_>| {
            goto_tab_in_order(&fresh(), Subject::Caller, &runtime, index, Some(order)).await
        };
        assert_eq!(selected(goto(1, &view).await.unwrap()), gamma);
        assert_eq!(selected(goto(2, &view).await.unwrap()), alpha);
        assert!(goto(3, &view).await.is_err(), "beta is not in the view");
        assert_eq!(selected(goto(3, &shared).await.unwrap()), gamma);

        // A tab outside the view enters it at its ends.
        let outside = PersonalNavigation::Fixed(Ok(Some(vec![beta, gamma])));
        assert_eq!(cycle(TabCycleDirection::Next, &outside).await, beta);
        assert_eq!(cycle(TabCycleDirection::Previous, &outside).await, gamma);
        let host = fresh();
        assert!(
            cycle_tab_in_order(
                &host,
                Subject::Caller,
                &runtime,
                TabCycleDirection::Last,
                Some(Uuid::from_u128(1)),
                Some(&outside),
            )
            .await
            .is_err()
        );

        // Closing moves to the view neighbour (alpha is last: the previous
        // member), and the workspace survives because other tabs remain.
        let host = fresh();
        let closed =
            close_current_tab_in_order(&host, Subject::Caller, &runtime, None, Some(&view))
                .await
                .unwrap();
        assert_eq!(selected(closed), alpha);
        assert_eq!(*host.selected_session_id.lock().unwrap(), Some(gamma));
        let kills = host.kills.lock().unwrap();
        assert_eq!(kills.len(), 1);
        assert_eq!(kills[0].selector.id, Some(alpha));
    }

    #[switchy_async::test]
    async fn move_tab_moves_source_before_target_and_persists_order() {
        let sessions = sample_sessions_three();
        let first = sessions[0].id;
        let second = sessions[1].id;
        let third = sessions[2].id;
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);

        let ack = move_tab(
            &host,
            &runtime_state,
            third,
            first,
            TabMovePlacement::Before,
        )
        .await
        .expect("move should succeed");

        assert!(ack.ok);
        assert_eq!(ack.id, Some(third.to_string()));
        let order =
            get_stored_tab_order_ids_for_workspace(&host, Uuid::nil()).expect("order readable");
        assert_eq!(order, vec![third, first, second]);
        assert_eq!(
            resolve_tab_order_ids(&host, &list_contexts(&host).await.unwrap())
                .await
                .unwrap(),
            order
        );
    }

    #[switchy_async::test]
    async fn move_tab_moves_source_after_target_and_keeps_active_unchanged() {
        let sessions = sample_sessions_three();
        let first = sessions[0].id;
        let second = sessions[1].id;
        let third = sessions[2].id;
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);
        select_context(&host, context_selector_by_id(second))
            .await
            .expect("select second");

        move_tab(&host, &runtime_state, first, third, TabMovePlacement::After)
            .await
            .expect("move should succeed");

        let order =
            get_stored_tab_order_ids_for_workspace(&host, Uuid::nil()).expect("order readable");
        assert_eq!(order, vec![second, third, first]);
        assert_eq!(
            caller_current_tab(&host, &list_contexts(&host).await.unwrap())
                .await
                .expect("current readable"),
            Some(second)
        );
    }

    #[switchy_async::test]
    async fn move_tab_same_source_and_target_is_noop() {
        let sessions = sample_sessions_three();
        let first = sessions[0].id;
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);

        move_tab(&host, &runtime_state, first, first, TabMovePlacement::After)
            .await
            .expect("same source and target should succeed");

        let order = get_stored_tab_order_ids(&host).expect("order readable");
        assert_eq!(
            order,
            sessions
                .iter()
                .map(|session| session.id)
                .collect::<Vec<_>>()
        );
    }

    #[switchy_async::test]
    async fn move_tab_rejects_unknown_source_or_target() {
        let sessions = sample_sessions();
        let first = sessions[0].id;
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);
        let unknown = Uuid::new_v4();

        let source_error = move_tab(
            &host,
            &runtime_state,
            unknown,
            first,
            TabMovePlacement::Before,
        )
        .await
        .expect_err("unknown source should fail");
        assert!(source_error.contains("source tab context not found"));

        let target_error = move_tab(
            &host,
            &runtime_state,
            first,
            unknown,
            TabMovePlacement::Before,
        )
        .await
        .expect_err("unknown target should fail");
        assert!(target_error.contains("target tab context not found"));
    }

    /// The generated providers register direct bundled handles for
    /// `tabs-state` and `tabs-commands`, reached through the generated
    /// clients. A direct call carries no client.
    #[switchy_async::test]
    async fn generated_providers_register_direct_state_and_commands_clients() {
        let plugin = Arc::new(TabsPlugin::default());
        let mut registry = bmux_plugin_sdk::TypedServiceRegistry::new();
        declaration::provides::tabs_state::v1::register(
            Arc::clone(&plugin),
            author::Call::detached(),
            &mut registry,
        )
        .expect("register tabs-state");
        declaration::provides::tabs_commands::v1::register(
            plugin,
            author::Call::detached(),
            &mut registry,
        )
        .expect("register tabs-commands");

        let read_cap = HostScope::new("bmux.tabs.read").expect("read capability");
        let write_cap = HostScope::new("bmux.tabs.write").expect("write capability");
        let state = tabs_state::v1::Client::<bmux_plugin_sdk::PluginHostServices>::from_handle(
            registry
                .get(
                    &read_cap,
                    ServiceKind::Query,
                    tabs_state::INTERFACE_ID.as_str(),
                )
                .expect("state handle registered"),
        )
        .expect("direct tabs-state client");
        assert_eq!(state.zoomed_pane(Uuid::nil()).await.unwrap(), None);

        let commands =
            tabs_commands::v1::Client::<bmux_plugin_sdk::PluginHostServices>::from_handle(
                registry
                    .get(
                        &write_cap,
                        ServiceKind::Command,
                        tabs_commands::INTERFACE_ID.as_str(),
                    )
                    .expect("commands handle registered"),
            )
            .expect("direct tabs-commands client");
        // Direction validation answers before any host call.
        assert!(matches!(
            commands
                .focus_pane_in_direction(None, PaneDirection::Horizontal)
                .await
                .unwrap(),
            Err(PaneMutationError::InvalidArgument { .. })
        ));
    }

    /// Simulates three `ContextEvent::Created` events arriving in
    /// sequence on the contexts-events channel — exactly the stream
    /// the real subscriber receives. The expected post-state is that
    /// `tabs.order` contains A, B, C in that exact order.
    #[test]
    fn append_context_to_tab_order_preserves_arrival_sequence() {
        let host = MockHost::with_sessions(Vec::new());
        let a = Uuid::from_u128(0x1111_1111_1111_1111_1111_1111_1111_1111);
        let b = Uuid::from_u128(0x2222_2222_2222_2222_2222_2222_2222_2222);
        let c = Uuid::from_u128(0x3333_3333_3333_3333_3333_3333_3333_3333);

        let runtime_state = runtime_state();
        append_context_to_tab_order(&host, &runtime_state, a).expect("append A");
        append_context_to_tab_order(&host, &runtime_state, b).expect("append B");
        append_context_to_tab_order(&host, &runtime_state, c).expect("append C");

        let order = get_stored_tab_order_ids(&host).expect("order readable");
        assert_eq!(order, vec![a, b, c]);
    }

    /// Duplicate `Created` events for the same id must not push
    /// duplicates into `tabs.order`.
    #[test]
    fn append_context_to_tab_order_is_idempotent() {
        let host = MockHost::with_sessions(Vec::new());
        let a = Uuid::from_u128(0xAAAA_AAAA_AAAA_AAAA_AAAA_AAAA_AAAA_AAAA);

        let runtime_state = runtime_state();
        append_context_to_tab_order(&host, &runtime_state, a).expect("first append");
        append_context_to_tab_order(&host, &runtime_state, a).expect("second append");

        let order = get_stored_tab_order_ids(&host).expect("order readable");
        assert_eq!(order, vec![a]);
    }

    /// The catalog observer can fall behind the contexts it follows: it
    /// appends the first tab after the second already exists, with neither
    /// ordered yet. The order must be creation order although the second
    /// tab's id sorts first: otherwise `goto-tab 2` selects the first tab.
    #[switchy_async::test]
    async fn a_late_append_keeps_creation_order() {
        let first = Uuid::from_u128(0x2222_2222_2222_2222_2222_2222_2222_2222);
        let second = Uuid::from_u128(0x1111_1111_1111_1111_1111_1111_1111_1111);
        let tab = |id, name: &str| SessionSummary {
            id,
            name: Some(name.to_string()),
            attributes: BTreeMap::new(),
        };
        let host =
            MockHost::reporting_creation_order(vec![tab(first, "first"), tab(second, "second")]);
        let states = Arc::new(TabsHost::default());

        for created in [first, second] {
            append_context_to_workspace_order(&states, &host, Uuid::nil(), created)
                .await
                .expect("creation appended");
        }

        assert_eq!(
            get_stored_tab_order_ids_for_workspace(&host, Uuid::nil()).expect("order readable"),
            vec![first, second]
        );
    }

    /// Contexts that predate creation order keep their place from before it
    /// existed: ahead of ordered contexts, by id.
    #[test]
    fn unordered_contexts_without_creation_order_come_first_by_id() {
        let context = |id| SessionSummary {
            id: Uuid::from_u128(id),
            name: None,
            attributes: BTreeMap::new(),
        };
        let creation = CreationOrder(BTreeMap::from([
            (Uuid::from_u128(1), 1),
            (Uuid::from_u128(2), 0),
        ]));
        let projected = project_tab_order_ids(
            Vec::new(),
            &[context(1), context(4), context(2), context(3)],
            &creation,
        );
        assert_eq!(projected, [3, 4, 2, 1].map(Uuid::from_u128));
    }

    #[test]
    fn legacy_context_without_workspace_attribute_belongs_to_default_workspace() {
        let context = ContextSummary {
            id: Uuid::from_u128(1),
            name: Some("legacy".to_string()),
            attributes: BTreeMap::new(),
        };

        assert_eq!(context_workspace_id(&context), Uuid::nil());
        assert_eq!(
            filter_contexts_for_workspace(vec![context.clone()], Uuid::nil()),
            vec![context]
        );
    }

    /// Simulates a `ContextEvent::Closed` for a middle entry. The
    /// remaining entries preserve their relative order.
    #[test]
    fn legacy_flat_order_migrates_to_default_workspace_without_reordering() {
        let host = MockHost::with_sessions(Vec::new());
        let legacy = [
            Uuid::from_u128(30),
            Uuid::from_u128(10),
            Uuid::from_u128(20),
        ];
        set_stored_tab_order_ids(&host, &legacy).expect("legacy order should seed");

        let migrated = get_stored_tab_order_ids_for_workspace(&host, Uuid::nil())
            .expect("default workspace order should migrate");
        assert_eq!(migrated, legacy);

        set_stored_tab_order_ids_for_workspace(
            &Arc::new(TabsHost::default()),
            &host,
            Uuid::nil(),
            &migrated,
        )
        .expect("explicit mutation should commit legacy order");
        set_stored_tab_order_ids(&host, &[]).expect("legacy order should clear");
        let persisted = get_stored_tab_order_ids_for_workspace(&host, Uuid::nil())
            .expect("migrated order should remain");
        assert_eq!(persisted, legacy);
    }

    #[test]
    fn workspace_order_keys_are_isolated_by_uuid() {
        let host = MockHost::with_sessions(Vec::new());
        let first_workspace = Uuid::from_u128(1);
        let second_workspace = Uuid::from_u128(2);
        let first_order = [Uuid::from_u128(10), Uuid::from_u128(11)];
        let second_order = [Uuid::from_u128(20)];
        set_stored_tab_order_ids_for_workspace(
            &Arc::new(TabsHost::default()),
            &host,
            first_workspace,
            &first_order,
        )
        .expect("first workspace order should persist");
        set_stored_tab_order_ids_for_workspace(
            &Arc::new(TabsHost::default()),
            &host,
            second_workspace,
            &second_order,
        )
        .expect("second workspace order should persist");

        assert_eq!(
            get_stored_tab_order_ids_for_workspace(&host, first_workspace).unwrap(),
            first_order
        );
        assert_eq!(
            get_stored_tab_order_ids_for_workspace(&host, second_workspace).unwrap(),
            second_order
        );
    }

    #[test]
    fn remove_context_from_tab_order_preserves_surrounding_order() {
        let host = MockHost::with_sessions(Vec::new());
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let c = Uuid::from_u128(3);
        let runtime_state = runtime_state();

        set_stored_tab_order_ids(&host, &[a, b, c]).expect("seed order");
        remove_context_from_tab_order(&host, &runtime_state, b).expect("remove B");

        let order = get_stored_tab_order_ids(&host).expect("order readable");
        assert_eq!(order, vec![a, c]);
    }

    #[switchy_async::test]
    async fn retiring_global_active_marker_clears_its_durable_mirror_idempotently() {
        let host = MockHost::with_sessions(Vec::new());
        let stale = Uuid::from_u128(42).to_string().into_bytes();
        for key in [RETIRED_ACTIVE_TAB_KEY, RETIRED_PREVIOUS_TAB_KEY] {
            host.storage
                .lock()
                .unwrap()
                .insert(key.to_string(), stale.clone());
        }
        host.storage
            .lock()
            .unwrap()
            .insert("tabs.unrelated".to_string(), stale.clone());

        retire_global_active_marker(&host)
            .await
            .expect("first migration");
        retire_global_active_marker(&host)
            .await
            .expect("repeat migration is a no-op");

        {
            let storage = host.storage.lock().unwrap();
            for key in [RETIRED_ACTIVE_TAB_KEY, RETIRED_PREVIOUS_TAB_KEY] {
                assert_eq!(storage.get(key), Some(&Vec::new()), "{key} not cleared");
            }
            assert_eq!(storage.get("tabs.unrelated"), Some(&stale));
        }

        // A fresh installation never writes the retired keys at all.
        let fresh = MockHost::with_sessions(Vec::new());
        retire_global_active_marker(&fresh)
            .await
            .expect("fresh migration");
        assert!(fresh.storage.lock().unwrap().is_empty());
    }

    #[test]
    fn runtime_state_is_plugin_instance_scoped() {
        let first_runtime_state = runtime_state();
        let second_runtime_state = runtime_state();
        let id = Uuid::from_u128(99);

        cache_known_context(&first_runtime_state, id, Some("first".into()));

        assert!(
            first_runtime_state
                .lock()
                .unwrap()
                .known_contexts
                .contains_key(&id)
        );
        assert!(
            second_runtime_state
                .lock()
                .unwrap()
                .known_contexts
                .is_empty()
        );
    }

    /// A real contexts plugin behind a router that forwards each invocation's
    /// own client, so selection is genuinely per caller.
    #[allow(clippy::result_large_err)] // TestServiceRouter requires the SDK's unboxed PluginError.
    fn per_client_context_router() -> (
        InvocationTestHost,
        Arc<bmux_snapshot_runtime::SavedState<bmux_contexts_plugin::ContextState>>,
    ) {
        let state = Arc::new(bmux_snapshot_runtime::SavedState::new(
            bmux_contexts_plugin::ContextState::default(),
        ));
        let served_state = Arc::clone(&state);
        let sessions = live_sessions_host();
        let workspace_state = Arc::clone(&state);
        let router = InvocationTestHost(checked_test_router(Arc::new(
            move |_, caller_client, capability, kind, interface, operation, payload| {
                if interface.starts_with("contexts-") {
                    let mut context = service_test_context(
                        Some(&sessions),
                        interface,
                        operation,
                        payload,
                        capability,
                        kind,
                    );
                    context.plugin_id = "bmux.contexts".into();
                    context.caller_client_id = caller_client;
                    let response = serve_contexts(&served_state, context);
                    assert!(response.error.is_none(), "{:?}", response.error);
                    Ok(response.payload)
                } else if (interface, operation) == ("workspaces-state", "current-workspace") {
                    // The caller's workspace is the one its current tab is in.
                    let workspace = caller_client
                        .and_then(|client| {
                            workspace_state
                                .read()
                                .unwrap()
                                .current_for_client(bmux_session_models::ClientId(client))
                        })
                        .map(|context| {
                            bmux_workspaces_plugin_api::workspaces_state::WorkspaceSummary {
                                id: context_workspace_id(&ContextSummary {
                                    id: context.id,
                                    name: context.name,
                                    attributes: context.attributes,
                                }),
                                name: "test workspace".to_string(),
                                tab_ids: Vec::new(),
                                active: true,
                            }
                        });
                    encode_service_message(&workspace)
                } else if interface == "storage-query/v1" {
                    encode_service_message(&bmux_plugin_sdk::StorageGetResponse { value: None })
                } else if interface == "storage-command/v1" {
                    encode_service_message(&())
                } else {
                    Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                        operation: "per_client_context_router",
                    })
                }
            },
        )));
        (router, state)
    }

    /// The sessions host behind the real contexts plugin: every session
    /// exists, so exact activation of a bound tab succeeds as it does for a
    /// live tab.
    #[allow(clippy::result_large_err)] // TestServiceRouter requires the SDK's unboxed PluginError.
    fn live_sessions_host() -> InvocationTestHost {
        InvocationTestHost(checked_test_router(Arc::new(
            move |_, _, _, _, interface, operation, payload| {
                assert_eq!(
                    (interface, operation),
                    ("sessions-commands", "select-session")
                );
                let request: bmux_sessions_plugin_api::sessions_commands::client::SelectSessionRequest =
                    decode_service_message(&payload)?;
                let result: Result<
                    bmux_sessions_plugin_api::sessions_commands::SessionAck,
                    bmux_sessions_plugin_api::sessions_commands::SelectSessionError,
                > = Ok(bmux_sessions_plugin_api::sessions_commands::SessionAck {
                    id: request
                        .selector
                        .id
                        .expect("activation selects a session by id"),
                });
                encode_service_message(&result)
            },
        )))
    }

    /// Host services acting for `client`, as an invocation from it gets.
    fn client_service_context(
        router: &InvocationTestHost,
        client: Uuid,
    ) -> bmux_plugin_sdk::PluginHostServices {
        router.port("bmux.tabs", Some(client))
    }

    async fn active_tab(caller: &impl Host) -> Option<Uuid> {
        list_tabs(caller, None, ActiveMarking::Caller)
            .await
            .unwrap()
            .into_iter()
            .find(|tab| tab.active)
            .map(|tab| Uuid::parse_str(&tab.id).unwrap())
    }

    #[switchy_async::test]
    async fn two_callers_each_resolve_and_act_on_their_own_current_tab() {
        let (router, state) = per_client_context_router();
        let a = Uuid::from_u128(0xA);
        let b = Uuid::from_u128(0xB);
        let (alpha, beta) = {
            let mut guard = state.write().unwrap();
            let alpha = guard
                .create(
                    bmux_session_models::ClientId(a),
                    Some("alpha".into()),
                    BTreeMap::new(),
                )
                .id;
            let beta = guard
                .create(
                    bmux_session_models::ClientId(a),
                    Some("beta".into()),
                    BTreeMap::new(),
                )
                .id;
            guard
                .selected_by_client
                .insert(bmux_session_models::ClientId(b), alpha);
            drop(guard);
            (alpha, beta)
        };
        let ctx_a = client_service_context(&router, a);
        let ctx_b = client_service_context(&router, b);
        let runtime = runtime_state();
        let events = Arc::new(bmux_plugin::EventBus::new());
        events.register_state_channel(
            bmux_tabs_plugin_api::tabs_list::STATE_KIND,
            bmux_tabs_plugin_api::tabs_list::TabListSnapshot {
                tabs: Vec::new(),
                revision: 0,
            },
        );
        runtime.lock().unwrap().events = Some(Arc::clone(&events));
        let selected = |client: Uuid| {
            state
                .read()
                .unwrap()
                .selected_by_client
                .get(&bmux_session_models::ClientId(client))
                .copied()
        };

        // B switches last; that must not make B's tab current for A.
        switch_tab(&ctx_b, &runtime, context_selector_by_id(alpha))
            .await
            .unwrap();
        assert_eq!(active_tab(&ctx_a).await, Some(beta));
        assert_eq!(active_tab(&ctx_b).await, Some(alpha));

        // The broadcast catalog has no single viewer, so it marks nothing.
        let (catalog, _) = events
            .subscribe_state::<bmux_tabs_plugin_api::tabs_list::TabListSnapshot>(
                &bmux_tabs_plugin_api::tabs_list::STATE_KIND,
            )
            .unwrap();
        assert_eq!(catalog.tabs.len(), 2);
        assert!(catalog.tabs.iter().all(|tab| !tab.active));

        // A renames its own tab, not the tab B touched last.
        let renamed = rename_tab(&ctx_a, &runtime, "mine").await.unwrap();
        assert_eq!(renamed.id, Some(beta.to_string()));

        // A cycles from its own tab.
        let cycled = cycle_tab(&ctx_a, &runtime, TabCycleDirection::Next, Some(a))
            .await
            .unwrap();
        assert_eq!(cycled.id, Some(alpha.to_string()));
        assert_eq!(selected(a), Some(alpha));

        // B moves away; A then closes its own current tab (alpha), not B's.
        switch_tab(&ctx_b, &runtime, context_selector_by_id(beta))
            .await
            .unwrap();
        let closed = close_current_tab(&ctx_a, &runtime, None).await.unwrap();
        assert_eq!(closed.id, Some(alpha.to_string()));
        let remaining = state
            .read()
            .unwrap()
            .contexts
            .keys()
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(remaining, vec![beta]);
        assert_eq!(selected(b), Some(beta));
        assert_eq!(active_tab(&ctx_b).await, Some(beta));
    }

    /// Live tabs, one per entry of `workspaces` and in that workspace, made
    /// by a client other than the ones under test so none starts with
    /// visits.
    fn live_tabs<const N: usize>(
        state: &bmux_snapshot_runtime::SavedState<bmux_contexts_plugin::ContextState>,
        workspaces: [Uuid; N],
    ) -> [Uuid; N] {
        let maker = bmux_session_models::ClientId(Uuid::from_u128(0x5EED));
        let mut guard = state.write().unwrap();
        workspaces.map(|workspace| {
            guard
                .create_bound(
                    maker,
                    None,
                    BTreeMap::from([("workspace".to_string(), workspace.to_string())]),
                    bmux_session_models::SessionId(Uuid::new_v4()),
                )
                .id
        })
    }

    /// The switch a sidebar click or a finder jump makes: the workspaces
    /// plugin's `activate-tab` activates the chosen tab exactly, for the
    /// invoking client, without running a tab navigation command.
    async fn activate_exactly(caller: &impl Host, tab: Uuid) {
        bmux_contexts_plugin_api::contexts_activation_v1::client::activate(
            &mut dispatch_client(caller),
            tab,
        )
        .await
        .unwrap()
        .unwrap();
    }

    async fn last_tab(
        caller: &impl Host,
        runtime: &TabRuntimeStateHandle,
        client: Uuid,
    ) -> Result<Uuid, String> {
        cycle_tab(caller, runtime, TabCycleDirection::Last, Some(client))
            .await
            .map(|ack| Uuid::parse_str(&ack.id.unwrap()).unwrap())
    }

    #[switchy_async::test]
    async fn last_tab_returns_to_the_tab_before_a_sidebar_click_or_finder_jump() {
        let (router, state) = per_client_context_router();
        let me = Uuid::from_u128(0xA);
        let [alpha, beta, gamma] = live_tabs(&state, [Uuid::nil(); 3]);
        let ctx = client_service_context(&router, me);
        let runtime = runtime_state();

        // Clicking alpha and then beta in the sidebar.
        activate_exactly(&ctx, alpha).await;
        activate_exactly(&ctx, beta).await;
        assert_eq!(last_tab(&ctx, &runtime, me).await, Ok(alpha));

        // last-tab itself is a switch, so it toggles.
        assert_eq!(last_tab(&ctx, &runtime, me).await, Ok(beta));

        // A finder jump to gamma in the same workspace.
        activate_exactly(&ctx, gamma).await;
        assert_eq!(last_tab(&ctx, &runtime, me).await, Ok(beta));
        assert_eq!(last_tab(&ctx, &runtime, me).await, Ok(gamma));

        // Tab commands and clicks share one history in either order.
        switch_tab(&ctx, &runtime, context_selector_by_id(alpha))
            .await
            .unwrap();
        activate_exactly(&ctx, beta).await;
        assert_eq!(last_tab(&ctx, &runtime, me).await, Ok(alpha));
        activate_exactly(&ctx, gamma).await;
        switch_tab(&ctx, &runtime, context_selector_by_id(beta))
            .await
            .unwrap();
        assert_eq!(last_tab(&ctx, &runtime, me).await, Ok(gamma));
    }

    #[switchy_async::test]
    async fn last_tab_history_is_per_client_per_workspace_and_drops_closed_tabs() {
        let (router, state) = per_client_context_router();
        let me = Uuid::from_u128(0xA);
        let other = Uuid::from_u128(0xB);
        let (here, there) = (Uuid::from_u128(0x1), Uuid::from_u128(0x2));
        let [alpha, beta, epsilon, gamma, delta] =
            live_tabs(&state, [here, here, here, there, there]);
        let ctx = client_service_context(&router, me);
        let other_ctx = client_service_context(&router, other);
        let runtime = runtime_state();

        activate_exactly(&ctx, alpha).await;
        activate_exactly(&ctx, beta).await;
        // A finder jump into another workspace, and a click within it.
        activate_exactly(&ctx, gamma).await;
        activate_exactly(&ctx, delta).await;
        assert_eq!(last_tab(&ctx, &runtime, me).await, Ok(gamma));
        // Jumping back keeps each workspace's own previous tab.
        activate_exactly(&ctx, beta).await;
        assert_eq!(last_tab(&ctx, &runtime, me).await, Ok(alpha));
        assert_eq!(last_tab(&ctx, &runtime, me).await, Ok(beta));

        // Another client's clicks are its own history, not mine.
        activate_exactly(&other_ctx, epsilon).await;
        activate_exactly(&other_ctx, alpha).await;
        assert_eq!(last_tab(&other_ctx, &runtime, other).await, Ok(epsilon));
        assert_eq!(last_tab(&ctx, &runtime, me).await, Ok(alpha));

        // Closing my previous tab falls back to the visit before it.
        activate_exactly(&ctx, epsilon).await;
        assert_eq!(last_tab(&ctx, &runtime, me).await, Ok(alpha));
        state.write().unwrap().remove_context_by_id(epsilon, None);
        assert_eq!(last_tab(&ctx, &runtime, me).await, Ok(beta));

        // With no other tab left in the workspace there is none.
        state.write().unwrap().remove_context_by_id(alpha, None);
        let error = last_tab(&ctx, &runtime, me).await.unwrap_err();
        assert!(error.contains("no alternate tab"), "{error}");
    }

    /// The status observer writes attention at most once per save interval
    /// and is stopped before deactivation, which writes what it had not.
    #[switchy_async::test]
    // TestServiceRouter requires the SDK's unboxed PluginError.
    #[allow(clippy::result_large_err)]
    async fn deactivation_writes_the_attention_the_observer_had_not_written() {
        let storage = Arc::new(Mutex::new(BTreeMap::<String, Vec<u8>>::new()));
        let router = InvocationTestHost(checked_test_router({
            let storage = Arc::clone(&storage);
            Arc::new(move |_, _, _, _, interface, operation, payload| {
                match (interface, operation) {
                    ("storage-command/v1", "set") => {
                        let request: StorageSetRequest = decode_service_message(&payload)?;
                        storage
                            .lock()
                            .unwrap()
                            .insert(request.key.to_string(), request.value);
                        encode_service_message(&())
                    }
                    _ => Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                        operation: "attention_flush_router",
                    }),
                }
            })
        }));
        let plugin = TabsPlugin::default();
        let board = StatusBoardHandle::default();
        {
            let mut board = board.lock().unwrap();
            board.load_attention(attention::Loaded::Nothing);
            // The observer's last write failed just now: the next one waits
            // for the save interval.
            let now = status::now_ms();
            let bytes = board.attention_to_save(now, false).expect("first write");
            board.attention_written(bytes, false);
            assert_eq!(board.attention_to_save(now, false), None, "throttled");
        }
        *plugin.status_board.lock().unwrap() = Some(Arc::clone(&board));

        plugin
            .flush_attention(&router.port("bmux.tabs", None))
            .await
            .unwrap();

        assert!(
            storage.lock().unwrap().contains_key(attention::STORAGE_KEY),
            "the pending attention was written"
        );
        assert!(plugin.status_board.lock().unwrap().is_none());
        // Written: nothing is left for a later flush.
        assert_eq!(
            board.lock().unwrap().attention_to_save(u64::MAX, true),
            None
        );
    }

    /// The byte routes resolve the owner through a nested
    /// `clients-identity/v1.current-principal` call made on the invoking
    /// client's host port, so two clients of different principals reach
    /// different documents and a client without a principal reaches none.
    #[switchy_async::test]
    // TestServiceRouter requires the SDK's unboxed PluginError; the router,
    // the two clients and the call log read best as one scenario.
    #[allow(clippy::result_large_err, clippy::too_many_lines)]
    async fn personal_view_routes_resolve_the_owner_from_the_invoking_client() {
        use bmux_tabs_plugin_api::tabs_personal_commands::PersonalAck;
        use bmux_tabs_plugin_api::tabs_personal_views::{PersonalView, PersonalViewError};
        let storage = Arc::new(Mutex::new(BTreeMap::<String, Vec<u8>>::new()));
        let principals = BTreeMap::from([
            (Uuid::from_u128(0xC1), Uuid::from_u128(0xA1)),
            (Uuid::from_u128(0xC2), Uuid::from_u128(0xA2)),
        ]);
        let resolved = Arc::new(Mutex::new(Vec::new()));
        let router = InvocationTestHost(checked_test_router({
            let storage = Arc::clone(&storage);
            let resolved = Arc::clone(&resolved);
            Arc::new(move |_, client, _, _, interface, operation, payload| {
                match (interface, operation) {
                    ("clients-identity/v1", "current-principal") => {
                        use bmux_clients_plugin_api::clients_identity::{
                            IdentityError, LocalPrincipal,
                        };
                        resolved.lock().unwrap().push(client);
                        let result: Result<LocalPrincipal, IdentityError> = client
                            .ok_or(IdentityError::NoCurrentClient)
                            .and_then(|client| {
                                principals
                                    .get(&client)
                                    .map(|principal_id| LocalPrincipal {
                                        principal_id: *principal_id,
                                    })
                                    .ok_or(IdentityError::PrincipalUnavailable)
                            });
                        encode_service_message(&result)
                    }
                    ("storage-query/v1", "get") => {
                        let request: StorageGetRequest = decode_service_message(&payload)?;
                        let value = storage.lock().unwrap().get(request.key.as_str()).cloned();
                        encode_service_message(&bmux_plugin_sdk::StorageGetResponse { value })
                    }
                    ("storage-command/v1", "set") => {
                        let request: StorageSetRequest = decode_service_message(&payload)?;
                        storage
                            .lock()
                            .unwrap()
                            .insert(request.key.to_string(), request.value);
                        encode_service_message(&())
                    }
                    _ => Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                        operation: "personal_view_router",
                    }),
                }
            })
        }));
        let plugin = TabsPlugin::default();
        let invoke =
            async |client: Option<Uuid>, interface: &str, operation: &str, payload: Vec<u8>| {
                let (capability, kind) = if interface == "tabs-personal-commands/v1" {
                    ("bmux.tabs.write", ServiceKind::Command)
                } else {
                    ("bmux.tabs.read", ServiceKind::Query)
                };
                let mut context = service_test_context(
                    Some(&router),
                    interface,
                    operation,
                    payload,
                    capability,
                    kind,
                );
                context.host_service_port = Some(router.port("bmux.tabs", client));
                context.caller_client_id = client;
                let response = plugin.serve(context).await;
                assert!(response.error.is_none(), "{:?}", response.error);
                response.payload
            };
        let ensure = async |client: Option<Uuid>,
                            mutation: u128|
               -> Result<PersonalAck, PersonalViewError> {
            decode_service_message(
                &invoke(
                    client,
                    "tabs-personal-commands/v1",
                    "ensure-default",
                    encode_service_message(&personal_commands::client::EnsureDefaultRequest {
                        mutation_id: Uuid::from_u128(mutation),
                    })
                    .unwrap(),
                )
                .await,
            )
            .unwrap()
        };
        let default_view = async |client: Option<Uuid>| -> Result<PersonalView, PersonalViewError> {
            decode_service_message(
                &invoke(
                    client,
                    "tabs-personal-views/v1",
                    "default-view",
                    encode_service_message(&()).unwrap(),
                )
                .await,
            )
            .unwrap()
        };

        let a = ensure(Some(Uuid::from_u128(0xC1)), 1).await.unwrap();
        assert_eq!(
            default_view(Some(Uuid::from_u128(0xC2))).await,
            Err(PersonalViewError::NotInitialized)
        );
        let b = ensure(Some(Uuid::from_u128(0xC2)), 1).await.unwrap();
        assert_ne!(a.view_id, b.view_id);
        let view = default_view(Some(Uuid::from_u128(0xC1))).await.unwrap();
        assert_eq!(
            (view.view_id, view.owner),
            (a.view_id, Uuid::from_u128(0xA1))
        );
        let get: Result<PersonalView, PersonalViewError> = decode_service_message(
            &invoke(
                Some(Uuid::from_u128(0xC2)),
                "tabs-personal-views/v1",
                "get-view",
                encode_service_message(&tabs_personal_views::client::GetViewRequest {
                    view_id: a.view_id,
                })
                .unwrap(),
            )
            .await,
        )
        .unwrap();
        assert_eq!(get, Err(PersonalViewError::NotFound));
        // No client, or a client without a principal: no owner, no write.
        let before = storage.lock().unwrap().clone();
        assert_eq!(ensure(None, 2).await, Err(PersonalViewError::NoPrincipal));
        assert_eq!(
            ensure(Some(Uuid::from_u128(0xC3)), 2).await,
            Err(PersonalViewError::NoPrincipal)
        );
        assert_eq!(*storage.lock().unwrap(), before);
        // Every resolution saw exactly the invoking client.
        assert_eq!(
            *resolved.lock().unwrap(),
            vec![
                Some(Uuid::from_u128(0xC1)),
                Some(Uuid::from_u128(0xC2)),
                Some(Uuid::from_u128(0xC2)),
                Some(Uuid::from_u128(0xC1)),
                Some(Uuid::from_u128(0xC2)),
                None,
                Some(Uuid::from_u128(0xC3)),
            ]
        );
    }

    #[switchy_async::test]
    async fn arrangement_and_personal_view_caches_eliminate_repeat_disk_reads() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingStorage {
            inner: Mutex<BTreeMap<String, Vec<u8>>>,
            gets: AtomicUsize,
            sets: AtomicUsize,
        }

        impl CountingStorage {
            fn new() -> Self {
                Self {
                    inner: Mutex::new(BTreeMap::new()),
                    gets: AtomicUsize::new(0),
                    sets: AtomicUsize::new(0),
                }
            }
        }

        impl ServiceCaller for CountingStorage {
            fn call_service_raw(
                &self,
                _capability: &str,
                _kind: ServiceKind,
                interface_id: &str,
                operation: &str,
                payload: Vec<u8>,
            ) -> bmux_plugin_sdk::Result<Vec<u8>> {
                match (interface_id, operation) {
                    ("storage-query/v1", "get") => {
                        self.gets.fetch_add(1, Ordering::Relaxed);
                        let request: StorageGetRequest = decode_service_message(&payload)?;
                        let value = self
                            .inner
                            .lock()
                            .unwrap()
                            .get(request.key.as_str())
                            .cloned();
                        encode_service_message(&bmux_plugin_sdk::StorageGetResponse { value })
                    }
                    ("storage-command/v1", "set") => {
                        self.sets.fetch_add(1, Ordering::Relaxed);
                        let request: StorageSetRequest = decode_service_message(&payload)?;
                        self.inner
                            .lock()
                            .unwrap()
                            .insert(request.key.as_str().to_string(), request.value);
                        encode_service_message(&())
                    }
                    _ => Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                        operation: "counting_storage",
                    }),
                }
            }

            fn execute_kernel_request(
                &self,
                _request: bmux_ipc::Request,
            ) -> bmux_plugin_sdk::Result<bmux_ipc::ResponsePayload> {
                Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                    operation: "counting_storage",
                })
            }
        }

        let storage = CountingStorage::new();
        let states = Arc::new(TabsHost::default());
        let ws = Uuid::nil();
        let tab_a = Uuid::from_u128(1);
        let tab_b = Uuid::from_u128(2);

        // Seed arrangement state directly in storage, then verify first read
        // warms the cache and subsequent reads do zero `storage_get` calls.
        let initial = arrangements::State {
            orders: BTreeMap::from([(ws, vec![tab_a, tab_b])]),
            pending: BTreeMap::new(),
        };
        arrangements::write_state(&storage, &initial).unwrap();
        let gets_before = storage.gets.load(Ordering::Relaxed);
        assert_eq!(
            arrangements::read_state_cached(&states, &storage).unwrap(),
            Some(initial.clone())
        );
        assert_eq!(storage.gets.load(Ordering::Relaxed), gets_before + 1);
        assert_eq!(states.arrangement_cache.has_pending(), Some(false));

        // Repeat reads hit memory with zero storage_get calls.
        for _ in 0..5 {
            assert_eq!(
                arrangements::read_cached(&states, &storage).unwrap(),
                Some(initial.orders.clone())
            );
            assert_eq!(
                states.arrangement_cache.order_for_workspace(ws),
                Some(vec![tab_a, tab_b])
            );
        }
        assert_eq!(storage.gets.load(Ordering::Relaxed), gets_before + 1);

        // Write-through updates both storage and cache.
        let reordered = BTreeMap::from([(ws, vec![tab_b, tab_a])]);
        arrangements::write(&states, &storage, &reordered).unwrap();
        assert_eq!(
            states.arrangement_cache.order_for_workspace(ws),
            Some(vec![tab_b, tab_a])
        );
        assert_eq!(storage.gets.load(Ordering::Relaxed), gets_before + 1);

        // Personal views write-through cache: apply warms cache; repeat reads hit
        // memory with zero storage_get calls.
        let owner = personal_views::Owner::from_resolved_principal(Uuid::from_u128(0xAA)).unwrap();
        let repo = personal_views::Repository::new(&storage, Some(&states));
        let catalog = personal_views::LiveCatalog::with_states(
            &storage,
            Some(&states),
            personal_views::CatalogListing::of(Vec::new()),
        );
        let ack = repo
            .apply(
                owner,
                Uuid::from_u128(100),
                &personal_views::Command::EnsureDefault,
                &catalog,
                1,
            )
            .unwrap();
        let gets_after_commit = storage.gets.load(Ordering::Relaxed);
        for _ in 0..5 {
            assert_eq!(
                states
                    .personal_views_cache
                    .cached_get_view(owner, ack.view_id)
                    .unwrap()
                    .unwrap()
                    .view_id,
                ack.view_id
            );
            assert_eq!(
                repo.get_view(owner, ack.view_id).unwrap().view_id,
                ack.view_id
            );
        }
        assert_eq!(storage.gets.load(Ordering::Relaxed), gets_after_commit);
    }

    #[switchy_async::test]
    async fn catalog_observer_coalesces_tab_switch_burst_without_duplicate_publish() {
        use bmux_contexts_plugin_api::contexts_events::{self, ContextEvent};
        use bmux_workspaces_plugin_api::workspaces_events::{self, WorkspaceEvent};

        let bus = Arc::new(bmux_plugin::EventBus::new());
        bus.register_channel::<ContextEvent>(contexts_events::EVENT_KIND);
        bus.register_channel::<WorkspaceEvent>(workspaces_events::EVENT_KIND);
        let mut contexts_rx = Some(
            bus.subscribe::<ContextEvent>(&contexts_events::EVENT_KIND)
                .unwrap(),
        );
        let mut workspaces_rx = Some(
            bus.subscribe::<WorkspaceEvent>(&workspaces_events::EVENT_KIND)
                .unwrap(),
        );
        let tab = Uuid::from_u128(11);
        let session = Uuid::from_u128(22);
        let client = Uuid::from_u128(33);

        // Queue a full tab-click burst across both event channels.
        let _ = bus.emit(
            &contexts_events::EVENT_KIND,
            ContextEvent::Selected { context_id: tab },
        );
        let _ = bus.emit(
            &contexts_events::EVENT_KIND,
            ContextEvent::SessionActiveContextChanged {
                session_id: session,
                context_id: tab,
                initiator_client_id: Some(client),
            },
        );
        let _ = bus.emit(
            &workspaces_events::EVENT_KIND,
            WorkspaceEvent::Selected {
                workspace_id: Uuid::nil(),
                context_id: tab,
                initiator_client_id: Some(client),
            },
        );

        let first = CatalogStep::Context(contexts_rx.as_mut().unwrap().recv().await.unwrap());
        let batch = drain_catalog_batch(first, &mut contexts_rx, &mut workspaces_rx);
        assert_eq!(batch.len(), 3);
        // Both channels are now fully drained into a single coalesced batch.
        assert!(contexts_rx.as_mut().unwrap().try_recv().is_err());
        assert!(workspaces_rx.as_mut().unwrap().try_recv().is_err());
        // WorkspaceEvent::Selected maps to AttachmentsOnly (no redundant catalog publish).
        assert!(matches!(batch[2], CatalogStep::AttachmentsOnly));
        // Workspace catalog mutations still trigger a catalog publish.
        assert!(matches!(
            workspace_event_step(&WorkspaceEvent::Renamed {
                workspace_id: Uuid::nil(),
                name: "renamed".into(),
            }),
            CatalogStep::Publish
        ));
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
        assert_eq!(
            data.participants,
            [
                crate::arrangements::ID.as_str(),
                crate::personal_views::SNAPSHOT_ID.as_str()
            ]
        );
    }
}
