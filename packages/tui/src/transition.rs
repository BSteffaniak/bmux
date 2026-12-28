//! Short value transitions for presentation motion.
//!
//! A [`Transition`] moves one scalar from where it is toward a target over a duration along an
//! [`Easing`] curve. Retargeting mid-flight starts from the value shown at that moment, so a
//! rise interrupted by a settle reverses smoothly instead of jumping. Time is passed in by the
//! caller (an [`Instant`] it read once per frame), so transitions are deterministic in tests and
//! every component painted in one frame agrees on the value.
//!
//! A zero duration applies a target at once: callers honoring a reduced-motion preference pass
//! [`Duration::ZERO`] and keep the same code path.

use std::time::Duration;
// simulation-safe: times the caller gives
use std::time::Instant;

use crate::style::Easing;

/// A scalar moving toward a target over time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transition {
    from: f64,
    to: f64,
    started: Option<Instant>,
    duration: Duration,
    easing: Easing,
}

impl Transition {
    /// A transition resting at `value`.
    #[must_use]
    pub const fn at(value: f64) -> Self {
        Self {
            from: value,
            to: value,
            started: None,
            duration: Duration::ZERO,
            easing: Easing::Linear,
        }
    }

    /// Move toward `to` from the value shown at `now`, over `duration` along `easing`. A zero
    /// duration, or a target equal to the value shown, rests at `to` at once.
    pub fn retarget(&mut self, now: Instant, to: f64, duration: Duration, easing: Easing) {
        let from = self.value(now);
        if duration.is_zero() || (from - to).abs() <= f64::EPSILON {
            *self = Self::at(to);
            return;
        }
        *self = Self {
            from,
            to,
            started: Some(now),
            duration,
            easing,
        };
    }

    /// The value shown at `now`: the start value until the transition starts, the target once
    /// its duration has passed, and the eased value between.
    #[must_use]
    pub fn value(&self, now: Instant) -> f64 {
        let Some(started) = self.started else {
            return self.to;
        };
        let progress = self
            .easing
            .progress(now.saturating_duration_since(started), self.duration);
        (self.to - self.from).mul_add(progress, self.from)
    }

    /// The value the transition moves toward.
    #[must_use]
    pub const fn target(&self) -> f64 {
        self.to
    }

    /// Whether the value still changes after `now`.
    #[must_use]
    pub fn is_running(&self, now: Instant) -> bool {
        self.started
            .is_some_and(|started| now.saturating_duration_since(started) < self.duration)
    }

    /// Whether the transition rests at `value` at `now`.
    #[must_use]
    pub fn rests_at(&self, now: Instant, value: f64) -> bool {
        !self.is_running(now) && (self.to - value).abs() <= f64::EPSILON
    }
}

impl Default for Transition {
    fn default() -> Self {
        Self::at(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::Transition;
    use crate::style::Easing;
    use std::time::{Duration, Instant};

    const STEP: Duration = Duration::from_millis(150);

    #[test]
    fn a_transition_moves_from_its_value_to_its_target_over_its_duration() {
        let start = Instant::now();
        let mut transition = Transition::at(0.0);
        transition.retarget(start, 1.0, STEP, Easing::Linear);
        assert!((transition.value(start) - 0.0).abs() < 1e-9);
        let half = transition.value(start + STEP / 2);
        assert!((half - 0.5).abs() < 1e-6, "{half}");
        assert!(transition.is_running(start + STEP / 2));
        assert!((transition.value(start + STEP) - 1.0).abs() < 1e-9);
        assert!(!transition.is_running(start + STEP));
        assert!(transition.rests_at(start + STEP * 2, 1.0));
    }

    #[test]
    fn retargeting_mid_flight_starts_from_the_value_shown() {
        let start = Instant::now();
        let mut transition = Transition::at(0.0);
        transition.retarget(start, 1.0, STEP, Easing::Linear);
        let middle = start + STEP / 2;
        transition.retarget(middle, 0.0, STEP, Easing::Linear);
        assert!((transition.value(middle) - 0.5).abs() < 1e-6);
        assert!((transition.value(middle + STEP / 2) - 0.25).abs() < 1e-6);
        assert!((transition.value(middle + STEP) - 0.0).abs() < 1e-9);
    }

    #[test]
    fn a_zero_duration_applies_the_target_at_once() {
        let start = Instant::now();
        let mut transition = Transition::at(0.0);
        transition.retarget(start, 1.0, Duration::ZERO, Easing::EaseOut);
        assert!(!transition.is_running(start));
        assert!((transition.value(start) - 1.0).abs() < 1e-9);
        assert!((transition.target() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn eased_values_stay_between_the_endpoints() {
        let start = Instant::now();
        let mut transition = Transition::at(0.2);
        transition.retarget(start, 0.8, STEP, Easing::EaseOut);
        for millis in 0..=200 {
            let value = transition.value(start + Duration::from_millis(millis));
            assert!((0.2..=0.8).contains(&value), "{millis}: {value}");
        }
        // Time before the start shows the start value.
        let mut later = Transition::at(0.0);
        later.retarget(start + STEP, 1.0, STEP, Easing::Linear);
        assert!((later.value(start) - 0.0).abs() < 1e-9);
    }
}
