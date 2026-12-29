//! When a failed presentation is tried again, and when its renderer is rebuilt.
use std::time::{Duration, Instant};

/// How often a failed presentation is tried again before its renderer is rebuilt.
pub(super) const PRESENT_RETRIES: u8 = 3;
/// The wait before the first retry; each later one waits twice as long.
const FIRST_RETRY: Duration = Duration::from_millis(50);
/// The wait after the first rebuild that did not help, and how often it doubles.
const FIRST_REBUILD: Duration = Duration::from_millis(250);
const REBUILD_DOUBLINGS: u32 = 4;

/// How long to wait before rebuilding the renderer again after `attempts` rebuilds that showed
/// no frame: doubling from a quarter second, at most four seconds.
pub(super) fn recovery_delay(attempts: u32) -> Duration {
    FIRST_REBUILD * (1 << attempts.saturating_sub(1).min(REBUILD_DOUBLINGS))
}

/// When a renderer that keeps failing is rebuilt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rebuild {
    Now,
    After(Duration),
    /// A rebuild is waiting already.
    Waiting,
}

/// When to rebuild a renderer whose presentation fails, after `attempts` rebuilds that showed no
/// frame. The first is tried at once; a rebuild may succeed and still not help, so those after
/// it wait as after a failed one.
pub(super) fn next_rebuild(attempts: u32, waiting: bool) -> Rebuild {
    match (waiting, attempts) {
        (true, _) => Rebuild::Waiting,
        (false, 0) => Rebuild::Now,
        (false, attempts) => Rebuild::After(recovery_delay(attempts)),
    }
}

/// What a window does at a new size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NewSize {
    /// Nothing can be drawn: the attachment is told so.
    Suspend,
    /// Lay out and draw at the new size.
    Draw,
    /// Its renderer waits to be rebuilt, which takes the size it finds then.
    AwaitRebuild,
}

/// What follows a resize. A window whose renderer waits to be rebuilt (`rebuilding`) stays
/// active: suspended, nothing would rebuild it and it would never be drawn again.
pub(super) const fn after_resize(empty: bool, renderer: bool, rebuilding: bool) -> NewSize {
    match (empty, renderer, rebuilding) {
        (true, _, _) | (false, false, false) => NewSize::Suspend,
        (false, true, _) => NewSize::Draw,
        (false, false, true) => NewSize::AwaitRebuild,
    }
}

/// The retries left for the current presentation, and when the next one is due.
#[derive(Default)]
pub(super) struct RetryBudget {
    pub(super) attempts: u8,
    pub(super) due: Option<Instant>,
}

impl RetryBudget {
    pub(super) fn schedule(&mut self, now: Instant) -> Option<Duration> {
        if self.due.is_some() {
            return Some(Duration::ZERO);
        }
        if self.attempts >= PRESENT_RETRIES {
            return None;
        }
        let delay = FIRST_RETRY * (1 << self.attempts);
        self.attempts += 1;
        self.due = Some(now + delay);
        Some(delay)
    }

    pub(super) fn take_due(&mut self, now: Instant) -> bool {
        if self.due.is_some_and(|due| now >= due) {
            self.due = None;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_rebuilds_back_off_to_a_few_seconds() {
        assert_eq!(recovery_delay(1), Duration::from_millis(250));
        assert_eq!(recovery_delay(2), Duration::from_millis(500));
        assert_eq!(recovery_delay(5), Duration::from_secs(4));
        assert_eq!(recovery_delay(50), Duration::from_secs(4));
    }

    /// Rebuilds that succeed but never lead to a frame, for a night.
    #[test]
    fn rebuilds_that_do_not_help_back_off_too() {
        assert_eq!(next_rebuild(0, false), Rebuild::Now);
        assert_eq!(next_rebuild(3, true), Rebuild::Waiting);
        let night = Duration::from_secs(8 * 60 * 60);
        let (mut at, mut rebuilds) = (Duration::ZERO, 0);
        while at < night {
            match next_rebuild(rebuilds, false) {
                Rebuild::Now => {}
                Rebuild::After(delay) => at += delay,
                Rebuild::Waiting => panic!("nothing waits"),
            }
            rebuilds += 1;
        }
        assert!(u64::from(rebuilds) <= night.as_secs() / 4 + 5, "{rebuilds}");
    }

    /// A window resized while its renderer waits to be rebuilt goes on waiting for it, and one
    /// without an area does when it has one again.
    #[test]
    fn a_resize_does_not_give_up_a_waiting_rebuild() {
        assert_eq!(after_resize(false, false, true), NewSize::AwaitRebuild);
        assert_eq!(after_resize(true, false, true), NewSize::Suspend);
        assert_eq!(after_resize(false, true, false), NewSize::Draw);
        assert_eq!(after_resize(true, true, false), NewSize::Suspend);
        assert_eq!(after_resize(false, false, false), NewSize::Suspend);
    }

    #[test]
    fn retry_budget_is_backed_off_bounded_and_never_due_early() {
        let now = Instant::now();
        let mut budget = RetryBudget::default();
        for millis in [50, 100, 200] {
            let delay = Duration::from_millis(millis);
            assert_eq!(budget.schedule(now), Some(delay));
            assert!(!budget.take_due(now));
            assert!(budget.take_due(now + delay));
            assert!(!budget.take_due(now + delay));
        }
        assert_eq!(budget.schedule(now), None);
    }
}
