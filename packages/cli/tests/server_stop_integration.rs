//! A server that was stopped on purpose stays stopped: a bare `bmux` that was attached to it
//! starts none, waits a while for one that a service manager starts again, and then ends. One
//! that was killed is started again.
//!
//! The clients run under `bmux drive` (a real terminal); their server is an isolated fixture
//! server.
#![cfg(all(
    unix,
    feature = "bundled-plugin-playbook",
    feature = "bundled-plugin-snapshot"
))]

#[allow(dead_code)]
mod support;

#[allow(dead_code)]
#[path = "support/drive.rs"]
mod drive;

use drive::Drive;
use std::time::{Duration, Instant};

const STOPPED: &str = "bmux server was stopped";
/// What the top row says until the client is back.
const OUTAGE: &str = "bmux server was stopped|connection lost";

/// A server with `clients` bare `bmux` attached to it.
fn attached(label: &str, clients: usize) -> (support::ServerEnv, Vec<Drive>) {
    let mut server = support::ServerEnv::new(label);
    server.isolate_shell_config();
    // `bmux` alone goes on in the session used last, without its start screen.
    server.write_config("[start]\non_launch = \"continue\"\n");
    server.start();
    support::assert_success(
        &server.run(&["session", "new", "survivor"]),
        "create session",
    );
    support::assert_success(
        &server.run(&["new-tab", "--session", "survivor", "--name", "lifeboat"]),
        "create tab",
    );
    let drives = (0..clients)
        .map(|_| {
            let drive = Drive::new();
            drive.start(&server, &[], &[]);
            drive.ok(&["wait", "--text", "lifeboat", "--timeout", "60"], "attach");
            drive
        })
        .collect();
    support::assert_success(&server.run(&["server", "save"]), "save the session");
    (server, drives)
}

/// The process that the runtime directory names as the running server.
fn running_server(server: &support::ServerEnv) -> Option<u64> {
    if !server.run(&["server", "status"]).status.success() {
        return None;
    }
    Some(server_identity(server)["pid"].as_u64().expect("a pid"))
}

fn server_identity(server: &support::ServerEnv) -> serde_json::Value {
    let meta = std::fs::read(server.runtime_dir.join("server-meta.json")).expect("server metadata");
    serde_json::from_slice(&meta).expect("server metadata is JSON")
}

/// Every client says that the server was stopped, ends with status 0, and no server runs.
fn assert_stays_stopped(server: &support::ServerEnv, drives: &[Drive]) {
    for drive in drives {
        let ended = drive.ok(&["wait", "--exit", "--timeout", "30"], "the client ends");
        assert!(ended.contains(STOPPED), "it says why: {ended}");
        drive.ok(&["expect", "--exit-code", "0"], "a clean exit");
    }
    assert_eq!(running_server(server), None, "nobody started one");
}

/// End the test's sessions with the fixture.
fn finish(mut server: support::ServerEnv, drives: Vec<Drive>) {
    drop(drives);
    server.start();
    server.finish();
}

#[test]
fn a_stop_ends_every_attached_client_and_no_server_starts() {
    let (mut server, drives) = attached("stop-clients", 2);
    server.stop();
    drives[0].ok(&["wait", "--text", STOPPED], "the notice");
    assert_stays_stopped(&server, &drives);
    finish(server, drives);
}

#[test]
fn a_signal_stops_the_server_for_good_too() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let (mut server, drives) = attached("stop-signal", 1);
        server.end_with(signal);
        assert_stays_stopped(&server, &drives);
        finish(server, drives);
    }
}

/// The word that the server stops did not arrive: the record of its shutdown is enough.
#[test]
fn the_record_of_a_stop_counts_when_its_message_is_lost() {
    let (mut server, drives) = attached("stop-lost", 1);
    let mut record = server_identity(&server);
    let started = record["started_at_epoch_ms"].clone();
    record = serde_json::json!({
        "version": 1,
        "pid": record["pid"],
        "started_at_epoch_ms": started,
        "revision": 1,
        "current_step": "admission closed",
    });
    let path = server.runtime_dir.join("shutdown-progress.json");
    std::fs::write(path, record.to_string()).expect("write the record");
    server.kill();
    assert_stays_stopped(&server, &drives);
    finish(server, drives);
}

#[test]
fn a_server_that_runs_again_in_time_gets_its_client_back() {
    let (mut server, drives) = attached("stop-restart", 1);
    server.stop();
    drives[0].ok(&["wait", "--text", STOPPED], "the notice");
    server.start();
    let back = drives[0].ok(
        &["wait", "--gone", OUTAGE, "--timeout", "60"],
        "reconnecting to the restarted server",
    );
    assert!(!back.contains("EXITED"), "still attached: {back}");
    drop(drives);
    server.finish();
}

/// The record that an earlier server left does not count for the one that was killed.
#[test]
fn a_killed_server_is_started_again() {
    let (mut server, drives) = attached("stop-killed", 0);
    server.stop();
    server.start();
    let drive = Drive::new();
    drive.start(&server, &[], &[]);
    drive.ok(&["wait", "--text", "lifeboat", "--timeout", "60"], "attach");
    let killed = server_identity(&server)["pid"].as_u64();
    server.kill();

    let deadline = Instant::now() + Duration::from_secs(60);
    while running_server(&server).is_none_or(|pid| Some(pid) == killed) {
        assert!(Instant::now() < deadline, "the client starts a server");
        std::thread::sleep(Duration::from_millis(200));
    }
    let back = drive.ok(
        &["wait", "--gone", "connection lost", "--timeout", "60"],
        "reconnecting to the server it started",
    );
    assert!(!back.contains("EXITED"), "still attached: {back}");
    support::assert_success(&server.run(&["server", "stop"]), "stop that server");
    assert_stays_stopped(&server, std::slice::from_ref(&drive));
    finish(server, vec![drive].into_iter().chain(drives).collect());
}

/// Two clients that do not read, while a pane writes: the server ends at most the one second
/// later that it gives all of them together. Running again, they find out what happened.
#[test]
fn clients_that_do_not_read_do_not_hold_back_the_stop() {
    let (mut server, drives) = attached("stop-stuck", 2);
    let started = Instant::now();
    server.stop();
    let alone = started.elapsed();
    server.start();
    for drive in &drives {
        drive.ok(
            &["wait", "--gone", OUTAGE, "--timeout", "60"],
            "reconnecting",
        );
    }
    drives[0].ok(
        &["type", "yes flooding", "--enter", "--no-screen"],
        "write a lot",
    );
    drives[1].ok(
        &[
            "wait",
            "--text",
            "(?s)flooding.*flooding.*flooding",
            "--no-screen",
        ],
        "the output",
    );
    for drive in &drives {
        drive.signal(libc::SIGSTOP);
    }
    std::thread::sleep(Duration::from_secs(2));
    let started = Instant::now();
    server.stop();
    let stuck = started.elapsed();
    for drive in &drives {
        drive.signal(libc::SIGCONT);
    }
    eprintln!("stopped in {alone:?}, with clients that do not read in {stuck:?}");
    assert!(
        stuck < alone + Duration::from_secs(4),
        "{stuck:?} instead of {alone:?}"
    );
    assert_stays_stopped(&server, &drives);
    finish(server, drives);
}

/// On the start screen nobody is attached yet: going on after the server was stopped ends the same
/// way, and starts none either.
#[test]
fn the_start_screen_of_a_stopped_server_starts_none() {
    let (mut server, _) = attached("stop-start-screen", 0);
    let drive = Drive::new();
    drive.start(&server, &["--start-screen"], &[]);
    drive.ok(
        &[
            "wait",
            "--text",
            "Continue",
            "--timeout",
            "60",
            "--no-screen",
        ],
        "the start screen",
    );
    server.stop();
    drive.ok(&["press", "enter", "--no-screen"], "go on");
    assert_stays_stopped(&server, std::slice::from_ref(&drive));
    finish(server, vec![drive]);
}
