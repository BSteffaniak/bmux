//! A saved session that cannot be restored: a restarted server restores the
//! others, tells whoever attaches first, and keeps what it left out. A restore
//! later leaves the running sessions alone.
//!
//! The client runs under `bmux drive` (a real terminal); its server is an
//! isolated fixture server.
// The snapshot plugin saves and restores, `bmux drive` comes from the playbook plugin.
#![cfg(all(
    unix,
    feature = "bundled-plugin-playbook",
    feature = "bundled-plugin-snapshot"
))]

#[allow(dead_code)]
mod support;

#[path = "support/drive.rs"]
mod drive;

#[path = "support/snapshot.rs"]
mod snapshot;

use bmux_snapshot_plugin::SNAPSHOT_FILE_NAME;
use drive::Drive;
use snapshot::damage;

fn text(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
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
        ["alpha", "charlie"].iter().all(|name| listed
            .lines()
            .any(|line| line.contains(name) && !line.contains("0 tabs")))
            && listed
                .lines()
                .any(|line| line.contains("bravo") && line.contains("0 tabs")),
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

    // A restore leaves the running sessions alone, and saving goes on.
    let listed = server.run(&["session", "list"]).stdout;
    support::assert_success(&server.run(&["server", "restore", "--yes"]), "restore");
    support::assert_success(&server.run(&["server", "save"]), "save after the restore");
    assert_eq!(server.run(&["session", "list"]).stdout, listed);

    drop(drive);
    server.finish();
}
