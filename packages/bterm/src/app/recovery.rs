//! When a failed presentation is tried again, and when its renderer is rebuilt.
use std::time::{Duration, Instant};

/// How often a failed presentation is tried again before its renderer is rebuilt.
pub(super) const PRESENT_RETRIES: u8 = 3;
/// The wait before the first retry; each later one waits twice as long.
const FIRST_RETRY: Duration = Duration::from_millis(50);
/// The wait after the first failed rebuild, and how often it doubles.
const FIRST_REBUILD: Duration = Duration::from_millis(250);
const REBUILD_DOUBLINGS: u32 = 4;

/// How long to wait before rebuilding the renderer again after `attempts` failed rebuilds:
/// doubling from a quarter second, at most four seconds.
pub(super) fn recovery_delay(attempts: u32) -> Duration {
    FIRST_REBUILD * (1 << attempts.saturating_sub(1).min(REBUILD_DOUBLINGS))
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
