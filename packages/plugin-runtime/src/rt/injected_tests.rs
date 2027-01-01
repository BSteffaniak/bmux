//! `switchy_async`'s executor of a dynamic plugin ([`HostExecutor`]) over the
//! exact dynamic boundary (`PlugRtV1` host table + plugin-side client)
//! in-process: what a dynamic plugin's `switchy_async` tasks, blocking jobs,
//! timers and clock reads become.
use super::guest::Client;
use super::host::PlugRtHost;
use super::injected::HostExecutor;
use crate::background::BackgroundTasks;
use bmux_test_support::wait::HANG_GUARD;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

fn executor(shim: bool) -> (&'static PlugRtHost, HostExecutor) {
    let host = PlugRtHost::new(switchy_async::runtime::Handle::current(), "test.injected");
    host.assume_fingerprint_match(!shim);
    let client = unsafe { Client::adopt(host.table()) }.expect("valid host table");
    let client = if shim {
        client.with_waker_shim()
    } else {
        client
    };
    let client: &'static Client = Box::leak(Box::new(client));
    (host, HostExecutor::new(client))
}

/// Sets its flag when dropped, proving the host released a future.
struct DropFlag(Arc<AtomicBool>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

async fn spawned_tasks_run_on_the_host_and_wake(shim: bool) {
    let (_host, executor) = executor(shim);
    let (sender, receiver) = switchy_async::sync::oneshot::channel::<u32>();
    let (done, finished) = switchy_async::sync::oneshot::channel::<u32>();
    let handle = executor.spawn_future(async move {
        let value = receiver.await.unwrap();
        done.send(value + 1).unwrap();
    });
    switchy_async::task::yield_now().await;
    assert!(!handle.is_finished(), "waits for its wake");
    sender.send(41).unwrap();
    assert_eq!(finished.await.unwrap(), 42);
    handle.await.unwrap();
}

#[switchy_async::test]
async fn spawned_tasks_run_on_the_host_and_wake_through_rust_wakers() {
    spawned_tasks_run_on_the_host_and_wake(false).await;
}

#[switchy_async::test]
async fn spawned_tasks_run_on_the_host_and_wake_through_the_waker_shim() {
    spawned_tasks_run_on_the_host_and_wake(true).await;
}

/// A host abort drops the task through the plugin, which `switchy_async`
/// reports to the task's handle as a cancellation.
#[switchy_async::test]
async fn aborted_tasks_are_dropped_through_the_plugin() {
    let (_host, executor) = executor(false);
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = DropFlag(dropped.clone());
    let handle = executor.spawn_future(async move {
        let _flag = flag;
        std::future::pending::<()>().await;
    });
    switchy_async::task::yield_now().await;
    assert!(!dropped.load(Ordering::SeqCst));
    handle.abort();
    let error = handle.await.unwrap_err();
    assert!(error.is_cancelled(), "{error}");
    assert!(dropped.load(Ordering::SeqCst));
}

/// Tasks run inside the scope they were spawned from, but the scope does not
/// own them: its teardown neither aborts them nor refuses new ones, as a
/// bundled build's `switchy_async` tasks (plain runtime tasks) are not.
#[switchy_async::test]
async fn tasks_run_in_their_scope_without_joining_it() {
    let (host, executor) = executor(true);
    let tasks = BackgroundTasks::new();
    host.bind_scope(21, tasks.clone());
    let (sender, receiver) = switchy_async::sync::oneshot::channel::<()>();
    let (scope_sender, scope) = switchy_async::sync::oneshot::channel::<u64>();
    let handle = {
        let _scope = super::enter_instance(21);
        executor.spawn_future(async move {
            scope_sender.send(super::current_instance()).unwrap();
            receiver.await.unwrap();
        })
    };
    assert_eq!(scope.await.unwrap(), 21);
    assert!(tasks.pending_names().is_empty(), "not admitted");
    tasks.shutdown(HANG_GUARD).await.unwrap();
    assert!(!handle.is_finished(), "teardown leaves it running");
    sender.send(()).unwrap();
    handle.await.unwrap();
    // A closed scope still runs new tasks spawned from it.
    let late = {
        let _scope = super::enter_instance(21);
        executor.spawn_future(async {})
    };
    late.await.unwrap();
    host.unbind_scope(21);
}

#[switchy_async::test]
async fn blocking_jobs_run_on_the_hosts_blocking_pool() {
    let (_host, executor) = executor(false);
    let caller = std::thread::current().id();
    let (sender, receiver) = switchy_async::sync::oneshot::channel();
    let handle = executor.spawn_job(move || {
        std::thread::sleep(Duration::from_millis(5));
        sender.send(std::thread::current().id()).unwrap();
    });
    let thread = receiver.await.unwrap();
    assert_ne!(thread, caller, "blocking work leaves the calling thread");
    handle.await.unwrap();
}

#[switchy_async::test]
async fn the_clock_is_the_hosts() {
    let (_host, executor) = executor(false);
    let host_start = switchy_async::time::Instant::now();
    let start = executor.now();
    switchy_async::time::sleep(Duration::from_millis(20)).await;
    let elapsed = executor.now().duration_since(start);
    let host_elapsed = host_start.elapsed();
    assert!(elapsed >= Duration::from_millis(20), "{elapsed:?}");
    // Both read the host's runtime clock: the image's elapsed time is within
    // the host's, read around it.
    assert!(elapsed <= host_elapsed, "{elapsed:?} > {host_elapsed:?}");
    assert!(executor.now() >= start + elapsed, "monotonic");
}

#[switchy_async::test]
async fn timers_fire_reset_and_map_their_deadlines() {
    // Pending checks use deadlines far beyond any scheduling stall of a
    // loaded machine; only the "fires" halves wait on short real ones.
    const FAR: Duration = Duration::from_secs(10);
    const SOON: Duration = Duration::from_millis(20);
    let (_host, executor) = executor(true);
    let start = executor.now();
    let far = start + FAR;
    let mut timer = executor.timer(far);
    // Host clock nanos round-trip a `std::time::Instant` exactly.
    assert_eq!(timer.deadline(), far);
    let waker = std::task::Waker::noop();
    assert!(
        timer
            .poll_elapsed(&mut std::task::Context::from_waker(waker))
            .is_pending()
    );
    // Reset nearer: it fires then.
    let soon = executor.now() + SOON;
    timer.reset(soon);
    assert_eq!(timer.deadline(), soon);
    std::future::poll_fn(|cx| timer.poll_elapsed(cx)).await;
    assert!(executor.now() >= soon);

    // Reset into the future after firing: pending again until then.
    let later = executor.now() + FAR;
    timer.reset(later);
    assert_eq!(timer.deadline(), later);
    assert!(
        timer
            .poll_elapsed(&mut std::task::Context::from_waker(waker))
            .is_pending()
    );
    let soon = executor.now() + SOON;
    timer.reset(soon);
    std::future::poll_fn(|cx| timer.poll_elapsed(cx)).await;
    assert!(executor.now() >= soon);

    // A deadline already passed (even before the clock mapping was taken)
    // fires at once.
    let past = Instant::now()
        .checked_sub(Duration::from_secs(3600))
        .unwrap_or(start);
    let mut expired = executor.timer(past);
    // A simulated timer asks for a second poll first.
    #[cfg(feature = "simulator")]
    let _ = expired.poll_elapsed(&mut std::task::Context::from_waker(waker));
    assert!(
        expired
            .poll_elapsed(&mut std::task::Context::from_waker(waker))
            .is_ready()
    );
}
