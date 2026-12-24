//! Reports a wait that takes unusually long, while it is still waiting.
//!
//! The host's waits end on events and give up only after a hang guard of
//! minutes. Until then nothing else tells why a program was not restored.
use std::time::{Duration, Instant};

/// Far longer than an idle host takes; a loaded one may still finish.
const SLOW: Duration = Duration::from_secs(5);

pub(super) struct SlowWait {
    since: Instant,
    reported: bool,
}

impl SlowWait {
    pub(super) fn new() -> Self {
        Self {
            since: Instant::now(),
            reported: false,
        }
    }

    /// Log once that `peer` has been waiting for `waiting_for` for a while.
    pub(super) fn note(&mut self, peer: u32, waiting_for: &str) {
        if self.due(Instant::now()) {
            switchy_log::warn!(
                peer,
                waiting_for,
                "application or shell still waiting for its restoration host"
            );
        }
    }

    fn due(&mut self, now: Instant) -> bool {
        let due = !self.reported && now.saturating_duration_since(self.since) >= SLOW;
        self.reported |= due;
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_wait_is_reported_once() {
        let mut wait = SlowWait::new();
        let since = wait.since;
        assert!(!wait.due(since + SLOW / 2));
        assert!(wait.due(since + SLOW));
        assert!(!wait.due(since + SLOW * 3));
    }
}
