use super::*;
use crate::consensus_runtime::tests::{
    MemoryNetwork, command, endpoint, start_node, wait_for_leader, wait_for_revision,
};
use crate::membership::NodeId;
use bmux_cluster_plugin_api::cluster_types::{
    ControlResponse, ControlWorkflowStatus, ExecutionAssignment, ExecutionId, LogicalPaneId,
    LogicalPaneRecord, LogicalTabId, LogicalTabRecord, PaneAvailability, PaneRestartPolicy,
    PlacementIntent, WorkerLaunchSpec, WorkspaceId,
};
use switchy_fs::standard::temp_dir::TempDir;

const fn id(value: u128) -> switchy_uuid::Uuid {
    switchy_uuid::Uuid::from_u128(value)
}

fn request(id: u128, request: ControlCommandRequest) -> ControlCommand {
    let mut command = command(id, id);
    command.request = request;
    command
}

/// Workspace 1 with a pane, and the command that assigns the pane an execution to launch.
fn pane_commands() -> [ControlCommand; 4] {
    let (workspace_id, tab_id, pane_id) = (
        WorkspaceId { value: id(1) },
        LogicalTabId { value: id(20) },
        LogicalPaneId { value: id(30) },
    );
    let tab = LogicalTabRecord {
        tab_id: tab_id.clone(),
        workspace_id: workspace_id.clone(),
        name: None,
        layout_schema_version: 1,
        layout: Vec::new(),
        revision: 0,
    };
    let pane = LogicalPaneRecord {
        pane_id: pane_id.clone(),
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
    };
    [
        command(1, 1),
        request(
            2,
            ControlCommandRequest::PutTab {
                tab,
                expected_workspace_revision: 1,
            },
        ),
        request(
            3,
            ControlCommandRequest::PutPane {
                pane,
                expected_workspace_revision: 2,
            },
        ),
        request(
            4,
            ControlCommandRequest::AssignExecution {
                pane_id,
                expected_revision: 3,
                expected_generation: 0,
                assignment: ExecutionAssignment {
                    node_id: "node:worker".to_string(),
                    generation: 1,
                    execution_id: ExecutionId { value: id(40) },
                },
                launch_spec: Some(WorkerLaunchSpec {
                    program: Some("sh".to_string()),
                    args: Vec::new(),
                    cwd: None,
                    env: Vec::new(),
                    cols: 80,
                    rows: 24,
                }),
            },
        ),
    ]
}

/// Whether the state refused the command.
const fn rejected(outcome: &Result<ControlResponse, ControlServiceError>) -> bool {
    matches!(outcome, Err(ControlServiceError::Rejected { .. }))
}

/// The leader prunes what is a day old, the next leader goes on with it, and neither touches
/// the workflow still pending. A command retried after its window is a new one, which the
/// state it is applied to refuses rather than doing it twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pruning_goes_on_over_a_failover_and_spares_pending_work() {
    let network = MemoryNetwork::default();
    let roots = [
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    ];
    let ids = [81, 82, 83].map(NodeId::from);
    let mut nodes = Vec::new();
    for index in 0..3 {
        nodes.push(start_node(roots[index].path(), ids[index], &network, index == 0).await);
    }
    assert_eq!(wait_for_leader(&[&nodes[0]]).await, ids[0]);
    nodes[0]
        .change_voters(ids.iter().map(|id| (*id, endpoint(*id))).collect())
        .await
        .unwrap();
    let leader = wait_for_leader(&nodes.iter().collect::<Vec<_>>()).await;
    let position = nodes.iter().position(|node| node.node_id() == leader);
    let old_leader = nodes.swap_remove(position.unwrap());

    let mut last = None;
    for command in pane_commands() {
        last = Some(old_leader.mutate(command).await.unwrap());
    }
    assert_eq!(
        last.unwrap().workflow_status,
        ControlWorkflowStatus::Pending
    );
    let pending = || pane_commands()[3].clone();
    let day_later = crate::now_unix_ms() + RETENTION_MS + 60_000;
    assert_eq!(
        prune(&nodes[0], day_later).await,
        Ok(None),
        "not the leader"
    );
    assert_eq!(
        prune(&old_leader, crate::now_unix_ms()).await,
        Ok(None),
        "all within the retry window"
    );
    let retried = old_leader.mutate(command(1, 1)).await;
    assert!(
        retried.is_ok(),
        "a retry gets its first outcome: {retried:?}"
    );
    assert!(prune(&old_leader, day_later).await.unwrap().is_some());
    let retried = old_leader.mutate(command(1, 1)).await;
    assert!(rejected(&retried), "{retried:?}");
    assert_eq!(old_leader.with_applied(|state| state.workspaces.len()), 1);
    old_leader.mutate(command(5, 5)).await.unwrap();
    let revision = old_leader.control_revision();
    for node in &nodes {
        wait_for_revision(node, revision).await;
    }

    network.unregister(leader);
    old_leader.shutdown().await.unwrap();
    let next = wait_for_leader(&nodes.iter().collect::<Vec<_>>()).await;
    let next = nodes.iter().find(|node| node.node_id() == next).unwrap();
    assert!(prune(next, day_later).await.unwrap().is_some());
    let recreated = next.mutate(command(5, 5)).await;
    assert!(rejected(&recreated), "its first outcome was pruned");
    let still_pending = next.mutate(pending()).await.unwrap();
    assert_eq!(
        still_pending.workflow_status,
        ControlWorkflowStatus::Pending
    );
    assert_eq!(
        next.read_linearizable_view()
            .await
            .unwrap()
            .pending_workflows
            .len(),
        1
    );
    for node in nodes {
        node.shutdown().await.unwrap();
    }
}
