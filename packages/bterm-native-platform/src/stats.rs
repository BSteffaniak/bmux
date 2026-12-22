//! What the native event loop did, for idle and latency diagnostics.
//!
//! [`LoopStats`] counts event-loop iterations, application wakes and redraws since the
//! process started (one window per process, so process-wide counters). Reading them costs
//! a few atomic loads; counting costs one relaxed increment per event. A window whose
//! terminal is idle should barely count.
//!
//! [`take_key_trace`] hands the application the latency trace of the key it is being given
//! (`bmux_perf_telemetry::trace`): the platform starts one when a key arrives, only while
//! `BMUX_LATENCY_TRACE` is set.

use std::sync::atomic::{AtomicU64, Ordering};

use bmux_perf_telemetry::trace::{KeyTrace, KeyTraceSlot};

static ITERATIONS: AtomicU64 = AtomicU64::new(0);
static WINDOW_EVENTS: AtomicU64 = AtomicU64::new(0);
static WAKES: AtomicU64 = AtomicU64::new(0);
static REDRAWS: AtomicU64 = AtomicU64::new(0);
static KEY_TRACE: KeyTraceSlot = KeyTraceSlot::new();

/// Cumulative event-loop counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoopStats {
    /// Times the loop ran out of events and was about to wait: one per wakeup that did
    /// any work.
    pub iterations: u64,
    /// Window events delivered (input, resize, focus, redraw and the rest).
    pub window_events: u64,
    /// Application wakes ([`crate::PlatformProxy::wake`]) delivered.
    pub wakes: u64,
    /// Redraw requests delivered (OS exposure or the application's own).
    pub redraws: u64,
}

impl LoopStats {
    /// The counts since `earlier`.
    #[must_use]
    pub const fn since(self, earlier: Self) -> Self {
        Self {
            iterations: self.iterations.saturating_sub(earlier.iterations),
            window_events: self.window_events.saturating_sub(earlier.window_events),
            wakes: self.wakes.saturating_sub(earlier.wakes),
            redraws: self.redraws.saturating_sub(earlier.redraws),
        }
    }
}

/// The counters now.
#[must_use]
pub fn loop_stats() -> LoopStats {
    LoopStats {
        iterations: ITERATIONS.load(Ordering::Relaxed),
        window_events: WINDOW_EVENTS.load(Ordering::Relaxed),
        wakes: WAKES.load(Ordering::Relaxed),
        redraws: REDRAWS.load(Ordering::Relaxed),
    }
}

pub(crate) fn count_iteration() {
    ITERATIONS.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn count_window_event(redraw: bool) {
    WINDOW_EVENTS.fetch_add(1, Ordering::Relaxed);
    if redraw {
        REDRAWS.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn count_wake() {
    WAKES.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn set_key_trace(trace: Option<KeyTrace>) {
    KEY_TRACE.set(trace);
}

/// The latency trace of the key input being dispatched now, if it is traced. Take it while
/// handling that [`crate::PlatformEvent::Input`] (it is replaced by the next key).
#[must_use]
pub fn take_key_trace() -> Option<KeyTrace> {
    KEY_TRACE.take()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_advance_and_subtract() {
        let before = loop_stats();
        count_iteration();
        count_window_event(true);
        count_window_event(false);
        count_wake();
        let delta = loop_stats().since(before);
        // Other tests may count concurrently: at least ours.
        assert!(delta.iterations >= 1);
        assert!(delta.window_events >= 2);
        assert!(delta.redraws >= 1);
        assert!(delta.wakes >= 1);
    }
}
