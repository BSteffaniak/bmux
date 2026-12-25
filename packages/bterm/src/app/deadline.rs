//! Moments the window must be woken for.
use std::time::Instant;

/// Something the window does once a moment is reached.
///
/// The platform keeps a single wake, the earliest asked for, and forgets it when it comes. A
/// wake asked for once is therefore lost when an earlier one takes its place, so every pass
/// of the window asks again until the moment is reached.
#[derive(Debug, Default)]
pub(super) struct Deadline(Option<Instant>);

impl Deadline {
    pub(super) fn set(&mut self, at: Instant) {
        self.0 = Some(at);
    }

    pub(super) fn clear(&mut self) {
        self.0 = None;
    }

    pub(super) const fn is_set(&self) -> bool {
        self.0.is_some()
    }

    /// Whether the moment is reached at `now`, which ends the deadline. Until then, asks
    /// `wake` for it.
    pub(super) fn reached(&mut self, now: Instant, wake: impl FnOnce(Instant)) -> bool {
        match self.0 {
            Some(at) if now >= at => {
                self.0 = None;
                true
            }
            Some(at) => {
                wake(at);
                false
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Duration;

    /// The platform's only wake, as `bterm_native_platform` keeps it.
    #[derive(Default)]
    struct Platform(Cell<Option<Instant>>);

    impl Platform {
        fn wake_at(&self, at: Instant) {
            let earliest = self.0.get().map_or(at, |existing| existing.min(at));
            self.0.set(Some(earliest));
        }
    }

    /// A bell rings while output arrives, whose frame asks for a wake of its own first: with
    /// the platform's wakes alone and nothing else happening, the flash still ends on time.
    #[test]
    fn an_earlier_wake_does_not_lose_a_later_deadline() {
        let start = Instant::now();
        let platform = Platform::default();
        let mut flash = Deadline::default();
        platform.wake_at(start + Duration::from_millis(16));
        flash.set(start + crate::alerts::VISUAL_BELL);
        assert!(!flash.reached(start, |at| platform.wake_at(at)));
        let ended = loop {
            let now = platform.0.take().expect("a wake is still to come");
            if flash.reached(now, |at| platform.wake_at(at)) {
                break now;
            }
        };
        assert_eq!(ended, start + crate::alerts::VISUAL_BELL);
        assert!(!flash.is_set());
        assert!(!flash.reached(ended, |_| panic!("nothing is left to wake for")));
        assert!(platform.0.get().is_none());
    }
}
