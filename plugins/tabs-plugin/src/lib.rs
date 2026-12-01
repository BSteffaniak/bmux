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
    }
}

mod arrangements;
mod attention;
mod bells;
mod cwd;
mod durable_storage;
mod personal_views;
mod status;
mod storage_migration;

pub use bells::BellAlerts;

use api_contexts_state::{ContextSelector, ContextSummary};
use bmux_clients_plugin_api::clients_state as api_clients_state;
use bmux_contexts_plugin_api::{contexts_commands, contexts_state as api_contexts_state};
use bmux_pane_runtime_plugin_api::{
    pane_runtime_commands as api_pane_runtime_commands,
    pane_runtime_state as api_pane_runtime_state,
};
use bmux_plugin::{HostRuntimeApi, ServiceCaller, TypedServiceCaller, prompt};
use bmux_plugin_sdk::author::{Declarations, Plugin};
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::{
    LogWriteLevel, LogWriteRequest, PromptPolicy, PromptRequest, PromptResponse, PromptValidation,
    PromptValue, StorageGetRequest, StorageSetRequest, TypedServiceRegistrationContext,
    TypedServiceRegistry,
    perf_telemetry::{PhaseChannel, PhasePayload, emit as emit_phase_timing},
};
use bmux_tabs_plugin_api::tabs_catalog_v1::{self, TabsCatalogV1Service};
use bmux_tabs_plugin_api::tabs_commands::{
    self, CloseError, FloatingPaneMoveDirection, FocusError, PaneAck, PaneDirection,
    PaneMutationError, PaneResizeDirection, PaneZoomAck, Selector, TabAck, TabError,
    TabMovePlacement, TabsCommandsService,
};
use bmux_tabs_plugin_api::tabs_personal_actions as personal_actions;
use bmux_tabs_plugin_api::tabs_personal_attachment as personal_attachment;
use bmux_tabs_plugin_api::tabs_personal_commands as personal_commands;
use bmux_tabs_plugin_api::tabs_personal_labels as personal_labels;
use bmux_tabs_plugin_api::tabs_personal_views;
use bmux_tabs_plugin_api::tabs_state::{
    self, ActiveTabPaneQueryError, ActiveTabPaneSet, FloatingPaneState, PaneState, TabEntry,
    TabsStateService,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Instant;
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

const fn dispatch_client<C: ServiceCaller + Sync + ?Sized>(
    caller: &C,
) -> bmux_plugin::ServiceCallerDispatchClient<'_, C> {
    bmux_plugin::ServiceCallerDispatchClient::new(caller)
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

fn tabs_selector_to_session_selector(
    selector: &Selector,
) -> bmux_sessions_plugin_api::sessions_state::SessionSelector {
    bmux_sessions_plugin_api::sessions_state::SessionSelector {
        id: selector.id,
        name: selector.name.clone(),
    }
}

fn list_contexts(caller: &(impl ServiceCaller + Sync)) -> Result<Vec<ContextSummary>, String> {
    let mut client = dispatch_client(caller);
    bmux_plugin::block_on_typed_dispatch(api_contexts_state::client::list_contexts(&mut client))
        .map_err(|err| typed_service_error("contexts-state/list-contexts", err))
}

fn active_workspace_id(caller: &(impl ServiceCaller + Sync)) -> Uuid {
    let mut client = dispatch_client(caller);
    bmux_plugin::block_on_typed_dispatch(
        bmux_workspaces_plugin_api::workspaces_state::client::current_workspace(&mut client),
    )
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

fn list_contexts_in_active_workspace(
    caller: &(impl ServiceCaller + Sync),
) -> Result<Vec<ContextSummary>, String> {
    Ok(filter_contexts_for_workspace(
        list_contexts(caller)?,
        active_workspace_id(caller),
    ))
}

fn current_context(caller: &(impl ServiceCaller + Sync)) -> Result<Option<ContextSummary>, String> {
    let mut client = dispatch_client(caller);
    bmux_plugin::block_on_typed_dispatch(api_contexts_state::client::current_context(&mut client))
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

fn active_tab_panes(
    caller: &(impl ServiceCaller + Sync),
) -> Result<ActiveTabPaneSet, ActiveTabPaneQueryError> {
    let tab = current_context(caller)
        .map_err(|reason| ActiveTabPaneQueryError::Failed { reason })?
        .ok_or(ActiveTabPaneQueryError::NoActiveTab)?;
    let mut client = dispatch_client(caller);
    let current_client = bmux_plugin::block_on_typed_dispatch(
        api_clients_state::client::current_client(&mut client),
    )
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
        .map_err(|reason| ActiveTabPaneQueryError::Failed { reason })?;
    active_tab_pane_set(&tab, Some(session_id), panes)
}

fn create_context(
    caller: &(impl ServiceCaller + Sync),
    name: Option<String>,
    attributes: BTreeMap<String, String>,
) -> Result<ContextSummary, String> {
    let mut client = dispatch_client(caller);
    let result = bmux_plugin::block_on_typed_dispatch(contexts_commands::client::create_context(
        &mut client,
        name.clone(),
        attributes.clone(),
    ))
    .map_err(|err| typed_service_error("contexts-commands/create-context", err))?;
    let ack = result.map_err(|err| format!("create-context failed: {err:?}"))?;
    Ok(ContextSummary {
        id: ack.id,
        name,
        attributes,
    })
}

fn rename_context(
    caller: &(impl ServiceCaller + Sync),
    selector: ContextSelector,
    name: String,
) -> Result<Uuid, String> {
    let mut client = dispatch_client(caller);
    let result = bmux_plugin::block_on_typed_dispatch(contexts_commands::client::rename_context(
        &mut client,
        selector,
        name,
    ))
    .map_err(|err| typed_service_error("contexts-commands/rename-context", err))?;
    result
        .map(|ack| ack.id)
        .map_err(|err| format!("rename-context failed: {err:?}"))
}

fn select_context(
    caller: &(impl ServiceCaller + Sync),
    selector: ContextSelector,
) -> Result<Uuid, String> {
    let mut client = dispatch_client(caller);
    let result = bmux_plugin::block_on_typed_dispatch(contexts_commands::client::select_context(
        &mut client,
        selector,
    ))
    .map_err(|err| typed_service_error("contexts-commands/select-context", err))?;
    result
        .map(|ack| ack.id)
        .map_err(|err| format!("select-context failed: {err:?}"))
}

fn close_context(
    caller: &(impl ServiceCaller + Sync),
    selector: ContextSelector,
    force: bool,
) -> Result<Uuid, String> {
    let mut client = dispatch_client(caller);
    let result = bmux_plugin::block_on_typed_dispatch(contexts_commands::client::close_context(
        &mut client,
        selector,
        force,
    ))
    .map_err(|err| typed_service_error("contexts-commands/close-context", err))?;
    result
        .map(|ack| ack.id)
        .map_err(|err| format!("close-context failed: {err:?}"))
}

/// The contexts selection authority, acting for attachments other than the
/// invoking one (`contexts-client-selection-v1`).
struct ContextsClientSelection<'a, C: ?Sized>(&'a C);

impl<C: ServiceCaller + Sync + ?Sized> personal_views::attachments::ClientSelection
    for ContextsClientSelection<'_, C>
{
    fn select_for(&self, client: Uuid, context: Uuid) -> Result<(), String> {
        use bmux_contexts_plugin_api::contexts_client_selection_v1::client::select_for_client;
        let mut dispatch = dispatch_client(self.0);
        bmux_plugin::block_on_typed_dispatch(select_for_client(&mut dispatch, client, context))
            .map_err(|err| {
                typed_service_error("contexts-client-selection-v1/select-for-client", err)
            })?
            .map(|_| ())
            .map_err(|err| format!("select-for-client failed: {err:?}"))
    }

    fn clear_for(&self, client: Uuid) -> Result<(), String> {
        use bmux_contexts_plugin_api::contexts_client_selection_v1::client::clear_for_client;
        let mut dispatch = dispatch_client(self.0);
        bmux_plugin::block_on_typed_dispatch(clear_for_client(&mut dispatch, client))
            .map_err(|err| {
                typed_service_error("contexts-client-selection-v1/clear-for-client", err)
            })?
            .map(|_| ())
            .map_err(|err| format!("clear-for-client failed: {err:?}"))
    }
}

fn resolve_session_id(
    caller: &(impl ServiceCaller + Sync),
    selector: Option<&Selector>,
) -> Result<Uuid, String> {
    if let Some(selector) = selector {
        if let Some(id) = selector.id {
            return Ok(id);
        }
        if selector.name.is_some() {
            let mut client = dispatch_client(caller);
            let result = bmux_plugin::block_on_typed_dispatch(
                bmux_sessions_plugin_api::sessions_state::client::get_session(
                    &mut client,
                    tabs_selector_to_session_selector(selector),
                ),
            )
            .map_err(|err| typed_service_error("sessions-state/get-session", err))?;
            return result
                .map(|session| session.id)
                .map_err(|err| format!("session selector did not resolve: {err:?}"));
        }
    }

    let mut client = dispatch_client(caller);
    let result = bmux_plugin::block_on_typed_dispatch(api_clients_state::client::current_client(
        &mut client,
    ))
    .map_err(|err| typed_service_error("clients-state/current-client", err))?;
    result
        .map_err(|err| format!("current client unavailable: {err:?}"))?
        .selected_session_id
        .ok_or_else(|| "current client has no selected session".to_string())
}

fn list_panes(
    caller: &(impl ServiceCaller + Sync),
    session_id: Option<Uuid>,
) -> Result<api_pane_runtime_state::SessionPaneList, String> {
    let mut client = dispatch_client(caller);
    let result = bmux_plugin::block_on_typed_dispatch(api_pane_runtime_state::client::list_panes(
        &mut client,
        session_id,
    ))
    .map_err(|err| typed_service_error("pane-runtime-state/list-panes", err))?;
    result.map_err(|err| format!("list-panes failed: {err:?}"))
}

/// Every pane's retained signals; none when the pane runtime cannot say.
fn pane_signals(caller: &(impl ServiceCaller + Sync)) -> Vec<status::RetainedSignals> {
    let mut client = dispatch_client(caller);
    bmux_plugin::block_on_typed_dispatch(api_pane_runtime_state::client::list_pane_signals(
        &mut client,
    ))
    .ok()
    .and_then(Result::ok)
    .unwrap_or_default()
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
    .collect()
}

fn list_floating_panes(
    caller: &(impl ServiceCaller + Sync),
    session_id: Option<Uuid>,
) -> Result<Vec<(Uuid, api_pane_runtime_state::FloatingPaneSummary)>, String> {
    let session_ids = if let Some(session_id) = session_id {
        vec![session_id]
    } else {
        list_contexts(caller)?
            .into_iter()
            .map(|context| context.id)
            .collect()
    };
    let mut panes = Vec::new();
    for session_id in session_ids {
        let mut client = dispatch_client(caller);
        let result = bmux_plugin::block_on_typed_dispatch(
            api_pane_runtime_state::client::list_floating_panes(&mut client, session_id),
        )
        .map_err(|err| typed_service_error("pane-runtime-state/list-floating-panes", err))?;
        if let Ok(list) = result {
            panes.extend(list.panes.into_iter().map(|pane| (session_id, pane)));
        }
    }
    Ok(panes)
}

fn resolve_target_pane_id(
    caller: &(impl ServiceCaller + Sync),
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
    let panes = list_panes(caller, Some(session_id))?.panes;
    panes
        .into_iter()
        .enumerate()
        .find(|(idx, _)| u32::try_from(*idx).ok() == Some(index))
        .map(|(_, pane)| Some(pane.id))
        .ok_or_else(|| format!("pane index '{index}' not found"))
}

fn focus_pane(
    caller: &(impl ServiceCaller + Sync),
    runtime_state: &TabRuntimeStateHandle,
    session: Option<&Selector>,
    target: Option<&Selector>,
    direction: &str,
) -> Result<api_pane_runtime_commands::PaneAck, String> {
    let session_id = resolve_session_id(caller, session)?;
    let target = resolve_target_pane_id(caller, session_id, target)?;
    let mut client = dispatch_client(caller);
    let result =
        bmux_plugin::block_on_typed_dispatch(api_pane_runtime_commands::client::focus_pane(
            &mut client,
            session_id,
            target,
            direction.to_string(),
        ))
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

fn split_pane(
    caller: &(impl ServiceCaller + Sync),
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

fn split_pane_with_policy(
    caller: &(impl ServiceCaller + Sync),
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
    let session_id = resolve_session_id(caller, session)?;
    let target = resolve_target_pane_id(caller, session_id, target)?;
    let ratio = ratio_pct.unwrap_or(50).clamp(10, 90) as u8;
    let mut client = dispatch_client(caller);
    let ack = if *policy == cwd::DirectoryPolicy::RuntimeDefault {
        bmux_plugin::block_on_typed_dispatch(api_pane_runtime_commands::client::split_pane(
            &mut client,
            session_id,
            target,
            pane_direction_name(direction).to_string(),
            ratio,
        ))
        .map_err(|err| typed_service_error("pane-runtime-commands/split-pane", err))?
        .map_err(|err| format!("split-pane failed: {err:?}"))?
    } else {
        let target = target.ok_or_else(|| {
            "directory-aware split requires an explicit attachment-local target".to_string()
        })?;
        let options = cwd::resolve_split_options(caller, policy, session_id, Some(target))?;
        bmux_plugin::block_on_typed_dispatch(
            bmux_pane_runtime_plugin_api::pane_runtime_spawn_commands_v1::client::split_shell(
                &mut client,
                session_id,
                target,
                pane_direction_name(direction).to_string(),
                ratio,
                options,
            ),
        )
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

fn launch_pane(
    caller: &(impl ServiceCaller + Sync),
    runtime_state: &TabRuntimeStateHandle,
    session: Option<&Selector>,
    target: Option<&Selector>,
    request: LaunchPaneRequest,
) -> Result<api_pane_runtime_commands::PaneAck, String> {
    let session_id = resolve_session_id(caller, session)?;
    let target = resolve_target_pane_id(caller, session_id, target)?;
    let mut client = dispatch_client(caller);
    let result =
        bmux_plugin::block_on_typed_dispatch(api_pane_runtime_commands::client::launch_pane(
            &mut client,
            session_id,
            target,
            pane_direction_name(request.direction).to_string(),
            50,
            request.name,
            request.program,
            request.args,
            request.cwd,
        ))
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

fn resize_pane(
    caller: &(impl ServiceCaller + Sync),
    session: Option<&Selector>,
    target: Option<&Selector>,
    direction: PaneResizeDirection,
    cells: u16,
) -> Result<api_pane_runtime_commands::SessionAck, String> {
    let session_id = resolve_session_id(caller, session)?;
    let target = resolve_target_pane_id(caller, session_id, target)?;
    let mut client = dispatch_client(caller);
    let result =
        bmux_plugin::block_on_typed_dispatch(api_pane_runtime_commands::client::resize_pane(
            &mut client,
            session_id,
            target,
            resize_direction_name(direction).to_string(),
            cells.max(1),
        ))
        .map_err(|err| typed_service_error("pane-runtime-commands/resize-pane", err))?;
    result.map_err(|err| format!("resize-pane failed: {err:?}"))
}

fn close_pane(
    caller: &(impl ServiceCaller + Sync),
    runtime_state: &TabRuntimeStateHandle,
    session: Option<&Selector>,
    target: Option<&Selector>,
) -> Result<api_pane_runtime_commands::PaneAck, String> {
    let session_id = resolve_session_id(caller, session)?;
    let target = resolve_target_pane_id(caller, session_id, target)?;
    let mut client = dispatch_client(caller);
    let result = bmux_plugin::block_on_typed_dispatch(
        api_pane_runtime_commands::client::close_pane(&mut client, session_id, target),
    )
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
fn restart_pane(
    caller: &(impl ServiceCaller + Sync),
    runtime_state: &TabRuntimeStateHandle,
    session: Option<&Selector>,
    target: Option<&Selector>,
) -> Result<api_pane_runtime_commands::PaneAck, String> {
    let session_id = resolve_session_id(caller, session)?;
    let target = resolve_target_pane_id(caller, session_id, target)?;
    let mut client = dispatch_client(caller);
    let result = bmux_plugin::block_on_typed_dispatch(
        api_pane_runtime_commands::client::restart_pane(&mut client, session_id, target),
    )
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

fn create_floating_pane(
    caller: &(impl ServiceCaller + Sync),
    session: Option<&Selector>,
    target: Option<&Selector>,
    options: FloatingPaneCommandOptions,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let session_id = resolve_session_id(caller, session)?;
    let target = resolve_target_pane_id(caller, session_id, target)?;
    let context_id = current_context(caller)
        .ok()
        .flatten()
        .map(|context| context.id);
    let mut client = dispatch_client(caller);
    let result = bmux_plugin::block_on_typed_dispatch(
        api_pane_runtime_commands::client::create_floating_pane(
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
        ),
    )
    .map_err(|err| typed_service_error("pane-runtime-commands/create-floating-pane", err))?;
    result.map_err(|err| format!("create-floating-pane failed: {err:?}"))
}

fn create_floating_pane_command(
    caller: &(impl ServiceCaller + Sync),
    options: FloatingPaneCommandOptions,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    create_floating_pane(caller, None, None, options)
}

fn mutate_floating_pane(
    caller: &(impl ServiceCaller + Sync),
    session: Option<&Selector>,
    target: &Selector,
    command: &str,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let session_id = resolve_session_id(caller, session)?;
    let pane_id = resolve_target_pane_id(caller, session_id, Some(target))?
        .ok_or_else(|| "floating pane target did not resolve".to_string())?;
    let mut client = dispatch_client(caller);
    let result = match command {
        "focus" => bmux_plugin::block_on_typed_dispatch(
            api_pane_runtime_commands::client::focus_floating_pane(
                &mut client,
                session_id,
                pane_id,
            ),
        ),
        "raise" => bmux_plugin::block_on_typed_dispatch(
            api_pane_runtime_commands::client::raise_floating_pane(
                &mut client,
                session_id,
                pane_id,
            ),
        ),
        "lower" => bmux_plugin::block_on_typed_dispatch(
            api_pane_runtime_commands::client::lower_floating_pane(
                &mut client,
                session_id,
                pane_id,
            ),
        ),
        "close" => bmux_plugin::block_on_typed_dispatch(
            api_pane_runtime_commands::client::close_floating_pane(
                &mut client,
                session_id,
                pane_id,
            ),
        ),
        other => return Err(format!("unknown floating pane command '{other}'")),
    }
    .map_err(|err| typed_service_error("pane-runtime-commands/floating-pane", err))?;
    result.map_err(|err| format!("{command}-floating-pane failed: {err:?}"))
}

fn mutate_floating_pane_command(
    caller: &(impl ServiceCaller + Sync),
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
}

fn move_floating_pane(
    caller: &(impl ServiceCaller + Sync),
    session: Option<&Selector>,
    target: &Selector,
    origin_x: u16,
    origin_y: u16,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let session_id = resolve_session_id(caller, session)?;
    let pane_id = resolve_target_pane_id(caller, session_id, Some(target))?
        .ok_or_else(|| "floating pane target did not resolve".to_string())?;
    let mut client = dispatch_client(caller);
    let result = bmux_plugin::block_on_typed_dispatch(
        api_pane_runtime_commands::client::move_floating_pane(
            &mut client,
            session_id,
            pane_id,
            origin_x,
            origin_y,
        ),
    )
    .map_err(|err| typed_service_error("pane-runtime-commands/move-floating-pane", err))?;
    result.map_err(|err| format!("move-floating-pane failed: {err:?}"))
}

fn move_floating_pane_command(
    caller: &(impl ServiceCaller + Sync),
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
}

fn resize_floating_pane(
    caller: &(impl ServiceCaller + Sync),
    session: Option<&Selector>,
    target: &Selector,
    width: u16,
    height: u16,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let session_id = resolve_session_id(caller, session)?;
    let pane_id = resolve_target_pane_id(caller, session_id, Some(target))?
        .ok_or_else(|| "floating pane target did not resolve".to_string())?;
    let mut client = dispatch_client(caller);
    let result = bmux_plugin::block_on_typed_dispatch(
        api_pane_runtime_commands::client::resize_floating_pane(
            &mut client,
            session_id,
            pane_id,
            width,
            height,
        ),
    )
    .map_err(|err| typed_service_error("pane-runtime-commands/resize-floating-pane", err))?;
    result.map_err(|err| format!("resize-floating-pane failed: {err:?}"))
}

fn resize_floating_pane_command(
    caller: &(impl ServiceCaller + Sync),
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
}

const fn selector_by_id(id: Uuid) -> Selector {
    Selector {
        id: Some(id),
        name: None,
        index: None,
    }
}

fn active_floating_pane(
    caller: &(impl ServiceCaller + Sync),
    session: Option<&Selector>,
) -> Result<(Selector, api_pane_runtime_state::FloatingPaneSummary), String> {
    let requested_session_id = session
        .map(|selector| resolve_session_id(caller, Some(selector)))
        .transpose()?;
    let mut panes = list_floating_panes(caller, requested_session_id)?;
    panes.sort_by_key(|(session_id, pane)| (*session_id, pane.z, pane.pane_id));
    let (session_id, pane) = panes
        .iter()
        .find(|(_, pane)| pane.cursor_owner)
        .or_else(|| panes.iter().find(|(_, pane)| pane.visible))
        .ok_or_else(|| "no floating panes found".to_string())?;
    Ok((selector_by_id(*session_id), pane.clone()))
}

fn active_floating_pane_target(
    caller: &(impl ServiceCaller + Sync),
    session: Option<&Selector>,
) -> Result<(Selector, Selector), String> {
    let (session_id, pane) = active_floating_pane(caller, session)?;
    Ok((session_id, selector_by_id(pane.pane_id)))
}

fn next_floating_pane_target(
    caller: &(impl ServiceCaller + Sync),
    session: Option<&Selector>,
) -> Result<(Selector, Selector), String> {
    let requested_session_id = session
        .map(|selector| resolve_session_id(caller, Some(selector)))
        .transpose()?;
    let mut panes = list_floating_panes(caller, requested_session_id)?;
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

fn mutate_active_floating_pane(
    caller: &(impl ServiceCaller + Sync),
    session: Option<&Selector>,
    command: &str,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let (owner_session, target) = active_floating_pane_target(caller, session)?;
    mutate_floating_pane(caller, Some(&owner_session), &target, command)
}

fn focus_next_floating_pane(
    caller: &(impl ServiceCaller + Sync),
    session: Option<&Selector>,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let (owner_session, target) = next_floating_pane_target(caller, session)?;
    mutate_floating_pane(caller, Some(&owner_session), &target, "focus")
}

fn move_active_floating_pane(
    caller: &(impl ServiceCaller + Sync),
    session: Option<&Selector>,
    direction: FloatingPaneMoveDirection,
    cells: u16,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let (owner_session, pane) = active_floating_pane(caller, session)?;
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
}

fn resize_active_floating_pane(
    caller: &(impl ServiceCaller + Sync),
    session: Option<&Selector>,
    direction: PaneResizeDirection,
    cells: u16,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let (owner_session, pane) = active_floating_pane(caller, session)?;
    let target = selector_by_id(pane.pane_id);
    let cells = cells.max(1);
    let (x, y, w, h) = floating_resize_geometry(&pane, direction, cells);
    if x != pane.x || y != pane.y {
        move_floating_pane(caller, Some(&owner_session), &target, x, y)?;
    }
    resize_floating_pane(caller, Some(&owner_session), &target, w, h)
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

fn set_floating_pane_z(
    caller: &(impl ServiceCaller + Sync),
    session: Option<&Selector>,
    target: &Selector,
    z: i32,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let session_id = resolve_session_id(caller, session)?;
    let pane_id = resolve_target_pane_id(caller, session_id, Some(target))?
        .ok_or_else(|| "floating pane target did not resolve".to_string())?;
    let mut client = dispatch_client(caller);
    let result = bmux_plugin::block_on_typed_dispatch(
        api_pane_runtime_commands::client::set_floating_pane_z(&mut client, session_id, pane_id, z),
    )
    .map_err(|err| typed_service_error("pane-runtime-commands/set-floating-pane-z", err))?;
    result.map_err(|err| format!("set-floating-pane-z failed: {err:?}"))
}

fn set_floating_pane_z_command(
    caller: &(impl ServiceCaller + Sync),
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
}

fn set_floating_pane_layer(
    caller: &(impl ServiceCaller + Sync),
    session: Option<&Selector>,
    target: &Selector,
    layer: String,
) -> Result<api_pane_runtime_commands::FloatingPaneAck, String> {
    let session_id = resolve_session_id(caller, session)?;
    let pane_id = resolve_target_pane_id(caller, session_id, Some(target))?
        .ok_or_else(|| "floating pane target did not resolve".to_string())?;
    let mut client = dispatch_client(caller);
    let result = bmux_plugin::block_on_typed_dispatch(
        api_pane_runtime_commands::client::set_floating_pane_layer(
            &mut client,
            session_id,
            pane_id,
            layer,
        ),
    )
    .map_err(|err| typed_service_error("pane-runtime-commands/set-floating-pane-layer", err))?;
    result.map_err(|err| format!("set-floating-pane-layer failed: {err:?}"))
}

fn set_floating_pane_layer_command(
    caller: &(impl ServiceCaller + Sync),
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
}

fn zoom_pane(
    caller: &(impl ServiceCaller + Sync),
    runtime_state: &TabRuntimeStateHandle,
    session: Option<&Selector>,
) -> Result<PaneZoomAck, String> {
    let session_id = resolve_session_id(caller, session)?;
    let mut client = dispatch_client(caller);
    let result = bmux_plugin::block_on_typed_dispatch(
        api_pane_runtime_commands::client::zoom_pane(&mut client, session_id),
    )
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
        // The pane-runtime focus primitive is currently ordered-cycle based
        // (`next`/`prev`). Preserve directional keybindings by folding
        // spatial directions onto that stable primitive until pane geometry
        // selection moves behind the typed tabs facade.
        PaneDirection::Left | PaneDirection::Up => Some("prev"),
        PaneDirection::Right | PaneDirection::Down => Some("next"),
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

fn emit_tabs_plugin_phase_timing(payload: &serde_json::Value) {
    emit_phase_timing(PhaseChannel::Plugin, payload);
}

fn emit_pane_event(
    runtime_state: &TabRuntimeStateHandle,
    event: bmux_tabs_plugin_api::tabs_events::PaneEvent,
) {
    if let Some(events) = tab_events(runtime_state) {
        let _ = events.emit(&bmux_tabs_plugin_api::tabs_events::EVENT_KIND, event);
    }
}

/// Previous-tab history keyed by `(client, workspace)`. Only invocations that
/// act for a client have history: a caller-less switch records nothing and a
/// caller-less `last-tab` has no previous tab, so no shared slot ever stands in
/// for a client. Command handlers and services share the same map.
type LastSelectedByClient = Arc<Mutex<BTreeMap<(Uuid, Uuid), Uuid>>>;

#[derive(Debug, Default)]
struct TabRuntimeState {
    #[cfg(test)]
    tab_order_ids: Option<Vec<Uuid>>,
    #[cfg(test)]
    tab_order_dirty: bool,
    known_contexts: BTreeMap<Uuid, Option<String>>,
    /// The bus this activation received. `None` (for example a dynamic
    /// artifact) drops tab events; there is no process-wide bus.
    events: Option<Arc<bmux_plugin::EventBus>>,
    /// This activation's view of the host state registry; an empty private
    /// one before activation, never a process-wide one.
    states: Arc<bmux_plugin::PluginStateRegistry>,
}

type TabRuntimeStateHandle = Arc<Mutex<TabRuntimeState>>;

fn tab_states(runtime_state: &TabRuntimeStateHandle) -> Arc<bmux_plugin::PluginStateRegistry> {
    runtime_state.lock().map_or_else(
        |_| Arc::new(bmux_plugin::PluginStateRegistry::new()),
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
    last_selected_by_client: LastSelectedByClient,
    runtime_state: TabRuntimeStateHandle,
    /// Per-attachment personal view bindings; transient, never stored.
    attachments: AttachmentsHandle,
    /// The live activation's status board, for its last attention write at
    /// deactivation (the observer's task scope is closed by then).
    status_board: Arc<Mutex<Option<StatusBoardHandle>>>,
}

type StatusBoardHandle = Arc<Mutex<status::StatusBoard>>;

impl Plugin for TabsPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.blocking_activate(Self::activate_with_async)
            .blocking_deactivate(Self::deactivate)
            .blocking_command("explain-spawn-directory", Self::run_command)
            .blocking_command("new-tab", Self::run_command)
            .blocking_command("rename-tab", Self::run_command)
            .blocking_command("rename-tab-by-id", Self::run_command)
            .blocking_command("list-tabs", Self::run_command)
            .blocking_command("kill-tab", Self::run_command)
            .blocking_command("kill-all-tabs", Self::run_command)
            .blocking_command("switch-tab", Self::run_command)
            .blocking_command("move-tab", Self::run_command)
            .blocking_command("next-tab", Self::run_command)
            .blocking_command("prev-tab", Self::run_command)
            .blocking_command("last-tab", Self::run_command)
            .blocking_command("goto-tab", Self::run_command)
            .blocking_command("close-current-tab", Self::run_command)
            .blocking_command("remove-from-view", Self::run_command)
            .blocking_command("undo-remove-from-view", Self::run_command)
            .blocking_command("open-tab", Self::run_command)
            .blocking_command("add-tab-to-view", Self::run_command)
            .blocking_command("list-views", Self::run_command)
            .blocking_command("create-view", Self::run_command)
            .blocking_command("switch-view", Self::run_command)
            .blocking_command("rename-view", Self::run_command)
            .blocking_command("delete-view", Self::run_command)
            .blocking_command("set-default-view", Self::run_command)
            .blocking_command("set-tab-label", Self::run_command)
            .blocking_command("clear-tab-label", Self::run_command)
            .blocking_command("reset-order", Self::run_command)
            .blocking_command("focus-pane-in-direction", Self::run_command)
            .blocking_command("split-pane", Self::run_command)
            .blocking_command("resize-pane", Self::run_command)
            .blocking_command("zoom-pane", Self::run_command)
            .blocking_command("list-floating-panes", Self::run_command)
            .blocking_command("create-floating-pane", Self::run_command)
            .blocking_command("focus-floating-pane", Self::run_command)
            .blocking_command("raise-floating-pane", Self::run_command)
            .blocking_command("lower-floating-pane", Self::run_command)
            .blocking_command("focus-next-floating-pane", Self::run_command)
            .blocking_command("raise-active-floating-pane", Self::run_command)
            .blocking_command("lower-active-floating-pane", Self::run_command)
            .blocking_command("close-active-floating-pane", Self::run_command)
            .blocking_command("move-floating-pane", Self::run_command)
            .blocking_command("resize-floating-pane", Self::run_command)
            .blocking_command("move-active-floating-pane", Self::run_command)
            .blocking_command("resize-active-floating-pane", Self::run_command)
            .blocking_command("set-floating-pane-z", Self::run_command)
            .blocking_command("set-floating-pane-layer", Self::run_command)
            .blocking_command("close-floating-pane", Self::run_command)
            .blocking_command("close-active-pane", Self::run_command)
            .blocking_command("restart-pane", Self::run_command)
            .blocking_services(Self::invoke_service, None)
            .typed_services(|plugin, context, registry| {
                plugin.register_typed_services(&context, registry);
                Ok(())
            });
    }
}

impl TabsPlugin {
    fn activate(
        &self,
        context: &NativeLifecycleContext,
        _tasks: Option<bmux_plugin_sdk::HostAsyncHandle>,
    ) -> std::result::Result<(), PluginCommandError> {
        cwd::CwdSettings::parse(context.settings.as_ref())
            .map_err(PluginCommandError::invalid_arguments)?;
        attention::FailedClears::parse(context.settings.as_ref())
            .map_err(PluginCommandError::invalid_arguments)?;
        durable_storage::configure(&context.connection.data_dir)
            .map_err(PluginCommandError::failed)?;
        let migration_guard = TAB_ORDER_MUTATION
            .lock()
            .map_err(PluginCommandError::failed)?;
        storage_migration::migrate(std::path::Path::new(&context.connection.data_dir))
            .map_err(PluginCommandError::failed)?;
        drop(migration_guard);
        let events = bmux_plugin::activation_event_bus(context);
        {
            let mut runtime_state = self
                .runtime_state
                .lock()
                .map_err(|_| PluginCommandError::failed("tab runtime state poisoned"))?;
            runtime_state.events.clone_from(&events);
            runtime_state.states = bmux_plugin::activation_state_registry(context);
        }
        arrangements::activate(context, self.runtime_state.clone())
            .map_err(PluginCommandError::failed)?;
        personal_views::activate(context, &tab_states(&self.runtime_state))
            .map_err(PluginCommandError::failed)?;
        // Register the typed event-bus channel for pane-event so
        // subscribers (decoration, future UI plugins) can wait on
        // `subscribe::<PaneEvent>(...)` without racing the first emit.
        let Some(events) = events else {
            return Ok(());
        };
        events.register_channel::<bmux_tabs_plugin_api::tabs_events::PaneEvent>(
            bmux_tabs_plugin_api::tabs_events::EVENT_KIND,
        );

        // Register the reactive state channel carrying the ordered
        // tab list. The attach tab bar subscribes via
        // `subscribe_state::<TabListSnapshot>` and observes every
        // order mutation without polling. Seed with an empty snapshot
        // — the first real publish happens on the first mutation
        // (new-tab / switch-tab / …). If a consumer activates
        // before the first mutation they see an empty list, which
        // correctly reflects that no tabs exist yet.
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
        Ok(())
    }

    fn run_command(&self, context: &NativeCommandContext) -> Result<i32, PluginCommandError> {
        durable_storage::configure(&context.connection.data_dir)
            .map_err(PluginCommandError::failed)?;
        handle_command(self, context)?;
        Ok(EXIT_OK)
    }

    #[allow(clippy::too_many_lines)] // route_service! covers every tabs-commands op; the block is naturally long.
    fn invoke_service(&self, context: &NativeServiceContext) -> ServiceResponse {
        if let Err(error) = durable_storage::configure(&context.connection.data_dir) {
            return ServiceResponse::error("storage_authority_unavailable", error);
        }
        bmux_plugin_sdk::route_service!(context, {
            "tabs-placement-v1", "place-tab" => |req: PlaceTabArgs, ctx| {
                Ok(place_tab(ctx, &self.runtime_state, req.context_id, req.workspace_id))
            },
            "tabs-catalog-v1", "list-tabs" => |_req: (), ctx| {
                Ok(list_catalog(ctx))
            },
            "tabs-personal-views/v1", "list-views" => |_req: (), ctx| {
                Ok::<_, ServiceResponse>(personal_views::list_views_for_caller(ctx))
            },
            "tabs-personal-views/v1", "get-view" => |req: tabs_personal_views::client::GetViewRequest, ctx| {
                Ok::<_, ServiceResponse>(personal_views::get_view_for_caller(ctx, req.view_id))
            },
            "tabs-personal-views/v1", "default-view" => |_req: (), ctx| {
                Ok::<_, ServiceResponse>(personal_views::default_view_for_caller(ctx))
            },
            "tabs-personal-commands/v1", "ensure-default" => |req: personal_commands::client::EnsureDefaultRequest, ctx| {
                Ok::<_, ServiceResponse>(self.personal_command(ctx, req.mutation_id, &personal_views::Command::EnsureDefault))
            },
            "tabs-personal-commands/v1", "create-view" => |req: personal_commands::client::CreateViewRequest, ctx| {
                Ok::<_, ServiceResponse>(self.personal_command(ctx, req.mutation_id, &personal_views::Command::CreateView { view_id: req.view_id, name: req.name }))
            },
            "tabs-personal-commands/v1", "rename-view" => |req: personal_commands::client::RenameViewRequest, ctx| {
                Ok::<_, ServiceResponse>(self.personal_command(ctx, req.mutation_id, &personal_views::Command::RenameView { view_id: req.view_id, expected_revision: req.expected_revision, name: req.name }))
            },
            "tabs-personal-commands/v1", "delete-view" => |req: personal_commands::client::DeleteViewRequest, ctx| {
                Ok::<_, ServiceResponse>(self.personal_command(ctx, req.mutation_id, &personal_views::Command::DeleteView { view_id: req.view_id, expected_revision: req.expected_revision }))
            },
            "tabs-personal-commands/v1", "set-default-view" => |req: personal_commands::client::SetDefaultViewRequest, ctx| {
                Ok::<_, ServiceResponse>(self.personal_command(ctx, req.mutation_id, &personal_views::Command::SetDefaultView { view_id: req.view_id }))
            },
            "tabs-personal-commands/v1", "initialize-workspace" => |req: personal_commands::client::InitializeWorkspaceRequest, ctx| {
                Ok::<_, ServiceResponse>(self.personal_command(ctx, req.mutation_id, &personal_views::Command::InitializeWorkspace { view_id: req.view_id, expected_revision: req.expected_revision, workspace_id: req.workspace_id }))
            },
            "tabs-personal-commands/v1", "add-tab" => |req: personal_commands::client::AddTabRequest, ctx| {
                Ok::<_, ServiceResponse>(self.personal_command(ctx, req.mutation_id, &personal_views::Command::AddTab { view_id: req.view_id, expected_revision: req.expected_revision, context_id: req.context_id, before: req.before }))
            },
            "tabs-personal-commands/v1", "remove-tab" => |req: personal_commands::client::RemoveTabRequest, ctx| {
                Ok::<_, ServiceResponse>(self.personal_command(ctx, req.mutation_id, &personal_views::Command::RemoveTab { view_id: req.view_id, expected_revision: req.expected_revision, member_id: req.member_id }))
            },
            "tabs-personal-commands/v1", "move-tab" => |req: personal_commands::client::MoveTabRequest, ctx| {
                Ok::<_, ServiceResponse>(self.personal_command(ctx, req.mutation_id, &personal_views::Command::MoveTab { view_id: req.view_id, expected_revision: req.expected_revision, member_id: req.member_id, before: req.before }))
            },
            "tabs-personal-commands/v1", "set-label" => |req: personal_commands::client::SetLabelRequest, ctx| {
                Ok::<_, ServiceResponse>(self.personal_command(ctx, req.mutation_id, &personal_views::Command::SetLabel { view_id: req.view_id, expected_revision: req.expected_revision, member_id: req.member_id, label: req.label }))
            },
            "tabs-personal-attachment/v1", "current-binding" => |_req: (), ctx| {
                Ok::<_, ServiceResponse>(self.with_attachment_env(ctx, |env| {
                    self.attachments.current_binding(env, ctx.caller_client_id)
                }))
            },
            "tabs-personal-attachment/v1", "bind-view" => |req: personal_attachment::client::BindViewRequest, ctx| {
                Ok::<_, ServiceResponse>(self.with_attachment_env(ctx, |env| {
                    self.attachments.bind_view(env, ctx.caller_client_id, req.view_id, req.expected_binding_revision)
                }))
            },
            "tabs-personal-attachment/v1", "select-member" => |req: personal_attachment::client::SelectMemberRequest, ctx| {
                Ok::<_, ServiceResponse>(self.with_attachment_env(ctx, |env| {
                    // The ordinary tab switch: contexts selection for this
                    // client, with its per-client history.
                    self.attachments.select_member(env, ctx.caller_client_id, req.member_id, req.expected_binding_revision, |context_id| {
                        switch_tab(ctx, &self.runtime_state, context_selector_by_id(context_id), &self.last_selected_by_client, ctx.caller_client_id).map(|_| ())
                    })
                }))
            },
            "tabs-personal-labels/v1", "set-label" => |req: personal_labels::client::SetLabelRequest, ctx| {
                Ok::<_, ServiceResponse>(self.with_attachment_env(ctx, |env| {
                    self.attachments.set_label(env, ctx.caller_client_id, req.context_id, req.label.as_deref())
                }))
            },
            "tabs-personal-actions/v1", "add-tab" => |req: personal_actions::client::AddTabRequest, ctx| {
                Ok::<_, ServiceResponse>(self.personal_action(ctx, ctx.caller_client_id, req.context_id, PersonalAction::Add))
            },
            "tabs-personal-actions/v1", "open-tab" => |req: personal_actions::client::OpenTabRequest, ctx| {
                Ok::<_, ServiceResponse>(self.personal_action(ctx, ctx.caller_client_id, req.context_id, PersonalAction::Open))
            },
            "tabs-personal-actions/v1", "remove-tab" => |req: personal_actions::client::RemoveTabRequest, ctx| {
                Ok::<_, ServiceResponse>(self.personal_action(ctx, ctx.caller_client_id, req.context_id, PersonalAction::Remove))
            },
            "tabs-personal-actions/v1", "move-tab" => |req: personal_actions::client::MoveTabRequest, ctx| {
                Ok::<_, ServiceResponse>(self.personal_action(ctx, ctx.caller_client_id, req.context_id, PersonalAction::Move { before: req.before }))
            },
            "tabs-state", "list-tabs" => |req: ListTabsArgs, ctx| {
                let tabs = list_tabs(ctx, &self.runtime_state, req.session.as_deref(), ActiveMarking::Caller)
                    .map_err(|e| ServiceResponse::error("list_failed", e))?;
                Ok(tabs)
            },
            "tabs-state", "active-tab-panes" => |_req: (), ctx| {
                Ok::<_, ServiceResponse>(active_tab_panes(ctx))
            },
            "tabs-commands", "new-tab" => |req: NewTabArgs, ctx| {
                let bound = self.attachments.bound_view(ctx.caller_client_id);
                Ok::<_, ServiceResponse>(create_tab_with_settings(ctx, &self.runtime_state, req.name, ctx.settings.as_ref(), bound)
                    .map_err(|reason| TabError::Failed { reason }))
            },
            "tabs-commands", "rename-tab" => |req: RenameTabArgs, ctx| {
                Ok::<_, ServiceResponse>(rename_tab(ctx, &self.runtime_state, &req.name)
                    .map_err(|reason| TabError::Failed { reason }))
            },
            "tabs-commands", "rename-tab-by-id" => |req: RenameTabByIdArgs, ctx| {
                Ok::<_, ServiceResponse>(rename_tab_by_id(ctx, &self.runtime_state, req.id, &req.name)
                    .map_err(|reason| TabError::Failed { reason }))
            },
            "tabs-commands", "kill-tab" => |req: KillTabArgs, ctx| {
                let result = parse_selector(&req.target)
                    .and_then(|selector| kill_tab(ctx, &self.runtime_state, selector, req.force_local))
                    .map_err(|reason| TabError::Failed { reason });
                Ok::<_, ServiceResponse>(result)
            },
            "tabs-commands", "kill-all-tabs" => |req: KillAllTabsArgs, ctx| {
                Ok::<_, ServiceResponse>(kill_all_tabs(ctx, &self.runtime_state, req.force_local)
                    .map_err(|reason| TabError::Failed { reason }))
            },
            "tabs-commands", "switch-tab" => |req: SwitchTabArgs, ctx| {
                let result = parse_selector(&req.target).and_then(|selector| {
                    switch_tab(
                        ctx,
                        &self.runtime_state,
                        selector,
                        &self.last_selected_by_client,
                        ctx.caller_client_id,
                    )
                }).map_err(|reason| TabError::Failed { reason });
                Ok::<_, ServiceResponse>(result)
            },
            "tabs-commands", "move-tab" => |req: MoveTabArgs, ctx| {
                Ok::<_, ServiceResponse>(move_tab(ctx, &self.runtime_state, req.source, req.target, req.placement)
                    .map_err(|reason| TabError::Failed { reason }))
            },
            "tabs-commands", "focus-pane" => |req: FocusPaneArgs, ctx| {
                let target = Selector { id: Some(req.id), name: None, index: None };
                Ok::<_, ServiceResponse>(focus_pane(ctx, &self.runtime_state, None, Some(&target), "")
                    .map(|_| ())
                    .map_err(|reason| bmux_tabs_plugin_api::tabs_commands::FocusError::FocusDenied { reason }))
            },
            "tabs-commands", "close-pane" => |req: ClosePaneArgs, ctx| {
                let target = Selector { id: Some(req.id), name: None, index: None };
                Ok::<_, ServiceResponse>(close_pane(ctx, &self.runtime_state, None, Some(&target))
                    .map(|_| ())
                    .map_err(|reason| bmux_tabs_plugin_api::tabs_commands::CloseError::CloseDenied { reason }))
            },
            "tabs-commands", "focus-pane-by-selector" => |req: FocusPaneBySelectorArgs, ctx| {
                Ok::<_, ServiceResponse>(focus_pane(ctx, &self.runtime_state, req.session.as_ref(), Some(&req.target), "")
                    .map(|ack| PaneAck { ok: true, pane_id: Some(ack.pane_id) })
                    .map_err(|reason| bmux_tabs_plugin_api::tabs_commands::PaneMutationError::Failed { reason }))
            },
            "tabs-commands", "close-pane-by-selector" => |req: ClosePaneBySelectorArgs, ctx| {
                Ok::<_, ServiceResponse>(close_pane(ctx, &self.runtime_state, req.session.as_ref(), Some(&req.target))
                    .map(|ack| PaneAck { ok: true, pane_id: Some(ack.pane_id) })
                    .map_err(|reason| bmux_tabs_plugin_api::tabs_commands::PaneMutationError::Failed { reason }))
            },
            "tabs-commands", "close-active-pane" => |req: CloseActivePaneArgs, ctx| {
                Ok::<_, ServiceResponse>(close_pane(ctx, &self.runtime_state, req.session.as_ref(), None)
                    .map(|ack| PaneAck { ok: true, pane_id: Some(ack.pane_id) })
                    .map_err(|reason| bmux_tabs_plugin_api::tabs_commands::PaneMutationError::Failed { reason }))
            },
            "tabs-commands", "focus-pane-in-direction" => |req: FocusPaneInDirectionArgs, ctx| {
                let Some(focus_dir) = focus_direction_name(req.direction) else {
                    return Ok::<_, ServiceResponse>(Err(bmux_tabs_plugin_api::tabs_commands::PaneMutationError::InvalidArgument { reason: "direction must be left/right/up/down".into() }));
                };
                Ok::<_, ServiceResponse>(focus_pane(ctx, &self.runtime_state, req.session.as_ref(), None, focus_dir)
                    .map(|ack| PaneAck { ok: true, pane_id: Some(ack.pane_id) })
                    .map_err(|reason| bmux_tabs_plugin_api::tabs_commands::PaneMutationError::Failed { reason }))
            },
            "tabs-commands", "split-pane" => |req: SplitPaneArgs, ctx| {
                let result: Result<PaneAck, bmux_tabs_plugin_api::tabs_commands::PaneMutationError> =
                    split_pane(ctx, &self.runtime_state, req.session.as_ref(), req.target.as_ref(), req.direction, req.ratio_pct, ctx.settings.as_ref())
                        .map(|ack| PaneAck { ok: true, pane_id: Some(ack.pane_id) })
                        .map_err(|reason| bmux_tabs_plugin_api::tabs_commands::PaneMutationError::Failed { reason });
                Ok::<_, ServiceResponse>(result)
            },
            "tabs-commands", "launch-pane" => |req: LaunchPaneArgs, ctx| {
                Ok::<_, ServiceResponse>(launch_pane(ctx, &self.runtime_state, req.session.as_ref(), req.target.as_ref(), LaunchPaneRequest {
                    direction: req.direction,
                    name: req.name,
                    program: req.program,
                    args: req.args,
                    cwd: None,
                })
                    .map(|ack| PaneAck { ok: true, pane_id: Some(ack.pane_id) })
                    .map_err(|reason| bmux_tabs_plugin_api::tabs_commands::PaneMutationError::Failed { reason }))
            },
            "tabs-commands", "resize-pane" => |req: ResizePaneArgs, ctx| {
                Ok::<_, ServiceResponse>(resize_pane(ctx, req.session.as_ref(), req.target.as_ref(), req.direction, req.cells)
                    .map(|_| PaneAck { ok: true, pane_id: None })
                    .map_err(|reason| bmux_tabs_plugin_api::tabs_commands::PaneMutationError::Failed { reason }))
            },
            "tabs-commands", "focus-floating-pane" => |req: FocusPaneBySelectorArgs, ctx| {
                Ok::<_, ServiceResponse>(mutate_floating_pane(ctx, req.session.as_ref(), &req.target, "focus")
                    .map(|ack| PaneAck { ok: true, pane_id: Some(ack.pane_id) })
                    .map_err(|reason| bmux_tabs_plugin_api::tabs_commands::PaneMutationError::Failed { reason }))
            },
            "tabs-commands", "move-floating-pane" => |req: MoveFloatingPaneArgs, ctx| {
                Ok::<_, ServiceResponse>(move_floating_pane(ctx, req.session.as_ref(), &req.target, req.x, req.y)
                    .map(|ack| PaneAck { ok: true, pane_id: Some(ack.pane_id) })
                    .map_err(|reason| bmux_tabs_plugin_api::tabs_commands::PaneMutationError::Failed { reason }))
            },
            "tabs-commands", "zoom-pane" => |req: ZoomPaneArgs, ctx| {
                Ok::<_, ServiceResponse>(zoom_pane(ctx, &self.runtime_state, req.session.as_ref())
                    .map_err(|reason| bmux_tabs_plugin_api::tabs_commands::PaneMutationError::Failed { reason }))
            },
            "tabs-commands", "restart-pane" => |req: RestartPaneArgs, ctx| {
                Ok::<_, ServiceResponse>(restart_pane(ctx, &self.runtime_state, req.session.as_ref(), req.target.as_ref())
                    .map(|ack| PaneAck { ok: true, pane_id: Some(ack.pane_id) })
                    .map_err(|reason| bmux_tabs_plugin_api::tabs_commands::PaneMutationError::Failed { reason }))
            },
        })
    }

    /// One `tabs-personal-commands/v1` operation for the invoking client.
    fn personal_command(
        &self,
        context: &NativeServiceContext,
        mutation_id: Uuid,
        command: &personal_views::Command,
    ) -> Result<
        bmux_tabs_plugin_api::tabs_personal_commands::PersonalAck,
        bmux_tabs_plugin_api::tabs_personal_views::PersonalViewError,
    > {
        let result = personal_views::apply_for_caller(
            context,
            &tab_states(&self.runtime_state),
            mutation_id,
            command,
        );
        if result.is_ok() {
            // Republish to every attachment bound to the edited view.
            self.attachments.schedule();
        }
        result
    }

    /// Run one `tabs-personal-attachment/v1` operation with the invocation as
    /// the caller and the host's attachment state.
    fn with_attachment_env<C: HostRuntimeApi + Sync, T>(
        &self,
        context: &C,
        operation: impl FnOnce(&personal_views::attachments::Env<'_, C>) -> T,
    ) -> T {
        let states = tab_states(&self.runtime_state);
        let sink = personal_views::attachments::host_wire_sink(&states);
        let host = personal_views::attachments::RegistryHost(&states);
        let selection = ContextsClientSelection(context);
        operation(&personal_views::attachments::Env {
            caller: context,
            states: Some(&states),
            host: &host,
            selection: &selection,
            sink: sink.as_deref(),
            now_ms: status::now_ms(),
        })
    }

    /// The caller's personal navigation order in `workspace`
    /// ([`personal_views::attachments::Attachments::navigation_order`]).
    fn personal_order<C: HostRuntimeApi + Sync>(
        &self,
        context: &C,
        client: Option<Uuid>,
        workspace: Uuid,
    ) -> Result<Option<Vec<Uuid>>, String> {
        self.with_attachment_env(context, |env| {
            self.attachments
                .navigation_order(env, client, workspace)
                .map_err(|error| format!("personal tab view unavailable: {error:?}"))
        })
    }

    /// One `tabs-personal-actions/v1` edit of the invoking attachment's bound
    /// view. Removing the attachment's selected tab selects its neighbour
    /// through the ordinary tab switch; opening a tab activates it through the
    /// workspaces authority, crossing workspaces.
    fn personal_action<C: HostRuntimeApi + Sync>(
        &self,
        context: &C,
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
        let ack = self.with_attachment_env(context, |env| {
            self.attachments
                .edit_view(env, client, context_id, edit, |neighbour| {
                    switch_tab(
                        context,
                        &self.runtime_state,
                        context_selector_by_id(neighbour),
                        &self.last_selected_by_client,
                        client,
                    )
                    .map(|_| ())
                })
        })?;
        if action == PersonalAction::Open {
            activate_tab_anywhere(context, context_id).map_err(|reason| {
                personal_attachment::PersonalAttachmentError::Unavailable { reason }
            })?;
            self.attachments.schedule();
        }
        Ok(ack)
    }

    /// Undo the invoking attachment's last removal from its view, selecting
    /// the tab again when it was the attachment's selected tab.
    fn undo_removal<C: HostRuntimeApi + Sync>(
        &self,
        context: &C,
        client: Option<Uuid>,
    ) -> Result<personal_views::attachments::Removal, personal_attachment::PersonalAttachmentError>
    {
        let (removal, _) =
            self.with_attachment_env(context, |env| self.attachments.undo_removal(env, client))?;
        if removal.was_selected {
            activate_tab_anywhere(context, removal.context_id).map_err(|reason| {
                personal_attachment::PersonalAttachmentError::Unavailable { reason }
            })?;
            self.attachments.schedule();
        }
        Ok(removal)
    }

    fn activate_with_async(
        &self,
        context: &NativeLifecycleContext,
        async_handle: Option<bmux_plugin_sdk::HostAsyncHandle>,
    ) -> std::result::Result<(), PluginCommandError> {
        self.activate(&context.clone(), None)?;
        let Some(async_handle) = async_handle else {
            return Ok(());
        };
        let shared = TabsSharedState {
            caller: Arc::new(TypedServiceCaller::from_lifecycle_context(context)),
            settings: context.settings.clone(),
            last_selected_by_client: self.last_selected_by_client.clone(),
            runtime_state: self.runtime_state.clone(),
            attachments: self.attachments.clone(),
        };
        let board = StatusBoardHandle::default();
        *self
            .status_board
            .lock()
            .map_err(|_| PluginCommandError::failed("tabs status board lock poisoned"))? =
            Some(Arc::clone(&board));
        spawn_status_observer(&async_handle, shared.clone(), board)?;
        spawn_attachment_refresher(&async_handle, shared.clone())?;
        let worker = async_handle.clone();
        async_handle.spawn_background("tabs-catalog-observer", move |mut cancellation| async move {
            let Some(bus) = tab_events(&shared.runtime_state) else {
                return Ok(());
            };
            let mut contexts = None;
            let mut workspaces = None;
            loop {
                use bmux_contexts_plugin_api::contexts_events::{self, ContextEvent};
                use bmux_workspaces_plugin_api::workspaces_events::{self, WorkspaceEvent};
                let contexts_kind = contexts_events::EVENT_KIND;
                let workspaces_kind = workspaces_events::EVENT_KIND;
                let event = switchy_async::select! {
                    () = cancellation.cancelled() => return Ok(()),
                    ready = bus.subscribe_when_registered::<ContextEvent>(&contexts_kind), if contexts.is_none() => {
                        contexts = Some(match ready {
                            Ok(receiver) => receiver,
                            // Deactivation closes the activation's bus view;
                            // that can win the race with cancellation.
                            Err(bmux_plugin::EventBusError::Closed) => return Ok(()),
                            Err(error) => return Err(error.to_string()),
                        });
                        None
                    }
                    ready = bus.subscribe_when_registered::<WorkspaceEvent>(&workspaces_kind), if workspaces.is_none() => {
                        workspaces = Some(match ready {
                            Ok(receiver) => receiver,
                            // Deactivation closes the activation's bus view;
                            // that can win the race with cancellation.
                            Err(bmux_plugin::EventBusError::Closed) => return Ok(()),
                            Err(error) => return Err(error.to_string()),
                        });
                        None
                    }
                    event = receive_catalog_event(&mut contexts) => {
                        match event {
                            Ok(event) => Some(event),
                            Err(switchy_async::sync::broadcast::error::RecvError::Lagged(_)) => None,
                            Err(switchy_async::sync::broadcast::error::RecvError::Closed) => { contexts = None; continue; }
                        }
                    }
                    event = receive_catalog_event(&mut workspaces) => {
                        match event {
                            Ok(_) | Err(switchy_async::sync::broadcast::error::RecvError::Lagged(_)) => None,
                            Err(switchy_async::sync::broadcast::error::RecvError::Closed) => { workspaces = None; continue; }
                        }
                    }
                };
                let shared = shared.clone();
                // Serialize effects and await blocking work even during shutdown:
                // cancellation cannot make an in-flight service call disappear.
                let ran = worker.run_blocking(move || {
                    if let Err(error) = recover_tab_placements(
                        &tab_states(&shared.runtime_state),
                        shared.caller.as_ref(),
                    ) {
                        log_tab_rename_error(shared.caller.as_ref(), format!("tab placement recovery required: {error}"));
                    }
                    if let Some(event) = event { handle_context_event(&shared, &event); }
                    else { publish_tab_list_snapshot(shared.caller.as_ref(), &shared.runtime_state); }
                    // Tab create/rename/close, selection and workspace changes
                    // can change attachments' projections.
                    shared.attachments.schedule();
                }).await?;
                // Teardown refused the step: a normal stop, as on cancellation.
                if ran.is_none() { return Ok(()); }
            }
        }).map_err(PluginCommandError::failed)?;
        Ok(())
    }

    /// Write the attention changes the status observer has not written yet:
    /// it writes at most once per save interval, and by now teardown has
    /// stopped it and closed its task scope.
    fn deactivate(
        &self,
        context: &NativeLifecycleContext,
    ) -> std::result::Result<(), PluginCommandError> {
        self.flush_attention(&TypedServiceCaller::from_lifecycle_context(context))
    }

    fn flush_attention(
        &self,
        caller: &(impl ServiceCaller + Sync),
    ) -> std::result::Result<(), PluginCommandError> {
        let board = self
            .status_board
            .lock()
            .map_err(|_| PluginCommandError::failed("tabs status board lock poisoned"))?
            .take();
        if let Some(board) = board {
            save_attention_if_due(caller, &board, status::now_ms(), true);
        }
        Ok(())
    }

    fn register_typed_services(
        &self,
        context: &TypedServiceRegistrationContext<'_>,
        registry: &mut TypedServiceRegistry,
    ) {
        let total_started = Instant::now();
        if let Err(error) = durable_storage::configure(&context.connection.data_dir) {
            switchy_log::error!(%error, "tabs durable storage unavailable during service registration");
            return;
        }
        // Provider handles share the same `LastSelectedByClient` map
        // as the byte-encoded path on `TabsPlugin` so state stays
        // consistent between transports.
        let shared = TabsSharedState {
            caller: Arc::new(TypedServiceCaller::from_registration_context(context)),
            settings: context.plugin_settings_map.get("bmux.tabs").cloned(),
            last_selected_by_client: self.last_selected_by_client.clone(),
            runtime_state: self.runtime_state.clone(),
            attachments: self.attachments.clone(),
        };

        let handles_started = Instant::now();
        let commands: Arc<dyn TabsCommandsService + Send + Sync> =
            Arc::new(TabsCommandsHandle::new(shared.clone()));
        let _ = tabs_commands::register_provider(registry, commands);

        let placement: Arc<
            dyn bmux_tabs_plugin_api::tabs_placement_v1::TabsPlacementV1Service + Send + Sync,
        > = Arc::new(TabsCommandsHandle::new(shared.clone()));
        let _ = bmux_tabs_plugin_api::tabs_placement_v1::register_provider(registry, placement);
        let catalog: Arc<dyn TabsCatalogV1Service + Send + Sync> =
            Arc::new(TabsStateHandle::new(shared.clone()));
        let _ = tabs_catalog_v1::register_provider(registry, catalog);
        let state: Arc<dyn TabsStateService + Send + Sync> =
            Arc::new(TabsStateHandle::new(shared.clone()));
        let _ = tabs_state::register_provider(registry, state);
        let handle_register_us = handles_started.elapsed().as_micros();

        // Publish the initial tab-list snapshot populated from the
        // plugin's persisted `tabs.order` storage projected through
        // the current context list. The `register_state_channel` call
        // in `activate` registered an empty placeholder because
        // `activate` has no host access; now that we have a
        // `TypedServiceCaller` we publish the authoritative state
        // synchronously so:
        //
        //   - The server's `spawn_plugin_bus_state_forwarder` (which
        //     runs after us in bootstrap) reads the populated value
        //     when it calls `subscribe_state` to capture `initial`.
        //   - Attach clients connecting afterward see the correct
        //     tab order on first frame — no flash of `1:terminal`
        //     even when the server starts with pre-existing contexts
        //     restored from a prior session.
        //
        // `tabs.order` is persisted under
        // `<data_dir>/plugin-storage/bmux.tabs/tabs.order.bin`
        // by the kernel storage service, so the user sees their tab
        // order exactly as they left it before the server shutdown.
        if let Err(error) = retire_global_active_marker(shared.caller.as_ref()) {
            // Stale marker data is inert; retry on the next activation.
            log_tab_rename_error(
                shared.caller.as_ref(),
                format!("retiring the global active-tab marker failed: {error}"),
            );
        }
        let snapshot_started = Instant::now();
        publish_tab_list_snapshot(shared.caller.as_ref(), &shared.runtime_state);
        let snapshot_publish_us = snapshot_started.elapsed().as_micros();
        emit_tabs_plugin_phase_timing(
            &PhasePayload::new("bmux.tabs.typed_services")
                .field("plugin_id", "bmux.tabs")
                .field("handle_register_us", handle_register_us)
                .field("snapshot_publish_us", snapshot_publish_us)
                .field("total_us", total_started.elapsed().as_micros())
                .finish(),
        );
    }
}

async fn receive_catalog_event<E: Send + Sync>(
    receiver: &mut Option<switchy_async::sync::broadcast::Receiver<Arc<E>>>,
) -> Result<Arc<E>, switchy_async::sync::broadcast::error::RecvError> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

/// Dispatch a single `ContextEvent` against the tabs-plugin's
/// persisted tab order. Create/select event bursts
/// are coalesced so the hot `new-tab` path does not publish the
/// same tab list three times.
fn handle_context_event(
    shared: &TabsSharedState,
    event: &bmux_contexts_plugin_api::contexts_events::ContextEvent,
) {
    use bmux_contexts_plugin_api::contexts_events::ContextEvent;

    let caller = shared.caller.as_ref();
    match event {
        ContextEvent::Created { context_id, name } => {
            cache_known_context(&shared.runtime_state, *context_id, name.clone());
            let workspace_id = list_contexts(caller)
                .ok()
                .and_then(|contexts| {
                    contexts
                        .into_iter()
                        .find(|context| context.id == *context_id)
                })
                .map_or_else(Uuid::nil, |context| context_workspace_id(&context));
            let _ = append_context_to_workspace_order(
                &tab_states(&shared.runtime_state),
                caller,
                workspace_id,
                *context_id,
            );
        }
        ContextEvent::Closed { context_id } => {
            remove_known_context(&shared.runtime_state, *context_id);
            let _ = remove_context_from_all_workspace_orders(
                &tab_states(&shared.runtime_state),
                caller,
                *context_id,
            );
            // Attachments that showed the deleted tab move to their own
            // view's neighbour (or to no selection) before it is pruned.
            for failure in with_shared_attachment_env(shared, |env| {
                shared.attachments.reconcile_deleted(env, *context_id)
            }) {
                switchy_log::warn!(%failure, "reconciling attachments after a tab closed");
            }
            // Confirmed deletion prunes every owner's personal views.
            if let Err(error) = personal_views::prune_deleted_context(
                caller,
                &tab_states(&shared.runtime_state),
                *context_id,
            ) {
                log_tab_rename_error(caller, error);
            }
            publish_tab_list_snapshot(caller, &shared.runtime_state);
        }
        // Selection is per client and lives in the contexts plugin; it never
        // changes the shared catalog. `Selected` still publishes because it
        // closes the `Created` burst, which deliberately does not publish.
        ContextEvent::Selected { .. } => {
            publish_tab_list_snapshot(caller, &shared.runtime_state);
        }
        ContextEvent::Renamed { context_id, name } => {
            cache_known_context(&shared.runtime_state, *context_id, Some(name.clone()));
            publish_tab_list_snapshot(caller, &shared.runtime_state);
        }
        ContextEvent::SessionActiveContextChanged { .. } => {}
    }
}

#[derive(Deserialize)]
struct PlaceTabArgs {
    context_id: Uuid,
    workspace_id: Uuid,
}

fn place_tab(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    context_id: Uuid,
    workspace_id: Uuid,
) -> Result<(), String> {
    let mut client = dispatch_client(caller);
    let workspaces = bmux_plugin::block_on_typed_dispatch(
        bmux_workspaces_plugin_api::workspaces_state::client::list_workspaces(&mut client),
    )
    .map_err(|error| error.to_string())?;
    if !workspaces
        .iter()
        .any(|workspace| workspace.id == workspace_id)
    {
        return Err(format!("unknown destination workspace {workspace_id}"));
    }
    let _context = list_contexts(caller)?
        .into_iter()
        .find(|context| context.id == context_id)
        .ok_or_else(|| format!("unknown tab {context_id}"))?;
    let _transfer = TAB_TRANSFER_MUTATION
        .lock()
        .map_err(|_| "tab transfer lock poisoned")?;
    {
        let _mutation = TAB_ORDER_MUTATION.lock()?;
        let mut state = arrangements::read_state(caller)?.ok_or("arrangement authority missing")?;
        if state
            .pending
            .get(&context_id)
            .is_some_and(|id| *id != workspace_id)
        {
            return Err("tab has an incomplete transfer to another workspace".into());
        }
        state.pending.insert(context_id, workspace_id);
        arrangements::write_state(caller, &state)?;
    }
    complete_tab_placement(&tab_states(runtime_state), caller, context_id, workspace_id)?;
    publish_tab_list_snapshot(caller, runtime_state);
    Ok(())
}

static TAB_TRANSFER_MUTATION: durable_storage::ArrangementMutation =
    durable_storage::ArrangementMutation::transfer();

fn complete_tab_placement(
    states: &bmux_plugin::PluginStateRegistry,
    caller: &(impl HostRuntimeApi + Sync),
    context_id: Uuid,
    workspace_id: Uuid,
) -> Result<(), String> {
    append_context_to_workspace_order(states, caller, workspace_id, context_id)?;
    let mut client = dispatch_client(caller);
    // Re-read after the durable append: a retry must preserve unrelated
    // attributes updated since the transfer began.
    let context = list_contexts(caller)?
        .into_iter()
        .find(|context| context.id == context_id)
        .ok_or_else(|| format!("tab disappeared during placement: {context_id}"))?;
    let mut attributes = context.attributes;
    attributes.insert("workspace".into(), workspace_id.to_string());
    bmux_plugin::block_on_typed_dispatch(contexts_commands::client::set_context_attributes(
        &mut client,
        context_selector_by_id(context_id),
        attributes,
    ))
    .map_err(|error| error.to_string())?
    .map_err(|error| format!("{error:?}"))?;
    let _mutation = TAB_ORDER_MUTATION.lock()?;
    let mut state = arrangements::read_state(caller)?.ok_or("arrangement authority missing")?;
    state.pending.remove(&context_id);
    arrangements::write_state(caller, &state)?;
    Ok(())
}

fn recover_tab_placements(
    states: &bmux_plugin::PluginStateRegistry,
    caller: &(impl HostRuntimeApi + Sync),
) -> Result<(), String> {
    let _transfer = TAB_TRANSFER_MUTATION
        .lock()
        .map_err(|_| "tab transfer lock poisoned")?;
    let Some(state) = arrangements::read_state(caller)? else {
        return Ok(());
    };
    let contexts = list_contexts(caller)?;
    for (context_id, workspace_id) in state.pending {
        // An incomplete restore is not evidence that the resource was deleted.
        if contexts.iter().any(|context| context.id == context_id) {
            complete_tab_placement(states, caller, context_id, workspace_id)?;
        }
    }
    Ok(())
}

// Serializes read/modify/write operations across command and event dispatch.
// Readers use persisted state, never attachment-local order caches.
static TAB_ORDER_MUTATION: durable_storage::ArrangementMutation =
    durable_storage::ArrangementMutation::new();

fn append_context_to_workspace_order(
    states: &bmux_plugin::PluginStateRegistry,
    caller: &(impl HostRuntimeApi + Sync),
    workspace_id: Uuid,
    context_id: Uuid,
) -> Result<(), String> {
    let _mutation = TAB_ORDER_MUTATION.lock()?;
    let mut order = get_stored_tab_order_ids_for_workspace(caller, workspace_id)?;
    // Seed pre-existing resources before appending, including installations
    // predating persisted order. Never let a new tab precede those resources.
    let contexts = filter_contexts_for_workspace(list_contexts(caller)?, workspace_id);
    let existing: Vec<_> = contexts
        .into_iter()
        .filter(|context| context.id != context_id)
        .collect();
    for id in project_tab_order_ids(order.clone(), &existing) {
        if !order.contains(&id) {
            order.push(id);
        }
    }
    if !order.contains(&context_id) {
        order.push(context_id);
    }
    set_stored_tab_order_ids_for_workspace(states, caller, workspace_id, &order)?;
    Ok(())
}

fn remove_context_from_all_workspace_orders(
    states: &bmux_plugin::PluginStateRegistry,
    caller: &(impl HostRuntimeApi + Sync),
    context_id: Uuid,
) -> Result<(), String> {
    let _mutation = TAB_ORDER_MUTATION.lock()?;
    if let Some(mut orders) = arrangements::read(caller)? {
        for order in orders.values_mut() {
            order.retain(|id| *id != context_id);
        }
        let mut state = arrangements::read_state(caller)?.ok_or("arrangement authority missing")?;
        state.pending.remove(&context_id);
        state.orders = orders;
        return arrangements::write_state(caller, &state);
    }
    let mut client = dispatch_client(caller);
    let workspaces = bmux_plugin::block_on_typed_dispatch(
        bmux_workspaces_plugin_api::workspaces_state::client::list_workspaces(&mut client),
    )
    .map_err(|error| error.to_string())?;
    for workspace in workspaces {
        let mut order = get_stored_tab_order_ids_for_workspace(caller, workspace.id)?;
        let original_len = order.len();
        order.retain(|id| *id != context_id);
        if order.len() != original_len {
            set_stored_tab_order_ids_for_workspace(states, caller, workspace.id, &order)?;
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
    let mut known_ids = order_ids.iter().copied().collect::<HashSet<_>>();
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
    let mut known_ids = order_ids.iter().copied().collect::<HashSet<_>>();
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

#[allow(clippy::too_many_lines)]
fn handle_command(plugin: &TabsPlugin, context: &NativeCommandContext) -> Result<(), String> {
    // Only emit confirmation text to stdout when invoked from a
    // standalone CLI (e.g. `bmux tab new`). When this plugin is
    // dispatched from an attach keybinding the host is rendering a
    // raw-mode TUI and `println!` would paint over pane content; the
    // attach runtime observes state changes (current context id,
    // context list) directly and refreshes from those, so silence is
    // correct there.
    let emit_to_stdout = context.invocation_source.is_cli();
    // Navigation walks the caller's personal view when it has one.
    let personal_order =
        |workspace| plugin.personal_order(context, context.caller_client_id, workspace);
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
            let report = cwd::explain(context, &operation, &policy, source, || {
                resolve_session_id(context, None)
            });
            if emit_to_stdout {
                println!("{report}");
            }
            Ok(())
        }
        "new-tab" => {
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
                context,
                &plugin.runtime_state,
                name,
                &policy,
                source,
                bound,
            )?;
            record_selected_context_outcome(&ack);
            if emit_to_stdout && let Some(context_id) = ack.id {
                println!("created tab context: {context_id}");
            }
            Ok(())
        }
        "rename-tab" => {
            if let Some(name) = option_value(&context.arguments, "name") {
                let ack = rename_tab(context, &plugin.runtime_state, &name)?;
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
            let target = current_tab(context, &plugin.runtime_state)?
                .ok_or_else(|| "no current tab to rename".to_string())?;
            spawn_rename_tab_prompt(target)?;
            Ok(())
        }
        "rename-tab-by-id" => {
            let id = option_value(&context.arguments, "id")
                .ok_or_else(|| "rename-tab-by-id requires --id".to_string())?;
            let id = Uuid::parse_str(&id).map_err(|error| format!("invalid --id: {error}"))?;
            let name = option_value(&context.arguments, "name")
                .ok_or_else(|| "rename-tab-by-id requires --name".to_string())?;
            let ack = rename_tab_by_id(context, &plugin.runtime_state, id, &name)?;
            if emit_to_stdout && let Some(context_id) = ack.id {
                println!("renamed tab context: {context_id}");
            }
            Ok(())
        }
        "list-tabs" => {
            let session_filter = option_value(&context.arguments, "session");
            let as_json = has_flag(&context.arguments, "json");
            let tabs = list_tabs(
                context,
                &plugin.runtime_state,
                session_filter.as_deref(),
                ActiveMarking::Caller,
            )?;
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
            let target = positional_value(&context.arguments)
                .ok_or_else(|| "missing required TARGET argument".to_string())?;
            let selector = parse_selector(&target)?;
            let force_local = has_flag(&context.arguments, "force-local");
            let closed_id = close_context(context, selector, force_local)?;
            if emit_to_stdout {
                println!("killed tab context: {closed_id}");
            }
            Ok(())
        }
        "kill-all-tabs" => {
            let force_local = has_flag(&context.arguments, "force-local");
            let contexts = list_contexts(context)?;
            if contexts.is_empty() {
                if emit_to_stdout {
                    println!("no tabs");
                }
                return Ok(());
            }
            for context_summary in contexts {
                let closed_id = close_context(
                    context,
                    context_selector_by_id(context_summary.id),
                    force_local,
                )?;
                if emit_to_stdout {
                    println!("killed tab context: {closed_id}");
                }
            }
            Ok(())
        }
        "switch-tab" => {
            let target = positional_value(&context.arguments)
                .ok_or_else(|| "missing required TARGET argument".to_string())?;
            let selector = parse_selector(&target)?;
            let ack = switch_tab(
                context,
                &plugin.runtime_state,
                selector,
                &plugin.last_selected_by_client,
                context.caller_client_id,
            )?;
            let context_id = ack
                .id
                .ok_or_else(|| "switch-tab did not return selected context id".to_string())?;
            bmux_plugin_sdk::record_command_outcome_metadata(
                COMMAND_OUTCOME_SELECTED_CONTEXT_ID_KEY,
                serde_json::json!(context_id),
            );
            if emit_to_stdout {
                println!("active tab context: {context_id}");
            }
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
                context,
                &plugin.runtime_state,
                source_id,
                target_id,
                placement,
            )?;
            if emit_to_stdout && let Some(id) = ack.id {
                println!("moved tab context: {id}");
            }
            Ok(())
        }
        "next-tab" => {
            let ack = cycle_tab_in_order(
                context,
                &plugin.runtime_state,
                TabCycleDirection::Next,
                &plugin.last_selected_by_client,
                context.caller_client_id,
                Some(&personal_order),
            )?;
            record_selected_context_outcome(&ack);
            if emit_to_stdout && let Some(id) = ack.id {
                println!("next-tab selected context {id}");
            }
            Ok(())
        }
        "prev-tab" => {
            let ack = cycle_tab_in_order(
                context,
                &plugin.runtime_state,
                TabCycleDirection::Previous,
                &plugin.last_selected_by_client,
                context.caller_client_id,
                Some(&personal_order),
            )?;
            record_selected_context_outcome(&ack);
            if emit_to_stdout && let Some(id) = ack.id {
                println!("prev-tab selected context {id}");
            }
            Ok(())
        }
        "last-tab" => {
            let ack = cycle_tab_in_order(
                context,
                &plugin.runtime_state,
                TabCycleDirection::Last,
                &plugin.last_selected_by_client,
                context.caller_client_id,
                Some(&personal_order),
            )?;
            record_selected_context_outcome(&ack);
            if emit_to_stdout && let Some(id) = ack.id {
                println!("last-tab selected context {id}");
            }
            Ok(())
        }
        "goto-tab" => {
            let index_str = positional_value(&context.arguments)
                .ok_or_else(|| "missing required INDEX argument".to_string())?;
            let index: usize = index_str.parse().map_err(|_| {
                format!("invalid tab index '{index_str}' (expected 1-based number)")
            })?;
            if index == 0 {
                return Err("tab index must be 1 or greater".to_string());
            }
            let ack = goto_tab_in_order(
                context,
                &plugin.runtime_state,
                index,
                &plugin.last_selected_by_client,
                context.caller_client_id,
                Some(&personal_order),
            )?;
            record_selected_context_outcome(&ack);
            if emit_to_stdout && let Some(id) = ack.id {
                println!("goto-tab {index} selected context {id}");
            }
            Ok(())
        }
        "close-current-tab" => {
            let ack = close_current_tab_in_order(
                context,
                &plugin.runtime_state,
                &plugin.last_selected_by_client,
                context.caller_client_id,
                context.settings.as_ref(),
                Some(&personal_order),
            )?;
            if emit_to_stdout && let Some(id) = ack.id {
                println!("closed current tab context {id}");
            }
            Ok(())
        }
        "remove-from-view" => {
            let target = current_context(context)?
                .map(|tab| tab.id)
                .ok_or_else(|| "no current tab to remove from the view".to_string())?;
            plugin
                .personal_action(
                    context,
                    context.caller_client_id,
                    target,
                    PersonalAction::Remove,
                )
                .map_err(|error| format!("remove-from-view failed: {error:?}"))?;
            if emit_to_stdout {
                println!("removed tab context {target} from the view");
            }
            Ok(())
        }
        "undo-remove-from-view" => {
            let removal = plugin
                .undo_removal(context, context.caller_client_id)
                .map_err(|error| match error {
                    personal_attachment::PersonalAttachmentError::InvalidReference => {
                        "the removed tab no longer exists".to_string()
                    }
                    personal_attachment::PersonalAttachmentError::Unavailable { reason } => reason,
                    other => format!("undo-remove-from-view failed: {other:?}"),
                })?;
            if removal.was_selected {
                bmux_plugin_sdk::record_command_outcome_metadata(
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
                .personal_action(context, context.caller_client_id, target, action)
                .map_err(|error| format!("{} failed: {error:?}", context.command))?;
            if action == PersonalAction::Open {
                bmux_plugin_sdk::record_command_outcome_metadata(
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
            handle_view_command(plugin, context, emit_to_stdout)
        }
        "reset-order" => {
            let count = reset_tab_order(context, &plugin.runtime_state)?;
            if emit_to_stdout {
                println!("reset tab order; rebuilt {count} tabs");
            }
            Ok(())
        }
        // ── Pane-level commands (promoted from service handlers) ──
        //
        // Each of these dispatches to the same typed-service logic
        // implemented in `invoke_service`, but via a command-style
        // entry so keybindings can reach them through
        // `plugin:bmux.tabs:<name>`. The handlers forward to the
        // `HostRuntimeApi::pane_*` trait methods which ultimately
        // route through the tabs-plugin service boundary.
        //
        // Keybindings do not pass a `--session` arg (the attach
        // runtime always operates on the currently-attached session),
        // so we pass `session: None` to the underlying request and
        // rely on the host to resolve to the caller's attached
        // session.
        "focus-pane-in-direction" => {
            let direction = option_value(&context.arguments, "direction")
                .ok_or_else(|| "--direction is required".to_string())?;
            let direction = parse_pane_direction_arg(&direction)?;
            let focus_dir = focus_direction_name(direction).ok_or_else(|| {
                "direction must be left/right/up/down/next/prev (horizontal/vertical are split-only)".to_string()
            })?;
            focus_pane(context, &plugin.runtime_state, None, None, focus_dir)?;
            Ok(())
        }
        "split-pane" => {
            let direction = option_value(&context.arguments, "direction")
                .ok_or_else(|| "--direction is required".to_string())?;
            let direction = parse_pane_direction_arg(&direction)?;
            let session = option_value(&context.arguments, "session")
                .map(|value| {
                    parse_selector(&value).map(|selector| Selector {
                        id: selector.id,
                        name: selector.name,
                        index: None,
                    })
                })
                .transpose()?;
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
                context,
                &plugin.runtime_state,
                session.as_ref(),
                target.as_ref(),
                direction,
                None,
                &policy,
            )?;
            Ok(())
        }
        "resize-pane" => {
            let direction_arg = option_value(&context.arguments, "direction");
            let direction = direction_arg.as_deref().map_or(
                Ok(PaneResizeDirection::Increase),
                parse_pane_resize_direction_arg,
            )?;
            resize_pane(context, None, None, direction, 1)?;
            Ok(())
        }
        "zoom-pane" => {
            zoom_pane(context, &plugin.runtime_state, None)?;
            Ok(())
        }
        "create-floating-pane" => {
            let mut options = floating_pane_defaults(context.settings.as_ref())?;
            options.overlay_cli_arguments(&context.arguments)?;
            let ack = create_floating_pane_command(context, options)?;
            if emit_to_stdout {
                println!("created floating pane: {}", ack.pane_id);
            }
            Ok(())
        }
        "list-floating-panes" => {
            let session_id = option_value(&context.arguments, "session")
                .map(|value| {
                    Uuid::parse_str(&value).map_err(|_| format!("invalid session id '{value}'"))
                })
                .transpose()?;
            let panes = list_floating_panes(context, session_id)?;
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
            focus_next_floating_pane(context, None)?;
            Ok(())
        }
        "raise-active-floating-pane" => {
            mutate_active_floating_pane(context, None, "raise")?;
            Ok(())
        }
        "lower-active-floating-pane" => {
            mutate_active_floating_pane(context, None, "lower")?;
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
            move_active_floating_pane(context, None, direction, cells)?;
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
            resize_active_floating_pane(context, None, direction, cells)?;
            Ok(())
        }
        "close-active-floating-pane" => {
            mutate_active_floating_pane(context, None, "close")?;
            Ok(())
        }
        "focus-floating-pane"
        | "raise-floating-pane"
        | "lower-floating-pane"
        | "close-floating-pane" => {
            let pane_id = parse_pane_id_argument(&context.arguments)?;
            let command = context.command.trim_end_matches("-floating-pane");
            mutate_floating_pane_command(context, command, pane_id)?;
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
            move_floating_pane_command(context, pane_id, origin_x, origin_y)?;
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
            resize_floating_pane_command(context, pane_id, width, height)?;
            Ok(())
        }
        "set-floating-pane-z" => {
            let pane_id = parse_pane_id_argument(&context.arguments)?;
            let z = option_value(&context.arguments, "z")
                .ok_or_else(|| "--z is required".to_string())
                .and_then(|value| parse_i32_arg(&value, "z"))?;
            set_floating_pane_z_command(context, pane_id, z)?;
            Ok(())
        }
        "set-floating-pane-layer" => {
            let pane_id = parse_pane_id_argument(&context.arguments)?;
            let layer = option_value(&context.arguments, "layer")
                .ok_or_else(|| "--layer is required".to_string())?;
            set_floating_pane_layer_command(context, pane_id, layer)?;
            Ok(())
        }
        "close-active-pane" => {
            close_pane(context, &plugin.runtime_state, None, None)?;
            Ok(())
        }
        "restart-pane" => {
            // Mirrors `close-active-pane`: the active pane of the
            // caller's selected session is the target.
            restart_pane(context, &plugin.runtime_state, None, None)?;
            Ok(())
        }
        _ => Err(format!("unsupported command '{}'", context.command)),
    }
}

fn record_selected_context_outcome(ack: &TabAck) {
    if let Some(context_id) = ack.id.as_deref() {
        bmux_plugin_sdk::record_command_outcome_metadata(
            COMMAND_OUTCOME_SELECTED_CONTEXT_ID_KEY,
            serde_json::json!(context_id),
        );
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
fn caller_views(
    context: &NativeCommandContext,
) -> Result<Vec<tabs_personal_views::PersonalViewSummary>, String> {
    personal_views::list_views_for_caller(context).map_err(|error| match error {
        tabs_personal_views::PersonalViewError::NoPrincipal => {
            "this client has no principal, so it has no tab views".to_string()
        }
        other => format!("listing tab views failed: {other:?}"),
    })
}

/// A view named by id or by its exact name among the caller owner's views.
fn resolve_view(context: &NativeCommandContext, selector: &str) -> Result<Uuid, String> {
    if let Ok(id) = Uuid::parse_str(selector) {
        return Ok(id);
    }
    let views = caller_views(context)?;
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
fn require_unused_view_name(
    context: &NativeCommandContext,
    name: &str,
    except: Option<Uuid>,
) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("a tab view name must not be empty".into());
    }
    if caller_views(context)?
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
fn handle_view_command(
    plugin: &TabsPlugin,
    context: &NativeCommandContext,
    emit_to_stdout: bool,
) -> Result<(), String> {
    let client = context.caller_client_id;
    let attachments = &plugin.attachments;
    let command = context.command.as_str();
    let arguments = &context.arguments;
    let view_option = option_value(arguments, "view")
        .map(|selector| resolve_view(context, &selector))
        .transpose()?;
    match command {
        "list-views" => {
            let views = caller_views(context)?;
            // Reading never creates a binding or a default view.
            let bound = plugin
                .with_attachment_env(context, |env| attachments.current_binding(env, client))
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
            require_unused_view_name(context, &name, None)?;
            let copy = has_flag(arguments, "copy");
            let view = plugin
                .with_attachment_env(context, |env| {
                    attachments.create_view(env, client, &name, copy)
                })
                .map_err(|error| view_command_error(command, error, "invalid tab view"))?;
            if emit_to_stdout {
                println!("created tab view {} ({})", view.name, view.view_id);
            }
            Ok(())
        }
        "switch-view" => {
            let selector = positional_skipping(arguments, &["view"], 0)
                .ok_or_else(|| "missing required VIEW argument".to_string())?;
            let view_id = resolve_view(context, &selector)?;
            plugin
                .with_attachment_env(context, |env| attachments.switch_view(env, client, view_id))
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
                    plugin
                        .with_attachment_env(context, |env| attachments.caller_view(env, client))
                        .map_err(|error| view_command_error(command, error, "invalid tab view"))?
                        .1
                }
            };
            require_unused_view_name(context, &name, Some(target))?;
            plugin
                .with_attachment_env(context, |env| {
                    attachments.rename_view(env, client, Some(target), &name)
                })
                .map_err(|error| view_command_error(command, error, "invalid tab view"))?;
            if emit_to_stdout {
                println!("renamed tab view {target} to {name}");
            }
            Ok(())
        }
        "delete-view" | "set-default-view" => {
            let target = positional_skipping(arguments, &["view"], 0)
                .map(|selector| resolve_view(context, &selector))
                .transpose()?
                .or(view_option);
            if command == "delete-view" {
                let default = plugin
                    .with_attachment_env(context, |env| {
                        attachments.delete_view(env, client, target)
                    })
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
                let ack = plugin
                    .with_attachment_env(context, |env| {
                        attachments.set_default_view(env, client, target)
                    })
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
                None => current_context(context)?
                    .map(|tab| tab.id)
                    .ok_or_else(|| "no current tab; pass --tab TAB_ID".to_string())?,
            };
            plugin
                .with_attachment_env(context, |env| {
                    attachments.set_label(env, client, tab, label.as_deref())
                })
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
fn activate_tab_anywhere(
    caller: &(impl ServiceCaller + Sync),
    context_id: Uuid,
) -> Result<(), String> {
    let mut client = dispatch_client(caller);
    bmux_plugin::block_on_typed_dispatch(
        bmux_workspaces_plugin_api::workspaces_activation_v1::client::activate_tab(
            &mut client,
            context_id,
        ),
    )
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

fn workspace_names(caller: &(impl ServiceCaller + Sync)) -> BTreeMap<Uuid, String> {
    let mut client = dispatch_client(caller);
    bmux_plugin::block_on_typed_dispatch(
        bmux_workspaces_plugin_api::workspaces_state::client::list_workspaces(&mut client),
    )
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

fn list_tabs(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    session_filter: Option<&str>,
    marking: ActiveMarking,
) -> Result<Vec<TabEntry>, String> {
    let contexts = list_contexts(caller)?;
    let contexts = order_contexts_for_navigation(caller, runtime_state, contexts)?;
    let selected = if let Some(filter) = session_filter {
        let selector = parse_selector(filter)?;
        contexts
            .into_iter()
            .filter(|context| selector_matches_context(&selector, context))
            .collect::<Vec<_>>()
    } else {
        contexts
    };
    let current_context = match marking {
        ActiveMarking::Caller => caller_current_tab(caller, &selected)?,
        ActiveMarking::Unmarked => None,
    };

    let workspace_names = workspace_names(caller);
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

/// Publish the tab status on a blocking worker, off the observer's task.
/// `false` when teardown already closed the worker's scope: the observer
/// stops, as it does when cancelled.
async fn publish_on_worker(
    worker: &bmux_plugin_sdk::HostAsyncHandle,
    shared: &TabsSharedState,
    board: &Arc<Mutex<status::StatusBoard>>,
) -> std::result::Result<bool, String> {
    let shared = shared.clone();
    let board = Arc::clone(board);
    Ok(worker
        .run_blocking(move || publish_tab_status(&shared, &board))
        .await?
        .is_some())
}

/// Follow pane signals and publish each tab's status once a second when it
/// changed (`tabs-status`).
fn spawn_status_observer(
    async_handle: &bmux_plugin_sdk::HostAsyncHandle,
    shared: TabsSharedState,
    board: StatusBoardHandle,
) -> std::result::Result<(), PluginCommandError> {
    use bmux_pane_runtime_plugin_api::pane_runtime_events::{self, PaneEvent};
    use bmux_pane_runtime_plugin_api::pane_runtime_terminal_events::{self, TerminalEvent};
    let worker = async_handle.clone();
    async_handle
        .spawn_background("tabs-status-observer", move |mut cancellation| async move {
            let Some(bus) = tab_events(&shared.runtime_state) else {
                return Ok(());
            };
            let terminal_kind = pane_runtime_terminal_events::EVENT_KIND;
            let pane_kind = pane_runtime_events::EVENT_KIND;
            let agents_kind = bmux_agents_plugin_api::agent_states::STATE_KIND;
            let mut terminal = None;
            let mut panes = None;
            // Without the agents plugin this never registers, and tabs carry
            // no agent.
            let mut agents = None;
            let mut tick = switchy_async::time::interval(std::time::Duration::from_secs(1));
            tick.set_missed_tick_behavior(switchy_async::time::MissedTickBehavior::Skip);
            // How soon a change a pane signalled is shown, at most.
            let mut refresh = switchy_async::time::interval(std::time::Duration::from_millis(250));
            refresh.set_missed_tick_behavior(switchy_async::time::MissedTickBehavior::Skip);
            let mut dirty = false;
            loop {
                switchy_async::select! {
                    // Deactivation writes what changed since the last write:
                    // the task scope refuses blocking work once cancelled.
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
                        if !publish_on_worker(&worker, &shared, &board).await? {
                            return Ok(());
                        }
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
                        dirty = false;
                        if !publish_on_worker(&worker, &shared, &board).await? {
                            return Ok(());
                        }
                    }
                    _ = tick.tick() => {
                        if !publish_on_worker(&worker, &shared, &board).await? {
                            return Ok(());
                        }
                    }
                }
            }
        })
        .map_err(PluginCommandError::failed)
}

/// Whether the agents channel changed (`false` once it closed); pending
/// while not subscribed.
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
    async_handle: &bmux_plugin_sdk::HostAsyncHandle,
    shared: TabsSharedState,
) -> std::result::Result<(), PluginCommandError> {
    let worker = async_handle.clone();
    async_handle
        .spawn_background(
            "tabs-personal-attachments",
            move |mut cancellation| async move {
                let mut tick = switchy_async::time::interval(std::time::Duration::from_secs(1));
                tick.set_missed_tick_behavior(switchy_async::time::MissedTickBehavior::Skip);
                loop {
                    switchy_async::select! {
                        () = cancellation.cancelled() => return Ok(()),
                        _ = tick.tick() => {}
                        () = shared.attachments.woken() => {}
                    }
                    let shared = shared.clone();
                    // Teardown refused the step: a normal stop, as on cancellation.
                    if worker
                        .run_blocking(move || refresh_attachments(&shared))
                        .await?
                        .is_none()
                    {
                        return Ok(());
                    }
                }
            },
        )
        .map_err(PluginCommandError::failed)
}

fn refresh_attachments(shared: &TabsSharedState) {
    let failures = with_shared_attachment_env(shared, |env| shared.attachments.refresh(env));
    for failure in failures {
        switchy_log::warn!(%failure, "personal view projection not delivered");
    }
}

/// The attachment environment of a background task (no invocation).
fn with_shared_attachment_env<T>(
    shared: &TabsSharedState,
    operation: impl FnOnce(&personal_views::attachments::Env<'_, TypedServiceCaller>) -> T,
) -> T {
    let states = tab_states(&shared.runtime_state);
    let sink = personal_views::attachments::host_wire_sink(&states);
    let host = personal_views::attachments::RegistryHost(&states);
    let selection = ContextsClientSelection(shared.caller.as_ref());
    operation(&personal_views::attachments::Env {
        caller: shared.caller.as_ref(),
        states: Some(&states),
        host: &host,
        selection: &selection,
        sink: sink.as_deref(),
        now_ms: status::now_ms(),
    })
}

/// Every tab with its session's panes, as the pane runtime lists them; an
/// error when any part of the listing failed, so that a failed listing is
/// never taken for tabs or panes that are gone.
fn tab_panes(caller: &(impl ServiceCaller + Sync)) -> Result<Vec<status::TabPanes>, String> {
    let contexts = list_contexts(caller)?;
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
                list_panes(caller, Some(session_id))?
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
fn load_attention(caller: &(impl ServiceCaller + Sync)) -> Result<attention::Loaded, String> {
    let key = bmux_plugin_sdk::StorageKey::new(attention::STORAGE_KEY)
        .map_err(|error| error.to_string())?;
    caller
        .storage_get(&bmux_plugin_sdk::StorageGetRequest::new(key))
        .map(|response| attention::Loaded::from_bytes(response.value.as_deref()))
        .map_err(|error| error.to_string())
}

/// Save the attention book's `bytes` in this plugin's storage; returns
/// whether it was saved (a failure is logged).
fn save_attention(caller: &(impl ServiceCaller + Sync), bytes: Vec<u8>) -> bool {
    let saved = bmux_plugin_sdk::StorageKey::new(attention::STORAGE_KEY)
        .map_err(|error| error.to_string())
        .and_then(|key| {
            caller
                .storage_set(&bmux_plugin_sdk::StorageSetRequest::new(key, bytes))
                .map_err(|error| error.to_string())
        });
    if let Err(error) = &saved {
        switchy_log::warn!(%error, "tabs attention not saved; retrying");
    }
    saved.is_ok()
}

/// Write the attention book when a write is due (or now, with `flush`),
/// outside the board's lock.
fn save_attention_if_due(
    caller: &(impl ServiceCaller + Sync),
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
    let written = save_attention(caller, bytes.clone());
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
fn looked_at_tabs(caller: &(impl ServiceCaller + Sync)) -> std::collections::HashSet<Uuid> {
    let mut client = dispatch_client(caller);
    if let Ok(clients) = bmux_plugin::block_on_typed_dispatch(
        bmux_clients_plugin_api::clients_presence_state_v1::client::list_presence(&mut client),
    ) {
        return clients
            .into_iter()
            .filter(|client| client.terminal_focused)
            .filter_map(|client| client.selected_context_id)
            .collect();
    }
    if let Ok(clients) =
        bmux_plugin::block_on_typed_dispatch(api_clients_state::client::list_clients(&mut client))
    {
        return clients
            .into_iter()
            .filter_map(|client| client.selected_context_id)
            .collect();
    }
    current_context(caller)
        .ok()
        .flatten()
        .map(|context| context.id)
        .into_iter()
        .collect()
}

static TAB_STATUS_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Read the saved attention book when the board has not yet; `None` when
/// it has, or when reading failed (tried again on the next publish, and
/// nothing is written until it is read).
fn attention_to_load(
    caller: &(impl ServiceCaller + Sync),
    board: &Mutex<status::StatusBoard>,
) -> Option<attention::Loaded> {
    if !board.lock().is_ok_and(|board| board.attention_unloaded()) {
        return None;
    }
    load_attention(caller)
        .inspect_err(|error| switchy_log::warn!(%error, "tabs attention not loaded yet; retrying"))
        .ok()
        .inspect(|loaded| {
            if let attention::Loaded::Corrupt(error) = loaded {
                switchy_log::warn!(%error, "tabs attention unreadable; starting fresh");
            }
        })
}

fn publish_tab_status(shared: &TabsSharedState, board: &Mutex<status::StatusBoard>) {
    let caller = shared.caller.as_ref();
    // Everything the board needs from other plugins is read before it is
    // locked.
    let tabs = match tab_panes(caller) {
        Ok(tabs) => tabs,
        Err(error) => {
            // Taking a failed listing for no tabs would forget them all.
            switchy_log::debug!(%error, "tabs status skipped: tabs not listed");
            return;
        }
    };
    let signals = pane_signals(caller);
    let looked_at = looked_at_tabs(caller);
    let loaded = attention_to_load(caller, board);
    let failed_clears =
        attention::FailedClears::parse(shared.settings.as_ref()).unwrap_or_default();

    let now_ms = status::now_ms();
    let Ok(mut locked) = board.lock() else {
        return;
    };
    if let Some(loaded) = loaded {
        locked.load_attention(loaded);
    }
    locked.set_failed_clears(failed_clears);
    locked.apply_signals(&signals, now_ms);
    let statuses = locked.build(&tabs, &looked_at, now_ms, &mut status::git_status);
    if let Some(bells) = locked.changed_bells(&tabs)
        && let Some(events) = tab_events(&shared.runtime_state)
    {
        let _ = events.publish_state(
            &bmux_tabs_plugin_api::tabs_bells::STATE_KIND,
            bmux_tabs_plugin_api::tabs_bells::TabBellsSnapshot {
                tabs: bells,
                revision: TAB_STATUS_REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    + 1,
            },
        );
    }
    let changed = locked.changed(&statuses);
    drop(locked);
    save_attention_if_due(caller, board, now_ms, false);
    if !changed {
        return;
    }
    let snapshot = bmux_tabs_plugin_api::tabs_status::TabStatusSnapshot {
        tabs: statuses,
        now_ms: status::now_ms(),
        revision: TAB_STATUS_REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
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
static TAB_LIST_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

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
fn publish_tab_list_snapshot(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
) {
    let Ok(entries) = list_tabs(caller, runtime_state, None, ActiveMarking::Unmarked) else {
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
    let revision = TAB_LIST_REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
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
/// reconstructed from the context list sorted by UUID, so every
/// invocation produces the same result given the same input — but it
/// is NOT guaranteed to match creation order. Users who want exact
/// creation order should recreate their contexts after reset.
///
/// Returns the count of contexts written to the new order.
fn reset_tab_order(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
) -> Result<usize, String> {
    let _mutation = TAB_ORDER_MUTATION.lock()?;
    let contexts = list_contexts_in_active_workspace(caller)?;
    let mut ids: Vec<Uuid> = contexts.iter().map(|context| context.id).collect();
    ids.sort_by_key(switchy_uuid::Uuid::as_u128);
    set_stored_tab_order_ids_for_workspace(
        &tab_states(runtime_state),
        caller,
        active_workspace_id(caller),
        &ids,
    )?;
    publish_tab_list_snapshot(caller, runtime_state);
    Ok(ids.len())
}

fn active_workspace_attribute(caller: &(impl ServiceCaller + Sync)) -> String {
    let mut client = dispatch_client(caller);
    let workspace = bmux_plugin::block_on_typed_dispatch(
        bmux_workspaces_plugin_api::workspaces_state::client::current_workspace(&mut client),
    )
    .ok()
    .flatten();
    workspace.map_or_else(
        || "default".to_string(),
        |workspace| {
            if workspace.id.is_nil() {
                "default".to_string()
            } else {
                workspace.id.to_string()
            }
        },
    )
}

#[cfg(test)]
fn create_tab(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    name: Option<String>,
) -> Result<TabAck, String> {
    create_tab_with_settings(caller, runtime_state, name, None, None)
}

/// The creating attachment's bound view, with the owner it was bound for.
type BoundView = Option<(personal_views::Owner, Uuid)>;

fn create_tab_with_settings(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    name: Option<String>,
    settings: Option<&bmux_toml::Value>,
    bound: BoundView,
) -> Result<TabAck, String> {
    let policy = cwd::CwdSettings::parse(settings)?.new_tab;
    create_tab_with_policy(caller, runtime_state, name, &policy, None, bound)
}

fn create_tab_with_policy(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    name: Option<String>,
    policy: &cwd::DirectoryPolicy,
    source: Option<(Uuid, Uuid)>,
    bound: BoundView,
) -> Result<TabAck, String> {
    create_tab_joining_view(caller, runtime_state, name, policy, source, bound).map(|(ack, _)| ack)
}

/// Create a tab, then add it to the creating attachment's bound view (or,
/// without one, the creating principal's default view).
///
/// The tab exists once the context is created. A failed view update is
/// logged and returned beside the successful acknowledgement, never as a
/// failed creation: the tab keeps running and stays discoverable. A retry of
/// the view update finds the existing member instead of duplicating it.
fn create_tab_joining_view(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    name: Option<String>,
    policy: &cwd::DirectoryPolicy,
    source: Option<(Uuid, Uuid)>,
    bound: BoundView,
) -> Result<(TabAck, Result<personal_views::CreatedTabJoin, String>), String> {
    let contexts = list_contexts_in_active_workspace(caller)?;
    seed_known_contexts(runtime_state, &contexts);
    let resolved_name = name.or_else(|| Some(next_default_tab_name_for_contexts(&contexts)));
    let mut attributes = BTreeMap::new();
    attributes.insert("workspace".to_string(), active_workspace_attribute(caller));
    let context = if *policy == cwd::DirectoryPolicy::RuntimeDefault {
        create_context(caller, resolved_name, attributes)?
    } else {
        // Without a captured attachment-local pane, source-pane must take its
        // configured fallback, never borrow another attachment's global focus.
        let options = if let Some((session, pane)) = source {
            cwd::resolve_split_options(caller, policy, session, Some(pane))?
        } else {
            cwd::resolve_without_source(caller, policy, || resolve_session_id(caller, None))?
        };
        let mut client = dispatch_client(caller);
        let ack = bmux_plugin::block_on_typed_dispatch(
            bmux_contexts_plugin_api::contexts_spawn_v1::client::create_context(
                &mut client,
                resolved_name.clone(),
                attributes.clone(),
                bmux_contexts_plugin_api::contexts_spawn_v1::InitialShellOptions {
                    cwd: options.cwd,
                },
            ),
        )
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
    )?;
    publish_tab_list_snapshot(caller, runtime_state);
    let joined = personal_views::join_created_tab_for_caller(
        caller,
        &tab_states(runtime_state),
        context_id,
        context_workspace_id(&context),
        bound,
    );
    if let Err(error) = &joined {
        log_tab_rename_error(caller, format!("tab {context_id} created; {error}"));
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

fn rename_tab(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    name: &str,
) -> Result<TabAck, String> {
    let name = normalize_tab_name(name)?;
    let contexts = list_contexts_in_active_workspace(caller)?;
    let context_id = caller_current_tab(caller, &contexts)?
        .ok_or_else(|| "no current tab to rename".to_string())?;
    rename_tab_context(caller, runtime_state, context_id, name)
}

/// Rename a specific tab by id, regardless of which tab is current.
fn rename_tab_by_id(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    id: Uuid,
    name: &str,
) -> Result<TabAck, String> {
    let name = normalize_tab_name(name)?;
    let contexts = list_contexts(caller)?;
    if !contexts.iter().any(|context| context.id == id) {
        return Err(format!("unknown tab {id}"));
    }
    rename_tab_context(caller, runtime_state, id, name)
}

/// Shared rename tail: apply the context rename, refresh the local cache, and
/// republish the tab list so subscribers (the attach tab bar) see the change.
fn rename_tab_context(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    context_id: Uuid,
    name: String,
) -> Result<TabAck, String> {
    let renamed_id = rename_context(caller, context_selector_by_id(context_id), name.clone())?;
    cache_known_context(runtime_state, renamed_id, Some(name));
    publish_tab_list_snapshot(caller, runtime_state);
    Ok(TabAck {
        ok: true,
        id: Some(renamed_id.to_string()),
    })
}

/// The invoking client's current tab, as `(id, label)`.
fn current_tab(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
) -> Result<Option<(Uuid, String)>, String> {
    list_tabs(caller, runtime_state, None, ActiveMarking::Caller)?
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
/// command runs) is gone. The rename runs as its own command instead.
fn spawn_rename_tab_prompt((id, initial): (Uuid, String)) -> Result<(), String> {
    let handle = switchy_async::runtime::Handle::try_current()
        .map_err(|_| "rename-tab prompt requires attach runtime".to_string())?;
    handle.spawn(async move {
        prompt_and_rename_tab(id, initial).await;
    });
    Ok(())
}

async fn prompt_and_rename_tab(id: Uuid, initial: String) {
    let request = PromptRequest::text_input("Rename tab")
        .message("Enter a new name for the current tab.")
        .submit_label("Rename")
        .owner_plugin_id("bmux.tabs")
        .modal_id("rename-tab")
        .policy(PromptPolicy::Enqueue)
        .input_initial(initial)
        .input_required(true)
        .input_validation(PromptValidation::NonEmpty);
    let response = match prompt::request(request).await {
        Ok(response) => response,
        Err(error) => {
            switchy_log::warn!(%error, "bmux.tabs: failed opening rename prompt");
            return;
        }
    };
    let PromptResponse::Submitted(PromptValue::Text(name)) = response else {
        return;
    };
    if let Err(error) = bmux_plugin::action_dispatch::dispatch(rename_tab_by_id_action(id, &name)) {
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

fn log_tab_rename_error(context: &impl HostRuntimeApi, message: String) {
    let _ = context.log_write(&LogWriteRequest {
        level: LogWriteLevel::Warn,
        message,
        target: Some("bmux.tabs".to_string()),
    });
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

fn kill_tab(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    selector: ContextSelector,
    force_local: bool,
) -> Result<TabAck, String> {
    let context_id = close_context(caller, selector, force_local)?;
    publish_tab_list_snapshot(caller, runtime_state);
    Ok(TabAck {
        ok: true,
        id: Some(context_id.to_string()),
    })
}

fn kill_all_tabs(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    force_local: bool,
) -> Result<TabAck, String> {
    let contexts = list_contexts(caller)?;
    for context in contexts {
        close_context(caller, context_selector_by_id(context.id), force_local)?;
    }
    publish_tab_list_snapshot(caller, runtime_state);
    Ok(TabAck { ok: true, id: None })
}

#[allow(clippy::needless_pass_by_value)] // Plugin command dispatch passes owned selector from deserialized request
fn switch_tab(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    selector: ContextSelector,
    last_selected_by_client: &LastSelectedByClient,
    caller_client_id: Option<Uuid>,
) -> Result<TabAck, String> {
    let total_started = Instant::now();
    let list_started = Instant::now();
    let contexts = list_contexts_in_active_workspace(caller)?;
    let context_list_us = list_started.elapsed().as_micros();
    let contexts = order_contexts_for_navigation(caller, runtime_state, contexts)?;
    switch_tab_with_contexts(
        caller,
        runtime_state,
        &selector,
        last_selected_by_client,
        caller_client_id,
        &contexts,
        SwitchTabTiming {
            context_list_us,
            total_started,
        },
    )
}

fn switch_tab_with_contexts(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    selector: &ContextSelector,
    last_selected_by_client: &LastSelectedByClient,
    caller_client_id: Option<Uuid>,
    contexts: &[ContextSummary],
    timing: SwitchTabTiming,
) -> Result<TabAck, String> {
    let resolve_started = Instant::now();
    let previous_context = caller_current_tab(caller, contexts)?;
    let context_id = resolve_context_id_from_contexts(contexts, selector)?;
    let resolve_us = resolve_started.elapsed().as_micros();
    let select_started = Instant::now();
    select_context(caller, context_selector_by_id(context_id))?;
    let context_select_us = select_started.elapsed().as_micros();
    let remember_started = Instant::now();
    // Crossing a workspace boundary must not replace either workspace's
    // previous tab. Workspace selection restores the active tab separately.
    if let Some(client) = caller_client_id
        && let Some(previous) = previous_context
        && previous != context_id
        && let Some(previous_summary) = contexts.iter().find(|entry| entry.id == previous)
        && let Some(selected_summary) = contexts.iter().find(|entry| entry.id == context_id)
        && context_workspace_id(previous_summary) == context_workspace_id(selected_summary)
    {
        last_selected_by_client
            .lock()
            .map_err(|_| "tab history lock poisoned".to_string())?
            .insert((client, context_workspace_id(selected_summary)), previous);
    }
    let remember_us = remember_started.elapsed().as_micros();
    let publish_started = Instant::now();
    publish_tab_list_snapshot(caller, runtime_state);
    let publish_us = publish_started.elapsed().as_micros();
    emit_attach_phase_timing(&serde_json::json!({
        "phase": "tabs.switch_tab",
        "previous_context_id": previous_context,
        "selected_context_id": context_id,
        "context_count": contexts.len(),
        "context_list_us": timing.context_list_us,
        "resolve_us": resolve_us,
        "context_select_us": context_select_us,
        "remember_us": remember_us,
        "publish_us": publish_us,
        "total_us": timing.total_started.elapsed().as_micros(),
    }));
    Ok(TabAck {
        ok: true,
        id: Some(context_id.to_string()),
    })
}

fn move_tab(
    caller: &(impl HostRuntimeApi + Sync),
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

    let contexts = list_contexts_in_active_workspace(caller)?;
    let live_ids = contexts
        .iter()
        .map(|context| context.id)
        .collect::<HashSet<_>>();
    if !live_ids.contains(&source) {
        return Err(format!("source tab context not found: {source}"));
    }
    if !live_ids.contains(&target) {
        return Err(format!("target tab context not found: {target}"));
    }

    let _mutation = TAB_ORDER_MUTATION.lock()?;
    let mut order_ids =
        get_stored_tab_order_ids_for_workspace(caller, active_workspace_id(caller))?;
    for id in resolve_tab_order_ids(caller, runtime_state, &contexts)? {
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

    set_stored_tab_order_ids_for_workspace(
        &tab_states(runtime_state),
        caller,
        active_workspace_id(caller),
        &order_ids,
    )?;
    publish_tab_list_snapshot(caller, runtime_state);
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

/// Where navigation finds the caller's personal tab order: given the active
/// workspace, the context ids of the caller's view arrangement of it in view
/// order, or `None` when personal order does not apply to this caller.
type PersonalOrder<'a> = Option<&'a dyn Fn(Uuid) -> Result<Option<Vec<Uuid>>, String>>;

/// The tabs navigation walks in the caller's active workspace, in order.
///
/// With a personal order these are the live members of the caller's view
/// arrangement of that workspace, in view order; tabs outside the view are
/// not walked. Without one (no attachment or principal, or a caller acting
/// for no client) they are every tab of the workspace in the shared
/// canonical order.
fn navigation_contexts(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    personal: PersonalOrder<'_>,
) -> Result<Vec<ContextSummary>, String> {
    let workspace = active_workspace_id(caller);
    let contexts = filter_contexts_for_workspace(list_contexts(caller)?, workspace);
    let Some(order) = personal
        .map(|order| order(workspace))
        .transpose()?
        .flatten()
    else {
        return order_contexts_for_navigation(caller, runtime_state, contexts);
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
fn cycle_tab(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    direction: TabCycleDirection,
    last_selected_by_client: &LastSelectedByClient,
    caller_client_id: Option<Uuid>,
) -> Result<TabAck, String> {
    cycle_tab_in_order(
        caller,
        runtime_state,
        direction,
        last_selected_by_client,
        caller_client_id,
        None,
    )
}

/// `next-tab`, `prev-tab` and `last-tab` over the caller's navigation order
/// ([`navigation_contexts`]). When the caller's tab is not in that order
/// (for example it was removed from the view), next selects the first tab
/// and previous the last.
#[allow(clippy::needless_pass_by_value)] // Plugin command dispatch passes owned direction from deserialized request
fn cycle_tab_in_order(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    direction: TabCycleDirection,
    last_selected_by_client: &LastSelectedByClient,
    caller_client_id: Option<Uuid>,
    personal: PersonalOrder<'_>,
) -> Result<TabAck, String> {
    let total_started = Instant::now();
    let list_started = Instant::now();
    let contexts = navigation_contexts(caller, runtime_state, personal)?;
    let context_list_us = list_started.elapsed().as_micros();
    let resolve_started = Instant::now();
    let selected = current_context(caller)?.map(|context| context.id);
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
            let client = caller_client_id
                .ok_or_else(|| "no previously active tab available (no client)".to_string())?;
            if outside {
                return Err("no previously active tab available".to_string());
            }
            let workspace_id = context_workspace_id(&contexts[index]);
            let remembered = last_selected_by_client
                .lock()
                .map_err(|_| "tab history lock poisoned".to_string())?
                .get(&(client, workspace_id))
                .copied()
                .ok_or_else(|| "no previously active tab available".to_string())?;
            if !contexts.iter().any(|context| context.id == remembered) {
                return Err("no previously active tab available".to_string());
            }
            if remembered == contexts[index].id {
                return Err("no previously active tab available".to_string());
            }
            remembered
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
        runtime_state,
        &context_selector_by_id(target_id),
        last_selected_by_client,
        caller_client_id,
        &contexts,
        SwitchTabTiming {
            context_list_us,
            total_started,
        },
    )
}

#[cfg(test)]
fn goto_tab_by_index(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    index: usize,
    last_selected_by_client: &LastSelectedByClient,
    caller_client_id: Option<Uuid>,
) -> Result<TabAck, String> {
    goto_tab_in_order(
        caller,
        runtime_state,
        index,
        last_selected_by_client,
        caller_client_id,
        None,
    )
}

/// `goto-tab N`: the Nth tab (1-based) of the caller's navigation order
/// ([`navigation_contexts`]).
fn goto_tab_in_order(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    index: usize,
    last_selected_by_client: &LastSelectedByClient,
    caller_client_id: Option<Uuid>,
    personal: PersonalOrder<'_>,
) -> Result<TabAck, String> {
    let total_started = Instant::now();
    if index == 0 {
        return Err("tab index must be 1 or greater".to_string());
    }
    let list_started = Instant::now();
    let contexts = navigation_contexts(caller, runtime_state, personal)?;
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
        runtime_state,
        &context_selector_by_id(target_id),
        last_selected_by_client,
        caller_client_id,
        &contexts,
        SwitchTabTiming {
            context_list_us,
            total_started,
        },
    )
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

fn kill_active_workspace(caller: &(impl ServiceCaller + Sync)) -> Result<(), String> {
    let mut client = dispatch_client(caller);
    let current = bmux_plugin::block_on_typed_dispatch(
        bmux_workspaces_plugin_api::workspaces_state::client::current_workspace(&mut client),
    )
    .map_err(|error| typed_service_error("workspaces-state/current-workspace", error))?
    .ok_or_else(|| "no active workspace".to_string())?;
    let result = bmux_plugin::block_on_typed_dispatch(
        bmux_workspaces_plugin_api::workspaces_commands::client::kill_workspace(
            &mut client,
            bmux_workspaces_plugin_api::workspaces_state::WorkspaceSelector {
                id: Some(current.id),
                name: None,
            },
        ),
    )
    .map_err(|error| typed_service_error("workspaces-commands/kill-workspace", error))?;
    result
        .map(|_| ())
        .map_err(|error| format!("kill-workspace failed: {error:?}"))
}

#[cfg(test)]
fn close_current_tab(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    last_selected_by_client: &LastSelectedByClient,
    caller_client_id: Option<Uuid>,
    settings: Option<&bmux_toml::Value>,
) -> Result<TabAck, String> {
    close_current_tab_in_order(
        caller,
        runtime_state,
        last_selected_by_client,
        caller_client_id,
        settings,
        None,
    )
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
fn close_current_tab_in_order(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    last_selected_by_client: &LastSelectedByClient,
    caller_client_id: Option<Uuid>,
    settings: Option<&bmux_toml::Value>,
    personal: PersonalOrder<'_>,
) -> Result<TabAck, String> {
    let workspace_tabs = list_contexts_in_active_workspace(caller)?;
    let current_id = caller_current_tab(caller, &workspace_tabs)?
        .ok_or_else(|| "no current tab to close".to_string())?;
    let contexts = navigation_contexts(caller, runtime_state, personal)?;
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
    // Move to the neighbour before closing, so the caller never lands on an
    // arbitrary replacement.
    if let Some(fallback_id) = fallback_id {
        let _ = switch_tab_with_contexts(
            caller,
            runtime_state,
            &context_selector_by_id(fallback_id),
            last_selected_by_client,
            caller_client_id,
            &contexts,
            SwitchTabTiming {
                context_list_us: 0,
                total_started: Instant::now(),
            },
        );
    }

    close_context(caller, context_selector_by_id(current_id), false)?;
    if workspace_tabs.len() == 1 && on_last_tab_closed_setting(settings)? == "delete" {
        kill_active_workspace(caller)?;
    }

    publish_tab_list_snapshot(caller, runtime_state);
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
fn caller_current_tab(
    caller: &(impl ServiceCaller + Sync),
    contexts: &[ContextSummary],
) -> Result<Option<Uuid>, String> {
    Ok(current_context(caller)?
        .map(|context| context.id)
        .filter(|id| contexts.iter().any(|context| context.id == *id)))
}

/// One-time migration: clear the durable mirror of the retired global
/// active-tab marker.
///
/// Plugin storage has no delete, so a retired key is cleared by writing an
/// empty value, which every reader treats as absent. Keys already empty (or
/// never written) are left untouched, so the migration is idempotent and an
/// interrupted run simply finishes on the next activation. Nothing reads these
/// keys as authority any more; clearing them only drops stale data.
fn retire_global_active_marker(caller: &impl HostRuntimeApi) -> Result<(), String> {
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
}

fn order_contexts_for_navigation(
    caller: &(impl HostRuntimeApi + Sync),
    runtime_state: &TabRuntimeStateHandle,
    contexts: Vec<ContextSummary>,
) -> Result<Vec<ContextSummary>, String> {
    let order_ids = resolve_tab_order_ids(caller, runtime_state, &contexts)?;
    let mut by_id = contexts
        .into_iter()
        .map(|context| (context.id, context))
        .collect::<BTreeMap<_, _>>();
    Ok(order_ids
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect())
}

fn resolve_tab_order_ids(
    caller: &impl HostRuntimeApi,
    _runtime_state: &TabRuntimeStateHandle,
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
        ordered.extend(project_tab_order_ids(
            get_stored_tab_order_ids_for_workspace(caller, workspace_id)?,
            &contexts,
        ));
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

fn project_tab_order_ids(mut order_ids: Vec<Uuid>, contexts: &[ContextSummary]) -> Vec<Uuid> {
    let context_ids = contexts
        .iter()
        .map(|context| context.id)
        .collect::<HashSet<_>>();
    let mut seen = HashSet::new();
    order_ids.retain(|id| context_ids.contains(id) && seen.insert(*id));
    let mut known_ids = order_ids.iter().copied().collect::<HashSet<_>>();
    // Append missing contexts only in the returned projection, never
    // in persisted storage. `contexts` is MRU-first, so persisting
    // this fallback would reintroduce tab-order shuffling on every
    // selection. Creation/close event handlers own durable order
    // mutations; this branch is just a display safety net for contexts
    // that predate the tabs order stream.
    let mut missing = contexts
        .iter()
        .filter(|context| !known_ids.contains(&context.id))
        .map(|context| context.id)
        .collect::<Vec<_>>();
    missing.sort_by_key(switchy_uuid::Uuid::as_u128);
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

fn get_stored_tab_order_ids_for_workspace(
    caller: &impl HostRuntimeApi,
    workspace_id: Uuid,
) -> Result<Vec<Uuid>, String> {
    if let Some(orders) = arrangements::read(caller)? {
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
    states: &bmux_plugin::PluginStateRegistry,
    caller: &impl HostRuntimeApi,
    workspace_id: Uuid,
    order_ids: &[Uuid],
) -> Result<(), String> {
    if let Some(mut orders) = arrangements::read(caller)? {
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

// ── Typed service handles ────────────────────────────────────────────
//
// The BPDL-generated `TabsCommandsService` and `TabsStateService`
// traits are implemented on dedicated handle structs that carry an owned
// `TypedServiceCaller`. The byte-encoded `invoke_service` path remains
// for consumers that don't use typed dispatch; both paths share the
// same underlying sync helpers and the same `LastSelectedByClient` map,
// so behaviour is identical between routes.

/// Shared state backing both the typed commands handle and the byte-
/// encoded dispatch path.
#[derive(Clone)]
struct TabsSharedState {
    settings: Option<bmux_toml::Value>,
    caller: Arc<TypedServiceCaller>,
    last_selected_by_client: LastSelectedByClient,
    runtime_state: TabRuntimeStateHandle,
    attachments: AttachmentsHandle,
}

/// Typed implementation of [`TabsCommandsService`]. Wraps a
/// [`TypedServiceCaller`] so trait methods can drive host calls
/// directly without a per-call [`NativeServiceContext`].
///
/// The caller is captured at registration and the typed trait methods carry
/// no invocation context, so this handle acts for no client: it has no
/// current tab and records no per-client history. Client-scoped requests
/// reach the byte path (`invoke_service`), which carries the invoking client.
pub struct TabsCommandsHandle {
    shared: TabsSharedState,
}

impl bmux_tabs_plugin_api::tabs_placement_v1::TabsPlacementV1Service for TabsCommandsHandle {
    fn place_tab<'a>(
        &'a self,
        context_id: Uuid,
        workspace_id: Uuid,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            place_tab(
                self.shared.caller.as_ref(),
                &self.shared.runtime_state,
                context_id,
                workspace_id,
            )
        })
    }
}

impl TabsCommandsHandle {
    const fn new(shared: TabsSharedState) -> Self {
        Self { shared }
    }
}

/// Typed implementation of [`TabsStateService`]. Reads live pane
/// state through the same host runtime the byte path uses.
pub struct TabsStateHandle {
    shared: TabsSharedState,
}

impl TabsStateHandle {
    const fn new(shared: TabsSharedState) -> Self {
        Self { shared }
    }
}

#[allow(clippy::needless_pass_by_value)] // Used as a fn-pointer in `.map_err(...)`; ref-taking would require closures.
fn map_host_error<E: ToString>(err: E) -> PaneMutationError {
    PaneMutationError::Failed {
        reason: err.to_string(),
    }
}

impl TabsCommandsService for TabsCommandsHandle {
    fn focus_pane<'a>(
        &'a self,
        id: Uuid,
    ) -> Pin<Box<dyn Future<Output = Result<(), FocusError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            let target = Selector {
                id: Some(id),
                name: None,
                index: None,
            };
            focus_pane(
                &*caller,
                &self.shared.runtime_state,
                None,
                Some(&target),
                "",
            )
            .map(|_| ())
            .map_err(|error| FocusError::FocusDenied { reason: error })
        })
    }

    fn close_pane<'a>(
        &'a self,
        id: Uuid,
    ) -> Pin<Box<dyn Future<Output = Result<(), CloseError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            let target = Selector {
                id: Some(id),
                name: None,
                index: None,
            };
            close_pane(&*caller, &self.shared.runtime_state, None, Some(&target))
                .map(|_| ())
                .map_err(|error| CloseError::CloseDenied { reason: error })
        })
    }

    fn focus_pane_by_selector<'a>(
        &'a self,
        session: Option<Selector>,
        target: Selector,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            focus_pane(
                &*caller,
                &self.shared.runtime_state,
                session.as_ref(),
                Some(&target),
                "",
            )
            .map(|response| PaneAck {
                ok: true,
                pane_id: Some(response.pane_id),
            })
            .map_err(map_host_error)
        })
    }

    fn close_pane_by_selector<'a>(
        &'a self,
        session: Option<Selector>,
        target: Selector,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            close_pane(
                &*caller,
                &self.shared.runtime_state,
                session.as_ref(),
                Some(&target),
            )
            .map(|response| PaneAck {
                ok: true,
                pane_id: Some(response.pane_id),
            })
            .map_err(map_host_error)
        })
    }

    fn close_active_pane<'a>(
        &'a self,
        session: Option<Selector>,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            close_pane(&*caller, &self.shared.runtime_state, session.as_ref(), None)
                .map(|response| PaneAck {
                    ok: true,
                    pane_id: Some(response.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn focus_pane_in_direction<'a>(
        &'a self,
        session: Option<Selector>,
        direction: PaneDirection,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            let Some(focus_dir) = focus_direction_name(direction) else {
                return Err(PaneMutationError::InvalidArgument {
                    reason: "direction must be left/right/up/down".into(),
                });
            };
            focus_pane(
                &*caller,
                &self.shared.runtime_state,
                session.as_ref(),
                None,
                focus_dir,
            )
            .map(|response| PaneAck {
                ok: true,
                pane_id: Some(response.pane_id),
            })
            .map_err(map_host_error)
        })
    }

    fn split_pane<'a>(
        &'a self,
        session: Option<Selector>,
        target: Option<Selector>,
        direction: PaneDirection,
        ratio_pct: Option<u32>,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            split_pane(
                &*caller,
                &self.shared.runtime_state,
                session.as_ref(),
                target.as_ref(),
                direction,
                ratio_pct,
                self.shared.settings.as_ref(),
            )
            .map(|response| PaneAck {
                ok: true,
                pane_id: Some(response.pane_id),
            })
            .map_err(map_host_error)
        })
    }

    fn launch_pane<'a>(
        &'a self,
        session: Option<Selector>,
        target: Option<Selector>,
        direction: PaneDirection,
        name: Option<String>,
        program: String,
        args: Vec<String>,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            launch_pane(
                &*caller,
                &self.shared.runtime_state,
                session.as_ref(),
                target.as_ref(),
                LaunchPaneRequest {
                    direction,
                    name,
                    program,
                    args,
                    cwd: None,
                },
            )
            .map(|response| PaneAck {
                ok: true,
                pane_id: Some(response.pane_id),
            })
            .map_err(map_host_error)
        })
    }

    fn resize_pane<'a>(
        &'a self,
        session: Option<Selector>,
        target: Option<Selector>,
        direction: PaneResizeDirection,
        cells: u16,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            resize_pane(
                &*caller,
                session.as_ref(),
                target.as_ref(),
                direction,
                cells,
            )
            .map(|_| PaneAck {
                ok: true,
                pane_id: None,
            })
            .map_err(map_host_error)
        })
    }

    fn zoom_pane<'a>(
        &'a self,
        session: Option<Selector>,
    ) -> Pin<Box<dyn Future<Output = Result<PaneZoomAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            zoom_pane(&*caller, &self.shared.runtime_state, session.as_ref())
                .map_err(map_host_error)
        })
    }

    fn restart_pane<'a>(
        &'a self,
        session: Option<Selector>,
        target: Option<Selector>,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            restart_pane(
                &*caller,
                &self.shared.runtime_state,
                session.as_ref(),
                target.as_ref(),
            )
            .map(|response| PaneAck {
                ok: true,
                pane_id: Some(response.pane_id),
            })
            .map_err(map_host_error)
        })
    }

    #[allow(
        clippy::many_single_char_names,
        reason = "Generated BPDL trait uses geometry field names x/y/w/h/z."
    )]
    fn create_floating_pane<'a>(
        &'a self,
        session: Option<Selector>,
        target: Option<Selector>,
        x: Option<u16>,
        y: Option<u16>,
        w: Option<u16>,
        h: Option<u16>,
        z: Option<i32>,
        layer: Option<String>,
        scope: Option<String>,
        program: Option<String>,
        args: Vec<String>,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            create_floating_pane(
                &*caller,
                session.as_ref(),
                target.as_ref(),
                FloatingPaneCommandOptions {
                    origin_x: x,
                    origin_y: y,
                    width: w,
                    height: h,
                    z_index: z,
                    layer,
                    scope,
                    program,
                    args,
                },
            )
            .map(|ack| PaneAck {
                ok: true,
                pane_id: Some(ack.pane_id),
            })
            .map_err(map_host_error)
        })
    }

    fn move_floating_pane<'a>(
        &'a self,
        session: Option<Selector>,
        target: Selector,
        x: u16,
        y: u16,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            move_floating_pane(&*caller, session.as_ref(), &target, x, y)
                .map(|ack| PaneAck {
                    ok: true,
                    pane_id: Some(ack.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn resize_floating_pane<'a>(
        &'a self,
        session: Option<Selector>,
        target: Selector,
        w: u16,
        h: u16,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            resize_floating_pane(&*caller, session.as_ref(), &target, w, h)
                .map(|ack| PaneAck {
                    ok: true,
                    pane_id: Some(ack.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn move_active_floating_pane<'a>(
        &'a self,
        session: Option<Selector>,
        direction: FloatingPaneMoveDirection,
        cells: u16,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            move_active_floating_pane(&*caller, session.as_ref(), direction, cells)
                .map(|ack| PaneAck {
                    ok: true,
                    pane_id: Some(ack.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn resize_active_floating_pane<'a>(
        &'a self,
        session: Option<Selector>,
        direction: PaneResizeDirection,
        cells: u16,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            resize_active_floating_pane(&*caller, session.as_ref(), direction, cells)
                .map(|ack| PaneAck {
                    ok: true,
                    pane_id: Some(ack.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn focus_floating_pane<'a>(
        &'a self,
        session: Option<Selector>,
        target: Selector,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            mutate_floating_pane(&*caller, session.as_ref(), &target, "focus")
                .map(|ack| PaneAck {
                    ok: true,
                    pane_id: Some(ack.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn raise_floating_pane<'a>(
        &'a self,
        session: Option<Selector>,
        target: Selector,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            mutate_floating_pane(&*caller, session.as_ref(), &target, "raise")
                .map(|ack| PaneAck {
                    ok: true,
                    pane_id: Some(ack.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn lower_floating_pane<'a>(
        &'a self,
        session: Option<Selector>,
        target: Selector,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            mutate_floating_pane(&*caller, session.as_ref(), &target, "lower")
                .map(|ack| PaneAck {
                    ok: true,
                    pane_id: Some(ack.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn close_floating_pane<'a>(
        &'a self,
        session: Option<Selector>,
        target: Selector,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            mutate_floating_pane(&*caller, session.as_ref(), &target, "close")
                .map(|ack| PaneAck {
                    ok: true,
                    pane_id: Some(ack.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn focus_next_floating_pane<'a>(
        &'a self,
        session: Option<Selector>,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            focus_next_floating_pane(&*caller, session.as_ref())
                .map(|ack| PaneAck {
                    ok: true,
                    pane_id: Some(ack.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn raise_active_floating_pane<'a>(
        &'a self,
        session: Option<Selector>,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            mutate_active_floating_pane(&*caller, session.as_ref(), "raise")
                .map(|ack| PaneAck {
                    ok: true,
                    pane_id: Some(ack.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn lower_active_floating_pane<'a>(
        &'a self,
        session: Option<Selector>,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            mutate_active_floating_pane(&*caller, session.as_ref(), "lower")
                .map(|ack| PaneAck {
                    ok: true,
                    pane_id: Some(ack.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn close_active_floating_pane<'a>(
        &'a self,
        session: Option<Selector>,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            mutate_active_floating_pane(&*caller, session.as_ref(), "close")
                .map(|ack| PaneAck {
                    ok: true,
                    pane_id: Some(ack.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn set_floating_pane_z<'a>(
        &'a self,
        session: Option<Selector>,
        target: Selector,
        z: i32,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            set_floating_pane_z(&*caller, session.as_ref(), &target, z)
                .map(|ack| PaneAck {
                    ok: true,
                    pane_id: Some(ack.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn set_floating_pane_layer<'a>(
        &'a self,
        session: Option<Selector>,
        target: Selector,
        layer: String,
    ) -> Pin<Box<dyn Future<Output = Result<PaneAck, PaneMutationError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            set_floating_pane_layer(&*caller, session.as_ref(), &target, layer)
                .map(|ack| PaneAck {
                    ok: true,
                    pane_id: Some(ack.pane_id),
                })
                .map_err(map_host_error)
        })
    }

    fn new_tab<'a>(
        &'a self,
        name: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<TabAck, TabError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            // This handle acts for no client, so the tab joins the
            // default view of no one: it has no caller principal.
            create_tab_with_settings(
                &*caller,
                &self.shared.runtime_state,
                name,
                self.shared.settings.as_ref(),
                None,
            )
            .map_err(|reason| TabError::Failed { reason })
        })
    }

    fn rename_tab<'a>(
        &'a self,
        name: String,
    ) -> Pin<Box<dyn Future<Output = Result<TabAck, TabError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            rename_tab(&*caller, &self.shared.runtime_state, &name)
                .map_err(|reason| TabError::Failed { reason })
        })
    }

    fn rename_tab_by_id<'a>(
        &'a self,
        id: Uuid,
        name: String,
    ) -> Pin<Box<dyn Future<Output = Result<TabAck, TabError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            rename_tab_by_id(&*caller, &self.shared.runtime_state, id, &name)
                .map_err(|reason| TabError::Failed { reason })
        })
    }

    fn kill_tab<'a>(
        &'a self,
        target: String,
        force_local: bool,
    ) -> Pin<Box<dyn Future<Output = Result<TabAck, TabError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            let selector = parse_selector(&target).map_err(|reason| TabError::Failed { reason })?;
            kill_tab(&*caller, &self.shared.runtime_state, selector, force_local)
                .map_err(|reason| TabError::Failed { reason })
        })
    }

    fn kill_all_tabs<'a>(
        &'a self,
        force_local: bool,
    ) -> Pin<Box<dyn Future<Output = Result<TabAck, TabError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            kill_all_tabs(&*caller, &self.shared.runtime_state, force_local)
                .map_err(|reason| TabError::Failed { reason })
        })
    }

    fn switch_tab<'a>(
        &'a self,
        target: String,
    ) -> Pin<Box<dyn Future<Output = Result<TabAck, TabError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        let last_selected = self.shared.last_selected_by_client.clone();
        Box::pin(async move {
            let selector = parse_selector(&target).map_err(|reason| TabError::Failed { reason })?;
            // This handle acts for no client (see `TabsCommandsHandle`), so
            // the switch records no previous-tab history.
            switch_tab(
                &*caller,
                &self.shared.runtime_state,
                selector,
                &last_selected,
                None,
            )
            .map_err(|reason| TabError::Failed { reason })
        })
    }

    fn move_tab<'a>(
        &'a self,
        source: Uuid,
        target: Uuid,
        placement: TabMovePlacement,
    ) -> Pin<Box<dyn Future<Output = Result<TabAck, TabError>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            move_tab(
                &*caller,
                &self.shared.runtime_state,
                source,
                target,
                placement,
            )
            .map_err(|reason| TabError::Failed { reason })
        })
    }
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

fn list_catalog(caller: &(impl HostRuntimeApi + Sync)) -> Result<Vec<TabEntry>, String> {
    let contexts = list_contexts(caller)?;
    let active = current_context(caller)?.map(|context| context.id);
    let mut client = dispatch_client(caller);
    let workspaces = bmux_plugin::block_on_typed_dispatch(
        bmux_workspaces_plugin_api::workspaces_state::client::list_workspaces(&mut client),
    )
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
        let ids = project_tab_order_ids(
            get_stored_tab_order_ids_for_workspace(caller, workspace.id)?,
            &candidates,
        );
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

impl TabsCatalogV1Service for TabsStateHandle {
    fn list_tabs<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<TabEntry>, String>> + Send + 'a>> {
        Box::pin(async move { list_catalog(self.shared.caller.as_ref()) })
    }
}

impl TabsStateService for TabsStateHandle {
    fn pane_state<'a>(
        &'a self,
        _id: Uuid,
    ) -> Pin<Box<dyn Future<Output = Option<PaneState>> + Send + 'a>> {
        // Pane-level state hasn't been wired yet; return `None` for now
        // and revisit when the scene surfaces enough for the plugin to
        // materialize a full `PaneState` without the host-runtime API
        // exposing pane metadata.
        Box::pin(async move { None })
    }

    fn focused_pane<'a>(
        &'a self,
        _session: Uuid,
    ) -> Pin<Box<dyn Future<Output = Option<Uuid>> + Send + 'a>> {
        Box::pin(async move { None })
    }

    fn zoomed_pane<'a>(
        &'a self,
        session: Uuid,
    ) -> Pin<Box<dyn Future<Output = Option<Uuid>> + Send + 'a>> {
        Box::pin(async move { zoomed_pane_id_for_session(&self.shared.runtime_state, session) })
    }

    fn list_panes<'a>(
        &'a self,
        session: Uuid,
    ) -> Pin<Box<dyn Future<Output = Vec<PaneState>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            let Ok(response) = list_panes(&*caller, Some(session)) else {
                return Vec::new();
            };
            let zoomed_pane_id = zoomed_pane_id_for_session(&self.shared.runtime_state, session);
            response
                .panes
                .into_iter()
                .map(|pane| PaneState {
                    id: pane.id,
                    session_id: session,
                    focused: pane.focused,
                    zoomed: zoomed_pane_id == Some(pane.id),
                    name: pane.name,
                    status: tabs_state::PaneStatus::default(),
                })
                .collect()
        })
    }

    fn list_floating_panes<'a>(
        &'a self,
        session: Option<Uuid>,
    ) -> Pin<Box<dyn Future<Output = Vec<FloatingPaneState>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            let Ok(panes) = list_floating_panes(&*caller, session) else {
                return Vec::new();
            };
            panes
                .into_iter()
                .map(|(session_id, pane)| FloatingPaneState {
                    id: pane.id,
                    pane_id: pane.pane_id,
                    session_id,
                    anchor_pane_id: pane.anchor_pane_id,
                    context_id: pane.context_id,
                    client_id: pane.client_id,
                    x: pane.x,
                    y: pane.y,
                    w: pane.w,
                    h: pane.h,
                    z: pane.z,
                    layer: pane.layer,
                    scope: pane.scope,
                    visible: pane.visible,
                })
                .collect()
        })
    }

    fn list_tabs<'a>(
        &'a self,
        session: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Vec<TabEntry>> + Send + 'a>> {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move {
            list_tabs(
                &*caller,
                &self.shared.runtime_state,
                session.as_deref(),
                ActiveMarking::Caller,
            )
            .unwrap_or_default()
        })
    }

    fn active_tab_panes<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<ActiveTabPaneSet, ActiveTabPaneQueryError>> + Send + 'a>>
    {
        let caller = Arc::clone(&self.shared.caller);
        Box::pin(async move { active_tab_panes(&*caller) })
    }
}

#[cfg(test)]
#[allow(clippy::needless_pass_by_value)] // Test helper; owned selector from deserialized request
fn resolve_context_selector_id(
    caller: &(impl HostRuntimeApi + Sync),
    selector: ContextSelector,
) -> Result<Uuid, String> {
    let contexts = list_contexts(caller)?;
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
///
/// `next` folds to `Right` and `prev`/`previous` fold to `Left` so
/// that `focus_direction_name` emits the correct `next`/`prev`
/// mapping at the pane-runtime boundary.
fn parse_pane_direction_arg(value: &str) -> Result<PaneDirection, String> {
    match value.to_ascii_lowercase().as_str() {
        "horizontal" => Ok(PaneDirection::Horizontal),
        "vertical" => Ok(PaneDirection::Vertical),
        "left" | "prev" | "previous" => Ok(PaneDirection::Left),
        "right" | "next" => Ok(PaneDirection::Right),
        "up" => Ok(PaneDirection::Up),
        "down" => Ok(PaneDirection::Down),
        other => Err(format!("unknown direction '{other}'")),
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ListTabsArgs {
    session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct NewTabArgs {
    name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RenameTabArgs {
    name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RenameTabByIdArgs {
    id: Uuid,
    name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct KillTabArgs {
    target: String,
    force_local: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct KillAllTabsArgs {
    force_local: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SwitchTabArgs {
    target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MoveTabArgs {
    source: Uuid,
    target: Uuid,
    placement: TabMovePlacement,
}

/// Byte-wire envelope for `tabs-commands/focus-pane`. The BPDL
/// trait's `focus_pane(id: uuid)` parameters serialize as a JSON
/// object with a single `id` field at the wire boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FocusPaneArgs {
    id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ClosePaneArgs {
    id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FocusPaneBySelectorArgs {
    #[serde(default)]
    session: Option<Selector>,
    target: Selector,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ClosePaneBySelectorArgs {
    #[serde(default)]
    session: Option<Selector>,
    target: Selector,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CloseActivePaneArgs {
    #[serde(default)]
    session: Option<Selector>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FocusPaneInDirectionArgs {
    #[serde(default)]
    session: Option<Selector>,
    direction: PaneDirection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SplitPaneArgs {
    #[serde(default)]
    session: Option<Selector>,
    #[serde(default)]
    target: Option<Selector>,
    direction: PaneDirection,
    #[serde(default)]
    ratio_pct: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LaunchPaneArgs {
    #[serde(default)]
    session: Option<Selector>,
    #[serde(default)]
    target: Option<Selector>,
    direction: PaneDirection,
    #[serde(default)]
    name: Option<String>,
    program: String,
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ResizePaneArgs {
    #[serde(default)]
    session: Option<Selector>,
    #[serde(default)]
    target: Option<Selector>,
    direction: PaneResizeDirection,
    #[serde(default = "default_resize_cells")]
    cells: u16,
}

const fn default_resize_cells() -> u16 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MoveFloatingPaneArgs {
    #[serde(default)]
    session: Option<Selector>,
    target: Selector,
    x: u16,
    y: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ZoomPaneArgs {
    #[serde(default)]
    session: Option<Selector>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RestartPaneArgs {
    #[serde(default)]
    session: Option<Selector>,
    #[serde(default)]
    target: Option<Selector>,
}

bmux_plugin_sdk::plugin!(TabsPlugin);

// Compile-time guards: ensure the string literals used in `route_service!`
// and the generated manifest stay in sync with the BPDL-declared interface ids.
// Runtime assertion (executed once at the top of the test suite) that
// the BPDL-generated interface ids exactly match the canonical strings
// the plugin manifest and typed-service dispatch expect. A regression
// in either side will surface immediately.
#[cfg(test)]
#[test]
fn interface_ids_match_bpdl_constants() {
    assert_eq!(tabs_state::INTERFACE_ID.as_str(), "tabs-state");
    assert_eq!(tabs_commands::INTERFACE_ID.as_str(), "tabs-commands");
    assert_eq!(
        tabs_personal_views::INTERFACE_ID.as_str(),
        "tabs-personal-views/v1"
    );
    assert_eq!(
        personal_commands::INTERFACE_ID.as_str(),
        "tabs-personal-commands/v1"
    );
    assert_eq!(
        personal_attachment::INTERFACE_ID.as_str(),
        "tabs-personal-attachment/v1"
    );
    assert_eq!(
        personal_actions::INTERFACE_ID.as_str(),
        "tabs-personal-actions/v1"
    );
    assert_eq!(
        personal_labels::INTERFACE_ID.as_str(),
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
    fn focus_direction_name_maps_spatial_directions_to_runtime_cycle() {
        assert_eq!(focus_direction_name(PaneDirection::Left), Some("prev"));
        assert_eq!(focus_direction_name(PaneDirection::Up), Some("prev"));
        assert_eq!(focus_direction_name(PaneDirection::Right), Some("next"));
        assert_eq!(focus_direction_name(PaneDirection::Down), Some("next"));
        assert_eq!(focus_direction_name(PaneDirection::Horizontal), None);
        assert_eq!(focus_direction_name(PaneDirection::Vertical), None);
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
            required_capabilities: vec![
                "bmux.commands".to_string(),
                "bmux.contexts.read".to_string(),
                "bmux.contexts.write".to_string(),
                "bmux.clients.read".to_string(),
                "bmux.storage".to_string(),
            ],
            provided_capabilities: vec![
                "bmux.tabs.read".to_string(),
                "bmux.tabs.write".to_string(),
            ],
            services: host_services,
            available_capabilities: vec![
                "bmux.contexts.read".to_string(),
                "bmux.contexts.write".to_string(),
                "bmux.clients.read".to_string(),
                "bmux.storage".to_string(),
            ],
            enabled_plugins: vec!["bmux.tabs".to_string()],
            plugin_search_roots: vec!["/plugins".to_string()],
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
            plugin_settings_map: std::collections::BTreeMap::new(),
            caller_client_id: None,
            cancellation: bmux_plugin_sdk::CancellationToken::default(),
            host_kernel_bridge: None,
        }
    }

    struct MockHost {
        sessions: Vec<SessionSummary>,
        fail_create: bool,
        fail_kill: bool,
        fail_current_client: bool,
        current_client_id: Uuid,
        selected_session_id: Mutex<Option<Uuid>>,
        mru_context_ids: Mutex<Vec<Uuid>>,
        created_contexts: Mutex<Vec<SessionSummary>>,
        creates: Mutex<Vec<Option<String>>>,
        kills: Mutex<Vec<ContextCloseRequest>>,
        selects: Mutex<Vec<Uuid>>,
        renames: Mutex<Vec<(Uuid, String)>>,
        storage: Mutex<BTreeMap<String, Vec<u8>>>,
    }

    impl MockHost {
        fn with_sessions(sessions: Vec<SessionSummary>) -> Self {
            Self {
                current_client_id: Uuid::new_v4(),
                selected_session_id: Mutex::new(sessions.first().map(|session| session.id)),
                mru_context_ids: Mutex::new(sessions.iter().map(|session| session.id).collect()),
                created_contexts: Mutex::new(Vec::new()),
                sessions,
                fail_create: false,
                fail_kill: false,
                fail_current_client: false,
                creates: Mutex::new(Vec::new()),
                kills: Mutex::new(Vec::new()),
                selects: Mutex::new(Vec::new()),
                renames: Mutex::new(Vec::new()),
                storage: Mutex::new(BTreeMap::new()),
            }
        }

        fn with_client_query_failure() -> Self {
            let sessions = sample_sessions();
            Self {
                current_client_id: Uuid::new_v4(),
                selected_session_id: Mutex::new(sessions.first().map(|session| session.id)),
                mru_context_ids: Mutex::new(sessions.iter().map(|session| session.id).collect()),
                created_contexts: Mutex::new(Vec::new()),
                sessions,
                fail_create: false,
                fail_kill: false,
                fail_current_client: true,
                creates: Mutex::new(Vec::new()),
                kills: Mutex::new(Vec::new()),
                selects: Mutex::new(Vec::new()),
                renames: Mutex::new(Vec::new()),
                storage: Mutex::new(BTreeMap::new()),
            }
        }

        fn with_failures(fail_create: bool, fail_kill: bool, _fail_pane_list: bool) -> Self {
            let sessions = sample_sessions();
            Self {
                current_client_id: Uuid::new_v4(),
                selected_session_id: Mutex::new(sessions.first().map(|session| session.id)),
                mru_context_ids: Mutex::new(sessions.iter().map(|session| session.id).collect()),
                created_contexts: Mutex::new(Vec::new()),
                sessions,
                fail_create,
                fail_kill,
                fail_current_client: false,
                creates: Mutex::new(Vec::new()),
                kills: Mutex::new(Vec::new()),
                selects: Mutex::new(Vec::new()),
                renames: Mutex::new(Vec::new()),
                storage: Mutex::new(BTreeMap::new()),
            }
        }
    }

    impl ServiceCaller for MockHost {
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

    #[test]
    fn ordering_reads_preserve_partial_restore_and_observe_durable_updates() {
        let sessions = sample_sessions_three();
        let host = MockHost::with_sessions(sessions.clone());
        seed_tab_order(&host, &sessions);
        let runtime = runtime_state();
        let contexts = list_contexts(&host).unwrap();
        let original: Vec<_> = sessions.iter().map(|session| session.id).collect();
        let storage_before = host.storage.lock().unwrap().clone();
        assert_eq!(
            resolve_tab_order_ids(&host, &runtime, &contexts[..1]).unwrap(),
            vec![contexts[0].id]
        );
        assert_eq!(
            resolve_tab_order_ids(&host, &runtime, &[]).unwrap(),
            [] as [switchy_uuid::Uuid; 0]
        );
        assert_eq!(*host.storage.lock().unwrap(), storage_before);
        assert_eq!(
            resolve_tab_order_ids(&host, &runtime, &contexts).unwrap(),
            original
        );
        let reversed: Vec<_> = original.into_iter().rev().collect();
        set_stored_tab_order_ids_for_workspace(
            &bmux_plugin::PluginStateRegistry::new(),
            &host,
            Uuid::nil(),
            &reversed,
        )
        .unwrap();
        assert_eq!(
            resolve_tab_order_ids(&host, &runtime, &contexts).unwrap(),
            reversed
        );
    }

    #[test]
    fn ordering_is_workspace_scoped_even_with_shared_runtime_and_mru_input() {
        let host = MockHost::with_sessions(sample_sessions_three());
        let mut contexts = list_contexts(&host).unwrap();
        let workspace = Uuid::from_u128(42);
        contexts[1]
            .attributes
            .insert("workspace".to_string(), workspace.to_string());
        let first = contexts[0].id;
        let second = contexts[1].id;
        let third = contexts[2].id;
        set_stored_tab_order_ids_for_workspace(
            &bmux_plugin::PluginStateRegistry::new(),
            &host,
            Uuid::nil(),
            &[third, first],
        )
        .unwrap();
        set_stored_tab_order_ids_for_workspace(
            &bmux_plugin::PluginStateRegistry::new(),
            &host,
            workspace,
            &[second],
        )
        .unwrap();
        let runtime = runtime_state();
        contexts.reverse();
        assert_eq!(
            resolve_tab_order_ids(&host, &runtime, &contexts).unwrap(),
            vec![third, first, second]
        );
        assert_eq!(
            resolve_tab_order_ids(&host, &runtime, &contexts[1..2]).unwrap(),
            vec![second]
        );
        assert_eq!(
            resolve_tab_order_ids(&host, &runtime, &contexts).unwrap(),
            vec![third, first, second]
        );
    }

    #[test]
    fn create_preserves_manual_order_across_restart() {
        let sessions = sample_sessions_three();
        let host = MockHost::with_sessions(sessions.clone());
        let ids: Vec<_> = sessions.iter().rev().map(|session| session.id).collect();
        set_stored_tab_order_ids_for_workspace(
            &bmux_plugin::PluginStateRegistry::new(),
            &host,
            Uuid::nil(),
            &ids,
        )
        .unwrap();
        let ack = create_tab(&host, &runtime_state(), Some("new".to_string())).unwrap();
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
        arrangements::write(&bmux_plugin::PluginStateRegistry::new(), &host, &orders).unwrap();
        set_stored_tab_order_ids(&host, &[Uuid::from_u128(1)]).unwrap();
        assert_eq!(
            get_stored_tab_order_ids_for_workspace(&host, Uuid::nil()).unwrap(),
            [] as [switchy_uuid::Uuid; 0]
        );
        assert_eq!(arrangements::read(&host).unwrap(), Some(orders));
        let replacement = BTreeMap::from([(workspace, vec![Uuid::from_u128(1000), absent])]);
        arrangements::write(
            &bmux_plugin::PluginStateRegistry::new(),
            &host,
            &replacement,
        )
        .unwrap();
        assert_eq!(arrangements::read(&host).unwrap(), Some(replacement));
    }

    #[test]
    fn pending_transfer_survives_order_mutation_and_snapshot_round_trip() {
        let host = MockHost::with_sessions(sample_sessions());
        let context = Uuid::from_u128(99);
        let workspace = Uuid::from_u128(42);
        let state = arrangements::State {
            orders: BTreeMap::from([(workspace, vec![context])]),
            pending: BTreeMap::from([(context, workspace)]),
        };
        arrangements::write_state(&host, &state).unwrap();
        set_stored_tab_order_ids_for_workspace(
            &bmux_plugin::PluginStateRegistry::new(),
            &host,
            Uuid::nil(),
            &[],
        )
        .unwrap();
        let restored = arrangements::read_state(&host).unwrap().unwrap();
        assert_eq!(restored.pending, state.pending);
        assert_eq!(restored.orders[&workspace], vec![context]);
        // Missing resources during restore leave durable intent untouched.
        recover_tab_placements(&bmux_plugin::PluginStateRegistry::new(), &host).unwrap();
        assert_eq!(
            arrangements::read_state(&host).unwrap().unwrap().pending,
            state.pending
        );
    }

    #[test]
    fn canonical_close_removes_references_from_unlisted_workspaces() {
        let host = MockHost::with_sessions(sample_sessions());
        let id = Uuid::from_u128(99);
        arrangements::write(
            &bmux_plugin::PluginStateRegistry::new(),
            &host,
            &BTreeMap::from([(Uuid::from_u128(42), vec![id])]),
        )
        .unwrap();
        remove_context_from_all_workspace_orders(
            &bmux_plugin::PluginStateRegistry::new(),
            &host,
            id,
        )
        .unwrap();
        assert_eq!(
            arrangements::read(&host).unwrap().unwrap()[&Uuid::from_u128(42)],
            Vec::<Uuid>::new()
        );
    }

    #[test]
    fn list_tabs_projects_sessions_and_marks_first_active() {
        let sessions = sample_sessions();
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);
        let tabs = list_tabs(&host, &runtime_state, None, ActiveMarking::Caller)
            .expect("list should succeed");

        assert_eq!(tabs.len(), 2);
        assert!(tabs[0].active);
        assert!(!tabs[1].active);
        assert_eq!(tabs[0].name, "alpha");
        assert_eq!(tabs[1].name, "beta");
    }

    #[test]
    fn list_tabs_filters_by_session_selector() {
        let sessions = sample_sessions();
        let beta_id = sessions[1].id;
        let host = MockHost::with_sessions(sessions);
        let runtime_state = runtime_state();

        let by_name = list_tabs(&host, &runtime_state, Some("beta"), ActiveMarking::Caller)
            .expect("list by name should succeed");
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].name, "beta");

        let by_id = list_tabs(
            &host,
            &runtime_state,
            Some(&beta_id.to_string()),
            ActiveMarking::Caller,
        )
        .expect("list by id should succeed");
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].id, beta_id.to_string());
    }

    #[test]
    fn rename_tab_by_id_targets_the_requested_tab() {
        let sessions = sample_sessions_three();
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);
        // Current tab is the first; rename the third instead.
        let target = sessions[2].id;

        let ack = rename_tab_by_id(&host, &runtime_state, target, "renamed")
            .expect("rename by id should succeed");

        assert!(ack.ok);
        let renames = host.renames.lock().expect("renames lock").clone();
        assert_eq!(renames.as_slice(), &[(target, "renamed".to_string())]);
    }

    #[test]
    fn rename_tab_by_id_rejects_unknown_tab() {
        let sessions = sample_sessions();
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);

        let error = rename_tab_by_id(&host, &runtime_state, Uuid::new_v4(), "nope")
            .expect_err("unknown tab should fail");

        assert!(error.contains("unknown tab"), "{error}");
        assert!(
            host.renames.lock().expect("renames lock").is_empty(),
            "no rename should be issued"
        );
    }

    #[test]
    fn rename_tab_by_id_rejects_blank_names() {
        let sessions = sample_sessions();
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);

        for blank in ["", "   ", "\t"] {
            let error = rename_tab_by_id(&host, &runtime_state, sessions[0].id, blank)
                .expect_err("blank name should fail");
            assert!(error.contains("must not be empty"), "{error}");
        }
        assert!(host.renames.lock().expect("renames lock").is_empty());
    }

    #[test]
    fn rename_tab_by_id_trims_surrounding_whitespace() {
        let sessions = sample_sessions();
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);

        let _ = rename_tab_by_id(&host, &runtime_state, sessions[1].id, "  spaced  ")
            .expect("rename should succeed");

        let renames = host.renames.lock().expect("renames lock").clone();
        assert_eq!(
            renames.as_slice(),
            &[(sessions[1].id, "spaced".to_string())]
        );
    }

    #[test]
    fn rename_tab_renames_the_current_tab() {
        let sessions = sample_sessions_three();
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);

        let _ = rename_tab(&host, &runtime_state, "current").expect("rename should succeed");

        let renames = host.renames.lock().expect("renames lock").clone();
        assert_eq!(renames.len(), 1);
        assert_eq!(renames[0].1, "current");
    }

    #[test]
    fn list_tabs_uses_tab_prefix_for_unnamed_contexts() {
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
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);

        let tabs = list_tabs(&host, &runtime_state, None, ActiveMarking::Caller)
            .expect("list should succeed");
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].name, "tab-1");
        assert_eq!(tabs[1].name, "tab-2");
    }

    #[test]
    fn resolve_session_id_finds_name_and_id() {
        let sessions = sample_sessions();
        let alpha_id = sessions[0].id;
        let host = MockHost::with_sessions(sessions);

        let resolved_name = resolve_context_selector_id(&host, selector_by_name("alpha"))
            .expect("resolve by name should succeed");
        assert_eq!(resolved_name, alpha_id);

        let resolved_id = resolve_context_selector_id(&host, context_selector_by_id(alpha_id))
            .expect("resolve by id should succeed");
        assert_eq!(resolved_id, alpha_id);
    }

    #[test]
    fn explicit_invalid_pane_selector_never_becomes_active_target() {
        let host = MockHost::with_sessions(Vec::new());
        let session = Uuid::new_v4();
        assert_eq!(resolve_target_pane_id(&host, session, None).unwrap(), None);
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
            resolve_target_pane_id(&host, session, Some(&empty)).unwrap(),
            None
        );
        let legacy = Selector {
            id: Some(id),
            name: None,
            index: Some(0),
        };
        assert_eq!(
            resolve_target_pane_id(&host, session, Some(&legacy)).unwrap(),
            Some(id)
        );
        assert_eq!(
            resolve_target_pane_id(&host, session, Some(&selector_by_id(id))).unwrap(),
            Some(id)
        );
    }

    #[test]
    fn directory_aware_split_requires_target_before_resolving_directory() {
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

    #[test]
    fn create_tab_calls_session_create() {
        let sessions = sample_sessions();
        let first_id = sessions[0].id;
        let host = MockHost::with_sessions(sessions);
        let runtime_state = runtime_state();
        let ack = create_tab(&host, &runtime_state, Some("dev".to_string()))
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

    #[test]
    fn create_tab_seeds_current_context_before_new_context() {
        let sessions = sample_sessions();
        let first_id = sessions[0].id;
        let host = MockHost::with_sessions(sessions);
        let runtime_state = runtime_state();

        let ack = create_tab(&host, &runtime_state, None).expect("create should succeed");
        let created_id =
            Uuid::parse_str(ack.id.as_deref().expect("create should return context id"))
                .expect("created id should be uuid");

        let persisted_order = get_stored_tab_order_ids_for_workspace(&host, Uuid::nil())
            .expect("order should be durable");
        assert!(persisted_order.contains(&first_id));
        assert_eq!(persisted_order.last(), Some(&created_id));

        let tabs = list_tabs(&host, &runtime_state, None, ActiveMarking::Caller)
            .expect("list should succeed");
        let ids = tabs.iter().map(|tab| tab.id.as_str()).collect::<Vec<_>>();
        let first_text = first_id.to_string();
        let created_text = created_id.to_string();
        assert!(ids.contains(&first_text.as_str()));
        assert_eq!(ids.last(), Some(&created_text.as_str()));
    }

    #[test]
    fn create_tab_assigns_next_tab_name_when_name_is_missing() {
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

        let ack = create_tab(&host, &runtime_state, None).expect("create should succeed");
        assert!(ack.ok);
        assert!(ack.id.is_some());
        let creates: Vec<_> = host
            .creates
            .lock()
            .expect("create log lock should succeed")
            .clone();
        assert_eq!(creates.as_slice(), &[Some("tab-2".to_string())]);
    }

    #[test]
    fn kill_all_tabs_calls_kill_for_each_session() {
        let host = MockHost::with_sessions(sample_sessions());
        let runtime_state = runtime_state();
        let ack = kill_all_tabs(&host, &runtime_state, true).expect("kill all should succeed");
        assert!(ack.ok);
        let (kill_count, all_force) = {
            let kills = host.kills.lock().expect("kill log lock should succeed");
            (kills.len(), kills.iter().all(|request| request.force))
        };
        assert_eq!(kill_count, 2);
        assert!(all_force);
    }

    #[test]
    fn kill_tab_passes_selector_and_force_local() {
        let host = MockHost::with_sessions(sample_sessions());
        let target = host
            .sessions
            .first()
            .expect("sample sessions should exist")
            .id;

        let runtime_state = runtime_state();
        let ack = kill_tab(&host, &runtime_state, context_selector_by_id(target), true)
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

    #[test]
    fn switch_tab_requires_target_context_to_exist() {
        let host = MockHost::with_sessions(sample_sessions());
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();
        let error = switch_tab(
            &host,
            &runtime_state,
            context_selector_by_id(Uuid::new_v4()),
            &last_selected_by_client,
            None,
        )
        .expect_err("switch should fail when context is missing");
        assert!(error.contains("not found"));
    }

    #[test]
    fn switch_tab_returns_selected_session_id() {
        let sessions = sample_sessions();
        let target_id = sessions[1].id;
        let host = MockHost::with_sessions(sessions);
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();

        let ack = switch_tab(
            &host,
            &runtime_state,
            context_selector_by_id(target_id),
            &last_selected_by_client,
            None,
        )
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

    #[test]
    fn switch_tab_succeeds_when_current_client_query_fails() {
        let host = MockHost::with_client_query_failure();
        let target_id = host
            .sessions
            .get(1)
            .expect("sample sessions should include second item")
            .id;
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();

        let ack = switch_tab(
            &host,
            &runtime_state,
            context_selector_by_id(target_id),
            &last_selected_by_client,
            None,
        )
        .expect("switch should succeed even if current client query fails");
        assert!(ack.ok);
        let target_text = target_id.to_string();
        assert_eq!(ack.id.as_deref(), Some(target_text.as_str()));
    }

    #[test]
    fn next_tab_selects_second_session() {
        let sessions = sample_sessions();
        let target_id = sessions[1].id;
        let host = MockHost::with_sessions(sessions.clone());
        seed_tab_order(&host, &sessions);
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();

        let ack = cycle_tab(
            &host,
            &runtime_state,
            TabCycleDirection::Next,
            &last_selected_by_client,
            None,
        )
        .expect("next tab should succeed");
        assert!(ack.ok);
        let target_text = target_id.to_string();
        assert_eq!(ack.id.as_deref(), Some(target_text.as_str()));
    }

    #[test]
    fn prev_tab_selects_last_session() {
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
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();

        let ack = cycle_tab(
            &host,
            &runtime_state,
            TabCycleDirection::Previous,
            &last_selected_by_client,
            None,
        )
        .expect("previous tab should succeed");
        assert!(ack.ok);
        let target_text = target_id.to_string();
        assert_eq!(ack.id.as_deref(), Some(target_text.as_str()));
    }

    #[test]
    fn cycle_tab_follows_stable_order_when_mru_updates() {
        let sessions = sample_sessions_three();
        let first_id = sessions[0].id;
        let second_id = sessions[1].id;
        let third_id = sessions[2].id;
        let host = MockHost::with_sessions(sessions.clone());
        seed_tab_order(&host, &sessions);
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();

        let next = cycle_tab(
            &host,
            &runtime_state,
            TabCycleDirection::Next,
            &last_selected_by_client,
            None,
        )
        .expect("next tab should succeed");
        let second_text = second_id.to_string();
        assert_eq!(next.id.as_deref(), Some(second_text.as_str()));

        let next_again = cycle_tab(
            &host,
            &runtime_state,
            TabCycleDirection::Next,
            &last_selected_by_client,
            None,
        )
        .expect("second next tab should succeed");
        let third_text = third_id.to_string();
        assert_eq!(next_again.id.as_deref(), Some(third_text.as_str()));

        let previous = cycle_tab(
            &host,
            &runtime_state,
            TabCycleDirection::Previous,
            &last_selected_by_client,
            None,
        )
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

    #[test]
    fn list_tabs_keeps_stable_order_after_switches() {
        let sessions = sample_sessions_three();
        let first_id = sessions[0].id;
        let second_id = sessions[1].id;
        let third_id = sessions[2].id;
        let host = MockHost::with_sessions(sessions.clone());
        seed_tab_order(&host, &sessions);
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();

        let _ = cycle_tab(
            &host,
            &runtime_state,
            TabCycleDirection::Next,
            &last_selected_by_client,
            None,
        )
        .expect("next tab should succeed");

        let tabs = list_tabs(&host, &runtime_state, None, ActiveMarking::Caller)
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

    #[test]
    fn empty_tab_order_initializes_to_deterministic_order_not_mru() {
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
        let runtime_state = runtime_state();

        let tabs = list_tabs(&host, &runtime_state, None, ActiveMarking::Caller)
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

        let tabs = list_tabs(&host, &runtime_state, None, ActiveMarking::Caller)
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

    #[test]
    fn last_tab_requires_alternate_session() {
        let sessions = vec![SessionSummary {
            id: Uuid::new_v4(),
            name: Some("solo".to_string()),
            attributes: BTreeMap::new(),
        }];
        let host = MockHost::with_sessions(sessions);
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();
        let error = cycle_tab(
            &host,
            &runtime_state,
            TabCycleDirection::Last,
            &last_selected_by_client,
            None,
        )
        .expect_err("last tab should require alternate session");
        assert!(error.contains("no alternate tab"));
    }

    #[test]
    fn last_tab_selects_recorded_previous_session() {
        let sessions = sample_sessions();
        let target_id = sessions[0].id;
        let host = MockHost::with_sessions(sessions);
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();
        let client = Some(Uuid::new_v4());

        let _ = cycle_tab(
            &host,
            &runtime_state,
            TabCycleDirection::Next,
            &last_selected_by_client,
            client,
        )
        .expect("next tab should succeed");

        let ack = cycle_tab(
            &host,
            &runtime_state,
            TabCycleDirection::Last,
            &last_selected_by_client,
            client,
        )
        .expect("last tab should use remembered selection");

        assert!(ack.ok);
        let target_text = target_id.to_string();
        assert_eq!(ack.id.as_deref(), Some(target_text.as_str()));
    }

    #[test]
    fn caller_less_switches_record_no_history_and_have_no_last_tab() {
        let host = MockHost::with_sessions(sample_sessions());
        let history = LastSelectedByClient::default();
        let runtime_state = runtime_state();

        cycle_tab(
            &host,
            &runtime_state,
            TabCycleDirection::Next,
            &history,
            None,
        )
        .expect("a caller-less switch still switches");
        assert!(history.lock().unwrap().is_empty());
        let error = cycle_tab(
            &host,
            &runtime_state,
            TabCycleDirection::Last,
            &history,
            None,
        )
        .expect_err("no client means no previous tab");
        assert!(error.contains("no previously active tab"));
    }

    #[test]
    fn last_tab_history_survives_workspace_round_trips() {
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
            let history = LastSelectedByClient::default();
            let runtime = runtime_state();

            // Workspace selection uses the contexts service directly; it does
            // not run a tab navigation command.
            let restore_workspace = |target| {
                select_context(&host, context_selector_by_id(target)).unwrap();
            };
            for (target, workspace_switch) in [
                (ids[1], false),
                (ids[2], true),
                (ids[3], false),
                (ids[1], true),
            ] {
                if workspace_switch {
                    restore_workspace(target);
                } else {
                    switch_tab(
                        &host,
                        &runtime,
                        context_selector_by_id(target),
                        &history,
                        client_id,
                    )
                    .unwrap();
                }
            }
            for expected in [ids[0], ids[1], ids[0]] {
                let ack = cycle_tab(
                    &host,
                    &runtime,
                    TabCycleDirection::Last,
                    &history,
                    client_id,
                )
                .unwrap();
                assert_eq!(ack.id, Some(expected.to_string()));
            }
            restore_workspace(ids[3]);
            let ack = cycle_tab(
                &host,
                &runtime,
                TabCycleDirection::Last,
                &history,
                client_id,
            )
            .unwrap();
            assert_eq!(ack.id, Some(ids[2].to_string()));

            // An unrelated attachment cannot borrow this caller's history.
            assert!(
                cycle_tab(
                    &host,
                    &runtime,
                    TabCycleDirection::Last,
                    &history,
                    Some(Uuid::new_v4())
                )
                .is_err()
            );

            // A removed or moved tab must not become an input target.
            history
                .lock()
                .unwrap()
                .insert((client, workspace_b), ids[0]);
            assert!(
                cycle_tab(
                    &host,
                    &runtime,
                    TabCycleDirection::Last,
                    &history,
                    client_id
                )
                .is_err()
            );
            history
                .lock()
                .unwrap()
                .insert((client, workspace_b), Uuid::new_v4());
            assert!(
                cycle_tab(
                    &host,
                    &runtime,
                    TabCycleDirection::Last,
                    &history,
                    client_id
                )
                .is_err()
            );
        }
    }

    #[test]
    fn create_tab_propagates_host_error() {
        let host = MockHost::with_failures(true, false, false);
        let runtime_state = runtime_state();
        let error = create_tab(&host, &runtime_state, Some("dev".to_string()))
            .expect_err("create should surface host failure");
        assert!(error.contains("mock create failure"), "error was: {error}");
    }

    #[test]
    fn kill_tab_propagates_host_error() {
        let host = MockHost::with_failures(false, true, false);
        let runtime_state = runtime_state();
        let error = kill_tab(&host, &runtime_state, selector_by_name("alpha"), false)
            .expect_err("kill should surface host failure");
        assert!(error.contains("mock kill failure"));
    }

    #[test]
    fn kill_all_tabs_propagates_host_error() {
        let host = MockHost::with_failures(false, true, false);
        let runtime_state = runtime_state();
        let error = kill_all_tabs(&host, &runtime_state, true)
            .expect_err("kill all should fail on host error");
        assert!(error.contains("mock kill failure"));
    }

    #[test]
    fn switch_tab_propagates_context_select_error() {
        let host = MockHost::with_failures(false, true, false);
        let target = host
            .sessions
            .first()
            .expect("sample sessions should exist")
            .id;
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();
        let error = switch_tab(
            &host,
            &runtime_state,
            context_selector_by_id(target),
            &last_selected_by_client,
            None,
        )
        .expect_err("switch should fail when select fails");
        assert!(error.contains("mock select failure"), "error was: {error}");
    }

    #[test]
    fn invoke_service_new_returns_ack_with_id() {
        let router = install_context_test_router(false, false);
        let plugin = TabsPlugin::default();
        let context = service_test_context(
            Some(&router),
            "tabs-commands",
            "new-tab",
            encode_service_message(&NewTabArgs {
                name: Some("ok".to_string()),
            })
            .expect("request should encode"),
            "bmux.tabs.write",
            ServiceKind::Command,
        );

        let response = plugin.invoke_service(&context);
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

    #[test]
    fn invoke_service_new_tab_directory_requires_spawn_service_without_legacy_fallback() {
        let router = install_context_test_router(false, false);
        let plugin = TabsPlugin::default();
        let mut context = service_test_context(
            Some(&router),
            "tabs-commands",
            "new-tab",
            encode_service_message(&NewTabArgs {
                name: Some("directory-aware".into()),
            })
            .unwrap(),
            "bmux.tabs.write",
            ServiceKind::Command,
        );
        context.settings = Some(
            bmux_toml::from_str("[cwd.new_tab]\nsource = 'path'\npath = '/execution/project'\n")
                .unwrap(),
        );
        let response = plugin.invoke_service(&context);
        assert!(response.error.is_none(), "{:?}", response.error);
        let result: Result<TabAck, TabError> = decode_service_message(&response.payload).unwrap();
        assert!(
            matches!(result, Err(TabError::Failed { reason }) if reason.contains("contexts-spawn-v1"))
        );
    }

    #[test]
    fn invoke_service_new_surfaces_denied_error() {
        let router = install_context_test_router(false, false);
        let plugin = TabsPlugin::default();
        let context = service_test_context(
            Some(&router),
            "tabs-commands",
            "new-tab",
            encode_service_message(&NewTabArgs {
                name: Some("deny".to_string()),
            })
            .expect("request should encode"),
            "bmux.tabs.write",
            ServiceKind::Command,
        );

        let response = plugin.invoke_service(&context);
        assert!(response.error.is_none());
        let result: Result<TabAck, TabError> =
            decode_service_message(&response.payload).expect("result should decode");
        let error = result.expect_err("expected tab error");
        assert!(
            matches!(error, TabError::Failed { reason } if reason.contains("session policy denied"))
        );
    }

    #[test]
    fn invoke_service_switch_returns_ack_with_selected_id() {
        let router = install_context_test_router(false, false);
        let plugin = TabsPlugin::default();
        let context = service_test_context(
            Some(&router),
            "tabs-commands",
            "switch-tab",
            encode_service_message(&SwitchTabArgs {
                target: "alpha".to_string(),
            })
            .expect("request should encode"),
            "bmux.tabs.write",
            ServiceKind::Command,
        );

        let response = plugin.invoke_service(&context);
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

    fn installed_switch_request(
        resources: &bmux_plugin::AttachPresentationResources,
        target: Uuid,
    ) -> Vec<u8> {
        let endpoint = bmux_plugin::AttachInputEndpoint {
            capability: "bmux.tab_bar.input".into(),
            interface_id: "presentation-input".into(),
            operation: "handle-input".into(),
        };
        let mut event = bmux_plugin::AttachInputEvent {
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
        };
        assert!(resources.input.invoke(&endpoint, &event).unwrap().consumed);
        let revision = resources
            .surfaces
            .owner_snapshot("bmux.tab_bar")
            .unwrap()
            .revision;
        resources.input.committed(&endpoint, revision);
        event.event_kind = "key".into();
        event.phase = "press".into();
        event.key = Some("enter".into());
        let result = resources.input.invoke(&endpoint, &event).unwrap();
        assert!(result.consumed && result.release_capture);
        let invocation = result.service_invocation.unwrap();
        assert_eq!(invocation.endpoint.operation, "switch-tab");
        invocation.payload
    }

    fn installed_strip_ops(
        resources: &bmux_plugin::AttachPresentationResources,
    ) -> Vec<bmux_plugin::RenderOp> {
        resources
            .surfaces
            .surfaces()
            .into_iter()
            .flat_map(|surface| surface.ops)
            .collect()
    }

    /// Serve one contexts invocation with a real contexts plugin over
    /// `states`. Routers run synchronously, so the plugin's async provider
    /// runs on a runtime of its own.
    fn serve_contexts(
        states: &Arc<bmux_plugin::PluginStateRegistry>,
        context: NativeServiceContext,
    ) -> bmux_plugin_sdk::ServiceResponse {
        let plugin = bmux_contexts_plugin::ContextsPlugin::with_host_state(Arc::clone(states));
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
        Arc<std::sync::RwLock<bmux_contexts_plugin::ContextState>>,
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
        let state = Arc::new(std::sync::RwLock::new(state));
        let context_states = Arc::new(bmux_plugin::PluginStateRegistry::new());
        context_states.register(&state);
        let router = InvocationTestHost(checked_test_router(Arc::new(
            move |_, _, capability, kind, interface, operation, payload| {
                if interface.starts_with("contexts-") {
                    let mut context =
                        service_test_context(None, interface, operation, payload, capability, kind);
                    context.plugin_id = "bmux.contexts".into();
                    context.caller_client_id = Some(client.0);
                    let response = serve_contexts(&context_states, context);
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
        state: &std::sync::RwLock<bmux_contexts_plugin::ContextState>,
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
                    let response = plugin.invoke_service(&service_test_context(
                        Some(router),
                        &interface_id,
                        &operation,
                        payload,
                        &capability,
                        ServiceKind::Command,
                    ));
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
                layouts: Arc::new(bmux_plugin::layout::PluginLayoutRegistry::new(64)),
                allocations: Arc::new(bmux_plugin::layout::AllocationRegistry::default()),
                surfaces: Arc::new(bmux_plugin::surface::PluginSurfaceRegistry::new(64)),
                input: Arc::new(bmux_plugin::AttachPresentationInputRegistry::new()),
                plugin_settings: Arc::default(),
                local_state_dir: None,
                states: Arc::new(bmux_plugin::PluginStateRegistry::new()),
            };
            let settings: bmux_toml::Value = bmux_toml::from_str("preset = 'classic'\ntab_template = '{name}'").unwrap();
            let _installation =
                bmux_tab_bar_plugin::TabBarPresentation::install(Some(&settings), &resources).unwrap();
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
                        installed_switch_request(&resources, expected_id)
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
        bmux_plugin_sdk::begin_command_outcome_capture();
        record_selected_context_outcome(&TabAck {
            ok: true,
            id: Some(context_id.to_string()),
        });

        let outcome = bmux_plugin_sdk::finish_command_outcome_capture();
        let expected = context_id.to_string();
        assert_eq!(
            outcome
                .metadata
                .get(COMMAND_OUTCOME_SELECTED_CONTEXT_ID_KEY)
                .and_then(serde_json::Value::as_str),
            Some(expected.as_str())
        );
    }

    #[test]
    fn invoke_service_rejects_invalid_payload() {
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

        let response = plugin.invoke_service(&context);
        let error = response.error.expect("expected service error");
        assert_eq!(error.code, "invalid_request");
    }

    #[test]
    fn invoke_service_move_floating_pane_is_wired() {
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

        let response = plugin.invoke_service(&context);
        let error = response.error.expect("expected invalid request");
        assert_eq!(error.code, "invalid_request");
    }

    /// `restart-pane` must reach the pane-runtime primitive rather than
    /// short-circuiting with the old `unsupported` stub. The test router
    /// does not serve `clients-state`, so session resolution fails and
    /// the error surfaces under the command's own `restart_failed` code —
    /// proof the request was dispatched instead of rejected up front.
    #[test]
    fn invoke_service_restart_pane_is_wired() {
        let router = install_context_test_router(false, false);
        let plugin = TabsPlugin::default();
        let context = service_test_context(
            Some(&router),
            "tabs-commands",
            "restart-pane",
            encode_service_message(&RestartPaneArgs {
                session: None,
                target: None,
            })
            .expect("request should encode"),
            "bmux.tabs.write",
            ServiceKind::Command,
        );

        let response = plugin.invoke_service(&context);
        assert!(
            response.error.is_none(),
            "modeled failures must use the BPDL result"
        );
        let result: Result<PaneAck, PaneMutationError> =
            decode_service_message(&response.payload).expect("typed restart result");
        assert!(matches!(result, Err(PaneMutationError::Failed { .. })));
    }

    #[test]
    fn invoke_service_kill_surfaces_denied_error() {
        let router = install_context_test_router(false, true);
        let plugin = TabsPlugin::default();
        let context = service_test_context(
            Some(&router),
            "tabs-commands",
            "kill-tab",
            encode_service_message(&KillTabArgs {
                target: "deny".to_string(),
                force_local: false,
            })
            .expect("request should encode"),
            "bmux.tabs.write",
            ServiceKind::Command,
        );

        let response = plugin.invoke_service(&context);
        assert!(response.error.is_none());
        let result: Result<TabAck, TabError> =
            decode_service_message(&response.payload).expect("result should decode");
        let error = result.expect_err("expected tab error");
        assert!(
            matches!(error, TabError::Failed { reason } if reason.contains("session policy denied"))
        );
    }

    #[test]
    fn invoke_service_rejects_unsupported_operation() {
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

        let response = plugin.invoke_service(&context);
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

    #[test]
    fn goto_tab_by_index_selects_first_context() {
        let sessions = sample_sessions();
        let first_id = sessions[0].id;
        let host = MockHost::with_sessions(sessions.clone());
        seed_tab_order(&host, &sessions);
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();

        let ack = goto_tab_by_index(&host, &runtime_state, 1, &last_selected_by_client, None)
            .expect("goto index 1 should succeed");
        assert!(ack.ok);
        let first_text = first_id.to_string();
        assert_eq!(ack.id.as_deref(), Some(first_text.as_str()));
    }

    #[test]
    fn goto_tab_by_index_selects_second_context() {
        let sessions = sample_sessions();
        let second_id = sessions[1].id;
        let host = MockHost::with_sessions(sessions.clone());
        seed_tab_order(&host, &sessions);
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();

        let ack = goto_tab_by_index(&host, &runtime_state, 2, &last_selected_by_client, None)
            .expect("goto index 2 should succeed");
        assert!(ack.ok);
        let second_text = second_id.to_string();
        assert_eq!(ack.id.as_deref(), Some(second_text.as_str()));
    }

    #[test]
    fn goto_tab_by_index_rejects_zero() {
        let host = MockHost::with_sessions(sample_sessions());
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();

        let error = goto_tab_by_index(&host, &runtime_state, 0, &last_selected_by_client, None)
            .expect_err("index 0 should fail");
        assert!(error.contains("1 or greater"));
    }

    #[test]
    fn goto_tab_by_index_rejects_out_of_range() {
        let host = MockHost::with_sessions(sample_sessions());
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();

        let error = goto_tab_by_index(&host, &runtime_state, 99, &last_selected_by_client, None)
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

    #[test]
    fn close_current_tab_closes_and_switches() {
        let sessions = sample_sessions();
        let first_id = sessions[0].id;
        let host = MockHost::with_sessions(sessions);
        let last_selected_by_client = LastSelectedByClient::default();
        let runtime_state = runtime_state();

        let ack = close_current_tab(&host, &runtime_state, &last_selected_by_client, None, None)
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

    #[test]
    fn navigation_walks_the_callers_personal_order_when_one_applies() {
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
        let view = |_workspace: Uuid| -> Result<Option<Vec<Uuid>>, String> {
            Ok(Some(vec![gamma, alpha]))
        };
        let shared = |_workspace: Uuid| -> Result<Option<Vec<Uuid>>, String> { Ok(None) };
        let history = LastSelectedByClient::default();
        let runtime = runtime_state();
        let cycle = |direction, order: &dyn Fn(Uuid) -> Result<Option<Vec<Uuid>>, String>| {
            selected(
                cycle_tab_in_order(&fresh(), &runtime, direction, &history, None, Some(order))
                    .unwrap(),
            )
        };
        assert_eq!(
            cycle(TabCycleDirection::Next, &view),
            gamma,
            "wraps in view order"
        );
        assert_eq!(cycle(TabCycleDirection::Previous, &view), gamma);
        assert_eq!(
            cycle(TabCycleDirection::Next, &shared),
            beta,
            "shared order"
        );
        let goto = |index, order: &dyn Fn(Uuid) -> Result<Option<Vec<Uuid>>, String>| {
            goto_tab_in_order(&fresh(), &runtime, index, &history, None, Some(order))
        };
        assert_eq!(selected(goto(1, &view).unwrap()), gamma);
        assert_eq!(selected(goto(2, &view).unwrap()), alpha);
        assert!(goto(3, &view).is_err(), "beta is not in the view");
        assert_eq!(selected(goto(3, &shared).unwrap()), gamma);

        // A tab outside the view enters it at its ends.
        let outside =
            |_workspace: Uuid| -> Result<Option<Vec<Uuid>>, String> { Ok(Some(vec![beta, gamma])) };
        assert_eq!(cycle(TabCycleDirection::Next, &outside), beta);
        assert_eq!(cycle(TabCycleDirection::Previous, &outside), gamma);
        let host = fresh();
        assert!(
            cycle_tab_in_order(
                &host,
                &runtime,
                TabCycleDirection::Last,
                &history,
                Some(Uuid::from_u128(1)),
                Some(&outside),
            )
            .is_err()
        );

        // Closing moves to the view neighbour (alpha is last: the previous
        // member), and the workspace survives because other tabs remain.
        let host = fresh();
        let closed =
            close_current_tab_in_order(&host, &runtime, &history, None, None, Some(&view)).unwrap();
        assert_eq!(selected(closed), alpha);
        assert_eq!(*host.selected_session_id.lock().unwrap(), Some(gamma));
        let kills = host.kills.lock().unwrap();
        assert_eq!(kills.len(), 1);
        assert_eq!(kills[0].selector.id, Some(alpha));
    }

    #[test]
    fn move_tab_moves_source_before_target_and_persists_order() {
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
        .expect("move should succeed");

        assert!(ack.ok);
        assert_eq!(ack.id, Some(third.to_string()));
        let order =
            get_stored_tab_order_ids_for_workspace(&host, Uuid::nil()).expect("order readable");
        assert_eq!(order, vec![third, first, second]);
        assert_eq!(
            resolve_tab_order_ids(&host, &runtime_state, &list_contexts(&host).unwrap()).unwrap(),
            order
        );
    }

    #[test]
    fn move_tab_moves_source_after_target_and_keeps_active_unchanged() {
        let sessions = sample_sessions_three();
        let first = sessions[0].id;
        let second = sessions[1].id;
        let third = sessions[2].id;
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);
        select_context(&host, context_selector_by_id(second)).expect("select second");

        move_tab(&host, &runtime_state, first, third, TabMovePlacement::After)
            .expect("move should succeed");

        let order =
            get_stored_tab_order_ids_for_workspace(&host, Uuid::nil()).expect("order readable");
        assert_eq!(order, vec![second, third, first]);
        assert_eq!(
            caller_current_tab(&host, &list_contexts(&host).unwrap()).expect("current readable"),
            Some(second)
        );
    }

    #[test]
    fn move_tab_same_source_and_target_is_noop() {
        let sessions = sample_sessions_three();
        let first = sessions[0].id;
        let host = MockHost::with_sessions(sessions.clone());
        let runtime_state = runtime_state();
        seed_tab_order(&host, &sessions);

        move_tab(&host, &runtime_state, first, first, TabMovePlacement::After)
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

    #[test]
    fn move_tab_rejects_unknown_source_or_target() {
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
        .expect_err("unknown source should fail");
        assert!(source_error.contains("source tab context not found"));

        let target_error = move_tab(
            &host,
            &runtime_state,
            first,
            unknown,
            TabMovePlacement::Before,
        )
        .expect_err("unknown target should fail");
        assert!(target_error.contains("target tab context not found"));
    }

    /// Verify that `register_typed_services` installs both typed
    /// handles (`tabs-state` Query, `tabs-commands` Command) in
    /// the registry and that they downcast to the generated BPDL
    /// service trait objects.
    #[test]
    fn register_typed_services_installs_both_typed_handles() {
        let plugin = TabsPlugin::default();
        let mut registry = TypedServiceRegistry::new();
        let empty_caps: Vec<String> = Vec::new();
        let services: Vec<bmux_plugin_sdk::RegisteredService> = Vec::new();
        let settings = std::collections::BTreeMap::new();
        let host_metadata = bmux_plugin_sdk::HostMetadata {
            product_name: "test".to_string(),
            product_version: "0".to_string(),
            plugin_api_version: bmux_plugin_sdk::CURRENT_PLUGIN_API_VERSION,
            plugin_abi_version: bmux_plugin_sdk::CURRENT_PLUGIN_ABI_VERSION,
        };
        let host_connection = bmux_plugin_sdk::HostConnectionInfo {
            config_dir: "/tmp".to_string(),
            config_dir_candidates: vec!["/tmp".to_string()],
            runtime_dir: "/tmp".to_string(),
            data_dir: "/tmp".to_string(),
            state_dir: "/tmp".to_string(),
        };
        let context = TypedServiceRegistrationContext {
            host_service_port: None,
            plugin_id: "bmux.tabs",
            host_kernel_bridge: None,
            required_capabilities: &empty_caps,
            provided_capabilities: &empty_caps,
            services: &services,
            available_capabilities: &empty_caps,
            enabled_plugins: &empty_caps,
            plugin_search_roots: &empty_caps,
            host: &host_metadata,
            connection: &host_connection,
            plugin_settings_map: &settings,
        };
        plugin.register_typed_services(&context, &mut registry);

        let read_cap = HostScope::new("bmux.tabs.read").expect("read capability");
        let write_cap = HostScope::new("bmux.tabs.write").expect("write capability");

        let state_handle = registry
            .get(
                &read_cap,
                ServiceKind::Query,
                tabs_state::INTERFACE_ID.as_str(),
            )
            .expect("state handle registered");
        let _state = state_handle
            .provider_as_trait::<dyn TabsStateService + Send + Sync>()
            .expect("state handle downcasts to typed trait");

        let commands_handle = registry
            .get(
                &write_cap,
                ServiceKind::Command,
                tabs_commands::INTERFACE_ID.as_str(),
            )
            .expect("commands handle registered");
        let _commands = commands_handle
            .provider_as_trait::<dyn TabsCommandsService + Send + Sync>()
            .expect("commands handle downcasts to typed trait");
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
            &bmux_plugin::PluginStateRegistry::new(),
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
            &bmux_plugin::PluginStateRegistry::new(),
            &host,
            first_workspace,
            &first_order,
        )
        .expect("first workspace order should persist");
        set_stored_tab_order_ids_for_workspace(
            &bmux_plugin::PluginStateRegistry::new(),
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

    #[test]
    fn retiring_global_active_marker_clears_its_durable_mirror_idempotently() {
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

        retire_global_active_marker(&host).expect("first migration");
        retire_global_active_marker(&host).expect("repeat migration is a no-op");

        let storage = host.storage.lock().unwrap();
        for key in [RETIRED_ACTIVE_TAB_KEY, RETIRED_PREVIOUS_TAB_KEY] {
            assert_eq!(storage.get(key), Some(&Vec::new()), "{key} not cleared");
        }
        assert_eq!(storage.get("tabs.unrelated"), Some(&stale));
        drop(storage);

        // A fresh installation never writes the retired keys at all.
        let fresh = MockHost::with_sessions(Vec::new());
        retire_global_active_marker(&fresh).expect("fresh migration");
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
        Arc<std::sync::RwLock<bmux_contexts_plugin::ContextState>>,
    ) {
        let state = Arc::new(std::sync::RwLock::new(
            bmux_contexts_plugin::ContextState::default(),
        ));
        let context_states = Arc::new(bmux_plugin::PluginStateRegistry::new());
        context_states.register(&state);
        let router = InvocationTestHost(checked_test_router(Arc::new(
            move |_, caller_client, capability, kind, interface, operation, payload| {
                if interface.starts_with("contexts-") {
                    let mut context =
                        service_test_context(None, interface, operation, payload, capability, kind);
                    context.plugin_id = "bmux.contexts".into();
                    context.caller_client_id = caller_client;
                    let response = serve_contexts(&context_states, context);
                    assert!(response.error.is_none(), "{:?}", response.error);
                    Ok(response.payload)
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

    fn client_service_context(router: &InvocationTestHost, client: Uuid) -> NativeServiceContext {
        let mut context = service_test_context(
            Some(router),
            "tabs-state",
            "list-tabs",
            Vec::new(),
            "bmux.tabs.read",
            ServiceKind::Query,
        );
        context.host_service_port = Some(router.port("bmux.tabs", Some(client)));
        context.caller_client_id = Some(client);
        context
    }

    fn active_tab(context: &NativeServiceContext, runtime: &TabRuntimeStateHandle) -> Option<Uuid> {
        list_tabs(context, runtime, None, ActiveMarking::Caller)
            .unwrap()
            .into_iter()
            .find(|tab| tab.active)
            .map(|tab| Uuid::parse_str(&tab.id).unwrap())
    }

    #[test]
    fn two_callers_each_resolve_and_act_on_their_own_current_tab() {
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
        let history = LastSelectedByClient::default();
        let selected = |client: Uuid| {
            state
                .read()
                .unwrap()
                .selected_by_client
                .get(&bmux_session_models::ClientId(client))
                .copied()
        };

        // B switches last; that must not make B's tab current for A.
        switch_tab(
            &ctx_b,
            &runtime,
            context_selector_by_id(alpha),
            &history,
            Some(b),
        )
        .unwrap();
        assert_eq!(active_tab(&ctx_a, &runtime), Some(beta));
        assert_eq!(active_tab(&ctx_b, &runtime), Some(alpha));

        // The broadcast catalog has no single viewer, so it marks nothing.
        let (catalog, _) = events
            .subscribe_state::<bmux_tabs_plugin_api::tabs_list::TabListSnapshot>(
                &bmux_tabs_plugin_api::tabs_list::STATE_KIND,
            )
            .unwrap();
        assert_eq!(catalog.tabs.len(), 2);
        assert!(catalog.tabs.iter().all(|tab| !tab.active));

        // A renames its own tab, not the tab B touched last.
        let renamed = rename_tab(&ctx_a, &runtime, "mine").unwrap();
        assert_eq!(renamed.id, Some(beta.to_string()));

        // A cycles from its own tab.
        let cycled =
            cycle_tab(&ctx_a, &runtime, TabCycleDirection::Next, &history, Some(a)).unwrap();
        assert_eq!(cycled.id, Some(alpha.to_string()));
        assert_eq!(selected(a), Some(alpha));

        // B moves away; A then closes its own current tab (alpha), not B's.
        switch_tab(
            &ctx_b,
            &runtime,
            context_selector_by_id(beta),
            &history,
            Some(b),
        )
        .unwrap();
        let closed = close_current_tab(&ctx_a, &runtime, &history, Some(a), None).unwrap();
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
        assert_eq!(active_tab(&ctx_b, &runtime), Some(beta));

        // Last-tab history is per caller. A's latest entry comes from its own
        // close moving it alpha -> beta; B's from its own alpha -> beta.
        assert_eq!(history.lock().unwrap().get(&(b, Uuid::nil())), Some(&alpha));
        assert_eq!(history.lock().unwrap().get(&(a, Uuid::nil())), Some(&alpha));
        assert_eq!(history.lock().unwrap().len(), 2);
    }

    /// The status observer writes attention at most once per save interval
    /// and is stopped before deactivation, which writes what it had not.
    #[test]
    // TestServiceRouter requires the SDK's unboxed PluginError.
    #[allow(clippy::result_large_err)]
    fn deactivation_writes_the_attention_the_observer_had_not_written() {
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
        let context = service_test_context(
            Some(&router),
            "tabs-state",
            "list-tabs",
            Vec::new(),
            "bmux.tabs.read",
            ServiceKind::Query,
        );
        let caller = TypedServiceCaller::from_service_context(&context);

        plugin.flush_attention(&caller).unwrap();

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
    #[test]
    // TestServiceRouter requires the SDK's unboxed PluginError; the router,
    // the two clients and the call log read best as one scenario.
    #[allow(clippy::result_large_err, clippy::too_many_lines)]
    fn personal_view_routes_resolve_the_owner_from_the_invoking_client() {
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
        let invoke = |client: Option<Uuid>, interface: &str, operation: &str, payload: Vec<u8>| {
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
            let response = plugin.invoke_service(&context);
            assert!(response.error.is_none(), "{:?}", response.error);
            response.payload
        };
        let ensure =
            |client: Option<Uuid>, mutation: u128| -> Result<PersonalAck, PersonalViewError> {
                decode_service_message(&invoke(
                    client,
                    "tabs-personal-commands/v1",
                    "ensure-default",
                    encode_service_message(&personal_commands::client::EnsureDefaultRequest {
                        mutation_id: Uuid::from_u128(mutation),
                    })
                    .unwrap(),
                ))
                .unwrap()
            };
        let default_view = |client: Option<Uuid>| -> Result<PersonalView, PersonalViewError> {
            decode_service_message(&invoke(
                client,
                "tabs-personal-views/v1",
                "default-view",
                encode_service_message(&()).unwrap(),
            ))
            .unwrap()
        };

        let a = ensure(Some(Uuid::from_u128(0xC1)), 1).unwrap();
        assert_eq!(
            default_view(Some(Uuid::from_u128(0xC2))),
            Err(PersonalViewError::NotInitialized)
        );
        let b = ensure(Some(Uuid::from_u128(0xC2)), 1).unwrap();
        assert_ne!(a.view_id, b.view_id);
        let view = default_view(Some(Uuid::from_u128(0xC1))).unwrap();
        assert_eq!(
            (view.view_id, view.owner),
            (a.view_id, Uuid::from_u128(0xA1))
        );
        let get: Result<PersonalView, PersonalViewError> = decode_service_message(&invoke(
            Some(Uuid::from_u128(0xC2)),
            "tabs-personal-views/v1",
            "get-view",
            encode_service_message(&tabs_personal_views::client::GetViewRequest {
                view_id: a.view_id,
            })
            .unwrap(),
        ))
        .unwrap();
        assert_eq!(get, Err(PersonalViewError::NotFound));
        // No client, or a client without a principal: no owner, no write.
        let before = storage.lock().unwrap().clone();
        assert_eq!(ensure(None, 2), Err(PersonalViewError::NoPrincipal));
        assert_eq!(
            ensure(Some(Uuid::from_u128(0xC3)), 2),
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
