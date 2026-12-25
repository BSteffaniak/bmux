//! How often the window animates and polls: once per frame of its monitor.
use std::time::{Duration, Instant};

/// One display frame when the monitor does not report its refresh rate (60 Hz).
const FALLBACK_FRAME_INTERVAL: Duration = Duration::from_nanos(16_666_667);
/// Bounds on a reported frame interval: faster than 500 Hz or slower than 20 Hz is taken as
/// a misreport (some drivers report 0 or 1 Hz for virtual outputs).
const MIN_FRAME_INTERVAL: Duration = Duration::from_millis(2);
const MAX_FRAME_INTERVAL: Duration = Duration::from_millis(50);
/// How long a monitor's refresh rate is trusted before it is read again (the window may
/// have moved to another monitor).
const REFRESH_RECHECK: Duration = Duration::from_secs(1);

/// One frame at `refresh_millihertz`, bounded; 60 Hz when unknown or implausible.
pub(super) fn frame_interval(refresh_millihertz: Option<u32>) -> Duration {
    refresh_millihertz
        .filter(|millihertz| *millihertz > 0)
        .map(|millihertz| Duration::from_nanos(1_000_000_000_000 / u64::from(millihertz)))
        .filter(|interval| (MIN_FRAME_INTERVAL..=MAX_FRAME_INTERVAL).contains(interval))
        .unwrap_or(FALLBACK_FRAME_INTERVAL)
}

/// The window's animation and polling cadence: one frame of the monitor it is on, read
/// from the platform at most once per [`REFRESH_RECHECK`].
#[derive(Debug, Default)]
pub(super) struct FrameCadence {
    interval: Option<Duration>,
    checked: Option<Instant>,
}

impl FrameCadence {
    pub(super) fn interval(
        &mut self,
        now: Instant,
        refresh_millihertz: impl FnOnce() -> Option<u32>,
    ) -> Duration {
        if let (Some(interval), Some(checked)) = (self.interval, self.checked)
            && now.saturating_duration_since(checked) < REFRESH_RECHECK
        {
            return interval;
        }
        let interval = frame_interval(refresh_millihertz());
        self.interval = Some(interval);
        self.checked = Some(now);
        interval
    }

    /// Read the monitor again on next use (the window moved, resized or resumed).
    pub(super) fn invalidate(&mut self) {
        self.checked = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_interval_follows_the_monitor_refresh_rate() {
        assert_eq!(
            frame_interval(Some(60_000)),
            Duration::from_nanos(16_666_666)
        );
        assert_eq!(
            frame_interval(Some(144_000)),
            Duration::from_nanos(6_944_444)
        );
        assert_eq!(
            frame_interval(Some(240_000)),
            Duration::from_nanos(4_166_666)
        );
        assert_eq!(
            frame_interval(Some(30_000)),
            Duration::from_nanos(33_333_333)
        );
        // Unknown or implausible rates fall back to 60 Hz.
        for misreport in [None, Some(0), Some(1_000), Some(10_000_000)] {
            assert_eq!(frame_interval(misreport), FALLBACK_FRAME_INTERVAL);
        }
    }

    #[test]
    fn frame_cadence_reads_the_monitor_at_most_once_per_recheck() {
        let start = Instant::now();
        let mut cadence = FrameCadence::default();
        let reads = std::cell::Cell::new(0);
        let read = |rate| {
            reads.set(reads.get() + 1);
            Some(rate)
        };
        assert_eq!(
            cadence.interval(start, || read(120_000)),
            frame_interval(Some(120_000))
        );
        // Within the recheck window the cached interval is used.
        assert_eq!(
            cadence.interval(start + REFRESH_RECHECK / 2, || read(60_000)),
            frame_interval(Some(120_000))
        );
        assert_eq!(reads.get(), 1);
        // After it, or once invalidated, the monitor is read again.
        assert_eq!(
            cadence.interval(start + REFRESH_RECHECK, || read(60_000)),
            frame_interval(Some(60_000))
        );
        cadence.invalidate();
        assert_eq!(
            cadence.interval(start + REFRESH_RECHECK, || read(144_000)),
            frame_interval(Some(144_000))
        );
        assert_eq!(reads.get(), 3);
    }
}
