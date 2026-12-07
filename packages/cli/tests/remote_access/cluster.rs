//! Gate 9's cluster fixture: two hosts that paired with each other become one cluster, and a
//! logical pane is placed on the worker through the ingress's control service.
use bmux_client::{BmuxClient, ServerEvent, StreamingBmuxClient};
use bmux_cluster_plugin_api::cluster_types::{
    CommandId, ControlCommand, ControlCommandRequest, ControlCommandResult, ExecutionAssignment,
    ExecutionId, LogicalPaneId, LogicalPaneRecord, LogicalTabId, LogicalTabRecord,
    PaneAvailability, PaneRestartPolicy, PlacementIntent, WorkerLaunchSpec, WorkspaceId,
};
use bmux_cluster_plugin_api::{
    CONTROL_APPLIED_KIND, cluster_control_command_v2, cluster_control_state, cluster_control_watch,
    cluster_query,
};

use crate::harness::Host;
use crate::support::REQUEST_DEADLINE;

/// The host's own server, as its owner reaches it.
pub async fn owner(host: &Host) -> BmuxClient {
    BmuxClient::connect(
        &bmux_ipc::IpcEndpoint::UnixSocket(host.env.runtime_dir.join("server.sock")),
        REQUEST_DEADLINE,
        "remote-access-cluster",
    )
    .await
    .expect("connect to the host's own server")
}

/// This node's id and, once initialized or joined, its cluster's id.
pub async fn identity(client: &mut BmuxClient) -> (String, Option<String>) {
    let identity = cluster_query::client::identity(client)
        .await
        .expect("read cluster identity");
    (identity.node_id, identity.cluster_id)
}

fn command(request: ControlCommandRequest) -> ControlCommand {
    ControlCommand {
        schema_version: 1,
        principal_id: "principal:remote-access-gate9".to_string(),
        command_id: CommandId {
            value: switchy_uuid::Uuid::new_v4(),
        },
        issued_at_unix_ms: u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_millis(),
        )
        .expect("timestamp fits u64"),
        request,
    }
}

/// The ingress, as its owner reaches it, pushed each control revision it applies.
pub struct Ingress(StreamingBmuxClient);

impl Ingress {
    pub async fn watch(client: BmuxClient) -> Self {
        let mut client = StreamingBmuxClient::from_client(client).expect("streaming ingress");
        client.enable_event_push().await.expect("enable event push");
        cluster_control_watch::client::watch(&mut client, true)
            .await
            .expect("dispatch control watch")
            .expect("watch the control state");
        Self(client)
    }

    /// Applies `request` through the ingress, which forwards it to the leader (waiting
    /// out an election first); returns the control revision it applied at.
    async fn mutate(&mut self, request: ControlCommandRequest) -> u64 {
        let response = cluster_control_command_v2::client::mutate(&mut self.0, command(request))
            .await
            .expect("dispatch control mutation")
            .expect("control mutation reaches the leader");
        assert!(
            matches!(response.result, ControlCommandResult::Accepted { .. }),
            "control mutation rejected: {:?}",
            response.result
        );
        response.control_revision
    }

    /// The pane's record in a linearizable read (the ingress waits out an election), and
    /// the control revision read.
    async fn pane(&mut self, pane_id: &LogicalPaneId) -> (LogicalPaneRecord, u64) {
        let view = cluster_control_state::client::read_linearizable(&mut self.0)
            .await
            .expect("dispatch control read")
            .expect("linearizable control read");
        let record = view
            .panes
            .into_iter()
            .find(|pane| &pane.pane_id == pane_id)
            .expect("logical pane exists");
        (record, view.revision)
    }

    /// Waits for the ingress to apply a control revision after `revision`.
    async fn applied_after(&mut self, revision: u64) {
        loop {
            let event = self
                .0
                .event_receiver()
                .recv()
                .await
                .expect("the ingress connection stays open");
            if let ServerEvent::PluginBusEvent { kind, payload } = event
                && kind == CONTROL_APPLIED_KIND
                && bmux_ipc::decode::<u64>(&payload).is_ok_and(|applied| applied > revision)
            {
                return;
            }
        }
    }
}

/// Creates workspace `name` with one pane placed on `worker_node`, running a shell that
/// prints `ready:<word>` and answers each input line with `SEEN:<LINE>`, and waits until
/// the worker runs it.
pub async fn place_pane(ingress: &mut Ingress, name: &str, worker_node: &str, word: &str) {
    let workspace_id = WorkspaceId {
        value: switchy_uuid::Uuid::new_v4(),
    };
    let tab_id = LogicalTabId {
        value: switchy_uuid::Uuid::new_v4(),
    };
    let pane_id = LogicalPaneId {
        value: switchy_uuid::Uuid::new_v4(),
    };
    let revision = ingress
        .mutate(ControlCommandRequest::CreateWorkspace {
            workspace_id: workspace_id.clone(),
            name: Some(name.to_string()),
        })
        .await;
    let revision = ingress
        .mutate(ControlCommandRequest::PutTab {
            tab: LogicalTabRecord {
                tab_id: tab_id.clone(),
                workspace_id: workspace_id.clone(),
                name: Some("main".to_string()),
                layout_schema_version: 1,
                layout: Vec::new(),
                revision: 0,
            },
            expected_workspace_revision: revision,
        })
        .await;
    ingress
        .mutate(ControlCommandRequest::PutPane {
            pane: LogicalPaneRecord {
                pane_id: pane_id.clone(),
                workspace_id,
                tab_id,
                name: Some("worker".to_string()),
                restart_policy: PaneRestartPolicy::Manual,
                placement: PlacementIntent {
                    explicit_node_id: Some(worker_node.to_string()),
                    required_labels: Vec::new(),
                    preferred_labels: Vec::new(),
                },
                availability: PaneAvailability::Pending,
                availability_reason: None,
                execution: None,
                revision: 0,
            },
            expected_workspace_revision: revision,
        })
        .await;
    let (record, _) = ingress.pane(&pane_id).await;
    let execution_id = switchy_uuid::Uuid::new_v4();
    ingress
        .mutate(ControlCommandRequest::AssignExecution {
            pane_id: pane_id.clone(),
            expected_revision: record.revision,
            expected_generation: 0,
            assignment: ExecutionAssignment {
                node_id: worker_node.to_string(),
                generation: 1,
                execution_id: ExecutionId {
                    value: execution_id,
                },
            },
            launch_spec: Some(WorkerLaunchSpec {
                program: Some("/bin/sh".to_string()),
                args: vec![
                    "-c".to_string(),
                    format!(
                        "printf 'ready:%s\\n' {word}; while read line; do printf 'seen:%s\\n' \"$line\" | tr a-z A-Z; done"
                    ),
                ],
                cwd: None,
                env: Vec::new(),
                cols: 80,
                rows: 24,
            }),
        })
        .await;
    // The worker reports the pane ready through a control mutation: read again after each
    // revision the ingress applies.
    loop {
        let (record, revision) = ingress.pane(&pane_id).await;
        let current = record
            .execution
            .as_ref()
            .is_some_and(|assignment| assignment.execution_id.value == execution_id);
        if current && record.availability == PaneAvailability::Ready {
            return;
        }
        ingress.applied_after(revision).await;
    }
}
