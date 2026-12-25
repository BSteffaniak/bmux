//! Timers and immediates.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use bmux_js::host::Rooted;

/// The longest delay a timer takes; longer ones fire at once, as in browsers and Node.
const MAX_DELAY_MS: f64 = 2_147_483_647.0;

/// A function to call and its arguments.
#[derive(Debug, Clone)]
pub struct Callback {
    pub function: Rooted,
    pub args: Vec<Rooted>,
}

#[derive(Debug)]
struct Timer {
    id: u32,
    callback: Callback,
    /// The delay of a repeating timer.
    interval: Option<Duration>,
}

/// Pending timers in the order they fire, and pending immediates.
#[derive(Debug, Default)]
pub struct Timers {
    /// By due time, then by when they were set.
    queue: BTreeMap<(Duration, u64), Timer>,
    /// Each pending timer's place in `queue`.
    places: BTreeMap<u32, (Duration, u64)>,
    /// Pending timers the event loop does not wait for.
    background: BTreeSet<u32>,
    /// By id, which is the order they were set in.
    immediates: BTreeMap<u32, Callback>,
    next_id: u32,
    next_order: u64,
    /// The time timers count from: when the current round of the event loop began.
    now: Duration,
    /// The repeating timer whose callback runs, until it is cleared.
    repeating: Option<u32>,
}

/// `ms` as a delay: at least a millisecond, and a millisecond for what is not a usable number.
pub fn delay(ms: f64) -> Duration {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the range.
    let whole = if (1.0..=MAX_DELAY_MS).contains(&ms) {
        ms as u64
    } else {
        1
    };
    Duration::from_millis(whole)
}

impl Timers {
    const fn id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    /// Begins a round of the event loop at `now`.
    pub fn begin_round(&mut self, now: Duration) {
        self.now = self.now.max(now);
    }

    fn insert(&mut self, timer: Timer, delay: Duration) {
        self.next_order += 1;
        let place = (self.now + delay, self.next_order);
        self.places.insert(timer.id, place);
        self.queue.insert(place, timer);
    }

    /// Sets a timer and returns its id.
    pub fn set(&mut self, callback: Callback, delay: Duration, repeat: bool) -> u32 {
        let id = self.id();
        let interval = repeat.then_some(delay);
        self.insert(
            Timer {
                id,
                callback,
                interval,
            },
            delay,
        );
        id
    }

    /// Sets a timer that does not keep the program running; returns its id.
    pub fn set_background(&mut self, callback: Callback, delay: Duration) -> u32 {
        let id = self.set(callback, delay, false);
        self.background.insert(id);
        id
    }

    /// Calls `callback` after this round's timers.
    pub fn set_immediate(&mut self, callback: Callback) -> u32 {
        let id = self.id();
        self.immediates.insert(id, callback);
        id
    }

    /// Clears a timer or immediate; unknown ids are ignored.
    pub fn clear(&mut self, id: u32) {
        if let Some(place) = self.places.remove(&id) {
            self.queue.remove(&place);
            self.background.remove(&id);
        }
        if self.repeating == Some(id) {
            self.repeating = None;
        }
        self.immediates.remove(&id);
    }

    /// The order number timers set from now on come after.
    pub const fn mark(&self) -> u64 {
        self.next_order
    }

    /// Takes the next timer due in this round and set before `mark`. A repeating one is set
    /// again by [`Self::finish`].
    pub fn take_due(&mut self, mark: u64) -> Option<(Callback, Option<Repeat>)> {
        let place = self
            .queue
            .range(..=(self.now, u64::MAX))
            .map(|(place, _)| *place)
            .find(|(_, order)| *order <= mark)?;
        let timer = self.queue.remove(&place)?;
        self.places.remove(&timer.id);
        self.background.remove(&timer.id);
        let callback = timer.callback.clone();
        let repeat = timer.interval.map(|delay| {
            self.repeating = Some(timer.id);
            Repeat { timer, delay }
        });
        Some((callback, repeat))
    }

    /// Sets a repeating timer again after its callback ran, unless that cleared it.
    pub fn finish(&mut self, repeat: Repeat) {
        if self.repeating.take() == Some(repeat.timer.id) {
            self.insert(repeat.timer, repeat.delay);
        }
    }

    /// Whether an immediate waits.
    pub fn has_immediates(&self) -> bool {
        !self.immediates.is_empty()
    }

    /// The last id given out: immediates set from now on have later ones.
    pub const fn last_id(&self) -> u32 {
        self.next_id
    }

    /// Takes the next immediate with an id up to `last`.
    pub fn take_immediate(&mut self, last: u32) -> Option<Callback> {
        let first = self.immediates.first_entry()?;
        (*first.key() <= last).then(|| first.remove())
    }

    /// When the next immediate or timer is due, waited for or not.
    pub fn next_any(&self) -> Option<Duration> {
        if self.has_immediates() {
            return Some(self.now);
        }
        self.queue.keys().next().map(|(due, _)| *due)
    }

    /// When the next timer is due; `None` when no timer is left that is waited for.
    pub fn next_due(&self) -> Option<Duration> {
        if self.places.len() == self.background.len() {
            return None;
        }
        self.queue.keys().next().map(|(due, _)| *due)
    }
}

/// A repeating timer whose callback runs.
#[derive(Debug)]
pub struct Repeat {
    timer: Timer,
    delay: Duration,
}
