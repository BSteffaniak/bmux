//! What the attach handlers read and report of state other plugins own:
//! sessions (the sessions plugin), contexts and their bindings (contexts),
//! and each client's selection and attach stream (clients), all through
//! their typed services.
//!
//! Owner reads and reports go through the activation's host services; a
//! caller's own selection goes through the invocation's, which name it.

use bmux_clients_plugin_api::clients_selection_state_v1::Selection;
use bmux_pane_runtime_plugin_api::attach_runtime_commands::{
    AttachCommandError, ContextSelector, SessionSelector,
};
use bmux_plugin_sdk::{NativeServiceContext, PluginHostServices};
use bmux_session_models::{ClientId, SessionId};
use switchy_uuid::Uuid;

fn failed(reason: impl Into<String>) -> AttachCommandError {
    AttachCommandError::Failed {
        reason: reason.into(),
    }
}

/// The activation's host services, through which owner state is read.
pub(super) fn owners(
    host: &crate::runtime::PaneRuntimeHost,
) -> Result<PluginHostServices, AttachCommandError> {
    host.owners()
        .cloned()
        .ok_or_else(|| failed("pane runtime has no host services to reach session state"))
}

/// The session `selector` names, if the sessions plugin has it.
pub(super) async fn resolve_session(
    owners: &PluginHostServices,
    selector: &SessionSelector,
) -> Result<Option<SessionId>, AttachCommandError> {
    use bmux_sessions_plugin_api::sessions_state;
    let found = sessions_state::v1::Client::remote(owners.clone())
        .get_session(sessions_state::SessionSelector {
            id: selector.id,
            name: if selector.id.is_some() {
                None
            } else {
                selector.name.clone()
            },
        })
        .await
        .map_err(|error| failed(format!("session lookup failed: {error}")))?;
    match found {
        Ok(session) => Ok(Some(SessionId(session.id))),
        Err(sessions_state::SessionQueryError::NotFound) => Ok(None),
        Err(sessions_state::SessionQueryError::InvalidSelector { reason }) => {
            Err(failed(format!("invalid session selector: {reason}")))
        }
    }
}

/// Whether the sessions plugin has `session`.
pub(super) async fn session_exists(
    owners: &PluginHostServices,
    session: SessionId,
) -> Result<bool, AttachCommandError> {
    resolve_session(
        owners,
        &SessionSelector {
            id: Some(session.0),
            name: None,
        },
    )
    .await
    .map(|found| found.is_some())
}

/// The context `selector` names.
pub(super) async fn resolve_context(
    owners: &PluginHostServices,
    selector: &ContextSelector,
) -> Result<Uuid, AttachCommandError> {
    use bmux_contexts_plugin_api::contexts_state;
    if selector.id.is_none() && selector.name.is_none() {
        return Err(failed("attach-context requires a context selector"));
    }
    contexts_state::v1::Client::remote(owners.clone())
        .get_context(contexts_state::ContextSelector {
            id: selector.id,
            name: if selector.id.is_some() {
                None
            } else {
                selector.name.clone()
            },
        })
        .await
        .map_err(|error| failed(format!("context lookup failed: {error}")))?
        .map(|context| context.id)
        .map_err(|_| AttachCommandError::ContextNotFound)
}

async fn bindings(
    owners: &PluginHostServices,
) -> Result<
    Vec<bmux_contexts_plugin_api::contexts_bindings_v1::ContextSessionBinding>,
    AttachCommandError,
> {
    bmux_contexts_plugin_api::contexts_bindings_v1::v1::Client::remote(owners.clone())
        .list_session_bindings()
        .await
        .map_err(|error| failed(format!("context bindings unavailable: {error}")))
}

/// The context bound to `session`, if any.
pub(super) async fn context_for_session(
    owners: &PluginHostServices,
    session: SessionId,
) -> Result<Option<Uuid>, AttachCommandError> {
    Ok(bindings(owners)
        .await?
        .into_iter()
        .find(|binding| binding.session_id == session.0)
        .map(|binding| binding.context_id))
}

/// The session `context` runs, if it runs one.
pub(super) async fn session_for_context(
    owners: &PluginHostServices,
    context: Uuid,
) -> Result<Option<SessionId>, AttachCommandError> {
    Ok(bindings(owners)
        .await?
        .into_iter()
        .find(|binding| binding.context_id == context)
        .map(|binding| SessionId(binding.session_id)))
}

/// The context `client` shows: the one it selected, else the most recent.
pub(super) async fn current_context(
    owners: &PluginHostServices,
    client: ClientId,
) -> Result<Option<Uuid>, AttachCommandError> {
    bmux_contexts_plugin_api::contexts_bindings_v1::v1::Client::remote(owners.clone())
        .selected_for_client(client.0)
        .await
        .map_err(|error| failed(format!("client context unavailable: {error}")))
}

/// Whether `client` was left with no input target on purpose. Without a
/// contexts plugin no selection is ever cleared.
pub(super) async fn selection_cleared(
    owners: &PluginHostServices,
    client: ClientId,
) -> Result<bool, AttachCommandError> {
    use bmux_contexts_plugin_api::contexts_selection_state_v1 as selection_state;
    use bmux_plugin_sdk::TypedServiceEndpoint as _;
    use bmux_plugin_sdk::typed_dispatch::{SelectedServiceAvailability, ServiceAvailabilityKey};
    match selection_state::v1::Client::remote(owners.clone())
        .selection_cleared(client.0)
        .await
    {
        Ok(cleared) => Ok(cleared),
        Err(error) => {
            let descriptor =
                selection_state::client::SelectionClearedEndpoint::service_descriptor();
            let availability = owners
                .selected_service_availability(ServiceAvailabilityKey {
                    capability: descriptor.capability.to_string(),
                    kind: descriptor.kind,
                    interface_id: descriptor.interface_id.to_string(),
                })
                .await;
            match availability {
                Ok(SelectedServiceAvailability::Absent) => Ok(false),
                _ => Err(failed(format!("client input target unavailable: {error}"))),
            }
        }
    }
}

/// The invocation's host services, which name its caller.
pub(super) fn invocation_port(
    ctx: &NativeServiceContext,
) -> Result<&PluginHostServices, AttachCommandError> {
    ctx.host_service_port
        .as_ref()
        .ok_or_else(|| failed("attach command needs the invocation's host services"))
}

/// The caller's selection.
pub(super) async fn caller_selection(
    ctx: &NativeServiceContext,
) -> Result<Selection, AttachCommandError> {
    bmux_clients_plugin_api::clients_selection_state_v1::v1::Client::remote(
        invocation_port(ctx)?.clone(),
    )
    .current()
    .await
    .map_err(|error| failed(error.to_string()))?
    .map_err(|error| failed(format!("selection unavailable: {error:?}")))
}

/// Clear the caller's selected target; returns once it is applied.
pub(super) async fn clear_caller_selection(
    ctx: &NativeServiceContext,
) -> Result<(), AttachCommandError> {
    use bmux_clients_plugin_api::clients_selection_state_v1::SelectionError;
    match bmux_clients_plugin_api::clients_selection_clear_v1::v1::Client::remote(
        invocation_port(ctx)?.clone(),
    )
    .clear()
    .await
    .map_err(|error| failed(error.to_string()))?
    {
        // A client the clients plugin does not know has nothing to clear.
        Ok(_) | Err(SelectionError::NoCurrentClient) => Ok(()),
        Err(error) => Err(failed(format!("clearing the selection failed: {error:?}"))),
    }
}

/// Tell the clients plugin which session `client`'s attach stream shows.
pub(super) async fn report_attached_stream(
    owners: &PluginHostServices,
    client: ClientId,
    session: Option<SessionId>,
) -> Result<(), AttachCommandError> {
    bmux_clients_plugin_api::clients_attachment_commands_v1::v1::Client::remote(owners.clone())
        .set_attached_stream(client.0, session.map(|session| session.0))
        .await
        .map_err(|error| failed(format!("reporting the attach stream failed: {error}")))
}
