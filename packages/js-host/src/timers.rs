//! Timers and immediates.

use std::collections::BTreeMap;
use std::time::Duration;

use bmux_js::host::Rooted;

use crate::context::{Context, Numbers};

/// The longest delay a timer takes; longer ones fire at once, as in browsers and Node.
const MAX_DELAY_MS: f64 = 2_147_483_647.0;

/// A function to call, with what as `this`, its arguments, and the context it was set in.
#[derive(Debug, Clone)]
pub struct Callback {
    pub function: Rooted,
    pub this: Option<Rooted>,
    pub args: Vec<Rooted>,
    pub context: Context,
    pub ids: Numbers,
}

/// A callback to call after a delay, once or again and again.
#[derive(Debug)]
pub struct Timer {
    pub callback: Callback,
    pub delay: Duration,
    pub repeat: bool,
    /// Whether the event loop waits for it.
    pub held: bool,
}

#[derive(Debug)]
struct Entry {
    id: u32,
    timer: Timer,
}

/// Pending timers in the order they fire, and pending immediates.
#[derive(Debug, Default)]
pub struct Timers {
    /// By due time, then by when they were set.
    queue: BTreeMap<(Duration, u64), Entry>,
    /// Each pending timer's place in `queue`.
    places: BTreeMap<u32, (Duration, u64)>,
    /// How many in `queue` the event loop waits for.
    held: usize,
    /// By id, which is the order they were set in, with whether the event loop waits for it.
    immediates: BTreeMap<u32, (Callback, bool)>,
    held_immediates: usize,
    next_id: u32,
    next_order: u64,
    /// When the current round of the event loop began: timers due by then are called in it.
    now: Duration,
    /// The timer whose callback runs, until it is cleared, and when it was called.
    running: Option<(Entry, Duration)>,
}

/// Whether `ms` is a delay timers take.
pub fn is_delay(ms: f64) -> bool {
    (1.0..=MAX_DELAY_MS).contains(&ms)
}

/// `ms` as a delay: at least a millisecond, and a millisecond for what is not a usable number.
pub fn delay(ms: f64) -> Duration {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the range.
    let whole = if is_delay(ms) { ms as u64 } else { 1 };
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

    /// The delay counts from `now`, not from the start of the round: a round may take long.
    fn insert(&mut self, entry: Entry, now: Duration) {
        self.next_order += 1;
        let place = (now + entry.timer.delay, self.next_order);
        self.held += usize::from(entry.timer.held);
        self.places.insert(entry.id, place);
        self.queue.insert(place, entry);
    }

    fn take(&mut self, id: u32) -> Option<Entry> {
        let place = self.places.remove(&id)?;
        let entry = self.queue.remove(&place)?;
        self.held -= usize::from(entry.timer.held);
        Some(entry)
    }

    /// Sets a timer at the time `now` and returns its id.
    pub fn set(&mut self, timer: Timer, now: Duration) -> u32 {
        let id = self.id();
        self.insert(Entry { id, timer }, now);
        id
    }

    /// Sets a timer that was called already again, with the id it had.
    pub fn set_again(&mut self, id: u32, timer: Timer, now: Duration) {
        self.clear(id);
        self.insert(Entry { id, timer }, now);
    }

    /// Calls `callback` after this round's timers.
    pub fn set_immediate(&mut self, callback: Callback) -> u32 {
        let id = self.id();
        self.immediates.insert(id, (callback, true));
        self.held_immediates += 1;
        id
    }

    /// Clears a timer or immediate; unknown ids are ignored.
    pub fn clear(&mut self, id: u32) {
        self.take(id);
        if self
            .running
            .as_ref()
            .is_some_and(|(entry, _)| entry.id == id)
        {
            self.running = None;
        }
        self.take_immediate(id);
    }

    /// Whether a timer or immediate was neither called nor cleared.
    pub fn waits(&self, id: u32) -> bool {
        self.places.contains_key(&id)
            || self.immediates.contains_key(&id)
            || self
                .running
                .as_ref()
                .is_some_and(|(entry, _)| entry.id == id)
    }

    /// Starts the delay of a pending timer over; `false` if it is none. (That of a repeating one
    /// counts from its call, whatever its callback does.)
    pub fn refresh(&mut self, id: u32, now: Duration) -> bool {
        if let Some(entry) = self.take(id) {
            self.insert(entry, now);
            return true;
        }
        let running = self.running.as_ref();
        running.is_some_and(|(entry, _)| entry.id == id && entry.timer.repeat)
    }

    /// Whether the event loop waits for a timer or immediate from now on.
    pub fn hold(&mut self, id: u32, held: bool) {
        if let Some(entry) = self.places.get(&id).and_then(|at| self.queue.get_mut(at)) {
            self.held -= usize::from(entry.timer.held);
            self.held += usize::from(held);
            entry.timer.held = held;
        }
        if let Some((entry, _)) = self.running.as_mut().filter(|(entry, _)| entry.id == id) {
            entry.timer.held = held;
        }
        if let Some((_, was_held)) = self.immediates.get_mut(&id) {
            self.held_immediates -= usize::from(*was_held);
            self.held_immediates += usize::from(held);
            *was_held = held;
        }
    }

    /// The order number timers set from now on come after.
    pub const fn mark(&self) -> u64 {
        self.next_order
    }

    /// Takes the next timer due in this round and set before `mark`, to call it at the time
    /// `now`. [`Self::finish`] follows its call.
    pub fn take_due(&mut self, mark: u64, now: Duration) -> Option<Callback> {
        let id = self
            .queue
            .range(..=(self.now, u64::MAX))
            .find(|((_, order), _)| *order <= mark)
            .map(|(_, entry)| entry.id)?;
        let entry = self.take(id)?;
        let callback = entry.timer.callback.clone();
        self.running = Some((entry, now));
        Some(callback)
    }

    /// The callback of the last timer taken ran: sets a repeating one again, unless that was
    /// cleared or must not `go_on`. Its delay counts from the call, not from the end of it.
    pub fn finish(&mut self, go_on: bool) {
        if let Some((entry, called)) = self.running.take()
            && entry.timer.repeat
            && go_on
        {
            self.insert(entry, called);
        }
    }

    /// Whether an immediate waits, and something keeps the event loop running until then.
    pub fn has_immediates(&self) -> bool {
        self.held_immediates > 0 || (self.held > 0 && !self.immediates.is_empty())
    }

    /// The last id given out: immediates set from now on have later ones.
    pub const fn last_id(&self) -> u32 {
        self.next_id
    }

    /// Takes the next immediate with an id up to `last`.
    pub fn next_immediate(&mut self, last: u32) -> Option<Callback> {
        let id = *self.immediates.first_key_value()?.0;
        if id > last {
            return None;
        }
        self.take_immediate(id)
    }

    fn take_immediate(&mut self, id: u32) -> Option<Callback> {
        let (callback, held) = self.immediates.remove(&id)?;
        self.held_immediates -= usize::from(held);
        Some(callback)
    }

    /// When the next immediate or timer is due, waited for or not.
    pub fn next_any(&self) -> Option<Duration> {
        if !self.immediates.is_empty() {
            return Some(self.now);
        }
        self.queue.keys().next().map(|(due, _)| *due)
    }

    /// When the next timer is due; `None` when no timer is left that is waited for.
    pub fn next_due(&self) -> Option<Duration> {
        if self.held == 0 {
            return None;
        }
        self.queue.keys().next().map(|(due, _)| *due)
    }
}
