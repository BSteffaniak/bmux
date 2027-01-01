//! What a real server has saved when it goes away without `bmux server stop`:
//! after a crash, every change that the debounce window has passed for; after a
//! signal, everything.
#![cfg(all(
    unix,
    feature = "bundled-plugin-pane-runtime",
    feature = "bundled-plugin-snapshot",
    feature = "bundled-plugin-windows"
))]

#[cfg(target_os = "macos")]
#[path = "support/managed_image.rs"]
mod managed_image;
#[allow(dead_code)] // Shared process/path fixture supports other integration targets too.
mod support;

use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use bmux_client::BmuxClient;
use bmux_pane_runtime_plugin_api::attach_runtime_commands::{
    SessionSelector, client as attach_commands,
};
use bmux_pane_runtime_plugin_api::{
    pane_runtime_commands::client as panes, pane_runtime_state::client as pane_state,
};
use bmux_snapshot_plugin_api::SNAPSHOT_FILE_NAME;
use bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope;
use bmux_tabs_plugin_api::tabs_status;
use serde_json::Value;
use switchy_uuid::Uuid;

const CONTEXTS: &str = "bmux.contexts/context-state";
const PANES: &str = "bmux.pane_runtime/pane-runtime";

/// A server whose panes run a shell that writes nothing and starts nothing, so
/// only what a test does changes the state. `settings` are the snapshot
/// plugin's.
fn server(label: &str, settings: &str) -> support::ServerEnv {
    server_with_script(
        label,
        settings,
        "stty -echo\nwhile IFS= read -r line; do [ \"$line\" = quit ] && exit 0; done\n",
    )
}

/// A server whose panes run `script` as their shell, which reports nothing of
/// what it does.
fn server_with_script(label: &str, settings: &str, script: &str) -> support::ServerEnv {
    let env = support::ServerEnv::new(label);
    let shell = env.root().join("scripted-shell");
    std::fs::write(&shell, format!("#!/bin/sh\n{script}")).expect("write the shell");
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700))
        .expect("make the shell executable");
    configure(&env, &shell, false, settings);
    env
}

/// A server whose panes run Bash, which reports its commands and directory.
fn server_with_bash(label: &str, settings: &str) -> support::ServerEnv {
    let mut env = support::ServerEnv::new(label);
    env.isolate_shell_config();
    let bash = support::shell_path("bash");
    configure(&env, Path::new(&bash), true, settings);
    env
}

fn configure(env: &support::ServerEnv, shell: &Path, integration: bool, settings: &str) {
    env.write_config(&format!(
        "[general]\ndefault_shell = {:?}\n[behavior]\nrestore_last_layout = true\npane_shell_integration = {integration}\n[plugins.settings.\"bmux.snapshot\"]\n{settings}\n",
        shell.display().to_string(),
    ));
}

/// Attach `client` to `session`, so that it may type into its panes.
async fn attach(client: &mut BmuxClient, session: Uuid) {
    let selector = SessionSelector {
        id: Some(session),
        name: None,
    };
    let grant = attach_commands::attach_session(client, selector, true)
        .await
        .expect("attach request")
        .expect("attach the session");
    attach_commands::attach_open(client, session, grant.token)
        .await
        .expect("open request")
        .expect("open the attach stream");
}

async fn type_line(client: &mut BmuxClient, session: Uuid, pane: Uuid, line: &str) {
    panes::pane_direct_input(client, session, pane, format!("{line}\n").into_bytes())
        .await
        .expect("input request")
        .expect("type into the pane");
}

async fn connect(env: &support::ServerEnv) -> BmuxClient {
    let endpoint = bmux_ipc::IpcEndpoint::UnixSocket(env.runtime_dir.join("server.sock"));
    BmuxClient::connect(&endpoint, support::HANG_GUARD, "saved-state-test")
        .await
        .expect("connect to the isolated server")
}

/// Create a tab, and return the id of its session and its own.
async fn create_tab(client: &mut BmuxClient) -> (Uuid, Uuid) {
    let tab = bmux_tabs_plugin_api::tabs_commands::client::new_tab(client, Some("made".to_owned()))
        .await
        .expect("new tab request")
        .expect("make a tab")
        .id
        .expect("a new tab has an id");
    let sessions = bmux_sessions_plugin_api::sessions_state::client::list_sessions(client)
        .await
        .expect("list sessions");
    let [session] = sessions.as_slice() else {
        panic!("the tab's session is the only one: {sessions:?}");
    };
    (session.id, Uuid::parse_str(&tab).expect("a tab id"))
}

async fn rename(client: &mut BmuxClient, tab: Uuid, name: &str) {
    bmux_tabs_plugin_api::tabs_commands::client::rename_tab_by_id(client, tab, name.to_owned())
        .await
        .expect("rename request")
        .expect("rename the tab");
}

async fn context_names(client: &mut BmuxClient) -> Vec<String> {
    bmux_contexts_plugin_api::contexts_state::client::list_contexts(client)
        .await
        .expect("list contexts")
        .into_iter()
        .filter_map(|context| context.name)
        .collect()
}

async fn pane_ids(client: &mut BmuxClient, session: Uuid) -> Vec<Uuid> {
    pane_state::list_panes(client, Some(session))
        .await
        .expect("list request")
        .expect("list panes")
        .panes
        .into_iter()
        .map(|pane| pane.id)
        .collect()
}

fn snapshot_file(env: &support::ServerEnv) -> std::path::PathBuf {
    env.data_dir.join("runtime").join(SNAPSHOT_FILE_NAME)
}

/// The saved file as it is now, for [`put_back`].
fn kept_file(env: &support::ServerEnv) -> Vec<u8> {
    std::fs::read(snapshot_file(env)).expect("a saved file")
}

/// Put back a file that has what was closed since: what is closed leaves the server's file in
/// a moment, however long other changes wait.
async fn put_back(env: &support::ServerEnv, kept: &[u8]) {
    let deadline = Instant::now() + support::HANG_GUARD;
    loop {
        support::assert_success(&env.run(&["server", "save"]), "save what was closed");
        std::fs::write(snapshot_file(env), kept).expect("put the file back");
        // Longer than the server waits with something closed that it is told of late.
        switchy_async::time::sleep(Duration::from_secs(1)).await;
        if kept_file(env) == kept {
            return;
        }
        assert!(Instant::now() < deadline, "the server keeps saving");
    }
}

/// The section `id` of the saved file, if there is a whole one.
fn saved(env: &support::ServerEnv, id: &str) -> Option<Value> {
    let envelope: CombinedSnapshotEnvelope =
        serde_json::from_slice(&std::fs::read(snapshot_file(env)).ok()?).ok()?;
    let section = envelope.sections.iter().find(|section| section.id == id)?;
    serde_json::from_slice(&section.bytes).ok()
}

/// Wait until the server has by itself saved a section `id` that `holds`.
async fn wait_saved(
    env: &support::ServerEnv,
    what: &str,
    id: &str,
    holds: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + support::HANG_GUARD;
    loop {
        let section = saved(env, id);
        if let Some(section) = section.as_ref().filter(|section| holds(section)) {
            return section.clone();
        }
        assert!(
            Instant::now() < deadline,
            "{what} was never saved; last saved: {section:#?}\n{}",
            env.server_output_and_logs()
        );
        switchy_async::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The only session's first pane.
fn first_pane(section: &Value) -> &Value {
    &section["sessions"][0]["panes"][0]
}

/// The saved layout of the only session.
fn layout(section: &Value) -> &Value {
    &section["sessions"][0]["layout_root"]
}

fn saved_panes(section: &Value) -> usize {
    section["sessions"][0]["panes"]
        .as_array()
        .map_or(0, Vec::len)
}

/// Each change alone gets saved, and a server killed after the last finds all
/// of them.
#[switchy_async::test]
async fn a_killed_server_finds_each_change_the_debounce_saved() {
    let mut env = server("saved-crash", "debounce-ms = 200");
    env.start();
    let mut client = connect(&env).await;
    let (session, tab) = create_tab(&mut client).await;
    let first = pane_ids(&mut client, session).await[0];
    wait_saved(&env, "the session", PANES, |section| {
        saved_panes(section) == 1
    })
    .await;

    rename(&mut client, tab, "renamed").await;
    wait_saved(&env, "the rename", CONTEXTS, |section| {
        section.to_string().contains("\"renamed\"")
    })
    .await;

    let mut split = Vec::new();
    for _ in 0..2 {
        let pane = panes::split_pane(&mut client, session, Some(first), "vertical".to_owned(), 50)
            .await
            .expect("split request")
            .expect("split the pane")
            .pane_id;
        split.push(pane);
    }
    let before = wait_saved(&env, "the splits", PANES, |section| {
        saved_panes(section) == 3
    })
    .await;

    panes::resize_pane(&mut client, session, Some(first), "right".to_owned(), 5)
        .await
        .expect("resize request")
        .expect("resize the pane");
    wait_saved(&env, "the resize", PANES, |section| {
        layout(section) != layout(&before)
    })
    .await;

    panes::close_pane(&mut client, session, Some(split[0]))
        .await
        .expect("close request")
        .expect("close the pane");
    let last = wait_saved(&env, "the close", PANES, |section| {
        saved_panes(section) == 2
    })
    .await;

    drop(client);
    env.kill();
    env.start();

    let mut client = connect(&env).await;
    assert_eq!(context_names(&mut client).await, ["renamed"]);
    let mut kept = pane_ids(&mut client, session).await;
    kept.sort();
    let mut expected = vec![first, split[1]];
    expected.sort();
    assert_eq!(kept, expected, "the split and the close are restored");
    support::assert_success(&env.run(&["server", "save"]), "save the restored state");
    let restored = saved(&env, PANES).expect("the restored state is saved");
    assert_eq!(
        layout(&restored),
        layout(&last),
        "the resized layout is restored"
    );
    drop(client);
    env.finish();
}

/// A signal right after a rename: the debounce, a minute here, has saved
/// nothing, so only the shutdown's final save can hold it.
async fn signals_save(label: &str, before: &[i32], last: i32) {
    let mut env = server(label, "debounce-ms = 60000");
    // These tests may run as a script's background job, which ignores `SIGINT`
    // and hands that on; the server would rightly go on ignoring it (see
    // `an_ignored_sigint_does_not_stop_the_server`).
    env.start_with(|command| on_sigint(command, libc::SIG_DFL));
    let mut client = connect(&env).await;
    let (_, tab) = create_tab(&mut client).await;
    rename(&mut client, tab, "renamed").await;
    for &kind in before {
        signal(env.server_pid().expect("a started server"), kind);
    }
    let status = env.end_with(last);
    assert!(
        status.success(),
        "the server stops as when asked to, not by the signal: {status}\n{}",
        env.server_output_and_logs()
    );
    drop(client);

    env.start();
    let mut client = connect(&env).await;
    assert_eq!(context_names(&mut client).await, ["renamed"]);
    drop(client);
    env.finish();
}

#[switchy_async::test]
async fn sigterm_right_after_a_rename_saves_it() {
    signals_save("saved-sigterm", &[], libc::SIGTERM).await;
}

#[switchy_async::test]
async fn sigint_right_after_a_rename_saves_it() {
    signals_save("saved-sigint", &[], libc::SIGINT).await;
}

/// What a login session's end sends: the hangup does not end the server while
/// it saves.
#[switchy_async::test]
async fn sigterm_followed_by_sighup_saves_a_rename() {
    signals_save("saved-sighup", &[libc::SIGTERM], libc::SIGHUP).await;
}

/// A server that a script started in the background was told to ignore
/// `SIGINT`: it is not what stops it.
#[switchy_async::test]
async fn an_ignored_sigint_does_not_stop_the_server() {
    let mut env = server("saved-no-sigint", "debounce-ms = 60000");
    env.start_with(|command| on_sigint(command, libc::SIG_IGN));
    signal(env.server_pid().expect("a started server"), libc::SIGINT);
    // Were this the second signal, it would end the server at once.
    let status = env.end_with(libc::SIGTERM);
    assert!(
        status.success(),
        "SIGINT was heard: {status}\n{}",
        env.server_output_and_logs()
    );
    env.start();
    env.finish();
}

/// What `command` starts with for `SIGINT`: `libc::SIG_DFL` or `libc::SIG_IGN`.
fn on_sigint(command: &mut std::process::Command, disposition: libc::sighandler_t) {
    // SAFETY: `signal` is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            libc::signal(libc::SIGINT, disposition);
            Ok(())
        });
    }
}

fn signal(pid: u32, signal: i32) {
    let pid = i32::try_from(pid).expect("a process id");
    // SAFETY: a process this test started, which has not ended.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0, "signal {pid}");
}

/// A logout signals the server and what its panes run together. The program
/// ends and its shell prompts before the server saves for the last time; it is
/// restored all the same.
#[switchy_async::test]
async fn a_program_that_the_servers_signal_ended_too_is_restored() {
    let mut env = server_with_bash("saved-logout", "debounce-ms = 200");
    env.start();
    let mut client = connect(&env).await;
    let (session, _) = create_tab(&mut client).await;
    attach(&mut client, session).await;
    let pane = pane_ids(&mut client, session).await[0];
    wait_saved(&env, "the first prompt", PANES, |section| {
        first_pane(section)["last_known_cwd"].is_string()
    })
    .await;

    let started = env.root().join("started");
    let line = format!(
        "sh -c 'echo $$ > {0}.new && mv {0}.new {0} && exec sleep 4321'",
        started.display()
    );
    let program = || async {
        let deadline = Instant::now() + support::HANG_GUARD;
        loop {
            if let Ok(pid) = std::fs::read_to_string(&started) {
                std::fs::remove_file(&started).expect("take the program's note");
                return pid.trim().parse::<u32>().expect("a process id");
            }
            assert!(
                Instant::now() < deadline,
                "the program did not start\n{}",
                env.server_output_and_logs()
            );
            switchy_async::time::sleep(Duration::from_millis(20)).await;
        }
    };
    type_line(&mut client, session, pane, &line).await;
    let pid = program().await;
    let runs = |section: &Value| first_pane(section)["active_command"] == line.as_str();
    wait_saved(&env, "the command", PANES, runs).await;
    drop(client);

    signal(pid, libc::SIGTERM);
    let status = env.end_with(libc::SIGTERM);
    assert!(
        status.success(),
        "{status}\n{}",
        env.server_output_and_logs()
    );
    let last = saved(&env, PANES).expect("a final snapshot");
    assert!(runs(&last), "the final snapshot lost the command: {last:#}");

    env.start();
    let deadline = Instant::now() + support::HANG_GUARD;
    while !started.exists() {
        assert!(
            Instant::now() < deadline,
            "the program was not started again\n{}",
            env.server_output_and_logs()
        );
        switchy_async::time::sleep(Duration::from_millis(20)).await;
    }
    env.finish();
}

/// A shell that reports nothing is looked at: its directory, and the program
/// it runs.
#[switchy_async::test]
async fn what_a_silent_shell_does_is_saved() {
    let mut env = server_with_script(
        "saved-silent",
        "debounce-ms = 200",
        "while IFS= read -r line; do eval \"$line\"; echo done; done\n",
    );
    let directory = env.root().join("visited");
    std::fs::create_dir(&directory).expect("make a directory");
    let directory = directory.canonicalize().expect("its real path");
    env.start();
    let mut client = connect(&env).await;
    let (session, _) = create_tab(&mut client).await;
    attach(&mut client, session).await;
    let pane = pane_ids(&mut client, session).await[0];
    wait_saved(&env, "the session", PANES, |section| {
        saved_panes(section) == 1
    })
    .await;

    type_line(
        &mut client,
        session,
        pane,
        &format!("cd '{}'", directory.display()),
    )
    .await;
    wait_saved(&env, "the directory", PANES, |section| {
        first_pane(section)["last_known_cwd"] == directory.display().to_string().as_str()
    })
    .await;
    type_line(&mut client, session, pane, "sleep 4321").await;
    wait_saved(&env, "the program", PANES, |section| {
        first_pane(section)["active_command"] == "sleep 4321"
    })
    .await;
    drop(client);
    env.finish();
}

/// A server whose panes run a shell that starts a program only when something
/// is written to the pipe returned, and shows nothing of it.
fn server_that_starts_unnoticed(
    label: &str,
    settings: &str,
) -> (support::ServerEnv, std::path::PathBuf) {
    let env = support::ServerEnv::new(label);
    let go = env.root().join("go");
    let made = std::process::Command::new("mkfifo")
        .arg(&go)
        .status()
        .expect("run mkfifo");
    assert!(made.success(), "make a pipe");
    let shell = env.root().join("scripted-shell");
    let script = format!(
        "#!/bin/sh\nstty -echo\nread -r go < '{}'\n: > '{}'\nsleep 4321\n",
        go.display(),
        env.root().join("started").display()
    );
    std::fs::write(&shell, script).expect("write the shell");
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700))
        .expect("make the shell executable");
    configure(&env, &shell, false, settings);
    (env, go)
}

/// Have the shell of [`server_that_starts_unnoticed`] start its program, long
/// after its pane last did anything.
async fn start_unnoticed(env: &support::ServerEnv, client: &mut BmuxClient, go: &Path) {
    create_tab(client).await;
    wait_saved(env, "the session", PANES, |section| {
        saved_panes(section) == 1
    })
    .await;
    // Longer than a pane counts as active after its last output.
    switchy_async::time::sleep(Duration::from_secs(4)).await;
    let go = go.to_owned();
    switchy_async::task::spawn_blocking(move || std::fs::write(go, "go\n"))
        .await
        .expect("the writer ends")
        .expect("tell the shell to go on");
    let started = env.root().join("started");
    let deadline = Instant::now() + support::HANG_GUARD;
    while !started.exists() {
        assert!(Instant::now() < deadline, "the program did not start");
        switchy_async::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A program nothing told of is in the last save, which looks for itself.
#[switchy_async::test]
async fn a_program_started_unnoticed_is_in_the_final_save() {
    let (mut env, go) = server_that_starts_unnoticed("saved-unseen-end", "debounce-ms = 200");
    env.start();
    let mut client = connect(&env).await;
    start_unnoticed(&env, &mut client, &go).await;
    // The shell notes the start just before it.
    switchy_async::time::sleep(Duration::from_millis(500)).await;
    drop(client);
    let status = env.end_with(libc::SIGTERM);
    assert!(
        status.success(),
        "{status}\n{}",
        env.server_output_and_logs()
    );
    let last = saved(&env, PANES).expect("a final snapshot");
    assert_eq!(
        first_pane(&last)["active_command"],
        "sleep 4321",
        "{last:#}"
    );
    env.start();
    env.finish();
}

/// Without an end that saves, it is found and saved while the server runs.
#[switchy_async::test]
async fn a_program_started_unnoticed_is_saved_before_a_crash() {
    let (mut env, go) = server_that_starts_unnoticed("saved-unseen", "debounce-ms = 200");
    env.start();
    let mut client = connect(&env).await;
    start_unnoticed(&env, &mut client, &go).await;
    wait_saved(&env, "the unnoticed program", PANES, |section| {
        first_pane(section)["active_command"] == "sleep 4321"
    })
    .await;
    drop(client);
    env.finish();
}

/// What a command starts one after the other, as a build does, is not saved,
/// so it causes no save.
#[switchy_async::test]
async fn a_command_that_keeps_starting_programs_is_saved_once() {
    /// Longer than the pane's foreground is looked at and a change settles.
    const QUIET: Duration = Duration::from_secs(3);
    const LINE: &str = "while :; do sleep 0.31; sleep 0.32; done";
    let mut env = server_with_bash("saved-build", "debounce-ms = 100");
    env.start();
    let mut client = connect(&env).await;
    let (session, _) = create_tab(&mut client).await;
    attach(&mut client, session).await;
    let pane = pane_ids(&mut client, session).await[0];
    wait_saved(&env, "the first prompt", PANES, |section| {
        first_pane(section)["last_known_cwd"].is_string()
    })
    .await;
    type_line(&mut client, session, pane, LINE).await;
    wait_saved(&env, "the command", PANES, |section| {
        first_pane(section)["active_command"] == LINE
    })
    .await;

    // Each save replaces the file.
    let file = || {
        let file = std::fs::metadata(snapshot_file(&env)).expect("a saved file");
        (file.ino(), file.mtime(), file.mtime_nsec())
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    let (mut last, mut since) = (file(), Instant::now());
    while since.elapsed() < QUIET {
        assert!(Instant::now() < deadline, "saves go on while it runs");
        switchy_async::time::sleep(Duration::from_millis(50)).await;
        let now = file();
        if now != last {
            (last, since) = (now, Instant::now());
        }
    }
    drop(client);
    env.finish();
}

/// Make a tab named `name`; its id and its session's.
async fn add_tab(client: &mut BmuxClient, name: &str) -> (Uuid, Uuid) {
    let tab = bmux_tabs_plugin_api::tabs_commands::client::new_tab(client, Some(name.to_owned()))
        .await
        .expect("new tab request")
        .expect("make a tab")
        .id
        .expect("a new tab has an id");
    let tab = Uuid::parse_str(&tab).expect("a tab id");
    let session =
        bmux_contexts_plugin_api::contexts_bindings_v1::client::list_session_bindings(client)
            .await
            .expect("list bindings")
            .into_iter()
            .find(|binding| binding.context_id == tab)
            .expect("the tab runs a session")
            .session_id;
    (tab, session)
}

/// The tabs that attached clients in focused terminals show.
async fn looked_at(client: &mut BmuxClient) -> Vec<Uuid> {
    bmux_clients_plugin_api::clients_presence_state_v1::client::list_presence(client)
        .await
        .expect("list presence")
        .into_iter()
        .filter(|client| client.terminal_focused)
        .filter_map(|client| client.selected_context_id)
        .collect()
}

/// A client that was attached when the server crashed is gone: it looks at no
/// tab, so a bell there is marked until someone does.
#[switchy_async::test]
async fn a_bell_is_marked_in_the_tab_a_client_showed_when_the_server_crashed() {
    // Every pane rings each time someone writes to the pipe.
    let mut env = server_with_script(
        "saved-ghost",
        "debounce-ms = 200",
        "mkfifo \"$HOME/ring\" 2>/dev/null\nwhile :; do read -r _ < \"$HOME/ring\"; printf '\\a'; done\n",
    );
    env.isolate_shell_config();
    env.start();
    let mut client = connect(&env).await;
    let (first, first_session) = add_tab(&mut client, "first").await;
    let (second, second_session) = add_tab(&mut client, "second").await;
    attach(&mut client, first_session).await;
    assert_eq!(looked_at(&mut client).await, [first]);
    support::assert_success(&env.run(&["server", "save"]), "save while attached");
    let contexts = saved(&env, CONTEXTS).expect("saved contexts");
    assert_eq!(contexts["selected_by_client"], serde_json::json!({}));
    env.kill();
    drop(client);

    env.start();
    let mut client = connect(&env).await;
    assert_eq!(looked_at(&mut client).await, Vec::<Uuid>::new());
    attach(&mut client, second_session).await;
    assert_eq!(looked_at(&mut client).await, [second]);
    client.subscribe_events().await.expect("subscribe");

    let ring = env.root().join("home/ring");
    let deadline = Instant::now() + support::HANG_GUARD;
    let mut last = None;
    while last != Some(tabs_status::TabState::NeedsInput) {
        assert!(
            Instant::now() < deadline,
            "the bell left no mark, the tab is {last:?}\n{}",
            env.server_output_and_logs()
        );
        // Without a pane that waits at the pipe, it does not open.
        if let Ok(mut pipe) = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&ring)
        {
            // The pane may have gone on already: it is rung again below.
            let _ = std::io::Write::write_all(&mut pipe, b"ring\n");
        }
        for event in client.poll_events(64).await.expect("poll events") {
            if let bmux_client::ServerEvent::PluginBusEvent { kind, payload } = event
                && kind == tabs_status::STATE_KIND.as_str()
            {
                let status: tabs_status::TabStatusSnapshot =
                    serde_json::from_slice(&payload).expect("a tab status");
                last = status
                    .tabs
                    .into_iter()
                    .find(|tab| tab.tab_id == first)
                    .map(|tab| tab.state);
            }
        }
        switchy_async::time::sleep(Duration::from_millis(100)).await;
    }
    drop(client);
    env.finish();
}

/// Clients that follow each other in a circle would move one another for
/// ever, so the last of them is refused; a chain follows its first client.
#[switchy_async::test]
async fn a_chain_of_followers_settles_and_a_circle_is_refused() {
    use bmux_clients_plugin_api::{
        clients_commands::client::set_following, clients_state::client::current_client,
    };
    use bmux_contexts_plugin_api::{
        contexts_activation_v1::client::activate, contexts_bindings_v1::client::selected_for_client,
    };
    let mut env = server("follow-circle", "debounce-ms = 200");
    env.start();
    let (mut clients, mut ids) = (Vec::new(), Vec::new());
    for _ in 0..3 {
        let mut client = connect(&env).await;
        let current = current_client(&mut client).await.expect("identity request");
        ids.push(current.expect("a connected client").id);
        clients.push(client);
    }
    let (first, _) = add_tab(&mut clients[0], "first").await;
    let (second, _) = add_tab(&mut clients[0], "second").await;
    for follower in [1, 2] {
        set_following(&mut clients[follower], Some(ids[follower - 1]), true)
            .await
            .expect("follow request")
            .expect("follow the one before");
    }
    for last in [1, 2] {
        let refused = set_following(&mut clients[0], Some(ids[last]), true)
            .await
            .expect("follow request")
            .expect_err("a circle is refused");
        assert!(
            format!("{refused:?}").contains("already follows"),
            "{refused:?}"
        );
    }

    for tab in [first, second, first, second] {
        activate(&mut clients[0], tab)
            .await
            .expect("activate request")
            .expect("activate the tab");
    }
    let deadline = Instant::now() + support::HANG_GUARD;
    let mut since = Instant::now();
    while since.elapsed() < Duration::from_millis(500) {
        let mut shown = Vec::new();
        for id in &ids {
            shown.push(
                selected_for_client(&mut clients[0], *id)
                    .await
                    .expect("selection request"),
            );
        }
        if shown != [Some(second); 3] {
            since = Instant::now();
        }
        assert!(Instant::now() < deadline, "never settled: {shown:?}");
        switchy_async::time::sleep(Duration::from_millis(10)).await;
    }
    drop(clients);
    env.finish();
}

/// Every session with the number of its clients.
async fn members(client: &mut BmuxClient) -> Vec<(Uuid, u32)> {
    let sessions = bmux_sessions_plugin_api::sessions_state::client::list_sessions(client)
        .await
        .expect("list sessions");
    let mut members: Vec<_> = sessions.iter().map(|s| (s.id, s.client_count)).collect();
    members.sort();
    members
}

/// A restore into a running server brings back what ended, and leaves alone
/// what runs: also a session the file does not have, and who is attached.
#[switchy_async::test]
async fn a_restore_leaves_running_sessions_and_attached_clients_as_they_are() {
    use bmux_clients_plugin_api::clients_state::client::current_client;
    use bmux_tabs_plugin_api::tabs_commands::client::kill_tab;
    use bmux_workspaces_plugin_api::{
        workspaces_commands::client::new_workspace, workspaces_state::client::current_workspace,
    };
    // Only what the test asks for is saved.
    let mut env = server("live-restore", "debounce-ms = 60000");
    env.start();
    let mut client = connect(&env).await;
    let (ended, ended_session) = add_tab(&mut client, "ended").await;
    new_workspace(&mut client, Some("work".to_owned()))
        .await
        .expect("workspace request")
        .expect("make a workspace");
    let (shown, session) = add_tab(&mut client, "shown").await;
    attach(&mut client, session).await;
    support::assert_success(&env.run(&["server", "save"]), "save while attached");
    let kept = kept_file(&env);

    kill_tab(&mut client, ended.to_string(), false)
        .await
        .expect("kill request")
        .expect("end a saved tab");
    let mut other = connect(&env).await;
    let (_, later) = add_tab(&mut other, "later").await;
    rename(&mut client, shown, "renamed").await;
    put_back(&env, &kept).await;
    let before = (
        current_client(&mut client).await.expect("identity"),
        current_workspace(&mut client).await.expect("workspace"),
        looked_at(&mut client).await,
        pane_ids(&mut client, session).await,
        pane_ids(&mut client, later).await,
    );
    let mut running = members(&mut client).await;
    assert!(running.contains(&(session, 1)), "{running:?}");
    assert!(running.iter().all(|(id, _)| *id != ended_session));
    assert_eq!(before.1.as_ref().expect("a workspace").name, "work");
    assert_eq!(before.2, [shown]);

    let restored = env.run(&["server", "restore", "--yes"]);
    support::assert_success(&restored, "restore into the running server");
    let told = String::from_utf8_lossy(&restored.stdout).into_owned();
    let (brought_back, left) = told.split_once("left as it was: ").expect("both lists");
    assert_eq!(brought_back.matches("session ").count(), 1, "{told}");
    assert!(!brought_back.contains("workspace"), "{told}");
    assert_eq!(left.matches("session ").count(), running.len(), "{told}");
    assert!(left.contains("workspace 'work'"), "{told}");
    let after = (
        current_client(&mut client).await.expect("identity"),
        current_workspace(&mut client).await.expect("workspace"),
        looked_at(&mut client).await,
        pane_ids(&mut client, session).await,
        pane_ids(&mut client, later).await,
    );
    assert_eq!(format!("{after:?}"), format!("{before:?}"));
    assert_eq!(pane_ids(&mut client, ended_session).await.len(), 1);
    running.push((ended_session, 0));
    running.sort();
    assert_eq!(members(&mut client).await, running);

    // The attached client still types, and saving goes on.
    type_line(&mut client, session, before.3[0], "still here").await;
    support::assert_success(&env.run(&["server", "save"]), "save after the restore");
    let contexts = saved(&env, CONTEXTS).expect("saved contexts").to_string();
    for name in ["ended", "renamed", "later"] {
        assert!(contexts.contains(name), "{name}: {contexts}");
    }
    drop((client, other));
    env.finish();
}

/// Workspaces and the places of tabs are added to, not replaced: where the
/// file and the running server disagree, the server is right.
#[switchy_async::test]
async fn a_restore_keeps_running_workspaces_and_the_places_of_tabs() {
    use bmux_tabs_plugin_api::{
        tabs_catalog_v1::client::list_tabs,
        tabs_commands::{TabMovePlacement, client as tabs},
    };
    use bmux_workspaces_plugin_api::{
        workspaces_commands::client as commands,
        workspaces_state::{
            WorkspaceSelector,
            client::{current_workspace, list_workspaces},
        },
    };
    async fn new_workspace(client: &mut BmuxClient, name: &str) -> Uuid {
        commands::new_workspace(client, Some(name.to_owned()))
            .await
            .expect("workspace request")
            .expect("make a workspace")
            .id
    }
    let select = |id| WorkspaceSelector {
        id: Some(id),
        name: None,
    };
    /// Each workspace with its tabs, all in the order they are listed.
    async fn arrangement(client: &mut BmuxClient) -> Vec<(String, Vec<String>)> {
        let tabs = list_tabs(client)
            .await
            .expect("tabs request")
            .expect("list the tabs");
        list_workspaces(client)
            .await
            .expect("workspaces request")
            .into_iter()
            .map(|workspace| {
                let tabs = tabs.iter().filter(|tab| tab.workspace_id == workspace.id);
                (workspace.name, tabs.map(|tab| tab.name.clone()).collect())
            })
            .collect()
    }

    let mut env = server("live-arrangement", "debounce-ms = 60000");
    env.start();
    let mut client = connect(&env).await;
    let (first, _) = add_tab(&mut client, "first").await;
    let (ended, _) = add_tab(&mut client, "ended").await;
    let (last, _) = add_tab(&mut client, "last").await;
    let named = new_workspace(&mut client, "named").await;
    let closed = new_workspace(&mut client, "closed").await;
    support::assert_success(&env.run(&["server", "save"]), "save");
    let kept = kept_file(&env);

    commands::rename_workspace(&mut client, select(named), "renamed".to_owned())
        .await
        .expect("rename request")
        .expect("rename a workspace");
    commands::kill_workspace(&mut client, select(closed))
        .await
        .expect("close request")
        .expect("close a workspace");
    tabs::move_tab(&mut client, last, first, TabMovePlacement::Before)
        .await
        .expect("move request")
        .expect("move a tab");
    tabs::kill_tab(&mut client, ended.to_string(), false)
        .await
        .expect("kill request")
        .expect("end a tab");
    // One made since, with the name of the one that was closed.
    let later = new_workspace(&mut client, "closed").await;
    add_tab(&mut client, "later").await;
    let mut expected = arrangement(&mut client).await;
    let places = |arrangement: &[(String, Vec<String>)]| {
        let tabs = &arrangement[0].1;
        ["last", "first"].map(|name| tabs.iter().position(|tab| tab == name))
    };
    assert_eq!(places(&expected), [Some(0), Some(1)], "{expected:?}");
    put_back(&env, &kept).await;

    for (time, tells) in ["workspace 'closed-2'", "brought back: nothing"]
        .into_iter()
        .enumerate()
    {
        let restored = env.run(&["server", "restore", "--yes"]);
        support::assert_success(&restored, "restore into the running server");
        let told = String::from_utf8_lossy(&restored.stdout);
        assert!(told.contains(tells), "restore {time}: {told}");
        assert!(told.contains("workspace 'renamed'"), "{told}");
    }
    // What was missing comes last, and once.
    expected[0].1.push("ended".to_owned());
    expected.push(("closed-2".to_owned(), Vec::new()));
    assert_eq!(arrangement(&mut client).await, expected);
    let current = current_workspace(&mut client).await.expect("workspace");
    assert_eq!(current.expect("a workspace").id, later);

    // The restored arrangement is what the next server starts with.
    support::assert_success(&env.run(&["server", "save"]), "save after the restore");
    drop(client);
    env.kill();
    env.start();
    let mut client = connect(&env).await;
    assert_eq!(arrangement(&mut client).await, expected);
    drop(client);
    env.finish();
}

/// A tab comes back to its workspace also when that is missing too: it is
/// there before the tab, which would be moved to another one otherwise.
#[switchy_async::test]
async fn a_restore_brings_tabs_back_to_a_closed_workspace() {
    use bmux_tabs_plugin_api::{tabs_catalog_v1::client::list_tabs, tabs_commands};
    use bmux_workspaces_plugin_api::{
        workspaces_commands::client as commands,
        workspaces_state::{WorkspaceSelector, client::list_workspaces},
    };
    let mut env = server("live-closed-workspace", "debounce-ms = 60000");
    env.start();
    let mut client = connect(&env).await;
    let (stays, _) = add_tab(&mut client, "stays").await;
    let closed = commands::new_workspace(&mut client, Some("closed".to_owned()))
        .await
        .expect("workspace request")
        .expect("make a workspace")
        .id;
    let inside = ["one", "two", "three"];
    let mut ids = Vec::new();
    for name in inside {
        ids.push(add_tab(&mut client, name).await.0);
    }
    support::assert_success(&env.run(&["server", "save"]), "save");
    let kept = kept_file(&env);
    for tab in ids {
        tabs_commands::client::kill_tab(&mut client, tab.to_string(), false)
            .await
            .expect("kill request")
            .expect("end a tab");
    }
    let selector = WorkspaceSelector {
        id: Some(closed),
        name: None,
    };
    commands::kill_workspace(&mut client, selector)
        .await
        .expect("close request")
        .expect("close the workspace");
    put_back(&env, &kept).await;

    // The tabs plugin looks for tabs without a workspace when tabs change, as
    // they do here all through the restore.
    let mut other = connect(&env).await;
    let restored = std::cell::Cell::new(false);
    let ((), ()) = switchy_async::join!(
        async {
            bmux_snapshot_plugin_api::snapshot_commands::client::restore_apply(&mut other)
                .await
                .expect("restore request")
                .expect("restore into the running server");
            restored.set(true);
        },
        async {
            while !restored.get() {
                for name in ["changes", "stays"] {
                    rename(&mut client, stays, name).await;
                }
            }
        }
    );
    // Nor is one moved after the restore.
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        let workspaces = list_workspaces(&mut client).await.expect("workspaces");
        assert!(workspaces.iter().any(|workspace| workspace.id == closed));
        let tabs = list_tabs(&mut client)
            .await
            .expect("tabs request")
            .expect("list the tabs");
        let there: Vec<&str> = tabs
            .iter()
            .filter(|tab| tab.workspace_id == closed)
            .map(|tab| tab.name.as_str())
            .filter(|name| inside.contains(name))
            .collect();
        assert_eq!(there, inside, "{tabs:?}");
        switchy_async::time::sleep(Duration::from_millis(100)).await;
    }
    drop((client, other));
    env.finish();
}

/// A floating pane of scope `server` is on every screen, so clients attached
/// to other sessions are told when a restore brings it back.
#[switchy_async::test]
async fn a_restore_tells_attached_clients_of_a_pane_every_session_shows() {
    use bmux_pane_runtime_plugin_api::{
        attach_runtime_state::client::attach_layout_state,
        pane_runtime_events::{EVENT_KIND, PaneEvent},
        pane_runtime_floating_v1::{
            FloatingPaneOptions, FloatingPlacement, client::create_pane as create_floating,
        },
    };
    async fn shows(client: &mut BmuxClient, session: Uuid, pane: Uuid) -> bool {
        let layout = attach_layout_state(client, session)
            .await
            .expect("layout request")
            .expect("the layout");
        let layout: Value = serde_json::from_slice(&layout.encoded).expect("a layout");
        layout["scene"].to_string().contains(&pane.to_string())
    }
    let mut env = server("live-server-pane", "debounce-ms = 60000");
    env.start();
    let mut client = connect(&env).await;
    let (_, session) = add_tab(&mut client, "shown").await;
    let (owner, owner_session) = add_tab(&mut client, "owner").await;
    attach(&mut client, session).await;
    let options = FloatingPaneOptions {
        target: None,
        placement: FloatingPlacement {
            x: None,
            y: None,
            w: None,
            h: None,
        },
        z: None,
        layer: None,
        scope: Some("server".to_owned()),
        name: None,
        program: None,
        args: Vec::new(),
        cwd: None,
    };
    let pane = create_floating(&mut client, owner_session, options)
        .await
        .expect("floating request")
        .expect("make a floating pane")
        .pane_id;
    assert!(shows(&mut client, session, pane).await);
    support::assert_success(&env.run(&["server", "save"]), "save");
    let kept = kept_file(&env);
    bmux_tabs_plugin_api::tabs_commands::client::kill_tab(&mut client, owner.to_string(), false)
        .await
        .expect("kill request")
        .expect("end the owner");
    assert!(!shows(&mut client, session, pane).await);
    put_back(&env, &kept).await;
    client.subscribe_events().await.expect("subscribe");
    // What the end of the owner led to has arrived.
    let mut quiet = 0;
    while quiet < 5 {
        let events = client.poll_events(64).await.expect("poll events");
        quiet = if events.is_empty() { quiet + 1 } else { 0 };
        switchy_async::time::sleep(Duration::from_millis(100)).await;
    }

    support::assert_success(
        &env.run(&["server", "restore", "--yes"]),
        "restore into the running server",
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut told = false;
    while !told {
        assert!(Instant::now() < deadline, "the client was not told");
        for event in client.poll_events(64).await.expect("poll events") {
            if let bmux_client::ServerEvent::PluginBusEvent { kind, payload } = event
                && kind == EVENT_KIND.as_str()
                && let Ok(PaneEvent::AttachViewChanged { session_id, .. }) =
                    serde_json::from_slice(&payload)
            {
                told |= session_id == session;
            }
        }
        switchy_async::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(shows(&mut client, session, pane).await);
    drop(client);
    env.finish();
}

/// Each build of bterm has a server of its own. What an older one saved can be brought back by a
/// newer one, next to what that runs, and stays saved as the older one left it.
#[switchy_async::test]
async fn a_server_brings_back_what_another_builds_server_saved() {
    use bmux_snapshot_plugin_api::snapshot_adopt_v1::client::adopt;
    use bmux_tabs_plugin_api::tabs_commands::client::new_tab;

    let mut env = server("adopt", "debounce-ms = 60000");
    // On macOS a managed server proves which executable it runs.
    #[cfg(target_os = "macos")]
    let image = managed_image::Image::new(env.root());
    #[cfg(target_os = "macos")]
    let mut identity: Value = serde_json::from_str(&image.identity).expect("an identity");
    #[cfg(not(target_os = "macos"))]
    let mut identity = serde_json::json!({});
    let mut start = |env: &mut support::ServerEnv, build: &str| {
        identity["build"] = build.into();
        let identity = identity.to_string();
        env.start_with(|command| {
            #[cfg(target_os = "macos")]
            {
                let mut pinned = std::process::Command::new(image.path());
                pinned.args(command.get_args());
                for (name, value) in command.get_envs() {
                    match value {
                        Some(value) => pinned.env(name, value),
                        None => pinned.env_remove(name),
                    };
                }
                *command = pinned;
                command.env("BMUX_MANAGED_EXECUTABLE_SHA256", &image.sha256);
            }
            command
                .env("BMUX_MANAGED_TARGET_ID", build.repeat(64))
                .env("BMUX_MANAGED_TARGET_IDENTITY", identity)
                .env("BMUX_MANAGED_IDLE_GRACE_SECONDS", "0");
        });
    };
    let catalog = env.data_dir.join("runtime/bmux-managed-snapshots-v1.json");
    let entry = |build: &str| -> Value {
        let catalog = std::fs::read(&catalog).expect("the saved layouts");
        let catalog: Value = serde_json::from_slice(&catalog).expect("a catalog");
        catalog["targets"][build.repeat(64)].clone()
    };

    start(&mut env, "a");
    let mut client = connect(&env).await;
    let (session, _) = create_tab(&mut client).await;
    panes::split_pane(&mut client, session, None, "vertical".to_owned(), 50)
        .await
        .expect("split request")
        .expect("split the pane");
    let two = pane_ids(&mut client, session).await;
    assert_eq!(two.len(), 2);
    drop(client);
    env.stop();
    let left = entry("a");
    assert!(left.is_object(), "the first build saved its layout");

    start(&mut env, "b");
    let mut client = connect(&env).await;
    assert!(
        members(&mut client).await.is_empty(),
        "a new build begins empty"
    );
    new_tab(&mut client, Some("new".to_owned()))
        .await
        .expect("new tab request")
        .expect("make a tab");
    let own = members(&mut client).await;
    let told = adopt(&mut client, "a".repeat(64))
        .await
        .expect("adopt request")
        .expect("bring back what the first build saved");
    assert_eq!(told.failed_plugins, 0);
    assert_eq!(told.brought_back.expect("a list").len(), 1);
    let mut both = own;
    both.push((session, 0));
    both.sort();
    assert_eq!(members(&mut client).await, both);
    assert_eq!(pane_ids(&mut client, session).await, two);
    assert!(
        context_names(&mut client)
            .await
            .contains(&"made".to_owned())
    );
    assert_eq!(entry("a"), left);
    // Once more changes nothing, and what was never saved is refused.
    adopt(&mut client, "a".repeat(64))
        .await
        .expect("adopt request")
        .expect("adopt it again");
    assert_eq!(members(&mut client).await, both);
    adopt(&mut client, "c".repeat(64))
        .await
        .expect("adopt request")
        .expect_err("nothing was saved for that target");
    drop(client);
    env.stop();
    assert!(entry("b").to_string().len() > left.to_string().len());

    // What it brought back is its own now. Nobody looks at it yet.
    start(&mut env, "b");
    let mut client = connect(&env).await;
    for (_, clients) in &mut both {
        *clients = 0;
    }
    assert_eq!(members(&mut client).await, both);
    assert_eq!(pane_ids(&mut client, session).await, two);
    drop(client);
    env.finish();
}
