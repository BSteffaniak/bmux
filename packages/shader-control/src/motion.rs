//! The clock of the uniforms, and when a shader's next frame is due.

use std::time::{Duration, Instant};

use bmux_render_shaders::{Animation, FrameUniforms, PowerState};

/// Single precision tells frames apart for hours, not for days: the clock starts again when
/// nothing has moved for a while after this long...
const REWIND_WHEN_STILL: Duration = Duration::from_hours(1);
/// ...and after this long whatever moves.
const REWIND: Duration = Duration::from_hours(4);
/// A frame may come this much before it is due, or the next would show the change much later.
const EARLY: Duration = Duration::from_millis(2);

/// What shaders can react to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Happened {
    /// The cursor moved or changed its look.
    Cursor,
    Focused,
    Unfocused,
    Key,
    Output,
    Bell,
    /// Anything else that shows, such as a change of values.
    Other,
}

/// When things happened last. A pane has its own cursor, focus and output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Moment {
    cursor: Option<Instant>,
    focused: Option<Instant>,
    unfocused: Option<Instant>,
    key: Option<Instant>,
    output: Option<Instant>,
    bell: Option<Instant>,
    other: Option<Instant>,
}

impl Moment {
    pub const fn note(&mut self, what: Happened, now: Instant) {
        let last = match what {
            Happened::Cursor => &mut self.cursor,
            Happened::Focused => &mut self.focused,
            Happened::Unfocused => &mut self.unfocused,
            Happened::Key => &mut self.key,
            Happened::Output => &mut self.output,
            Happened::Bell => &mut self.bell,
            Happened::Other => &mut self.other,
        };
        *last = Some(now);
    }

    /// When anything happened last.
    #[must_use]
    pub fn last(&self) -> Option<Instant> {
        [
            self.cursor,
            self.focused,
            self.unfocused,
            self.key,
            self.output,
            self.bell,
            self.other,
        ]
        .into_iter()
        .flatten()
        .max()
    }
}

/// The window's clock.
#[derive(Debug, Clone, Copy)]
pub struct Timeline {
    origin: Instant,
}

impl Timeline {
    #[must_use]
    pub const fn new(now: Instant) -> Self {
        Self { origin: now }
    }

    /// Starts the clock again if it has run for long. `still` says that no shader moves.
    /// Returns whether it did: then every [`Motion`] must be told.
    pub fn rewind(&mut self, now: Instant, still: bool) -> bool {
        let run = now.saturating_duration_since(self.origin);
        let due = run > REWIND || (still && run > REWIND_WHEN_STILL);
        if due {
            self.origin = now;
        }
        due
    }

    /// `then` as shaders read it. What happened before the clock started is negative.
    fn seconds(&self, then: Instant) -> f32 {
        let after = then.saturating_duration_since(self.origin).as_secs_f32();
        let before = self.origin.saturating_duration_since(then).as_secs_f32();
        (after - before).max(FrameUniforms::NEVER)
    }
}

/// How one effect moves.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Motion {
    /// When it last went on.
    stepped: Option<Instant>,
    /// When it was to go on then. Counting from here, small delays do not add up.
    beat: Option<Instant>,
    /// What the uniforms say, held between steps so that a frame drawn for something else
    /// does not make this effect draw everything again.
    time: f32,
    delta: f32,
    frame: i32,
    moving: bool,
    /// The window was hidden since it last went on.
    hidden: bool,
}

impl Default for Motion {
    fn default() -> Self {
        Self {
            stepped: None,
            beat: None,
            time: 0.0,
            delta: 0.0,
            frame: 0,
            // So that the first frame of a still one settles it.
            moving: true,
            hidden: false,
        }
    }
}

/// How an effect moves now.
#[derive(Clone, Copy)]
struct Pace {
    interval: Duration,
    /// Only what is left of the picture before fades; all else stands still.
    fades: bool,
}

/// `None` while it stands still.
fn pace(policy: &Animation, power: PowerState, moment: &Moment, now: Instant) -> Option<Pace> {
    let idle = moment.last().map_or(u64::MAX, |last| {
        milliseconds(now.saturating_duration_since(last))
    });
    let moves = policy.interval_ms(power, idle).map(|ms| (ms, false));
    let (ms, fades) = moves.or_else(|| Some((policy.fade_interval_ms(power, idle)?, true)))?;
    Some(Pace {
        interval: Duration::from_secs_f64(f64::from(ms) / 1_000.0),
        fades,
    })
}

fn milliseconds(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl Motion {
    /// Takes the clock's new start.
    pub const fn rewound(&mut self) {
        self.stepped = None;
        self.beat = None;
        self.time = 0.0;
    }

    /// Says that the window cannot be seen. What was fading is gone when it can be seen again.
    pub const fn hide(&mut self) {
        self.hidden = true;
    }

    /// Goes on, if it moves and its next frame is due, and tells `uniforms`.
    ///
    /// A shader that stands still sees everything as long past, which is how it looks once it
    /// has settled.
    pub fn step(
        &mut self,
        (timeline, now): (&Timeline, Instant),
        policy: &Animation,
        power: PowerState,
        moment: &Moment,
        uniforms: &mut FrameUniforms,
    ) {
        let pace = pace(policy, power, moment, now);
        let interval = pace.map(|pace| pace.interval);
        let hidden = std::mem::take(&mut self.hidden);
        let fade = Duration::from_millis(policy.fade_ms.into());
        match pace {
            Some(Pace { interval, fades }) => {
                let since = self
                    .stepped
                    .map(|stepped| now.saturating_duration_since(stepped));
                let due = self
                    .beat
                    .filter(|_| self.moving)
                    .map(|beat| beat + interval);
                if hidden || due.is_none_or(|due| now + EARLY >= due) {
                    // The first step after standing still is as long as any other.
                    // What faded had all the time since, however few frames were drawn.
                    let delta = since.filter(|_| self.moving).unwrap_or(interval);
                    let delta = if hidden { delta.max(fade) } else { delta };
                    self.delta = delta
                        .min(fade.max(Duration::from_millis(250)))
                        .as_secs_f32();
                    if !fades {
                        self.time = timeline.seconds(now);
                        self.frame = self.frame.wrapping_add(1).max(0);
                    }
                    self.stepped = Some(now);
                    // After a long delay it goes on from now: it does not catch up.
                    self.beat = due
                        .filter(|due| now.saturating_duration_since(*due) < interval / 2)
                        .or(Some(now));
                }
            }
            // The frame that shows it settled has no trace of anything before it, also if the
            // window was hidden, or slow, while that faded.
            None if self.moving || hidden => self.delta = fade.as_secs_f32(),
            None => self.delta = 0.0,
        }
        self.moving = interval.is_some();
        uniforms.time = self.time;
        uniforms.time_delta = self.delta;
        uniforms.frame = self.frame;
        uniforms.frame_rate = interval.map_or(0.0, |interval| {
            if interval.is_zero() {
                60.0
            } else {
                1.0 / interval.as_secs_f32()
            }
        });
        uniforms.animating = i32::from(self.moving);
        uniforms.flicker_limit = policy.max_flicker_hz;
        uniforms.reduce_motion = i32::from(power.reduce_motion && policy.reduce_motion);
        let at = |then: Option<Instant>| {
            then.filter(|_| pace.is_some_and(|pace| !pace.fades))
                .map_or(FrameUniforms::NEVER, |then| {
                    // Held with the time: an effect sees nothing from after it.
                    timeline.seconds(then).min(self.time)
                })
        };
        uniforms.cursor_change_time = at(moment.cursor);
        uniforms.focus_time = at(moment.focused);
        uniforms.unfocus_time = at(moment.unfocused);
        uniforms.key_time = at(moment.key);
        uniforms.output_time = at(moment.output);
        uniforms.bell_time = at(moment.bell);
    }

    /// When this effect needs its next frame; `None` for never, as things are. A time that has
    /// passed is now.
    #[must_use]
    pub fn due(
        &self,
        now: Instant,
        policy: &Animation,
        power: PowerState,
        moment: &Moment,
    ) -> Option<Instant> {
        let Some(Pace { interval, fades }) = pace(policy, power, moment, now) else {
            // One last frame shows it settled. Nobody looks at a hidden window.
            return (self.moving && power.visible).then_some(now);
        };
        let next = self.beat.map_or(now, |beat| beat + interval);
        // Or when it settles, if that is sooner.
        let lasts = if fades {
            Some(policy.fade_ms)
        } else {
            policy.moves_for_ms()
        };
        let settles = lasts
            .zip(moment.last())
            .map(|(ms, last)| last + Duration::from_millis(ms.into()));
        Some(settles.map_or(next, |settles| settles.min(next)))
    }

    #[must_use]
    pub const fn is_moving(&self) -> bool {
        self.moving
    }
}

#[cfg(test)]
mod tests {
    use bmux_render_shaders::{AnimationMode, AnimationOverride};

    use super::*;

    const AWAKE: PowerState = PowerState {
        focused: true,
        visible: true,
        on_battery: false,
        reduce_motion: false,
    };

    fn policy(mode: AnimationMode) -> Animation {
        AnimationOverride {
            mode: Some(mode),
            fps: Some(10.0),
            settle_ms: Some(500),
            ..AnimationOverride::default()
        }
        .resolve()
    }

    /// Plays 3 seconds after a key, drawing exactly when a frame is due.
    fn frames(policy: &Animation, power: PowerState) -> Vec<(u128, FrameUniforms)> {
        let start = Instant::now();
        let timeline = Timeline::new(start);
        let mut moment = Moment::default();
        moment.note(Happened::Key, start);
        let mut motion = Motion::default();
        let mut now = start;
        let mut drawn = Vec::new();
        while let Some(due) = motion.due(now, policy, power, &moment) {
            now = now.max(due);
            if now > start + Duration::from_secs(3) {
                break;
            }
            let mut uniforms = FrameUniforms::default();
            motion.step((&timeline, now), policy, power, &moment, &mut uniforms);
            drawn.push(((now - start).as_millis(), uniforms));
            assert!(drawn.len() < 100, "a busy loop");
        }
        drawn
    }

    #[test]
    fn an_animated_shader_gets_its_frames_and_no_more() {
        let drawn = frames(&policy(AnimationMode::Animated), AWAKE);
        let times: Vec<_> = drawn.iter().map(|(at, _)| *at).collect();
        assert_eq!(times, (0..=30).map(|at| at * 100).collect::<Vec<_>>());
        let last = &drawn[30].1;
        assert!((last.time - 3.0).abs() < 1.0e-3 && last.animating == 1);
        assert!(last.key_time.abs() < f32::EPSILON);
        assert!((last.time_delta - 0.1).abs() < 1.0e-3);
        assert_eq!(last.frame, 31);
    }

    #[test]
    fn small_delays_do_not_slow_it_down() {
        let policy = policy(AnimationMode::Animated);
        let start = Instant::now();
        let timeline = Timeline::new(start);
        let moment = Moment::default();
        let mut motion = Motion::default();
        let mut uniforms = FrameUniforms::default();
        let mut steps = |late: fn(u32) -> u64| {
            let mut at = Vec::new();
            let mut now = start;
            for turn in 0..100 {
                now = motion.due(now, &policy, AWAKE, &moment).expect("it moves")
                    + Duration::from_millis(late(turn));
                motion.step((&timeline, now), &policy, AWAKE, &moment, &mut uniforms);
                at.push((now - start).as_millis());
            }
            motion = Motion::default();
            at
        };
        // Ten frames a second, each a little late: still ten a second.
        let small = steps(|_| 3);
        assert!((9_800..9_920).contains(&small[99]), "{small:?}");
        // One that is late by more than two frames is not followed by a burst.
        let once = steps(|turn| if turn == 50 { 250 } else { 0 });
        assert_eq!(once[50] - once[49], 350);
        assert_eq!(once[51] - once[50], 100);
    }

    #[test]
    fn one_that_answers_changes_settles_with_one_last_frame() {
        let drawn = frames(&policy(AnimationMode::OnChange), AWAKE);
        let times: Vec<_> = drawn.iter().map(|(at, _)| *at).collect();
        assert_eq!(times, [0, 100, 200, 300, 400, 500]);
        let last = &drawn[5].1;
        assert_eq!(last.animating, 0);
        assert!((last.key_time - FrameUniforms::NEVER).abs() < 1.0);
    }

    #[test]
    fn a_still_one_is_drawn_once_and_a_hidden_one_not_at_all() {
        assert_eq!(frames(&policy(AnimationMode::Static), AWAKE).len(), 1);
        let hidden = PowerState {
            visible: false,
            ..AWAKE
        };
        assert_eq!(frames(&policy(AnimationMode::Animated), hidden).len(), 0);
    }

    /// Frames drawn for typing in between do not make a slow effect draw more often.
    #[test]
    fn time_holds_until_the_next_step() {
        let start = Instant::now();
        let timeline = Timeline::new(start);
        let mut moment = Moment::default();
        let mut motion = Motion::default();
        let policy = policy(AnimationMode::Animated);
        let mut times = Vec::new();
        for ms in (0..300).step_by(20) {
            let now = start + Duration::from_millis(ms);
            moment.note(Happened::Output, now);
            let mut uniforms = FrameUniforms::default();
            motion.step((&timeline, now), &policy, AWAKE, &moment, &mut uniforms);
            assert!(uniforms.output_time <= uniforms.time);
            times.push(uniforms.time.to_bits());
        }
        times.dedup();
        assert_eq!(times.len(), 3);
    }

    #[test]
    fn the_clock_starts_again_when_nobody_sees_it() {
        let start = Instant::now();
        let mut timeline = Timeline::new(start);
        let later = start + Duration::from_hours(2);
        assert!(!timeline.rewind(later, false));
        assert!(timeline.rewind(later, true));
        assert!(!timeline.rewind(later, true));
        let before = later.checked_sub(Duration::from_secs(5)).unwrap();
        assert!((timeline.seconds(before) + 5.0).abs() < 1.0e-3);
        assert!(timeline.rewind(later + Duration::from_hours(5), false));
    }

    /// The afterglow of a monitor's look, as its shader works it out from the frames it gets.
    fn glows(before: f32, uniforms: &FrameUniforms) -> f32 {
        let left = 0.1_f32.powf(uniforms.time_delta * 1_000.0 / 600.0);
        before.mul_add(left, -0.002).max(0.0)
    }

    fn monitor(preset: &str) -> Animation {
        let package = bmux_render_shaders::Catalog::default()
            .load("crt")
            .expect("built in");
        let preset = package.manifest.presets[preset].animation;
        package.manifest.animation.layered(preset).resolve()
    }

    /// A fade that has begun ends, and so does that of output which comes later, also where
    /// shaders stand still. Only then does the window rest.
    #[test]
    fn no_picture_stays_half_faded() {
        let states = [
            PowerState {
                focused: false,
                ..AWAKE
            },
            PowerState {
                on_battery: true,
                focused: false,
                ..AWAKE
            },
            PowerState {
                reduce_motion: true,
                ..AWAKE
            },
        ];
        for (preset, power) in ["amber", "vt220"]
            .into_iter()
            .flat_map(|preset| states.map(|state| (preset, state)))
        {
            let policy = monitor(preset);
            let start = Instant::now();
            let timeline = Timeline::new(start);
            let mut moment = Moment::default();
            let mut motion = Motion::default();
            let mut uniforms = FrameUniforms::default();
            let mut step = |motion: &mut Motion, now, power, moment: &Moment| {
                motion.step((&timeline, now), &policy, power, moment, &mut uniforms);
                uniforms.clone()
            };
            moment.note(Happened::Output, start);
            step(&mut motion, start, AWAKE, &moment);
            let mut now = start + Duration::from_millis(40);
            moment.note(Happened::Unfocused, now);
            let held = step(&mut motion, now, power, &moment);
            // The second time, output comes while it stands still.
            for round in 0..2 {
                let mut glow = 1.0;
                let begun = now;
                let mut frames = 0;
                while let Some(due) = motion.due(now, &policy, power, &moment) {
                    // No sooner than the display's next frame.
                    now = due.max(now + Duration::from_millis(16));
                    let drawn = step(&mut motion, now, power, &moment);
                    glow = glows(glow, &drawn);
                    let same = (drawn.time.to_bits(), drawn.frame);
                    assert_eq!(same, (held.time.to_bits(), held.frame), "noise pauses");
                    frames += 1;
                    assert!(frames < 200, "it never rests");
                }
                assert!(glow <= 0.0, "{preset}, {power:?}, {round}: {glow} is left");
                assert!(now - begun < Duration::from_secs(2) && !motion.is_moving());
                now += Duration::from_secs(60);
                moment.note(Happened::Output, now);
                step(&mut motion, now, power, &moment);
            }
        }
    }

    /// Nothing is drawn while the window is hidden; the first frame after shows no trace of
    /// what was there before.
    #[test]
    fn a_window_that_was_hidden_shows_no_old_picture() {
        let policy = monitor("vt220");
        let hidden = PowerState {
            visible: false,
            focused: false,
            ..AWAKE
        };
        for rested in [false, true] {
            let start = Instant::now();
            let timeline = Timeline::new(start);
            let mut moment = Moment::default();
            let mut motion = Motion::default();
            let mut uniforms = FrameUniforms::default();
            moment.note(Happened::Output, start);
            let mut now = start;
            motion.step((&timeline, now), &policy, AWAKE, &moment, &mut uniforms);
            if rested {
                now += Duration::from_secs(5);
                motion.step((&timeline, now), &policy, AWAKE, &moment, &mut uniforms);
                assert!(!motion.is_moving());
            }
            now += Duration::from_secs(1);
            assert_eq!(motion.due(now, &policy, hidden, &moment), None);
            motion.hide();
            now += Duration::from_secs(20);
            moment.note(Happened::Output, now);
            let seen = PowerState {
                visible: true,
                ..hidden
            };
            motion.step((&timeline, now), &policy, seen, &moment, &mut uniforms);
            assert!(glows(1.0, &uniforms) <= 0.0, "{}", uniforms.time_delta);
            // From then on it fades as ever.
            now += Duration::from_millis(40);
            motion.step((&timeline, now), &policy, seen, &moment, &mut uniforms);
            assert!((uniforms.time_delta - 0.04).abs() < 1.0e-3);
            // Seen again long after, with nothing new: it is settled at once.
            motion.hide();
            now += Duration::from_secs(20);
            motion.step((&timeline, now), &policy, seen, &moment, &mut uniforms);
            assert!(glows(1.0, &uniforms) <= 0.0 && !motion.is_moving());
            assert_eq!(motion.due(now, &policy, seen, &moment), None);
        }
    }
}
