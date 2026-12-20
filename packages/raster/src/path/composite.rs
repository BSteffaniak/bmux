//! Premultiplied RGBA8 pixmaps, paints, clip masks, Porter-Duff compositing and the
//! separable and non-separable blend modes of Compositing and Blending Level 1.

use super::{FillRule, Mask, Path, Transform, rasterize_in};

/// A premultiplied RGBA8 image, rows top to bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pixmap {
    /// Width in pixels.
    pub width: usize,
    /// Height in pixels.
    pub height: usize,
    /// Premultiplied RGBA bytes.
    pub data: Vec<u8>,
}

impl Pixmap {
    /// A transparent pixmap.
    #[must_use]
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            data: vec![0; width * height * 4],
        }
    }

    /// The premultiplied pixel at (`x`, `y`), transparent outside.
    #[must_use]
    pub fn pixel(&self, x: usize, y: usize) -> [u8; 4] {
        if x >= self.width || y >= self.height {
            return [0; 4];
        }
        let i = (y * self.width + x) * 4;
        [
            self.data[i],
            self.data[i + 1],
            self.data[i + 2],
            self.data[i + 3],
        ]
    }

    /// Straight-alpha RGBA bytes.
    #[must_use]
    pub fn to_straight(&self) -> Vec<u8> {
        self.data
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| unpremultiply([p[0], p[1], p[2], p[3]]))
            .collect()
    }
}

/// Premultiply a straight-alpha colour.
#[must_use]
pub fn premultiply(c: [u8; 4]) -> [u8; 4] {
    let a = u16::from(c[3]);
    let m = |v: u8| u8::try_from((u16::from(v) * a + 127) / 255).unwrap_or(255);
    [m(c[0]), m(c[1]), m(c[2]), c[3]]
}

/// Un-premultiply a colour.
#[must_use]
pub fn unpremultiply(c: [u8; 4]) -> [u8; 4] {
    if c[3] == 0 {
        return [0; 4];
    }
    let a = u16::from(c[3]);
    let m = |v: u8| u8::try_from(((u16::from(v) * 255 + a / 2) / a).min(255)).unwrap_or(255);
    [m(c[0]), m(c[1]), m(c[2]), c[3]]
}

/// Porter-Duff operators, and blend modes (which composite with source-over).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlendMode {
    /// Clear.
    Clear,
    /// Source only.
    Source,
    /// Destination only.
    Destination,
    /// Source over destination.
    #[default]
    SourceOver,
    /// Destination over source.
    DestinationOver,
    /// Source inside destination.
    SourceIn,
    /// Destination inside source.
    DestinationIn,
    /// Source outside destination.
    SourceOut,
    /// Destination outside source.
    DestinationOut,
    /// Source atop destination.
    SourceAtop,
    /// Destination atop source.
    DestinationAtop,
    /// Exclusive or.
    Xor,
    /// Saturating addition.
    Plus,
    /// Multiply blend.
    Multiply,
    /// Screen blend.
    Screen,
    /// Overlay blend.
    Overlay,
    /// Darken blend.
    Darken,
    /// Lighten blend.
    Lighten,
    /// Colour dodge blend.
    ColorDodge,
    /// Colour burn blend.
    ColorBurn,
    /// Hard light blend.
    HardLight,
    /// Soft light blend.
    SoftLight,
    /// Difference blend.
    Difference,
    /// Exclusion blend.
    Exclusion,
    /// Hue blend (non-separable).
    Hue,
    /// Saturation blend (non-separable).
    Saturation,
    /// Colour blend (non-separable).
    Color,
    /// Luminosity blend (non-separable).
    Luminosity,
}

impl BlendMode {
    /// Whether this is a blend mode (composited with source-over) rather than a
    /// Porter-Duff operator.
    #[must_use]
    pub const fn is_blend(self) -> bool {
        matches!(
            self,
            Self::Multiply
                | Self::Screen
                | Self::Overlay
                | Self::Darken
                | Self::Lighten
                | Self::ColorDodge
                | Self::ColorBurn
                | Self::HardLight
                | Self::SoftLight
                | Self::Difference
                | Self::Exclusion
                | Self::Hue
                | Self::Saturation
                | Self::Color
                | Self::Luminosity
        )
    }
}

/// What a fill paints.
#[derive(Clone, Copy)]
pub enum Paint<'a> {
    /// A premultiplied colour.
    Solid([u8; 4]),
    /// A shader returning the premultiplied colour at a device-space pixel centre.
    Shader(&'a dyn Fn(f32, f32) -> [u8; 4]),
}

impl std::fmt::Debug for Paint<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Solid(c) => write!(f, "Solid({c:?})"),
            Self::Shader(_) => f.write_str("Shader"),
        }
    }
}

fn mul(a: u8, b: u8) -> u16 {
    (u16::from(a) * u16::from(b) + 127) / 255
}

/// Composite premultiplied `src` onto `dst` with `mode`.
#[must_use]
pub fn composite(dst: [u8; 4], src: [u8; 4], mode: BlendMode) -> [u8; 4] {
    let (sa, da) = (src[3], dst[3]);
    let pd = |fs: u8, fd: u8| -> [u8; 4] {
        std::array::from_fn(|i| {
            u8::try_from((mul(src[i], fs) + mul(dst[i], fd)).min(255)).unwrap_or(255)
        })
    };
    match mode {
        BlendMode::Clear => [0; 4],
        BlendMode::Source => src,
        BlendMode::Destination => dst,
        BlendMode::SourceOver => pd(255, 255 - sa),
        BlendMode::DestinationOver => pd(255 - da, 255),
        BlendMode::SourceIn => pd(da, 0),
        BlendMode::DestinationIn => pd(0, sa),
        BlendMode::SourceOut => pd(255 - da, 0),
        BlendMode::DestinationOut => pd(0, 255 - sa),
        BlendMode::SourceAtop => pd(da, 255 - sa),
        BlendMode::DestinationAtop => pd(255 - da, sa),
        BlendMode::Xor => pd(255 - da, 255 - sa),
        BlendMode::Plus => std::array::from_fn(|i| src[i].saturating_add(dst[i])),
        _ => blend(dst, src, mode),
    }
}

fn separable(mode: BlendMode, cb: f32, cs: f32) -> f32 {
    match mode {
        BlendMode::Multiply => cb * cs,
        BlendMode::Screen => cs.mul_add(-cb, cb + cs),
        BlendMode::Overlay => separable(BlendMode::HardLight, cs, cb),
        BlendMode::Darken => cb.min(cs),
        BlendMode::Lighten => cb.max(cs),
        BlendMode::ColorDodge => {
            if cb <= 0.0 {
                0.0
            } else if cs >= 1.0 {
                1.0
            } else {
                (cb / (1.0 - cs)).min(1.0)
            }
        }
        BlendMode::ColorBurn => {
            if cb >= 1.0 {
                1.0
            } else if cs <= 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - cb) / cs).min(1.0)
            }
        }
        BlendMode::HardLight => {
            if cs <= 0.5 {
                cb * 2.0 * cs
            } else {
                separable(BlendMode::Screen, cb, 2.0f32.mul_add(cs, -1.0))
            }
        }
        BlendMode::SoftLight => {
            if cs <= 0.5 {
                (2.0f32.mul_add(-cs, 1.0) * cb).mul_add(-(1.0 - cb), cb)
            } else {
                let d = if cb <= 0.25 {
                    (16.0f32.mul_add(cb, -12.0) * cb + 4.0) * cb
                } else {
                    cb.sqrt()
                };
                2.0f32.mul_add(cs, -1.0).mul_add(d - cb, cb)
            }
        }
        BlendMode::Difference => (cb - cs).abs(),
        BlendMode::Exclusion => (2.0 * cb).mul_add(-cs, cb + cs),
        _ => cs,
    }
}

fn lum(c: [f32; 3]) -> f32 {
    0.3f32.mul_add(c[0], 0.59f32.mul_add(c[1], 0.11 * c[2]))
}

fn clip_color(c: [f32; 3]) -> [f32; 3] {
    let l = lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    let mut out = c;
    if n < 0.0 && l - n > f32::EPSILON {
        out = out.map(|v| l + (v - l) * l / (l - n));
    }
    if x > 1.0 && x - l > f32::EPSILON {
        out = out.map(|v| l + (v - l) * (1.0 - l) / (x - l));
    }
    out
}

fn set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - lum(c);
    clip_color(c.map(|v| v + d))
}

fn sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

fn set_sat(c: [f32; 3], s: f32) -> [f32; 3] {
    let max = c[0].max(c[1]).max(c[2]);
    let min = c[0].min(c[1]).min(c[2]);
    if max - min <= f32::EPSILON {
        return [0.0; 3];
    }
    c.map(|v| (v - min) * s / (max - min))
}

fn non_separable(mode: BlendMode, cb: [f32; 3], cs: [f32; 3]) -> [f32; 3] {
    match mode {
        BlendMode::Hue => set_lum(set_sat(cs, sat(cb)), lum(cb)),
        BlendMode::Saturation => set_lum(set_sat(cb, sat(cs)), lum(cb)),
        BlendMode::Color => set_lum(cs, lum(cb)),
        _ => set_lum(cb, lum(cs)),
    }
}

/// A blend mode: `co = (1 - ab) cs + (1 - as) cb + as ab B(Cb, Cs)` on premultiplied
/// colours, `ao = as + ab - as ab`.
fn blend(dst: [u8; 4], src: [u8; 4], mode: BlendMode) -> [u8; 4] {
    let f = |v: u8| f32::from(v) / 255.0;
    let (sa, da) = (f(src[3]), f(dst[3]));
    if sa <= 0.0 {
        return dst;
    }
    let s = [f(src[0]), f(src[1]), f(src[2])];
    let d = [f(dst[0]), f(dst[1]), f(dst[2])];
    let unpre = |c: [f32; 3], a: f32| {
        if a > 0.0 {
            c.map(|v| (v / a).min(1.0))
        } else {
            [0.0; 3]
        }
    };
    let (cs, cb) = (unpre(s, sa), unpre(d, da));
    let mixed = if matches!(
        mode,
        BlendMode::Hue | BlendMode::Saturation | BlendMode::Color | BlendMode::Luminosity
    ) {
        non_separable(mode, cb, cs)
    } else {
        std::array::from_fn(|i| separable(mode, cb[i], cs[i]))
    };
    let to_byte = |v: f32| {
        // Clamped to 0..=255 first.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let byte = (v * 255.0).round().clamp(0.0, 255.0) as u8;
        byte
    };
    let mut out = [0u8; 4];
    for i in 0..3 {
        let v = (1.0 - da).mul_add(s[i], (1.0 - sa).mul_add(d[i], sa * da * mixed[i]));
        out[i] = to_byte(v);
    }
    out[3] = to_byte(sa.mul_add(1.0 - da, da));
    out
}

fn lerp(a: u8, b: u8, t: u16) -> u8 {
    let (a, b) = (i32::from(a), i32::from(b));
    u8::try_from(a + ((b - a) * i32::from(t) + 127 * (b - a).signum()) / 255).unwrap_or(0)
}

/// Paint `mask` (positioned by its `left` / `top`) into `pixmap`, optionally clipped by
/// `clip` (a mask in the pixmap's coordinate space).
pub fn fill_mask(
    pixmap: &mut Pixmap,
    mask: &Mask,
    paint: Paint<'_>,
    mode: BlendMode,
    clip: Option<&Mask>,
) {
    for my in 0..mask.height {
        let Ok(y) = usize::try_from(i64::from(mask.top) + i64::try_from(my).unwrap_or(0)) else {
            continue;
        };
        if y >= pixmap.height {
            continue;
        }
        for mx in 0..mask.width {
            let Ok(x) = usize::try_from(i64::from(mask.left) + i64::try_from(mx).unwrap_or(0))
            else {
                continue;
            };
            if x >= pixmap.width {
                continue;
            }
            let mut cov = u16::from(mask.get(mx, my));
            if let Some(c) = clip {
                let cx = i64::try_from(x).unwrap_or(0) - i64::from(c.left);
                let cy = i64::try_from(y).unwrap_or(0) - i64::from(c.top);
                let v = match (usize::try_from(cx), usize::try_from(cy)) {
                    (Ok(cx), Ok(cy)) => c.get(cx, cy),
                    _ => 0,
                };
                cov = (cov * u16::from(v) + 127) / 255;
            }
            if cov == 0 {
                continue;
            }
            #[allow(clippy::cast_precision_loss)] // Pixel coordinates are small.
            let src = match paint {
                Paint::Solid(c) => c,
                Paint::Shader(f) => f(x as f32 + 0.5, y as f32 + 0.5),
            };
            let i = (y * pixmap.width + x) * 4;
            let dst = [
                pixmap.data[i],
                pixmap.data[i + 1],
                pixmap.data[i + 2],
                pixmap.data[i + 3],
            ];
            let out = composite(dst, src, mode);
            for k in 0..4 {
                pixmap.data[i + k] = lerp(dst[k], out[k], cov);
            }
        }
    }
}

/// Fill `path` (mapped by `transform` to pixels) into `pixmap`.
pub fn fill_path(
    pixmap: &mut Pixmap,
    path: &Path,
    transform: &Transform,
    fill: FillRule,
    paint: Paint<'_>,
    mode: BlendMode,
    clip: Option<&Mask>,
) {
    let bounds = [
        0,
        0,
        i32::try_from(pixmap.width).unwrap_or(i32::MAX),
        i32::try_from(pixmap.height).unwrap_or(i32::MAX),
    ];
    let mask = rasterize_in(path, transform, fill, Some(bounds));
    fill_mask(pixmap, &mask, paint, mode, clip);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::PathSink;

    #[test]
    fn porter_duff_operators() {
        let red = [255, 0, 0, 255];
        let half_blue = [0, 0, 128, 128];
        assert_eq!(
            composite(red, half_blue, BlendMode::SourceOver),
            [127, 0, 128, 255]
        );
        assert_eq!(composite(red, half_blue, BlendMode::DestinationOver), red);
        assert_eq!(composite([0; 4], red, BlendMode::SourceIn), [0; 4]);
        assert_eq!(composite(red, half_blue, BlendMode::Clear), [0; 4]);
        assert_eq!(
            composite(red, half_blue, BlendMode::Plus),
            [255, 0, 128, 255]
        );
        // Multiply of opaque colours multiplies channels; screen inverts that.
        assert_eq!(
            composite(
                [255, 128, 0, 255],
                [128, 255, 255, 255],
                BlendMode::Multiply
            ),
            [128, 128, 0, 255]
        );
        assert_eq!(
            composite([0, 0, 0, 255], [255, 0, 0, 255], BlendMode::Screen),
            [255, 0, 0, 255]
        );
        // Blending over transparency is source-over.
        assert_eq!(
            composite([0; 4], [0, 0, 128, 128], BlendMode::Difference),
            [0, 0, 128, 128]
        );
        assert_eq!(
            composite([255, 0, 0, 255], [0, 255, 0, 255], BlendMode::Luminosity)[3],
            255
        );
        let back = unpremultiply(premultiply([200, 100, 50, 128]));
        assert!(
            back.iter()
                .zip([200u8, 100, 50, 128])
                .all(|(a, b)| a.abs_diff(b) <= 1)
        );
    }

    #[test]
    fn fills_paths_with_solid_and_shader_paints_and_clips() {
        let mut p = Path::new();
        p.move_to(0.0, 0.0);
        p.line_to(4.0, 0.0);
        p.line_to(4.0, 4.0);
        p.line_to(0.0, 4.0);
        p.close();
        let mut pixmap = Pixmap::new(4, 4);
        fill_path(
            &mut pixmap,
            &p,
            &Transform::IDENTITY,
            FillRule::NonZero,
            Paint::Solid([0, 255, 0, 255]),
            BlendMode::SourceOver,
            None,
        );
        assert_eq!(pixmap.pixel(3, 3), [0, 255, 0, 255]);
        let shader = |x: f32, _y: f32| {
            if x < 2.0 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            }
        };
        let clip = Mask {
            width: 4,
            height: 2,
            left: 0,
            top: 0,
            data: vec![255; 8],
        };
        fill_path(
            &mut pixmap,
            &p,
            &Transform::IDENTITY,
            FillRule::NonZero,
            Paint::Shader(&shader),
            BlendMode::SourceOver,
            Some(&clip),
        );
        assert_eq!(pixmap.pixel(0, 0), [255, 0, 0, 255]);
        assert_eq!(pixmap.pixel(3, 1), [0, 0, 255, 255]);
        assert_eq!(pixmap.pixel(3, 3), [0, 255, 0, 255]);
    }
}
