//! When the window's next new frame is shown, and whether anybody could see it.
use std::time::{Duration, Instant};

use bmux_frontend_runtime::input::InputEvent;
use bterm_native_platform::PlatformEvent;

/// How often a covered window takes a frame, only to discard it. Its attachment composes one
/// after another as they are taken, so this is also how often it composes unseen.
const DISCARD_INTERVAL: Duration = Duration::from_millis(100);
/// How long a compositor may take to ask for the frame after one shown, before the window
/// counts as covered. Wayland says in no other way that a window cannot be seen.
const CALLBACK_LATE: Duration = Duration::from_millis(250);
/// How often a window whose compositor asks for nothing shows a frame all the same: were the
/// compositor's answer lost, the window would otherwise never change again.
const CALLBACK_LOST: Duration = Duration::from_secs(1);

/// What to do with new output now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Turn {
    Show,
    /// Leave it for a newer frame to replace, until then.
    Wait(Instant),
    /// Nobody can see it: refuse it, so its producer goes on, but show nothing.
    Discard,
}

/// Decides from the clock, the window's visibility and the frames shown before.
#[derive(Default)]
pub(super) struct OutputPacer {
    /// The window system said the window is covered.
    covered: bool,
    /// Since when the compositor owes an answer to a frame shown (Wayland only).
    unanswered: Option<Instant>,
    /// When something last said that the window is seen.
    seen: Option<Instant>,
    /// When output was last shown.
    shown: Option<Instant>,
    /// From when the next output may be shown at the display's rate.
    free: Option<Instant>,
    discarded: Option<Instant>,
    /// Whether output was discarded that the window does not show.
    outdated: bool,
}

impl OutputPacer {
    /// Whether nobody can see the window.
    pub(super) fn hidden(&self, now: Instant) -> bool {
        self.covered
            || self
                .silent_since()
                .is_some_and(|since| now >= since + CALLBACK_LATE)
    }

    /// Since when nothing says that the window is seen, though its compositor should.
    fn silent_since(&self) -> Option<Instant> {
        self.unanswered
            .map(|since| self.seen.map_or(since, |seen| seen.max(since)))
    }

    /// When a window hidden only by its compositor's silence shows output all the same.
    fn lost_at(&self) -> Option<Instant> {
        let since = self.silent_since().filter(|_| !self.covered)?;
        Some(self.shown.map_or(since, |shown| shown.max(since)) + CALLBACK_LOST)
    }

    /// What to do with new output at `now`. It is `limited` to the display's rate where frames
    /// shown faster would only replace each other unseen, not where the surface keeps the pace
    /// itself or was asked not to.
    pub(super) fn turn(&self, now: Instant, limited: bool) -> Turn {
        if self.hidden(now) {
            if self.lost_at().is_some_and(|at| now >= at) {
                return Turn::Show;
            }
            return match self.discarded.map(|last| last + DISCARD_INTERVAL) {
                Some(next) if now < next => Turn::Wait(next),
                _ => Turn::Discard,
            };
        }
        // One frame may come early, so that a key's echo right after other output is not held
        // back; more in a row wait for the display.
        match self.free.filter(|_| limited) {
            Some(free) if now < free => Turn::Wait(free),
            _ => Turn::Show,
        }
    }

    /// New output was shown at `now`; `interval` is one frame of the display.
    pub(super) fn shown(&mut self, now: Instant, interval: Duration) {
        self.free = Some(self.free.map_or(now, |free| (free + interval).max(now)));
        self.shown = Some(now);
        self.outdated = false;
    }

    pub(super) fn discarded(&mut self, now: Instant) {
        self.discarded = Some(now);
        self.outdated = true;
    }

    /// Take note of what `event` says about the window's visibility, and since when its
    /// compositor owes an answer. Whether it was hidden and can be seen again: then it is to
    /// be drawn.
    pub(super) fn note(
        &mut self,
        event: &PlatformEvent,
        unanswered: Option<Instant>,
        now: Instant,
    ) -> bool {
        let hidden = self.hidden(now);
        self.unanswered = unanswered;
        match event {
            PlatformEvent::Occluded(covered) => self.covered = *covered,
            // Being covered is a hint that may never be withdrawn. A window that is resized,
            // focused or pointed at is seen, or about to be.
            PlatformEvent::Resumed
            | PlatformEvent::FrameShown
            | PlatformEvent::Resized(_)
            | PlatformEvent::Focused(true)
            | PlatformEvent::Input(
                InputEvent::PointerMoved { .. }
                | InputEvent::PointerButton { .. }
                | InputEvent::Scroll { .. },
            ) => {
                self.covered = false;
                self.seen = Some(now);
            }
            _ => {}
        }
        hidden && !self.hidden(now)
    }

    /// Whether output was discarded since the last shown, once: a fresh frame is needed.
    pub(super) const fn take_outdated(&mut self) -> bool {
        std::mem::replace(&mut self.outdated, false)
    }

    /// When to ask for a fresh frame although the window seems hidden, as only its compositor's
    /// silence says so: see [`CALLBACK_LOST`].
    pub(super) fn refresh_due(&self) -> Option<Instant> {
        self.lost_at().filter(|_| self.outdated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_millis(10);

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    /// Offer a frame every millisecond for `millis`: when each was shown.
    fn flood(pacer: &mut OutputPacer, start: Instant, millis: u64, limited: bool) -> Vec<u64> {
        (0..millis)
            .filter(|at| {
                let now = start + ms(*at);
                let show = pacer.turn(now, limited) == Turn::Show;
                if show {
                    pacer.shown(now, FRAME);
                }
                show
            })
            .collect()
    }

    #[test]
    fn a_key_after_a_pause_is_answered_at_once_and_so_is_one_right_after_output() {
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        for at in [ms(0), ms(1), ms(500), ms(503)] {
            assert_eq!(pacer.turn(start + at, true), Turn::Show, "{at:?}");
            pacer.shown(start + at, FRAME);
        }
        // A third within the same frames waits, and says until when.
        let Turn::Wait(until) = pacer.turn(start + ms(504), true) else {
            panic!("more frames than the display shows");
        };
        assert_eq!(until, start + ms(510));
        assert_eq!(pacer.turn(until, true), Turn::Show);
    }

    #[test]
    fn a_flood_is_shown_at_the_displays_rate() {
        let shown = flood(&mut OutputPacer::default(), Instant::now(), 1000, true);
        assert_eq!(shown.len(), 101, "{shown:?}");
        assert_eq!(shown[..4], [0, 1, 10, 20]);
    }

    /// Fifo waits for the display by itself, and Immediate was asked for: neither is held back.
    #[test]
    fn a_surface_with_its_own_pace_is_not_held_back() {
        let start = Instant::now();
        assert_eq!(
            flood(&mut OutputPacer::default(), start, 50, false).len(),
            50
        );
    }

    /// A window nobody sees shows nothing in any mode, yet takes frames now and then, so that
    /// its attachment never waits for it.
    #[test]
    fn a_covered_window_discards_a_few_frames_and_shows_none() {
        for limited in [false, true] {
            let start = Instant::now();
            let mut pacer = OutputPacer::default();
            assert!(!pacer.note(&PlatformEvent::Occluded(true), None, start));
            assert!(pacer.hidden(start));
            let mut discarded = 0;
            for at in 0..1000 {
                let now = start + ms(at);
                match pacer.turn(now, limited) {
                    Turn::Show => panic!("shown while covered"),
                    Turn::Wait(until) => assert!(until <= now + DISCARD_INTERVAL),
                    Turn::Discard => {
                        discarded += 1;
                        pacer.discarded(now);
                    }
                }
            }
            assert_eq!(discarded, 10);
            assert!(pacer.take_outdated());
            let again = start + ms(1000);
            assert!(pacer.note(&PlatformEvent::Occluded(false), None, again));
            assert_eq!(pacer.turn(again, limited), Turn::Show);
            pacer.shown(again, FRAME);
            assert!(!pacer.take_outdated());
        }
    }

    #[test]
    fn focus_a_resize_or_the_pointer_shows_a_window_that_was_never_uncovered() {
        use bmux_frontend_runtime::geometry::PhysicalSize;
        let resized = PlatformEvent::Resized(bterm_native_platform::WindowMetrics {
            physical_size: PhysicalSize {
                width: 1,
                height: 1,
            },
            scale_factor: 1.0,
        });
        for event in [
            PlatformEvent::Focused(true),
            resized,
            PlatformEvent::FrameShown,
        ] {
            let now = Instant::now();
            let mut pacer = OutputPacer::default();
            pacer.note(&PlatformEvent::Occluded(true), None, now);
            assert!(!pacer.note(&PlatformEvent::Focused(false), None, now));
            assert!(pacer.note(&event, None, now), "{event:?}");
            assert!(!pacer.hidden(now));
        }
    }

    /// Wayland names no covered window, but its compositor stops asking for frames.
    #[test]
    fn a_compositor_that_asks_for_nothing_hides_the_window_but_cannot_freeze_it() {
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        pacer.shown(start, FRAME);
        let wake = PlatformEvent::Wake;
        assert!(!pacer.note(&wake, Some(start), start + ms(50)));
        // Late is not yet covered.
        assert_eq!(pacer.turn(start + ms(50), true), Turn::Show);
        assert_eq!(pacer.refresh_due(), None);
        assert_eq!(pacer.turn(start + CALLBACK_LATE, true), Turn::Discard);
        pacer.discarded(start + CALLBACK_LATE);
        assert_eq!(pacer.refresh_due(), Some(start + CALLBACK_LOST));
        // Its answer means it is seen again.
        let answered = start + ms(600);
        assert!(pacer.note(&PlatformEvent::FrameShown, None, answered));
        assert!(pacer.take_outdated());
        assert_eq!(pacer.turn(answered, true), Turn::Show);
        // Without one, a frame a second is shown, though the first is still unanswered.
        pacer.shown(answered, FRAME);
        for second in 1..4 {
            let now = answered + CALLBACK_LOST * second;
            assert!(!pacer.note(&wake, Some(answered), now));
            assert_eq!(pacer.turn(now, true), Turn::Show);
            pacer.shown(now, FRAME);
            assert_eq!(pacer.turn(now + ms(1), true), Turn::Discard);
        }
        // Focus says that it is seen, for a while.
        let pointed = answered + CALLBACK_LOST * 4;
        assert!(pacer.note(&PlatformEvent::Focused(true), Some(answered), pointed));
        assert!(!pacer.hidden(pointed + ms(100)));
        assert!(pacer.hidden(pointed + CALLBACK_LATE));
        // A window known to be covered shows nothing even then.
        let covered = pointed + CALLBACK_LATE;
        pacer.discarded(covered);
        pacer.note(&PlatformEvent::Occluded(true), Some(answered), covered);
        assert_eq!(pacer.refresh_due(), None);
        assert_eq!(pacer.turn(covered + ms(2000), true), Turn::Discard);
    }
}
