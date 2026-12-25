//! How many bytes of image contents are asked for at once.
//!
//! What was asked for waits in the connection's queues ahead of the output and echoes that come
//! after it. On a slow link that is what a keystroke's echo waits for, so no more is asked for than
//! the link delivers without a queue building up: parts that come back later than the link needs
//! shrink the amount, parts that do not let it grow.

use std::time::Duration;

/// The most one part carries (the server's limit).
const MAX_PART: usize = 240 << 10;
const MIN_PART: usize = 8 << 10;
const START: usize = 64 << 10;
/// The most asked for at once, whatever the link: bounds what is held for incomplete contents.
const LIMIT: usize = 4 * MAX_PART;
/// A part this much later than the fastest one waited behind others.
const QUEUED: Duration = Duration::from_millis(25);
/// Calls at once: they share the attachment's route with those of plugins.
pub(super) const MAX_CALLS: usize = 8;

/// See the [module documentation](self).
#[derive(Debug)]
pub struct Pace {
    /// Bytes that may be under way.
    window: usize,
    /// Whether the window follows the link.
    adapts: bool,
    under_way: usize,
    calls: usize,
    fastest: Option<Duration>,
    /// Parts asked for before the window last shrank say nothing about its new size.
    settling: usize,
}

impl Pace {
    /// For a server on this machine, where only the copying costs time.
    pub const fn local() -> Self {
        Self::new(2 * MAX_PART, false)
    }

    pub const fn remote() -> Self {
        Self::new(START, true)
    }

    const fn new(window: usize, adapts: bool) -> Self {
        Self {
            window,
            adapts,
            under_way: 0,
            calls: 0,
            fastest: None,
            settling: 0,
        }
    }

    /// The size to ask for next, of a content that has `rest` bytes left; `None` while enough is
    /// under way. Every part asked for ends in [`arrived`](Self::arrived),
    /// [`lost`](Self::lost) or [`abandoned`](Self::abandoned).
    pub fn ask(&mut self, rest: usize) -> Option<usize> {
        let part = (self.window / 8).clamp(MIN_PART, MAX_PART);
        let part = if self.adapts { part } else { MAX_PART }.min(rest);
        if self.calls == MAX_CALLS || (self.calls > 0 && self.under_way + part > self.window) {
            return None;
        }
        self.calls += 1;
        self.under_way += part;
        Some(part)
    }

    /// A part of `asked` bytes came back `took` after it was asked for.
    pub fn arrived(&mut self, asked: usize, took: Duration) {
        self.end(asked);
        let fastest = self.fastest.map_or(took, |fastest| fastest.min(took));
        self.fastest = Some(fastest);
        if !self.adapts {
            return;
        }
        if self.settling > 0 {
            self.settling -= 1;
            return;
        }
        if took > fastest + QUEUED {
            self.shrink(self.window / 4 * 3);
        } else {
            self.window = (self.window + asked).min(LIMIT);
        }
    }

    /// A part of `asked` bytes failed.
    pub fn lost(&mut self, asked: usize) {
        self.end(asked);
        if self.adapts {
            self.shrink(self.window.min(START));
        }
    }

    /// Nobody waits for a part of `asked` bytes any more.
    pub const fn abandoned(&mut self, asked: usize) {
        self.end(asked);
    }

    const fn end(&mut self, asked: usize) {
        self.calls -= 1;
        self.under_way -= asked;
    }

    fn shrink(&mut self, window: usize) {
        self.window = window.max(2 * MIN_PART);
        self.settling = self.calls;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A link that delivers `rate` bytes a second, one part after another, `delay` there and back.
    struct Link {
        delay: Duration,
        rate: usize,
    }

    struct Outcome {
        /// Of the link's rate, in percent, after the first two seconds.
        used: usize,
        /// The longest and mean time a keystroke's echo waited for parts, after two seconds.
        longest: Duration,
        mean: Duration,
        most_asked: usize,
    }

    /// Fetch without end for `length`. The part numbered `lose` never arrives.
    fn fetch(pace: &mut Pace, link: &Link, length: Duration, lose: Option<usize>) -> Outcome {
        let mut now = Duration::ZERO;
        let mut free_at = Duration::ZERO;
        let mut under_way = VecDeque::new();
        let (mut parts, mut received, mut most_asked) = (0, 0, 0);
        let (mut longest, mut total, mut samples) = (Duration::ZERO, Duration::ZERO, 0);
        let warm = Duration::from_secs(2);
        while now < length {
            while let Some(size) = pace.ask(usize::MAX) {
                let sending = Duration::from_nanos((size * 1_000_000_000 / link.rate) as u64);
                // It reaches the server after half the delay, and waits for those before it.
                free_at = free_at.max(now + link.delay / 2) + sending;
                under_way.push_back((free_at + link.delay / 2, now, size, lose == Some(parts)));
                parts += 1;
            }
            most_asked = most_asked.max(pace.under_way);
            let (at, asked_at, size, dropped) = under_way.pop_front().unwrap();
            now = at;
            if dropped {
                pace.lost(size);
            } else {
                pace.arrived(size, now.saturating_sub(asked_at));
            }
            if now > warm {
                received += size;
                // An echo sent now waits for what the server has sent and the link has not.
                let waits = free_at.saturating_sub(now + link.delay / 2);
                longest = longest.max(waits);
                total += waits;
                samples += 1;
            }
        }
        for (_, _, size, _) in under_way {
            pace.abandoned(size);
        }
        let possible = link.rate * length.saturating_sub(warm).as_millis() as usize / 1000;
        Outcome {
            used: received * 100 / possible,
            longest,
            mean: total / samples,
            most_asked,
        }
    }

    const MEGABIT: usize = 125_000;

    fn link(milliseconds: u64, megabits: usize) -> Link {
        Link {
            delay: Duration::from_millis(milliseconds),
            rate: megabits * MEGABIT,
        }
    }

    const LONG: Duration = Duration::from_secs(20);

    #[test]
    fn it_grows_to_fill_a_link_and_echoes_hardly_wait() {
        for milliseconds in [2, 20, 150] {
            for megabits in [2, 5, 10, 20] {
                let link = link(milliseconds, megabits);
                let outcome = fetch(&mut Pace::remote(), &link, LONG, None);
                let at = format!("{milliseconds} ms, {megabits} Mbit/s");
                assert!(outcome.used >= 90, "{}% of {at}", outcome.used);
                assert!(
                    outcome.mean < Duration::from_millis(60),
                    "{:?} at {at}",
                    outcome.mean
                );
                assert!(
                    outcome.longest < Duration::from_millis(150),
                    "{:?} at {at}",
                    outcome.longest
                );
            }
        }
    }

    #[test]
    fn it_never_asks_for_more_than_its_limit() {
        let outcome = fetch(&mut Pace::remote(), &link(150, 1000), LONG, None);
        assert!(outcome.most_asked > LIMIT / 2);
        assert!(outcome.most_asked <= LIMIT);
    }

    #[test]
    fn it_shrinks_when_the_link_slows_down() {
        let mut pace = Pace::remote();
        fetch(&mut pace, &link(20, 100), LONG, None);
        let before = pace.window;
        // What was asked for before is still sent; after that, echoes hardly wait again.
        fetch(&mut pace, &link(20, 2), LONG, None);
        assert!(pace.window < before / 8);
        let outcome = fetch(&mut pace, &link(20, 2), LONG, None);
        assert!(outcome.used >= 90);
        assert!(outcome.longest < Duration::from_millis(150));
    }

    #[test]
    fn a_lost_part_costs_little_and_is_not_counted_as_under_way() {
        let link = link(150, 10);
        let outcome = fetch(&mut Pace::remote(), &link, LONG, Some(100));
        assert!(outcome.used >= 80, "{}%", outcome.used);
        let mut pace = Pace::remote();
        let asked = pace.ask(usize::MAX).unwrap();
        pace.lost(asked);
        let asked = pace.ask(usize::MAX).unwrap();
        pace.abandoned(asked);
        assert_eq!((pace.under_way, pace.calls), (0, 0));
    }

    #[test]
    fn one_part_is_always_allowed_and_calls_are_bounded() {
        let mut pace = Pace::remote();
        assert_eq!(pace.ask(1), Some(1));
        for _ in 1..MAX_CALLS {
            assert_eq!(pace.ask(1), Some(1));
        }
        assert_eq!(pace.ask(1), None);
        assert_eq!(Pace::local().ask(usize::MAX), Some(MAX_PART));
    }
}
