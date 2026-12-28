//! Shaders that move pixels say how, from a closed set of warps that the GPU and the CPU
//! compute alike. So a click on the glass finds the cell that is drawn there.
//!
//! A warp maps a point of the glass to the point of the content that is shown there, both 0 to
//! 1 across the target. That is what a shader samples with and what a click needs; the input
//! method's window needs the other direction, [`BoundWarp::shown_at`].

use std::fmt::Write as _;

use serde::Deserialize;

use crate::{FrameUniforms, Parameter, ParameterValues};

/// A number a warp takes: fixed, or the value of a parameter.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum WarpScalar {
    Fixed(f32),
    Parameter(String),
}

impl Default for WarpScalar {
    fn default() -> Self {
        Self::Fixed(0.0)
    }
}

const fn one() -> WarpScalar {
    WarpScalar::Fixed(1.0)
}

/// One warp. Several are applied in the order the manifest lists them, from glass to content.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum WarpKind {
    /// A bulging picture tube. The middles of the edges stay; corners show past the content.
    Barrel { amount: WarpScalar },
    /// The opposite of a bulge. The content's corners are cut off.
    Pincushion { amount: WarpScalar },
    /// Shrinks the picture to `scale` around its middle and moves it by a part of the target.
    #[serde(alias = "scale+offset")]
    ScaleOffset {
        #[serde(default = "one")]
        scale: WarpScalar,
        #[serde(default)]
        offset_x: WarpScalar,
        #[serde(default)]
        offset_y: WarpScalar,
    },
    /// Moves the whole picture by up to `amplitude` pixels, `rate` times a second.
    Jitter {
        amplitude: WarpScalar,
        #[serde(default = "one")]
        rate: WarpScalar,
        #[serde(default)]
        seed: WarpScalar,
    },
}

/// The warps a manifest declares.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Warp(pub Vec<WarpKind>);

impl WarpKind {
    fn scalars(&self) -> Vec<&WarpScalar> {
        match self {
            Self::Barrel { amount } | Self::Pincushion { amount } => vec![amount],
            Self::ScaleOffset {
                scale,
                offset_x,
                offset_y,
            } => vec![scale, offset_x, offset_y],
            Self::Jitter {
                amplitude,
                rate,
                seed,
            } => vec![amplitude, rate, seed],
        }
    }

    const fn function(&self) -> &'static str {
        match self {
            Self::Barrel { .. } => "fx_barrel",
            Self::Pincushion { .. } => "fx_pincushion",
            Self::ScaleOffset { .. } => "fx_scale_offset",
            Self::Jitter { .. } => "fx_jitter",
        }
    }
}

/// A warp with its numbers, for one frame.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BoundWarp {
    steps: Vec<Step>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Step {
    Barrel(f32),
    Pincushion(f32),
    ScaleOffset {
        scale: f32,
        offset: [f32; 2],
    },
    /// The offset, already worked out for the frame.
    Shift([f32; 2]),
}

impl Warp {
    #[must_use]
    pub const fn is_none(&self) -> bool {
        self.0.is_empty()
    }

    /// Names of parameters the warp uses that do not exist.
    pub fn unknown_parameters(&self, parameters: &[Parameter]) -> Vec<String> {
        self.0
            .iter()
            .flat_map(WarpKind::scalars)
            .filter_map(|scalar| match scalar {
                WarpScalar::Parameter(name) if !parameters.iter().any(|one| one.name == *name) => {
                    Some(name.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// The warp under these parameter values in the frame that `frame` describes.
    #[must_use]
    pub fn bind(
        &self,
        parameters: &[Parameter],
        values: &ParameterValues,
        frame: &FrameUniforms,
    ) -> BoundWarp {
        let read = |scalar: &WarpScalar| match scalar {
            WarpScalar::Fixed(value) => *value,
            WarpScalar::Parameter(name) => values
                .by_name(parameters, name)
                .map_or(0.0, crate::Value::as_f32),
        };
        let steps = self
            .0
            .iter()
            .map(|kind| match kind {
                WarpKind::Barrel { amount } => Step::Barrel(read(amount)),
                WarpKind::Pincushion { amount } => Step::Pincushion(read(amount)),
                WarpKind::ScaleOffset {
                    scale,
                    offset_x,
                    offset_y,
                } => Step::ScaleOffset {
                    scale: read(scale),
                    offset: [read(offset_x), read(offset_y)],
                },
                WarpKind::Jitter {
                    amplitude,
                    rate,
                    seed,
                } => Step::Shift(jitter(read(amplitude), read(rate), read(seed), frame)),
            })
            .collect();
        BoundWarp { steps }
    }

    /// `fx_warp(uv)` in WGSL. It calls the functions of the shader library.
    #[must_use]
    pub fn wgsl(&self) -> String {
        self.function(
            "fn fx_warp(uv: vec2<f32>) -> vec2<f32> {\n    var p = uv;\n",
            "params.",
        )
    }

    /// The same in GLSL, with the functions it calls.
    #[must_use]
    pub fn glsl(&self) -> String {
        let mut text = String::from(GLSL_WARPS);
        text.push_str(&self.function("vec2 fx_warp(vec2 uv) {\n    vec2 p = uv;\n", ""));
        text
    }

    fn function(&self, head: &str, prefix: &str) -> String {
        let float = if prefix.is_empty() { "float" } else { "f32" };
        let mut text = String::from(head);
        for kind in &self.0 {
            let _ = write!(text, "    p = {}(p", kind.function());
            for scalar in kind.scalars() {
                let _ = match scalar {
                    WarpScalar::Fixed(value) => write!(text, ", {value:?}"),
                    WarpScalar::Parameter(name) => write!(text, ", {float}({prefix}{name})"),
                };
            }
            text.push_str(");\n");
        }
        text.push_str("    return p;\n}\n");
        text
    }
}

/// The most a tube may bulge.
const MAX_BARREL: f32 = 0.3;
/// The most a pincushion may bend. From 1/6 on it would fold the corners over the picture.
const MAX_PINCUSHION: f32 = 0.15;

fn bend(point: [f32; 2], amount: f32) -> [f32; 2] {
    let [x, y] = point.map(|part| part.mul_add(2.0, -1.0));
    let scale = amount.mul_add(x.mul_add(x, y * y), 1.0) / (1.0 + amount);
    [x, y].map(|part| (part * scale).mul_add(0.5, 0.5))
}

/// Undoes [`bend`]. It only moves points along the line through the middle, and farther ones
/// farther, so halving finds the distance.
fn unbend(point: [f32; 2], amount: f32) -> [f32; 2] {
    let [x, y] = point.map(|part| part.mul_add(2.0, -1.0));
    let content = x.hypot(y);
    if content == 0.0 {
        return point;
    }
    let bent = |glass: f32| glass * (amount * glass).mul_add(glass, 1.0) / (1.0 + amount);
    // Past the corners, and for a pincushion still before the fold.
    let (mut near, mut far) = (0.0, if amount < 0.0 { 1.49 } else { 8.0 });
    for _ in 0..32 {
        let middle = f32::midpoint(near, far);
        if bent(middle) < content {
            near = middle;
        } else {
            far = middle;
        }
    }
    [x, y].map(|part| (part * (near / content)).mul_add(0.5, 0.5))
}

impl BoundWarp {
    /// Whether every point is shown where it is.
    #[must_use]
    pub fn is_identity(&self) -> bool {
        let none = |value: f32| value.abs() < f32::EPSILON;
        self.steps.iter().all(|step| match step {
            Step::Barrel(amount) | Step::Pincushion(amount) => none(*amount),
            Step::ScaleOffset { scale, offset } => {
                none(*scale - 1.0) && offset.iter().all(|part| none(*part))
            }
            Step::Shift(offset) => offset.iter().all(|part| none(*part)),
        })
    }

    /// The point of the content that is shown at `point` of the glass. Outside 0 to 1 there is
    /// no content.
    #[must_use]
    pub fn content_at(&self, point: [f32; 2]) -> [f32; 2] {
        self.steps.iter().fold(point, |[x, y], step| match step {
            Step::Barrel(amount) => bend([x, y], amount.clamp(0.0, MAX_BARREL)),
            Step::Pincushion(amount) => bend([x, y], -amount.clamp(0.0, MAX_PINCUSHION)),
            Step::ScaleOffset { scale, offset } => {
                let scale = scale.max(0.01);
                [
                    (x - 0.5 - offset[0]) / scale + 0.5,
                    (y - 0.5 - offset[1]) / scale + 0.5,
                ]
            }
            Step::Shift(offset) => [x + offset[0], y + offset[1]],
        })
    }

    /// Where on the glass `content` is shown: the inverse of [`Self::content_at`].
    #[must_use]
    pub fn shown_at(&self, content: [f32; 2]) -> [f32; 2] {
        self.steps
            .iter()
            .rev()
            .fold(content, |[x, y], step| match step {
                Step::Barrel(amount) => unbend([x, y], amount.clamp(0.0, MAX_BARREL)),
                Step::Pincushion(amount) => unbend([x, y], -amount.clamp(0.0, MAX_PINCUSHION)),
                Step::ScaleOffset { scale, offset } => {
                    let scale = scale.max(0.01);
                    [
                        (x - 0.5).mul_add(scale, 0.5 + offset[0]),
                        (y - 0.5).mul_add(scale, 0.5 + offset[1]),
                    ]
                }
                Step::Shift(offset) => [x - offset[0], y - offset[1]],
            })
    }
}

/// PCG, as `fx_random` in the shader library has it.
const fn pcg(value: u32) -> u32 {
    let state = value.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    let word = ((state >> ((state >> 28) + 4)) ^ state).wrapping_mul(277_803_737);
    (word >> 22) ^ word
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)] // As the shader does it: whole steps of time, and 16 random bits.
fn jitter(amplitude: f32, rate: f32, seed: f32, frame: &FrameUniforms) -> [f32; 2] {
    let step = (frame.time * rate).floor().max(0.0) as u32;
    let random = pcg(step.wrapping_add((seed.max(0.0) as u32).wrapping_mul(7919)));
    let part = |bits: u32| ((bits & 0xffff) as f32 / 65_535.0).mul_add(2.0, -1.0);
    [
        part(random) * amplitude / frame.target_size[0].max(1.0),
        part(random >> 16) * amplitude / frame.target_size[1].max(1.0),
    ]
}

/// The warps for GLSL, word for word what the WGSL library has.
const GLSL_WARPS: &str = "\
vec2 fx_bend(vec2 uv, float amount) {
    vec2 c = uv * 2.0 - 1.0;
    return c * ((1.0 + amount * dot(c, c)) / (1.0 + amount)) * 0.5 + 0.5;
}
vec2 fx_barrel(vec2 uv, float amount) { return fx_bend(uv, clamp(amount, 0.0, 0.3)); }
vec2 fx_pincushion(vec2 uv, float amount) { return fx_bend(uv, -clamp(amount, 0.0, 0.15)); }
vec2 fx_scale_offset(vec2 uv, float scale, float offset_x, float offset_y) {
    return (uv - 0.5 - vec2(offset_x, offset_y)) / max(scale, 0.01) + 0.5;
}
uint fx_pcg(uint value) {
    uint state = value * 747796405u + 2891336453u;
    uint word = ((state >> ((state >> 28u) + 4u)) ^ state) * 277803737u;
    return (word >> 22u) ^ word;
}
vec2 fx_jitter(vec2 uv, float amplitude, float rate, float seed) {
    uint random = fx_pcg(uint(max(floor(iTime * rate), 0.0)) + uint(max(seed, 0.0)) * 7919u);
    vec2 part = vec2(float(random & 65535u), float(random >> 16u)) / 65535.0 * 2.0 - 1.0;
    return uv + part * amplitude / max(iTargetSize, vec2(1.0));
}
";

#[cfg(test)]
mod tests {
    use super::*;

    fn bound(kind: WarpKind) -> BoundWarp {
        let frame = FrameUniforms {
            time: 12.3,
            target_size: [800.0, 600.0],
            ..FrameUniforms::default()
        };
        Warp(vec![kind]).bind(&[], &ParameterValues::default(), &frame)
    }

    fn close(left: [f32; 2], right: [f32; 2]) {
        for (left, right) in left.iter().zip(right) {
            assert!((left - right).abs() < 1.0e-4, "{left} is not {right}");
        }
    }

    fn all() -> Vec<BoundWarp> {
        let fixed = WarpScalar::Fixed;
        vec![
            bound(WarpKind::Barrel { amount: fixed(0.3) }),
            bound(WarpKind::Pincushion {
                amount: fixed(0.15),
            }),
            bound(WarpKind::ScaleOffset {
                scale: fixed(0.8),
                offset_x: fixed(0.05),
                offset_y: fixed(-0.1),
            }),
            bound(WarpKind::Jitter {
                amplitude: fixed(3.0),
                rate: fixed(20.0),
                seed: fixed(4.0),
            }),
        ]
    }

    #[test]
    fn golden_points() {
        let warps = all();
        close(warps[0].content_at([0.5, 0.5]), [0.5, 0.5]);
        // The middle of an edge stays; a corner shows what is past the content.
        close(warps[0].content_at([1.0, 0.5]), [1.0, 0.5]);
        close(
            warps[0].content_at([0.0, 0.0]),
            [-0.115_384_6, -0.115_384_6],
        );
        close(warps[0].content_at([0.75, 0.5]), [0.706_731, 0.5]);
        close(warps[1].content_at([0.0, 0.0]), [0.088_235_3, 0.088_235_3]);
        close(warps[2].content_at([0.55, 0.4]), [0.5, 0.5]);
        assert!(!warps.iter().any(BoundWarp::is_identity));
        assert!(BoundWarp::default().is_identity());
    }

    #[test]
    fn the_inverse_finds_every_point_back() {
        for warp in all() {
            for row in 0..=16_u8 {
                for column in 0..=16_u8 {
                    let glass = [f32::from(column) / 16.0, f32::from(row) / 16.0];
                    close(warp.shown_at(warp.content_at(glass)), glass);
                }
            }
        }
    }

    #[test]
    fn jitter_stays_within_its_amplitude_and_holds_between_steps() {
        let mut frame = FrameUniforms {
            target_size: [100.0, 100.0],
            ..FrameUniforms::default()
        };
        let mut seen = Vec::new();
        for step in 0..40_u8 {
            frame.time = f32::from(step) / 10.0 + 0.01;
            let offset = jitter(2.0, 10.0, 0.0, &frame);
            assert!(offset.iter().all(|part| part.abs() <= 0.02), "{offset:?}");
            frame.time += 0.05;
            close(jitter(2.0, 10.0, 0.0, &frame), offset);
            seen.push(offset.map(f32::to_bits));
        }
        seen.sort_unstable();
        seen.dedup();
        assert!(seen.len() > 30);
    }
}
