//! A workspace over two machines, attached to through a third, while the machines sleep, stop
//! and come back: real servers, of which some are stopped by signal, as a machine that sleeps
//! keeps its connections and answers nothing.
//!
//! The panes are placed through the internal control API: `cluster workspace create` makes one
//! pane only.
use crate::cluster_frame_replication::{
    Attached, LAUNCH_DEADLINE, PUSH_DEADLINE, ServerConfigConnector, command, control_view,
    local_connection, marker_launch, mutate,
};
use crate::cluster_paired_membership::{enrollment_token, host, join, pair_mesh};
use crate::harness::Host;
use bmux_attach_layout_protocol::{PaneLayoutNode, PaneSplitDirection};
use bmux_client::BmuxClient;
use bmux_cluster_plugin_api::cluster_types::{
    ControlCommandRequest, ControlServiceError, ExecutionAssignment, ExecutionId, LogicalPaneId,
    LogicalPaneRecord, LogicalTabId, LogicalTabRecord, PaneAvailability, PaneRestartPolicy,
    PlacementIntent, WorkspaceId,
};
use serial_test::serial;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

const NAMES: [&str; 3] = ["node-a", "node-b", "node-c"];
const WORKSPACE: &str = "two-machines";
/// What a pane that no machine holds up takes at most, on a loaded machine too. It is less than
/// the time after which a silent machine is given up, so nothing waited for that.
const AT_ONCE: Duration = Duration::from_secs(4);

/// How long a key to a healthy pane waits at least for a leader that lets it through. The client
/// gives it 8 s.
const INPUT_WAITS: Duration = Duration::from_millis(7_500);

/// Selecting a tab has shown it by then, or failed.
const SELECTION_OVER: Duration = Duration::from_secs(20);

/// Three nodes: the ingress, and a worker for each pane.
struct Nodes {
    hosts: [Host; 3],
    asleep: BTreeSet<usize>,
}

impl Nodes {
    /// Every node votes: two of them can go on without the third.
    fn start() -> Self {
        let hosts = NAMES.map(host);
        pair_mesh(&[
            (&hosts[0], NAMES[0]),
            (&hosts[1], NAMES[1]),
            (&hosts[2], NAMES[2]),
        ]);
        hosts[0].ok(
            &["cluster", "init", "--endpoint", NAMES[0]],
            "initialize the cluster",
        );
        for index in 1..3 {
            let token = enrollment_token(&hosts[0], NAMES[0], true);
            join(&hosts[0], &hosts[index], &token, NAMES[0], NAMES[index]);
        }
        Self {
            hosts,
            asleep: BTreeSet::new(),
        }
    }

    fn signal(&self, index: usize, signal: &str) {
        let pid = self.hosts[index].env.server_pid().expect("server runs");
        let status = std::process::Command::new("kill")
            .args([format!("-{signal}"), pid.to_string()])
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -{signal} {pid}: {status}");
    }

    fn sleep(&mut self, index: usize) {
        self.signal(index, "STOP");
        self.asleep.insert(index);
    }

    fn wake(&mut self, index: usize) {
        self.signal(index, "CONT");
        self.asleep.remove(&index);
    }

    /// The node that leads the cluster, as the ones awake know.
    async fn leader(&self) -> usize {
        let deadline = Instant::now() + PUSH_DEADLINE;
        loop {
            for index in (0..self.hosts.len()).filter(|index| !self.asleep.contains(index)) {
                let mut client = local_connection(&self.hosts[index].env).await;
                if leads(&mut client).await {
                    return index;
                }
            }
            assert!(Instant::now() < deadline, "the cluster has a leader");
            switchy_async::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Has the node at `index` lead: others that do sleep until another one leads.
    async fn make_leader(&mut self, index: usize) {
        let deadline = Instant::now() + LAUNCH_DEADLINE;
        loop {
            let leader = self.leader().await;
            if leader == index {
                return;
            }
            assert!(Instant::now() < deadline, "{} leads in time", NAMES[index]);
            self.sleep(leader);
            self.leader().await;
            self.wake(leader);
        }
    }

    async fn attach(&self, cluster_id: &str) -> Attached {
        let ingress = &self.hosts[0].env;
        let nodes = NAMES
            .into_iter()
            .zip(self.hosts.iter().map(|host| &host.env));
        let connector = ServerConfigConnector::new(ingress, nodes);
        Attached::open_among(ingress, connector, cluster_id, WORKSPACE).await
    }
}

impl Drop for Nodes {
    /// A stopped server would not retire.
    fn drop(&mut self) {
        for index in std::mem::take(&mut self.asleep) {
            self.signal(index, "CONT");
        }
    }
}

struct Pane {
    id: switchy_uuid::Uuid,
    execution: switchy_uuid::Uuid,
}

/// A workspace of two panes side by side.
struct Workspace {
    cluster_id: String,
    left: Pane,
    right: Pane,
}

impl Workspace {
    /// The workspace, whose panes run on the nodes at `left_on` and `right_on`.
    async fn create(nodes: &Nodes, left_on: usize, right_on: usize) -> Self {
        let mut node_ids = Vec::new();
        let mut cluster_id = None;
        for host in &nodes.hosts {
            let mut client = local_connection(&host.env).await;
            let identity = bmux_cluster_plugin_api::cluster_query::client::identity(&mut client)
                .await
                .expect("read cluster identity");
            node_ids.push(identity.node_id);
            cluster_id = identity.cluster_id;
        }
        let mut client = local_connection(&nodes.hosts[0].env).await;
        let id = switchy_uuid::Uuid::new_v4;
        let workspace_id = WorkspaceId { value: id() };
        let tab_id = LogicalTabId { value: id() };
        let (left, right) = (id(), id());
        let mut revision = mutate(
            &mut client,
            ControlCommandRequest::CreateWorkspace {
                workspace_id: workspace_id.clone(),
                name: Some(WORKSPACE.to_string()),
            },
        )
        .await;
        let layout = PaneLayoutNode::Split {
            direction: PaneSplitDirection::Vertical,
            ratio_percent: 50,
            first: Box::new(PaneLayoutNode::Leaf { pane_id: left }),
            second: Box::new(PaneLayoutNode::Leaf { pane_id: right }),
        };
        revision = mutate(
            &mut client,
            ControlCommandRequest::PutTab {
                tab: LogicalTabRecord {
                    tab_id: tab_id.clone(),
                    workspace_id: workspace_id.clone(),
                    name: Some("main".to_string()),
                    layout_schema_version: 1,
                    layout: bmux_codec::to_vec(&layout).expect("encode the layout"),
                    revision: 0,
                },
                expected_workspace_revision: revision,
            },
        )
        .await;
        for (pane_id, name, node_id) in [
            (left, "left", &node_ids[left_on]),
            (right, "right", &node_ids[right_on]),
        ] {
            let pane = pane_record(pane_id, &workspace_id, &tab_id, name, node_id);
            revision = mutate(
                &mut client,
                ControlCommandRequest::PutPane {
                    pane,
                    expected_workspace_revision: revision,
                },
            )
            .await;
        }
        let left = launch(&mut client, left, &node_ids[left_on], "left").await;
        let right = launch(&mut client, right, &node_ids[right_on], "right").await;
        Self {
            cluster_id: cluster_id.expect("the last node joined the cluster"),
            left,
            right,
        }
    }
}

/// Whether the node of `client` leads: only a leader looks at a mutation at all. This one, of a
/// workspace that does not exist, is rejected.
async fn leads(client: &mut BmuxClient) -> bool {
    let answer = bmux_cluster_plugin_api::cluster_control_command::client::mutate(
        client,
        command(ControlCommandRequest::RenameWorkspace {
            workspace_id: WorkspaceId {
                value: switchy_uuid::Uuid::from_u128(1),
            },
            expected_revision: 0,
            name: None,
        }),
    )
    .await
    .expect("dispatch a control mutation");
    matches!(answer, Err(ControlServiceError::Rejected { .. }))
}

fn pane_record(
    pane_id: switchy_uuid::Uuid,
    workspace_id: &WorkspaceId,
    tab_id: &LogicalTabId,
    name: &str,
    node_id: &str,
) -> LogicalPaneRecord {
    LogicalPaneRecord {
        pane_id: LogicalPaneId { value: pane_id },
        workspace_id: workspace_id.clone(),
        tab_id: tab_id.clone(),
        name: Some(name.to_string()),
        restart_policy: PaneRestartPolicy::Manual,
        placement: PlacementIntent {
            explicit_node_id: Some(node_id.to_string()),
            required_labels: Vec::new(),
            preferred_labels: Vec::new(),
        },
        availability: PaneAvailability::Pending,
        availability_reason: None,
        execution: None,
        revision: 0,
    }
}

/// Adds a tab to the one workspace, with one pane on the node of `nodes` at `on`.
async fn add_tab(nodes: &Nodes, on: usize, word: &str) {
    let mut client = local_connection(&nodes.hosts[on].env).await;
    let node_id = bmux_cluster_plugin_api::cluster_query::client::identity(&mut client)
        .await
        .expect("read cluster identity")
        .node_id;
    // The node that founded the cluster leads it.
    let mut client = local_connection(&nodes.hosts[0].env).await;
    let workspace = control_view(&mut client).await.workspaces.remove(0);
    // Tabs are in the order of their ids: this one is the last.
    let tab_id = LogicalTabId {
        value: switchy_uuid::Uuid::from_u128(u128::MAX),
    };
    let pane_id = switchy_uuid::Uuid::new_v4();
    let revision = mutate(
        &mut client,
        ControlCommandRequest::PutTab {
            tab: LogicalTabRecord {
                tab_id: tab_id.clone(),
                workspace_id: workspace.workspace_id.clone(),
                name: Some(word.to_string()),
                layout_schema_version: 1,
                layout: bmux_codec::to_vec(&PaneLayoutNode::Leaf { pane_id })
                    .expect("encode the layout"),
                revision: 0,
            },
            expected_workspace_revision: workspace.revision,
        },
    )
    .await;
    mutate(
        &mut client,
        ControlCommandRequest::PutPane {
            pane: pane_record(pane_id, &workspace.workspace_id, &tab_id, word, &node_id),
            expected_workspace_revision: revision,
        },
    )
    .await;
    launch(&mut client, pane_id, &node_id, word).await;
}

/// Launches the pane's program on `node_id` and waits until the cluster says it runs.
async fn launch(
    client: &mut BmuxClient,
    id: switchy_uuid::Uuid,
    node_id: &str,
    word: &str,
) -> Pane {
    let execution = switchy_uuid::Uuid::new_v4();
    let record = |view: bmux_cluster_plugin_api::cluster_types::ControlStateView| {
        view.panes
            .into_iter()
            .find(|pane| pane.pane_id.value == id)
            .expect("logical pane exists")
    };
    let pane = record(control_view(client).await);
    mutate(
        client,
        ControlCommandRequest::AssignExecution {
            pane_id: pane.pane_id,
            expected_revision: pane.revision,
            expected_generation: 0,
            assignment: ExecutionAssignment {
                node_id: node_id.to_string(),
                generation: 1,
                execution_id: ExecutionId { value: execution },
            },
            launch_spec: Some(marker_launch(word)),
        },
    )
    .await;
    let deadline = Instant::now() + LAUNCH_DEADLINE;
    loop {
        let pane = record(control_view(client).await);
        if pane.availability == PaneAvailability::Ready {
            return Pane { id, execution };
        }
        assert!(
            Instant::now() < deadline,
            "pane {word} is not ready in time: {pane:?}"
        );
        switchy_async::time::sleep(Duration::from_millis(100)).await;
    }
}

impl Attached {
    /// What `pane` shows.
    fn screen(&mut self, pane: &Pane) -> String {
        screen_of(&mut self.state, pane)
    }

    /// Waits until `pane` shows `text`; tells how long that took.
    async fn wait(&mut self, pane: &Pane, text: &str) -> Duration {
        let start = Instant::now();
        self.apply_until(PUSH_DEADLINE, text, |state| {
            screen_of(state, pane).contains(text)
        })
        .await;
        start.elapsed()
    }

    /// `pane` answers what is typed there, though it may have to wait for the cluster's leader.
    /// It is refused only when there was none for as long as a key may wait: on a busy machine
    /// an election can take that long.
    async fn arrives(&mut self, pane: &Pane, word: &str) {
        let start = Instant::now();
        if !self.try_line(pane.execution, word).await {
            let took = start.elapsed();
            assert!(took >= INPUT_WAITS, "{word:?} was refused after {took:?}");
            while !self.try_line(pane.execution, word).await {
                assert!(start.elapsed() < PUSH_DEADLINE, "{word:?} arrives in time");
                switchy_async::time::sleep(Duration::from_millis(200)).await;
            }
        }
        self.wait(pane, &format!("SEEN:{}", word.to_uppercase()))
            .await;
        println!("typing {word:?} took {:?}", start.elapsed());
    }

    /// `pane` answers what is typed there, at once.
    async fn answers(&mut self, pane: &Pane, word: &str) {
        let start = Instant::now();
        assert!(
            self.try_line(pane.execution, word).await,
            "input is accepted"
        );
        self.wait(pane, &format!("SEEN:{}", word.to_uppercase()))
            .await;
        let took = start.elapsed();
        assert!(took < AT_ONCE, "typing {word:?} took {took:?}");
    }

    /// `pane` refuses what is typed there, at once, and shows that it did.
    async fn refuses(&mut self, pane: &Pane, word: &str, count: usize) {
        let start = Instant::now();
        assert!(
            !self.try_line(pane.execution, word).await,
            "input to a machine that is down is not accepted"
        );
        self.wait(pane, &format!("Input refused: {count}")).await;
        let took = start.elapsed();
        assert!(took < AT_ONCE, "refusing {word:?} took {took:?}");
    }

    /// `pane` says that `machine` is unreachable, and nothing about the program's end.
    async fn unreachable(&mut self, pane: &Pane, machine: &str) {
        self.wait(pane, &format!("{machine} is unreachable")).await;
        let screen = self.screen(pane);
        assert!(screen.contains("may still be running"), "{screen}");
        for word in ["dead", "exited", "lost"] {
            assert!(!screen.contains(word), "{word}: {screen}");
        }
    }
}

fn screen_of(state: &mut bmux_frontend_runtime::AttachState, pane: &Pane) -> String {
    state
        .buffers_mut()
        .get(&pane.id)
        .map_or_else(String::new, |buffer| {
            let grid = buffer.terminal_grid.grid();
            bmux_terminal_grid::visible_text(grid, 0, grid.height())
        })
}

fn run(test: impl Future<Output = ()>) {
    switchy_async::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(test);
}

/// A machine falls asleep under an open workspace: its pane says so and refuses input, the other
/// pane goes on, also for one who attaches now, and the pane comes back when the machine wakes.
/// Then both sleep, which leaves the cluster without a quorum, and the view stays.
#[test]
#[serial]
fn panes_of_a_sleeping_machine_say_so_and_come_back() {
    run(async {
        let mut nodes = Nodes::start();
        let Workspace {
            cluster_id,
            left,
            right,
        } = Workspace::create(&nodes, 1, 2).await;
        // Else the first key after it falls asleep waits for the next leader, as in
        // `a_leader_that_falls_asleep_costs_the_other_panes_no_key`.
        nodes.make_leader(0).await;
        let mut attached = nodes.attach(&cluster_id).await;
        attached.wait(&left, "ready:left").await;
        attached.wait(&right, "ready:right").await;
        attached.answers(&right, "before").await;

        nodes.sleep(2);
        // Nobody knows yet that it sleeps, and the other pane is not held up.
        attached.answers(&left, "meanwhile").await;
        attached.unreachable(&right, "node-c").await;
        attached.refuses(&right, "kept", 1).await;
        attached.refuses(&right, "kept", 2).await;
        attached.answers(&left, "still").await;
        assert!(attached.screen(&right).contains("node-c is unreachable"));

        // One who attaches now gets the healthy pane at once.
        let start = Instant::now();
        let mut late = nodes.attach(&cluster_id).await;
        late.wait(&left, "SEEN:STILL").await;
        let took = start.elapsed();
        assert!(took < AT_ONCE, "attaching took {took:?}");
        late.answers(&left, "late").await;
        late.unreachable(&right, "node-c").await;
        late.refuses(&right, "kept", 1).await;

        nodes.wake(2);
        for viewer in [&mut attached, &mut late] {
            viewer.wait(&right, "SEEN:BEFORE").await;
            assert!(!viewer.screen(&right).contains("unreachable"));
        }
        attached.answers(&right, "after").await;
        late.wait(&right, "SEEN:AFTER").await;
        for viewer in [&mut attached, &mut late] {
            let screen = viewer.screen(&right);
            assert!(
                !screen.contains("SEEN:KEPT"),
                "refused input was sent later: {screen}"
            );
        }
        late.session.detach().await.expect("detach");

        nodes.sleep(1);
        nodes.sleep(2);
        attached.unreachable(&left, "node-b").await;
        attached.unreachable(&right, "node-c").await;
        attached.refuses(&left, "kept", 1).await;
        attached.refuses(&right, "kept", 1).await;
        nodes.wake(1);
        nodes.wake(2);
        attached.wait(&left, "SEEN:LATE").await;
        attached.wait(&right, "SEEN:AFTER").await;
        attached.answers(&left, "again").await;
        attached.answers(&right, "again").await;
        for pane in [&left, &right] {
            let screen = attached.screen(pane);
            assert!(!screen.contains("SEEN:KEPT"), "{screen}");
        }
        attached.session.detach().await.expect("detach");
    });
}

/// The workspace opens while the only machine its panes run on sleeps, in a terminal too, and
/// shows the panes once that is awake.
#[test]
#[serial]
fn a_workspace_opens_while_all_its_panes_are_unreachable() {
    run(async {
        let mut nodes = Nodes::start();
        let Workspace {
            cluster_id,
            left,
            right,
        } = Workspace::create(&nodes, 2, 2).await;
        // The programs have printed.
        let mut attached = nodes.attach(&cluster_id).await;
        attached.wait(&left, "ready:left").await;
        attached.wait(&right, "ready:right").await;
        attached.session.detach().await.expect("detach");

        nodes.sleep(2);
        let mut attached = nodes.attach(&cluster_id).await;
        attached.unreachable(&left, "node-c").await;
        attached.unreachable(&right, "node-c").await;
        attached.refuses(&left, "kept", 1).await;

        let target = format!("cluster://{cluster_id}/{WORKSPACE}");
        let mut terminal = nodes.hosts[0].terminal("all-down", &["attach", &target]);
        terminal.wait_screen("both panes say so", PUSH_DEADLINE, |screen| {
            screen.matches("node-c is unreachable").count() == 2
        });
        terminal.send(b"kept\r");
        terminal.wait_text("Input refused", PUSH_DEADLINE);
        println!("{}", terminal.text());

        nodes.wake(2);
        terminal.wait_text("ready:left", PUSH_DEADLINE);
        terminal.wait_text("ready:right", PUSH_DEADLINE);
        println!("{}", terminal.text());
        attached.wait(&left, "ready:left").await;
        attached.wait(&right, "ready:right").await;
        attached.answers(&left, "after").await;
        attached.answers(&right, "after").await;
        for pane in [&left, &right] {
            let screen = attached.screen(pane);
            assert!(!screen.contains("SEEN:KEPT"), "{screen}");
        }
        attached.session.detach().await.expect("detach");
    });
}

/// What is typed before anybody knows that the machine sleeps is on its way: the pane says that
/// it may not have arrived, and the view goes on. Then the machine's server is killed, which
/// closes connections where a sleeping one is silent, and started again.
#[test]
#[serial]
fn a_machine_that_stops_takes_only_its_own_pane_with_it() {
    run(async {
        let mut nodes = Nodes::start();
        let Workspace {
            cluster_id,
            left,
            right,
        } = Workspace::create(&nodes, 1, 2).await;
        let mut attached = nodes.attach(&cluster_id).await;
        attached.wait(&left, "ready:left").await;
        attached.wait(&right, "ready:right").await;

        nodes.sleep(2);
        let start = Instant::now();
        assert!(!attached.try_line(right.execution, "early").await);
        let took = start.elapsed();
        assert!(took < Duration::from_secs(10), "giving up took {took:?}");
        attached.wait(&right, "may not have arrived").await;
        assert!(attached.try_line(left.execution, "going on").await);
        attached.wait(&left, "SEEN:GOING ON").await;
        nodes.wake(2);
        attached.wait(&right, "ready:right").await;
        attached.answers(&right, "awake").await;
        println!("{}", attached.screen(&right));

        // It may lead the cluster since it woke, and then the key waits for the next leader.
        let led = nodes.leader().await == 2;
        nodes.hosts[2].env.kill();
        attached.unreachable(&right, "node-c").await;
        attached.refuses(&right, "kept", 1).await;
        if led {
            attached.arrives(&left, "alone").await;
        } else {
            attached.answers(&left, "alone").await;
        }
        nodes.hosts[2].env.restart();
        // The program ended with its server: what the machine says of it takes the notice's
        // place.
        attached
            .apply_until(PUSH_DEADLINE, "the restarted machine answers", |state| {
                !screen_of(state, &right).contains("unreachable")
            })
            .await;
        println!("{}", attached.screen(&right));
        attached.answers(&left, "last").await;
        attached.session.detach().await.expect("detach");
    });
}

/// The machine at 2 leads the cluster when `stop` ends it: a pane of another machine loses no key
/// while the next leader is chosen, though nothing was typed there before.
fn a_leader_goes_away(stop: impl FnOnce(&mut Nodes)) {
    run(async {
        let mut nodes = Nodes::start();
        let Workspace {
            cluster_id,
            left,
            right,
        } = Workspace::create(&nodes, 1, 2).await;
        nodes.make_leader(2).await;
        let mut attached = nodes.attach(&cluster_id).await;
        attached.wait(&left, "ready:left").await;
        attached.wait(&right, "ready:right").await;
        stop(&mut nodes);
        attached.arrives(&left, "alone").await;
        attached.unreachable(&right, "node-c").await;
        attached.arrives(&left, "still").await;
        attached.session.detach().await.expect("detach");
    });
}

/// Its connections close.
#[test]
#[serial]
fn a_leader_that_stops_costs_the_other_panes_no_key() {
    a_leader_goes_away(|nodes| nodes.hosts[2].env.kill());
}

/// Its connections stay open, and nobody answers on them.
#[test]
#[serial]
fn a_leader_that_falls_asleep_costs_the_other_panes_no_key() {
    a_leader_goes_away(|nodes| nodes.sleep(2));
}

/// Without a quorum a healthy pane is followed on, but nobody can let input through to it: the
/// pane says so over its screen, the view goes on, and typing works again with the quorum.
#[test]
#[serial]
fn a_healthy_pane_says_that_input_did_not_reach_it() {
    run(async {
        let mut nodes = Nodes::start();
        let Workspace {
            cluster_id,
            left,
            right,
        } = Workspace::create(&nodes, 0, 1).await;
        let mut attached = nodes.attach(&cluster_id).await;
        attached.wait(&left, "ready:left").await;
        attached.wait(&right, "ready:right").await;
        attached.answers(&left, "before").await;

        nodes.sleep(1);
        nodes.sleep(2);
        attached.unreachable(&right, "node-b").await;
        // The lease that lets input through lasts a while.
        let deadline = Instant::now() + PUSH_DEADLINE;
        while attached.try_line(left.execution, "early").await {
            assert!(Instant::now() < deadline, "input still arrives");
            switchy_async::time::sleep(Duration::from_millis(200)).await;
        }
        attached.wait(&left, "Input may not have arrived").await;
        let screen = attached.screen(&left);
        println!("{screen}");
        assert!(screen.contains("SEEN:BEFORE"), "its screen stays: {screen}");
        let start = Instant::now();
        assert!(!attached.try_line(left.execution, "lost").await);
        let took = start.elapsed();
        assert!(took < AT_ONCE, "the next input is given up after {took:?}");

        nodes.wake(1);
        nodes.wake(2);
        attached.wait(&right, "ready:right").await;
        while !attached.try_line(left.execution, "after").await {
            assert!(Instant::now() < deadline + PUSH_DEADLINE, "input arrives");
            // It is refused at once while an earlier one may still arrive.
            switchy_async::time::sleep(Duration::from_millis(200)).await;
        }
        attached.wait(&left, "SEEN:AFTER").await;
        let screen = attached.screen(&left);
        assert!(!screen.contains("may not have arrived"), "{screen}");
        attached.session.detach().await.expect("detach");
    });
}

/// The keys of the tab commands show the other tabs, in a terminal.
#[test]
#[serial]
fn tab_keys_show_the_other_tab() {
    run(async {
        let nodes = Nodes::start();
        let Workspace { cluster_id, .. } = Workspace::create(&nodes, 0, 1).await;
        add_tab(&nodes, 1, "second").await;
        let target = format!("cluster://{cluster_id}/{WORKSPACE}");
        let mut terminal = nodes.hosts[0].terminal("tabs", &["attach", &target]);
        terminal.wait_text("ready:left", PUSH_DEADLINE);
        for (key, bytes, shown, hidden) in [
            (
                "ctrl+right",
                &b"\x1b[1;5C"[..],
                "ready:second",
                "ready:left",
            ),
            ("ctrl+left", b"\x1b[1;5D", "ready:left", "ready:second"),
            ("alt+2", b"\x1b2", "ready:second", "ready:left"),
            ("alt+1", b"\x1b1", "ready:left", "ready:second"),
        ] {
            let selected = |screen: &str| screen.contains(shown) && !screen.contains(hidden);
            // While the cluster has no leader a selection fails, and the tab before stays.
            for _ in 0..4 {
                terminal.send(bytes);
                let over = Instant::now() + SELECTION_OVER;
                while !selected(&terminal.text()) && Instant::now() < over {
                    terminal.pump(Duration::from_millis(50));
                }
                if selected(&terminal.text()) {
                    break;
                }
            }
            terminal.wait_screen(key, Duration::ZERO, selected);
        }
        println!("{}", terminal.text());
    });
}
