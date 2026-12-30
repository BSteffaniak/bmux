//! Whether a window's frames keep coming late because of its shaders.

use std::time::{Duration, Instant};

/// Frames have to be late for two of these in a row before anybody is asked.
const PERIOD: Duration = Duration::from_secs(5);
/// A window that opens, changes its size or its shaders has this long to get going.
const SETTLE: Duration = Duration::from_secs(3);
/// After such a pause between frames, what came before says nothing about now: the machine
/// slept, or nothing moved.
const PAUSE: Duration = Duration::from_secs(2);
/// Fewer frames in a period say nothing.
const FEWEST: u32 = 3;
/// Frames that follow each other this closely, in frames of the display, are drawn one after
/// the other, as while text scrolls.
const CLOSE: u32 = 3;
/// Shaders that take less than this part of the time a frame has are not why it is late.
const BLAMED: f32 = 0.5;
/// A frame that takes this much longer than it should is late. Many displays show it one frame of
/// theirs too late, which at half their rate is half as long again: that has to count.
const LATE: f32 = 1.3;

/// One frame that was drawn.
#[derive(Debug, Clone, Copy)]
pub struct Drawn {
    pub at: Instant,
    /// How long after the one before it was wanted, if a shader wanted it.
    pub wanted: Option<Duration>,
    /// How long the display shows one.
    pub frame: Duration,
    /// What all shaders took of the GPU in a frame drawn lately, if that is known.
    pub cost: Option<Duration>,
}

/// Most frames came late for long.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Late {
    /// Frames a second that came, and that would have been in time.
    pub shown: f32,
    pub wanted: f32,
}

#[derive(Debug, Clone, Copy, Default)]
struct Period {
    frames: u32,
    late: u32,
    /// The time those frames took, and should have.
    took: Duration,
    wanted: Duration,
}

/// Watches the frames of a window.
#[derive(Debug, Clone, Copy, Default)]
pub struct Lateness {
    last: Option<Instant>,
    /// Nothing counts before it.
    from: Option<Instant>,
    period: Period,
    /// Whether the period before was late.
    before: bool,
}

impl Lateness {
    /// Begins again: something changed that takes time by itself, or nobody could see the window.
    pub fn restart(&mut self) {
        *self = Self::default();
    }

    /// Takes in a frame. Says so once most frames were late for long enough.
    pub fn drew(&mut self, drawn: Drawn) -> Option<Late> {
        let now = drawn.at;
        let took = now.saturating_duration_since(self.last.replace(now).unwrap_or(now));
        if took > PAUSE {
            self.from = None;
        }
        let from = *self.from.get_or_insert_with(|| {
            (self.period, self.before) = (Period::default(), false);
            now + SETTLE
        });
        if now < from || took.is_zero() {
            return None;
        }
        self.count(&drawn, took);
        if now.saturating_duration_since(from) < PERIOD {
            return None;
        }
        self.from = Some(now);
        let period = std::mem::take(&mut self.period);
        let late = period.frames >= FEWEST && period.late * 2 > period.frames;
        #[allow(clippy::cast_precision_loss)] // Frames of a few seconds.
        let rate = |time: Duration| period.frames as f32 / time.as_secs_f32().max(f32::EPSILON);
        (std::mem::replace(&mut self.before, late) && late).then(|| Late {
            shown: rate(period.took),
            wanted: rate(period.wanted),
        })
    }

    fn count(&mut self, drawn: &Drawn, took: Duration) {
        let cost = drawn.cost;
        let close = took <= (drawn.frame * CLOSE).max(cost.unwrap_or_default() * 2);
        let wanted = match drawn.wanted {
            Some(wanted) => wanted.max(drawn.frame),
            // It came for other reasons, which only a frame after the other tells about.
            None if close => drawn.frame,
            None => return,
        };
        let blamed = cost.is_none_or(|cost| cost >= wanted.mul_f32(BLAMED));
        let late = took > wanted.mul_f32(LATE) && (drawn.wanted.is_some() || cost > Some(wanted));
        self.period.frames += 1;
        self.period.late += u32::from(late && blamed);
        self.period.took += took;
        self.period.wanted += wanted;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_micros(16_667);

    /// Draws frames, each `apart` from the one before, and says when lateness was found.
    fn play(
        seconds: u64,
        wanted: Option<u64>,
        cost: Option<u64>,
        apart: impl Fn(u64) -> u64,
    ) -> Option<(u64, Late)> {
        let start = Instant::now();
        let mut lateness = Lateness::default();
        let mut ms = 0;
        while ms < seconds * 1_000 {
            let late = lateness.drew(Drawn {
                at: start + Duration::from_millis(ms),
                wanted: wanted.map(Duration::from_millis),
                frame: FRAME,
                cost: cost.map(Duration::from_millis),
            });
            if let Some(late) = late {
                return Some((ms / 1_000, late));
            }
            ms += apart(ms);
        }
        None
    }

    #[test]
    fn a_look_that_stays_late_is_found_after_some_time() {
        let (after, late) = play(60, Some(17), Some(40), |_| 42).expect("late");
        assert!((12..=14).contains(&after), "{after}");
        assert!((late.shown - 23.8).abs() < 0.5, "{late:?}");
        assert!((late.wanted - 58.8).abs() < 2.0, "{late:?}");
        // One frame of a common display too late, at half its rate.
        assert!(play(60, Some(33), Some(45), |_| 50).is_some());
        // Where the GPU's work cannot be timed, too.
        assert!(play(60, Some(17), None, |_| 42).is_some());
        // Even one that hardly gets anywhere.
        assert!(play(60, Some(33), Some(900), |_| 900).is_some());
    }

    #[test]
    fn a_slow_frame_that_is_in_time_is_not_late() {
        assert!(play(60, Some(33), Some(24), |_| 33).is_none());
        assert!(play(60, Some(33), Some(24), |_| 40).is_none());
    }

    #[test]
    fn spikes_and_pauses_do_not_count() {
        // A second of trouble in every four.
        let spiky = |ms: u64| if ms % 4_000 < 1_000 { 60 } else { 17 };
        assert!(play(120, Some(17), Some(12), spiky).is_none());
        // Six bad seconds after opening.
        let slow = |ms: u64| if ms < 7_000 { 80 } else { 17 };
        assert!(play(60, Some(17), Some(12), slow).is_none());
        // It never moves for long.
        let short = |ms: u64| if ms % 9_000 > 6_000 { 3_000 } else { 50 };
        assert!(play(120, Some(17), Some(40), short).is_none());
    }

    #[test]
    fn others_are_not_blamed_on_shaders() {
        assert!(play(60, Some(17), Some(2), |_| 42).is_none());
    }

    #[test]
    fn scrolling_counts_but_typing_does_not() {
        assert!(play(60, None, Some(40), |_| 42).is_some());
        assert!(play(60, None, Some(5), |_| 17).is_none());
        // Slow output, each line drawn in time.
        assert!(play(60, None, Some(10), |_| 200).is_none());
    }
}
