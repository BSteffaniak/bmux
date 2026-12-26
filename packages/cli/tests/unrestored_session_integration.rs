//! A saved session that cannot be restored: a restarted server restores the
//! others, tells whoever attaches first, keeps what it left out, and refuses
//! to restore over running sessions.
//!
//! The client runs under `bmux drive` (a real terminal); its server is an
//! isolated fixture server.
#![cfg(all(unix, feature = "bundled-plugin-playbook"))]

#[allow(dead_code)]
mod support;

#[path = "support/drive.rs"]
mod drive;

use bmux_snapshot_plugin::{CombinedSnapshotEnvelope, SNAPSHOT_FILE_NAME};
use drive::Drive;

fn text(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Take the panes away from the saved session called `name`.
fn damage(snapshot: &std::path::Path, name: &str) {
    let mut envelope: CombinedSnapshotEnvelope =
        serde_json::from_slice(&std::fs::read(snapshot).unwrap()).unwrap();
    let section = |id: &str| {
        envelope
            .sections
            .iter()
            .position(|section| section.id == id)
            .unwrap()
    };
    let (sessions, panes) = (
        section("bmux.sessions/session-manager"),
        section("bmux.pane_runtime/pane-runtime"),
    );
    let saved: serde_json::Value =
        serde_json::from_slice(&envelope.sections[sessions].bytes).unwrap();
    let id = saved
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["name"] == name)
        .unwrap()["id"]
        .clone();
    let mut saved: serde_json::Value =
        serde_json::from_slice(&envelope.sections[panes].bytes).unwrap();
    let entry = saved["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["session_id"] == id)
        .unwrap();
    entry["panes"] = serde_json::json!([]);
    envelope.sections[panes].bytes = serde_json::to_vec(&saved).unwrap();
    let envelope = CombinedSnapshotEnvelope::build(envelope.sections).unwrap();
    std::fs::write(snapshot, serde_json::to_vec(&envelope).unwrap()).unwrap();
}

#[test]
fn whoever_attaches_reads_which_session_was_not_restored() {
    let mut server = support::ServerEnv::new("unrestored");
    server.isolate_shell_config();
    server.start();
    for name in ["alpha", "bravo", "charlie"] {
        support::assert_success(&server.run(&["session", "new", name]), "create session");
    }
    // A tab in the default view, so that attaching shows something.
    support::assert_success(
        &server.run(&["new-tab", "--session", "charlie", "--name", "lifeboat"]),
        "create tab",
    );
    support::assert_success(&server.run(&["server", "save"]), "save the sessions");
    server.kill();
    let runtime = server.data_dir.join("runtime");
    damage(&runtime.join(SNAPSHOT_FILE_NAME), "bravo");

    server.start();
    let listed = text(&server.run(&["session", "list"]));
    assert!(
        listed.contains("alpha") && listed.contains("charlie") && !listed.contains("bravo"),
        "{listed}"
    );
    let drive = Drive::new();
    drive.attach(&server, "charlie", &[]);
    drive.ok(
        &[
            "wait",
            "--text",
            "Not everything was restored",
            "--timeout",
            "60",
        ],
        "the notice",
    );
    drive.ok(&["expect", "--text", "session 'bravo'"], "which session");
    let status = text(&server.run(&["server", "status"]));
    assert!(
        status.contains("session 'bravo'") && status.contains(".unrestored-"),
        "{status}"
    );

    // Saving went on, and what was left out is beside the snapshot.
    support::assert_success(&server.run(&["server", "save"]), "save again");
    let copies = std::fs::read_dir(&runtime)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(".unrestored-"))
        .count();
    assert_eq!(copies, 1);

    // A restore over running sessions is refused, and they go on.
    let listed = server.run(&["session", "list"]).stdout;
    let refused = server.run(&["server", "restore", "--yes"]);
    let refusal = text(&refused);
    assert!(
        !refused.status.success()
            && refusal.contains("nothing was restored: sessions are running")
            && refusal.contains("alpha")
            && refusal.contains("put the copy in place of"),
        "{refusal}"
    );
    support::assert_success(&server.run(&["server", "save"]), "save after the refusal");
    assert_eq!(server.run(&["session", "list"]).stdout, listed);

    drop(drive);
    server.finish();
}
