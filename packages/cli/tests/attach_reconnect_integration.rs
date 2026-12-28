//! An attach client survives its server being killed and restarted: it shows
//! the reconnecting banner, keeps the terminal in attach mode, and reconnects
//! to the restored session in place.
//!
//! The client runs under `bmux drive` (a real terminal); its server is an
//! isolated fixture server.
// `server save` comes from the snapshot plugin, `bmux drive` from the playbook plugin.
#![cfg(all(
    unix,
    feature = "bundled-plugin-playbook",
    feature = "bundled-plugin-snapshot"
))]

#[allow(dead_code)]
mod support;

#[path = "support/drive.rs"]
mod drive;

use drive::Drive;

#[test]
fn attach_survives_a_server_kill_and_restart() {
    let mut server = support::ServerEnv::new("attach-reconnect");
    server.isolate_shell_config();
    server.start();
    support::assert_success(
        &server.run(&["session", "new", "survivor"]),
        "create session",
    );
    // A tab in the default view, so input has somewhere to go.
    support::assert_success(
        &server.run(&["new-tab", "--session", "survivor", "--name", "lifeboat"]),
        "create tab",
    );

    let drive = Drive::new();
    drive.attach(&server, "survivor", &[]);
    drive.ok(&["wait", "--text", "lifeboat", "--timeout", "60"], "attach");

    // A change is saved a moment later; a killed server restores what it saved.
    support::assert_success(&server.run(&["server", "save"]), "save the session");
    server.kill();
    let lost = drive.ok(
        &[
            "wait",
            "--text",
            "connection lost — reconnecting",
            "--timeout",
            "30",
        ],
        "the reconnecting banner",
    );
    assert!(!lost.contains("EXITED"), "the client keeps running: {lost}");

    server.start();
    let back = drive.ok(
        &["wait", "--gone", "connection lost", "--timeout", "60"],
        "reconnecting to the restarted server",
    );
    assert!(
        !back.contains("EXITED"),
        "the client is still attached: {back}"
    );

    // Input reaches the restored session.
    drive.ok(
        &["type", "echo $((6*7))reconnected", "--enter", "--no-screen"],
        "type",
    );
    drive.ok(
        &[
            "wait",
            "--text",
            "42reconnected",
            "--timeout",
            "30",
            "--no-screen",
        ],
        "output from the restored session",
    );

    drop(drive);
    server.finish();
}
