//! The snapshot plugin as a dynamic library in a real server.
//!
//! Packages `plugins/snapshot-plugin` as a backend dylib straight from its
//! crate, selects it with `plugins.sources` in an isolated server's config,
//! and checks the whole persistence path across the boundary: participants
//! in other (bundled) plugins contribute to the library's participant
//! point, the library's persist-phase shutdown step saves their state when
//! the server stops, and its startup step restores it into the restarted
//! server before it reports ready. The same contract runs bundled and as a
//! dylib under `TestHost` in `plugins/snapshot-plugin/tests/both_modes.rs`.
#![cfg(unix)]
#[path = "support/packaging.rs"]
mod packaging;
#[allow(dead_code)] // Reuse isolated paths and binary selection only.
mod support;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use bmux_snapshot_plugin_api::SNAPSHOT_FILE_NAME;
use bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope;

const SESSION: &str = "kept-across-restart";

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

/// An isolated server whose `bmux.snapshot` is the packaged library.
fn sandbox() -> support::ServerEnv {
    let library = packaging::package_plugin_dylib(
        &workspace_root().join("plugins/snapshot-plugin/Cargo.toml"),
        "snapshot-dylib",
    );
    let env = support::ServerEnv::new("snapshot-dylib");
    std::fs::set_permissions(env.root(), std::fs::Permissions::from_mode(0o700))
        .expect("make sandbox root private");
    for dir in ["home", "tmp", "cache"] {
        std::fs::create_dir_all(env.root().join(dir)).expect("create sandbox dir");
    }
    let dir = env.root().join("plugins").join("bmux.snapshot");
    std::fs::create_dir_all(&dir).expect("create plugin dir");
    let installed = dir.join(library.file_name().expect("library file name"));
    std::fs::copy(&library, &installed).expect("copy library");
    let manifest = dir.join("plugin.toml");
    std::fs::write(&manifest, packaging::sidecar(&installed)).expect("write sidecar");
    // A quiet shell: no startup files, timers or background output.
    let shell = env.root().join("quiet-shell");
    std::fs::write(
        &shell,
        "#!/bin/sh\nstty -echo\nwhile IFS= read -r line; do [ \"$line\" = quit ] && exit 0; done\n",
    )
    .expect("write quiet shell");
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700))
        .expect("make quiet shell executable");
    env.write_config(&format!(
        "[general]\ndefault_shell = {:?}\n[behavior]\nrestore_last_layout = true\npane_shell_integration = false\n[plugins.sources.\"bmux.snapshot\"]\nsource = \"dynamic\"\nmanifest = {:?}\n",
        shell.display().to_string(),
        manifest.display().to_string(),
    ));
    env
}

/// Whether any server log under `dir` records loading `bmux.snapshot` from
/// its dynamic library.
fn loaded_dynamic_snapshot(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            let path = entry.path();
            if path.is_dir() {
                return loaded_dynamic_snapshot(&path);
            }
            std::fs::read_to_string(&path).is_ok_and(|log| {
                log.contains("server.startup.plugin.load.begin")
                    && log.contains(r#"plugin_id="bmux.snapshot" backend="dynamic""#)
            })
        })
}

fn sessions(env: &support::ServerEnv) -> String {
    let output = env.run(&["list-sessions"]);
    support::assert_success(&output, "list sessions");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn a_dylib_snapshot_saves_other_plugins_state_at_shutdown_and_restores_it() {
    let mut env = sandbox();
    let snapshot = env.data_dir.join("runtime").join(SNAPSHOT_FILE_NAME);
    env.start();
    support::assert_success(&env.run(&["new-session", SESSION]), "create session");
    assert!(sessions(&env).contains(SESSION));

    // The library's shutdown step saves the other plugins' state.
    env.stop();
    assert!(
        loaded_dynamic_snapshot(&env.log_dir),
        "the server loaded bmux.snapshot from its dynamic library"
    );
    let envelope: CombinedSnapshotEnvelope =
        serde_json::from_slice(&std::fs::read(&snapshot).expect("final snapshot written"))
            .expect("snapshot envelope");
    envelope.validate().expect("snapshot checksum");
    let sessions_section = envelope
        .sections
        .iter()
        .find(|section| section.id == "bmux.sessions/session-manager")
        .expect("the sessions plugin's state is saved");
    assert!(
        String::from_utf8_lossy(&sessions_section.bytes).contains(SESSION),
        "the saved sessions section holds the session"
    );
    for participant in [
        "bmux.contexts/context-state",
        "bmux.clients/follow-state",
        "bmux.pane_runtime/pane-runtime",
    ] {
        assert!(
            envelope
                .sections
                .iter()
                .any(|section| section.id == participant),
            "{participant} is saved"
        );
    }

    // The library's startup step restores it before the server is ready.
    env.start();
    assert!(
        sessions(&env).contains(SESSION),
        "the session is restored after the restart"
    );
    env.finish();
}
