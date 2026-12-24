//! A client that loses its frozen scrollback view to a full resync frees the server's capture.
//!
//! The client runs under `bmux drive` (a real terminal); its server is an isolated fixture
//! server, paused for a while so that a request of the client times out: it then asks for
//! everything again.
#![cfg(all(unix, feature = "bundled-plugin-playbook"))]

#[allow(dead_code)]
mod support;

#[path = "support/drive.rs"]
mod drive;

use bmux_test_support::wait::until;
use drive::Drive;

/// A server process stopped until this is dropped.
struct Paused(String);

impl Paused {
    fn new(server: &support::ServerEnv) -> Self {
        let paused = Self(server.server_pid().expect("running server").to_string());
        paused.signal("-STOP");
        paused
    }

    fn signal(&self, signal: &str) {
        let status = std::process::Command::new("kill")
            .args([signal, &self.0])
            .status()
            .expect("run kill");
        assert!(status.success(), "kill {signal} the isolated server");
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        self.signal("-CONT");
    }
}

/// The bytes all frozen captures held when the server last took or freed one.
fn captured_bytes(server: &support::ServerEnv) -> Option<usize> {
    let logs = server.server_output_and_logs();
    let (before, _) = logs.rsplit_once(" bytes held in all")?;
    let (_, bytes) = before.rsplit_once(' ')?;
    Some(bytes.parse().expect("a byte count"))
}

/// How many requests of the client timed out; it asks for everything again after each.
fn timed_out(server: &support::ServerEnv) -> usize {
    let logs = server.server_output_and_logs();
    logs.matches("attach.failure.transient").count()
}

#[test]
fn a_full_resync_frees_the_capture_of_a_frozen_view() {
    let mut server = support::ServerEnv::new("attach-scrollback");
    server.isolate_shell_config();
    server.write_config(
        "[behavior.scrollback]\nmode = 'frozen'\n\
         [keybindings.modes.insert.bindings]\n'ctrl+a [' = 'enter_scroll_mode'\n",
    );
    server.log_level = Some("debug");
    server.start();
    support::assert_success(&server.run(&["session", "new", "frozen"]), "create session");
    support::assert_success(
        &server.run(&["new-tab", "--session", "frozen", "--name", "history"]),
        "create tab",
    );

    let drive = Drive::new();
    // Timeouts are counted by the client's warnings, which `Drive` turns off by default.
    drive.attach(&server, "frozen", &[("BMUX_LOG_LEVEL", "warn")]);
    drive.ok(&["wait", "--text", "history", "--timeout", "60"], "attach");
    drive.ok(
        &[
            "type",
            "seq 300; echo $((6*7))rows",
            "--enter",
            "--no-screen",
        ],
        "fill the history",
    );
    drive.ok(&["wait", "--text", "42rows", "--timeout", "60"], "output");
    assert_eq!(captured_bytes(&server), None, "nothing frozen yet");

    drive.ok(&["press", "--no-screen", "C-a", "["], "enter copy mode");
    until("the capture", || {
        captured_bytes(&server).is_some_and(|bytes| bytes > 0)
    });

    let before = timed_out(&server);
    let paused = Paused::new(&server);
    drive.ok(&["resize", "90x28", "--no-screen"], "resize");
    until("a request to time out", || timed_out(&server) > before);
    drop(paused);

    until("the capture to be freed", || {
        captured_bytes(&server) == Some(0)
    });
    // Freed by asking, not by the client going away: it still takes input, now in live output.
    drive.ok(
        &["type", "echo $((6*7))live", "--enter", "--no-screen"],
        "type",
    );
    drive.ok(&["wait", "--text", "42live", "--timeout", "60"], "output");

    drop(drive);
    server.finish();
}
