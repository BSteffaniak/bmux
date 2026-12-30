//! How things move.

/// The longest step the spring is computed in at once.
const STEP: f32 = 1.0 / 240.0;
/// Closer than this to its goal, and this slow, a spring rests.
const REST: f32 = 0.0005;

/// A value drawn to a goal, as by a damped spring.
///
/// Another goal can be given at any time: the value goes on from where it is with the speed it
/// has, so nothing jumps and nothing has to end first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spring {
    /// Where it is.
    pub value: f32,
    /// Where it goes.
    pub goal: f32,
    velocity: f32,
    stiffness: f32,
    damping: f32,
}

impl Spring {
    /// At rest at `value`. It gets most of the way to a new goal in about `seconds`, and
    /// overshoots a little for a `bounce` above 0 (up to 1).
    #[must_use]
    pub fn new(value: f32, seconds: f32, bounce: f32) -> Self {
        let frequency = std::f32::consts::TAU / seconds.max(0.01);
        Self {
            value,
            goal: value,
            velocity: 0.0,
            stiffness: frequency * frequency,
            damping: 2.0 * frequency * (1.0 - bounce.clamp(0.0, 1.0)),
        }
    }

    /// Go on for `seconds`. Whether it still moves.
    pub fn advance(&mut self, seconds: f32) -> bool {
        // After a long pause (a covered window) there is nothing to be seen of the way.
        let mut left = seconds.clamp(0.0, 2.0);
        while left > 0.0 {
            let step = left.min(STEP);
            let force = (self.goal - self.value) * self.stiffness - self.velocity * self.damping;
            self.velocity += force * step;
            self.value += self.velocity * step;
            left -= step;
        }
        if (self.goal - self.value).abs() < REST && self.velocity.abs() < REST {
            self.settle();
        }
        self.moves()
    }

    /// Be at the goal at once, as for people who want no motion.
    pub const fn settle(&mut self) {
        self.value = self.goal;
        self.velocity = 0.0;
    }

    /// Whether it is on its way.
    #[must_use]
    pub fn moves(&self) -> bool {
        self.value.to_bits() != self.goal.to_bits() || self.velocity != 0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_arrives_and_rests() {
        let mut spring = Spring::new(0.0, 0.4, 0.0);
        assert!(!spring.moves());
        spring.goal = 1.0;
        let mut frames = 0;
        while spring.advance(1.0 / 60.0) {
            assert!(spring.value <= 1.001, "no bounce was asked for");
            frames += 1;
            assert!(frames < 240, "it never rests");
        }
        assert_eq!(spring.value.to_bits(), 1.0_f32.to_bits());
    }

    #[test]
    fn another_goal_on_the_way_makes_no_jump() {
        let mut spring = Spring::new(0.0, 0.4, 0.2);
        spring.goal = 1.0;
        spring.advance(0.1);
        let (before, speed) = (spring.value, spring.velocity);
        spring.goal = -1.0;
        spring.advance(1.0 / 240.0);
        assert!((spring.value - before).abs() <= speed.abs() / 240.0 + 0.01);
    }

    #[test]
    fn long_frames_do_not_blow_it_up() {
        let mut spring = Spring::new(0.0, 0.2, 0.5);
        spring.goal = 1.0;
        spring.advance(30.0);
        assert!((spring.value - 1.0).abs() < 0.01);
    }
}
