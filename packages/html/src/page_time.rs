//! What time it is in a document: how long it has been there.
//!
//! By default only the host tells ([`crate::Document::tick`]), so that what a document does is the
//! same each time. Where it is [live](crate::NetworkHooks::live_time), it goes on by itself, also
//! while a script runs: scripts measure with it how long they have been at something, and give way
//! to what else there is. A host that does not want to wait for what is due later goes there.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A document's time.
#[derive(Debug)]
pub struct PageTime {
    /// When the document began, if its time goes on by itself.
    began: Option<Instant>,
    /// How much of it did not pass, but was skipped, in nanoseconds. (Otherwise, all of it.)
    skipped: AtomicU64,
}

impl PageTime {
    pub fn new(is_live: bool) -> Self {
        Self {
            // simulation-safe: only documents whose host asks for it have it.
            began: is_live.then(Instant::now),
            skipped: AtomicU64::new(0),
        }
    }

    #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
    pub const fn is_live(&self) -> bool {
        self.began.is_some()
    }

    pub fn now(&self) -> Duration {
        let passed = self.began.map_or(Duration::ZERO, |began| began.elapsed());
        passed + Duration::from_nanos(self.skipped.load(Ordering::Relaxed))
    }

    /// Goes to `time`, unless it is past already. What time it is then.
    pub fn reach(&self, time: Duration) -> Duration {
        let missing = time.saturating_sub(self.now());
        let missing = u64::try_from(missing.as_nanos()).unwrap_or(u64::MAX);
        self.skipped.fetch_add(missing, Ordering::Relaxed);
        self.now()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_is_told_or_goes_on() {
        let second = Duration::from_secs(1);
        let told = PageTime::new(false);
        assert_eq!(told.reach(second), second);
        assert_eq!(told.reach(second / 2), second);
        assert_eq!(told.now(), second);
        let live = PageTime::new(true);
        let first = live.now();
        assert!(live.reach(second) >= second);
        assert!(live.now() >= second && first < second);
    }
}
