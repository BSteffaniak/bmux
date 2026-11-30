use super::*;
use crate::consensus_runtime::Provisioning;
use crate::consensus_runtime::tests::{MemoryNetwork, start_node_as, wait_for_leader};
use crate::membership::{ClusterId, NodeId};
use crate::worker_runtime::{WorkerLeaseVerifier, WorkerPaneRuntime, WorkerServiceHandle};
use bmux_cluster_plugin_api::cluster_types::{
    ClusterConsensusRole, ClusterNodeCapabilities, ControlWorkflowStatus, LogicalPaneRecord,
    LogicalTabId, LogicalTabRecord, PaneRestartPolicy, PlacementIntent, WorkerLaunchSpec,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use switchy_fs::standard::temp_dir::TempDir;

#[derive(Clone, Default)]
struct RecordingRuntime {
    launches: Arc<Mutex<u32>>,
}

impl WorkerPaneRuntime for RecordingRuntime {
    fn launch(
        &self,
        authority: &WorkerAuthority,
        _spec: &WorkerLaunchSpec,
    ) -> Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError> {
        *self.launches.lock().unwrap() += 1;
        Ok((authority.execution_id.value, authority.pane_id.value))
    }

    fn adopt(
        &self,
        _authority: &WorkerAuthority,
        _spec: &bmux_cluster_plugin_api::cluster_types::WorkerAdoptionSpec,
    ) -> Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError> {
        unreachable!()
    }

    fn input(
        &self,
        _: switchy_uuid::Uuid,
        _: switchy_uuid::Uuid,
        _: &[u8],
    ) -> Result<(), WorkerServiceError> {
        Ok(())
    }

    fn observe(
        &self,
        _client_id: switchy_uuid::Uuid,
        _targets: &[(switchy_uuid::Uuid, switchy_uuid::Uuid)],
        _max_history_lines: u32,
    ) -> Result<(), WorkerServiceError> {
        Ok(())
    }

    fn resize(
        &self,
        _: switchy_uuid::Uuid,
        _: switchy_uuid::Uuid,
        _: u16,
        _: u16,
    ) -> Result<(), WorkerServiceError> {
        Ok(())
    }
    fn signal(
        &self,
        _: switchy_uuid::Uuid,
        _: switchy_uuid::Uuid,
        _: bmux_cluster_plugin_api::cluster_types::WorkerSignal,
    ) -> Result<(), WorkerServiceError> {
        Ok(())
    }
    fn close(
        &self,
        _: switchy_uuid::Uuid,
        _: switchy_uuid::Uuid,
    ) -> Result<(), WorkerServiceError> {
        Ok(())
    }
    fn restart(
        &self,
        _: switchy_uuid::Uuid,
        _: switchy_uuid::Uuid,
        _: &WorkerLaunchSpec,
    ) -> Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError> {
        unreachable!()
    }
    fn contains(&self, _: switchy_uuid::Uuid, _: switchy_uuid::Uuid) -> bool {
        true
    }
}

struct IdentityVerifier(BTreeMap<String, NodeIdentity>);

impl WorkerLeaseVerifier for IdentityVerifier {
    fn verify(&self, authority: &WorkerAuthority, payload: &[u8]) -> Result<(), String> {
        self.0
            .get(&authority.issuer_node_id)
            .ok_or_else(|| "unknown test lease issuer".to_string())?
            .verify(payload, &authority.lease_signature)
    }
}

struct UnusedRuntimeOps;
impl crate::ClusterRuntimeOps for UnusedRuntimeOps {
    fn saved_hosts(&self) -> Result<std::collections::BTreeSet<String>, String> {
        unreachable!()
    }
    fn probe_member(&self, _: crate::HealthProbe, _: &str) -> Result<(), String> {
        unreachable!()
    }
    fn session_list(&self) -> Result<crate::SessionListResponse, String> {
        unreachable!()
    }
    fn session_create(
        &self,
        _: &crate::SessionCreateRequest,
    ) -> Result<crate::SessionCreateResponse, String> {
        unreachable!()
    }
    fn session_select(
        &self,
        _: &crate::SessionSelectRequest,
    ) -> Result<crate::SessionSelectResponse, String> {
        unreachable!()
    }
    fn pane_list(&self, _: &crate::PaneListRequest) -> Result<crate::PaneListResponse, String> {
        unreachable!()
    }
    fn pane_launch(
        &self,
        _: &crate::PaneLaunchRequest,
    ) -> Result<crate::PaneLaunchResponse, String> {
        unreachable!()
    }
    fn pane_close(&self, _: &crate::PaneCloseRequest) -> Result<crate::PaneCloseResponse, String> {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)]
async fn leader_failover_recovers_committed_launch_without_duplicate_execution() {
    let network = MemoryNetwork::default();
    let roots = [
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    ];
    let ids = [NodeId::from(71), NodeId::from(72), NodeId::from(73)];
    let endpoints = ["memory://one", "memory://two", "memory://three"];
    let mut nodes = Vec::new();
    for index in 0..3 {
        let provisioning = if index == 0 {
            Provisioning::Founder {
                endpoint: endpoints[0].into(),
            }
        } else {
            Provisioning::Joiner
        };
        nodes.push(
            start_node_as(
                roots[index].path(),
                "cluster:00000000-0000-0000-0000-000000000001",
                ids[index],
                &network,
                provisioning,
            )
            .await,
        );
    }
    // The founding membership is durable; await leader readiness before
    // submitting a leader-only membership change.
    assert_eq!(wait_for_leader(&[&nodes[0]]).await, ids[0]);
    nodes[0]
        .change_voters(BTreeMap::from([
            (ids[0], endpoints[0].to_string()),
            (ids[1], endpoints[1].to_string()),
            (ids[2], endpoints[2].to_string()),
        ]))
        .await
        .unwrap();
    let leader_id = wait_for_leader(&nodes.iter().collect::<Vec<_>>()).await;
    let leader_index = ids.iter().position(|id| *id == leader_id).unwrap();
    let identities = [
        NodeIdentity::new_for_test(71),
        NodeIdentity::new_for_test(72),
        NodeIdentity::new_for_test(73),
    ];
    let issuer = identities[leader_index].clone();
    let worker_identity = NodeIdentity::new_for_test(99);
    let cluster_id: ClusterId = "cluster:00000000-0000-0000-0000-000000000001"
        .parse()
        .unwrap();
    let now = crate::now_unix_ms();
    let mut issuer_member = crate::membership::issue_test_member(
        &issuer,
        cluster_id,
        &issuer,
        endpoints[leader_index],
        capabilities(false),
        now,
    );
    issuer_member.node_id = leader_id.to_string();
    let worker_member = crate::membership::issue_test_member(
        &issuer,
        cluster_id,
        &worker_identity,
        "worker-a",
        capabilities(true),
        now,
    );
    let workspace_id = WorkspaceId {
        value: switchy_uuid::Uuid::from_u128(10),
    };
    let tab_id = LogicalTabId {
        value: switchy_uuid::Uuid::from_u128(20),
    };
    let pane_id = LogicalPaneId {
        value: switchy_uuid::Uuid::from_u128(30),
    };
    for request in [
        ControlCommandRequest::UpsertMember {
            member: worker_member.clone(),
        },
        ControlCommandRequest::CreateWorkspace {
            workspace_id: workspace_id.clone(),
            name: None,
        },
        ControlCommandRequest::PutTab {
            tab: LogicalTabRecord {
                tab_id: tab_id.clone(),
                workspace_id: workspace_id.clone(),
                name: None,
                layout_schema_version: 1,
                layout: Vec::new(),
                revision: 0,
            },
            expected_workspace_revision: 2,
        },
        ControlCommandRequest::PutPane {
            pane: LogicalPaneRecord {
                pane_id: pane_id.clone(),
                workspace_id: workspace_id.clone(),
                tab_id: tab_id.clone(),
                name: None,
                restart_policy: PaneRestartPolicy::Manual,
                placement: PlacementIntent {
                    explicit_node_id: Some(worker_member.node_id.clone()),
                    required_labels: Vec::new(),
                    preferred_labels: Vec::new(),
                },
                availability: PaneAvailability::Pending,
                availability_reason: None,
                execution: None,
                revision: 0,
            },
            expected_workspace_revision: 3,
        },
    ] {
        nodes[leader_index]
            .mutate(command(switchy_uuid::Uuid::new_v4().as_u128(), request))
            .await
            .unwrap();
    }
    let assignment = ExecutionAssignment {
        node_id: worker_member.node_id.clone(),
        generation: 1,
        execution_id: bmux_cluster_plugin_api::cluster_types::ExecutionId {
            value: switchy_uuid::Uuid::from_u128(40),
        },
    };
    let original = command(
        50,
        ControlCommandRequest::AssignExecution {
            pane_id: pane_id.clone(),
            expected_revision: 4,
            expected_generation: 0,
            assignment: assignment.clone(),
            launch_spec: Some(WorkerLaunchSpec {
                program: Some("sh".to_string()),
                args: Vec::new(),
                cwd: None,
                env: Vec::new(),
                cols: 80,
                rows: 24,
            }),
        },
    );
    assert_eq!(
        nodes[leader_index]
            .mutate(original)
            .await
            .unwrap()
            .workflow_status,
        ControlWorkflowStatus::Pending
    );
    let runtime = RecordingRuntime::default();
    let launches = runtime.launches.clone();
    let launch_observed = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let worker: TestWorkerClient<_, _, UnusedRuntimeOps> = TestWorkerClient::new(
        "worker-a",
        WorkerServiceHandle::new(crate::worker_runtime::WorkerRegistry::new(
            worker_member.node_id.clone(),
            runtime,
            IdentityVerifier(
                identities
                    .iter()
                    .map(|identity| (identity.node_id().to_string(), identity.clone()))
                    .collect(),
            ),
        )),
    )
    .with_launch_gate(launch_observed.clone(), release.clone());
    let lost_response = tokio::spawn({
        let worker = worker.clone();
        let issuer = issuer.clone();
        let node = nodes[leader_index].clone();
        async move {
            reconcile_pending(
                &worker,
                &issuer,
                &node,
                node.read_linearizable_view().await.unwrap(),
            )
            .await
        }
    });
    launch_observed.notified().await;
    lost_response.abort();
    let _ = lost_response.await;
    release.notify_waiters();
    assert_eq!(*launches.lock().unwrap(), 1);
    assert_eq!(
        nodes[leader_index]
            .read_linearizable_view()
            .await
            .unwrap()
            .pending_workflows
            .len(),
        1
    );

    let old_leader = nodes.remove(leader_index);
    network.unregister(leader_id);
    old_leader.shutdown().await.unwrap();
    let replacement_id = wait_for_leader(&nodes.iter().collect::<Vec<_>>()).await;
    let replacement_index = ids.iter().position(|id| *id == replacement_id).unwrap();
    let replacement_node = nodes
        .iter()
        .find(|node| node.node_id() == replacement_id)
        .unwrap();
    reconcile_pending(
        &worker,
        &identities[replacement_index],
        replacement_node,
        replacement_node.read_linearizable_view().await.unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(*launches.lock().unwrap(), 1);
    let view = replacement_node.read_linearizable_view().await.unwrap();
    assert_eq!(
        view.pending_workflows,
        [] as [bmux_cluster_plugin_api::cluster_types::PendingWorkflow; 0]
    );
    assert_eq!(view.panes[0].availability, PaneAvailability::Ready);
    assert_eq!(view.panes[0].execution, Some(assignment));
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}
