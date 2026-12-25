//! What happens to a drawn frame's pixels on their way into cells or an image: a background
//! where nothing was drawn, speed lines, a colour grade. Plain data, so every backend can do it.

use std::fmt;
use std::sync::Arc;

use bmux_color::Rgb;
use bmux_tui::geometry::Size;

use super::frame::{FrameBuffer, pack, unpack};
use super::shade::{Effect, Row};
use super::texture::mix;
use super::view::View;

/// What a backend does to the pixels it shows, in this order: the background, the effects, the
/// speed lines, the grade.
///
/// A [`FrameBuffer`](super::FrameBuffer) a backend gives back has none of it: it holds the scene.
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct Finish {
    /// What shows where nothing was drawn.
    pub background: Background,
    /// The program's own changes, in order. A camera without a view has none.
    pub effects: Vec<Effect>,
    /// Lines streaking the edges of the view.
    pub speed_lines: Option<SpeedLines>,
    /// A last change of every colour.
    pub grade: Option<ColorGrade>,
}

/// What shows where nothing was drawn.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[non_exhaustive]
pub enum Background {
    /// The environment's sky.
    #[default]
    Sky,
    /// A sky that changes with height.
    Gradient(SkyGradient),
}

/// A sky from one colour at the horizon to another above it, with stars or without.
///
/// Rows and columns are pixels of the scene's view, at its density. A row's colour is that at
/// its number: `horizon` mixed toward `zenith` by `(horizon_row − row) / rise`, clamped to
/// `[0, 1]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SkyGradient {
    /// The colour at and below the horizon.
    pub horizon: Rgb,
    /// The colour from `rise` rows above the horizon up.
    pub zenith: Rgb,
    /// The horizon's row (it may lie outside the view).
    pub horizon_row: f64,
    /// Over how many rows the colour changes.
    pub rise: f64,
    /// Stars over it.
    pub stars: Option<Stars>,
}

impl SkyGradient {
    /// The sky of pixel row `y`, without stars.
    #[must_use]
    pub fn row(&self, y: u16) -> Rgb {
        let t = ((self.horizon_row - f64::from(y)) / self.rise).clamp(0.0, 1.0);
        mix(self.horizon, self.zenith, t)
    }
}

/// A fixed pattern of stars: about one in 149 blocks of pixels holds one, of its own
/// brightness, down to three blocks above the horizon.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stars {
    /// The colour of the brightest.
    pub color: Rgb,
    /// How strongly they show, in `[0, 1]`.
    pub amount: f64,
    /// A star's size: columns and rows of pixels per block (at least `1`).
    pub size: [u16; 2],
    /// How many blocks the pattern is moved by: it shows block `x + shift` in column `x`.
    pub shift: i64,
}

impl Stars {
    /// The sky of colour `sky` in block `(x, y)` (the pattern's, `x` shifted).
    fn over(&self, sky: Rgb, x: i64, y: u16) -> Rgb {
        let bits = scatter(x.cast_unsigned() ^ (u64::from(y) << 40) ^ 0x5354_4152);
        if !bits.is_multiple_of(149) {
            return sky;
        }
        let brightness = f64::from(bits.to_le_bytes()[1]) / 255.0;
        mix(sky, self.color, self.amount * brightness.mul_add(0.6, 0.4))
    }
}

/// Faint streaks radiating from the middle of the view, near its edges: a sense of speed.
///
/// The circle around the middle is cut into 56 rays, about a third of which carry dashes from
/// `0.72` of the way to the middle of an edge outward, stronger farther out.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpeedLines {
    /// The colour they mix toward.
    pub color: Rgb,
    /// How strongly, in `[0, 1]`.
    pub strength: f64,
    /// How far the dashes have moved outward, in seconds (half a second moves them by a dash
    /// and its gap).
    pub phase: f64,
}

impl SpeedLines {
    /// The colour of pixel `(x, y)` of a view `width × height`, `color` before.
    fn over(&self, color: Rgb, x: f64, y: f64, [width, height]: [f64; 2]) -> Rgb {
        let (dx, dy) = ((x + 0.5) / width - 0.5, (y + 0.5) / height - 0.5);
        let squared = dx.mul_add(dx, dy * dy);
        // Inside the ring (a radius of 0.72 is 0.36 from the middle), without a square root.
        if squared < 0.36 * 0.36 {
            return color;
        }
        let radius = squared.sqrt() * 2.0;
        if radius < 0.72 {
            return color;
        }
        let angle = libm::atan2(dy, dx);
        // A ray index around the circle: one of 56.
        #[allow(clippy::cast_possible_truncation)]
        let ray = ((angle / std::f64::consts::TAU + 0.5) * 56.0).floor() as i64;
        let bits = scatter(ray.cast_unsigned() ^ 0x0053_5045_4544);
        if !bits.is_multiple_of(3) {
            return color;
        }
        let offset = f64::from(bits.to_le_bytes()[1]) / 255.0;
        let along = radius
            .mul_add(5.0, (-self.phase).mul_add(2.0, -offset))
            .rem_euclid(1.0);
        if along > 0.45 {
            return color;
        }
        let amount = self.strength * ((radius - 0.72) / 0.5).min(1.0) * 0.35;
        mix(color, self.color, amount)
    }
}

/// A new value for every value of each colour channel (a contrast curve, a tint).
#[derive(Clone, PartialEq, Eq)]
pub struct ColorGrade(Arc<[[u8; 256]; 3]>);

impl ColorGrade {
    /// The grade whose red, green and blue tables are `tables`.
    #[must_use]
    pub fn new(tables: [[u8; 256]; 3]) -> Self {
        Self(Arc::new(tables))
    }

    /// The grade that passes every channel through `curve`.
    #[must_use]
    pub fn from_fn(mut curve: impl FnMut(u8) -> u8) -> Self {
        let mut table = [0; 256];
        for (value, out) in (0..=u8::MAX).zip(&mut table) {
            *out = curve(value);
        }
        Self::new([table; 3])
    }

    /// The red, green and blue tables.
    #[must_use]
    pub fn tables(&self) -> &[[u8; 256]; 3] {
        &self.0
    }

    /// `color` graded.
    #[must_use]
    pub fn apply(&self, color: Rgb) -> Rgb {
        let [red, green, blue] = &*self.0;
        Rgb::new(
            red[usize::from(color.r)],
            green[usize::from(color.g)],
            blue[usize::from(color.b)],
        )
    }
}

impl fmt::Debug for ColorGrade {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ColorGrade").finish_non_exhaustive()
    }
}

/// `value` spread over 64 bits (`SplitMix64`'s first output from it).
const fn scatter(value: u64) -> u64 {
    let mut z = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

impl Finish {
    /// Whether an effect reads the whole scene, which must then be drawn before any is shown.
    pub fn reads_scene(&self) -> bool {
        self.effects.iter().any(Effect::reads_scene)
    }

    /// Finish the samples of row `y` from column `x0` on, of a view of `size` samples, `across`
    /// and `down` to a pixel: `colors` (packed, see [`pack`]) with their depths `depth` (`0`
    /// where nothing was drawn) and tags. The sky's rows and its stars are of whole pixels.
    /// `scene` is all of it, if some effect reads it.
    #[allow(clippy::too_many_arguments)] // The view, where in it, and the row's three slices.
    pub(super) fn apply(
        &self,
        (size, view, scene): (Size, Option<&View>, Option<&FrameBuffer>),
        [across, down]: [u16; 2],
        y: u16,
        x0: u16,
        colors: &mut [u32],
        depth: &[f64],
        tags: &[u32],
    ) {
        if let Background::Gradient(gradient) = &self.background {
            let row = y / down;
            let sky = gradient.row(row);
            let packed = pack(sky);
            for (color, &depth) in colors.iter_mut().zip(depth) {
                *color = if depth > 0.0 { *color } else { packed };
            }
            if let Some(stars) = gradient.stars.filter(|stars| stars.amount > 0.0) {
                let block = stars.size.map(|side| side.max(1));
                if f64::from(row) < f64::from(block[1]).mul_add(-3.0, gradient.horizon_row) {
                    for ((x, color), &depth) in (x0..).zip(colors.iter_mut()).zip(depth) {
                        if depth <= 0.0 {
                            let x = i64::from(x / across / block[0]) + stars.shift;
                            *color = pack(stars.over(sky, x, row / block[1]));
                        }
                    }
                }
            }
        }
        if let Some(view) = view {
            for effect in &self.effects {
                effect.apply(Row {
                    view,
                    y,
                    x: x0,
                    colors: &mut *colors,
                    depths: depth,
                    tags,
                    scene,
                });
            }
        }
        if let Some(lines) = self.speed_lines.filter(|lines| lines.strength > 0.0) {
            let size = [size.width, size.height].map(|side| f64::from(side.max(1)));
            for (x, color) in (x0..).zip(colors.iter_mut()) {
                *color = pack(lines.over(unpack(*color), f64::from(x), f64::from(y), size));
            }
        }
        if let Some(grade) = &self.grade {
            for color in colors {
                *color = pack(grade.apply(unpack(*color)));
            }
        }
    }
}
