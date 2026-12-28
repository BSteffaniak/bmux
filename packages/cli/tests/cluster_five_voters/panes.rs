//! Cluster panes whose program says when it saw what was typed, and `bmux attach` on a terminal.
use super::nodes::{Node, block_on, command, connect, mutate, read};
use crate::harness::{ROWS, Term};
use crate::support::HANG_GUARD;
use bmux_attach_layout_protocol::{PaneLayoutNode, PaneSplitDirection};
use bmux_client::BmuxClient;
use bmux_cluster_plugin_api::cluster_types::{
    ControlCommandRequest, ExecutionAssignment, ExecutionId, LogicalPaneId, LogicalPaneRecord,
    LogicalTabId, LogicalTabRecord, PaneAvailability, PaneRestartPolicy, PlacementIntent,
    WorkerLaunchSpec, WorkspaceId,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Answers each line with it and the time, and each change of size with its width and the time.
/// The size has a process of its own, as a shell that reads a line runs no trap before its end.
/// Without apostrophes, to be quoted with them.
pub const ECHO: &str = r#"stty -echo; (trap "echo w\$(stty size </dev/tty | cut -d\  -f2):\$EPOCHREALTIME:" WINCH; sleep infinity & while :; do wait; done) & echo ready; while :; do if read -r line; then echo "i$line:$EPOCHREALTIME:"; fi; done"#;

static TYPED: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct Pane {
    pub id: LogicalPaneId,
    /// The node it runs on.
    pub node: String,
    execution: String,
}

/// A workspace's panes, spread over the nodes.
#[derive(Clone)]
pub struct Panes {
    pub workspace: switchy_uuid::Uuid,
    pub on: Vec<Pane>,
    cluster: String,
}

fn now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("a clock after 1970")
}

/// The time a pane's program wrote after `mark`, if it is on the screen: `<mark>:<seconds>.<us>:`.
fn stamped(attach: &Term, mark: &str) -> Option<Duration> {
    let text = attach.text();
    let after = &text[text.rfind(mark)? + mark.len()..];
    let (seconds, micros) = after.split(':').next()?.split_once('.')?;
    if micros.len() != 6 || !after.contains(':') {
        return None;
    }
    let seconds = Duration::from_secs(seconds.parse().ok()?);
    Some(seconds + Duration::from_micros(micros.parse().ok()?))
}

impl Pane {
    /// The shell of a session that is no cluster's.
    #[must_use]
    pub fn local() -> Self {
        Self {
            id: LogicalPaneId {
                value: switchy_uuid::Uuid::nil(),
            },
            node: String::new(),
            execution: String::new(),
        }
    }

    /// What tells this pane's process from any that replaced it: its id and start time.
    #[must_use]
    pub fn process(&self) -> Option<(u32, String)> {
        for entry in std::fs::read_dir("/proc").ok()?.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let read = |file: &str| std::fs::read(entry.path().join(file)).unwrap_or_default();
            // The name this module gave the shell, not the arguments of a server that starts it.
            let arguments = read("cmdline");
            if arguments.starts_with(b"/bin/bash\0")
                && String::from_utf8_lossy(&arguments).contains(&self.execution)
            {
                let stat = String::from_utf8_lossy(&read("stat")).into_owned();
                let started = stat.rsplit(')').next()?.split_whitespace().nth(19)?;
                return Some((pid, started.to_owned()));
            }
        }
        None
    }

    /// Types a line; returns how long it took to the program, and back to the screen.
    pub fn round_trip(
        &self,
        attach: &mut Term,
        patience: Duration,
    ) -> Option<(Duration, Duration)> {
        let number = TYPED.fetch_add(1, Ordering::SeqCst);
        let sent = now();
        attach.write(format!("{number}\r").as_bytes());
        let deadline = Instant::now() + patience;
        while Instant::now() < deadline {
            if let Some(seen) = stamped(attach, &format!("i{number}:")) {
                return Some((seen.saturating_sub(sent), now().saturating_sub(seen)));
            }
            attach.pump(Duration::from_millis(20));
        }
        None
    }

    /// Whether the program answers a line within `patience`; asks again each second.
    pub fn answers(&self, attach: &mut Term, patience: Duration) -> bool {
        let deadline = Instant::now() + patience;
        while Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if self
                .round_trip(attach, left.min(Duration::from_secs(1)))
                .is_some()
            {
                return true;
            }
        }
        false
    }

    /// Resizes the terminal; returns how long until the program knew.
    pub fn resized(&self, attach: &mut Term, columns: u16, patience: Duration) -> Option<Duration> {
        // The answers to earlier changes must be off the screen.
        for _ in 0..40 {
            attach.write(b"\r");
        }
        attach.pump(Duration::from_millis(200));
        let sent = now();
        attach.resize(columns, ROWS);
        let deadline = Instant::now() + patience;
        while Instant::now() < deadline {
            let text = attach.text();
            let mark = text.lines().rev().find_map(|line| {
                let start = line.find('w')?;
                let width = line[start + 1..].split(':').next()?;
                width.parse::<u16>().ok()?;
                Some(format!("w{width}:"))
            });
            if let Some(seen) = mark.and_then(|mark| stamped(attach, &mark))
                && seen >= sent
            {
                return Some(seen.saturating_sub(sent));
            }
            attach.pump(Duration::from_millis(20));
        }
        None
    }
}

async fn revision(client: &mut BmuxClient, request: ControlCommandRequest) -> u64 {
    mutate(client, command(switchy_uuid::Uuid::new_v4(), request))
        .await
        .expect("ask the cluster")
        .expect("the cluster does it")
        .control_revision
}

/// Halves `panes` until each has its place.
fn layout(panes: &[Pane], across: bool) -> PaneLayoutNode {
    if let [pane] = panes {
        return PaneLayoutNode::Leaf {
            pane_id: pane.id.value,
        };
    }
    let (first, second) = panes.split_at(panes.len() / 2);
    PaneLayoutNode::Split {
        direction: if across {
            PaneSplitDirection::Vertical
        } else {
            PaneSplitDirection::Horizontal
        },
        ratio_percent: 50,
        first: Box::new(layout(first, !across)),
        second: Box::new(layout(second, !across)),
    }
}

impl Panes {
    /// Runs `script` in `count` panes of a new workspace, on `nodes` in turn.
    #[must_use]
    pub fn place(ingress: &Node, name: &str, nodes: &[String], count: usize, script: &str) -> Self {
        let on = (0..count)
            .map(|pane| Pane {
                id: LogicalPaneId {
                    value: switchy_uuid::Uuid::new_v4(),
                },
                node: nodes[pane % nodes.len()].clone(),
                execution: switchy_uuid::Uuid::new_v4().to_string(),
            })
            .collect();
        let workspace = switchy_uuid::Uuid::new_v4();
        block_on(async {
            let mut client = connect(&ingress.door(), HANG_GUARD).await.expect("connect");
            let cluster = bmux_cluster_plugin_api::cluster_query::client::identity(&mut client)
                .await
                .expect("the node's identity")
                .cluster_id
                .expect("a cluster");
            let panes = Self {
                workspace,
                on,
                cluster,
            };
            panes.create(&mut client, name, script).await;
            panes.ready(&mut client).await;
            panes
        })
    }

    async fn create(&self, client: &mut BmuxClient, name: &str, script: &str) {
        let workspace_id = WorkspaceId {
            value: self.workspace,
        };
        let tab_id = LogicalTabId {
            value: switchy_uuid::Uuid::new_v4(),
        };
        let tab = |layout| LogicalTabRecord {
            tab_id: tab_id.clone(),
            workspace_id: workspace_id.clone(),
            name: Some("main".into()),
            layout_schema_version: 1,
            layout,
            revision: 0,
        };
        let mut last = revision(
            client,
            ControlCommandRequest::CreateWorkspace {
                workspace_id: workspace_id.clone(),
                name: Some(name.into()),
            },
        )
        .await;
        let empty = ControlCommandRequest::PutTab {
            tab: tab(Vec::new()),
            expected_workspace_revision: last,
        };
        last = revision(client, empty).await;
        for pane in &self.on {
            let record = LogicalPaneRecord {
                pane_id: pane.id.clone(),
                workspace_id: workspace_id.clone(),
                tab_id: tab_id.clone(),
                name: None,
                restart_policy: PaneRestartPolicy::Manual,
                placement: PlacementIntent {
                    explicit_node_id: Some(pane.node.clone()),
                    required_labels: Vec::new(),
                    preferred_labels: Vec::new(),
                },
                availability: PaneAvailability::Pending,
                availability_reason: None,
                execution: None,
                revision: 0,
            };
            let put = ControlCommandRequest::PutPane {
                pane: record,
                expected_workspace_revision: last,
            };
            last = revision(client, put).await;
        }
        if self.on.is_empty() {
            return;
        }
        let layout = bmux_codec::to_vec(&layout(&self.on, true)).expect("encode the layout");
        let full = ControlCommandRequest::PutTab {
            tab: tab(layout),
            expected_workspace_revision: last,
        };
        revision(client, full).await;
        let state = read(client, true).await.expect("ask").expect("the state");
        for pane in &self.on {
            let record = state
                .panes
                .iter()
                .find(|record| record.pane_id == pane.id)
                .expect("the pane");
            let assign = ControlCommandRequest::AssignExecution {
                pane_id: pane.id.clone(),
                expected_revision: record.revision,
                expected_generation: 0,
                assignment: ExecutionAssignment {
                    node_id: pane.node.clone(),
                    generation: 1,
                    execution_id: ExecutionId {
                        value: pane.execution.parse().expect("an id"),
                    },
                },
                launch_spec: Some(WorkerLaunchSpec {
                    program: Some("/bin/bash".into()),
                    // The execution's id is `$0`, by which `process` finds it.
                    args: vec!["-c".into(), script.into(), pane.execution.clone()],
                    cwd: None,
                    env: Vec::new(),
                    cols: 80,
                    rows: 24,
                }),
            };
            revision(client, assign).await;
        }
    }

    async fn ready(&self, client: &mut BmuxClient) {
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            let state = read(client, true).await.expect("ask").expect("the state");
            let waiting = state
                .panes
                .iter()
                .filter(|record| record.workspace_id.value == self.workspace)
                .filter(|record| record.availability != PaneAvailability::Ready)
                .collect::<Vec<_>>();
            if waiting.is_empty() {
                return;
            }
            assert!(Instant::now() < deadline, "panes not ready: {waiting:?}");
            switchy_async::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// `bmux attach` on a terminal at `ingress`.
    #[must_use]
    pub fn attach(&self, ingress: &Node) -> Term {
        let target = format!("cluster://{}/{}", self.cluster, self.workspace);
        ingress.host.terminal("attach", &["attach", &target])
    }
}
