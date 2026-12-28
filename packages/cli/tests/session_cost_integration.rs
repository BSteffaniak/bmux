//! What a session costs the server, in counts, with every plugin of this build loaded: the threads
//! an open pane keeps, and how many plugins are told of what happens to it.
#![cfg(all(target_os = "linux", feature = "bundled-plugins"))]

#[allow(dead_code)] // Shared process/path fixture supports other integration targets too.
mod support;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const SESSIONS: usize = 12;
/// A pane waits for its program on one thread. A second one doubles the threads of a server with
/// many panes.
const THREADS_PER_PANE: usize = 1;
/// Threads that come and go with the server's own work.
const SPARE_THREADS: usize = 6;
/// Threads for blocking work end after 10 s without any.
const IDLE_THREADS_END: Duration = Duration::from_secs(13);
/// How long the server has to get down to a number of threads.
const THREADS_END: Duration = Duration::from_secs(30);
/// Events delivered to plugins while one session is opened and closed. Each costs a job on a
/// worker. A plugin that takes every event adds about 40 to this count, so there is room for two
/// of them, not for every plugin of the build.
const DELIVERIES_PER_SESSION: usize = 100;

type Threads = BTreeMap<String, usize>;

fn total(threads: &Threads) -> usize {
    threads.values().sum()
}

/// The fewest threads the server has within `time`, by name, or the first that are `enough`.
fn fewest_threads(
    server: &support::ServerEnv,
    time: Duration,
    enough: impl Fn(usize) -> bool,
) -> Threads {
    let tasks = format!("/proc/{}/task", server.server_pid().expect("a server runs"));
    let begun = Instant::now();
    let mut fewest: Option<Threads> = None;
    loop {
        let mut threads = Threads::new();
        for task in std::fs::read_dir(&tasks).expect("the threads").flatten() {
            if let Ok(name) = std::fs::read_to_string(task.path().join("comm")) {
                *threads.entry(name.trim().to_owned()).or_default() += 1;
            }
        }
        if enough(total(&threads)) {
            return threads;
        }
        if fewest
            .as_ref()
            .is_none_or(|fewest| total(&threads) < total(fewest))
        {
            fewest = Some(threads);
        }
        if begun.elapsed() >= time {
            return fewest.expect("the threads were counted");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn deliveries(server: &support::ServerEnv) -> usize {
    server
        .server_output_and_logs()
        .matches("plugin event dispatch started")
        .count()
}

#[test]
fn sessions_cost_one_thread_each_and_no_deliveries_to_plugins_that_ignore_them() {
    let mut server = support::ServerEnv::new("session-cost");
    server.isolate_shell_config();
    // Only a shell that applications can be restored into has a listener for them.
    server.write_config(&format!(
        "[general]\ndefault_shell = '{}'\n",
        support::shell_path("bash")
    ));
    server.start_with(|command| {
        command.env("BMUX_LOG_LEVEL", "debug");
    });
    let run = |action: &str, name: &str| {
        support::assert_success(&server.run(&["session", action, name]), action);
    };
    // Whatever starts with the first pane is there from now on.
    run("new", "first");
    let before = total(&fewest_threads(&server, IDLE_THREADS_END, |_| false));
    let delivered = deliveries(&server);
    let may_open = before + SESSIONS * THREADS_PER_PANE + SPARE_THREADS;
    let may_stay = before + SPARE_THREADS;
    let may_deliver = SESSIONS * DELIVERIES_PER_SESSION;

    let names: Vec<_> = (0..SESSIONS).map(|index| format!("s{index}")).collect();
    for name in &names {
        run("new", name);
    }
    let with_sessions = fewest_threads(&server, THREADS_END, |count| {
        (before + SESSIONS..=may_open).contains(&count)
    });
    for name in &names {
        run("kill", name);
    }
    let after = fewest_threads(&server, THREADS_END, |count| count <= may_stay);
    let (open, closed) = (total(&with_sessions), total(&after));
    let delivered = deliveries(&server) - delivered;
    println!("threads {before}, {open} with {SESSIONS} more sessions, {closed} after them");
    println!("{delivered} deliveries");

    let mut wrong = Vec::new();
    if open < before + SESSIONS {
        wrong.push(format!(
            "every open pane has a thread that waits for its program, so this test does not see \
             the panes: {before} threads, and {open} with {SESSIONS} more sessions. By name: \
             {with_sessions:#?}"
        ));
    }
    if open > may_open {
        wrong.push(format!(
            "an open pane may keep {THREADS_PER_PANE} thread, but {SESSIONS} more sessions took \
             the server from {before} to {open} ({may_open} allowed). Something new waits on a \
             thread for each pane; have one thread or a task wait for all. By name: \
             {with_sessions:#?}"
        ));
    }
    if closed > may_stay {
        wrong.push(format!(
            "closed sessions leave threads behind: {before} before {SESSIONS} sessions were \
             opened, {closed} after they were closed ({may_stay} allowed). By name: {after:#?}"
        ));
    }
    if delivered > may_deliver {
        wrong.push(format!(
            "plugins were handed {delivered} events for {SESSIONS} sessions that were opened and \
             closed ({may_deliver} allowed). Each costs a job, so a plugin should subscribe only \
             to the events it handles, and one without a handler should get none"
        ));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    server.finish();
}
