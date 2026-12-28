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
        }
    }
}

/// How often an effect moves now; `None` while it stands still.
fn interval(
    policy: &Animation,
    power: PowerState,
    moment: &Moment,
    now: Instant,
) -> Option<Duration> {
    let idle = moment.last().map_or(u64::MAX, |last| {
        milliseconds(now.saturating_duration_since(last))
    });
    policy
        .interval_ms(power, idle)
        .map(|ms| Duration::from_secs_f64(f64::from(ms) / 1_000.0))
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
        let interval = interval(policy, power, moment, now);
        match interval {
            Some(interval) => {
                let since = self
                    .stepped
                    .map(|stepped| now.saturating_duration_since(stepped));
                let due = self
                    .beat
                    .filter(|_| self.moving)
                    .map(|beat| beat + interval);
                if due.is_none_or(|due| now + EARLY >= due) {
                    // The first step after standing still is as long as any other.
                    self.delta = since
                        .filter(|_| self.moving)
                        .unwrap_or(interval)
                        .as_secs_f32()
                        .min(0.25);
                    self.time = timeline.seconds(now);
                    self.frame = self.frame.wrapping_add(1).max(0);
                    self.stepped = Some(now);
                    // After a long delay it goes on from now: it does not catch up.
                    self.beat = due
                        .filter(|due| now.saturating_duration_since(*due) < interval / 2)
                        .or(Some(now));
                }
            }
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
            then.filter(|_| self.moving)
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
        let Some(interval) = interval(policy, power, moment, now) else {
            // One last frame shows it settled. Nobody looks at a hidden window.
            return (self.moving && power.visible).then_some(now);
        };
        let next = self.beat.map_or(now, |beat| beat + interval);
        // Or when it settles, if that is sooner.
        let settles = policy
            .moves_for_ms()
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
}
