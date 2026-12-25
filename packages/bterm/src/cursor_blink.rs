//! When a blinking cursor shows and hides.
//!
//! The window draws nothing while idle, so every change of phase must be painted by the pass
//! that makes it, and a blinking cursor must ask for its next wake. Both are answers of
//! [`CursorBlink::step`], which every pass of the window takes.

use std::time::{Duration, Instant};

/// The blinking of the window's cursor.
#[derive(Debug, Default)]
pub struct CursorBlink {
    /// When the cursor next shows or hides, while it blinks.
    next: Option<Instant>,
    /// When it stops blinking and stays shown; `None` before the first activity.
    until: Option<Instant>,
    /// Whether a key or a move restarts the blinking with the cursor shown.
    restart: bool,
}

/// What one pass of the window does for its cursor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlinkStep {
    /// Show (`true`) or hide the cursor now, and repaint it.
    pub shown: Option<bool>,
    /// Wake the window then, for the next step.
    pub wake_at: Option<Instant>,
}

impl CursorBlink {
    /// A key, or output that moved the cursor, at `now`: the cursor shows, and blinks for
    /// `timeout` longer (without end when zero).
    pub fn activity(&mut self, now: Instant, timeout: Duration) {
        let timeout = if timeout.is_zero() {
            Duration::from_secs(u64::from(u32::MAX))
        } else {
            timeout
        };
        self.until = Some(now + timeout);
        self.restart = true;
    }

    /// The step at `now` for a cursor that is `shown` or in its hidden phase; `blinks` is
    /// whether it should blink at all (its program or the configuration asks, and the window
    /// has focus). A cursor that does not blink, or no longer, shows steadily.
    pub fn step(
        &mut self,
        now: Instant,
        interval: Duration,
        blinks: bool,
        shown: bool,
    ) -> BlinkStep {
        let restart = std::mem::take(&mut self.restart);
        if !blinks || self.until.is_none_or(|until| now >= until) {
            self.next = None;
            return BlinkStep {
                shown: (!shown).then_some(true),
                wake_at: None,
            };
        }
        let change = match self.next {
            Some(next) if !restart && now < next => None,
            Some(_) if !restart => {
                self.next = Some(now + interval);
                Some(!shown)
            }
            _ => {
                self.next = Some(now + interval);
                (!shown).then_some(true)
            }
        };
        BlinkStep {
            shown: change,
            wake_at: self.next,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_millis(500);
    const TIMEOUT: Duration = Duration::from_secs(2);

    /// With no other activity, the wakes a blinking cursor asks for are enough to show and
    /// hide it in turn, and it ends shown with nothing left to wake the window.
    #[test]
    fn a_cursor_blinks_on_its_own_wakes_and_ends_shown() {
        let start = Instant::now();
        let mut blink = CursorBlink::default();
        blink.activity(start, TIMEOUT);
        let (mut now, mut shown, mut phases) = (start, true, Vec::new());
        loop {
            let step = blink.step(now, INTERVAL, true, shown);
            if let Some(phase) = step.shown {
                shown = phase;
                phases.push(phase);
            }
            let Some(wake) = step.wake_at else { break };
            assert!(wake > now, "each wake is later than the last");
            now = wake;
        }
        assert_eq!(phases, [false, true, false, true]);
        assert!(shown);
        assert_eq!(now, start + TIMEOUT);
    }

    /// A key or output in the hidden phase shows the cursor in that same pass, whatever draws
    /// next.
    #[test]
    fn activity_shows_a_hidden_cursor_at_once() {
        let start = Instant::now();
        let mut blink = CursorBlink::default();
        blink.activity(start, TIMEOUT);
        assert_eq!(blink.step(start, INTERVAL, true, true).shown, None);
        let hidden = start + INTERVAL;
        assert_eq!(blink.step(hidden, INTERVAL, true, true).shown, Some(false));
        let key = hidden + Duration::from_millis(100);
        blink.activity(key, TIMEOUT);
        let step = blink.step(key, INTERVAL, true, false);
        assert_eq!(step.shown, Some(true));
        assert_eq!(step.wake_at, Some(key + INTERVAL), "a whole phase shown");
    }

    #[test]
    fn a_cursor_that_stops_blinking_shows_and_asks_for_no_wake() {
        let start = Instant::now();
        let mut blink = CursorBlink::default();
        assert_eq!(
            blink.step(start, INTERVAL, true, true),
            BlinkStep::default(),
            "nothing blinks before the first output"
        );
        blink.activity(start, Duration::ZERO);
        let _ = blink.step(start, INTERVAL, true, true);
        let hidden = start + INTERVAL;
        assert_eq!(blink.step(hidden, INTERVAL, true, true).shown, Some(false));
        // Focus went elsewhere.
        assert_eq!(
            blink.step(hidden, INTERVAL, false, false),
            BlinkStep {
                shown: Some(true),
                wake_at: None
            }
        );
        let late = start + Duration::from_secs(1_000_000);
        assert!(blink.step(late, INTERVAL, true, true).wake_at.is_some());
    }
}
