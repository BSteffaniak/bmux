//! `sleep`, `timeout`, `interval` and `Instant` on the host clock.
//!
//! Bundled builds wrap the host runtime's timers (`switchy_async::time`).
//! Dynamic builds use host timers by id through the installed table. Portable
//! plugin code uses only the shared subset: `sleep`, `sleep_until`,
//! `timeout`, `timeout_at`, `interval`, `interval_at`, `Sleep::{deadline,
//! is_elapsed, reset}`, `Interval::{tick, poll_tick, reset, period}`,
//! `Timeout::{get_ref, get_mut, into_inner}`, `Elapsed`, and
//! `Instant::{now, elapsed, duration_since, checked_duration_since,
//! saturating_duration_since, checked_add, checked_sub}` plus `Duration`
//! arithmetic. These all end when they say.
//!
//! [`heartbeat`] is the timer for upkeep that need not: it says how much
//! later it may beat, and the heartbeats of every plugin then beat together.
//!
//! In both modes the clock is the one of the activation scope the code runs
//! in: the real clock, unless the host bound a virtual clock to the scope
//! (a test host; see [`super::clock`]). Timers and instants belong to the
//! clock they were made on. These are plug-rt's own types, not the runtime's:
//! hand them to nothing but this module (and plain `Future` combinators).

#[cfg(not(bmux_plugin_dylib))]
pub use bundled::{
    Elapsed, Instant, Interval, Sleep, Timeout, interval, interval_at, sleep, sleep_until, timeout,
    timeout_at,
};

#[cfg(bmux_plugin_dylib)]
pub use super::guest::time::{
    Elapsed, Instant, Interval, Sleep, Timeout, interval, interval_at, sleep, sleep_until, timeout,
    timeout_at,
};

use std::{pin::Pin, time::Duration};

/// Beats about every `period`, for upkeep nobody waits for ([`heartbeat`]).
#[derive(Debug)]
pub struct Heartbeat {
    sleep: Pin<Box<Sleep>>,
    period: Duration,
    slack: Duration,
}

/// A timer for upkeep that has to happen about every `period`, but not to the
/// millisecond: each beat comes at least `period` and at most `period + slack`
/// after the last one ended (the first after this call).
///
/// Heartbeats end at the same moments whoever made them, as far as their
/// slack allows, so many plugins' upkeep wakes an idle host as often as one's.
/// What was missed while the machine slept or the work took long is not made
/// up for: one beat follows, then the next a period later.
///
/// Not for deadlines: a beat can come up to `slack` late. Use [`sleep`],
/// [`timeout`] or [`interval`] for what somebody waits for, and an event
/// instead of any timer when the thing looked for can announce itself.
#[must_use]
#[track_caller]
pub fn heartbeat(period: Duration, slack: Duration) -> Heartbeat {
    Heartbeat {
        sleep: Box::pin(sleep_until(next_beat(period, slack))),
        period,
        slack,
    }
}

impl Heartbeat {
    /// Waits for the next beat. Dropping the wait loses nothing.
    pub async fn beat(&mut self) {
        self.sleep.as_mut().await;
        self.reset();
    }

    /// Starts over: the next beat is a period from now.
    pub fn reset(&mut self) {
        let next = next_beat(self.period, self.slack);
        self.sleep.as_mut().reset(next);
    }
}

fn next_beat(period: Duration, slack: Duration) -> Instant {
    // The machine's time of day is the one thing every plugin (each its own
    // library, perhaps) and process counts alike. Only when beats fall
    // together depends on it, so it may jump.
    let time_of_day = switchy_time::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    Instant::now() + beat_after(time_of_day, period, slack)
}

/// How long after `time_of_day` the next beat comes: at the first moment from
/// `period` on that is a whole number of steps, the longest power of two of
/// milliseconds that `slack` allows. Whatever their slacks, heartbeats so
/// share every moment they can: a longer step is a multiple of a shorter one.
fn beat_after(time_of_day: Duration, period: Duration, slack: Duration) -> Duration {
    let millis = u64::try_from(slack.as_millis()).unwrap_or(u64::MAX >> 1);
    let Some(step) = millis.checked_ilog2().map(|power| 1_u128 << power) else {
        return period;
    };
    let step = step * 1_000_000;
    let past = (time_of_day + period).as_nanos() % step;
    let wait = if past == 0 { 0 } else { step - past };
    period + Duration::from_nanos(u64::try_from(wait).unwrap_or(0))
}

#[cfg(test)]
mod heartbeat_tests {
    use super::*;

    const fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn a_beat_is_never_early_nor_later_than_its_slack() {
        for time_of_day in (0..5_000).step_by(7).map(Duration::from_micros) {
            for (period, slack) in [(1_000, 250), (4_000, 1_000), (100, 1), (30_000, 10_000)] {
                let wait = beat_after(time_of_day, ms(period), ms(slack));
                assert!(wait >= ms(period), "{wait:?} is early");
                assert!(wait <= ms(period + slack), "{wait:?} is late");
            }
        }
        assert_eq!(beat_after(ms(17), ms(1_000), Duration::ZERO), ms(1_000));
    }

    #[test]
    fn beats_with_the_same_period_fall_together_whenever_they_began() {
        // Fifty plugins that began within a second of each other.
        let moments = (0..50)
            .map(|plugin| {
                let began = ms(1_798_325_000_000) + Duration::from_micros(plugin * 19_997);
                began + beat_after(began, ms(1_000), ms(500))
            })
            .collect::<std::collections::BTreeSet<_>>();
        assert!(moments.len() <= 5, "{moments:?}");
        // From then on they stay together.
        let next = moments
            .iter()
            .map(|moment| *moment + beat_after(*moment, ms(1_000), ms(500)))
            .collect::<std::collections::BTreeSet<_>>();
        assert!(next.len() <= moments.len());
    }

    #[test]
    fn beats_of_different_periods_share_the_moments_they_can() {
        let slow = beat_after(ms(1_798_325_000_123), ms(4_000), ms(1_000)) + ms(1_798_325_000_123);
        let fast = ms(256).as_nanos();
        assert_eq!(
            slow.as_nanos() % fast,
            0,
            "a moment every 250 ms slack has too"
        );
    }

    /// A machine that slept, or work that took long, is followed by one beat,
    /// while the other timers stay exact.
    #[switchy_async::test]
    async fn missed_beats_are_not_made_up_for_and_other_timers_stay_exact() {
        // A simulated clock moves for threads its scheduler knows, and by up to days at each
        // step unless told otherwise.
        #[cfg(feature = "simulator")]
        {
            let _ = switchy_thread::simulator::scheduler();
            switchy_time::simulator::set_step_multiplier(1);
        }
        let period = ms(40);
        let mut heartbeat = heartbeat(period, ms(8));
        let began = Instant::now();
        heartbeat.beat().await;
        assert!(began.elapsed() >= period);
        sleep(ms(200)).await;
        heartbeat.beat().await;
        let resumed = Instant::now();
        heartbeat.beat().await;
        assert!(
            resumed.elapsed() >= period,
            "one beat, not a burst: {:?}",
            resumed.elapsed()
        );

        let now = Instant::now();
        assert_eq!(sleep_until(now + ms(123)).deadline(), now + ms(123));
        let mut ticks = interval_at(now, ms(1));
        for tick in 0..3 {
            assert_eq!(ticks.tick().await, now + ms(tick));
        }
    }
}

#[cfg(not(bmux_plugin_dylib))]
mod bundled {
    use super::super::clock::{self, VirtualSleep};
    use std::{
        fmt,
        future::{Future, IntoFuture},
        panic::Location,
        pin::Pin,
        task::{Context, Poll},
        time::Duration,
    };
    use switchy_async::time as host;

    /// A point on the clock of the scope it was read in.
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct Instant(host::Instant);

    impl fmt::Debug for Instant {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.fmt(formatter)
        }
    }

    impl Instant {
        /// The time the clock of the entered scope shows.
        #[must_use]
        pub fn now() -> Self {
            Self(clock::current().map_or_else(host::Instant::now, |clock| clock.now()))
        }
        #[must_use]
        pub fn elapsed(&self) -> Duration {
            Self::now().saturating_duration_since(*self)
        }
        #[must_use]
        pub fn duration_since(&self, earlier: Self) -> Duration {
            self.0.duration_since(earlier.0)
        }
        #[must_use]
        pub fn checked_duration_since(&self, earlier: Self) -> Option<Duration> {
            self.0.checked_duration_since(earlier.0)
        }
        #[must_use]
        pub fn saturating_duration_since(&self, earlier: Self) -> Duration {
            self.0.saturating_duration_since(earlier.0)
        }
        #[must_use]
        pub fn checked_add(&self, duration: Duration) -> Option<Self> {
            self.0.checked_add(duration).map(Self)
        }
        #[must_use]
        pub fn checked_sub(&self, duration: Duration) -> Option<Self> {
            self.0.checked_sub(duration).map(Self)
        }
    }
    impl std::ops::Add<Duration> for Instant {
        type Output = Self;
        fn add(self, duration: Duration) -> Self {
            Self(self.0 + duration)
        }
    }
    impl std::ops::AddAssign<Duration> for Instant {
        fn add_assign(&mut self, duration: Duration) {
            self.0 += duration;
        }
    }
    impl std::ops::Sub<Duration> for Instant {
        type Output = Self;
        fn sub(self, duration: Duration) -> Self {
            Self(self.0 - duration)
        }
    }
    impl std::ops::Sub for Instant {
        type Output = Duration;
        fn sub(self, earlier: Self) -> Duration {
            self.saturating_duration_since(earlier)
        }
    }

    enum SleepKind {
        Host(host::Sleep),
        Virtual(VirtualSleep),
    }

    /// Completes at a deadline ([`sleep`], [`sleep_until`]).
    ///
    /// Only the runtime's sleep future itself is used (every backend has it,
    /// the simulator's included); the deadline is kept here.
    #[must_use = "futures do nothing unless awaited"]
    pub struct Sleep {
        deadline: host::Instant,
        /// The code that asked for it, told when it ends.
        made_at: &'static Location<'static>,
        kind: SleepKind,
    }

    impl fmt::Debug for Sleep {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("Sleep")
                .field("deadline", &self.deadline)
                .finish_non_exhaustive()
        }
    }

    impl Sleep {
        #[must_use]
        pub const fn deadline(&self) -> Instant {
            Instant(self.deadline)
        }

        #[must_use]
        pub fn is_elapsed(&self) -> bool {
            match &self.kind {
                SleepKind::Host(_) => host::Instant::now() >= self.deadline,
                SleepKind::Virtual(sleep) => sleep.is_elapsed(),
            }
        }

        pub fn reset(self: Pin<&mut Self>, deadline: Instant) {
            // SAFETY: the host sleep is structurally pinned: it is never
            // moved out of the pinned wrapper, which has no `Drop`.
            let this = unsafe { self.get_unchecked_mut() };
            this.deadline = deadline.0;
            match &mut this.kind {
                SleepKind::Host(sleep) => unsafe { Pin::new_unchecked(sleep) }.reset(deadline.0),
                SleepKind::Virtual(sleep) => sleep.reset(deadline.0),
            }
        }
    }

    impl Future for Sleep {
        type Output = ();
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            // SAFETY: as in `reset`.
            let this = unsafe { self.get_unchecked_mut() };
            let polled = match &mut this.kind {
                SleepKind::Host(sleep) => unsafe { Pin::new_unchecked(sleep) }.poll(cx),
                SleepKind::Virtual(sleep) => sleep.poll(cx),
            };
            if polled.is_ready() {
                // Says who wakes an idle host, and how often.
                switchy_log::trace!("timer ended, made at {}", this.made_at);
            }
            polled
        }
    }

    /// Waits until `deadline`.
    #[track_caller]
    pub fn sleep_until(deadline: Instant) -> Sleep {
        Sleep {
            deadline: deadline.0,
            made_at: Location::caller(),
            kind: match clock::current() {
                Some(clock) => SleepKind::Virtual(VirtualSleep::new(&clock, deadline.0)),
                None => SleepKind::Host(host::sleep_until(deadline.0)),
            },
        }
    }

    /// Waits for `duration`. A duration past the clock's range waits
    /// until a far future (30 years), as the runtime's own sleep does.
    #[track_caller]
    pub fn sleep(duration: Duration) -> Sleep {
        const FAR_FUTURE: Duration = Duration::from_secs(86_400 * 365 * 30);
        let now = Instant::now();
        sleep_until(
            now.checked_add(duration)
                .unwrap_or_else(|| now + FAR_FUTURE),
        )
    }

    /// The deadline passed before the future completed.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Elapsed(());

    impl fmt::Display for Elapsed {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("deadline has elapsed")
        }
    }

    impl std::error::Error for Elapsed {}

    impl From<Elapsed> for std::io::Error {
        fn from(_: Elapsed) -> Self {
            Self::from(std::io::ErrorKind::TimedOut)
        }
    }

    /// A future limited by a deadline ([`timeout`], [`timeout_at`]): the
    /// future first, then the [`Sleep`], as the runtime's own timeouts.
    #[must_use = "futures do nothing unless awaited"]
    pub struct Timeout<F> {
        future: F,
        sleep: Sleep,
    }

    impl<F> fmt::Debug for Timeout<F> {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("Timeout")
                .field("sleep", &self.sleep)
                .finish_non_exhaustive()
        }
    }

    impl<F> Timeout<F> {
        pub const fn get_ref(&self) -> &F {
            &self.future
        }

        pub const fn get_mut(&mut self) -> &mut F {
            &mut self.future
        }

        pub fn into_inner(self) -> F {
            self.future
        }
    }

    impl<F: Future> Future for Timeout<F> {
        type Output = Result<F::Output, Elapsed>;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            // SAFETY: `future` and `sleep` are structurally pinned (never
            // moved while pinned: `into_inner` takes `self` by value, and
            // `Timeout` has no `Drop`).
            let this = unsafe { self.get_unchecked_mut() };
            if let Poll::Ready(output) = unsafe { Pin::new_unchecked(&mut this.future) }.poll(cx) {
                return Poll::Ready(Ok(output));
            }
            unsafe { Pin::new_unchecked(&mut this.sleep) }
                .poll(cx)
                .map(|()| Err(Elapsed(())))
        }
    }

    /// Requires `future` to complete within `duration`.
    #[track_caller]
    pub fn timeout<F: IntoFuture>(duration: Duration, future: F) -> Timeout<F::IntoFuture> {
        Timeout {
            future: future.into_future(),
            sleep: sleep(duration),
        }
    }

    /// Requires `future` to complete before `deadline`.
    #[track_caller]
    pub fn timeout_at<F: IntoFuture>(deadline: Instant, future: F) -> Timeout<F::IntoFuture> {
        Timeout {
            future: future.into_future(),
            sleep: sleep_until(deadline),
        }
    }

    /// Ticks at a fixed period ([`interval`], [`interval_at`]); the first tick
    /// completes at once, and missed ticks fire at once (burst, the runtime's
    /// default), each keeping its scheduled time.
    pub struct Interval {
        sleep: Pin<Box<Sleep>>,
        period: Duration,
    }

    impl fmt::Debug for Interval {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("Interval")
                .field("period", &self.period)
                .finish_non_exhaustive()
        }
    }

    impl Interval {
        /// Waits for the next tick, returning its scheduled time.
        pub async fn tick(&mut self) -> Instant {
            std::future::poll_fn(|cx| self.poll_tick(cx)).await
        }

        /// Polls for the next tick.
        pub fn poll_tick(&mut self, cx: &mut Context<'_>) -> Poll<Instant> {
            if self.sleep.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            let tick = self.sleep.deadline();
            self.sleep.as_mut().reset(tick + self.period);
            Poll::Ready(tick)
        }

        /// Restarts the schedule: the next tick is one period from now (on
        /// the interval's clock).
        pub fn reset(&mut self) {
            let now = match &self.sleep.kind {
                SleepKind::Host(_) => host::Instant::now(),
                SleepKind::Virtual(sleep) => sleep.clock().now(),
            };
            self.sleep.as_mut().reset(Instant(now + self.period));
        }

        /// The period.
        #[must_use]
        pub const fn period(&self) -> Duration {
            self.period
        }
    }

    /// Ticks every `period`, the first tick at once.
    ///
    /// # Panics
    /// When `period` is zero.
    #[must_use]
    #[track_caller]
    pub fn interval(period: Duration) -> Interval {
        interval_at(Instant::now(), period)
    }

    /// Ticks every `period` from `start`.
    ///
    /// # Panics
    /// When `period` is zero.
    #[must_use]
    #[track_caller]
    pub fn interval_at(start: Instant, period: Duration) -> Interval {
        assert!(period > Duration::ZERO, "`period` must be non-zero.");
        Interval {
            sleep: Box::pin(sleep_until(start)),
            period,
        }
    }
}
