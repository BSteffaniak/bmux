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

/// How many frames may be shown at once after a pause, all told. Only two of them may look
/// different: a new picture comes with frames that change nothing the window shows, or nothing
/// yet, and a key's echo right behind those is not to wait for the display.
const AT_ONCE: u32 = 5;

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
    /// From when the next output may be shown at the display's rate, by the frames that
    /// looked different.
    free: Option<Instant>,
    /// The same by all frames, of which more may come at once. Whether a frame looks different
    /// is known only once it was compared, so those that do not are bounded as well.
    all_free: Option<Instant>,
    /// What `free` would be if every frame had looked different.
    all_due: Option<Instant>,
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
        match self.free.max(self.all_free).filter(|_| limited) {
            Some(free) if now < free => Turn::Wait(free),
            _ => Turn::Show,
        }
    }

    /// New output was shown at `now`; `interval` is one frame of the display. `drawn` is
    /// whether it looks different from the output before: the window shows the newest either way.
    pub(super) fn shown(&mut self, now: Instant, interval: Duration, drawn: bool) {
        let next = |last: Option<Instant>| last.map_or(now, |last| (last + interval).max(now));
        if drawn {
            self.free = Some(next(self.free));
        }
        let due = next(self.all_due);
        self.all_due = Some(due);
        self.all_free = due.checked_sub(interval * (AT_ONCE - 2));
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
        flood_of(pacer, start, millis, limited, |_| true)
    }

    /// The same, where `drawn` tells which look different from the one before.
    fn flood_of(
        pacer: &mut OutputPacer,
        start: Instant,
        millis: u64,
        limited: bool,
        drawn: impl Fn(u64) -> bool,
    ) -> Vec<u64> {
        (0..millis)
            .filter(|at| {
                let now = start + ms(*at);
                let show = pacer.turn(now, limited) == Turn::Show;
                if show {
                    pacer.shown(now, FRAME, drawn(*at));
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
            pacer.shown(start + at, FRAME, true);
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

    #[test]
    fn a_key_right_behind_frames_that_change_nothing_is_answered_at_once() {
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        // A new picture's frames, not all of which look different.
        for (at, drawn) in [(0, false), (2, true), (3, false), (4, false)] {
            assert_eq!(pacer.turn(start + ms(at), true), Turn::Show, "{at}");
            pacer.shown(start + ms(at), FRAME, drawn);
        }
        assert_eq!(pacer.turn(start + ms(5), true), Turn::Show);
        pacer.shown(start + ms(5), FRAME, true);
        // What comes after it waits for the display as ever.
        assert!(matches!(pacer.turn(start + ms(6), true), Turn::Wait(_)));
    }

    /// They cost little, but not nothing: their producer goes on as soon as one is taken.
    #[test]
    fn a_flood_of_frames_that_change_nothing_is_taken_at_the_displays_rate() {
        for every in [1, 2, 3, 7, u64::MAX] {
            let shown = flood_of(
                &mut OutputPacer::default(),
                Instant::now(),
                1000,
                true,
                |at| every != u64::MAX && at % every == 0,
            );
            // 101 of a flood in which all look different.
            assert!((101..=104).contains(&shown.len()), "{every}: {shown:?}");
        }
    }

    /// One that changes something never waits longer than if all frames before it had.
    #[test]
    fn frames_that_change_nothing_hold_no_other_back_for_longer() {
        // Offers at uneven times, each after the one before was shown.
        let start = Instant::now();
        let run = |drawn: &dyn Fn(u64) -> bool| {
            let mut pacer = OutputPacer::default();
            let mut now = start;
            (0..500_u64)
                .map(|n| {
                    now = now.max(start + ms(n * 6 + n * n % 23));
                    if let Turn::Wait(until) = pacer.turn(now, true) {
                        now = until;
                    }
                    assert_eq!(pacer.turn(now, true), Turn::Show);
                    pacer.shown(now, FRAME, drawn(n));
                    now
                })
                .collect::<Vec<_>>()
        };
        let all = run(&|_| true);
        for some in [
            run(&|n| n % 3 == 0),
            run(&|n| n * n % 7 < 3),
            run(&|_| false),
        ] {
            assert!(some.iter().zip(&all).all(|(some, all)| some <= all));
            assert_ne!(some, all);
        }
    }

    /// The window shows the newest output all the same, and a compositor that asks for nothing
    /// is asked once a second, not at every turn.
    #[test]
    fn a_frame_that_changes_nothing_still_counts_as_shown() {
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        pacer.shown(start, FRAME, true);
        pacer.note(&PlatformEvent::Wake, Some(start), start + CALLBACK_LATE);
        pacer.discarded(start + CALLBACK_LATE);
        let lost = start + CALLBACK_LOST;
        assert_eq!(pacer.turn(lost, true), Turn::Show);
        pacer.shown(lost, FRAME, false);
        assert_eq!(pacer.refresh_due(), None);
        assert!(!pacer.take_outdated());
        assert_ne!(pacer.turn(lost + CALLBACK_LATE, true), Turn::Show);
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
            pacer.shown(again, FRAME, true);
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
        pacer.shown(start, FRAME, true);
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
        pacer.shown(answered, FRAME, true);
        for second in 1..4 {
            let now = answered + CALLBACK_LOST * second;
            assert!(!pacer.note(&wake, Some(answered), now));
            assert_eq!(pacer.turn(now, true), Turn::Show);
            pacer.shown(now, FRAME, true);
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
