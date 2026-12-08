#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
#![allow(clippy::wildcard_imports)] // Focused private modules expose a crate-internal domain facade.

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_cluster_plugin_api::export_schema,
            crate_path: ::bmux_cluster_plugin_api,
        },
    }
}

mod admission;
pub(crate) mod attach_state;
pub mod capability_publication;
pub(crate) mod commands;
pub mod consensus_driver;
pub mod consensus_engine;
pub mod consensus_membership;
pub mod consensus_model;
pub mod consensus_network;
pub mod consensus_runtime;
pub mod consensus_storage;
pub mod consensus_wire;
pub mod control_codec;
pub mod control_state;
mod control_watch;
pub(crate) mod durable_storage;
pub(crate) mod endpoint;
pub(crate) mod events;
mod gateway;
pub(crate) mod invite;
pub(crate) mod member_trust;
pub(crate) mod membership;
mod native_consensus_service;
pub(crate) mod onboarding;
pub mod owned_vote_store;
pub(crate) mod pane;
pub mod placement;
pub mod principal_bootstrap;
mod storage;
pub mod transfer_staging;
pub mod worker_pane_runtime;
pub mod worker_reconciler;
pub mod worker_runtime;
pub(crate) mod workspace;
pub(crate) mod workspace_service;

use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::definition::ComponentRole;
pub(crate) use commands::*;
pub(crate) use events::*;
pub(crate) use membership::*;
use native_consensus_service::invoke_native_consensus_service;
pub(crate) use onboarding::{
    run_cluster_create, run_cluster_invite, run_cluster_workspace_attach,
    run_cluster_workspace_create, run_cluster_workspace_list,
};
pub(crate) use pane::*;
pub(crate) use storage::*;
pub(crate) use workspace::*;

pub(crate) use bmux_cluster_plugin_api::{
    cluster_command::client::{
        AcceptLeaveRequest as ClusterCommandAcceptLeaveRequest,
        CredentialRotateAcceptRequest as ClusterCommandCredentialRotateAcceptRequest,
        CredentialRotateCommitRequest as ClusterCommandCredentialRotateCommitRequest,
        EnrollmentRevokeRequest as ClusterCommandEnrollmentRevokeRequest,
        EnrollmentTokenCreateRequest as ClusterCommandEnrollmentTokenCreateRequest,
        JoinRequest as ClusterCommandJoinRequest,
        MemberRevokeRequest as ClusterCommandMemberRevokeRequest,
        PaneMoveRequest as ClusterCommandPaneMoveRequest,
        PaneNewRequest as ClusterCommandPaneNewRequest,
        PaneRetryRequest as ClusterCommandPaneRetryRequest,
        RedeemEnrollmentRequest as ClusterCommandRedeemEnrollmentRequest,
        UpRequest as ClusterCommandUpRequest,
    },
    cluster_peer_auth::client::{
        AuthenticateRequest as ClusterPeerAuthenticateRequest,
        ChallengeRequest as ClusterPeerChallengeRequest, ProveRequest as ClusterPeerProveRequest,
    },
    cluster_query::client::StatusRequest as ClusterQueryStatusRequest,
    cluster_types::{
        AuthenticatedPeer, ClusterConnectionEvent,
        ClusterConnectionEventList as ClusterConnectionEventsListResponse, ClusterConnectionState,
        ClusterConsensusRole, ClusterHostState, ClusterHostStatus,
        ClusterIdentity as ClusterIdentityResponse, ClusterJoinResult, ClusterLaunchStatus,
        ClusterLeaveRequest, ClusterLeaveResult,
        ClusterListResult as ClusterQueryListClustersResponse, ClusterMember, ClusterMemberList,
        ClusterMemberState, ClusterNegotiatedProtocol, ClusterNodeCapabilities,
        ClusterPaneMutationResult as ClusterCommandPaneMutationResponse, ClusterProtocolOffer,
        ClusterStatusResult as ClusterQueryStatusResponse,
        ClusterUpResult as ClusterCommandUpResponse, CredentialRotationRequest, EnrollmentList,
        EnrollmentRevocationResult, EnrollmentState, EnrollmentStatus, EnrollmentTokenResult,
        MemberCredentialResult, MemberLivenessState, MemberStatus, MemberTransport,
        MembershipStatus, PeerAuthChallenge, PeerAuthProof,
    },
};
pub(crate) use bmux_config::BmuxConfig;
pub(crate) use bmux_plugin::prompt;
pub(crate) use bmux_plugin_sdk::prelude::*;
pub(crate) use bmux_plugin_sdk::{NativeCommandContext, StorageGetRequest, StorageSetRequest};
pub(crate) use serde::{Deserialize, Serialize};
pub(crate) use std::collections::{BTreeMap, BTreeSet};
pub(crate) use std::path::PathBuf;
pub(crate) use std::sync::Arc;
pub(crate) use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const CLUSTER_PANE_BINDING_PREFIX: &str = "cluster.pane.";
pub(crate) const CLUSTER_CONNECTION_EVENTS_MAX: usize = 256;

#[derive(Default)]
pub struct ClusterPlugin {
    node_identity: std::sync::RwLock<Option<NodeIdentity>>,
    cluster_id: std::sync::RwLock<Option<ClusterId>>,
    nodes: consensus_network::ConsensusNodeRegistry,
    bootstrap: Arc<tokio::sync::Mutex<()>>,
    /// This instance's bound on concurrent owned-store recovery copies; never
    /// shared with other plugin instances through process-wide state.
    preflight: owned_vote_store::PreflightAdmission,
    /// A one-command CLI instance never hosts the node's consensus runtime:
    /// the server owns the retained consensus history and endpoint, and a second
    /// node in the command process would contend for that exclusive store.
    command_scoped: bool,
    /// Host services of the current activation. They mint a fresh invocation
    /// per call and fail closed once deactivation begins, so the persistent
    /// consensus runtime (peer RPCs, reconciler) may outlive the request that
    /// started it. Never a request-scoped caller.
    activation_caller: std::sync::RwLock<Option<Arc<bmux_plugin::TypedServiceCaller>>>,
    /// This instance's gateway breaker, cooldown and history state.
    gateway: Arc<gateway::GatewayRuntime>,
    /// The prompt and action ports a frontend host supplied this instance's
    /// activation: the prompt failure policy asks through them.
    frontend: bmux_plugin::activation_ports::ActivationPorts,
    /// Whether this is a frontend instance: it binds the ports and hosts no
    /// node identity or consensus runtime.
    is_frontend: std::sync::atomic::AtomicBool,
    /// The worker registry, observing executions for connections (`cluster-worker-stream`), set
    /// when the typed services register.
    observer: std::sync::RwLock<Option<Arc<dyn worker_runtime::ExecutionObserver>>>,
    /// Connections watching the control state (`cluster-control-watch`).
    control_watch: Arc<control_watch::ControlWatch>,
    /// The push sink the activation's host offered.
    wire_sink: std::sync::RwLock<Option<Arc<dyn bmux_plugin_sdk::WireEventSink>>>,
    /// Checked adapters of the typed providers registered for this instance,
    /// by exact service key. Wire invocations that no hand route serves reach
    /// the same provider objects in-process callers resolve.
    wire_providers: std::sync::RwLock<
        BTreeMap<
            bmux_plugin_sdk::TypedServiceKey,
            Arc<dyn bmux_plugin_sdk::PortableServiceProvider>,
        >,
    >,
}

const NO_ACTIVATION: &str = "cluster consensus requires an active plugin activation";

impl ClusterPlugin {
    /// `cluster-worker-stream` `observe`: push the caller's connection frames of the executions
    /// its leases authorize. `None` for any other service.
    fn invoke_worker_stream(&self, context: &NativeServiceContext) -> Option<ServiceResponse> {
        match (
            context.request.service.interface_id.as_str(),
            context.request.operation.as_str(),
        ) {
            ("cluster-worker-stream/v1", "observe") => Some(self.invoke_observe(context)),
            ("cluster-control-watch/v1", "watch") => Some(self.invoke_control_watch(context)),
            _ => None,
        }
    }

    /// `cluster-control-watch` `watch`: push the caller's connection each new control revision.
    fn invoke_control_watch(&self, context: &NativeServiceContext) -> ServiceResponse {
        use bmux_cluster_plugin_api::cluster_types::ControlServiceError;
        let request = match bmux_plugin_sdk::decode_service_message::<
            bmux_cluster_plugin_api::cluster_control_watch::client::WatchRequest,
        >(&context.request.payload)
        {
            Ok(request) => request,
            Err(error) => return ServiceResponse::error("watch_invalid", error.to_string()),
        };
        let result: Result<u64, ControlServiceError> = (|| {
            let internal = |reason: String| ControlServiceError::Internal { reason };
            let client = context
                .caller_client_id
                .ok_or_else(|| internal("watching needs a client connection".to_string()))?;
            let identity = self
                .node_identity()
                .ok_or_else(|| internal("cluster identity unavailable".to_string()))?;
            let node = self
                .nodes
                .clone()
                .get(*identity.node_id())
                .map_err(internal)?;
            let sink = self.wire_sink.read().ok().and_then(|sink| sink.clone());
            self.control_watch
                .watch(client, request.enabled, &node, sink)
                .map_err(internal)
        })();
        match bmux_plugin_sdk::encode_service_message(&result) {
            Ok(payload) => ServiceResponse::ok(payload),
            Err(error) => ServiceResponse::error("watch_failed", error.to_string()),
        }
    }

    fn invoke_observe(&self, context: &NativeServiceContext) -> ServiceResponse {
        let request = match bmux_plugin_sdk::decode_service_message::<
            bmux_cluster_plugin_api::cluster_worker_stream::client::ObserveRequest,
        >(&context.request.payload)
        {
            Ok(request) => request,
            Err(error) => return ServiceResponse::error("observe_invalid", error.to_string()),
        };
        let result = (|| {
            let client_id = context.caller_client_id.ok_or_else(|| {
                bmux_cluster_plugin_api::cluster_types::WorkerServiceError::InvalidRequest {
                    reason: "observing needs a client connection to push frames to".to_string(),
                }
            })?;
            let observer = self
                .observer
                .read()
                .ok()
                .and_then(|observer| observer.clone())
                .ok_or_else(|| {
                    bmux_cluster_plugin_api::cluster_types::WorkerServiceError::Unavailable {
                        reason: "this node is not running a worker".to_string(),
                    }
                })?;
            observer.observe(client_id, &request.authorities, request.max_history_lines)
        })();
        match bmux_plugin_sdk::encode_service_message(&result) {
            Ok(payload) => ServiceResponse::ok(payload),
            Err(error) => ServiceResponse::error("observe_failed", error.to_string()),
        }
    }

    fn activation_caller(&self) -> Result<Arc<bmux_plugin::TypedServiceCaller>, String> {
        self.activation_caller
            .read()
            .ok()
            .and_then(|caller| caller.clone())
            .ok_or_else(|| NO_ACTIVATION.to_string())
    }

    fn node_identity(&self) -> Option<NodeIdentity> {
        self.node_identity
            .read()
            .ok()
            .and_then(|identity| identity.clone())
    }
}

fn slot_mut<T>(
    slot: &std::sync::RwLock<T>,
) -> std::result::Result<std::sync::RwLockWriteGuard<'_, T>, bmux_plugin_sdk::PluginCommandError> {
    slot.write()
        .map_err(|_| bmux_plugin_sdk::PluginCommandError::failed("plugin state lock poisoned"))
}

/// Read the local voter record once the activation that spawned this
/// bootstrap has settled.
///
/// The bootstrap runs on the host runtime as soon as `activate` spawns it, so
/// its first host call races the loader settling the activation: a call that
/// is admitted on the activation's setup invocation just before the loader
/// closes it is rejected when the host dispatch re-admits it ("scope is closed
/// or no longer retained"). Any later call waits for the activation to become
/// active and gets a fresh invocation. This read has no effects, so retrying it
/// until the deadline is safe; every step after it then runs on a settled
/// activation.
async fn settled_local_consensus_member(
    caller: &bmux_plugin::TypedServiceCaller,
) -> Result<Option<(ClusterId, NodeIdentity, ClusterMember, bool)>, String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match local_consensus_member(caller) {
            Ok(member) => return Ok(member),
            Err(error) if std::time::Instant::now() < deadline => {
                switchy_log::debug!(%error, "retrying local consensus member read");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn ensure_persistent_consensus_runtime(
    caller: Arc<bmux_plugin::TypedServiceCaller>,
    state_dir: PathBuf,
    nodes: consensus_network::ConsensusNodeRegistry,
    bootstrap: Arc<tokio::sync::Mutex<()>>,
    preflight: owned_vote_store::PreflightAdmission,
) -> Result<(), String> {
    let _start_guard = bootstrap.lock().await;
    let Some((cluster_id, identity, member, single_member)) =
        settled_local_consensus_member(caller.as_ref()).await?
    else {
        return Ok(());
    };
    let endpoint = member.endpoint.clone().ok_or_else(|| {
        format!(
            "active consensus voter {} has no advertised endpoint; set plugins.settings.\"bmux.cluster\".consensus_endpoint or advertise it during enrollment",
            identity.node_id()
        )
    })?;
    let node_id = *identity.node_id();
    if nodes.contains(node_id)? {
        return Ok(());
    }
    // A sole member founds the cluster in a fresh owned store; any other voter
    // starts empty and is admitted by the leader. Existing stores are opened.
    let provisioning = if single_member {
        consensus_runtime::Provisioning::Founder {
            endpoint: endpoint.clone(),
        }
    } else {
        consensus_runtime::Provisioning::Joiner
    };
    let node = consensus_runtime::ConsensusNode::start_endpoint(
        &state_dir,
        &cluster_id.to_string(),
        &identity,
        caller.clone(),
        provisioning,
        &preflight,
    )
    .await
    .map_err(|error| format!("failed starting cluster consensus node: {error}"))?;
    if let Err(error) = nodes.insert(node_id, node.clone()) {
        let _ = node.shutdown().await;
        return Err(error.clone());
    }
    let committed_members = node
        .read_stale_view()
        .map_err(|error| format!("failed reading committed membership at startup: {error:?}"))?
        .members;
    if single_member && committed_members.is_empty() {
        // The founding membership is durable before the first election
        // finishes. Do not publish the first control mutation until this node
        // can establish quorum authority; a stale local view is not leadership.
        // A sole voter is its own quorum, so its election always ends; the
        // deadline only bounds a node that never runs one.
        let deadline = switchy_async::time::Instant::now() + consensus_runtime::QUORUM_WAIT;
        let ready = loop {
            let seen = node.status();
            match node.linearizable_control_state().await {
                Ok(_) => break Ok(()),
                Err(consensus_runtime::ConsensusReadError::NotLeader(_)) => {
                    if !node.await_new_leader(&seen, deadline).await {
                        break Err("timed out waiting for initial quorum authority".to_string());
                    }
                }
                // Not confirmed yet: read again once the engine moves on.
                Err(consensus_runtime::ConsensusReadError::QuorumUnavailable(_)) => {
                    let mut status = node.status_watch();
                    let moved = status.wait_for(|now| *now != seen);
                    if !matches!(
                        switchy_async::time::timeout_at(deadline, moved).await,
                        Ok(Ok(_))
                    ) {
                        break Err("timed out waiting for initial quorum authority".to_string());
                    }
                }
                Err(error) => break Err(format!("initial quorum read failed: {error:?}")),
            }
        };
        if let Err(error) = ready {
            node.shutdown()
                .await
                .map_err(|cleanup| format!("consensus cleanup required: {cleanup}"))?;
            let _ = nodes.remove(node_id);
            return Err(error);
        }
        consensus_membership::publish_members(
            node.clone(),
            &identity.node_id().to_string(),
            [member],
        )
        .await?;
    }
    let trust_caller = Arc::clone(&caller);
    let trust_node = node.clone();
    let local_node_id = node_id.to_string();
    tokio::spawn(async move {
        reconcile_member_trust(trust_caller, trust_node, local_node_id).await;
    });
    let reconciler_nodes = nodes.clone();
    tokio::spawn(async move {
        worker_reconciler::run(caller, identity, reconciler_nodes).await;
    });
    switchy_log::info!(%node_id, %endpoint, "cluster consensus node started");
    Ok(())
}

/// Reconcile member transport trust as this plugin (its activation caller),
/// not as the request being served: a redeem arrives on the joiner's remote
/// stream, whose origin may not change this machine's connections state.
fn reconcile_member_trust_now(
    activation_caller: Option<&Arc<bmux_plugin::TypedServiceCaller>>,
    local_node_id: &str,
    members: &[ClusterMember],
) {
    if let Some(caller) = activation_caller {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                tokio::task::block_in_place(|| {
                    handle.block_on(member_trust::reconcile(
                        caller.as_ref(),
                        local_node_id,
                        members,
                    ))
                });
            }
            Err(error) => {
                switchy_log::warn!(%error, "cluster member transport trust skipped: no host runtime");
            }
        }
    } else {
        switchy_log::warn!(
            "cluster member transport trust skipped: no activation caller in this process"
        );
    }
}

/// Keep this node's paired-transport trust in line with committed
/// membership: each committed change that alters the member list reconciles
/// saved hosts and admitted devices. Ends when the consensus node stops.
async fn reconcile_member_trust(
    caller: Arc<bmux_plugin::TypedServiceCaller>,
    node: consensus_runtime::ConsensusNode,
    local_node_id: String,
) {
    let mut revisions = node.revision_watch();
    let mut last: Option<Vec<ClusterMember>> = None;
    let mut recheck_at: Option<std::time::Instant> = None;
    loop {
        if let Ok(view) = node.read_stale_view()
            && last.as_ref() != Some(&view.members)
        {
            let members = view.members;
            // The cluster's durable mutation lock is thread-bound: the pass
            // runs to completion on one blocking thread.
            let handle = tokio::runtime::Handle::current();
            let pass_caller = Arc::clone(&caller);
            let local = local_node_id.clone();
            let applied = members.clone();
            let reconciled = tokio::task::spawn_blocking(move || {
                handle.block_on(member_trust::reconcile(
                    pass_caller.as_ref(),
                    &local,
                    &applied,
                ))
            })
            .await
            .unwrap_or_else(|error| member_trust::Reconciled {
                problems: vec![error.to_string()],
                recheck_at: None,
            });
            recheck_at = reconciled.recheck_at;
            // Retry problems on the next committed change.
            if reconciled.problems.is_empty() {
                last = Some(members);
            }
        }
        // A member that left is released when its grace ends, even if
        // nothing else commits meanwhile.
        let wait = recheck_at.map(|at| at.saturating_duration_since(std::time::Instant::now()));
        tokio::select! {
            changed = revisions.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = tokio::time::sleep(wait.unwrap_or_default()), if wait.is_some() => {
                last = None;
            }
        }
    }
}

/// Generated command handlers: every command runs the plugin's command router
/// (gateway routing, then the command) off the async executor, since command
/// bodies drive the host runtime with blocking typed calls.
macro_rules! cluster_commands {
    (own: [$($own:ident => $handler:ident),* $(,)?]; $($method:ident),* $(,)?) => {
        impl declaration::Commands for ClusterPlugin {
            $(
                // Commands with an async body of their own: the launch
                // commands, whose prompt failure policy awaits an answer
                // (`run_prompting_command`), and the launch report.
                async fn $own(
                    &self,
                    cx: &bmux_plugin_sdk::author::Call,
                    context: NativeCommandContext,
                ) -> bmux_plugin_sdk::author::Result<i32> {
                    self.$handler(cx, context).await
                }
            )*
            $(
                // `Commands` methods are async by signature; the router is
                // synchronous and runs in place.
                #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
                async fn $method(
                    &self,
                    _cx: &bmux_plugin_sdk::author::Call,
                    context: NativeCommandContext,
                ) -> bmux_plugin_sdk::author::Result<i32> {
                    tokio::task::block_in_place(|| self.run_command(&context))
                }
            )*
        }
    };
}

cluster_commands!(
    own: [
        cluster_up => run_prompting_command,
        cluster_pane_retry => run_prompting_command,
        cluster_report => run_report,
    ];
    cluster_init,
    cluster_enrollment_token_create,
    cluster_enrollment_list,
    cluster_enrollment_revoke,
    cluster_credential_rotate,
    cluster_member_revoke,
    cluster_create,
    cluster_invite,
    cluster_join,
    cluster_workspace_create,
    cluster_workspace_list,
    cluster_workspace_attach,
    cluster_leave,
    cluster_members,
    cluster_status,
    cluster_gateway_reset,
    cluster_doctor,
    cluster_events,
    cluster_hosts,
    cluster_gateway_status,
    cluster_gateway_explain,
    cluster_gateway_doctor,
    cluster_gateway_history,
    cluster_gateway_history_export,
    cluster_gateway_history_clear,
    cluster_gateway_why,
    cluster_pane_new,
    cluster_pane_move,
);

impl Plugin for ClusterPlugin {
    /// Bind the prompt and action ports a frontend host supplied. A frontend
    /// instance does nothing else; a backend instance without ports (the
    /// server, a CLI process) asks no one and runs as before.
    fn activate(
        &self,
        cx: &mut Activation,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        let frontend = cx.lifecycle().scope.role == ComponentRole::Frontend;
        let bound = match self.frontend.activate(cx.lifecycle()) {
            Ok(()) if frontend => {
                self.is_frontend
                    .store(true, std::sync::atomic::Ordering::Release);
                // A launch an attachment starts reaches this plugin's storage
                // through the kept activation's host services.
                slot_mut(&self.activation_caller).map(|mut caller| {
                    *caller = Some(Arc::new(
                        bmux_plugin::TypedServiceCaller::from_lifecycle_context(cx.native()),
                    ));
                })
            }
            Err(error) if frontend => Err(error),
            Ok(()) | Err(_) => Ok(()),
        };
        std::future::ready(bound)
    }

    /// The host aborted this activation's tasks before this hook.
    fn deactivate(
        &self,
        cx: &mut Deactivation,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        if self.frontend_only()
            && let Ok(mut caller) = slot_mut(&self.activation_caller)
        {
            *caller = None;
        }
        std::future::ready(
            self.frontend
                .close(cx.lifecycle())
                .and_then(|()| self.frontend.drained(cx.lifecycle())),
        )
    }

    fn declare(d: &mut Declarations<Self>) {
        d.blocking_activate(Self::activate_with_async)
            .blocking_deactivate(Self::deactivate)
            .commands::<dyn declaration::Commands>()
            .blocking_services(Self::invoke_service, None)
            .typed_services(|plugin, context, registry| {
                plugin.register_typed_services(&context, registry);
                Ok(())
            });
    }
}

impl ClusterPlugin {
    // This plugin uses the default no-op event handler. Taking an event write
    // lock can prevent reentrant Raft RPC readers while a quorum read is pending.

    fn activate(
        &self,
        context: &bmux_plugin_sdk::NativeLifecycleContext,
        _tasks: Option<bmux_plugin_sdk::HostAsyncHandle>,
    ) -> std::result::Result<(), PluginCommandError> {
        durable_storage::configure(&context.connection.data_dir)
            .map_err(PluginCommandError::failed)?;
        let node_identity = load_or_create_node_identity(context).map_err(|error| {
            PluginCommandError::failed(format!(
                "failed initializing cluster node identity: {error}"
            ))
        })?;
        let cluster_id = load_cluster_id(context).map_err(|error| {
            PluginCommandError::failed(format!("failed loading cluster identity: {error}"))
        })?;
        switchy_log::info!(
            node_id = %node_identity.node_id(),
            cluster_id = cluster_id.as_ref().map(ToString::to_string),
            "cluster identity loaded"
        );
        *slot_mut(&self.node_identity)? = Some(node_identity);
        *slot_mut(&self.cluster_id)? = cluster_id;
        *slot_mut(&self.activation_caller)? = Some(Arc::new(
            bmux_plugin::TypedServiceCaller::from_lifecycle_context(context),
        ));
        *slot_mut(&self.wire_sink)? =
            bmux_plugin::wire_events::WireEventPort::for_activation(&context.capabilities)
                .map(bmux_plugin::wire_events::WireEventPort::into_sink);
        let configured_endpoint = configured_consensus_endpoint(context.settings.as_ref())
            .map_err(PluginCommandError::failed)?;
        if let Err(error) =
            configure_local_consensus_endpoint(context, configured_endpoint.as_deref())
        {
            // A different companion scope is not a new cluster identity. Keep
            // baseline terminal operation available without stealing the
            // retained node endpoint/history from its existing authority.
            switchy_log::warn!(%error, "cluster consensus capability requires its retained authority");
        }
        Ok(())
    }

    fn frontend_only(&self) -> bool {
        self.is_frontend.load(std::sync::atomic::Ordering::Acquire)
    }

    fn activate_with_async(
        &self,
        context: &NativeLifecycleContext,
        async_handle: Option<bmux_plugin_sdk::HostAsyncHandle>,
    ) -> std::result::Result<(), PluginCommandError> {
        if self.frontend_only() {
            return Ok(());
        }
        self.activate(&context.clone(), None)?;
        let Some(async_handle) = async_handle else {
            return Ok(());
        };
        if self.command_scoped {
            return Ok(());
        }
        let caller = self
            .activation_caller()
            .map_err(PluginCommandError::failed)?;
        let state_dir = PathBuf::from(&context.connection.state_dir);
        let nodes = self.nodes.clone();
        let bootstrap = Arc::clone(&self.bootstrap);
        let preflight = self.preflight.clone();
        async_handle.spawn_with_name("bmux-cluster-consensus-bootstrap", async move {
            if let Err(error) =
                ensure_persistent_consensus_runtime(caller, state_dir, nodes, bootstrap, preflight)
                    .await
            {
                switchy_log::error!(%error, "failed ensuring persistent cluster consensus runtime");
            }
        });
        Ok(())
    }

    fn deactivate(
        &self,
        _context: &bmux_plugin_sdk::NativeLifecycleContext,
    ) -> std::result::Result<(), PluginCommandError> {
        if self.frontend_only() {
            return Ok(());
        }
        *slot_mut(&self.activation_caller)? = None;
        if let Some(identity) = self.node_identity().as_ref() {
            let node_id = *identity.node_id();
            if let Ok(node) = self.nodes.get(node_id) {
                let handle = tokio::runtime::Handle::try_current().map_err(|error| {
                    PluginCommandError::failed(format!(
                        "consensus shutdown requires the host runtime: {error}"
                    ))
                })?;
                tokio::task::block_in_place(|| handle.block_on(node.shutdown())).map_err(
                    |error| {
                        PluginCommandError::failed(format!("consensus shutdown failed: {error}"))
                    },
                )?;
                self.nodes
                    .remove(node_id)
                    .map_err(PluginCommandError::failed)?;
            }
        }
        Ok(())
    }

    /// Register the typed providers into the host registry and retain their
    /// checked adapters, so the wire reaches exactly the registered providers.
    fn register_typed_services(
        &self,
        context: &bmux_plugin_sdk::TypedServiceRegistrationContext<'_>,
        registry: &mut bmux_plugin_sdk::TypedServiceRegistry,
    ) {
        let mut providers = bmux_plugin_sdk::TypedServiceRegistry::new();
        self.register_typed_providers(context, &mut providers);
        let wire = providers
            .iter()
            .filter_map(|(key, handle)| Some((key.clone(), handle.portable_provider()?)))
            .collect();
        if let Ok(mut slot) = self.wire_providers.write() {
            *slot = wire;
        }
        for (_, handle) in providers.into_entries() {
            registry.insert(handle);
        }
    }

    /// Serve a wire invocation with the registered typed provider for its
    /// exact service key. `None` when no typed provider serves the key.
    fn invoke_typed_provider(&self, context: &NativeServiceContext) -> Option<ServiceResponse> {
        let service = &context.request.service;
        let provider = self
            .wire_providers
            .read()
            .ok()?
            .get(&(
                service.capability.clone(),
                service.kind,
                bmux_plugin_sdk::InterfaceId::from_owned(service.interface_id.clone()),
            ))
            .cloned()?;
        let result = (|| {
            // The SDK hands this body the unframed payload and frames the
            // response again for a checked caller; the adapter only accepts
            // checked frames, so bind the payload to the provider's contract.
            let descriptor = provider.descriptor();
            let request = bmux_plugin_sdk::service_contract::encode(
                service.interface_id.as_str(),
                descriptor.contract,
                &context.request.payload,
            )
            .map_err(|error| error.to_string())?;
            let runtime = tokio::runtime::Handle::try_current().map_err(|error| {
                format!("typed cluster service dispatch requires the host runtime: {error}")
            })?;
            let response = tokio::task::block_in_place(|| {
                runtime.block_on(bmux_plugin_sdk::typed_dispatch::dispatch_portable_checked(
                    provider.as_ref(),
                    &context.request.operation,
                    &request,
                    None,
                ))
            })
            .map_err(|error| error.to_string())?;
            bmux_plugin_sdk::service_contract::decode_response(&response)
                .map(<[u8]>::to_vec)
                .map_err(|error| error.to_string())
        })();
        Some(match result {
            Ok(payload) => ServiceResponse::ok(payload),
            Err(error) => ServiceResponse::error("typed_service_failed", error),
        })
    }

    #[allow(clippy::too_many_lines)] // Registration keeps generated service wiring auditable in one place.
    fn register_typed_providers(
        &self,
        context: &bmux_plugin_sdk::TypedServiceRegistrationContext<'_>,
        registry: &mut bmux_plugin_sdk::TypedServiceRegistry,
    ) {
        if let Err(error) = durable_storage::configure(&context.connection.data_dir) {
            switchy_log::error!(%error, "cluster durable storage unavailable during service registration");
            return;
        }
        let caller = Arc::new(bmux_plugin::TypedServiceCaller::from_registration_context(
            context,
        ));
        let Ok(identity) = load_or_create_node_identity(caller.as_ref()) else {
            return;
        };
        let nodes = self.nodes.clone();
        let consensus_rpc = Arc::new(consensus_network::ConsensusRpcHandle::new(
            *identity.node_id(),
            nodes.clone(),
        ));
        let control = Arc::new(consensus_network::ControlServiceHandle::new(
            caller.clone(),
            *identity.node_id(),
            nodes.clone(),
        ));
        let publication: Arc<dyn bmux_cluster_plugin_api::cluster_capability_publication::ClusterCapabilityPublicationService + Send + Sync> = control.clone();
        let _ = bmux_cluster_plugin_api::cluster_capability_publication::register_provider(
            registry,
            publication,
        );
        let refresh: Arc<
            dyn bmux_cluster_plugin_api::cluster_protocol_refresh::ClusterProtocolRefreshService
                + Send
                + Sync,
        > = control.clone();
        let _ =
            bmux_cluster_plugin_api::cluster_protocol_refresh::register_provider(registry, refresh);
        let bootstrap: Arc<dyn bmux_cluster_plugin_api::cluster_principal_bootstrap::ClusterPrincipalBootstrapService + Send + Sync> = control.clone();
        let _ = bmux_cluster_plugin_api::cluster_principal_bootstrap::register_provider(
            registry, bootstrap,
        );
        let control_commands: Arc<
            dyn bmux_cluster_plugin_api::cluster_control_command::ClusterControlCommandService
                + Send
                + Sync,
        > = control.clone();
        let bounded_commands: Arc<
            dyn bmux_cluster_plugin_api::cluster_bounded_control_command::ClusterBoundedControlCommandService
                + Send
                + Sync,
        > = control.clone();
        let _ = bmux_cluster_plugin_api::cluster_bounded_control_command::register_provider(
            registry,
            bounded_commands,
        );
        let control_commands_v2: Arc<
            dyn bmux_cluster_plugin_api::cluster_control_command_v2::ClusterControlCommandService
                + Send
                + Sync,
        > = control.clone();
        let control_state: Arc<
            dyn bmux_cluster_plugin_api::cluster_control_state::ClusterControlStateService
                + Send
                + Sync,
        > = control.clone();
        let control_state_v2: Arc<
            dyn bmux_cluster_plugin_api::cluster_control_state_v2::ClusterControlStateService
                + Send
                + Sync,
        > = control.clone();
        let attach = Arc::new(attach_state::AttachStateServiceHandle::new(
            caller.clone(),
            *identity.node_id(),
            control,
        ));
        let attach_commands: Arc<
            dyn bmux_cluster_plugin_api::cluster_attach_command::ClusterAttachCommandService
                + Send
                + Sync,
        > = attach.clone();
        let attach_state: Arc<
            dyn bmux_cluster_plugin_api::cluster_attach_state::ClusterAttachStateService
                + Send
                + Sync,
        > = attach;
        let worker_registry = worker_pane_runtime::local_worker_registry(
            caller.clone(),
            identity.node_id().to_string(),
            worker_runtime::NodeSignatureLeaseVerifier::new(
                caller.clone(),
                *identity.node_id(),
                nodes,
            ),
        );
        let durable_worker = worker_runtime::DurableWorkerRegistry::new(worker_registry, caller);
        if let Err(error) = durable_worker.restore_and_reconcile() {
            switchy_log::error!(%error, "failed restoring worker registry");
            return;
        }
        let worker = Arc::new(worker_runtime::WorkerServiceHandle::from_durable(
            durable_worker,
        ));
        let worker_commands: Arc<
            dyn bmux_cluster_plugin_api::cluster_worker_command::ClusterWorkerCommandService
                + Send
                + Sync,
        > = worker.clone();
        if let Ok(mut observer) = self.observer.write() {
            *observer = Some(worker.clone());
        }
        let worker_state: Arc<
            dyn bmux_cluster_plugin_api::cluster_worker_state::ClusterWorkerStateService
                + Send
                + Sync,
        > = worker;
        // Owned consensus: rpc v1/v2, staged transfer and snapshot install.
        if let Err(error) = consensus_rpc.register(registry) {
            switchy_log::error!(%error, "failed registering owned consensus providers");
        }
        let _ = bmux_cluster_plugin_api::cluster_control_command::register_provider(
            registry,
            control_commands,
        );
        let _ = bmux_cluster_plugin_api::cluster_control_command_v2::register_provider(
            registry,
            control_commands_v2,
        );
        let _ = bmux_cluster_plugin_api::cluster_control_state::register_provider(
            registry,
            control_state,
        );
        let _ = bmux_cluster_plugin_api::cluster_control_state_v2::register_provider(
            registry,
            control_state_v2,
        );
        let _ = bmux_cluster_plugin_api::cluster_attach_command::register_provider(
            registry,
            attach_commands,
        );
        let _ = bmux_cluster_plugin_api::cluster_attach_state::register_provider(
            registry,
            attach_state,
        );
        let _ = bmux_cluster_plugin_api::cluster_worker_command::register_provider(
            registry,
            worker_commands,
        );
        let _ = bmux_cluster_plugin_api::cluster_worker_state::register_provider(
            registry,
            worker_state,
        );
    }

    fn run_command(&self, context: &NativeCommandContext) -> Result<i32, PluginCommandError> {
        durable_storage::configure(&context.connection.data_dir)
            .map_err(PluginCommandError::failed)?;
        let gateway_result = if gateway::routes_command(&context.command) {
            let handle = tokio::runtime::Handle::try_current().map_err(|error| {
                PluginCommandError::failed(format!(
                    "cluster gateway dispatch requires the host tokio runtime: {error}"
                ))
            })?;
            tokio::task::block_in_place(|| {
                handle.block_on(gateway::run_command(
                    &self.gateway,
                    context,
                    "bmux.cluster",
                    &context.command,
                    &context.arguments,
                ))
            })
            .map_err(|error| PluginCommandError::failed(error.to_string()))?
        } else {
            None
        };
        if let Some(code) = gateway_result {
            return Ok(i32::from(code));
        }

        bmux_plugin_sdk::route_command!(context, {
            "cluster-init" => run_cluster_init(context).map_err(PluginCommandError::from),
            "cluster-enrollment-token-create" => run_cluster_enrollment_token_create(context).map_err(PluginCommandError::from),
            "cluster-enrollment-list" => run_cluster_enrollment_list(context).map_err(PluginCommandError::from),
            "cluster-enrollment-revoke" => run_cluster_enrollment_revoke(context).map_err(PluginCommandError::from),
            "cluster-credential-rotate" => run_cluster_credential_rotate(context).map_err(PluginCommandError::from),
            "cluster-member-revoke" => run_cluster_member_revoke(context).map_err(PluginCommandError::from),
            "cluster-create" => run_cluster_create(context).map_err(PluginCommandError::from),
            "cluster-invite" => run_cluster_invite(context).map_err(PluginCommandError::from),
            "cluster-join" => run_cluster_join(context).map_err(PluginCommandError::from),
            "cluster-workspace-create" => run_cluster_workspace_create(context).map_err(PluginCommandError::from),
            "cluster-workspace-list" => run_cluster_workspace_list(context).map_err(PluginCommandError::from),
            "cluster-workspace-attach" => run_cluster_workspace_attach(context).map_err(PluginCommandError::from),
            "cluster-leave" => run_cluster_leave(context).map_err(PluginCommandError::from),
            "cluster-members" => run_cluster_members(context).map_err(PluginCommandError::from),
            "cluster-hosts" => run_cluster_hosts(context).map_err(PluginCommandError::from),
            "cluster-status" => run_cluster_status(context).map_err(PluginCommandError::from),
            "cluster-doctor" => run_cluster_doctor(context).map_err(PluginCommandError::from),
            "cluster-events" => run_cluster_events(context).map_err(PluginCommandError::from),
            "cluster-pane-new" => run_cluster_pane_new(context).map_err(PluginCommandError::from),
            "cluster-pane-move" => run_cluster_pane_move(context).map_err(PluginCommandError::from)
        })
    }

    /// `cluster-up` and `cluster-pane-retry`. An attachment runs them on its
    /// kept instance (`host-instance`), whose activation holds the
    /// attachment's ports: the command returns at once and the launch runs on
    /// a task of that activation, asking through the prompt port under
    /// `--on-failure prompt` and reporting through the action port. Anywhere
    /// else the launch runs before the command returns and prints its summary.
    async fn run_prompting_command(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        durable_storage::configure(&context.connection.data_dir)
            .map_err(PluginCommandError::failed)?;
        let routed = gateway::run_command(
            &self.gateway,
            &context,
            "bmux.cluster",
            &context.command,
            &context.arguments,
        )
        .await
        .map_err(|error| PluginCommandError::failed(error.to_string()))?;
        if let Some(code) = routed {
            return Ok(i32::from(code));
        }
        if let Ok(ports) = self.frontend.ports() {
            return self.start_attached_launch(cx, &context, ports);
        }
        let result = if context.command == "cluster-up" {
            run_cluster_up(&context).await
        } else {
            run_cluster_pane_retry(&context).await
        };
        result.map_err(PluginCommandError::from)
    }

    /// Start `context`'s launch on a task of this kept activation. Everything
    /// the launch needs from the command's own route is gathered first; the
    /// launch then holds only the captured async route, which the attachment
    /// serves after the command returned.
    fn start_attached_launch(
        &self,
        cx: &Call,
        context: &NativeCommandContext,
        (prompts, actions): bmux_plugin::activation_ports::Ports,
    ) -> author::Result<i32> {
        let route = bmux_plugin::capture_async_command_route(bmux_plugin::ASYNC_SERVICE_ROUTE_V1)
            .map_err(|error| {
                PluginCommandError::unavailable(format!(
                    "cluster launch requires an attach service route: {error}"
                ))
            })?
            .with_backpressure();
        let host = self
            .activation_caller()
            .map_err(PluginCommandError::unavailable)?;
        let launch = AttachedLaunch::new(route, host);
        let job = AttachedLaunchJob::plan(context).map_err(PluginCommandError::failed)?;
        cx.set_status_message(job.started());
        drop(bmux_plugin_sdk::rt::spawn_named(
            "bmux-cluster-attached-launch",
            async move {
                let report = job.run(&launch, &prompts).await;
                if let Err(error) = actions.dispatch(cluster_report_action(&report)) {
                    switchy_log::warn!(%error, %report, "cluster launch outcome could not be reported");
                }
            },
        ));
        Ok(EXIT_OK)
    }

    /// `cluster-report`: show a launch's outcome as this command's status in
    /// the attachment that dispatched it; print it anywhere else.
    // The command handler signature hands the context over by value.
    #[allow(clippy::needless_pass_by_value)]
    fn run_report(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> std::future::Ready<author::Result<i32>> {
        let message = report_message(&context);
        if self.frontend.ports().is_ok() {
            cx.set_status_message(message);
        } else {
            println!("{message}");
        }
        std::future::ready(Ok(EXIT_OK))
    }

    /// Serve one wire invocation. The worker's pane-runtime calls made while
    /// serving it run under this invocation's caller.
    fn invoke_service(&self, context: &NativeServiceContext) -> ServiceResponse {
        let caller = Arc::new(bmux_plugin::TypedServiceCaller::from_service_context(
            context,
        ));
        worker_pane_runtime::serving_invocation(caller, || self.serve(context))
    }

    fn serve(&self, context: &NativeServiceContext) -> ServiceResponse {
        if let Err(response) = admission::authorize(context) {
            return response;
        }
        if let Err(error) = durable_storage::configure(&context.connection.data_dir) {
            return ServiceResponse::error("storage_authority_unavailable", error);
        }
        if let Some(response) = invoke_native_consensus_service(context, &self.nodes) {
            return response;
        }
        if let Some(response) = self.invoke_worker_stream(context) {
            return response;
        }
        if is_cluster_lifecycle_service(context) {
            return invoke_cluster_lifecycle_service(
                context,
                &self.nodes,
                &self.bootstrap,
                &self.preflight,
                self.activation_caller().ok().as_ref(),
            );
        }
        if let Some(response) = self.invoke_typed_provider(context) {
            return response;
        }
        route_cluster_services(context)
    }
}

/// The hand-routed inventory, command and event services.
fn route_cluster_services(context: &NativeServiceContext) -> ServiceResponse {
    bmux_plugin_sdk::route_service!(context, {
        "cluster-query/v1", "list_clusters" => |(): (), ctx| {
            let clusters = load_cluster_definitions(&ctx.connection.config_dir, ctx.settings.clone())
                .map_err(|error| ServiceResponse::error("list_clusters_failed", error))?;
            Ok(ClusterQueryListClustersResponse { clusters })
        },
        "cluster-query/v1", "status" => |req: ClusterQueryStatusRequest, ctx| {
            let inventory = load_cluster_inventory_for_context(ctx, &ctx.connection.config_dir, ctx.settings.clone())
                .map_err(|error| ServiceResponse::error("status_failed", error))?;
            let probe = if req.doctor.unwrap_or(false) {
                HealthProbe::Doctor
            } else {
                HealthProbe::Test
            };
            let statuses = collect_statuses_for_selector(ctx, &inventory, req.selector.as_deref(), probe)
                .map_err(|error| ServiceResponse::error("status_failed", error))?;
            Ok(ClusterQueryStatusResponse { statuses })
        },
        "cluster-command/v1", "up" => |req: ClusterCommandUpRequest, ctx| {
            let inventory = load_cluster_inventory_for_context(ctx, &ctx.connection.config_dir, ctx.settings.clone())
                .map_err(|error| ServiceResponse::error("up_failed", error))?;
            let result = settle(execute_cluster_up(
                ctx,
                None,
                &inventory,
                ClusterUpArgs {
                    cluster: req.cluster,
                    hosts: req.hosts,
                    on_failure: RetryFailurePolicy::Continue,
                    retries: 0,
                },
            ))
            .map_err(|error| ServiceResponse::error("up_failed", error))?;
            Ok(ClusterCommandUpResponse {
                session_id: result.session_id,
                statuses: result.statuses,
            })
        },
        "cluster-command/v1", "pane_new" => |req: ClusterCommandPaneNewRequest, ctx| {
            let result = settle(execute_cluster_pane_new(
                ctx,
                ClusterPaneNewArgs {
                    host: req.host,
                    name: req.name,
                },
            ))
            .map_err(|error| ServiceResponse::error("pane_new_failed", error))?;
            Ok(result)
        },
        "cluster-command/v1", "pane_retry" => |req: ClusterCommandPaneRetryRequest, ctx| {
            let pane = parse_pane_retry_ref(req.pane.unwrap_or_else(|| "active".to_string()));
            let result = settle(execute_cluster_pane_retry(ctx, None, &ClusterPaneRetryArgs {
                pane,
                on_failure: RetryFailurePolicy::Abort,
                retries: 0,
            }))
                .map_err(|error| ServiceResponse::error("pane_retry_failed", error))?;
            Ok(result)
        },
        "cluster-command/v1", "pane_move" => |req: ClusterCommandPaneMoveRequest, ctx| {
            let pane = parse_pane_retry_ref(req.pane.unwrap_or_else(|| "active".to_string()));
            let result = settle(execute_cluster_pane_move(
                ctx,
                ClusterPaneMoveArgs {
                    pane,
                    host: req.host,
                },
            ))
            .map_err(|error| ServiceResponse::error("pane_move_failed", error))?;
            Ok(result)
        },
        "cluster-connection-events/v1", "list" => |(): (), ctx| {
            let events = get_cluster_connection_events(ctx)
                .map_err(|error| ServiceResponse::error("connection_events_list_failed", error))?;
            Ok(ClusterConnectionEventsListResponse { events })
        },
    })
}

fn is_cluster_lifecycle_service(context: &NativeServiceContext) -> bool {
    matches!(
        (
            context.request.service.interface_id.as_str(),
            context.request.operation.as_str()
        ),
        ("cluster-peer-voter-change/v1", "apply")
            | (
                "cluster-command/v1",
                "join"
                    | "leave_prepare"
                    | "leave"
                    | "accept_leave"
                    | "enrollment_token_create"
                    | "enrollment_revoke"
                    | "credential_rotate_prepare"
                    | "credential_rotate_accept"
                    | "credential_rotate_commit"
                    | "member_revoke"
                    | "consensus_reconcile"
                    | "consensus_reconcile_members"
                    | "consensus_remove_voter"
                    | "redeem_enrollment"
                    | "init"
            )
            | ("cluster-workspace-command/v1", "create")
            | ("cluster-workspace-state/v1", "list")
            | (
                "cluster-query/v1",
                "identity" | "members" | "membership_status" | "enrollments"
            )
            | (
                "cluster-peer-auth/v1",
                "challenge" | "prove" | "authenticate"
            )
    )
}

fn authoritative_members(
    ctx: &NativeServiceContext,
    nodes: &consensus_network::ConsensusNodeRegistry,
) -> Result<ClusterMemberList, String> {
    authoritative_members_via(ctx, nodes, None::<&Arc<bmux_plugin::TypedServiceCaller>>)
}

/// [`authoritative_members`], forwarding a read this node cannot serve (it does not lead)
/// as `forwarder` when given. A request that arrived from a peer must forward as this
/// plugin (its activation caller): the peer's remote stream may not dial endpoints.
fn authoritative_members_via<C, F>(
    ctx: &C,
    nodes: &consensus_network::ConsensusNodeRegistry,
    forwarder: Option<&Arc<F>>,
) -> Result<ClusterMemberList, String>
where
    C: bmux_plugin::ServiceCaller + Clone + Send + Sync + 'static,
    F: bmux_plugin::ServiceCaller + Send + Sync + 'static,
{
    let local = local_members(ctx)?;
    let Some(cluster_id) = local.cluster_id.clone() else {
        return Ok(local);
    };
    let identity = load_or_create_node_identity(ctx)?;
    let local_member = local
        .members
        .iter()
        .find(|member| member.node_id == identity.node_id().to_string());
    if local_member.is_some_and(|member| {
        member.capabilities.consensus_role == ClusterConsensusRole::ObserverEdge
    }) {
        return Ok(local);
    }
    let runtime = tokio::runtime::Handle::try_current().map_err(|error| {
        format!("authoritative membership read requires the host runtime: {error}")
    })?;
    let view = tokio::task::block_in_place(|| {
        runtime.block_on(async {
            match forwarder {
                Some(forwarder) => {
                    consensus_network::ControlServiceHandle::new(
                        Arc::clone(forwarder),
                        *identity.node_id(),
                        nodes.clone(),
                    )
                    .read_linearizable_or_forward()
                    .await
                }
                None => {
                    consensus_network::ControlServiceHandle::new(
                        Arc::new(ctx.clone()),
                        *identity.node_id(),
                        nodes.clone(),
                    )
                    .read_linearizable_or_forward()
                    .await
                }
            }
        })
    })
    .map_err(|error| format!("authoritative membership read failed: {error:?}"))?;
    Ok(ClusterMemberList {
        cluster_id: Some(cluster_id),
        membership_epoch: view.membership_epoch,
        members: view.members,
    })
}

/// The control service of this node's consensus runtime, for workspace
/// administration served in this process.
fn workspace_control_handle(
    ctx: &NativeServiceContext,
    nodes: &consensus_network::ConsensusNodeRegistry,
) -> Result<consensus_network::ControlServiceHandle<NativeServiceContext>, String> {
    let identity = load_or_create_node_identity(ctx)?;
    if !nodes.contains(*identity.node_id())? {
        return Err(
            "this machine is not a cluster voter here; create or join a cluster first (`bmux cluster create <name>`)"
                .to_string(),
        );
    }
    Ok(consensus_network::ControlServiceHandle::new(
        Arc::new(ctx.clone()),
        *identity.node_id(),
        nodes.clone(),
    ))
}

fn service_peer_authentication_members(
    ctx: &NativeServiceContext,
    requested_node_id: &str,
    nodes: &consensus_network::ConsensusNodeRegistry,
) -> Result<Vec<ClusterMember>, String> {
    let identity = load_or_create_node_identity(ctx)?;
    let committed = nodes.clone().get(*identity.node_id()).map_or_else(
        |_| Ok(Vec::new()),
        |node| {
            node.read_stale_view()
                .map(|view| view.members)
                .map_err(|error| format!("committed membership read failed: {error:?}"))
        },
    )?;
    peer_authentication_members(
        ctx,
        committed,
        &identity.node_id().to_string(),
        requested_node_id,
    )
}

fn reconcile_consensus_members(
    ctx: &NativeServiceContext,
    req: &bmux_cluster_plugin_api::cluster_command::client::ConsensusReconcileMembersRequest,
    nodes: &consensus_network::ConsensusNodeRegistry,
    forwarder: Option<&Arc<bmux_plugin::TypedServiceCaller>>,
) -> Result<ClusterMemberList, String> {
    if req.authorization.action
        != bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAction::Add
    {
        return Err("membership reconciliation requires an add authorization".into());
    }
    apply_signed_voter_transition(ctx, &req.authorization, &req.members, nodes, forwarder)
}

/// Applies a signed voter transition where Raft requires it: at the leader.
///
/// This node applies it when it leads. Otherwise it forwards the transition to
/// the leader it knows (`cluster-peer-voter-change`, which never forwards
/// again) as `forwarder`; when it knows none, or the leader it forwarded to no
/// longer leads, it waits for the next leader and tries again. A transition
/// refused for want of a leader was not proposed, so trying again is safe.
fn apply_signed_voter_transition(
    ctx: &NativeServiceContext,
    authorization: &bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAuthorization,
    proposed: &[ClusterMember],
    nodes: &consensus_network::ConsensusNodeRegistry,
    forwarder: Option<&Arc<bmux_plugin::TypedServiceCaller>>,
) -> Result<ClusterMemberList, String> {
    use bmux_cluster_plugin_api::cluster_types::ControlServiceError;
    let identity = load_or_create_node_identity(ctx)?;
    let node = nodes
        .clone()
        .active(*identity.node_id())
        .map_err(|error| format!("consensus transition unavailable: {error:?}"))?;
    let handle = tokio::runtime::Handle::try_current().map_err(|error| error.to_string())?;
    let deadline = switchy_async::time::Instant::now() + consensus_runtime::QUORUM_WAIT;
    loop {
        let seen = node.status();
        let refused = match tokio::task::block_in_place(|| {
            handle.block_on(node.apply_voter_transition(authorization, proposed.to_vec()))
        }) {
            Ok(_) => return authoritative_members_via(ctx, nodes, forwarder),
            Err(consensus_runtime::VoterTransitionError::Failed(reason)) => return Err(reason),
            Err(consensus_runtime::VoterTransitionError::NotLeader(not_leader)) => not_leader,
        };
        if let (Some(endpoint), Some(forwarder)) = (refused.leader_endpoint.as_deref(), forwarder) {
            let mut leader = endpoint::EndpointDispatchClient::for_membership_transition(
                forwarder.as_ref(),
                endpoint,
            );
            let leader_answer = tokio::task::block_in_place(|| {
                handle.block_on(
                    bmux_cluster_plugin_api::cluster_peer_voter_change::client::apply(
                        &mut leader,
                        proposed.to_vec(),
                        authorization.clone(),
                    ),
                )
            })
            .map_err(|error| {
                format!("forwarding the voter change to the leader failed: {error}")
            })?;
            match leader_answer {
                // Membership is read here: a leader that removed itself no
                // longer hears who leads next.
                Ok(_) => return authoritative_members_via(ctx, nodes, Some(forwarder)),
                // That node stopped leading before it applied the change.
                Err(ControlServiceError::NotLeader { .. }) => {}
                Err(error) => {
                    return Err(format!("the leader refused the voter change: {error:?}"));
                }
            }
        }
        if !tokio::task::block_in_place(|| handle.block_on(node.await_new_leader(&seen, deadline)))
        {
            return Err(refused.to_string());
        }
    }
}

/// `cluster-peer-voter-change` `apply`: a member forwarded a signed voter change
/// to this node as its leader. Applied here or refused as `NotLeader`; never
/// forwarded again.
fn apply_forwarded_voter_transition(
    ctx: &NativeServiceContext,
    req: bmux_cluster_plugin_api::cluster_peer_voter_change::client::ApplyRequest,
    nodes: &consensus_network::ConsensusNodeRegistry,
) -> Result<
    bmux_cluster_plugin_api::cluster_types::VoterChangeAck,
    bmux_cluster_plugin_api::cluster_types::ControlServiceError,
> {
    use bmux_cluster_plugin_api::cluster_types::ControlServiceError;
    let internal = |reason: String| ControlServiceError::Internal { reason };
    let identity = load_or_create_node_identity(ctx).map_err(internal)?;
    let node = nodes
        .clone()
        .active(*identity.node_id())
        .map_err(|error| internal(format!("consensus transition unavailable: {error:?}")))?;
    let handle =
        tokio::runtime::Handle::try_current().map_err(|error| internal(error.to_string()))?;
    match tokio::task::block_in_place(|| {
        handle.block_on(node.apply_voter_transition(&req.authorization, req.members))
    }) {
        Ok(applied) => Ok(bmux_cluster_plugin_api::cluster_types::VoterChangeAck {
            leader_removed_itself: applied
                == consensus_runtime::VoterTransitionApplied::LeaderRemovedItself,
        }),
        Err(consensus_runtime::VoterTransitionError::NotLeader(not_leader)) => {
            Err(ControlServiceError::NotLeader {
                leader_node_id: not_leader.leader_id.map(|id| id.to_string()),
                leader_endpoint: not_leader.leader_endpoint,
            })
        }
        Err(consensus_runtime::VoterTransitionError::Failed(reason)) => Err(internal(reason)),
    }
}

fn remove_consensus_voter(
    ctx: &NativeServiceContext,
    req: &bmux_cluster_plugin_api::cluster_command::client::ConsensusRemoveVoterRequest,
    nodes: &consensus_network::ConsensusNodeRegistry,
    activation_caller: Option<&Arc<bmux_plugin::TypedServiceCaller>>,
) -> Result<ClusterMemberList, String> {
    if req.authorization.action
        != bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAction::Remove
    {
        return Err("voter removal requires a remove authorization".into());
    }
    // The departing voter asks over its remote stream, and may itself lead.
    let membership = authoritative_members_via(ctx, nodes, activation_caller)?;
    let proposed =
        consensus_membership::removal_plan(&membership.members, &req.authorization.target_node_id)?;
    apply_signed_voter_transition(ctx, &req.authorization, &proposed, nodes, activation_caller)
}

#[allow(clippy::too_many_lines)]
fn invoke_cluster_lifecycle_service(
    context: &NativeServiceContext,
    nodes: &consensus_network::ConsensusNodeRegistry,
    bootstrap: &Arc<tokio::sync::Mutex<()>>,
    preflight: &owned_vote_store::PreflightAdmission,
    activation_caller: Option<&Arc<bmux_plugin::TypedServiceCaller>>,
) -> ServiceResponse {
    bmux_plugin_sdk::route_service!(context, {
        "cluster-command/v1", "join" => |req: ClusterCommandJoinRequest, ctx| {
            let result = adopt_join_result(ctx, &req)
                .map_err(|error| ServiceResponse::error("join_failed", error))?;
            // Reach every member (and be reachable) before consensus starts.
            reconcile_member_trust_now(activation_caller, &result.member.node_id, &result.members);
            if result.member.capabilities.consensus_role == ClusterConsensusRole::Voter {
                // The node outlives this request: it holds activation services.
                let caller = activation_caller
                    .cloned()
                    .ok_or_else(|| ServiceResponse::error("join_failed", NO_ACTIVATION))?;
                let state_dir = PathBuf::from(&ctx.connection.state_dir);
                let handle = tokio::runtime::Handle::try_current()
                    .map_err(|error| ServiceResponse::error("join_failed", error.to_string()))?;
                tokio::task::block_in_place(|| {
                    handle.block_on(ensure_persistent_consensus_runtime(caller, state_dir, nodes.clone(), Arc::clone(bootstrap), preflight.clone()))
                })
                .map_err(|error| ServiceResponse::error("join_failed", error))?;
            }
            Ok(result)
        },
        "cluster-command/v1", "leave_prepare" => |(): (), ctx| {
            prepare_leave(ctx)
                .map_err(|error| ServiceResponse::error("leave_prepare_failed", error))
        },
        "cluster-command/v1", "leave" => |req: bmux_cluster_plugin_api::cluster_command::client::LeaveRequest, ctx| {
            let result = commit_leave(ctx, &req.leave_id)
                .map_err(|error| ServiceResponse::error("leave_failed", error))?;
            // No cluster identity remains: release every saved host and
            // device the cluster created on this machine.
            reconcile_member_trust_now(activation_caller, &result.node_id, &[]);
            Ok(result)
        },
        "cluster-command/v1", "accept_leave" => |req: ClusterCommandAcceptLeaveRequest, ctx| {
            let prospective = accept_leave_prepare(ctx, &req)
                .map_err(|error| ServiceResponse::error("accept_leave_failed", error))?;
            if let Ok(node) = nodes.clone().get(
                *load_or_create_node_identity(ctx)
                    .map_err(|error| ServiceResponse::error("accept_leave_failed", error))?
                    .node_id(),
            ) {
                let handle = tokio::runtime::Handle::try_current()
                    .map_err(|error| ServiceResponse::error("accept_leave_failed", error.to_string()))?;
                let principal_id = prospective.node_id.clone();
                tokio::task::block_in_place(|| {
                    handle.block_on(consensus_membership::publish_members(
                        node,
                        &principal_id,
                        [prospective],
                    ))
                })
                .map_err(|error| ServiceResponse::error("accept_leave_failed", error))?;
            }
            accept_leave(ctx, &req)
                .map_err(|error| ServiceResponse::error("accept_leave_failed", error))
        },
        "cluster-command/v1", "enrollment_token_create" => |req: ClusterCommandEnrollmentTokenCreateRequest, ctx| {
            create_enrollment_token(
                ctx,
                &req.request_id,
                &req.endpoint,
                req.ttl_ms,
                req.capabilities,
            )
                .map_err(|error| ServiceResponse::error("enrollment_token_create_failed", error))
        },
        "cluster-command/v1", "enrollment_revoke" => |req: ClusterCommandEnrollmentRevokeRequest, ctx| {
            revoke_enrollment(ctx, &req.enrollment_id)
                .map_err(|error| ServiceResponse::error("enrollment_revoke_failed", error))
        },
        "cluster-command/v1", "credential_rotate_prepare" => |(): (), ctx| {
            prepare_credential_rotation(ctx)
                .map_err(|error| ServiceResponse::error("credential_rotate_prepare_failed", error))
        },
        "cluster-command/v1", "credential_rotate_accept" => |req: ClusterCommandCredentialRotateAcceptRequest, ctx| {
            let result = accept_credential_rotation(ctx, &req.request)
                .map_err(|error| ServiceResponse::error("credential_rotate_accept_failed", error))?;
            if let Ok(node) = nodes.clone().get(
                *load_or_create_node_identity(ctx)
                    .map_err(|error| ServiceResponse::error("credential_rotate_accept_failed", error))?
                    .node_id(),
            ) {
                let principal_id = result.member.node_id.clone();
                let handle = tokio::runtime::Handle::try_current()
                    .map_err(|error| ServiceResponse::error("credential_rotate_accept_failed", error.to_string()))?;
                tokio::task::block_in_place(|| {
                    handle.block_on(consensus_membership::publish_members(
                        node,
                        &principal_id,
                        [result.member.clone()],
                    ))
                })
                .map_err(|error| ServiceResponse::error("credential_rotate_accept_failed", error))?;
            }
            Ok(result)
        },
        "cluster-command/v1", "credential_rotate_commit" => |req: ClusterCommandCredentialRotateCommitRequest, ctx| {
            commit_credential_rotation(ctx, &req.member)
                .map_err(|error| ServiceResponse::error("credential_rotate_commit_failed", error))
        },
        "cluster-command/v1", "member_revoke" => |req: ClusterCommandMemberRevokeRequest, ctx| {
            let result = revoke_member(ctx, &req.node_id)
                .map_err(|error| ServiceResponse::error("member_revoke_failed", error))?;
            if let Ok(node) = nodes.clone().get(
                *load_or_create_node_identity(ctx)
                    .map_err(|error| ServiceResponse::error("member_revoke_failed", error))?
                    .node_id(),
            ) {
                let principal_id = result.member.credential_issuer_node_id.clone();
                let handle = tokio::runtime::Handle::try_current()
                    .map_err(|error| ServiceResponse::error("member_revoke_failed", error.to_string()))?;
                tokio::task::block_in_place(|| {
                    handle.block_on(consensus_membership::publish_members(
                        node,
                        &principal_id,
                        [result.member.clone()],
                    ))
                })
                .map_err(|error| ServiceResponse::error("member_revoke_failed", error))?;
            }
            Ok(result)
        },
        "cluster-command/v1", "consensus_reconcile" => |(): (), ctx| {
            let identity = load_or_create_node_identity(ctx)
                .map_err(|error| ServiceResponse::error("consensus_reconcile_failed", error))?;
            let node_id = *identity.node_id();
            let nodes = nodes.clone();
            let handle = tokio::runtime::Handle::try_current()
                .map_err(|error| ServiceResponse::error("consensus_reconcile_failed", error.to_string()))?;
            let membership = authoritative_members(ctx, &nodes)
                .map_err(|error| ServiceResponse::error("consensus_reconcile_failed", error))?;
            tokio::task::block_in_place(|| {
                handle.block_on(consensus_membership::reconcile_members(
                    membership.members.clone(),
                    node_id,
                    &nodes,
                ))
            })
            .map_err(|error| ServiceResponse::error("consensus_reconcile_failed", error))?;
            let node = nodes.get(node_id)
                .map_err(|error| ServiceResponse::error("consensus_reconcile_failed", error))?;
            tokio::task::block_in_place(|| {
                handle.block_on(consensus_membership::publish_members(
                    node,
                    &identity.node_id().to_string(),
                    membership.members,
                ))
            })
            .map_err(|error| ServiceResponse::error("consensus_reconcile_failed", error))?;
            authoritative_members(ctx, &nodes)
                .map_err(|error| ServiceResponse::error("consensus_reconcile_failed", error))
        },
        "cluster-command/v1", "consensus_reconcile_members" => |req: bmux_cluster_plugin_api::cluster_command::client::ConsensusReconcileMembersRequest, ctx| {
            // A peer asks over its remote stream.
            reconcile_consensus_members(ctx, &req, nodes, activation_caller)
                .map_err(|error| ServiceResponse::error("consensus_reconcile_failed", error))
        },
        "cluster-peer-voter-change/v1", "apply" => |req: bmux_cluster_plugin_api::cluster_peer_voter_change::client::ApplyRequest, ctx| {
            Ok::<_, ServiceResponse>(apply_forwarded_voter_transition(ctx, req, nodes))
        },
        "cluster-command/v1", "consensus_remove_voter" => |req: bmux_cluster_plugin_api::cluster_command::client::ConsensusRemoveVoterRequest, ctx| {
            remove_consensus_voter(ctx, &req, nodes, activation_caller)
                .map_err(|error| ServiceResponse::error("consensus_remove_voter_failed", error))
        },
        "cluster-command/v1", "redeem_enrollment" => |req: ClusterCommandRedeemEnrollmentRequest, ctx| {
            let mut result = redeem_enrollment(ctx, &req)
                .map_err(|error| ServiceResponse::error("redeem_enrollment_failed", error))?;
            if let Ok(node) = nodes.clone().get(
                *load_or_create_node_identity(ctx)
                    .map_err(|error| ServiceResponse::error("redeem_enrollment_failed", error))?
                    .node_id(),
            ) {
                let handle = tokio::runtime::Handle::try_current()
                    .map_err(|error| ServiceResponse::error("redeem_enrollment_failed", error.to_string()))?;
                if result.member.capabilities.consensus_role != ClusterConsensusRole::Voter {
                    tokio::task::block_in_place(|| {
                        handle.block_on(consensus_membership::publish_members(
                            node,
                            &result.identity.node_id,
                            result.members.clone(),
                        ))
                    })
                    .map_err(|error| ServiceResponse::error("redeem_enrollment_failed", error))?;
                }
            }
            if result.member.capabilities.consensus_role == ClusterConsensusRole::Voter {
                let committed = authoritative_members(ctx, nodes)
                    .map_err(|error| ServiceResponse::error("redeem_enrollment_failed", error))?;
                let epoch = committed.membership_epoch.as_deref().ok_or_else(||
                    ServiceResponse::error("redeem_enrollment_failed", "committed membership epoch unavailable"))?;
                let identity = load_or_create_node_identity(ctx)
                    .map_err(|error| ServiceResponse::error("redeem_enrollment_failed", error))?;
                let mut proposed = committed.members.clone();
                if let Some(existing) = proposed.iter().find(|member| member.node_id == result.member.node_id) {
                    if existing != &result.member {
                        return Err(ServiceResponse::error("redeem_enrollment_failed", "enrollment retry conflicts with committed member"));
                    }
                    // A fresh signed exact-plan acknowledgement handles a lost
                    // success response without reusing an old transition proof.
                } else {
                    proposed.push(result.member.clone());
                }
                let authorization = consensus_membership::authorize_voter_change(
                    &result.member.cluster_id,
                    bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAction::Add,
                    &result.member.node_id, &identity, epoch, &committed.members, &proposed,
                ).map_err(|error| ServiceResponse::error("redeem_enrollment_failed", error))?;
                consensus_membership::verify_voter_change_authorization(
                    &authorization, &result.member.cluster_id, epoch, &committed.members, &proposed,
                ).map_err(|error| ServiceResponse::error("redeem_enrollment_failed", error))?;
                result.members = proposed;
                result.voter_authorization = Some(authorization);
            }
            // The issuer reaches the joiner (and admits its device) before
            // the joiner asks to be promoted.
            reconcile_member_trust_now(activation_caller, &result.identity.node_id, &result.members);
            Ok(result)
        },
        "cluster-command/v1", "init" => |req: bmux_cluster_plugin_api::cluster_command::client::InitRequest, ctx| {
            // Without a connections host (for example a server that never
            // hosts) the member record has no transport; members then need
            // saved hosts for it by hand.
            let transport = match tokio::runtime::Handle::try_current()
                .map_err(|error| error.to_string())
                .and_then(|handle| {
                    tokio::task::block_in_place(|| handle.block_on(member_trust::local_transport(ctx)))
                }) {
                Ok((transport, _)) => Some(transport),
                Err(error) => {
                    switchy_log::debug!(%error, "cluster init without a transport identity");
                    None
                }
            };
            let identity = initialize_cluster(ctx, req.name.as_deref(), transport)
                .map_err(|error| ServiceResponse::error("cluster_init_failed", error))?;
            let endpoint = req.endpoint.or(
                configured_consensus_endpoint(ctx.settings.as_ref())
                    .map_err(|error| ServiceResponse::error("cluster_init_failed", error))?
            );
            if let Some(endpoint) = endpoint {
                configure_local_consensus_endpoint(ctx, Some(&endpoint))
                    .map_err(|error| ServiceResponse::error("cluster_init_failed", error))?;
                // This node reaches itself by its endpoint, over the local socket.
                let local = local_members(ctx)
                    .map_err(|error| ServiceResponse::error("cluster_init_failed", error))?;
                reconcile_member_trust_now(activation_caller, &identity.node_id, &local.members);
                // The node outlives this request: it holds activation services.
                let caller = activation_caller
                    .cloned()
                    .ok_or_else(|| ServiceResponse::error("cluster_init_failed", NO_ACTIVATION))?;
                let state_dir = PathBuf::from(&ctx.connection.state_dir);
                let handle = tokio::runtime::Handle::try_current()
                    .map_err(|error| ServiceResponse::error("cluster_init_failed", error.to_string()))?;
                tokio::task::block_in_place(|| {
                    handle.block_on(ensure_persistent_consensus_runtime(caller, state_dir, nodes.clone(), Arc::clone(bootstrap), preflight.clone()))
                })
                .map_err(|error| ServiceResponse::error("cluster_init_failed", error))?;
            }
            Ok(identity)
        },
        "cluster-workspace-command/v1", "create" => |req: bmux_cluster_plugin_api::cluster_workspace_command::client::CreateRequest, ctx| {
            let handle = workspace_control_handle(ctx, nodes)
                .map_err(|error| ServiceResponse::error("workspace_create_failed", error))?;
            let runtime = tokio::runtime::Handle::try_current()
                .map_err(|error| ServiceResponse::error("workspace_create_failed", error.to_string()))?;
            Ok::<_, ServiceResponse>(tokio::task::block_in_place(|| {
                runtime.block_on(workspace_service::create(&handle, &req.name, req.launch))
            }))
        },
        "cluster-workspace-state/v1", "list" => |(): (), ctx| {
            let handle = workspace_control_handle(ctx, nodes)
                .map_err(|error| ServiceResponse::error("workspace_list_failed", error))?;
            let runtime = tokio::runtime::Handle::try_current()
                .map_err(|error| ServiceResponse::error("workspace_list_failed", error.to_string()))?;
            Ok::<_, ServiceResponse>(tokio::task::block_in_place(|| {
                runtime.block_on(workspace_service::list(&handle))
            }))
        },
        "cluster-query/v1", "identity" => |(): (), ctx| {
            current_node_identity(ctx)
                .map_err(|error| ServiceResponse::error("identity_failed", error))
        },
        "cluster-query/v1", "members" => |(): (), ctx| {
            authoritative_members(ctx, nodes)
                .map_err(|error| ServiceResponse::error("members_failed", error))
        },
        "cluster-query/v1", "membership_status" => |(): (), ctx| {
            let membership = authoritative_members(ctx, nodes)
                .map_err(|error| ServiceResponse::error("membership_status_failed", error))?;
            membership_status_for_members(ctx, &membership.members)
                .map_err(|error| ServiceResponse::error("membership_status_failed", error))
        },
        "cluster-query/v1", "enrollments" => |(): (), ctx| {
            list_enrollments(ctx)
                .map_err(|error| ServiceResponse::error("enrollments_failed", error))
        },
        "cluster-peer-auth/v1", "challenge" => |req: ClusterPeerChallengeRequest, ctx| {
            let members = service_peer_authentication_members(ctx, &req.claimant_node_id, nodes)
                .map_err(|error| ServiceResponse::error("peer_auth_challenge_failed", error))?;
            create_peer_auth_challenge_for_members(ctx, &req, &members)
                .map_err(|error| ServiceResponse::error("peer_auth_challenge_failed", error))
        },
        "cluster-peer-auth/v1", "prove" => |req: ClusterPeerProveRequest, ctx| {
            create_peer_auth_proof(ctx, req.challenge)
                .map_err(|error| ServiceResponse::error("peer_auth_proof_failed", error))
        },
        "cluster-peer-auth/v1", "authenticate" => |req: ClusterPeerAuthenticateRequest, ctx| {
            let members = service_peer_authentication_members(ctx, &req.proof.claimant_node_id, nodes)
                .map_err(|error| ServiceResponse::error("peer_authentication_failed", error))?;
            authenticate_peer_for_members(ctx, &req, &members)
                .map_err(|error| ServiceResponse::error("peer_authentication_failed", error))
        },
    })
}

/// Definition for a one-command instance.
///
/// It serves the command and its activation like the bundled definition, but
/// never starts the persistent consensus runtime, which only the server's
/// long-lived instance owns.
///
/// # Errors
/// Returns an error if the embedded declaration is invalid.
pub fn command_scoped_plugin_definition()
-> bmux_plugin_sdk::Result<bmux_plugin_sdk::definition::PluginDefinition> {
    bmux_plugin_sdk::author::definition::<ClusterPlugin>(
        crate::declaration::PLUGIN_MANIFEST,
        crate::declaration::SERVICE_CONTRACTS,
        |_| {
            Ok(ClusterPlugin {
                command_scoped: true,
                ..ClusterPlugin::default()
            })
        },
    )
    .map_err(|error| bmux_plugin_sdk::PluginError::ServiceProtocol {
        details: error.message,
    })
}

// The one definition both bundling and generated dynamic packaging use:
// fresh default author state per created instance.
bmux_plugin_sdk::plugin!(ClusterPlugin);

/// Constructor-injected consensus authority. The supplied registry must belong
/// to this runtime scope; it is not reconstructed from a logical plugin ID.
/// # Panics
/// Panics if the embedded plugin declaration is rejected.
#[must_use]
pub fn plugin_definition_with_nodes(
    nodes: consensus_network::ConsensusNodeRegistry,
) -> bmux_plugin_sdk::definition::PluginDefinition {
    bmux_plugin_sdk::author::definition::<ClusterPlugin>(
        crate::declaration::PLUGIN_MANIFEST,
        crate::declaration::SERVICE_CONTRACTS,
        move |_| {
            Ok(ClusterPlugin {
                nodes: nodes.clone(),
                ..ClusterPlugin::default()
            })
        },
    )
    .expect("embedded cluster declaration must be valid")
}
#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin_sdk::{
        ApiVersion, HostConnectionInfo, HostMetadata, HostScope, ProviderId, RegisteredService,
        ServiceRequest,
    };
    use std::fs;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};
    use switchy_uuid::Uuid;

    #[test]
    fn node_id_is_canonical_copyable_and_cryptographically_valid() {
        let secret = iroh::SecretKey::generate();
        let node_id = NodeId::from_secret_key(&secret);
        let encoded = node_id.to_string();
        assert_eq!(encoded.parse::<NodeId>().unwrap(), node_id);
        assert_eq!(node_id.public_key().unwrap(), secret.public());
        assert_eq!(NodeId::from_bytes(*node_id.as_bytes()), node_id);
        assert_eq!(NodeId::default(), NodeId::from(0));
        assert!("node:not-a-key".parse::<NodeId>().is_err());
    }

    #[derive(Default)]
    struct FakeRuntime {
        inner: Mutex<FakeRuntimeState>,
    }

    #[derive(Default)]
    struct FakeRuntimeState {
        next_id: u128,
        sessions: Vec<SessionSummary>,
        selected_session: Option<Uuid>,
        panes: Vec<PaneSummary>,
        storage: BTreeMap<String, Vec<u8>>,
        health: BTreeMap<String, bool>,
        health_sequences: BTreeMap<String, Vec<bool>>,
        launch_fail_targets: BTreeSet<String>,
        close_fail_panes: BTreeSet<Uuid>,
        fail_storage_key_once: Option<String>,
    }

    impl FakeRuntime {
        fn set_health(&self, target: &str, healthy: bool) {
            let mut guard = self.inner.lock().expect("runtime lock poisoned");
            guard.health.insert(target.to_string(), healthy);
        }

        fn fail_launch_for(&self, target: &str) {
            let mut guard = self.inner.lock().expect("runtime lock poisoned");
            guard.launch_fail_targets.insert(target.to_string());
        }

        fn set_health_sequence(&self, target: &str, statuses: Vec<bool>) {
            let mut guard = self.inner.lock().expect("runtime lock poisoned");
            guard.health_sequences.insert(target.to_string(), statuses);
        }

        fn fail_close_for_pane(&self, pane_id: Uuid) {
            let mut guard = self.inner.lock().expect("runtime lock poisoned");
            guard.close_fail_panes.insert(pane_id);
        }

        fn storage_value(&self, key: &str) -> Option<Vec<u8>> {
            self.inner
                .lock()
                .expect("runtime lock poisoned")
                .storage
                .get(key)
                .cloned()
        }

        fn fail_storage_key_once(&self, key: &str) {
            self.inner
                .lock()
                .expect("runtime lock poisoned")
                .fail_storage_key_once = Some(key.to_string());
        }

        fn set_storage_value(&self, key: &str, value: Vec<u8>) {
            self.inner
                .lock()
                .expect("runtime lock poisoned")
                .storage
                .insert(key.to_string(), value);
        }

        fn add_pane(&self, name: Option<String>, focused: bool) -> Uuid {
            let mut guard = self.inner.lock().expect("runtime lock poisoned");
            let pane_id = next_test_uuid(&mut guard.next_id);
            let index = u32::try_from(guard.panes.len() + 1).expect("pane index should fit u32");
            if focused {
                for pane in &mut guard.panes {
                    pane.focused = false;
                }
            }
            guard.panes.push(PaneSummary {
                id: pane_id,
                index,
                name,
                focused,
            });
            pane_id
        }
    }

    // The host operations of a launch, answered at once: inherent, so the
    // tests call them synchronously; `LaunchOps` hands them to launches.
    // They keep the fallible signatures of the host operations they stand
    // in for, even where the fake never fails.
    #[allow(clippy::unnecessary_wraps)]
    impl FakeRuntime {
        fn session_list(&self) -> Result<SessionListResponse, String> {
            let guard = self.inner.lock().expect("runtime lock poisoned");
            Ok(SessionListResponse {
                sessions: guard.sessions.clone(),
            })
        }

        fn session_create(
            &self,
            request: &SessionCreateRequest,
        ) -> Result<SessionCreateResponse, String> {
            let mut guard = self.inner.lock().expect("runtime lock poisoned");
            let id = next_test_uuid(&mut guard.next_id);
            guard.sessions.push(SessionSummary {
                id,
                name: request.name.clone(),
                client_count: 1,
            });
            guard.selected_session = Some(id);
            drop(guard);
            Ok(SessionCreateResponse {
                id,
                name: request.name.clone(),
            })
        }

        fn session_select(
            &self,
            request: &SessionSelectRequest,
        ) -> Result<SessionSelectResponse, String> {
            let mut guard = self.inner.lock().expect("runtime lock poisoned");
            let session_id = match &request.selector {
                SessionSelector::ById(id) => *id,
                SessionSelector::ByName(name) => guard
                    .sessions
                    .iter()
                    .find(|session| session.name.as_deref() == Some(name.as_str()))
                    .map(|session| session.id)
                    .ok_or_else(|| format!("unknown session '{name}'"))?,
            };
            guard.selected_session = Some(session_id);
            Ok(SessionSelectResponse {
                session_id,
                attach_token: next_test_uuid(&mut guard.next_id),
                expires_at_epoch_ms: 0,
            })
        }

        fn pane_list(&self, _request: &PaneListRequest) -> Result<PaneListResponse, String> {
            let guard = self.inner.lock().expect("runtime lock poisoned");
            Ok(PaneListResponse {
                panes: guard.panes.clone(),
            })
        }

        fn pane_launch(&self, request: &PaneLaunchRequest) -> Result<PaneLaunchResponse, String> {
            let mut guard = self.inner.lock().expect("runtime lock poisoned");
            let target = request
                .command
                .args
                .get(1)
                .cloned()
                .unwrap_or_else(|| "unknown".to_string());
            if guard.launch_fail_targets.contains(&target) {
                return Err(format!("simulated launch failure for '{target}'"));
            }
            let id = next_test_uuid(&mut guard.next_id);
            for pane in &mut guard.panes {
                pane.focused = false;
            }
            let index = u32::try_from(guard.panes.len() + 1).expect("pane index should fit u32");
            guard.panes.push(PaneSummary {
                id,
                index,
                name: request.name.clone(),
                focused: true,
            });

            let session_id = match request.session.as_ref() {
                Some(SessionSelector::ById(id)) => *id,
                Some(SessionSelector::ByName(name)) => guard
                    .sessions
                    .iter()
                    .find(|session| session.name.as_deref() == Some(name.as_str()))
                    .map(|session| session.id)
                    .ok_or_else(|| format!("unknown session '{name}'"))?,
                None => guard
                    .selected_session
                    .or_else(|| guard.sessions.first().map(|session| session.id))
                    .unwrap_or_else(|| next_test_uuid(&mut guard.next_id)),
            };
            drop(guard);

            Ok(PaneLaunchResponse { id, session_id })
        }

        fn pane_close(&self, request: &PaneCloseRequest) -> Result<PaneCloseResponse, String> {
            let mut guard = self.inner.lock().expect("runtime lock poisoned");
            let target_id = match request.target.as_ref().unwrap_or(&PaneSelector::Active) {
                PaneSelector::ById(id) => *id,
                PaneSelector::ByIndex(index) => guard
                    .panes
                    .iter()
                    .find(|pane| pane.index == *index)
                    .map(|pane| pane.id)
                    .ok_or_else(|| format!("pane index '{index}' not found"))?,
                PaneSelector::Active => guard
                    .panes
                    .iter()
                    .find(|pane| pane.focused)
                    .map(|pane| pane.id)
                    .ok_or_else(|| "no active pane".to_string())?,
            };
            if guard.close_fail_panes.contains(&target_id) {
                return Err(format!("simulated close failure for pane '{target_id}'"));
            }
            guard.panes.retain(|pane| pane.id != target_id);
            if guard.panes.iter().all(|pane| !pane.focused)
                && let Some(first) = guard.panes.first_mut()
            {
                first.focused = true;
            }
            Ok(PaneCloseResponse {
                id: target_id,
                session_id: guard.selected_session.unwrap_or(target_id),
                session_closed: false,
            })
        }
    }

    impl LaunchOps for FakeRuntime {
        fn durable_mutation(&self) -> Result<crate::durable_storage::MutationGuard, String> {
            ClusterRuntimeOps::durable_mutation(self)
        }
        fn probe_member(
            &self,
            probe: HealthProbe,
            target: &str,
        ) -> impl std::future::Future<Output = Result<(), String>> + Send {
            std::future::ready(ClusterRuntimeOps::probe_member(self, probe, target))
        }
        fn session_list(
            &self,
        ) -> impl std::future::Future<Output = Result<SessionListResponse, String>> + Send {
            std::future::ready(Self::session_list(self))
        }
        fn session_create(
            &self,
            request: &SessionCreateRequest,
        ) -> impl std::future::Future<Output = Result<SessionCreateResponse, String>> + Send
        {
            std::future::ready(Self::session_create(self, request))
        }
        fn session_select(
            &self,
            request: &SessionSelectRequest,
        ) -> impl std::future::Future<Output = Result<SessionSelectResponse, String>> + Send
        {
            std::future::ready(Self::session_select(self, request))
        }
        fn pane_list(
            &self,
            request: &PaneListRequest,
        ) -> impl std::future::Future<Output = Result<PaneListResponse, String>> + Send {
            std::future::ready(Self::pane_list(self, request))
        }
        fn pane_launch(
            &self,
            request: &PaneLaunchRequest,
        ) -> impl std::future::Future<Output = Result<PaneLaunchResponse, String>> + Send {
            std::future::ready(Self::pane_launch(self, request))
        }
        fn pane_close(
            &self,
            request: &PaneCloseRequest,
        ) -> impl std::future::Future<Output = Result<PaneCloseResponse, String>> + Send {
            std::future::ready(Self::pane_close(self, request))
        }
        fn read_storage(
            &self,
            request: &StorageGetRequest,
        ) -> Result<bmux_plugin_sdk::StorageGetResponse, String> {
            ClusterRuntimeOps::storage_get(self, request)
        }
        fn write_storage(&self, request: &StorageSetRequest) -> Result<(), String> {
            ClusterRuntimeOps::storage_set(self, request)
        }
    }

    impl ClusterRuntimeOps for FakeRuntime {
        fn saved_hosts(&self) -> Result<BTreeSet<String>, String> {
            Ok(self
                .inner
                .lock()
                .expect("runtime lock poisoned")
                .health
                .keys()
                .cloned()
                .collect())
        }

        fn probe_member(&self, _: HealthProbe, target: &str) -> Result<(), String> {
            let healthy = {
                let mut guard = self.inner.lock().expect("runtime lock poisoned");
                if let Some(sequence) = guard.health_sequences.get_mut(target)
                    && let Some(next) = sequence.first().copied()
                {
                    sequence.remove(0);
                    next
                } else {
                    guard.health.get(target).copied().unwrap_or(false)
                }
            };
            if healthy {
                Ok(())
            } else {
                Err("member did not answer".to_string())
            }
        }

        fn storage_get(
            &self,
            request: &StorageGetRequest,
        ) -> Result<bmux_plugin_sdk::StorageGetResponse, String> {
            let guard = self.inner.lock().expect("runtime lock poisoned");
            Ok(bmux_plugin_sdk::StorageGetResponse {
                value: guard.storage.get(request.key.as_str()).cloned(),
            })
        }

        fn storage_set(&self, request: &StorageSetRequest) -> Result<(), String> {
            let mut guard = self.inner.lock().expect("runtime lock poisoned");
            if guard.fail_storage_key_once.as_deref() == Some(request.key.as_str()) {
                guard.fail_storage_key_once = None;
                return Err(format!(
                    "injected storage failure for {}",
                    request.key.as_str()
                ));
            }
            guard
                .storage
                .insert(request.key.to_string(), request.value.clone());
            drop(guard);
            Ok(())
        }
    }

    fn next_test_uuid(counter: &mut u128) -> Uuid {
        *counter += 1;
        Uuid::from_u128(*counter)
    }

    fn complete_test_join(issuer: &FakeRuntime, joiner: &FakeRuntime, request_id: &str) {
        let token =
            create_enrollment_token(issuer, request_id, "issuer", Some(60_000), None).unwrap();
        let signed = decode_and_verify_enrollment_token(&token.token, now_unix_ms()).unwrap();
        let request = enrollment_request(joiner, &signed, token.token.clone(), None);
        let result = redeem_enrollment(issuer, &request).unwrap();
        adopt_join_result(
            joiner,
            &ClusterCommandJoinRequest {
                token: token.token,
                issuer: "issuer".to_string(),
                enrollment_result: result,
            },
        )
        .unwrap();
    }

    #[test]
    fn join_retry_reconstructs_pending_handshake_after_local_storage_failure() {
        let issuer = FakeRuntime::default();
        load_or_create_node_identity(&issuer).unwrap();
        initialize_cluster(&issuer, None, None).unwrap();
        let joiner = FakeRuntime::default();
        let token =
            create_enrollment_token(&issuer, "join-storage-retry", "issuer", Some(60_000), None)
                .unwrap();
        let signed = decode_and_verify_enrollment_token(&token.token, now_unix_ms()).unwrap();
        let enrollment = redeem_enrollment(
            &issuer,
            &enrollment_request(&joiner, &signed, token.token.clone(), None),
        )
        .unwrap();
        let join = ClusterCommandJoinRequest {
            token: token.token,
            issuer: "issuer".to_string(),
            enrollment_result: enrollment,
        };

        joiner.fail_storage_key_once(PENDING_JOIN_STORAGE_KEY);
        assert!(
            adopt_join_result(&joiner, &join)
                .unwrap_err()
                .contains("injected storage failure")
        );
        assert!(load_cluster_id(&joiner).unwrap().is_some());
        assert!(
            joiner
                .storage_get(&StorageGetRequest::new(
                    bmux_plugin_sdk::StorageKey::new(PENDING_JOIN_STORAGE_KEY).unwrap(),
                ))
                .unwrap()
                .value
                .is_none()
        );

        let retried = adopt_join_result(&joiner, &join).unwrap();
        assert_eq!(
            retried.member.node_id,
            load_node_identity(&joiner)
                .unwrap()
                .unwrap()
                .node_id()
                .to_string()
        );
        assert!(
            joiner
                .storage_get(&StorageGetRequest::new(
                    bmux_plugin_sdk::StorageKey::new(PENDING_JOIN_STORAGE_KEY).unwrap(),
                ))
                .unwrap()
                .value
                .is_some()
        );
    }

    fn enrollment_request(
        joiner: &FakeRuntime,
        token: &SignedEnrollmentToken,
        token_text: String,
        endpoint: Option<String>,
    ) -> ClusterCommandRedeemEnrollmentRequest {
        let identity = load_or_create_node_identity(joiner).unwrap();
        let protocol = current_protocol_offer();
        let possession_signature =
            create_enrollment_possession_proof(joiner, token, endpoint.clone(), None, &protocol)
                .unwrap();
        ClusterCommandRedeemEnrollmentRequest {
            token: token_text,
            node_id: identity.node_id().to_string(),
            public_key: identity.public_key().to_string(),
            endpoint,
            transport: None,
            protocol,
            possession_signature,
        }
    }

    struct ServiceTestConfigDir {
        dir: std::path::PathBuf,
    }

    impl ServiceTestConfigDir {
        fn create() -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos());
            let dir = std::env::temp_dir().join(format!(
                "bmux-cluster-plugin-service-tests-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("service test config dir should be created");
            let config = "";
            fs::write(dir.join("bmux.toml"), config)
                .expect("service test config should be written");
            Self { dir }
        }
    }

    impl Drop for ServiceTestConfigDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn service_test_context_from_payload(
        config_dir: &str,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
        settings: Option<bmux_toml::Value>,
    ) -> NativeServiceContext {
        let kind = if interface_id == "cluster-command/v1" {
            ServiceKind::Command
        } else {
            ServiceKind::Query
        };
        let capability = if interface_id == "cluster-command/v1" {
            "bmux.server_clusters.write"
        } else {
            "bmux.server_clusters.read"
        };

        NativeServiceContext {
            plugin_id: "bmux.cluster".to_string(),
            request: ServiceRequest {
                caller_plugin_id: "test.caller".to_string(),
                service: RegisteredService {
                    capability: HostScope::new(capability).expect("capability should parse"),
                    kind,
                    interface_id: interface_id.to_string(),
                    provider: ProviderId::Plugin("bmux.cluster".to_string()),
                },
                operation: operation.to_string(),
                payload,
            },
            required_capabilities: vec![
                "bmux.commands".to_string(),
                "bmux.panes.write".to_string(),
                "bmux.sessions.read".to_string(),
                "bmux.sessions.write".to_string(),
                "bmux.storage".to_string(),
            ],
            provided_capabilities: vec![
                "bmux.server_clusters.read".to_string(),
                "bmux.server_clusters.write".to_string(),
            ],
            services: Vec::new(),
            available_capabilities: Vec::new(),
            enabled_plugins: vec!["bmux.cluster".to_string()],
            plugin_search_roots: Vec::new(),
            host: HostMetadata {
                product_name: "bmux".to_string(),
                product_version: "0.1.0".to_string(),
                plugin_api_version: ApiVersion::new(1, 0),
                plugin_abi_version: ApiVersion::new(1, 0),
            },
            connection: HostConnectionInfo {
                config_dir: config_dir.to_string(),
                config_dir_candidates: vec![config_dir.to_string()],
                runtime_dir: config_dir.to_string(),
                data_dir: config_dir.to_string(),
                state_dir: config_dir.to_string(),
            },
            settings,
            plugin_settings_map: BTreeMap::new(),
            caller_client_id: None,
            cancellation: bmux_plugin_sdk::CancellationToken::default(),
            host_kernel_bridge: None,
            host_service_port: None,
        }
    }

    fn service_test_context<T: Serialize>(
        config_dir: &str,
        interface_id: &str,
        operation: &str,
        request: &T,
        settings: Option<bmux_toml::Value>,
    ) -> NativeServiceContext {
        let payload = bmux_plugin_sdk::encode_service_message(request)
            .expect("service request should encode");
        service_test_context_from_payload(config_dir, interface_id, operation, payload, settings)
    }

    fn cluster_settings_value() -> bmux_toml::Value {
        bmux_toml::from_str("[clusters.prod]\ntargets=['db-a','db-b']\n")
            .expect("cluster settings should parse")
    }

    struct ServiceTestHarness {
        fixture: ServiceTestConfigDir,
        plugin: ClusterPlugin,
    }

    impl ServiceTestHarness {
        fn new() -> Self {
            Self {
                fixture: ServiceTestConfigDir::create(),
                plugin: ClusterPlugin::default(),
            }
        }

        fn invoke<T: Serialize>(
            &self,
            interface_id: &str,
            operation: &str,
            request: &T,
        ) -> ServiceResponse {
            let _origin = provenance_router(bmux_plugin::StreamOrigin::Local);
            let context = service_test_context(
                self.fixture
                    .dir
                    .to_str()
                    .expect("config path should be utf-8"),
                interface_id,
                operation,
                request,
                Some(cluster_settings_value()),
            );
            self.plugin.invoke_service(&context)
        }

        fn expect_error_code<T: Serialize>(
            &self,
            interface_id: &str,
            operation: &str,
            request: &T,
            expected_code: &str,
        ) {
            let response = self.invoke(interface_id, operation, request);
            let error = response.error.expect("service call should fail");
            assert_eq!(error.code, expected_code);
        }
    }

    #[test]
    fn durable_identity_ids_are_canonical_and_cryptographically_bound() {
        let runtime = FakeRuntime::default();
        let first_node = load_or_create_node_identity(&runtime).expect("create node identity");
        let second_node = load_or_create_node_identity(&runtime).expect("reload node identity");
        assert_eq!(first_node.node_id(), second_node.node_id());
        assert_eq!(first_node.public_key(), second_node.public_key());
        assert_eq!(
            first_node.node_id().to_string(),
            format!("node:{}", first_node.public_key())
        );
        assert_eq!(
            first_node
                .node_id()
                .to_string()
                .parse::<NodeId>()
                .expect("parse node id"),
            *first_node.node_id()
        );

        assert_eq!(load_cluster_id(&runtime).unwrap(), None);
        let initialized = initialize_cluster(&runtime, None, None).expect("initialize cluster");
        let cluster_text = initialized.cluster_id.clone().expect("cluster id");
        let first_cluster = cluster_text.parse::<ClusterId>().expect("parse cluster id");
        let second = initialize_cluster(&runtime, None, None).expect("reload initialized cluster");
        assert_eq!(second.cluster_id.as_deref(), Some(cluster_text.as_str()));
        assert_eq!(load_cluster_id(&runtime).unwrap(), Some(first_cluster));
        assert_eq!(initialized.node_id, first_node.node_id().to_string());
        assert_eq!(initialized.public_key, first_node.public_key().to_string());
        assert_eq!(initialized.capabilities, Some(initializer_capabilities()));
        let members = local_members(&runtime).unwrap();
        assert_eq!(members.members.len(), 1);
        assert_eq!(members.members[0].capabilities, initializer_capabilities());
    }

    #[test]
    fn advertised_endpoints_reject_local_malformed_duplicate_and_voter_rewrites() {
        let issuer = FakeRuntime::default();
        load_or_create_node_identity(&issuer).unwrap();
        initialize_cluster(&issuer, None, None).unwrap();
        for endpoint in [
            "",
            "local",
            "local://socket",
            "memory://node",
            "bmux://share",
            "tls://",
            "tls://host:bad",
            "tls://host/path",
            "ssh://user@",
            "iroh://not-a-key",
            "bad/path",
        ] {
            assert!(
                create_enrollment_token(&issuer, "invalid-endpoint", endpoint, Some(60_000), None)
                    .is_err(),
                "endpoint {endpoint:?} should be rejected"
            );
        }

        configure_local_consensus_endpoint(&issuer, Some("tls://issuer.example:7443")).unwrap();
        assert!(
            configure_local_consensus_endpoint(&issuer, Some("tls://other.example:7443"))
                .unwrap_err()
                .contains("explicit membership transition")
        );

        let token = create_enrollment_token(
            &issuer,
            "duplicate-endpoint",
            "tls://issuer.example:7443",
            Some(60_000),
            None,
        )
        .unwrap();
        let signed = decode_and_verify_enrollment_token(&token.token, now_unix_ms()).unwrap();
        let joiner = FakeRuntime::default();
        let duplicate = enrollment_request(
            &joiner,
            &signed,
            token.token,
            Some("tls://issuer.example:7443".to_string()),
        );
        assert!(
            redeem_enrollment(&issuer, &duplicate)
                .unwrap_err()
                .contains("already assigned")
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn enrollment_rotation_revocation_and_member_revocation_fail_closed() {
        let issuer = FakeRuntime::default();
        let issuer_identity = load_or_create_node_identity(&issuer).unwrap();
        initialize_cluster(&issuer, None, None).unwrap();
        let joiner = FakeRuntime::default();
        let joiner_identity = load_or_create_node_identity(&joiner).unwrap();

        let revoked_token =
            create_enrollment_token(&issuer, "request-revoke", "issuer", Some(60_000), None)
                .unwrap();
        let revoked_signed =
            decode_and_verify_enrollment_token(&revoked_token.token, now_unix_ms()).unwrap();
        let enrollment_id = revoked_signed.claims.nonce.clone();
        assert_eq!(
            list_enrollments(&issuer).unwrap().enrollments[0].state,
            EnrollmentState::Active
        );
        assert!(revoke_enrollment(&issuer, &enrollment_id).unwrap().revoked);
        assert!(!revoke_enrollment(&issuer, &enrollment_id).unwrap().revoked);
        assert_eq!(
            list_enrollments(&issuer).unwrap().enrollments[0].state,
            EnrollmentState::Revoked
        );
        let revoked_request =
            enrollment_request(&joiner, &revoked_signed, revoked_token.token, None);
        assert!(
            redeem_enrollment(&issuer, &revoked_request)
                .unwrap_err()
                .contains("revoked")
        );
        assert!(
            create_enrollment_token(&issuer, "request-revoke", "issuer", Some(60_000), None)
                .unwrap_err()
                .contains("new request_id")
        );

        let token =
            create_enrollment_token(&issuer, "request-active", "issuer", Some(60_000), None)
                .unwrap();
        let signed = decode_and_verify_enrollment_token(&token.token, now_unix_ms()).unwrap();
        let request = enrollment_request(&joiner, &signed, token.token.clone(), None);
        let enrollment_result = redeem_enrollment(&issuer, &request).unwrap();
        adopt_join_result(
            &joiner,
            &ClusterCommandJoinRequest {
                token: token.token,
                issuer: "issuer".to_string(),
                enrollment_result,
            },
        )
        .unwrap();

        let original_member = local_members(&joiner)
            .unwrap()
            .members
            .into_iter()
            .find(|member| member.node_id == joiner_identity.node_id().to_string())
            .unwrap();
        assert!(
            create_enrollment_token(
                &joiner,
                "observer-cannot-issue",
                "joiner",
                Some(60_000),
                None,
            )
            .unwrap_err()
            .contains("active voter")
        );
        let stale_challenge = create_peer_auth_challenge(
            &issuer,
            &ClusterPeerChallengeRequest {
                claimant_node_id: joiner_identity.node_id().to_string(),
            },
        )
        .unwrap();
        let rotation = prepare_credential_rotation(&joiner).unwrap();
        let mut forged_rotation = rotation.clone();
        forged_rotation.signature = "00".repeat(64);
        assert!(
            accept_credential_rotation(&issuer, &forged_rotation)
                .unwrap_err()
                .contains("signature verification failed")
        );
        let rotated = accept_credential_rotation(&issuer, &rotation)
            .unwrap()
            .member;
        assert_eq!(
            accept_credential_rotation(&issuer, &rotation)
                .unwrap()
                .member,
            rotated
        );
        let mut conflicting_retry = rotation;
        conflicting_retry.expires_at_unix_ms -= 1;
        assert!(
            accept_credential_rotation(&issuer, &conflicting_retry)
                .unwrap_err()
                .contains("reused with different arguments")
        );
        let stale_proof = create_peer_auth_proof(&joiner, stale_challenge).unwrap();
        assert!(
            authenticate_peer(
                &issuer,
                &ClusterPeerAuthenticateRequest { proof: stale_proof }
            )
            .unwrap_err()
            .contains("stale claimant credential")
        );
        commit_credential_rotation(&joiner, &rotated).unwrap();
        assert_ne!(rotated.credential_serial, original_member.credential_serial);
        assert_eq!(rotated.public_key, original_member.public_key);
        verify_membership_credential(&rotated, now_unix_ms()).unwrap();

        let revoked = revoke_member(&issuer, &joiner_identity.node_id().to_string())
            .unwrap()
            .member;
        assert_eq!(revoked.state, ClusterMemberState::Revoked);
        let retried = revoke_member(&issuer, &joiner_identity.node_id().to_string())
            .unwrap()
            .member;
        assert_eq!(retried, revoked);
        assert!(
            create_peer_auth_challenge(
                &issuer,
                &ClusterPeerChallengeRequest {
                    claimant_node_id: joiner_identity.node_id().to_string()
                }
            )
            .unwrap_err()
            .contains("not active")
        );
        assert!(
            revoke_member(&issuer, &issuer_identity.node_id().to_string())
                .unwrap_err()
                .contains("self-revocation")
        );
    }

    #[test]
    fn membership_status_reports_trust_compatibility_and_non_authoritative_liveness() {
        let issuer = FakeRuntime::default();
        let issuer_identity = load_or_create_node_identity(&issuer).unwrap();
        initialize_cluster(&issuer, None, None).unwrap();
        let joiner = FakeRuntime::default();
        let joiner_identity = load_or_create_node_identity(&joiner).unwrap();
        complete_test_join(&issuer, &joiner, "membership-status-join");

        let status =
            membership_status_for_members(&issuer, &local_members(&issuer).unwrap().members)
                .unwrap();
        let local = status
            .members
            .iter()
            .find(|member| member.member.node_id == issuer_identity.node_id().to_string())
            .unwrap();
        assert_eq!(local.liveness, MemberLivenessState::Local);
        assert_eq!(local.reachable, Some(true));
        assert!(local.compatible);
        assert!(local.trusted);
        let remote = status
            .members
            .iter()
            .find(|member| member.member.node_id == joiner_identity.node_id().to_string())
            .unwrap();
        assert_eq!(remote.liveness, MemberLivenessState::Unchecked);
        assert_eq!(remote.reachable, None);
        assert_eq!(remote.member.state, ClusterMemberState::Active);

        let mut state = load_membership_state(&issuer).unwrap().unwrap();
        let remote = state
            .members
            .get_mut(&joiner_identity.node_id().to_string())
            .unwrap();
        remote.credential_signature = "00".repeat(64);
        store_membership_state(&issuer, &state).unwrap();
        let status =
            membership_status_for_members(&issuer, &local_members(&issuer).unwrap().members)
                .unwrap();
        let remote = status
            .members
            .iter()
            .find(|member| member.member.node_id == joiner_identity.node_id().to_string())
            .unwrap();
        assert_eq!(remote.liveness, MemberLivenessState::Untrusted);
        assert!(!remote.trusted);
        assert_eq!(remote.member.state, ClusterMemberState::Active);
    }

    #[test]
    fn expired_credential_rotation_is_rejected_without_state_change() {
        let issuer = FakeRuntime::default();
        load_or_create_node_identity(&issuer).unwrap();
        initialize_cluster(&issuer, None, None).unwrap();
        let joiner = FakeRuntime::default();
        let joiner_identity = load_or_create_node_identity(&joiner).unwrap();
        complete_test_join(&issuer, &joiner, "rotation-expiry-join");
        let original = local_members(&issuer)
            .unwrap()
            .members
            .into_iter()
            .find(|member| member.node_id == joiner_identity.node_id().to_string())
            .unwrap();
        let mut rotation = prepare_credential_rotation(&joiner).unwrap();
        rotation.expires_at_unix_ms = now_unix_ms().saturating_sub(1);
        let claims = CredentialRotationClaims {
            version: CLUSTER_IDENTITY_VERSION,
            cluster_id: original.cluster_id.clone(),
            node_id: rotation.node_id.clone(),
            current_serial: rotation.current_serial.clone(),
            nonce: rotation.nonce.clone(),
            issued_at_unix_ms: rotation.issued_at_unix_ms,
            expires_at_unix_ms: rotation.expires_at_unix_ms,
        };
        rotation.signature = encode_hex(
            &joiner_identity.sign(&canonical_credential_rotation_claims(&claims).unwrap()),
        );
        assert!(
            accept_credential_rotation(&issuer, &rotation)
                .unwrap_err()
                .contains("expired")
        );
        let unchanged = local_members(&issuer)
            .unwrap()
            .members
            .into_iter()
            .find(|member| member.node_id == joiner_identity.node_id().to_string())
            .unwrap();
        assert_eq!(unchanged.credential_serial, original.credential_serial);
    }

    #[test]
    fn enrollment_token_is_signed_single_use_and_idempotent_for_same_node() {
        let issuer = FakeRuntime::default();
        load_or_create_node_identity(&issuer).unwrap();
        let identity = initialize_cluster(&issuer, None, None).unwrap();
        let token =
            create_enrollment_token(&issuer, "request-single-use", "issuer", Some(60_000), None)
                .unwrap();
        let retried =
            create_enrollment_token(&issuer, "request-single-use", "issuer", Some(60_000), None)
                .unwrap();
        assert_eq!(retried, token);
        let signed = decode_and_verify_enrollment_token(&token.token, now_unix_ms()).unwrap();
        assert_eq!(signed.claims.cluster_id, identity.cluster_id.unwrap());
        assert_eq!(signed.claims.capabilities, default_join_capabilities());

        let joiner = FakeRuntime::default();
        let request = enrollment_request(
            &joiner,
            &signed,
            token.token.clone(),
            Some("joiner".to_string()),
        );
        let first = redeem_enrollment(&issuer, &request).unwrap();
        let second = redeem_enrollment(&issuer, &request).unwrap();
        assert_eq!(first.member, second.member);
        assert_eq!(first.member.capabilities, default_join_capabilities());
        verify_membership_credential(&first.member, now_unix_ms()).unwrap();
        assert_eq!(first.member.credential_issuer_node_id, identity.node_id);
        assert_eq!(first.members, second.members);
        assert_eq!(local_members(&issuer).unwrap().members.len(), 2);

        let attacker_runtime = FakeRuntime::default();
        let replay = enrollment_request(&attacker_runtime, &signed, token.token, None);
        let error = redeem_enrollment(&issuer, &replay).expect_err("cross-node replay must fail");
        assert!(error.contains("already consumed by another node"));
    }

    #[test]
    fn enrollment_requires_node_possession_and_compatible_protocol_before_membership_mutation() {
        let issuer = FakeRuntime::default();
        load_or_create_node_identity(&issuer).unwrap();
        initialize_cluster(&issuer, None, None).unwrap();
        let token =
            create_enrollment_token(&issuer, "request-auth", "issuer", Some(60_000), None).unwrap();
        let signed = decode_and_verify_enrollment_token(&token.token, now_unix_ms()).unwrap();
        let joiner = FakeRuntime::default();
        let valid = enrollment_request(&joiner, &signed, token.token, None);

        let mut forged = valid.clone();
        forged.possession_signature = vec![0; forged.possession_signature.len()];
        assert!(
            redeem_enrollment(&issuer, &forged)
                .unwrap_err()
                .contains("possession proof verification failed")
        );
        assert_eq!(local_members(&issuer).unwrap().members.len(), 1);

        let mut incompatible_epoch = valid.clone();
        incompatible_epoch.protocol.wire_epoch += 1;
        incompatible_epoch.possession_signature = create_enrollment_possession_proof(
            &joiner,
            &signed,
            incompatible_epoch.endpoint.clone(),
            None,
            &incompatible_epoch.protocol,
        )
        .unwrap();
        assert!(
            redeem_enrollment(&issuer, &incompatible_epoch)
                .unwrap_err()
                .contains("incompatible cluster wire epoch")
        );
        assert_eq!(local_members(&issuer).unwrap().members.len(), 1);

        let mut incompatible_revision = valid.clone();
        incompatible_revision.protocol.peer_revision_min = 2;
        incompatible_revision.protocol.peer_revision_max = 2;
        incompatible_revision.possession_signature = create_enrollment_possession_proof(
            &joiner,
            &signed,
            incompatible_revision.endpoint.clone(),
            None,
            &incompatible_revision.protocol,
        )
        .unwrap();
        assert!(
            redeem_enrollment(&issuer, &incompatible_revision)
                .unwrap_err()
                .contains("no compatible cluster peer revision")
        );
        assert_eq!(local_members(&issuer).unwrap().members.len(), 1);

        let mut incompatible_schema = valid.clone();
        incompatible_schema.protocol.schema_version_min = valid.protocol.schema_version_max + 1;
        incompatible_schema.protocol.schema_version_max = valid.protocol.schema_version_max + 1;
        incompatible_schema.possession_signature = create_enrollment_possession_proof(
            &joiner,
            &signed,
            incompatible_schema.endpoint.clone(),
            None,
            &incompatible_schema.protocol,
        )
        .unwrap();
        assert!(
            redeem_enrollment(&issuer, &incompatible_schema)
                .unwrap_err()
                .contains("no compatible cluster schema version")
        );
        assert_eq!(local_members(&issuer).unwrap().members.len(), 1);

        let mut missing_feature = valid.clone();
        missing_feature.protocol.features.clear();
        missing_feature.possession_signature = create_enrollment_possession_proof(
            &joiner,
            &signed,
            missing_feature.endpoint.clone(),
            None,
            &missing_feature.protocol,
        )
        .unwrap();
        assert!(
            redeem_enrollment(&issuer, &missing_feature)
                .unwrap_err()
                .contains("missing mandatory cluster feature")
        );
        assert_eq!(local_members(&issuer).unwrap().members.len(), 1);

        let accepted = redeem_enrollment(&issuer, &valid).unwrap();
        assert_eq!(accepted.member.negotiated_protocol.peer_revision, 1);
        assert_eq!(
            accepted.member.negotiated_protocol.schema_version,
            valid.protocol.schema_version_max
        );
        assert_eq!(local_members(&issuer).unwrap().members.len(), 2);
    }

    #[test]
    fn membership_credential_rejects_tampering_and_expiry() {
        let issuer = FakeRuntime::default();
        load_or_create_node_identity(&issuer).unwrap();
        initialize_cluster(&issuer, None, None).unwrap();
        let token =
            create_enrollment_token(&issuer, "request-credential", "issuer", Some(60_000), None)
                .unwrap();
        let signed = decode_and_verify_enrollment_token(&token.token, now_unix_ms()).unwrap();
        let joiner = FakeRuntime::default();
        let request = enrollment_request(&joiner, &signed, token.token, None);
        let credential = redeem_enrollment(&issuer, &request).unwrap().member;
        verify_membership_credential(&credential, credential.credential_issued_at_unix_ms).unwrap();

        let mut tampered = credential.clone();
        tampered.capabilities.ingress = !tampered.capabilities.ingress;
        assert!(
            verify_membership_credential(&tampered, now_unix_ms())
                .unwrap_err()
                .contains("signature verification failed")
        );
        assert!(
            verify_membership_credential(
                &credential,
                credential.credential_expires_at_unix_ms.saturating_add(1)
            )
            .unwrap_err()
            .contains("expired")
        );
    }

    #[test]
    fn peer_read_proof_binds_query_target_operation_and_is_single_use() {
        let verifier = FakeRuntime::default();
        load_or_create_node_identity(&verifier).unwrap();
        initialize_cluster(&verifier, None, None).unwrap();
        let claimant = FakeRuntime::default();
        let claimant_identity = load_or_create_node_identity(&claimant).unwrap();
        complete_test_join(&verifier, &claimant, "peer-read-join");
        let verifier_identity = load_or_create_node_identity(&verifier).unwrap();
        let request = || {
            let challenge = create_peer_auth_challenge(
                &verifier,
                &ClusterPeerChallengeRequest {
                    claimant_node_id: claimant_identity.node_id().to_string(),
                },
            )
            .unwrap();
            let proof = create_peer_auth_proof(&claimant, challenge).unwrap();
            consensus_network::authenticated_request(
                consensus_network::PEER_READ_OPERATION,
                *verifier_identity.node_id(),
                &claimant_identity,
                proof,
                bmux_plugin_sdk::encode_service_message(&()).unwrap(),
            )
            .unwrap()
        };
        let valid = request();
        let (_, query) = consensus_network::authenticate_request(
            &verifier,
            consensus_network::PEER_READ_OPERATION,
            *verifier_identity.node_id(),
            valid.clone(),
        )
        .unwrap();
        bmux_plugin_sdk::decode_service_message::<()>(&query).unwrap();
        assert!(
            consensus_network::authenticate_request(
                &verifier,
                consensus_network::PEER_READ_OPERATION,
                *verifier_identity.node_id(),
                valid
            )
            .unwrap_err()
            .contains("already consumed")
        );
        let mut wrong_payload = request();
        wrong_payload.payload.push(1);
        assert!(
            consensus_network::authenticate_request(
                &verifier,
                consensus_network::PEER_READ_OPERATION,
                *verifier_identity.node_id(),
                wrong_payload
            )
            .is_err()
        );
        assert!(
            consensus_network::authenticate_request(
                &verifier,
                "vote",
                *verifier_identity.node_id(),
                request()
            )
            .is_err()
        );
        let mut wrong_target = request();
        wrong_target.target_node_id = claimant_identity.node_id().to_string();
        assert!(
            consensus_network::authenticate_request(
                &verifier,
                consensus_network::PEER_READ_OPERATION,
                *verifier_identity.node_id(),
                wrong_target
            )
            .is_err()
        );
        let mut forged = request();
        forged.signature.fill(0);
        assert!(
            consensus_network::authenticate_request(
                &verifier,
                consensus_network::PEER_READ_OPERATION,
                *verifier_identity.node_id(),
                forged
            )
            .is_err()
        );
    }

    #[test]
    fn peer_authentication_is_mutual_scoped_single_use_and_credential_bound() {
        let verifier = FakeRuntime::default();
        load_or_create_node_identity(&verifier).unwrap();
        initialize_cluster(&verifier, None, None).unwrap();
        let claimant = FakeRuntime::default();
        let claimant_identity = load_or_create_node_identity(&claimant).unwrap();
        complete_test_join(&verifier, &claimant, "peer-auth-join");
        let verifier_identity = load_or_create_node_identity(&verifier).unwrap();

        let challenge = create_peer_auth_challenge(
            &verifier,
            &ClusterPeerChallengeRequest {
                claimant_node_id: claimant_identity.node_id().to_string(),
            },
        )
        .unwrap();
        assert_eq!(
            challenge.audience_node_id,
            claimant_identity.node_id().to_string()
        );
        assert_eq!(
            challenge.verifier_node_id,
            verifier_identity.node_id().to_string()
        );
        let proof = create_peer_auth_proof(&claimant, challenge.clone()).unwrap();
        let authenticated = authenticate_peer(
            &verifier,
            &ClusterPeerAuthenticateRequest {
                proof: proof.clone(),
            },
        )
        .unwrap();
        assert_eq!(
            authenticated.node_id,
            claimant_identity.node_id().to_string()
        );
        assert_eq!(authenticated.cluster_id, challenge.cluster_id);
        let members = membership::local_members(&verifier).unwrap().members;
        let continuation = ClusterPeerAuthenticateRequest {
            proof: proof.clone(),
        };
        assert_eq!(
            membership::revalidate_peer_for_members(&verifier, &continuation, &members)
                .unwrap()
                .node_id,
            authenticated.node_id
        );
        let mut revoked = members;
        revoked
            .iter_mut()
            .find(|member| member.node_id == authenticated.node_id)
            .unwrap()
            .state = ClusterMemberState::Revoked;
        assert!(
            membership::revalidate_peer_for_members(&verifier, &continuation, &revoked).is_err()
        );
        assert!(
            authenticate_peer(&verifier, &ClusterPeerAuthenticateRequest { proof })
                .unwrap_err()
                .contains("already consumed")
        );

        let wrong_audience = create_peer_auth_challenge(
            &verifier,
            &ClusterPeerChallengeRequest {
                claimant_node_id: claimant_identity.node_id().to_string(),
            },
        )
        .unwrap();
        assert!(
            create_peer_auth_proof(&verifier, wrong_audience)
                .unwrap_err()
                .contains("wrong audience")
        );

        let mut tampered = create_peer_auth_challenge(
            &verifier,
            &ClusterPeerChallengeRequest {
                claimant_node_id: claimant_identity.node_id().to_string(),
            },
        )
        .unwrap();
        tampered.nonce.push('x');
        assert!(
            create_peer_auth_proof(&claimant, tampered)
                .unwrap_err()
                .contains("signature verification failed")
        );
    }

    #[test]
    fn peer_authentication_rejects_forged_expired_stale_and_inactive_credentials() {
        let verifier = FakeRuntime::default();
        load_or_create_node_identity(&verifier).unwrap();
        initialize_cluster(&verifier, None, None).unwrap();
        let claimant = FakeRuntime::default();
        let claimant_identity = load_or_create_node_identity(&claimant).unwrap();
        complete_test_join(&verifier, &claimant, "peer-auth-negative-join");

        let challenge = create_peer_auth_challenge(
            &verifier,
            &ClusterPeerChallengeRequest {
                claimant_node_id: claimant_identity.node_id().to_string(),
            },
        )
        .unwrap();
        let mut forged = create_peer_auth_proof(&claimant, challenge).unwrap();
        forged.claimant_signature = "00".repeat(forged.claimant_signature.len() / 2);
        assert!(
            authenticate_peer(&verifier, &ClusterPeerAuthenticateRequest { proof: forged })
                .unwrap_err()
                .contains("proof signature verification failed")
        );

        let mut expired = create_peer_auth_challenge(
            &verifier,
            &ClusterPeerChallengeRequest {
                claimant_node_id: claimant_identity.node_id().to_string(),
            },
        )
        .unwrap();
        expired.expires_at_unix_ms = now_unix_ms().saturating_sub(1);
        expired.signature = encode_hex(
            &load_or_create_node_identity(&verifier)
                .unwrap()
                .sign(&canonical_peer_challenge(&expired).unwrap()),
        );
        assert!(
            create_peer_auth_proof(&claimant, expired)
                .unwrap_err()
                .contains("expired")
        );

        let challenge = create_peer_auth_challenge(
            &verifier,
            &ClusterPeerChallengeRequest {
                claimant_node_id: claimant_identity.node_id().to_string(),
            },
        )
        .unwrap();
        let mut stale = create_peer_auth_proof(&claimant, challenge).unwrap();
        stale.claimant_credential_serial = "stale".to_string();
        stale.claimant_signature = encode_hex(
            &load_or_create_node_identity(&claimant)
                .unwrap()
                .sign(&canonical_peer_proof(&stale).unwrap()),
        );
        assert!(
            authenticate_peer(&verifier, &ClusterPeerAuthenticateRequest { proof: stale })
                .unwrap_err()
                .contains("stale claimant credential")
        );

        let leave_id = Uuid::new_v4().to_string();
        let cluster_id = local_members(&verifier).unwrap().cluster_id.unwrap();
        let claims = LeaveClaims {
            version: CLUSTER_IDENTITY_VERSION,
            leave_id: leave_id.clone(),
            cluster_id: cluster_id.clone(),
            node_id: claimant_identity.node_id().to_string(),
        };
        accept_leave(
            &verifier,
            &ClusterCommandAcceptLeaveRequest {
                leave_id,
                cluster_id,
                node_id: claimant_identity.node_id().to_string(),
                signature: claimant_identity.sign(&canonical_leave_claims(&claims).unwrap()),
            },
        )
        .unwrap();
        assert!(
            create_peer_auth_challenge(
                &verifier,
                &ClusterPeerChallengeRequest {
                    claimant_node_id: claimant_identity.node_id().to_string()
                }
            )
            .unwrap_err()
            .contains("not active")
        );
    }

    #[test]
    fn explicit_voter_worker_ingress_grant_is_signed_and_persisted() {
        let issuer = FakeRuntime::default();
        load_or_create_node_identity(&issuer).unwrap();
        initialize_cluster(&issuer, None, None).unwrap();
        let grant = ClusterNodeCapabilities {
            consensus_role: ClusterConsensusRole::Voter,
            worker: false,
            ingress: true,
        };
        let token = create_enrollment_token(
            &issuer,
            "request-voter",
            "issuer",
            Some(60_000),
            Some(grant.clone()),
        )
        .unwrap();
        let signed = decode_and_verify_enrollment_token(&token.token, now_unix_ms()).unwrap();
        assert_eq!(signed.claims.capabilities, grant);

        let joiner_runtime = FakeRuntime::default();
        let joiner = load_or_create_node_identity(&joiner_runtime).unwrap();
        let request = enrollment_request(
            &joiner_runtime,
            &signed,
            token.token,
            Some("voter-b".to_string()),
        );
        let result = redeem_enrollment(&issuer, &request).unwrap();
        assert_eq!(result.member.capabilities, grant);
        assert_eq!(
            local_members(&issuer)
                .unwrap()
                .members
                .into_iter()
                .find(|member| member.node_id == joiner.node_id().to_string())
                .unwrap()
                .capabilities,
            grant
        );
    }

    #[test]
    fn legacy_membership_records_gain_deterministic_capability_metadata() {
        let runtime = FakeRuntime::default();
        let local = load_or_create_node_identity(&runtime).unwrap();
        let identity = initialize_cluster(&runtime, None, None).unwrap();
        let bytes = runtime.storage_value(MEMBERSHIP_STATE_STORAGE_KEY).unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let members = value["members"].as_object_mut().unwrap();
        members
            .get_mut(&local.node_id().to_string())
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("capabilities");
        let remote_key = iroh::SecretKey::generate();
        let remote_id = NodeId::from_secret_key(&remote_key).to_string();
        members.insert(
            remote_id.clone(),
            serde_json::json!({
                "cluster_id": identity.cluster_id.unwrap(),
                "node_id": remote_id,
                "public_key": remote_key.public().to_string(),
                "endpoint": "legacy-remote",
                "joined_at_unix_ms": 1,
                "updated_at_unix_ms": 1,
                "state": "active"
            }),
        );
        runtime.set_storage_value(
            MEMBERSHIP_STATE_STORAGE_KEY,
            serde_json::to_vec(&value).unwrap(),
        );

        let members = local_members(&runtime).unwrap().members;
        assert_eq!(
            members
                .iter()
                .find(|member| member.node_id == local.node_id().to_string())
                .unwrap()
                .capabilities,
            initializer_capabilities()
        );
        assert_eq!(
            members
                .iter()
                .find(|member| member.node_id == remote_id)
                .unwrap()
                .capabilities,
            default_join_capabilities()
        );
        let persisted: serde_json::Value =
            serde_json::from_slice(&runtime.storage_value(MEMBERSHIP_STATE_STORAGE_KEY).unwrap())
                .unwrap();
        assert!(
            persisted["members"]
                .as_object()
                .unwrap()
                .values()
                .all(|member| member.get("capabilities").is_some())
        );
    }

    #[test]
    fn enrollment_capability_flags_are_validated() {
        assert_eq!(
            parse_enrollment_capabilities(&[]).unwrap(),
            default_join_capabilities()
        );
        assert_eq!(
            parse_enrollment_capabilities(&[
                "--role".to_string(),
                "voter".to_string(),
                "--no-worker".to_string(),
                "--ingress".to_string(),
            ])
            .unwrap(),
            ClusterNodeCapabilities {
                consensus_role: ClusterConsensusRole::Voter,
                worker: false,
                ingress: true,
            }
        );
        assert!(
            parse_enrollment_capabilities(&["--worker".to_string(), "--no-worker".to_string(),])
                .unwrap_err()
                .contains("conflicts")
        );
        assert!(
            parse_enrollment_capabilities(&["--role".to_string(), "leader".to_string(),])
                .unwrap_err()
                .contains("invalid --role")
        );
    }

    #[test]
    fn enrollment_token_rejects_tampering_expiry_and_identity_mismatch() {
        let issuer = FakeRuntime::default();
        load_or_create_node_identity(&issuer).unwrap();
        initialize_cluster(&issuer, None, None).unwrap();
        let token =
            create_enrollment_token(&issuer, "request-expiry", "issuer", Some(1), None).unwrap();
        let signed = decode_and_verify_enrollment_token(&token.token, token.expires_at_unix_ms)
            .expect("token valid at expiry");
        assert!(
            decode_and_verify_enrollment_token(
                &token.token,
                token.expires_at_unix_ms.saturating_add(1)
            )
            .unwrap_err()
            .contains("expired")
        );

        let mut tampered = signed;
        tampered.claims.issuer_endpoint = "attacker".to_string();
        let tampered = encode_enrollment_token(&tampered).unwrap();
        assert!(
            decode_and_verify_enrollment_token(&tampered, token.expires_at_unix_ms)
                .unwrap_err()
                .contains("signature verification failed")
        );

        let valid_token =
            create_enrollment_token(&issuer, "request-mismatch", "issuer", Some(60_000), None)
                .unwrap();
        let valid_signed =
            decode_and_verify_enrollment_token(&valid_token.token, now_unix_ms()).unwrap();
        let joiner_runtime = FakeRuntime::default();
        let joiner = load_or_create_node_identity(&joiner_runtime).unwrap();
        let other = load_or_create_node_identity(&FakeRuntime::default()).unwrap();
        let protocol = current_protocol_offer();
        let possession_signature = create_enrollment_possession_proof(
            &joiner_runtime,
            &valid_signed,
            None,
            None,
            &protocol,
        )
        .unwrap();
        let request = ClusterCommandRedeemEnrollmentRequest {
            token: valid_token.token.clone(),
            node_id: joiner.node_id().to_string(),
            public_key: other.public_key().to_string(),
            endpoint: None,
            transport: None,
            protocol,
            possession_signature,
        };
        assert!(
            redeem_enrollment(&issuer, &request)
                .unwrap_err()
                .contains("does not match joining public key")
        );

        let mut overlong_offer = current_protocol_offer();
        overlong_offer.plugin_version = "x".repeat(129);
        let overlong_signature = create_enrollment_possession_proof(
            &joiner_runtime,
            &valid_signed,
            None,
            None,
            &overlong_offer,
        )
        .unwrap();
        let overlong_request = ClusterCommandRedeemEnrollmentRequest {
            token: valid_token.token,
            node_id: joiner.node_id().to_string(),
            public_key: joiner.public_key().to_string(),
            endpoint: None,
            transport: None,
            protocol: overlong_offer,
            possession_signature: overlong_signature,
        };
        assert!(
            redeem_enrollment(&issuer, &overlong_request)
                .unwrap_err()
                .contains("plugin version is invalid")
        );
        assert_eq!(local_members(&issuer).unwrap().members.len(), 1);
    }

    #[test]
    fn signed_leave_is_idempotent_and_rejects_forgery() {
        let issuer = FakeRuntime::default();
        let issuer_identity = load_or_create_node_identity(&issuer).unwrap();
        let identity = initialize_cluster(&issuer, None, None).unwrap();
        let cluster_id = identity.cluster_id.unwrap();
        let leave_id = Uuid::new_v4().to_string();
        let claims = LeaveClaims {
            version: CLUSTER_IDENTITY_VERSION,
            leave_id: leave_id.clone(),
            cluster_id: cluster_id.clone(),
            node_id: issuer_identity.node_id().to_string(),
        };
        let forged = ClusterCommandAcceptLeaveRequest {
            leave_id: leave_id.clone(),
            cluster_id: cluster_id.clone(),
            node_id: issuer_identity.node_id().to_string(),
            signature: iroh::SecretKey::generate()
                .sign(&canonical_leave_claims(&claims).unwrap())
                .to_bytes()
                .to_vec(),
        };
        assert!(
            accept_leave(&issuer, &forged)
                .unwrap_err()
                .contains("signature verification failed")
        );

        let valid = ClusterCommandAcceptLeaveRequest {
            leave_id,
            cluster_id,
            node_id: issuer_identity.node_id().to_string(),
            signature: issuer_identity.sign(&canonical_leave_claims(&claims).unwrap()),
        };
        assert!(accept_leave(&issuer, &valid).unwrap().left);
        assert!(accept_leave(&issuer, &valid).unwrap().left);
        assert_eq!(
            local_members(&issuer).unwrap().members[0].state,
            ClusterMemberState::Left
        );
    }

    #[test]
    fn leave_commit_requires_matching_prepared_transaction_and_preserves_node_key() {
        let runtime = FakeRuntime::default();
        let node = load_or_create_node_identity(&runtime).unwrap();
        initialize_cluster(&runtime, None, None).unwrap();
        let prepared = prepare_leave(&runtime).unwrap();
        assert!(
            commit_leave(&runtime, "wrong-leave-id")
                .unwrap_err()
                .contains("does not match")
        );
        let result = commit_leave(&runtime, &prepared.leave_id).unwrap();
        assert_eq!(result.node_id, node.node_id().to_string());
        assert!(result.left);
        assert_eq!(load_cluster_id(&runtime).unwrap(), None);
        assert!(
            load_identity_record(&runtime, MEMBERSHIP_STATE_STORAGE_KEY)
                .unwrap()
                .is_none()
        );
        assert!(
            load_identity_record(&runtime, PENDING_LEAVE_STORAGE_KEY)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            load_node_identity(&runtime).unwrap().unwrap().node_id(),
            node.node_id()
        );
    }

    #[test]
    fn independently_created_node_identities_are_distinct() {
        let first = load_or_create_node_identity(&FakeRuntime::default()).unwrap();
        let second = load_or_create_node_identity(&FakeRuntime::default()).unwrap();
        assert_ne!(first.node_id(), second.node_id());
        assert_ne!(first.public_key(), second.public_key());
    }

    #[test]
    fn corrupt_identity_records_fail_closed_without_rotation() {
        let runtime = FakeRuntime::default();
        runtime.set_storage_value(NODE_IDENTITY_STORAGE_KEY, b"not-json".to_vec());
        let before = runtime.storage_value(NODE_IDENTITY_STORAGE_KEY).unwrap();
        let error = load_or_create_node_identity(&runtime).expect_err("corruption must fail");
        assert!(error.contains("corrupt"));
        assert_eq!(
            runtime.storage_value(NODE_IDENTITY_STORAGE_KEY).unwrap(),
            before
        );

        runtime.set_storage_value(
            CLUSTER_ID_STORAGE_KEY,
            serde_json::to_vec(&StoredClusterIdentity {
                version: CLUSTER_IDENTITY_VERSION + 1,
                cluster_id: ClusterId::generate().to_string(),
                name: None,
            })
            .unwrap(),
        );
        let error = load_cluster_id(&runtime).expect_err("future version must fail");
        assert!(error.contains("unsupported cluster identity record version"));
    }

    #[test]
    fn tampered_node_identity_components_are_rejected() {
        let runtime = FakeRuntime::default();
        let identity = load_or_create_node_identity(&runtime).unwrap();
        let bytes = runtime.storage_value(NODE_IDENTITY_STORAGE_KEY).unwrap();
        let mut record: StoredNodeIdentity = serde_json::from_slice(&bytes).unwrap();
        record.public_key = iroh::SecretKey::generate().public().to_string();
        runtime.set_storage_value(
            NODE_IDENTITY_STORAGE_KEY,
            serde_json::to_vec(&record).unwrap(),
        );
        let error = load_node_identity(&runtime).expect_err("public-key mismatch must fail");
        assert!(error.contains("public key does not match private key"));

        record.public_key = identity.public_key().to_string();
        record.node_id = NodeId::from_secret_key(&iroh::SecretKey::generate()).to_string();
        runtime.set_storage_value(
            NODE_IDENTITY_STORAGE_KEY,
            serde_json::to_vec(&record).unwrap(),
        );
        let error = load_node_identity(&runtime).expect_err("node-id mismatch must fail");
        assert!(error.contains("node ID does not match"));
    }

    #[test]
    fn invalid_identity_text_is_rejected() {
        assert!(
            "cluster:00000000-0000-0000-0000-000000000000"
                .parse::<ClusterId>()
                .is_err()
        );
        assert!("node:not-a-public-key".parse::<NodeId>().is_err());
        assert!(
            "wrong:0194f776-7c0d-7000-8000-000000000000"
                .parse::<ClusterId>()
                .is_err()
        );
    }

    #[test]
    fn target_from_host_ref_accepts_string_variant() {
        let host = ClusterHostRef::Target("prod-a".to_string());
        assert_eq!(target_from_host_ref(&host).as_deref(), Some("prod-a"));
    }

    fn provenance_router(
        origin: bmux_plugin::StreamOrigin,
    ) -> bmux_plugin::test_support::TestServiceRouterGuard {
        provenance_router_with(move || origin.clone())
    }

    fn provenance_router_with(
        origin: impl Fn() -> bmux_plugin::StreamOrigin + Send + Sync + 'static,
    ) -> bmux_plugin::test_support::TestServiceRouterGuard {
        bmux_plugin::test_support::install_test_service_router(Arc::new(
            // Test router has a fixed by-value PluginError signature.
            #[allow(clippy::result_large_err)]
            move |_, _, _, _, interface, operation, _payload| {
                // Admission must ask the host invocation intrinsic, never a
                // domain service such as clients-identity.
                if (interface, operation)
                    != (
                        bmux_plugin_sdk::CORE_INVOCATION_INTERFACE_V1,
                        bmux_plugin_sdk::CORE_INVOCATION_STREAM_ORIGIN_OPERATION_V1,
                    )
                {
                    return Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                        operation: "test_router",
                    });
                }
                bmux_plugin_sdk::encode_service_message(&origin())
            },
        ))
    }

    #[test]
    fn admitted_origin_cannot_invoke_admin_signing_or_control_services() {
        use bmux_plugin::StreamOrigin;
        let _origin = provenance_router(StreamOrigin::Admitted {
            subject_id: Uuid::new_v4(),
            connection_id: Uuid::new_v4(),
        });
        for (interface, operation) in [
            ("cluster-command/v1", "init"),
            ("cluster-command/v1", "member_revoke"),
            ("cluster-command/v1", "enrollment_token_create"),
            ("cluster-command/v1", "join"),
            ("cluster-command/v1", "leave_prepare"),
            ("cluster-peer-auth/v1", "prove"),
            ("cluster-control-command/v1", "mutate"),
            ("cluster-query/v1", "members"),
        ] {
            let context = service_test_context("/unused", interface, operation, &(), None);
            assert_eq!(
                ClusterPlugin::default()
                    .invoke_service(&context)
                    .error
                    .unwrap()
                    .code,
                "cluster_admission_denied"
            );
        }
    }

    #[test]
    fn invalid_revoked_and_cancelled_origins_fail_closed() {
        use bmux_plugin::StreamOrigin;
        use std::sync::atomic::{AtomicBool, Ordering};
        let revoked = Arc::new(AtomicBool::new(false));
        let current_revoked = revoked.clone();
        let origin_guard = provenance_router_with(move || {
            // Models the host registry's live validate result, not cached
            // admitted metadata: revocation changes provenance to Invalid.
            if current_revoked.load(Ordering::SeqCst) {
                StreamOrigin::Invalid
            } else {
                StreamOrigin::Admitted {
                    subject_id: Uuid::nil(),
                    connection_id: Uuid::nil(),
                }
            }
        });
        let context = service_test_context(
            "/unused",
            "cluster-command/v1",
            "redeem_enrollment",
            &(),
            None,
        );
        assert!(admission::authorize(&context).is_ok());
        revoked.store(true, Ordering::SeqCst);
        assert!(admission::authorize(&context).is_err());
        drop(origin_guard);
        let _origin = provenance_router(StreamOrigin::HostInternal);
        let mut context = service_test_context("/unused", "cluster-command/v1", "init", &(), None);
        context.cancellation.cancel();
        assert!(admission::authorize(&context).is_err());
    }

    #[test]
    fn local_and_host_internal_preserve_lifecycle_access() {
        use bmux_plugin::StreamOrigin;
        for origin in [StreamOrigin::Local, StreamOrigin::HostInternal] {
            let _origin = provenance_router(origin);
            let context = service_test_context("/unused", "cluster-command/v1", "init", &(), None);
            assert!(admission::authorize(&context).is_ok());
        }
    }

    #[test]
    fn admitted_protocol_routes_require_independent_cluster_proofs() {
        use bmux_plugin::StreamOrigin;
        let _origin = provenance_router(StreamOrigin::Admitted {
            subject_id: Uuid::new_v4(),
            connection_id: Uuid::new_v4(),
        });
        let fixture = ServiceTestConfigDir::create();
        let config_dir = fixture.dir.to_str().unwrap();
        let request = ClusterCommandRedeemEnrollmentRequest {
            token: "forged-token".into(),
            node_id: NodeId::from_secret_key(&iroh::SecretKey::generate()).to_string(),
            public_key: iroh::SecretKey::generate().public().to_string(),
            endpoint: None,
            transport: None,
            protocol: current_protocol_offer(),
            possession_signature: vec![0; 64],
        };
        let context = service_test_context(
            config_dir,
            "cluster-command/v1",
            "redeem_enrollment",
            &request,
            None,
        );
        assert!(admission::authorize(&context).is_ok());
        for _ in 0..2 {
            let response = ClusterPlugin::default().invoke_service(&context.clone());
            assert_eq!(response.error.unwrap().code, "redeem_enrollment_failed");
        }
        let request = ClusterCommandAcceptLeaveRequest {
            leave_id: Uuid::new_v4().to_string(),
            cluster_id: ClusterId::generate().to_string(),
            node_id: request.node_id,
            signature: vec![0; 64],
        };
        let context = service_test_context(
            config_dir,
            "cluster-command/v1",
            "accept_leave",
            &request,
            None,
        );
        assert!(admission::authorize(&context).is_ok());
        assert_eq!(
            ClusterPlugin::default()
                .invoke_service(&context)
                .error
                .unwrap()
                .code,
            "accept_leave_failed"
        );
    }

    #[test]
    fn remote_protocols_are_exact_proof_protocols_with_remote_classes() {
        let operations = admission::remote_protocol_operations();
        assert_eq!(operations.len(), 22);
        let declarations = plugin_definition().declarations().unwrap().services;
        for (kind, capability, interface, operation) in operations {
            assert!(admission::remote_protocol(
                capability, kind, interface, operation
            ));
            let service = declarations
                .iter()
                .find(|service| {
                    service.capability.as_str() == capability
                        && service.kind == kind
                        && service.interface_id == interface
                })
                .unwrap_or_else(|| panic!("{interface} is provided"));
            // Reachable by an admitted stream: declared, and never owner-local.
            let access = service.access_for(operation);
            assert!(
                access.is_some_and(|access| access != bmux_plugin_sdk::RouteAccess::OwnerLocal),
                "{interface}.{operation}: {access:?}"
            );
            // A control mutation is remote only as a member-signed peer mutation.
            assert!(
                !["prove", "init", "join", "leave", "member_revoke"].contains(&operation)
                    && (operation != "mutate" || interface == "cluster-peer-mutate/v1"),
                "{interface}.{operation}"
            );
        }
        // Local administration stays owner-local.
        let command = declarations
            .iter()
            .find(|service| service.interface_id == "cluster-command/v1")
            .unwrap();
        for operation in [
            "init",
            "join",
            "leave",
            "member_revoke",
            "enrollment_token_create",
        ] {
            assert_eq!(
                command.access_for(operation),
                Some(bmux_plugin_sdk::RouteAccess::OwnerLocal)
            );
        }
    }

    #[test]
    fn advertised_device_endpoint_preserves_distinct_host_identity() {
        let endpoint = format!(
            "device://{}?device-id={}",
            iroh::SecretKey::generate().public(),
            Uuid::new_v4()
        );
        assert_eq!(validate_advertised_endpoint(&endpoint).unwrap(), endpoint);
        assert!(validate_advertised_endpoint("device://not-a-key").is_err());
    }

    #[test]
    fn invoke_service_list_clusters_returns_inventory_from_settings() {
        let harness = ServiceTestHarness::new();
        let response = harness.invoke("cluster-query/v1", "list_clusters", &());
        assert!(
            response.error.is_none(),
            "list_clusters should succeed: {:?}",
            response.error
        );
        let decoded: ClusterQueryListClustersResponse =
            bmux_plugin_sdk::decode_service_message(&response.payload)
                .expect("list_clusters response should decode");
        assert_eq!(
            decoded.clusters.get("prod").cloned(),
            Some(vec!["db-a".to_string(), "db-b".to_string()])
        );
    }

    #[test]
    fn invoke_service_status_fails_when_saved_hosts_are_unavailable() {
        // Members are saved hosts; without the connections service there are
        // none to probe, and nothing falls back to the local runtime.
        let harness = ServiceTestHarness::new();
        harness.expect_error_code(
            "cluster-query/v1",
            "status",
            &ClusterQueryStatusRequest {
                selector: Some("prod".to_string()),
                doctor: Some(false),
            },
            "status_failed",
        );
    }

    #[test]
    fn invoke_service_up_maps_runtime_failures_to_up_failed() {
        let harness = ServiceTestHarness::new();
        harness.expect_error_code(
            "cluster-command/v1",
            "up",
            &ClusterCommandUpRequest {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
            },
            "up_failed",
        );
    }

    #[test]
    fn invoke_service_pane_new_maps_runtime_failures_to_pane_new_failed() {
        let harness = ServiceTestHarness::new();
        harness.expect_error_code(
            "cluster-command/v1",
            "pane_new",
            &ClusterCommandPaneNewRequest {
                host: "db-a".to_string(),
                name: None,
            },
            "pane_new_failed",
        );
    }

    #[test]
    fn invoke_service_pane_retry_maps_runtime_failures_to_pane_retry_failed() {
        let harness = ServiceTestHarness::new();
        harness.expect_error_code(
            "cluster-command/v1",
            "pane_retry",
            &ClusterCommandPaneRetryRequest { pane: None },
            "pane_retry_failed",
        );
    }

    #[test]
    fn invoke_service_pane_move_maps_runtime_failures_to_pane_move_failed() {
        let harness = ServiceTestHarness::new();
        harness.expect_error_code(
            "cluster-command/v1",
            "pane_move",
            &ClusterCommandPaneMoveRequest {
                pane: None,
                host: "db-b".to_string(),
            },
            "pane_move_failed",
        );
    }

    #[test]
    fn invoke_service_events_list_maps_runtime_failures_to_connection_events_list_failed() {
        let harness = ServiceTestHarness::new();
        harness.expect_error_code(
            "cluster-connection-events/v1",
            "list",
            &(),
            "connection_events_list_failed",
        );
    }

    #[test]
    fn target_from_host_ref_accepts_object_fields() {
        let host = ClusterHostRef::Object {
            target: None,
            host: Some("prod-b".to_string()),
            name: None,
        };
        assert_eq!(target_from_host_ref(&host).as_deref(), Some("prod-b"));
    }

    #[test]
    fn dedupe_preserve_order_keeps_first_position() {
        let deduped = dedupe_preserve_order(vec![
            "a".to_string(),
            "b".to_string(),
            "a".to_string(),
            "c".to_string(),
        ]);
        assert_eq!(deduped, vec!["a", "b", "c"]);
    }

    #[test]
    fn parse_cluster_up_args_extracts_cluster_and_hosts() {
        let parsed = parse_cluster_up_args(&[
            "prod".to_string(),
            "--host".to_string(),
            "db-a".to_string(),
            "--host=db-b".to_string(),
            "cache-a".to_string(),
        ])
        .expect("arguments should parse");

        assert_eq!(parsed.cluster, "prod");
        assert_eq!(parsed.hosts, vec!["db-a", "db-b", "cache-a"]);
        assert_eq!(parsed.on_failure, RetryFailurePolicy::Continue);
        assert_eq!(parsed.retries, 0);
    }

    #[test]
    fn parse_cluster_up_args_supports_failure_policy_and_retries() {
        let parsed = parse_cluster_up_args(&[
            "prod".to_string(),
            "--on-failure".to_string(),
            "prompt".to_string(),
            "--retries".to_string(),
            "2".to_string(),
        ])
        .expect("arguments should parse");

        assert_eq!(parsed.cluster, "prod");
        assert_eq!(parsed.hosts, [] as [std::string::String; 0]);
        assert_eq!(parsed.on_failure, RetryFailurePolicy::Prompt);
        assert_eq!(parsed.retries, 2);
    }

    #[test]
    fn parse_cluster_up_args_supports_abort_policy() {
        let parsed = parse_cluster_up_args(&["prod".to_string(), "--on-failure=abort".to_string()])
            .expect("arguments should parse");
        assert_eq!(parsed.on_failure, RetryFailurePolicy::Abort);
    }

    #[test]
    fn parse_cluster_up_args_requires_cluster() {
        let error = parse_cluster_up_args(&["--host".to_string(), "db-a".to_string()])
            .expect_err("cluster argument should be required");
        assert!(error.contains("requires CLUSTER"));
    }

    #[test]
    fn parse_cluster_pane_new_args_parses_flags_and_aliases() {
        let parsed = parse_cluster_pane_new_args(&[
            "--host".to_string(),
            "db-a".to_string(),
            "-n".to_string(),
            "primary-db".to_string(),
        ])
        .expect("arguments should parse");

        assert_eq!(parsed.host, "db-a");
        assert_eq!(parsed.name.as_deref(), Some("primary-db"));
    }

    #[test]
    fn parse_cluster_pane_new_args_accepts_positional_host() {
        let parsed = parse_cluster_pane_new_args(&["cache-a".to_string()])
            .expect("positional host should parse");
        assert_eq!(parsed.host, "cache-a");
        assert_eq!(parsed.name, None);
    }

    #[test]
    fn parse_cluster_pane_new_args_requires_host() {
        let error = parse_cluster_pane_new_args(&["--name".to_string(), "x".to_string()])
            .expect_err("host should be required");
        assert!(error.contains("requires --host"));
    }

    #[test]
    fn parse_cluster_pane_retry_args_defaults_to_active() {
        let parsed = parse_cluster_pane_retry_args(&[]).expect("retry args should parse");
        assert!(matches!(parsed.pane, PaneRetryRef::Active));
        assert_eq!(parsed.on_failure, RetryFailurePolicy::Abort);
        assert_eq!(parsed.retries, 0);
    }

    #[test]
    fn parse_cluster_pane_retry_args_supports_index() {
        let parsed = parse_cluster_pane_retry_args(&["--pane".to_string(), "3".to_string()])
            .expect("retry args should parse");
        assert!(matches!(parsed.pane, PaneRetryRef::Index(3)));
    }

    #[test]
    fn parse_cluster_pane_retry_args_supports_policy_and_retry_count() {
        let parsed = parse_cluster_pane_retry_args(&[
            "--pane".to_string(),
            "active".to_string(),
            "--on-failure".to_string(),
            "prompt".to_string(),
            "--retries".to_string(),
            "2".to_string(),
        ])
        .expect("retry args should parse");
        assert_eq!(parsed.on_failure, RetryFailurePolicy::Prompt);
        assert_eq!(parsed.retries, 2);
    }

    #[test]
    fn parse_cluster_pane_retry_args_supports_continue_policy() {
        let parsed = parse_cluster_pane_retry_args(&[
            "--on-failure=continue".to_string(),
            "--retries=1".to_string(),
        ])
        .expect("retry args should parse");
        assert_eq!(parsed.on_failure, RetryFailurePolicy::Continue);
        assert_eq!(parsed.retries, 1);
    }

    #[test]
    fn parse_cluster_events_args_defaults_to_text() {
        let parsed = parse_cluster_events_args(&[]).expect("events args should parse");
        assert_eq!(parsed.format, ClusterEventsFormat::Text);
        assert_eq!(parsed.cluster, None);
        assert_eq!(parsed.target, None);
        assert_eq!(parsed.state, None);
        assert_eq!(parsed.since_unix_ms, None);
        assert_eq!(parsed.limit, None);
    }

    #[test]
    fn parse_cluster_events_args_supports_filters() {
        let parsed = parse_cluster_events_args(&[
            "--format".to_string(),
            "json".to_string(),
            "--cluster".to_string(),
            "prod".to_string(),
            "--target".to_string(),
            "db-a".to_string(),
            "--state".to_string(),
            "retrying".to_string(),
            "--since".to_string(),
            "1712345678000".to_string(),
            "--limit".to_string(),
            "25".to_string(),
        ])
        .expect("events args should parse");
        assert_eq!(parsed.format, ClusterEventsFormat::Json);
        assert_eq!(parsed.cluster.as_deref(), Some("prod"));
        assert_eq!(parsed.target.as_deref(), Some("db-a"));
        assert_eq!(parsed.state, Some(ClusterConnectionState::Retrying));
        assert_eq!(parsed.since_unix_ms, Some(1_712_345_678_000));
        assert_eq!(parsed.limit, Some(25));
    }

    #[test]
    fn parse_cluster_events_args_rejects_zero_limit() {
        let error = parse_cluster_events_args(&["--limit".to_string(), "0".to_string()])
            .expect_err("limit zero should be rejected");
        assert!(error.contains("greater than zero"));
    }

    #[test]
    fn parse_cluster_events_args_rejects_invalid_since() {
        let error = parse_cluster_events_args(&["--since".to_string(), "abc".to_string()])
            .expect_err("invalid since should be rejected");
        assert!(error.contains("relative duration"));
    }

    #[test]
    fn filter_cluster_events_applies_combined_filters_and_tail_limit() {
        let events = vec![
            ClusterConnectionEvent {
                ts_unix_ms: 10,
                pane_id: Some("p1".to_string()),
                cluster: Some("prod".to_string()),
                target: Some("db-a".to_string()),
                source: Some("up".to_string()),
                state: ClusterConnectionState::Connecting,
                message: "launching".to_string(),
            },
            ClusterConnectionEvent {
                ts_unix_ms: 20,
                pane_id: Some("p2".to_string()),
                cluster: Some("prod".to_string()),
                target: Some("db-a".to_string()),
                source: Some("retry".to_string()),
                state: ClusterConnectionState::Retrying,
                message: "retrying".to_string(),
            },
            ClusterConnectionEvent {
                ts_unix_ms: 30,
                pane_id: Some("p3".to_string()),
                cluster: Some("prod".to_string()),
                target: Some("db-a".to_string()),
                source: Some("retry".to_string()),
                state: ClusterConnectionState::Retrying,
                message: "retrying-again".to_string(),
            },
            ClusterConnectionEvent {
                ts_unix_ms: 40,
                pane_id: Some("p4".to_string()),
                cluster: Some("prod".to_string()),
                target: Some("db-b".to_string()),
                source: Some("up".to_string()),
                state: ClusterConnectionState::Failed,
                message: "failed".to_string(),
            },
        ];
        let args = ClusterEventsArgs {
            format: ClusterEventsFormat::Text,
            cluster: Some("prod".to_string()),
            target: Some("db-a".to_string()),
            state: Some(ClusterConnectionState::Retrying),
            since_unix_ms: Some(15),
            limit: Some(1),
        };

        let filtered = filter_cluster_events(events, &args);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].pane_id.as_deref(), Some("p3"));
        assert_eq!(filtered[0].message, "retrying-again");
    }

    #[test]
    fn filter_cluster_events_applies_since_cutoff() {
        let events = vec![
            ClusterConnectionEvent {
                ts_unix_ms: 100,
                pane_id: None,
                cluster: Some("prod".to_string()),
                target: Some("db-a".to_string()),
                source: Some("up".to_string()),
                state: ClusterConnectionState::Connecting,
                message: "old".to_string(),
            },
            ClusterConnectionEvent {
                ts_unix_ms: 200,
                pane_id: None,
                cluster: Some("prod".to_string()),
                target: Some("db-a".to_string()),
                source: Some("up".to_string()),
                state: ClusterConnectionState::Ready,
                message: "new".to_string(),
            },
        ];
        let args = ClusterEventsArgs {
            format: ClusterEventsFormat::Text,
            cluster: None,
            target: None,
            state: None,
            since_unix_ms: Some(150),
            limit: None,
        };

        let filtered = filter_cluster_events(events, &args);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].message, "new");
    }

    #[test]
    fn parse_cluster_events_since_accepts_relative_minutes() {
        let before = now_unix_ms();
        let parsed = parse_cluster_events_since("15m").expect("relative since should parse");
        let after = now_unix_ms();
        assert!(parsed <= after.saturating_sub(900_000));
        assert!(parsed >= before.saturating_sub(900_000));
    }

    #[test]
    fn parse_cluster_events_since_accepts_compound_duration() {
        let before = now_unix_ms();
        let parsed =
            parse_cluster_events_since("1h30m").expect("compound relative since should parse");
        let after = now_unix_ms();
        assert!(parsed <= after.saturating_sub(5_400_000));
        assert!(parsed >= before.saturating_sub(5_400_000));
    }

    #[test]
    fn parse_cluster_events_since_accepts_absolute_unix_ms() {
        let parsed =
            parse_cluster_events_since("1712345678000").expect("absolute unix ms should parse");
        assert_eq!(parsed, 1_712_345_678_000);
    }

    #[test]
    fn parse_cluster_events_since_accepts_now_aliases() {
        let before = now_unix_ms();
        let now_alias = parse_cluster_events_since("now").expect("now alias should parse");
        let zero_alias = parse_cluster_events_since("0").expect("zero alias should parse");
        let after = now_unix_ms();

        assert!(now_alias >= before && now_alias <= after);
        assert!(zero_alias >= before && zero_alias <= after);
    }

    #[test]
    fn parse_cluster_events_since_rejects_malformed_compound_duration() {
        let error = parse_cluster_events_since("1h30")
            .expect_err("malformed compound duration should be rejected");
        assert!(error.contains("missing a unit"));
    }

    #[test]
    fn execute_cluster_up_tracks_ready_and_degraded_hosts() {
        let runtime = FakeRuntime::default();
        runtime.set_health("db-a", true);
        runtime.set_health("db-b", true);
        runtime.fail_launch_for("db-b");

        let inventory = ClusterInventory {
            clusters: BTreeMap::from([(
                "prod".to_string(),
                vec!["db-a".to_string(), "db-b".to_string()],
            )]),
            saved_hosts: BTreeSet::from(["db-a".to_string(), "db-b".to_string()]),
        };
        let result = settle(execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Continue,
                retries: 0,
            },
        ))
        .expect("cluster up should complete with partial start");

        let ready = result
            .statuses
            .iter()
            .find(|status| status.target == "db-a")
            .expect("db-a status should exist");
        assert!(matches!(ready.state, ClusterHostState::Ready));
        assert!(ready.pane_id.is_some());

        let degraded = result
            .statuses
            .iter()
            .find(|status| status.target == "db-b")
            .expect("db-b status should exist");
        assert!(matches!(degraded.state, ClusterHostState::Degraded));
        assert!(
            degraded
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("pane launch failed"))
        );

        let binding = get_cluster_pane_binding(
            &runtime,
            ready
                .pane_id
                .as_deref()
                .expect("ready pane id should exist"),
        )
        .expect("binding lookup should succeed")
        .expect("binding should exist");
        assert_eq!(binding.state, ClusterConnectionState::Ready);
    }

    #[test]
    fn execute_cluster_up_continue_policy_allows_partial_launch_with_mixed_failures() {
        let runtime = FakeRuntime::default();
        runtime.set_health("db-precheck-fail", false);
        runtime.set_health("db-launch-fail", true);
        runtime.set_health("db-ok", true);
        runtime.fail_launch_for("db-launch-fail");

        let inventory = ClusterInventory {
            clusters: BTreeMap::from([(
                "prod".to_string(),
                vec![
                    "db-precheck-fail".to_string(),
                    "db-launch-fail".to_string(),
                    "db-ok".to_string(),
                ],
            )]),
            saved_hosts: BTreeSet::from([
                "db-precheck-fail".to_string(),
                "db-launch-fail".to_string(),
                "db-ok".to_string(),
            ]),
        };

        let result = settle(execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Continue,
                retries: 0,
            },
        ))
        .expect("continue policy should allow partial launch");

        let precheck_failed = result
            .statuses
            .iter()
            .find(|status| status.target == "db-precheck-fail")
            .expect("precheck-fail host status should exist");
        assert!(matches!(precheck_failed.state, ClusterHostState::Degraded));
        assert!(
            precheck_failed
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("member did not answer"))
        );
        assert!(precheck_failed.pane_id.is_none());

        let launch_failed = result
            .statuses
            .iter()
            .find(|status| status.target == "db-launch-fail")
            .expect("launch-fail host status should exist");
        assert!(matches!(launch_failed.state, ClusterHostState::Degraded));
        assert!(
            launch_failed
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("pane launch failed"))
        );
        assert!(launch_failed.pane_id.is_none());

        let ready = result
            .statuses
            .iter()
            .find(|status| status.target == "db-ok")
            .expect("db-ok status should exist");
        assert!(matches!(ready.state, ClusterHostState::Ready));
        assert!(ready.pane_id.is_some());

        let panes = runtime
            .pane_list(&PaneListRequest { session: None })
            .expect("pane list should succeed")
            .panes;
        assert_eq!(panes.len(), 1, "only db-ok should have launched a pane");
    }

    #[test]
    fn execute_cluster_up_abort_policy_stops_on_launch_failure() {
        let runtime = FakeRuntime::default();
        runtime.set_health("db-precheck-fail", false);
        runtime.set_health("db-launch-fail", true);
        runtime.set_health("db-ok", true);
        runtime.fail_launch_for("db-launch-fail");

        let inventory = ClusterInventory {
            clusters: BTreeMap::from([(
                "prod".to_string(),
                vec![
                    "db-precheck-fail".to_string(),
                    "db-launch-fail".to_string(),
                    "db-ok".to_string(),
                ],
            )]),
            saved_hosts: BTreeSet::from([
                "db-precheck-fail".to_string(),
                "db-launch-fail".to_string(),
                "db-ok".to_string(),
            ]),
        };

        let error = settle(execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Abort,
                retries: 0,
            },
        ))
        .expect_err("abort policy should stop cluster-up on launch failure");
        assert!(error.contains("pane launch failed"));

        let panes = runtime
            .pane_list(&PaneListRequest { session: None })
            .expect("pane list should succeed")
            .panes;
        assert!(panes.is_empty(), "abort should stop before launching db-ok");
    }

    #[test]
    fn execute_cluster_up_prompt_policy_falls_back_to_abort_without_runtime() {
        let runtime = FakeRuntime::default();
        runtime.set_health("db-launch-fail", true);
        runtime.set_health("db-ok", true);
        runtime.fail_launch_for("db-launch-fail");

        let inventory = ClusterInventory {
            clusters: BTreeMap::from([(
                "prod".to_string(),
                vec!["db-launch-fail".to_string(), "db-ok".to_string()],
            )]),
            saved_hosts: BTreeSet::from(["db-launch-fail".to_string(), "db-ok".to_string()]),
        };

        let error = settle(execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Prompt,
                retries: 0,
            },
        ))
        .expect_err("prompt policy should abort when prompt runtime is unavailable");
        assert!(error.contains("pane launch failed"));

        let panes = runtime
            .pane_list(&PaneListRequest { session: None })
            .expect("pane list should succeed")
            .panes;
        assert!(
            panes.is_empty(),
            "prompt fallback abort should stop before launching db-ok"
        );
    }

    #[tokio::test]
    async fn execute_cluster_up_prompt_policy_asks_through_the_activations_port() {
        use bmux_plugin::prompt::{PromptPort, PromptResponse, PromptValue};
        use bmux_plugin_runtime::{InstanceScope, PluginConcurrencyConfig, PluginRuntimeScopeId};
        let runtime = FakeRuntime::default();
        runtime.set_health("db-launch-fail", true);
        runtime.set_health("db-ok", true);
        runtime.fail_launch_for("db-launch-fail");
        let inventory = ClusterInventory {
            clusters: BTreeMap::from([(
                "prod".to_string(),
                vec!["db-launch-fail".to_string(), "db-ok".to_string()],
            )]),
            saved_hosts: BTreeSet::from(["db-launch-fail".to_string(), "db-ok".to_string()]),
        };
        let instance = InstanceScope::new(PluginRuntimeScopeId::new());
        let owner = instance
            .begin_activation(PluginConcurrencyConfig::Concurrent)
            .unwrap();
        owner.mark_active().unwrap();
        let (prompts, mut inbox) = PromptPort::channel(owner.clone(), 1).unwrap();
        let person = tokio::spawn(async move {
            let prompt = inbox.recv().await.unwrap();
            let title = prompt.request().title.clone();
            prompt
                .respond(PromptResponse::Submitted(PromptValue::Single(
                    "continue".to_string(),
                )))
                .unwrap();
            title
        });

        let result = execute_cluster_up(
            &runtime,
            Some(&prompts),
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Prompt,
                retries: 0,
            },
        )
        .await
        .expect("an answer to continue keeps launching the remaining hosts");

        assert_eq!(person.await.unwrap(), "Retry host 'db-launch-fail'?");
        assert!(matches!(
            result.statuses[0].state,
            ClusterHostState::Degraded
        ));
        assert!(result.statuses[1].pane_id.is_some());
        owner.close().unwrap();
        owner.drain().await.unwrap();
        owner.finish().unwrap();
    }

    #[test]
    fn execute_cluster_up_abort_keeps_already_launched_panes() {
        let runtime = FakeRuntime::default();
        runtime.set_health("db-ok", true);
        runtime.set_health("db-launch-fail", true);
        runtime.set_health("db-after", true);
        runtime.fail_launch_for("db-launch-fail");

        let inventory = ClusterInventory {
            clusters: BTreeMap::from([(
                "prod".to_string(),
                vec![
                    "db-ok".to_string(),
                    "db-launch-fail".to_string(),
                    "db-after".to_string(),
                ],
            )]),
            saved_hosts: BTreeSet::from([
                "db-ok".to_string(),
                "db-launch-fail".to_string(),
                "db-after".to_string(),
            ]),
        };

        let error = settle(execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Abort,
                retries: 0,
            },
        ))
        .expect_err("abort should stop cluster-up on launch failure");
        assert!(error.contains("pane launch failed"));

        let panes = runtime
            .pane_list(&PaneListRequest { session: None })
            .expect("pane list should succeed")
            .panes;
        assert_eq!(panes.len(), 1, "already-launched panes should be kept");

        let first_pane_id = panes[0].id.to_string();
        let binding = get_cluster_pane_binding(&runtime, &first_pane_id)
            .expect("binding lookup should succeed")
            .expect("binding should exist");
        assert_eq!(binding.target, "db-ok");
    }

    #[test]
    fn execute_cluster_up_retries_post_launch_probe_until_ready() {
        let runtime = FakeRuntime::default();
        runtime.set_health_sequence("db-a", vec![true, false, true]);

        let inventory = ClusterInventory {
            clusters: BTreeMap::from([("prod".to_string(), vec!["db-a".to_string()])]),
            saved_hosts: BTreeSet::from(["db-a".to_string()]),
        };

        let result = settle(execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Abort,
                retries: 1,
            },
        ))
        .expect("post-launch retry should recover to ready");
        assert_eq!(result.statuses.len(), 1);
        assert!(matches!(result.statuses[0].state, ClusterHostState::Ready));

        let events = get_cluster_connection_events(&runtime).expect("event lookup should succeed");
        let target_events: Vec<&ClusterConnectionEvent> = events
            .iter()
            .filter(|event| event.target.as_deref() == Some("db-a"))
            .collect();
        assert!(
            target_events
                .iter()
                .any(|event| event.state == ClusterConnectionState::Retrying),
            "expected retrying event for db-a"
        );
        assert!(
            target_events
                .iter()
                .any(|event| event.state == ClusterConnectionState::Ready),
            "expected ready event for db-a"
        );
    }

    #[test]
    fn execute_cluster_pane_retry_falls_back_when_metadata_is_corrupt() {
        let runtime = FakeRuntime::default();
        runtime.set_health("db-a", true);
        let old_pane = runtime.add_pane(Some("host:db-a".to_string()), true);
        runtime
            .storage_set(&StorageSetRequest::new(
                pane_binding_storage_key(&old_pane.to_string()),
                vec![0xff, 0x00, 0x41],
            ))
            .expect("seed corrupt pane metadata should succeed");

        let result = settle(execute_cluster_pane_retry(
            &runtime,
            None,
            &ClusterPaneRetryArgs {
                pane: PaneRetryRef::Active,
                on_failure: RetryFailurePolicy::Abort,
                retries: 0,
            },
        ))
        .expect("retry should fall back to pane naming when metadata is corrupt");

        assert_eq!(result.target, "db-a");
        let new_binding = get_cluster_pane_binding(&runtime, &result.new_pane_id)
            .expect("new binding lookup should succeed")
            .expect("new binding should exist");
        assert_eq!(new_binding.state, ClusterConnectionState::Ready);
        assert_eq!(new_binding.source, "retry");
    }

    #[test]
    fn execute_cluster_pane_move_preserves_replacement_when_old_close_fails() {
        let runtime = FakeRuntime::default();
        runtime.set_health("db-a", true);
        runtime.set_health("db-b", true);
        let old_pane = runtime.add_pane(Some("prod:db-a".to_string()), true);
        set_cluster_pane_binding(
            &runtime,
            &old_pane.to_string(),
            Some(&ClusterPaneBinding {
                target: "db-a".to_string(),
                cluster: Some("prod".to_string()),
                source: "new".to_string(),
                state: ClusterConnectionState::Ready,
                retry_count: 0,
                last_error: None,
                updated_at_unix_ms: 1,
            }),
        )
        .expect("seed old pane binding should succeed");
        runtime.fail_close_for_pane(old_pane);

        let error = settle(execute_cluster_pane_move(
            &runtime,
            ClusterPaneMoveArgs {
                pane: PaneRetryRef::Active,
                host: "db-b".to_string(),
            },
        ))
        .expect_err("move should surface old pane close failure");
        assert!(error.contains("failed closing old pane"));

        let panes = runtime
            .pane_list(&PaneListRequest { session: None })
            .expect("pane list should succeed")
            .panes;
        assert_eq!(
            panes.len(),
            2,
            "replacement pane should still exist even when old close fails"
        );
        let replacement = panes
            .iter()
            .find(|pane| pane.id != old_pane)
            .expect("replacement pane should exist");

        let replacement_binding = get_cluster_pane_binding(&runtime, &replacement.id.to_string())
            .expect("replacement binding lookup should succeed")
            .expect("replacement binding should exist");
        assert_eq!(replacement_binding.target, "db-b");
    }

    #[test]
    fn append_cluster_connection_event_enforces_ring_buffer_limit() {
        let runtime = FakeRuntime::default();
        for index in 0..(CLUSTER_CONNECTION_EVENTS_MAX + 5) {
            append_cluster_connection_event(
                &runtime,
                ClusterConnectionEvent {
                    ts_unix_ms: u64::try_from(index).expect("index should fit u64"),
                    pane_id: Some(format!("p{index}")),
                    cluster: Some("prod".to_string()),
                    target: Some("db-a".to_string()),
                    source: Some("up".to_string()),
                    state: ClusterConnectionState::Connecting,
                    message: format!("event-{index}"),
                },
            )
            .expect("event append should succeed");
        }

        let events = get_cluster_connection_events(&runtime).expect("event lookup should succeed");
        assert_eq!(events.len(), CLUSTER_CONNECTION_EVENTS_MAX);
        assert_eq!(events[0].message, "event-5");
        assert_eq!(
            events[CLUSTER_CONNECTION_EVENTS_MAX - 1].message,
            format!("event-{}", CLUSTER_CONNECTION_EVENTS_MAX + 4)
        );
    }

    #[test]
    fn execute_cluster_pane_retry_replaces_pane_and_promotes_ready() {
        let runtime = FakeRuntime::default();
        runtime.set_health("db-a", true);
        let old_pane = runtime.add_pane(Some("host:db-a".to_string()), true);
        set_cluster_pane_binding(
            &runtime,
            &old_pane.to_string(),
            Some(&ClusterPaneBinding {
                target: "db-a".to_string(),
                cluster: None,
                source: "new".to_string(),
                state: ClusterConnectionState::Degraded,
                retry_count: 0,
                last_error: Some("simulated failure".to_string()),
                updated_at_unix_ms: 1,
            }),
        )
        .expect("seed binding should succeed");

        let result = settle(execute_cluster_pane_retry(
            &runtime,
            None,
            &ClusterPaneRetryArgs {
                pane: PaneRetryRef::Active,
                on_failure: RetryFailurePolicy::Abort,
                retries: 0,
            },
        ))
        .expect("retry should succeed");

        assert_eq!(result.target, "db-a");
        let old_pane_id = old_pane.to_string();
        assert_eq!(result.old_pane_id.as_deref(), Some(old_pane_id.as_str()));
        assert_ne!(
            result.new_pane_id, old_pane_id,
            "retry should create replacement pane"
        );

        let old_binding = get_cluster_pane_binding(&runtime, &old_pane.to_string())
            .expect("old binding lookup should succeed");
        assert!(old_binding.is_none(), "old pane binding should be cleared");

        let new_binding = get_cluster_pane_binding(&runtime, &result.new_pane_id)
            .expect("new binding lookup should succeed")
            .expect("new binding should exist");
        assert_eq!(new_binding.state, ClusterConnectionState::Ready);

        let panes = runtime
            .pane_list(&PaneListRequest { session: None })
            .expect("pane list should succeed")
            .panes;
        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0].id.to_string(), result.new_pane_id);
    }

    #[test]
    fn end_to_end_cluster_up_retry_and_events_flow_is_consistent() {
        let runtime = FakeRuntime::default();
        runtime.set_health("db-a", true);
        runtime.set_health_sequence("db-a", vec![true, false]);

        let inventory = ClusterInventory {
            clusters: BTreeMap::from([("prod".to_string(), vec!["db-a".to_string()])]),
            saved_hosts: BTreeSet::from(["db-a".to_string()]),
        };

        let up = settle(execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Continue,
                retries: 0,
            },
        ))
        .expect("cluster up should return partial success");
        assert_eq!(up.statuses.len(), 1);
        assert!(matches!(up.statuses[0].state, ClusterHostState::Degraded));
        let degraded_pane_id = up.statuses[0]
            .pane_id
            .clone()
            .expect("degraded launch should keep pane for retry");

        let retry = settle(execute_cluster_pane_retry(
            &runtime,
            None,
            &ClusterPaneRetryArgs {
                pane: PaneRetryRef::Active,
                on_failure: RetryFailurePolicy::Abort,
                retries: 0,
            },
        ))
        .expect("retry should recover pane to ready");
        assert_eq!(retry.target, "db-a");
        assert_eq!(
            retry.old_pane_id.as_deref(),
            Some(degraded_pane_id.as_str())
        );

        let events = get_cluster_connection_events(&runtime).expect("events should load");
        let target_events: Vec<&ClusterConnectionEvent> = events
            .iter()
            .filter(|event| event.target.as_deref() == Some("db-a"))
            .collect();
        assert!(
            target_events
                .iter()
                .any(|event| event.state == ClusterConnectionState::Connecting),
            "expected connecting event"
        );
        assert!(
            target_events
                .iter()
                .any(|event| event.state == ClusterConnectionState::Degraded),
            "expected degraded event"
        );
        assert!(
            target_events
                .iter()
                .any(|event| event.state == ClusterConnectionState::Retrying),
            "expected retrying event"
        );
        assert!(
            target_events
                .iter()
                .any(|event| event.state == ClusterConnectionState::Ready),
            "expected ready event"
        );

        let filtered_ready = filter_cluster_events(
            events,
            &ClusterEventsArgs {
                format: ClusterEventsFormat::Text,
                cluster: Some("prod".to_string()),
                target: Some("db-a".to_string()),
                state: Some(ClusterConnectionState::Ready),
                since_unix_ms: None,
                limit: Some(1),
            },
        );
        assert_eq!(filtered_ready.len(), 1);
        assert_eq!(filtered_ready[0].state, ClusterConnectionState::Ready);
    }

    #[test]
    fn end_to_end_cluster_up_abort_preserves_partial_state_and_event_tail() {
        let runtime = FakeRuntime::default();
        runtime.set_health("db-ok", true);
        runtime.set_health("db-fail", true);
        runtime.fail_launch_for("db-fail");

        let inventory = ClusterInventory {
            clusters: BTreeMap::from([(
                "prod".to_string(),
                vec![
                    "db-ok".to_string(),
                    "db-fail".to_string(),
                    "db-after".to_string(),
                ],
            )]),
            saved_hosts: BTreeSet::from([
                "db-ok".to_string(),
                "db-fail".to_string(),
                "db-after".to_string(),
            ]),
        };

        let error = settle(execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Abort,
                retries: 0,
            },
        ))
        .expect_err("abort should stop on launch failure");
        assert!(error.contains("pane launch failed"));

        let panes = runtime
            .pane_list(&PaneListRequest { session: None })
            .expect("pane list should succeed")
            .panes;
        assert_eq!(panes.len(), 1, "already launched pane should remain");

        let events = get_cluster_connection_events(&runtime).expect("events should load");
        let filtered = filter_cluster_events(
            events,
            &ClusterEventsArgs {
                format: ClusterEventsFormat::Text,
                cluster: Some("prod".to_string()),
                target: None,
                state: None,
                since_unix_ms: None,
                limit: Some(1),
            },
        );
        assert_eq!(filtered.len(), 1);
        assert!(
            filtered[0].message.contains("pane launch failed")
                || filtered[0].state == ClusterConnectionState::Failed
        );
    }

    #[test]
    fn decide_failure_policy_action_non_prompt_modes_are_deterministic() {
        let decide = |policy| {
            settle(async {
                Ok::<_, String>(decide_failure_policy_action(policy, None, "db-a", "boom").await)
            })
            .unwrap()
        };
        assert_eq!(
            decide(RetryFailurePolicy::Abort),
            RetryPromptDecision::Abort
        );
        assert_eq!(
            decide(RetryFailurePolicy::Continue),
            RetryPromptDecision::Continue
        );
    }

    #[test]
    fn parse_cluster_target_from_pane_name_extracts_suffix() {
        assert_eq!(
            parse_cluster_target_from_pane_name(Some("prod:db-a")).as_deref(),
            Some("db-a")
        );
        assert_eq!(
            parse_cluster_target_from_pane_name(Some("host:cache-b")).as_deref(),
            Some("cache-b")
        );
        assert_eq!(parse_cluster_target_from_pane_name(Some("invalid")), None);
    }

    #[test]
    fn parse_cluster_pane_move_args_supports_active_host_short_form() {
        let parsed =
            parse_cluster_pane_move_args(&["db-b".to_string()]).expect("move args should parse");
        assert!(matches!(parsed.pane, PaneRetryRef::Active));
        assert_eq!(parsed.host, "db-b");
    }

    #[test]
    fn parse_cluster_pane_move_args_supports_pane_and_host_positional() {
        let parsed = parse_cluster_pane_move_args(&["2".to_string(), "db-b".to_string()])
            .expect("move args should parse");
        assert!(matches!(parsed.pane, PaneRetryRef::Index(2)));
        assert_eq!(parsed.host, "db-b");
    }

    #[test]
    fn parse_cluster_pane_move_args_requires_host() {
        let error = parse_cluster_pane_move_args(&["--pane".to_string(), "2".to_string()])
            .expect_err("host should be required");
        assert!(error.contains("requires --host"));
    }

    #[test]
    fn retarget_pane_name_preserves_prefix() {
        assert_eq!(
            retarget_pane_name(Some("prod:db-a"), "db-b").as_deref(),
            Some("prod:db-b")
        );
        assert_eq!(
            retarget_pane_name(Some("host:cache-a"), "cache-b").as_deref(),
            Some("host:cache-b")
        );
    }

    #[test]
    fn parse_cluster_and_target_from_pane_name_handles_cluster_and_host_prefix() {
        assert_eq!(
            parse_cluster_and_target_from_pane_name(Some("prod:db-a")),
            Some((Some("prod".to_string()), "db-a".to_string()))
        );
        assert_eq!(
            parse_cluster_and_target_from_pane_name(Some("host:db-a")),
            Some((None, "db-a".to_string()))
        );
    }

    #[test]
    fn retarget_pane_name_with_cluster_prefers_cluster_metadata() {
        assert_eq!(
            retarget_pane_name_with_cluster(Some("host:cache-a"), Some("prod"), "db-b").as_deref(),
            Some("prod:db-b")
        );
    }
}

#[cfg(test)]
mod canonical_metadata_tests {
    #[test]
    fn embedded_manifest_matches_definition_metadata() {
        let definition = super::plugin_definition();
        definition
            .validate()
            .expect("canonical embedded identity must validate");
    }
}
