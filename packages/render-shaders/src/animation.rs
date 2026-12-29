//! When a shader needs new frames. A shader says what it likes; whoever ships it and the user
//! can say otherwise, and the machine's state has the last word.

use serde::{Deserialize, Serialize};

/// The fastest that light may flicker unless the user explicitly allows more: three flashes a
/// second is the usual photosensitivity limit (WCAG 2.3.1).
pub const MAX_FLICKER_HZ: f32 = 3.0;

const MAX_FPS: f32 = 1000.0;
const BATTERY_FPS: f32 = 15.0;

/// What makes a shader draw a new frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AnimationMode {
    /// Only new content. Time does not advance in between.
    #[default]
    Static,
    /// Moves for a while after content, input, the cursor or focus changes, then settles.
    #[serde(alias = "on_change")]
    OnChange,
    /// Keeps moving.
    Animated,
}

/// The parts of a policy that one place sets. What it leaves out comes from the place below.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AnimationOverride {
    pub mode: Option<AnimationMode>,
    /// Frames per second while moving; 0 is the display's own rate.
    pub fps: Option<f32>,
    /// How long an `on-change` shader moves after a change.
    pub settle_ms: Option<u32>,
    /// How long an `animated` shader keeps moving when nothing happens; 0 is for ever.
    pub settle_after_idle_ms: Option<u32>,
    /// Stand still while the window does not have focus.
    pub pause_unfocused: Option<bool>,
    /// Frames per second on battery; 0 stands still.
    pub battery_fps: Option<f32>,
    /// Stand still when the system asks for less motion.
    pub reduce_motion: Option<bool>,
    /// How fast light may flicker. More than three times a second can cause seizures.
    pub max_flicker_hz: Option<f32>,
    /// How long traces of the old picture need to fade after a change, as afterglow does. The
    /// shader gets the time for that even where it stands still otherwise.
    pub fade_ms: Option<u32>,
}

impl AnimationOverride {
    /// This one, with `above`'s settings over it.
    #[must_use]
    pub fn layered(self, above: Self) -> Self {
        Self {
            mode: above.mode.or(self.mode),
            fps: above.fps.or(self.fps),
            settle_ms: above.settle_ms.or(self.settle_ms),
            settle_after_idle_ms: above.settle_after_idle_ms.or(self.settle_after_idle_ms),
            pause_unfocused: above.pause_unfocused.or(self.pause_unfocused),
            battery_fps: above.battery_fps.or(self.battery_fps),
            reduce_motion: above.reduce_motion.or(self.reduce_motion),
            max_flicker_hz: above.max_flicker_hz.or(self.max_flicker_hz),
            fade_ms: above.fade_ms.or(self.fade_ms),
        }
    }

    /// What is wrong with these settings.
    #[must_use]
    pub fn problems(&self) -> Vec<String> {
        let rate = |name: &str, value: Option<f32>, max: f32| {
            value
                .filter(|value| !(0.0..=max).contains(value))
                .map(|value| format!("{name} is {value}, not between 0 and {max}"))
        };
        [
            rate("fps", self.fps, MAX_FPS),
            rate("battery_fps", self.battery_fps, MAX_FPS),
            rate("max_flicker_hz", self.max_flicker_hz, 60.0),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// The whole policy, with built-in defaults for what nobody set.
    #[must_use]
    pub fn resolve(self) -> Animation {
        let rate = |value: Option<f32>, default: f32| {
            value
                .filter(|value| value.is_finite())
                .map_or(default, |value| value.clamp(0.0, MAX_FPS))
        };
        Animation {
            mode: self.mode.unwrap_or_default(),
            fps: rate(self.fps, 30.0),
            settle_ms: self.settle_ms.unwrap_or(1_000),
            settle_after_idle_ms: self.settle_after_idle_ms.unwrap_or(0),
            pause_unfocused: self.pause_unfocused.unwrap_or(true),
            battery_fps: rate(self.battery_fps, BATTERY_FPS),
            reduce_motion: self.reduce_motion.unwrap_or(true),
            max_flicker_hz: rate(self.max_flicker_hz, MAX_FLICKER_HZ),
            fade_ms: self.fade_ms.unwrap_or(0),
        }
    }
}

/// A complete policy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Animation {
    pub mode: AnimationMode,
    pub fps: f32,
    pub settle_ms: u32,
    pub settle_after_idle_ms: u32,
    pub pause_unfocused: bool,
    pub battery_fps: f32,
    pub reduce_motion: bool,
    pub max_flicker_hz: f32,
    pub fade_ms: u32,
}

/// What of the machine and the window decides whether shaders move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // Independent facts, not one state.
pub struct PowerState {
    pub focused: bool,
    /// Some of the window can be seen.
    pub visible: bool,
    pub on_battery: bool,
    pub reduce_motion: bool,
}

impl Animation {
    /// Milliseconds between frames right now, `idle_ms` after the last change of content,
    /// input, cursor or focus; `None` while the shader stands still. 0 is the display's rate.
    #[must_use]
    pub fn interval_ms(&self, state: PowerState, idle_ms: u64) -> Option<f32> {
        let still = !state.visible
            || (self.pause_unfocused && !state.focused)
            || (self.reduce_motion && state.reduce_motion)
            || self
                .moves_for_ms()
                .is_some_and(|moves| idle_ms >= u64::from(moves));
        if still {
            return None;
        }
        let interval = |fps: f32| if fps > 0.0 { 1_000.0 / fps } else { 0.0 };
        if state.on_battery {
            // 0 on battery means still; the display's own rate comes down to the battery rate.
            return (self.battery_fps > 0.0)
                .then(|| interval(self.battery_fps).max(interval(self.fps)));
        }
        Some(interval(self.fps))
    }

    /// Milliseconds between frames while the shader stands still but for what fades: nothing may
    /// stay half gone. `None` when [`Self::interval_ms`] has it moving, or nothing fades.
    #[must_use]
    pub fn fade_interval_ms(&self, state: PowerState, idle_ms: u64) -> Option<f32> {
        if !state.visible
            || idle_ms >= u64::from(self.fade_ms)
            || self.interval_ms(state, idle_ms).is_some()
        {
            return None;
        }
        let interval = |fps: f32| if fps > 0.0 { 1_000.0 / fps } else { 0.0 };
        let battery = if self.battery_fps > 0.0 {
            self.battery_fps
        } else {
            BATTERY_FPS
        };
        Some(if state.on_battery {
            interval(battery).max(interval(self.fps))
        } else {
            interval(self.fps)
        })
    }

    /// How long after a change the shader moves; `None` is for ever.
    #[must_use]
    pub const fn moves_for_ms(&self) -> Option<u32> {
        match (self.mode, self.settle_after_idle_ms) {
            (AnimationMode::Static, _) => Some(0),
            (AnimationMode::OnChange, _) => Some(self.settle_ms),
            (AnimationMode::Animated, 0) => None,
            (AnimationMode::Animated, idle) => Some(idle),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AWAKE: PowerState = PowerState {
        focused: true,
        visible: true,
        on_battery: false,
        reduce_motion: false,
    };

    fn animated(fps: f32) -> AnimationOverride {
        AnimationOverride {
            mode: Some(AnimationMode::Animated),
            fps: Some(fps),
            ..AnimationOverride::default()
        }
    }

    #[test]
    fn a_shader_nobody_configured_stands_still() {
        let policy = AnimationOverride::default().resolve();
        assert_eq!(policy.interval_ms(AWAKE, 0), None);
    }

    #[test]
    fn upper_places_win_and_leave_the_rest() {
        let user = AnimationOverride {
            fps: Some(10.0),
            ..AnimationOverride::default()
        };
        let policy = animated(60.0).layered(user).resolve();
        assert_eq!(policy.mode, AnimationMode::Animated);
        assert_eq!(policy.interval_ms(AWAKE, u64::MAX), Some(100.0));
    }

    #[test]
    fn on_change_settles_and_animated_can() {
        let mut policy = AnimationOverride {
            mode: Some(AnimationMode::OnChange),
            settle_ms: Some(500),
            ..AnimationOverride::default()
        }
        .resolve();
        assert!(policy.interval_ms(AWAKE, 499).is_some());
        assert_eq!(policy.interval_ms(AWAKE, 500), None);
        policy.mode = AnimationMode::Animated;
        assert!(policy.interval_ms(AWAKE, 500).is_some());
        policy.settle_after_idle_ms = 100;
        assert_eq!(policy.interval_ms(AWAKE, 100), None);
    }

    #[test]
    fn the_machine_has_the_last_word() {
        let policy = animated(0.0).resolve();
        assert_eq!(policy.interval_ms(AWAKE, 0), Some(0.0));
        let state = |change: fn(&mut PowerState)| {
            let mut state = AWAKE;
            change(&mut state);
            policy.interval_ms(state, 0)
        };
        assert_eq!(state(|s| s.visible = false), None);
        assert_eq!(state(|s| s.focused = false), None);
        assert_eq!(state(|s| s.reduce_motion = true), None);
        assert_eq!(state(|s| s.on_battery = true), Some(1_000.0 / 15.0));
        let slow = animated(5.0).resolve();
        let battery = PowerState {
            on_battery: true,
            ..AWAKE
        };
        assert_eq!(slow.interval_ms(battery, 0), Some(200.0));
    }

    #[test]
    fn what_fades_gets_its_time_where_the_rest_stands_still() {
        let mut policy = animated(30.0).resolve();
        let unfocused = PowerState {
            focused: false,
            ..AWAKE
        };
        assert_eq!(policy.fade_interval_ms(unfocused, 0), None);
        policy.fade_ms = 400;
        assert_eq!(policy.fade_interval_ms(AWAKE, 0), None, "it moves anyway");
        assert_eq!(
            policy.fade_interval_ms(unfocused, 399),
            Some(1_000.0 / 30.0)
        );
        assert_eq!(policy.fade_interval_ms(unfocused, 400), None);
        let hidden = PowerState {
            visible: false,
            ..unfocused
        };
        assert_eq!(policy.fade_interval_ms(hidden, 0), None);
        policy.battery_fps = 0.0;
        let battery = PowerState {
            on_battery: true,
            ..AWAKE
        };
        assert_eq!(policy.fade_interval_ms(battery, 0), Some(1_000.0 / 15.0));
    }

    #[test]
    fn rates_out_of_range_are_reported() {
        assert_eq!(animated(-1.0).problems().len(), 1);
        assert_eq!(animated(f32::NAN).problems().len(), 1);
        assert_eq!(animated(60.0).problems(), Vec::<String>::new());
        assert_eq!(
            animated(f32::NAN).resolve().fps.to_bits(),
            30.0_f32.to_bits()
        );
    }
}
