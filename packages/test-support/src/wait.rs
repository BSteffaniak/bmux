//! Waiting on a condition in a test.
//!
//! A test waits for the event or state it is about to assert, never for a
//! fixed time. These helpers poll a condition until it holds; their deadline,
//! [`HANG_GUARD`], only turns a hang into a failure and is far beyond any
//! realistic time on a loaded machine, so it never decides an outcome.

use std::future::Future;
use std::time::{Duration, Instant};

/// How long a wait may take before the test fails as hung. The same bound as
/// the CLI integration tests' request hang guard.
pub const HANG_GUARD: Duration = Duration::from_secs(120);

/// How long [`until`] sleeps between checks. Only the CPU spent polling
/// depends on it, never the outcome.
pub const POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Whether wall-clock budgets are enforced: only in a dedicated performance
/// run (`BMUX_ENFORCE_LATENCY_BUDGETS=1`). Elsewhere a test reports its
/// timing and asserts only what does not depend on the machine's speed.
#[must_use]
pub fn enforce_latency_budgets() -> bool {
    std::env::var_os("BMUX_ENFORCE_LATENCY_BUDGETS").is_some_and(|value| value == "1")
}

/// Fails when `elapsed` exceeds `budget` in a performance run
/// ([`enforce_latency_budgets`]); otherwise only reports it.
///
/// # Panics
///
/// Panics, naming `what`, when budgets are enforced and `elapsed > budget`.
pub fn latency_budget(what: &str, elapsed: Duration, budget: Duration) {
    eprintln!("{what}: {elapsed:?} (budget {budget:?})");
    if enforce_latency_budgets() {
        assert!(
            elapsed <= budget,
            "{what} took {elapsed:?}, over its {budget:?} budget"
        );
    }
}

/// Blocks until `ready` returns `true`.
///
/// # Panics
///
/// Panics, naming `what`, when `ready` has not held within [`HANG_GUARD`].
pub fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + HANG_GUARD;
    while !ready() {
        assert!(Instant::now() < deadline, "hung waiting for {what}");
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Waits until `ready` returns `true`, awaiting `pause()` between checks.
///
/// `pause` is the caller's runtime sleep (for example
/// `|| switchy_async::time::sleep(POLL_INTERVAL)`), so this crate needs no
/// async runtime of its own.
///
/// # Panics
///
/// Panics, naming `what`, when `ready` has not held within [`HANG_GUARD`].
pub async fn until_async<P, F>(what: &str, mut ready: impl FnMut() -> bool, mut pause: P)
where
    P: FnMut() -> F,
    F: Future<Output = ()>,
{
    let deadline = Instant::now() + HANG_GUARD;
    while !ready() {
        assert!(Instant::now() < deadline, "hung waiting for {what}");
        pause().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn until_returns_once_another_thread_sets_the_condition() {
        let flag = Arc::new(AtomicBool::new(false));
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let setter = {
            let flag = Arc::clone(&flag);
            std::thread::spawn(move || {
                gate.recv().unwrap();
                flag.store(true, Ordering::SeqCst);
            })
        };
        let mut checks = 0;
        until("the flag", || {
            checks += 1;
            if checks == 3 {
                go.send(()).unwrap();
            }
            flag.load(Ordering::SeqCst)
        });
        setter.join().unwrap();
        assert!(checks >= 3);
    }

    #[test]
    fn until_async_pauses_between_checks() {
        let mut pauses = 0;
        let mut checks = 0;
        {
            let future = std::pin::pin!(until_async(
                "the third check",
                || {
                    checks += 1;
                    checks == 3
                },
                || {
                    pauses += 1;
                    std::future::ready(())
                },
            ));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(future.poll(&mut cx).is_ready());
        }
        assert_eq!((checks, pauses), (3, 2));
    }
}
