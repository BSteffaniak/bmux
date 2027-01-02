//! The owned runtime over real stores, with an in-process transport that can
//! partition nodes.

use super::*;
use crate::consensus_driver::Reply;
use crate::consensus_engine::Message;
use crate::control_codec::FeatureActivationCommand;
use bmux_cluster_plugin_api::cluster_types::{
    ClusterMemberState, CommandId, ConsensusVoterChangeAuthorization, ControlCommand,
    ControlCommandRequest, WorkspaceId,
};
use switchy_fs::standard::temp_dir::TempDir;
use switchy_thread::sync::RwLock;

/// Routes engine messages between registered nodes; isolated nodes neither
/// send nor receive.
#[derive(Clone, Default)]
pub struct MemoryNetwork {
    nodes: Arc<RwLock<BTreeMap<NodeId, ConsensusNode>>>,
    isolated: Arc<RwLock<BTreeSet<NodeId>>>,
}

impl MemoryNetwork {
    pub fn register(&self, node: &ConsensusNode) {
        self.nodes
            .write()
            .unwrap()
            .insert(node.node_id(), node.clone());
    }

    pub fn unregister(&self, id: NodeId) {
        self.nodes.write().unwrap().remove(&id);
    }

    pub fn isolate(&self, id: NodeId) {
        self.isolated.write().unwrap().insert(id);
    }

    pub fn heal(&self, id: NodeId) {
        self.isolated.write().unwrap().remove(&id);
    }

    pub fn transport(&self, local: NodeId) -> impl FnOnce(MemberView) -> Arc<MemoryTransport> {
        let network = self.clone();
        move |_| Arc::new(MemoryTransport { local, network })
    }
}

pub struct MemoryTransport {
    local: NodeId,
    network: MemoryNetwork,
}

impl Transport for MemoryTransport {
    fn call(&self, to: NodeId, message: Message) -> Reply {
        let local = self.local;
        let network = self.network.clone();
        Box::pin(async move {
            let blocked = {
                let isolated = network.isolated.read().unwrap();
                isolated.contains(&local) || isolated.contains(&to)
            };
            if blocked {
                return None;
            }
            let node = network.nodes.read().unwrap().get(&to).cloned()?;
            let driver = node.driver().ok()?;
            tokio::time::timeout(Duration::from_secs(2), driver.request(local, message))
                .await
                .ok()?
        })
    }

    fn send_snapshot(
        &self,
        _: NodeId,
        _: crate::consensus_model::Term,
        _: u64,
        _: SnapshotObject,
        _: crate::consensus_driver::Moved,
    ) -> Reply {
        // Snapshot catch-up runs over the generated providers; see
        // `follower_catches_up_through_a_snapshot_over_generated_providers`.
        Box::pin(async { None })
    }
}

pub fn endpoint(id: NodeId) -> String {
    format!("memory://{id}")
}

pub async fn start_node(
    root: &Path,
    id: NodeId,
    network: &MemoryNetwork,
    founder: bool,
) -> ConsensusNode {
    let provisioning = if founder {
        Provisioning::Founder {
            endpoint: endpoint(id),
        }
    } else {
        Provisioning::Joiner
    };
    start_node_as(root, "cluster-test", id, network, provisioning).await
}

pub async fn start_node_as(
    root: &Path,
    cluster_id: &str,
    id: NodeId,
    network: &MemoryNetwork,
    provisioning: Provisioning,
) -> ConsensusNode {
    let node = ConsensusNode::start(
        root,
        cluster_id,
        id,
        provisioning,
        &PreflightAdmission::default(),
        network.transport(id),
    )
    .await
    .unwrap();
    network.register(&node);
    node
}

/// Bounds a wait for something that must happen; reaching it means a hang.
const HANG_GUARD: Duration = Duration::from_secs(120);

/// Resolves once any of `watches` sees a status newer than the one it last saw.
async fn any_status_change(watches: &[switchy_async::sync::watch::Receiver<Status>]) {
    let (changed, mut any) = switchy_async::sync::mpsc::channel(watches.len().max(1));
    let tasks: Vec<_> = watches
        .iter()
        .map(|watch| {
            let (mut watch, changed) = (watch.clone(), changed.clone());
            tokio::spawn(async move {
                if watch.changed().await.is_ok() {
                    let _ = changed.send(()).await;
                }
            })
        })
        .collect();
    drop(changed);
    let _ = any.recv().await;
    for task in tasks {
        task.abort();
    }
}

/// Wait until one of `nodes` leads with a quorum-confirmed read: look again each time any
/// of them changes status.
pub async fn wait_for_leader(nodes: &[&ConsensusNode]) -> NodeId {
    let mut watches: Vec<_> = nodes.iter().map(|node| node.status_watch()).collect();
    tokio::time::timeout(HANG_GUARD, async {
        loop {
            for watch in &mut watches {
                watch.borrow_and_update();
            }
            for node in nodes {
                if node.is_leader() && node.linearizable_control_state().await.is_ok() {
                    return node.node_id();
                }
            }
            any_status_change(&watches).await;
        }
    })
    .await
    .expect("cluster should elect a leader")
}

pub fn command(id: u128, workspace: u128) -> ControlCommand {
    ControlCommand {
        schema_version: 1,
        principal_id: "principal:test".to_string(),
        command_id: CommandId {
            value: switchy_uuid::Uuid::from_u128(id),
        },
        issued_at_unix_ms: u64::try_from(id).unwrap(),
        request: ControlCommandRequest::CreateWorkspace {
            workspace_id: WorkspaceId {
                value: switchy_uuid::Uuid::from_u128(workspace),
            },
            name: Some(format!("workspace-{workspace}")),
        },
    }
}

pub async fn wait_for_revision(node: &ConsensusNode, revision: u64) {
    let mut applied = node.revision_watch();
    let replicated = applied.wait_for(|applied| *applied >= revision);
    assert!(
        matches!(
            tokio::time::timeout(HANG_GUARD, replicated).await,
            Ok(Ok(_))
        ),
        "revision should replicate"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follower_waits_for_the_next_leader_and_gives_up_without_a_quorum() {
    let network = MemoryNetwork::default();
    let roots = [
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    ];
    let ids = [NodeId::from(21), NodeId::from(22), NodeId::from(23)];
    let mut nodes = Vec::new();
    for index in 0..3 {
        nodes.push(start_node(roots[index].path(), ids[index], &network, index == 0).await);
    }
    assert_eq!(wait_for_leader(&[&nodes[0]]).await, ids[0]);
    nodes[0]
        .change_voters(ids.iter().map(|id| (*id, endpoint(*id))).collect())
        .await
        .unwrap();
    nodes[0].mutate(command(1, 1)).await.unwrap();
    wait_for_revision(&nodes[1], 1).await;

    // The leader drops off: the follower waits out the election, however long it takes,
    // and learns of a leader it did not know.
    let seen = nodes[1].status();
    assert_eq!(seen.leader, Some(ids[0]));
    network.isolate(ids[0]);
    let deadline = bmux_plugin_sdk::rt::time::Instant::now() + HANG_GUARD;
    assert!(nodes[1].await_new_leader(&seen, deadline).await);
    let elected = nodes[1].status();
    assert!(
        elected.leader.is_some() && elected.term > seen.term,
        "{elected:?}"
    );
    // What was asked of the leader that was lost is given up then, though it never answers.
    let unanswered = std::future::pending::<Result<(), ControlServiceError>>;
    assert!(
        nodes[1]
            .unless_replaced(&seen, deadline, "lost", unanswered())
            .await
            .is_none()
    );

    // A leader that takes longer than the deadline, and is there, is waited for.
    let seen = nodes[1].status();
    let late = async {
        bmux_plugin_sdk::rt::time::sleep(Duration::from_millis(300)).await;
        Ok(7)
    };
    let now = bmux_plugin_sdk::rt::time::Instant::now();
    let answer = nodes[1].unless_replaced(&seen, now, "lost", late).await;
    assert_eq!(answer, Some(Ok(7)));

    // No quorum is left to elect anyone: the wait ends at its deadline.
    let seen = nodes[1].status();
    network.isolate(ids[1]);
    network.isolate(ids[2]);
    let deadline = bmux_plugin_sdk::rt::time::Instant::now() + Duration::from_millis(500);
    assert!(!nodes[1].await_new_leader(&seen, deadline).await);
    assert!(matches!(
        nodes[1]
            .unless_replaced(&seen, deadline, "lost", unanswered())
            .await,
        Some(Err(ControlServiceError::RuntimeUnavailable { reason })) if reason == "lost"
    ));
    for node in &nodes {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn founder_commits_dedups_and_recovers_after_restart() {
    let root = TempDir::new().unwrap();
    let network = MemoryNetwork::default();
    let id = NodeId::from(1);
    let node = start_node(root.path(), id, &network, true).await;
    assert_eq!(wait_for_leader(&[&node]).await, id);
    assert!(node.is_initialized());
    assert_eq!(node.committed_voter_ids(), BTreeSet::from([id]));
    let accepted = node.mutate(command(1, 1)).await.unwrap();
    let retried = node.mutate(command(1, 1)).await.unwrap();
    assert_eq!(
        accepted, retried,
        "a retried CommandId returns its response"
    );
    assert_eq!(node.persisted_control_state().revision, 1);
    let (term, first) = node.next_lease();
    assert_eq!(term, node.current_term());
    assert!(node.next_lease().1 > first);
    let epoch = node
        .read_linearizable_view()
        .await
        .unwrap()
        .membership_epoch;
    assert!(
        epoch.is_some(),
        "linearizable reads carry the membership epoch"
    );
    node.shutdown().await.unwrap();
    network.unregister(id);

    // Shutdown released durable ownership: the same store reopens.
    let node = start_node(root.path(), id, &network, true).await;
    assert_eq!(node.persisted_control_state().revision, 1);
    wait_for_leader(&[&node]).await;
    assert_eq!(node.mutate(command(1, 1)).await.unwrap(), accepted);
    node.mutate(command(2, 2)).await.unwrap();
    assert_eq!(node.linearizable_control_state().await.unwrap().revision, 2);
    node.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bounded_submission_requires_activation() {
    let root = TempDir::new().unwrap();
    let network = MemoryNetwork::default();
    let identity = crate::membership::NodeIdentity::new_for_test(93);
    let cluster: crate::membership::ClusterId = "cluster:00000000-0000-0000-0000-000000000093"
        .parse()
        .unwrap();
    let node = start_node_as(
        root.path(),
        &cluster.to_string(),
        *identity.node_id(),
        &network,
        Provisioning::Founder {
            endpoint: "tls://127.0.0.1:49993".into(),
        },
    )
    .await;
    wait_for_leader(&[&node]).await;
    assert!(matches!(
        node.mutate_bounded(command(1, 0)).await,
        Err(ControlServiceError::Rejected { .. })
    ));
    assert_eq!(node.persisted_control_state().revision, 0);
    // The old path does not implicitly opt into the new feature.
    node.mutate(command(1, 0)).await.unwrap();
    let member = crate::membership::issue_test_member(
        &identity,
        cluster,
        &identity,
        "tls://127.0.0.1:49993",
        crate::membership::initializer_capabilities(),
        42,
    );
    let mut publish = command(899, 0);
    publish.request = ControlCommandRequest::UpsertMember { member };
    node.mutate(publish).await.unwrap();
    node.activate_feature(FeatureActivationCommand {
        principal_id: "principal:test".into(),
        command_id: CommandId {
            value: switchy_uuid::Uuid::from_u128(900),
        },
        issued_at_unix_ms: 0,
        expected_control_revision: 2,
        read_schema_floor: 2,
        write_schema_floor: 2,
        feature: "bounded-control-command-v1".into(),
    })
    .await
    .unwrap();
    let accepted = node.mutate_bounded(command(2, 2)).await.unwrap();
    assert_eq!(accepted, node.mutate_bounded(command(2, 2)).await.unwrap());
    let revision = node.persisted_control_state().revision;
    let mut oversized = command(3, 3);
    oversized.request = ControlCommandRequest::CompleteWorkflow {
        original_command_id: CommandId {
            value: switchy_uuid::Uuid::from_u128(99),
        },
        response: vec![0; 1_048_576],
    };
    assert!(matches!(
        node.mutate_bounded(oversized).await,
        Err(ControlServiceError::Rejected { .. })
    ));
    assert_eq!(node.persisted_control_state().revision, revision);
    node.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn raw_publication_write_cannot_bypass_compatibility_gate() {
    let root = TempDir::new().unwrap();
    let network = MemoryNetwork::default();
    let node = start_node(root.path(), NodeId::from(4), &network, true).await;
    wait_for_leader(&[&node]).await;
    let before = node.persisted_control_state();
    let result = node.write(b"BMCAP001".to_vec()).await;
    assert!(
        matches!(result, Err(ConsensusWriteError::Membership(reason)) if reason == "capability publication requires membership-safe negotiated submission")
    );
    assert_eq!(node.persisted_control_state(), before);
    node.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn joiner_without_membership_rejects_authority() {
    use bmux_cluster_plugin_api::cluster_principal_bootstrap_types::{
        BootstrapProof, BootstrapStatement,
    };
    let root = TempDir::new().unwrap();
    let network = MemoryNetwork::default();
    let node = start_node(root.path(), NodeId::from(91), &network, false).await;
    assert!(!node.is_initialized());
    let result = node
        .bootstrap_principal(
            BootstrapProof {
                statement: BootstrapStatement {
                    schema_version: 1,
                    cluster_id: "cluster-test".into(),
                    membership_term: 0,
                    membership_leader_id: NodeId::from(91).to_string(),
                    membership_log_index: 0,
                    principal_id: switchy_uuid::Uuid::new_v4(),
                    principal_public_key: String::new(),
                    command_id: CommandId {
                        value: switchy_uuid::Uuid::new_v4(),
                    },
                },
                principal_signature: Vec::new(),
                voter_approvals: Vec::new(),
            },
            0,
        )
        .await;
    assert!(matches!(result, Err(ControlServiceError::NotLeader { .. })));
    assert!(matches!(
        node.mutate(command(1, 1)).await,
        Err(ControlServiceError::NotLeader { .. })
    ));
    assert!(node.persisted_control_state().principal_bootstrap.is_none());
    node.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // One scenario spans formation through failover.
async fn three_voters_replicate_and_resume_after_leader_shutdown() {
    let network = MemoryNetwork::default();
    let roots = [
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    ];
    let ids = [NodeId::from(1), NodeId::from(2), NodeId::from(3)];
    let mut nodes = Vec::new();
    for index in 0..3 {
        nodes.push(start_node(roots[index].path(), ids[index], &network, index == 0).await);
    }
    assert_eq!(wait_for_leader(&[&nodes[0]]).await, ids[0]);
    nodes[0].mutate(command(1, 1)).await.unwrap();
    // Learners first, then joint-consensus promotion.
    nodes[0]
        .change_voters(ids.iter().map(|id| (*id, endpoint(*id))).collect())
        .await
        .unwrap();
    assert_eq!(nodes[0].committed_voter_ids(), ids.into_iter().collect());
    nodes[0].mutate(command(2, 2)).await.unwrap();
    for node in &nodes {
        wait_for_revision(node, 2).await;
        assert_eq!(node.committed_voter_ids(), ids.into_iter().collect());
    }
    // A follower names the leader and its endpoint.
    match nodes[1].mutate(command(3, 3)).await {
        Err(ControlServiceError::NotLeader {
            leader_node_id,
            leader_endpoint,
        }) => {
            assert_eq!(leader_node_id, Some(ids[0].to_string()));
            assert_eq!(leader_endpoint, Some(endpoint(ids[0])));
        }
        other => panic!("follower must redirect, got {other:?}"),
    }
    assert_eq!(nodes[1].read_stale_view().unwrap().revision, 2);

    // The leader stops; a survivor leads and the retry is deduplicated.
    nodes[0].shutdown().await.unwrap();
    network.unregister(ids[0]);
    let survivors = [&nodes[1], &nodes[2]];
    let leader = wait_for_leader(&survivors).await;
    let leader = survivors
        .iter()
        .find(|node| node.node_id() == leader)
        .unwrap();
    let response = leader.mutate(command(2, 2)).await.unwrap();
    assert_eq!(response.control_revision, 2, "retry returns the original");
    leader.mutate(command(4, 4)).await.unwrap();

    // The stopped voter restarts from its store and catches up.
    let restarted = start_node(roots[0].path(), ids[0], &network, true).await;
    wait_for_revision(&restarted, 3).await;
    for node in [&restarted, &nodes[1], &nodes[2]] {
        node.shutdown().await.unwrap();
    }
}

/// Clients repeat what is not answered in time: if every copy took a round of the quorum, a slow
/// leader would never get through them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_decided_command_is_answered_without_the_quorum() {
    let network = MemoryNetwork::default();
    let roots = [TempDir::new().unwrap(), TempDir::new().unwrap()];
    let ids = [NodeId::from(21), NodeId::from(22)];
    let mut nodes = Vec::new();
    for index in 0..2 {
        nodes.push(start_node(roots[index].path(), ids[index], &network, index == 0).await);
    }
    wait_for_leader(&[&nodes[0]]).await;
    nodes[0]
        .change_voters(ids.iter().map(|id| (*id, endpoint(*id))).collect())
        .await
        .unwrap();
    let accepted = nodes[0].mutate(command(1, 1)).await.unwrap();
    let refused = nodes[0].mutate(command(2, 1)).await.unwrap_err();
    assert!(matches!(refused, ControlServiceError::Rejected { .. }));

    // Copies that queued behind the first one, too.
    let commit = nodes[0].status().commit;
    let mut copies = tokio::task::JoinSet::new();
    for _ in 0..20 {
        let node = nodes[0].clone();
        copies.spawn(async move { node.mutate(command(3, 3)).await });
    }
    let answers = copies.join_all().await;
    assert!(answers.iter().all(|answer| *answer == answers[0]));
    let entries = nodes[0].status().commit.unwrap().index.0 - commit.unwrap().index.0;
    assert_eq!(entries, 1, "20 copies of one command take one entry");

    network.isolate(ids[1]);
    let watched = Duration::from_millis(500);
    for (sent, answer) in [(command(1, 1), Ok(accepted)), (command(2, 1), Err(refused))] {
        let again = switchy_async::time::timeout(watched, nodes[0].mutate(sent)).await;
        assert_eq!(again.expect("answered at once"), answer);
    }
    // Another request under a decided command's id is not that command.
    let other = switchy_async::time::timeout(watched, nodes[0].mutate(command(1, 9))).await;
    assert!(!matches!(other, Ok(Ok(_))), "{other:?}");
    for node in &nodes {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quorum_loss_rejects_writes_and_keeps_stale_reads() {
    let network = MemoryNetwork::default();
    let roots = [
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    ];
    let ids = [NodeId::from(11), NodeId::from(12), NodeId::from(13)];
    let mut nodes = Vec::new();
    for index in 0..3 {
        nodes.push(start_node(roots[index].path(), ids[index], &network, index == 0).await);
    }
    wait_for_leader(&[&nodes[0]]).await;
    nodes[0]
        .change_voters(ids.iter().map(|id| (*id, endpoint(*id))).collect())
        .await
        .unwrap();
    nodes[0].mutate(command(1, 1)).await.unwrap();
    network.isolate(ids[1]);
    network.isolate(ids[2]);
    // Without a quorum nothing moves, so a mutation and a linearizable read wait
    // (until QUORUM_WAIT) rather than succeed: watched for a while, neither does.
    let watched = Duration::from_millis(500);
    let result = switchy_async::time::timeout(watched, nodes[0].mutate(command(2, 2))).await;
    assert!(
        matches!(
            result,
            Err(_)
                | Ok(Err(ControlServiceError::QuorumUnavailable { .. }
                    | ControlServiceError::NotLeader { .. }))
        ),
        "a minority must not authorize a mutation: {result:?}"
    );
    assert_eq!(nodes[0].read_stale_view().unwrap().revision, 1);
    let read = switchy_async::time::timeout(watched, nodes[0].linearizable_control_state()).await;
    assert!(!matches!(read, Ok(Ok(_))), "a minority confirmed a read");
    network.heal(ids[1]);
    network.heal(ids[2]);
    let leader = wait_for_leader(&[&nodes[0], &nodes[1], &nodes[2]]).await;
    let leader = nodes.iter().find(|node| node.node_id() == leader).unwrap();
    leader.mutate(command(3, 3)).await.unwrap();
    for node in &nodes {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn legacy_store_is_rejected_without_modification() {
    let root = TempDir::new().unwrap();
    let legacy = root
        .path()
        .join("plugins/bmux.cluster/consensus/cluster-test");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("raft.redb"), b"legacy authority").unwrap();
    let network = MemoryNetwork::default();
    let result = ConsensusNode::start(
        root.path(),
        "cluster-test",
        NodeId::from(5),
        Provisioning::Founder {
            endpoint: "memory://5".into(),
        },
        &PreflightAdmission::default(),
        network.transport(NodeId::from(5)),
    )
    .await;
    let Err(ConsensusRuntimeError::Configuration(reason)) = result else {
        panic!("legacy authority must reject startup");
    };
    assert!(
        reason.contains("legacy OpenRaft consensus state"),
        "{reason}"
    );
    assert_eq!(
        std::fs::read(legacy.join("raft.redb")).unwrap(),
        b"legacy authority"
    );
    assert!(
        !owned_store_path(root.path(), "cluster-test").exists(),
        "no other store is initialized instead"
    );
}

#[tokio::test]
async fn unsupported_owned_store_is_rejected_without_modification() {
    let root = TempDir::new().unwrap();
    let path = owned_store_path(root.path(), "cluster-test");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, vec![7; 8192]).unwrap();
    let network = MemoryNetwork::default();
    let result = ConsensusNode::start(
        root.path(),
        "cluster-test",
        NodeId::from(6),
        Provisioning::Founder {
            endpoint: "memory://6".into(),
        },
        &PreflightAdmission::default(),
        network.transport(NodeId::from(6)),
    )
    .await;
    assert!(matches!(result, Err(ConsensusRuntimeError::Storage(_))));
    assert_eq!(std::fs::read(&path).unwrap(), vec![7; 8192]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_has_exactly_one_owner() {
    let root = TempDir::new().unwrap();
    let network = MemoryNetwork::default();
    let node = start_node(root.path(), NodeId::from(7), &network, true).await;
    let second = ConsensusNode::start(
        root.path(),
        "cluster-test",
        NodeId::from(7),
        Provisioning::Joiner,
        &PreflightAdmission::default(),
        network.transport(NodeId::from(7)),
    )
    .await;
    assert!(second.is_err(), "a second owner must not open the store");
    node.shutdown().await.unwrap();
}

#[test]
fn election_jitter_is_seeded_per_instance() {
    let (min, max) = (Duration::from_millis(1_000), Duration::from_millis(60_000));
    let mut first = seeded_jitter();
    let mut second = seeded_jitter();
    let a = (0..8).map(|_| first(min, max)).collect::<Vec<_>>();
    let b = (0..8).map(|_| second(min, max)).collect::<Vec<_>>();
    assert_ne!(a, b, "independent nodes must not share deadlines");
    assert!(a.iter().chain(&b).all(|draw| (min..=max).contains(draw)));
}

/// Three production endpoint nodes whose generated consensus providers are
/// served through the registry-backed [`ConsensusRpcHandle`], as the plugin
/// registers them, over an in-memory endpoint network.
///
/// [`ConsensusRpcHandle`]: crate::consensus_network::ConsensusRpcHandle
pub struct EndpointCluster {
    pub network: Arc<crate::consensus_wire::tests::Network>,
    pub callers: Vec<Arc<crate::consensus_wire::tests::TestCaller>>,
    pub identities: Vec<crate::membership::NodeIdentity>,
    pub registries: Vec<crate::consensus_network::ConsensusNodeRegistry>,
    roots: Vec<PathBuf>,
    pub cluster: String,
    pub nodes: Vec<Option<ConsensusNode>>,
    pub members: Vec<bmux_cluster_plugin_api::cluster_types::ClusterMember>,
    _root: TempDir,
}

impl EndpointCluster {
    /// Every node is enrolled with every member's credential and the
    /// protocol this build negotiates, but only the first founds the store.
    pub fn new(count: usize) -> Self {
        use crate::consensus_network::{ConsensusNodeRegistry, ConsensusRpcHandle};
        use crate::consensus_wire::tests::{Network, TestCaller};
        use bmux_cluster_plugin_api::cluster_types::{
            ClusterConsensusRole, ClusterNegotiatedProtocol, ClusterNodeCapabilities,
        };
        // Staging walks its path without following links (macOS temp is one).
        let root = switchy_fs::standard::temp_dir::tempdir_in(
            std::env::temp_dir().canonicalize().unwrap(),
        )
        .unwrap();
        let network = Arc::new(Network::default());
        let callers = (0..count)
            .map(|index| TestCaller::new(format!("node-{index}"), &network))
            .collect::<Vec<_>>();
        let identities = callers
            .iter()
            .map(|caller| crate::load_or_create_node_identity(caller.as_ref()).unwrap())
            .collect::<Vec<_>>();
        let cluster = crate::membership::ClusterId::generate();
        let offer = crate::membership::current_protocol_offer();
        let members = identities
            .iter()
            .zip(&callers)
            .map(|(identity, caller)| {
                let mut member = crate::membership::issue_membership_credential(
                    &identities[0],
                    cluster,
                    identity.node_id().to_string(),
                    identity.public_key().to_string(),
                    ClusterNodeCapabilities {
                        ingress: true,
                        worker: true,
                        consensus_role: ClusterConsensusRole::Voter,
                    },
                    ClusterNegotiatedProtocol {
                        wire_epoch: offer.wire_epoch,
                        local_plugin_version: offer.plugin_version.clone(),
                        remote_plugin_version: offer.plugin_version.clone(),
                        peer_revision: 1,
                        schema_version: 1,
                        features: offer.features.clone(),
                    },
                    crate::now_unix_ms(),
                )
                .unwrap();
                member.endpoint = Some(caller.endpoint.clone());
                member
            })
            .collect::<Vec<_>>();
        assert!(
            members
                .iter()
                .all(crate::consensus_network::supports_owned_snapshot_install),
            "this build negotiates snapshot catch-up"
        );
        let mut registries = Vec::new();
        let mut roots = Vec::new();
        for (index, (caller, identity)) in callers.iter().zip(&identities).enumerate() {
            caller.storage.lock().unwrap().insert(
                crate::membership::CLUSTER_ID_STORAGE_KEY.into(),
                serde_json::to_vec(
                    &serde_json::json!({"version": 1, "cluster_id": cluster.to_string()}),
                )
                .unwrap(),
            );
            let state: crate::membership::MembershipState =
                serde_json::from_value(serde_json::json!({
                    "version": 1, "cluster_id": cluster.to_string(), "issuer_endpoint": null,
                    "members": members
                        .iter()
                        .map(|member| (member.node_id.clone(), member.clone()))
                        .collect::<BTreeMap<_, _>>(),
                    "enrollment_tokens": {}, "accepted_rotations": {}
                }))
                .unwrap();
            crate::membership::store_membership_state(caller.as_ref(), &state).unwrap();
            // The host answers peer challenges from the enrolled credentials.
            caller.members.update(cluster.to_string(), members.clone());
            let registry = ConsensusNodeRegistry::default();
            let handle = Arc::new(ConsensusRpcHandle::new(
                *identity.node_id(),
                registry.clone(),
            ));
            *caller.service.lock().unwrap() =
                Some(Arc::new(move |registry| handle.register(registry)));
            registries.push(registry);
            roots.push(root.path().join(format!("state-{index}")));
        }
        Self {
            network,
            callers,
            identities,
            registries,
            roots,
            cluster: cluster.to_string(),
            nodes: (0..count).map(|_| None).collect(),
            members,
            _root: root,
        }
    }

    pub fn id(&self, index: usize) -> NodeId {
        *self.identities[index].node_id()
    }

    pub fn node(&self, index: usize) -> &ConsensusNode {
        self.nodes[index].as_ref().unwrap()
    }

    pub async fn start(&mut self, index: usize) {
        let provisioning = if index == 0 {
            Provisioning::Founder {
                endpoint: self.callers[0].endpoint.clone(),
            }
        } else {
            Provisioning::Joiner
        };
        let node = ConsensusNode::start_endpoint_with(
            &self.roots[index],
            &self.cluster,
            &self.identities[index],
            self.callers[index].clone(),
            provisioning,
            &PreflightAdmission::default(),
            // Compact often, so a stopped follower falls behind the log.
            DriverConfig {
                compaction_interval: 4,
            },
        )
        .await
        .unwrap();
        self.registries[index]
            .insert(self.id(index), node.clone())
            .unwrap();
        self.nodes[index] = Some(node);
    }

    pub async fn stop(&mut self, index: usize) {
        let node = self.nodes[index].take().unwrap();
        self.registries[index].remove(self.id(index)).unwrap();
        node.shutdown().await.unwrap();
    }

    /// Runs `write` on whichever running node leads, again when that node lost its leadership
    /// first: on a busy machine heartbeats can miss the election deadline, which is real time.
    /// Only for writes that may be repeated (a command by its id, the same voter set).
    pub async fn on_leader<T, E, F>(
        &self,
        write: impl Fn(ConsensusNode) -> F + Send + Sync,
        lost_leader: impl Fn(&E) -> bool + Send + Sync,
    ) -> T
    where
        T: Send,
        E: std::fmt::Debug + Send,
        F: Future<Output = Result<T, E>> + Send,
    {
        let running: Vec<_> = self.nodes.iter().flatten().collect();
        let mut last = None;
        let written = tokio::time::timeout(HANG_GUARD, async {
            loop {
                let leader = wait_for_leader(&running).await;
                let node = running.iter().find(|node| node.node_id() == leader);
                match write((*node.unwrap()).clone()).await {
                    Ok(answer) => return answer,
                    Err(error) if lost_leader(&error) => last = Some(error),
                    Err(error) => panic!("write failed: {error:?}"),
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        written.unwrap_or_else(|_| panic!("no leader took the write: {last:?}"))
    }

    async fn mutate(&self, id: u128) {
        self.on_leader(
            |node| async move { node.mutate(command(id, id)).await },
            |error| {
                matches!(
                    error,
                    ControlServiceError::NotLeader { .. }
                        | ControlServiceError::QuorumUnavailable { .. }
                )
            },
        )
        .await;
    }

    pub async fn change_voters(&self, voters: BTreeMap<NodeId, String>) {
        self.on_leader(
            |node| {
                let voters = voters.clone();
                async move { node.change_voters(voters).await }
            },
            |error| match error {
                ConsensusWriteError::NotLeader(_)
                | ConsensusWriteError::LeadershipChanged(_)
                | ConsensusWriteError::QuorumUnavailable(_) => true,
                // The next leader first finishes the change the last one began.
                ConsensusWriteError::Membership(reason) => reason.contains("already in progress"),
                ConsensusWriteError::Fatal(_) => false,
            },
        )
        .await;
    }

    fn installs_to(&self, index: usize) -> usize {
        self.network.delivered(
            &self.callers[index].endpoint,
            bmux_cluster_plugin_api::cluster_consensus_snapshot::INTERFACE_ID.as_str(),
            "install",
        )
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn follower_catches_up_through_a_snapshot_over_generated_providers() {
    use std::os::unix::fs::PermissionsExt;
    let mut cluster = EndpointCluster::new(3);
    for index in 0..3 {
        cluster.start(index).await;
    }
    assert_eq!(wait_for_leader(&[cluster.node(0)]).await, cluster.id(0));
    let voters = (0..3)
        .map(|index| (cluster.id(index), cluster.callers[index].endpoint.clone()))
        .collect::<BTreeMap<_, _>>();
    cluster.change_voters(voters).await;
    cluster.mutate(1).await;
    let follower = 2;
    wait_for_revision(cluster.node(follower), 1).await;
    let staging = snapshot_staging_path(&cluster.roots[follower], &cluster.cluster);
    assert_eq!(
        std::fs::metadata(&staging).unwrap().permissions().mode() & 0o777,
        0o700,
        "staging is private beside the owned store"
    );

    cluster.stop(follower).await;
    // Well past the compaction interval: the leader no longer holds the
    // entries the stopped follower needs.
    for id in 2..=16 {
        cluster.mutate(id).await;
    }
    // One revision per command, whichever node led.
    let revision = 16;
    wait_for_revision(cluster.node(0), revision).await;
    let installs = cluster.installs_to(follower);

    cluster.start(follower).await;
    wait_for_revision(cluster.node(follower), revision).await;
    assert!(
        cluster.installs_to(follower) > installs,
        "catch-up must use a snapshot install"
    );
    // Replication continues after the installed boundary.
    cluster.mutate(100).await;
    wait_for_revision(cluster.node(follower), revision + 1).await;
    wait_for_revision(cluster.node(0), revision + 1).await;
    assert_eq!(
        cluster.node(follower).persisted_control_state(),
        cluster.node(0).persisted_control_state()
    );

    for index in 0..3 {
        cluster.stop(index).await;
    }
    // Shutdown discarded every staged object; only the ownership marker stays.
    let leftovers = std::fs::read_dir(&staging)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name != "bmux-staging-v1")
        .collect::<Vec<_>>();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// A voter that asked to leave was taken out of the voters, and the leader stopped before it
/// published that. Out of the voters it reads no membership epoch, and asks again without one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_voter_taken_out_before_its_record_was_published_can_finish_leaving() {
    use bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAction::Remove;
    let mut cluster = EndpointCluster::new(3);
    for index in 0..3 {
        cluster.start(index).await;
    }
    let voters = |count: usize| {
        (0..count)
            .map(|index| (cluster.id(index), cluster.callers[index].endpoint.clone()))
            .collect::<BTreeMap<_, _>>()
    };
    cluster.change_voters(voters(3)).await;
    let members = crate::membership::list_members(cluster.callers[0].as_ref())
        .unwrap()
        .members;
    let leader_id = cluster.id(0).to_string();
    cluster
        .on_leader(
            |node| crate::consensus_membership::publish_members(node, &leader_id, members.clone()),
            |error: &String| error.contains("NotLeader") || error.contains("QuorumUnavailable"),
        )
        .await;

    let leaver = cluster.id(2).to_string();
    let asks = |action, target: &str| {
        crate::consensus_membership::authorize_voter_change(
            &cluster.cluster,
            action,
            target,
            &cluster.identities[2],
            "unknown",
            &members,
            &crate::consensus_membership::removal_plan(&members, target, &leaver).unwrap(),
        )
        .unwrap()
    };
    let leave = asks(Remove, &leaver);
    let transition = |authorization: ConsensusVoterChangeAuthorization| {
        let proposed = crate::consensus_membership::removal_plan(
            &members,
            &authorization.target_node_id,
            &authorization.actor_node_id,
        )
        .unwrap();
        cluster.on_leader(
            move |node| {
                let (authorization, proposed) = (authorization.clone(), proposed.clone());
                async move {
                    match node.apply_voter_transition(&authorization, proposed).await {
                        // What it refuses is an answer too.
                        Err(VoterTransitionError::Failed(reason)) => Ok(Err(reason)),
                        Err(VoterTransitionError::LeadershipChanged(reason))
                            if reason.contains("stale epoch") =>
                        {
                            Ok(Err(reason))
                        }
                        other => other.map(|_| Ok(())),
                    }
                }
            },
            |_| true,
        )
    };
    let state_of = |id: &str| {
        cluster
            .node(0)
            .read_stale_view()
            .unwrap()
            .members
            .into_iter()
            .find(|member| member.node_id == id)
            .unwrap()
            .state
    };

    // While it is a voter, it proves that it knows the membership it changes. It is told that it
    // may ask again, as the voters may have changed since it read them.
    let refused = transition(leave.clone()).await.unwrap_err();
    assert!(refused.contains("stale epoch"), "{refused}");

    cluster.change_voters(voters(2)).await;
    // It speaks for itself only.
    let other = cluster.id(1).to_string();
    let refused = transition(asks(Remove, &other)).await.unwrap_err();
    assert!(
        refused.contains("not a current committed voter"),
        "{refused}"
    );
    assert_eq!(state_of(&leaver), ClusterMemberState::Active);

    transition(leave).await.unwrap();
    let mut revisions = cluster.node(0).revision_watch();
    while state_of(&leaver) != ClusterMemberState::Left {
        revisions.changed().await.unwrap();
    }
    assert_eq!(state_of(&other), ClusterMemberState::Active);

    for index in 0..3 {
        cluster.stop(index).await;
    }
}

/// Once a machine is a voter it may lead, and a voter that refuses it hears of nothing any more.
/// So the others know it before it is one, and still refuse whom nobody vouched for. Joining
/// again finishes a join that was interrupted in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_voter_knows_a_machine_before_it_is_a_voter() {
    use bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAction::Add;
    let mut cluster = EndpointCluster::new(3);
    for index in 0..2 {
        cluster.start(index).await;
    }
    let voters = (0..2)
        .map(|index| (cluster.id(index), cluster.callers[index].endpoint.clone()))
        .collect::<BTreeMap<_, _>>();
    cluster.change_voters(voters).await;
    let founder = cluster.id(0).to_string();
    let publish = |node| {
        let members = cluster.members[..2].to_vec();
        crate::consensus_membership::publish_members(node, &founder, members)
    };
    cluster
        .on_leader(publish, |error: &String| {
            error.contains("NotLeader") || error.contains("QuorumUnavailable")
        })
        .await;

    let joiner = cluster.id(2);
    let joins = |node: ConsensusNode| {
        let view = node.read_stale_view().unwrap();
        let mut proposed = view.members.clone();
        if !proposed.contains(&cluster.members[2]) {
            proposed.push(cluster.members[2].clone());
        }
        let authorization = crate::consensus_membership::authorize_voter_change(
            &cluster.cluster,
            Add,
            &joiner.to_string(),
            &cluster.identities[0],
            &membership_epoch(&node.applied_membership().unwrap()).unwrap(),
            &view.members,
            &proposed,
        )
        .unwrap();
        async move { node.apply_voter_transition(&authorization, proposed).await }
    };
    let again = |error: &VoterTransitionError| !matches!(error, VoterTransitionError::Failed(_));
    // As a voter's host answers a peer that asks it for a challenge.
    let knows = |index: usize, peer: &str| {
        crate::membership::peer_authentication_members(
            cluster.callers[index].as_ref(),
            cluster.node(index).read_stale_view().unwrap().members,
            &cluster.id(index).to_string(),
            peer,
        )
        .is_ok()
    };
    assert!(!knows(0, &joiner.to_string()) && !knows(1, &joiner.to_string()));

    // It does not run yet, so it cannot become a voter.
    let introduced = async {
        for index in 0..2 {
            let mut revisions = cluster.node(index).revision_watch();
            while !knows(index, &joiner.to_string()) {
                revisions.changed().await.unwrap();
            }
        }
    };
    tokio::time::timeout(HANG_GUARD, async {
        tokio::select! {
            _ = cluster.on_leader(joins, again) => panic!("it is a voter without running"),
            () = introduced => {}
        }
    })
    .await
    .expect("the voters know it");
    let stranger = EndpointCluster::new(1).id(0).to_string();
    for index in 0..2 {
        assert!(!cluster.node(index).committed_voter_ids().contains(&joiner));
        assert!(!knows(index, &stranger));
    }

    cluster.start(2).await;
    let joins = |node: ConsensusNode| {
        let view = node.read_stale_view().unwrap();
        let authorization = crate::consensus_membership::authorize_voter_change(
            &cluster.cluster,
            Add,
            &joiner.to_string(),
            &cluster.identities[0],
            &membership_epoch(&node.applied_membership().unwrap()).unwrap(),
            &view.members,
            &view.members,
        )
        .unwrap();
        async move {
            node.apply_voter_transition(&authorization, view.members)
                .await?;
            Ok::<_, VoterTransitionError>(node.committed_voter_ids())
        }
    };
    let voters = cluster
        .on_leader(joins, |error| {
            // What a leader that is behind signs for is stale.
            !matches!(error, VoterTransitionError::Failed(reason)
                if !reason.contains("already in progress"))
        })
        .await;
    assert_eq!(voters, (0..3).map(|index| cluster.id(index)).collect());

    for index in 0..3 {
        cluster.stop(index).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_node_runs_no_more_though_another_of_its_id_does() {
    let mut cluster = EndpointCluster::new(1);
    cluster.start(0).await;
    let first = cluster.node(0).clone();
    assert!(cluster.registries[0].runs(&first));
    cluster.stop(0).await;
    assert!(!cluster.registries[0].runs(&first));
    cluster.start(0).await;
    assert!(!cluster.registries[0].runs(&first));
    assert!(cluster.registries[0].runs(cluster.node(0)));
    cluster.stop(0).await;
}

/// With no workflow to look at it waits, and still sees that its node stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idle_reconciler_ends_with_its_node() {
    let mut cluster = EndpointCluster::new(1);
    cluster.start(0).await;
    let reconciler = bmux_plugin_sdk::rt::spawn(crate::worker_reconciler::run(
        cluster.callers[0].clone(),
        cluster.identities[0].clone(),
        cluster.node(0).clone(),
        cluster.registries[0].clone(),
    ));
    bmux_plugin_sdk::rt::time::sleep(Duration::from_millis(600)).await;
    assert!(!reconciler.is_finished());
    cluster.stop(0).await;
    bmux_plugin_sdk::rt::time::timeout(Duration::from_secs(30), reconciler)
        .await
        .expect("it ends")
        .unwrap();
}

/// A server takes requests before its node runs: they wait for the node, rather
/// than hear that this machine has none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_waits_for_the_node_that_is_starting() {
    let mut cluster = EndpointCluster::new(1);
    let (registry, id) = (cluster.registries[0].clone(), cluster.id(0));
    assert_eq!(registry.started(id, HANG_GUARD).await, Ok(false));

    let start = registry.starting();
    let error = registry
        .started(id, Duration::from_millis(20))
        .await
        .unwrap_err();
    assert!(error.contains("still starting"), "{error}");

    let request = tokio::spawn({
        let registry = registry.clone();
        async move { registry.started(id, HANG_GUARD).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!request.is_finished());
    // Answered as soon as the node is there, not once the start has ended.
    cluster.start(0).await;
    assert_eq!(request.await.unwrap(), Ok(true));
    start.ended(&Ok(()));
    cluster.stop(0).await;
    assert_eq!(registry.started(id, HANG_GUARD).await, Ok(false));
}

/// A start that ends without a node ends the wait for it, and one that failed
/// says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_hears_why_the_node_did_not_start() {
    let cluster = EndpointCluster::new(1);
    let (registry, id) = (cluster.registries[0].clone(), cluster.id(0));
    let failed: Result<(), _> = Err("its disk is full".to_string());
    for (ended, answer) in [
        (Ok(()), Ok(false)),
        (
            failed,
            Err("this machine's cluster node did not start: its disk is full".to_string()),
        ),
    ] {
        let start = registry.starting();
        let request = tokio::spawn({
            let registry = registry.clone();
            async move { registry.started(id, HANG_GUARD).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!request.is_finished());
        start.ended(&ended);
        assert_eq!(request.await.unwrap(), answer);
    }
}

/// Tells each call it gets, and answers none.
struct SilentTransport(switchy_async::sync::mpsc::UnboundedSender<Message>);

impl Transport for SilentTransport {
    fn call(&self, _: NodeId, message: Message) -> Reply {
        let _ = self.0.send(message);
        Box::pin(std::future::pending())
    }

    fn send_snapshot(
        &self,
        _: NodeId,
        _: crate::consensus_model::Term,
        _: u64,
        _: SnapshotObject,
        _: crate::consensus_driver::Moved,
    ) -> Reply {
        Box::pin(std::future::pending())
    }
}

/// The engine asks for a vote once in a term: a call that hangs must not cost the election.
#[switchy_async::test]
async fn a_vote_is_asked_for_beside_a_call_that_hangs() {
    let (told, mut calls) = switchy_async::sync::mpsc::unbounded_channel();
    let transport = PeerBoundedTransport::new(Arc::new(SilentTransport(told)));
    let peer = NodeId::from(7);
    let append = |seq| Message::Append {
        term: crate::consensus_model::Term(1),
        seq,
        previous: None,
        entries: Vec::new(),
        leader_commit: None,
    };
    let vote = |term| Message::Vote {
        term: crate::consensus_model::Term(term),
        last_log: None,
    };
    let _hangs = transport.call(peer, append(1));
    assert_eq!(calls.recv().await, Some(append(1)));
    assert_eq!(transport.call(peer, append(2)).await, None);

    let asked = switchy_async::task::spawn(transport.call(peer, vote(2)));
    assert_eq!(calls.recv().await, Some(vote(2)));
    // While that one is unanswered the next waits, and only the newest is still worth asking.
    let old = switchy_async::task::spawn(transport.call(peer, vote(3)));
    let _new = switchy_async::task::spawn(transport.call(peer, vote(4)));
    asked.abort();
    assert_eq!(calls.recv().await, Some(vote(4)));
    assert_eq!(old.await.unwrap(), None);
}

/// A leader that removes itself may never hear that the next one finished it: it must say that its
/// term ended, for the leave to be asked for again, instead of waiting out [`QUORUM_WAIT`].
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_voter_change_ends_with_the_term_though_nothing_more_is_applied() {
    let network = MemoryNetwork::default();
    let roots = [TempDir::new().unwrap(), TempDir::new().unwrap()];
    let ids = [NodeId::from(31), NodeId::from(32)];
    let mut nodes = Vec::new();
    for index in 0..2 {
        nodes.push(start_node(roots[index].path(), ids[index], &network, index == 0).await);
    }
    assert_eq!(wait_for_leader(&[&nodes[0]]).await, ids[0]);
    nodes[0]
        .change_voters(ids.iter().map(|id| (*id, endpoint(*id))).collect())
        .await
        .unwrap();
    let led = wait_for_leader(&[&nodes[0], &nodes[1]]).await;
    let leader = nodes.iter().find(|node| node.node_id() == led).unwrap();
    let other = if led == ids[0] { ids[1] } else { ids[0] };
    let term = leader.current_term();
    network.isolate(led);

    let without_itself = Membership::new(
        vec![std::iter::once(other).collect()],
        std::iter::once((other, endpoint(other))).collect(),
    )
    .unwrap();
    let ended = leader.membership_step(without_itself, term).await;
    assert!(
        matches!(ended, Err(ConsensusWriteError::LeadershipChanged(_))),
        "{ended:?}"
    );
}

/// A voter change that cannot finish ends with the node. It would keep the store open otherwise, and
/// no new node could take over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_voter_change_ends_when_its_node_stops() {
    let mut cluster = EndpointCluster::new(2);
    for index in 0..2 {
        cluster.start(index).await;
    }
    let voters = (0..2)
        .map(|index| (cluster.id(index), cluster.callers[index].endpoint.clone()))
        .collect::<BTreeMap<_, _>>();
    cluster.change_voters(voters).await;
    let first = wait_for_leader(&[cluster.node(0), cluster.node(1)]).await;
    let leader = usize::from(first != cluster.id(0));
    // Without the other voter nothing commits any more.
    cluster.stop(1 - leader).await;
    let node = cluster.node(leader).clone();
    let id = cluster.id(leader);
    let alone = Membership::new(
        vec![vec![id]],
        vec![(id, cluster.callers[leader].endpoint.clone())],
    )
    .unwrap();

    // Accepted, so that only the wait for its commit is left.
    let term = node.current_term();
    let driver = node.driver().unwrap();
    let proposed = driver.change_membership(alone.clone()).await.unwrap();
    drop(driver);
    let mut progress = Progress::new(&node);
    let changed = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            node.membership_applied(&alone, proposed, term, &mut progress),
            async { node.driver().unwrap().end().await }
        )
        .0
    })
    .await
    .expect("the change ends with its node");
    // Not that it failed: the other voter may still commit it.
    assert!(
        matches!(&changed, Err(ConsensusWriteError::Fatal(why)) if why.contains("unknown")),
        "{changed:?}"
    );
    cluster.stop(leader).await;
}

/// A call that outlives the first wait does not keep the store for good: once it ends, asking again
/// releases it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_is_released_once_its_last_call_ends() {
    let mut cluster = EndpointCluster::new(1);
    cluster.start(0).await;
    wait_for_leader(&[cluster.node(0)]).await;
    let node = cluster.nodes[0].take().unwrap();
    cluster.registries[0].remove(cluster.id(0)).unwrap();

    let call = node.driver().unwrap();
    for _ in 0..2 {
        let released = node.shutdown_within(Duration::from_millis(50)).await;
        assert!(released.is_err(), "a call is still under way");
    }
    drop(call);
    node.shutdown().await.unwrap();
    // The store is free: a new node opens it.
    cluster.start(0).await;
    cluster.stop(0).await;
}
