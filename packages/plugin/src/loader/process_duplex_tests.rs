//! Against a real worker, `tests/fixtures/process_duplex.py`, whose journal
//! tells what it did, and a host that does what each operation says.
use super::*;
use crate::loader::{PROCESS_ACTIVATE_HOOK, PROCESS_DEACTIVATE_HOOK};
use bmux_plugin_runtime::{
    ActivationScope, InstanceScope, InvocationScope, PluginConcurrencyConfig, PluginRuntimeScopeId,
};
use bmux_plugin_sdk::definition::PluginFuture;
use bmux_plugin_sdk::{
    HostServiceDispatch, HostServiceRequest, PROCESS_RUNTIME_PROTOCOL_V2, decode_service_message,
    encode_service_message, service_contract,
};
use bmux_test_support::wait;
use std::path::PathBuf;
use switchy_thread::sync::atomic::AtomicUsize;

const LONG: Duration = wait::HANG_GUARD;
/// A deadline a test waits out, which still starts a worker on a busy machine.
const SHORT: Duration = Duration::from_secs(5);

/// The host. It notes the calls that hang, and the end of each.
struct Host {
    /// What `call-back` calls.
    worker: Mutex<Weak<Shared>>,
    root: PathBuf,
    hanging: Arc<AtomicUsize>,
    ended: Arc<AtomicUsize>,
    /// How many streams began.
    streams: AtomicUsize,
    /// Answers `gate`.
    opened: Arc<AtomicBool>,
}

struct Ends(Arc<AtomicUsize>);

impl Drop for Ends {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn number(value: u64) -> Vec<u8> {
    encode_service_message(&value).expect("a number")
}

#[derive(serde::Deserialize)]
struct Value {
    #[serde(alias = "to")]
    value: u64,
}

fn argument(request: &HostServiceOwnedRequest) -> u64 {
    let payload =
        service_contract::decode_for("test-host/v1", &[0; 32], &request.payload).expect("checked");
    decode_service_message::<Value>(payload)
        .expect("a parameter")
        .value
}

impl HostServiceDispatch for Host {
    fn invoke(&self, _: &InvocationScope, _: HostServiceRequest<'_>) -> Result<Vec<u8>> {
        unreachable!("a process plugin is served asynchronously")
    }

    fn invoke_async(
        &self,
        _: &InvocationScope,
        request: HostServiceOwnedRequest,
    ) -> PluginFuture<'static, Result<Vec<u8>>> {
        assert_eq!(request.capability, "test.host");
        let accepted = |value| Ok(service_contract::encode_response(&number(value)));
        match request.operation.as_str() {
            "echo" => {
                let value = argument(&request);
                Box::pin(async move { accepted(value) })
            }
            "hang" => {
                self.hanging.fetch_add(1, Ordering::SeqCst);
                let ends = Ends(Arc::clone(&self.ended));
                Box::pin(async move {
                    std::future::pending::<()>().await;
                    drop(ends);
                    unreachable!("it hangs")
                })
            }
            "gate" => {
                self.hanging.fetch_add(1, Ordering::SeqCst);
                let opened = Arc::clone(&self.opened);
                Box::pin(async move {
                    while !opened.load(Ordering::SeqCst) {
                        switchy_async::time::sleep(Duration::from_millis(5)).await;
                    }
                    accepted(0)
                })
            }
            "big" => Box::pin(async { Ok(vec![0; MAX_BUFFER_BYTES]) }),
            "call-back" => {
                let worker = lock(&self.worker).upgrade().expect("a worker");
                Box::pin(async move {
                    let status = switchy_async::task::spawn_blocking(move || {
                        run(
                            &DuplexWorker(worker),
                            &["answer", "5"],
                            &ProcessInvocation::default(),
                        )
                    })
                    .await
                    .expect("a blocking task")?;
                    accepted(u64::from(status.unsigned_abs()))
                })
            }
            other => panic!("unknown operation {other}"),
        }
    }

    fn invoke_stream_async(
        &self,
        _: &InvocationScope,
        request: HostServiceOwnedRequest,
        stream: ServiceStreamContext,
    ) -> PluginFuture<'static, Result<Vec<u8>>> {
        self.streams.fetch_add(1, Ordering::SeqCst);
        let to = argument(&request);
        let ends = Ends(Arc::clone(&self.ended));
        Box::pin(async move {
            let _ends = ends;
            for value in 1..=to {
                std::future::poll_fn(|cx| stream.events.poll_ready(cx)).await?;
                stream.events.emit_event(ServiceEvent {
                    invocation_id: stream.invocation_id.clone(),
                    payload: number(value),
                })?;
            }
            Ok(service_contract::encode_response(&number(to)))
        })
    }
}

struct Fixture {
    /// Runs the calls.
    _runtime: switchy_async::runtime::Runtime,
    host: Arc<Host>,
    worker: DuplexWorker,
    with: ProcessInvocation,
    _scopes: (InstanceScope, ActivationScope),
}

fn request(arguments: &[&str]) -> ProcessInvocationRequest {
    ProcessInvocationRequest::Command {
        protocol_version: PROCESS_RUNTIME_PROTOCOL_V2,
        invocation_id: PluginInvocationId::new(),
        plugin_id: "test.duplex".to_string(),
        command_name: "command".to_string(),
        arguments: arguments.iter().map(ToString::to_string).collect(),
        context: None,
    }
}

fn lifecycle_request(symbol: &str) -> ProcessInvocationRequest {
    ProcessInvocationRequest::Lifecycle {
        protocol_version: PROCESS_RUNTIME_PROTOCOL_V2,
        invocation_id: PluginInvocationId::new(),
        plugin_id: "test.duplex".to_string(),
        symbol: symbol.to_string(),
        context: crate::loader::process_worker::tests::lifecycle_context(),
    }
}

/// The status `arguments` are answered with.
fn run(worker: &DuplexWorker, arguments: &[&str], with: &ProcessInvocation) -> Result<i32> {
    match worker.invoke(&request(arguments), with)? {
        Some(ProcessInvocationResponse::Command { status, .. }) => Ok(status),
        Some(ProcessInvocationResponse::Error { details, .. }) => {
            Err(PluginError::ServiceProtocol { details })
        }
        other => panic!("not a command's answer: {other:?}"),
    }
}

impl Fixture {
    /// It serves one invocation at a time, so whatever runs beside another only
    /// does because that waits.
    fn new(answer: Duration) -> Self {
        Self::serving(1, answer)
    }

    fn serving(running: usize, answer: Duration) -> Self {
        let id = PluginInvocationId::new();
        let root = std::env::temp_dir().join(format!("bmux-process-duplex-{}", id.as_str()));
        std::fs::create_dir_all(&root).expect("create test directory");
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/process_duplex.py"
        );
        let worker = DuplexWorker::new(
            Program {
                plugin_id: "test.duplex".to_string(),
                command: "python3".to_string(),
                args: vec![script.to_string(), root.display().to_string()],
                current_dir: None,
            },
            Declared {
                capabilities: ["test.host".to_string()].into(),
                running,
            },
            Limits {
                answer,
                first_delay: Duration::from_millis(20),
                longest_delay: Duration::from_millis(100),
                ..Limits::default()
            },
            Arc::default(),
            Arc::default(),
        );
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let host = Arc::new(Host {
            worker: Mutex::new(Arc::downgrade(&worker.0)),
            root,
            hanging: Arc::default(),
            ended: Arc::default(),
            streams: AtomicUsize::default(),
            opened: Arc::default(),
        });
        let instance = InstanceScope::new(PluginRuntimeScopeId::new());
        let activation = instance
            .begin_activation(PluginConcurrencyConfig::Concurrent)
            .expect("an activation");
        activation.mark_active().expect("active");
        let invocation = activation.begin_invocation().expect("an invocation");
        let with = ProcessInvocation {
            host: Some(ProcessHost {
                port: BoundHostServicePort::new(invocation, host.clone()),
                runtime: runtime.handle(),
            }),
            ..ProcessInvocation::default()
        };
        Self {
            _runtime: runtime,
            host,
            worker,
            with,
            _scopes: (instance, activation),
        }
    }

    fn run(&self, arguments: &[&str]) -> Result<i32> {
        run(&self.worker, arguments, &self.with)
    }

    fn lifecycle(&self, symbol: &str) -> Option<ProcessInvocationResponse> {
        self.worker
            .invoke(&lifecycle_request(symbol), &self.with)
            .expect("the lifecycle request is answered")
    }

    fn journal(&self) -> Vec<String> {
        std::fs::read_to_string(self.host.root.join("journal"))
            .unwrap_or_default()
            .lines()
            .map(ToString::to_string)
            .collect()
    }

    /// What it noted, without its process ids.
    fn noted(&self) -> Vec<String> {
        self.journal()
            .iter()
            .map(|line| line.split(' ').next().unwrap_or_default().to_string())
            .collect()
    }

    /// Has the plugin's activation call `operation` from its next start on.
    fn activation_calls(&self, operation: &str) {
        std::fs::write(self.host.root.join("activation"), operation).expect("write");
    }

    /// What serves a stream that nobody has taken an event of yet, and its
    /// consumer.
    fn streaming(&self) -> (ProcessInvocation, Arc<Slow>) {
        let slow = Arc::new(Slow::default());
        let with = ProcessInvocation {
            events: Some(ServiceEventSinkHandle::new(SlowSink(Arc::clone(&slow)))),
            cancellation: Some(ServiceCancellation::new()),
            ..self.with.clone()
        };
        (with, slow)
    }

    fn starts(&self) -> usize {
        self.noted().iter().filter(|line| *line == "start").count()
    }

    fn hanging(&self) -> usize {
        self.host.hanging.load(Ordering::SeqCst)
    }

    fn ended(&self) -> usize {
        self.host.ended.load(Ordering::SeqCst)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.host.root);
    }
}

/// Takes `room` events until it is given more.
#[derive(Default)]
struct Slow {
    state: Mutex<(usize, Vec<u64>, Option<Waker>)>,
}

impl Slow {
    fn make_room(&self, room: usize) {
        let waiting = {
            let mut state = lock(&self.state);
            state.0 += room;
            state.2.take()
        };
        if let Some(waiting) = waiting {
            waiting.wake();
        }
    }

    fn seen(&self) -> Vec<u64> {
        lock(&self.state).1.clone()
    }
}

struct SlowSink(Arc<Slow>);

impl ServiceEventSink for SlowSink {
    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let mut state = lock(&self.0.state);
        if state.0 > 0 {
            return Poll::Ready(Ok(()));
        }
        state.2 = Some(cx.waker().clone());
        Poll::Pending
    }

    fn emit_event(&self, event: ServiceEvent) -> Result<()> {
        let value = decode_service_message(&event.payload)?;
        let mut state = lock(&self.0.state);
        state.0 -= 1;
        state.1.push(value);
        drop(state);
        Ok(())
    }
}

#[test]
fn a_plugin_calls_its_host_and_only_as_it_declared() {
    let fixture = Fixture::new(LONG);
    assert_eq!(fixture.run(&["echo", "42"]).expect("answered"), 42);
    assert_eq!(fixture.run(&["undeclared"]).expect("answered"), 3);
    let refused = fixture.journal().pop().expect("a note");
    assert!(refused.starts_with("capability_denied "), "{refused}");
    assert!(refused.contains("test.undeclared"), "{refused}");
}

/// What it published before is taken too.
#[test]
fn a_handler_that_fails_answers_with_the_reason_and_the_plugin_goes_on() {
    let fixture = Fixture::new(LONG);
    let error = fixture.run(&["fail"]).expect_err("it failed").to_string();
    assert!(error.contains("it failed on purpose"), "{error}");
    assert_eq!(fixture.run(&["answer", "4"]).expect("answered"), 4);
    assert_eq!(fixture.noted(), ["start", "fail", "answer"]);
}

/// The plugin may serve one invocation at a time, and both are served.
#[test]
fn a_call_that_comes_back_to_the_plugin_is_answered() {
    let fixture = Fixture::new(LONG);
    assert_eq!(fixture.run(&["nest"]).expect("answered"), 5);
    assert_eq!(fixture.noted(), ["start", "nest", "answer"]);
}

#[test]
fn calls_of_the_plugins_own_need_it_to_be_active() {
    let fixture = Fixture::new(LONG);
    // The handler reports the refusal as its status.
    assert_eq!(fixture.run(&["background"]).expect("answered"), 1);
    assert_eq!(fixture.noted(), ["start", "background"]);
    assert!(fixture.lifecycle(PROCESS_ACTIVATE_HOOK).is_some());
    assert_eq!(fixture.run(&["background"]).expect("answered"), 9);
    assert!(fixture.lifecycle(PROCESS_DEACTIVATE_HOOK).is_some());
    assert_eq!(fixture.noted().last().expect("a note"), "deactivated");
    assert!(fixture.run(&["answer"]).is_err());
}

#[test]
fn a_cancelled_invocation_ends_with_its_calls_and_the_plugin_goes_on() {
    let fixture = Fixture::new(LONG);
    let cancellation = ServiceCancellation::new();
    let with = ProcessInvocation {
        cancellation: Some(cancellation.clone()),
        ..fixture.with.clone()
    };
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| run(&fixture.worker, &["hang"], &with));
        wait::until("the call", || fixture.hanging() == 1);
        cancellation.cancel();
        let error = waiting.join().expect("no panic").expect_err("cancelled");
        assert!(error.to_string().contains("cancelled"), "{error}");
    });
    wait::until("the end of its call", || fixture.ended() == 1);
    wait::until("the plugin to hear of it", || {
        fixture.noted().contains(&"cancelled".to_string())
    });
    // Cancelled before it was sent, it is not begun.
    assert!(run(&fixture.worker, &["answer"], &with).is_err());
    assert_eq!(fixture.run(&["answer", "7"]).expect("answered"), 7);
    assert_eq!(fixture.noted(), ["start", "hang", "cancelled", "answer"]);
}

#[test]
fn a_plugin_that_dies_during_a_call_fails_what_waits_and_is_replaced() {
    let fixture = Fixture::new(LONG);
    assert!(fixture.lifecycle(PROCESS_ACTIVATE_HOOK).is_some());
    let error = fixture.run(&["die"]).expect_err("it died");
    assert!(
        error.to_string().contains("ended without answering"),
        "{error}"
    );
    wait::until("the end of its call", || fixture.ended() == 1);
    assert_eq!(fixture.run(&["echo", "4"]).expect("answered"), 4);
    let noted = fixture.noted();
    assert_eq!(
        noted,
        ["start", "activated", "die", "start", "activated", "echo"]
    );
}

/// The host may be too busy to begin a call before the plugin that made it is gone. That call is
/// never begun, so nothing of it ends, and whoever waits for the plugin hears at once.
#[test]
fn a_call_that_the_host_had_not_begun_when_its_plugin_died_is_never_begun() {
    let fixture = Fixture::new(LONG);
    let busy = switchy_async::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("a runtime");
    let (release, held) = std::sync::mpsc::channel::<()>();
    let (taken, waiting) = std::sync::mpsc::channel();
    drop(busy.handle().spawn(async move {
        taken.send(()).expect("the test waits");
        let _ = held.recv();
    }));
    waiting.recv().expect("its only thread is taken");
    let mut with = fixture.with.clone();
    with.host.as_mut().expect("a host").runtime = busy.handle();

    let error = run(&fixture.worker, &["die_at_once"], &with).expect_err("it died");
    assert!(
        error.to_string().contains("ended without answering"),
        "{error}"
    );
    drop(release);
    // Whatever waited for the thread was looked at before this.
    let (say, heard) = std::sync::mpsc::channel();
    drop(busy.handle().spawn(async move {
        let _ = say.send(());
    }));
    heard.recv().expect("the thread is free again");
    assert_eq!(fixture.host.streams.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.ended(), 0);
    assert_eq!(fixture.run(&["echo", "4"]).expect("answered"), 4);
}

/// A process that the plugin forked keeps its pipes open, so its end does not show there. Before
/// the plugin is active nothing else looks after it.
#[test]
fn whoever_waits_for_a_plugin_hears_of_its_end_though_its_child_lives_on() {
    for activating in [false, true] {
        let fixture = Fixture::new(SHORT);
        fixture.activation_calls("die-with-a-child");
        let (tell, answer) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let failed = if activating {
                    fixture
                        .worker
                        .invoke(&lifecycle_request(PROCESS_ACTIVATE_HOOK), &fixture.with)
                        .expect_err("it died")
                } else {
                    fixture.run(&["die_with_a_child"]).expect_err("it died")
                };
                let _ = tell.send(failed.to_string());
            });
            let told = answer.recv_timeout(LONG);
            // Lets go of what still waits, so that the test ends.
            if told.is_err() {
                lock(&fixture.worker.0.state)
                    .process
                    .clone()
                    .expect("a process")
                    .stop("the test failed");
            }
            let error = told.expect("whoever waits for the plugin is told");
            assert!(error.contains("ended without answering"), "{error}");
        });
        wait::until("the end of its call", || fixture.ended() == 1);
    }
}

#[test]
fn streams_arrive_whole_and_in_order_both_ways() {
    let fixture = Fixture::new(LONG);
    assert_eq!(fixture.run(&["follow", "100"]).expect("answered"), 100);
    assert_eq!(fixture.run(&["leave"]).expect("answered"), 1);
    wait::until("the end of both calls", || fixture.ended() == 2);

    let slow = Arc::new(Slow::default());
    let with = ProcessInvocation {
        events: Some(ServiceEventSinkHandle::new(SlowSink(Arc::clone(&slow)))),
        ..fixture.with.clone()
    };
    std::thread::scope(|scope| {
        let streaming = scope.spawn(|| run(&fixture.worker, &["stream", "100"], &with));
        for taken in 1..=100 {
            slow.make_room(1);
            wait::until("an event", || slow.seen().len() == taken);
        }
        assert_eq!(streaming.join().expect("no panic").expect("answered"), 0);
    });
    assert_eq!(slow.seen(), (1..=100).collect::<Vec<_>>());
}

#[test]
fn a_plugin_over_a_limit_is_refused_or_replaced() {
    let fixture = Fixture::new(LONG);
    let opened = (PROCESS_RUNTIME_MAX_OPEN_CALLS + 3).to_string();
    assert_eq!(fixture.run(&["calls", &opened]).expect("answered"), 3);
    wait::until("the end of its calls", || {
        // One that the host had not begun yet has no end.
        fixture.ended() == fixture.hanging()
    });

    for (what, why) in [
        ("flood", "more events than its caller can take"),
        ("oversize", "over the size limit"),
    ] {
        // Its consumer takes nothing, and it ends all the same.
        let (with, _slow) = fixture.streaming();
        let error = run(&fixture.worker, &[what], &with).expect_err("it broke the protocol");
        assert!(error.to_string().contains(why), "{error}");
        assert_eq!(fixture.run(&["answer", "1"]).expect("answered"), 1);
    }
}

#[test]
fn a_plugin_that_does_not_answer_in_time_is_replaced() {
    let fixture = Fixture::new(SHORT);
    let error = fixture.run(&["deaf"]).expect_err("no answer in time");
    assert!(
        matches!(error, PluginError::ProcessPluginTimeout { .. }),
        "{error}"
    );
    assert_eq!(fixture.run(&["answer", "2"]).expect("answered"), 2);
    assert_eq!(fixture.noted(), ["start", "deaf", "start", "answer"]);
}

/// Waiting for the host is no silence of the plugin's.
#[test]
fn a_call_may_take_longer_than_the_plugin_may() {
    let fixture = Fixture::new(SHORT);
    let cancellation = ServiceCancellation::new();
    let with = ProcessInvocation {
        cancellation: Some(cancellation.clone()),
        ..fixture.with.clone()
    };
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| run(&fixture.worker, &["hang"], &with));
        wait::until("the call", || fixture.hanging() == 1);
        std::thread::sleep(SHORT + Duration::from_secs(1));
        assert!(!waiting.is_finished());
        cancellation.cancel();
        assert!(waiting.join().expect("no panic").is_err());
    });
    assert_eq!(fixture.run(&["answer", "2"]).expect("answered"), 2);
    assert_eq!(fixture.starts(), 1);
}

/// It is started again for the request, which must not reach it before its
/// activation read what it kept.
#[test]
fn a_restarted_plugin_serves_only_once_it_is_active() {
    let fixture = Fixture::serving(usize::MAX, LONG);
    assert!(fixture.lifecycle(PROCESS_ACTIVATE_HOOK).is_some());
    fixture.activation_calls("gate");
    assert!(fixture.run(&["die"]).is_err());
    std::thread::scope(|scope| {
        let early: Vec<_> = (0..3)
            .map(|_| scope.spawn(|| fixture.run(&["answer", "4"])))
            .collect();
        wait::until("the activation's call", || fixture.hanging() == 1);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!early.iter().any(std::thread::ScopedJoinHandle::is_finished));
        fixture.host.opened.store(true, Ordering::SeqCst);
        for answer in early {
            assert_eq!(answer.join().expect("no panic").expect("answered"), 4);
        }
    });
    assert_eq!(
        fixture.noted(),
        [
            "start",
            "activated",
            "die",
            "start",
            "activated",
            "answer",
            "answer",
            "answer"
        ]
    );
}

/// The activation waits for the call and the call for the activation.
#[test]
fn a_call_that_an_activation_leads_back_to_the_plugin_is_refused() {
    let fixture = Fixture::new(SHORT);
    fixture.activation_calls("call-back");
    assert!(fixture.lifecycle(PROCESS_ACTIVATE_HOOK).is_some());
    let journal = fixture.journal();
    assert!(journal[1].contains("still being activated"), "{journal:?}");
    assert_eq!(fixture.run(&["answer", "4"]).expect("answered"), 4);
    assert_eq!(fixture.starts(), 1);
}

#[test]
fn a_plugin_that_does_not_activate_is_not_kept() {
    let fixture = Fixture::new(LONG);
    fixture.activation_calls("fail");
    let refusal = fixture.lifecycle(PROCESS_ACTIVATE_HOOK).expect("an answer");
    assert!(refused(&refusal).is_some());
    assert!(lock(&fixture.worker.0.state).process.is_none());
}

/// What waited for the activation is not served by a process without one.
#[test]
fn requests_that_waited_for_an_activation_that_failed_are_refused() {
    let fixture = Fixture::serving(usize::MAX, LONG);
    fixture.activation_calls("gate-fail");
    std::thread::scope(|scope| {
        let activation = scope.spawn(|| fixture.lifecycle(PROCESS_ACTIVATE_HOOK));
        wait::until("the activation's call", || fixture.hanging() == 1);
        let early: Vec<_> = (0..3)
            .map(|_| scope.spawn(|| fixture.run(&["answer", "4"])))
            .collect();
        std::thread::sleep(Duration::from_millis(300));
        fixture.host.opened.store(true, Ordering::SeqCst);
        let refusal = activation.join().expect("no panic").expect("an answer");
        assert!(refused(&refusal).is_some());
        for answer in early {
            let error = answer.join().expect("no panic").expect_err("not active");
            assert!(
                matches!(error, PluginError::RejectedBeforeDispatch { .. }),
                "{error}"
            );
        }
    });
    assert_eq!(fixture.noted(), ["start"]);
}

/// Together they take longer than one may.
#[test]
fn handlers_that_queue_for_their_turn_are_not_late() {
    let fixture = Fixture::serving(usize::MAX, SHORT);
    std::thread::scope(|scope| {
        let slow: Vec<_> = (0..3)
            .map(|_| scope.spawn(|| fixture.run(&["work", "2.5"])))
            .collect();
        for answer in slow {
            assert_eq!(answer.join().expect("no panic").expect("answered"), 0);
        }
    });
    assert_eq!(fixture.starts(), 1);
}

#[test]
fn a_handler_that_waits_is_not_late_and_lets_others_run() {
    let fixture = Fixture::new(SHORT);
    let (with, slow) = fixture.streaming();
    slow.make_room(100);
    std::thread::scope(|scope| {
        let idle = scope.spawn(|| run(&fixture.worker, &["idle"], &with));
        wait::until("its event", || slow.seen() == [1]);
        let sleeps = scope.spawn(|| fixture.run(&["sleep", "6"]));
        wait::until("the sleeper", || fixture.noted().contains(&"sleep".into()));
        assert_eq!(fixture.run(&["answer", "4"]).expect("answered"), 4);
        assert_eq!(sleeps.join().expect("no panic").expect("answered"), 0);
        assert!(!idle.is_finished());
        with.cancellation.as_ref().expect("set").cancel();
        assert!(idle.join().expect("no panic").is_err());
    });
    wait::until("the stream to hear of it", || {
        fixture.noted().contains(&"cancelled".to_string())
    });
    assert_eq!(fixture.starts(), 1);
}

/// The one fails that did not get its turn, not the stream and its worker.
#[test]
fn a_stream_that_keeps_the_turn_does_not_end_the_worker() {
    let fixture = Fixture::new(SHORT);
    let (with, slow) = fixture.streaming();
    slow.make_room(100);
    std::thread::scope(|scope| {
        let greedy = scope.spawn(|| run(&fixture.worker, &["greedy"], &with));
        wait::until("its event", || slow.seen() == [1]);
        let error = fixture.run(&["answer"]).expect_err("no turn").to_string();
        assert!(error.contains("did not let this one run"), "{error}");
        assert!(!greedy.is_finished());
        assert_eq!(fixture.noted(), ["start", "greedy"]);
        with.cancellation.as_ref().expect("set").cancel();
        assert!(greedy.join().expect("no panic").is_err());
    });
}

#[test]
fn stopping_reaches_a_stream_whose_consumer_takes_nothing() {
    let fixture = Fixture::new(LONG);
    assert!(fixture.lifecycle(PROCESS_ACTIVATE_HOOK).is_some());
    let (with, _slow) = fixture.streaming();
    std::thread::scope(|scope| {
        let stalled = scope.spawn(|| run(&fixture.worker, &["stream", "100"], &with));
        wait::until("the stream", || fixture.noted().contains(&"stream".into()));
        assert!(fixture.lifecycle(PROCESS_DEACTIVATE_HOOK).is_some());
        assert!(stalled.join().expect("no panic").is_err());
    });
    assert_eq!(fixture.noted().last().expect("a note"), "deactivated");
}

/// It goes on asking for answers it does not read.
#[test]
fn a_plugin_that_does_not_read_does_not_fill_the_host() {
    let fixture = Fixture::new(SHORT);
    std::thread::scope(|scope| {
        let deaf = scope.spawn(|| fixture.run(&["unread"]));
        let waiting = || {
            let link = lock(&fixture.worker.0.state)
                .process
                .as_ref()
                .map(|process| Arc::clone(&process.link))?;
            Some(lock(&link.backlog.state).bytes)
        };
        wait::until("the bound", || {
            waiting().is_some_and(|bytes| bytes > MAX_BACKLOG_BYTES)
        });
        // The answers of the calls that were open then still come.
        wait::until("it to stay", || {
            let before = waiting();
            std::thread::sleep(Duration::from_millis(300));
            before.is_some() && before == waiting()
        });
        let most = MAX_BACKLOG_BYTES
            + (PROCESS_RUNTIME_MAX_OPEN_CALLS + 1) * PROCESS_RUNTIME_MAX_FRAME_BYTES;
        assert!(waiting().is_none_or(|bytes| bytes <= most));
        assert!(deaf.join().expect("no panic").is_err());
    });
    assert_eq!(fixture.run(&["answer", "4"]).expect("answered"), 4);
}

/// A stream has no time limit of its own.
#[test]
fn an_active_plugin_that_does_not_read_is_replaced_though_it_only_streams() {
    let fixture = Fixture::new(SHORT);
    assert!(fixture.lifecycle(PROCESS_ACTIVATE_HOOK).is_some());
    let (with, _slow) = fixture.streaming();
    assert!(run(&fixture.worker, &["unread"], &with).is_err());
    wait::until("the next one", || {
        fixture.noted() == ["start", "activated", "unread", "start", "activated"]
    });
}
