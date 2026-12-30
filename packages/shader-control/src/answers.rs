//! What the user said about looks whose frames came late.

use bmux_render_shaders::Animation;
use serde::{Deserialize, Serialize};

/// A shader with one of its presets.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Look {
    pub shader: String,
    #[serde(default)]
    pub preset: Option<String>,
}

/// What to do with a look whose frames come late.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Answer {
    /// Fewer frames, and softer glow.
    Lighter,
    /// Draw it as it is, and do not ask again.
    Keep,
    /// Do not draw it, until somebody chooses it again: the stack chosen at another time counts
    /// as that.
    Off { chosen_at: u64 },
}

/// A look that moves at the display's own rate comes down to this.
const DISPLAY_HALVED: f32 = 30.0;
/// Fewer frames a second than this do not look like motion.
const FEWEST: f32 = 10.0;

/// Half as many frames, but enough to still move.
pub fn fewer_frames(animation: Animation) -> Animation {
    let half = |fps: f32| {
        if fps > 0.0 {
            (fps / 2.0).max(FEWEST).min(fps)
        } else {
            DISPLAY_HALVED
        }
    };
    Animation {
        fps: half(animation.fps),
        ..animation
    }
}

#[cfg(test)]
mod tests {
    use bmux_render_shaders::AnimationOverride;

    use super::*;

    #[test]
    fn lighter_is_half_the_frames_but_still_motion() {
        for (fps, fewer) in [
            (0.0, 30.0),
            (60.0, 30.0),
            (30.0, 15.0),
            (12.0, 10.0),
            (5.0, 5.0),
        ] {
            let animation = AnimationOverride {
                fps: Some(fps),
                ..AnimationOverride::default()
            }
            .resolve();
            assert!(
                (fewer_frames(animation).fps - fewer).abs() < f32::EPSILON,
                "{fps}"
            );
        }
    }
}
