//! The same behaviors through the bundled facade and through the exact
//! dynamic boundary (`PlugRtV1` host table + plugin-side client) in-process.
use super::guest::Client;
use super::host::PlugRtHost;
use crate::background::BackgroundTasks;
use bmux_test_support::wait::{HANG_GUARD, POLL_INTERVAL, until_async};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

/// Waits until `ready` holds, pausing on the test runtime between checks.
async fn eventually(what: &str, ready: impl FnMut() -> bool) {
    until_async(what, ready, || switchy_async::time::sleep(POLL_INTERVAL)).await;
}

/// Sets its flag when dropped, proving which side released a future.
struct DropFlag(Arc<AtomicBool>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Counts polls so tests can prove progress came from wakes, not repolling.
struct Counted<F> {
    polls: Arc<AtomicUsize>,
    future: Pin<Box<F>>,
}
impl<F: Future> Future for Counted<F> {
    type Output = F::Output;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        self.future.as_mut().poll(cx)
    }
}
fn counted<F: Future>(future: F) -> (Arc<AtomicUsize>, Counted<F>) {
    let polls = Arc::new(AtomicUsize::new(0));
    (
        polls.clone(),
        Counted {
            polls,
            future: Box::pin(future),
        },
    )
}

fn dynamic(shim: bool) -> (&'static PlugRtHost, &'static Client) {
    let host = PlugRtHost::new(switchy_async::runtime::Handle::current(), "test.plug-rt");
    host.assume_fingerprint_match(!shim);
    let client = unsafe { Client::adopt(host.table()) }.expect("valid host table");
    let client = if shim {
        client.with_waker_shim()
    } else {
        client
    };
    (host, Box::leak(Box::new(client)))
}

// ---- Bundled ----------------------------------------------------------------

#[switchy_async::test]
async fn bundled_sleeps_past_the_clock_range_wait_for_a_far_future() {
    let sleep = super::time::sleep(Duration::MAX);
    assert!(!sleep.is_elapsed());
    assert!(sleep.deadline() > super::time::Instant::now() + Duration::from_secs(86_400));
    assert_eq!(
        super::time::timeout(Duration::MAX, async { 1 }).await,
        Ok(1)
    );
}

#[switchy_async::test]
async fn bundled_timers_in_a_scope_run_on_its_virtual_clock() {
    const HOUR: Duration = Duration::from_secs(3_600);
    let clock = super::clock::VirtualClock::new();
    let tasks = BackgroundTasks::new().with_clock(Some(clock.clone()));
    let slept = switchy_async::task::spawn(tasks.scoped(async {
        let start = super::time::Instant::now();
        super::time::sleep(HOUR).await;
        let mut interval = super::time::interval(HOUR);
        interval.tick().await;
        interval.tick().await;
        start.elapsed()
    }));
    for _ in 0..2 {
        switchy_async::time::timeout(HANG_GUARD, clock.wait_for_timers(1))
            .await
            .unwrap();
        assert_eq!(clock.advance_to_next(), Some(HOUR));
    }
    assert_eq!(
        switchy_async::time::timeout(HANG_GUARD, slept)
            .await
            .unwrap()
            .unwrap(),
        2 * HOUR
    );
    // Outside the scope the real clock runs.
    assert!(super::time::Instant::now().elapsed() < HOUR);
}

#[switchy_async::test]
async fn bundled_spawn_timer_and_wake_without_repolling() {
    let tasks = BackgroundTasks::new();
    let (sender, receiver) = switchy_async::sync::oneshot::channel::<u32>();
    let (polls, future) = counted(async move { receiver.await.unwrap() + 1 });
    let handle = {
        let _scope = tasks.enter();
        super::spawn_named("waiter", future)
    };
    super::time::sleep(Duration::from_millis(20)).await;
    let idle = polls.load(Ordering::SeqCst);
    assert!(idle <= 1, "an idle task is not repolled: {idle} polls");
    sender.send(41).unwrap();
    assert_eq!(handle.await.unwrap(), 42);
    assert!(polls.load(Ordering::SeqCst) <= 2);
    tasks.shutdown(HANG_GUARD).await.unwrap();
}

#[switchy_async::test]
async fn bundled_teardown_aborts_raw_tasks_and_closes_admission() {
    let tasks = BackgroundTasks::new();
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = DropFlag(dropped.clone());
    let handle = {
        let _scope = tasks.enter();
        super::spawn_named("forever", async move {
            let _flag = flag;
            std::future::pending::<()>().await;
        })
    };
    tasks.shutdown(HANG_GUARD).await.unwrap();
    assert!(dropped.load(Ordering::SeqCst), "aborted future was dropped");
    assert!(handle.await.unwrap_err().is_cancelled());
    let late = {
        let _scope = tasks.enter();
        super::spawn(async {})
    };
    assert!(late.await.unwrap_err().is_closed());
}

#[switchy_async::test]
async fn bundled_panics_are_contained_and_blocking_jobs_are_owned() {
    let tasks = BackgroundTasks::new();
    let _scope = tasks.enter();
    // A simulated runtime does not catch a task's panic: it ends the run.
    #[cfg(not(feature = "simulator"))]
    {
        let panicked = super::spawn(async { panic!("plugin bug") });
        assert!(panicked.await.unwrap_err().is_panic());
    }
    let (release, gate) = switchy_thread::sync::mpsc::channel::<()>();
    let job = super::spawn_blocking_named("io", move || gate.recv().is_ok());
    assert_eq!(tasks.blocking_names(), vec!["io".to_string()]);
    release.send(()).unwrap();
    assert!(job.await.unwrap());
    let deadline = switchy_async::time::Instant::now() + HANG_GUARD;
    tasks.shutdown_until(deadline, None).await.unwrap();
    assert!(tasks.blocking_names().is_empty());
}

// ---- Dynamic boundary -------------------------------------------------------

async fn dynamic_spawn_timer_and_wake(shim: bool) {
    let (host, client) = dynamic(shim);
    let tasks = BackgroundTasks::new();
    host.bind_scope(7, tasks.clone());
    let (sender, receiver) = switchy_async::sync::oneshot::channel::<u32>();
    let (polls, future) = counted(async move {
        let started = client.now();
        client
            .sleep_until(started + Duration::from_millis(10))
            .await;
        assert!(client.now() >= started + Duration::from_millis(10));
        receiver.await.unwrap() + 1
    });
    let handle = client.spawn(7, "waiter", future);
    switchy_async::time::sleep(Duration::from_millis(40)).await;
    // A simulated timer is polled again at each step of its clock.
    #[cfg(feature = "simulator")]
    drop(polls);
    #[cfg(not(feature = "simulator"))]
    {
        let idle = polls.load(Ordering::SeqCst);
        assert!(
            idle <= 2,
            "timer and idle wait are wake driven: {idle} polls"
        );
    }
    sender.send(41).unwrap();
    assert_eq!(handle.await.unwrap(), 42);
    #[cfg(not(feature = "simulator"))]
    assert!(polls.load(Ordering::SeqCst) <= 3);
    tasks.shutdown(HANG_GUARD).await.unwrap();
    host.unbind_scope(7);
}

#[switchy_async::test]
async fn dynamic_spawn_timer_and_wake_pass_through_wakers() {
    dynamic_spawn_timer_and_wake(false).await;
}

#[switchy_async::test]
async fn dynamic_spawn_timer_and_wake_through_waker_shim() {
    dynamic_spawn_timer_and_wake(true).await;
}

#[switchy_async::test]
async fn dynamic_teardown_drops_futures_through_the_plugin() {
    let (host, client) = dynamic(false);
    let tasks = BackgroundTasks::new();
    host.bind_scope(9, tasks.clone());
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = DropFlag(dropped.clone());
    let handle = client.spawn(9, "forever", async move {
        let _flag = flag;
        std::future::pending::<()>().await;
    });
    switchy_async::task::yield_now().await;
    assert_eq!(tasks.pending_names(), vec!["forever".to_string()]);
    tasks.shutdown(HANG_GUARD).await.unwrap();
    assert!(dropped.load(Ordering::SeqCst));
    assert!(handle.await.unwrap_err().is_cancelled());
    // Stopped admitting: the plugin side observes a typed closed error.
    assert!(
        client
            .spawn(9, "late", async {})
            .await
            .unwrap_err()
            .is_closed()
    );
    host.unbind_scope(9);
    assert!(
        client
            .spawn(9, "gone", async {})
            .await
            .unwrap_err()
            .is_closed()
    );
}

#[switchy_async::test]
async fn dynamic_abort_panic_and_blocking() {
    let (host, client) = dynamic(true);
    let tasks = BackgroundTasks::new();
    host.bind_scope(3, tasks.clone());
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = DropFlag(dropped.clone());
    let aborted = client.spawn(3, "aborted", async move {
        let _flag = flag;
        std::future::pending::<()>().await;
    });
    aborted.abort();
    assert!(aborted.await.unwrap_err().is_cancelled());
    assert!(dropped.load(Ordering::SeqCst));
    let panicked = client.spawn(3, "panics", async { panic!("plugin bug") });
    assert!(panicked.await.unwrap_err().is_panic());
    let job = client.spawn_blocking(3, "io", || 7);
    assert_eq!(job.await.unwrap(), 7);
    let job = client.spawn_blocking(3, "io-panic", || -> u8 { panic!("blocking bug") });
    assert!(job.await.unwrap_err().is_panic());
    // The host is unaffected and still serves the scope.
    assert_eq!(client.spawn(3, "after", async { 5 }).await.unwrap(), 5);
    tasks.shutdown(HANG_GUARD).await.unwrap();
}

#[switchy_async::test]
async fn closing_scope_refuses_plugin_work_but_runs_operation_owned_jobs() {
    let (host, client) = dynamic(false);
    let tasks = BackgroundTasks::new();
    host.bind_scope(13, tasks.clone());
    tasks.cancel().unwrap();
    // Plugin-initiated work is refused once teardown began...
    assert!(
        client
            .spawn_blocking(13, "late", || 1)
            .await
            .unwrap_err()
            .is_closed()
    );
    assert!(
        client
            .spawn(13, "late", async {})
            .await
            .unwrap_err()
            .is_closed()
    );
    // ...but blocking work a host operation awaits (a synchronous author
    // callback of the host's own deactivation) still runs, inside the scope.
    let scope = client
        .spawn_blocking_for_operation(13, "deactivate-callback", super::scope::current_remote)
        .await
        .unwrap();
    assert_eq!(scope, 13);
    // Bundled: same contract.
    let bundled = {
        let _scope = tasks.enter();
        super::spawn_blocking_for_operation("deactivate-callback", || 2)
    };
    assert_eq!(bundled.await.unwrap(), 2);
    host.unbind_scope(13);
}

#[switchy_async::test]
async fn dynamic_nested_spawns_inherit_the_scope() {
    let (host, client) = dynamic(false);
    let tasks = BackgroundTasks::new();
    host.bind_scope(11, tasks.clone());
    let inner = client.spawn(11, "outer", async move {
        // Inside a plugin task the entered scope is the instance handle.
        let scope = super::scope::current_remote();
        client.spawn(scope, "inner", async move { scope }).await
    });
    assert_eq!(inner.await.unwrap().unwrap(), 11);
    tasks.shutdown(HANG_GUARD).await.unwrap();
}

std::thread_local! {
    /// What the registrations of the test below entered on this thread, in order.
    static ENTERED: std::cell::RefCell<Vec<&'static str>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Shows its name in `ENTERED` while it lives. It must be the last one there when it goes.
struct Shown(&'static str);
impl Shown {
    fn enter(name: &'static str) -> Box<dyn std::any::Any> {
        ENTERED.with_borrow_mut(|entered| entered.push(name));
        Box::new(Self(name))
    }
}
impl Drop for Shown {
    fn drop(&mut self) {
        let last = ENTERED.with_borrow_mut(Vec::pop);
        assert_eq!(last, Some(self.0), "left in reverse order");
    }
}

#[switchy_async::test]
async fn an_image_enters_its_own_context_with_every_scope() {
    fn entered() -> Vec<&'static str> {
        // Other tests of this process may enter scopes meanwhile, but on their own threads.
        ENTERED.with_borrow(Clone::clone)
    }
    let (host, client) = dynamic(false);
    let tasks = BackgroundTasks::new();
    host.bind_scope(17, tasks.clone());

    let outer = super::enter_with_scopes(|| Shown::enter("outer"));
    let inner = super::enter_with_scopes(|| Shown::enter("inner"));
    // A task has it at each poll, wherever the host polls it, and so has a blocking job.
    let seen = client.spawn(17, "task", async move {
        let first = entered();
        switchy_async::task::yield_now().await;
        (first, entered())
    });
    let both = vec!["outer", "inner"];
    assert_eq!(seen.await.unwrap(), (both.clone(), both.clone()));
    let job = client.spawn_blocking(17, "job", entered);
    assert_eq!(job.await.unwrap(), both);
    {
        let _scope = super::enter_instance(17);
        assert_eq!(entered(), both);
    }
    assert!(entered().is_empty(), "nothing stays when the scope is left");

    // The guards need not end in order, and a scope keeps what it entered.
    {
        let _scope = super::enter_instance(17);
        drop(outer);
        assert_eq!(entered(), both);
    }
    let job = client.spawn_blocking(17, "job", entered);
    assert_eq!(job.await.unwrap(), ["inner"]);
    drop(inner);
    let job = client.spawn_blocking(17, "job", entered);
    assert!(job.await.unwrap().is_empty());
    tasks.shutdown(HANG_GUARD).await.unwrap();
    host.unbind_scope(17);
}

#[test]
fn install_refuses_bundled_builds_and_reports_identity() {
    let mut guest = super::abi::PlugRtGuestV1 {
        size: 0,
        abi_version: 0,
        build_fingerprint: [0; 32],
        panic_unwind: 0,
    };
    let status = unsafe { super::guest::install(std::ptr::null(), &raw mut guest) };
    assert_eq!(status, super::abi::RT_UNSUPPORTED);
    assert_eq!(guest.abi_version, super::abi::PLUG_RT_ABI_VERSION);
    assert_eq!(guest.build_fingerprint, super::abi::BUILD_FINGERPRINT);
    assert_eq!(guest.panic_unwind, 1);
}

// ---- Serialized activation events ------------------------------------------

type FakeChannels = std::sync::Mutex<
    std::collections::HashMap<String, switchy_async::sync::broadcast::Sender<Vec<u8>>>,
>;

/// A host event port over one broadcast channel per kind.
#[derive(Default)]
struct FakeEvents {
    channels: FakeChannels,
}
impl super::events::ScopeEvents for FakeEvents {
    fn register(
        &self,
        kind: &str,
        _schema: &str,
        _state: bool,
        _initial: &[u8],
    ) -> Result<(), super::events::EventPortError> {
        self.channels
            .lock()
            .unwrap()
            .insert(kind.into(), switchy_async::sync::broadcast::channel(8).0);
        Ok(())
    }
    fn publish(
        &self,
        kind: &str,
        _schema: Option<&str>,
        payload: &[u8],
    ) -> Result<(), super::events::EventPortError> {
        let channels = self.channels.lock().unwrap();
        let channel = channels
            .get(kind)
            .ok_or(super::events::EventPortError::NotRegistered)?;
        let _ = channel.send(payload.to_vec());
        Ok(())
    }
    fn subscribe(
        &self,
        kind: &str,
        schema: Option<&str>,
        _mode: super::events::SubscribeMode,
    ) -> Result<Box<dyn super::events::EventStream>, super::events::EventPortError> {
        if schema == Some("other") {
            return Err(super::events::EventPortError::SchemaMismatch);
        }
        let channels = self.channels.lock().unwrap();
        let channel = channels
            .get(kind)
            .ok_or(super::events::EventPortError::NotRegistered)?;
        Ok(super::events::broadcast_stream(channel.subscribe(), Some))
    }
}

#[switchy_async::test]
async fn dynamic_events_publish_subscribe_with_wakes_and_release_with_the_scope() {
    let (host, client) = dynamic(true);
    let events = client.events(21);
    // No port bound yet: an explicit unsupported error, never a fallback.
    assert_eq!(
        events.register("k", "json", false, b"").unwrap_err(),
        super::events::EventPortError::Unsupported
    );
    // The plugin can tell, as a bundled plugin sees no bus.
    assert!(!client.scope_events_bound(21));
    host.bind_scope_events(21, Arc::new(FakeEvents::default()));
    assert!(client.scope_events_bound(21));
    assert!(!client.scope_events_bound(22));
    events.register("k", "json", false, b"").unwrap();
    // Refusals keep their meaning across the boundary.
    assert_eq!(
        events.publish("missing", None, b"{}").unwrap_err(),
        super::events::EventPortError::NotRegistered
    );
    assert_eq!(
        events
            .subscribe("k", Some("other"), super::events::SubscribeMode::Broadcast)
            .unwrap_err(),
        super::events::EventPortError::SchemaMismatch
    );
    let mut subscription = events
        .subscribe("k", Some("json"), super::events::SubscribeMode::Broadcast)
        .unwrap();
    assert_eq!(host.event_subscription_count(), 1);
    // The plugin waits with its waker; a publish wakes it, nothing repolls.
    let (polls, next) = counted(async move {
        let first = subscription.next().await;
        let second = subscription.next().await;
        (first, second, subscription)
    });
    let waiter = switchy_async::task::spawn(next);
    switchy_async::time::sleep(Duration::from_millis(20)).await;
    assert!(polls.load(Ordering::SeqCst) <= 1);
    events.publish("k", None, b"{\"n\":1}").unwrap();
    // Larger than the plugin's initial buffer: retained and copied after growth.
    let large = vec![b'x'; 10_000];
    events.publish("k", Some("json"), &large).unwrap();
    let (first, second, mut subscription) = waiter.await.unwrap();
    assert_eq!(first.as_deref(), Some(&b"{\"n\":1}"[..]));
    assert_eq!(second.as_deref(), Some(&large[..]));
    // Teardown releases the scope's subscriptions; the stream then ends.
    host.unbind_scope(21);
    assert!(!client.scope_events_bound(21));
    assert_eq!(host.event_subscription_count(), 0);
    assert_eq!(subscription.next().await, None);
    assert_eq!(
        events.register("k", "json", false, b"").unwrap_err(),
        super::events::EventPortError::Unsupported
    );
}

// ---- Asynchronous host service calls ---------------------------------------

/// Echoes the request after the host releases it, recording host futures
/// that were dropped before completing.
struct EchoPorts {
    release: Arc<switchy_async::sync::Notify>,
    cancelled: Arc<AtomicUsize>,
}
impl super::services::PortServices for EchoPorts {
    fn call(&self, port: u64, request: Vec<u8>) -> super::services::ServiceOutcome {
        let release = Arc::clone(&self.release);
        let cancelled = Arc::clone(&self.cancelled);
        Box::pin(async move {
            struct Unfinished(Arc<AtomicUsize>, bool);
            impl Drop for Unfinished {
                fn drop(&mut self) {
                    if !self.1 {
                        self.0.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
            let mut guard = Unfinished(cancelled, false);
            release.notified().await;
            guard.1 = true;
            let mut reply = port.to_le_bytes().to_vec();
            reply.extend_from_slice(&request);
            reply
        })
    }
}

#[switchy_async::test]
async fn dynamic_service_calls_wake_on_completion_cancel_and_close_with_the_scope() {
    let (host, client) = dynamic(false);
    let tasks = BackgroundTasks::new();
    host.bind_scope(31, tasks.clone());
    // No resolver installed: an explicit refusal, never a fallback.
    assert!(client.service_call(31, 1, b"x").await.is_err());
    let release = Arc::new(switchy_async::sync::Notify::new());
    let cancelled = Arc::new(AtomicUsize::new(0));
    host.set_port_services(Arc::new(EchoPorts {
        release: Arc::clone(&release),
        cancelled: Arc::clone(&cancelled),
    }));
    // Completion wakes the plugin; the outcome may exceed its first buffer.
    let large = vec![b'y'; 10_000];
    let (polls, call) = counted(client.service_call(31, 7, &large));
    let waiter = switchy_async::task::spawn(call);
    switchy_async::time::sleep(Duration::from_millis(20)).await;
    assert!(
        polls.load(Ordering::SeqCst) <= 1,
        "pending call is not repolled"
    );
    release.notify_one();
    let reply = waiter.await.unwrap().unwrap();
    assert_eq!(&reply[..8], &7_u64.to_le_bytes());
    assert_eq!(&reply[8..], &large[..]);
    assert_eq!(host.service_call_count(), 0);
    // Dropping the plugin future cancels the call: the host future drops.
    let call = client.service_call(31, 8, b"never");
    switchy_async::task::yield_now().await;
    drop(call);
    eventually("the dropped call's host future to be cancelled", || {
        cancelled.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert_eq!(cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(host.service_call_count(), 0);
    // A call in flight at teardown is aborted with the scope.
    let pending = client.service_call(31, 9, b"teardown");
    // Let the host task start the call before teardown aborts it.
    switchy_async::task::yield_now().await;
    tasks.shutdown(HANG_GUARD).await.unwrap();
    assert_eq!(cancelled.load(Ordering::SeqCst), 2);
    host.unbind_scope(31);
    assert!(pending.await.is_err());
    // Closed scope: refused before any host work.
    assert!(client.service_call(31, 10, b"late").await.is_err());
}

/// Streams `request[0]` frames (`0..n`), then echoes the request as the
/// outcome; with `request[1] == 1` it waits for `release` first and counts
/// futures dropped before finishing.
struct StreamPorts {
    release: Arc<switchy_async::sync::Notify>,
    cancelled: Arc<AtomicUsize>,
    refusals: Arc<std::sync::Mutex<Vec<super::services::StreamRefused>>>,
}
impl super::services::PortServices for StreamPorts {
    fn call(&self, _port: u64, _request: Vec<u8>) -> super::services::ServiceOutcome {
        Box::pin(async { Vec::new() })
    }
    fn stream(
        &self,
        _port: u64,
        request: Vec<u8>,
        events: super::services::StreamEvents,
    ) -> Option<super::services::ServiceOutcome> {
        let release = Arc::clone(&self.release);
        let cancelled = Arc::clone(&self.cancelled);
        let refusals = Arc::clone(&self.refusals);
        Some(Box::pin(async move {
            struct Unfinished(Arc<AtomicUsize>, bool);
            impl Drop for Unfinished {
                fn drop(&mut self) {
                    if !self.1 {
                        self.0.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
            let mut guard = Unfinished(cancelled, false);
            for frame in 0..request[0] {
                if let Err(refused) = events.push(vec![frame; 3000]) {
                    refusals.lock().unwrap().push(refused);
                    break;
                }
            }
            if request[1] == 1 {
                release.notified().await;
            }
            guard.1 = true;
            request
        }))
    }
}

#[switchy_async::test]
async fn dynamic_streams_deliver_frames_in_order_within_credit_then_the_outcome() {
    use super::services::{StreamItem, StreamRefused};
    let (host, client) = dynamic(true);
    let tasks = BackgroundTasks::new();
    host.bind_scope(51, tasks.clone());
    // No resolver: refused, never a unary fallback.
    assert!(
        client
            .service_stream(51, 1, &[1, 0], 4)
            .next()
            .await
            .is_err()
    );
    let release = Arc::new(switchy_async::sync::Notify::new());
    let cancelled = Arc::new(AtomicUsize::new(0));
    let refusals = Arc::new(std::sync::Mutex::new(Vec::new()));
    host.set_port_services(Arc::new(StreamPorts {
        release: Arc::clone(&release),
        cancelled: Arc::clone(&cancelled),
        refusals: Arc::clone(&refusals),
    }));

    // Frames (each larger than the first buffer) arrive in order, then the
    // terminal outcome; the host then releases the stream.
    let mut stream = client.service_stream(51, 1, &[3, 0], 8);
    for expected in 0..3 {
        assert_eq!(
            stream.next().await.unwrap(),
            StreamItem::Event(vec![expected; 3000])
        );
    }
    assert_eq!(
        stream.next().await.unwrap(),
        StreamItem::Terminal(vec![3, 0])
    );
    assert_eq!(host.service_stream_count(), 0);
    assert!(refusals.lock().unwrap().is_empty());

    // A provider outrunning the credit window is refused, not buffered.
    let mut stream = client.service_stream(51, 1, &[5, 0], 2);
    assert_eq!(
        stream.next().await.unwrap(),
        StreamItem::Event(vec![0; 3000])
    );
    assert_eq!(
        stream.next().await.unwrap(),
        StreamItem::Event(vec![1; 3000])
    );
    assert_eq!(
        stream.next().await.unwrap(),
        StreamItem::Terminal(vec![5, 0])
    );
    assert_eq!(
        *refusals.lock().unwrap(),
        vec![StreamRefused::NoCredit { window: 2 }]
    );

    // A waiting consumer is woken by the host, not repolled.
    let (polls, next) = counted(async move {
        let mut stream = client.service_stream(51, 1, &[0, 1], 8);
        stream.next().await
    });
    let waiter = switchy_async::task::spawn(next);
    switchy_async::time::sleep(Duration::from_millis(20)).await;
    assert!(
        polls.load(Ordering::SeqCst) <= 1,
        "a pending stream is not repolled"
    );
    release.notify_one();
    assert_eq!(
        waiter.await.unwrap().unwrap(),
        StreamItem::Terminal(vec![0, 1])
    );

    // Dropping the plugin side cancels the host future.
    let mut stream = client.service_stream(51, 1, &[0, 1], 8);
    let pending = switchy_async::time::timeout(Duration::from_millis(20), stream.next()).await;
    assert!(pending.is_err(), "still running");
    drop(stream);
    eventually("the dropped stream's host future to be cancelled", || {
        cancelled.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert_eq!(cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(host.service_stream_count(), 0);

    // Teardown closes a stream still in flight.
    let mut stream = client.service_stream(51, 1, &[0, 1], 8);
    switchy_async::task::yield_now().await;
    host.unbind_scope(51);
    assert!(stream.next().await.is_err());
    tasks.shutdown(HANG_GUARD).await.unwrap();
    assert_eq!(cancelled.load(Ordering::SeqCst), 2);
    assert!(
        client
            .service_stream(51, 1, &[0, 0], 8)
            .next()
            .await
            .is_err()
    );
}

/// Streams `FRAMES` frames of `FRAME` bytes, awaiting the consumer's
/// credit before each, and records the most frames and bytes it ever saw
/// queued; counts a provider whose credit wait ended with the stream.
struct CreditPorts {
    peak: Arc<std::sync::Mutex<(usize, usize)>>,
    ended: Arc<AtomicUsize>,
}
const CREDIT_FRAMES: usize = 3000;
const CREDIT_FRAME: usize = 1024;
impl super::services::PortServices for CreditPorts {
    fn call(&self, _port: u64, _request: Vec<u8>) -> super::services::ServiceOutcome {
        Box::pin(async { Vec::new() })
    }
    fn stream(
        &self,
        _port: u64,
        request: Vec<u8>,
        events: super::services::StreamEvents,
    ) -> Option<super::services::ServiceOutcome> {
        let peak = Arc::clone(&self.peak);
        let ended = Arc::clone(&self.ended);
        Some(Box::pin(async move {
            /// Counts a provider that did not finish: its wait ended with
            /// the stream (refused, or its future dropped by the host).
            struct Unfinished(Arc<AtomicUsize>, bool);
            impl Drop for Unfinished {
                fn drop(&mut self) {
                    if !self.1 {
                        self.0.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
            let mut guard = Unfinished(ended, false);
            for frame in 0..CREDIT_FRAMES {
                if std::future::poll_fn(|cx| events.poll_credit(cx))
                    .await
                    .is_err()
                {
                    return Vec::new();
                }
                let byte = u8::try_from(frame % 251).unwrap();
                events.push(vec![byte; CREDIT_FRAME]).unwrap();
                let queued = events.queued();
                let mut peak = peak.lock().unwrap();
                *peak = (peak.0.max(queued.0), peak.1.max(queued.1));
            }
            guard.1 = true;
            request
        }))
    }
}

#[switchy_async::test]
async fn credit_paced_streams_run_past_any_count_within_one_window() {
    use super::services::StreamItem;
    let (host, client) = dynamic(true);
    let tasks = BackgroundTasks::new();
    host.bind_scope(52, tasks.clone());
    let peak = Arc::new(std::sync::Mutex::new((0, 0)));
    let ended = Arc::new(AtomicUsize::new(0));
    host.set_port_services(Arc::new(CreditPorts {
        peak: Arc::clone(&peak),
        ended: Arc::clone(&ended),
    }));

    // A slow consumer with a window of 4: the provider waits on its credit
    // instead of failing, every frame arrives in order, and no more than the
    // window was ever queued (well past 1024 frames and 1 MiB in all).
    let mut stream = client.service_stream(52, 1, &[7], 4);
    for frame in 0..CREDIT_FRAMES {
        if frame.is_multiple_of(500) {
            switchy_async::time::sleep(Duration::from_millis(5)).await;
        }
        let byte = u8::try_from(frame % 251).unwrap();
        assert_eq!(
            stream.next().await.unwrap(),
            StreamItem::Event(vec![byte; CREDIT_FRAME])
        );
    }
    assert_eq!(stream.next().await.unwrap(), StreamItem::Terminal(vec![7]));
    let (frames, bytes) = *peak.lock().unwrap();
    assert!(
        frames <= 4 && bytes <= 4 * CREDIT_FRAME,
        "{frames} frames, {bytes} bytes"
    );

    // A consumer that stops taking frames and goes away ends the provider's
    // credit wait promptly (the stream closes; nothing polls on a timer).
    let mut stream = client.service_stream(52, 1, &[8], 2);
    assert!(matches!(stream.next().await.unwrap(), StreamItem::Event(_)));
    drop(stream);
    eventually("the provider's credit wait to end with the stream", || {
        ended.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(host.service_stream_count(), 0);
    tasks.shutdown(HANG_GUARD).await.unwrap();
}

/// Serves `echo`: one event frame carrying the request, then the request
/// reversed as the outcome.
struct EchoScope;
impl super::services::ScopeServices for EchoScope {
    fn provides(&self, name: &str) -> bool {
        name == "echo"
    }
    fn open(
        &self,
        name: &str,
        request: Vec<u8>,
        events: super::services::StreamEvents,
    ) -> Option<super::services::ServiceOutcome> {
        (name == "echo").then(|| -> super::services::ServiceOutcome {
            Box::pin(async move {
                let _ = events.push(request.clone());
                request.into_iter().rev().collect()
            })
        })
    }
}

#[switchy_async::test]
async fn dynamic_scope_services_serve_only_their_scope_and_release_with_it() {
    use super::services::StreamItem;
    let (host, client) = dynamic(true);
    let tasks = BackgroundTasks::new();
    host.bind_scope(61, tasks.clone());
    host.bind_scope(62, BackgroundTasks::new());
    // Nothing bound yet: refused synchronously.
    assert!(!client.scope_service_provided(61, "echo"));
    let refused = client.scope_service_open(61, "echo", &[1], 4);
    assert!(refused.refused().is_some());

    host.bind_scope_services(61, "echo", Arc::new(EchoScope));
    assert!(client.scope_service_provided(61, "echo"));
    assert!(!client.scope_service_provided(61, "other"));
    // Another scope's activation was bound nothing.
    assert!(!client.scope_service_provided(62, "echo"));
    assert!(
        client
            .scope_service_open(62, "echo", &[1], 4)
            .refused()
            .is_some()
    );
    assert!(
        client
            .scope_service_open(61, "other", &[1], 4)
            .refused()
            .is_some()
    );

    let mut call = client.scope_service_open(61, "echo", &[1, 2, 3], 4);
    assert!(call.refused().is_none());
    assert_eq!(call.next().await.unwrap(), StreamItem::Event(vec![1, 2, 3]));
    assert_eq!(
        call.next().await.unwrap(),
        StreamItem::Terminal(vec![3, 2, 1])
    );
    assert_eq!(host.service_stream_count(), 0);

    // Unbinding the scope releases its services.
    host.unbind_scope(61);
    assert!(!client.scope_service_provided(61, "echo"));
    assert!(
        client
            .scope_service_open(61, "echo", &[1], 4)
            .refused()
            .is_some()
    );
    tasks.shutdown(HANG_GUARD).await.unwrap();
}

/// Serves `other`, answering with a fixed byte.
struct OtherScope(u8);
impl super::services::ScopeServices for OtherScope {
    fn provides(&self, name: &str) -> bool {
        name == "other"
    }
    fn open(
        &self,
        name: &str,
        _: Vec<u8>,
        _: super::services::StreamEvents,
    ) -> Option<super::services::ServiceOutcome> {
        let byte = self.0;
        (name == "other")
            .then(|| -> super::services::ServiceOutcome { Box::pin(async move { vec![byte] }) })
    }
}

/// Services bound under different keys serve side by side; binding under a
/// key already bound replaces only that key's services.
#[switchy_async::test]
async fn dynamic_scope_services_under_distinct_keys_coexist() {
    use super::services::StreamItem;
    let (host, client) = dynamic(true);
    let tasks = BackgroundTasks::new();
    host.bind_scope(63, tasks.clone());
    host.bind_scope_services(63, "echo", Arc::new(EchoScope));
    host.bind_scope_services(63, "other", Arc::new(OtherScope(1)));
    assert!(client.scope_service_provided(63, "echo"));
    assert!(client.scope_service_provided(63, "other"));
    host.bind_scope_services(63, "other", Arc::new(OtherScope(2)));
    let mut call = client.scope_service_open(63, "other", &[], 4);
    assert_eq!(call.next().await.unwrap(), StreamItem::Terminal(vec![2]));
    let mut call = client.scope_service_open(63, "echo", &[7], 4);
    assert_eq!(call.next().await.unwrap(), StreamItem::Event(vec![7]));
    host.unbind_scope(63);
    assert!(!client.scope_service_provided(63, "echo"));
    assert!(!client.scope_service_provided(63, "other"));
    tasks.shutdown(HANG_GUARD).await.unwrap();
}

/// An activation's cooperative tasks belong to the plugin-side owner that
/// cancels them at deactivation: the host's drain, which runs before
/// deactivation, must not abort them, yet they run inside the instance scope.
#[switchy_async::test]
async fn dynamic_owned_tasks_survive_the_host_drain_inside_the_scope() {
    let (host, client) = dynamic(false);
    let tasks = BackgroundTasks::new();
    host.bind_scope(13, tasks.clone());
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = DropFlag(dropped.clone());
    let (release, released) = switchy_async::sync::oneshot::channel::<()>();
    let handle = client.spawn_owned(13, "cooperative", async move {
        let _flag = flag;
        let scope = super::scope::current_remote();
        released.await.unwrap();
        scope
    });
    switchy_async::time::sleep(Duration::from_millis(20)).await;
    assert!(
        tasks.pending_names().is_empty(),
        "owned work is not admitted into the host scope"
    );
    tasks.shutdown(HANG_GUARD).await.unwrap();
    assert!(
        !dropped.load(Ordering::SeqCst),
        "the host drain left owned work to its owner"
    );
    release.send(()).unwrap();
    assert_eq!(
        handle.await.unwrap(),
        13,
        "owned work runs inside the scope"
    );
    host.unbind_scope(13);
}

// ---- Pinning across the boundary --------------------------------------------

/// How a [`PinWitness`] behaves once it has been polled.
#[derive(Clone, Copy)]
enum Ending {
    /// Stay pending until the host drops the task.
    Pending,
    /// Complete on the second poll.
    Ready,
    /// Panic on the second poll.
    Panic,
}

type DropSite = Arc<std::sync::Mutex<Option<(usize, usize)>>>;

/// Records where it was first polled and where it was dropped. A polled
/// future must be dropped in place: intrusive waiter lists, such as the one
/// in Tokio's `Notify`, hold its address until its destructor unlinks it.
struct PinWitness {
    ending: Ending,
    polled_at: Option<usize>,
    /// Set on the first poll, so a test can wait for the host to pin it.
    polled: Arc<AtomicBool>,
    dropped: DropSite,
    _pinned: std::marker::PhantomPinned,
}
impl Future for PinWitness {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // SAFETY: nothing is moved out; only plain fields are written.
        let this = unsafe { self.get_unchecked_mut() };
        let address = std::ptr::from_mut(this) as usize;
        if this.polled_at.is_none() {
            this.polled_at = Some(address);
            this.polled.store(true, Ordering::SeqCst);
            if !matches!(this.ending, Ending::Pending) {
                cx.waker().wake_by_ref();
            }
            return Poll::Pending;
        }
        match this.ending {
            Ending::Pending => Poll::Pending,
            Ending::Ready => Poll::Ready(()),
            Ending::Panic => panic!("plugin bug after pinning"),
        }
    }
}
impl Drop for PinWitness {
    fn drop(&mut self) {
        if let Some(polled_at) = self.polled_at {
            let address = std::ptr::from_mut(self) as usize;
            *self.dropped.lock().unwrap() = Some((polled_at, address));
        }
    }
}

async fn dynamic_futures_are_dropped_where_they_were_polled(ending: Ending) {
    let (host, client) = dynamic(false);
    let tasks = BackgroundTasks::new();
    host.bind_scope(11, tasks.clone());
    let dropped = DropSite::default();
    let polled = Arc::new(AtomicBool::new(false));
    let handle = client.spawn(
        11,
        "pinned",
        PinWitness {
            ending,
            polled_at: None,
            polled: Arc::clone(&polled),
            dropped: dropped.clone(),
            _pinned: std::marker::PhantomPinned,
        },
    );
    if matches!(ending, Ending::Pending) {
        // Let the host poll it (and so pin it) before cancelling it.
        eventually("the host to poll the future", || {
            polled.load(Ordering::SeqCst)
        })
        .await;
        handle.abort();
    }
    drop(handle.await);
    // Wait for the drop itself, not only the join outcome.
    let (polled_at, dropped_at) = switchy_async::time::timeout(HANG_GUARD, async {
        loop {
            if let Some(sites) = *dropped.lock().unwrap() {
                return sites;
            }
            switchy_async::task::yield_now().await;
        }
    })
    .await
    .expect("the plugin future is dropped");
    assert_eq!(
        polled_at, dropped_at,
        "a polled plugin future was moved before it was dropped"
    );
    tasks.shutdown(HANG_GUARD).await.unwrap();
    host.unbind_scope(11);
}

#[switchy_async::test]
async fn dynamic_cancelled_futures_are_dropped_in_place() {
    dynamic_futures_are_dropped_where_they_were_polled(Ending::Pending).await;
}

#[switchy_async::test]
async fn dynamic_completed_futures_are_dropped_in_place() {
    dynamic_futures_are_dropped_where_they_were_polled(Ending::Ready).await;
}

#[switchy_async::test]
async fn dynamic_panicked_futures_are_dropped_in_place() {
    dynamic_futures_are_dropped_where_they_were_polled(Ending::Panic).await;
}

/// Serves `feed`: hands its event sender to the test, so a host thread can
/// push into it, and stays open until the plugin cancels.
#[cfg(not(feature = "simulator"))]
struct FeedScope(std::sync::Mutex<Option<std::sync::mpsc::Sender<super::services::StreamEvents>>>);
#[cfg(not(feature = "simulator"))]
impl super::services::ScopeServices for FeedScope {
    fn provides(&self, name: &str) -> bool {
        name == "feed"
    }
    fn open(
        &self,
        _: &str,
        _: Vec<u8>,
        events: super::services::StreamEvents,
    ) -> Option<super::services::ServiceOutcome> {
        self.0.lock().unwrap().take()?.send(events).ok()?;
        Some(Box::pin(std::future::pending()))
    }
}

/// A host thread pushing into a stream whose consumer holds no credit waits
/// until the plugin takes a frame, drops nothing, and is released with an
/// error when the plugin ends the stream.
//
// Not in simulator builds: a blocked push parks a real thread.
#[cfg(not(feature = "simulator"))]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocking_pushes_wait_for_credit_and_end_with_the_stream() {
    use super::services::{StreamItem, StreamRefused};
    let (host, client) = dynamic(true);
    let tasks = BackgroundTasks::new();
    host.bind_scope(64, tasks.clone());
    let (sender, receiver) = std::sync::mpsc::channel();
    host.bind_scope_services(
        64,
        "feed",
        Arc::new(FeedScope(std::sync::Mutex::new(Some(sender)))),
    );
    let mut call = client.scope_service_open(64, "feed", &[], 2);
    let events = receiver.recv().unwrap();
    let pushed = Arc::new(AtomicUsize::new(0));
    let producer = {
        let pushed = Arc::clone(&pushed);
        std::thread::spawn(move || {
            for frame in 0..5_u8 {
                if events.push_blocking(vec![frame]).is_err() {
                    return Err(frame);
                }
                pushed.fetch_add(1, Ordering::SeqCst);
            }
            // The window is full again: this push waits until the stream ends.
            events.push_blocking(vec![9]).map_err(|refused| {
                assert_eq!(refused, StreamRefused::Closed);
                9
            })
        })
    };
    // Two frames fit the window; the third push waits for credit.
    while pushed.load(Ordering::SeqCst) < 2 {
        std::thread::yield_now();
    }
    switchy_async::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(pushed.load(Ordering::SeqCst), 2);
    for expected in 0..3_u8 {
        assert_eq!(
            call.next().await.unwrap(),
            StreamItem::Event(vec![expected])
        );
    }
    while pushed.load(Ordering::SeqCst) < 5 {
        std::thread::yield_now();
    }
    // Frames 3 and 4 fill the window again; the sixth push waits until the
    // plugin ends the stream.
    switchy_async::time::sleep(Duration::from_millis(50)).await;
    assert!(!producer.is_finished());
    drop(call);
    assert_eq!(producer.join().unwrap(), Err(9));
    host.unbind_scope(64);
    tasks.shutdown(HANG_GUARD).await.unwrap();
}
