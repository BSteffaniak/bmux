//! Replacing a dynamic plugin in a real server that keeps running.
//!
//! `examples/live-plugin` is packaged several times as editions that answer
//! differently. The server starts with one, then `host-plugins` moves it to
//! others while a client stays connected.
#![cfg(unix)]
#[cfg(feature = "bundled-plugin-playbook")]
#[path = "support/drive.rs"]
mod drive;
#[path = "support/packaging.rs"]
mod packaging;
#[cfg(feature = "bundled-plugin-snapshot")]
#[path = "support/saved_file.rs"]
mod saved_file;
#[cfg(feature = "bundled-plugin-snapshot")]
#[path = "support/snapshot.rs"]
mod snapshot;
#[allow(dead_code)] // Reuse isolated paths and binary selection only.
mod support;

use bmux_client::{BmuxClient, ServerEvent, StreamingBmuxClient};
use bmux_ipc::InvokeServiceKind;
use bmux_plugin_sdk::host_points::host_plugin_problems::PluginProblem;
use bmux_plugin_sdk::host_points::host_plugins_types::{Change, RunningPlugin};
use bmux_plugin_sdk::host_points::{
    host_events_commands, host_plugin_problems, host_plugin_settings, host_plugins_commands,
    host_plugins_events, host_plugins_state,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PLUGIN: &str = "example.live";
/// Reloads whose memory is measured.
const RELOADS: usize = 20;

/// Package `edition` of the live plugin and keep a copy of its library: every
/// edition builds to the same path.
fn package(edition: &str, into: &Path) -> PathBuf {
    let built = build(edition, None);
    let extension = built.extension().expect("library extension");
    let library = into
        .join(format!("live-{edition}"))
        .with_extension(extension);
    std::fs::copy(&built, &library).expect("keep edition");
    library
}

/// Build `edition`; with an `install_root`, install it there and return its
/// directory instead of the library.
fn build(edition: &str, install_root: Option<&Path>) -> PathBuf {
    build_component(edition, "backend", install_root)
}

fn build_component(edition: &str, component: &str, install_root: Option<&Path>) -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("examples/live-plugin/Cargo.toml");
    packaging::package_plugin_component_with(
        &manifest,
        &format!("live-{edition}"),
        component,
        &[("BMUX_LIVE_PLUGIN_EDITION", edition)],
        install_root,
    )
}

/// A server whose config selects the live plugin by one manifest path, whose
/// content the test changes.
struct Fixture {
    server: support::ServerEnv,
    manifest: PathBuf,
    editions: PathBuf,
    config: String,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let server = support::ServerEnv::new(label);
        let editions = server.root().join("plugins").join(PLUGIN);
        std::fs::create_dir_all(&editions).expect("create plugin dir");
        let manifest = editions.join("plugin.toml");
        let config = format!(
            "[plugins.sources.\"{PLUGIN}\"]\nsource = \"dynamic\"\nmanifest = {:?}\n",
            manifest.display().to_string()
        );
        server.write_config(&config);
        Self {
            server,
            manifest,
            editions,
            config,
        }
    }

    /// Save the configuration with this label for the plugin.
    fn label(&self, label: &str) {
        self.server
            .write_config(&format!("{}{}", self.config, labelled(label)));
    }

    /// Make `edition` the installed one.
    fn install(&self, edition: &Path) {
        std::fs::write(&self.manifest, packaging::sidecar(edition)).expect("write sidecar");
    }

    /// Sessions with a shell that starts fast and reads nothing of its user's.
    fn with_quiet_shells(&mut self) {
        self.server.isolate_shell_config();
        self.server.write_config(&format!(
            "{}[general]\ndefault_shell = \"/bin/sh\"\n",
            self.config
        ));
    }

    async fn connect(&self, name: &str) -> BmuxClient {
        connect(&self.server, name).await
    }
}

fn labelled(label: &str) -> String {
    format!("[plugins.settings.\"{PLUGIN}\"]\nlabel = {label:?}\n")
}

/// Make the parts of the plugin in `directories` the selected version, or
/// none.
fn select(root: &Path, directories: &[PathBuf], compatibility: &str) {
    select_of(PLUGIN, root, directories, compatibility);
}

fn select_of(plugin: &str, root: &Path, directories: &[PathBuf], compatibility: &str) {
    let installed = bmux_plugin::discover_installed_artifacts(root).expect("installed artifacts");
    let mut current: Option<bmux_plugin::SelectedVersion> = None;
    for directory in directories {
        let artifact = installed
            .iter()
            .find(|artifact| artifact.directory.file_name() == directory.file_name())
            .expect("installed edition");
        let name = directory.file_name().expect("artifact name");
        current
            .get_or_insert_with(|| bmux_plugin::SelectedVersion {
                version: artifact.version.clone(),
                components: bmux_plugin::SelectedComponents::default(),
                origin: None,
                compatibility: Some(compatibility.to_string()),
                only: None,
            })
            .components
            .set(artifact.component, name.to_string_lossy().into_owned());
    }
    let selection = bmux_plugin::PluginSelection {
        format: bmux_plugin::PLUGIN_SELECTION_FORMAT,
        plugin_id: plugin.to_string(),
        current,
        previous: None,
        staged: None,
    };
    let path = root.join(plugin).join(bmux_plugin::PLUGIN_SELECTION_FILE);
    std::fs::write(path, serde_json::to_vec(&selection).unwrap()).expect("select version");
}

async fn connect(server: &support::ServerEnv, name: &str) -> BmuxClient {
    let endpoint = server.endpoint();
    BmuxClient::connect(&endpoint, support::HANG_GUARD, name)
        .await
        .expect("connect")
}

async fn invoke<Q: serde::Serialize, R: serde::de::DeserializeOwned>(
    client: &mut BmuxClient,
    (capability, kind, interface, operation): (&str, InvokeServiceKind, &str, &str),
    payload: &Q,
) -> Result<R, String> {
    let bytes = bmux_plugin_sdk::encode_service_message(payload).expect("encode request");
    let response = switchy_async::time::timeout(
        support::HANG_GUARD,
        client.invoke_service_raw(capability, kind, interface, operation, bytes),
    )
    .await
    .unwrap_or_else(|_| panic!("{interface}/{operation} never completed"))
    .map_err(|error| format!("{error:#}"))?;
    Ok(bmux_plugin_sdk::decode_service_message(&response).expect("decode response"))
}

async fn sync(client: &mut BmuxClient, reload: bool) -> Change {
    try_sync(client, reload).await.expect("sync")
}

async fn try_sync(client: &mut BmuxClient, reload: bool) -> Result<Change, String> {
    invoke(
        client,
        (
            "bmux.plugins.manage",
            InvokeServiceKind::Command,
            host_plugins_commands::INTERFACE_ID_STR,
            host_plugins_commands::OP_SYNC.as_str(),
        ),
        &host_plugins_commands::client::SyncRequest {
            plugin_id: PLUGIN.to_string(),
            reload,
        },
    )
    .await
}

async fn problems(client: &mut BmuxClient) -> Vec<PluginProblem> {
    invoke(
        client,
        (
            "bmux.plugins.read",
            InvokeServiceKind::Query,
            host_plugin_problems::INTERFACE_ID_STR,
            host_plugin_problems::OP_PROBLEMS.as_str(),
        ),
        &(),
    )
    .await
    .expect("plugin problems")
}

async fn running(client: &mut BmuxClient) -> Vec<RunningPlugin> {
    invoke(
        client,
        (
            "bmux.plugins.read",
            InvokeServiceKind::Query,
            host_plugins_state::INTERFACE_ID_STR,
            host_plugins_state::OP_RUNNING.as_str(),
        ),
        &(),
    )
    .await
    .expect("running plugins")
}

async fn edition(client: &mut BmuxClient) -> Result<String, String> {
    invoke(
        client,
        (
            "example.live.use",
            InvokeServiceKind::Query,
            "live-state/v1",
            "edition",
        ),
        &(),
    )
    .await
}

/// Wait until the server's part of the plugin uses `label`.
async fn label_becomes(client: &mut BmuxClient, label: &str) {
    switchy_async::time::timeout(support::HANG_GUARD, async {
        while label_now(client).await != label {
            switchy_async::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the label never became {label}"));
}

async fn label_now(client: &mut BmuxClient) -> String {
    let operation = (
        "example.live.use",
        InvokeServiceKind::Query,
        "live-state/v1",
        "label",
    );
    invoke(client, operation, &()).await.expect("label")
}

/// Wait until the plugin is among those that did not take their settings:
/// whether it still runs, and why it did not.
async fn refusal(client: &mut BmuxClient) -> (bool, String) {
    switchy_async::time::timeout(support::HANG_GUARD, async {
        loop {
            let refused = host_plugin_settings::client::refused(client)
                .await
                .expect("refused settings");
            if let Some(refused) = refused.into_iter().find(|refused| refused.id == PLUGIN) {
                return (refused.runs, refused.reason);
            }
            switchy_async::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a refusal")
}

async fn bump(client: &mut BmuxClient) -> u64 {
    invoke(
        client,
        (
            "example.live.use",
            InvokeServiceKind::Command,
            "live-commands/v1",
            "bump",
        ),
        &(),
    )
    .await
    .expect("bump")
}

#[derive(serde::Serialize)]
struct ChangePlugins {
    plugin_id: &'static str,
}

#[derive(serde::Serialize)]
struct Hold {
    millis: u64,
}

/// The next payload of `kind` that `ready` accepts.
async fn event(
    client: &mut StreamingBmuxClient,
    wanted: &str,
    ready: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    switchy_async::time::timeout(support::HANG_GUARD, async {
        loop {
            let received = client.event_receiver().recv().await.expect("event stream");
            if let ServerEvent::PluginBusEvent { kind, payload } = received
                && kind == wanted
            {
                let value = serde_json::from_slice(&payload).expect("JSON event");
                if ready(&value) {
                    return value;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no matching {wanted} event"))
}

/// macOS lets only its own `ps` read another process's memory use, and PATH may
/// find another; `NixOS` has one only in PATH.
const PS: &str = if cfg!(target_os = "macos") {
    "/bin/ps"
} else {
    "ps"
};

/// The server's resident memory in KiB.
fn resident_kib(pid: u32) -> u64 {
    let output = std::process::Command::new(PS)
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .expect("run ps");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("resident size")
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_server_replaces_and_restores_a_plugin() {
    let mut fixture = Fixture::new("live-plugin");
    let one = package("one", &fixture.editions);
    let two = package("two", &fixture.editions);
    let broken = package("broken", &fixture.editions);
    fixture.install(&one);
    fixture.server.start();
    let mut client = fixture.connect("live-plugin-test").await;
    let mut watcher =
        StreamingBmuxClient::from_client(fixture.connect("live-plugin-watcher").await).unwrap();
    watcher.enable_event_push().await.unwrap();

    assert_eq!(edition(&mut client).await.unwrap(), "one");
    assert_eq!(bump(&mut client).await, 1);
    assert_eq!(bump(&mut client).await, 2);
    assert_eq!(sync(&mut client, false).await, Change::Unchanged);

    // A call under way finishes on the instance that took it.
    let mut holder = fixture.connect("live-plugin-holder").await;
    let held = switchy_async::task::spawn(async move {
        invoke::<_, String>(
            &mut holder,
            (
                "example.live.use",
                InvokeServiceKind::Command,
                "live-commands/v1",
                "hold",
            ),
            &Hold { millis: 1500 },
        )
        .await
    });
    switchy_async::time::sleep(Duration::from_millis(300)).await;
    fixture.install(&two);
    assert_eq!(sync(&mut client, false).await, Change::Replaced);
    assert_eq!(held.await.unwrap().unwrap(), "one");
    assert_eq!(edition(&mut client).await.unwrap(), "two");
    assert_eq!(bump(&mut client).await, 1, "a fresh instance");
    assert!(
        fixture.server.server_output().contains("live: one is gone"),
        "the replaced instance was dropped"
    );

    // Clients that were attached all along hear that the set of plugins
    // changed, and then what the new instance publishes.
    event(
        &mut watcher,
        host_plugins_events::STATE_KIND.as_str(),
        |set| {
            set["revision"]
                .as_u64()
                .is_some_and(|revision| revision >= 1)
        },
    )
    .await;
    event(&mut watcher, "example.live/live-events", |counted| {
        counted["edition"] == "two" && counted["value"] == 1
    })
    .await;

    // The server's commands reach the new instance too.
    let ran: bmux_plugin_sdk::PluginCliCommandResponse = invoke(
        &mut client,
        (
            bmux_plugin_sdk::CORE_CLI_COMMAND_CAPABILITY,
            InvokeServiceKind::Command,
            bmux_plugin_sdk::CORE_CLI_COMMAND_INTERFACE_V1,
            bmux_plugin_sdk::CORE_CLI_COMMAND_RUN_PLUGIN_OPERATION_V1,
        ),
        &bmux_plugin_sdk::PluginCliCommandRequest::new(PLUGIN.into(), "edition".into(), Vec::new()),
    )
    .await
    .unwrap();
    assert_eq!(ran.exit_code, 0, "{ran:?}");

    // An edition that does not start leaves the one before it running.
    fixture.install(&broken);
    let change = sync(&mut client, false).await;
    assert!(
        matches!(&change, Change::RolledBack { error } if error.contains("does not start")),
        "{change:?}"
    );
    assert_eq!(edition(&mut client).await.unwrap(), "two");
    assert!(
        running(&mut client)
            .await
            .iter()
            .any(|plugin| plugin.id == PLUGIN && plugin.live_reload)
    );

    // Each reload keeps one more library image and nothing else.
    fixture.install(&two);
    let pid = fixture.server.server_pid().expect("server pid");
    assert_eq!(sync(&mut client, true).await, Change::Replaced);
    let before = resident_kib(pid);
    for _ in 0..RELOADS {
        assert_eq!(sync(&mut client, true).await, Change::Replaced);
        assert_eq!(bump(&mut client).await, 1);
    }
    let after = resident_kib(pid);
    let per_reload = after.saturating_sub(before) / RELOADS as u64;
    println!(
        "resident memory: {before} KiB, {after} KiB after {RELOADS} reloads ({per_reload} KiB each)"
    );
    let gone = fixture
        .server
        .server_output()
        .matches("live: two is gone")
        .count();
    assert!(
        gone > RELOADS,
        "every replaced instance was dropped: {gone}"
    );

    drop((client, watcher));
    fixture.server.finish();
}

/// A plugin that gains an event handler in a running server gets events from
/// then on, and only plugins with a handler do: what an event costs does not
/// grow with the number of plugins.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_plugins_that_handle_events_get_them() {
    let mut fixture = Fixture::new("live-plugin-events");
    fixture.server.isolate_shell_config();
    let one = package("one", &fixture.editions);
    let listening = package("listening", &fixture.editions);
    fixture.install(&one);
    fixture.server.start_with(|command| {
        command.env("BMUX_LOG_LEVEL", "debug");
    });
    let mut client = fixture.connect("live-plugin-test").await;
    support::assert_success(
        &fixture.server.run(&["session", "new", "before"]),
        "create session",
    );

    fixture.install(&listening);
    assert_eq!(sync(&mut client, false).await, Change::Replaced);
    support::assert_success(
        &fixture.server.run(&["session", "new", "after"]),
        "create session",
    );
    for event in ["server_starting", "server_started", "session_created"] {
        let heard = format!("live: listening heard bmux.core/{event}");
        switchy_async::time::timeout(support::HANG_GUARD, async {
            while !fixture.server.server_output().contains(&heard) {
                switchy_async::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("not seen: {heard}"));
    }

    let log = fixture.server.server_output_and_logs();
    let deliveries: Vec<_> = log
        .lines()
        .filter(|line| line.contains("plugin event dispatch started"))
        .collect();
    assert!(!deliveries.is_empty(), "the log names every delivery");
    let needless: Vec<_> = deliveries
        .iter()
        .filter(|line| !line.contains("bmux.pane_runtime") && !line.contains(PLUGIN))
        .collect();
    assert!(needless.is_empty(), "{needless:#?}");
    drop(client);
    fixture.server.finish();
}

/// Changing which plugins run is for the owner, and for what the host was built with. What a plugin
/// declares that it needs does not change that.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_installed_plugin_cannot_change_which_plugins_run() {
    const OTHER: &str = "example.hello";
    let mut fixture = Fixture::new("live-plugin-asks");
    let one = package("one", &fixture.editions);
    fixture.install(&one);
    fixture.server.start();
    let mut client = fixture.connect("live-plugin-test").await;
    let runs = |plugins: Vec<RunningPlugin>| plugins.iter().any(|plugin| plugin.id == OTHER);
    // What there is to change: a plugin installed meanwhile, which starts once somebody asks.
    let root = fixture.server.data_dir.join("installed-plugins");
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("examples/hello-plugin/Cargo.toml");
    let other =
        packaging::package_plugin_component_with(&manifest, "hello", "backend", &[], Some(&root));
    select_of(OTHER, &root, &[other], bmux_plugin::HOST_BUILD);
    assert!(!runs(running(&mut client).await));
    let asked: Result<String, String> = invoke(
        &mut client,
        (
            "example.live.use",
            InvokeServiceKind::Command,
            "live-commands/v1",
            "change-plugins",
        ),
        &ChangePlugins { plugin_id: OTHER },
    )
    .await;
    let started = runs(running(&mut client).await);
    let refusal = asked.expect_err(&format!("a plugin did that; {OTHER} runs: {started}"));
    assert!(
        refusal.contains("may not change which plugins run"),
        "{refusal}"
    );
    assert!(!started);
    let change: Change = invoke(
        &mut client,
        (
            "bmux.plugins.manage",
            InvokeServiceKind::Command,
            host_plugins_commands::INTERFACE_ID_STR,
            host_plugins_commands::OP_SYNC.as_str(),
        ),
        &host_plugins_commands::client::SyncRequest {
            plugin_id: OTHER.to_string(),
            reload: false,
        },
    )
    .await
    .expect("the owner's client may");
    assert_eq!(change, Change::Started);
    assert!(runs(running(&mut client).await));
    drop(client);
    fixture.server.finish();
}

/// The marketplace takes what its command line asks a server, maybe another machine's, for a
/// person's wish. So another plugin may not have it ask, whether directly, through a command that
/// runs commands, or by a call that a person could make; a person may.
#[cfg(feature = "bundled-plugin-marketplace")]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_installed_plugin_cannot_have_the_marketplace_ask_for_it() {
    const SERVICE: [&str; 3] = ["bmux.marketplace", "marketplace-state/v1", "installed"];
    let mut fixture = Fixture::new("live-plugin-for-a-person");
    let one = package("one", &fixture.editions);
    fixture.install(&one);
    fixture.server.start();
    let outcome = |args: &[&str]| {
        let output = fixture.server.run(args);
        let said = [output.stdout, output.stderr].concat();
        let said = String::from_utf8_lossy(&said).into_owned();
        (output.status.success(), said)
    };
    let invoke = [&["plugin", "invoke"][..], &SERVICE].concat();
    let listing = ["bmux.marketplace", "installed"];
    for person in [&invoke[..], &[&["plugin", "run"][..], &listing].concat()] {
        let (done, said) = outcome(person);
        assert!(done && !said.contains("not-allowed"), "{person:?}: {said}");
    }
    let listings = [
        "search x",
        "info x",
        "installed",
        "repository-list",
        "update",
    ];
    let listings = listings.map(|command| format!("bmux.marketplace {command}"));
    let through = listings[2].clone();
    let mut done_for_it = Vec::new();
    let mut refused = |line: &str, refusal: &str| {
        let (done, said) = outcome(&["plugin", "run", PLUGIN, "pass-on", "--line", line]);
        let refused = said.replace('_', "-").to_lowercase().contains(refusal);
        if !refused {
            done_for_it.push(format!("{line}: {done} {said}"));
        }
    };
    for line in &listings {
        refused(line, "run this yourself");
    }
    refused(
        &format!("bmux.plugin_cli run {through}"),
        "run this yourself",
    );
    let call = SERVICE.join(" ");
    for line in [
        format!("invoke {call}"),
        format!("bmux.plugin_cli invoke {call}"),
    ] {
        refused(&line, "not-allowed");
    }
    assert!(done_for_it.is_empty(), "{done_for_it:#?}");
    fixture.server.finish();
}

/// The kinds of the host events that a `listening` plugin named, in order.
fn heard(server: &support::ServerEnv) -> Vec<String> {
    let output = server.server_output();
    output
        .lines()
        .filter_map(|line| line.strip_prefix("live: listening heard bmux.core/"))
        .map(str::to_owned)
        .collect()
}

async fn until_heard(server: &support::ServerEnv, kind: &str) {
    switchy_async::time::timeout(support::HANG_GUARD, async {
        while !heard(server).iter().any(|heard| heard == kind) {
            switchy_async::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{kind} is not among {:?}", heard(server)));
}

/// A server that starts tells its plugins so before anything else, also when it
/// restores sessions and a client is waiting at the door.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_hears_that_the_server_started_before_anything_else() {
    let mut fixture = Fixture::new("live-plugin-order");
    fixture.server.isolate_shell_config();
    let listening = package("listening", &fixture.editions);
    fixture.install(&listening);
    for name in ["first", "restored"] {
        fixture.server.start();
        support::assert_success(
            &fixture.server.run(&["session", "new", name]),
            "create session",
        );
        until_heard(&fixture.server, "session_created").await;
        let heard = heard(&fixture.server);
        assert_eq!(heard[..2], ["server_starting", "server_started"]);
        let starts = heard.iter().filter(|kind| kind.starts_with("server_start"));
        assert_eq!(starts.count(), 2, "each once: {heard:?}");
        if name == "first" {
            fixture.server.stop();
        }
    }
    fixture.server.finish();
}

/// Every session a server restored is there when its plugins hear that it
/// started, however many: nothing else tells of them.
#[cfg(feature = "bundled-plugin-snapshot")]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_reads_what_was_restored_when_the_server_started() {
    restored_at_the_start(3).await;
}

/// The same with more of them than events wait for a plugin.
#[cfg(feature = "bundled-plugin-snapshot")]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_reads_what_was_restored_when_that_is_a_lot() {
    restored_at_the_start(300).await;
}

#[cfg(feature = "bundled-plugin-snapshot")]
async fn restored_at_the_start(sessions: usize) {
    let mut fixture = Fixture::new("live-plugin-restore");
    let listening = package("listening", &fixture.editions);
    fixture.with_quiet_shells();
    fixture.install(&listening);
    fixture.server.start();
    let mut client = fixture.connect("live-plugin-test").await;
    create_sessions(&mut client, sessions).await;
    until_known(&fixture.server, sessions).await;
    drop(client);
    fixture.server.stop();

    fixture.server.start();
    let all = format!("knows {sessions} sessions");
    until_said(&fixture.server, &all).await;
    let told = said(&fixture.server);
    let start = [
        "heard bmux.core/server_starting",
        "heard bmux.core/server_started",
        &all,
    ];
    assert_eq!(told[..3], start, "{told:?}");

    // One that takes its place later hears of the start, too.
    let mut client = fixture.connect("live-plugin-test").await;
    assert_eq!(sync(&mut client, true).await, Change::Replaced);
    switchy_async::time::timeout(support::HANG_GUARD, async {
        while said(&fixture.server)
            .windows(3)
            .filter(|told| **told == start)
            .count()
            < 2
        {
            switchy_async::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("not read again: {:?}", said(&fixture.server)));
    drop(client);
    fixture.server.finish();
}

/// Plugins read again what a restore brought back while the server runs, once
/// for each restore. One that is refused, or has no file to restore from,
/// changed nothing.
#[cfg(feature = "bundled-plugin-snapshot")]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_reads_again_what_a_running_server_restored() {
    use bmux_sessions_plugin_api::{sessions_commands, sessions_state::SessionSelector};
    let mut fixture = Fixture::new("live-plugin-restored");
    let listening = package("listening", &fixture.editions);
    fixture.with_quiet_shells();
    let config = fixture.server.config_dir.join("bmux.toml");
    let quiet = std::fs::read_to_string(&config).expect("config");
    // Nothing is saved but when the test asks for it.
    fixture.server.write_config(&format!(
        "{quiet}[plugins.settings.\"bmux.snapshot\"]\ndebounce-ms = 600000\n"
    ));
    fixture.install(&listening);
    fixture.server.start();
    let mut client = fixture.connect("live-plugin-test").await;
    let times = |line: &str| {
        let said = said(&fixture.server);
        said.iter().filter(|said| *said == line).count()
    };
    let _ = fixture.server.run(&["server", "restore", "--yes"]);
    create_sessions(&mut client, 3).await;
    until_known(&fixture.server, 3).await;
    assert_eq!(times("missed 0"), 0);
    support::assert_success(&fixture.server.run(&["server", "save"]), "save");
    let kept = saved_file::kept_file(&fixture.server);
    let created = times("heard bmux.core/session_created");

    let end = async |client: &mut BmuxClient, name: &str| {
        let selector = SessionSelector {
            id: None,
            name: Some(name.to_owned()),
        };
        sessions_commands::client::kill_session(client, selector, true)
            .await
            .expect("answer")
            .expect("end a session");
    };
    for (damaged, there) in [(false, 3), (true, 1)] {
        end(&mut client, "s1").await;
        end(&mut client, "s2").await;
        until_known(&fixture.server, 1).await;
        // What ended has left the saved file.
        saved_file::put_back(&fixture.server, &kept).await;
        if damaged {
            snapshot::damage(&saved_file::snapshot_file(&fixture.server), "s2");
        }
        let restored = fixture.server.run(&["server", "restore", "--yes"]);
        assert_eq!(restored.status.success(), !damaged, "{restored:?}");
        until_known(&fixture.server, there).await;
        assert_eq!(times("missed 0"), 1);
    }
    // They are not new.
    assert_eq!(times("heard bmux.core/session_created"), created);

    support::assert_success(&fixture.server.run(&["session", "new", "later"]), "create");
    until_known(&fixture.server, 2).await;
    // One that starts afterwards knows what is there, and is told nothing of it.
    assert_eq!(sync(&mut client, true).await, Change::Replaced);
    switchy_async::time::timeout(support::HANG_GUARD, async {
        while times("heard bmux.core/server_started") < 2 {
            switchy_async::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the new instance hears of the start");
    until_known(&fixture.server, 2).await;
    assert_eq!(times("missed 0"), 1);
    drop(client);
    fixture.server.finish();
}

/// An installed plugin may not make all others read again.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_owner_and_what_the_host_was_built_with_tell_that_state_was_replaced() {
    let mut fixture = Fixture::new("live-plugin-replaced");
    let listening = package("listening", &fixture.editions);
    fixture.with_quiet_shells();
    fixture.install(&listening);
    fixture.server.start();
    let mut client = fixture.connect("live-plugin-test").await;
    until_known(&fixture.server, 0).await;
    let refused = invoke::<_, ()>(
        &mut client,
        (
            "example.live.use",
            InvokeServiceKind::Command,
            "live-commands/v1",
            "tell-others",
        ),
        &(),
    )
    .await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| format!("{error:?}").contains("may not tell")),
        "{refused:?}"
    );
    host_events_commands::client::state_replaced(&mut client)
        .await
        .expect("the owner may");
    until_said(&fixture.server, "missed 0").await;
    let said = said(&fixture.server);
    assert_eq!(said.iter().filter(|line| *line == "missed 0").count(), 1);
    drop(client);
    fixture.server.finish();
}

#[cfg(feature = "bundled-plugin-snapshot")]
async fn create_sessions(client: &mut BmuxClient, count: usize) {
    use bmux_sessions_plugin_api::sessions_commands;
    for number in 0..count {
        sessions_commands::client::new_session(client, Some(format!("s{number}")))
            .await
            .expect("answer")
            .expect("session");
    }
}

/// What the `listening` plugin of this server's log said, in order.
fn said(server: &support::ServerEnv) -> Vec<String> {
    let output = server.server_output();
    output
        .lines()
        .filter_map(|line| line.strip_prefix("live: listening "))
        .map(str::to_owned)
        .collect()
}

async fn until_said(server: &support::ServerEnv, line: &str) {
    switchy_async::time::timeout(support::HANG_GUARD, async {
        while !said(server).iter().any(|said| said == line) {
            switchy_async::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{line} is not among {:?}", said(server)));
}

/// Wait until the plugin last read that there are `sessions`.
async fn until_known(server: &support::ServerEnv, sessions: usize) {
    let all = format!("knows {sessions} sessions");
    switchy_async::time::timeout(support::HANG_GUARD, async {
        while said(server).iter().rfind(|line| line.starts_with("knows ")) != Some(&all) {
            switchy_async::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("not {all}: {:?}", said(server)));
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_that_does_not_stop_is_not_replaced() {
    let mut fixture = Fixture::new("live-plugin-stuck");
    fixture.server.teardown_timeout_secs = Some(2);
    let stuck = package("stuck", &fixture.editions);
    let one = package("one", &fixture.editions);
    fixture.install(&stuck);
    fixture.server.start();
    let mut client = fixture.connect("live-plugin-test").await;
    assert_eq!(edition(&mut client).await.unwrap(), "stuck");

    fixture.install(&one);
    for _ in 0..2 {
        let change = sync(&mut client, false).await;
        assert!(matches!(change, Change::NeedsRestart { .. }), "{change:?}");
    }
    let refused = edition(&mut client).await.unwrap_err();
    assert!(!refused.is_empty());
    assert!(
        running(&mut client)
            .await
            .iter()
            .all(|plugin| plugin.id != PLUGIN),
        "neither edition runs"
    );
    // Everything else still does.
    assert!(!running(&mut client).await.is_empty());
    drop(client);
    fixture.server.finish();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_a_plugin_refused_do_not_stop_it_later() {
    let mut fixture = Fixture::new("live-plugin-refuses");
    let one = package("one", &fixture.editions);
    let two = package("two", &fixture.editions);
    fixture.install(&one);
    fixture.label("calm");
    fixture.server.start();
    let mut client = fixture.connect("live-plugin-test").await;
    assert_eq!(label_now(&mut client).await, "calm");
    assert_eq!(bump(&mut client).await, 1);
    fixture.label("bright");
    label_becomes(&mut client, "bright").await;
    assert_eq!(bump(&mut client).await, 2, "it was not started again");

    fixture.label("refused");
    let (runs, reason) = refusal(&mut client).await;
    assert!(runs && reason.contains("is not taken"), "{reason}");
    // Another version might take them. This one does not either, and the first
    // comes back with the settings it accepted.
    fixture.install(&two);
    let change = sync(&mut client, false).await;
    assert!(matches!(change, Change::RolledBack { .. }), "{change:?}");
    assert_eq!(edition(&mut client).await.unwrap(), "one");
    assert_eq!(label_now(&mut client).await, "bright");
    fixture.label("warm");
    label_becomes(&mut client, "warm").await;
    assert_eq!(sync(&mut client, false).await, Change::Replaced);
    assert_eq!(edition(&mut client).await.unwrap(), "two");
    assert_eq!(label_now(&mut client).await, "warm");
    drop(client);
    fixture.server.finish();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_that_never_answers_about_its_settings_is_given_up() {
    let mut fixture = Fixture::new("live-plugin-silent");
    fixture.server.teardown_timeout_secs = Some(2);
    let one = package("one", &fixture.editions);
    fixture.install(&one);
    fixture.server.start();
    let mut client = fixture.connect("live-plugin-test").await;
    fixture.label("unanswered");
    let (runs, reason) = refusal(&mut client).await;
    assert!(!runs, "{reason}");
    assert!(edition(&mut client).await.is_err());

    // Everything else goes on: other settings, changes of plugins, and the end.
    let theme = |name| format!("[plugins.settings.\"bmux.theme\"]\ntheme = \"{name}\"\n");
    let config = format!("{}{}", fixture.config, labelled("unanswered"));
    let write = |more: &str| fixture.server.write_config(&format!("{config}{more}"));
    write(&theme("no-such-theme"));
    switchy_async::time::timeout(support::HANG_GUARD, async {
        while host_plugin_settings::client::refused(&mut client)
            .await
            .expect("refused settings")
            .len()
            != 2
        {
            switchy_async::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the theme's answer");
    let change = sync(&mut client, true).await;
    assert!(matches!(change, Change::NeedsRestart { .. }), "{change:?}");
    drop(client);
    let began = std::time::Instant::now();
    fixture.server.finish();
    assert!(began.elapsed() < Duration::from_secs(60));
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_plugins_follow_their_selection() {
    let mut server = support::ServerEnv::new("installed-plugin");
    let root = server.data_dir.join("installed-plugins");
    let [one, two, broken] = ["one", "two", "broken"].map(|edition| build(edition, Some(&root)));
    // Several versions are installed; the selection says which one runs.
    let select = |directory: Option<&PathBuf>, compatibility: &str| {
        select(
            &root,
            directory.map_or(&[], std::slice::from_ref),
            compatibility,
        );
    };
    let ours = bmux_plugin::HOST_BUILD;

    select(Some(&one), ours);
    server.start();
    let mut client = connect(&server, "installed-plugin-test").await;
    assert_eq!(edition(&mut client).await.unwrap(), "one");
    assert_eq!(sync(&mut client, false).await, Change::Unchanged);

    select(Some(&two), ours);
    assert_eq!(sync(&mut client, false).await, Change::Replaced);
    assert_eq!(edition(&mut client).await.unwrap(), "two");

    select(None, ours);
    assert_eq!(sync(&mut client, false).await, Change::Stopped);
    edition(&mut client).await.expect_err("nothing runs");
    assert_eq!(problems(&mut client).await, []);

    select(Some(&one), ours);
    assert_eq!(sync(&mut client, false).await, Change::Started);
    assert_eq!(edition(&mut client).await.unwrap(), "one");

    // A version for another bmux is refused; what runs is not touched.
    select(Some(&two), "another-build");
    let refused = try_sync(&mut client, false).await.unwrap_err();
    assert!(refused.contains("another-build"), "{refused}");
    assert_eq!(edition(&mut client).await.unwrap(), "one");

    // A plugin that does not start never stops the server from starting.
    select(Some(&broken), ours);
    let change = sync(&mut client, false).await;
    assert!(matches!(change, Change::RolledBack { .. }), "{change:?}");
    drop(client);
    server.stop();
    server.start();
    let mut client = connect(&server, "installed-plugin-test").await;
    let left_out = problems(&mut client).await;
    assert!(
        matches!(&left_out[..], [problem] if problem.id == PLUGIN
            && problem.reason.contains("does not start")),
        "{left_out:?}"
    );
    assert!(!running(&mut client).await.is_empty());

    // And the person can move to one that does.
    select(Some(&two), ours);
    assert_eq!(sync(&mut client, false).await, Change::Started);
    assert_eq!(edition(&mut client).await.unwrap(), "two");
    assert_eq!(problems(&mut client).await, []);

    drop(client);
    server.finish();
}

/// The attach client `bmux drive` runs on `session`.
#[cfg(feature = "bundled-plugin-playbook")]
fn attach_pid(session: &str) -> u32 {
    let listed = std::process::Command::new(PS)
        .args(["-Ao", "pid=,command="])
        .output()
        .expect("list processes");
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter(|line| line.ends_with(&format!(" attach {session}")) && !line.contains(" drive "))
        .find_map(|line| line.split_whitespace().next()?.parse().ok())
        .expect("the attach client's process")
}

/// A plugin with both parts: the server and an attached client each run
/// their own, and the client follows what the server changed.
#[cfg(feature = "bundled-plugin-playbook")]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attached_client_follows_the_change() {
    let mut server = support::ServerEnv::new("live-attached");
    server.isolate_shell_config();
    let root = server.data_dir.join("installed-plugins");
    let [one, two, stuck] = ["one", "two", "stuck"].map(|edition| {
        ["backend", "frontend"].map(|component| build_component(edition, component, Some(&root)))
    });
    let ours = bmux_plugin::HOST_BUILD;
    select(&root, &one, ours);
    server.start();
    let session = format!("live-{}", server.server_pid().expect("server pid"));
    support::assert_success(&server.run(&["session", "new", &session]), "create session");
    support::assert_success(
        &server.run(&["new-tab", "--session", &session, "--name", "lifeboat"]),
        "create tab",
    );
    let mut client = connect(&server, "live-attached-test").await;
    let drive = drive::Drive::new();
    drive.attach(&server, &session, &[("BMUX_TEARDOWN_TIMEOUT_SECS", "2")]);
    let shows = |text: &str| {
        drive.ok(
            &["wait", "--text", text, "--timeout", "60", "--no-screen"],
            text,
        );
    };
    let gone = |text: &str| {
        drive.ok(
            &["wait", "--gone", text, "--timeout", "60", "--no-screen"],
            text,
        );
    };
    shows("lifeboat");
    shows("panel one");

    select(&root, &two, ours);
    assert_eq!(sync(&mut client, false).await, Change::Replaced);
    shows("panel two");
    gone("panel one");

    select(&root, &[], ours);
    assert_eq!(sync(&mut client, false).await, Change::Stopped);
    gone("panel");

    select(&root, &one, ours);
    assert_eq!(sync(&mut client, false).await, Change::Started);
    shows("panel one");

    // Each change keeps one more library image in the client and nothing else.
    let pid = attach_pid(&session);
    let before = resident_kib(pid);
    for _ in 0..RELOADS / 2 {
        for (edition, text) in [(&two, "panel two"), (&one, "panel one")] {
            select(&root, edition, ours);
            assert_eq!(sync(&mut client, false).await, Change::Replaced);
            shows(text);
        }
    }
    let after = resident_kib(pid);
    println!(
        "attached client: {before} KiB, {after} KiB after {RELOADS} changes ({} KiB each)",
        after.saturating_sub(before) / RELOADS as u64
    );

    // The panel starts again with other settings, and goes back when it cannot.
    server.write_config(&labelled("calm"));
    shows("panel one calm");
    server.write_config(&labelled("unshown"));
    shows("did not start with its new settings");
    shows("panel one calm");
    // When something else changes they are not tried again: this notice stays.
    server.write_config(&format!(
        "[behavior]\nkitty_keyboard = false\n{}",
        labelled("unshown")
    ));
    let waits = "behavior.kitty_keyboard: takes effect after a restart";
    shows(waits);
    switchy_async::time::sleep(Duration::from_secs(2)).await;
    shows(waits);
    shows("panel one calm");

    // What only the server's part refuses is not shown either, also by a client that comes later.
    server.write_config(&labelled("calm"));
    let label = async |client: &mut BmuxClient, wanted: &str| {
        switchy_async::time::timeout(support::HANG_GUARD, async {
            while label_now(client).await != wanted {
                switchy_async::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the label in the server");
    };
    label(&mut client, "calm").await;
    server.write_config(&labelled("unwanted"));
    shows("keeps its previous settings: label: the server does not want it");
    gone("panel one unwanted");
    shows("panel one calm");
    let later = drive::Drive::new();
    later.attach(&server, &session, &[]);
    for text in ["keeps its previous settings", "panel one calm"] {
        later.ok(
            &["wait", "--text", text, "--timeout", "60", "--no-screen"],
            text,
        );
    }
    drop(later);
    server.write_config("");
    gone("panel one calm");
    shows("panel one");

    // The rest of the attachment never noticed.
    drive.ok(
        &["type", "echo $((6*7))working", "--enter", "--no-screen"],
        "type",
    );
    shows("42working");

    // A frontend that does not let go is not replaced, and the person is told.
    select(&root, &[one[0].clone(), stuck[1].clone()], ours);
    assert_eq!(sync(&mut client, true).await, Change::Replaced);
    shows("panel stuck");
    select(&root, &two, ours);
    assert_eq!(sync(&mut client, false).await, Change::Replaced);
    shows("did not stop: detach and attach again");
    gone("panel");

    drop(client);
    drop(drive);
    server.finish();
}

/// A signed repository in a folder, offering one edition of the live plugin.
#[cfg(feature = "bundled-plugin-marketplace")]
struct Repository {
    folder: PathBuf,
    key: bmux_plugin_repository::SecretKey,
}

#[cfg(feature = "bundled-plugin-marketplace")]
impl Repository {
    fn new(root: &Path) -> Self {
        Self {
            folder: root.join("repository"),
            key: bmux_plugin_repository::SecretKey::generate(),
        }
    }

    fn fingerprint(&self) -> String {
        bmux_plugin_repository::fingerprint(&self.key.public())
    }

    /// Publish what `packaged` holds in place of what was offered before.
    async fn publish(&self, packaged: &Path) {
        bmux_plugin_repository::publish(
            bmux_plugin_repository::PublishOptions {
                output: self.folder.clone(),
                sources: vec![bmux_plugin_repository::PublishSource {
                    install_root: packaged.to_owned(),
                    target: bmux_plugin::HOST_TARGET.to_owned(),
                    compatibility: bmux_plugin::HOST_BUILD.to_owned(),
                }],
                name: "Test plugins".to_owned(),
                description: "What this test publishes".to_owned(),
                publisher: "The test".to_owned(),
                resources: Vec::new(),
                check: None,
                revision: None,
                lifetime: Duration::from_hours(1),
                successor: None,
                featured: Vec::new(),
                keep: bmux_plugin_repository::Keep::Nothing,
                clock: bmux_plugin_repository::Clock::default(),
            },
            vec![self.key.clone()],
        )
        .await
        .expect("publish");
    }
}

/// Take the repositories bmux comes with out, as a person can, so that nothing
/// here depends on what they offer or on the network.
#[cfg(feature = "bundled-plugin-marketplace")]
fn without_own_repository(server: &support::ServerEnv) {
    let listed = server.run(&["plugin", "repository", "list", "--json"]);
    support::assert_success(&listed, "list the repositories");
    let listed: Vec<serde_json::Value> =
        serde_json::from_slice(&listed.stdout).expect("a list of repositories");
    for own in listed {
        let id = own["id"].as_str().expect("a repository's id");
        support::assert_success(
            &server.run(&["plugin", "repository", "remove", id]),
            "remove a repository bmux comes with",
        );
    }
}

/// Both parts of each of `editions`, packaged apart from each other.
#[cfg(feature = "bundled-plugin-marketplace")]
fn packaged<const N: usize>(server: &support::ServerEnv, editions: [&str; N]) -> [PathBuf; N] {
    editions.map(|edition| {
        let into = server.root().join("packaged").join(edition);
        for component in ["backend", "frontend"] {
            build_component(edition, component, Some(&into));
        }
        into
    })
}

/// A person adds a repository and installs from it in an attached client whose
/// machine is not the server's: the panel shows only once both have their part.
#[cfg(all(
    feature = "bundled-plugin-marketplace",
    feature = "bundled-plugin-playbook"
))]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_marketplace_screen_installs_on_both_machines() {
    let mut server = support::ServerEnv::new("market-ui");
    server.isolate_shell_config();
    let [one, two] = packaged(&server, ["one", "two"]);
    let repository = Repository::new(server.root());
    repository.publish(&one).await;
    without_own_repository(&server);
    server.start();
    let session = format!("market-{}", server.server_pid().expect("server pid"));
    support::assert_success(&server.run(&["session", "new", &session]), "create session");
    support::assert_success(
        &server.run(&["new-tab", "--session", &session, "--name", "lifeboat"]),
        "create tab",
    );
    // Its own directories make the client another machine to bmux.
    let [elsewhere, state] = ["client-data", "client-state"].map(|name| server.root().join(name));
    for own in [&elsewhere, &state] {
        std::fs::create_dir_all(own).expect("create client directory");
    }
    let repositories = "plugins/marketplace/repositories.json";
    let copy = state.join(repositories);
    std::fs::create_dir_all(copy.parent().expect("parent")).expect("create client state");
    std::fs::copy(server.state_dir.join(repositories), copy).expect("copy the repositories");
    let drive = drive::Drive::new();
    drive.attach(
        &server,
        &session,
        &[
            ("BMUX_DATA_DIR", &elsewhere.display().to_string()),
            ("BMUX_STATE_DIR", &state.display().to_string()),
        ],
    );
    let shows = |text: &str| {
        drive.ok(&["wait", "--text", text, "--timeout", "180"], text);
    };
    let press = |keys: &[&str]| {
        drive.ok(&[&["press", "--no-screen"], keys].concat(), "press");
    };
    let enter = |text: &str| {
        drive.ok(&["type", text, "--enter", "--no-screen"], "type");
    };
    let closed = || {
        press(&["Escape"]);
        drive.ok(&["wait", "--gone", "Discover"], "close the screen");
    };

    shows("lifeboat");
    press(&["ctrl+alt+p"]);
    shows("Discover");
    // The last tab is the one before the first.
    press(&["shift+Tab"]);
    shows("Add a repository");
    press(&["Enter"]);
    shows("Its address");
    enter(&repository.folder.display().to_string());
    shows(&repository.fingerprint());
    press(&["y"]);
    shows("Repositories 1");

    // One question for both machines, after this one trusts the key too.
    press(&["Tab"]);
    shows("Type to search, or");
    enter("live");
    shows(&repository.fingerprint());
    press(&["y"]);
    shows("For this client");
    press(&["y"]);
    shows("is in use");
    press(&["Escape"]);
    // The search is still there: the first press clears it.
    press(&["Escape"]);
    shows("Type to search, or");
    closed();
    shows("panel one");
    assert!(
        elsewhere.join("installed-plugins").join(PLUGIN).is_dir(),
        "the clients' part is on this machine"
    );

    repository.publish(&two).await;
    press(&["ctrl+alt+p"]);
    shows("Updates 1");
    press(&["Tab", "Tab", "Enter"]);
    shows("For this client");
    press(&["y"]);
    shows("is in use");
    press(&["Escape"]);
    closed();
    shows("panel two");

    // A link instead, which is asked about because the plugin came from
    // elsewhere. A folder of the server's machine is of no use to this one.
    let plain = plain_files(&one, &server.root().join("plain"));
    press(&["ctrl+alt+p"]);
    shows("Discover");
    enter(&plain);
    shows("Change where it comes from?");
    press(&["y"]);
    shows("only the place it is at vouches");
    shows("is not installed here");
    press(&["y"]);
    shows("is in use");
    press(&["Escape"]);
    closed();

    drop(drive);
    server.finish();
}

#[cfg(feature = "bundled-plugin-marketplace")]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_marketplace_commands_install_update_and_remove() {
    let mut server = support::ServerEnv::new("marketplace");
    let [one, two, broken] = packaged(&server, ["one", "two", "broken"]);
    let repository = Repository::new(server.root());
    repository.publish(&one).await;
    without_own_repository(&server);
    let folder = repository.folder.display().to_string();
    let bmux = |args: &[&str]| {
        let output = server.run(&[&["plugin"], args].concat());
        (output.status.success(), support::combined_output(&output))
    };
    let good = |args: &[&str]| {
        let (success, output) = bmux(args);
        assert!(success, "{args:?}: {output}");
        output
    };
    let refused = |args: &[&str]| {
        let (success, output) = bmux(args);
        assert!(!success, "{args:?}: {output}");
        output
    };

    // Nothing is trusted without a person or the right fingerprint.
    let output = refused(&["repository", "add", &folder]);
    assert!(output.contains(&repository.fingerprint()), "{output}");
    refused(&["repository", "add", &folder, "--key", "another"]);
    let key = repository.fingerprint();
    good(&["repository", "add", &folder, "--key", &key]);
    assert!(good(&["repository", "list"]).contains(&folder));
    assert!(good(&["search", "live"]).contains(PLUGIN));
    assert!(good(&["info", PLUGIN]).contains("The test"));

    // Without a server the files alone change, and only when confirmed.
    let output = refused(&["install", PLUGIN]);
    assert!(output.contains("native code"), "{output}");
    assert!(good(&["installed"]).contains("No plugins are installed"));
    let output = good(&["install", PLUGIN, "--yes"]);
    assert!(output.contains("no running server"), "{output}");

    server.start();
    let mut client = connect(&server, "marketplace-test").await;
    assert_eq!(edition(&mut client).await.unwrap(), "one");
    let run = |args: &[&str]| {
        let output = server.run(&[&["plugin"], args].concat());
        (output.status.success(), support::combined_output(&output))
    };
    let (success, output) = run(&["update"]);
    assert!(success && output.contains("up to date"), "{output}");

    repository.publish(&two).await;
    let (success, output) = run(&["update", "--yes"]);
    assert!(success && output.contains("is in use"), "{output}");
    assert_eq!(edition(&mut client).await.unwrap(), "two");

    // A version that does not start leaves the one before it running.
    repository.publish(&broken).await;
    let (success, output) = run(&["update", PLUGIN, "--yes"]);
    assert!(!success && output.contains("runs again"), "{output}");
    assert_eq!(edition(&mut client).await.unwrap(), "two");

    let (success, output) = run(&["remove", PLUGIN, "--yes"]);
    assert!(success, "{output}");
    edition(&mut client).await.expect_err("nothing runs");
    repository.publish(&one).await;
    let (success, output) = run(&["install", PLUGIN, "--yes"]);
    assert!(success && output.contains("is in use"), "{output}");
    assert_eq!(edition(&mut client).await.unwrap(), "one");

    // Plain libraries need no repository, but do not replace a plugin that
    // came from one unasked.
    let library = plain_files(&two, &server.root().join("plain"));
    let (success, output) = run(&["install", &library, "--yes"]);
    assert!(
        !success && output.contains("where it comes from"),
        "{output}"
    );
    let (success, output) = run(&["install", &library, "--change-origin", "--yes"]);
    assert!(
        success && output.contains("not signed") && output.contains("is in use"),
        "{output}"
    );
    assert_eq!(edition(&mut client).await.unwrap(), "two");
    let (success, output) = run(&["update"]);
    assert!(success && output.contains("up to date"), "{output}");
    let (success, output) = run(&["remove", PLUGIN, "--yes"]);
    assert!(success, "{output}");
    let (_, output) = run(&["repository", "list"]);
    assert!(!output.contains(&library), "{output}");

    drop(client);
    server.finish();
}

/// Put the libraries installed under `root` side by side in `to`, as a release
/// has them.
#[cfg(feature = "bundled-plugin-marketplace")]
fn plain_files(root: &Path, to: &Path) -> String {
    std::fs::create_dir(to).expect("create folder");
    let mut folders = vec![root.to_path_buf()];
    let mut found = 0;
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).expect("read folder") {
            let path = entry.expect("read entry").path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension() == Some(std::env::consts::DLL_EXTENSION.as_ref()) {
                found += 1;
                let name = format!("part-{found}.{}", std::env::consts::DLL_EXTENSION);
                std::fs::copy(path, to.join(name)).expect("copy library");
            }
        }
    }
    assert!(found > 0, "no library is in {}", root.display());
    to.canonicalize()
        .expect("resolve folder")
        .display()
        .to_string()
}
