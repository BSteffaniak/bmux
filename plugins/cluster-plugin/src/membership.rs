#![allow(clippy::wildcard_imports)] // Private domain modules share crate-private models.

use super::*;
use bmux_plugin_sdk::rt::quic::SecretKey;
use std::fmt;
use std::str::FromStr;
use switchy_uuid::Uuid;

pub const CLUSTER_IDENTITY_VERSION: u8 = 1;
pub const CLUSTER_ID_STORAGE_KEY: &str = "cluster.identity.cluster.v1";
pub const NODE_IDENTITY_STORAGE_KEY: &str = "cluster.identity.node.v1";

pub const MEMBERSHIP_STATE_STORAGE_KEY: &str = "cluster.membership.state.v1";
pub const PENDING_LEAVE_STORAGE_KEY: &str = "cluster.membership.pending_leave.v1";
pub const PENDING_JOIN_STORAGE_KEY: &str = "cluster.membership.pending_join.v1";
const PEER_AUTH_STATE_STORAGE_KEY: &str = "cluster.peer_auth.state.v1";
const PEER_AUTH_PROTOCOL_VERSION: u16 = 1;
const PEER_AUTH_CHALLENGE_TTL_MS: u64 = 30_000;
const CREDENTIAL_ROTATION_TTL_MS: u64 = 30_000;
const MAX_ACCEPTED_ROTATIONS: usize = 1_024;
/// The enrollments a node keeps at most: its membership state must stay readable, and each
/// takes about 2 KiB.
const MAX_ENROLLMENTS: usize = 256;
/// How many enrollments that can no longer be used a node still lists.
const KEPT_SPENT_ENROLLMENTS: usize = 16;
const MAX_PEER_AUTH_CLOCK_SKEW_MS: u64 = 5_000;
const MAX_PEER_AUTH_TRACKED_ENTRIES: usize = 1_024;
const DEFAULT_ENROLLMENT_TTL_MS: u64 = 10 * 60 * 1_000;
const MAX_ENROLLMENT_TTL_MS: u64 = 10 * 60 * 1_000;
const MEMBERSHIP_CREDENTIAL_TTL_MS: u64 = 24 * 60 * 60 * 1_000;
const ENROLLMENT_TOKEN_PREFIX: &str = "bmux-enroll-v1";
const CLUSTER_PEER_REVISION_MIN: u32 = 1;
const CLUSTER_PEER_REVISION_MAX: u32 = 1;
const CLUSTER_SCHEMA_VERSION_MIN: u32 = 1;
const CLUSTER_SCHEMA_VERSION_MAX: u32 = 3;
const CLUSTER_PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const ATOMIC_LAYOUT_FEATURE: &str = "atomic-layout-mutation-v2";
// The owned consensus contracts this build serves (ADR-0015). Mandatory: the
// owned engine is a clean break, so a peer without them cannot participate.
const OWNED_CONSENSUS_VOTE_FEATURE: &str = "cluster-consensus-rpc/v1";
const OWNED_CONSENSUS_APPEND_FEATURE: &str = "cluster-consensus-rpc/v2";
// Snapshot catch-up: the owned runtime always compacts, so a peer that cannot
// receive staged snapshots could never catch up once it falls behind.
const OWNED_CONSENSUS_TRANSFER_FEATURE: &str = "cluster-consensus-transfer/v1";
const OWNED_CONSENSUS_SNAPSHOT_FEATURE: &str = "cluster-consensus-snapshot/v1";
const MANDATORY_CLUSTER_PROTOCOL_FEATURES: &[&str] = &[
    "membership-credential-v1",
    "node-possession-proof-v1",
    "single-use-enrollment-v1",
    OWNED_CONSENSUS_VOTE_FEATURE,
    OWNED_CONSENSUS_APPEND_FEATURE,
    OWNED_CONSENSUS_TRANSFER_FEATURE,
    OWNED_CONSENSUS_SNAPSHOT_FEATURE,
];
const CLUSTER_PROTOCOL_FEATURES: &[&str] = &[
    "membership-credential-v1",
    "node-possession-proof-v1",
    "single-use-enrollment-v1",
    ATOMIC_LAYOUT_FEATURE,
    "bounded-control-command-v1",
    "principal-bootstrap-v1",
    OWNED_CONSENSUS_VOTE_FEATURE,
    OWNED_CONSENSUS_APPEND_FEATURE,
    OWNED_CONSENSUS_TRANSFER_FEATURE,
    OWNED_CONSENSUS_SNAPSHOT_FEATURE,
];

pub const fn initializer_capabilities() -> ClusterNodeCapabilities {
    ClusterNodeCapabilities {
        consensus_role: ClusterConsensusRole::Voter,
        worker: true,
        ingress: true,
    }
}

pub const fn default_join_capabilities() -> ClusterNodeCapabilities {
    ClusterNodeCapabilities {
        consensus_role: ClusterConsensusRole::ObserverEdge,
        worker: true,
        ingress: false,
    }
}

#[must_use]
pub fn current_protocol_offer() -> ClusterProtocolOffer {
    ClusterProtocolOffer {
        wire_epoch: bmux_ipc::CURRENT_WIRE_EPOCH,
        peer_revision_min: CLUSTER_PEER_REVISION_MIN,
        peer_revision_max: CLUSTER_PEER_REVISION_MAX,
        schema_version_min: CLUSTER_SCHEMA_VERSION_MIN,
        schema_version_max: CLUSTER_SCHEMA_VERSION_MAX,
        plugin_version: CLUSTER_PLUGIN_VERSION.to_string(),
        features: CLUSTER_PROTOCOL_FEATURES
            .iter()
            .map(|feature| (*feature).to_string())
            .collect(),
    }
}

pub fn negotiate_protocol(
    local: &ClusterProtocolOffer,
    remote: &ClusterProtocolOffer,
) -> Result<ClusterNegotiatedProtocol, String> {
    validate_protocol_offer(local, "local")?;
    validate_protocol_offer(remote, "joining")?;
    if local.wire_epoch != remote.wire_epoch {
        return Err(format!(
            "incompatible cluster wire epoch: local={} joining={}",
            local.wire_epoch, remote.wire_epoch
        ));
    }
    let peer_revision_min = local.peer_revision_min.max(remote.peer_revision_min);
    let peer_revision = local.peer_revision_max.min(remote.peer_revision_max);
    if peer_revision_min > peer_revision {
        return Err(format!(
            "no compatible cluster peer revision: local={}..={} joining={}..={}",
            local.peer_revision_min,
            local.peer_revision_max,
            remote.peer_revision_min,
            remote.peer_revision_max
        ));
    }
    let schema_version_min = local.schema_version_min.max(remote.schema_version_min);
    let schema_version = local.schema_version_max.min(remote.schema_version_max);
    if schema_version_min > schema_version {
        return Err(format!(
            "no compatible cluster schema version: local={}..={} joining={}..={}",
            local.schema_version_min,
            local.schema_version_max,
            remote.schema_version_min,
            remote.schema_version_max
        ));
    }
    for required in MANDATORY_CLUSTER_PROTOCOL_FEATURES {
        if !remote.features.iter().any(|feature| feature == required) {
            return Err(format!(
                "joining node is missing mandatory cluster feature '{required}'"
            ));
        }
    }
    let mut features = local
        .features
        .iter()
        .filter(|feature| remote.features.contains(feature))
        .cloned()
        .collect::<Vec<_>>();
    features.sort();
    features.dedup();
    Ok(ClusterNegotiatedProtocol {
        wire_epoch: local.wire_epoch,
        peer_revision,
        schema_version,
        local_plugin_version: local.plugin_version.clone(),
        remote_plugin_version: remote.plugin_version.clone(),
        features,
    })
}

fn validate_protocol_offer(offer: &ClusterProtocolOffer, source: &str) -> Result<(), String> {
    if offer.peer_revision_min == 0 || offer.peer_revision_min > offer.peer_revision_max {
        return Err(format!("{source} cluster peer revision range is invalid"));
    }
    if offer.schema_version_min == 0 || offer.schema_version_min > offer.schema_version_max {
        return Err(format!("{source} cluster schema version range is invalid"));
    }
    if offer.plugin_version.trim().is_empty() || offer.plugin_version.len() > 128 {
        return Err(format!("{source} cluster plugin version is invalid"));
    }
    if offer.features.len() > 128
        || offer
            .features
            .iter()
            .any(|feature| feature.is_empty() || feature.len() > 128)
    {
        return Err(format!("{source} cluster feature advertisement is invalid"));
    }
    Ok(())
}

/// Durable identifier for one federated cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClusterId(Uuid);

impl ClusterId {
    #[must_use]
    pub fn generate() -> Self {
        Self(crate::ids::new_uuid())
    }
}

impl fmt::Display for ClusterId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "cluster:{}", self.0)
    }
}

impl FromStr for ClusterId {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let uuid = value
            .strip_prefix("cluster:")
            .ok_or_else(|| "cluster ID must start with 'cluster:'".to_string())?
            .parse::<Uuid>()
            .map_err(|error| format!("invalid cluster UUID: {error}"))?;
        if uuid.is_nil() {
            return Err("cluster ID cannot be nil".to_string());
        }
        Ok(Self(uuid))
    }
}

/// Self-authenticating node identifier derived from an Ed25519 public key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NodeId([u8; 32]);

impl Default for NodeId {
    fn default() -> Self {
        Self::from_secret_key(&SecretKey::from_bytes(&[0; 32]))
    }
}

impl NodeId {
    pub(crate) fn from_secret_key(secret_key: &SecretKey) -> Self {
        Self(*secret_key.public().as_bytes())
    }

    /// Raw identity bytes. Constructing one confers no authentication.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub(crate) const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub(crate) fn public_key(&self) -> Result<bmux_plugin_sdk::rt::quic::PublicKey, String> {
        bmux_plugin_sdk::rt::quic::PublicKey::from_bytes(&self.0)
            .map_err(|error| format!("invalid node public key: {error}"))
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.public_key() {
            Ok(public_key) => write!(formatter, "node:{public_key}"),
            Err(_) => formatter.write_str("node:<invalid>"),
        }
    }
}

impl FromStr for NodeId {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let encoded = value
            .strip_prefix("node:")
            .ok_or_else(|| "node ID must start with 'node:'".to_string())?;
        let public_key = encoded
            .parse::<bmux_plugin_sdk::rt::quic::PublicKey>()
            .map_err(|error| format!("invalid node public key: {error}"))?;
        Ok(Self(*public_key.as_bytes()))
    }
}

/// A deterministic identity for tests and simulations: a valid public key
/// derived from a fixed secret. Constructing one confers no authentication.
impl From<u64> for NodeId {
    fn from(value: u64) -> Self {
        let mut bytes = [0; 32];
        bytes[24..].copy_from_slice(&value.to_be_bytes());
        Self::from_secret_key(&SecretKey::from_bytes(&bytes))
    }
}

#[derive(Debug, Clone)]
pub struct NodeIdentity {
    node_id: NodeId,
    secret_key: SecretKey,
}

impl NodeIdentity {
    #[cfg(test)]
    pub(crate) fn new_for_test(seed: u64) -> Self {
        let mut bytes = [0; 32];
        bytes[24..].copy_from_slice(&seed.to_be_bytes());
        let secret_key = SecretKey::from_bytes(&bytes);
        Self {
            node_id: NodeId::from_secret_key(&secret_key),
            secret_key,
        }
    }

    #[must_use]
    pub const fn node_id(&self) -> &NodeId {
        &self.node_id
    }

    #[must_use]
    pub fn public_key(&self) -> bmux_plugin_sdk::rt::quic::PublicKey {
        self.secret_key.public()
    }

    pub fn sign(&self, payload: &[u8]) -> Vec<u8> {
        self.secret_key.sign(payload).to_bytes().to_vec()
    }

    pub fn verify(&self, payload: &[u8], signature: &[u8]) -> Result<(), String> {
        verify_node_signature(&self.node_id.to_string(), payload, signature)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StoredClusterIdentity {
    pub version: u8,
    pub cluster_id: String,
    /// The name the cluster was created with; carried to joiners in their
    /// enrollment token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StoredNodeIdentity {
    pub version: u8,
    pub node_id: String,
    pub public_key: String,
    pub secret_key: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MembershipState {
    version: u8,
    cluster_id: String,
    issuer_endpoint: Option<String>,
    pub members: BTreeMap<String, ClusterMember>,
    enrollment_tokens: BTreeMap<String, StoredEnrollment>,
    #[serde(default)]
    accepted_rotations: BTreeMap<String, StoredCredentialRotation>,
}

impl MembershipState {
    /// Forget spent enrollments, so that another can be kept.
    ///
    /// # Errors
    /// Fails when too many are in use.
    fn make_room_for_enrollment(&mut self, now: u64) -> Result<(), String> {
        self.forget_spent_enrollments(now);
        if self.enrollment_tokens.len() < MAX_ENROLLMENTS {
            return Ok(());
        }
        Err(format!(
            "{MAX_ENROLLMENTS} enrollments of this node are in use; wait for some to expire"
        ))
    }

    /// Forget the enrollments that expired, so the state stays small however many this node
    /// makes. Kept are the last few, for listing, and of each member the newest
    /// it joined with: this node vouches for it until it is revoked.
    fn forget_spent_enrollments(&mut self, now: u64) {
        let mut newest = BTreeMap::<&str, (u64, &str)>::new();
        for (id, enrollment) in &self.enrollment_tokens {
            if let Some(node_id) = enrollment.consumed_by.as_deref()
                && self
                    .members
                    .get(node_id)
                    .is_some_and(|member| member.state == ClusterMemberState::Active)
            {
                let this = (enrollment.expires_at_unix_ms, id.as_str());
                let known = newest.entry(node_id).or_insert(this);
                *known = this.max(*known);
            }
        }
        let vouched: BTreeSet<&str> = newest.values().map(|(_, id)| *id).collect();
        let mut spent: Vec<(u64, String)> = self
            .enrollment_tokens
            .iter()
            .filter(|(id, enrollment)| {
                enrollment.expires_at_unix_ms < now && !vouched.contains(id.as_str())
            })
            .map(|(id, enrollment)| (enrollment.expires_at_unix_ms, id.clone()))
            .collect();
        spent.sort_unstable();
        let forgotten = spent.len().saturating_sub(KEPT_SPENT_ENROLLMENTS);
        for (_, id) in spent.drain(..forgotten) {
            self.enrollment_tokens.remove(&id);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredEnrollment {
    request_id: String,
    expires_at_unix_ms: u64,
    token: String,
    consumed_by: Option<String>,
    #[serde(default)]
    revoked_at_unix_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredCredentialRotation {
    request: CredentialRotationRequest,
    member: ClusterMember,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollmentClaims {
    pub version: u8,
    pub cluster_id: String,
    pub issuer_node_id: String,
    pub issuer_public_key: String,
    pub issuer_endpoint: String,
    pub capabilities: ClusterNodeCapabilities,
    pub request_id: String,
    pub nonce: String,
    pub issued_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NodePossessionClaims {
    version: u8,
    token_nonce: String,
    cluster_id: String,
    node_id: String,
    public_key: String,
    endpoint: Option<String>,
    transport: Option<MemberTransport>,
    protocol: ClusterProtocolOffer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MembershipCredentialClaims {
    version: u8,
    serial: String,
    cluster_id: String,
    node_id: String,
    public_key: String,
    capabilities: ClusterNodeCapabilities,
    negotiated_protocol: ClusterNegotiatedProtocol,
    issued_at_unix_ms: u64,
    expires_at_unix_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedEnrollmentToken {
    pub claims: EnrollmentClaims,
    pub signature: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaveClaims {
    pub version: u8,
    pub leave_id: String,
    pub cluster_id: String,
    pub node_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialRotationClaims {
    pub version: u8,
    pub cluster_id: String,
    pub node_id: String,
    pub current_serial: String,
    pub nonce: String,
    pub issued_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingLeave {
    transaction: String,
    cluster: String,
    node: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingJoin {
    cluster_id: String,
    issuer_node_id: String,
    issuer_credential_serial: String,
    local_node_id: String,
    local_credential_serial: String,
    /// The members the issuer vouched for. The leader may be any of them.
    #[serde(default)]
    vouched: BTreeSet<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PeerAuthState {
    version: u16,
    challenges: BTreeMap<String, StoredPeerAuthChallenge>,
    consumed: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredPeerAuthChallenge {
    challenge: PeerAuthChallenge,
    claimant_node_id: String,
}

pub fn adopt_join_result(
    caller: &impl ClusterRuntimeOps,
    request: &ClusterCommandJoinRequest,
) -> Result<ClusterJoinResult, String> {
    let token = decode_and_verify_enrollment_token(&request.token, now_unix_ms())?;
    let issuer_endpoint = request.issuer.trim();
    if issuer_endpoint.is_empty() {
        return Err("join issuer endpoint cannot be empty".to_string());
    }
    let local_identity = load_or_create_node_identity(caller)?;
    if let Some(existing_cluster) = load_cluster_id(caller)? {
        return join_again(caller, request, &token, &local_identity, existing_cluster);
    }
    validate_join_result(&token, &local_identity, &request.enrollment_result)?;

    let _guard = identity_init_guard(caller)?;
    if let Some(existing_cluster) = load_cluster_id(caller)? {
        return Err(format!(
            "this node joined cluster {existing_cluster} meanwhile"
        ));
    }
    let cluster_id = token.claims.cluster_id.parse::<ClusterId>()?;
    let state = MembershipState {
        version: CLUSTER_IDENTITY_VERSION,
        cluster_id: cluster_id.to_string(),
        issuer_endpoint: Some(issuer_endpoint.to_string()),
        members: request
            .enrollment_result
            .members
            .iter()
            .cloned()
            .map(|member| (member.node_id.clone(), member))
            .collect(),
        enrollment_tokens: BTreeMap::new(),
        accepted_rotations: BTreeMap::new(),
    };
    store_membership_state(caller, &state)?;
    let cluster_name = token
        .claims
        .cluster_name
        .as_deref()
        .map(validate_cluster_name)
        .transpose()?;
    store_cluster_identity(caller, cluster_id, cluster_name)?;
    ensure_pending_join_record(caller, &token, &local_identity, &state)?;
    Ok(request.enrollment_result.clone())
}

fn ensure_pending_join_record(
    caller: &impl ClusterRuntimeOps,
    token: &SignedEnrollmentToken,
    local_identity: &NodeIdentity,
    state: &MembershipState,
) -> Result<(), String> {
    let local_member = state
        .members
        .get(&local_identity.node_id().to_string())
        .ok_or_else(|| "join result omits the local member".to_string())?;
    let issuer_member = state
        .members
        .get(&token.claims.issuer_node_id)
        .ok_or_else(|| "join result omits the issuer member".to_string())?;
    store_identity_record(
        caller,
        PENDING_JOIN_STORAGE_KEY,
        &PendingJoin {
            cluster_id: state.cluster_id.clone(),
            issuer_node_id: issuer_member.node_id.clone(),
            issuer_credential_serial: issuer_member.credential_serial.clone(),
            local_node_id: local_member.node_id.clone(),
            local_credential_serial: local_member.credential_serial.clone(),
            vouched: state
                .members
                .values()
                .filter(|member| member.state == ClusterMemberState::Active)
                .map(|member| member.node_id.clone())
                .collect(),
        },
    )
}

/// Join the cluster this node recorded as its own before: that join was interrupted, or its
/// answer lost. The issuer vouches for what the members' records are now, this node's included.
fn join_again(
    caller: &impl ClusterRuntimeOps,
    request: &ClusterCommandJoinRequest,
    token: &SignedEnrollmentToken,
    identity: &NodeIdentity,
    cluster_id: ClusterId,
) -> Result<ClusterJoinResult, String> {
    if cluster_id.to_string() != token.claims.cluster_id {
        return Err("this node already belongs to a different cluster".to_string());
    }
    validate_join_result(token, identity, &request.enrollment_result)?;
    let _guard = identity_init_guard(caller)?;
    let mut state = require_membership_state(caller, cluster_id)?;
    state.issuer_endpoint = Some(request.issuer.trim().to_string());
    state.members.extend(
        request
            .enrollment_result
            .members
            .iter()
            .map(|member| (member.node_id.clone(), member.clone())),
    );
    store_membership_state(caller, &state)?;
    ensure_pending_join_record(caller, token, identity, &state)?;
    let member = state
        .members
        .get(&identity.node_id().to_string())
        .cloned()
        .ok_or_else(|| "local membership snapshot omits this node".to_string())?;
    Ok(ClusterJoinResult {
        voter_authorization: None,
        identity: ClusterIdentityResponse {
            cluster_id: Some(cluster_id.to_string()),
            cluster_name: load_cluster_name(caller)?,
            node_id: token.claims.issuer_node_id.clone(),
            public_key: token.claims.issuer_public_key.clone(),
            capabilities: state
                .members
                .get(&token.claims.issuer_node_id)
                .map(|issuer| issuer.capabilities.clone()),
            protocol: current_protocol_offer(),
        },
        member,
        members: state.members.into_values().collect(),
    })
}

pub fn prepare_leave(caller: &impl ClusterRuntimeOps) -> Result<ClusterLeaveRequest, String> {
    let _guard = identity_init_guard(caller)?;
    let cluster_id =
        load_cluster_id(caller)?.ok_or_else(|| "this node is not a cluster member".to_string())?;
    let identity = load_node_identity(caller)?
        .ok_or_else(|| "node identity is not initialized".to_string())?;
    let state = require_membership_state(caller, cluster_id)?;
    let claims = LeaveClaims {
        version: CLUSTER_IDENTITY_VERSION,
        leave_id: crate::ids::new_uuid().to_string(),
        cluster_id: cluster_id.to_string(),
        node_id: identity.node_id().to_string(),
    };
    let request = ClusterLeaveRequest {
        leave_id: claims.leave_id.clone(),
        issuer_endpoint: state.issuer_endpoint,
        cluster_id: claims.cluster_id.clone(),
        node_id: claims.node_id.clone(),
        signature: identity.sign(&canonical_leave_claims(&claims)?),
    };
    store_identity_record(
        caller,
        PENDING_LEAVE_STORAGE_KEY,
        &PendingLeave {
            transaction: claims.leave_id,
            cluster: claims.cluster_id,
            node: claims.node_id,
        },
    )?;
    Ok(request)
}

pub fn commit_leave(
    caller: &impl ClusterRuntimeOps,
    leave_id: &str,
) -> Result<ClusterLeaveResult, String> {
    let _guard = identity_init_guard(caller)?;
    let value = load_identity_record(caller, PENDING_LEAVE_STORAGE_KEY)?
        .ok_or_else(|| "no prepared cluster leave exists".to_string())?;
    let pending = serde_json::from_slice::<PendingLeave>(&value)
        .map_err(|error| format!("pending leave state is corrupt: {error}"))?;
    if pending.transaction != leave_id {
        return Err("leave commit ID does not match prepared leave".to_string());
    }
    let current_cluster = load_cluster_id(caller)?
        .ok_or_else(|| "cluster membership was already cleared".to_string())?;
    let current_node = load_node_identity(caller)?
        .ok_or_else(|| "node identity is not initialized".to_string())?;
    if pending.cluster != current_cluster.to_string()
        || pending.node != current_node.node_id().to_string()
    {
        return Err("prepared leave does not match current cluster membership".to_string());
    }
    clear_local_cluster_membership(caller)?;
    finish_leave(caller)?;
    Ok(ClusterLeaveResult {
        leave_id: pending.transaction,
        node_id: pending.node,
        left: true,
    })
}

/// Finish a leave that has cleared the local membership: this machine's node identity left with
/// it. A cluster never takes a member back that left, so a machine that joins again does as a
/// new one.
fn finish_leave(caller: &impl ClusterRuntimeOps) -> Result<(), String> {
    clear_identity_record(caller, NODE_IDENTITY_STORAGE_KEY)?;
    clear_identity_record(caller, PENDING_LEAVE_STORAGE_KEY)
}

/// Finish a leave that was interrupted once it had cleared the local membership.
///
/// # Errors
/// Fails when cluster storage is unavailable or a record is corrupt.
pub fn finish_interrupted_leave(caller: &impl ClusterRuntimeOps) -> Result<(), String> {
    let _guard = identity_init_guard(caller)?;
    if load_identity_record(caller, PENDING_LEAVE_STORAGE_KEY)?.is_some()
        && load_cluster_id(caller)?.is_none()
    {
        // The rest of it may be there still.
        clear_local_cluster_membership(caller)?;
        finish_leave(caller)?;
    }
    Ok(())
}

pub fn accept_leave_prepare(
    caller: &impl ClusterRuntimeOps,
    request: &ClusterCommandAcceptLeaveRequest,
) -> Result<ClusterMember, String> {
    let cluster_id =
        load_cluster_id(caller)?.ok_or_else(|| "cluster is not initialized".to_string())?;
    if request.cluster_id != cluster_id.to_string() {
        return Err("leave request belongs to a different cluster".to_string());
    }
    let state = require_membership_state(caller, cluster_id)?;
    let member = state
        .members
        .get(&request.node_id)
        .ok_or_else(|| "leave request node is not a cluster member".to_string())?;
    verify_leave_request(member, request)?;
    leave_record(member)
}

/// The member record a leave commits. A departing voter's removal commits
/// this same record first (`consensus_membership::removal_plan`), and a
/// membership command's id names only the member and its state, so the
/// acceptance must repeat it exactly: an already-left member is unchanged.
pub fn leave_record(member: &ClusterMember) -> Result<ClusterMember, String> {
    let mut left = member.clone();
    if left.state != ClusterMemberState::Left {
        left.state = ClusterMemberState::Left;
        left.updated_at_unix_ms = left
            .updated_at_unix_ms
            .checked_add(1)
            .ok_or("membership transition timestamp exhausted")?;
    }
    Ok(left)
}

fn verify_leave_request(
    member: &ClusterMember,
    request: &ClusterCommandAcceptLeaveRequest,
) -> Result<(), String> {
    let public_key = member
        .public_key
        .parse::<bmux_plugin_sdk::rt::quic::PublicKey>()
        .map_err(|error| format!("member public key is invalid: {error}"))?;
    if request.node_id != format!("node:{public_key}") {
        return Err("member node ID does not match member public key".to_string());
    }
    let signature = bmux_plugin_sdk::rt::quic::Signature::try_from(request.signature.as_slice())
        .map_err(|error| format!("invalid leave signature: {error}"))?;
    let claims = LeaveClaims {
        version: CLUSTER_IDENTITY_VERSION,
        leave_id: request.leave_id.clone(),
        cluster_id: request.cluster_id.clone(),
        node_id: request.node_id.clone(),
    };
    public_key
        .verify(&canonical_leave_claims(&claims)?, &signature)
        .map_err(|_| "leave signature verification failed".to_string())
}

pub fn accept_leave(
    caller: &impl ClusterRuntimeOps,
    request: &ClusterCommandAcceptLeaveRequest,
) -> Result<ClusterLeaveResult, String> {
    let cluster_id =
        load_cluster_id(caller)?.ok_or_else(|| "cluster is not initialized".to_string())?;
    if request.cluster_id != cluster_id.to_string() {
        return Err("leave request belongs to a different cluster".to_string());
    }
    let _guard = identity_init_guard(caller)?;
    let mut state = require_membership_state(caller, cluster_id)?;
    let member = state
        .members
        .get(&request.node_id)
        .ok_or_else(|| "leave request node is not a cluster member".to_string())?;
    verify_leave_request(member, request)?;
    if member.state == ClusterMemberState::Left {
        return Ok(ClusterLeaveResult {
            leave_id: request.leave_id.clone(),
            node_id: request.node_id.clone(),
            left: true,
        });
    }
    let local_node_id = load_node_identity(caller)?
        .ok_or_else(|| "local node identity is not initialized".to_string())?
        .node_id()
        .to_string();
    if request.node_id == local_node_id
        && state.members.values().any(|candidate| {
            candidate.node_id != request.node_id && candidate.state == ClusterMemberState::Active
        })
    {
        return Err("initializer cannot leave while other active members remain".to_string());
    }
    let member = state
        .members
        .get_mut(&request.node_id)
        .ok_or_else(|| "leave request node disappeared before update".to_string())?;
    *member = leave_record(member)?;
    store_membership_state(caller, &state)?;
    Ok(ClusterLeaveResult {
        leave_id: request.leave_id.clone(),
        node_id: request.node_id.clone(),
        left: true,
    })
}

fn validate_join_result(
    token: &SignedEnrollmentToken,
    local_identity: &NodeIdentity,
    result: &ClusterJoinResult,
) -> Result<(), String> {
    if result.identity.cluster_id.as_deref() != Some(token.claims.cluster_id.as_str()) {
        return Err("issuer returned a different cluster ID".to_string());
    }
    if result.identity.node_id != token.claims.issuer_node_id
        || result.identity.public_key != token.claims.issuer_public_key
    {
        return Err("issuer response identity does not match enrollment token".to_string());
    }
    let expected_protocol =
        negotiate_protocol(&current_protocol_offer(), &result.identity.protocol)?;
    if result.member.negotiated_protocol != expected_protocol {
        return Err("issuer returned a different negotiated protocol".to_string());
    }
    verify_membership_credential(&result.member, now_unix_ms())?;
    // One that joined before, unknown to itself, has the credential of that time: maybe another
    // member's, which the issuer vouches for.
    let vouched = result.members.iter().any(|member| {
        member.node_id == result.member.credential_issuer_node_id
            && member.public_key == result.member.credential_issuer_public_key
    });
    if !vouched
        && (result.member.credential_issuer_node_id != token.claims.issuer_node_id
            || result.member.credential_issuer_public_key != token.claims.issuer_public_key)
    {
        return Err("membership credential issuer does not match enrollment token".to_string());
    }
    if result.member.node_id != local_identity.node_id().to_string()
        || result.member.public_key != local_identity.public_key().to_string()
        || result.member.cluster_id != token.claims.cluster_id
        || result.member.capabilities != token.claims.capabilities
        || result.member.state != ClusterMemberState::Active
    {
        return Err("issuer returned invalid joining member state".to_string());
    }
    if !result.members.iter().any(|member| member == &result.member) {
        return Err("issuer member snapshot omitted joining member".to_string());
    }
    Ok(())
}

fn clear_identity_record(caller: &impl ClusterRuntimeOps, key: &str) -> Result<(), String> {
    caller
        .storage_set(&StorageSetRequest::new(
            bmux_plugin_sdk::StorageKey::new(key)
                .map_err(|error| format!("invalid identity storage key: {error}"))?,
            Vec::new(),
        ))
        .map_err(|error| format!("failed clearing cluster identity state: {error}"))
}

fn clear_local_cluster_membership(caller: &impl ClusterRuntimeOps) -> Result<(), String> {
    clear_identity_record(caller, CLUSTER_ID_STORAGE_KEY)?;
    clear_identity_record(caller, MEMBERSHIP_STATE_STORAGE_KEY)?;
    clear_identity_record(caller, PENDING_JOIN_STORAGE_KEY)
}

pub fn canonical_leave_claims(claims: &LeaveClaims) -> Result<Vec<u8>, String> {
    serde_json::to_vec(claims).map_err(|error| format!("failed encoding leave claims: {error}"))
}

fn canonical_possession_claims(claims: &NodePossessionClaims) -> Result<Vec<u8>, String> {
    serde_json::to_vec(claims)
        .map_err(|error| format!("failed encoding node possession claims: {error}"))
}

fn canonical_membership_credential_claims(
    claims: &MembershipCredentialClaims,
) -> Result<Vec<u8>, String> {
    serde_json::to_vec(claims)
        .map_err(|error| format!("failed encoding membership credential claims: {error}"))
}

pub fn canonical_credential_rotation_claims(
    claims: &CredentialRotationClaims,
) -> Result<Vec<u8>, String> {
    serde_json::to_vec(claims)
        .map_err(|error| format!("failed encoding credential rotation claims: {error}"))
}

pub fn canonical_peer_challenge(challenge: &PeerAuthChallenge) -> Result<Vec<u8>, String> {
    #[derive(Serialize)]
    struct UnsignedPeerChallenge<'a> {
        protocol_version: u16,
        cluster_id: &'a str,
        verifier_node_id: &'a str,
        verifier_credential_serial: &'a str,
        audience_node_id: &'a str,
        nonce: &'a str,
        issued_at_unix_ms: u64,
        expires_at_unix_ms: u64,
    }
    serde_json::to_vec(&UnsignedPeerChallenge {
        protocol_version: challenge.protocol_version,
        cluster_id: &challenge.cluster_id,
        verifier_node_id: &challenge.verifier_node_id,
        verifier_credential_serial: &challenge.verifier_credential_serial,
        audience_node_id: &challenge.audience_node_id,
        nonce: &challenge.nonce,
        issued_at_unix_ms: challenge.issued_at_unix_ms,
        expires_at_unix_ms: challenge.expires_at_unix_ms,
    })
    .map_err(|error| format!("failed encoding peer authentication challenge: {error}"))
}

pub fn canonical_peer_proof(proof: &PeerAuthProof) -> Result<Vec<u8>, String> {
    #[derive(Serialize)]
    struct UnsignedPeerProof<'a> {
        challenge: &'a PeerAuthChallenge,
        claimant_node_id: &'a str,
        claimant_credential_serial: &'a str,
    }
    serde_json::to_vec(&UnsignedPeerProof {
        challenge: &proof.challenge,
        claimant_node_id: &proof.claimant_node_id,
        claimant_credential_serial: &proof.claimant_credential_serial,
    })
    .map_err(|error| format!("failed encoding peer authentication proof: {error}"))
}

pub fn create_peer_auth_challenge_for_members(
    caller: &impl ClusterRuntimeOps,
    request: &ClusterPeerChallengeRequest,
    members: &[ClusterMember],
) -> Result<PeerAuthChallenge, String> {
    let claimant_node_id = request.claimant_node_id.parse::<NodeId>()?.to_string();
    let cluster_id = load_cluster_id(caller)?
        .ok_or_else(|| "peer authentication requires initialized cluster membership".to_string())?;
    let identity = load_node_identity(caller)?
        .ok_or_else(|| "peer authentication requires a local node identity".to_string())?;
    let verifier =
        active_valid_member_slice(members, &identity.node_id().to_string(), now_unix_ms())?;
    active_valid_member_slice(members, &claimant_node_id, now_unix_ms())?;
    let now = now_unix_ms();
    let mut challenge = PeerAuthChallenge {
        protocol_version: PEER_AUTH_PROTOCOL_VERSION,
        cluster_id: cluster_id.to_string(),
        verifier_node_id: identity.node_id().to_string(),
        verifier_credential_serial: verifier.credential_serial.clone(),
        audience_node_id: claimant_node_id.clone(),
        nonce: crate::ids::new_uuid().to_string(),
        issued_at_unix_ms: now,
        expires_at_unix_ms: now
            .checked_add(PEER_AUTH_CHALLENGE_TTL_MS)
            .ok_or_else(|| "peer authentication challenge expiry overflow".to_string())?,
        signature: String::new(),
    };
    challenge.signature = encode_hex(&identity.sign(&canonical_peer_challenge(&challenge)?));
    let _guard = identity_init_guard(caller)?;
    let mut auth_state = load_peer_auth_state(caller)?;
    prune_peer_auth_state(&mut auth_state, now);
    auth_state.challenges.insert(
        challenge.nonce.clone(),
        StoredPeerAuthChallenge {
            challenge: challenge.clone(),
            claimant_node_id,
        },
    );
    enforce_peer_auth_state_bound(&mut auth_state);
    store_peer_auth_state(caller, &auth_state)?;
    Ok(challenge)
}

#[cfg(test)]
pub fn create_peer_auth_challenge(
    caller: &impl ClusterRuntimeOps,
    request: &ClusterPeerChallengeRequest,
) -> Result<PeerAuthChallenge, String> {
    let cluster_id = load_cluster_id(caller)?
        .ok_or_else(|| "peer authentication requires initialized cluster membership".to_string())?;
    let membership = require_membership_state(caller, cluster_id)?;
    create_peer_auth_challenge_for_members(
        caller,
        request,
        &membership.members.into_values().collect::<Vec<_>>(),
    )
}

pub fn create_peer_auth_proof(
    caller: &impl ClusterRuntimeOps,
    challenge: PeerAuthChallenge,
) -> Result<PeerAuthProof, String> {
    let now = now_unix_ms();
    let cluster_id = load_cluster_id(caller)?
        .ok_or_else(|| "peer authentication requires initialized cluster membership".to_string())?;
    let identity = load_node_identity(caller)?
        .ok_or_else(|| "peer authentication requires a local node identity".to_string())?;
    let membership = require_membership_state(caller, cluster_id)?;
    let claimant = active_valid_member(&membership, &identity.node_id().to_string(), now)?;
    validate_peer_auth_challenge(
        &challenge,
        &membership.cluster_id,
        &membership.members.values().cloned().collect::<Vec<_>>(),
        &identity.node_id().to_string(),
        now,
    )?;
    let mut proof = PeerAuthProof {
        challenge,
        claimant_node_id: identity.node_id().to_string(),
        claimant_credential_serial: claimant.credential_serial.clone(),
        claimant_signature: String::new(),
    };
    proof.claimant_signature = encode_hex(&identity.sign(&canonical_peer_proof(&proof)?));
    Ok(proof)
}

pub fn verify_node_signature(
    node_id: &str,
    payload: &[u8],
    signature: &[u8],
) -> Result<(), String> {
    let node_id = node_id.parse::<NodeId>()?;
    let public_key = node_id.public_key()?;
    let signature = bmux_plugin_sdk::rt::quic::Signature::try_from(signature)
        .map_err(|error| format!("invalid node signature: {error}"))?;
    public_key
        .verify(payload, &signature)
        .map_err(|_| "node signature verification failed".to_string())
}

pub fn authenticate_peer_proof(
    caller: &impl ClusterRuntimeOps,
    proof: PeerAuthProof,
) -> Result<AuthenticatedPeer, String> {
    let cluster_id = load_cluster_id(caller)?
        .ok_or_else(|| "peer authentication requires initialized cluster membership".to_string())?;
    let membership = require_membership_state(caller, cluster_id)?;
    authenticate_peer_for_members(
        caller,
        &ClusterPeerAuthenticateRequest { proof },
        &membership.members.into_values().collect::<Vec<_>>(),
    )
}

pub fn authenticate_peer_for_members(
    caller: &impl ClusterRuntimeOps,
    request: &ClusterPeerAuthenticateRequest,
    members: &[ClusterMember],
) -> Result<AuthenticatedPeer, String> {
    let peer = revalidate_peer_for_members(caller, request, members)?;
    let proof = &request.proof;
    let now = now_unix_ms();
    let _guard = identity_init_guard(caller)?;
    let mut auth_state = load_peer_auth_state(caller)?;
    prune_peer_auth_state(&mut auth_state, now);
    if auth_state.consumed.contains_key(&proof.challenge.nonce) {
        return Err("peer authentication challenge was already consumed".to_string());
    }
    let stored = auth_state
        .challenges
        .remove(&proof.challenge.nonce)
        .ok_or_else(|| "peer authentication challenge is unknown or expired".to_string())?;
    if stored.challenge != proof.challenge || stored.claimant_node_id != proof.claimant_node_id {
        return Err("peer authentication challenge does not match issued state".to_string());
    }
    auth_state.consumed.insert(
        proof.challenge.nonce.clone(),
        proof.challenge.expires_at_unix_ms,
    );
    enforce_peer_auth_state_bound(&mut auth_state);
    store_peer_auth_state(caller, &auth_state)?;
    Ok(peer)
}

// Only for continuation of an already authenticated, internally owned workflow.
// This verifies current credentials and expiry but does not admit a new request.
pub fn revalidate_peer_for_members(
    caller: &impl ClusterRuntimeOps,
    request: &ClusterPeerAuthenticateRequest,
    members: &[ClusterMember],
) -> Result<AuthenticatedPeer, String> {
    let proof = &request.proof;
    let now = now_unix_ms();
    let cluster_id = load_cluster_id(caller)?
        .ok_or_else(|| "peer authentication requires initialized cluster membership".to_string())?;
    let identity = load_node_identity(caller)?
        .ok_or_else(|| "peer authentication requires a local node identity".to_string())?;
    validate_peer_auth_challenge(
        &proof.challenge,
        &cluster_id.to_string(),
        members,
        &proof.claimant_node_id,
        now,
    )?;
    if proof.challenge.verifier_node_id != identity.node_id().to_string() {
        return Err("peer authentication challenge targets a different verifier".to_string());
    }
    if proof.challenge.audience_node_id != proof.claimant_node_id {
        return Err("peer authentication proof has the wrong audience".to_string());
    }
    let claimant = active_valid_member_slice(members, &proof.claimant_node_id, now)?;
    if proof.claimant_credential_serial != claimant.credential_serial {
        return Err("peer authentication proof uses a stale claimant credential".to_string());
    }
    let claimant_key = claimant
        .public_key
        .parse::<bmux_plugin_sdk::rt::quic::PublicKey>()
        .map_err(|error| format!("claimant membership public key is invalid: {error}"))?;
    let claimant_signature_bytes = decode_hex(&proof.claimant_signature)
        .map_err(|error| format!("invalid peer authentication proof signature: {error}"))?;
    let claimant_signature =
        bmux_plugin_sdk::rt::quic::Signature::try_from(claimant_signature_bytes.as_slice())
            .map_err(|error| format!("invalid peer authentication proof signature: {error}"))?;
    claimant_key
        .verify(&canonical_peer_proof(proof)?, &claimant_signature)
        .map_err(|_| "peer authentication proof signature verification failed".to_string())?;

    Ok(AuthenticatedPeer {
        cluster_id: cluster_id.to_string(),
        node_id: claimant.node_id.clone(),
        capabilities: claimant.capabilities.clone(),
        credential_serial: claimant.credential_serial.clone(),
        authenticated_at_unix_ms: now,
    })
}

#[cfg(test)]
pub fn authenticate_peer(
    caller: &impl ClusterRuntimeOps,
    request: &ClusterPeerAuthenticateRequest,
) -> Result<AuthenticatedPeer, String> {
    let cluster_id = load_cluster_id(caller)?
        .ok_or_else(|| "peer authentication requires initialized cluster membership".to_string())?;
    let membership = require_membership_state(caller, cluster_id)?;
    authenticate_peer_for_members(
        caller,
        request,
        &membership.members.into_values().collect::<Vec<_>>(),
    )
}

fn validate_peer_auth_challenge(
    challenge: &PeerAuthChallenge,
    cluster_id: &str,
    members: &[ClusterMember],
    expected_audience: &str,
    now: u64,
) -> Result<(), String> {
    if challenge.protocol_version != PEER_AUTH_PROTOCOL_VERSION {
        return Err("unsupported peer authentication protocol version".to_string());
    }
    if challenge.cluster_id != cluster_id {
        return Err("peer authentication challenge belongs to a different cluster".to_string());
    }
    if challenge.audience_node_id != expected_audience {
        return Err("peer authentication challenge has the wrong audience".to_string());
    }
    if challenge.issued_at_unix_ms > now.saturating_add(MAX_PEER_AUTH_CLOCK_SKEW_MS) {
        return Err("peer authentication challenge was issued in the future".to_string());
    }
    if challenge.expires_at_unix_ms < now
        || challenge
            .expires_at_unix_ms
            .saturating_sub(challenge.issued_at_unix_ms)
            > PEER_AUTH_CHALLENGE_TTL_MS
    {
        return Err("peer authentication challenge is expired or has invalid validity".to_string());
    }
    let verifier = active_valid_member_slice(members, &challenge.verifier_node_id, now)?;
    if verifier.credential_serial != challenge.verifier_credential_serial {
        return Err("peer authentication challenge uses a stale verifier credential".to_string());
    }
    let verifier_key = verifier
        .public_key
        .parse::<bmux_plugin_sdk::rt::quic::PublicKey>()
        .map_err(|error| format!("verifier membership public key is invalid: {error}"))?;
    let signature_bytes = decode_hex(&challenge.signature)
        .map_err(|error| format!("invalid peer authentication challenge signature: {error}"))?;
    let signature = bmux_plugin_sdk::rt::quic::Signature::try_from(signature_bytes.as_slice())
        .map_err(|error| format!("invalid peer authentication challenge signature: {error}"))?;
    verifier_key
        .verify(&canonical_peer_challenge(challenge)?, &signature)
        .map_err(|_| "peer authentication challenge signature verification failed".to_string())
}

fn active_valid_member_slice<'a>(
    members: &'a [ClusterMember],
    node_id: &str,
    now: u64,
) -> Result<&'a ClusterMember, String> {
    let member = members
        .iter()
        .find(|member| member.node_id == node_id)
        .ok_or_else(|| "peer is not a cluster member".to_string())?;
    validate_active_member(member, now)
}

fn active_valid_member<'a>(
    membership: &'a MembershipState,
    node_id: &str,
    now: u64,
) -> Result<&'a ClusterMember, String> {
    let member = membership
        .members
        .get(node_id)
        .ok_or_else(|| "peer is not a cluster member".to_string())?;
    validate_active_member(member, now)
}

fn validate_active_member(member: &ClusterMember, now: u64) -> Result<&ClusterMember, String> {
    if member.state != ClusterMemberState::Active {
        return Err("peer membership is not active".to_string());
    }
    verify_membership_credential(member, now)?;
    Ok(member)
}

fn load_peer_auth_state(caller: &impl ClusterRuntimeOps) -> Result<PeerAuthState, String> {
    let Some(value) = load_identity_record(caller, PEER_AUTH_STATE_STORAGE_KEY)? else {
        return Ok(PeerAuthState {
            version: PEER_AUTH_PROTOCOL_VERSION,
            ..PeerAuthState::default()
        });
    };
    let state = serde_json::from_slice::<PeerAuthState>(&value)
        .map_err(|error| format!("peer authentication state is corrupt: {error}"))?;
    if state.version != PEER_AUTH_PROTOCOL_VERSION {
        return Err("unsupported peer authentication state version".to_string());
    }
    Ok(state)
}

fn store_peer_auth_state(
    caller: &impl ClusterRuntimeOps,
    state: &PeerAuthState,
) -> Result<(), String> {
    store_identity_record(caller, PEER_AUTH_STATE_STORAGE_KEY, state)
}

fn prune_peer_auth_state(state: &mut PeerAuthState, now: u64) {
    state
        .challenges
        .retain(|_, stored| stored.challenge.expires_at_unix_ms >= now);
    state.consumed.retain(|_, expires_at| *expires_at >= now);
}

fn enforce_peer_auth_state_bound(state: &mut PeerAuthState) {
    while state.challenges.len() + state.consumed.len() > MAX_PEER_AUTH_TRACKED_ENTRIES {
        let oldest_challenge = state
            .challenges
            .iter()
            .min_by_key(|(_, stored)| stored.challenge.expires_at_unix_ms)
            .map(|(nonce, stored)| (nonce.clone(), stored.challenge.expires_at_unix_ms));
        let oldest_consumed = state
            .consumed
            .iter()
            .min_by_key(|(_, expires_at)| **expires_at)
            .map(|(nonce, expires_at)| (nonce.clone(), *expires_at));
        match (oldest_challenge, oldest_consumed) {
            (Some((nonce, challenge_expiry)), Some((consumed_nonce, consumed_expiry))) => {
                if challenge_expiry <= consumed_expiry {
                    state.challenges.remove(&nonce);
                } else {
                    state.consumed.remove(&consumed_nonce);
                }
            }
            (Some((nonce, _)), None) => {
                state.challenges.remove(&nonce);
            }
            (None, Some((nonce, _))) => {
                state.consumed.remove(&nonce);
            }
            (None, None) => break,
        }
    }
}

pub fn create_enrollment_possession_proof(
    caller: &impl ClusterRuntimeOps,
    token: &SignedEnrollmentToken,
    endpoint: Option<String>,
    transport: Option<MemberTransport>,
    protocol: &ClusterProtocolOffer,
) -> Result<Vec<u8>, String> {
    let identity = load_or_create_node_identity(caller)?;
    let claims = NodePossessionClaims {
        version: CLUSTER_IDENTITY_VERSION,
        token_nonce: token.claims.nonce.clone(),
        cluster_id: token.claims.cluster_id.clone(),
        node_id: identity.node_id().to_string(),
        public_key: identity.public_key().to_string(),
        endpoint,
        transport,
        protocol: protocol.clone(),
    };
    Ok(identity.sign(&canonical_possession_claims(&claims)?))
}

fn verify_enrollment_possession(
    token: &SignedEnrollmentToken,
    request: &ClusterCommandRedeemEnrollmentRequest,
    public_key: bmux_plugin_sdk::rt::quic::PublicKey,
) -> Result<(), String> {
    let claims = NodePossessionClaims {
        version: CLUSTER_IDENTITY_VERSION,
        token_nonce: token.claims.nonce.clone(),
        cluster_id: token.claims.cluster_id.clone(),
        node_id: request.node_id.clone(),
        public_key: request.public_key.clone(),
        endpoint: request.endpoint.clone(),
        transport: request.transport.clone(),
        protocol: request.protocol.clone(),
    };
    let signature =
        bmux_plugin_sdk::rt::quic::Signature::try_from(request.possession_signature.as_slice())
            .map_err(|error| format!("invalid node possession signature: {error}"))?;
    public_key
        .verify(&canonical_possession_claims(&claims)?, &signature)
        .map_err(|_| "joining node possession proof verification failed".to_string())
}

pub fn issue_membership_credential(
    issuer: &NodeIdentity,
    cluster_id: ClusterId,
    node_id: String,
    public_key: String,
    capabilities: ClusterNodeCapabilities,
    negotiated_protocol: ClusterNegotiatedProtocol,
    issued_at_unix_ms: u64,
) -> Result<ClusterMember, String> {
    let expires_at_unix_ms = issued_at_unix_ms
        .checked_add(MEMBERSHIP_CREDENTIAL_TTL_MS)
        .ok_or_else(|| "membership credential expiry overflow".to_string())?;
    let claims = MembershipCredentialClaims {
        version: CLUSTER_IDENTITY_VERSION,
        serial: crate::ids::new_uuid().to_string(),
        cluster_id: cluster_id.to_string(),
        node_id: node_id.clone(),
        public_key: public_key.clone(),
        capabilities: capabilities.clone(),
        negotiated_protocol: negotiated_protocol.clone(),
        issued_at_unix_ms,
        expires_at_unix_ms,
    };
    let signature = issuer.sign(&canonical_membership_credential_claims(&claims)?);
    Ok(ClusterMember {
        cluster_id: cluster_id.to_string(),
        node_id,
        public_key,
        endpoint: None,
        transport: None,
        capabilities,
        credential_serial: claims.serial,
        credential_issuer_node_id: issuer.node_id().to_string(),
        credential_issuer_public_key: issuer.public_key().to_string(),
        credential_issued_at_unix_ms: issued_at_unix_ms,
        credential_expires_at_unix_ms: expires_at_unix_ms,
        credential_signature: encode_hex(&signature),
        negotiated_protocol,
        joined_at_unix_ms: issued_at_unix_ms,
        updated_at_unix_ms: issued_at_unix_ms,
        state: ClusterMemberState::Active,
    })
}

pub fn verify_membership_credential(
    member: &ClusterMember,
    now_unix_ms: u64,
) -> Result<(), String> {
    let issued_at_unix_ms = member.credential_issued_at_unix_ms;
    let expires_at_unix_ms = member.credential_expires_at_unix_ms;
    if expires_at_unix_ms < now_unix_ms {
        return Err("membership credential has expired".to_string());
    }
    if issued_at_unix_ms > now_unix_ms || issued_at_unix_ms >= expires_at_unix_ms {
        return Err("membership credential validity interval is invalid".to_string());
    }
    let member_node_id = member.node_id.parse::<NodeId>()?;
    let member_public_key = member
        .public_key
        .parse::<bmux_plugin_sdk::rt::quic::PublicKey>()
        .map_err(|error| format!("invalid membership public key: {error}"))?;
    if member_node_id.to_string() != format!("node:{member_public_key}") {
        return Err("membership node ID does not match public key".to_string());
    }
    let issuer_node_id = member.credential_issuer_node_id.parse::<NodeId>()?;
    let issuer_public_key = member
        .credential_issuer_public_key
        .parse::<bmux_plugin_sdk::rt::quic::PublicKey>()
        .map_err(|error| format!("invalid membership credential issuer key: {error}"))?;
    if issuer_node_id.to_string() != format!("node:{issuer_public_key}") {
        return Err("membership credential issuer node ID does not match public key".to_string());
    }
    let claims = MembershipCredentialClaims {
        version: CLUSTER_IDENTITY_VERSION,
        serial: member.credential_serial.clone(),
        cluster_id: member.cluster_id.clone(),
        node_id: member.node_id.clone(),
        public_key: member.public_key.clone(),
        capabilities: member.capabilities.clone(),
        negotiated_protocol: member.negotiated_protocol.clone(),
        issued_at_unix_ms,
        expires_at_unix_ms,
    };
    let signature_bytes = decode_hex(&member.credential_signature)
        .map_err(|error| format!("invalid membership credential signature: {error}"))?;
    let signature = bmux_plugin_sdk::rt::quic::Signature::try_from(signature_bytes.as_slice())
        .map_err(|error| format!("invalid membership credential signature: {error}"))?;
    issuer_public_key
        .verify(
            &canonical_membership_credential_claims(&claims)?,
            &signature,
        )
        .map_err(|_| "membership credential signature verification failed".to_string())
}

#[cfg(test)]
pub fn issue_test_member(
    issuer: &NodeIdentity,
    cluster_id: ClusterId,
    node: &NodeIdentity,
    endpoint: &str,
    capabilities: ClusterNodeCapabilities,
    issued_at_unix_ms: u64,
) -> ClusterMember {
    let mut member = issue_membership_credential(
        issuer,
        cluster_id,
        node.node_id().to_string(),
        node.public_key().to_string(),
        capabilities,
        negotiate_protocol(&current_protocol_offer(), &current_protocol_offer()).unwrap(),
        issued_at_unix_ms,
    )
    .unwrap();
    member.endpoint = Some(endpoint.to_string());
    member
}

#[cfg(test)]
pub fn issue_test_member_with_protocol(
    issuer: &NodeIdentity,
    cluster_id: ClusterId,
    node: &NodeIdentity,
    endpoint: &str,
    capabilities: ClusterNodeCapabilities,
    negotiated_protocol: ClusterNegotiatedProtocol,
    issued_at_unix_ms: u64,
) -> ClusterMember {
    let mut member = issue_membership_credential(
        issuer,
        cluster_id,
        node.node_id().to_string(),
        node.public_key().to_string(),
        capabilities,
        negotiated_protocol,
        issued_at_unix_ms,
    )
    .unwrap();
    member.endpoint = Some(endpoint.to_string());
    member
}

/// Initialize this node's cluster (idempotent). `name` names a new cluster;
/// an existing cluster keeps its name and refuses a different one.
/// `transport` is this machine's paired-transport identity, recorded on its
/// own member record.
pub fn initialize_cluster(
    caller: &impl ClusterRuntimeOps,
    name: Option<&str>,
    transport: Option<MemberTransport>,
) -> Result<ClusterIdentityResponse, String> {
    let name = name.map(validate_cluster_name).transpose()?;
    if let Some(transport) = &transport {
        validate_member_transport(transport)?;
    }
    let _guard = identity_init_guard(caller)?;
    let cluster_id = load_cluster_id(caller)?.unwrap_or_else(ClusterId::generate);
    let node_identity = load_node_identity(caller)?
        .ok_or_else(|| "node identity must be initialized before cluster init".to_string())?;
    match (load_cluster_id(caller)?, name) {
        (None, name) => store_cluster_identity(caller, cluster_id, name)?,
        (Some(_), Some(name)) => {
            let existing = load_cluster_name(caller)?;
            if existing.as_deref() != Some(name) {
                return Err(format!(
                    "this machine already belongs to cluster {}; it cannot also create '{name}'",
                    existing.unwrap_or_else(|| cluster_id.to_string())
                ));
            }
        }
        (Some(_), None) => {}
    }
    let mut state = load_membership_state(caller)?.unwrap_or_else(|| MembershipState {
        version: CLUSTER_IDENTITY_VERSION,
        cluster_id: cluster_id.to_string(),
        issuer_endpoint: None,
        members: BTreeMap::new(),
        enrollment_tokens: BTreeMap::new(),
        accepted_rotations: BTreeMap::new(),
    });
    if state.cluster_id != cluster_id.to_string() {
        return Err("membership state cluster ID does not match local cluster ID".to_string());
    }
    let now = now_unix_ms();
    let node_id = node_identity.node_id().to_string();
    if let std::collections::btree_map::Entry::Vacant(entry) = state.members.entry(node_id) {
        let member = issue_membership_credential(
            &node_identity,
            cluster_id,
            node_identity.node_id().to_string(),
            node_identity.public_key().to_string(),
            initializer_capabilities(),
            negotiate_protocol(&current_protocol_offer(), &current_protocol_offer())?,
            now,
        )?;
        entry.insert(member);
    }
    if let Some(transport) = transport
        && let Some(member) = state.members.get_mut(&node_identity.node_id().to_string())
        && member.transport.as_ref() != Some(&transport)
    {
        member.transport = Some(transport);
        member.updated_at_unix_ms = now;
    }
    let capabilities = state
        .members
        .get(&node_identity.node_id().to_string())
        .map(|member| member.capabilities.clone());
    store_membership_state(caller, &state)?;
    Ok(public_identity(
        cluster_id,
        load_cluster_name(caller)?,
        &node_identity,
        capabilities,
    ))
}

pub fn current_node_identity(
    caller: &impl ClusterRuntimeOps,
) -> Result<ClusterIdentityResponse, String> {
    let identity = load_or_create_node_identity(caller)?;
    let cluster_id = load_cluster_id(caller)?;
    let capabilities = if let Some(cluster_id) = cluster_id {
        require_membership_state(caller, cluster_id)?
            .members
            .get(&identity.node_id().to_string())
            .map(|member| member.capabilities.clone())
    } else {
        None
    };
    Ok(ClusterIdentityResponse {
        cluster_id: cluster_id.map(|value| value.to_string()),
        cluster_name: load_cluster_name(caller)?,
        node_id: identity.node_id().to_string(),
        public_key: identity.public_key().to_string(),
        capabilities,
        protocol: current_protocol_offer(),
    })
}

pub fn local_members(caller: &impl ClusterRuntimeOps) -> Result<ClusterMemberList, String> {
    let cluster_id = load_cluster_id(caller)?.map(|value| value.to_string());
    let members = load_membership_state(caller)?
        .map_or_default(|state| state.members.into_values().collect());
    Ok(ClusterMemberList {
        membership_epoch: None,
        cluster_id,
        members,
    })
}

/// Keep the records of `members` with this node's own, which it proves itself and looks its
/// peers up with: a member that joined through another, or changed since, is not otherwise
/// known here. A record issued or changed here since is kept until `members` catches up, but a
/// member that left or was revoked is no peer, whatever the clocks say.
///
/// # Errors
/// Fails when cluster storage is unavailable or the record is corrupt.
pub fn remember_members(
    caller: &impl ClusterRuntimeOps,
    members: &[ClusterMember],
) -> Result<(), String> {
    fn replaces(member: &ClusterMember, known: &ClusterMember) -> bool {
        let age = |member: &ClusterMember| {
            (
                member.credential_issued_at_unix_ms,
                member.updated_at_unix_ms,
            )
        };
        let gone = member.credential_serial == known.credential_serial
            && member.state != ClusterMemberState::Active
            && known.state == ClusterMemberState::Active;
        gone || age(member) > age(known)
    }
    let _guard = identity_init_guard(caller)?;
    let Some(mut state) = load_membership_state(caller)? else {
        return Ok(());
    };
    let mut changed = false;
    for member in members {
        let known = state.members.get(&member.node_id);
        if member.cluster_id == state.cluster_id
            && known.is_none_or(|known| replaces(member, known))
        {
            state.members.insert(member.node_id.clone(), member.clone());
            changed = true;
        }
    }
    if changed {
        store_membership_state(caller, &state)?;
    }
    Ok(())
}

/// Have the record of a machine that is joining be the one in `committed`, the cluster's
/// members, whichever one it was given since and by whom. If they do not have it, and nobody can
/// vouch for the one known here any more, as the member that enrolled it left before the join
/// finished, that is forgotten: it is given a new one then.
///
/// # Errors
/// Fails when cluster storage is unavailable or the record is corrupt.
pub fn settle_joining_member(
    caller: &impl ClusterRuntimeOps,
    joining: &str,
    committed: &[ClusterMember],
) -> Result<(), String> {
    let _guard = identity_init_guard(caller)?;
    let Some(mut state) = load_membership_state(caller)? else {
        return Ok(());
    };
    let Some(known) = state.members.get(joining) else {
        return Ok(());
    };
    if let Some(member) = committed.iter().find(|member| member.node_id == joining) {
        if known == member {
            return Ok(());
        }
        state.members.insert(joining.to_string(), member.clone());
    } else if committed.iter().any(|member| {
        member.node_id == known.credential_issuer_node_id
            && member.state == ClusterMemberState::Active
    }) {
        return Ok(());
    } else {
        state.members.remove(joining);
    }
    store_membership_state(caller, &state)
}

pub fn list_members(caller: &impl ClusterRuntimeOps) -> Result<ClusterMemberList, String> {
    local_members(caller)
}

pub fn list_enrollments(caller: &impl ClusterRuntimeOps) -> Result<EnrollmentList, String> {
    let cluster_id = load_cluster_id(caller)?
        .ok_or_else(|| "cluster is not initialized; run 'cluster init' first".to_string())?;
    let state = require_membership_state(caller, cluster_id)?;
    let now = now_unix_ms();
    let enrollments = state
        .enrollment_tokens
        .into_iter()
        .map(|(enrollment_id, enrollment)| {
            let state = enrollment_state(&enrollment, now);
            EnrollmentStatus {
                enrollment_id,
                request_id: enrollment.request_id,
                expires_at_unix_ms: enrollment.expires_at_unix_ms,
                state,
                consumed_by: enrollment.consumed_by,
            }
        })
        .collect();
    Ok(EnrollmentList { enrollments })
}

const fn enrollment_state(enrollment: &StoredEnrollment, now: u64) -> EnrollmentState {
    if enrollment.revoked_at_unix_ms.is_some() {
        EnrollmentState::Revoked
    } else if enrollment.consumed_by.is_some() {
        EnrollmentState::Consumed
    } else if enrollment.expires_at_unix_ms < now {
        EnrollmentState::Expired
    } else {
        EnrollmentState::Active
    }
}

pub fn revoke_enrollment(
    caller: &impl ClusterRuntimeOps,
    enrollment_id: &str,
) -> Result<EnrollmentRevocationResult, String> {
    let enrollment_id = enrollment_id.trim();
    if enrollment_id.is_empty() {
        return Err("enrollment ID cannot be empty".to_string());
    }
    let _guard = identity_init_guard(caller)?;
    let cluster_id = load_cluster_id(caller)?
        .ok_or_else(|| "cluster is not initialized; run 'cluster init' first".to_string())?;
    let mut state = require_membership_state(caller, cluster_id)?;
    let enrollment = state
        .enrollment_tokens
        .get_mut(enrollment_id)
        .ok_or_else(|| "enrollment token is unknown".to_string())?;
    if enrollment.consumed_by.is_some() {
        return Err("consumed enrollment token cannot be revoked".to_string());
    }
    let revoked = enrollment.revoked_at_unix_ms.is_none();
    enrollment
        .revoked_at_unix_ms
        .get_or_insert_with(now_unix_ms);
    store_membership_state(caller, &state)?;
    Ok(EnrollmentRevocationResult {
        enrollment_id: enrollment_id.to_string(),
        revoked,
    })
}

pub fn prepare_credential_rotation(
    caller: &impl ClusterRuntimeOps,
) -> Result<CredentialRotationRequest, String> {
    let cluster_id =
        load_cluster_id(caller)?.ok_or_else(|| "this node is not a cluster member".to_string())?;
    let identity = load_node_identity(caller)?
        .ok_or_else(|| "local node identity is not initialized".to_string())?;
    let state = require_membership_state(caller, cluster_id)?;
    let current = active_valid_member(&state, &identity.node_id().to_string(), now_unix_ms())?;
    let now = now_unix_ms();
    let claims = CredentialRotationClaims {
        version: CLUSTER_IDENTITY_VERSION,
        cluster_id: cluster_id.to_string(),
        node_id: current.node_id.clone(),
        current_serial: current.credential_serial.clone(),
        nonce: crate::ids::new_uuid().to_string(),
        issued_at_unix_ms: now,
        expires_at_unix_ms: now
            .checked_add(CREDENTIAL_ROTATION_TTL_MS)
            .ok_or_else(|| "credential rotation expiry overflow".to_string())?,
    };
    Ok(CredentialRotationRequest {
        node_id: claims.node_id.clone(),
        current_serial: claims.current_serial.clone(),
        issuer_endpoint: current.endpoint.clone(),
        nonce: claims.nonce.clone(),
        issued_at_unix_ms: claims.issued_at_unix_ms,
        expires_at_unix_ms: claims.expires_at_unix_ms,
        signature: encode_hex(&identity.sign(&canonical_credential_rotation_claims(&claims)?)),
    })
}

pub fn accept_credential_rotation(
    caller: &impl ClusterRuntimeOps,
    request: &CredentialRotationRequest,
) -> Result<MemberCredentialResult, String> {
    let _guard = identity_init_guard(caller)?;
    let cluster_id =
        load_cluster_id(caller)?.ok_or_else(|| "cluster is not initialized".to_string())?;
    let issuer = load_node_identity(caller)?
        .ok_or_else(|| "local node identity is not initialized".to_string())?;
    let mut state = require_membership_state(caller, cluster_id)?;
    let now = now_unix_ms();
    state
        .accepted_rotations
        .retain(|_, stored| stored.request.expires_at_unix_ms >= now);
    if let Some(stored) = state.accepted_rotations.get(&request.nonce) {
        if stored.request == *request {
            return Ok(MemberCredentialResult {
                member: stored.member.clone(),
            });
        }
        return Err("credential rotation nonce was reused with different arguments".to_string());
    }
    while state.accepted_rotations.len() >= MAX_ACCEPTED_ROTATIONS {
        let oldest = state
            .accepted_rotations
            .iter()
            .min_by_key(|(_, stored)| stored.request.expires_at_unix_ms)
            .map(|(nonce, _)| nonce.clone())
            .ok_or_else(|| "accepted credential rotation bound is inconsistent".to_string())?;
        state.accepted_rotations.remove(&oldest);
    }
    let now = now_unix_ms();
    let current = active_valid_member(&state, &request.node_id, now)?.clone();
    if current.credential_serial != request.current_serial {
        return Err("credential rotation request uses a stale credential".to_string());
    }
    if request.issued_at_unix_ms > now.saturating_add(MAX_PEER_AUTH_CLOCK_SKEW_MS)
        || request.expires_at_unix_ms < now
        || request
            .expires_at_unix_ms
            .saturating_sub(request.issued_at_unix_ms)
            > CREDENTIAL_ROTATION_TTL_MS
    {
        return Err("credential rotation request is expired or has invalid validity".to_string());
    }
    let claims = CredentialRotationClaims {
        version: CLUSTER_IDENTITY_VERSION,
        cluster_id: cluster_id.to_string(),
        node_id: request.node_id.clone(),
        current_serial: request.current_serial.clone(),
        nonce: request.nonce.clone(),
        issued_at_unix_ms: request.issued_at_unix_ms,
        expires_at_unix_ms: request.expires_at_unix_ms,
    };
    let public_key = current
        .public_key
        .parse::<bmux_plugin_sdk::rt::quic::PublicKey>()
        .map_err(|error| format!("member public key is invalid: {error}"))?;
    let signature_bytes = decode_hex(&request.signature)?;
    let signature = bmux_plugin_sdk::rt::quic::Signature::try_from(signature_bytes.as_slice())
        .map_err(|error| format!("invalid credential rotation signature: {error}"))?;
    public_key
        .verify(&canonical_credential_rotation_claims(&claims)?, &signature)
        .map_err(|_| "credential rotation signature verification failed".to_string())?;
    if issuer.node_id().to_string() != current.credential_issuer_node_id {
        return Err("credential rotation must be accepted by the current issuer".to_string());
    }
    let mut rotated = issue_membership_credential(
        &issuer,
        cluster_id,
        current.node_id.clone(),
        current.public_key.clone(),
        current.capabilities.clone(),
        current.negotiated_protocol.clone(),
        now,
    )?;
    rotated.endpoint = current.endpoint;
    rotated.joined_at_unix_ms = current.joined_at_unix_ms;
    state
        .members
        .insert(rotated.node_id.clone(), rotated.clone());
    state.accepted_rotations.insert(
        request.nonce.clone(),
        StoredCredentialRotation {
            request: request.clone(),
            member: rotated.clone(),
        },
    );
    store_membership_state(caller, &state)?;
    Ok(MemberCredentialResult { member: rotated })
}

pub fn commit_credential_rotation(
    caller: &impl ClusterRuntimeOps,
    member: &ClusterMember,
) -> Result<MemberCredentialResult, String> {
    let _guard = identity_init_guard(caller)?;
    let cluster_id =
        load_cluster_id(caller)?.ok_or_else(|| "this node is not a cluster member".to_string())?;
    let identity = load_node_identity(caller)?
        .ok_or_else(|| "local node identity is not initialized".to_string())?;
    if member.cluster_id != cluster_id.to_string()
        || member.node_id != identity.node_id().to_string()
        || member.public_key != identity.public_key().to_string()
        || member.state != ClusterMemberState::Active
    {
        return Err("rotated credential does not describe the local active member".to_string());
    }
    verify_membership_credential(member, now_unix_ms())?;
    let mut state = require_membership_state(caller, cluster_id)?;
    let current = state
        .members
        .get(&member.node_id)
        .ok_or_else(|| "local membership record is missing".to_string())?;
    if current.credential_serial == member.credential_serial {
        return Ok(MemberCredentialResult {
            member: member.clone(),
        });
    }
    if current.credential_issuer_node_id != member.credential_issuer_node_id
        || current.capabilities != member.capabilities
        || current.negotiated_protocol != member.negotiated_protocol
    {
        return Err("rotated credential changes immutable membership authority".to_string());
    }
    state.members.insert(member.node_id.clone(), member.clone());
    store_membership_state(caller, &state)?;
    Ok(MemberCredentialResult {
        member: member.clone(),
    })
}

pub fn revoke_member(
    caller: &impl ClusterRuntimeOps,
    node_id: &str,
) -> Result<MemberCredentialResult, String> {
    let node_id = node_id.parse::<NodeId>()?.to_string();
    let _guard = identity_init_guard(caller)?;
    let cluster_id =
        load_cluster_id(caller)?.ok_or_else(|| "cluster is not initialized".to_string())?;
    let local_identity = load_node_identity(caller)?
        .ok_or_else(|| "local node identity is not initialized".to_string())?;
    if node_id == local_identity.node_id().to_string() {
        return Err("local member must use cluster leave, not self-revocation".to_string());
    }
    let mut state = require_membership_state(caller, cluster_id)?;
    let local_member =
        active_valid_member(&state, &local_identity.node_id().to_string(), now_unix_ms())?;
    if local_member.capabilities.consensus_role != ClusterConsensusRole::Voter {
        return Err("only an active voter may revoke another member".to_string());
    }
    let member = state
        .members
        .get_mut(&node_id)
        .ok_or_else(|| "member is unknown".to_string())?;
    if member.state == ClusterMemberState::Revoked {
        return Ok(MemberCredentialResult {
            member: member.clone(),
        });
    }
    if member.state == ClusterMemberState::Left {
        return Err("left member cannot be revoked".to_string());
    }
    member.state = ClusterMemberState::Revoked;
    member.updated_at_unix_ms = now_unix_ms();
    let member = member.clone();
    store_membership_state(caller, &state)?;
    Ok(MemberCredentialResult { member })
}

fn advertise_local_endpoint(
    state: &mut MembershipState,
    node_id: &str,
    endpoint: &str,
) -> Result<(), String> {
    let endpoint = validate_advertised_endpoint(endpoint)?;
    if state.members.values().any(|member| {
        member.node_id != node_id
            && member.state == ClusterMemberState::Active
            && member.endpoint.as_deref() == Some(endpoint)
    }) {
        return Err(format!(
            "advertised endpoint '{endpoint}' is already assigned to another active member"
        ));
    }
    let member = state
        .members
        .get_mut(node_id)
        .ok_or_else(|| "local membership record is missing".to_string())?;
    if member.endpoint.as_deref() != Some(endpoint) {
        if member.endpoint.is_some()
            && member.state == ClusterMemberState::Active
            && member.capabilities.consensus_role == ClusterConsensusRole::Voter
        {
            return Err(format!(
                "active consensus voter {node_id} endpoint cannot change without an explicit membership transition"
            ));
        }
        member.endpoint = Some(endpoint.to_string());
        member.updated_at_unix_ms = now_unix_ms();
    }
    Ok(())
}

fn require_local_voter(
    caller: &impl ClusterRuntimeOps,
    state: &MembershipState,
) -> Result<NodeIdentity, String> {
    let identity = load_node_identity(caller)?
        .ok_or_else(|| "node identity is not initialized".to_string())?;
    let member = active_valid_member(state, &identity.node_id().to_string(), now_unix_ms())?;
    if member.capabilities.consensus_role != ClusterConsensusRole::Voter {
        return Err("only an active voter may issue enrollment tokens".to_string());
    }
    Ok(identity)
}

pub fn membership_status_for_members(
    caller: &impl ClusterRuntimeOps,
    members: &[ClusterMember],
) -> Result<MembershipStatus, String> {
    let identity = current_node_identity(caller)?;
    let now = now_unix_ms();
    let members = members
        .iter()
        .map(|member| {
            let local = member.node_id == identity.node_id;
            let compatible =
                negotiate_protocol(&current_protocol_offer(), &protocol_for_member(member)).is_ok();
            let trust_error = verify_membership_credential(member, now).err();
            let trusted = trust_error.is_none();
            let (liveness, reachable, reason) = if member.state != ClusterMemberState::Active {
                (
                    MemberLivenessState::Inactive,
                    Some(false),
                    Some(format!("membership state is {:?}", member.state)),
                )
            } else if !trusted {
                (MemberLivenessState::Untrusted, Some(false), trust_error)
            } else if !compatible {
                (
                    MemberLivenessState::Incompatible,
                    None,
                    Some("member protocol is incompatible with this node".to_string()),
                )
            } else if local {
                (MemberLivenessState::Local, Some(true), None)
            } else if member.endpoint.is_some() {
                (
                    MemberLivenessState::Unchecked,
                    None,
                    Some("reachability has not been probed".to_string()),
                )
            } else {
                (
                    MemberLivenessState::Unchecked,
                    None,
                    Some("member has no advertised endpoint".to_string()),
                )
            };
            MemberStatus {
                member: member.clone(),
                liveness,
                reachable,
                compatible,
                trusted,
                authenticated_at_unix_ms: None,
                observed_at_unix_ms: now,
                reason,
            }
        })
        .collect();
    Ok(MembershipStatus { identity, members })
}

fn protocol_for_member(member: &ClusterMember) -> ClusterProtocolOffer {
    ClusterProtocolOffer {
        wire_epoch: member.negotiated_protocol.wire_epoch,
        peer_revision_min: member.negotiated_protocol.peer_revision,
        peer_revision_max: member.negotiated_protocol.peer_revision,
        schema_version_min: member.negotiated_protocol.schema_version,
        schema_version_max: member.negotiated_protocol.schema_version,
        plugin_version: member.negotiated_protocol.remote_plugin_version.clone(),
        features: member.negotiated_protocol.features.clone(),
    }
}

const MAX_ADVERTISED_ENDPOINT_LEN: usize = 512;

/// Validates one canonical cluster-wide advertised endpoint.
///
/// Endpoints are either stable aliases or self-contained supported transport
/// URIs. Local targets and path/query/fragment-bearing aliases are forbidden
/// because every member must resolve the same identity-bound target.
///
/// # Errors
///
/// Returns an actionable validation failure for empty, oversized, malformed,
/// local-only, or unsupported endpoint references.
pub fn validate_advertised_endpoint(endpoint: &str) -> Result<&str, String> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return Err("advertised endpoint cannot be empty".to_string());
    }
    if endpoint.len() > MAX_ADVERTISED_ENDPOINT_LEN {
        return Err(format!(
            "advertised endpoint exceeds {MAX_ADVERTISED_ENDPOINT_LEN} bytes"
        ));
    }
    if endpoint == "local" || endpoint.starts_with("local://") {
        return Err("advertised endpoint cannot use a node-local target".to_string());
    }
    if endpoint.chars().any(char::is_whitespace) {
        return Err("advertised endpoint cannot contain whitespace".to_string());
    }
    if let Some((scheme, reference)) = endpoint.split_once("://") {
        match scheme {
            "tls" | "https" => validate_network_authority(endpoint, reference, false)?,
            "ssh" => validate_network_authority(endpoint, reference, true)?,
            "iroh" | "device" => validate_iroh_endpoint(endpoint, reference)?,
            _ => return Err(format!("unsupported advertised endpoint scheme '{scheme}'")),
        }
        return Ok(endpoint);
    }
    if endpoint.contains(['/', '?', '#'])
        || !endpoint.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
    {
        return Err(
            "advertised endpoint alias may contain only letters, numbers, '-', '_', and '.'"
                .to_string(),
        );
    }
    Ok(endpoint)
}

fn validate_network_authority(
    endpoint: &str,
    reference: &str,
    allow_user: bool,
) -> Result<(), String> {
    if reference.is_empty() || reference.contains(['/', '?', '#']) {
        return Err("advertised network endpoint requires only a non-empty authority".to_string());
    }
    let host_port = if allow_user {
        reference
            .rsplit_once('@')
            .map_or(reference, |(_, value)| value)
    } else {
        reference
    };
    if host_port.is_empty() {
        return Err("advertised network endpoint requires a host".to_string());
    }
    if host_port.starts_with('[') {
        let end = host_port
            .find(']')
            .ok_or_else(|| "advertised endpoint has an invalid bracketed host".to_string())?;
        if host_port[1..end].parse::<std::net::Ipv6Addr>().is_err() {
            return Err("advertised endpoint has an invalid IPv6 host".to_string());
        }
        let suffix = &host_port[end + 1..];
        if !suffix.is_empty() {
            validate_endpoint_port(endpoint, suffix.strip_prefix(':'))?;
        }
        return Ok(());
    }
    if host_port.matches(':').count() > 1 {
        return Err("advertised IPv6 endpoint must use bracket notation".to_string());
    }
    let (host, port) = host_port
        .rsplit_once(':')
        .map_or((host_port, None), |(host, port)| (host, Some(port)));
    if host.is_empty()
        || !host
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '.'))
    {
        return Err("advertised endpoint has an invalid host".to_string());
    }
    if let Some(port) = port {
        validate_endpoint_port(endpoint, Some(port))?;
    }
    Ok(())
}

fn validate_endpoint_port(endpoint: &str, port: Option<&str>) -> Result<(), String> {
    let port =
        port.ok_or_else(|| format!("advertised endpoint '{endpoint}' has an invalid port"))?;
    if port
        .parse::<u16>()
        .ok()
        .as_ref()
        .is_none_or(|port| *port == 0)
    {
        return Err(format!(
            "advertised endpoint '{endpoint}' has an invalid port"
        ));
    }
    Ok(())
}

fn validate_iroh_endpoint(endpoint: &str, reference: &str) -> Result<(), String> {
    let endpoint_id = reference
        .split_once('?')
        .map_or(reference, |(endpoint_id, _)| endpoint_id);
    endpoint_id
        .parse::<bmux_plugin_sdk::rt::quic::EndpointId>()
        .map(|_| ())
        .map_err(|error| {
            format!("advertised Iroh endpoint '{endpoint}' has an invalid ID: {error}")
        })
}

pub fn create_enrollment_token(
    caller: &impl ClusterRuntimeOps,
    request_id: &str,
    endpoint: &str,
    ttl_ms: Option<u64>,
    capabilities: Option<ClusterNodeCapabilities>,
) -> Result<EnrollmentTokenResult, String> {
    let request_id = request_id.trim();
    if request_id.is_empty() || request_id.len() > 128 {
        return Err("enrollment request_id must contain 1..=128 characters".to_string());
    }
    let endpoint = validate_advertised_endpoint(endpoint)?;
    let ttl_ms = ttl_ms.unwrap_or(DEFAULT_ENROLLMENT_TTL_MS);
    if ttl_ms == 0 || ttl_ms > MAX_ENROLLMENT_TTL_MS {
        return Err(format!(
            "enrollment ttl_ms must be between 1 and {MAX_ENROLLMENT_TTL_MS}"
        ));
    }
    let capabilities = capabilities.unwrap_or_else(default_join_capabilities);
    let _guard = identity_init_guard(caller)?;
    let cluster_id = load_cluster_id(caller)?
        .ok_or_else(|| "cluster is not initialized; run 'cluster init' first".to_string())?;
    let mut state = require_membership_state(caller, cluster_id)?;
    let node_identity = require_local_voter(caller, &state)?;
    advertise_local_endpoint(&mut state, &node_identity.node_id().to_string(), endpoint)?;
    if let Some(existing) = state
        .enrollment_tokens
        .values()
        .find(|enrollment| enrollment.request_id == request_id)
    {
        let now = now_unix_ms();
        if existing.revoked_at_unix_ms.is_some() {
            return Err(
                "enrollment request_id belongs to a revoked token; use a new request_id"
                    .to_string(),
            );
        }
        if existing.consumed_by.is_some() {
            return Err(
                "enrollment request_id belongs to a consumed token; use a new request_id"
                    .to_string(),
            );
        }
        if existing.expires_at_unix_ms < now {
            return Err(
                "enrollment request_id belongs to an expired token; use a new request_id"
                    .to_string(),
            );
        }
        let signed = decode_and_verify_enrollment_token(&existing.token, now)?;
        if signed.claims.issuer_endpoint != endpoint
            || signed
                .claims
                .expires_at_unix_ms
                .saturating_sub(signed.claims.issued_at_unix_ms)
                != ttl_ms
            || signed.claims.capabilities != capabilities
        {
            return Err("enrollment request_id was reused with different arguments".to_string());
        }
        return Ok(EnrollmentTokenResult {
            token: existing.token.clone(),
            expires_at_unix_ms: existing.expires_at_unix_ms,
        });
    }
    let now = now_unix_ms();
    state.make_room_for_enrollment(now)?;
    let expires_at_unix_ms = now
        .checked_add(ttl_ms)
        .ok_or_else(|| "enrollment expiry overflow".to_string())?;
    let claims = EnrollmentClaims {
        version: CLUSTER_IDENTITY_VERSION,
        cluster_id: cluster_id.to_string(),
        issuer_node_id: node_identity.node_id().to_string(),
        issuer_public_key: node_identity.public_key().to_string(),
        issuer_endpoint: endpoint.to_string(),
        capabilities,
        request_id: request_id.to_string(),
        nonce: crate::ids::new_uuid().to_string(),
        issued_at_unix_ms: now,
        expires_at_unix_ms,
        cluster_name: load_cluster_name(caller)?,
    };
    let claims_bytes = canonical_claims(&claims)?;
    let signed = SignedEnrollmentToken {
        claims: claims.clone(),
        signature: node_identity.sign(&claims_bytes),
    };
    let token = encode_enrollment_token(&signed)?;
    state.enrollment_tokens.insert(
        claims.nonce,
        StoredEnrollment {
            request_id: request_id.to_string(),
            expires_at_unix_ms,
            token: token.clone(),
            consumed_by: None,
            revoked_at_unix_ms: None,
        },
    );
    store_membership_state(caller, &state)?;
    Ok(EnrollmentTokenResult {
        token,
        expires_at_unix_ms,
    })
}

/// Whether `member` is the active membership of the machine that makes `request`, as it asks for
/// it. Its addresses may have changed: its keys say who it is.
pub fn is_joining_machine(
    member: &ClusterMember,
    request: &ClusterCommandRedeemEnrollmentRequest,
    capabilities: &ClusterNodeCapabilities,
) -> Result<bool, String> {
    let keys = |transport: &Option<MemberTransport>| {
        transport
            .as_ref()
            .map(|transport| (transport.host_key.clone(), transport.device_key.clone()))
    };
    Ok(member.state == ClusterMemberState::Active
        && member.node_id == request.node_id
        && member.public_key == request.public_key
        && member.endpoint == request.endpoint
        && keys(&member.transport) == keys(&request.transport)
        && member.capabilities == *capabilities
        && member.negotiated_protocol
            == negotiate_protocol(&current_protocol_offer(), &request.protocol)?)
}

/// The record of the machine that makes `request`, as a member. Its credential is a new one,
/// unless it joined before, unknown to itself (its join was interrupted, or the answer lost):
/// the cluster may have committed the one it was given then.
fn enrolled_member(
    issuer: &NodeIdentity,
    cluster_id: ClusterId,
    state: &MembershipState,
    request: &ClusterCommandRedeemEnrollmentRequest,
    claims: &EnrollmentClaims,
) -> Result<ClusterMember, String> {
    let now = now_unix_ms();
    let known = state.members.get(&request.node_id);
    if let Some(known) = known
        && is_joining_machine(known, request, &claims.capabilities)?
        && verify_membership_credential(known, now).is_ok()
    {
        return Ok(known.clone());
    }
    let mut member = issue_membership_credential(
        issuer,
        cluster_id,
        request.node_id.clone(),
        request.public_key.clone(),
        claims.capabilities.clone(),
        negotiate_protocol(&current_protocol_offer(), &request.protocol)?,
        now,
    )?;
    member.endpoint.clone_from(&request.endpoint);
    member.transport.clone_from(&request.transport);
    member.joined_at_unix_ms = known.map_or(now, |known| known.joined_at_unix_ms);
    Ok(member)
}

/// What a machine that redeemed an enrollment is told: who enrolled it, its own record and
/// every member's.
fn enrollment_result(
    caller: &impl ClusterRuntimeOps,
    cluster_id: ClusterId,
    issuer: &NodeIdentity,
    member: ClusterMember,
    state: MembershipState,
) -> Result<ClusterJoinResult, String> {
    Ok(ClusterJoinResult {
        voter_authorization: None,
        identity: public_identity(
            cluster_id,
            load_cluster_name(caller)?,
            issuer,
            state
                .members
                .get(&issuer.node_id().to_string())
                .map(|issuer| issuer.capabilities.clone()),
        ),
        member,
        members: state.members.into_values().collect(),
    })
}

pub fn redeem_enrollment(
    caller: &impl ClusterRuntimeOps,
    request: &ClusterCommandRedeemEnrollmentRequest,
) -> Result<ClusterJoinResult, String> {
    let token = decode_and_verify_enrollment_token(&request.token, now_unix_ms())?;
    let request_node_id = request.node_id.parse::<NodeId>()?;
    let request_public_key = request
        .public_key
        .parse::<bmux_plugin_sdk::rt::quic::PublicKey>()
        .map_err(|error| format!("invalid joining public key: {error}"))?;
    if request_node_id.to_string() != format!("node:{request_public_key}") {
        return Err("joining node ID does not match joining public key".to_string());
    }
    let canonical_request_endpoint = request
        .endpoint
        .as_deref()
        .map(validate_advertised_endpoint)
        .transpose()?
        .map(ToString::to_string);
    if token.claims.capabilities.consensus_role == ClusterConsensusRole::Voter
        && canonical_request_endpoint.is_none()
    {
        return Err("joining voter requires an advertised endpoint".to_string());
    }
    if request.endpoint != canonical_request_endpoint {
        return Err("joining endpoint must already be in canonical trimmed form".to_string());
    }
    if let Some(transport) = &request.transport {
        validate_member_transport(transport)?;
    }
    verify_enrollment_possession(&token, request, request_public_key)?;
    negotiate_protocol(&current_protocol_offer(), &request.protocol)?;
    let _guard = identity_init_guard(caller)?;
    let cluster_id =
        load_cluster_id(caller)?.ok_or_else(|| "issuer cluster is not initialized".to_string())?;
    if token.claims.cluster_id != cluster_id.to_string() {
        return Err("enrollment token belongs to a different cluster".to_string());
    }
    let local_identity = load_node_identity(caller)?
        .ok_or_else(|| "issuer node identity is not initialized".to_string())?;
    if token.claims.issuer_node_id != local_identity.node_id().to_string()
        || token.claims.issuer_public_key != local_identity.public_key().to_string()
    {
        return Err("enrollment token issuer does not match this node".to_string());
    }
    let mut state = require_membership_state(caller, cluster_id)?;
    let stored = state
        .enrollment_tokens
        .get_mut(&token.claims.nonce)
        .ok_or_else(|| "enrollment token was not issued by this node".to_string())?;
    if stored.token != request.token {
        return Err("enrollment token does not match issued token".to_string());
    }
    if stored.revoked_at_unix_ms.is_some() {
        return Err("enrollment token has been revoked".to_string());
    }
    if stored.expires_at_unix_ms < now_unix_ms() {
        return Err("enrollment token has expired".to_string());
    }
    if let Some(consumed_by) = &stored.consumed_by {
        if consumed_by != &request.node_id {
            return Err("enrollment token was already consumed by another node".to_string());
        }
        let member = state
            .members
            .get(&request.node_id)
            .cloned()
            .ok_or_else(|| "consumed enrollment token is missing its member record".to_string())?;
        if !is_joining_machine(&member, request, &token.claims.capabilities)? {
            return Err("enrollment retry does not match the committed member".to_string());
        }
        return enrollment_result(caller, cluster_id, &local_identity, member, state);
    }
    if state.members.values().any(|existing| {
        existing.node_id != request.node_id
            && existing.state == ClusterMemberState::Active
            && existing.endpoint == canonical_request_endpoint
            && canonical_request_endpoint.is_some()
    }) {
        return Err("joining endpoint is already assigned to another active member".to_string());
    }
    stored.consumed_by = Some(request.node_id.clone());
    let member = enrolled_member(&local_identity, cluster_id, &state, request, &token.claims)?;
    state
        .members
        .insert(request.node_id.clone(), member.clone());
    store_membership_state(caller, &state)?;
    enrollment_result(caller, cluster_id, &local_identity, member, state)
}

fn public_identity(
    cluster_id: ClusterId,
    cluster_name: Option<String>,
    identity: &NodeIdentity,
    capabilities: Option<ClusterNodeCapabilities>,
) -> ClusterIdentityResponse {
    ClusterIdentityResponse {
        cluster_id: Some(cluster_id.to_string()),
        cluster_name,
        node_id: identity.node_id().to_string(),
        public_key: identity.public_key().to_string(),
        capabilities,
        protocol: current_protocol_offer(),
    }
}

fn require_membership_state(
    caller: &impl ClusterRuntimeOps,
    cluster_id: ClusterId,
) -> Result<MembershipState, String> {
    let state = load_membership_state(caller)?
        .ok_or_else(|| "cluster membership state is missing; run 'cluster init'".to_string())?;
    if state.cluster_id != cluster_id.to_string() {
        return Err("membership state cluster ID does not match local cluster ID".to_string());
    }
    Ok(state)
}

pub fn configured_consensus_endpoint(
    settings: Option<&bmux_toml::Value>,
) -> Result<Option<String>, String> {
    settings
        .cloned()
        .map(|value| {
            bmux_toml::from_value::<ClusterSettings>(value)
                .map(|settings| settings.consensus_endpoint)
                .map_err(|error| format!("invalid bmux.cluster settings: {error}"))
        })
        .transpose()
        .map(Option::flatten)
}

pub fn configure_local_consensus_endpoint(
    caller: &impl ClusterRuntimeOps,
    endpoint: Option<&str>,
) -> Result<(), String> {
    let Some(endpoint) = endpoint.map(str::trim) else {
        return Ok(());
    };
    let endpoint = validate_advertised_endpoint(endpoint)?;
    let _guard = identity_init_guard(caller)?;
    let Some(cluster_id) = load_cluster_id(caller)? else {
        return Ok(());
    };
    let identity = load_node_identity(caller)?
        .ok_or_else(|| "cluster identity exists without a local node identity".to_string())?;
    let mut state = require_membership_state(caller, cluster_id)?;
    let member = state
        .members
        .get(&identity.node_id().to_string())
        .ok_or_else(|| "local membership record is missing".to_string())?;
    if member.state != ClusterMemberState::Active
        || member.capabilities.consensus_role != ClusterConsensusRole::Voter
    {
        return Ok(());
    }
    // The domain helper already fences active-voter endpoint replacement
    // behind an explicit membership transition, including across runtime scopes.
    advertise_local_endpoint(&mut state, &identity.node_id().to_string(), endpoint)?;
    store_membership_state(caller, &state)
}

pub fn local_consensus_member(
    caller: &impl ClusterRuntimeOps,
) -> Result<Option<(ClusterId, NodeIdentity, ClusterMember, bool)>, String> {
    let Some(cluster_id) = load_cluster_id(caller)? else {
        return Ok(None);
    };
    let identity = load_node_identity(caller)?
        .ok_or_else(|| "cluster identity exists without a local node identity".to_string())?;
    let state = require_membership_state(caller, cluster_id)?;
    let Some(member) = state.members.get(&identity.node_id().to_string()).cloned() else {
        return Err("local membership record is missing".to_string());
    };
    if member.state != ClusterMemberState::Active
        || member.capabilities.consensus_role != ClusterConsensusRole::Voter
    {
        return Ok(None);
    }
    verify_membership_credential(&member, now_unix_ms())?;
    let single_member = state
        .members
        .values()
        .filter(|candidate| {
            candidate.state == ClusterMemberState::Active
                && candidate.capabilities.consensus_role == ClusterConsensusRole::Voter
        })
        .count()
        == 1;
    Ok(Some((cluster_id, identity, member, single_member)))
}

pub fn clear_pending_join(caller: &impl ClusterRuntimeOps) -> Result<(), String> {
    let _guard = identity_init_guard(caller)?;
    if load_identity_record(caller, PENDING_JOIN_STORAGE_KEY)?.is_none() {
        return Ok(());
    }
    clear_identity_record(caller, PENDING_JOIN_STORAGE_KEY)
}

/// Clear this node's pending join once `committed`, its own copy of the cluster's members, has
/// the membership it joined with and everyone its issuer vouched for. Joining once more, its log
/// may end where it joined before, and not have a member that leads since: it would refuse the
/// one that can send it the rest.
pub fn finish_pending_join(
    caller: &impl ClusterRuntimeOps,
    committed: &BTreeMap<String, ClusterMember>,
) -> Result<(), String> {
    let Some(value) = load_identity_record(caller, PENDING_JOIN_STORAGE_KEY)? else {
        return Ok(());
    };
    let pending = serde_json::from_slice::<PendingJoin>(&value)
        .map_err(|error| format!("pending join state is corrupt: {error}"))?;
    let is_member = committed.get(&pending.local_node_id).is_some_and(|member| {
        member.state == ClusterMemberState::Active
            && member.credential_serial == pending.local_credential_serial
    });
    if is_member
        && pending
            .vouched
            .iter()
            .all(|node_id| committed.contains_key(node_id))
    {
        clear_pending_join(caller)?;
    }
    Ok(())
}

/// The device of the machine that redeemed this node's enrollment `request_id`, once one did.
pub fn enrolled_device(
    caller: &impl ClusterRuntimeOps,
    request_id: &str,
) -> Result<Option<String>, String> {
    let Some(state) = load_membership_state(caller)? else {
        return Ok(None);
    };
    Ok(state
        .enrollment_tokens
        .values()
        .find(|enrollment| enrollment.request_id == request_id)
        .and_then(|enrollment| state.members.get(enrollment.consumed_by.as_ref()?))
        .and_then(|member| Some(member.transport.as_ref()?.device_key.clone())))
}

/// The devices of machines that redeemed an enrollment of this node's and were not revoked
/// since: they may be joining, or members.
pub fn enrolled_devices(caller: &impl ClusterRuntimeOps) -> Result<BTreeSet<String>, String> {
    let Some(state) = load_membership_state(caller)? else {
        return Ok(BTreeSet::new());
    };
    Ok(state
        .enrollment_tokens
        .values()
        .filter(|enrollment| enrollment.revoked_at_unix_ms.is_none())
        .filter_map(|enrollment| state.members.get(enrollment.consumed_by.as_ref()?))
        .filter(|member| member.state == ClusterMemberState::Active)
        .filter_map(|member| Some(member.transport.as_ref()?.device_key.clone()))
        .collect())
}

pub fn peer_authentication_members(
    caller: &impl ClusterRuntimeOps,
    committed: Vec<ClusterMember>,
    local_node_id: &str,
    requested_node_id: &str,
) -> Result<Vec<ClusterMember>, String> {
    let state = load_membership_state(caller)?
        .ok_or_else(|| "cluster membership is not initialized".to_string())?;
    let pending = load_identity_record(caller, PENDING_JOIN_STORAGE_KEY)?
        .map(|value| {
            serde_json::from_slice::<PendingJoin>(&value)
                .map_err(|error| format!("pending join state is corrupt: {error}"))
        })
        .transpose()?;
    let mut members = committed;
    for node_id in [local_node_id, requested_node_id] {
        if members.iter().any(|member| member.node_id == node_id) {
            continue;
        }
        let allowed = pending.as_ref().is_some_and(|pending| {
            // For as long as the join is unfinished, however long ago its token expired: once
            // the voter change is proposed the issuer cannot commit without this node, and
            // forgetting it would leave the cluster without a quorum for good.
            pending.cluster_id == state.cluster_id
                && state.members.get(node_id).is_some_and(|member| {
                    if node_id == pending.local_node_id {
                        member.credential_serial == pending.local_credential_serial
                    } else if node_id == pending.issuer_node_id {
                        member.credential_serial == pending.issuer_credential_serial
                    } else {
                        // The issuer vouched for it when it enrolled this node. The leader,
                        // which sends this node the log, may be any member.
                        true
                    }
                })
        }) || state.enrollment_tokens.values().any(|enrollment| {
            enrollment.consumed_by.as_deref() == Some(node_id)
                && enrollment.revoked_at_unix_ms.is_none()
        });
        if !allowed {
            return Err("peer is not committed or authorized by a pending join".to_string());
        }
        let member = state
            .members
            .get(node_id)
            .ok_or_else(|| "pending join member is missing from the signed cache".to_string())?;
        validate_active_member(member, now_unix_ms())?;
        members.push(member.clone());
    }
    Ok(members)
}

pub fn load_membership_state(
    caller: &impl ClusterRuntimeOps,
) -> Result<Option<MembershipState>, String> {
    // Reads can migrate legacy records, so they participate in the same full
    // domain transaction (including when nested inside an existing mutation).
    let _guard = identity_init_guard(caller)?;
    let Some(value) = load_identity_record(caller, MEMBERSHIP_STATE_STORAGE_KEY)? else {
        return Ok(None);
    };
    let mut value = serde_json::from_slice::<serde_json::Value>(&value)
        .map_err(|error| format!("cluster membership state is corrupt: {error}"))?;
    let migrated = migrate_legacy_member_capabilities(caller, &mut value)?;
    let state = serde_json::from_value::<MembershipState>(value)
        .map_err(|error| format!("cluster membership state is corrupt: {error}"))?;
    ensure_identity_version(state.version, "membership")?;
    if migrated {
        store_membership_state(caller, &state)?;
    }
    Ok(Some(state))
}

fn migrate_legacy_member_capabilities(
    caller: &impl ClusterRuntimeOps,
    value: &mut serde_json::Value,
) -> Result<bool, String> {
    let issuer_endpoint_missing = value
        .get("issuer_endpoint")
        .is_none_or(serde_json::Value::is_null);
    let local_identity = load_node_identity(caller)?
        .ok_or_else(|| "node identity is required to migrate membership state".to_string())?;
    let local_node_id = local_identity.node_id().to_string();
    let cluster_id = value
        .get("cluster_id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "legacy membership state omits cluster_id".to_string())?
        .parse::<ClusterId>()?;
    let Some(members) = value
        .get_mut("members")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Ok(false);
    };
    let mut migrated = false;
    for (node_id, member_value) in members {
        let Some(member) = member_value.as_object_mut() else {
            continue;
        };
        if !member.contains_key("capabilities") {
            let capabilities = if issuer_endpoint_missing && local_node_id == *node_id {
                initializer_capabilities()
            } else {
                default_join_capabilities()
            };
            member.insert(
                "capabilities".to_string(),
                serde_json::to_value(capabilities)
                    .map_err(|error| format!("failed encoding migrated capabilities: {error}"))?,
            );
            migrated = true;
        }
        if !member.contains_key("credential_serial") {
            let public_key = member
                .get("public_key")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "legacy member omits public_key".to_string())?
                .to_string();
            let capabilities = serde_json::from_value::<ClusterNodeCapabilities>(
                member
                    .get("capabilities")
                    .cloned()
                    .ok_or_else(|| "legacy member omits capabilities".to_string())?,
            )
            .map_err(|error| format!("legacy member capabilities are invalid: {error}"))?;
            let endpoint = member
                .get("endpoint")
                .and_then(serde_json::Value::as_str)
                .map(ToString::to_string);
            let joined_at_unix_ms = member
                .get("joined_at_unix_ms")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_else(now_unix_ms);
            let updated_at_unix_ms = member
                .get("updated_at_unix_ms")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(joined_at_unix_ms);
            let state = member
                .get("state")
                .cloned()
                .map(serde_json::from_value::<ClusterMemberState>)
                .transpose()
                .map_err(|error| format!("legacy member state is invalid: {error}"))?
                .unwrap_or(ClusterMemberState::Active);
            let mut migrated_member = issue_membership_credential(
                &local_identity,
                cluster_id,
                node_id.clone(),
                public_key,
                capabilities,
                negotiate_protocol(&current_protocol_offer(), &current_protocol_offer())?,
                now_unix_ms(),
            )?;
            migrated_member.endpoint = endpoint;
            migrated_member.joined_at_unix_ms = joined_at_unix_ms;
            migrated_member.updated_at_unix_ms = updated_at_unix_ms;
            migrated_member.state = state;
            *member_value = serde_json::to_value(migrated_member)
                .map_err(|error| format!("failed encoding migrated member: {error}"))?;
            migrated = true;
        }
    }
    Ok(migrated)
}

pub fn store_membership_state(
    caller: &impl ClusterRuntimeOps,
    state: &MembershipState,
) -> Result<(), String> {
    store_identity_record(caller, MEMBERSHIP_STATE_STORAGE_KEY, state)
}

fn canonical_claims(claims: &EnrollmentClaims) -> Result<Vec<u8>, String> {
    serde_json::to_vec(claims)
        .map_err(|error| format!("failed encoding enrollment claims: {error}"))
}

pub fn encode_enrollment_token(token: &SignedEnrollmentToken) -> Result<String, String> {
    let bytes = serde_json::to_vec(token)
        .map_err(|error| format!("failed encoding enrollment token: {error}"))?;
    Ok(format!("{ENROLLMENT_TOKEN_PREFIX}:{}", encode_hex(&bytes)))
}

pub fn decode_and_verify_enrollment_token(
    token: &str,
    now_unix_ms: u64,
) -> Result<SignedEnrollmentToken, String> {
    let encoded = token
        .strip_prefix(&format!("{ENROLLMENT_TOKEN_PREFIX}:"))
        .ok_or_else(|| "invalid enrollment token prefix".to_string())?;
    let bytes = decode_hex(encoded)?;
    let signed = serde_json::from_slice::<SignedEnrollmentToken>(&bytes)
        .map_err(|error| format!("invalid enrollment token: {error}"))?;
    ensure_identity_version(signed.claims.version, "enrollment token")?;
    if signed.claims.issued_at_unix_ms > now_unix_ms {
        return Err("enrollment token was issued in the future".to_string());
    }
    if signed.claims.expires_at_unix_ms < now_unix_ms {
        return Err("enrollment token has expired".to_string());
    }
    let issuer_node_id = signed.claims.issuer_node_id.parse::<NodeId>()?;
    let issuer_public_key = signed
        .claims
        .issuer_public_key
        .parse::<bmux_plugin_sdk::rt::quic::PublicKey>()
        .map_err(|error| format!("invalid enrollment issuer public key: {error}"))?;
    if issuer_node_id.to_string() != format!("node:{issuer_public_key}") {
        return Err("enrollment issuer node ID does not match public key".to_string());
    }
    let signature = bmux_plugin_sdk::rt::quic::Signature::try_from(signed.signature.as_slice())
        .map_err(|error| format!("invalid enrollment signature: {error}"))?;
    issuer_public_key
        .verify(&canonical_claims(&signed.claims)?, &signature)
        .map_err(|_| "enrollment token signature verification failed".to_string())?;
    Ok(signed)
}

pub fn encode_hex(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

fn decode_hex(value: &str) -> Result<Vec<u8>, String> {
    if !value.len().is_multiple_of(2) {
        return Err("enrollment token hex payload has odd length".to_string());
    }
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| {
            let pair = std::str::from_utf8(chunk)
                .map_err(|error| format!("invalid enrollment token hex: {error}"))?;
            u8::from_str_radix(pair, 16)
                .map_err(|error| format!("invalid enrollment token hex: {error}"))
        })
        .collect()
}

pub fn load_cluster_id(caller: &impl ClusterRuntimeOps) -> Result<Option<ClusterId>, String> {
    let Some(value) = load_identity_record(caller, CLUSTER_ID_STORAGE_KEY)? else {
        return Ok(None);
    };
    let record = serde_json::from_slice::<StoredClusterIdentity>(&value)
        .map_err(|error| format!("cluster identity record is corrupt: {error}"))?;
    ensure_identity_version(record.version, "cluster")?;
    record.cluster_id.parse().map(Some)
}

/// The name this node's cluster was created with, if it has one.
pub fn load_cluster_name(caller: &impl ClusterRuntimeOps) -> Result<Option<String>, String> {
    let Some(value) = load_identity_record(caller, CLUSTER_ID_STORAGE_KEY)? else {
        return Ok(None);
    };
    let record = serde_json::from_slice::<StoredClusterIdentity>(&value)
        .map_err(|error| format!("cluster identity record is corrupt: {error}"))?;
    ensure_identity_version(record.version, "cluster")?;
    Ok(record.name)
}

fn store_cluster_identity(
    caller: &impl ClusterRuntimeOps,
    cluster_id: ClusterId,
    name: Option<&str>,
) -> Result<(), String> {
    store_identity_record(
        caller,
        CLUSTER_ID_STORAGE_KEY,
        &StoredClusterIdentity {
            version: CLUSTER_IDENTITY_VERSION,
            cluster_id: cluster_id.to_string(),
            name: name.map(ToString::to_string),
        },
    )
}

/// A cluster name: 1-64 letters, digits, `-` or `_`, starting with a letter
/// or digit, so it is a single `cluster://NAME/...` segment.
pub fn validate_cluster_name(name: &str) -> Result<&str, String> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric());
    if valid {
        Ok(name)
    } else {
        Err(format!(
            "invalid cluster name '{name}': use 1-64 letters, digits, '-' or '_', starting with a letter or digit"
        ))
    }
}

/// Bounds on a member's paired-transport identity: two Iroh public keys,
/// a few socket-address hints and an optional relay URL.
pub fn validate_member_transport(transport: &MemberTransport) -> Result<(), String> {
    for (label, key) in [
        ("host key", &transport.host_key),
        ("device key", &transport.device_key),
    ] {
        let parsed = key
            .parse::<bmux_plugin_sdk::rt::quic::PublicKey>()
            .map_err(|error| format!("invalid member transport {label}: {error}"))?;
        if parsed.to_string() != *key {
            return Err(format!("member transport {label} is not canonical"));
        }
    }
    if transport.host_key == transport.device_key {
        return Err("member transport host and device keys must differ".to_string());
    }
    if transport.addrs.len() > 16 {
        return Err("member transport has too many address hints".to_string());
    }
    for addr in &transport.addrs {
        addr.parse::<std::net::SocketAddr>()
            .map_err(|error| format!("invalid member transport address '{addr}': {error}"))?;
    }
    if transport
        .relay
        .as_ref()
        .is_some_and(|relay| relay.is_empty() || relay.len() > 512)
    {
        return Err("invalid member transport relay".to_string());
    }
    Ok(())
}

pub fn load_or_create_node_identity(
    caller: &impl ClusterRuntimeOps,
) -> Result<NodeIdentity, String> {
    let _guard = identity_init_guard(caller)?;
    if let Some(identity) = load_node_identity(caller)? {
        return Ok(identity);
    }
    let secret_key = crate::ids::new_secret_key();
    let node_id = NodeId::from_secret_key(&secret_key);
    let record = StoredNodeIdentity {
        version: CLUSTER_IDENTITY_VERSION,
        node_id: node_id.to_string(),
        public_key: secret_key.public().to_string(),
        secret_key: secret_key.as_signing_key().to_bytes().to_vec(),
    };
    store_identity_record(caller, NODE_IDENTITY_STORAGE_KEY, &record)?;
    let persisted = load_node_identity(caller)?
        .ok_or_else(|| "node identity disappeared after persistence".to_string())?;
    if persisted.node_id != node_id {
        return Err("persisted node identity does not match generated identity".to_string());
    }
    Ok(persisted)
}

pub fn load_node_identity(caller: &impl ClusterRuntimeOps) -> Result<Option<NodeIdentity>, String> {
    let Some(value) = load_identity_record(caller, NODE_IDENTITY_STORAGE_KEY)? else {
        return Ok(None);
    };
    let record = serde_json::from_slice::<StoredNodeIdentity>(&value)
        .map_err(|error| format!("node identity record is corrupt: {error}"))?;
    ensure_identity_version(record.version, "node")?;
    let secret_bytes: [u8; 32] = record
        .secret_key
        .try_into()
        .map_err(|value: Vec<u8>| format!("node private key has invalid length {}", value.len()))?;
    let secret_key = SecretKey::from(secret_bytes);
    let public_key = secret_key.public();
    if public_key.to_string() != record.public_key {
        return Err("node identity public key does not match private key".to_string());
    }
    let node_id = record.node_id.parse::<NodeId>()?;
    let derived = NodeId::from_secret_key(&secret_key);
    if node_id != derived {
        return Err("node ID does not match persisted private key".to_string());
    }
    Ok(Some(NodeIdentity {
        node_id,
        secret_key,
    }))
}

fn identity_init_guard(
    caller: &impl ClusterRuntimeOps,
) -> Result<durable_storage::MutationGuard, String> {
    caller.durable_mutation()
}

fn ensure_identity_version(version: u8, kind: &str) -> Result<(), String> {
    if version == CLUSTER_IDENTITY_VERSION {
        Ok(())
    } else {
        Err(format!(
            "unsupported {kind} identity record version {version}; expected {CLUSTER_IDENTITY_VERSION}"
        ))
    }
}

pub fn load_identity_record(
    caller: &impl ClusterRuntimeOps,
    key: &str,
) -> Result<Option<Vec<u8>>, String> {
    let key = bmux_plugin_sdk::StorageKey::new(key)
        .map_err(|error| format!("invalid identity storage key: {error}"))?;
    caller
        .storage_get(&StorageGetRequest::new(key))
        .map(|response| response.value.filter(|value| !value.is_empty()))
        .map_err(|error| format!("failed reading cluster identity: {error}"))
}

pub fn store_identity_record(
    caller: &impl ClusterRuntimeOps,
    key: &str,
    record: &impl Serialize,
) -> Result<(), String> {
    let key = bmux_plugin_sdk::StorageKey::new(key)
        .map_err(|error| format!("invalid identity storage key: {error}"))?;
    let value = serde_json::to_vec(record)
        .map_err(|error| format!("failed encoding cluster identity: {error}"))?;
    caller
        .storage_set(&StorageSetRequest::new(key, value))
        .map_err(|error| format!("failed writing cluster identity: {error}"))
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct ClusterSettings {
    pub consensus_endpoint: Option<String>,
    pub clusters: BTreeMap<String, ClusterDefinition>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct ClusterDefinition {
    pub hosts: Vec<ClusterHostRef>,
    pub targets: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ClusterHostRef {
    Target(String),
    Object {
        target: Option<String>,
        host: Option<String>,
        name: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct ClusterInventory {
    pub clusters: BTreeMap<String, Vec<String>>,
    pub saved_hosts: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy)]
pub enum HealthProbe {
    Test,
    Doctor,
}

pub async fn collect_statuses(
    context: &NativeCommandContext,
    probe: HealthProbe,
) -> Result<Vec<ClusterHostStatus>, String> {
    let inventory = load_cluster_inventory(context).await?;
    collect_statuses_for_selector(
        context,
        &inventory,
        positional_argument(&context.arguments),
        probe,
    )
    .await
}

pub async fn collect_statuses_for_selector(
    caller: &impl ClusterRuntimeOps,
    inventory: &ClusterInventory,
    selector: Option<&str>,
    probe: HealthProbe,
) -> Result<Vec<ClusterHostStatus>, String> {
    if inventory.clusters.is_empty() {
        return Err(
            "no clusters configured in [plugins.settings.\"bmux.cluster\"].clusters".to_string(),
        );
    }

    let mut statuses = Vec::new();
    if let Some(selector) = selector {
        if let Some(hosts) = inventory.clusters.get(selector) {
            collect_cluster_statuses(
                caller,
                selector,
                hosts,
                &inventory.saved_hosts,
                probe,
                &mut statuses,
            )
            .await;
            return Ok(statuses);
        }

        let mut matched_any = false;
        for (cluster_name, hosts) in &inventory.clusters {
            if hosts.iter().any(|host| host == selector) {
                matched_any = true;
                let selected = vec![selector.to_string()];
                collect_cluster_statuses(
                    caller,
                    cluster_name,
                    &selected,
                    &inventory.saved_hosts,
                    probe,
                    &mut statuses,
                )
                .await;
            }
        }
        if matched_any {
            return Ok(statuses);
        }

        return Err(format!("unknown cluster or target '{selector}'"));
    }

    for (cluster_name, hosts) in &inventory.clusters {
        collect_cluster_statuses(
            caller,
            cluster_name,
            hosts,
            &inventory.saved_hosts,
            probe,
            &mut statuses,
        )
        .await;
    }
    Ok(statuses)
}

pub async fn collect_cluster_statuses(
    caller: &impl ClusterRuntimeOps,
    cluster_name: &str,
    hosts: &[String],
    saved_hosts: &BTreeSet<String>,
    probe: HealthProbe,
    statuses: &mut Vec<ClusterHostStatus>,
) {
    for host in hosts {
        if !saved_hosts.contains(host) {
            statuses.push(ClusterHostStatus {
                cluster: cluster_name.to_string(),
                target: host.clone(),
                state: ClusterHostState::Degraded,
                reason: Some(crate::endpoint::not_a_saved_host(host)),
            });
            continue;
        }

        match run_health_probe(caller, host, probe).await {
            Ok(()) => statuses.push(ClusterHostStatus {
                cluster: cluster_name.to_string(),
                target: host.clone(),
                state: ClusterHostState::Ready,
                reason: None,
            }),
            Err(error) => statuses.push(ClusterHostStatus {
                cluster: cluster_name.to_string(),
                target: host.clone(),
                state: ClusterHostState::Degraded,
                reason: Some(error),
            }),
        }
    }
}

pub async fn run_health_probe(
    caller: &impl ClusterRuntimeOps,
    target: &str,
    probe: HealthProbe,
) -> Result<(), String> {
    caller.probe_member(probe, target).await
}

pub async fn load_cluster_inventory(
    context: &NativeCommandContext,
) -> Result<ClusterInventory, String> {
    load_cluster_inventory_for_context(
        context,
        &context.connection.config_dir,
        context.settings.clone(),
    )
    .await
}

/// The configured clusters, with the saved hosts (paired with this machine)
/// that can be their members.
pub async fn load_cluster_inventory_for_context(
    caller: &impl ClusterRuntimeOps,
    config_dir: &str,
    settings: Option<bmux_toml::Value>,
) -> Result<ClusterInventory, String> {
    Ok(ClusterInventory {
        clusters: load_cluster_definitions(config_dir, settings)?,
        saved_hosts: caller.saved_hosts().await?,
    })
}

/// Cluster name -> member endpoint names from `[plugins.settings."bmux.cluster"]`.
pub fn load_cluster_definitions(
    config_dir: &str,
    settings: Option<bmux_toml::Value>,
) -> Result<BTreeMap<String, Vec<String>>, String> {
    let config_path = PathBuf::from(config_dir).join("bmux.toml");
    let settings_value = match settings {
        Some(settings) => settings,
        None => BmuxConfig::load_from_path(&config_path)
            .map_err(|error| format!("failed loading config {}: {error}", config_path.display()))?
            .plugins
            .settings
            .get("bmux.cluster")
            .cloned()
            .unwrap_or_else(|| bmux_toml::Value::Table(bmux_toml::Table::new())),
    };
    let settings: ClusterSettings = bmux_toml::from_value(settings_value)
        .map_err(|error| format!("invalid bmux.cluster settings: {error}"))?;

    let mut clusters = BTreeMap::new();
    for (name, definition) in settings.clusters {
        let mut targets = Vec::new();
        for host in &definition.hosts {
            if let Some(target) = target_from_host_ref(host) {
                targets.push(target);
            }
        }
        for target in definition.targets {
            if !target.trim().is_empty() {
                targets.push(target.trim().to_string());
            }
        }
        clusters.insert(name, dedupe_preserve_order(targets));
    }
    Ok(clusters)
}

pub fn target_from_host_ref(host: &ClusterHostRef) -> Option<String> {
    match host {
        ClusterHostRef::Target(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        ClusterHostRef::Object { target, host, name } => target
            .as_deref()
            .or(host.as_deref())
            .or(name.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string),
    }
}

pub fn dedupe_preserve_order(values: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut deduped = Vec::new();
    for value in values {
        if seen.insert(value.clone()) {
            deduped.push(value);
        }
    }
    deduped
}

#[cfg(test)]
mod bootstrap_negotiation_tests {
    use super::{current_protocol_offer, negotiate_protocol};

    #[test]
    fn bootstrap_support_is_negotiated_without_activating_or_upgrading_old_peers() {
        let current = current_protocol_offer();
        let negotiated = negotiate_protocol(&current, &current).unwrap();
        assert_eq!(negotiated.schema_version, 3);
        assert!(
            negotiated
                .features
                .iter()
                .any(|f| f == "principal-bootstrap-v1")
        );
        let mut previous = current.clone();
        previous.schema_version_max = 2;
        previous.features.retain(|f| f != "principal-bootstrap-v1");
        let old_peer = negotiate_protocol(&current, &previous).unwrap();
        assert_eq!(old_peer.schema_version, 2);
        assert!(
            !old_peer
                .features
                .iter()
                .any(|f| f == "principal-bootstrap-v1")
        );
        let state = crate::control_state::ControlState::new("negotiation-test");
        assert_eq!(state.write_schema_floor, 1);
        assert!(state.activated_features.is_empty());
    }
}

#[cfg(test)]
mod enrollment_tests {
    use super::*;

    const NOW: u64 = 10_000_000;

    fn member(node_id: &str) -> ClusterMember {
        let issuer = NodeIdentity::new_for_test(1);
        let capabilities = ClusterNodeCapabilities {
            consensus_role: ClusterConsensusRole::Voter,
            worker: true,
            ingress: true,
        };
        let offer = current_protocol_offer();
        let mut member = issue_membership_credential(
            &issuer,
            ClusterId::generate(),
            node_id.to_string(),
            issuer.public_key().to_string(),
            capabilities,
            negotiate_protocol(&offer, &offer).unwrap(),
            NOW,
        )
        .unwrap();
        member.endpoint = Some(node_id.to_string());
        member.transport = Some(MemberTransport {
            host_key: "host".to_string(),
            device_key: "device".to_string(),
            addrs: vec!["192.0.2.1:1".to_string()],
            relay: None,
        });
        member
    }

    fn enrollment(expires_at_unix_ms: u64, consumed_by: Option<&str>) -> StoredEnrollment {
        StoredEnrollment {
            request_id: "request".to_string(),
            expires_at_unix_ms,
            token: "token".to_string(),
            consumed_by: consumed_by.map(ToString::to_string),
            revoked_at_unix_ms: None,
        }
    }

    #[test]
    fn spent_enrollments_are_forgotten_but_those_of_members_and_unexpired_ones_stay() {
        let mut left = member("left");
        left.state = ClusterMemberState::Left;
        let mut state = MembershipState {
            version: CLUSTER_IDENTITY_VERSION,
            cluster_id: "cluster".to_string(),
            issuer_endpoint: None,
            members: [member("joined"), left]
                .map(|member| (member.node_id.clone(), member))
                .into(),
            enrollment_tokens: BTreeMap::new(),
            accepted_rotations: BTreeMap::new(),
        };
        let kept = [
            ("usable", enrollment(NOW + 1, None)),
            ("retried", enrollment(NOW + 1, Some("joined"))),
        ];
        let gone = [
            ("joined-first", enrollment(1, Some("joined"))),
            ("left", enrollment(2, Some("left"))),
            ("unused", enrollment(3, None)),
        ];
        let recent = (0..KEPT_SPENT_ENROLLMENTS).map(|index| {
            let expired = NOW - 1 - u64::try_from(index).unwrap();
            (format!("recent-{index}"), enrollment(expired, None))
        });
        state.enrollment_tokens = kept
            .iter()
            .chain(&gone)
            .map(|(id, enrollment)| ((*id).to_string(), enrollment.clone()))
            .chain(recent)
            .collect();
        state.forget_spent_enrollments(NOW);
        assert_eq!(
            state.enrollment_tokens.len(),
            kept.len() + KEPT_SPENT_ENROLLMENTS
        );
        for (id, _) in kept {
            assert!(state.enrollment_tokens.contains_key(id), "{id}");
        }
        for (id, _) in gone {
            assert!(!state.enrollment_tokens.contains_key(id), "{id}");
        }

        // However old, the only one a member joined with stays.
        state.enrollment_tokens.remove("retried");
        let only = enrollment(1, Some("joined"));
        state.enrollment_tokens.insert("only".to_string(), only);
        state.forget_spent_enrollments(NOW);
        assert!(state.enrollment_tokens.contains_key("only"));
    }

    #[test]
    fn a_machine_that_joins_again_is_known_by_its_keys_not_its_addresses() {
        let known = member("node");
        let mut request = ClusterCommandRedeemEnrollmentRequest {
            token: String::new(),
            node_id: known.node_id.clone(),
            public_key: known.public_key.clone(),
            endpoint: known.endpoint.clone(),
            transport: known.transport.clone(),
            protocol: current_protocol_offer(),
            possession_signature: Vec::new(),
        };
        let is_known =
            |request: &_, member| is_joining_machine(member, request, &known.capabilities).unwrap();
        let moved = request.transport.as_mut().unwrap();
        moved.addrs = vec!["192.0.2.9:9".to_string()];
        assert!(is_known(&request, &known));
        let mut left = known.clone();
        left.state = ClusterMemberState::Left;
        assert!(!is_known(&request, &left));
        request.transport.as_mut().unwrap().device_key = "another".to_string();
        assert!(!is_known(&request, &known));
    }
}
