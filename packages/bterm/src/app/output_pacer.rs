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
/// How seldom it does so in the end. Each such frame asks for an answer anew, so the longer
/// none comes, the surer it is that nobody sees the window, and each costs as much as any other.
const CALLBACK_LOST_AT_MOST: Duration = Duration::from_secs(10);

/// How long a compositor is silent before the attachment is told that the window is hidden, and
/// so stops what moves by itself: a compositor that was only busy is not to make it stutter.
const TELL_AFTER: Duration = Duration::from_secs(1);

/// How long a compositor is silent before nobody can have been waiting for the frame it owes:
/// with shaders that ask too much of the GPU, a window that is seen may get its answers later
/// than [`CALLBACK_LATE`], every time.
const SURELY_HIDDEN: Duration = Duration::from_secs(2);

/// How many frames may be shown at once after a pause, all told. Only two of them may look
/// different: a new picture comes with frames that change nothing the window shows, or nothing
/// yet, and a key's echo right behind those is not to wait for the display.
const AT_ONCE: u32 = 5;
/// How much faster than the display's reported rate frames come where nothing tells of its
/// beats, in percent. A clock slower than the display leaves beats without a new frame, which
/// is seen; one faster only draws a few frames that are not. Windows reports whole hertz, and
/// may call 59.94 Hz 59.
const UNTOLD_FASTER_PERCENT: u32 = 3;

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
    /// The window system said the window is covered, and nothing since said that it is seen.
    covered: bool,
    /// Whether that was its last word on it. If so, it will tell when that changes.
    told_covered: bool,
    /// When the window system last gave nothing to draw on, as nobody can see the window.
    refused: Option<Instant>,
    /// Since when the compositor owes an answer to a frame shown (Wayland only).
    unanswered: Option<Instant>,
    /// The compositor has answered before: its answers are the display's beats.
    answers: bool,
    /// The last frame was shown by the clock while an answer was owed.
    stepped_in: bool,
    /// When something last said that the window is seen.
    seen: Option<Instant>,
    /// When output was last shown.
    shown: Option<Instant>,
    /// One frame of the display when output was last shown.
    interval: Duration,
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
    /// When the attachment was last told that the window seems hidden, and not since that it
    /// is seen.
    told: Option<Instant>,
}

impl OutputPacer {
    /// Whether nobody can see the window.
    pub(super) fn hidden(&self, now: Instant) -> bool {
        self.covered
            || self.refused.is_some()
            || self
                .silent_since()
                .is_some_and(|since| now >= since + CALLBACK_LATE)
    }

    /// Whether nobody can see the window, and that is not just how it looks while a slow frame
    /// is drawn.
    pub(super) fn surely_hidden(&self, now: Instant) -> bool {
        self.covered
            || self.refused.is_some()
            || self
                .silent_since()
                .is_some_and(|since| now >= since + SURELY_HIDDEN)
    }

    /// Since when nothing says that the window is seen, though its compositor should.
    fn silent_since(&self) -> Option<Instant> {
        self.unanswered
            .map(|since| self.seen.map_or(since, |seen| seen.max(since)))
    }

    /// When a window that the window system never called covered, and so may never call seen
    /// again, shows output all the same.
    fn lost_at(&self) -> Option<Instant> {
        if let Some(refused) = self.refused {
            return (!self.told_covered).then_some(refused + CALLBACK_LOST);
        }
        let since = self.silent_since().filter(|_| !self.covered)?;
        let last = self.shown.map_or(since, |shown| shown.max(since));
        let silence = last.saturating_duration_since(since);
        Some(last + silence.clamp(CALLBACK_LOST, CALLBACK_LOST_AT_MOST))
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
        match self.due().filter(|_| limited) {
            Some(free) if now < free => Turn::Wait(free),
            _ => Turn::Show,
        }
    }

    /// Whether the next frame waits for an answer: one is owed, and none may come early.
    fn awaits_beat(&self) -> bool {
        self.unanswered.is_some() && self.free.max(self.all_free) > self.shown
    }

    /// From when more output may be shown. The compositor's answer tells of the display's own
    /// beat (see [`Self::beat`]); while it owes one, the clock steps in only half a frame late.
    fn due(&self) -> Option<Instant> {
        let free = self.free.max(self.all_free)?;
        Some(if self.awaits_beat() {
            free + self.interval / 2
        } else {
            free
        })
    }

    /// The interval to call [`Self::shown`] with, for a display that reports `reported`.
    pub(super) fn interval(&self, reported: Duration) -> Duration {
        if self.answers {
            reported
        } else {
            reported * (100 - UNTOLD_FASTER_PERCENT) / 100
        }
    }

    /// The compositor answered: the display has taken what was shown and wants another frame,
    /// however long the clock says that one lasts. It answers once for all frames since the
    /// one that asked, so an answer never lets more than one follow.
    fn beat(&mut self, now: Instant) {
        self.answers = true;
        // The frame it asks for is there already.
        if std::mem::take(&mut self.stepped_in) {
            return;
        }
        // Where frames had to wait, the clock goes on from this beat. Were it left behind by a
        // display slower than reported, it would let one come early every few beats.
        let shown = self.shown;
        let from = |free: Instant| {
            if Some(free) > shown {
                now
            } else {
                free.min(now)
            }
        };
        self.free = self.free.map(from);
        let all_free = self.all_free.map(from);
        if all_free != self.all_free {
            self.all_free = all_free;
            self.all_due = all_free.map(|free| free + self.interval * (AT_ONCE - 2));
        }
    }

    /// New output was shown at `now`; `interval` is one frame of the display. `drawn` is
    /// whether it looks different from the output before: the window shows the newest either way.
    pub(super) fn shown(&mut self, now: Instant, interval: Duration, drawn: bool) {
        // One shown without asking (the window was resized) is no step of the clock's.
        self.stepped_in = self.awaits_beat() && self.due() <= Some(now);
        let next = |last: Option<Instant>| last.map_or(now, |last| (last + interval).max(now));
        if drawn {
            self.free = Some(next(self.free));
        }
        let due = next(self.all_due);
        self.all_due = Some(due);
        self.all_free = due.checked_sub(interval * (AT_ONCE - 2));
        self.shown = Some(now);
        self.refused = None;
        self.interval = interval;
        self.outdated = false;
    }

    pub(super) fn discarded(&mut self, now: Instant) {
        self.discarded = Some(now);
        self.outdated = true;
    }

    /// Whether to tell the attachment at `now`, as a frame was discarded, that nobody seems to
    /// see the window: only a compositor that has answered before says so by its silence. Told
    /// again while frames keep coming, as the attachment may have reason to think it is seen.
    pub(super) fn tell_hidden(&mut self, now: Instant) -> bool {
        let tell = self.answers
            && !self.covered
            && self.silent_since().is_some_and(|since| {
                now >= self.told.map_or(since, |told| told.max(since)) + TELL_AFTER
            });
        if tell {
            self.told = Some(now);
        }
        tell
    }

    /// Whether the attachment was told that the window seems hidden, once.
    pub(super) const fn take_told(&mut self) -> bool {
        self.told.take().is_some()
    }

    /// The window system gave nothing to draw on at `now`: what was to be shown is not, and the
    /// window counts as covered until something says that it is seen.
    pub(super) fn refused(&mut self, now: Instant) {
        self.refused = Some(now);
        self.discarded(now);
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
        if matches!(event, PlatformEvent::FrameShown) {
            self.beat(now);
        }
        match event {
            PlatformEvent::Occluded(covered) => {
                self.covered = *covered;
                self.told_covered = *covered;
                if !covered {
                    self.refused = None;
                }
            }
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
                self.refused = None;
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

    /// When to ask for a fresh frame although the window seems hidden, as the window system did
    /// not say so: see [`CALLBACK_LOST`].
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

    /// A look that takes long to draw, in a window that is seen all the time.
    #[test]
    fn late_answers_do_not_make_a_window_hidden_for_sure() {
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        for n in 0..40 {
            let shown = start + ms(350 * n);
            pacer.shown(shown, FRAME, true);
            pacer.note(&PlatformEvent::Wake, Some(shown), shown + ms(1));
            assert!(pacer.hidden(shown + ms(349)));
            assert!(!pacer.surely_hidden(shown + ms(349)));
            pacer.note(&PlatformEvent::FrameShown, None, shown + ms(350));
            assert!(!pacer.hidden(shown + ms(350)));
        }
        let last = start + ms(350 * 40);
        pacer.shown(last, FRAME, true);
        pacer.note(&PlatformEvent::Wake, Some(last), last + ms(1));
        assert!(pacer.surely_hidden(last + SURELY_HIDDEN));
        pacer.note(&PlatformEvent::FrameShown, None, last + ms(9_000));
        assert!(!pacer.surely_hidden(last + ms(9_000)));
        // What the window system says itself holds at once.
        pacer.note(&PlatformEvent::Occluded(true), None, last + ms(9_001));
        assert!(pacer.surely_hidden(last + ms(9_001)));
    }

    /// Output keeps coming in a window that a Wayland compositor no longer shows.
    #[test]
    fn a_window_that_stays_silent_is_drawn_ever_less_often_until_it_is_seen() {
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        pacer.shown(start, FRAME, true);
        let mut shown = Vec::new();
        for at in (0..60_000).step_by(100).map(ms) {
            pacer.note(&PlatformEvent::Wake, Some(start), start + at);
            match pacer.turn(start + at, true) {
                Turn::Show if at >= CALLBACK_LATE => {
                    pacer.shown(start + at, FRAME, true);
                    shown.push(at.as_secs());
                }
                Turn::Discard => pacer.discarded(start + at),
                _ => {}
            }
        }
        assert_eq!(shown, [1, 2, 4, 8, 16, 26, 36, 46, 56]);
        // Seen again, it shows what it missed at once.
        let back = start + ms(60_000);
        assert!(pacer.note(&PlatformEvent::FrameShown, None, back));
        assert!(pacer.take_outdated());
        assert_eq!(pacer.turn(back, true), Turn::Show);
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

    /// Offer frames for `millis` to a window whose compositor owes an answer since `start`: when
    /// the attachment was told that nobody seems to see it.
    fn told(pacer: &mut OutputPacer, start: Instant, millis: std::ops::Range<u64>) -> Vec<u64> {
        millis
            .step_by(10)
            .filter(|at| {
                let now = start + ms(*at);
                pacer.note(&PlatformEvent::Wake, Some(start), now);
                match pacer.turn(now, true) {
                    Turn::Show => pacer.shown(now, FRAME, true),
                    Turn::Wait(_) => {}
                    Turn::Discard => {
                        pacer.discarded(now);
                        return pacer.tell_hidden(now);
                    }
                }
                false
            })
            .collect()
    }

    #[test]
    fn the_attachment_is_told_of_a_compositor_that_went_silent_and_of_its_answer() {
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        pacer.note(&PlatformEvent::FrameShown, None, start);
        assert_eq!(
            told(&mut pacer, start, 0..1000),
            [0_u64; 0],
            "only busy, maybe"
        );
        let times = told(&mut pacer, start, 1000..5000);
        assert!((1000..1200).contains(&times[0]), "{times:?}");
        // Frames keep coming: it is told again, but not with every frame.
        assert!((3..=4).contains(&times.len()), "{times:?}");
        assert!(pacer.note(&PlatformEvent::FrameShown, None, start + ms(5000)));
        assert!(pacer.take_told());
        assert!(!pacer.take_told());
        // Silent again: from now on, not from when it was last told.
        let again = start + ms(6000);
        let times = told(&mut pacer, again, 0..2000);
        assert!((1000..1200).contains(&times[0]), "{times:?}");
    }

    #[test]
    fn a_compositor_that_never_answered_says_nothing_by_its_silence() {
        let mut pacer = OutputPacer::default();
        assert_eq!(told(&mut pacer, Instant::now(), 0..5000), [0_u64; 0]);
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

    /// A night of a covered Mac window: focus and new sizes come though nobody sees it, output
    /// goes on, and Metal gives nothing to draw on.
    #[test]
    fn a_window_refused_all_night_is_tried_once_for_each_sign_of_being_seen() {
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        pacer.note(&PlatformEvent::Occluded(true), None, start);
        let (mut signs, mut tries) = (0, 0);
        for tenth in 0..8 * 60 * 60 * 10_u64 {
            let now = start + ms(tenth * 100);
            if tenth % 600 == 599 {
                signs += 1;
                assert!(pacer.note(&PlatformEvent::Focused(true), None, now));
            }
            match pacer.turn(now, false) {
                Turn::Show => {
                    tries += 1;
                    pacer.refused(now);
                    assert!(pacer.hidden(now));
                    assert_eq!(pacer.refresh_due(), None);
                }
                Turn::Discard => pacer.discarded(now),
                Turn::Wait(_) => {}
            }
        }
        assert_eq!((signs, tries), (480, 480));
        let morning = start + Duration::from_secs(8 * 60 * 60);
        assert!(pacer.note(&PlatformEvent::Occluded(false), None, morning));
        assert!(pacer.take_outdated());
        assert_eq!(pacer.turn(morning, false), Turn::Show);
        pacer.shown(morning, FRAME, true);
        assert!(!pacer.hidden(morning));
    }

    /// Without a word from the window system, none may come when the window is seen again.
    #[test]
    fn a_window_refused_without_being_called_covered_is_tried_every_second() {
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        assert_eq!(pacer.turn(start, false), Turn::Show);
        pacer.refused(start);
        assert!(pacer.hidden(start));
        assert_eq!(pacer.refresh_due(), Some(start + CALLBACK_LOST));
        assert_ne!(pacer.turn(start + ms(999), false), Turn::Show);
        let again = start + CALLBACK_LOST;
        assert_eq!(pacer.turn(again, false), Turn::Show);
        pacer.refused(again);
        assert_eq!(pacer.refresh_due(), Some(again + CALLBACK_LOST));
        pacer.shown(again + CALLBACK_LOST, FRAME, true);
        assert!(!pacer.hidden(again + CALLBACK_LOST));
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
        // Without one, a frame is shown now and then, though the first is still unanswered.
        pacer.shown(answered, FRAME, true);
        for second in [1, 2, 4] {
            let now = answered + CALLBACK_LOST * second;
            assert!(!pacer.note(&wake, Some(answered), now));
            assert_eq!(pacer.turn(now, true), Turn::Show);
            pacer.shown(now, FRAME, true);
            assert_eq!(pacer.turn(now + ms(1), true), Turn::Discard);
        }
        // Focus says that it is seen, for a while.
        let pointed = answered + CALLBACK_LOST * 5;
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

    /// A display that beats every `beat` and then shows the newest frame.
    #[derive(Clone, Copy)]
    struct Screen {
        beat: Duration,
        reported: Duration,
        /// How long after a beat its compositor answers, as Wayland's do.
        answers: Option<Duration>,
    }

    fn screen(real: f64, reported: f64, answers: Option<Duration>) -> Screen {
        Screen {
            beat: hertz(real),
            reported: hertz(reported),
            answers,
        }
    }

    fn hertz(hertz: f64) -> Duration {
        Duration::from_secs_f64(1.0 / hertz)
    }

    /// What was seen of a window over some time.
    #[derive(Debug, Default)]
    struct Seen {
        beats: u32,
        /// Beats without a new frame.
        missed: u32,
        /// Frames replaced before a beat showed them.
        unseen: u32,
        shown: u32,
    }

    /// Run a window that has new output a millisecond after the last was shown, on the screen
    /// that `at` gives for the time since the start: `None` while the window is not seen, which
    /// is when its compositor owes answers but gives none.
    fn watch(seconds: u64, at: impl Fn(Duration) -> Option<Screen>) -> Seen {
        const STEP: Duration = Duration::from_micros(50);
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        let mut seen = Seen::default();
        let (mut unanswered, mut answer_at, mut waiting) = (None, None, 0_u32);
        let (mut ready, mut beat, mut time) = (ms(0), ms(5), ms(0));
        let mut reported = FRAME;
        while time < Duration::from_secs(seconds) {
            time += STEP;
            let now = start + time;
            let screen = at(time);
            if time >= beat {
                if let Some(screen) = &screen {
                    seen.beats += 1;
                    seen.missed += u32::from(waiting == 0);
                    seen.unseen += waiting.saturating_sub(1);
                    waiting = 0;
                    if let Some(late) = screen.answers
                        && unanswered.is_some()
                    {
                        answer_at.get_or_insert(time + late);
                    }
                }
                beat += screen.map_or(FRAME, |screen| screen.beat);
            }
            let mut event = PlatformEvent::Wake;
            if answer_at.is_some_and(|at| time >= at) {
                answer_at = None;
                unanswered = None;
                event = PlatformEvent::FrameShown;
            }
            reported = screen.map_or(reported, |screen| screen.reported);
            pacer.note(&event, unanswered, now);
            if time < ready {
                continue;
            }
            match pacer.turn(now, true) {
                Turn::Show => {
                    pacer.shown(now, pacer.interval(reported), true);
                    if screen.is_none_or(|screen| screen.answers.is_some()) {
                        unanswered.get_or_insert(now);
                    }
                    waiting += 1;
                    seen.shown += 1;
                    ready = time + ms(1);
                }
                Turn::Wait(_) => {}
                Turn::Discard => pacer.discarded(now),
            }
        }
        seen
    }

    /// Real rate, reported rate.
    const RATES: [(f64, f64); 8] = [
        (62.1, 60.0),
        (59.94, 60.0),
        (59.94, 59.0),
        (59.94, 59.94),
        (143.9, 143.0),
        (144.1, 144.0),
        // Far off, as where the rate varies.
        (120.0, 60.0),
        (100.0, 120.0),
    ];

    #[test]
    fn no_beat_of_a_compositor_that_answers_is_missed_whatever_rate_is_reported() {
        for (real, reported) in RATES {
            // At once, or late in the frame to have the window draw just before the next beat.
            for late in [0.0, 0.3, 0.7] {
                let late = hertz(real).mul_f64(late);
                let seen = watch(20, |_| Some(screen(real, reported, Some(late))));
                let case = format!("{real} as {reported}, {late:?} late: {seen:?}");
                assert_eq!(seen.missed, 0, "{case}");
                // One frame for each beat, but for the early one at the start.
                assert!(seen.unseen <= 3, "{case}");
            }
        }
    }

    #[test]
    fn a_clock_alone_misses_no_beat_of_a_rate_reported_a_little_low() {
        for (real, reported) in RATES {
            let seen = watch(20, |_| Some(screen(real, reported, None)));
            let case = format!("{real} as {reported}: {seen:?}");
            if real < reported * 1.03 {
                assert_eq!(seen.missed, 0, "{case}");
            }
            // It is ahead of the rate reported by its few percent and no more.
            let most = f64::from(seen.beats) * reported / real * 1.032 + 2.0;
            assert!(f64::from(seen.shown) <= most, "{case}");
        }
    }

    /// Moved to a faster screen and back, each rate reported only a second later.
    #[test]
    fn a_window_moved_to_another_screen_follows_its_beats_at_once() {
        let rate = |time: Duration| {
            if (5..10).contains(&time.as_secs()) {
                143.9
            } else {
                59.94
            }
        };
        let seen = watch(15, |time| {
            let reported = rate(time.saturating_sub(Duration::from_secs(1)));
            Some(screen(rate(time), reported, Some(ms(0))))
        });
        assert_eq!(seen.missed, 0, "{seen:?}");
        // Back on the slower one, the clock is far too fast for that second and draws up to the
        // rate reported, as without answers.
        assert!(seen.unseen <= 144 - 59 + 2, "{seen:?}");
    }

    /// Only the clock's silence tells of a hidden window: until that is noticed it shows no
    /// more than before, and then a frame a second.
    #[test]
    fn a_window_that_gets_no_more_answers_shows_a_frame_a_second() {
        let hidden_from = |seconds| {
            move |time: Duration| {
                (time < Duration::from_secs(seconds)).then(|| screen(60.0, 60.0, Some(ms(0))))
            }
        };
        let after = watch(12, hidden_from(2)).shown - watch(2, hidden_from(2)).shown;
        // A quarter of a second at the display's rate, and ten seconds.
        assert!((10..=15 + 10).contains(&after), "{after} shown");
    }

    #[test]
    fn a_key_right_behind_a_frame_is_shown_at_once_though_an_answer_is_owed() {
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        for at in [0, 500] {
            pacer.note(&PlatformEvent::Wake, None, start + ms(at));
            pacer.shown(start + ms(at), FRAME, true);
            let key = start + ms(at + 1);
            pacer.note(&PlatformEvent::Wake, Some(start + ms(at)), key);
            assert_eq!(pacer.turn(key, true), Turn::Show);
            pacer.shown(key, FRAME, true);
            // The next waits for the answer, or for the clock half a frame late.
            let next = pacer.turn(key + ms(1), true);
            assert_eq!(next, Turn::Wait(start + ms(at + 15)));
            pacer.note(&PlatformEvent::FrameShown, None, start + ms(at + 4));
            assert_eq!(pacer.turn(start + ms(at + 4), true), Turn::Show);
        }
    }

    /// One answer stands for the early frame and the one before it.
    #[test]
    fn an_answer_lets_one_frame_follow_however_many_it_answers() {
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        pacer.shown(start, FRAME, true);
        pacer.shown(start + ms(3), FRAME, true);
        for beat in 1..50 {
            let now = start + ms(beat * 4);
            pacer.note(&PlatformEvent::FrameShown, None, now);
            assert_eq!(pacer.turn(now, true), Turn::Show, "{beat}");
            pacer.shown(now, FRAME, true);
            pacer.note(&PlatformEvent::Wake, Some(now), now + ms(1));
            assert!(matches!(pacer.turn(now + ms(1), true), Turn::Wait(_)));
        }
    }

    /// The clock stepped in for an answer that was only late: the answer asks for the frame
    /// shown meanwhile, not for one more.
    #[test]
    fn an_answer_after_the_clock_stepped_in_is_no_beat_of_its_own() {
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        pacer.shown(start, FRAME, true);
        pacer.shown(start + ms(1), FRAME, true);
        let wake = PlatformEvent::Wake;
        pacer.note(&wake, Some(start), start + ms(15));
        assert_eq!(pacer.turn(start + ms(15), true), Turn::Show);
        pacer.shown(start + ms(15), FRAME, true);
        pacer.note(&PlatformEvent::FrameShown, None, start + ms(17));
        assert_eq!(pacer.turn(start + ms(17), true), Turn::Wait(start + ms(20)));
        pacer.shown(start + ms(20), FRAME, true);
        pacer.note(&PlatformEvent::FrameShown, None, start + ms(27));
        assert_eq!(pacer.turn(start + ms(27), true), Turn::Show);
    }

    /// A window that is resized shows a frame without asking whether it may.
    #[test]
    fn an_answer_after_a_frame_shown_out_of_turn_is_a_beat_all_the_same() {
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        pacer.shown(start, FRAME, true);
        pacer.shown(start + ms(1), FRAME, true);
        pacer.note(&PlatformEvent::Wake, Some(start), start + ms(5));
        assert!(matches!(pacer.turn(start + ms(5), true), Turn::Wait(_)));
        pacer.shown(start + ms(5), FRAME, true);
        pacer.note(&PlatformEvent::FrameShown, None, start + ms(9));
        assert_eq!(pacer.turn(start + ms(9), true), Turn::Show);
    }

    /// Output that was refused, or changed nothing, is not presented: no answer comes for it,
    /// and none is waited for.
    #[test]
    fn a_frame_that_was_not_presented_makes_none_wait_for_an_answer() {
        let start = Instant::now();
        let mut pacer = OutputPacer::default();
        pacer.note(&PlatformEvent::FrameShown, None, start);
        for at in 0..5 {
            pacer.shown(start + ms(at), FRAME, false);
        }
        pacer.note(&PlatformEvent::Wake, None, start + ms(5));
        assert_eq!(pacer.turn(start + ms(5), true), Turn::Wait(start + ms(10)));
        assert_eq!(pacer.turn(start + ms(10), true), Turn::Show);
    }
}
