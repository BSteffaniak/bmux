//! Integration tests for the playbook system.
//!
//! These tests exercise the full playbook pipeline: parse → sandbox → execute → report.
//!
//! Two approaches are used:
//! - **Subprocess tests**: Invoke `bmux playbook run --json <fixture>` and assert on
//!   the JSON output. Tests the real CLI path end-to-end.
//! - **Direct API tests**: Import `bmux_cli::playbook::*` and call parsers/validators
//!   directly (lower-level checks).
#![cfg(feature = "bundled-plugin-playbook")]

#[allow(dead_code)] // Shared process/path fixture supports other integration targets too.
mod support;
use serial_test::serial;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::process::Stdio;

/// Path to the built `bmux` binary.
fn bmux_binary() -> PathBuf {
    support::bmux_binary()
}

/// Path to the fixtures directory.
fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/playbooks")
}

const ATTACH_SIM_FIXTURES: &[&str] = &[
    "attach_sim_scrollback_selection.dsl",
    "attach_sim_pane_resize.dsl",
    "attach_sim_floating_pane_drag.dsl",
    "attach_sim_prompt_overlay.dsl",
    "attach_sim_help_overlay_scroll.dsl",
];

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let path = bmux_test_tmp::root().join(format!(
            "bmux-playbook-integration-{label}-{}",
            switchy_uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("playbook evidence retained at {}", self.path.display());
            return;
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct BmuxCommandSandbox {
    root: TempDirGuard,
}

impl BmuxCommandSandbox {
    fn new(label: &str) -> Self {
        let root = TempDirGuard::new(label);
        for dir in ["config", "runtime", "data", "state", "logs", "tmp"] {
            let builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            let builder = {
                use std::os::unix::fs::DirBuilderExt as _;
                let mut builder = builder;
                builder.mode(0o700);
                builder
            };
            builder
                .create(root.path().join(dir))
                .expect("create private sandbox dir");
        }
        Self { root }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(bmux_binary());
        self.apply(&mut command);
        support::hang_guard_playbook_budgets(&mut command);
        command
    }

    fn apply(&self, command: &mut Command) {
        command
            .env("BMUX_CONFIG_DIR", self.root.path().join("config"))
            .env("BMUX_RUNTIME_DIR", self.root.path().join("runtime"))
            .env("BMUX_DATA_DIR", self.root.path().join("data"))
            .env("BMUX_STATE_DIR", self.root.path().join("state"))
            .env("BMUX_LOG_DIR", self.root.path().join("logs"));
        // A failed playbook keeps its sandbox (`bpb-...`), and a killed one all of it: in
        // here, so that it goes with this directory.
        for variable in ["TMPDIR", "TMP", "TEMP"] {
            command.env(variable, self.root.path().join("tmp"));
        }
    }
}

/// Construct a platform-appropriate IPC endpoint from a socket path string.
fn endpoint_from_socket_path(path: &str) -> bmux_ipc::IpcEndpoint {
    if cfg!(windows) {
        bmux_ipc::IpcEndpoint::windows_named_pipe(path.to_string())
    } else {
        bmux_ipc::IpcEndpoint::unix_socket(path)
    }
}

async fn send_json_line(
    writer: &mut (impl switchy_async::io::AsyncWrite + Unpin),
    payload: &serde_json::Value,
) {
    use switchy_async::io::AsyncWriteExt;

    writer
        .write_all(format!("{}\n", payload).as_bytes())
        .await
        .expect("failed to write json command");
    writer.flush().await.expect("failed to flush");
}

async fn read_json_line(
    reader: &mut (impl switchy_async::io::AsyncBufRead + Unpin),
) -> serde_json::Value {
    use switchy_async::io::AsyncBufReadExt;

    let mut line = String::new();
    let read = reader
        .read_line(&mut line)
        .await
        .expect("failed to read response line");
    assert!(read > 0, "unexpected EOF while waiting for response line");
    serde_json::from_str(line.trim())
        .unwrap_or_else(|e| panic!("failed to parse json line: {e}\nline: {line}"))
}

async fn read_until_json(
    reader: &mut (impl switchy_async::io::AsyncBufRead + Unpin),
    max_messages: usize,
    context: &str,
    mut predicate: impl FnMut(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let mut last_message = None;
    for _ in 0..max_messages {
        let msg = read_json_line(reader).await;
        if predicate(&msg) {
            return msg;
        }
        last_message = Some(msg);
    }
    panic!(
        "did not observe expected message for {context} within {max_messages} messages; last={:#}",
        last_message.unwrap_or(serde_json::json!({"status":"none"}))
    );
}

async fn read_response_for_request_id(
    reader: &mut (impl switchy_async::io::AsyncBufRead + Unpin),
    request_id: &str,
) -> serde_json::Value {
    read_until_json(reader, 80, request_id, |msg| {
        msg["request_id"] == request_id && (msg["type"] == "response" || msg["type"] == "error")
    })
    .await
}

/// Run a playbook fixture via the bmux binary and return parsed JSON output.
fn run_playbook_fixture(name: &str) -> (serde_json::Value, bool) {
    run_playbook_fixture_in(name, &BmuxCommandSandbox::new("run-playbook-fixture"))
}

/// Run `name` with `config` (a fixture) also as the playbook process's own
/// config, which caller-process plugin commands read their settings from.
fn run_playbook_fixture_with_client_config(name: &str, config: &str) -> (serde_json::Value, bool) {
    let sandbox = BmuxCommandSandbox::new("run-playbook-fixture");
    std::fs::copy(
        fixtures_dir().join(config),
        sandbox.root.path().join("config/bmux.toml"),
    )
    .expect("copy client config");
    run_playbook_fixture_in(name, &sandbox)
}

/// Run `name` in `sandbox`, which also holds the sandbox a failed playbook keeps.
fn run_playbook_fixture_in(name: &str, sandbox: &BmuxCommandSandbox) -> (serde_json::Value, bool) {
    let (json, pass, _) = run_playbook_fixture_with_stderr(name, sandbox);
    (json, pass)
}

/// Run `name` in `sandbox`, also returning the process's stderr.
fn run_playbook_fixture_with_stderr(
    name: &str,
    sandbox: &BmuxCommandSandbox,
) -> (serde_json::Value, bool, String) {
    let fixture = fixtures_dir().join(name);
    assert!(fixture.exists(), "fixture not found: {}", fixture.display());

    let output = sandbox
        .command()
        .args(["playbook", "run", "--json", fixture.to_str().unwrap()])
        .current_dir(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .env("BMUX_PLAYBOOK_ENV_MODE", "clean")
        .output()
        .expect("failed to run bmux playbook");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "failed to parse JSON output for {name}:\n  error: {e}\n  stdout: {stdout}\n  stderr: {stderr}\n  exit: {:?}",
            output.status
        )
    });

    let pass = json["pass"].as_bool().unwrap_or(false);
    if !pass {
        // Preserve bounded subprocess diagnostics when assertions print only JSON.
        let start = stderr.len().saturating_sub(16_384);
        let start = (start..=stderr.len())
            .find(|&index| stderr.is_char_boundary(index))
            .unwrap_or(stderr.len());
        eprintln!(
            "playbook fixture {name} stderr (tail):\n{}",
            &stderr[start..]
        );
    }
    (json, pass, stderr.into_owned())
}

#[test]
#[serial]
fn playbook_run_interactive_step_controls() {
    use std::io::Write;

    let fixture = fixtures_dir().join("echo_hello.dsl");
    assert!(fixture.exists(), "fixture not found: {}", fixture.display());

    let sandbox = BmuxCommandSandbox::new("interactive-step-controls");
    let mut child = sandbox
        .command()
        .args([
            "playbook",
            "run",
            "--json",
            "--interactive",
            fixture.to_str().expect("fixture path should be utf-8"),
        ])
        .env("BMUX_PLAYBOOK_ENV_MODE", "inherit")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn interactive playbook run");

    {
        let mut stdin = child.stdin.take().expect("stdin should be piped");
        stdin
            .write_all(
                b"n\n: send-keys keys='echo adhoc_interactive_marker\\r'\n: wait-for pattern='adhoc_interactive_marker' timeout=60000\ns\nc\n",
            )
            .expect("failed writing interactive commands");
    }

    let output = child
        .wait_with_output()
        .expect("failed waiting for interactive run");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "failed to parse JSON output:\n  error: {e}\n  stdout: {stdout}\n  stderr: {stderr}\n  exit: {:?}",
            output.status
        )
    });

    assert!(
        json["pass"].as_bool().unwrap_or(false),
        "interactive run should pass: {json:#}"
    );
    let steps = json["steps"].as_array().expect("steps should be array");
    assert!(
        steps.iter().all(|step| step["status"] == "pass"),
        "all scheduled steps should pass: {json:#}"
    );

    assert!(
        stderr.contains("interactive playbook controls"),
        "stderr should include controls help: {stderr}"
    );
    assert!(
        stderr.contains("adhoc_interactive_marker"),
        "screen output should include ad-hoc marker: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Subprocess integration tests
// ---------------------------------------------------------------------------

#[test]
#[serial]
fn finder_relevance_prefers_exact_over_recent_loose_match() {
    let (json, pass) = run_playbook_fixture("finder_relevance.dsl");
    assert!(pass, "finder relevance regression: {json:#}");
}

#[test]
#[serial]
fn finder_recency_uses_invoking_attachment_across_workspaces() {
    let (json, pass) = run_playbook_fixture("finder_cross_workspace_recency.dsl");
    assert!(
        pass,
        "cross-workspace recency should use attachment history: {json:#}"
    );
}

#[test]
#[serial]
fn playbook_real_attach_pane_padding_configure_previews_cancels_and_commits() {
    let (json, pass) = run_playbook_fixture("pane_padding_configure_real_attach.dsl");
    assert!(
        pass,
        "pane padding configurator should apply after its command returns: {json:#}"
    );
}

#[test]
#[serial]
fn playbook_real_attach_cluster_launches_report_after_their_command() {
    // The cluster commands run in the playbook's own process, which reads
    // its own config for the cluster's settings.
    let (json, pass) = run_playbook_fixture_with_client_config(
        "cluster_up_real_attach.dsl",
        "cluster_up_real_attach.toml",
    );
    assert!(
        pass,
        "cluster-up and cluster-pane-retry from keybindings should start on the kept instance and report after their command returns: {json:#}"
    );
}

#[test]
#[serial]
fn playbook_real_attach_theme_picker_previews_restores_and_commits() {
    let (json, pass) = run_playbook_fixture("theme_picker_real_attach.dsl");
    assert!(
        pass,
        "theme picker should preview, restore and commit after its command returns: {json:#}"
    );
}

#[test]
#[serial]
fn playbook_real_attach_prompted_tab_rename_applies() {
    let (json, pass) = run_playbook_fixture("tab_rename_prompt_real_attach.dsl");
    assert!(pass, "prompted tab rename should apply: {json:#}");
}

#[test]
#[serial]
fn playbook_real_attach_prompted_action_dispatches_its_form() {
    // The action runs in the playbook's own process, which reads its own
    // config for the plugin's settings.
    let (json, pass) = run_playbook_fixture_with_client_config(
        "prompted_action_real_attach.dsl",
        "frontend_ports_real_attach.toml",
    );
    assert!(
        pass,
        "a submitted prompted action should dispatch: {json:#}"
    );
}

#[test]
#[serial]
fn playbook_real_attach_command_palette_dispatches_its_selection() {
    let (json, pass) = run_playbook_fixture("command_palette_real_attach.dsl");
    assert!(pass, "a palette selection should dispatch: {json:#}");
}

#[cfg(feature = "bundled-plugin-feedback")]
#[test]
#[serial]
fn playbook_real_attach_feedback_without_bcode_is_reported() {
    let (json, pass) = run_playbook_fixture("feedback_without_bcode_real_attach.dsl");
    assert!(
        pass,
        "feedback given without a usable Bcode should be reported: {json:#}"
    );
}

#[test]
#[serial]
fn playbook_real_attach_remove_undo_finder_add_and_empty_view_block_hidden_input() {
    let (json, pass) = run_playbook_fixture("personal_view_remove_real_attach.dsl");
    assert!(
        pass,
        "remove, undo, finder add and the empty view should keep input off hidden tabs: {json:#}"
    );
    let steps = json["steps"].as_array().expect("steps should be array");
    assert_eq!(
        steps
            .iter()
            .filter(|step| step["action"] == "assert-screen")
            .count(),
        4
    );
}

#[test]
#[serial]
fn playbook_real_attach_view_picker_and_labels_stay_personal() {
    let (json, pass) = run_playbook_fixture("personal_view_picker_real_attach.dsl");
    assert!(
        pass,
        "the view picker should create and switch views, and labels stay in their view: {json:#}"
    );
    let steps = json["steps"].as_array().expect("steps should be array");
    assert_eq!(
        steps
            .iter()
            .filter(|step| step["action"] == "assert-rendered")
            .count(),
        2
    );
}

#[test]
#[serial]
fn playbook_real_attach_keyboard_and_finder_follow_the_personal_view() {
    let (json, pass) = run_playbook_fixture("personal_view_navigation_real_attach.dsl");
    assert!(
        pass,
        "keyboard and finder should agree with the visible personal order: {json:#}"
    );
    let steps = json["steps"].as_array().expect("steps should be array");
    assert_eq!(
        steps
            .iter()
            .filter(|step| step["action"] == "assert-rendered")
            .count(),
        2
    );
}

#[test]
#[serial]
fn playbook_real_attach_tab_bar_drag_reorders_only_this_view() {
    let (json, pass) = run_playbook_fixture("personal_view_drag_real_attach.dsl");
    assert!(
        pass,
        "dragging a tab should reorder the view this attachment shows, and no other: {json:#}"
    );
    let steps = json["steps"].as_array().expect("steps should be array");
    assert_eq!(
        steps
            .iter()
            .filter(|step| step["action"] == "terminal-event")
            .count(),
        4
    );
    assert_eq!(
        steps
            .iter()
            .filter(|step| step["action"] == "assert-rendered")
            .count(),
        3
    );
}

#[test]
#[serial]
fn playbook_real_attach_last_tab_follows_sidebar_clicks_and_finder_jumps() {
    let (json, pass) = run_playbook_fixture("tab_history_sidebar_real_attach.dsl");
    assert!(
        pass,
        "last-tab should return to the tab shown before a sidebar click or finder jump: {json:#}"
    );
    let steps = json["steps"].as_array().expect("steps should be array");
    assert!(steps.iter().all(|step| step["status"] == "pass"));
    assert_eq!(
        steps
            .iter()
            .filter(|step| step["action"] == "terminal-event")
            .count(),
        4
    );
}

#[test]
#[serial]
fn playbook_real_attach_finder_switches_sandbox_tabs() {
    let (json, pass) = run_playbook_fixture("tab_navigation_finder_real_attach.dsl");
    assert!(
        pass,
        "real attach finder should stay in its sandbox: {json:#}"
    );
    let steps = json["steps"].as_array().expect("steps should be array");
    assert!(steps.iter().all(|step| step["status"] == "pass"));
    assert_eq!(
        steps
            .iter()
            .filter(|step| step["action"] == "assert-rendered")
            .count(),
        4
    );
}

#[test]
#[serial]
fn playbook_real_attach_ending_with_finder_open_shuts_down_promptly() {
    let (json, pass, stderr) = run_playbook_fixture_with_stderr(
        "finder_open_at_detach_real_attach.dsl",
        &BmuxCommandSandbox::new("run-playbook-fixture"),
    );
    assert!(pass, "finder should open: {json:#}");
    // The open finder prompt must not keep the finder's activation (and so
    // the primary runtime) alive after its attachment ended.
    assert!(
        !stderr.contains("retained runtime owner pin"),
        "shutdown waited on the finder's activation:\n{stderr}"
    );
}

#[test]
#[serial]
fn playbook_real_attach_presentation_combinations_reach_shell_and_resize() {
    for fixture in [
        "attach_real_presentations_neither.dsl",
        "attach_real_tab_bar_only.dsl",
        "attach_real_sidebar_only.dsl",
        "attach_real_presentations_both.dsl",
    ] {
        let (json, pass) = run_playbook_fixture(fixture);
        assert!(
            pass,
            "real attach presentation fixture failed: {fixture}: {json:#}"
        );
        let steps = json["steps"].as_array().expect("steps should be array");
        assert!(steps.iter().all(|step| step["status"] == "pass"));
    }
}

#[test]
#[serial]
fn playbook_real_attach_sidebar_shows_a_running_agent_working() {
    let (json, pass) = run_playbook_fixture("attach_real_sidebar_agent.dsl");
    assert!(pass, "sidebar agent playbook should pass: {json:#}");
}

#[test]
#[serial]
fn playbook_real_attach_sidebar_flags_a_background_bell_as_needing_input() {
    let (json, pass) = run_playbook_fixture("attach_real_sidebar_attention.dsl");
    assert!(pass, "sidebar attention playbook should pass: {json:#}");
}

#[test]
#[serial]
fn playbook_real_attach_sidebar_never_runs_git_where_output_points() {
    let (json, pass) = run_playbook_fixture("attach_real_sidebar_planted_directory.dsl");
    assert!(
        pass,
        "sidebar planted directory playbook should pass: {json:#}"
    );
}

#[test]
#[serial]
fn playbook_real_attach_sidebar_shows_an_agents_own_report() {
    let (json, pass) = run_playbook_fixture("attach_real_sidebar_agent_report.dsl");
    assert!(pass, "sidebar agent report playbook should pass: {json:#}");
}

#[test]
#[serial]
fn playbook_real_attach_sidebar_shows_a_ruleless_agent_working_while_it_prints() {
    let (json, pass) = run_playbook_fixture("attach_real_sidebar_agent_activity.dsl");
    assert!(
        pass,
        "sidebar agent activity playbook should pass: {json:#}"
    );
}

#[test]
#[serial]
fn playbook_real_attach_sidebar_shows_each_tabs_git_status() {
    let (json, pass) = run_playbook_fixture("attach_real_sidebar_status.dsl");
    assert!(pass, "sidebar status playbook should pass: {json:#}");
}

#[test]
#[serial]
fn playbook_real_attach_toggles_sidebar_visibility_with_its_keybinding() {
    let (json, pass) = run_playbook_fixture("attach_real_presentation_visibility.dsl");
    assert!(pass, "sidebar visibility playbook should pass: {json:#}");
    let steps = json["steps"].as_array().expect("steps should be array");
    assert!(steps.iter().all(|step| step["status"] == "pass"));
}

#[test]
#[serial]
fn playbook_real_attach_bracketed_paste_reaches_pty_with_exact_mode_encoding() {
    let (json, pass) = run_playbook_fixture("bracketed_paste_real_attach.dsl");
    assert!(
        pass,
        "real attach bracketed paste playbook should pass: {json:#}"
    );

    let steps = json["steps"].as_array().expect("steps should be array");
    let paste_steps = steps
        .iter()
        .filter(|step| step["action"] == "paste-attach")
        .collect::<Vec<_>>();
    assert_eq!(paste_steps.len(), 2, "expected both paste modes: {json:#}");
    assert!(paste_steps.iter().all(|step| step["status"] == "pass"));
}

#[test]
fn playbook_echo_hello() {
    let (json, pass) = run_playbook_fixture("echo_hello.dsl");
    assert!(pass, "playbook should pass: {json:#}");

    let steps = json["steps"].as_array().expect("steps should be array");
    assert!(
        steps.iter().all(|s| s["status"] == "pass"),
        "all steps should pass: {json:#}"
    );
}

#[test]
fn playbook_echo_assert() {
    let (json, pass) = run_playbook_fixture("echo_assert.dsl");
    assert!(pass, "playbook should pass: {json:#}");

    let steps = json["steps"].as_array().expect("steps should be array");
    // Find the assert-screen steps and verify they all pass.
    let assert_steps: Vec<_> = steps
        .iter()
        .filter(|s| s["action"] == "assert-screen")
        .collect();
    assert!(
        assert_steps.len() >= 2,
        "should have at least 2 assert-screen steps: {json:#}"
    );
    for step in &assert_steps {
        assert_eq!(
            step["status"], "pass",
            "assert-screen should pass: {step:#}"
        );
    }
}

#[test]
#[cfg_attr(
    windows,
    ignore = "start-program needs a Unix host: a Windows console rewrites what a program writes"
)]
fn playbook_multi_pane() {
    let (json, pass) = run_playbook_fixture("multi_pane.dsl");
    assert!(pass, "multi-pane playbook should pass: {json:#}");

    let steps = json["steps"].as_array().expect("steps should be array");
    // Check that pane-targeted assert-screen steps pass.
    let assert_steps: Vec<_> = steps
        .iter()
        .filter(|s| s["action"] == "assert-screen")
        .collect();
    assert!(
        assert_steps.len() >= 2,
        "should have assert-screen steps for both panes: {json:#}"
    );
    for step in &assert_steps {
        assert_eq!(step["status"], "pass", "assert should pass: {step:#}");
    }
}

/// Keeps every processor busier than it can be.
#[cfg(unix)]
struct Load {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl Load {
    fn start() -> Self {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let processors = std::thread::available_parallelism().map_or(2, std::num::NonZero::get);
        let threads = (0..processors * 2)
            .map(|_| {
                let stop = std::sync::Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        std::hint::black_box((0..10_000_u64).sum::<u64>());
                    }
                })
            })
            .collect();
        Self { stop, threads }
    }
}

#[cfg(unix)]
impl Drop for Load {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// One run of two programs in two panes, with a resize in the middle.
#[cfg(unix)]
const PROGRAMS_RUN: &str = "\
start-program name=processes seed=5 data.cores=2
start-program name=log split=vertical seed=6
advance ms=1300 pane=1
advance ms=1300 pane=2
send-keys keys='M\\e[B\\e[B' pane=1
snapshot id='before'
program-slow ms=5 bytes=50 pane=1
resize-viewport cols=90 rows=16
advance ms=35 pane=1
snapshot id='half-drawn'
program-slow ms=0 pane=1
advance ms=700 pane=2
snapshot id='after'
program-signal signal=TERM pane=2
assert-program state=killed signal=TERM pane=2
snapshot id='ended'
close-pane
resize-viewport cols=120 rows=30
";

#[cfg(unix)]
#[test]
#[serial]
fn programs_show_the_same_screens_in_100_runs_on_a_busy_machine() {
    const PLAYBOOKS: usize = 4;
    const RUNS: usize = 25;
    let script = format!(
        "@viewport cols=120 rows=30\n@shell sh\nnew-session\n{}",
        PROGRAMS_RUN.repeat(RUNS)
    );
    let _load = Load::start();
    let playbooks = (0..PLAYBOOKS)
        .map(|_| {
            let script = script.clone();
            std::thread::spawn(move || {
                let sandbox = BmuxCommandSandbox::new("programs-100-runs");
                let path = sandbox.root.path().join("runs.dsl");
                std::fs::write(&path, script).expect("write playbook");
                let output = sandbox
                    .command()
                    .args(["playbook", "run", "--json"])
                    .arg(&path)
                    .output()
                    .expect("run playbook");
                let json: serde_json::Value = serde_json::from_slice(&output.stdout)
                    .unwrap_or_else(|error| {
                        panic!(
                            "no JSON result: {error}\n{}",
                            String::from_utf8_lossy(&output.stderr)
                        )
                    });
                assert_eq!(json["pass"], true, "{}", json["error"]);
                json["snapshots"].as_array().expect("snapshots").clone()
            })
        })
        .collect::<Vec<_>>();
    let snapshots = playbooks
        .into_iter()
        .flat_map(|playbook| playbook.join().expect("playbook thread"))
        .collect::<Vec<_>>();
    let runs = snapshots.chunks(4).collect::<Vec<_>>();
    assert_eq!(runs.len(), PLAYBOOKS * RUNS);
    let text = |index: usize, pane: usize| {
        runs[0][index]["panes"][pane]["screen_text"]
            .as_str()
            .expect("screen text")
    };
    // The screens are the programs' and differ from step to step.
    assert!(text(0, 0).contains("Tasks: 24"), "{}", text(0, 0));
    assert!(text(0, 1).contains("12:00:01.300 "), "{}", text(0, 1));
    assert_ne!(text(1, 0), text(2, 0));
    // A pane keeps the last screen of the program that ended in it.
    assert_eq!(text(3, 1), text(2, 1));
    for (number, run) in runs.iter().enumerate() {
        assert_eq!(*run, runs[0], "run {number} differs from the first");
    }
}

#[cfg(unix)]
#[test]
#[serial]
fn programs_end_as_the_playbook_says() {
    let (json, pass) = run_playbook_fixture("programs_ends.dsl");
    assert!(pass, "programs should end as told: {json:#}");
}

#[cfg(unix)]
#[test]
#[serial]
fn programs_keep_running_while_the_playbook_is_in_another_session() {
    let (json, pass) = run_playbook_fixture("programs_two_sessions.dsl");
    assert!(
        pass,
        "programs should outlast a change of session: {json:#}"
    );
    let panes = |index: usize| &json["snapshots"][index]["panes"];
    assert!(!panes(0).is_null());
    assert_eq!(panes(0), panes(1), "the program's screen changed meanwhile");

    let (json, pass) = run_playbook_fixture("programs_other_session.dsl");
    assert!(pass, "the program of session b should go on: {json:#}");
}

#[cfg(unix)]
#[test]
#[serial]
fn programs_keep_running_behind_a_zoomed_pane() {
    let (json, pass) = run_playbook_fixture("programs_zoomed.dsl");
    assert!(pass, "programs should outlast a zoomed pane: {json:#}");
}

#[cfg(unix)]
#[test]
#[serial]
fn a_long_advance_ends_with_the_playbook() {
    let (json, pass) = run_playbook_fixture("programs_long_advance.dsl");
    assert!(!pass, "it cannot be over in time: {json:#}");
    assert_eq!(json["error"], "playbook deadline exceeded", "{json:#}");
    // Only the steps: beside many others, a first server can take minutes to start.
    let took: u64 = json["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .map(|step| step["elapsed_ms"].as_u64().expect("a step's time"))
        .sum();
    assert!(took < 60_000, "{took} ms: {json:#}");
}

#[cfg(unix)]
#[test]
#[serial]
fn a_program_file_runs_and_its_screen_matches_a_screen_file() {
    let (json, pass) = run_playbook_fixture("programs_own.dsl");
    assert!(pass, "a program of one's own should run: {json:#}");
}

#[cfg(unix)]
#[test]
#[serial]
fn programs_get_the_keys_mouse_and_pastes_of_a_real_attach() {
    let (json, pass) = run_playbook_fixture("programs_real_attach.dsl");
    assert!(pass, "programs should run under a real attach: {json:#}");
}

#[cfg(unix)]
#[test]
#[serial]
fn a_program_on_real_time_moves_by_itself() {
    let (json, pass) = run_playbook_fixture("programs_real_time.dsl");
    assert!(pass, "the clock should move by itself: {json:#}");
}

#[cfg(unix)]
#[test]
#[serial]
fn a_screen_that_differs_is_reported_with_the_file_to_keep() {
    let (json, pass) = run_playbook_fixture("programs_screen_differs.dsl");
    assert!(!pass, "the screen should differ: {json:#}");
    let step = json["steps"]
        .as_array()
        .and_then(|steps| steps.last())
        .expect("a failed step");
    let detail = step["detail"].as_str().expect("detail");
    assert!(
        detail.contains("expected 'cursor 1,0', got 'cursor hidden'"),
        "{detail}"
    );
    let actual = step["actual"].as_str().expect("the screen as it is");
    assert!(actual.starts_with("size "), "{actual}");
}

#[test]
fn playbook_wait_for_regex() {
    let (json, pass) = run_playbook_fixture("wait_for_regex.dsl");
    assert!(pass, "wait-for regex should pass: {json:#}");
}

#[test]
fn playbook_attach_scrollback() {
    let (json, pass) = run_playbook_fixture("attach_scrollback.dsl");
    assert!(
        pass,
        "attach scrollback playbook should pass without leaking literal keys: {json:#}"
    );
}

#[test]
fn playbook_alt_screen_exit_cursor() {
    let (json, pass) = run_playbook_fixture("alt_screen_exit_cursor.dsl");
    assert!(
        pass,
        "alt-screen enter/exit cursor restoration playbook should pass: {json:#}"
    );
}

#[test]
fn playbook_synthetic_alt_sigint_reentry_restores_cursor() {
    let (json, pass) = run_playbook_fixture("synthetic_alt_sigint_reentry.dsl");
    assert!(
        pass,
        "synthetic SIGINT alt-screen reentry should restore cursor to pre-alt anchor: {json:#}"
    );

    let steps = json["steps"].as_array().expect("steps should be array");
    let cursor_step = steps
        .iter()
        .find(|step| step["action"] == "assert-cursor")
        .expect("expected assert-cursor step in synthetic fixture");
    assert_eq!(
        cursor_step["status"], "pass",
        "cursor assertion should pass once reentry is correct: {json:#}"
    );
}

#[test]
fn playbook_synthetic_alt_split_exit_reentry_restores_cursor() {
    let (json, pass) = run_playbook_fixture("synthetic_alt_split_exit_reentry.dsl");
    assert!(
        pass,
        "synthetic split 1049 exit sequence should restore cursor to pre-alt anchor: {json:#}"
    );

    let steps = json["steps"].as_array().expect("steps should be array");
    let cursor_step = steps
        .iter()
        .find(|step| step["action"] == "assert-cursor")
        .expect("expected assert-cursor step in synthetic fixture");
    assert_eq!(
        cursor_step["status"], "pass",
        "cursor assertion should pass once split-sequence parsing is correct: {json:#}"
    );
}

#[test]
fn playbook_alternate_screen_resize_keeps_shell_live() {
    let (json, pass) = run_playbook_fixture("alternate_screen_resize_shell_liveness.dsl");
    assert!(
        pass,
        "resizing in alternate screen must return to an interactive shell: {json:#}"
    );
}

#[test]
fn playbook_send_keys_fails_during_attach_scrollback() {
    let (json, pass) = run_playbook_fixture("send_keys_in_scrollback.dsl");
    assert!(
        !pass,
        "send-keys should fail when attach scrollback is active: {json:#}"
    );
    let error = json["error"].as_str().unwrap_or("");
    assert!(
        error.contains("send-keys targets pane input while attach scrollback is active"),
        "error should explain send-keys/send-attach split: {json:#}"
    );
}

#[test]
fn playbook_env_mode_clean() {
    let fixture = fixtures_dir().join("env_mode_clean.dsl");

    // For this test, do NOT set BMUX_PLAYBOOK_ENV_MODE — the playbook itself
    // has @env-mode clean, so the sandbox should use clean mode.
    let sandbox = BmuxCommandSandbox::new("env-mode-clean");
    let output = sandbox
        .command()
        .args(["playbook", "run", "--json", fixture.to_str().unwrap()])
        .output()
        .expect("failed to run bmux playbook");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let json: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("JSON parse failed: {e}\nstdout: {stdout}\nstderr: {stderr}"));

    let pass = json["pass"].as_bool().unwrap_or(false);
    assert!(
        pass,
        "env_mode_clean playbook should pass (TERM should be xterm-256color): {json:#}"
    );
}

#[test]
fn playbook_screen_status() {
    let (json, pass) = run_playbook_fixture("screen_status.dsl");
    assert!(pass, "screen/status playbook should pass: {json:#}");

    let steps = json["steps"].as_array().expect("steps should be array");

    // Find the screen step and verify it has detail with pane data.
    let screen_step = steps.iter().find(|s| s["action"] == "screen");
    assert!(screen_step.is_some(), "should have a screen step: {json:#}");
    let detail = screen_step.unwrap()["detail"].as_str().unwrap_or("");
    assert!(
        !detail.is_empty(),
        "screen step should have detail: {json:#}"
    );

    // Find the status step.
    let status_step = steps.iter().find(|s| s["action"] == "status");
    assert!(status_step.is_some(), "should have a status step: {json:#}");
    let status_detail = status_step.unwrap()["detail"].as_str().unwrap_or("");
    assert!(
        status_detail.contains("session_id="),
        "status should contain session_id: {status_detail}"
    );
}

#[test]
fn playbook_snapshot_capture() {
    let (json, pass) = run_playbook_fixture("snapshot_capture.dsl");
    assert!(pass, "snapshot playbook should pass: {json:#}");

    let snapshots = json["snapshots"].as_array();
    assert!(
        snapshots.is_some() && !snapshots.unwrap().is_empty(),
        "should have snapshots: {json:#}"
    );
    let snap = &snapshots.unwrap()[0];
    assert_eq!(snap["id"], "after_echo", "snapshot id: {snap:#}");
    let panes = snap["panes"]
        .as_array()
        .expect("snapshot should have panes");
    assert!(!panes.is_empty(), "snapshot should have pane captures");
    let pane_text = panes[0]["screen_text"].as_str().unwrap_or("");
    assert!(
        pane_text.contains("snap_content_marker"),
        "snapshot pane text should contain marker: {pane_text}"
    );
}

#[test]
fn playbook_failing_assert() {
    let sandbox = BmuxCommandSandbox::new("run-playbook-fixture");
    let (json, pass) = run_playbook_fixture_in("failing_assert.dsl", &sandbox);
    assert!(!pass, "failing playbook should not pass: {json:#}");

    let steps = json["steps"].as_array().expect("steps should be array");
    // Find the assert-screen step that should have failed.
    let failed_step = steps
        .iter()
        .find(|s| s["action"] == "assert-screen" && s["status"] == "fail");
    assert!(
        failed_step.is_some(),
        "should have a failed assert-screen step: {json:#}"
    );
    let failed = failed_step.unwrap();

    // Verify structured failure fields are present.
    assert!(
        failed.get("expected").is_some() && !failed["expected"].is_null(),
        "failed step should have 'expected' field: {failed:#}"
    );
    assert_eq!(
        failed["expected"].as_str().unwrap(),
        "nonexistent_string_xyz",
        "expected should be the contains pattern"
    );
    assert!(
        failed.get("actual").is_some() && !failed["actual"].is_null(),
        "failed step should have 'actual' field: {failed:#}"
    );
    // The actual screen text should contain the real output from the playbook.
    assert!(
        failed["actual"].as_str().unwrap().contains("real_output"),
        "actual should contain the real screen text: {failed:#}"
    );

    // Verify failure_captures is present with at least one pane.
    let captures = failed["failure_captures"].as_array();
    assert!(
        captures.is_some() && !captures.unwrap().is_empty(),
        "failed step should have failure_captures: {failed:#}"
    );
    let pane = &captures.unwrap()[0];
    assert!(
        pane["screen_text"]
            .as_str()
            .unwrap_or("")
            .contains("real_output"),
        "failure_captures pane should contain real_output: {pane:#}"
    );

    // Verify sandbox_root is included for failed playbooks.
    assert!(
        json.get("sandbox_root").is_some() && !json["sandbox_root"].is_null(),
        "failed playbook should have sandbox_root: {json:#}"
    );
    let root = json["sandbox_root"].as_str().unwrap();
    assert!(
        root.contains("bpb-"),
        "sandbox_root should be a bpb temp dir: {root}"
    );
    let root = std::path::Path::new(root);
    assert!(
        root.join("README.txt").is_file(),
        "failed playbook must retain bounded report, not a runtime: {}",
        root.display()
    );
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 1);
    std::fs::remove_dir_all(root).unwrap();
}

// ---------------------------------------------------------------------------
// Direct API tests (via lib.rs)
// ---------------------------------------------------------------------------

#[test]
fn parse_and_validate_fixtures() {
    let fixtures = [
        "alt_screen_exit_cursor.dsl",
        "alternate_screen_resize_shell_liveness.dsl",
        "synthetic_alt_sigint_reentry.dsl",
        "synthetic_alt_split_exit_reentry.dsl",
        "echo_hello.dsl",
        "echo_assert.dsl",
        "multi_pane.dsl",
        "programs_ends.dsl",
        "programs_long_advance.dsl",
        "programs_other_session.dsl",
        "programs_two_sessions.dsl",
        "programs_zoomed.dsl",
        "programs_own.dsl",
        "programs_real_attach.dsl",
        "programs_real_time.dsl",
        "programs_screen_differs.dsl",
        "wait_for_regex.dsl",
        "attach_scrollback.dsl",
        "send_keys_in_scrollback.dsl",
        "env_mode_clean.dsl",
        "screen_status.dsl",
        "snapshot_capture.dsl",
        "failing_assert.dsl",
        "assert_matches.dsl",
        "include_main.dsl",
        "timeout_wait_for.dsl",
        "timeout_playbook.dsl",
        "var_override.dsl",
        "continue_on_error.dsl",
        "shell_exit.dsl",
        "assert_matches_fail.dsl",
        "render_assert_idle.dsl",
        "render_assert_single_line_output.dsl",
        "render_assert_exact_trace_single_line.dsl",
        "render_assert_status_only.dsl",
        "render_assert_focus_change.dsl",
        "pane_indexes_count_from_one.dsl",
        "pane_index_zero.dsl",
        "render_assert_split_pane.dsl",
        "render_assert_resize_viewport.dsl",
        "render_assert_alt_screen_transition.dsl",
        "structured_reflow_basic.dsl",
        "structured_reflow_layout.dsl",
        "structured_reflow_scrollback.dsl",
    ];

    for name in fixtures.iter().chain(ATTACH_SIM_FIXTURES.iter()) {
        let path = fixtures_dir().join(name);
        let playbook = bmux_cli::playbook::parse_file(&path)
            .unwrap_or_else(|e| panic!("failed to parse {name}: {e:#}"));

        let errors = bmux_cli::playbook::validate(&playbook, false);
        assert!(
            errors.is_empty(),
            "validation errors for {name}: {errors:?}"
        );
    }
}

#[test]
fn attach_sim_fixtures_run_without_sandbox() {
    for name in ATTACH_SIM_FIXTURES {
        // How far the help scrolls depends on the plugins, whose keys it lists.
        if name.contains("help_overlay") && !cfg!(feature = "default") {
            continue;
        }
        let (json, pass) = run_playbook_fixture(name);
        assert!(pass, "attach-sim fixture {name} failed: {}", json["error"]);
    }
}

// ---------------------------------------------------------------------------
// Subprocess: render assertions
// ---------------------------------------------------------------------------

#[test]
#[cfg_attr(
    windows,
    ignore = "start-program needs a Unix host: a Windows console rewrites what a program writes"
)]
fn playbook_render_assert_idle() {
    assert_render_fixture_passes("render_assert_idle.dsl");
}

#[test]
#[cfg_attr(
    windows,
    ignore = "start-program needs a Unix host: a Windows console rewrites what a program writes"
)]
fn playbook_render_assert_single_line_output() {
    assert_render_fixture_passes("render_assert_single_line_output.dsl");
}

#[test]
fn playbook_render_assert_exact_trace_single_line() {
    assert_render_fixture_passes("render_assert_exact_trace_single_line.dsl");
}

#[test]
fn playbook_render_assert_status_only() {
    assert_render_fixture_passes("render_assert_status_only.dsl");
}

#[test]
fn playbook_render_assert_focus_change() {
    assert_render_fixture_passes("render_assert_focus_change.dsl");
}

#[test]
fn pane_steps_count_panes_from_one() {
    let (json, success) = run_playbook_fixture("pane_indexes_count_from_one.dsl");
    assert!(success, "{json:#}");
}

#[test]
fn there_is_no_pane_zero() {
    let (json, success) = run_playbook_fixture("pane_index_zero.dsl");
    assert!(!success, "{json:#}");
    let error = json.to_string();
    assert!(error.contains("pane index '0' not found"), "{json:#}");
}

#[test]
fn playbook_render_assert_split_pane() {
    assert_render_fixture_passes("render_assert_split_pane.dsl");
}

#[test]
fn playbook_render_assert_resize_viewport() {
    assert_render_fixture_passes("render_assert_resize_viewport.dsl");
}

#[test]
fn playbook_render_assert_alt_screen_transition() {
    assert_render_fixture_passes("render_assert_alt_screen_transition.dsl");
}

#[test]
#[cfg_attr(
    windows,
    ignore = "start-program needs a Unix host: a Windows console rewrites what a program writes"
)]
#[serial]
fn playbook_structured_reflow_basic() {
    let (json, pass) = run_playbook_fixture("structured_reflow_basic.dsl");
    assert!(pass, "structured reflow playbook should pass: {json:#}");
}

#[test]
#[serial]
fn playbook_structured_reflow_layout_changes() {
    let (json, pass) = run_playbook_fixture("structured_reflow_layout.dsl");
    assert!(
        pass,
        "structured reflow layout playbook should pass: {json:#}"
    );
}

#[test]
#[serial]
fn playbook_structured_reflow_scrollback() {
    let (json, pass) = run_playbook_fixture("structured_reflow_scrollback.dsl");
    assert!(
        pass,
        "structured reflow scrollback playbook should pass: {json:#}"
    );
}

fn assert_render_fixture_passes(fixture: &str) {
    let (json, pass) = run_playbook_fixture(fixture);
    assert!(pass, "render assertion should pass: {json:#}");
    let steps = json["steps"].as_array().unwrap();
    let assert_step = steps
        .iter()
        .find(|step| step["action"] == "assert-render")
        .expect("assert-render step should be present");
    assert_eq!(assert_step["status"], "pass");
    assert!(
        assert_step["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("render assertion passed")),
        "assert-render detail should summarize pass: {assert_step:#}"
    );
}

// ---------------------------------------------------------------------------
// Subprocess: assert-screen matches= (regex)
// ---------------------------------------------------------------------------

#[test]
fn playbook_assert_matches() {
    let (json, pass) = run_playbook_fixture("assert_matches.dsl");
    assert!(pass, "assert-screen matches= should pass: {json:#}");
    let steps = json["steps"].as_array().unwrap();
    let assert_step = steps
        .iter()
        .find(|s| s["action"] == "assert-screen")
        .expect("should have an assert-screen step");
    assert_eq!(
        assert_step["status"], "pass",
        "assert-screen matches= should pass"
    );
}

// ---------------------------------------------------------------------------
// Subprocess: dry-run
// ---------------------------------------------------------------------------

#[test]
fn playbook_dry_run() {
    let fixture = fixtures_dir().join("echo_hello.dsl");

    let sandbox = BmuxCommandSandbox::new("dry-run");
    let output = sandbox
        .command()
        .args(["playbook", "dry-run", "--json", fixture.to_str().unwrap()])
        .output()
        .expect("failed to run bmux playbook dry-run");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let json: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("JSON parse failed: {e}\nstdout: {stdout}\nstderr: {stderr}"));

    assert_eq!(json["valid"], true, "dry-run should be valid: {json:#}");

    let steps = json["steps"].as_array().expect("should have steps array");
    assert!(!steps.is_empty(), "dry-run should list steps: {json:#}");

    // Verify each step has index, action, and dsl fields.
    for step in steps {
        assert!(
            step.get("index").is_some(),
            "step should have index: {step:#}"
        );
        assert!(
            step.get("action").is_some(),
            "step should have action: {step:#}"
        );
        assert!(step.get("dsl").is_some(), "step should have dsl: {step:#}");
    }

    // Verify the dsl field contains recognizable DSL.
    let first_dsl = steps[0]["dsl"].as_str().unwrap_or("");
    assert!(
        first_dsl.starts_with("new-session"),
        "first step dsl should be new-session: {first_dsl}"
    );

    // Verify config section.
    assert!(
        json.get("config").is_some(),
        "dry-run should have config: {json:#}"
    );

    // Check errors is empty.
    let errors = json["errors"].as_array().expect("should have errors array");
    assert!(errors.is_empty(), "should have no errors: {json:#}");

    // Exit code should be 0.
    assert!(output.status.success(), "dry-run exit code should be 0");
}

// ---------------------------------------------------------------------------
// Direct API: run_playbook (async)
// ---------------------------------------------------------------------------

#[switchy_async::test]
async fn run_playbook_echo_pass() {
    let dsl = "\
@viewport cols=80 rows=24
@shell sh
new-session
send-keys keys='echo api_test_marker\\r'
wait-for pattern='api_test_marker' timeout=60000
assert-screen contains='api_test_marker'
";
    let (mut playbook, _) = bmux_cli::playbook::parse_dsl::parse_dsl(dsl).unwrap();
    playbook.config.binary = Some(support::bmux_binary());

    let result = bmux_cli::playbook::run(playbook, false).await.unwrap();
    assert!(result.pass, "playbook should pass: {:?}", result.error);
    assert!(
        result
            .steps
            .iter()
            .all(|s| s.status == bmux_cli::playbook::types::StepStatus::Pass),
        "all steps should pass: {:?}",
        result.steps
    );
}

#[switchy_async::test]
async fn run_playbook_failing_returns_fail() {
    let dsl = "\
@viewport cols=80 rows=24
@shell sh
new-session
send-keys keys='echo real_output\\r'
wait-for pattern='real_output' timeout=60000
assert-screen contains='nonexistent_xyz_api'
";
    let (mut playbook, _) = bmux_cli::playbook::parse_dsl::parse_dsl(dsl).unwrap();
    playbook.config.binary = Some(support::bmux_binary());

    let result = bmux_cli::playbook::run(playbook, false).await.unwrap();
    assert!(!result.pass, "playbook should fail");

    let failed = result
        .steps
        .iter()
        .find(|s| s.status == bmux_cli::playbook::types::StepStatus::Fail);
    assert!(failed.is_some(), "should have a failed step");

    let f = failed.unwrap();
    assert!(f.expected.is_some(), "failed step should have expected");
    assert!(f.actual.is_some(), "failed step should have actual");
    assert!(
        f.failure_captures.is_some(),
        "failed step should have failure_captures"
    );
    // A failed playbook keeps its sandbox's directory for its reader.
    let kept = result.sandbox_root.expect("a failed playbook's sandbox");
    std::fs::remove_dir_all(kept).unwrap();
}

// ---------------------------------------------------------------------------
// Direct API: end-to-end recording → playbook → execution
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// G: Include system tests
// ---------------------------------------------------------------------------

#[test]
fn playbook_include_basic() {
    let (json, pass) = run_playbook_fixture("include_main.dsl");
    assert!(pass, "include playbook should pass: {json:#}");

    let steps = json["steps"].as_array().expect("steps should be array");
    // The included file has new-session + send-keys + wait-for (3 steps),
    // then the main file adds assert-screen (1 step) = 4 total.
    assert!(
        steps.len() >= 4,
        "should have steps from both files: {json:#}"
    );
    // The first step should be new-session (from included file).
    assert_eq!(
        steps[0]["action"], "new-session",
        "first step should be new-session from include"
    );
    // The last step should be assert-screen (from main file).
    let last = steps.last().unwrap();
    assert_eq!(
        last["action"], "assert-screen",
        "last step should be assert-screen from main file: {json:#}"
    );
}

#[test]
fn playbook_include_validates() {
    let path = fixtures_dir().join("include_main.dsl");
    let playbook = bmux_cli::playbook::parse_file(&path)
        .unwrap_or_else(|e| panic!("failed to parse include_main.dsl: {e:#}"));

    let errors = bmux_cli::playbook::validate(&playbook, false);
    assert!(
        errors.is_empty(),
        "include playbook should validate: {errors:?}"
    );

    // Verify we have steps from both the main and included files.
    assert!(
        playbook.steps.len() >= 4,
        "should have merged steps from include: {} steps",
        playbook.steps.len()
    );
}

// ---------------------------------------------------------------------------
// H: Timeout behavior tests
// ---------------------------------------------------------------------------

#[test]
fn playbook_wait_for_timeout() {
    let (json, pass) = run_playbook_fixture("timeout_wait_for.dsl");
    assert!(!pass, "wait-for timeout playbook should fail: {json:#}");

    let steps = json["steps"].as_array().expect("steps should be array");
    let wait_step = steps
        .iter()
        .find(|s| s["action"] == "wait-for" && s["status"] == "fail");
    assert!(
        wait_step.is_some(),
        "should have a failed wait-for step: {json:#}"
    );

    let ws = wait_step.unwrap();
    let detail = ws["detail"].as_str().unwrap_or("");
    assert!(
        detail.contains("timed out"),
        "detail should mention timeout: {detail}"
    );
    // Verify structured failure fields.
    assert!(
        ws.get("expected").is_some() && !ws["expected"].is_null(),
        "wait-for timeout should have expected field: {ws:#}"
    );
    assert!(
        ws.get("actual").is_some() && !ws["actual"].is_null(),
        "wait-for timeout should have actual field: {ws:#}"
    );
}

#[test]
fn playbook_level_timeout_skips_remaining() {
    let (json, pass) = run_playbook_fixture("timeout_playbook.dsl");
    assert!(!pass, "playbook timeout should fail: {json:#}");

    let steps = json["steps"].as_array().expect("steps should be array");
    // Find a step with status "skip" and detail containing "playbook timeout".
    let skipped = steps.iter().find(|s| s["status"] == "skip");
    assert!(
        skipped.is_some(),
        "should have a skipped step from playbook timeout: {json:#}"
    );
    let detail = skipped.unwrap()["detail"].as_str().unwrap_or("");
    assert!(
        detail.contains("playbook timeout"),
        "skipped step should mention playbook timeout: {detail}"
    );

    // Verify either the top-level error mentions timeout, or a step was skipped.
    let error = json["error"].as_str().unwrap_or("");
    let has_skip = steps.iter().any(|s| s["status"] == "skip");
    assert!(
        error.contains("exceeded after") || error.contains("timeout") || has_skip,
        "should show timeout info: error={error}, steps={json:#}"
    );
}

// ---------------------------------------------------------------------------
// I: from-recording CLI integration test
// ---------------------------------------------------------------------------

/// Run `bmux ARGS...` in `sandbox`; it must succeed. Returns its stdout and stderr.
#[cfg(feature = "bundled-plugin-recording")]
fn run_bmux(sandbox: &BmuxCommandSandbox, args: &[&str]) -> (String, String) {
    let output = sandbox
        .command()
        .args(args)
        .env("BMUX_PLAYBOOK_ENV_MODE", "clean")
        .output()
        .expect("run bmux");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "bmux {args:?} failed. stdout: {stdout}\nstderr: {stderr}"
    );
    (stdout, stderr)
}

/// Record the playbook `name`, convert the recording, and run the result, with
/// `sh` as the shell and a snapshot `end` added. Returns the report of the
/// recorded run, the converted playbook, and the report of its run.
#[cfg(feature = "bundled-plugin-recording")]
fn record_convert_and_run(name: &str) -> (serde_json::Value, String, serde_json::Value) {
    let (recorded, dsl, warnings, report) = record_convert_and_run_with_warnings(name);
    assert!(!warnings.contains("warning:"), "{warnings}\n{dsl}");
    (recorded, dsl, report)
}

/// As [`record_convert_and_run`], with what the conversion warned of.
#[cfg(feature = "bundled-plugin-recording")]
fn record_convert_and_run_with_warnings(
    name: &str,
) -> (serde_json::Value, String, String, serde_json::Value) {
    let sandbox = BmuxCommandSandbox::new("from-recording");
    let fixture = fixtures_dir().join(name);
    let (stdout, _) = run_bmux(
        &sandbox,
        &[
            "playbook",
            "run",
            "--json",
            "--record",
            fixture.to_str().unwrap(),
        ],
    );
    let recorded: serde_json::Value = serde_json::from_str(&stdout).expect("report of the run");
    let id = recorded["recording_id"].as_str().expect("recording id");

    let (dsl, warnings) = run_bmux(&sandbox, &["playbook", "from-recording", id]);

    // A recording does not say which shell its panes ran.
    let again = sandbox.root.path().join("again.dsl");
    std::fs::write(&again, format!("@shell sh\n{dsl}snapshot id=end\n")).unwrap();
    let output = sandbox
        .command()
        .args(["playbook", "run", "--json", again.to_str().unwrap()])
        .env("BMUX_PLAYBOOK_ENV_MODE", "clean")
        .output()
        .expect("run the converted playbook");
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("report of the converted playbook");
    assert_eq!(report["pass"], true, "{dsl}\n{report:#}");
    (recorded, dsl, warnings, report)
}

/// Whatever was typed, the playbook's parser reads the same bytes back.
#[cfg(all(feature = "playbook-host", feature = "bundled-plugin-recording"))]
#[test]
fn playbook_from_recording_keys_survive_the_parser() {
    let all: Vec<u8> = (0..=u8::MAX).collect();
    for data in [
        all.as_slice(),
        b"echo ${HOME} $HOME $$ $\\{",
        "é ${HOME} '\"".as_bytes(),
        b"\\'",
        b"a\\",
    ] {
        let event = bmux_recording_protocol::RecordingEventEnvelope {
            seq: 1,
            mono_ns: 0,
            wall_epoch_ms: 0,
            session_id: Some(switchy_uuid::Uuid::from_u128(1)),
            pane_id: Some(switchy_uuid::Uuid::from_u128(2)),
            client_id: None,
            kind: bmux_recording_protocol::RecordingEventKind::PaneInputRaw,
            payload: bmux_recording_protocol::RecordingPayload::Bytes {
                data: data.to_vec(),
            },
        };
        let dsl = bmux_recording_plugin::from_recording::events_to_playbook(&[event], Vec::new())
            .playbook;
        let (playbook, _) = bmux_playbook::parse_dsl::parse_dsl(&dsl)
            .unwrap_or_else(|error| panic!("{dsl}: {error:#}"));
        let typed: Vec<u8> = playbook
            .steps
            .iter()
            .filter_map(|step| match &step.action {
                bmux_playbook::types::Action::SendKeys { keys, .. } => Some(keys.as_slice()),
                _ => None,
            })
            .flatten()
            .copied()
            .collect();
        // Variables are resolved when the step runs; `$$` is how it reads `$`.
        let typed = if data.is_ascii() {
            String::from_utf8(typed)
                .unwrap()
                .replace("$${", "${")
                .into_bytes()
        } else {
            typed
        };
        assert_eq!(typed, data, "{dsl}");
    }
}

/// Names and dates that differ in each run, a password, and a shell that ends.
#[cfg(feature = "bundled-plugin-recording")]
#[test]
#[serial]
fn playbook_from_recording_what_differs_and_ends() {
    let (_, dsl, warnings, _) = record_convert_and_run_with_warnings("record_what_differs.dsl");
    assert!(dsl.contains("pane process exited"), "{dsl}");
    // An `exit` alone gets none, which also needs the notice's text to be the known one.
    assert_eq!(warnings.matches("warning:").count(), 1, "{warnings}");
    assert!(warnings.contains("no pane showed"), "{warnings}");
    assert!(!warnings.contains("hunter2"), "{warnings}");
}

/// A recording started in a session that already has two panes, with the focus on the first.
#[cfg(feature = "bundled-plugin-recording")]
#[switchy_async::test]
#[serial]
async fn playbook_from_recording_started_inside_a_session() {
    let sandbox = BmuxCommandSandbox::new("from-recording-inside");
    let mut child = sandbox
        .command()
        .args(["playbook", "interactive", "--viewport", "90x28"])
        .args(["--shell", "sh", "--timeout", "240"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn bmux playbook interactive");
    let _guard = ProcessGuard::new(&child);
    let mut ready = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(child.stdout.take().expect("stdout")),
        &mut ready,
    )
    .expect("ready message");
    let ready: serde_json::Value = serde_json::from_str(ready.trim()).expect("ready JSON");
    let endpoint = endpoint_from_socket_path(ready["socket"].as_str().expect("socket"));
    let stream = bmux_ipc::transport::LocalIpcStream::connect(&endpoint)
        .await
        .expect("connect to the interactive playbook");
    let (reader, mut writer) = switchy_async::io::split(stream);
    let mut reader = switchy_async::io::BufReader::new(reader);

    // The sandbox's own server, as a user in another terminal reaches it.
    let root = PathBuf::from(ready["sandbox_root"].as_str().expect("sandbox root"));
    let bmux = |args: &[&str]| {
        let output = sandbox
            .command()
            .args(args)
            .env("BMUX_CONFIG_DIR", root.join("c"))
            .env("BMUX_RUNTIME_DIR", root.join("r"))
            .env("BMUX_DATA_DIR", root.join("d"))
            .env("BMUX_STATE_DIR", root.join("s"))
            .output()
            .expect("run bmux");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            output.status.success(),
            "bmux {args:?} failed. stdout: {stdout}\nstderr: {stderr}"
        );
        stdout
    };

    // One prompt on every system, on a screen without the shell's own: that can have several
    // lines. The converted playbook's shells have their own until it types this too.
    // Each time it follows a word of its own, which is not typed in one piece.
    let prompt = |pane: u32, word: &str| {
        // A space first: the first key after a pane's size changed can get lost in Git for
        // Windows' shells.
        let typed = r#" PS1="$ "; printf "\\033[2J\\033[H%sdy\\n" "#;
        [
            format!("send-keys keys='{typed}{word}\\r' pane={pane}"),
            format!("wait-for pattern='^{word}dy\\n\\$$' pane={pane} timeout=60000"),
        ]
    };
    let [upper_prompt, upper_ready] = &prompt(1, "rea");
    let [lower_prompt, lower_ready] = &prompt(2, "rea");
    let [upper_again, upper_steady] = &prompt(1, "stea");
    let [lower_again, lower_steady] = &prompt(2, "stea");
    // Both panes are quiet when the recording begins: a resized one may be drawn again.
    let before = [
        "new-session",
        "split-pane direction=horizontal",
        lower_prompt,
        lower_ready,
        "focus-pane target=1",
        upper_prompt,
        upper_ready,
        "send-keys keys='echo unrecorded\\r'",
        "wait-for pattern='\\nunrecorded\\n.+' pane=1 timeout=60000",
    ];
    let during = [
        upper_again,
        upper_steady,
        "send-keys keys='echo upper\\r'",
        "wait-for pattern='\\nupper\\n.+' pane=1 timeout=60000",
        "focus-pane target=2",
        lower_again,
        lower_steady,
        "send-keys keys='echo lower\\r'",
        "wait-for pattern='\\nlower\\n.+' pane=2 timeout=60000",
    ];
    let started = before.len();
    let private = [
        "send-keys keys='echo typed-$((1 + 1))\\r'",
        "wait-for pattern='\\ntyped-2\\n.+' pane=2 timeout=60000",
    ];
    let private_started = started + during.len();
    let steps = before.into_iter().chain(during).chain(private);
    for (index, dsl) in steps.enumerate() {
        if index == started {
            bmux(&["recording", "start", "--name", "inside"]);
        }
        if index == private_started {
            bmux(&["recording", "stop"]);
            bmux(&[
                "recording",
                "start",
                "--name",
                "private",
                "--no-capture-input",
            ]);
        }
        let id = format!("step-{index}");
        send_json_line(
            &mut writer,
            &serde_json::json!({"op":"command","request_id":id,"dsl":dsl}),
        )
        .await;
        let response = read_response_for_request_id(&mut reader, &id).await;
        assert_eq!(response["status"], "ok", "{dsl}: {response:#}");
    }
    bmux(&["recording", "stop"]);
    let dsl = bmux(&["playbook", "from-recording", "inside"]);
    let private = bmux(&["playbook", "from-recording", "private"]);
    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"quit","request_id":"quit"}),
    )
    .await;
    read_response_for_request_id(&mut reader, "quit").await;
    let _ = child.wait();

    // What was typed is left out, and the playbook says so.
    assert!(!private.contains("send-keys"), "{private}");
    assert!(
        private.contains("\n# warning: the recording holds no typed input"),
        "{private}"
    );

    assert!(!dsl.contains("unrecorded"), "{dsl}");
    assert!(!dsl.contains("# warning"), "{dsl}");
    assert!(
        dsl.contains(
            "@viewport cols=90 rows=28\n\nnew-session\nsplit-pane direction=horizontal\n\
             focus-pane target=1\n"
        ),
        "{dsl}"
    );
    let again = sandbox.root.path().join("again.dsl");
    std::fs::write(&again, format!("@shell sh\n{dsl}snapshot id=end\n")).unwrap();
    let (report, _) = run_bmux(
        &sandbox,
        &["playbook", "run", "--json", again.to_str().unwrap()],
    );
    let screens = end_screens(&serde_json::from_str(&report).expect("report"));
    let [(1, false, upper), (2, true, lower)] = screens.as_slice() else {
        panic!("{screens:?}");
    };
    assert!(upper.contains("\nupper\n"), "{upper}");
    assert!(lower.contains("\nlower\n"), "{lower}");
}

/// Index, focus and text of each pane in the snapshot `end`.
#[cfg(feature = "bundled-plugin-recording")]
fn end_screens(report: &serde_json::Value) -> Vec<(u64, bool, String)> {
    let snapshot = report["snapshots"]
        .as_array()
        .and_then(|all| all.iter().find(|snapshot| snapshot["id"] == "end"))
        .unwrap_or_else(|| panic!("no snapshot: {report:#}"));
    snapshot["panes"]
        .as_array()
        .expect("panes")
        .iter()
        .map(|pane| {
            (
                pane["index"].as_u64().expect("index"),
                pane["focused"].as_bool().expect("focused"),
                pane["screen_text"].as_str().expect("text").to_string(),
            )
        })
        .collect()
}

#[cfg(feature = "bundled-plugin-recording")]
#[test]
fn playbook_from_recording_cli() {
    let (_, dsl, _) = record_convert_and_run("echo_hello.dsl");
    for part in [
        "\nnew-session\n",
        "\nsend-keys keys='",
        "\nwait-for pattern='",
    ] {
        assert!(dsl.contains(part), "no {part:?} in: {dsl}");
    }
    // Typed, it has a space: a step waits for the output, or looks for it after the prompt
    // that came with it.
    let expects_output = |line: &str| {
        (line.starts_with("wait-for pattern='") || line.starts_with("assert-screen "))
            && line.contains("hello_world_test")
    };
    assert!(dsl.lines().any(expects_output), "{dsl}");
}

#[cfg(feature = "bundled-plugin-recording")]
#[test]
fn playbook_from_recording_two_panes() {
    let (recorded, dsl, report) = record_convert_and_run("record_two_panes.dsl");
    for part in [
        "\n@viewport cols=80 rows=24\n",
        "\nsplit-pane direction=vertical ratio=0.30\n",
        "\nresize-viewport cols=100 rows=30\n",
        "\nfocus-pane target=1\n",
    ] {
        assert!(dsl.contains(part), "no {part:?} in: {dsl}");
    }
    assert!(!dsl.contains("\nsleep"), "it can wait instead: {dsl}");
    let screens = end_screens(&recorded);
    assert_eq!(screens.len(), 2, "{recorded:#}");
    assert_eq!(end_screens(&report), screens, "{dsl}");
}

// ---------------------------------------------------------------------------
// C: assert-screen matches= failure tests
// ---------------------------------------------------------------------------

#[test]
fn playbook_assert_matches_fail() {
    let (json, pass) = run_playbook_fixture("assert_matches_fail.dsl");
    assert!(
        !pass,
        "matches= on non-matching regex should fail: {json:#}"
    );

    let steps = json["steps"].as_array().expect("steps should be array");
    let failed = steps
        .iter()
        .find(|s| s["action"] == "assert-screen" && s["status"] == "fail");
    assert!(
        failed.is_some(),
        "should have a failed assert-screen step: {json:#}"
    );

    let f = failed.unwrap();
    assert!(
        f.get("expected").is_some() && !f["expected"].is_null(),
        "should have expected field: {f:#}"
    );
    assert!(
        f.get("actual").is_some() && !f["actual"].is_null(),
        "should have actual field (screen text): {f:#}"
    );
    assert!(
        f.get("failure_captures").is_some() && !f["failure_captures"].is_null(),
        "should have failure_captures: {f:#}"
    );
    // The actual screen text should contain the real output.
    assert!(
        f["actual"].as_str().unwrap_or("").contains("real_output"),
        "actual should contain 'real_output': {f:#}"
    );
}

#[test]
fn playbook_assert_matches_invalid_regex() {
    let (json, pass) = run_playbook_fixture("assert_matches_invalid_regex.dsl");
    assert!(!pass, "invalid regex should fail: {json:#}");

    let steps = json["steps"].as_array().expect("steps should be array");
    let failed = steps
        .iter()
        .find(|s| s["action"] == "assert-screen" && s["status"] == "fail");
    assert!(
        failed.is_some(),
        "should have a failed assert-screen step: {json:#}"
    );
    let detail = failed.unwrap()["detail"].as_str().unwrap_or("");
    assert!(
        detail.to_lowercase().contains("regex"),
        "detail should mention regex error: {detail}"
    );
}

// ---------------------------------------------------------------------------
// A: Interactive mode integration test
// ---------------------------------------------------------------------------

/// Guard that kills a child process on drop (for test cleanup).
struct ProcessGuard {
    pid: u32,
}

impl ProcessGuard {
    fn new(child: &std::process::Child) -> Self {
        Self { pid: child.id() }
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        // Best-effort kill on test failure/panic.
        let _ = std::process::Command::new("kill")
            .args(["-9", &self.pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

#[cfg(unix)]
#[test]
#[serial]
fn a_long_advance_ends_with_an_interactive_session() {
    use std::io::{BufRead as _, BufReader, Write as _};

    let sandbox = BmuxCommandSandbox::new("interactive-long-advance");
    let mut child = sandbox
        .command()
        .args([
            "playbook",
            "interactive",
            "--shell",
            "sh",
            "--timeout",
            "10",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("failed to spawn bmux playbook interactive");
    let _guard = ProcessGuard::new(&child);
    let mut ready = String::new();
    BufReader::new(child.stdout.take().expect("stdout should be piped"))
        .read_line(&mut ready)
        .expect("failed to read ready message");
    let ready: serde_json::Value = serde_json::from_str(&ready).expect("ready message");
    let socket = ready["socket"].as_str().expect("socket path");
    let address = bmux_socket_path::address(Path::new(socket)).expect("socket address");
    let mut stream = std::os::unix::net::UnixStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(60)))
        .expect("read timeout");
    for dsl in [
        "new-session",
        "start-program name=log",
        "advance ms=100000000000000",
    ] {
        let command = serde_json::json!({"op": "command", "request_id": dsl, "dsl": dsl});
        writeln!(stream, "{command}").expect("failed to write a command");
    }
    let answers: Vec<serde_json::Value> = BufReader::new(stream)
        .lines()
        .map(|line| line.expect("the session should answer when its time is over"))
        .map(|line| serde_json::from_str(&line).expect("an answer"))
        .collect();
    child.wait().expect("the session should end");
    let answer = |id: &str| {
        answers
            .iter()
            .find(|answer| answer["request_id"] == id)
            .unwrap_or_else(|| panic!("no answer to {id}: {answers:#?}"))
    };
    assert_eq!(answer("start-program name=log")["status"], "ok");
    let advance = answer("advance ms=100000000000000");
    assert_ne!(advance["status"], "ok", "{advance:#}");
    assert!(
        advance.to_string().contains("session timeout exceeded"),
        "{advance:#}"
    );
}

#[switchy_async::test]
#[serial]
async fn interactive_mode_basic() {
    use std::process::Stdio;
    use switchy_async::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};

    // Step 1: Spawn the interactive session.
    let sandbox = BmuxCommandSandbox::new("interactive-mode-basic");
    let mut child = sandbox
        .command()
        .args([
            "playbook",
            "interactive",
            "--viewport",
            "80x24",
            "--shell",
            "sh",
            "--timeout",
            "120",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn bmux playbook interactive");

    let _guard = ProcessGuard::new(&child);

    // Step 2: Read the ready message from stdout.
    let stdout = child.stdout.take().expect("stdout should be piped");
    let mut stdout_reader = std::io::BufReader::new(stdout);
    let mut ready_line = String::new();
    std::io::BufRead::read_line(&mut stdout_reader, &mut ready_line)
        .expect("failed to read ready message");

    let ready: serde_json::Value = serde_json::from_str(ready_line.trim())
        .unwrap_or_else(|e| panic!("failed to parse ready message: {e}\nline: {ready_line}"));

    assert_eq!(ready["status"], "ready", "ready message: {ready:#}");
    let socket_path = ready["socket"]
        .as_str()
        .expect("ready message should have socket path");

    // Step 3: Connect to the socket using the cross-platform IPC abstraction.
    let endpoint = endpoint_from_socket_path(socket_path);
    // The listener is bound before the ready line is printed.
    let stream = bmux_ipc::transport::LocalIpcStream::connect(&endpoint)
        .await
        .unwrap_or_else(|error| panic!("failed to connect to socket: {socket_path}: {error}"));

    let (reader, mut writer) = switchy_async::io::split(stream);
    let mut reader = TokioBufReader::new(reader);

    // Helper: send JSON op and read response.
    async fn send_op(
        writer: &mut (impl switchy_async::io::AsyncWrite + Unpin),
        reader: &mut (impl AsyncBufReadExt + Unpin),
        payload: &serde_json::Value,
    ) -> serde_json::Value {
        let request_id = payload
            .get("request_id")
            .and_then(serde_json::Value::as_str)
            .map(std::string::ToString::to_string);
        writer
            .write_all(format!("{}\n", payload).as_bytes())
            .await
            .expect("failed to write command payload");
        writer.flush().await.expect("failed to flush");

        loop {
            let mut line = String::new();
            reader
                .read_line(&mut line)
                .await
                .expect("failed to read response");
            let parsed: serde_json::Value = serde_json::from_str(line.trim())
                .unwrap_or_else(|e| panic!("failed to parse response: {e}\nline: {line}"));
            match request_id.as_deref() {
                Some(expected) => {
                    if parsed
                        .get("request_id")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|actual| actual == expected)
                    {
                        return parsed;
                    }
                }
                None => return parsed,
            }
        }
    }

    // Step 4: Send commands and verify responses.

    // new-session
    let resp = send_op(
        &mut writer,
        &mut reader,
        &serde_json::json!({"op":"command","request_id":"basic-new","dsl":"new-session"}),
    )
    .await;
    assert_eq!(resp["status"], "ok", "new-session response: {resp:#}");
    assert_eq!(resp["action"], "new-session");

    // send-keys
    let resp = send_op(
        &mut writer,
        &mut reader,
        &serde_json::json!({"op":"command","request_id":"basic-keys","dsl":"send-keys keys='echo interactive_test\\r'"}),
    )
    .await;
    assert_eq!(resp["status"], "ok", "send-keys response: {resp:#}");

    // Wait for the shell's output rather than for a guessed delay.
    let resp = send_op(
        &mut writer,
        &mut reader,
        &serde_json::json!({"op":"command","request_id":"basic-wait","dsl":"wait-for pattern='interactive_test' timeout=60000"}),
    )
    .await;
    assert_eq!(resp["status"], "ok", "wait-for response: {resp:#}");

    // screen
    let resp = send_op(
        &mut writer,
        &mut reader,
        &serde_json::json!({"op":"hydrate","request_id":"basic-screen","kind":"screen_full"}),
    )
    .await;
    assert_eq!(resp["status"], "ok", "screen response: {resp:#}");
    let panes = resp["panes"].as_array().expect("screen should have panes");
    assert!(!panes.is_empty(), "should have at least one pane");
    let screen_text = panes[0]["screen_text"].as_str().unwrap_or("");
    assert!(
        screen_text.contains("interactive_test"),
        "screen should contain 'interactive_test': {screen_text}"
    );

    // assert-screen
    let resp = send_op(
        &mut writer,
        &mut reader,
        &serde_json::json!({"op":"command","request_id":"basic-assert-ok","dsl":"assert-screen contains='interactive_test'"}),
    )
    .await;
    assert_eq!(resp["status"], "ok", "assert-screen response: {resp:#}");

    // status
    let resp = send_op(
        &mut writer,
        &mut reader,
        &serde_json::json!({"op":"status","request_id":"basic-status"}),
    )
    .await;
    assert_eq!(resp["status"], "ok", "status response: {resp:#}");
    assert!(
        resp.get("session_id").is_some() && !resp["session_id"].is_null(),
        "status should have session_id: {resp:#}"
    );
    assert!(
        resp.get("pane_count").is_some(),
        "status should have pane_count: {resp:#}"
    );
    assert!(
        resp.get("focused_pane").is_some(),
        "status should have focused_pane: {resp:#}"
    );

    // Test interactive failure response includes pane captures.
    let resp = send_op(
        &mut writer,
        &mut reader,
        &serde_json::json!({"op":"command","request_id":"basic-assert-fail","dsl":"assert-screen contains='nonexistent_interactive_xyz'"}),
    )
    .await;
    assert_eq!(resp["status"], "fail", "assert should fail: {resp:#}");
    // Verify pane captures are included on failure.
    let fail_panes = resp["panes"].as_array();
    assert!(
        fail_panes.is_some() && !fail_panes.unwrap().is_empty(),
        "interactive failure should include pane captures: {resp:#}"
    );

    // subscribe for push output events
    let resp = send_op(
        &mut writer,
        &mut reader,
        &serde_json::json!({"op":"subscribe","request_id":"basic-subscribe","event_types":["pane_output","cursor_delta","screen_delta","watchpoint_hit"]}),
    )
    .await;
    assert_eq!(resp["status"], "ok", "subscribe response: {resp:#}");
    assert_eq!(resp["action"], "subscribe");

    // send-keys to trigger output while subscribed
    let resp = send_op(
        &mut writer,
        &mut reader,
        &serde_json::json!({"op":"command","request_id":"basic-keys-2","dsl":"send-keys keys='echo push_test_marker\\r'"}),
    )
    .await;
    assert_eq!(resp["status"], "ok", "send-keys response: {resp:#}");

    let resp = send_op(
        &mut writer,
        &mut reader,
        &serde_json::json!({"op":"command","request_id":"basic-wait-marker","dsl":"wait-for pattern='push_test_marker' timeout=60000"}),
    )
    .await;
    assert_eq!(resp["status"], "ok", "wait-for marker response: {resp:#}");

    // The marker is on screen once wait-for answers: hydrate reads that state.

    // Drain any push events that arrived.
    let resp = send_op(
        &mut writer,
        &mut reader,
        &serde_json::json!({"op":"hydrate","request_id":"basic-screen-2","kind":"screen_full"}),
    )
    .await;
    assert_eq!(resp["status"], "ok", "screen after subscribe: {resp:#}");
    // The screen text should contain our marker.
    let empty_vec = vec![];
    let panes = resp["panes"].as_array().unwrap_or(&empty_vec);
    let screen_has_marker = panes.iter().any(|p| {
        p["screen_text"]
            .as_str()
            .unwrap_or("")
            .contains("push_test_marker")
    });
    assert!(
        screen_has_marker,
        "screen should contain push_test_marker after subscribe"
    );

    // unsubscribe
    let resp = send_op(
        &mut writer,
        &mut reader,
        &serde_json::json!({"op":"unsubscribe","request_id":"basic-unsubscribe"}),
    )
    .await;
    assert_eq!(resp["status"], "ok", "unsubscribe response: {resp:#}");
    assert_eq!(resp["action"], "unsubscribe");

    // quit
    let resp = send_op(
        &mut writer,
        &mut reader,
        &serde_json::json!({"op":"quit","request_id":"basic-quit"}),
    )
    .await;
    assert_eq!(resp["status"], "ok", "quit response: {resp:#}");
    assert_eq!(resp["action"], "quit");

    // Wait for the child to exit.
    let _ = child.wait();
}

#[switchy_async::test]
#[serial]
async fn interactive_mode_json_screen_delta_formats() {
    use std::process::Stdio;
    use switchy_async::io::BufReader as TokioBufReader;

    let sandbox = BmuxCommandSandbox::new("interactive-mode-screen-delta");
    let mut child = sandbox
        .command()
        .args([
            "playbook",
            "interactive",
            "--viewport",
            "80x24",
            "--shell",
            "sh",
            "--timeout",
            "120",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn bmux playbook interactive");

    let _guard = ProcessGuard::new(&child);

    let stdout = child.stdout.take().expect("stdout should be piped");
    let mut stdout_reader = std::io::BufReader::new(stdout);
    let mut ready_line = String::new();
    std::io::BufRead::read_line(&mut stdout_reader, &mut ready_line)
        .expect("failed to read ready message");
    let ready: serde_json::Value = serde_json::from_str(ready_line.trim())
        .unwrap_or_else(|e| panic!("failed to parse ready message: {e}\nline: {ready_line}"));
    let socket_path = ready["socket"]
        .as_str()
        .expect("ready message should have socket path");

    let endpoint = endpoint_from_socket_path(socket_path);
    // The listener is bound before the ready line is printed.
    let stream = bmux_ipc::transport::LocalIpcStream::connect(&endpoint)
        .await
        .unwrap_or_else(|error| panic!("failed to connect to socket: {socket_path}: {error}"));
    let (reader, mut writer) = switchy_async::io::split(stream);
    let mut reader = TokioBufReader::new(reader);

    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"command","request_id":"r-new","dsl":"new-session"}),
    )
    .await;
    let new_session = read_response_for_request_id(&mut reader, "r-new").await;
    assert_eq!(new_session["action"], "new-session", "new-session response");
    assert_eq!(new_session["request_id"], "r-new");

    send_json_line(
        &mut writer,
        &serde_json::json!({
            "op":"subscribe",
            "request_id":"r-sub-1",
            "client":"llm-agent",
            "event_types":["screen_delta"],
            "screen_delta_format":"line_ops"
        }),
    )
    .await;
    let subscribe_1 = read_response_for_request_id(&mut reader, "r-sub-1").await;
    assert_eq!(subscribe_1["action"], "subscribe");

    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"command","request_id":"r-keys-1","dsl":"send-keys keys='echo line_ops_marker\\r'"}),
    )
    .await;
    let keys_1 = read_response_for_request_id(&mut reader, "r-keys-1").await;
    assert_eq!(keys_1["status"], "ok");

    let line_ops_event = read_until_json(&mut reader, 80, "line_ops screen_delta", |msg| {
        msg["type"] == "event" && msg["event_type"] == "screen_delta"
    })
    .await;
    assert_eq!(line_ops_event["screen_delta"]["format"], "line_ops");

    send_json_line(
        &mut writer,
        &serde_json::json!({
            "op":"subscribe",
            "request_id":"r-sub-2",
            "event_types":["screen_delta"],
            "screen_delta_format":"unified_diff"
        }),
    )
    .await;
    let subscribe_2 = read_response_for_request_id(&mut reader, "r-sub-2").await;
    assert_eq!(subscribe_2["action"], "subscribe");

    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"command","request_id":"r-keys-2","dsl":"send-keys keys='echo unified_diff_marker\\r'"}),
    )
    .await;
    let keys_2 = read_response_for_request_id(&mut reader, "r-keys-2").await;
    assert_eq!(keys_2["status"], "ok");

    let unified_diff_event = read_until_json(&mut reader, 80, "unified_diff screen_delta", |msg| {
        msg["type"] == "event" && msg["event_type"] == "screen_delta"
    })
    .await;
    assert_eq!(unified_diff_event["screen_delta"]["format"], "unified_diff");
    let diff = unified_diff_event["screen_delta"]["diff"]
        .as_str()
        .unwrap_or("");
    assert!(
        diff.contains("@@"),
        "unified diff payload should include hunks"
    );

    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"quit","request_id":"r-quit"}),
    )
    .await;
    let quit = read_response_for_request_id(&mut reader, "r-quit").await;
    assert_eq!(quit["action"], "quit", "expected quit response");

    let _ = child.wait();
}

#[switchy_async::test]
#[serial]
async fn interactive_mode_watchpoint_event_burst_cursor_delta_hit() {
    use std::process::Stdio;
    use switchy_async::io::BufReader as TokioBufReader;

    let sandbox = BmuxCommandSandbox::new("interactive-mode-watchpoint-cursor");
    let mut child = sandbox
        .command()
        .args([
            "playbook",
            "interactive",
            "--viewport",
            "80x24",
            "--shell",
            "sh",
            "--timeout",
            "120",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn bmux playbook interactive");

    let _guard = ProcessGuard::new(&child);

    let stdout = child.stdout.take().expect("stdout should be piped");
    let mut stdout_reader = std::io::BufReader::new(stdout);
    let mut ready_line = String::new();
    std::io::BufRead::read_line(&mut stdout_reader, &mut ready_line)
        .expect("failed to read ready message");
    let ready: serde_json::Value = serde_json::from_str(ready_line.trim())
        .unwrap_or_else(|e| panic!("failed to parse ready message: {e}\nline: {ready_line}"));
    let socket_path = ready["socket"]
        .as_str()
        .expect("ready message should have socket path");

    let endpoint = endpoint_from_socket_path(socket_path);
    // The listener is bound before the ready line is printed.
    let stream = bmux_ipc::transport::LocalIpcStream::connect(&endpoint)
        .await
        .unwrap_or_else(|error| panic!("failed to connect to socket: {socket_path}: {error}"));
    let (reader, mut writer) = switchy_async::io::split(stream);
    let mut reader = TokioBufReader::new(reader);

    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"command","request_id":"wp-new","dsl":"new-session"}),
    )
    .await;
    let new_session = read_response_for_request_id(&mut reader, "wp-new").await;
    assert_eq!(new_session["action"], "new-session");

    send_json_line(
        &mut writer,
        &serde_json::json!({
            "op":"subscribe",
            "request_id":"wp-sub",
            "event_types":["watchpoint_hit"],
            "pane_indexes":[1]
        }),
    )
    .await;
    let subscribed = read_response_for_request_id(&mut reader, "wp-sub").await;
    assert_eq!(subscribed["action"], "subscribe");

    send_json_line(
        &mut writer,
        &serde_json::json!({
            "op":"set_watchpoint",
            "request_id":"wp-set",
            "id":"cursor-delta-burst-1",
            "kind":"event_burst",
            "event_type":"cursor_delta",
            "pane_index":1,
            "min_hits":1,
            "window_ms":500
        }),
    )
    .await;
    let set_resp = read_response_for_request_id(&mut reader, "wp-set").await;
    assert_eq!(set_resp["action"], "set_watchpoint");

    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"command","request_id":"wp-keys","dsl":"send-keys keys='echo watchpoint_cursor_marker\\r'"}),
    )
    .await;
    let key_resp = read_response_for_request_id(&mut reader, "wp-keys").await;
    assert_eq!(key_resp["status"], "ok");

    let hit = read_until_json(&mut reader, 120, "cursor_delta watchpoint hit", |msg| {
        msg["type"] == "event"
            && msg["event_type"] == "watchpoint_hit"
            && msg["watchpoint_hit"]["id"] == "cursor-delta-burst-1"
    })
    .await;
    assert_eq!(hit["watchpoint_hit"]["kind"], "event_burst");
    assert_eq!(hit["watchpoint_hit"]["watch_event_type"], "cursor_delta");

    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"clear_watchpoint","request_id":"wp-clear","id":"cursor-delta-burst-1"}),
    )
    .await;
    let clear_resp = read_response_for_request_id(&mut reader, "wp-clear").await;
    assert_eq!(clear_resp["action"], "clear_watchpoint");

    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"quit","request_id":"wp-quit"}),
    )
    .await;
    let quit = read_response_for_request_id(&mut reader, "wp-quit").await;
    assert_eq!(quit["action"], "quit", "expected quit response");

    let _ = child.wait();
}

#[switchy_async::test]
#[serial]
async fn interactive_mode_watchpoint_event_burst_screen_delta_hit_and_blocks_recursive() {
    use std::process::Stdio;
    use switchy_async::io::BufReader as TokioBufReader;

    let sandbox = BmuxCommandSandbox::new("interactive-mode-watchpoint-screen");
    let mut child = sandbox
        .command()
        .args([
            "playbook",
            "interactive",
            "--viewport",
            "80x24",
            "--shell",
            "sh",
            "--timeout",
            "120",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn bmux playbook interactive");

    let _guard = ProcessGuard::new(&child);

    let stdout = child.stdout.take().expect("stdout should be piped");
    let mut stdout_reader = std::io::BufReader::new(stdout);
    let mut ready_line = String::new();
    std::io::BufRead::read_line(&mut stdout_reader, &mut ready_line)
        .expect("failed to read ready message");
    let ready: serde_json::Value = serde_json::from_str(ready_line.trim())
        .unwrap_or_else(|e| panic!("failed to parse ready message: {e}\nline: {ready_line}"));
    let socket_path = ready["socket"]
        .as_str()
        .expect("ready message should have socket path");

    let endpoint = endpoint_from_socket_path(socket_path);
    // The listener is bound before the ready line is printed.
    let stream = bmux_ipc::transport::LocalIpcStream::connect(&endpoint)
        .await
        .unwrap_or_else(|error| panic!("failed to connect to socket: {socket_path}: {error}"));
    let (reader, mut writer) = switchy_async::io::split(stream);
    let mut reader = TokioBufReader::new(reader);

    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"command","request_id":"burst-new","dsl":"new-session"}),
    )
    .await;
    let new_session = read_response_for_request_id(&mut reader, "burst-new").await;
    assert_eq!(new_session["action"], "new-session");

    send_json_line(
        &mut writer,
        &serde_json::json!({
            "op":"subscribe",
            "request_id":"burst-sub",
            "event_types":["watchpoint_hit"],
            "pane_indexes":[1]
        }),
    )
    .await;
    let subscribed = read_response_for_request_id(&mut reader, "burst-sub").await;
    assert_eq!(subscribed["action"], "subscribe");

    send_json_line(
        &mut writer,
        &serde_json::json!({
            "op":"set_watchpoint",
            "request_id":"burst-set-invalid",
            "id":"blocked-watchpoint-hit",
            "kind":"event_burst",
            "event_type":"watchpoint_hit",
            "min_hits":2,
            "window_ms":1000
        }),
    )
    .await;
    let invalid_watchpoint = read_response_for_request_id(&mut reader, "burst-set-invalid").await;
    assert_eq!(invalid_watchpoint["status"], "error");

    send_json_line(
        &mut writer,
        &serde_json::json!({
            "op":"set_watchpoint",
            "request_id":"burst-set",
            "id":"screen-delta-burst-1",
            "kind":"event_burst",
            "event_type":"screen_delta",
            "pane_index":1,
            "min_hits":1,
            "window_ms":5000
        }),
    )
    .await;
    let set_resp = read_response_for_request_id(&mut reader, "burst-set").await;
    assert_eq!(set_resp["action"], "set_watchpoint");

    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"command","request_id":"burst-keys-1","dsl":"send-keys keys='echo burst_one\\r'"}),
    )
    .await;
    let keys_1 = read_response_for_request_id(&mut reader, "burst-keys-1").await;
    assert_eq!(keys_1["status"], "ok");

    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"command","request_id":"burst-keys-2","dsl":"send-keys keys='echo burst_two\\r'"}),
    )
    .await;
    let keys_2 = read_response_for_request_id(&mut reader, "burst-keys-2").await;
    assert_eq!(keys_2["status"], "ok");

    let hit = read_until_json(&mut reader, 120, "screen_delta watchpoint hit", |msg| {
        msg["type"] == "event"
            && msg["event_type"] == "watchpoint_hit"
            && msg["watchpoint_hit"]["id"] == "screen-delta-burst-1"
    })
    .await;
    assert_eq!(hit["watchpoint_hit"]["kind"], "event_burst");
    assert_eq!(hit["watchpoint_hit"]["watch_event_type"], "screen_delta");
    assert!(
        hit["watchpoint_hit"]["observed_hits"].as_u64().unwrap_or(0) >= 1,
        "expected observed hits >= 1"
    );

    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"quit","request_id":"burst-quit"}),
    )
    .await;
    let quit = read_response_for_request_id(&mut reader, "burst-quit").await;
    assert_eq!(quit["action"], "quit", "expected quit response");

    let _ = child.wait();
}

// ---------------------------------------------------------------------------
// A: Concurrent playbook runs
// ---------------------------------------------------------------------------

#[switchy_async::test]
async fn concurrent_playbook_runs() {
    let dsl = "\
@viewport cols=80 rows=24
@shell sh
new-session
send-keys keys='echo concurrent_test\\r'
wait-for pattern='concurrent_test' timeout=60000
assert-screen contains='concurrent_test'
";

    let run1 = async {
        let (mut pb, _) = bmux_cli::playbook::parse_dsl::parse_dsl(dsl).unwrap();
        pb.config.binary = Some(support::bmux_binary());
        bmux_cli::playbook::run(pb, false).await.unwrap()
    };
    let run2 = async {
        let (mut pb, _) = bmux_cli::playbook::parse_dsl::parse_dsl(dsl).unwrap();
        pb.config.binary = Some(support::bmux_binary());
        bmux_cli::playbook::run(pb, false).await.unwrap()
    };

    let (r1, r2) = switchy_async::join!(run1, run2);
    assert!(r1.pass, "concurrent run 1 should pass: {:?}", r1.error);
    assert!(r2.pass, "concurrent run 2 should pass: {:?}", r2.error);
}

// ---------------------------------------------------------------------------
// B: Shell exit mid-playbook
// ---------------------------------------------------------------------------

#[switchy_async::test]
#[serial]
async fn playbook_shell_exit_mid_playbook() {
    use bmux_pane_runtime_plugin_api::pane_runtime_events::{EVENT_KIND, PaneEvent};
    use switchy_async::io::BufReader;

    fn pane_event(message: &serde_json::Value) -> Option<PaneEvent> {
        let event: bmux_client::ServerEvent =
            serde_json::from_value(message["server_event"]["payload"].clone()).ok()?;
        let bmux_client::ServerEvent::PluginBusEvent { kind, payload } = event else {
            return None;
        };
        (kind == EVENT_KIND.as_str())
            .then(|| serde_json::from_slice(&payload).ok())
            .flatten()
    }

    let sandbox = BmuxCommandSandbox::new("shell-exit-barrier");
    let mut child = sandbox
        .command()
        .args([
            "playbook",
            "interactive",
            "--viewport",
            "80x24",
            "--shell",
            "sh",
            "--timeout",
            "120",
        ])
        .env("BMUX_PLAYBOOK_ENV_MODE", "clean")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn interactive exit fixture");
    let _guard = ProcessGuard::new(&child);
    let mut stderr = child.stderr.take().expect("stderr pipe");
    let stderr_path = sandbox.root.path().join("interactive.stderr");
    let stderr_task = std::thread::spawn(move || {
        use std::io::Read;
        let mut file = std::fs::File::create(stderr_path).expect("diagnostic file");
        std::io::copy(&mut stderr.by_ref().take(16_384), &mut file)
            .expect("bounded stderr capture");
        std::io::copy(&mut stderr, &mut std::io::sink()).expect("drain remaining stderr");
    });
    let stdout = child.stdout.take().expect("stdout pipe");
    let mut ready_reader = std::io::BufReader::new(stdout);
    let mut ready_line = String::new();
    std::io::BufRead::read_line(&mut ready_reader, &mut ready_line).expect("ready line");
    let ready: serde_json::Value = serde_json::from_str(&ready_line).expect("ready JSON");
    let endpoint = endpoint_from_socket_path(ready["socket"].as_str().expect("socket"));
    let stream = bmux_ipc::transport::LocalIpcStream::connect(&endpoint)
        .await
        .expect("interactive socket");
    let (reader, mut writer) = switchy_async::io::split(stream);
    let mut reader = BufReader::new(reader);
    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"command","request_id":"exit-new","dsl":"new-session"}),
    )
    .await;
    let created = read_response_for_request_id(&mut reader, "exit-new").await;
    assert_eq!(created["status"], "ok", "{created:#}");
    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"status","request_id":"exit-status"}),
    )
    .await;
    let status = read_response_for_request_id(&mut reader, "exit-status").await;
    let session_id: switchy_uuid::Uuid = status["session_id"]
        .as_str()
        .expect("session identity")
        .parse()
        .unwrap();
    assert_eq!(status["pane_count"], 1);
    send_json_line(&mut writer, &serde_json::json!({"op":"subscribe","request_id":"exit-subscribe","event_types":["server_event"]})).await;
    let mut evidence = std::fs::File::create(sandbox.root.path().join("barrier-events.jsonl"))
        .expect("event diagnostic file");
    let mut remaining_evidence = 64 * 1024;
    let mut capture = |message: &serde_json::Value| {
        use std::io::Write;
        let mut bytes = serde_json::to_vec(message).expect("event diagnostic JSON");
        bytes.push(b'\n');
        let length = bytes.len().min(remaining_evidence);
        evidence
            .write_all(&bytes[..length])
            .expect("bounded event diagnostics");
        remaining_evidence -= length;
    };
    let subscribed = read_response_for_request_id(&mut reader, "exit-subscribe").await;
    capture(&subscribed);
    assert_eq!(subscribed["status"], "ok", "{subscribed:#}");
    // Identify this sole pane from a typed event while it is still alive.
    send_json_line(&mut writer, &serde_json::json!({"op":"command","request_id":"exit-probe","dsl":"send-keys keys='printf EXIT_BARRIER_READY\\r'"})).await;
    let observed = switchy_async::time::timeout(support::HANG_GUARD,
        read_until_json(&mut reader, 128, "typed pane identity", |msg| {
            capture(msg);
            matches!(pane_event(msg), Some(PaneEvent::OutputAvailable { session_id: sid, .. }) if sid == session_id)
        })).await.expect("pane identity deadline");
    let Some(PaneEvent::OutputAvailable { pane_id, .. }) = pane_event(&observed) else {
        panic!("expected typed pane identity: {observed:#}");
    };
    let exit_dsl = "send-keys keys='exit\\r'";
    let (parsed, _) = bmux_cli::playbook::parse_dsl::parse_dsl(exit_dsl).unwrap();
    assert!(matches!(&parsed.steps[0].action,
        bmux_cli::playbook::types::Action::SendKeys { keys, .. } if keys == b"exit\r"));
    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"command","request_id":"exit-send","dsl":exit_dsl}),
    )
    .await;
    // Do not discard an exit event that arrives before the command response.
    let exited = switchy_async::time::timeout(
        support::HANG_GUARD,
        read_until_json(&mut reader, 128, "authoritative pane exit", |msg| {
            capture(msg);
            matches!(pane_event(msg), Some(PaneEvent::Exited { session_id: sid, pane_id: pid, .. })
                if sid == session_id && pid == pane_id)
        }),
    )
    .await;
    if exited.is_err() {
        send_json_line(&mut writer, &serde_json::json!({"op":"hydrate","request_id":"exit-diagnostic","kind":"screen_full"})).await;
        if let Ok(screen) = switchy_async::time::timeout(
            support::HANG_GUARD,
            read_response_for_request_id(&mut reader, "exit-diagnostic"),
        )
        .await
        {
            capture(&screen);
        }
    }
    let exited = exited.expect("matching pane exit deadline");
    assert_eq!(exited["server_event"]["name"], "pane_exited");
    send_json_line(&mut writer, &serde_json::json!({"op":"command","request_id":"after-exit","dsl":"send-keys keys='echo after_exit\\r'"})).await;
    let rejected = switchy_async::time::timeout(
        support::HANG_GUARD,
        read_response_for_request_id(&mut reader, "after-exit"),
    )
    .await
    .expect("post-exit rejection deadline");
    capture(&rejected);
    assert_eq!(
        rejected["status"], "fail",
        "input admitted after authoritative exit: {rejected:#}"
    );
    assert!(
        !rejected["error"].as_str().unwrap_or("").is_empty(),
        "missing rejection detail: {rejected:#}"
    );
    send_json_line(
        &mut writer,
        &serde_json::json!({"op":"quit","request_id":"exit-quit"}),
    )
    .await;
    let _ = read_response_for_request_id(&mut reader, "exit-quit").await;
    assert!(child.wait().expect("interactive child exit").success());
    stderr_task.join().expect("stderr capture thread");
}

// ---------------------------------------------------------------------------
// C: Validate --json integration tests
// ---------------------------------------------------------------------------

#[test]
fn playbook_validate_valid_json() {
    let fixture = fixtures_dir().join("echo_hello.dsl");

    let sandbox = BmuxCommandSandbox::new("validate-valid-json");
    let output = sandbox
        .command()
        .args(["playbook", "validate", "--json", fixture.to_str().unwrap()])
        .output()
        .expect("failed to run bmux playbook validate");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("JSON parse failed: {e}\nstdout: {stdout}"));

    assert_eq!(json["valid"], true, "echo_hello should be valid: {json:#}");
    let errors = json["errors"].as_array().expect("should have errors array");
    assert!(errors.is_empty(), "should have no errors: {json:#}");
    assert!(output.status.success(), "exit code should be 0");
}

#[test]
fn playbook_validate_invalid_json() {
    let fixture = fixtures_dir().join("invalid_no_session.dsl");

    let sandbox = BmuxCommandSandbox::new("validate-invalid-json");
    let output = sandbox
        .command()
        .args(["playbook", "validate", "--json", fixture.to_str().unwrap()])
        .output()
        .expect("failed to run bmux playbook validate");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("JSON parse failed: {e}\nstdout: {stdout}"));

    assert_eq!(
        json["valid"], false,
        "invalid playbook should not be valid: {json:#}"
    );
    let errors = json["errors"].as_array().expect("should have errors array");
    assert!(
        !errors.is_empty(),
        "should have validation errors: {json:#}"
    );
    assert!(
        !output.status.success(),
        "exit code should be non-zero for invalid playbook"
    );
}

// ---------------------------------------------------------------------------
// Playbook diff tests
// ---------------------------------------------------------------------------

/// Helper: run a playbook fixture and return the raw JSON string.
fn run_playbook_fixture_raw(name: &str) -> String {
    let fixture = fixtures_dir().join(name);
    let sandbox = BmuxCommandSandbox::new("run-playbook-fixture-raw");
    let output = sandbox
        .command()
        .args(["playbook", "run", "--json", fixture.to_str().unwrap()])
        .env("BMUX_PLAYBOOK_ENV_MODE", "inherit")
        .output()
        .expect("failed to run bmux playbook");
    String::from_utf8_lossy(&output.stdout).to_string()
}

#[test]
fn playbook_diff_detects_changes() {
    // Run two different playbooks to get two result JSONs.
    let left_json = run_playbook_fixture_raw("echo_hello.dsl");
    let right_json = run_playbook_fixture_raw("failing_assert.dsl");
    let left: serde_json::Value =
        serde_json::from_str(&left_json).expect("successful diff input must contain playbook JSON");
    let right: serde_json::Value = serde_json::from_str(&right_json)
        .expect("intentional assertion failure must contain playbook JSON");
    assert_eq!(
        left["pass"], true,
        "diff success input failed before comparison: {left:#}"
    );
    assert_eq!(
        right["pass"], false,
        "diff failure input unexpectedly passed: {right:#}"
    );
    let steps = right["steps"]
        .as_array()
        .expect("failure input must contain steps");
    assert_eq!(
        steps
            .iter()
            .map(|step| step["action"].as_str().unwrap_or(""))
            .collect::<Vec<_>>(),
        vec!["new-session", "send-keys", "wait-for", "assert-screen"],
        "failure input did not execute the intended fixture: {right:#}"
    );
    let (assertion, setup) = steps
        .split_last()
        .expect("failure input must execute steps");
    assert!(
        setup.iter().all(|step| step["status"] == "pass"),
        "failure input setup must succeed before the intentional assertion: {right:#}"
    );
    assert_eq!(
        assertion["action"], "assert-screen",
        "wrong failure site: {right:#}"
    );
    assert_eq!(
        assertion["status"], "fail",
        "intentional assertion did not fail: {right:#}"
    );

    // Write to temp files.
    let dir = bmux_test_tmp::root().join(format!("bmux-diff-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let left_path = dir.join("left.json");
    let right_path = dir.join("right.json");
    std::fs::write(&left_path, &left_json).unwrap();
    std::fs::write(&right_path, &right_json).unwrap();

    // Run diff.
    let sandbox = BmuxCommandSandbox::new("diff-detects-changes");
    let output = sandbox
        .command()
        .args([
            "playbook",
            "diff",
            "--json",
            left_path.to_str().unwrap(),
            right_path.to_str().unwrap(),
        ])
        .output()
        .expect("failed to run bmux playbook diff");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("JSON parse failed: {e}\nstdout: {stdout}"));

    // Verify outcome changed (echo_hello passes, failing_assert fails).
    assert_eq!(
        json["summary"]["outcome_changed"], true,
        "outcome should have changed: {json:#}"
    );
    assert_eq!(json["summary"]["left_pass"], true);
    assert_eq!(json["summary"]["right_pass"], false);

    // Verify at least one step changed.
    assert!(
        json["summary"]["steps_changed"].as_u64().unwrap_or(0) > 0,
        "should have at least one changed step: {json:#}"
    );

    // Verify step_diffs is populated.
    let step_diffs = json["step_diffs"]
        .as_array()
        .expect("should have step_diffs");
    assert!(!step_diffs.is_empty(), "step_diffs should not be empty");

    // Clean up.
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn playbook_diff_identical() {
    let result_json = run_playbook_fixture_raw("echo_hello.dsl");

    let dir = bmux_test_tmp::root().join(format!("bmux-diff-identical-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("result.json");
    std::fs::write(&path, &result_json).unwrap();

    let sandbox = BmuxCommandSandbox::new("diff-identical");
    let output = sandbox
        .command()
        .args([
            "playbook",
            "diff",
            "--json",
            path.to_str().unwrap(),
            path.to_str().unwrap(),
        ])
        .output()
        .expect("failed to run bmux playbook diff");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("JSON parse failed: {e}\nstdout: {stdout}"));

    // Identical results should have no changes.
    assert_eq!(
        json["summary"]["outcome_changed"], false,
        "outcome should not change for identical results: {json:#}"
    );
    assert_eq!(
        json["summary"]["steps_changed"].as_u64().unwrap_or(99),
        0,
        "no steps should change for identical results: {json:#}"
    );

    // Exit code should be 0 (no changes).
    assert!(
        output.status.success(),
        "exit code should be 0 for identical results"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// A2: --var CLI flag test
// ---------------------------------------------------------------------------

#[test]
fn playbook_var_cli_override() {
    let fixture = fixtures_dir().join("var_override.dsl");
    let sandbox = BmuxCommandSandbox::new("var-cli-override");
    let output = sandbox
        .command()
        .args([
            "playbook",
            "run",
            "--json",
            "--var",
            "MARKER=cli_override",
            fixture.to_str().unwrap(),
        ])
        .env("BMUX_PLAYBOOK_ENV_MODE", "inherit")
        .output()
        .expect("failed to run bmux playbook");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!("JSON parse failed: {e}\nstdout: {stdout}\nstderr: {stderr}")
    });

    let pass = json["pass"].as_bool().unwrap_or(false);
    assert!(pass, "--var should override @var: {json:#}");
}

// ---------------------------------------------------------------------------
// A4: continue-on-error test
// ---------------------------------------------------------------------------

#[test]
fn playbook_continue_on_error() {
    let (json, pass) = run_playbook_fixture("continue_on_error.dsl");
    assert!(
        !pass,
        "playbook with failed !continue step should fail: {json:#}"
    );

    let steps = json["steps"].as_array().expect("steps should be array");
    let assert_steps: Vec<_> = steps
        .iter()
        .filter(|s| s["action"] == "assert-screen")
        .collect();

    assert_eq!(
        assert_steps.len(),
        2,
        "both asserts should execute: {json:#}"
    );
    assert_eq!(
        assert_steps[0]["status"], "fail",
        "first assert should fail"
    );
    assert_eq!(
        assert_steps[1]["status"], "pass",
        "second assert should pass"
    );
}

// ---------------------------------------------------------------------------
// C: Sandbox cleanup command test
// ---------------------------------------------------------------------------

#[test]
fn playbook_cleanup_dry_run() {
    let sandbox = BmuxCommandSandbox::new("cleanup-dry-run");
    let output = sandbox
        .command()
        .args(["playbook", "cleanup", "--json", "--dry-run"])
        .output()
        .expect("failed to run bmux playbook cleanup");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!("JSON parse failed: {e}\nstdout: {stdout}\nstderr: {stderr}")
    });

    assert!(
        json.get("scanned").is_some(),
        "should have scanned: {json:#}"
    );
    assert!(
        json.get("orphaned").is_some(),
        "should have orphaned: {json:#}"
    );
    assert!(output.status.success(), "cleanup should succeed");
}
