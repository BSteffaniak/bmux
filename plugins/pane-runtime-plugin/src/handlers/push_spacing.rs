//! How far apart the frames pushed to an attach client are while output keeps coming.
//!
//! A client on this machine takes a frame in well under a millisecond, so its window alone lets a
//! program that floods its terminal have thousands of frames a second built, drawn and written:
//! many times what any display shows, at the cost of the program's own speed. After a short burst
//! frames therefore keep a minimum gap, a shorter one while the client may be waiting for an answer.
//!
//! What is left out is only ever an intermediate state: frames are built when sent, and the one
//! held for the gap is sent when it ends.

use std::time::Duration;
use switchy_time::Instant;

/// The least time between two frames while output keeps coming.
const GAP: Duration = Duration::from_millis(2);

/// Frames sent without a gap after a rest, so that a program's repaint that arrives in a few
/// reads is shown as soon as it is there.
const BURST: u32 = 4;

/// Without a frame for this long, output has rested.
const REST: Duration = Duration::from_millis(8);

/// How long after a client's input its frames follow closer. Which frame answers the input cannot
/// be told apart in the output of a busy program.
const INPUT_WINDOW: Duration = Duration::from_millis(100);

/// The longest a frame waits in that window for the client to apply the one before it. Until it
/// has, another would only queue, and building it slows the reader the answer has to come through:
/// keys would take longer to show, not less. A gap of a fixed length costs cheap frames more than
/// it saves, as timers count in milliseconds.
const INPUT_GAP_MOST: Duration = Duration::from_millis(1);

/// The spacing of one client's pushed frames.
#[derive(Debug, Default)]
pub(super) struct PushSpacing {
    last_sent: Option<Instant>,
    /// Frames sent since the last rest, up to [`BURST`].
    run: u32,
    input_at: Option<Instant>,
    /// No frame was sent since the last input.
    first_after_input: bool,
    /// Something will wake the client when the gap ends.
    waking: bool,
}

impl PushSpacing {
    /// How long the next frame has to wait at `now`, or `None` when it may go at once. The client
    /// has yet to apply `in_flight` frames.
    pub(super) fn wait(&self, now: Instant, in_flight: u64) -> Option<Duration> {
        let since = |at: Instant| now.saturating_duration_since(at);
        if self.run < BURST || self.first_after_input {
            return None;
        }
        let input = self.input_at.is_some_and(|at| since(at) < INPUT_WINDOW);
        let gap = match (input, in_flight) {
            (false, _) => GAP,
            (true, 0) => return None,
            (true, _) => INPUT_GAP_MOST,
        };
        let left = gap.saturating_sub(since(self.last_sent?));
        (!left.is_zero()).then_some(left)
    }

    /// A frame was sent at `now`.
    pub(super) fn sent(&mut self, now: Instant) {
        let rested = self
            .last_sent
            .is_none_or(|at| now.saturating_duration_since(at) >= REST);
        self.run = if rested { 1 } else { (self.run + 1).min(BURST) };
        self.last_sent = Some(now);
        self.first_after_input = false;
    }

    /// The next frame goes at once: it starts the client over.
    pub(super) const fn end(&mut self) {
        self.run = 0;
        self.last_sent = None;
    }

    /// The client sent input at `now`. Returns whether a frame was waiting, which may go now.
    pub(super) const fn input(&mut self, now: Instant) -> bool {
        self.input_at = Some(now);
        self.first_after_input = true;
        self.waking
    }

    /// Whether the caller has to see to it that the client is woken when the gap ends.
    pub(super) const fn start_waking(&mut self) -> bool {
        !std::mem::replace(&mut self.waking, true)
    }

    /// The gap a wake was awaited for has ended.
    pub(super) const fn woken(&mut self) {
        self.waking = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl PushSpacing {
        /// For tests that push at the real time: count the last frame and the last input from an
        /// hour ahead, so that no gap or input window ends while the test runs, however slow the
        /// machine is. The next frame sent counts from the real time again.
        pub(in crate::handlers) fn hold(&mut self) {
            let ahead = Instant::now() + Duration::from_hours(1);
            self.last_sent = self.last_sent.map(|_| ahead);
            self.input_at = self.input_at.map(|_| ahead);
        }
    }

    const fn us(micros: u64) -> Duration {
        Duration::from_micros(micros)
    }

    /// Frames sent at the times in `offered` that may go at once.
    fn sent(spacing: &mut PushSpacing, start: Instant, offered: impl Iterator<Item = u64>) -> u32 {
        let mut frames = 0;
        for at in offered {
            let now = start + us(at);
            if spacing.wait(now, 1).is_none() {
                spacing.sent(now);
                frames += 1;
            }
        }
        frames
    }

    #[test]
    fn a_flood_keeps_the_gap_after_its_first_frames() {
        let start = Instant::now();
        let mut spacing = PushSpacing::default();
        // Output every 100 us for a second.
        let frames = sent(&mut spacing, start, (0..10_000).map(|step| step * 100));
        assert!((500..=505).contains(&frames), "{frames} frames");
        // The next one waits for what is left of the gap, never longer.
        let last = spacing.last_sent.unwrap();
        assert_eq!(spacing.wait(last, 0), Some(GAP));
        assert_eq!(spacing.wait(last + us(1500), 0), Some(us(500)));
        assert_eq!(spacing.wait(last + GAP, 0), None);
    }

    #[test]
    fn an_animation_loses_no_frame() {
        let start = Instant::now();
        let mut spacing = PushSpacing::default();
        // 60 repaints a second, each arriving in four reads right after one another.
        let reads =
            (0..60_u64).flat_map(|frame| (0..4).map(move |read| frame * 16_667 + read * 50));
        assert_eq!(sent(&mut spacing, start, reads), 240);
    }

    #[test]
    fn after_input_a_frame_goes_once_the_one_before_it_is_applied() {
        let start = Instant::now();
        let mut spacing = PushSpacing::default();
        sent(&mut spacing, start, (0..10).map(|step| step * 100));
        let key = start + us(1000);
        assert!(spacing.wait(key, 0).is_some());
        assert!(!spacing.input(key), "no wake was awaited");
        assert_eq!(spacing.wait(key, 3), None, "the first goes at once");
        spacing.sent(key);
        assert_eq!(spacing.wait(key, 0), None);
        // A client that is far away, or slow, is not waited for longer than this.
        assert_eq!(spacing.wait(key, 1), Some(INPUT_GAP_MOST));
        assert_eq!(spacing.wait(key + INPUT_GAP_MOST, 1), None);
        // Output every 100 us through the window, then for as long again.
        let frames = sent(&mut spacing, key, (1..1000).map(|step| step * 100));
        assert_eq!(frames, 99);
        let after = key + INPUT_WINDOW;
        spacing.sent(after);
        assert_eq!(spacing.wait(after, 0), Some(GAP));
    }

    #[test]
    fn one_wake_is_awaited_at_a_time_and_input_ends_the_wait() {
        let mut spacing = PushSpacing::default();
        assert!(spacing.start_waking());
        assert!(!spacing.start_waking());
        assert!(spacing.input(Instant::now()));
        spacing.woken();
        assert!(spacing.start_waking());
    }

    #[test]
    fn a_client_started_over_waits_for_nothing() {
        let start = Instant::now();
        let mut spacing = PushSpacing::default();
        sent(&mut spacing, start, 0..10);
        assert!(spacing.wait(start + us(10), 0).is_some());
        spacing.end();
        assert_eq!(spacing.wait(start + us(10), 0), None);
    }
}
