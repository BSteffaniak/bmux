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
mod consensus_campaign;
pub mod consensus_driver;
pub mod consensus_engine;
pub mod consensus_membership;
pub mod consensus_model;
pub mod consensus_network;
pub mod consensus_runtime;
mod consensus_split;
pub mod consensus_storage;
pub mod consensus_wire;
pub mod control_codec;
pub mod control_state;
mod control_watch;
mod dedup_pruning;
pub(crate) mod durable_storage;
pub(crate) mod endpoint;
pub(crate) mod events;
mod gateway;
mod ids;
pub(crate) mod invite;
pub(crate) mod member_trust;
pub(crate) mod membership;
mod native_consensus_service;
pub(crate) mod onboarding;
pub mod owned_vote_store;
pub(crate) mod pane;
pub mod placement;
pub mod principal_bootstrap;
mod providers;
#[cfg(feature = "simulator")]
pub mod simulator;
mod storage;
pub mod transfer_staging;
pub mod worker_leases;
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
pub(crate) use onboarding::{
    run_cluster_create, run_cluster_invite, run_cluster_workspace_attach,
    run_cluster_workspace_create, run_cluster_workspace_list, run_cluster_workspace_remove,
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
pub(crate) use std::time::UNIX_EPOCH;
pub(crate) use switchy_thread::sync::Arc;

pub(crate) const CLUSTER_PANE_BINDING_PREFIX: &str = "cluster.pane.";
pub(crate) const CLUSTER_CONNECTION_EVENTS_MAX: usize = 256;

#[derive(Default)]
pub struct ClusterPlugin {
    node_identity: switchy_thread::sync::RwLock<Option<NodeIdentity>>,
    cluster_id: switchy_thread::sync::RwLock<Option<ClusterId>>,
    nodes: consensus_network::ConsensusNodeRegistry,
    bootstrap: Arc<switchy_async::sync::Mutex<()>>,
    /// This instance's bound on concurrent owned-store recovery copies; never
    /// shared with other plugin instances through process-wide state.
    preflight: owned_vote_store::PreflightAdmission,
    /// What this instance's member trust passes share.
    trust: member_trust::Passes,
    /// A one-command CLI instance never hosts the node's consensus runtime:
    /// the server owns the retained consensus history and endpoint, and a second
    /// node in the command process would contend for that exclusive store.
    command_scoped: bool,
    /// Host services of the current activation. They mint a fresh invocation
    /// per call and fail closed once deactivation begins, so the persistent
    /// consensus runtime (peer RPCs, reconciler) may outlive the request that
    /// started it. Never a request-scoped caller.
    activation_caller: switchy_thread::sync::RwLock<Option<Arc<bmux_plugin::TypedServiceCaller>>>,
    /// This instance's gateway breaker, cooldown and history state.
    gateway: Arc<gateway::GatewayRuntime>,
    /// The prompt and action ports a frontend host supplied this instance's
    /// activation: the prompt failure policy asks through them.
    frontend: bmux_plugin::activation_ports::ActivationPorts,
    /// Whether this is a frontend instance: it binds the ports and hosts no
    /// node identity or consensus runtime.
    is_frontend: switchy_thread::sync::atomic::AtomicBool,
    /// The worker registry, observing executions for connections (`cluster-worker-stream`), set
    /// when the typed services register.
    observer: switchy_thread::sync::RwLock<Option<Arc<dyn worker_runtime::ExecutionObserver>>>,
    /// Connections watching the control state (`cluster-control-watch`).
    control_watch: Arc<control_watch::ControlWatch>,
    /// The push sink the activation's host offered.
    wire_sink: switchy_thread::sync::RwLock<Option<Arc<dyn bmux_plugin_sdk::WireEventSink>>>,
    /// The typed handles this activation's generated providers answer with.
    handles: switchy_thread::sync::RwLock<Option<Arc<providers::Handles>>>,
}

const NO_ACTIVATION: &str = "cluster consensus requires an active plugin activation";

impl ClusterPlugin {
    /// `cluster-control-watch` `watch`: push the caller's connection each new control revision.
    fn control_watch_route(
        &self,
        context: &NativeServiceContext,
        enabled: bool,
    ) -> Result<u64, bmux_cluster_plugin_api::cluster_types::ControlServiceError> {
        use bmux_cluster_plugin_api::cluster_types::ControlServiceError;
        let internal = |reason: String| ControlServiceError::Internal { reason };
        (|| {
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
                .watch(client, enabled, &node, sink)
                .map_err(internal)
        })()
    }

    /// `cluster-worker-stream` `observe`: push the caller's connection frames of the executions
    /// its leases authorize.
    async fn observe_route(
        &self,
        context: &NativeServiceContext,
        authorities: Vec<bmux_cluster_plugin_api::cluster_types::WorkerAuthority>,
        max_history_lines: u32,
    ) -> Result<
        Result<
            Vec<bmux_cluster_plugin_api::cluster_types::ObservedExecution>,
            bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
        >,
        ServiceResponse,
    > {
        use bmux_cluster_plugin_api::cluster_types::WorkerServiceError;
        let Some(client_id) = context.caller_client_id else {
            return Ok(Err(WorkerServiceError::InvalidRequest {
                reason: "observing needs a client connection to push frames to".to_string(),
            }));
        };
        let Some(observer) = self
            .observer
            .read()
            .ok()
            .and_then(|observer| observer.clone())
        else {
            return Ok(Err(WorkerServiceError::Unavailable {
                reason: "this node is not running a worker".to_string(),
            }));
        };
        Ok(observer
            .observe(client_id, &authorities, max_history_lines)
            .await)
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
    slot: &switchy_thread::sync::RwLock<T>,
) -> std::result::Result<
    switchy_thread::sync::RwLockWriteGuard<'_, T>,
    bmux_plugin_sdk::PluginCommandError,
> {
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
    let deadline = bmux_plugin_sdk::rt::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match local_consensus_member(caller) {
            Ok(member) => return Ok(member),
            Err(error) if bmux_plugin_sdk::rt::time::Instant::now() < deadline => {
                switchy_log::debug!(%error, "retrying local consensus member read");
                bmux_plugin_sdk::rt::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Starts this member's consensus node, and a new one whenever its disk was full. Fails when the
/// first one does not start.
async fn ensure_persistent_consensus_runtime(
    caller: Arc<bmux_plugin::TypedServiceCaller>,
    state_dir: PathBuf,
    nodes: consensus_network::ConsensusNodeRegistry,
    bootstrap: Arc<switchy_async::sync::Mutex<()>>,
    preflight: owned_vote_store::PreflightAdmission,
    trust: member_trust::Passes,
) -> Result<(), String> {
    let activity = nodes.activity();
    let start = consensus_node_starter(
        caller,
        state_dir,
        nodes.clone(),
        bootstrap,
        preflight,
        trust,
        activity.clone(),
    );
    if let Some(node) = start().await? {
        bmux_plugin_sdk::rt::spawn(keep_consensus_node(
            Some(node),
            None,
            start,
            nodes,
            activity,
        ));
    }
    Ok(())
}

type Started = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<Option<consensus_runtime::ConsensusNode>, String>>
            + Send,
    >,
>;

fn consensus_node_starter(
    caller: Arc<bmux_plugin::TypedServiceCaller>,
    state_dir: PathBuf,
    nodes: consensus_network::ConsensusNodeRegistry,
    bootstrap: Arc<switchy_async::sync::Mutex<()>>,
    preflight: owned_vote_store::PreflightAdmission,
    trust: member_trust::Passes,
    activity: consensus_network::Activity,
) -> impl Fn() -> Started + Send + Sync {
    move || {
        Box::pin(start_consensus_node(
            Arc::clone(&caller),
            state_dir.clone(),
            nodes.clone(),
            Arc::clone(&bootstrap),
            preflight.clone(),
            trust.clone(),
            activity.clone(),
        ))
    }
}

/// How long to wait before each new attempt to start a node, as for room on a full disk.
const START_RETRY: std::time::Duration = std::time::Duration::from_secs(2);

/// Keeps a consensus node running until `activity` ends: `node`, or else one that `start` starts,
/// and a new one whenever its disk was full. Ends when there is nothing to run, or when the node
/// stops for another reason. Requests wait during a start, `starting` if that is under way.
async fn keep_consensus_node(
    mut node: Option<consensus_runtime::ConsensusNode>,
    mut starting: Option<consensus_network::NodeStart>,
    start: impl Fn() -> Started + Send + Sync,
    nodes: consensus_network::ConsensusNodeRegistry,
    activity: consensus_network::Activity,
) {
    let mut reported = String::new();
    // Whether a node that should run did not.
    let mut missing = false;
    loop {
        if let Some(running) = node.take() {
            // Before the node goes, so that no request finds neither it nor its start.
            starting = Some(nodes.starting());
            if !release_out_of_space_node(&running, &nodes, &activity).await {
                return;
            }
            missing = true;
        } else if activity.has_ended() {
            return;
        } else {
            let attempt = starting.take().unwrap_or_else(|| nodes.starting());
            let result = start().await;
            attempt.ended(&result);
            match result {
                Ok(Some(started)) => {
                    if std::mem::take(&mut missing) {
                        // The first report may be lost: the log can be on the same disk.
                        switchy_log::warn!(node_id = %started.node_id(), "cluster consensus node runs again");
                    }
                    reported.clear();
                    node = Some(started);
                    continue;
                }
                Ok(None) => return,
                Err(error) if error == reported => {}
                Err(error) => {
                    switchy_log::error!(%error, "cluster consensus node does not start; trying again");
                    reported = error;
                    missing = true;
                }
            }
        }
        switchy_async::select! {
            () = activity.ended() => return,
            () = bmux_plugin_sdk::rt::time::sleep(START_RETRY) => {}
        }
    }
}

/// Waits until `node` stops. If that is because its disk was full, releases its store and returns
/// whether a new node can take over. A voter must not need its server restarted for that: the
/// others would be one failure closer to having no quorum, and nobody would know.
async fn release_out_of_space_node(
    node: &consensus_runtime::ConsensusNode,
    nodes: &consensus_network::ConsensusNodeRegistry,
    activity: &consensus_network::Activity,
) -> bool {
    let Some(failure) = node.storage_failure().await else {
        return false;
    };
    let node_id = node.node_id();
    switchy_log::error!(%node_id, error = %failure.error, out_of_space = failure.out_of_space, "consensus storage failed");
    if !failure.out_of_space {
        return false;
    }
    // Calls still in flight hold the store a little longer. However long that is, this node is
    // replaced once they end.
    let mut reported = false;
    while let Err(error) = node.shutdown().await {
        if activity.has_ended() {
            return false;
        }
        if !std::mem::replace(&mut reported, true) {
            switchy_log::error!(%node_id, %error, "consensus storage stays closed until they end");
        }
    }
    if let Err(error) = nodes.remove(node_id) {
        switchy_log::error!(%node_id, %error, "consensus storage stays closed until the server restarts");
        return false;
    }
    true
}

/// The founding membership is durable before the first election
/// finishes. Do not publish the first control mutation until this node
/// can establish quorum authority; a stale local view is not leadership.
/// A sole voter is its own quorum, so its election always ends; the
/// deadline only bounds a node that never runs one.
async fn founding_quorum(node: &consensus_runtime::ConsensusNode) -> Result<(), String> {
    let deadline = bmux_plugin_sdk::rt::time::Instant::now() + consensus_runtime::QUORUM_WAIT;
    loop {
        let seen = node.status();
        match node.linearizable_control_state().await {
            Ok(_) => return Ok(()),
            Err(consensus_runtime::ConsensusReadError::NotLeader(_)) => {
                if !node.await_new_leader(&seen, deadline).await {
                    return Err("timed out waiting for initial quorum authority".to_string());
                }
            }
            // Not confirmed yet: read again once the engine moves on.
            Err(consensus_runtime::ConsensusReadError::QuorumUnavailable(_)) => {
                let mut status = node.status_watch();
                let moved = status.wait_for(|now| *now != seen);
                if !matches!(
                    bmux_plugin_sdk::rt::time::timeout_at(deadline, moved).await,
                    Ok(Ok(_))
                ) {
                    return Err("timed out waiting for initial quorum authority".to_string());
                }
            }
            Err(error) => return Err(format!("initial quorum read failed: {error:?}")),
        }
    }
}

/// Starts this member's consensus node, unless it has none or runs one, or `activity` ended.
async fn start_consensus_node(
    caller: Arc<bmux_plugin::TypedServiceCaller>,
    state_dir: PathBuf,
    nodes: consensus_network::ConsensusNodeRegistry,
    bootstrap: Arc<switchy_async::sync::Mutex<()>>,
    preflight: owned_vote_store::PreflightAdmission,
    trust: member_trust::Passes,
    activity: consensus_network::Activity,
) -> Result<Option<consensus_runtime::ConsensusNode>, String> {
    let _start_guard = bootstrap.lock().await;
    if activity.has_ended() {
        return Ok(None);
    }
    let Some((cluster_id, identity, member, single_member)) =
        settled_local_consensus_member(caller.as_ref()).await?
    else {
        return Ok(None);
    };
    let endpoint = member.endpoint.clone().ok_or_else(|| {
        format!(
            "active consensus voter {} has no advertised endpoint; set plugins.settings.\"bmux.cluster\".consensus_endpoint or advertise it during enrollment",
            identity.node_id()
        )
    })?;
    let node_id = *identity.node_id();
    if nodes.contains(node_id)? {
        return Ok(None);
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
        let founded = match founding_quorum(&node).await {
            Ok(()) => {
                consensus_membership::publish_members(
                    node.clone(),
                    &identity.node_id().to_string(),
                    [member],
                )
                .await
            }
            Err(error) => Err(error),
        };
        // Asked for again, it starts afresh.
        if let Err(error) = founded {
            node.shutdown()
                .await
                .map_err(|cleanup| format!("consensus cleanup required: {cleanup}"))?;
            let _ = nodes.remove(node_id);
            return Err(error);
        }
    }
    let trust_caller = Arc::clone(&caller);
    let trust_node = node.clone();
    let local_node_id = node_id.to_string();
    let trust_nodes = nodes.clone();
    bmux_plugin_sdk::rt::spawn(async move {
        reconcile_member_trust(trust, trust_caller, trust_node, trust_nodes, local_node_id).await;
    });
    bmux_plugin_sdk::rt::spawn(dedup_pruning::run(node.clone()));
    let reconciler_node = node.clone();
    bmux_plugin_sdk::rt::spawn(async move {
        worker_reconciler::run(caller, identity, reconciler_node, nodes).await;
    });
    switchy_log::info!(%node_id, %endpoint, "cluster consensus node started");
    Ok(Some(node))
}

/// Reconcile member transport trust as this plugin (its activation caller),
/// not as the request being served: a redeem arrives on the joiner's remote
/// stream, whose origin may not change this machine's connections state.
async fn reconcile_member_trust_now(
    trust: &member_trust::Passes,
    activation_caller: Option<&Arc<bmux_plugin::TypedServiceCaller>>,
    local_node_id: &str,
    members: &[ClusterMember],
) {
    if let Some(caller) = activation_caller {
        member_trust::reconcile(trust, caller.as_ref(), local_node_id, members).await;
    } else {
        switchy_log::warn!(
            "cluster member transport trust skipped: no activation caller in this process"
        );
    }
}

/// How often member trust looks for invite pairings to settle when nothing
/// else wakes it.
const PENDING_INVITE_TICK: std::time::Duration = std::time::Duration::from_secs(60);

/// Keep this node's paired-transport trust in line with committed
/// membership: each committed change that alters the member list reconciles
/// saved hosts and admitted devices. Ends when the consensus node stops.
async fn reconcile_member_trust(
    trust: member_trust::Passes,
    caller: Arc<bmux_plugin::TypedServiceCaller>,
    node: consensus_runtime::ConsensusNode,
    nodes: consensus_network::ConsensusNodeRegistry,
    local_node_id: String,
) {
    let mut revisions = node.revision_watch();
    let mut last: Option<Vec<ClusterMember>> = None;
    let mut recheck_at: Option<bmux_plugin_sdk::rt::time::Instant> = None;
    // Once its cluster is left, what the node last knew would trust that cluster's machines again.
    while nodes.runs(&node) {
        if let Ok(view) = node.read_stale_view()
            && last.as_ref() != Some(&view.members)
        {
            let members = view.members;
            let reconciled =
                member_trust::reconcile(&trust, caller.as_ref(), &local_node_id, &members).await;
            recheck_at = reconciled.recheck_at;
            // Retry problems on the next committed change.
            if reconciled.problems.is_empty() {
                last = Some(members);
            }
        }
        // A member that left is released when its grace ends, and an invite
        // pairing when it expires, even if nothing else commits meanwhile.
        // An invite noted since the last pass is found on the next tick.
        let wait = recheck_at
            .map_or(PENDING_INVITE_TICK, |at| {
                at.saturating_duration_since(bmux_plugin_sdk::rt::time::Instant::now())
            })
            .min(PENDING_INVITE_TICK);
        switchy_async::select! {
            changed = revisions.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = bmux_plugin_sdk::rt::time::sleep(wait) => {
                if recheck_at.is_some_and(|at| at <= bmux_plugin_sdk::rt::time::Instant::now())
                    || member_trust::has_pending_invites(caller.as_ref()).unwrap_or(false)
                {
                    last = None;
                }
            }
        }
    }
}

/// Generated command handlers: every command runs the plugin's command router
/// (gateway routing, then the command), awaiting its host calls.
macro_rules! cluster_commands {
    (own: [$($own:ident => $handler:ident),* $(,)?]; $($method:ident),* $(,)?) => {
        impl declaration::Commands for ClusterPlugin {
            $(
                // Commands with an async body of their own: the launch
                // commands, whose prompt failure policy awaits an answer
                // (`run_prompting_command`), the launch report, and the
                // invite, which ends when it is cancelled.
                async fn $own(
                    &self,
                    cx: &bmux_plugin_sdk::author::Call,
                    context: NativeCommandContext,
                ) -> bmux_plugin_sdk::author::Result<i32> {
                    self.$handler(cx, context).await
                }
            )*
            $(
                async fn $method(
                    &self,
                    _cx: &bmux_plugin_sdk::author::Call,
                    context: NativeCommandContext,
                ) -> bmux_plugin_sdk::author::Result<i32> {
                    self.run_command(&context).await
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
        cluster_invite => run_invite,
    ];
    cluster_init,
    cluster_enrollment_token_create,
    cluster_enrollment_list,
    cluster_enrollment_revoke,
    cluster_credential_rotate,
    cluster_member_revoke,
    cluster_create,
    cluster_join,
    cluster_workspace_create,
    cluster_workspace_list,
    cluster_workspace_attach,
    cluster_workspace_remove,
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
    /// A frontend instance binds the prompt and action ports its host
    /// supplied and does nothing else. A backend instance loads the node's
    /// identity, builds its typed providers and (outside a one-command
    /// instance) starts the persistent consensus runtime on a task of this
    /// activation.
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        if cx.lifecycle().scope.role == ComponentRole::Frontend {
            self.frontend.activate(cx.lifecycle())?;
            self.is_frontend
                .store(true, switchy_thread::sync::atomic::Ordering::Release);
            // A launch an attachment starts reaches this plugin's storage
            // through the kept activation's host services.
            *slot_mut(&self.activation_caller)? = Some(Arc::new(
                bmux_plugin::TypedServiceCaller::from_lifecycle_context(cx.native()),
            ));
            return Ok(());
        }
        // A backend host may still offer ports; without them it asks no one.
        let _ = self.frontend.activate(cx.lifecycle());
        let context = cx.native_with_capabilities();
        self.activate_backend(&context).await?;
        if self.command_scoped {
            return Ok(());
        }
        let Some(tasks) = cx.tasks().cloned() else {
            return Ok(());
        };
        let caller = self
            .activation_caller()
            .map_err(PluginCommandError::failed)?;
        let state_dir = PathBuf::from(&context.connection.state_dir);
        let nodes = self.nodes.clone();
        let bootstrap = Arc::clone(&self.bootstrap);
        let preflight = self.preflight.clone();
        let trust = self.trust.clone();
        // From here on, as requests may come before the task runs.
        let starting = nodes.starting();
        drop(
            tasks.spawn_with_name("bmux-cluster-consensus-bootstrap", async move {
                let activity = nodes.activity();
                let start = consensus_node_starter(
                    caller,
                    state_dir,
                    nodes.clone(),
                    bootstrap,
                    preflight,
                    trust,
                    activity.clone(),
                );
                keep_consensus_node(None, Some(starting), start, nodes, activity).await;
            }),
        );
        Ok(())
    }

    /// The host aborted this activation's tasks before this hook; the
    /// consensus node is shut down here.
    async fn deactivate(&self, cx: &mut Deactivation) -> author::Result<()> {
        if self.frontend_only() {
            *slot_mut(&self.activation_caller)? = None;
            self.frontend.close(cx.lifecycle())?;
            return self.frontend.drained(cx.lifecycle());
        }
        self.frontend
            .close(cx.lifecycle())
            .and_then(|()| self.frontend.drained(cx.lifecycle()))?;
        *slot_mut(&self.activation_caller)? = None;
        if let Ok(mut handles) = self.handles.write() {
            *handles = None;
        }
        // One that is starting registers first, and none starts after it.
        self.nodes.end_activity();
        let _start_guard = self.bootstrap.lock().await;
        if let Some(identity) = self.node_identity().as_ref() {
            let node_id = *identity.node_id();
            if let Ok(node) = self.nodes.get(node_id) {
                node.shutdown().await.map_err(|error| {
                    PluginCommandError::failed(format!("consensus shutdown failed: {error}"))
                })?;
                self.nodes
                    .remove(node_id)
                    .map_err(PluginCommandError::failed)?;
            }
        }
        Ok(())
    }

    fn declare(d: &mut Declarations<Self>) {
        d.commands::<dyn declaration::Commands>()
            // Every provider admits its invocation by the invocation's own
            // context (the origin checks the cluster keeps for remote peers).
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_query::v1::ClusterQuery>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_command::v1::ClusterCommand>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_protocol_refresh::v1::ClusterProtocolRefresh>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_principal_bootstrap::v1::ClusterPrincipalBootstrap>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_capability_publication::v1::ClusterCapabilityPublication>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_control_command_v1::v1::ClusterControlCommand>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_bounded_control_command::v1::ClusterBoundedControlCommand>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_control_command_v2::v2::ClusterControlCommand>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_control_state_v1::v1::ClusterControlState>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_control_state_v2::v2::ClusterControlState>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_attach_command::v1::ClusterAttachCommand>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_attach_state::v2::ClusterAttachState>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_worker_command::v3::ClusterWorkerCommand>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_worker_state::v2::ClusterWorkerState>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_control_watch::v1::ClusterControlWatch>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_worker_stream::v1::ClusterWorkerStream>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_consensus_transfer::v1::ClusterConsensusTransfer>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_consensus_rpc_v1::v1::ClusterConsensusRpc>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_consensus_rpc_v2::v2::ClusterConsensusRpc>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_consensus_snapshot::v1::ClusterConsensusSnapshot>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_peer_auth::v1::ClusterPeerAuth>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_peer_read::v1::ClusterPeerRead>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_peer_observe::v1::ClusterPeerObserve>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_peer_mutate::v1::ClusterPeerMutate>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_peer_lease::v1::ClusterPeerLease>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_peer_voter_change::v1::ClusterPeerVoterChange>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_workspace_command_v1::v1::ClusterWorkspaceCommand>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_workspace_command_v2::v2::ClusterWorkspaceCommand>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_workspace_state::v1::ClusterWorkspaceState>()
            .provide_with_service_context::<dyn bmux_cluster_plugin_api::cluster_connection_events::v1::ClusterConnectionEvents>();
    }
}

impl ClusterPlugin {
    // This plugin uses the default no-op event handler. Taking an event write
    // lock can prevent reentrant Raft RPC readers while a quorum read is pending.

    async fn activate_backend(
        &self,
        context: &bmux_plugin_sdk::NativeLifecycleContext,
    ) -> std::result::Result<(), PluginCommandError> {
        durable_storage::configure(&context.connection.data_dir)
            .map_err(PluginCommandError::failed)?;
        finish_interrupted_leave(context).map_err(|error| {
            PluginCommandError::failed(format!("failed finishing the last cluster leave: {error}"))
        })?;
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
        *slot_mut(&self.node_identity)? = Some(node_identity.clone());
        *slot_mut(&self.cluster_id)? = cluster_id;
        let caller = Arc::new(bmux_plugin::TypedServiceCaller::from_lifecycle_context(
            context,
        ));
        *slot_mut(&self.activation_caller)? = Some(Arc::clone(&caller));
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
        let handles = self.typed_handles(caller, &node_identity).await;
        *slot_mut(&self.handles)? = handles.map(Arc::new);
        Ok(())
    }

    /// Go on as a new node, whose identity `context` creates: the last one left with its
    /// cluster.
    /// Run `cluster invite` until it is done or cancelled. It waits for someone to run a command
    /// on another machine, and a server that stops waits for it: as when its owner interrupts
    /// it, reconciliation revokes a pairing it leaves.
    async fn run_invite(
        &self,
        cx: &bmux_plugin_sdk::author::Call,
        context: NativeCommandContext,
    ) -> bmux_plugin_sdk::author::Result<i32> {
        let Some(cancellation) = cx.cancellation() else {
            return self.run_command(&context).await;
        };
        let cancelled = cancellation.waiter();
        switchy_async::select! {
            biased;
            done = self.run_command(&context) => done,
            () = std::future::poll_fn(|cx| cancelled.poll_cancelled(cx)) => {
                Err(PluginCommandError::failed("the invite was cancelled"))
            }
        }
    }

    async fn renew_node_identity(
        &self,
        context: &NativeServiceContext,
        caller: Arc<bmux_plugin::TypedServiceCaller>,
    ) -> Result<(), String> {
        let identity = load_or_create_node_identity(context)?;
        *slot_mut(&self.node_identity).map_err(|error| error.to_string())? = Some(identity.clone());
        *slot_mut(&self.cluster_id).map_err(|error| error.to_string())? = None;
        let handles = self.typed_handles(caller, &identity).await;
        *slot_mut(&self.handles).map_err(|error| error.to_string())? = handles.map(Arc::new);
        Ok(())
    }

    fn frontend_only(&self) -> bool {
        self.is_frontend
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
    }

    /// The typed handles this activation's generated providers answer with:
    /// the control, attach, worker and consensus services, which reach the
    /// host through the activation's services. `None` when the worker
    /// registry cannot be restored.
    async fn typed_handles(
        &self,
        caller: Arc<bmux_plugin::TypedServiceCaller>,
        identity: &NodeIdentity,
    ) -> Option<providers::Handles> {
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
        let attach = Arc::new(attach_state::AttachStateServiceHandle::new(
            caller.clone(),
            *identity.node_id(),
            control.clone(),
        ));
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
        if let Err(error) = durable_worker.restore_and_reconcile().await {
            switchy_log::error!(%error, "failed restoring worker registry");
            return None;
        }
        let worker = Arc::new(worker_runtime::WorkerServiceHandle::from_durable(
            durable_worker,
        ));
        if let Ok(mut observer) = self.observer.write() {
            *observer = Some(worker.clone());
        }
        Some(providers::Handles {
            capability_publication: control.clone(),
            protocol_refresh: control.clone(),
            principal_bootstrap: control.clone(),
            bounded_control_command: control.clone(),
            control_command_v2: control.clone(),
            control_state_v2: control,
            attach_command: attach.clone(),
            attach_state: attach,
            worker_command: worker.clone(),
            worker_state: worker,
            consensus_rpc_v1: consensus_rpc.clone(),
            consensus_rpc_v2: consensus_rpc.clone(),
            consensus_transfer: consensus_rpc.clone(),
            consensus_snapshot: consensus_rpc,
        })
    }

    async fn run_command(&self, context: &NativeCommandContext) -> Result<i32, PluginCommandError> {
        durable_storage::configure(&context.connection.data_dir)
            .map_err(PluginCommandError::failed)?;
        let gateway_result = if gateway::routes_command(&context.command) {
            gateway::run_command(
                &self.gateway,
                context,
                "bmux.cluster",
                &context.command,
                &context.arguments,
            )
            .await
            .map_err(|error| PluginCommandError::failed(error.to_string()))?
        } else {
            None
        };
        if let Some(code) = gateway_result {
            return Ok(i32::from(code));
        }

        bmux_plugin_sdk::route_command!(context, {
            "cluster-init" => run_cluster_init(context).await.map_err(PluginCommandError::from),
            "cluster-enrollment-token-create" => run_cluster_enrollment_token_create(context).await.map_err(PluginCommandError::from),
            "cluster-enrollment-list" => run_cluster_enrollment_list(context).await.map_err(PluginCommandError::from),
            "cluster-enrollment-revoke" => run_cluster_enrollment_revoke(context).await.map_err(PluginCommandError::from),
            "cluster-credential-rotate" => run_cluster_credential_rotate(context).await.map_err(PluginCommandError::from),
            "cluster-member-revoke" => run_cluster_member_revoke(context).await.map_err(PluginCommandError::from),
            "cluster-create" => run_cluster_create(context).await.map_err(PluginCommandError::from),
            "cluster-invite" => run_cluster_invite(context).await.map_err(PluginCommandError::from),
            "cluster-join" => run_cluster_join(context).await.map_err(PluginCommandError::from),
            "cluster-workspace-create" => run_cluster_workspace_create(context).await.map_err(PluginCommandError::from),
            "cluster-workspace-list" => run_cluster_workspace_list(context).await.map_err(PluginCommandError::from),
            "cluster-workspace-attach" => run_cluster_workspace_attach(context).await.map_err(PluginCommandError::from),
            "cluster-workspace-remove" => run_cluster_workspace_remove(context).await.map_err(PluginCommandError::from),
            "cluster-leave" => run_cluster_leave(context).await.map_err(PluginCommandError::from),
            "cluster-members" => run_cluster_members(context).await.map_err(PluginCommandError::from),
            "cluster-hosts" => run_cluster_hosts(context).await.map_err(PluginCommandError::from),
            "cluster-status" => run_cluster_status(context).await.map_err(PluginCommandError::from),
            "cluster-doctor" => run_cluster_doctor(context).await.map_err(PluginCommandError::from),
            "cluster-events" => run_cluster_events(context).map_err(PluginCommandError::from),
            "cluster-pane-new" => run_cluster_pane_new(context).await.map_err(PluginCommandError::from),
            "cluster-pane-move" => run_cluster_pane_move(context).await.map_err(PluginCommandError::from)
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
            return self.start_attached_launch(cx, &context, ports).await;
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
    ///
    /// The host carries the command's async route into the command's
    /// callback entry, not into this async body (a dynamic library reaches
    /// it only from inside an entry), so it is captured inside one
    /// (`blocking_entered`).
    async fn start_attached_launch(
        &self,
        cx: &Call,
        context: &NativeCommandContext,
        (prompts, actions): bmux_plugin::activation_ports::Ports,
    ) -> author::Result<i32> {
        let route = cx
            .blocking_entered("cluster-attached-launch-route", || {
                bmux_plugin::capture_async_command_route(bmux_plugin::ASYNC_SERVICE_ROUTE_V1)
            })
            .await?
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
        let job = AttachedLaunchJob::plan(context)
            .await
            .map_err(PluginCommandError::failed)?;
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
            switchy_process::println!("{message}");
        }
        std::future::ready(Ok(EXIT_OK))
    }
}

async fn authoritative_members(
    ctx: &NativeServiceContext,
    nodes: &consensus_network::ConsensusNodeRegistry,
) -> Result<ClusterMemberList, String> {
    authoritative_members_via(ctx, nodes, None::<&Arc<bmux_plugin::TypedServiceCaller>>).await
}

/// [`authoritative_members`], forwarding a read this node cannot serve (it does not lead)
/// as `forwarder` when given. A request that arrived from a peer must forward as this
/// plugin (its activation caller): the peer's remote stream may not dial endpoints.
async fn authoritative_members_via<C, F>(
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
    let view = async {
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
    }
    .await
    .map_err(|error| format!("authoritative membership read failed: {error:?}"))?;
    Ok(ClusterMemberList {
        cluster_id: Some(cluster_id),
        membership_epoch: view.membership_epoch,
        members: view.members,
    })
}

/// How long a request waits for this machine's consensus node to start.
const NODE_START_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The control service of this node's consensus runtime, for workspace
/// administration served in this process.
///
/// A server takes requests while its node still starts, so this waits for it.
async fn workspace_control_handle(
    ctx: &NativeServiceContext,
    nodes: &consensus_network::ConsensusNodeRegistry,
) -> Result<consensus_network::ControlServiceHandle<NativeServiceContext>, String> {
    let identity = load_or_create_node_identity(ctx)?;
    if !nodes.started(*identity.node_id(), NODE_START_WAIT).await? {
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

async fn reconcile_consensus_members(
    ctx: &NativeServiceContext,
    req: &bmux_cluster_plugin_api::cluster_command::client::ConsensusReconcileMembersRequest,
    nodes: &consensus_network::ConsensusNodeRegistry,
    trust: &member_trust::Passes,
    forwarder: Option<&Arc<bmux_plugin::TypedServiceCaller>>,
) -> Result<ClusterMemberList, VoterChangeFailure> {
    if req.authorization.action
        != bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAction::Add
    {
        return Err(VoterChangeFailure::Refused(
            "membership reconciliation requires an add authorization".into(),
        ));
    }
    apply_signed_voter_transition(
        ctx,
        &req.authorization,
        &req.members,
        nodes,
        trust,
        forwarder,
    )
    .await
}

/// Applies a signed voter transition at this node, which must lead.
///
/// A machine it adds may have joined through another member, and needs the log before it can
/// be a voter: this node keeps its record and trusts its connection first, as the member that
/// enrolled it did.
async fn lead_voter_transition(
    ctx: &NativeServiceContext,
    node: &consensus_runtime::ConsensusNode,
    authorization: &bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAuthorization,
    proposed: Vec<ClusterMember>,
    trust: &member_trust::Passes,
    activation_caller: Option<&Arc<bmux_plugin::TypedServiceCaller>>,
) -> Result<consensus_runtime::VoterTransitionApplied, consensus_runtime::VoterTransitionError> {
    if authorization.action
        == bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAction::Add
        && let Some(joining) = node.joining_voter(authorization, &proposed).await?
    {
        membership::remember_members(ctx, &[joining])
            .map_err(consensus_runtime::VoterTransitionError::Failed)?;
        node.refresh_members(ctx);
        reconcile_member_trust_now(
            trust,
            activation_caller,
            &node.node_id().to_string(),
            &proposed,
        )
        .await;
    }
    node.apply_voter_transition(authorization, proposed).await
}

/// The service error code of a voter change a leadership change interrupted:
/// the joiner redeems its enrollment again, or the leaver reads the members
/// again (a fresh authorization for the current membership epoch), and asks
/// once more.
pub(crate) const VOTER_CHANGE_LEADERSHIP_CHANGED: &str = "consensus_leadership_changed";

/// Why a signed voter transition was not applied.
#[derive(Debug)]
enum VoterChangeFailure {
    /// The leader's term ended while it applied the transition, or the voters
    /// changed after it was signed (see
    /// [`consensus_runtime::VoterTransitionError::LeadershipChanged`]). The
    /// authorization was not refused, but it may be stale now.
    LeadershipChanged(String),
    Refused(String),
}

impl std::fmt::Display for VoterChangeFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LeadershipChanged(reason) | Self::Refused(reason) => formatter.write_str(reason),
        }
    }
}

impl VoterChangeFailure {
    /// The service error code of it, `refused` if it was refused.
    const fn service_error(&self, refused: &'static str) -> &'static str {
        match self {
            Self::LeadershipChanged(_) => VOTER_CHANGE_LEADERSHIP_CHANGED,
            Self::Refused(_) => refused,
        }
    }
}

/// The committed members a machine asking to join as a voter would join, whose records are kept
/// here first: it may be one of them already, through another member. None for one that joins
/// as an observer.
///
/// # Errors
/// Fails when they cannot be read, or the machine is a member with other details.
async fn members_for_joiner(
    ctx: &NativeServiceContext,
    req: &ClusterCommandRedeemEnrollmentRequest,
    nodes: &consensus_network::ConsensusNodeRegistry,
    activation_caller: Option<&Arc<bmux_plugin::TypedServiceCaller>>,
) -> Result<Option<ClusterMemberList>, String> {
    let token = decode_and_verify_enrollment_token(&req.token, now_unix_ms())?;
    let capabilities = &token.claims.capabilities;
    if capabilities.consensus_role != ClusterConsensusRole::Voter {
        return Ok(None);
    }
    // The joiner asks over its remote stream, and this issuer may not lead (an election moved
    // leadership): forward the read as this plugin, which may dial the leader.
    let committed = authoritative_members_via(ctx, nodes, activation_caller).await?;
    if let Some(member) = committed
        .members
        .iter()
        .find(|member| member.node_id == req.node_id)
        && !is_joining_machine(member, req, capabilities)?
    {
        return Err(
            "enrollment conflicts with this machine's committed membership; have it leave the \
             cluster first"
                .to_string(),
        );
    }
    remember_members(ctx, &committed.members)?;
    membership::settle_joining_member(ctx, &req.node_id, &committed.members)?;
    Ok(Some(committed))
}

/// Applies a signed voter transition where Raft requires it: at the leader.
///
/// This node applies it when it leads. Otherwise it forwards the transition to
/// the leader it knows (`cluster-peer-voter-change`, which never forwards
/// again) as `forwarder`; when it knows none, or the leader it forwarded to no
/// longer leads, it waits for the next leader and tries again. A transition
/// refused for want of a leader was not proposed, so trying again is safe.
/// One a leadership change interrupted after it started is reported as
/// [`VoterChangeFailure::LeadershipChanged`]: it may have moved the epoch its
/// authorization was signed for, so only a fresh authorization may finish it.
async fn apply_signed_voter_transition(
    ctx: &NativeServiceContext,
    authorization: &bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAuthorization,
    proposed: &[ClusterMember],
    nodes: &consensus_network::ConsensusNodeRegistry,
    trust: &member_trust::Passes,
    forwarder: Option<&Arc<bmux_plugin::TypedServiceCaller>>,
) -> Result<ClusterMemberList, VoterChangeFailure> {
    use bmux_cluster_plugin_api::cluster_types::ControlServiceError;
    let identity = load_or_create_node_identity(ctx).map_err(VoterChangeFailure::Refused)?;
    let node = nodes.clone().active(*identity.node_id()).map_err(|error| {
        VoterChangeFailure::Refused(format!("consensus transition unavailable: {error:?}"))
    })?;
    let applied =
        |members: Result<ClusterMemberList, String>| members.map_err(VoterChangeFailure::Refused);
    let deadline = bmux_plugin_sdk::rt::time::Instant::now() + consensus_runtime::QUORUM_WAIT;
    loop {
        let seen = node.status();
        let refused = match lead_voter_transition(
            ctx,
            &node,
            authorization,
            proposed.to_vec(),
            trust,
            forwarder,
        )
        .await
        {
            Ok(_) => return applied(authoritative_members_via(ctx, nodes, forwarder).await),
            Err(consensus_runtime::VoterTransitionError::Failed(reason)) => {
                return Err(VoterChangeFailure::Refused(reason));
            }
            Err(consensus_runtime::VoterTransitionError::LeadershipChanged(reason)) => {
                return Err(VoterChangeFailure::LeadershipChanged(reason));
            }
            Err(consensus_runtime::VoterTransitionError::NotLeader(not_leader)) => not_leader,
        };
        if let (Some(endpoint), Some(forwarder)) = (refused.leader_endpoint.as_deref(), forwarder) {
            let mut leader = endpoint::EndpointDispatchClient::for_membership_transition(
                forwarder.as_ref(),
                endpoint,
            );
            let leader_answer = bmux_cluster_plugin_api::cluster_peer_voter_change::client::apply(
                &mut leader,
                proposed.to_vec(),
                authorization.clone(),
            )
            .await
            .map_err(|error| {
                VoterChangeFailure::Refused(format!(
                    "forwarding the voter change to the leader failed: {error}"
                ))
            })?;
            match leader_answer {
                // Membership is read here: a leader that removed itself no
                // longer hears who leads next.
                Ok(_) => {
                    return applied(authoritative_members_via(ctx, nodes, Some(forwarder)).await);
                }
                // That node stopped leading before it applied the change.
                Err(ControlServiceError::NotLeader { .. }) => {}
                // Its term ended while it applied the change, or the voters had changed.
                Err(ControlServiceError::QuorumUnavailable { reason }) => {
                    return Err(VoterChangeFailure::LeadershipChanged(format!(
                        "the leader did not finish the voter change: {reason}"
                    )));
                }
                Err(error) => {
                    return Err(VoterChangeFailure::Refused(format!(
                        "the leader refused the voter change: {error:?}"
                    )));
                }
            }
        }
        if !node.await_new_leader(&seen, deadline).await {
            return Err(VoterChangeFailure::Refused(refused.to_string()));
        }
    }
}

/// `cluster-peer-voter-change` `apply`: a member forwarded a signed voter change
/// to this node as its leader. Applied here or refused as `NotLeader`; never
/// forwarded again.
async fn apply_forwarded_voter_transition(
    ctx: &NativeServiceContext,
    req: bmux_cluster_plugin_api::cluster_peer_voter_change::client::ApplyRequest,
    nodes: &consensus_network::ConsensusNodeRegistry,
    trust: &member_trust::Passes,
    activation_caller: Option<&Arc<bmux_plugin::TypedServiceCaller>>,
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
    match lead_voter_transition(
        ctx,
        &node,
        &req.authorization,
        req.members,
        trust,
        activation_caller,
    )
    .await
    {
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
        // The forwarding member reports this as a leadership change, so the
        // joiner asks again under a fresh authorization.
        Err(consensus_runtime::VoterTransitionError::LeadershipChanged(reason)) => {
            Err(ControlServiceError::QuorumUnavailable { reason })
        }
        Err(consensus_runtime::VoterTransitionError::Failed(reason)) => Err(internal(reason)),
    }
}

async fn remove_consensus_voter(
    ctx: &NativeServiceContext,
    req: &bmux_cluster_plugin_api::cluster_command::client::ConsensusRemoveVoterRequest,
    nodes: &consensus_network::ConsensusNodeRegistry,
    trust: &member_trust::Passes,
    activation_caller: Option<&Arc<bmux_plugin::TypedServiceCaller>>,
) -> Result<ClusterMemberList, VoterChangeFailure> {
    if req.authorization.action
        != bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAction::Remove
    {
        return Err(VoterChangeFailure::Refused(
            "voter removal requires a remove authorization".into(),
        ));
    }
    // The departing voter asks over its remote stream, and may itself lead.
    let membership = authoritative_members_via(ctx, nodes, activation_caller)
        .await
        .map_err(VoterChangeFailure::Refused)?;
    if let Some(cluster_id) = membership.cluster_id.as_deref()
        && consensus_membership::has_removed_itself(
            &req.authorization,
            cluster_id,
            &membership.members,
        )
    {
        // It is no member any more, and learns only that.
        let mut left = membership;
        left.members
            .retain(|member| member.node_id == req.authorization.target_node_id);
        return Ok(left);
    }
    let proposed = consensus_membership::removal_plan(
        &membership.members,
        &req.authorization.target_node_id,
        &req.authorization.actor_node_id,
    )
    .map_err(VoterChangeFailure::Refused)?;
    apply_signed_voter_transition(
        ctx,
        &req.authorization,
        &proposed,
        nodes,
        trust,
        activation_caller,
    )
    .await
}

/// Commit `left`, the record of a member that asked to leave with `req`, at whichever node leads.
///
/// A leader that leaves can take itself out of the voters, but then no longer change its record,
/// and whom it asks for that need not lead next. That one passes the request on, which the leaver
/// signed, to the leader it knows, and asks the next one when there is none or it is replaced.
///
/// # Errors
/// Fails when no leader committed it in time, or one refused it.
async fn record_leave(
    node: &consensus_runtime::ConsensusNode,
    req: &ClusterCommandAcceptLeaveRequest,
    left: ClusterMember,
    forwarder: Option<&Arc<bmux_plugin::TypedServiceCaller>>,
) -> Result<(), String> {
    use bmux_cluster_plugin_api::cluster_types::ControlServiceError;
    let deadline = bmux_plugin_sdk::rt::time::Instant::now() + consensus_runtime::QUORUM_WAIT;
    loop {
        let seen = node.status();
        let refused =
            match consensus_membership::publish_as_leader(node, &req.node_id, left.clone()).await {
                Ok(()) => return Ok(()),
                Err(refused) => refused,
            };
        let ControlServiceError::NotLeader {
            leader_endpoint, ..
        } = &refused
        else {
            return Err(format!(
                "replicated membership mutation failed: {refused:?}"
            ));
        };
        let mut reason = format!("replicated membership mutation failed: {refused:?}");
        if let (Some(endpoint), Some(forwarder)) = (leader_endpoint.as_deref(), forwarder) {
            let mut leader = endpoint::EndpointDispatchClient::for_membership_transition(
                forwarder.as_ref(),
                endpoint,
            );
            match bmux_cluster_plugin_api::cluster_command::client::accept_leave(
                &mut leader,
                req.leave_id.clone(),
                req.cluster_id.clone(),
                req.node_id.clone(),
                req.signature.clone(),
            )
            .await
            {
                Ok(_) => return Ok(()),
                Err(error) => reason = format!("the leader did not accept it: {error}"),
            }
        }
        if !node.await_new_leader(&seen, deadline).await {
            return Err(reason);
        }
    }
}

/// Revoke the member `target` for the whole cluster, as this voter: out of the voters if it is
/// one, and its record changed, at whichever node leads.
///
/// A leader that is revoked can take itself out of the voters, but then no longer change its
/// record. That is asked of the next leader, as is all of it when leadership changed meanwhile.
///
/// # Errors
/// Refuses this machine itself, one that is no member or left, and a caller that is no active
/// voter; and fails when no leader finished it in time.
async fn revoke_member(
    ctx: &NativeServiceContext,
    target: &str,
    nodes: &consensus_network::ConsensusNodeRegistry,
    trust: &member_trust::Passes,
    activation_caller: Option<&Arc<bmux_plugin::TypedServiceCaller>>,
) -> Result<bmux_cluster_plugin_api::cluster_types::MemberCredentialResult, String> {
    let target = target.parse::<NodeId>()?.to_string();
    let identity = load_node_identity(ctx)?
        .ok_or_else(|| "local node identity is not initialized".to_string())?;
    let local = identity.node_id().to_string();
    if target == local {
        return Err("local member must use cluster leave, not self-revocation".to_string());
    }
    let deadline = bmux_plugin_sdk::rt::time::Instant::now() + consensus_runtime::QUORUM_WAIT;
    let mut unfinished = None;
    loop {
        let committed = authoritative_members_via(ctx, nodes, activation_caller).await?;
        let member_of = |id: &str| committed.members.iter().find(|member| member.node_id == id);
        let member = member_of(&target).ok_or_else(|| "member is unknown".to_string())?;
        match member.state {
            ClusterMemberState::Active => {}
            ClusterMemberState::Revoked => {
                remember_members(ctx, &committed.members)?;
                return Ok(
                    bmux_cluster_plugin_api::cluster_types::MemberCredentialResult {
                        member: member.clone(),
                    },
                );
            }
            ClusterMemberState::Left => return Err("left member cannot be revoked".to_string()),
        }
        if !member_of(&local).is_some_and(|member| {
            member.state == ClusterMemberState::Active
                && member.capabilities.consensus_role == ClusterConsensusRole::Voter
        }) {
            return Err("only an active voter may revoke another member".to_string());
        }
        if let Some(reason) = unfinished.take()
            && bmux_plugin_sdk::rt::time::Instant::now() >= deadline
        {
            // Each try begins with what is committed, so another one is harmless.
            return Err(format!(
                "the member is not revoked yet, run the revoke again: {reason}"
            ));
        }
        let proposed = consensus_membership::removal_plan(&committed.members, &target, &local)?;
        let authorization = consensus_membership::authorize_voter_change(
            &member.cluster_id,
            bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAction::Remove,
            &target,
            &identity,
            committed
                .membership_epoch
                .as_deref()
                .ok_or("committed membership epoch unavailable")?,
            &committed.members,
            &proposed,
        )?;
        match apply_signed_voter_transition(
            ctx,
            &authorization,
            &proposed,
            nodes,
            trust,
            activation_caller,
        )
        .await
        {
            // Done, or a leader took itself out, which the next one does not do: however long
            // that took, what is left is asked for.
            Ok(_) => {}
            Err(VoterChangeFailure::LeadershipChanged(reason)) => unfinished = Some(reason),
            Err(failure @ VoterChangeFailure::Refused(_)) => return Err(failure.to_string()),
        }
    }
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
// fresh default author state per created instance. An instance created for one
// CLI command is command-scoped, as `command_scoped_plugin_definition` makes it:
// a host substitutes that definition only for a bundled plugin, so a dynamic
// library's own definition must tell from its creation context. Otherwise the
// command's instance starts this node's consensus runtime in the command's
// process too, beside the server's.
bmux_plugin_sdk::plugin!(
    ClusterPlugin,
    create = |scope: &bmux_plugin_sdk::definition::PluginCreateContext| {
        Ok(ClusterPlugin {
            command_scoped: scope.cli_command.is_some(),
            ..ClusterPlugin::default()
        })
    }
);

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
    use std::time::UNIX_EPOCH;
    use switchy_thread::sync::Mutex;
    use switchy_uuid::Uuid;

    /// Serve `context` through the plugin's declared providers, as the host does.
    async fn invoke_declared(context: NativeServiceContext) -> ServiceResponse {
        use bmux_plugin_sdk::definition::PluginInstance;
        let instance = bmux_plugin_sdk::author::DeclaredInstance::new(
            ClusterPlugin::default(),
            crate::declaration::PLUGIN_MANIFEST,
            crate::declaration::SERVICE_CONTRACTS,
        )
        .expect("cluster declarations are valid");
        let call = bmux_plugin_sdk::definition::PluginCallContext {
            callback_execution: None,
            invocation_id: context.cancellation.invocation_id.clone(),
            cancellation: bmux_plugin_sdk::ServiceCancellation::new(),
            host_services: None,
        };
        Box::pin(instance.invoke(call, context))
            .await
            .expect("declared invocation answers")
    }

    /// The code a cluster route refused with (`<code>: <reason>`), or the
    /// response's own code.
    fn refusal_code(response: &ServiceResponse) -> String {
        let error = response.error.as_ref().expect("service call should fail");
        error
            .message
            .split_once(": ")
            .filter(|_| error.code == "provider_failed")
            .map_or_else(|| error.code.clone(), |(code, _)| code.to_string())
    }

    /// What starts the node goes on trying, as after a full disk, and ends with the activation.
    #[tokio::test]
    async fn starting_the_consensus_node_is_tried_again_until_the_activation_ends() {
        let attempts = Arc::new(switchy_thread::sync::atomic::AtomicUsize::new(0));
        let order = switchy_thread::sync::atomic::Ordering::SeqCst;
        let start = |succeeds_at: usize| {
            let attempts = Arc::clone(&attempts);
            attempts.store(0, order);
            move || -> Started {
                let attempt = attempts.fetch_add(1, order) + 1;
                Box::pin(async move {
                    if attempt == succeeds_at {
                        // No member of a cluster any more: there is nothing to run.
                        return Ok(None);
                    }
                    Err("no space left on device".to_string())
                })
            }
        };
        let guard = std::time::Duration::from_secs(120);

        let nodes = consensus_network::ConsensusNodeRegistry::default();
        let kept = keep_consensus_node(None, None, start(2), nodes.clone(), nodes.activity());
        tokio::time::timeout(guard, kept).await.expect("it ends");
        assert_eq!(attempts.load(order), 2);

        let activity = nodes.activity();
        let kept = tokio::spawn(keep_consensus_node(
            None,
            None,
            start(0),
            nodes.clone(),
            activity,
        ));
        while attempts.load(order) == 0 {
            tokio::task::yield_now().await;
        }
        // Meanwhile a request hears why there is no node, not that there is no cluster.
        let node_id = NodeId::from_secret_key(&bmux_plugin_sdk::rt::quic::SecretKey::generate());
        let error = nodes.started(node_id, guard).await.unwrap_err();
        assert!(error.contains("no space left on device"), "{error}");
        nodes.end_activity();
        tokio::time::timeout(guard, kept)
            .await
            .expect("it ends")
            .unwrap();
        assert!(!nodes.activity().has_ended(), "the next activation runs");
    }

    #[test]
    fn node_id_is_canonical_copyable_and_cryptographically_valid() {
        let secret = bmux_plugin_sdk::rt::quic::SecretKey::generate();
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
            ClusterRuntimeOps::probe_member(self, probe, target)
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

    // A fake answers at once; the trait is async by signature.
    #[allow(clippy::unused_async_trait_impl)]
    impl ClusterRuntimeOps for FakeRuntime {
        async fn saved_hosts(&self) -> Result<BTreeSet<String>, String> {
            Ok(self
                .inner
                .lock()
                .expect("runtime lock poisoned")
                .health
                .keys()
                .cloned()
                .collect())
        }

        async fn probe_member(&self, _: HealthProbe, target: &str) -> Result<(), String> {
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

    /// Two machines that joined one after another through the same member know each other once
    /// each has the committed records, and stop once one of them is revoked.
    #[test]
    fn a_member_proves_itself_to_one_that_joined_after_it() {
        let issuer = FakeRuntime::default();
        load_or_create_node_identity(&issuer).unwrap();
        initialize_cluster(&issuer, None, None).unwrap();
        let (early, late) = (FakeRuntime::default(), FakeRuntime::default());
        complete_test_join(&issuer, &early, "early");
        complete_test_join(&issuer, &late, "late");
        let node_id = |runtime: &FakeRuntime| {
            let identity = load_node_identity(runtime).unwrap().unwrap();
            identity.node_id().to_string()
        };
        let committed = || local_members(&issuer).unwrap().members;
        let proof = || {
            let request = ClusterPeerChallengeRequest {
                claimant_node_id: node_id(&early),
            };
            let challenge =
                create_peer_auth_challenge_for_members(&late, &request, &committed()).unwrap();
            create_peer_auth_proof(&early, challenge)
        };
        assert_eq!(proof().unwrap_err(), "peer is not a cluster member");
        remember_members(&early, &committed()).unwrap();
        proof().unwrap();

        // A revocation counts even if the clock of the member that made it is behind.
        let mut revoked = committed();
        for member in &mut revoked {
            if member.node_id == node_id(&late) {
                member.state = ClusterMemberState::Revoked;
                member.updated_at_unix_ms = 0;
            }
        }
        remember_members(&early, &revoked).unwrap();
        assert_eq!(proof().unwrap_err(), "peer membership is not active");
        // And is not undone by the record from before.
        let mut before = committed();
        before.retain(|member| member.node_id == node_id(&late));
        before[0].updated_at_unix_ms = 0;
        remember_members(&early, &before).unwrap();
        assert_eq!(proof().unwrap_err(), "peer membership is not active");
    }

    /// A machine whose join was interrupted joins through another member, once the one that
    /// enrolled it left the cluster.
    #[test]
    fn a_join_nobody_vouches_for_any_more_is_enrolled_anew() {
        let founder = FakeRuntime::default();
        load_or_create_node_identity(&founder).unwrap();
        initialize_cluster(&founder, None, None).unwrap();
        let (issuer, joiner) = (FakeRuntime::default(), FakeRuntime::default());
        let node_id = |runtime: &FakeRuntime| {
            let identity = load_or_create_node_identity(runtime).unwrap();
            identity.node_id().to_string()
        };
        let voter = || Some(membership::initializer_capabilities());
        let redeem = |through: &FakeRuntime, at: &str, joiner: &FakeRuntime, name: &str| {
            let token = create_enrollment_token(
                through,
                &Uuid::new_v4().to_string(),
                at,
                Some(60_000),
                voter(),
            )
            .unwrap();
            let signed = decode_and_verify_enrollment_token(&token.token, now_unix_ms()).unwrap();
            let request =
                enrollment_request(joiner, &signed, token.token.clone(), Some(name.to_string()));
            let enrollment_result = redeem_enrollment(through, &request).unwrap();
            ClusterCommandJoinRequest {
                token: token.token,
                issuer: at.to_string(),
                enrollment_result,
            }
        };
        adopt_join_result(&issuer, &redeem(&founder, "founder", &issuer, "issuer")).unwrap();
        let mut committed = local_members(&founder).unwrap().members;
        let enroll = |through: &FakeRuntime, at: &str| {
            redeem(through, at, &joiner, "joiner")
                .enrollment_result
                .member
        };
        let joining = enroll(&issuer, "issuer");
        // The leader learned of it to make it a voter, but the change was never committed.
        remember_members(&founder, std::slice::from_ref(&joining)).unwrap();
        let again = |committed: &[ClusterMember]| {
            membership::settle_joining_member(&founder, &node_id(&joiner), committed).unwrap();
            enroll(&founder, "founder")
        };
        assert_eq!(again(&committed), joining, "its issuer vouches for it");

        for member in &mut committed {
            if member.node_id == node_id(&issuer) {
                member.state = ClusterMemberState::Left;
            }
        }
        let mut finished = committed.clone();
        finished.push(joining.clone());
        assert_eq!(
            again(&finished),
            joining,
            "it is a member, whoever enrolled it"
        );
        // Whatever it was given here since.
        let mut newer = joining.clone();
        newer.updated_at_unix_ms += 1;
        remember_members(&founder, &[newer]).unwrap();
        assert_eq!(again(&finished), joining);

        let enrolled = again(&committed);
        assert_eq!(enrolled.node_id, joining.node_id);
        assert_eq!(enrolled.credential_issuer_node_id, node_id(&founder));
    }

    /// Until its own copy of the cluster's state names it, a joining machine talks to every
    /// member its issuer vouched for, as any may lead, and to no one else.
    #[test]
    fn a_joining_machine_accepts_every_member_its_issuer_vouched_for() {
        let issuer = FakeRuntime::default();
        load_or_create_node_identity(&issuer).unwrap();
        initialize_cluster(&issuer, None, None).unwrap();
        let (leader, joiner) = (FakeRuntime::default(), FakeRuntime::default());
        complete_test_join(&issuer, &leader, "leader");
        let token =
            create_enrollment_token(&issuer, "joiner", "issuer", Some(60_000), None).unwrap();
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
        adopt_join_result(&joiner, &join).unwrap();
        let node_id = |runtime: &FakeRuntime| {
            let identity = load_or_create_node_identity(runtime).unwrap();
            identity.node_id().to_string()
        };
        let accepts = |peer: &FakeRuntime| {
            peer_authentication_members(&joiner, Vec::new(), &node_id(&joiner), &node_id(peer))
                .is_ok()
        };
        assert!(accepts(&issuer) && accepts(&leader));
        assert!(!accepts(&FakeRuntime::default()));

        // Its log may end where it joined before, when none of them led yet.
        let mut committed = local_members(&issuer)
            .unwrap()
            .members
            .into_iter()
            .map(|member| (member.node_id.clone(), member))
            .collect::<BTreeMap<_, _>>();
        let leading = committed.remove(&node_id(&leader)).unwrap();
        membership::finish_pending_join(&joiner, &committed).unwrap();
        assert!(accepts(&issuer) && accepts(&leader));
        committed.insert(leading.node_id.clone(), leading);
        membership::finish_pending_join(&joiner, &committed).unwrap();
        assert!(!accepts(&issuer) && !accepts(&leader));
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
            let nanos = std::time::SystemTime::now()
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
            required_capabilities: [
                "bmux.commands".to_string(),
                "bmux.panes.write".to_string(),
                "bmux.sessions.read".to_string(),
                "bmux.sessions.write".to_string(),
                "bmux.storage".to_string(),
            ]
            .into(),
            provided_capabilities: [
                "bmux.server_clusters.read".to_string(),
                "bmux.server_clusters.write".to_string(),
            ]
            .into(),
            services: [].into(),
            available_capabilities: [].into(),
            enabled_plugins: ["bmux.cluster".to_string()].into(),
            plugin_search_roots: [].into(),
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
            plugin_settings_map: BTreeMap::new().into(),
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
    }

    impl ServiceTestHarness {
        fn new() -> Self {
            Self {
                fixture: ServiceTestConfigDir::create(),
            }
        }

        // The provenance override is this thread's: the test awaits on it.
        #[allow(clippy::future_not_send)]
        async fn invoke<T: Serialize>(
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
            invoke_declared(context).await
        }

        #[allow(clippy::future_not_send)]
        async fn expect_error_code<T: Serialize>(
            &self,
            interface_id: &str,
            operation: &str,
            request: &T,
            expected_code: &str,
        ) {
            let response = self.invoke(interface_id, operation, request).await;
            assert_eq!(refusal_code(&response), expected_code);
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
        load_or_create_node_identity(&issuer).unwrap();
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

        let mut revoked = rotated;
        revoked.state = ClusterMemberState::Revoked;
        revoked.updated_at_unix_ms += 1;
        remember_members(&issuer, &[revoked]).unwrap();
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
        let remote_key = bmux_plugin_sdk::rt::quic::SecretKey::generate();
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
            signature: bmux_plugin_sdk::rt::quic::SecretKey::generate()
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
    fn leave_commit_requires_matching_prepared_transaction_and_retires_the_node() {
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
        // A cluster takes no member back that left: this machine joins again as a new one.
        let next = load_or_create_node_identity(&runtime).unwrap();
        assert_ne!(next.node_id(), node.node_id());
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
        record.public_key = bmux_plugin_sdk::rt::quic::SecretKey::generate()
            .public()
            .to_string();
        runtime.set_storage_value(
            NODE_IDENTITY_STORAGE_KEY,
            serde_json::to_vec(&record).unwrap(),
        );
        let error = load_node_identity(&runtime).expect_err("public-key mismatch must fail");
        assert!(error.contains("public key does not match private key"));

        record.public_key = identity.public_key().to_string();
        record.node_id =
            NodeId::from_secret_key(&bmux_plugin_sdk::rt::quic::SecretKey::generate()).to_string();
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

    #[switchy_async::test]
    async fn admitted_origin_cannot_invoke_admin_signing_or_control_services() {
        use bmux_cluster_plugin_api::cluster_types::{
            CommandId, ControlCommand, ControlCommandRequest, WorkspaceId,
        };
        use bmux_plugin::StreamOrigin;
        fn encode<T: Serialize>(value: &T) -> Vec<u8> {
            bmux_plugin_sdk::encode_service_message(value).expect("encode request")
        }
        // Well-formed requests, so each reaches the provider and its admission.
        let issuer = FakeRuntime::default();
        load_or_create_node_identity(&issuer).unwrap();
        initialize_cluster(&issuer, None, None).unwrap();
        let joiner = FakeRuntime::default();
        let token = create_enrollment_token(&issuer, "admitted-join", "issuer", Some(60_000), None)
            .unwrap();
        let signed = decode_and_verify_enrollment_token(&token.token, now_unix_ms()).unwrap();
        let enrollment_result = redeem_enrollment(
            &issuer,
            &enrollment_request(&joiner, &signed, token.token.clone(), None),
        )
        .unwrap();
        let challenge = create_peer_auth_challenge(
            &issuer,
            &ClusterPeerChallengeRequest {
                claimant_node_id: enrollment_result.member.node_id.clone(),
            },
        );
        let requests: Vec<(&str, &str, Vec<u8>)> = vec![
            (
                "cluster-command/v1",
                "init",
                encode(
                    &bmux_cluster_plugin_api::cluster_command::client::InitRequest {
                        endpoint: None,
                        name: None,
                    },
                ),
            ),
            (
                "cluster-command/v1",
                "member_revoke",
                encode(&ClusterCommandMemberRevokeRequest {
                    node_id: enrollment_result.member.node_id.clone(),
                }),
            ),
            (
                "cluster-command/v1",
                "enrollment_token_create",
                encode(&ClusterCommandEnrollmentTokenCreateRequest {
                    request_id: "admitted".to_string(),
                    endpoint: "issuer".to_string(),
                    ttl_ms: None,
                    capabilities: None,
                }),
            ),
            (
                "cluster-command/v1",
                "join",
                encode(&ClusterCommandJoinRequest {
                    token: token.token.clone(),
                    issuer: "issuer".to_string(),
                    enrollment_result: enrollment_result.clone(),
                }),
            ),
            ("cluster-command/v1", "leave_prepare", encode(&())),
            (
                "cluster-peer-auth/v1",
                "prove",
                encode(&ClusterPeerProveRequest {
                    challenge: challenge.unwrap_or_else(|error| panic!("challenge: {error}")),
                }),
            ),
            (
                "cluster-control-command/v1",
                "mutate",
                encode(
                    &bmux_cluster_plugin_api::cluster_control_command::client::MutateRequest {
                        request: ControlCommand {
                            schema_version: 1,
                            principal_id: "principal:admitted".to_string(),
                            command_id: CommandId {
                                value: Uuid::new_v4(),
                            },
                            issued_at_unix_ms: now_unix_ms(),
                            request: ControlCommandRequest::CreateWorkspace {
                                workspace_id: WorkspaceId {
                                    value: Uuid::new_v4(),
                                },
                                name: Some("admitted".to_string()),
                            },
                        },
                    },
                ),
            ),
            ("cluster-query/v1", "members", encode(&())),
        ];
        let _origin = provenance_router(StreamOrigin::Admitted {
            subject_id: Uuid::new_v4(),
            connection_id: Uuid::new_v4(),
        });
        for (interface, operation, payload) in requests {
            let context =
                service_test_context_from_payload("/unused", interface, operation, payload, None);
            assert_eq!(
                refusal_code(&invoke_declared(context).await),
                "cluster_admission_denied",
                "{interface} {operation}"
            );
        }
    }

    #[test]
    fn invalid_revoked_and_cancelled_origins_fail_closed() {
        use bmux_plugin::StreamOrigin;
        use switchy_thread::sync::atomic::{AtomicBool, Ordering};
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

    #[switchy_async::test]
    async fn admitted_protocol_routes_require_independent_cluster_proofs() {
        use bmux_plugin::StreamOrigin;
        let _origin = provenance_router(StreamOrigin::Admitted {
            subject_id: Uuid::new_v4(),
            connection_id: Uuid::new_v4(),
        });
        let fixture = ServiceTestConfigDir::create();
        let config_dir = fixture.dir.to_str().unwrap();
        let request = ClusterCommandRedeemEnrollmentRequest {
            token: "forged-token".into(),
            node_id: NodeId::from_secret_key(&bmux_plugin_sdk::rt::quic::SecretKey::generate())
                .to_string(),
            public_key: bmux_plugin_sdk::rt::quic::SecretKey::generate()
                .public()
                .to_string(),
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
            let response = invoke_declared(context.clone()).await;
            assert_eq!(refusal_code(&response), "redeem_enrollment_failed");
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
            refusal_code(&invoke_declared(context.clone()).await),
            "accept_leave_failed"
        );
    }

    #[test]
    fn remote_protocols_are_exact_proof_protocols_with_remote_classes() {
        let operations = admission::remote_protocol_operations();
        assert_eq!(operations.len(), 25);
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
            bmux_plugin_sdk::rt::quic::SecretKey::generate().public(),
            Uuid::new_v4()
        );
        assert_eq!(validate_advertised_endpoint(&endpoint).unwrap(), endpoint);
        assert!(validate_advertised_endpoint("device://not-a-key").is_err());
    }

    #[switchy_async::test]
    async fn invoke_service_list_clusters_returns_inventory_from_settings() {
        let harness = ServiceTestHarness::new();
        let response = harness
            .invoke("cluster-query/v1", "list_clusters", &())
            .await;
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

    #[switchy_async::test]
    async fn invoke_service_status_fails_when_saved_hosts_are_unavailable() {
        // Members are saved hosts; without the connections service there are
        // none to probe, and nothing falls back to the local runtime.
        let harness = ServiceTestHarness::new();
        harness
            .expect_error_code(
                "cluster-query/v1",
                "status",
                &ClusterQueryStatusRequest {
                    selector: Some("prod".to_string()),
                    doctor: Some(false),
                },
                "status_failed",
            )
            .await;
    }

    #[switchy_async::test]
    async fn invoke_service_up_maps_runtime_failures_to_up_failed() {
        let harness = ServiceTestHarness::new();
        harness
            .expect_error_code(
                "cluster-command/v1",
                "up",
                &ClusterCommandUpRequest {
                    cluster: "prod".to_string(),
                    hosts: Vec::new(),
                },
                "up_failed",
            )
            .await;
    }

    #[switchy_async::test]
    async fn invoke_service_pane_new_maps_runtime_failures_to_pane_new_failed() {
        let harness = ServiceTestHarness::new();
        harness
            .expect_error_code(
                "cluster-command/v1",
                "pane_new",
                &ClusterCommandPaneNewRequest {
                    host: "db-a".to_string(),
                    name: None,
                },
                "pane_new_failed",
            )
            .await;
    }

    #[switchy_async::test]
    async fn invoke_service_pane_retry_maps_runtime_failures_to_pane_retry_failed() {
        let harness = ServiceTestHarness::new();
        harness
            .expect_error_code(
                "cluster-command/v1",
                "pane_retry",
                &ClusterCommandPaneRetryRequest { pane: None },
                "pane_retry_failed",
            )
            .await;
    }

    #[switchy_async::test]
    async fn invoke_service_pane_move_maps_runtime_failures_to_pane_move_failed() {
        let harness = ServiceTestHarness::new();
        harness
            .expect_error_code(
                "cluster-command/v1",
                "pane_move",
                &ClusterCommandPaneMoveRequest {
                    pane: None,
                    host: "db-b".to_string(),
                },
                "pane_move_failed",
            )
            .await;
    }

    #[switchy_async::test]
    async fn invoke_service_events_list_maps_runtime_failures_to_connection_events_list_failed() {
        let harness = ServiceTestHarness::new();
        harness
            .expect_error_code(
                "cluster-connection-events/v1",
                "list",
                &(),
                "connection_events_list_failed",
            )
            .await;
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

    #[switchy_async::test]
    async fn execute_cluster_up_tracks_ready_and_degraded_hosts() {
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
        let result = execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Continue,
                retries: 0,
            },
        )
        .await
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

    #[switchy_async::test]
    async fn execute_cluster_up_continue_policy_allows_partial_launch_with_mixed_failures() {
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

        let result = execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Continue,
                retries: 0,
            },
        )
        .await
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

    #[switchy_async::test]
    async fn execute_cluster_up_abort_policy_stops_on_launch_failure() {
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

        let error = execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Abort,
                retries: 0,
            },
        )
        .await
        .expect_err("abort policy should stop cluster-up on launch failure");
        assert!(error.contains("pane launch failed"));

        let panes = runtime
            .pane_list(&PaneListRequest { session: None })
            .expect("pane list should succeed")
            .panes;
        assert!(panes.is_empty(), "abort should stop before launching db-ok");
    }

    #[switchy_async::test]
    async fn execute_cluster_up_prompt_policy_falls_back_to_abort_without_runtime() {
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

        let error = execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Prompt,
                retries: 0,
            },
        )
        .await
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
        let person = bmux_plugin_sdk::rt::spawn(async move {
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

    #[switchy_async::test]
    async fn execute_cluster_up_abort_keeps_already_launched_panes() {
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

        let error = execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Abort,
                retries: 0,
            },
        )
        .await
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

    #[switchy_async::test]
    async fn execute_cluster_up_retries_post_launch_probe_until_ready() {
        let runtime = FakeRuntime::default();
        runtime.set_health_sequence("db-a", vec![true, false, true]);

        let inventory = ClusterInventory {
            clusters: BTreeMap::from([("prod".to_string(), vec!["db-a".to_string()])]),
            saved_hosts: BTreeSet::from(["db-a".to_string()]),
        };

        let result = execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Abort,
                retries: 1,
            },
        )
        .await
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

    #[switchy_async::test]
    async fn execute_cluster_pane_retry_falls_back_when_metadata_is_corrupt() {
        let runtime = FakeRuntime::default();
        runtime.set_health("db-a", true);
        let old_pane = runtime.add_pane(Some("host:db-a".to_string()), true);
        runtime
            .storage_set(&StorageSetRequest::new(
                pane_binding_storage_key(&old_pane.to_string()),
                vec![0xff, 0x00, 0x41],
            ))
            .expect("seed corrupt pane metadata should succeed");

        let result = execute_cluster_pane_retry(
            &runtime,
            None,
            &ClusterPaneRetryArgs {
                pane: PaneRetryRef::Active,
                on_failure: RetryFailurePolicy::Abort,
                retries: 0,
            },
        )
        .await
        .expect("retry should fall back to pane naming when metadata is corrupt");

        assert_eq!(result.target, "db-a");
        let new_binding = get_cluster_pane_binding(&runtime, &result.new_pane_id)
            .expect("new binding lookup should succeed")
            .expect("new binding should exist");
        assert_eq!(new_binding.state, ClusterConnectionState::Ready);
        assert_eq!(new_binding.source, "retry");
    }

    #[switchy_async::test]
    async fn execute_cluster_pane_move_preserves_replacement_when_old_close_fails() {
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

        let error = execute_cluster_pane_move(
            &runtime,
            ClusterPaneMoveArgs {
                pane: PaneRetryRef::Active,
                host: "db-b".to_string(),
            },
        )
        .await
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

    #[switchy_async::test]
    async fn execute_cluster_pane_retry_replaces_pane_and_promotes_ready() {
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

        let result = execute_cluster_pane_retry(
            &runtime,
            None,
            &ClusterPaneRetryArgs {
                pane: PaneRetryRef::Active,
                on_failure: RetryFailurePolicy::Abort,
                retries: 0,
            },
        )
        .await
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

    #[switchy_async::test]
    async fn end_to_end_cluster_up_retry_and_events_flow_is_consistent() {
        let runtime = FakeRuntime::default();
        runtime.set_health("db-a", true);
        runtime.set_health_sequence("db-a", vec![true, false]);

        let inventory = ClusterInventory {
            clusters: BTreeMap::from([("prod".to_string(), vec!["db-a".to_string()])]),
            saved_hosts: BTreeSet::from(["db-a".to_string()]),
        };

        let up = execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Continue,
                retries: 0,
            },
        )
        .await
        .expect("cluster up should return partial success");
        assert_eq!(up.statuses.len(), 1);
        assert!(matches!(up.statuses[0].state, ClusterHostState::Degraded));
        let degraded_pane_id = up.statuses[0]
            .pane_id
            .clone()
            .expect("degraded launch should keep pane for retry");

        let retry = execute_cluster_pane_retry(
            &runtime,
            None,
            &ClusterPaneRetryArgs {
                pane: PaneRetryRef::Active,
                on_failure: RetryFailurePolicy::Abort,
                retries: 0,
            },
        )
        .await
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

    #[switchy_async::test]
    async fn end_to_end_cluster_up_abort_preserves_partial_state_and_event_tail() {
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

        let error = execute_cluster_up(
            &runtime,
            None,
            &inventory,
            ClusterUpArgs {
                cluster: "prod".to_string(),
                hosts: Vec::new(),
                on_failure: RetryFailurePolicy::Abort,
                retries: 0,
            },
        )
        .await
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

    #[switchy_async::test]
    async fn decide_failure_policy_action_non_prompt_modes_are_deterministic() {
        assert_eq!(
            decide_failure_policy_action(RetryFailurePolicy::Abort, None, "db-a", "boom").await,
            RetryPromptDecision::Abort
        );
        assert_eq!(
            decide_failure_policy_action(RetryFailurePolicy::Continue, None, "db-a", "boom").await,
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
