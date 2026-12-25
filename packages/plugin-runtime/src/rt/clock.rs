//! Test-driven virtual clocks for [`rt::time`](super::time).
//!
//! A host binds a [`VirtualClock`] to the activation scopes it creates
//! ([`BackgroundTasks::with_clock`](crate::background::BackgroundTasks::with_clock));
//! plugin code polled inside such a scope reads it through `rt::time` in
//! both packaging modes: bundled, `rt::time` finds it through the entered
//! scope; inside a dynamic library, the host resolves the instance handle the
//! table call names (`PlugRtV1::clock_now_ns`, `clock_timer_new`). The clock
//! stands still until [`VirtualClock::advance`] moves it, which fires every
//! timer whose deadline it passes, in deadline order.
//!
//! Hosts that never create one (production) keep the real clock: every
//! lookup first reads a process-wide count of live virtual clocks and stops
//! there while it is zero.
//!
//! Instants of a virtual clock are instants of the host's monotonic clock
//! (`switchy_async::time::Instant`): the clock starts at the real time it was
//! created and moves only when advanced. Instants are meaningful only on the
//! clock that produced them.

// simulation-safe: only a test host's virtual clock uses these; a run never creates one
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use switchy_async::time::Instant;

/// Live virtual clocks in the process: while zero, nothing looks one up.
// simulation-safe: a run never creates a virtual clock, so it reads a zero that never changes
// (a std atomic: a simulated one's identity is one run's, and this outlives runs).
static LIVE: AtomicUsize = AtomicUsize::new(0);

/// Whether any virtual clock exists (else every clock lookup is skipped).
pub(crate) fn any_live() -> bool {
    LIVE.load(Ordering::Relaxed) != 0
}

/// The virtual clock `rt::time` reads on this thread in a bundled build:
/// the entered scope's, if it has one.
#[cfg(not(bmux_plugin_dylib))]
pub(crate) fn current() -> Option<VirtualClock> {
    if any_live() {
        super::scope::local_clock()
    } else {
        None
    }
}

/// The host clock's origin: host timer deadlines and `now_ns` readings
/// cross the table as nanoseconds since it.
pub(crate) fn epoch() -> Instant {
    // simulation-safe: read only by dynamic plugins' host tables and virtual clocks, which no run has
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Nanoseconds of `at` since [`epoch`] (saturating).
pub(crate) fn nanos_since_epoch(at: Instant) -> u64 {
    u64::try_from(at.saturating_duration_since(epoch()).as_nanos()).unwrap_or(u64::MAX)
}

/// The instant `nanos` after [`epoch`].
pub(crate) fn from_epoch(nanos: u64) -> Instant {
    epoch() + Duration::from_nanos(nanos)
}

#[derive(Debug)]
struct State {
    /// How far the clock moved from its origin.
    elapsed: Duration,
    /// Registered timers by deadline (ties in registration order).
    timers: BTreeMap<(Instant, u64), Waker>,
}

#[derive(Debug)]
struct Inner {
    origin: Instant,
    state: Mutex<State>,
    next: AtomicU64,
    /// The number of registered timers, for hosts waiting on sleepers.
    registered: switchy_async::sync::watch::Sender<usize>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A clock that moves only when told to (see the module docs). Clones share
/// one clock.
#[derive(Debug, Clone)]
pub struct VirtualClock(Arc<Inner>);

impl Default for VirtualClock {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualClock {
    /// A clock standing at the current real time.
    #[must_use]
    pub fn new() -> Self {
        // The origin is never before the host epoch, so its readings map
        // onto table nanoseconds without saturating.
        let _ = epoch();
        LIVE.fetch_add(1, Ordering::Relaxed);
        Self(Arc::new(Inner {
            origin: Instant::now(),
            state: Mutex::new(State {
                elapsed: Duration::ZERO,
                timers: BTreeMap::new(),
            }),
            next: AtomicU64::new(1),
            registered: switchy_async::sync::watch::channel(0).0,
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now_locked(&self, state: &State) -> Instant {
        self.0.origin + state.elapsed
    }

    /// The time this clock shows.
    #[must_use]
    pub fn now(&self) -> Instant {
        let state = self.lock();
        self.now_locked(&state)
    }

    /// How far the clock moved since it was created.
    #[must_use]
    pub fn elapsed(&self) -> Duration {
        self.lock().elapsed
    }

    /// Move the clock forward by `duration` in one jump, waking every timer
    /// whose deadline it reaches, in deadline order. Timers due at the same
    /// new time complete together; work they start sees the new time.
    pub fn advance(&self, duration: Duration) {
        let due = {
            let mut state = self.lock();
            state.elapsed += duration;
            let now = self.now_locked(&state);
            let later = state.timers.split_off(&(now, u64::MAX));
            let due = std::mem::replace(&mut state.timers, later);
            self.publish_registered(&state);
            due
        };
        for (_, waker) in due {
            waker.wake();
        }
    }

    /// Move the clock to the earliest deadline a waiting timer has (see
    /// [`Self::advance`]); returns how far it moved, or `None` (and stays)
    /// when no timer waits.
    pub fn advance_to_next(&self) -> Option<Duration> {
        let step = {
            let state = self.lock();
            let (deadline, _) = state.timers.keys().next()?;
            deadline.saturating_duration_since(self.now_locked(&state))
        };
        self.advance(step);
        Some(step)
    }

    /// The number of timers currently waiting on this clock: futures that
    /// polled a sleep (or interval, or timeout) and are parked until it.
    #[must_use]
    pub fn pending_timers(&self) -> usize {
        self.lock().timers.len()
    }

    /// The earliest deadline a waiting timer has, if any.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.lock()
            .timers
            .keys()
            .next()
            .map(|(deadline, _)| *deadline)
    }

    /// Wait until at least `count` timers wait on this clock.
    pub async fn wait_for_timers(&self, count: usize) {
        let mut registered = self.0.registered.subscribe();
        // The sender lives as long as `self`: `wait_for` cannot fail.
        let _ = registered.wait_for(|registered| *registered >= count).await;
    }

    /// Publish the registered count; under the state lock, so counts are
    /// published in the order they changed.
    fn publish_registered(&self, state: &State) {
        let count = state.timers.len();
        self.0.registered.send_if_modified(|registered| {
            let changed = *registered != count;
            *registered = count;
            changed
        });
    }

    fn next_id(&self) -> u64 {
        self.0.next.fetch_add(1, Ordering::Relaxed)
    }
}

/// A timer on a [`VirtualClock`]: completes once the clock reaches its
/// deadline.
#[derive(Debug)]
pub struct VirtualSleep {
    clock: VirtualClock,
    deadline: Instant,
    id: u64,
    /// Whether `(deadline, id)` is in the clock's timers.
    registered: bool,
}

impl VirtualSleep {
    /// A timer on `clock` firing at `deadline`.
    #[must_use]
    pub fn new(clock: &VirtualClock, deadline: Instant) -> Self {
        Self {
            id: clock.next_id(),
            clock: clock.clone(),
            deadline,
            registered: false,
        }
    }

    /// The clock this timer runs on.
    #[must_use]
    pub const fn clock(&self) -> &VirtualClock {
        &self.clock
    }

    /// The deadline.
    #[must_use]
    pub const fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Whether the clock reached the deadline.
    #[must_use]
    pub fn is_elapsed(&self) -> bool {
        self.clock.now() >= self.deadline
    }

    fn unregister(&mut self) {
        if std::mem::take(&mut self.registered) {
            let mut state = self.clock.lock();
            state.timers.remove(&(self.deadline, self.id));
            self.clock.publish_registered(&state);
        }
    }

    /// Move the deadline (the timer can complete again).
    pub fn reset(&mut self, deadline: Instant) {
        self.unregister();
        self.deadline = deadline;
    }

    /// Complete once the clock reached the deadline; until then the waker in
    /// `cx` is woken when it does.
    pub fn poll(&mut self, cx: &Context<'_>) -> Poll<()> {
        let mut state = self.clock.lock();
        if self.clock.now_locked(&state) >= self.deadline {
            if std::mem::take(&mut self.registered) {
                state.timers.remove(&(self.deadline, self.id));
                self.clock.publish_registered(&state);
            }
            return Poll::Ready(());
        }
        let key = (self.deadline, self.id);
        // Absent when new, or once the clock fired it (a reset deadline
        // waits again).
        match state.timers.get_mut(&key) {
            Some(waker) => waker.clone_from(cx.waker()),
            None => {
                state.timers.insert(key, cx.waker().clone());
                self.clock.publish_registered(&state);
            }
        }
        self.registered = true;
        Poll::Pending
    }
}

impl Drop for VirtualSleep {
    fn drop(&mut self) {
        self.unregister();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    struct Flag(AtomicBool);
    impl std::task::Wake for Flag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn waker() -> (Arc<Flag>, Waker) {
        let flag = Arc::new(Flag(AtomicBool::new(false)));
        (Arc::clone(&flag), Waker::from(flag))
    }

    #[test]
    fn advance_fires_due_timers_in_deadline_order_only() {
        let clock = VirtualClock::new();
        let start = clock.now();
        let mut late = VirtualSleep::new(&clock, start + Duration::from_secs(5));
        let mut early = VirtualSleep::new(&clock, start + Duration::from_secs(1));
        let (late_flag, late_waker) = waker();
        let (early_flag, early_waker) = waker();
        assert!(late.poll(&Context::from_waker(&late_waker)).is_pending());
        assert!(early.poll(&Context::from_waker(&early_waker)).is_pending());
        assert_eq!(clock.pending_timers(), 2);
        assert_eq!(clock.next_deadline(), Some(start + Duration::from_secs(1)));

        clock.advance(Duration::from_secs(1));
        assert!(early_flag.0.load(Ordering::SeqCst));
        assert!(!late_flag.0.load(Ordering::SeqCst));
        assert!(early.poll(&Context::from_waker(&early_waker)).is_ready());
        assert_eq!(clock.pending_timers(), 1);
        assert_eq!(clock.now(), start + Duration::from_secs(1));

        clock.advance(Duration::from_secs(4));
        assert!(late_flag.0.load(Ordering::SeqCst));
        assert!(late.poll(&Context::from_waker(&late_waker)).is_ready());
        assert_eq!(clock.pending_timers(), 0);
        assert_eq!(clock.elapsed(), Duration::from_secs(5));
    }

    #[test]
    fn clock_table_entries_extend_the_frozen_prefix() {
        use super::super::abi::PlugRtV1;
        use std::mem::{offset_of, size_of};
        let word = size_of::<usize>();
        let after_log = offset_of!(PlugRtV1, log_span_close) + word;
        assert_eq!(offset_of!(PlugRtV1, clock_now_ns), after_log);
        assert_eq!(offset_of!(PlugRtV1, clock_timer_new), after_log + word);
        assert_eq!(size_of::<PlugRtV1>(), after_log + 2 * word);
        if usize::BITS == 64 {
            assert_eq!(offset_of!(PlugRtV1, clock_now_ns), 376);
            assert_eq!(size_of::<PlugRtV1>(), 392);
        }
    }

    #[test]
    fn reset_and_drop_unregister() {
        let clock = VirtualClock::new();
        let start = clock.now();
        let (_, waker) = waker();
        let mut sleep = VirtualSleep::new(&clock, start + Duration::from_secs(1));
        assert!(sleep.poll(&Context::from_waker(&waker)).is_pending());
        sleep.reset(start + Duration::from_secs(3));
        assert_eq!(clock.pending_timers(), 0);
        clock.advance(Duration::from_secs(2));
        assert!(sleep.poll(&Context::from_waker(&waker)).is_pending());
        assert_eq!(clock.pending_timers(), 1);
        drop(sleep);
        assert_eq!(clock.pending_timers(), 0);
    }
}
