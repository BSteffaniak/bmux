//! Every tab command that takes `--session` acts within that session, and every
//! pane command that takes `--tab` in that tab, run from a shell against a server
//! that runs live programs: the others keep their tabs, panes and processes, and
//! one that is unknown or ambiguous changes nothing.
#![cfg(all(unix, feature = "bundled-plugin-windows"))]

#[allow(dead_code)] // Shared process/path fixture supports other integration targets too.
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt as _;
use std::time::{Duration, Instant};

use bmux_client::BmuxClient;
use bmux_pane_runtime_plugin_api::attach_runtime_commands::{self, client as attach};
use bmux_pane_runtime_plugin_api::{
    attach_runtime_state, pane_runtime_commands::client as pane_commands, pane_runtime_state,
};
use bmux_sessions_plugin_api::sessions_state;
use bmux_workspaces_plugin_api::{
    workspaces_commands::client as workspaces, workspaces_state::WorkspaceSelector,
};
use switchy_uuid::Uuid;

/// Every command that takes `--session`, with its other arguments.
const IN_A_SESSION: [&[&str]; 6] = [
    &["new-tab"],
    &["list-tabs"],
    &["kill-tab", "active"],
    &["kill-tab", "other"],
    &["kill-all-tabs"],
    &["switch-tab", "active"],
];

/// Every command that takes `--tab`, with its other arguments.
const IN_A_TAB: [&[&str]; 12] = [
    &["focus-pane-in-direction", "--direction", "next"],
    &["split-pane", "--direction", "vertical"],
    &["resize-pane", "--direction", "increase"],
    &["zoom-pane"],
    &["list-floating-panes"],
    &["close-active-pane"],
    &["restart-pane"],
    &["swap-pane", "--direction", "next"],
    &["rotate-panes"],
    &["select-layout", "equal"],
    &["break-pane"],
    &["join-pane", "other"],
];

struct Fixture {
    server: support::ServerEnv,
    client: BmuxClient,
}

/// Which sessions exist, by id, and the process of each of their panes.
type Processes = BTreeMap<Uuid, BTreeMap<Uuid, u32>>;

impl Fixture {
    async fn start(label: &str) -> Self {
        let mut server = support::ServerEnv::new(label);
        // The program every pane runs until its terminal closes.
        let program = server.root().join("program");
        std::fs::write(&program, "#!/bin/sh\nwhile read -r line; do :; done\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        server.write_config(&format!(
            "[general]\ndefault_shell = {}\n[behavior]\npane_shell_integration = false\n",
            serde_json::to_string(&program.to_string_lossy()).unwrap(),
        ));
        server.start();
        let client = connect(&server).await;
        Self { server, client }
    }

    /// Run a command that must succeed, with nothing to say beside its output;
    /// what it printed.
    fn ok(&self, args: &[&str]) -> String {
        let output = self.server.run(args);
        support::assert_success(&output, &args.join(" "));
        let beside = String::from_utf8_lossy(&output.stderr);
        assert!(beside.is_empty(), "{args:?} wrote to stderr: {beside}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Run a command that must fail, naming `reason`.
    fn refused(&self, args: &[&str], reason: &str) {
        let output = self.server.run(args);
        assert!(!output.status.success(), "{args:?} was accepted");
        let said = support::combined_output(&output);
        assert!(said.contains(reason), "{args:?}: {said}");
    }

    /// Start a session of `name`, whose tab has that name; what runs in the tab.
    async fn session(&mut self, name: &str) -> Uuid {
        self.started(&["new-session", "--name", name]).await
    }

    /// What runs in the one tab that `command` makes.
    async fn started(&mut self, command: &[&str]) -> Uuid {
        let before = self.sessions().await;
        self.ok(command);
        let after = self.sessions().await;
        let new: Vec<_> = after.difference(&before).copied().collect();
        assert_eq!(new.len(), 1, "one new tab for {command:?}");
        new[0]
    }

    async fn sessions(&mut self) -> BTreeSet<Uuid> {
        sessions_state::client::list_sessions(&mut self.client)
            .await
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect()
    }

    /// Each session's panes and their processes, once every pane has one.
    async fn processes(&mut self) -> Processes {
        let until = Instant::now() + support::HANG_GUARD;
        loop {
            let mut processes: Processes = self
                .sessions()
                .await
                .into_iter()
                .map(|session| (session, BTreeMap::new()))
                .collect();
            let listed = pane_runtime_state::client::list_pane_processes(&mut self.client)
                .await
                .unwrap()
                .unwrap()
                .panes;
            if listed.iter().all(|pane| pane.pid.is_some()) {
                for pane in listed {
                    if let (Some(panes), Some(pid)) =
                        (processes.get_mut(&pane.session_id), pane.pid)
                    {
                        panes.insert(pane.pane_id, pid);
                    }
                }
                return processes;
            }
            assert!(Instant::now() < until, "panes without a process");
            switchy_async::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The names of the tabs `list-tabs` prints with `arguments`.
    fn tabs(&self, arguments: &[&str]) -> Vec<String> {
        let listed = self.ok(&[&["list-tabs", "--json"], arguments].concat());
        let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
        listed["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tab| tab["name"].as_str().unwrap().to_owned())
            .collect()
    }

    async fn focused(&mut self, session: Uuid) -> Uuid {
        pane_runtime_state::client::list_panes(&mut self.client, Some(session))
            .await
            .unwrap()
            .unwrap()
            .panes
            .into_iter()
            .find(|pane| pane.focused)
            .expect("a focused pane")
            .id
    }
}

async fn connect(server: &support::ServerEnv) -> BmuxClient {
    let endpoint = bmux_ipc::IpcEndpoint::UnixSocket(server.runtime_dir.join("server.sock"));
    BmuxClient::connect(&endpoint, support::HANG_GUARD, "tab-session-commands")
        .await
        .unwrap()
}

/// A client attached to one session, to read its layout.
struct Observer {
    client: BmuxClient,
    session: Uuid,
}

impl Observer {
    async fn attach(server: &support::ServerEnv, session: Uuid) -> Self {
        Self::attach_with(connect(server).await, session).await
    }

    /// Attach as the person whose command lines the fixture runs.
    async fn attach_mine(server: &support::ServerEnv, session: Uuid) -> Self {
        let id = std::fs::read_to_string(server.data_dir.join("runtime/principal-id")).unwrap();
        let principal = id.trim().parse().unwrap();
        let endpoint = bmux_ipc::IpcEndpoint::UnixSocket(server.runtime_dir.join("server.sock"));
        let client = BmuxClient::connect_with_principal(
            &endpoint,
            support::HANG_GUARD,
            "tab-session-commands",
            principal,
        )
        .await
        .unwrap();
        Self::attach_with(client, session).await
    }

    async fn attach_with(mut client: BmuxClient, session: Uuid) -> Self {
        let selector = attach_runtime_commands::SessionSelector {
            id: Some(session),
            name: None,
        };
        let grant = attach::attach_session(&mut client, selector, true)
            .await
            .unwrap()
            .unwrap();
        attach::attach_open(&mut client, session, grant.token)
            .await
            .unwrap()
            .unwrap();
        Self { client, session }
    }

    /// The session's split layout, and whether a pane is zoomed.
    async fn layout(&mut self) -> (serde_json::Value, bool) {
        let layout =
            attach_runtime_state::client::attach_layout_state(&mut self.client, self.session)
                .await
                .unwrap()
                .unwrap();
        let layout: serde_json::Value = serde_json::from_slice(&layout.encoded).unwrap();
        (
            layout["layout_root"].clone(),
            layout["zoomed"].as_bool().unwrap(),
        )
    }
}

fn alive(pid: u32) -> bool {
    let state = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8(state.stdout).unwrap();
    // One nobody reaped yet has ended.
    !state.trim().is_empty() && !state.trim().starts_with('Z')
}

fn assert_ends(processes: &BTreeMap<Uuid, u32>) {
    let until = Instant::now() + support::HANG_GUARD;
    while processes.values().copied().any(alive) {
        assert!(Instant::now() < until, "still running: {processes:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn killing_one_sessions_tabs_leaves_the_others_running() {
    let mut fixture = Fixture::start("tab-session-kill").await;
    let dev = fixture.session("dev").await;
    let other = fixture.session("other").await;
    // One in each session, by one name.
    let mut twins = Vec::new();
    for session in ["dev", "other"] {
        let new = ["new-tab", "--session", session, "--name", "twin"];
        twins.push(fixture.started(&new).await);
    }
    let before = fixture.processes().await;
    assert!(before.values().all(|panes| panes.len() == 1), "{before:?}");

    // Nothing changes for a session or a tab that is unknown, by name or id, or
    // one of two tabs with that name. Sessions cannot share one.
    let unknown = Uuid::new_v4().to_string();
    for command in IN_A_SESSION {
        for session in ["nowhere", unknown.as_str(), "twin"] {
            let reason = format!("there is no session '{session}'");
            fixture.refused(&[command, &["--session", session]].concat(), &reason);
        }
    }
    for command in IN_A_TAB {
        for (tab, reason) in [
            ("nowhere", "no tab is named 'nowhere'"),
            (unknown.as_str(), "no tab has the id"),
            ("twin", "tab name 'twin' is ambiguous"),
        ] {
            fixture.refused(&[command, &["--tab", tab]].concat(), reason);
        }
    }
    fixture.refused(&["new-session", "dev"], "there is a session named 'dev'");
    // Nor for arguments the command does not declare, also where no command
    // line parser saw them: a misspelled `--session` is not "no session".
    let run = ["plugin", "run", "bmux.tabs"];
    for (arguments, reason) in [
        (&["kill-all-tabs", "--sesion", "dev"][..], "'--sesion'"),
        (&["kill-all-tabs", "--sesion=dev"], "'--sesion'"),
        (&["kill-all-tabs", "-xdev"], "'-x'"),
        (&["kill-all-tabs", "dev"], "'dev'"),
        (&["kill-all-tabs", "--session"], "--session"),
        (
            &["kill-all-tabs", "-snowhere"],
            "there is no session 'nowhere'",
        ),
        (&["kill-tab", "--session", "dev"], "TARGET"),
    ] {
        fixture.refused(&[&run[..], arguments].concat(), reason);
    }
    // A shell has no active tab of its own.
    fixture.refused(&["kill-tab", "active"], "no active tab");
    // Another session's tab is not this session's.
    fixture.refused(&["kill-tab", "other", "--session", "dev"], "has no tab");
    assert_eq!(fixture.processes().await, before);

    // The option before the target; it tells the twins apart.
    fixture.ok(&["kill-tab", "--session", "dev", "twin"]);
    assert_ends(&before[&twins[0]]);
    let mut left = before.clone();
    left.remove(&twins[0]);
    assert_eq!(fixture.processes().await, left);

    // All of one, by name.
    fixture.ok(&["kill-all-tabs", "--session", "other"]);
    for tab in [other, twins[1]] {
        assert_ends(&before[&tab]);
        left.remove(&tab);
    }
    assert_eq!(fixture.processes().await, left);
    assert!(left.values().flat_map(BTreeMap::values).copied().all(alive));

    // The short option with its value attached, past the command line parser.
    let third = fixture.session("third").await;
    let third_processes = fixture.processes().await[&third].clone();
    fixture.ok(&[&run[..], &["kill-all-tabs", "-sthird"]].concat());
    assert_ends(&third_processes);

    // A whole session, by its id as `new-session` tells it.
    let said = fixture.ok(&["new-session", "fourth"]);
    let id = said.trim().strip_prefix("created session: ").unwrap();
    let mut fourth = fixture.processes().await;
    fourth.retain(|tab, _| !left.contains_key(tab));
    let killed = fixture.ok(&["kill-session", id]);
    assert_eq!(killed.trim(), format!("killed session: {id}"));
    fourth.values().for_each(assert_ends);
    fixture.refused(&["kill-session", "fourth"], "there is no such session");
    assert_eq!(fixture.processes().await, left);
    assert_eq!(left.keys().copied().collect::<Vec<_>>(), [dev]);
    assert!(left[&dev].values().copied().all(alive));

    // Without a session it still means every tab.
    fixture.ok(&["kill-all-tabs"]);
    assert_ends(&left[&dev]);
    fixture.server.finish();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn tab_commands_find_the_sessions_tab_and_workspace() {
    let mut fixture = Fixture::start("tab-session-tabs").await;
    let dev = fixture.session("dev").await;
    fixture.session("other").await;
    assert_eq!(fixture.tabs(&["--session", "dev"]), ["dev"]);
    let sessions = fixture.ok(&["session", "list", "--json"]);
    let sessions: serde_json::Value = serde_json::from_str(&sessions).unwrap();
    let mut sessions = sessions.as_array().unwrap().iter();
    let listed = sessions.find(|session| session["name"] == "dev").unwrap();
    let id = listed["id"].as_str().unwrap();
    assert_eq!(fixture.tabs(&["-s", id]), ["dev"]);

    // A session's tab is found, and gets company, in the workspace it is in.
    let listed = fixture.ok(&["list-tabs", "--json", "--session", "dev"]);
    let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
    let tab = listed["tabs"][0]["id"].as_str().unwrap().to_owned();
    // (Workspaces are a client's to make, so not through the shell.)
    workspaces::new_workspace(&mut fixture.client, Some("side".to_owned()))
        .await
        .unwrap()
        .unwrap();
    let side = WorkspaceSelector {
        id: None,
        name: Some("side".to_owned()),
    };
    workspaces::move_tab_to_workspace(&mut fixture.client, tab.parse().unwrap(), side)
        .await
        .unwrap()
        .unwrap();
    // `switch-tab` acts on an attached terminal. This one follows no selection,
    // so it already shows the tab.
    let view = Observer::attach_mine(&fixture.server, dev).await;
    let switched = fixture.ok(&["switch-tab", "active", "--session", "dev"]);
    assert!(switched.contains(&tab), "{switched}");
    let switched = fixture.ok(&["switch-tab", "dev", "--session", "dev"]);
    assert!(switched.contains(&tab), "{switched}");
    drop(view);
    fixture.ok(&["new-tab", "--session", "dev", "--name", "editor"]);
    let listed = fixture.ok(&["list-tabs", "--json"]);
    let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
    let mut tabs = listed["tabs"].as_array().unwrap().iter();
    let editor = tabs.find(|tab| tab["name"] == "editor").unwrap();
    assert_eq!(editor["workspace"], "side", "{listed}");

    // One left without a tab has none to list or kill, and can still be named
    // for a new one.
    fixture.session("bare").await;
    fixture.ok(&["kill-all-tabs", "--session", "bare"]);
    let before = fixture.processes().await;
    assert!(fixture.tabs(&["--session", "bare"]).is_empty());
    fixture.ok(&["kill-all-tabs", "--session", "bare"]);
    fixture.refused(&["kill-tab", "active", "--session", "bare"], "has no tab");
    assert_eq!(fixture.processes().await, before);
    fixture.ok(&["new-tab", "--session", "bare", "--name", "company"]);
    assert_eq!(fixture.tabs(&["--session", "bare"]), ["company"]);
    fixture.server.finish();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn pane_commands_act_in_their_tab() {
    let mut fixture = Fixture::start("tab-session-panes").await;
    let dev = fixture.session("dev").await;
    let other = fixture.session("other").await;
    let mut dev_view = Observer::attach(&fixture.server, dev).await;
    let mut other_view = Observer::attach(&fixture.server, other).await;
    // Two panes in the other session, so any command would show there.
    fixture.ok(&[
        "split-pane",
        "--direction",
        "vertical",
        "--tab",
        "other",
    ]);
    let first = fixture.focused(dev).await;
    let other_processes = fixture.processes().await[&other].clone();
    assert_eq!(other_processes.len(), 2);
    assert_eq!(fixture.processes().await[&dev].len(), 1);
    let other_layout = other_view.layout().await;
    let other_focus = fixture.focused(other).await;

    fixture.ok(&["split-pane", "--direction", "vertical", "--tab", "dev"]);
    let panes = fixture.processes().await[&dev].clone();
    assert_eq!(panes.len(), 2);
    let second = fixture.focused(dev).await;
    assert_ne!(first, second);

    let next = ["focus-pane-in-direction", "--direction", "next"];
    fixture.ok(&[&next[..], &["--tab", "dev"]].concat());
    assert_eq!(fixture.focused(dev).await, first);
    // The first pane is on the left, the second on the right.
    for (direction, pane) in [("right", second), ("right", second), ("left", first)] {
        let side = ["focus-pane-in-direction", "--direction", direction];
        fixture.ok(&[&side[..], &["--tab", "dev"]].concat());
        assert_eq!(fixture.focused(dev).await, pane, "{direction}");
        assert_eq!(fixture.focused(other).await, other_focus, "{direction}");
    }

    let (before, zoomed) = dev_view.layout().await;
    assert!(!zoomed);
    let grow = ["resize-pane", "--direction", "increase"];
    fixture.ok(&[&grow[..], &["--tab", &dev.to_string()]].concat());
    assert_ne!(dev_view.layout().await.0, before);

    fixture.ok(&["zoom-pane", "--tab", "dev"]);
    assert!(dev_view.layout().await.1);
    fixture.ok(&["zoom-pane", "--tab", "dev"]);
    assert!(!dev_view.layout().await.1);

    fixture.ok(&["restart-pane", "--tab", "dev"]);
    let restarted = fixture.processes().await[&dev].clone();
    assert_ne!(restarted[&first], panes[&first]);
    assert_eq!(restarted[&second], panes[&second]);

    fixture.ok(&["close-active-pane", "--tab", "dev"]);
    let left = fixture.processes().await[&dev].clone();
    assert_eq!(left, BTreeMap::from([(second, panes[&second])]));

    // A floating pane is listed for its own session only.
    let floating = pane_commands::create_floating_pane(
        &mut fixture.client,
        dev,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let floating = floating.pane_id.to_string();
    let listed = fixture.ok(&["list-floating-panes", "--tab", "dev"]);
    assert!(listed.contains(&floating), "{listed}");
    let listed = fixture.ok(&["list-floating-panes", "--tab", "other"]);
    assert!(!listed.contains(&floating), "{listed}");
    // Without a session every session's are listed, each with its own.
    let listed = fixture.ok(&["list-floating-panes"]);
    assert!(
        listed.contains(&format!("{floating} session={dev} ")),
        "{listed}"
    );
    // A shell has no active floating pane, and does not get another client's.
    fixture.refused(&["close-active-floating-pane"], "session");
    assert_eq!(fixture.ok(&["list-floating-panes"]), listed);

    // The other session saw none of it.
    assert_eq!(fixture.processes().await[&other], other_processes);
    assert_eq!(other_view.layout().await, other_layout);
    assert_eq!(fixture.focused(other).await, other_focus);
    drop((dev_view, other_view));
    fixture.server.finish();
}

/// Commands of the other plugins, and of bmux itself, say nothing beside their
/// output either: a plugin a command runs in its own process does without what
/// only a server has.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn everyday_commands_write_nothing_to_stderr() {
    let mut fixture = Fixture::start("tab-session-quiet").await;
    fixture.session("dev").await;
    for command in [
        &["list-sessions"][..],
        &["list-clients"],
        &["list-tabs"],
        #[cfg(feature = "bundled-plugin-recording")]
        &["recording", "list"],
        &["plugin", "list"],
        &["server", "status"],
        &["config", "path"],
        &["logs", "path"],
    ] {
        fixture.ok(command);
    }
    fixture.server.finish();
}
