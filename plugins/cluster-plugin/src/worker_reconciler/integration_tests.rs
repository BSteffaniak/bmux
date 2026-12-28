use super::*;
use crate::consensus_runtime::Provisioning;
use crate::consensus_runtime::tests::{MemoryNetwork, start_node_as, wait_for_leader};
use crate::membership::{ClusterId, NodeId};
use crate::worker_runtime::{WorkerLeaseVerifier, WorkerPaneRuntime, WorkerServiceHandle};
use bmux_cluster_plugin_api::cluster_types::{
    ClusterConsensusRole, ClusterNodeCapabilities, ExecutionId, LogicalPaneId, LogicalTabId,
    LogicalTabRecord, PaneRestartPolicy, PlacementIntent, WorkspaceId,
};
use bmux_cluster_plugin_api::cluster_worker_command::ClusterWorkerCommandService as _;
use bmux_cluster_plugin_api::cluster_worker_state::ClusterWorkerStateService as _;
use std::collections::VecDeque;
use switchy_fs::standard::temp_dir::TempDir;
use switchy_thread::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct RecordingRuntime {
    /// Every execution started, once per start.
    launches: Arc<Mutex<Vec<switchy_uuid::Uuid>>>,
    /// Answers to the next launches; those after them succeed.
    answers: Arc<Mutex<VecDeque<WorkerServiceError>>>,
}

// A fake answers at once; the trait is async by signature.
#[allow(clippy::unused_async_trait_impl)]
impl WorkerPaneRuntime for RecordingRuntime {
    async fn launch(
        &self,
        authority: &WorkerAuthority,
        _spec: &WorkerLaunchSpec,
    ) -> Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError> {
        let answer = self.answers.lock().unwrap().pop_front();
        if let Some(error) = answer {
            return Err(error);
        }
        self.launches
            .lock()
            .unwrap()
            .push(authority.execution_id.value);
        Ok((authority.execution_id.value, authority.pane_id.value))
    }

    async fn adopt(
        &self,
        _authority: &WorkerAuthority,
        _spec: &bmux_cluster_plugin_api::cluster_types::WorkerAdoptionSpec,
    ) -> Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError> {
        unreachable!()
    }

    async fn input(
        &self,
        _: switchy_uuid::Uuid,
        _: switchy_uuid::Uuid,
        _: &[u8],
    ) -> Result<(), WorkerServiceError> {
        Ok(())
    }

    async fn observe(
        &self,
        _client_id: switchy_uuid::Uuid,
        _targets: &[(switchy_uuid::Uuid, switchy_uuid::Uuid)],
        _max_history_lines: u32,
    ) -> Result<(), WorkerServiceError> {
        Ok(())
    }

    async fn resize(
        &self,
        _: switchy_uuid::Uuid,
        _: switchy_uuid::Uuid,
        _: u16,
        _: u16,
    ) -> Result<(), WorkerServiceError> {
        Ok(())
    }
    async fn signal(
        &self,
        _: switchy_uuid::Uuid,
        _: switchy_uuid::Uuid,
        _: bmux_cluster_plugin_api::cluster_types::WorkerSignal,
    ) -> Result<(), WorkerServiceError> {
        Ok(())
    }
    async fn close(
        &self,
        _: switchy_uuid::Uuid,
        _: switchy_uuid::Uuid,
    ) -> Result<(), WorkerServiceError> {
        Ok(())
    }
    async fn restart(
        &self,
        _: switchy_uuid::Uuid,
        _: switchy_uuid::Uuid,
        _: &WorkerLaunchSpec,
    ) -> Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError> {
        unreachable!()
    }
    async fn contains(&self, _: switchy_uuid::Uuid, _: switchy_uuid::Uuid) -> bool {
        true
    }
}

struct IdentityVerifier(BTreeMap<String, NodeIdentity>);

// A fake answers at once; the trait is async by signature.

#[allow(clippy::unused_async_trait_impl)]
impl WorkerLeaseVerifier for IdentityVerifier {
    fn check_signature(
        &self,
        authority: &WorkerAuthority,
        payload: &[u8],
    ) -> Result<(), WorkerServiceError> {
        self.0
            .get(&authority.issuer_node_id)
            .ok_or_else(|| "unknown test lease issuer".to_string())
            .and_then(|issuer| issuer.verify(payload, &authority.lease_signature))
            .map_err(|reason| WorkerServiceError::InvalidRequest { reason })
    }

    async fn confirm(&self, _: &WorkerAuthority) -> Result<u64, WorkerServiceError> {
        Ok(0)
    }

    fn recheck(&self, _: &WorkerAuthority, revision: u64) -> Result<u64, WorkerServiceError> {
        Ok(revision)
    }
}

struct UnusedRuntimeOps;
// A fake answers at once; the trait is async by signature.
#[allow(clippy::unused_async_trait_impl)]
impl crate::ClusterRuntimeOps for UnusedRuntimeOps {
    async fn saved_hosts(&self) -> Result<std::collections::BTreeSet<String>, String> {
        unreachable!()
    }
    async fn probe_member(&self, _: crate::HealthProbe, _: &str) -> Result<(), String> {
        unreachable!()
    }
    fn storage_get(
        &self,
        _: &bmux_plugin_sdk::StorageGetRequest,
    ) -> Result<bmux_plugin_sdk::StorageGetResponse, String> {
        unreachable!()
    }
    fn storage_set(&self, _: &bmux_plugin_sdk::StorageSetRequest) -> Result<(), String> {
        unreachable!()
    }
}

const fn capabilities(worker: bool) -> ClusterNodeCapabilities {
    ClusterNodeCapabilities {
        consensus_role: ClusterConsensusRole::Voter,
        worker,
        ingress: true,
    }
}

fn command(id: u128, request: ControlCommandRequest) -> ControlCommand {
    ControlCommand {
        schema_version: 1,
        principal_id: "principal:test".to_string(),
        command_id: CommandId {
            value: switchy_uuid::Uuid::from_u128(id),
        },
        issued_at_unix_ms: crate::now_unix_ms(),
        request,
    }
}

const CLUSTER: &str = "cluster:00000000-0000-0000-0000-000000000001";
const HANG_GUARD: Duration = Duration::from_secs(120);

/// Short delays, and fewer attempts at once than the tests have launches.
const POLICY: Policy = Policy {
    backoff: Duration::from_millis(20),
    max_backoff: Duration::from_millis(100),
    max_attempts: 4,
    max_attempts_per_worker: 2,
    suspicion: Duration::from_millis(300),
    max_refusals: 3,
    query_timeout: Duration::from_millis(100),
    launch_timeout: Duration::from_secs(5),
};

type TestService = WorkerServiceHandle<RecordingRuntime, IdentityVerifier, UnusedRuntimeOps>;

/// The workers by endpoint. A call to one that is not here gets no answer.
#[derive(Clone, Default)]
struct Workers {
    online: Arc<Mutex<BTreeMap<String, Arc<TestService>>>>,
    /// Unanswered calls under way, and the most there were at once.
    unanswered: Arc<Mutex<(usize, usize)>>,
    /// Announces a launch and loses its response, when set.
    lose_responses: Arc<Mutex<Option<Arc<switchy_async::sync::Notify>>>>,
}

impl Workers {
    async fn reach(
        &self,
        endpoint: &str,
        timeout: Duration,
    ) -> Result<Arc<TestService>, WorkerCallError> {
        let online = self.online.lock().unwrap().get(endpoint).cloned();
        if let Some(service) = online {
            return Ok(service);
        }
        {
            let mut unanswered = self.unanswered.lock().unwrap();
            unanswered.0 += 1;
            unanswered.1 = unanswered.1.max(unanswered.0);
        }
        tokio::time::sleep(timeout).await;
        self.unanswered.lock().unwrap().0 -= 1;
        Err(WorkerCallError::Unreachable("no answer".to_string()))
    }
}

impl WorkerWorkflowClient for Workers {
    fn get<'a>(
        &'a self,
        endpoint: &'a str,
        execution_id: ExecutionId,
        timeout: Duration,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<WorkerQueryResult, WorkerCallError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.reach(endpoint, timeout)
                .await?
                .get(execution_id)
                .await
                .map_err(WorkerCallError::Answered)
        })
    }

    fn launch<'a>(
        &'a self,
        endpoint: &'a str,
        command_id: CommandId,
        authority: WorkerAuthority,
        spec: WorkerLaunchSpec,
        timeout: Duration,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<WorkerLaunchResult, WorkerCallError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let result = self
                .reach(endpoint, timeout)
                .await?
                .launch(command_id, authority, spec)
                .await;
            let lost = self.lose_responses.lock().unwrap().clone();
            if let Some(launched) = lost {
                launched.notify_one();
                std::future::pending::<()>().await;
            }
            result.map_err(WorkerCallError::Answered)
        })
    }
}

/// A cluster of three voters, one workspace, and workers that are not voters.
struct Cluster {
    network: MemoryNetwork,
    nodes: Vec<ConsensusNode>,
    identities: BTreeMap<NodeId, NodeIdentity>,
    workers: Workers,
    next_id: u128,
    _roots: [TempDir; 3],
}

const WORKSPACE: WorkspaceId = WorkspaceId {
    value: switchy_uuid::Uuid::from_u128(10),
};
const TAB: LogicalTabId = LogicalTabId {
    value: switchy_uuid::Uuid::from_u128(20),
};

impl Cluster {
    async fn start() -> Self {
        let network = MemoryNetwork::default();
        let roots = [
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        ];
        let identities: Vec<_> = [71, 72, 73].map(NodeIdentity::new_for_test).into();
        let ids: Vec<_> = [71, 72, 73].map(NodeId::from).into();
        let endpoint = |id: &NodeId| format!("memory://{id}");
        let mut nodes = Vec::new();
        for (index, root) in roots.iter().enumerate() {
            let provisioning = if index == 0 {
                Provisioning::Founder {
                    endpoint: endpoint(&ids[0]),
                }
            } else {
                Provisioning::Joiner
            };
            nodes.push(
                start_node_as(root.path(), CLUSTER, ids[index], &network, provisioning).await,
            );
        }
        // The founding membership is durable; await leader readiness before
        // submitting a leader-only membership change.
        assert_eq!(wait_for_leader(&[&nodes[0]]).await, ids[0]);
        nodes[0]
            .change_voters(ids.iter().map(|id| (*id, endpoint(id))).collect())
            .await
            .unwrap();
        let mut cluster = Self {
            network,
            nodes,
            identities: ids.into_iter().zip(identities).collect(),
            workers: Workers::default(),
            next_id: 1_000,
            _roots: roots,
        };
        cluster
            .mutate(ControlCommandRequest::CreateWorkspace {
                workspace_id: WORKSPACE,
                name: None,
            })
            .await;
        let revision = cluster.workspace_revision().await;
        cluster
            .mutate(ControlCommandRequest::PutTab {
                tab: LogicalTabRecord {
                    tab_id: TAB,
                    workspace_id: WORKSPACE,
                    name: None,
                    layout_schema_version: 1,
                    layout: Vec::new(),
                    revision: 0,
                },
                expected_workspace_revision: revision,
            })
            .await;
        cluster
    }

    async fn leader(&self) -> ConsensusNode {
        let id = wait_for_leader(&self.nodes.iter().collect::<Vec<_>>()).await;
        self.nodes
            .iter()
            .find(|node| node.node_id() == id)
            .unwrap()
            .clone()
    }

    async fn view(&self) -> ControlStateView {
        self.leader().await.read_linearizable_view().await.unwrap()
    }

    async fn workspace_revision(&self) -> u64 {
        self.view().await.workspaces[0].revision
    }

    async fn mutate(&mut self, request: ControlCommandRequest) {
        self.next_id += 1;
        self.leader()
            .await
            .mutate(command(self.next_id, request))
            .await
            .unwrap();
    }

    async fn stop_leader(&mut self) {
        let leader = self.leader().await;
        self.nodes.retain(|node| node.node_id() != leader.node_id());
        self.network.unregister(leader.node_id());
        leader.shutdown().await.unwrap();
    }

    async fn stop(self) {
        for node in self.nodes {
            node.shutdown().await.unwrap();
        }
    }

    /// What the leader runs: a reconciler that knows nothing yet.
    async fn reconciler(&self) -> Reconciler<Workers> {
        let identity = self.identities[&self.leader().await.node_id()].clone();
        Reconciler::new(self.workers.clone(), identity, POLICY)
    }

    /// Commits a worker reached at `endpoint`; it is offline until `bring_up`.
    async fn add_worker(&mut self, seed: u64, endpoint: &str) -> ClusterMember {
        let member = crate::membership::issue_test_member(
            &self.identities[&NodeId::from(71)],
            CLUSTER.parse::<ClusterId>().unwrap(),
            &NodeIdentity::new_for_test(seed),
            endpoint,
            capabilities(true),
            crate::now_unix_ms(),
        );
        self.mutate(ControlCommandRequest::UpsertMember {
            member: member.clone(),
        })
        .await;
        member
    }

    fn bring_up(&self, member: &ClusterMember, runtime: RecordingRuntime) {
        let verifier = IdentityVerifier(
            self.identities
                .values()
                .map(|identity| (identity.node_id().to_string(), identity.clone()))
                .collect(),
        );
        let service = WorkerServiceHandle::new(crate::worker_runtime::WorkerRegistry::new(
            member.node_id.clone(),
            runtime,
            verifier,
        ));
        self.workers
            .online
            .lock()
            .unwrap()
            .insert(member.endpoint.clone().unwrap(), Arc::new(service));
    }

    /// Commits pane `id` with a pending launch on `member`.
    async fn add_launch(&mut self, id: u128, member: &ClusterMember) -> LogicalPaneId {
        let pane_id = LogicalPaneId {
            value: switchy_uuid::Uuid::from_u128(id),
        };
        let expected_workspace_revision = self.workspace_revision().await;
        self.mutate(ControlCommandRequest::PutPane {
            pane: LogicalPaneRecord {
                pane_id: pane_id.clone(),
                workspace_id: WORKSPACE,
                tab_id: TAB,
                name: None,
                restart_policy: PaneRestartPolicy::Manual,
                placement: PlacementIntent {
                    explicit_node_id: Some(member.node_id.clone()),
                    required_labels: Vec::new(),
                    preferred_labels: Vec::new(),
                },
                availability: PaneAvailability::Pending,
                availability_reason: None,
                execution: None,
                revision: 0,
            },
            expected_workspace_revision,
        })
        .await;
        self.assign(&pane_id, 1, member).await;
        pane_id
    }

    async fn assign(&mut self, pane_id: &LogicalPaneId, generation: u64, member: &ClusterMember) {
        let expected_revision = pane(&self.view().await, pane_id).revision;
        self.mutate(ControlCommandRequest::AssignExecution {
            pane_id: pane_id.clone(),
            expected_revision,
            expected_generation: generation - 1,
            assignment: ExecutionAssignment {
                node_id: member.node_id.clone(),
                generation,
                execution_id: execution_id(pane_id, generation),
            },
            launch_spec: Some(WorkerLaunchSpec {
                program: Some("sh".to_string()),
                args: Vec::new(),
                cwd: None,
                env: Vec::new(),
                cols: 80,
                rows: 24,
            }),
        })
        .await;
    }

    /// Runs `reconciler` on the leader until the committed state satisfies
    /// `done`.
    async fn reconcile_until(
        &self,
        reconciler: &mut Reconciler<Workers>,
        done: impl Fn(&ControlStateView) -> bool + Sync,
    ) -> ControlStateView {
        tokio::time::timeout(HANG_GUARD, async {
            let leader = self.leader().await;
            loop {
                reconciler.pass(&leader).await.unwrap();
                let view = leader.read_linearizable_view().await.unwrap();
                if done(&view) {
                    return view;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the launches should settle")
    }
}

fn execution_id(pane_id: &LogicalPaneId, generation: u64) -> ExecutionId {
    ExecutionId {
        value: switchy_uuid::Uuid::from_u128(
            pane_id.value.as_u128() + (u128::from(generation) << 64),
        ),
    }
}

fn pane<'a>(view: &'a ControlStateView, pane_id: &LogicalPaneId) -> &'a LogicalPaneRecord {
    view.panes
        .iter()
        .find(|pane| pane.pane_id == *pane_id)
        .unwrap()
}

fn all(view: &ControlStateView, panes: &[LogicalPaneId], availability: PaneAvailability) -> bool {
    panes
        .iter()
        .all(|pane_id| pane(view, pane_id).availability == availability)
}

/// Asserts that exactly the first executions of `panes` were started, once each.
fn assert_started_once(runtime: &RecordingRuntime, panes: &[LogicalPaneId]) {
    let mut started = runtime.launches.lock().unwrap().clone();
    started.sort();
    let mut expected: Vec<_> = panes
        .iter()
        .map(|pane_id| execution_id(pane_id, 1).value)
        .collect();
    expected.sort();
    assert_eq!(started, expected);
}

/// Launches on a worker that does not answer neither delay those on another
/// one nor are given up: their panes say why they wait, and start once the
/// worker is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dead_worker_delays_only_its_own_launches() {
    let mut cluster = Cluster::start().await;
    let dead = cluster.add_worker(98, "dead").await;
    let healthy = cluster.add_worker(99, "healthy").await;
    let runtime = RecordingRuntime::default();
    cluster.bring_up(&healthy, runtime.clone());
    // More on the dead worker than are attempted at once.
    let (mut waiting, mut running) = (Vec::new(), Vec::new());
    for id in 0..6 {
        waiting.push(cluster.add_launch(100 + id, &dead).await);
    }
    for id in 0..3 {
        running.push(cluster.add_launch(200 + id, &healthy).await);
    }

    let mut reconciler = cluster.reconciler().await;
    cluster
        .reconcile_until(&mut reconciler, |view| {
            all(view, &running, PaneAvailability::Ready)
        })
        .await;
    let view = cluster
        .reconcile_until(&mut reconciler, |view| {
            all(view, &waiting, PaneAvailability::Unavailable)
        })
        .await;
    let reason = pane(&view, &waiting[0]).availability_reason.clone();
    assert!(
        reason
            .as_deref()
            .is_some_and(|reason| reason.contains("dead cannot be reached")),
        "{reason:?}"
    );
    assert_eq!(view.pending_workflows.len(), waiting.len());
    assert!(cluster.workers.unanswered.lock().unwrap().1 <= POLICY.max_attempts_per_worker);

    // A pane asked for now starts as well.
    running.push(cluster.add_launch(203, &healthy).await);
    cluster
        .reconcile_until(&mut reconciler, |view| {
            all(view, &running, PaneAvailability::Ready)
        })
        .await;
    assert_started_once(&runtime, &running);

    let returned = RecordingRuntime::default();
    cluster.bring_up(&dead, returned.clone());
    let view = cluster
        .reconcile_until(&mut reconciler, |view| view.pending_workflows.is_empty())
        .await;
    assert!(all(&view, &waiting, PaneAvailability::Ready));
    assert_eq!(pane(&view, &waiting[0]).availability_reason, None);
    assert_started_once(&returned, &waiting);
    drop(reconciler);
    cluster.stop().await;
}

/// The leader stops after a worker started an execution and before it learned
/// so, while another worker is out of reach: the next leader finds the one and
/// goes on waiting for the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_next_leader_recovers_launches_without_starting_one_twice() {
    let mut cluster = Cluster::start().await;
    let dead = cluster.add_worker(98, "dead").await;
    let healthy = cluster.add_worker(99, "healthy").await;
    let runtime = RecordingRuntime::default();
    cluster.bring_up(&healthy, runtime.clone());
    let waiting = [cluster.add_launch(100, &dead).await];
    let running = [cluster.add_launch(200, &healthy).await];

    let launched = Arc::new(switchy_async::sync::Notify::new());
    *cluster.workers.lose_responses.lock().unwrap() = Some(launched.clone());
    let mut reconciler = cluster.reconciler().await;
    cluster
        .reconcile_until(&mut reconciler, |view| {
            all(view, &waiting, PaneAvailability::Unavailable)
        })
        .await;
    tokio::time::timeout(HANG_GUARD, launched.notified())
        .await
        .unwrap();
    assert_eq!(cluster.view().await.pending_workflows.len(), 2);
    drop(reconciler);
    *cluster.workers.lose_responses.lock().unwrap() = None;
    cluster.stop_leader().await;

    let mut reconciler = cluster.reconciler().await;
    let view = cluster
        .reconcile_until(&mut reconciler, |view| {
            all(view, &running, PaneAvailability::Ready) && view.pending_workflows.len() == 1
        })
        .await;
    assert!(all(&view, &waiting, PaneAvailability::Unavailable));
    assert_started_once(&runtime, &running);

    let returned = RecordingRuntime::default();
    cluster.bring_up(&dead, returned.clone());
    cluster
        .reconcile_until(&mut reconciler, |view| view.pending_workflows.is_empty())
        .await;
    assert_started_once(&returned, &waiting);
    drop(reconciler);
    cluster.stop().await;
}

/// A revoked member cannot become active again: its launch fails with the
/// reason, even while it can still be reached, and others go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_launch_on_a_revoked_member_fails_with_the_reason() {
    let mut cluster = Cluster::start().await;
    let revoked = cluster.add_worker(98, "gone").await;
    let healthy = cluster.add_worker(99, "healthy").await;
    let (unused, runtime) = (RecordingRuntime::default(), RecordingRuntime::default());
    cluster.bring_up(&revoked, unused.clone());
    cluster.bring_up(&healthy, runtime.clone());
    let failed = [
        cluster.add_launch(100, &revoked).await,
        cluster.add_launch(101, &revoked).await,
    ];
    let running = [cluster.add_launch(200, &healthy).await];
    cluster
        .mutate(ControlCommandRequest::SetMemberState {
            node_id: revoked.node_id.clone(),
            expected_credential_serial: revoked.credential_serial.clone(),
            state: ClusterMemberState::Revoked,
        })
        .await;

    let mut reconciler = cluster.reconciler().await;
    let view = cluster
        .reconcile_until(&mut reconciler, |view| view.pending_workflows.is_empty())
        .await;
    assert!(all(&view, &failed, PaneAvailability::Failed));
    let reason = pane(&view, &failed[0]).availability_reason.clone();
    assert!(
        reason
            .as_deref()
            .is_some_and(|reason| reason.contains("gone was revoked")),
        "{reason:?}"
    );
    assert!(all(&view, &running, PaneAvailability::Ready));
    assert_started_once(&unused, &[]);
    assert_started_once(&runtime, &running);
    drop(reconciler);
    cluster.stop().await;
}

/// What a worker answers to a launch it can never run.
fn unusable() -> WorkerServiceError {
    WorkerServiceError::InvalidRequest {
        reason: "no dimensions".to_string(),
    }
}

/// What a worker from before this release answers while it cannot confirm the
/// leader, and while its pane runtime does not answer.
fn earlier_release_answers() -> [WorkerServiceError; 2] {
    [
        WorkerServiceError::InvalidRequest {
            reason: "lease signature is invalid: authoritative worker lease membership read failed: QuorumUnavailable".to_string(),
        },
        WorkerServiceError::LocalRuntime {
            reason: "pane-runtime ensure execution pane dispatch failed: no provider".to_string(),
        },
    ]
}

/// In a rolling upgrade, a worker of the earlier release answers a passing
/// trouble like a refusal: its launch waits, visibly, and starts once.
/// Refusals count only in a row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_launch_waits_out_the_troubles_of_a_worker_of_an_earlier_release() {
    let mut cluster = Cluster::start().await;
    let earlier = cluster.add_worker(98, "earlier").await;
    let current = cluster.add_worker(99, "current").await;
    let (old, new) = (RecordingRuntime::default(), RecordingRuntime::default());
    cluster.bring_up(&earlier, old.clone());
    cluster.bring_up(&current, new.clone());
    let [lease, dispatch] = earlier_release_answers();
    // More than any wait below uses up.
    old.answers
        .lock()
        .unwrap()
        .extend(vec![lease.clone(); 100_000]);
    let waiting = [cluster.add_launch(100, &earlier).await];
    let running = [cluster.add_launch(200, &current).await];

    let mut reconciler = cluster.reconciler().await;
    let view = cluster
        .reconcile_until(&mut reconciler, |view| {
            all(view, &waiting, PaneAvailability::Unavailable)
                && all(view, &running, PaneAvailability::Ready)
        })
        .await;
    assert_eq!(view.pending_workflows.len(), 1);
    let reason = pane(&view, &waiting[0]).availability_reason.clone();
    assert!(
        reason
            .as_deref()
            .is_some_and(|reason| reason.contains(
                "earlier answers but cannot start the pane yet: lease signature is invalid: authoritative"
            )),
        "{reason:?}"
    );

    let more = POLICY.max_refusals as usize + 1;
    let fewer = POLICY.max_refusals as usize - 1;
    let mut answers = vec![unusable(); fewer];
    answers.extend(vec![dispatch; more]);
    answers.extend(vec![unusable(); fewer]);
    answers.extend(vec![lease; more]);
    *old.answers.lock().unwrap() = answers.into();
    let view = cluster
        .reconcile_until(&mut reconciler, |view| view.pending_workflows.is_empty())
        .await;
    assert!(all(&view, &waiting, PaneAvailability::Ready));
    assert_eq!(pane(&view, &waiting[0]).availability_reason, None);
    assert!(old.answers.lock().unwrap().is_empty());
    assert_started_once(&old, &waiting);
    assert_started_once(&new, &running);
    drop(reconciler);
    cluster.stop().await;
}

/// A worker that keeps refusing a launch for good ends it; the user sees why.
/// A pane already committed as failed is not started by the next leader.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_launch_fails_and_a_failed_one_is_not_started() {
    let mut cluster = Cluster::start().await;
    let refusing = cluster.add_worker(98, "refusing").await;
    let healthy = cluster.add_worker(99, "healthy").await;
    let refusal = RecordingRuntime::default();
    let answers = POLICY.max_refusals as usize + 5;
    refusal
        .answers
        .lock()
        .unwrap()
        .extend(vec![unusable(); answers]);
    let runtime = RecordingRuntime::default();
    cluster.bring_up(&refusing, refusal.clone());
    cluster.bring_up(&healthy, runtime.clone());
    let refused = cluster.add_launch(100, &refusing).await;
    let failed = cluster.add_launch(200, &healthy).await;
    // The previous leader stopped before it completed this workflow.
    let record = pane(&cluster.view().await, &failed).clone();
    cluster
        .mutate(ControlCommandRequest::SetPaneAvailability {
            pane_id: failed.clone(),
            expected_revision: record.revision,
            assignment: record.execution.unwrap(),
            availability: PaneAvailability::Failed,
            reason: Some("earlier".to_string()),
        })
        .await;

    let mut reconciler = cluster.reconciler().await;
    let view = cluster
        .reconcile_until(&mut reconciler, |view| view.pending_workflows.is_empty())
        .await;
    let record = pane(&view, &refused);
    assert_eq!(record.availability, PaneAvailability::Failed);
    assert!(
        record
            .availability_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("no dimensions")),
        "{record:?}"
    );
    assert_eq!(refusal.answers.lock().unwrap().len(), 5);
    assert_started_once(&refusal, &[]);
    let record = pane(&view, &failed);
    assert_eq!(record.availability, PaneAvailability::Failed);
    assert_eq!(record.availability_reason.as_deref(), Some("earlier"));
    assert_started_once(&runtime, &[]);
    drop(reconciler);
    cluster.stop().await;
}

/// Launches of a pane that was removed, or given to another worker, are
/// completed without asking their worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn obsolete_launches_are_completed() {
    let mut cluster = Cluster::start().await;
    let dead = cluster.add_worker(98, "dead").await;
    let healthy = cluster.add_worker(99, "healthy").await;
    let runtime = RecordingRuntime::default();
    cluster.bring_up(&healthy, runtime.clone());
    let removed = cluster.add_launch(100, &dead).await;
    let moved = cluster.add_launch(101, &dead).await;
    cluster.assign(&moved, 2, &healthy).await;
    let expected_revision = pane(&cluster.view().await, &removed).revision;
    cluster
        .mutate(ControlCommandRequest::RemovePane {
            pane_id: removed,
            expected_revision,
            expected_generation: Some(1),
        })
        .await;

    let mut reconciler = cluster.reconciler().await;
    let view = cluster
        .reconcile_until(&mut reconciler, |view| view.pending_workflows.is_empty())
        .await;
    assert_eq!(view.panes.len(), 1);
    assert_eq!(pane(&view, &moved).availability, PaneAvailability::Ready);
    assert_eq!(
        *runtime.launches.lock().unwrap(),
        [execution_id(&moved, 2).value]
    );
    assert_eq!(cluster.workers.unanswered.lock().unwrap().1, 0);
    drop(reconciler);
    cluster.stop().await;
}
