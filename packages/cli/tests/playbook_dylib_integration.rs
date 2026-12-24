//! The playbook plugin as an installed library.
//!
//! `playbook run` and `playbook interactive` run the engine inside the library.
//! What they borrow from bmux (its keymap, its attach client and its attach
//! simulation) reaches them through the host port, as messages instead of the
//! calls the built-in plugin makes. `playbook_integration.rs` runs the same
//! playbooks built in.
#![cfg(all(unix, feature = "bundled-plugin-playbook"))]
#[path = "support/packaging.rs"]
mod packaging;
#[allow(dead_code)] // Reuse isolated paths and binary selection only.
mod support;

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

/// Directories of a bmux whose playbook plugin is a library.
fn installed() -> support::TempDirGuard {
    let root = support::TempDirGuard::new("playbook-dylib");
    for dir in [
        "config", "runtime", "data", "state", "logs", "plugin", "tmp",
    ] {
        std::fs::create_dir_all(root.path().join(dir)).expect("create directory");
    }
    let built = packaging::package_plugin_component(
        &workspace_root().join("plugins/playbook-plugin/Cargo.toml"),
        "playbook-dylib",
        "frontend",
    );
    let dir = root.path().join("plugin");
    let library = dir.join(built.file_name().expect("library file name"));
    std::fs::copy(&built, &library).expect("copy library");
    let manifest = dir.join("plugin.toml");
    std::fs::write(&manifest, packaging::sidecar(&library)).expect("write sidecar");
    let config = format!(
        "[plugins.sources.\"bmux.playbook\"]\nsource = \"dynamic\"\nmanifest = {:?}\n",
        manifest.display().to_string()
    );
    std::fs::write(root.path().join("config/bmux.toml"), config).expect("write config");
    root
}

fn playbook(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(support::bmux_binary());
    support::hang_guard_playbook_budgets(&mut command)
        .arg("playbook")
        .args(args)
        .current_dir(workspace_root())
        .env("BMUX_CONFIG_DIR", root.join("config"))
        .env("BMUX_RUNTIME_DIR", root.join("runtime"))
        .env("BMUX_DATA_DIR", root.join("data"))
        .env("BMUX_STATE_DIR", root.join("state"))
        .env("BMUX_LOG_DIR", root.join("logs"))
        .env("TMPDIR", root.join("tmp"))
        .env("BMUX_PLAYBOOK_ENV_MODE", "clean");
    command
}

/// No sandbox and no private copy of a library outlives the command.
fn assert_nothing_left(root: &Path) {
    let left = std::fs::read_dir(root.join("tmp"))
        .expect("read temporary directory")
        .map(|entry| entry.expect("directory entry").file_name())
        .collect::<Vec<_>>();
    assert!(left.is_empty(), "left behind: {left:?}");
}

#[test]
fn an_installed_playbook_plugin_runs_every_driver() {
    let root = installed();
    // The sandbox driver parses keys and keeps a keymap in bmux; the real
    // attach and the simulation live there.
    for fixture in [
        "attach_scrollback.dsl",
        "bracketed_paste_real_attach.dsl",
        "theme_picker_real_attach.dsl",
        "attach_sim_scrollback_selection.dsl",
        "attach_sim_floating_pane_drag.dsl",
    ] {
        let path = format!("packages/cli/tests/fixtures/playbooks/{fixture}");
        let output = playbook(root.path(), &["run", "--json", &path])
            .output()
            .expect("run bmux playbook");
        let result: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
                panic!("{fixture}: {error}: {}", support::combined_output(&output))
            });
        assert_eq!(result["pass"], true, "{fixture}: {result:#}");
        assert!(output.status.success(), "{fixture}: {:?}", output.status);
    }
    assert_nothing_left(root.path());
}

#[test]
fn an_installed_playbook_plugin_serves_an_interactive_session() {
    let root = installed();
    // Near enough to the root for a plain connect, in a directory the listener
    // makes private.
    let socket = root.path().join("ipc/s");
    let mut session = playbook(root.path(), &["interactive", "--shell", "sh"])
        .arg("--socket")
        .arg(&socket)
        .stdout(Stdio::piped())
        .spawn()
        .expect("start bmux playbook interactive");
    let mut ready = String::new();
    BufReader::new(session.stdout.take().expect("stdout"))
        .read_line(&mut ready)
        .expect("read the ready line");
    let ready: serde_json::Value = serde_json::from_str(&ready).expect("ready line");
    assert_eq!(ready["status"], "ready", "{ready:#}");
    let mut stream = UnixStream::connect(&socket).expect("connect to the session");
    let mut replies = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut request = |body: serde_json::Value| {
        let mut body = body;
        body["request_id"] = "r".into();
        writeln!(stream, "{body}").expect("send request");
        loop {
            let mut line = String::new();
            assert_ne!(replies.read_line(&mut line).expect("read reply"), 0);
            let reply: serde_json::Value = serde_json::from_str(&line).expect("reply");
            if reply["request_id"] == "r" {
                assert_eq!(reply["status"], "ok", "{body}: {reply:#}");
                return;
            }
        }
    };
    for dsl in [
        "new-session",
        "send-keys keys='echo from-the-library\\r'",
        "wait-for pattern='from-the-library' timeout=60000",
        "assert-screen contains='from-the-library'",
    ] {
        request(serde_json::json!({"op": "command", "dsl": dsl}));
    }
    request(serde_json::json!({"op": "quit"}));
    assert!(session.wait().expect("session ends").success());
    assert_nothing_left(root.path());
}
