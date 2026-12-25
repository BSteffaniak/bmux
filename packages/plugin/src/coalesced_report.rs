//! Coalesce many synchronous "something changed" signals into reports sent
//! one at a time.
//!
//! A plugin that tells another plugin its state changed (on a hot path, from
//! synchronous code) wraps the asynchronous report in a [`CoalescedReport`]
//! and calls [`CoalescedReport::signal`] at every change. At most one report
//! is in flight; signals that arrive while it runs are folded into exactly
//! one more report after it, so the receiver always hears of the last
//! change, within one report's round trip. A failed report is dropped: the
//! next signal reports again. Reports run on the host runtime captured when
//! the report was made, so a signal from a plugin's own thread still
//! reports.
use std::future::Future;
use std::pin::Pin;
use switchy_thread::sync::Arc;
use switchy_thread::sync::atomic::{AtomicBool, Ordering};

type Report = dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync;

struct State {
    /// A change was signalled since the running report started.
    pending: AtomicBool,
    /// A report task owns the loop.
    running: AtomicBool,
    report: Box<Report>,
    name: &'static str,
    /// The host runtime reachable where the report was made.
    runtime: Option<bmux_plugin_runtime::rt::RuntimeContext>,
}

/// Reports changes one at a time, folding the ones that arrive meanwhile.
#[derive(Clone)]
pub struct CoalescedReport(Arc<State>);

impl std::fmt::Debug for CoalescedReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CoalescedReport")
            .field("name", &self.0.name)
            .finish_non_exhaustive()
    }
}

/// Clears `running` when the report task ends, or when it never starts
/// (its spawn was refused and the future dropped).
struct Running(Arc<State>);
impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::Release);
    }
}

impl CoalescedReport {
    /// `report` sends one report; `name` names its task.
    #[must_use]
    pub fn new<F, Fut>(name: &'static str, report: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        Self(Arc::new(State {
            pending: AtomicBool::new(false),
            running: AtomicBool::new(false),
            report: Box::new(move || Box::pin(report())),
            name,
            runtime: bmux_plugin_runtime::rt::RuntimeContext::capture(),
        }))
    }

    /// Something changed: report it, now or after the report in flight.
    /// Without a reachable host runtime nothing is reported.
    pub fn signal(&self) {
        self.0.pending.store(true, Ordering::Release);
        let _runtime = (!bmux_plugin_runtime::rt::runtime_available())
            .then(|| {
                self.0
                    .runtime
                    .as_ref()
                    .map(bmux_plugin_runtime::rt::RuntimeContext::enter)
            })
            .flatten();
        if !bmux_plugin_runtime::rt::runtime_available()
            || self.0.running.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let running = Running(Arc::clone(&self.0));
        drop(bmux_plugin_runtime::rt::spawn_named(
            self.0.name,
            async move {
                let state = Arc::clone(&running.0);
                loop {
                    if !state.pending.swap(false, Ordering::AcqRel) {
                        break;
                    }
                    (state.report)().await;
                }
                drop(running);
                // A signal between the last check and the release above found
                // the loop still running; report it now.
                if state.pending.load(Ordering::Acquire) {
                    Self(state).signal();
                }
            },
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[switchy_async::test]
    async fn signals_during_a_report_fold_into_one_more() {
        let reports = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(switchy_async::sync::Semaphore::new(0));
        let report = {
            let (reports, gate) = (Arc::clone(&reports), Arc::clone(&gate));
            CoalescedReport::new("test-report", move || {
                let (reports, gate) = (Arc::clone(&reports), Arc::clone(&gate));
                async move {
                    gate.acquire().await.unwrap().forget();
                    reports.fetch_add(1, Ordering::SeqCst);
                }
            })
        };
        report.signal();
        // Let the first report start and wait on the gate.
        while report.0.pending.load(Ordering::SeqCst) {
            switchy_async::task::yield_now().await;
        }
        // Three signals while the first report waits fold into one more.
        for _ in 0..3 {
            report.signal();
        }
        gate.add_permits(10);
        for _ in 0..200 {
            if reports.load(Ordering::SeqCst) == 2 && !report.0.running.load(Ordering::SeqCst) {
                break;
            }
            switchy_async::task::yield_now().await;
        }
        assert_eq!(reports.load(Ordering::SeqCst), 2);
        report.signal();
        for _ in 0..200 {
            if reports.load(Ordering::SeqCst) == 3 {
                break;
            }
            switchy_async::task::yield_now().await;
        }
        assert_eq!(reports.load(Ordering::SeqCst), 3);
    }
}
