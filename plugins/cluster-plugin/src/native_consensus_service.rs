use super::*;

pub fn invoke_native_consensus_service(
    context: &NativeServiceContext,
    nodes: &consensus_network::ConsensusNodeRegistry,
) -> Option<ServiceResponse> {
    let response = match (
        context.request.service.interface_id.as_str(),
        context.request.operation.as_str(),
    ) {
        ("cluster-peer-read/v1", "read_linearizable") => invoke_peer_read(context, nodes),
        ("cluster-peer-mutate/v1", "mutate") => invoke_peer_mutation(context, nodes),
        ("cluster-control-command/v1", "mutate") => invoke_control_mutation(context, nodes),
        ("cluster-control-state/v1", "read_linearizable") => {
            invoke_control_read(context, true, nodes)
        }
        ("cluster-control-state/v1", "read_stale") => invoke_control_read(context, false, nodes),
        _ => return None,
    };
    Some(response)
}

fn invoke_peer_read(
    context: &NativeServiceContext,
    nodes: &consensus_network::ConsensusNodeRegistry,
) -> ServiceResponse {
    let result: Result<_, String> = (|| {
        let request: bmux_cluster_plugin_api::cluster_peer_read::client::ReadLinearizableRequest =
            bmux_plugin_sdk::decode_service_message(&context.request.payload)
                .map_err(|error| error.to_string())?;
        let identity = load_node_identity(context)?
            .ok_or_else(|| "cluster identity unavailable".to_string())?;
        let (_, query) = consensus_network::authenticate_request(
            context,
            consensus_network::PEER_READ_OPERATION,
            *identity.node_id(),
            request.request,
        )?;
        // Query meaning is signed; no payload extensions or stale-read downgrade.
        bmux_plugin_sdk::decode_service_message::<()>(&query).map_err(|error| error.to_string())?;
        let node = active_node(context, nodes)?;
        let runtime = tokio::runtime::Handle::try_current().map_err(|error| error.to_string())?;
        Ok(tokio::task::block_in_place(|| {
            runtime.block_on(node.read_linearizable_view())
        }))
    })();
    match result {
        Ok(result) => typed_result(&result),
        Err(reason) => ServiceResponse::error("peer_read_denied", reason),
    }
}

/// A control mutation an active member forwarded to this node, the leader.
fn invoke_peer_mutation(
    context: &NativeServiceContext,
    nodes: &consensus_network::ConsensusNodeRegistry,
) -> ServiceResponse {
    use bmux_cluster_plugin_api::cluster_types::{
        ControlCommand, ControlCommandError, ControlCommandRequest, ControlServiceError,
    };
    let command: Result<ControlCommand, String> = (|| {
        let request: bmux_cluster_plugin_api::cluster_peer_mutate::client::MutateRequest =
            bmux_plugin_sdk::decode_service_message(&context.request.payload)
                .map_err(|error| error.to_string())?;
        let identity = load_node_identity(context)?
            .ok_or_else(|| "cluster identity unavailable".to_string())?;
        let (_, payload) = consensus_network::authenticate_request(
            context,
            consensus_network::PEER_MUTATE_OPERATION,
            *identity.node_id(),
            request.request,
        )?;
        bmux_plugin_sdk::decode_service_message::<ControlCommand>(&payload)
            .map_err(|error| error.to_string())
    })();
    let command = match command {
        Ok(command) => command,
        Err(reason) => return ServiceResponse::error("peer_mutation_denied", reason),
    };
    let result = if matches!(
        command.request,
        ControlCommandRequest::UpsertMember { .. } | ControlCommandRequest::SetMemberState { .. }
    ) {
        Err(ControlServiceError::Rejected {
            error: ControlCommandError::InvalidTransition {
                reason: "membership metadata requires an authenticated lifecycle transition".into(),
            },
        })
    } else {
        active_node(context, nodes)
            .map_err(|reason| ControlServiceError::RuntimeUnavailable { reason })
            .and_then(|node| {
                let handle = tokio::runtime::Handle::try_current().map_err(|error| {
                    ControlServiceError::RuntimeUnavailable {
                        reason: error.to_string(),
                    }
                })?;
                tokio::task::block_in_place(|| handle.block_on(node.mutate(command)))
            })
    };
    typed_result(&result)
}

fn active_node(
    context: &NativeServiceContext,
    nodes: &consensus_network::ConsensusNodeRegistry,
) -> Result<consensus_runtime::ConsensusNode, String> {
    let identity = load_or_create_node_identity(context)?;
    nodes.clone().get(*identity.node_id())
}

fn invoke_control_mutation(
    context: &NativeServiceContext,
    nodes: &consensus_network::ConsensusNodeRegistry,
) -> ServiceResponse {
    let request = match bmux_plugin_sdk::decode_service_message::<
        bmux_cluster_plugin_api::cluster_control_command::client::MutateRequest,
    >(&context.request.payload)
    {
        Ok(request) => request,
        Err(error) => return ServiceResponse::error("invalid_control_request", error.to_string()),
    };
    let result = active_node(context, nodes)
        .map_err(|reason| {
            bmux_cluster_plugin_api::cluster_types::ControlServiceError::RuntimeUnavailable {
                reason,
            }
        })
        .and_then(|node| {
            let handle = tokio::runtime::Handle::try_current().map_err(|error| {
                bmux_cluster_plugin_api::cluster_types::ControlServiceError::RuntimeUnavailable {
                    reason: error.to_string(),
                }
            })?;
            tokio::task::block_in_place(|| handle.block_on(node.mutate(request.request)))
        });
    typed_result(&result)
}

fn invoke_control_read(
    context: &NativeServiceContext,
    linearizable: bool,
    nodes: &consensus_network::ConsensusNodeRegistry,
) -> ServiceResponse {
    if let Err(error) = bmux_plugin_sdk::decode_service_message::<()>(&context.request.payload) {
        return ServiceResponse::error("invalid_control_request", error.to_string());
    }
    let result: Result<
        bmux_cluster_plugin_api::cluster_types::ControlStateView,
        bmux_cluster_plugin_api::cluster_types::ControlServiceError,
    > = (|| {
        let identity = load_or_create_node_identity(context).map_err(|reason| {
            bmux_cluster_plugin_api::cluster_types::ControlServiceError::RuntimeUnavailable {
                reason,
            }
        })?;
        let handle = consensus_network::ControlServiceHandle::new(
            Arc::new(context.clone()),
            *identity.node_id(),
            nodes.clone(),
        );
        let runtime = tokio::runtime::Handle::try_current().map_err(|error| {
            bmux_cluster_plugin_api::cluster_types::ControlServiceError::RuntimeUnavailable {
                reason: error.to_string(),
            }
        })?;
        tokio::task::block_in_place(|| {
            if linearizable {
                runtime.block_on(
                    bmux_cluster_plugin_api::cluster_control_state::ClusterControlStateService::read_linearizable(
                        &handle,
                    ),
                )
            } else {
                runtime.block_on(
                    bmux_cluster_plugin_api::cluster_control_state::ClusterControlStateService::read_stale(
                        &handle,
                    ),
                )
            }
        })
    })();
    typed_result(&result)
}

fn typed_result<T: Serialize, E: Serialize>(result: &Result<T, E>) -> ServiceResponse {
    match bmux_plugin_sdk::encode_service_message(&result) {
        Ok(payload) => ServiceResponse::ok(payload),
        Err(error) => ServiceResponse::error("consensus_service_failed", error.to_string()),
    }
}
