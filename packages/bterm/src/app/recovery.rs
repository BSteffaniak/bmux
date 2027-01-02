//! When a failed presentation is tried again, and when its renderer is rebuilt.
use super::Deadline;
use bterm_native_renderer::RenderError;
use std::time::{Duration, Instant};

/// How often a failed presentation is tried again before its renderer is rebuilt.
pub(super) const PRESENT_RETRIES: u8 = 3;
/// The wait before the first retry; each later one waits twice as long.
const FIRST_RETRY: Duration = Duration::from_millis(50);
/// The wait after the first rebuild that did not help, and how often it doubles.
const FIRST_REBUILD: Duration = Duration::from_millis(250);
const REBUILD_DOUBLINGS: u32 = 4;

/// How long to wait before rebuilding the renderer again after `attempts` rebuilds that showed
/// no frame: doubling from a quarter second, at most four seconds.
pub(super) fn recovery_delay(attempts: u32) -> Duration {
    FIRST_REBUILD * (1 << attempts.saturating_sub(1).min(REBUILD_DOUBLINGS))
}

/// When a renderer that keeps failing is rebuilt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rebuild {
    Now,
    After(Duration),
    /// A rebuild is waiting already.
    Waiting,
}

/// When to rebuild a renderer whose presentation fails, after `attempts` rebuilds that showed no
/// frame. The first is tried at once; a rebuild may succeed and still not help, so those after
/// it wait as after a failed one.
pub(super) fn next_rebuild(attempts: u32, waiting: bool) -> Rebuild {
    match (waiting, attempts) {
        (true, _) => Rebuild::Waiting,
        (false, 0) => Rebuild::Now,
        (false, attempts) => Rebuild::After(recovery_delay(attempts)),
    }
}

/// What a window does at a new size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NewSize {
    /// Nothing can be drawn: the attachment is told so.
    Suspend,
    /// Lay out and draw at the new size.
    Draw,
    /// Its renderer waits to be rebuilt, which takes the size it finds then.
    AwaitRebuild,
}

/// What follows a resize. A window whose renderer waits to be rebuilt (`rebuilding`) stays
/// active: suspended, nothing would rebuild it and it would never be drawn again.
pub(super) const fn after_resize(empty: bool, renderer: bool, rebuilding: bool) -> NewSize {
    match (empty, renderer, rebuilding) {
        (true, _, _) | (false, false, false) => NewSize::Suspend,
        (false, true, _) => NewSize::Draw,
        (false, false, true) => NewSize::AwaitRebuild,
    }
}

/// The retries left for the current presentation, and when the next one is due.
#[derive(Default)]
pub(super) struct RetryBudget {
    pub(super) attempts: u8,
    pub(super) due: Option<Instant>,
}

impl RetryBudget {
    pub(super) fn schedule(&mut self, now: Instant) -> Option<Duration> {
        if self.due.is_some() {
            return Some(Duration::ZERO);
        }
        if self.attempts >= PRESENT_RETRIES {
            return None;
        }
        let delay = FIRST_RETRY * (1 << self.attempts);
        self.attempts += 1;
        self.due = Some(now + delay);
        Some(delay)
    }

    pub(super) fn take_due(&mut self, now: Instant) -> bool {
        if self.due.is_some_and(|due| now >= due) {
            self.due = None;
            true
        } else {
            false
        }
    }
}

/// What follows a picture that could not be shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NextTry {
    /// Draw again at this moment, which the window has to be woken for.
    At(Instant),
    /// Only a new renderer can help.
    Rebuild,
}

/// The pictures a window makes itself before the attachment's first frame: the startup and
/// start screens. Nothing else is drawn then, so nothing else meets a failure of theirs and
/// recovers from it.
#[derive(Default)]
pub(super) struct OwnPictures {
    budget: RetryBudget,
    again: Deadline,
    /// Whether the last picture could not be shown.
    failing: bool,
}

impl OwnPictures {
    /// Whether to draw at `now`. While a failed picture waits for its next try, asks `wake` for
    /// that moment.
    pub(super) fn may_draw(&mut self, now: Instant, wake: impl FnOnce(Instant)) -> bool {
        !self.again.is_set() || self.again.reached(now, wake)
    }

    /// The `what` could not be shown. Says so once, until a picture is shown again.
    pub(super) fn failed(
        &mut self,
        (what, error): (&str, &RenderError),
        now: Instant,
        say: impl FnOnce(String),
    ) -> NextTry {
        let first = !std::mem::replace(&mut self.failing, true);
        if first {
            say(format!("cannot show the {what}, trying again: {error}"));
        }
        let _ = self.budget.take_due(now);
        let delay = match error {
            // The renderer says it is of no more use.
            RenderError::Device(_) => None,
            // Usually the surface no longer fitted the window, and does now.
            RenderError::Surface(_) if first => Some(Duration::ZERO),
            _ => self.budget.schedule(now),
        };
        if let Some(delay) = delay {
            self.again.set(now + delay);
            return NextTry::At(now + delay);
        }
        self.budget = RetryBudget::default();
        NextTry::Rebuild
    }

    pub(super) const fn failing(&self) -> bool {
        self.failing
    }

    /// A picture is shown, whoever made it.
    pub(super) fn shown(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_rebuilds_back_off_to_a_few_seconds() {
        assert_eq!(recovery_delay(1), Duration::from_millis(250));
        assert_eq!(recovery_delay(2), Duration::from_millis(500));
        assert_eq!(recovery_delay(5), Duration::from_secs(4));
        assert_eq!(recovery_delay(50), Duration::from_secs(4));
    }

    /// Rebuilds that succeed but never lead to a frame, for a night.
    #[test]
    fn rebuilds_that_do_not_help_back_off_too() {
        assert_eq!(next_rebuild(0, false), Rebuild::Now);
        assert_eq!(next_rebuild(3, true), Rebuild::Waiting);
        let night = Duration::from_secs(8 * 60 * 60);
        let (mut at, mut rebuilds) = (Duration::ZERO, 0);
        while at < night {
            match next_rebuild(rebuilds, false) {
                Rebuild::Now => {}
                Rebuild::After(delay) => at += delay,
                Rebuild::Waiting => panic!("nothing waits"),
            }
            rebuilds += 1;
        }
        assert!(u64::from(rebuilds) <= night.as_secs() / 4 + 5, "{rebuilds}");
    }

    /// A window resized while its renderer waits to be rebuilt goes on waiting for it, and one
    /// without an area does when it has one again.
    #[test]
    fn a_resize_does_not_give_up_a_waiting_rebuild() {
        assert_eq!(after_resize(false, false, true), NewSize::AwaitRebuild);
        assert_eq!(after_resize(true, false, true), NewSize::Suspend);
        assert_eq!(after_resize(false, true, false), NewSize::Draw);
        assert_eq!(after_resize(true, true, false), NewSize::Suspend);
        assert_eq!(after_resize(false, false, false), NewSize::Suspend);
    }

    /// The window as [`OwnPictures`] sees it: it may be woken at any time, every millisecond
    /// here, and a picture fails until `mends`.
    fn draw_every_millisecond(
        error: &RenderError,
        mends: impl Fn(u32, u32) -> bool,
    ) -> (u32, u32, Vec<String>) {
        let began = Instant::now();
        let (mut pictures, mut said) = (OwnPictures::default(), Vec::new());
        let (mut tries, mut rebuilds) = (0, 0);
        let mut rebuild_at: Option<Instant> = None;
        for now in (0..24_000).map(|ms| began + Duration::from_millis(ms)) {
            if let Some(at) = rebuild_at {
                if now < at {
                    continue;
                }
                rebuild_at = None;
                rebuilds += 1;
            }
            if !pictures.may_draw(now, |_| {}) {
                continue;
            }
            tries += 1;
            if mends(tries, rebuilds) {
                pictures.shown();
                break;
            }
            let next = pictures.failed(("start screen", error), now, |line| said.push(line));
            if next == NextTry::Rebuild {
                match next_rebuild(rebuilds, false) {
                    Rebuild::Now => rebuild_at = Some(now),
                    Rebuild::After(delay) => rebuild_at = Some(now + delay),
                    Rebuild::Waiting => panic!("nothing waits"),
                }
            }
        }
        (tries, rebuilds, said)
    }

    /// A renderer that said it has to be made anew drew the start screen 19 000 times in 24 s,
    /// each time with a line in the log, and was never made anew.
    #[test]
    fn a_start_screen_whose_renderer_is_broken_gets_a_new_one_at_once() {
        let broken = RenderError::Device("renderer must be recreated".into());
        let (tries, rebuilds, said) = draw_every_millisecond(&broken, |_, rebuilds| rebuilds > 0);
        assert_eq!((tries, rebuilds), (2, 1));
        assert_eq!(said.len(), 1, "{said:?}");
    }

    #[test]
    fn a_start_screen_that_never_shows_is_tried_seldom_and_reported_once() {
        for error in [
            RenderError::Device("broken".into()),
            RenderError::Surface("outdated".into()),
            RenderError::Capacity("too large"),
        ] {
            let (tries, rebuilds, said) = draw_every_millisecond(&error, |_, _| false);
            assert!((2..=45).contains(&tries), "{error}: {tries}");
            assert!((5..=12).contains(&rebuilds), "{error}: {rebuilds}");
            assert_eq!(said.len(), 1, "{said:?}");
        }
    }

    /// A surface is often outdated just after a resize: no pause, no new renderer.
    #[test]
    fn an_outdated_surface_costs_the_start_screen_one_picture() {
        let outdated = RenderError::Surface("surface outdated; reconfigured".into());
        let now = Instant::now();
        let mut pictures = OwnPictures::default();
        let mut wakes = 0;
        let next = pictures.failed(("start screen", &outdated), now, |_| {});
        assert_eq!(next, NextTry::At(now));
        assert!(pictures.may_draw(now, |_| wakes += 1));
        assert_eq!(wakes, 0);
        // Again before anything was shown: now it waits, and asks to be woken.
        let _ = pictures.failed(("start screen", &outdated), now, |_| {});
        assert!(!pictures.may_draw(now, |at| {
            assert_eq!(at, now + FIRST_RETRY);
            wakes += 1;
        }));
        assert_eq!(wakes, 1);
        assert!(pictures.may_draw(now + FIRST_RETRY, |_| wakes += 1));
    }

    #[test]
    fn retry_budget_is_backed_off_bounded_and_never_due_early() {
        let now = Instant::now();
        let mut budget = RetryBudget::default();
        for millis in [50, 100, 200] {
            let delay = Duration::from_millis(millis);
            assert_eq!(budget.schedule(now), Some(delay));
            assert!(!budget.take_due(now));
            assert!(budget.take_due(now + delay));
            assert!(!budget.take_due(now + delay));
        }
        assert_eq!(budget.schedule(now), None);
    }
}
