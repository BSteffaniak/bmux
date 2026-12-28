//! Members typing into one pane through production ingresses, leader and worker over the
//! endpoint network.

use super::*;
use crate::attach_state::AttachStateServiceHandle;
use crate::consensus_runtime::tests::{EndpointCluster, wait_for_leader, wait_for_revision};
use crate::consensus_wire::tests::{Latency, TestCaller};
use crate::worker_runtime::{
    NodeSignatureLeaseVerifier, WorkerPaneRuntime, WorkerRegistry, WorkerServiceHandle,
};
use bmux_cluster_plugin_api::cluster_attach_command::ClusterAttachCommandService;
use bmux_cluster_plugin_api::cluster_types::{
    AttachResizeRequest, CommandId, ControlCommand, ControlCommandRequest, ControlCommandResult,
    ExecutionAssignment, LogicalPaneId, LogicalPaneRecord, LogicalTabId, LogicalTabRecord,
    PaneAvailability, PaneRestartPolicy, PlacementIntent, RaftRpcRequest, WorkerAdoptionSpec,
    WorkerLaunchSpec, WorkerLeaseGrant, WorkerMutationAck, WorkerSignal,
};
use bmux_plugin_sdk::rt::time::sleep;
use std::future::Future;
use std::pin::Pin;
use switchy_thread::sync::atomic::{AtomicU64, Ordering};

const WORKSPACE: u128 = 10;
const TAB: u128 = 20;
const PANE: u128 = 30;
const CONSENSUS_INTERFACES: [&str; 2] = ["cluster-consensus-rpc/v1", "cluster-consensus-rpc/v2"];

const fn id(value: u128) -> switchy_uuid::Uuid {
    switchy_uuid::Uuid::from_u128(value)
}

/// What a worker's pane received.
#[derive(Default)]
struct Pane {
    written: Mutex<Vec<u8>>,
    written_at: Mutex<Option<Instant>>,
    sizes: Mutex<Vec<(u16, u16)>>,
}

impl Pane {
    fn text(&self) -> String {
        String::from_utf8(self.written.lock().unwrap().clone()).unwrap()
    }
}

struct PaneRuntime(Arc<Pane>);

// A fake answers at once; the trait is async by signature.
#[allow(clippy::unused_async_trait_impl)]
impl WorkerPaneRuntime for PaneRuntime {
    async fn launch(
        &self,
        authority: &WorkerAuthority,
        _: &WorkerLaunchSpec,
    ) -> Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError> {
        Ok((authority.execution_id.value, authority.pane_id.value))
    }
    async fn adopt(
        &self,
        _: &WorkerAuthority,
        _: &WorkerAdoptionSpec,
    ) -> Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError> {
        unreachable!()
    }
    async fn input(
        &self,
        _: switchy_uuid::Uuid,
        _: switchy_uuid::Uuid,
        data: &[u8],
    ) -> Result<(), WorkerServiceError> {
        self.0.written.lock().unwrap().extend_from_slice(data);
        *self.0.written_at.lock().unwrap() = Some(Instant::now());
        Ok(())
    }
    async fn observe(
        &self,
        _: switchy_uuid::Uuid,
        _: &[(switchy_uuid::Uuid, switchy_uuid::Uuid)],
        _: u32,
    ) -> Result<(), WorkerServiceError> {
        Ok(())
    }
    async fn resize(
        &self,
        _: switchy_uuid::Uuid,
        _: switchy_uuid::Uuid,
        cols: u16,
        rows: u16,
    ) -> Result<(), WorkerServiceError> {
        self.0.sizes.lock().unwrap().push((cols, rows));
        Ok(())
    }
    async fn signal(
        &self,
        _: switchy_uuid::Uuid,
        _: switchy_uuid::Uuid,
        _: WorkerSignal,
    ) -> Result<(), WorkerServiceError> {
        unreachable!()
    }
    async fn close(
        &self,
        _: switchy_uuid::Uuid,
        _: switchy_uuid::Uuid,
    ) -> Result<(), WorkerServiceError> {
        unreachable!()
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

/// The production handlers of a node's peer services.
struct Peers {
    caller: Arc<TestCaller>,
    nodes: crate::consensus_network::ConsensusNodeRegistry,
}

type Served<'a, T> = Pin<Box<dyn Future<Output = Result<T, ControlServiceError>> + Send + 'a>>;

fn denied<T>(
    served: Result<Result<T, ControlServiceError>, bmux_plugin_sdk::ServiceResponse>,
) -> Result<T, ControlServiceError> {
    served.unwrap_or_else(|response| {
        Err(ControlServiceError::RuntimeUnavailable {
            reason: format!("{:?}", response.error),
        })
    })
}

impl bmux_cluster_plugin_api::cluster_peer_read::ClusterPeerReadService for Peers {
    fn read_linearizable(&self, request: RaftRpcRequest) -> Served<'_, ControlStateView> {
        Box::pin(async move {
            denied(
                crate::native_consensus_service::peer_read(
                    self.caller.as_ref(),
                    &self.nodes,
                    request,
                )
                .await,
            )
        })
    }
}

impl bmux_cluster_plugin_api::cluster_peer_lease::ClusterPeerLeaseService for Peers {
    fn issue(&self, request: RaftRpcRequest) -> Served<'_, WorkerLeaseGrant> {
        Box::pin(async move {
            denied(
                crate::native_consensus_service::peer_lease(
                    self.caller.as_ref(),
                    &self.nodes,
                    request,
                )
                .await,
            )
        })
    }
}

type Ingress = AttachStateServiceHandle<TestCaller>;

/// A cluster with one pane running on `worker`; `leader` led when it was set up.
struct Typing {
    cluster: EndpointCluster,
    leader: usize,
    worker: usize,
    pane: Arc<Pane>,
    execution: ExecutionId,
    generation: u64,
    commands: AtomicU64,
}

impl Typing {
    async fn new(count: usize) -> Self {
        let mut cluster = EndpointCluster::new(count);
        let panes: Vec<_> = (0..count).map(|_| Arc::new(Pane::default())).collect();
        for (index, pane) in panes.iter().enumerate() {
            serve_worker(&cluster, index, pane.clone());
            cluster.start(index).await;
        }
        assert_eq!(wait_for_leader(&[cluster.node(0)]).await, cluster.id(0));
        cluster
            .change_voters(
                (0..count)
                    .map(|index| (cluster.id(index), cluster.callers[index].endpoint.clone()))
                    .collect(),
            )
            .await;
        let leader = leader_of(&cluster).await;
        let worker = (leader + 1) % count;
        let mut typing = Self {
            pane: panes[worker].clone(),
            cluster,
            leader,
            worker,
            execution: ExecutionId { value: id(40) },
            generation: 1,
            commands: AtomicU64::new(1),
        };
        for member in typing.cluster.members.clone() {
            typing
                .commit(ControlCommandRequest::UpsertMember { member })
                .await;
        }
        let workspace_id = WorkspaceId {
            value: id(WORKSPACE),
        };
        let tab_id = LogicalTabId { value: id(TAB) };
        typing
            .commit(ControlCommandRequest::CreateWorkspace {
                workspace_id: workspace_id.clone(),
                name: None,
            })
            .await;
        typing
            .commit(ControlCommandRequest::PutTab {
                tab: LogicalTabRecord {
                    tab_id: tab_id.clone(),
                    workspace_id: workspace_id.clone(),
                    name: None,
                    layout_schema_version: 1,
                    layout: Vec::new(),
                    revision: 0,
                },
                expected_workspace_revision: typing.workspace_revision().await,
            })
            .await;
        typing
            .commit(ControlCommandRequest::PutPane {
                pane: LogicalPaneRecord {
                    pane_id: LogicalPaneId { value: id(PANE) },
                    workspace_id,
                    tab_id,
                    name: None,
                    restart_policy: PaneRestartPolicy::Manual,
                    placement: PlacementIntent {
                        explicit_node_id: None,
                        required_labels: Vec::new(),
                        preferred_labels: Vec::new(),
                    },
                    availability: PaneAvailability::Pending,
                    availability_reason: None,
                    execution: None,
                    revision: 0,
                },
                expected_workspace_revision: typing.workspace_revision().await,
            })
            .await;
        typing.assign(1).await;
        typing
    }

    async fn view(&self) -> ControlStateView {
        let leader = leader_of(&self.cluster).await;
        self.cluster
            .node(leader)
            .read_linearizable_view()
            .await
            .unwrap()
    }

    async fn workspace_revision(&self) -> u64 {
        self.view().await.workspaces[0].revision
    }

    fn command_id(&self) -> CommandId {
        CommandId {
            value: id(1_000 + u128::from(self.commands.fetch_add(1, Ordering::Relaxed))),
        }
    }

    async fn commit(&self, request: ControlCommandRequest) {
        let command = ControlCommand {
            schema_version: crate::control_state::CONTROL_SCHEMA_VERSION,
            principal_id: "principal:test".to_string(),
            command_id: self.command_id(),
            issued_at_unix_ms: crate::now_unix_ms(),
            request,
        };
        self.cluster
            .on_leader(
                |node| {
                    let command = command.clone();
                    async move {
                        let response = node.mutate(command).await?;
                        assert!(
                            !matches!(response.result, ControlCommandResult::Rejected { .. }),
                            "{response:?}"
                        );
                        Ok(())
                    }
                },
                |error: &ControlServiceError| {
                    matches!(
                        error,
                        ControlServiceError::NotLeader { .. }
                            | ControlServiceError::QuorumUnavailable { .. }
                    )
                },
            )
            .await;
    }

    /// Assigns the pane its execution of `generation` and has the leader's reconciler launch it.
    async fn assign(&mut self, generation: u64) {
        self.execution = ExecutionId {
            value: id(40 + u128::from(generation)),
        };
        self.generation = generation;
        self.commit(ControlCommandRequest::AssignExecution {
            pane_id: LogicalPaneId { value: id(PANE) },
            expected_revision: self.view().await.panes[0].revision,
            expected_generation: generation - 1,
            assignment: ExecutionAssignment {
                node_id: self.cluster.id(self.worker).to_string(),
                generation,
                execution_id: self.execution.clone(),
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
        // Every node reconciles; only the one that leads launches.
        let reconcilers: Vec<_> = (0..self.cluster.callers.len())
            .filter_map(|index| {
                let node = self.cluster.nodes[index].clone()?;
                Some(bmux_plugin_sdk::rt::spawn(crate::worker_reconciler::run(
                    self.cluster.callers[index].clone(),
                    self.cluster.identities[index].clone(),
                    node,
                    self.cluster.registries[index].clone(),
                )))
            })
            .collect();
        loop {
            let view = self.view().await;
            if view.panes[0].availability == PaneAvailability::Ready
                && view.pending_workflows.is_empty()
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        for reconciler in reconcilers {
            reconciler.abort();
        }
    }

    /// A process of node `index` that serves attaching clients.
    fn ingress(&self, index: usize) -> Ingress {
        let caller = self.cluster.callers[index].clone();
        let node_id = self.cluster.id(index);
        let control = Arc::new(ControlServiceHandle::new(
            caller.clone(),
            node_id,
            self.cluster.registries[index].clone(),
        ));
        AttachStateServiceHandle::new(caller, node_id, control)
    }

    /// The leases of an ingress of node `index`, without the ingress.
    fn keeper(&self, index: usize) -> Arc<LeaseKeeper<TestCaller>> {
        let caller = self.cluster.callers[index].clone();
        let node_id = self.cluster.id(index);
        let control = Arc::new(ControlServiceHandle::new(
            caller.clone(),
            node_id,
            self.cluster.registries[index].clone(),
        ));
        Arc::new(LeaseKeeper::new(caller, node_id, control))
    }

    fn key(&self) -> LeaseKey {
        LeaseKey {
            workspace_id: id(WORKSPACE),
            execution_id: self.execution.value,
            generation: self.generation,
            principal_id: "principal:test".to_string(),
        }
    }

    async fn send(
        &self,
        ingress: &Ingress,
        command_id: &CommandId,
        text: &str,
    ) -> Result<WorkerMutationAck, WorkerServiceError> {
        ClusterAttachCommandService::input(
            ingress,
            WorkspaceId {
                value: id(WORKSPACE),
            },
            command_id.clone(),
            self.execution.clone(),
            self.generation,
            "principal:test".to_string(),
            text.as_bytes().to_vec(),
        )
        .await
    }

    /// Types as the attach client does: a transient failure is retried with the same command.
    async fn type_text(&self, ingress: &Ingress, text: &str) {
        let command_id = self.command_id();
        for delay_ms in [100, 200, 400, 800, 1_600, 3_200] {
            match self.send(ingress, &command_id, text).await {
                Ok(_) => return,
                Err(
                    WorkerServiceError::Unavailable { .. }
                    | WorkerServiceError::StaleTerm { .. }
                    | WorkerServiceError::LeaseExpired,
                ) => {
                    sleep(Duration::from_millis(delay_ms)).await;
                }
                Err(error) => panic!("{text:?} was refused: {error:?}"),
            }
        }
        panic!("{text:?} was not delivered");
    }

    async fn resize(&self, ingress: &Ingress, cols: u16, rows: u16) {
        ClusterAttachCommandService::resize(
            ingress,
            AttachResizeRequest {
                workspace_id: WorkspaceId {
                    value: id(WORKSPACE),
                },
                command_id: self.command_id(),
                execution_id: self.execution.clone(),
                generation: self.generation,
                principal_id: "principal:test".to_string(),
                cols,
                rows,
            },
        )
        .await
        .unwrap();
    }

    /// How many calls that confirm something with a quorum any node was asked for.
    fn consensus_reads(&self) -> usize {
        self.cluster
            .callers
            .iter()
            .map(|caller| {
                let delivered = |interface, operation| {
                    self.cluster
                        .network
                        .delivered(&caller.endpoint, interface, operation)
                };
                delivered("cluster-peer-read/v1", "read_linearizable")
                    + delivered("cluster-peer-lease/v1", "issue")
            })
            .sum()
    }

    /// Stops (or lets through) what a quorum is formed with; everything else is still reachable.
    fn block_consensus(&self, blocked: bool) {
        let mut refused = self.cluster.network.refused.lock().unwrap();
        for interface in CONSENSUS_INTERFACES {
            if blocked {
                refused.insert(interface);
            } else {
                refused.remove(interface);
            }
        }
    }

    fn set_round_trip(&self, round_trip: Duration) {
        *self.cluster.network.latency.lock().unwrap() = Some(Latency {
            round_trip,
            lost_every: usize::MAX,
            retransmit: Duration::ZERO,
        });
    }

    async fn stop(mut self) {
        for index in 0..self.cluster.nodes.len() {
            if self.cluster.nodes[index].is_some() {
                self.cluster.stop(index).await;
            }
        }
    }
}

async fn leader_of(cluster: &EndpointCluster) -> usize {
    let running: Vec<_> = cluster.nodes.iter().flatten().collect();
    let leader = wait_for_leader(&running).await;
    (0..cluster.nodes.len())
        .find(|index| cluster.id(*index) == leader)
        .unwrap()
}

/// Has node `index` serve its worker and peer services beside its consensus ones.
fn serve_worker(cluster: &EndpointCluster, index: usize, pane: Arc<Pane>) {
    let caller = cluster.callers[index].clone();
    let nodes = cluster.registries[index].clone();
    let worker: Arc<WorkerServiceHandle<_, _, TestCaller>> =
        Arc::new(WorkerServiceHandle::new(WorkerRegistry::new(
            cluster.id(index).to_string(),
            PaneRuntime(pane),
            NodeSignatureLeaseVerifier::new(caller.clone(), cluster.id(index), nodes.clone()),
        )));
    let peers = Arc::new(Peers {
        caller: caller.clone(),
        nodes,
    });
    let consensus = caller.service.lock().unwrap().take().unwrap();
    *caller.service.lock().unwrap() = Some(Arc::new(move |registry| {
        use bmux_cluster_plugin_api::{
            cluster_peer_lease, cluster_peer_read, cluster_worker_command, cluster_worker_state,
        };
        consensus(registry)?;
        cluster_worker_command::register_provider(registry, worker.clone()).map_err(Box::new)?;
        cluster_worker_state::register_provider(registry, worker.clone()).map_err(Box::new)?;
        cluster_peer_read::register_provider(registry, peers.clone()).map_err(Box::new)?;
        cluster_peer_lease::register_provider(registry, peers.clone()).map_err(Box::new)
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn members_type_and_resize_in_turn() {
    let typing = Typing::new(3).await;
    let ingresses: Vec<_> = (0..3).map(|index| typing.ingress(index)).collect();
    let (mut text, mut sizes) = (String::new(), Vec::new());
    for turn in 0..30_u16 {
        let ingress = &ingresses[usize::from(turn) % 3];
        let typed = format!("{turn};");
        typing.resize(ingress, 80 + turn, 24).await;
        typing.type_text(ingress, &typed).await;
        text.push_str(&typed);
        sizes.push((80 + turn, 24));
    }
    assert_eq!(typing.pane.text(), text);
    assert_eq!(*typing.pane.sizes.lock().unwrap(), sizes);
    typing.stop().await;
}

/// Between two renewals keys cost no quorum-confirmed read, whoever is asked for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steady_typing_asks_consensus_only_to_renew_the_lease() {
    let typing = Typing::new(3).await;
    let ingress = typing.ingress((typing.worker + 1) % 3);
    typing.type_text(&ingress, ".").await;
    let before = typing.consensus_reads();
    let started = Instant::now();
    let mut keys = 1;
    while started.elapsed() < Duration::from_secs(4) {
        typing.type_text(&ingress, ".").await;
        keys += 1;
        sleep(Duration::from_millis(5)).await;
    }
    let reads = typing.consensus_reads() - before;
    // A renewal is one issue and the worker's one check of it, and there are two or three;
    // a leader lost on a busy machine costs a few more.
    assert!(reads >= 2, "the lease was renewed");
    assert!(reads <= 12, "{reads} consensus reads for {keys} keys");
    assert!(keys > 50, "{keys} keys");
    assert_eq!(typing.pane.text(), ".".repeat(keys));
    typing.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ingress_that_restarted_in_the_term_types_on_at_once() {
    let mut typing = Typing::new(3).await;
    let restarted = (typing.worker + 1) % 3;
    let other = typing.ingress(typing.leader);
    let ingress = typing.ingress(restarted);
    for text in ["a", "b", "c"] {
        typing.type_text(&ingress, text).await;
    }
    typing.type_text(&other, "d").await;
    let term = typing.cluster.node(typing.leader).current_term();
    drop(ingress);
    typing.cluster.stop(restarted).await;
    typing.cluster.start(restarted).await;
    let revision = typing.cluster.node(typing.leader).control_revision();
    wait_for_revision(typing.cluster.node(restarted), revision).await;

    let ingress = typing.ingress(restarted);
    typing.resize(&ingress, 100, 30).await;
    typing.type_text(&ingress, "e").await;
    // The restart fenced no one else off.
    typing.type_text(&other, "f").await;
    assert_eq!(
        typing.cluster.node(typing.leader).current_term(),
        term,
        "the term did not change"
    );
    assert_eq!(typing.pane.text(), "abcdef");
    typing.stop().await;
}

/// The lease bridges a short loss of quorum without a key waiting; past the lease, input is
/// refused within ADR-0008's second, and never written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_goes_on_through_a_short_loss_of_quorum_and_stops_after_the_lease() {
    let typing = Typing::new(3).await;
    let ingress = typing.ingress((typing.worker + 1) % 3);
    typing.type_text(&ingress, "a").await;
    let mut text = "a".to_string();

    typing.block_consensus(true);
    for _ in 0..10 {
        sleep(Duration::from_millis(200)).await;
        let sent = Instant::now();
        typing
            .send(&ingress, &typing.command_id(), "b")
            .await
            .unwrap();
        assert!(sent.elapsed() < Duration::from_secs(1), "a key waited");
        text.push('b');
    }
    typing.block_consensus(false);
    leader_of(&typing.cluster).await;
    typing.type_text(&ingress, "c").await;
    text.push('c');

    typing.block_consensus(true);
    let lost = Instant::now();
    let refused = loop {
        match typing.send(&ingress, &typing.command_id(), "d").await {
            Ok(_) => text.push('d'),
            Err(error) => break error,
        }
        assert!(lost.elapsed() < Duration::from_secs(8), "never refused");
        sleep(Duration::from_millis(100)).await;
    };
    assert!(
        matches!(refused, WorkerServiceError::Unavailable { .. }),
        "{refused:?}"
    );
    assert!(
        lost.elapsed() < Duration::from_millis(6_500),
        "reported late"
    );
    assert_eq!(typing.pane.text(), text);

    typing.block_consensus(false);
    leader_of(&typing.cluster).await;
    typing.type_text(&ingress, "e").await;
    text.push('e');
    assert_eq!(typing.pane.text(), text);
    typing.stop().await;
}

/// The leader's machine goes away while nobody holds a lease: a key waits for the next leader,
/// and is not refused because the one that is gone does not answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_waits_for_the_successor_of_a_leader_that_is_gone() {
    let typing = Typing::new(3).await;
    let ingress = typing.ingress((typing.leader + 2) % 3);
    let gone = typing.cluster.callers[typing.leader].endpoint.clone();
    typing.cluster.network.down.lock().unwrap().insert(gone);
    let sent = Instant::now();
    let command_id = typing.command_id();
    let first = typing.send(&ingress, &command_id, "a").await;
    // On a busy machine the election can take longer than a key waits.
    let waited = sent.elapsed() + RENEW_RETRY * 2 >= ACQUIRE_WAIT;
    assert!(
        first.is_ok() || waited,
        "refused after {:?}: {first:?}",
        sent.elapsed()
    );
    if first.is_err() {
        typing.type_text(&ingress, "a").await;
    }
    assert!(typing.pane.text().starts_with('a'));
    typing.stop().await;
}

/// Without a quorum the worker refuses what comes under a lease it has not accepted within that
/// lease's five seconds, and under a replaced one at once. What is typed meanwhile is sent again
/// and arrives once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_quorum_a_worker_holds_no_key_longer_than_a_lease() {
    let typing = Typing::new(3).await;
    let index = (typing.worker + 1) % 3;
    let ingress = typing.ingress(index);
    typing.type_text(&ingress, "a").await;
    let replaced = typing.keeper(index).lease(&typing.key()).await.unwrap();
    // As for a lifecycle command: leases issued from now on rank higher.
    let leader = leader_of(&typing.cluster).await;
    let _ = typing
        .cluster
        .node(leader)
        .next_lifecycle_lease(&typing.execution);
    typing.type_text(&typing.ingress(leader), "b").await;
    // Accepted by no worker yet.
    let unknown = ControlServiceHandle::new(
        typing.cluster.callers[index].clone(),
        typing.cluster.id(index),
        typing.cluster.registries[index].clone(),
    )
    .issue_worker_lease(WorkerLeaseRequest {
        workspace_id: WorkspaceId {
            value: id(WORKSPACE),
        },
        execution_id: typing.execution.clone(),
        generation: typing.generation,
        principal_id: "principal:test".to_string(),
    })
    .await
    .unwrap()
    .authority;
    let send_under = |authority: WorkerAuthority| async {
        let mut remote = EndpointDispatchClient::new(
            typing.cluster.callers[index].as_ref(),
            replaced.endpoint.clone(),
        );
        let sent = Instant::now();
        let refused = bmux_cluster_plugin_api::cluster_worker_command::client::input(
            &mut remote,
            typing.command_id(),
            authority,
            b"x".to_vec(),
        )
        .await
        .unwrap()
        .unwrap_err();
        (refused, sent.elapsed())
    };

    typing.block_consensus(true);
    let (refused, took) = send_under(replaced.authority.clone()).await;
    assert!(
        matches!(refused, WorkerServiceError::StaleTerm { .. }),
        "{refused:?}"
    );
    assert!(took < Duration::from_secs(2), "refused after {took:?}");
    let (refused, took) = send_under(unknown).await;
    assert!(
        matches!(refused, WorkerServiceError::Unavailable { .. }),
        "{refused:?}"
    );
    assert!(
        took < Duration::from_millis(6_500),
        "refused after {took:?}: {refused:?}"
    );

    tokio::join!(typing.type_text(&ingress, "c"), async {
        sleep(Duration::from_secs(1)).await;
        typing.block_consensus(false);
    });
    assert_eq!(typing.pane.text(), "abc");
    typing.stop().await;
}

/// Acquiring a lease takes longer than input waits, unless the ingress or the worker leads
/// after the outage.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn typing_resumes_after_a_lapsed_lease_over_slow_links() {
    resumes_after_a_lapsed_lease(Duration::from_millis(100)).await;
}

/// Here it does whoever leads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn typing_resumes_after_a_lapsed_lease_over_very_slow_links() {
    resumes_after_a_lapsed_lease(Duration::from_millis(200)).await;
}

/// The acquisition outlives the refused key, and a retry finds the lease.
async fn resumes_after_a_lapsed_lease(round_trip: Duration) {
    let typing = Typing::new(3).await;
    let ingress = typing.ingress((typing.worker + 1) % 3);
    typing.set_round_trip(round_trip);
    typing.type_text(&ingress, "a").await;

    typing.block_consensus(true);
    let lost = Instant::now();
    let mut text = "a".to_string();
    while typing
        .send(&ingress, &typing.command_id(), "b")
        .await
        .is_ok()
    {
        text.push('b');
        assert!(lost.elapsed() < Duration::from_secs(8), "never refused");
        sleep(Duration::from_millis(100)).await;
    }
    typing.block_consensus(false);
    leader_of(&typing.cluster).await;

    let healed = Instant::now();
    typing.type_text(&ingress, "c").await;
    text.push('c');
    assert!(
        healed.elapsed() < Duration::from_secs(10),
        "{:?}",
        healed.elapsed()
    );
    // Attaching again resizes first, without a retry of its own.
    typing.resize(&ingress, 100, 30).await;
    assert_eq!(typing.pane.text(), text);
    typing.stop().await;
}

/// The renewal begins as early as the links need, so no key waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steady_typing_over_slow_links_never_waits_for_a_renewal() {
    let round_trip = Duration::from_millis(215);
    let typing = Typing::new(3).await;
    let ingress = typing.ingress((typing.worker + 1) % 3);
    typing.set_round_trip(round_trip);
    typing.type_text(&ingress, "a").await;
    let started = Instant::now();
    let mut slowest = Duration::ZERO;
    let mut keys = 1;
    while started.elapsed() < Duration::from_secs(12) {
        let sent = Instant::now();
        typing
            .send(&ingress, &typing.command_id(), "a")
            .await
            .unwrap();
        slowest = slowest.max(sent.elapsed());
        keys += 1;
    }
    assert!(slowest < round_trip * 2, "a key took {slowest:?}");
    assert_eq!(typing.pane.text(), "a".repeat(keys));
    typing.stop().await;
}

/// A revoked member can type no more, not even with the lease it still holds once another
/// member has typed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoking_a_member_ends_its_lease() {
    let typing = Typing::new(4).await;
    let revoked = (typing.worker + 1) % 4;
    let other = typing.ingress((typing.worker + 2) % 4);
    let ingress = typing.ingress(revoked);
    let keeper = typing.keeper(revoked);
    typing.type_text(&ingress, "a").await;
    typing.type_text(&other, "b").await;
    let kept = keeper.lease(&typing.key()).await.unwrap();
    let use_kept = || async {
        let mut remote = EndpointDispatchClient::new(
            typing.cluster.callers[revoked].as_ref(),
            kept.endpoint.clone(),
        );
        bmux_cluster_plugin_api::cluster_worker_command::client::input(
            &mut remote,
            typing.command_id(),
            kept.authority.clone(),
            b"x".to_vec(),
        )
        .await
        .unwrap()
    };

    let node_id = typing.cluster.id(revoked).to_string();
    let expected_credential_serial = typing
        .cluster
        .members
        .iter()
        .find(|member| member.node_id == node_id)
        .unwrap()
        .credential_serial
        .clone();
    typing
        .commit(ControlCommandRequest::SetMemberState {
            node_id,
            expected_credential_serial,
            state: ClusterMemberState::Revoked,
        })
        .await;

    // Another ingress' new lease outranks what the revoked one still holds. The members stop
    // answering the revoked one, which may not hear that it is.
    typing.type_text(&typing.ingress(typing.leader), "c").await;
    let fenced = use_kept().await;
    assert!(
        matches!(
            fenced,
            Err(WorkerServiceError::StaleTerm { .. }
                | WorkerServiceError::LeaseExpired
                | WorkerServiceError::AuthorityMismatch)
        ),
        "{fenced:?}"
    );
    let refused = typing.send(&ingress, &typing.command_id(), "x").await;
    assert!(refused.is_err(), "{refused:?}");
    typing.type_text(&other, "d").await;
    assert_eq!(typing.pane.text(), "abcd");
    typing.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_generation_ends_the_leases_of_the_last() {
    let mut typing = Typing::new(3).await;
    let ingress = typing.ingress((typing.worker + 1) % 3);
    let keeper = typing.keeper((typing.worker + 1) % 3);
    typing.type_text(&ingress, "a").await;
    let kept = keeper.lease(&typing.key()).await.unwrap();
    let (old_execution, old_generation) = (typing.execution.clone(), typing.generation);
    typing.assign(2).await;
    let revision = typing.view().await.revision;
    wait_for_revision(typing.cluster.node(typing.worker), revision).await;

    let mut remote = EndpointDispatchClient::new(
        typing.cluster.callers[typing.leader].as_ref(),
        kept.endpoint.clone(),
    );
    let fenced = bmux_cluster_plugin_api::cluster_worker_command::client::input(
        &mut remote,
        typing.command_id(),
        kept.authority.clone(),
        b"x".to_vec(),
    )
    .await
    .unwrap();
    assert!(
        matches!(fenced, Err(WorkerServiceError::StaleGeneration { .. })),
        "{fenced:?}"
    );
    let refused = ClusterAttachCommandService::input(
        &ingress,
        WorkspaceId {
            value: id(WORKSPACE),
        },
        typing.command_id(),
        old_execution,
        old_generation,
        "principal:test".to_string(),
        b"x".to_vec(),
    )
    .await;
    assert!(
        matches!(
            refused,
            Err(WorkerServiceError::NotFound { .. } | WorkerServiceError::StaleGeneration { .. })
        ),
        "{refused:?}"
    );
    typing.type_text(&ingress, "b").await;
    assert_eq!(typing.pane.text(), "ab");
    typing.stop().await;
}

/// ADR-0008's interactive input budgets, over simulated links. See `scripts/perf-cluster-input.sh`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a benchmark: run scripts/perf-cluster-input.sh"]
async fn bench_cluster_input() {
    struct Profile {
        name: &'static str,
        latency: Latency,
        run: Duration,
        /// p50, p95 and p99 from ingress to worker write, on top of the one round trip.
        limits_ms: [f64; 3],
        /// Whether the limits count the round trip too.
        with_round_trip: bool,
    }
    let ms = Duration::from_millis;
    let profiles = [
        Profile {
            name: "lan",
            latency: Latency {
                round_trip: ms(2),
                lost_every: usize::MAX,
                retransmit: Duration::ZERO,
            },
            run: ms(15_000),
            limits_ms: [5.0, 15.0, 30.0],
            with_round_trip: true,
        },
        Profile {
            name: "regional-wan",
            latency: Latency {
                round_trip: ms(50),
                lost_every: 1_000,
                // QUIC declares a packet lost 9/8 round trips after it was sent.
                retransmit: ms(57),
            },
            run: ms(30_000),
            // One avoidable round trip at most, and p95 processing of 10 ms.
            limits_ms: [50.0, 10.0, 60.0],
            with_round_trip: false,
        },
    ];
    let mut missed = Vec::new();
    for profile in profiles {
        let typing = Typing::new(3).await;
        let ingress = typing.ingress((typing.worker + 1) % 3);
        *typing.cluster.network.latency.lock().unwrap() = Some(profile.latency);
        // The first key acquires the lease: reported apart.
        let first = Instant::now();
        typing.type_text(&ingress, "k").await;
        let first_ms = first.elapsed().as_secs_f64() * 1_000.0;
        let reads = typing.consensus_reads();
        let started = Instant::now();
        let (mut latencies, mut failures) = (Vec::new(), 0_u32);
        while started.elapsed() < profile.run {
            let sent = Instant::now();
            match typing.send(&ingress, &typing.command_id(), "k").await {
                Ok(_) => {
                    let written = typing.pane.written_at.lock().unwrap().unwrap();
                    latencies.push((written - sent).as_secs_f64() * 1_000.0);
                }
                Err(_) => failures += 1,
            }
        }
        let reads = typing.consensus_reads() - reads;
        latencies.sort_by(f64::total_cmp);
        let round_trip_ms = profile.latency.round_trip.as_secs_f64() * 1_000.0;
        let measured = [50, 95, 99].map(|p| latencies[(latencies.len() - 1) * p / 100]);
        let within = measured.iter().zip(profile.limits_ms).all(|(at, limit)| {
            let transport = if profile.with_round_trip {
                0.0
            } else {
                round_trip_ms
            };
            at - transport <= limit
        });
        println!(
            "{}",
            serde_json::json!({
                "benchmark": "cluster-input",
                "profile": profile.name,
                "round_trip_ms": round_trip_ms,
                "keys": latencies.len(),
                "failures": failures,
                "first_key_ms": first_ms,
                "ingress_to_worker_write_ms": {
                    "p50": measured[0], "p95": measured[1], "p99": measured[2],
                },
                "consensus_reads": reads,
                "lease_renewal_seconds": RENEW_AFTER.as_secs_f64(),
                "within_adr_0008": within && failures == 0,
            })
        );
        if !within || failures > 0 {
            missed.push(profile.name);
        }
        typing.stop().await;
    }
    assert!(missed.is_empty(), "budgets missed: {missed:?}");
}
