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
//! arithmetic.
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
