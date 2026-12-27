//! Against a real worker, `tests/fixtures/process_worker.py`, whose journal
//! tells what it was asked to do and how often.
use super::*;
use bmux_plugin_sdk::PROCESS_RUNTIME_PROTOCOL_V1;
use bmux_test_support::wait;

struct Fixture {
    root: PathBuf,
    worker: PersistentWorker,
}

/// Long enough for a request that is answered; the tests of a missed deadline
/// use [`SHORT`].
const LONG: Duration = wait::HANG_GUARD;
/// A deadline a test waits out, which still starts a worker on a busy machine.
const SHORT: Duration = Duration::from_secs(5);

fn limits(answer: Duration) -> Limits {
    Limits {
        answer,
        first_delay: Duration::from_millis(20),
        longest_delay: Duration::from_millis(100),
        ..Limits::default()
    }
}

pub fn lifecycle_context() -> bmux_plugin_sdk::NativeLifecycleContext {
    serde_json::from_value(serde_json::json!({
        "plugin_id": "test.worker",
        "host": {
            "product_name": "bmux",
            "product_version": "0.1.0",
            "plugin_api_version": { "major": 1, "minor": 0 },
            "plugin_abi_version": { "major": 1, "minor": 0 },
        },
        "connection": {
            "config_dir": "/config",
            "runtime_dir": "/runtime",
            "data_dir": "/data",
            "state_dir": "/state",
        },
    }))
    .expect("a lifecycle context")
}

impl Fixture {
    fn new(answer: Duration) -> Self {
        Self::with_limits(limits(answer))
    }

    fn with_limits(limits: Limits) -> Self {
        let id = PluginInvocationId::new();
        let root = std::env::temp_dir().join(format!("bmux-process-worker-{}", id.as_str()));
        std::fs::create_dir_all(&root).expect("create test directory");
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/process_worker.py"
        );
        let worker = PersistentWorker::new(
            Program {
                plugin_id: "test.worker".to_string(),
                command: "python3".to_string(),
                args: vec![script.to_string(), root.display().to_string()],
                current_dir: None,
            },
            limits,
            Arc::default(),
            Arc::default(),
        );
        Self { root, worker }
    }

    /// The status `arguments` are answered with.
    fn run(&self, arguments: &[&str]) -> Result<i32> {
        let request = ProcessInvocationRequest::Command {
            protocol_version: PROCESS_RUNTIME_PROTOCOL_V1,
            invocation_id: PluginInvocationId::new(),
            plugin_id: "test.worker".to_string(),
            command_name: "command".to_string(),
            arguments: arguments.iter().map(ToString::to_string).collect(),
            context: None,
        };
        match self.worker.invoke(&request)? {
            Some(ProcessInvocationResponse::Command { status, .. }) => Ok(status),
            other => panic!("not a command's answer: {other:?}"),
        }
    }

    fn lifecycle(&self, symbol: &str) -> Option<ProcessInvocationResponse> {
        self.worker
            .invoke(&ProcessInvocationRequest::Lifecycle {
                protocol_version: PROCESS_RUNTIME_PROTOCOL_V1,
                invocation_id: PluginInvocationId::new(),
                plugin_id: "test.worker".to_string(),
                symbol: symbol.to_string(),
                context: lifecycle_context(),
            })
            .expect("the lifecycle request is answered")
    }

    fn activate(&self) {
        assert!(self.lifecycle(PROCESS_ACTIVATE_HOOK).is_some());
    }

    /// What the workers noted, without their process ids.
    fn journal(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.join("journal"))
            .unwrap_or_default()
            .lines()
            .map(|line| line.split(' ').next().unwrap_or_default().to_string())
            .collect()
    }

    fn times(&self, line: &str) -> usize {
        self.journal().iter().filter(|noted| *noted == line).count()
    }

    fn metrics(&self) -> crate::loader::ProcessRuntimeMetricsSnapshot {
        self.worker.0.metrics.snapshot()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_command_that_times_out_runs_once_and_its_worker_is_dropped() {
    let fixture = Fixture::new(SHORT);
    let error = fixture
        .run(&["answer-late", "600"])
        .expect_err("no answer in time");
    assert!(
        matches!(error, PluginError::ProcessPluginTimeout { .. }),
        "{error}"
    );
    assert_eq!(fixture.run(&["answer"]).expect("a new worker answers"), 0);
    assert_eq!(
        fixture.journal(),
        ["start", "answer-late", "start", "answer"]
    );
    let metrics = fixture.metrics();
    assert_eq!(metrics.persistent_timeouts, 1);
    assert_eq!(metrics.persistent_retries, 0);
}

/// Every request after a missed one gets its own answer, also the one sent
/// when the missed answer would have come.
#[test]
fn a_late_answer_is_nobody_elses() {
    let fixture = Fixture::new(SHORT);
    assert_eq!(fixture.run(&["answer"]).expect("answered"), 0);
    fixture
        .run(&["answer-late", "5.2"])
        .expect_err("no answer in time");
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(500) {
        assert_eq!(fixture.run(&["answer", "3"]).expect("answered"), 3);
    }
}

#[test]
fn an_answer_with_another_id_is_dropped() {
    let fixture = Fixture::new(LONG);
    assert_eq!(fixture.run(&["answer-another-first"]).expect("answered"), 0);
    assert_eq!(fixture.run(&["answer", "4"]).expect("answered"), 4);
    assert_eq!(fixture.times("start"), 1);
}

#[test]
fn an_unreadable_answer_fails_its_request_only() {
    let fixture = Fixture::new(LONG);
    let error = fixture.run(&["garbage"]).expect_err("no answer");
    assert!(error.to_string().contains("failed decoding"), "{error}");
    assert_eq!(fixture.run(&["answer"]).expect("answered"), 0);
    assert_eq!(fixture.times("start"), 1);
}

#[test]
fn a_command_that_crashes_its_worker_runs_once() {
    let fixture = Fixture::new(LONG);
    let error = fixture.run(&["crash"]).expect_err("no answer");
    assert!(error.to_string().contains("about to crash"), "{error}");
    assert_eq!(fixture.run(&["answer"]).expect("a new worker answers"), 0);
    assert_eq!(fixture.journal(), ["start", "crash", "start", "answer"]);
    assert_eq!(fixture.metrics().persistent_respawns, 1);
}

#[test]
fn an_active_plugins_crashed_worker_is_replaced_without_a_request() {
    let fixture = Fixture::new(LONG);
    fixture.activate();
    fixture.run(&["crash"]).expect_err("no answer");
    wait::until("the new worker to be activated", || {
        fixture.times(PROCESS_ACTIVATE_HOOK) == 2
    });
    assert_eq!(fixture.run(&["answer"]).expect("answered"), 0);
    // One that ends between requests is replaced too.
    assert_eq!(fixture.run(&["answer-and-leave"]).expect("answered"), 0);
    wait::until("the third worker to be activated", || {
        fixture.times(PROCESS_ACTIVATE_HOOK) == 3
    });
    assert_eq!(fixture.run(&["answer"]).expect("answered"), 0);
    assert_eq!(
        fixture.journal(),
        [
            "start",
            PROCESS_ACTIVATE_HOOK,
            "crash",
            "start",
            PROCESS_ACTIVATE_HOOK,
            "answer",
            "answer-and-leave",
            "start",
            PROCESS_ACTIVATE_HOOK,
            "answer",
        ]
    );
}

#[test]
fn a_worker_dropped_after_a_timeout_is_replaced_and_activated() {
    let fixture = Fixture::new(SHORT);
    fixture.activate();
    fixture
        .run(&["answer-late", "600"])
        .expect_err("no answer in time");
    wait::until("the new worker to be activated", || {
        fixture.times(PROCESS_ACTIVATE_HOOK) == 2
    });
}

/// Requests do not start a worker that keeps failing, and it comes back by
/// itself once it can.
#[test]
fn a_worker_that_keeps_failing_is_started_with_growing_delays() {
    let fixture = Fixture::with_limits(Limits {
        first_delay: Duration::from_millis(500),
        longest_delay: Duration::from_secs(2),
        ..limits(LONG)
    });
    fixture.activate();
    std::fs::write(fixture.root.join("broken"), "").expect("break the worker");
    let broken = Instant::now();
    fixture.run(&["crash"]).expect_err("no answer");
    let mut refused = 0;
    while broken.elapsed() < Duration::from_secs(3) {
        let error = fixture.run(&["answer"]).expect_err("it does not start");
        refused += usize::from(error.to_string().contains("starts again in"));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(refused > 0, "requests are refused between the starts");
    // At 0, 0.5, 1.5 and 3.5 seconds, besides the first one.
    let starts = fixture.times("start");
    assert!((3..=5).contains(&starts), "{starts} starts");
    std::fs::remove_file(fixture.root.join("broken")).expect("repair the worker");
    wait::until("the repaired worker to be activated", || {
        fixture.times(PROCESS_ACTIVATE_HOOK) == 2
    });
    assert_eq!(fixture.run(&["answer"]).expect("answered"), 0);
}

#[test]
fn delays_double_up_to_the_longest() {
    let limits = Limits::default();
    let delays = [1, 2, 3, 4, 9, 40, u32::MAX].map(|failures| limits.delay(failures).as_millis());
    assert_eq!(delays, [0, 250, 500, 1000, 30_000, 30_000, 30_000]);
}

#[test]
fn a_deactivated_plugins_worker_is_not_replaced() {
    let fixture = Fixture::new(LONG);
    fixture.activate();
    assert!(fixture.lifecycle(PROCESS_DEACTIVATE_HOOK).is_some());
    let error = fixture.run(&["answer"]).expect_err("it stopped");
    assert!(error.to_string().contains("is stopping"), "{error}");
    assert!(fixture.worker.with_child(|_| ()).is_none(), "it was ended");
    // Nothing is left to deactivate, and nothing is started for it.
    assert!(fixture.lifecycle(PROCESS_DEACTIVATE_HOOK).is_none());
    wait::until("the supervisor to end", || {
        !lock(&fixture.worker.0.state).supervised
    });
    assert_eq!(fixture.times("start"), 1);
}

/// Deactivate while a request is under way, and how long that took.
fn deactivated_within(fixture: &Fixture) -> (Option<ProcessInvocationResponse>, Duration) {
    let start = Instant::now();
    let answer = fixture.lifecycle(PROCESS_DEACTIVATE_HOOK);
    (answer, start.elapsed())
}

/// Far less than the deadline of what is interrupted, [`LONG`] or more.
const PROMPT: Duration = Duration::from_secs(15);

#[test]
fn deactivating_does_not_wait_for_a_hung_request() {
    let fixture = Fixture::new(Duration::from_secs(600));
    fixture.activate();
    std::thread::scope(|scope| {
        let hung = scope.spawn(|| fixture.run(&["answer-late", "600"]));
        wait::until("the request to be under way", || {
            fixture.times("answer-late") == 1
        });
        // This one waits for its turn, which must not come.
        let next = scope.spawn(|| fixture.run(&["answer"]));
        let (answer, took) = deactivated_within(&fixture);
        assert!(answer.is_none(), "{answer:?}");
        assert!(took < PROMPT, "{took:?}");
        let error = hung.join().unwrap().expect_err("interrupted");
        assert!(error.to_string().contains("was stopped before"), "{error}");
        next.join().unwrap().expect_err("not begun");
    });
    wait::until("the supervisor to end", || {
        !lock(&fixture.worker.0.state).supervised
    });
    assert_eq!(
        fixture.journal(),
        ["start", PROCESS_ACTIVATE_HOOK, "answer-late"]
    );
}

/// Nor for a replacement that hangs in its activation.
#[test]
fn deactivating_does_not_wait_for_a_hung_replacement() {
    let fixture = Fixture::new(Duration::from_secs(600));
    fixture.activate();
    std::fs::write(fixture.root.join("hang-activation"), "").expect("change the worker");
    fixture.run(&["crash"]).expect_err("no answer");
    wait::until("the new worker to be activated", || {
        fixture.times(PROCESS_ACTIVATE_HOOK) == 2
    });
    let (answer, took) = deactivated_within(&fixture);
    assert!(answer.is_none(), "{answer:?}");
    assert!(took < PROMPT, "{took:?}");
    assert_eq!(fixture.times("start"), 2);
}

#[test]
fn a_request_that_ends_soon_is_finished_before_deactivating() {
    let fixture = Fixture::with_limits(Limits {
        stopping: LONG,
        ..limits(LONG)
    });
    fixture.activate();
    std::thread::scope(|scope| {
        let request = scope.spawn(|| fixture.run(&["answer-late", "0.3"]));
        wait::until("the request to be under way", || {
            fixture.times("answer-late") == 1
        });
        assert!(fixture.lifecycle(PROCESS_DEACTIVATE_HOOK).is_some());
        assert_eq!(request.join().unwrap().expect("answered"), 7);
    });
}

/// The worker takes no more requests, so the next one never reached it whole.
#[test]
fn a_request_the_worker_did_not_get_is_sent_to_a_new_one() {
    let fixture = Fixture::new(LONG);
    let closed = fixture.run(&["answer-and-close-stdin"]);
    assert_eq!(closed.expect("answered"), 0);
    assert_eq!(fixture.run(&["answer"]).expect("a new worker answers"), 0);
    assert_eq!(
        fixture.journal(),
        ["start", "answer-and-close-stdin", "start", "answer"]
    );
    assert_eq!(fixture.metrics().persistent_retries, 1);
}

/// More than a pipe holds, to a worker that does not read.
#[test]
fn writing_a_request_has_a_deadline() {
    let fixture = Fixture::new(SHORT);
    let stopped = fixture.run(&["answer-and-stop-reading"]);
    assert_eq!(stopped.expect("answered"), 0);
    let large = "x".repeat(4 * 1024 * 1024);
    let error = fixture
        .run(&["answer", "0", &large])
        .expect_err("not taken in time");
    assert!(
        error.to_string().contains("did not take the request"),
        "{error}"
    );
    assert_eq!(fixture.run(&["answer"]).expect("a new worker answers"), 0);
    assert_eq!(fixture.times("answer"), 1);
}

/// Stderr is read while the worker runs (a full pipe would stop it), and only
/// its latest part is kept.
#[test]
fn stderr_is_followed_and_its_tail_is_bounded() {
    let fixture = Fixture::new(SHORT);
    let error = fixture.run(&["chatter"]).expect_err("no answer in time");
    let error = error.to_string();
    assert!(error.contains("line 19999 of"), "{error}");
    assert!(!error.contains("line 1 of"), "{error}");
    assert!(error.len() < 2 * STDERR_TAIL_BYTES, "{}", error.len());
}
