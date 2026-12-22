//! Premultiplied RGBA8 pixmaps, paints, clip masks, Porter-Duff compositing and the
//! separable and non-separable blend modes of Compositing and Blending Level 1.

use super::{FillRule, Gradient, Mask, Path, Transform, rasterize_in};
use crate::lanes::round_positive;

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
#[inline(always)]
#[must_use]
pub fn premultiply(c: [u8; 4]) -> [u8; 4] {
    let a = u16::from(c[3]);
    let m = |v: u8| u8::try_from((u16::from(v) * a + 127) / 255).unwrap_or(255);
    [m(c[0]), m(c[1]), m(c[2]), c[3]]
}

/// Un-premultiply a colour.
#[inline(always)]
#[must_use]
pub fn unpremultiply(c: [u8; 4]) -> [u8; 4] {
    match c[3] {
        0 => return [0; 4],
        255 => return c,
        _ => {}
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
    /// A gradient.
    Gradient(&'a Gradient),
}

impl std::fmt::Debug for Paint<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Solid(c) => write!(f, "Solid({c:?})"),
            Self::Shader(_) => f.write_str("Shader"),
            Self::Gradient(_) => f.write_str("Gradient"),
        }
    }
}

#[inline(always)]
fn mul(a: u8, b: u8) -> u16 {
    (u16::from(a) * u16::from(b) + 127) / 255
}

/// Composite premultiplied `src` onto `dst` with `mode`.
#[inline(always)]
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

#[inline(always)]
fn screen(cb: f32, cs: f32) -> f32 {
    cs.mul_add(-cb, cb + cs)
}

#[inline(always)]
fn hard_light(cb: f32, cs: f32) -> f32 {
    if cs <= 0.5 {
        cb * 2.0 * cs
    } else {
        screen(cb, 2.0f32.mul_add(cs, -1.0))
    }
}

#[inline(always)]
fn separable(mode: BlendMode, cb: f32, cs: f32) -> f32 {
    match mode {
        BlendMode::Multiply => cb * cs,
        BlendMode::Screen => screen(cb, cs),
        BlendMode::Overlay => hard_light(cs, cb),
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
        BlendMode::HardLight => hard_light(cb, cs),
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

#[inline(always)]
fn lum(c: [f32; 3]) -> f32 {
    0.3f32.mul_add(c[0], 0.59f32.mul_add(c[1], 0.11 * c[2]))
}

#[inline(always)]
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

#[inline(always)]
fn set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - lum(c);
    clip_color(c.map(|v| v + d))
}

#[inline(always)]
fn sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

#[inline(always)]
fn set_sat(c: [f32; 3], s: f32) -> [f32; 3] {
    let max = c[0].max(c[1]).max(c[2]);
    let min = c[0].min(c[1]).min(c[2]);
    if max - min <= f32::EPSILON {
        return [0.0; 3];
    }
    c.map(|v| (v - min) * s / (max - min))
}

#[inline(always)]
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
#[inline(always)]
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
        // Not `from_fn`, which is not always inlined.
        {
            let mix = |i: usize| separable(mode, cb[i], cs[i]);
            [mix(0), mix(1), mix(2)]
        }
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped to bytes.
    let to_byte = |v: f32| round_positive((v * 255.0).clamp(0.0, 255.0)) as u8;
    let mut out = [0u8; 4];
    for i in 0..3 {
        let v = (1.0 - da).mul_add(s[i], (1.0 - sa).mul_add(d[i], sa * da * mixed[i]));
        out[i] = to_byte(v);
    }
    out[3] = to_byte(sa.mul_add(1.0 - da, da));
    out
}

/// `a` moved `t` 255ths of the way to `b`, rounded to nearest.
#[inline(always)]
fn lerp(a: u8, b: u8, t: u8) -> u8 {
    #[allow(clippy::cast_possible_truncation)] // At most the difference.
    let step = mul(a.abs_diff(b), t) as u8;
    if b > a { a + step } else { a - step }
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
    match paint {
        Paint::Solid(color) => {
            let colors = vec![color; mask.width];
            for_each_row(pixmap, mask, clip, |row, _, _, cover| {
                composite_row(row, &colors[..cover.len()], cover, mode);
            });
        }
        Paint::Shader(shade) => fill_mask_with(pixmap, mask, mode, clip, shade),
        Paint::Gradient(gradient) => {
            let mut colors = vec![[0; 4]; mask.width];
            for_each_row(pixmap, mask, clip, |row, x, y, cover| {
                let colors = &mut colors[..cover.len()];
                #[allow(clippy::cast_precision_loss)] // Pixel coordinates are small.
                gradient.row(x as f32 + 0.5, y as f32 + 0.5, colors);
                composite_row(row, colors, cover, mode);
            });
        }
    }
}

/// The premultiplied colours of a paint, for [`fill_mask_with`].
pub trait Shader {
    /// The colour at device pixel centre (`x`, `y`). Mark it and what it calls
    /// `#[inline(always)]`: only what is compiled into the loop over a row uses the CPU's newest
    /// instructions. A closure is a shader too, but may stay outside.
    fn color(&self, x: f32, y: f32) -> [u8; 4];
}

impl<F: Fn(f32, f32) -> [u8; 4] + ?Sized> Shader for F {
    #[inline(always)]
    fn color(&self, x: f32, y: f32) -> [u8; 4] {
        self(x, y)
    }
}

/// [`fill_mask`] with a shader compiled into the loop over a row.
pub fn fill_mask_with(
    pixmap: &mut Pixmap,
    mask: &Mask,
    mode: BlendMode,
    clip: Option<&Mask>,
    shader: &(impl Shader + ?Sized),
) {
    let mut colors = vec![[0; 4]; mask.width];
    for_each_row(pixmap, mask, clip, |row, x, y, cover| {
        let colors = &mut colors[..cover.len()];
        shade_row(x, y, cover, colors, shader);
        composite_row(row, colors, cover, mode);
    });
}

/// Call `paint` with each row of `pixmap` that `mask` covers anything of: its pixels, the first
/// one's column, the row, and the mask's coverage of each through `clip`.
fn for_each_row(
    pixmap: &mut Pixmap,
    mask: &Mask,
    clip: Option<&Mask>,
    mut paint: impl FnMut(&mut [u8], usize, usize, &[u8]),
) {
    // The part of `mask`, which starts at `at`, within `len` pixels: where it starts there and
    // in the mask, and its length.
    let overlap = |at: i32, size: usize, len: usize| -> (usize, usize, usize) {
        let skipped = usize::try_from(-i64::from(at)).unwrap_or(0).min(size);
        let start = usize::try_from(at).unwrap_or(0).min(len);
        (start, skipped, (size - skipped).min(len - start))
    };
    let (x, mask_x, width) = overlap(mask.left, mask.width, pixmap.width);
    let (y, mask_y, height) = overlap(mask.top, mask.height, pixmap.height);
    if width == 0 {
        return;
    }
    let mut clipped = vec![0; if clip.is_some() { width } else { 0 }];
    for row in 0..height {
        let start = (mask_y + row) * mask.width + mask_x;
        let mut cover = &mask.data[start..start + width];
        if cover.iter().fold(0, |any, &v| any | v) == 0 {
            continue;
        }
        if let Some(clip) = clip {
            clip_row(cover, clip, x, y + row, &mut clipped);
            cover = &clipped;
        }
        let at = ((y + row) * pixmap.width + x) * 4;
        paint(&mut pixmap.data[at..at + width * 4], x, y + row, cover);
    }
}

/// The coverage `cover` of the pixels from (`x`, `y`) on, seen through `clip`.
pub fn clip_row(cover: &[u8], clip: &Mask, x: usize, y: usize, out: &mut [u8]) {
    out.fill(0);
    let position = |v: usize, origin: i32| i64::try_from(v).unwrap_or(0) - i64::from(origin);
    let Some(row) = usize::try_from(position(y, clip.top))
        .ok()
        .filter(|&row| row < clip.height)
    else {
        return;
    };
    let row = &clip.data[row * clip.width..(row + 1) * clip.width];
    // Pixels before the clip's left edge stay uncovered.
    let left = position(x, clip.left);
    let before = usize::try_from(-left).unwrap_or(0).min(cover.len());
    let row = row.get(usize::try_from(left).unwrap_or(0)..).unwrap_or(&[]);
    for ((out, &cover), &clip) in out[before..].iter_mut().zip(&cover[before..]).zip(row) {
        *out = u8::try_from(mul(cover, clip)).unwrap_or(255);
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Sse41];
    /// The colours of the covered pixels from (`x`, `y`) on.
    fn shade_row<S: Shader + ?Sized>(
        x: usize,
        y: usize,
        cover: &[u8],
        colors: &mut [[u8; 4]],
        shader: &S,
    ) {
        #[allow(clippy::cast_precision_loss)] // Pixel coordinates are small.
        for ((x, color), &cover) in (x..).zip(colors).zip(cover) {
            if cover != 0 {
                *color = shader.color(x as f32 + 0.5, y as f32 + 0.5);
            }
        }
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Sse41];
    /// Composite a row of premultiplied colours onto premultiplied pixels, each by its coverage.
    pub fn composite_row(row: &mut [u8], colors: &[[u8; 4]], cover: &[u8], mode: BlendMode) {
        if mode == BlendMode::SourceOver {
            source_over_row(row, colors, cover);
            return;
        }
        for ((dst, &src), &cover) in row.as_chunks_mut::<4>().0.iter_mut().zip(colors).zip(cover) {
            if cover == 0 {
                continue;
            }
            let out = composite(*dst, src, mode);
            for (dst, out) in dst.iter_mut().zip(out) {
                *dst = lerp(*dst, out, cover);
            }
        }
    }
}

/// Sixteen pixels at a time, the last ones with room to spare.
#[inline(always)]
fn source_over_row(row: &mut [u8], colors: &[[u8; 4]], cover: &[u8]) {
    const PIXELS: usize = 16;
    const BYTES: usize = PIXELS * 4;
    #[inline(always)]
    fn block(dst: &mut [u8; BYTES], src: &[[u8; 4]; PIXELS], cover: &[u8; PIXELS]) {
        if cover.iter().fold(0, |any, &v| any | v) == 0 {
            return;
        }
        let src = src.as_flattened();
        // Each byte's own coverage and room left by its source's alpha.
        let (mut by, mut room) = ([0; BYTES], [0; BYTES]);
        for i in 0..PIXELS {
            for k in 0..4 {
                by[i * 4 + k] = cover[i];
                room[i * 4 + k] = 255 - src[i * 4 + 3];
            }
        }
        for i in 0..BYTES {
            // At most 255 once clamped.
            #[allow(clippy::cast_possible_truncation)]
            let out = (u16::from(src[i]) + mul(dst[i], room[i])).min(255) as u8;
            dst[i] = lerp(dst[i], out, by[i]);
        }
    }
    let (blocks, rest) = row.as_chunks_mut::<BYTES>();
    let (color_blocks, colors) = colors.as_chunks::<PIXELS>();
    let (cover_blocks, cover) = cover.as_chunks::<PIXELS>();
    for ((dst, src), cover) in blocks.iter_mut().zip(color_blocks).zip(cover_blocks) {
        block(dst, src, cover);
    }
    if !rest.is_empty() {
        let (mut dst, mut src, mut by) = ([0; BYTES], [[0; 4]; PIXELS], [0; PIXELS]);
        dst[..rest.len()].copy_from_slice(rest);
        src[..colors.len()].copy_from_slice(colors);
        by[..cover.len()].copy_from_slice(cover);
        block(&mut dst, &src, &by);
        rest.copy_from_slice(&dst[..rest.len()]);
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
    use bmux_cpu_dispatch::testing::for_each_tier;

    use super::*;
    use crate::path::PathSink;

    const MODES: [BlendMode; 28] = [
        BlendMode::Clear,
        BlendMode::Source,
        BlendMode::Destination,
        BlendMode::SourceOver,
        BlendMode::DestinationOver,
        BlendMode::SourceIn,
        BlendMode::DestinationIn,
        BlendMode::SourceOut,
        BlendMode::DestinationOut,
        BlendMode::SourceAtop,
        BlendMode::DestinationAtop,
        BlendMode::Xor,
        BlendMode::Plus,
        BlendMode::Multiply,
        BlendMode::Screen,
        BlendMode::Overlay,
        BlendMode::Darken,
        BlendMode::Lighten,
        BlendMode::ColorDodge,
        BlendMode::ColorBurn,
        BlendMode::HardLight,
        BlendMode::SoftLight,
        BlendMode::Difference,
        BlendMode::Exclusion,
        BlendMode::Hue,
        BlendMode::Saturation,
        BlendMode::Color,
        BlendMode::Luminosity,
    ];

    #[test]
    fn mixing_by_coverage_rounds_to_nearest() {
        for a in 0..=255_u8 {
            for b in 0..=255_u8 {
                for t in (0..=255_u8).step_by(5) {
                    let (from, to) = (i32::from(a), i32::from(b));
                    let round = 127 * (to - from).signum();
                    let expected = from + ((to - from) * i32::from(t) + round) / 255;
                    assert_eq!(i32::from(lerp(a, b, t)), expected, "{a} {b} {t}");
                }
            }
        }
    }

    /// Every tier fills as [`composite`] and [`lerp`] do a pixel at a time: any mode, with the
    /// mask and the clip partly or wholly outside.
    #[test]
    fn every_tier_fills_as_one_pixel_at_a_time() {
        let mut seed = 0x2545_f491_u32;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut mask = |width: usize, height: usize, left: i32, top: i32| Mask {
            width,
            height,
            left,
            top,
            // Runs of nothing and of full coverage among partial.
            data: (0..width * height)
                .map(|i| match next() % 40 {
                    _ if i % 90 < 30 => 0,
                    n @ 0..20 => (n * 13) as u8,
                    _ => 255,
                })
                .collect(),
        };
        let color = |x: usize, y: usize| {
            let v = (x * 31 + y * 57) as u8;
            premultiply([v, v.wrapping_mul(7), 255 - v, v.wrapping_mul(3).max(1)])
        };
        let mut background = Pixmap::new(53, 9);
        for (i, px) in background
            .data
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .enumerate()
        {
            *px = color(i * 5 + 3, i / 53);
        }
        let places = [(0, 0), (-7, -2), (11, 3), (60, 0), (0, -20), (-80, 0)];
        for (n, (left, top)) in places.into_iter().enumerate() {
            let mask = mask(70, 8, left, top);
            let clip = Mask {
                left: 5 - left,
                top: 1,
                ..mask.clone()
            };
            for mode in MODES {
                let clip = (n % 2 == 0).then_some(&clip);
                let mut expected = background.clone();
                for y in 0..expected.height {
                    for x in 0..expected.width {
                        let within = |mask: &Mask| {
                            let (x, y) = (x as i32 - mask.left, y as i32 - mask.top);
                            if x < 0 || y < 0 {
                                0
                            } else {
                                mask.get(x as usize, y as usize)
                            }
                        };
                        let cover = mul(within(&mask), clip.map_or(255, within)) as u8;
                        let i = (y * expected.width + x) * 4;
                        let dst: [u8; 4] = expected.data[i..i + 4].try_into().unwrap();
                        let out = composite(dst, color(x, y), mode);
                        for k in 0..4 {
                            expected.data[i + k] = lerp(dst[k], out[k], cover);
                        }
                    }
                }
                let shade = |x: f32, y: f32| color(x as usize, y as usize);
                for_each_tier(|tier| {
                    let mut actual = background.clone();
                    fill_mask(&mut actual, &mask, Paint::Shader(&shade), mode, clip);
                    assert!(actual == expected, "{tier} {mode:?} at {left}, {top}");
                    let mut solid = background.clone();
                    fill_mask(&mut solid, &mask, Paint::Solid(color(9, 9)), mode, clip);
                    let mut shaded = background.clone();
                    fill_mask_with(&mut shaded, &mask, mode, clip, &|_, _| color(9, 9));
                    assert!(solid == shaded, "{tier} {mode:?} solid");
                });
            }
        }
    }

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
