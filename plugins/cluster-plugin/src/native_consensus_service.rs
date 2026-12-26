//! Control reads and mutations served straight by this node's consensus
//! runtime, and the member-signed peer reads and mutations forwarded to it.
use super::*;
use bmux_cluster_plugin_api::cluster_types::{
    ControlCommand, ControlCommandError, ControlCommandRequest, ControlResponse,
    ControlServiceError, ControlStateView, MemberStatus, RaftRpcRequest, WorkerLeaseGrant,
    WorkerLeaseRequest,
};

/// `cluster-peer-read` `read_linearizable`: a member's signed read, answered
/// by this node.
pub async fn peer_read(
    context: &impl crate::ClusterRuntimeOps,
    nodes: &consensus_network::ConsensusNodeRegistry,
    request: RaftRpcRequest,
) -> Result<Result<ControlStateView, ControlServiceError>, ServiceResponse> {
    let node = (|| {
        let identity = load_node_identity(context)?
            .ok_or_else(|| "cluster identity unavailable".to_string())?;
        let (_, query) = consensus_network::authenticate_request(
            context,
            consensus_network::PEER_READ_OPERATION,
            *identity.node_id(),
            request,
        )?;
        // Query meaning is signed; no payload extensions or stale-read downgrade.
        bmux_plugin_sdk::decode_service_message::<()>(&query).map_err(|error| error.to_string())?;
        active_node(context, nodes)
    })()
    .map_err(|reason| ServiceResponse::error("peer_read_denied", reason))?;
    Ok(node.read_linearizable_view().await)
}

/// `cluster-peer-observe` `observe_workers`: what this node, the leader, finds
/// about the workers an active member could place a pane on. The probes run as
/// `prober`, this plugin: the member's own stream may invoke no endpoint here.
pub async fn peer_observation<C>(
    context: &NativeServiceContext,
    nodes: &consensus_network::ConsensusNodeRegistry,
    prober: Arc<C>,
    request: RaftRpcRequest,
) -> Result<Result<Vec<MemberStatus>, ControlServiceError>, ServiceResponse>
where
    C: bmux_plugin::ServiceCaller + ClusterRuntimeOps + Send + Sync + 'static,
{
    let (node, requested) = (|| {
        let identity = load_node_identity(context)?
            .ok_or_else(|| "cluster identity unavailable".to_string())?;
        let (_, payload) = consensus_network::authenticate_request(
            context,
            consensus_network::PEER_OBSERVE_OPERATION,
            *identity.node_id(),
            request,
        )?;
        let requested = bmux_plugin_sdk::decode_service_message::<Option<String>>(&payload)
            .map_err(|error| error.to_string())?;
        Ok((active_node(context, nodes)?, requested))
    })()
    .map_err(|reason: String| ServiceResponse::error("peer_observation_denied", reason))?;
    Ok(match node.read_linearizable_view().await {
        Ok(view) => workspace_service::observe_workers(&prober, &view, requested.as_deref())
            .await
            .map_err(|reason| ControlServiceError::Internal { reason }),
        Err(error) => Err(error),
    })
}

/// `cluster-peer-mutate` `mutate`: a control mutation an active member
/// forwarded to this node, the leader.
pub async fn peer_mutation(
    context: &NativeServiceContext,
    nodes: &consensus_network::ConsensusNodeRegistry,
    request: RaftRpcRequest,
) -> Result<Result<ControlResponse, ControlServiceError>, ServiceResponse> {
    let command = (|| {
        let identity = load_node_identity(context)?
            .ok_or_else(|| "cluster identity unavailable".to_string())?;
        let (_, payload) = consensus_network::authenticate_request(
            context,
            consensus_network::PEER_MUTATE_OPERATION,
            *identity.node_id(),
            request,
        )?;
        bmux_plugin_sdk::decode_service_message::<ControlCommand>(&payload)
            .map_err(|error| error.to_string())
    })()
    .map_err(|reason| ServiceResponse::error("peer_mutation_denied", reason))?;
    if matches!(
        command.request,
        ControlCommandRequest::UpsertMember { .. } | ControlCommandRequest::SetMemberState { .. }
    ) {
        return Ok(Err(ControlServiceError::Rejected {
            error: ControlCommandError::InvalidTransition {
                reason: "membership metadata requires an authenticated lifecycle transition".into(),
            },
        }));
    }
    Ok(match active_node(context, nodes) {
        Ok(node) => node.mutate(command).await,
        Err(reason) => Err(ControlServiceError::RuntimeUnavailable { reason }),
    })
}

/// `cluster-peer-lease` `issue`: an interactive worker lease an active member asks this node,
/// the leader, for.
pub async fn peer_lease(
    caller: &impl crate::ClusterRuntimeOps,
    nodes: &consensus_network::ConsensusNodeRegistry,
    request: RaftRpcRequest,
) -> Result<Result<WorkerLeaseGrant, ControlServiceError>, ServiceResponse> {
    let (identity, requester, lease, node) = (|| {
        let identity = load_node_identity(caller)?
            .ok_or_else(|| "cluster identity unavailable".to_string())?;
        let (requester, payload) = consensus_network::authenticate_request(
            caller,
            consensus_network::PEER_LEASE_OPERATION,
            *identity.node_id(),
            request,
        )?;
        let lease = bmux_plugin_sdk::decode_service_message::<WorkerLeaseRequest>(&payload)
            .map_err(|error| error.to_string())?;
        let node = nodes.get(*identity.node_id())?;
        Ok((identity, requester, lease, node))
    })()
    .map_err(|reason: String| ServiceResponse::error("peer_lease_denied", reason))?;
    Ok(node
        .issue_worker_lease(&identity, &requester.to_string(), &lease)
        .await)
}

fn active_node(
    context: &impl crate::ClusterRuntimeOps,
    nodes: &consensus_network::ConsensusNodeRegistry,
) -> Result<consensus_runtime::ConsensusNode, String> {
    let identity = load_or_create_node_identity(context)?;
    nodes.clone().get(*identity.node_id())
}

/// `cluster-control-command/v1` `mutate`, applied by this node's runtime.
pub async fn control_mutation(
    context: &NativeServiceContext,
    nodes: &consensus_network::ConsensusNodeRegistry,
    request: ControlCommand,
) -> Result<Result<ControlResponse, ControlServiceError>, ServiceResponse> {
    Ok(match active_node(context, nodes) {
        Ok(node) => node.mutate(request).await,
        Err(reason) => Err(ControlServiceError::RuntimeUnavailable { reason }),
    })
}

/// `cluster-control-state/v1` reads, linearizable or stale.
pub async fn control_read(
    context: &NativeServiceContext,
    linearizable: bool,
    nodes: &consensus_network::ConsensusNodeRegistry,
) -> Result<Result<ControlStateView, ControlServiceError>, ServiceResponse> {
    use bmux_cluster_plugin_api::cluster_control_state::ClusterControlStateService;
    let identity = match load_or_create_node_identity(context) {
        Ok(identity) => identity,
        Err(reason) => return Ok(Err(ControlServiceError::RuntimeUnavailable { reason })),
    };
    let handle = consensus_network::ControlServiceHandle::new(
        Arc::new(context.clone()),
        *identity.node_id(),
        nodes.clone(),
    );
    Ok(if linearizable {
        handle.read_linearizable().await
    } else {
        handle.read_stale().await
    })
}
