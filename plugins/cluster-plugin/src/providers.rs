//! The generated providers of every cluster interface.
//!
//! Each method admits its invocation first ([`ClusterPlugin::admitted`]: the
//! origin checks the cluster keeps for remote peers), then serves it as the
//! invocation it came from ([`serving`]), awaiting every host call and
//! consensus wait.
#![allow(clippy::wildcard_imports)] // Private domain modules share crate-private models.

use super::*;
use bmux_plugin_sdk::author::Call;

/// The typed handles an activation built: the control, attach, worker and
/// consensus services the generated providers below answer with.
pub struct Handles {
    pub capability_publication: Arc<dyn bmux_cluster_plugin_api::cluster_capability_publication::ClusterCapabilityPublicationService>,
    pub protocol_refresh: Arc<dyn bmux_cluster_plugin_api::cluster_protocol_refresh::ClusterProtocolRefreshService>,
    pub principal_bootstrap: Arc<dyn bmux_cluster_plugin_api::cluster_principal_bootstrap::ClusterPrincipalBootstrapService>,
    pub bounded_control_command: Arc<dyn bmux_cluster_plugin_api::cluster_bounded_control_command::ClusterBoundedControlCommandService>,
    pub control_command_v2: Arc<dyn bmux_cluster_plugin_api::cluster_control_command_v2::ClusterControlCommandService>,
    pub control_state_v2: Arc<dyn bmux_cluster_plugin_api::cluster_control_state_v2::ClusterControlStateService>,
    pub attach_command: Arc<dyn bmux_cluster_plugin_api::cluster_attach_command::ClusterAttachCommandService>,
    pub attach_state: Arc<dyn bmux_cluster_plugin_api::cluster_attach_state::ClusterAttachStateService>,
    pub worker_command: Arc<dyn bmux_cluster_plugin_api::cluster_worker_command::ClusterWorkerCommandService>,
    pub worker_state: Arc<dyn bmux_cluster_plugin_api::cluster_worker_state::ClusterWorkerStateService>,
    pub consensus_rpc_v1: Arc<dyn bmux_cluster_plugin_api::cluster_consensus_rpc_v1::ClusterConsensusRpcService>,
    pub consensus_rpc_v2: Arc<dyn bmux_cluster_plugin_api::cluster_consensus_rpc_v2::ClusterConsensusRpcService>,
    pub consensus_transfer: Arc<dyn bmux_cluster_plugin_api::cluster_consensus_transfer::ClusterConsensusTransferService>,
    pub consensus_snapshot: Arc<dyn bmux_cluster_plugin_api::cluster_consensus_snapshot::ClusterConsensusSnapshotService>,
}

/// The invocation's context, once its origin is admitted
/// ([`admission::authorize`]) and its durable storage authority is valid.
///
/// # Errors
/// The call carries no host invocation, or its origin is refused.
pub fn admitted(cx: &Call) -> author::Result<&NativeServiceContext> {
    let ctx = cx.service_context().ok_or_else(|| {
        author::Error::unavailable("cluster services are served only to host invocations")
    })?;
    admission::authorize(ctx).map_err(refused)?;
    durable_storage::configure(&ctx.connection.data_dir).map_err(|error| {
        refused(ServiceResponse::error(
            "storage_authority_unavailable",
            error,
        ))
    })?;
    Ok(ctx)
}

impl ClusterPlugin {
    /// The typed handles of the current activation.
    ///
    /// # Errors
    /// No backend activation built them.
    fn handles(&self) -> author::Result<Arc<Handles>> {
        self.handles
            .read()
            .ok()
            .and_then(|handles| handles.clone())
            .ok_or_else(|| author::Error::unavailable(NO_ACTIVATION))
    }
}

/// Run `route` as the invocation `ctx` describes: the worker's pane-runtime
/// calls made meanwhile carry that invocation's authority.
pub async fn serving<T>(
    ctx: &NativeServiceContext,
    route: impl std::future::Future<Output = Result<T, ServiceResponse>> + Send,
) -> author::Result<T> {
    let caller = Arc::new(bmux_plugin::TypedServiceCaller::from_service_context(ctx));
    Box::pin(worker_pane_runtime::serving_invocation(caller, route))
        .await
        .map_err(refused)
}

/// A route's refusal as the provider's failure, keeping its code.
pub fn refused(response: ServiceResponse) -> author::Error {
    match response.error {
        Some(error) => author::Error::failed(format!("{}: {}", error.code, error.message)),
        None => author::Error::failed("cluster route refused without a reason"),
    }
}

impl bmux_cluster_plugin_api::cluster_query::v1::ClusterQuery for ClusterPlugin {
    async fn identity(
        &self,
        cx: &Call,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterIdentity> {
        let ctx = admitted(cx)?;
        serving(ctx, async {
            current_node_identity(ctx)
                .map_err(|error| ServiceResponse::error("identity_failed", error))
        })
        .await
    }

    async fn list_clusters(
        &self,
        cx: &Call,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterListResult> {
        let ctx = admitted(cx)?;
        serving(ctx, async {
            let clusters =
                load_cluster_definitions(&ctx.connection.config_dir, ctx.settings.clone())
                    .map_err(|error| ServiceResponse::error("list_clusters_failed", error))?;
            Ok(ClusterQueryListClustersResponse { clusters })
        })
        .await
    }

    async fn status(
        &self,
        cx: &Call,
        selector: Option<String>,
        doctor: Option<bool>,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterStatusResult> {
        let ctx = admitted(cx)?;
        let req = ClusterQueryStatusRequest { selector, doctor };
        serving(ctx, async {
            let inventory = load_cluster_inventory_for_context(
                ctx,
                &ctx.connection.config_dir,
                ctx.settings.clone(),
            )
            .await
            .map_err(|error| ServiceResponse::error("status_failed", error))?;
            let probe = if req.doctor.unwrap_or(false) {
                HealthProbe::Doctor
            } else {
                HealthProbe::Test
            };
            let statuses =
                collect_statuses_for_selector(ctx, &inventory, req.selector.as_deref(), probe)
                    .await
                    .map_err(|error| ServiceResponse::error("status_failed", error))?;
            Ok(ClusterQueryStatusResponse { statuses })
        })
        .await
    }

    async fn members(
        &self,
        cx: &Call,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterMemberList> {
        let ctx = admitted(cx)?;
        let nodes = &self.nodes;
        serving(ctx, async {
            authoritative_members(ctx, nodes)
                .await
                .map_err(|error| ServiceResponse::error("members_failed", error))
        })
        .await
    }

    async fn membership_status(
        &self,
        cx: &Call,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::MembershipStatus> {
        let ctx = admitted(cx)?;
        let nodes = &self.nodes;
        serving(ctx, async {
            let membership = authoritative_members(ctx, nodes)
                .await
                .map_err(|error| ServiceResponse::error("membership_status_failed", error))?;
            membership_status_for_members(ctx, &membership.members)
                .map_err(|error| ServiceResponse::error("membership_status_failed", error))
        })
        .await
    }

    async fn enrollments(
        &self,
        cx: &Call,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::EnrollmentList> {
        let ctx = admitted(cx)?;
        serving(ctx, async {
            list_enrollments(ctx)
                .map_err(|error| ServiceResponse::error("enrollments_failed", error))
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_command::v1::ClusterCommand for ClusterPlugin {
    async fn init(
        &self,
        cx: &Call,
        endpoint: Option<String>,
        name: Option<String>,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterIdentity> {
        let ctx = admitted(cx)?;
        let req: bmux_cluster_plugin_api::cluster_command::client::InitRequest =
            bmux_cluster_plugin_api::cluster_command::client::InitRequest { endpoint, name };
        let nodes = &self.nodes;
        let bootstrap = &self.bootstrap;
        let preflight = &self.preflight;
        let trust = &self.trust;
        let activation_caller = self.activation_caller().ok();
        let activation_caller = activation_caller.as_ref();
        serving(ctx, async {
            // Without a connections host (for example a server that never
            // hosts) the member record has no transport; members then need
            // saved hosts for it by hand.
            let transport = match member_trust::local_transport(ctx).await {
                Ok((transport, _)) => Some(transport),
                Err(error) => {
                    switchy_log::debug!(%error, "cluster init without a transport identity");
                    None
                }
            };
            let identity = initialize_cluster(ctx, req.name.as_deref(), transport)
                .map_err(|error| ServiceResponse::error("cluster_init_failed", error))?;
            let endpoint = req
                .endpoint
                .or(configured_consensus_endpoint(ctx.settings.as_ref())
                    .map_err(|error| ServiceResponse::error("cluster_init_failed", error))?);
            if let Some(endpoint) = endpoint {
                configure_local_consensus_endpoint(ctx, Some(&endpoint))
                    .map_err(|error| ServiceResponse::error("cluster_init_failed", error))?;
                // This node reaches itself by its endpoint, over the local socket.
                let local = local_members(ctx)
                    .map_err(|error| ServiceResponse::error("cluster_init_failed", error))?;
                reconcile_member_trust_now(
                    trust,
                    activation_caller,
                    &identity.node_id,
                    &local.members,
                )
                .await;
                // The node outlives this request: it holds activation services.
                let caller = activation_caller
                    .cloned()
                    .ok_or_else(|| ServiceResponse::error("cluster_init_failed", NO_ACTIVATION))?;
                let state_dir = PathBuf::from(&ctx.connection.state_dir);
                Box::pin(ensure_persistent_consensus_runtime(
                    caller,
                    state_dir,
                    nodes.clone(),
                    Arc::clone(bootstrap),
                    preflight.clone(),
                    trust.clone(),
                ))
                .await
                .map_err(|error| ServiceResponse::error("cluster_init_failed", error))?;
            }
            Ok(identity)
        })
        .await
    }

    async fn enrollment_token_create(
        &self,
        cx: &Call,
        request_id: String,
        endpoint: String,
        ttl_ms: Option<u64>,
        capabilities: Option<bmux_cluster_plugin_api::cluster_types::ClusterNodeCapabilities>,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::EnrollmentTokenResult> {
        let ctx = admitted(cx)?;
        let req: ClusterCommandEnrollmentTokenCreateRequest =
            ClusterCommandEnrollmentTokenCreateRequest {
                request_id,
                endpoint,
                ttl_ms,
                capabilities,
            };
        serving(ctx, async {
            create_enrollment_token(
                ctx,
                &req.request_id,
                &req.endpoint,
                req.ttl_ms,
                req.capabilities,
            )
            .map_err(|error| ServiceResponse::error("enrollment_token_create_failed", error))
        })
        .await
    }

    async fn enrollment_revoke(
        &self,
        cx: &Call,
        enrollment_id: String,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::EnrollmentRevocationResult> {
        let ctx = admitted(cx)?;
        let req: ClusterCommandEnrollmentRevokeRequest =
            ClusterCommandEnrollmentRevokeRequest { enrollment_id };
        serving(ctx, async {
            revoke_enrollment(ctx, &req.enrollment_id)
                .map_err(|error| ServiceResponse::error("enrollment_revoke_failed", error))
        })
        .await
    }

    async fn credential_rotate_prepare(
        &self,
        cx: &Call,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::CredentialRotationRequest> {
        let ctx = admitted(cx)?;
        serving(ctx, async {
            prepare_credential_rotation(ctx)
                .map_err(|error| ServiceResponse::error("credential_rotate_prepare_failed", error))
        })
        .await
    }

    async fn credential_rotate_accept(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_types::CredentialRotationRequest,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::MemberCredentialResult> {
        let ctx = admitted(cx)?;
        let req: ClusterCommandCredentialRotateAcceptRequest =
            ClusterCommandCredentialRotateAcceptRequest { request };
        let nodes = &self.nodes;
        serving(ctx, async {
            let result = accept_credential_rotation(ctx, &req.request).map_err(|error| {
                ServiceResponse::error("credential_rotate_accept_failed", error)
            })?;
            if let Ok(node) = nodes.clone().get(
                *load_or_create_node_identity(ctx)
                    .map_err(|error| {
                        ServiceResponse::error("credential_rotate_accept_failed", error)
                    })?
                    .node_id(),
            ) {
                let principal_id = result.member.node_id.clone();
                consensus_membership::publish_members(node, &principal_id, [result.member.clone()])
                    .await
                    .map_err(|error| {
                        ServiceResponse::error("credential_rotate_accept_failed", error)
                    })?;
            }
            Ok(result)
        })
        .await
    }

    async fn credential_rotate_commit(
        &self,
        cx: &Call,
        member: bmux_cluster_plugin_api::cluster_types::ClusterMember,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::MemberCredentialResult> {
        let ctx = admitted(cx)?;
        let req: ClusterCommandCredentialRotateCommitRequest =
            ClusterCommandCredentialRotateCommitRequest { member };
        serving(ctx, async {
            commit_credential_rotation(ctx, &req.member)
                .map_err(|error| ServiceResponse::error("credential_rotate_commit_failed", error))
        })
        .await
    }

    async fn member_revoke(
        &self,
        cx: &Call,
        node_id: String,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::MemberCredentialResult> {
        let ctx = admitted(cx)?;
        let req = ClusterCommandMemberRevokeRequest { node_id };
        let nodes = &self.nodes;
        let trust = &self.trust;
        let activation_caller = self.activation_caller().ok();
        let activation_caller = activation_caller.as_ref();
        serving(ctx, async {
            // Without this node's consensus the revocation would stay on this
            // machine while every other member kept trusting the revoked one:
            // refuse before changing anything.
            nodes
                .clone()
                .get(
                    *load_or_create_node_identity(ctx)
                        .map_err(|error| ServiceResponse::error("member_revoke_failed", error))?
                        .node_id(),
                )
                .map_err(|_| {
                    ServiceResponse::error(
                        "member_revoke_failed",
                        "cluster consensus is not running on this machine, so the revocation would not reach the other members; start bmux here (its server runs consensus) and run the revoke again",
                    )
                })?;
            revoke_member(ctx, &req.node_id, nodes, trust, activation_caller)
                .await
                .map_err(|error| ServiceResponse::error("member_revoke_failed", error))
        })
        .await
    }

    async fn consensus_reconcile(
        &self,
        cx: &Call,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterMemberList> {
        let ctx = admitted(cx)?;
        let nodes = &self.nodes;
        serving(ctx, async {
            let identity = load_or_create_node_identity(ctx)
                .map_err(|error| ServiceResponse::error("consensus_reconcile_failed", error))?;
            let node_id = *identity.node_id();
            let nodes = nodes.clone();
            let membership = authoritative_members(ctx, &nodes)
                .await
                .map_err(|error| ServiceResponse::error("consensus_reconcile_failed", error))?;
            consensus_membership::reconcile_members(membership.members.clone(), node_id, &nodes)
                .await
                .map_err(|error| ServiceResponse::error("consensus_reconcile_failed", error))?;
            let node = nodes
                .get(node_id)
                .map_err(|error| ServiceResponse::error("consensus_reconcile_failed", error))?;
            consensus_membership::publish_members(
                node,
                &identity.node_id().to_string(),
                membership.members,
            )
            .await
            .map_err(|error| ServiceResponse::error("consensus_reconcile_failed", error))?;
            authoritative_members(ctx, &nodes)
                .await
                .map_err(|error| ServiceResponse::error("consensus_reconcile_failed", error))
        })
        .await
    }

    async fn consensus_reconcile_members(
        &self,
        cx: &Call,
        members: Vec<bmux_cluster_plugin_api::cluster_types::ClusterMember>,
        authorization: bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAuthorization,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterMemberList> {
        let ctx = admitted(cx)?;
        let req =
            bmux_cluster_plugin_api::cluster_command::client::ConsensusReconcileMembersRequest {
                members,
                authorization,
            };
        let nodes = &self.nodes;
        let trust = &self.trust;
        let activation_caller = self.activation_caller().ok();
        let activation_caller = activation_caller.as_ref();
        serving(ctx, async {
            // A peer asks over its remote stream.
            reconcile_consensus_members(ctx, &req, nodes, trust, activation_caller)
                .await
                .map_err(|failure| {
                    ServiceResponse::error(
                        failure.service_error("consensus_reconcile_failed"),
                        failure.to_string(),
                    )
                })
        })
        .await
    }

    async fn consensus_remove_voter(
        &self,
        cx: &Call,
        authorization: bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAuthorization,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterMemberList> {
        let ctx = admitted(cx)?;
        let req: bmux_cluster_plugin_api::cluster_command::client::ConsensusRemoveVoterRequest =
            bmux_cluster_plugin_api::cluster_command::client::ConsensusRemoveVoterRequest {
                authorization,
            };
        let nodes = &self.nodes;
        let trust = &self.trust;
        let activation_caller = self.activation_caller().ok();
        let activation_caller = activation_caller.as_ref();
        serving(ctx, async {
            remove_consensus_voter(ctx, &req, nodes, trust, activation_caller)
                .await
                .map_err(|failure| {
                    ServiceResponse::error(
                        failure.service_error("consensus_remove_voter_failed"),
                        failure.to_string(),
                    )
                })
        })
        .await
    }

    async fn join(
        &self,
        cx: &Call,
        token: String,
        issuer: String,
        enrollment_result: bmux_cluster_plugin_api::cluster_types::ClusterJoinResult,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterJoinResult> {
        let ctx = admitted(cx)?;
        let req = ClusterCommandJoinRequest {
            token,
            issuer,
            enrollment_result,
        };
        let nodes = &self.nodes;
        let bootstrap = &self.bootstrap;
        let preflight = &self.preflight;
        let trust = &self.trust;
        let activation_caller = self.activation_caller().ok();
        let activation_caller = activation_caller.as_ref();
        serving(ctx, async {
            let result = adopt_join_result(ctx, &req)
                .map_err(|error| ServiceResponse::error("join_failed", error))?;
            // Reach every member (and be reachable) before consensus starts.
            reconcile_member_trust_now(
                trust,
                activation_caller,
                &result.member.node_id,
                &result.members,
            )
            .await;
            if result.member.capabilities.consensus_role == ClusterConsensusRole::Voter {
                // The node outlives this request: it holds activation services.
                let caller = activation_caller
                    .cloned()
                    .ok_or_else(|| ServiceResponse::error("join_failed", NO_ACTIVATION))?;
                let state_dir = PathBuf::from(&ctx.connection.state_dir);
                Box::pin(ensure_persistent_consensus_runtime(
                    caller,
                    state_dir,
                    nodes.clone(),
                    Arc::clone(bootstrap),
                    preflight.clone(),
                    trust.clone(),
                ))
                .await
                .map_err(|error| ServiceResponse::error("join_failed", error))?;
            }
            Ok(result)
        })
        .await
    }

    async fn redeem_enrollment(
        &self,
        cx: &Call,
        token: String,
        node_id: String,
        public_key: String,
        endpoint: Option<String>,
        transport: Option<bmux_cluster_plugin_api::cluster_types::MemberTransport>,
        protocol: bmux_cluster_plugin_api::cluster_types::ClusterProtocolOffer,
        possession_signature: Vec<u8>,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterJoinResult> {
        let ctx = admitted(cx)?;
        let req = ClusterCommandRedeemEnrollmentRequest {
            token,
            node_id,
            public_key,
            endpoint,
            transport,
            protocol,
            possession_signature,
        };
        let nodes = &self.nodes;
        let trust = &self.trust;
        let activation_caller = self.activation_caller().ok();
        let activation_caller = activation_caller.as_ref();
        serving(ctx, async {
            let failed = |error| ServiceResponse::error("redeem_enrollment_failed", error);
            let committed = crate::members_for_joiner(ctx, &req, nodes, activation_caller)
                .await
                .map_err(failed)?;
            let mut result = redeem_enrollment(ctx, &req).map_err(failed)?;
            if let Ok(node) = nodes.clone().get(
                *load_or_create_node_identity(ctx)
                    .map_err(|error| ServiceResponse::error("redeem_enrollment_failed", error))?
                    .node_id(),
            ) && result.member.capabilities.consensus_role != ClusterConsensusRole::Voter
            {
                consensus_membership::publish_members(
                    node,
                    &result.identity.node_id,
                    result.members.clone(),
                )
                .await
                .map_err(|error| ServiceResponse::error("redeem_enrollment_failed", error))?;
            }
            if let Some(committed) = committed {
                let epoch = committed.membership_epoch.as_deref().ok_or_else(|| {
                    ServiceResponse::error(
                        "redeem_enrollment_failed",
                        "committed membership epoch unavailable",
                    )
                })?;
                let identity = load_or_create_node_identity(ctx)
                    .map_err(|error| ServiceResponse::error("redeem_enrollment_failed", error))?;
                let mut proposed = committed.members.clone();
                if let Some(existing) = proposed
                    .iter()
                    .find(|member| member.node_id == result.member.node_id)
                {
                    if existing != &result.member {
                        return Err(ServiceResponse::error(
                            "redeem_enrollment_failed",
                            "enrollment retry conflicts with committed member",
                        ));
                    }
                    // A fresh signed exact-plan acknowledgement handles a lost
                    // success response without reusing an old transition proof.
                } else {
                    proposed.push(result.member.clone());
                }
                let authorization = consensus_membership::authorize_voter_change(
                    &result.member.cluster_id,
                    bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAction::Add,
                    &result.member.node_id,
                    &identity,
                    epoch,
                    &committed.members,
                    &proposed,
                )
                .map_err(|error| ServiceResponse::error("redeem_enrollment_failed", error))?;
                consensus_membership::verify_voter_change_authorization(
                    &authorization,
                    &result.member.cluster_id,
                    epoch,
                    &committed.members,
                    &proposed,
                )
                .map_err(|error| ServiceResponse::error("redeem_enrollment_failed", error))?;
                result.members = proposed;
                result.voter_authorization = Some(authorization);
            }
            // The issuer reaches the joiner (and admits its device) before
            // the joiner asks to be promoted.
            reconcile_member_trust_now(
                trust,
                activation_caller,
                &result.identity.node_id,
                &result.members,
            )
            .await;
            Ok(result)
        })
        .await
    }

    async fn leave_prepare(
        &self,
        cx: &Call,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterLeaveRequest> {
        let ctx = admitted(cx)?;
        serving(ctx, async {
            prepare_leave(ctx)
                .map_err(|error| ServiceResponse::error("leave_prepare_failed", error))
        })
        .await
    }

    async fn leave(
        &self,
        cx: &Call,
        leave_id: String,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterLeaveResult> {
        let ctx = admitted(cx)?;
        let req: bmux_cluster_plugin_api::cluster_command::client::LeaveRequest =
            bmux_cluster_plugin_api::cluster_command::client::LeaveRequest { leave_id };
        let nodes = &self.nodes;
        let bootstrap = &self.bootstrap;
        let trust = &self.trust;
        let activation_caller = self.activation_caller().ok();
        let activation_caller = activation_caller.as_ref();
        serving(ctx, async {
            // None starts meanwhile: it would be of the cluster just left.
            let _start_guard = bootstrap.lock().await;
            let result = commit_leave(ctx, &req.leave_id)
                .map_err(|error| ServiceResponse::error("leave_failed", error))?;
            // It is no member's node any more, and this machine may join another cluster.
            let node = result
                .node_id
                .parse()
                .and_then(|node_id| nodes.remove(node_id))
                .map_err(|error| ServiceResponse::error("leave_failed", error))?;
            if let Some(node) = node
                && let Err(error) = node.shutdown().await
            {
                switchy_log::warn!(%error, "stopping the left cluster's consensus node");
            }
            if let Some(caller) = activation_caller {
                self.renew_node_identity(ctx, Arc::clone(caller))
                    .await
                    .map_err(|error| ServiceResponse::error("leave_failed", error))?;
            }
            // No cluster identity remains: release every saved host and
            // device the cluster created on this machine.
            reconcile_member_trust_now(trust, activation_caller, &result.node_id, &[]).await;
            Ok(result)
        })
        .await
    }

    async fn accept_leave(
        &self,
        cx: &Call,
        leave_id: String,
        cluster_id: String,
        node_id: String,
        signature: Vec<u8>,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterLeaveResult> {
        let ctx = admitted(cx)?;
        let req = ClusterCommandAcceptLeaveRequest {
            leave_id,
            cluster_id,
            node_id,
            signature,
        };
        let nodes = &self.nodes;
        let activation_caller = self.activation_caller().ok();
        serving(ctx, async {
            let prospective = accept_leave_prepare(ctx, &req)
                .map_err(|error| ServiceResponse::error("accept_leave_failed", error))?;
            if let Ok(node) = nodes.clone().get(
                *load_or_create_node_identity(ctx)
                    .map_err(|error| ServiceResponse::error("accept_leave_failed", error))?
                    .node_id(),
            ) {
                record_leave(&node, &req, prospective, activation_caller.as_ref())
                    .await
                    .map_err(|error| ServiceResponse::error("accept_leave_failed", error))?;
            }
            accept_leave(ctx, &req)
                .map_err(|error| ServiceResponse::error("accept_leave_failed", error))
        })
        .await
    }

    async fn up(
        &self,
        cx: &Call,
        cluster: String,
        hosts: Vec<String>,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterUpResult> {
        let ctx = admitted(cx)?;
        let req = ClusterCommandUpRequest { cluster, hosts };
        serving(ctx, async {
            let inventory = load_cluster_inventory_for_context(
                ctx,
                &ctx.connection.config_dir,
                ctx.settings.clone(),
            )
            .await
            .map_err(|error| ServiceResponse::error("up_failed", error))?;
            let result = execute_cluster_up(
                ctx,
                None,
                &inventory,
                ClusterUpArgs {
                    cluster: req.cluster,
                    hosts: req.hosts,
                    on_failure: RetryFailurePolicy::Continue,
                    retries: 0,
                },
            )
            .await
            .map_err(|error| ServiceResponse::error("up_failed", error))?;
            Ok(ClusterCommandUpResponse {
                session_id: result.session_id,
                statuses: result.statuses,
            })
        })
        .await
    }

    async fn pane_new(
        &self,
        cx: &Call,
        host: String,
        name: Option<String>,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterPaneMutationResult> {
        let ctx = admitted(cx)?;
        let req = ClusterCommandPaneNewRequest { host, name };
        serving(ctx, async {
            let result = execute_cluster_pane_new(
                ctx,
                ClusterPaneNewArgs {
                    host: req.host,
                    name: req.name,
                },
            )
            .await
            .map_err(|error| ServiceResponse::error("pane_new_failed", error))?;
            Ok(result)
        })
        .await
    }

    async fn pane_retry(
        &self,
        cx: &Call,
        pane: Option<String>,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterPaneMutationResult> {
        let ctx = admitted(cx)?;
        let req = ClusterCommandPaneRetryRequest { pane };
        serving(ctx, async {
            let pane = parse_pane_retry_ref(req.pane.unwrap_or_else(|| "active".to_string()));
            let result = execute_cluster_pane_retry(
                ctx,
                None,
                &ClusterPaneRetryArgs {
                    pane,
                    on_failure: RetryFailurePolicy::Abort,
                    retries: 0,
                },
            )
            .await
            .map_err(|error| ServiceResponse::error("pane_retry_failed", error))?;
            Ok(result)
        })
        .await
    }

    async fn pane_move(
        &self,
        cx: &Call,
        pane: Option<String>,
        host: String,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterPaneMutationResult> {
        let ctx = admitted(cx)?;
        let req = ClusterCommandPaneMoveRequest { pane, host };
        serving(ctx, async {
            let pane = parse_pane_retry_ref(req.pane.unwrap_or_else(|| "active".to_string()));
            let result = execute_cluster_pane_move(
                ctx,
                ClusterPaneMoveArgs {
                    pane,
                    host: req.host,
                },
            )
            .await
            .map_err(|error| ServiceResponse::error("pane_move_failed", error))?;
            Ok(result)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_protocol_refresh::v1::ClusterProtocolRefresh
    for ClusterPlugin
{
    async fn submit(
        &self,
        cx: &Call,
        command_id: bmux_cluster_plugin_api::cluster_types::CommandId,
        replacement: bmux_cluster_plugin_api::cluster_types::ClusterMember,
        expected_serial: String,
        expected_revision: u64,
        node_signature: Vec<u8>,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlResponse,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles
                .protocol_refresh
                .submit(
                    command_id,
                    replacement,
                    expected_serial,
                    expected_revision,
                    node_signature,
                )
                .await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_principal_bootstrap::v1::ClusterPrincipalBootstrap
    for ClusterPlugin
{
    async fn submit(
        &self,
        cx: &Call,
        proof: bmux_cluster_plugin_api::cluster_principal_bootstrap_types::BootstrapProof,
        expected_control_revision: u64,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlResponse,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles
                .principal_bootstrap
                .submit(proof, expected_control_revision)
                .await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_capability_publication::v1::ClusterCapabilityPublication
    for ClusterPlugin
{
    async fn submit(
        &self,
        cx: &Call,
        reports: Vec<bmux_cluster_plugin_api::cluster_capability_types::CapabilityReport>,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlResponse,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.capability_publication.submit(reports).await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_control_command_v1::v1::ClusterControlCommand
    for ClusterPlugin
{
    async fn mutate(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_types::ControlCommand,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlResponse,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        serving(
            ctx,
            native_consensus_service::control_mutation(ctx, &self.nodes, request),
        )
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_bounded_control_command::v1::ClusterBoundedControlCommand
    for ClusterPlugin
{
    async fn forwarding_protocol(&self, cx: &Call) -> author::Result<u16> {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.bounded_control_command.forwarding_protocol().await)
        })
        .await
    }

    async fn mutate(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_types::ControlCommand,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlResponse,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.bounded_control_command.mutate(request).await)
        })
        .await
    }

    async fn mutate_local(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_types::ControlCommand,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlResponse,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.bounded_control_command.mutate_local(request).await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_control_command_v2::v2::ClusterControlCommand
    for ClusterPlugin
{
    async fn mutate(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_types::ControlCommand,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlResponse,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.control_command_v2.mutate(request).await)
        })
        .await
    }

    async fn activate_feature(
        &self,
        cx: &Call,
        command_id: bmux_cluster_plugin_api::cluster_types::CommandId,
        principal_id: String,
        issued_at_unix_ms: u64,
        expected_control_revision: u64,
        read_schema_floor: u16,
        write_schema_floor: u16,
        feature: String,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlResponse,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles
                .control_command_v2
                .activate_feature(
                    command_id,
                    principal_id,
                    issued_at_unix_ms,
                    expected_control_revision,
                    read_schema_floor,
                    write_schema_floor,
                    feature,
                )
                .await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_control_state_v1::v1::ClusterControlState for ClusterPlugin {
    async fn read_linearizable(
        &self,
        cx: &Call,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlStateView,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        serving(
            ctx,
            native_consensus_service::control_read(ctx, true, &self.nodes),
        )
        .await
    }

    async fn read_stale(
        &self,
        cx: &Call,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlStateView,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        serving(
            ctx,
            native_consensus_service::control_read(ctx, false, &self.nodes),
        )
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_control_state_v2::v2::ClusterControlState for ClusterPlugin {
    async fn read_linearizable(
        &self,
        cx: &Call,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlStateView,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.control_state_v2.read_linearizable().await)
        })
        .await
    }

    async fn read_stale(
        &self,
        cx: &Call,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlStateView,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.control_state_v2.read_stale().await)
        })
        .await
    }

    async fn feature_floor(
        &self,
        cx: &Call,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::FeatureFloorState,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.control_state_v2.feature_floor().await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_attach_command::v1::ClusterAttachCommand for ClusterPlugin {
    async fn action(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_types::AttachActionRequest,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlResponse,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.attach_command.action(request).await)
        })
        .await
    }

    async fn input(
        &self,
        cx: &Call,
        workspace_id: bmux_cluster_plugin_api::cluster_types::WorkspaceId,
        command_id: bmux_cluster_plugin_api::cluster_types::CommandId,
        execution_id: bmux_cluster_plugin_api::cluster_types::ExecutionId,
        generation: u64,
        principal_id: String,
        data: Vec<u8>,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::WorkerMutationAck,
            bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles
                .attach_command
                .input(
                    workspace_id,
                    command_id,
                    execution_id,
                    generation,
                    principal_id,
                    data,
                )
                .await)
        })
        .await
    }

    async fn resize(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_types::AttachResizeRequest,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::WorkerMutationAck,
            bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.attach_command.resize(request).await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_attach_state::v2::ClusterAttachState for ClusterPlugin {
    async fn layout(
        &self,
        cx: &Call,
        workspace_id: bmux_cluster_plugin_api::cluster_types::WorkspaceId,
        tab_id: Option<bmux_cluster_plugin_api::cluster_types::LogicalTabId>,
        columns: u16,
        rows: u16,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::AttachLayout,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles
                .attach_state
                .layout(workspace_id, tab_id, columns, rows)
                .await)
        })
        .await
    }

    async fn routes(
        &self,
        cx: &Call,
        workspace_id: bmux_cluster_plugin_api::cluster_types::WorkspaceId,
        principal_id: String,
        executions: Vec<bmux_cluster_plugin_api::cluster_types::ExecutionRef>,
    ) -> author::Result<
        Result<
            Vec<bmux_cluster_plugin_api::cluster_types::WorkerRoute>,
            bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles
                .attach_state
                .routes(workspace_id, principal_id, executions)
                .await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_worker_command::v3::ClusterWorkerCommand for ClusterPlugin {
    async fn accept_lease(
        &self,
        cx: &Call,
        authority: bmux_cluster_plugin_api::cluster_types::WorkerAuthority,
    ) -> author::Result<Result<u64, bmux_cluster_plugin_api::cluster_types::WorkerServiceError>>
    {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.worker_command.accept_lease(authority).await)
        })
        .await
    }

    async fn launch(
        &self,
        cx: &Call,
        command_id: bmux_cluster_plugin_api::cluster_types::CommandId,
        authority: bmux_cluster_plugin_api::cluster_types::WorkerAuthority,
        spec: bmux_cluster_plugin_api::cluster_types::WorkerLaunchSpec,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::WorkerLaunchResult,
            bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles
                .worker_command
                .launch(command_id, authority, spec)
                .await)
        })
        .await
    }

    async fn adopt(
        &self,
        cx: &Call,
        command_id: bmux_cluster_plugin_api::cluster_types::CommandId,
        authority: bmux_cluster_plugin_api::cluster_types::WorkerAuthority,
        spec: bmux_cluster_plugin_api::cluster_types::WorkerAdoptionSpec,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::WorkerLaunchResult,
            bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles
                .worker_command
                .adopt(command_id, authority, spec)
                .await)
        })
        .await
    }

    async fn input(
        &self,
        cx: &Call,
        command_id: bmux_cluster_plugin_api::cluster_types::CommandId,
        authority: bmux_cluster_plugin_api::cluster_types::WorkerAuthority,
        data: Vec<u8>,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::WorkerMutationAck,
            bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles
                .worker_command
                .input(command_id, authority, data)
                .await)
        })
        .await
    }

    async fn resize(
        &self,
        cx: &Call,
        command_id: bmux_cluster_plugin_api::cluster_types::CommandId,
        authority: bmux_cluster_plugin_api::cluster_types::WorkerAuthority,
        cols: u16,
        rows: u16,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::WorkerMutationAck,
            bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles
                .worker_command
                .resize(command_id, authority, cols, rows)
                .await)
        })
        .await
    }

    async fn signal(
        &self,
        cx: &Call,
        command_id: bmux_cluster_plugin_api::cluster_types::CommandId,
        authority: bmux_cluster_plugin_api::cluster_types::WorkerAuthority,
        signal: bmux_cluster_plugin_api::cluster_types::WorkerSignal,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::WorkerMutationAck,
            bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles
                .worker_command
                .signal(command_id, authority, signal)
                .await)
        })
        .await
    }

    async fn restart(
        &self,
        cx: &Call,
        command_id: bmux_cluster_plugin_api::cluster_types::CommandId,
        authority: bmux_cluster_plugin_api::cluster_types::WorkerAuthority,
        spec: bmux_cluster_plugin_api::cluster_types::WorkerLaunchSpec,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::WorkerLaunchResult,
            bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles
                .worker_command
                .restart(command_id, authority, spec)
                .await)
        })
        .await
    }

    async fn close(
        &self,
        cx: &Call,
        command_id: bmux_cluster_plugin_api::cluster_types::CommandId,
        authority: bmux_cluster_plugin_api::cluster_types::WorkerAuthority,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::WorkerMutationAck,
            bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.worker_command.close(command_id, authority).await)
        })
        .await
    }

    async fn reconcile(
        &self,
        cx: &Call,
        executions: Vec<bmux_cluster_plugin_api::cluster_types::WorkerExecution>,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::WorkerRegistryStats,
            bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.worker_command.reconcile(executions).await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_worker_state::v2::ClusterWorkerState for ClusterPlugin {
    async fn get(
        &self,
        cx: &Call,
        execution_id: bmux_cluster_plugin_api::cluster_types::ExecutionId,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::WorkerQueryResult,
            bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.worker_state.get(execution_id).await)
        })
        .await
    }

    async fn inventory(
        &self,
        cx: &Call,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::WorkerExecutionList> {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async { Ok(handles.worker_state.inventory().await) }).await
    }
}

impl bmux_cluster_plugin_api::cluster_control_watch::v1::ClusterControlWatch for ClusterPlugin {
    async fn watch(
        &self,
        cx: &Call,
        enabled: bool,
    ) -> author::Result<Result<u64, bmux_cluster_plugin_api::cluster_types::ControlServiceError>>
    {
        let ctx = admitted(cx)?;
        serving(ctx, async { Ok(self.control_watch_route(ctx, enabled)) }).await
    }
}

impl bmux_cluster_plugin_api::cluster_worker_stream::v1::ClusterWorkerStream for ClusterPlugin {
    async fn observe(
        &self,
        cx: &Call,
        authorities: Vec<bmux_cluster_plugin_api::cluster_types::WorkerAuthority>,
        max_history_lines: u32,
    ) -> author::Result<
        Result<
            Vec<bmux_cluster_plugin_api::cluster_types::ObservedExecution>,
            bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        serving(ctx, self.observe_route(ctx, authorities, max_history_lines)).await
    }
}

impl bmux_cluster_plugin_api::cluster_consensus_transfer::v1::ClusterConsensusTransfer
    for ClusterPlugin
{
    async fn begin(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_consensus_transfer_types::TransferRequest,
    ) -> author::Result<
        Result<u64, bmux_cluster_plugin_api::cluster_consensus_transfer_types::TransferError>,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.consensus_transfer.begin(request).await)
        })
        .await
    }

    async fn chunk(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_consensus_transfer_types::ChunkRequest,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_consensus_transfer_types::ChunkOutcome,
            bmux_cluster_plugin_api::cluster_consensus_transfer_types::TransferError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.consensus_transfer.chunk(request).await)
        })
        .await
    }

    async fn finish(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_consensus_transfer_types::TransferRequest,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_consensus_transfer_types::FinishOutcome,
            bmux_cluster_plugin_api::cluster_consensus_transfer_types::TransferError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.consensus_transfer.finish(request).await)
        })
        .await
    }

    async fn abort(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_consensus_transfer_types::TransferRequest,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_consensus_transfer_types::AbortOutcome,
            bmux_cluster_plugin_api::cluster_consensus_transfer_types::TransferError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.consensus_transfer.abort(request).await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_consensus_rpc_v1::v1::ClusterConsensusRpc for ClusterPlugin {
    async fn vote(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_consensus_vote_types::VoteRequest,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_consensus_vote_types::VoteResponse,
            bmux_cluster_plugin_api::cluster_consensus_rpc_types::RpcError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.consensus_rpc_v1.vote(request).await)
        })
        .await
    }

    async fn append(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_consensus_rpc_types::AppendRequest,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_consensus_rpc_types::AppendResponse,
            bmux_cluster_plugin_api::cluster_consensus_rpc_types::RpcError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.consensus_rpc_v1.append(request).await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_consensus_rpc_v2::v2::ClusterConsensusRpc for ClusterPlugin {
    async fn append(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_consensus_rpc_types::AppendRequest,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_consensus_rpc_v2_types::AppendResponse,
            bmux_cluster_plugin_api::cluster_consensus_rpc_types::RpcError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.consensus_rpc_v2.append(request).await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_consensus_snapshot::v1::ClusterConsensusSnapshot
    for ClusterPlugin
{
    async fn install(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_consensus_snapshot_types::InstallRequest,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_consensus_snapshot_types::InstallResponse,
            bmux_cluster_plugin_api::cluster_consensus_snapshot_types::InstallError,
        >,
    > {
        let ctx = admitted(cx)?;
        let handles = self.handles()?;
        serving(ctx, async {
            Ok(handles.consensus_snapshot.install(request).await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_peer_auth::v1::ClusterPeerAuth for ClusterPlugin {
    async fn challenge(
        &self,
        cx: &Call,
        claimant_node_id: String,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::PeerAuthChallenge> {
        let ctx = admitted(cx)?;
        let req = ClusterPeerChallengeRequest { claimant_node_id };
        let nodes = &self.nodes;
        serving(ctx, async {
            let members = service_peer_authentication_members(ctx, &req.claimant_node_id, nodes)
                .map_err(|error| ServiceResponse::error("peer_auth_challenge_failed", error))?;
            create_peer_auth_challenge_for_members(ctx, &req, &members)
                .map_err(|error| ServiceResponse::error("peer_auth_challenge_failed", error))
        })
        .await
    }

    async fn prove(
        &self,
        cx: &Call,
        challenge: bmux_cluster_plugin_api::cluster_types::PeerAuthChallenge,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::PeerAuthProof> {
        let ctx = admitted(cx)?;
        let req = ClusterPeerProveRequest { challenge };
        serving(ctx, async {
            create_peer_auth_proof(ctx, req.challenge)
                .map_err(|error| ServiceResponse::error("peer_auth_proof_failed", error))
        })
        .await
    }

    async fn authenticate(
        &self,
        cx: &Call,
        proof: bmux_cluster_plugin_api::cluster_types::PeerAuthProof,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::AuthenticatedPeer> {
        let ctx = admitted(cx)?;
        let req = ClusterPeerAuthenticateRequest { proof };
        let nodes = &self.nodes;
        serving(ctx, async {
            let members =
                service_peer_authentication_members(ctx, &req.proof.claimant_node_id, nodes)
                    .map_err(|error| ServiceResponse::error("peer_authentication_failed", error))?;
            authenticate_peer_for_members(ctx, &req, &members)
                .map_err(|error| ServiceResponse::error("peer_authentication_failed", error))
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_peer_read::v1::ClusterPeerRead for ClusterPlugin {
    async fn read_linearizable(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_types::RaftRpcRequest,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlStateView,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        serving(
            ctx,
            native_consensus_service::peer_read(ctx, &self.nodes, request),
        )
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_peer_observe::v1::ClusterPeerObserve for ClusterPlugin {
    async fn observe_workers(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_types::RaftRpcRequest,
    ) -> author::Result<
        Result<
            Vec<bmux_cluster_plugin_api::cluster_types::MemberStatus>,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let prober = self
            .activation_caller()
            .map_err(author::Error::unavailable)?;
        serving(
            ctx,
            native_consensus_service::peer_observation(ctx, &self.nodes, prober, request),
        )
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_peer_mutate::v1::ClusterPeerMutate for ClusterPlugin {
    async fn mutate(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_types::RaftRpcRequest,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::ControlResponse,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        serving(
            ctx,
            native_consensus_service::peer_mutation(ctx, &self.nodes, request),
        )
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_peer_lease::v1::ClusterPeerLease for ClusterPlugin {
    async fn issue(
        &self,
        cx: &Call,
        request: bmux_cluster_plugin_api::cluster_types::RaftRpcRequest,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::WorkerLeaseGrant,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        serving(
            ctx,
            native_consensus_service::peer_lease(ctx, &self.nodes, request),
        )
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_peer_voter_change::v1::ClusterPeerVoterChange
    for ClusterPlugin
{
    async fn apply(
        &self,
        cx: &Call,
        members: Vec<bmux_cluster_plugin_api::cluster_types::ClusterMember>,
        authorization: bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAuthorization,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_types::VoterChangeAck,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let req: bmux_cluster_plugin_api::cluster_peer_voter_change::client::ApplyRequest =
            bmux_cluster_plugin_api::cluster_peer_voter_change::client::ApplyRequest {
                members,
                authorization,
            };
        let nodes = &self.nodes;
        let trust = &self.trust;
        let activation_caller = self.activation_caller().ok();
        let activation_caller = activation_caller.as_ref();
        serving(ctx, async {
            Ok::<_, ServiceResponse>(
                apply_forwarded_voter_transition(ctx, req, nodes, trust, activation_caller).await,
            )
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_workspace_command_v1::v1::ClusterWorkspaceCommand
    for ClusterPlugin
{
    async fn create(
        &self,
        cx: &Call,
        name: String,
        launch: bmux_cluster_plugin_api::cluster_workspace_types::WorkspaceLaunch,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_workspace_types::WorkspaceCreated,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        serving(ctx, create_workspace(ctx, &self.nodes, &name, launch))
            .await
            .map(|created| created.map(|placed| placed.workspace))
    }
}

async fn create_workspace(
    ctx: &NativeServiceContext,
    nodes: &consensus_network::ConsensusNodeRegistry,
    name: &str,
    launch: bmux_cluster_plugin_api::cluster_workspace_types::WorkspaceLaunch,
) -> Result<
    Result<
        bmux_cluster_plugin_api::cluster_workspace_types::WorkspacePlaced,
        bmux_cluster_plugin_api::cluster_types::ControlServiceError,
    >,
    ServiceResponse,
> {
    let handle = workspace_control_handle(ctx, nodes)
        .await
        .map_err(|error| ServiceResponse::error("workspace_create_failed", error))?;
    Ok(workspace_service::create(&handle, name, launch).await)
}

impl bmux_cluster_plugin_api::cluster_workspace_command_v2::v2::ClusterWorkspaceCommand
    for ClusterPlugin
{
    async fn create(
        &self,
        cx: &Call,
        name: String,
        launch: bmux_cluster_plugin_api::cluster_workspace_types::WorkspaceLaunch,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_workspace_types::WorkspacePlaced,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        serving(ctx, create_workspace(ctx, &self.nodes, &name, launch)).await
    }

    async fn remove(
        &self,
        cx: &Call,
        name: String,
    ) -> author::Result<
        Result<
            bmux_cluster_plugin_api::cluster_workspace_types::WorkspaceRemoved,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let nodes = &self.nodes;
        serving(ctx, async {
            let handle = workspace_control_handle(ctx, nodes)
                .await
                .map_err(|error| ServiceResponse::error("workspace_remove_failed", error))?;
            Ok::<_, ServiceResponse>(workspace_service::remove(&handle, &name).await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_workspace_state::v1::ClusterWorkspaceState for ClusterPlugin {
    async fn list(
        &self,
        cx: &Call,
    ) -> author::Result<
        Result<
            Vec<bmux_cluster_plugin_api::cluster_workspace_types::WorkspaceSummary>,
            bmux_cluster_plugin_api::cluster_types::ControlServiceError,
        >,
    > {
        let ctx = admitted(cx)?;
        let nodes = &self.nodes;
        serving(ctx, async {
            let handle = workspace_control_handle(ctx, nodes)
                .await
                .map_err(|error| ServiceResponse::error("workspace_list_failed", error))?;
            Ok::<_, ServiceResponse>(workspace_service::list(&handle).await)
        })
        .await
    }
}

impl bmux_cluster_plugin_api::cluster_connection_events::v1::ClusterConnectionEvents
    for ClusterPlugin
{
    async fn list(
        &self,
        cx: &Call,
    ) -> author::Result<bmux_cluster_plugin_api::cluster_types::ClusterConnectionEventList> {
        let ctx = admitted(cx)?;
        serving(ctx, async {
            let events = get_cluster_connection_events(ctx)
                .map_err(|error| ServiceResponse::error("connection_events_list_failed", error))?;
            Ok(ClusterConnectionEventsListResponse { events })
        })
        .await
    }
}
