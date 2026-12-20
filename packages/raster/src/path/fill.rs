//! An owned anti-aliased scanline rasterizer producing coverage masks.
//!
//! Paths are flattened to line segments (quadratic and cubic Béziers by adaptive
//! subdivision), then each pixel row is sampled on [`SUBSAMPLES`] sub-scanlines. On each
//! sub-scanline the crossings are sorted and the inside spans are found with the chosen
//! fill rule (non-zero or even-odd); spans contribute their exact horizontal overlap with
//! each pixel. Coverage is therefore exact horizontally and quantized to 1/16 vertically,
//! and fill rules are exact even for self-overlapping contours.
//!
//! Sub-pixel positioning comes from the transform: pass a fractional translation.
//! Hinting is not applied (outlines are rendered unhinted, as on macOS).

use super::{Path, Transform};

/// Vertical samples per pixel.
pub const SUBSAMPLES: usize = 16;

/// Largest mask side accepted, in pixels.
pub const MAX_SIDE: usize = 8192;

/// How overlapping contours combine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FillRule {
    /// Inside where the winding number is non-zero (TrueType and CFF glyphs).
    #[default]
    NonZero,
    /// Inside where the winding number is odd.
    EvenOdd,
}

/// An 8-bit coverage mask.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mask {
    /// Width in pixels.
    pub width: usize,
    /// Height in pixels.
    pub height: usize,
    /// Pixel column of the mask's left edge in the target space.
    pub left: i32,
    /// Pixel row of the mask's top edge in the target space.
    pub top: i32,
    /// Row-major coverage, 0 (outside) to 255 (fully covered).
    pub data: Vec<u8>,
}

impl Mask {
    /// Coverage at (`x`, `y`) within the mask, 0 outside.
    #[must_use]
    pub fn get(&self, x: usize, y: usize) -> u8 {
        if x < self.width && y < self.height {
            self.data[y * self.width + x]
        } else {
            0
        }
    }

    /// Sum of coverage over all pixels (a stable checksum for golden tests).
    #[must_use]
    pub fn total(&self) -> u64 {
        self.data.iter().map(|&v| u64::from(v)).sum()
    }
}

#[derive(Debug, Clone, Copy)]
struct Edge {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    dir: i32,
}

/// Rasterize `path` after applying `transform` (which maps path units to pixels, y down).
#[must_use]
pub fn rasterize(path: &Path, transform: &Transform, fill: FillRule) -> Mask {
    rasterize_in(path, transform, fill, None)
}

/// Rasterize like [`rasterize`], limiting the mask to the pixel rectangle `bounds`
/// (`[left, top, right, bottom]`, exclusive right and bottom), as a canvas or clip does.
#[must_use]
#[allow(clippy::too_many_lines)] // One scanline loop; splitting it obscures the data flow.
pub fn rasterize_in(
    path: &Path,
    transform: &Transform,
    fill: FillRule,
    bounds: Option<[i32; 4]>,
) -> Mask {
    let mapped = path.transformed(transform);
    let polys = mapped.flatten(0.1);
    let mut edges = Vec::new();
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for poly in &polys {
        for (i, a) in poly.iter().enumerate() {
            let b = poly[(i + 1) % poly.len()];
            if !(a.x.is_finite() && a.y.is_finite() && b.x.is_finite() && b.y.is_finite()) {
                continue;
            }
            min_x = min_x.min(a.x);
            max_x = max_x.max(a.x);
            min_y = min_y.min(a.y);
            max_y = max_y.max(a.y);
            if (a.y - b.y).abs() < f32::EPSILON {
                continue;
            }
            if a.y < b.y {
                edges.push(Edge {
                    x0: a.x,
                    y0: a.y,
                    x1: b.x,
                    y1: b.y,
                    dir: 1,
                });
            } else {
                edges.push(Edge {
                    x0: b.x,
                    y0: b.y,
                    x1: a.x,
                    y1: a.y,
                    dir: -1,
                });
            }
        }
    }
    if edges.is_empty() {
        return Mask::default();
    }
    let (mut left, mut top, mut right, mut bottom) =
        (min_x.floor(), min_y.floor(), max_x.ceil(), max_y.ceil());
    if let Some([l, t, r, b]) = bounds {
        #[allow(clippy::cast_precision_loss)] // Pixel bounds are small.
        {
            left = left.max(l as f32);
            top = top.max(t as f32);
            right = right.min(r as f32);
            bottom = bottom.min(b as f32);
        }
    }
    let width = (right - left).max(0.0);
    let height = (bottom - top).max(0.0);
    #[allow(clippy::cast_precision_loss)]
    if width > MAX_SIDE as f32 || height > MAX_SIDE as f32 || width == 0.0 || height == 0.0 {
        return Mask::default();
    }
    // Bounded, non-negative values checked above.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (width, height) = (width as usize, height as usize);
    for e in &mut edges {
        e.x0 -= left;
        e.x1 -= left;
        e.y0 -= top;
        e.y1 -= top;
    }
    edges.sort_by(|a, b| a.y0.total_cmp(&b.y0));
    let mut data = vec![0u8; width * height];
    let mut cover = vec![0.0f32; width + 2];
    let mut diff = vec![0.0f32; width + 2];
    let mut crossings: Vec<(f32, i32)> = Vec::new();
    let mut active: Vec<usize> = Vec::new();
    let mut next_edge = 0usize;
    #[allow(clippy::cast_precision_loss)]
    let weight = 1.0 / SUBSAMPLES as f32;
    #[allow(clippy::cast_precision_loss)]
    let width_f = width as f32;
    for row in 0..height {
        cover.fill(0.0);
        diff.fill(0.0);
        for sub in 0..SUBSAMPLES {
            #[allow(clippy::cast_precision_loss)]
            let y = (sub as f32 + 0.5).mul_add(weight, row as f32);
            while next_edge < edges.len() && edges[next_edge].y0 <= y {
                active.push(next_edge);
                next_edge += 1;
            }
            active.retain(|&i| edges[i].y1 > y);
            crossings.clear();
            for &i in &active {
                let e = edges[i];
                if e.y0 <= y && y < e.y1 {
                    let t = (y - e.y0) / (e.y1 - e.y0);
                    crossings.push(((e.x1 - e.x0).mul_add(t, e.x0), e.dir));
                }
            }
            crossings.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut winding = 0i32;
            for k in 0..crossings.len() {
                winding += crossings[k].1;
                let inside = match fill {
                    FillRule::NonZero => winding != 0,
                    FillRule::EvenOdd => winding % 2 != 0,
                };
                if inside && k + 1 < crossings.len() {
                    let a = crossings[k].0.clamp(0.0, width_f);
                    let b = crossings[k + 1].0.clamp(0.0, width_f);
                    add_span(&mut cover, &mut diff, a, b, weight);
                }
            }
        }
        let mut run = 0.0f32;
        let out = &mut data[row * width..(row + 1) * width];
        for (x, px) in out.iter_mut().enumerate() {
            run += diff[x];
            let c = (run + cover[x]).clamp(0.0, 1.0);
            // In 0..=255 after clamping.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                *px = (c * 255.0).round() as u8;
            }
        }
    }
    #[allow(clippy::cast_possible_truncation)] // Bounded by MAX_SIDE-sized geometry.
    Mask {
        width,
        height,
        left: left as i32,
        top: top as i32,
        data,
    }
}

fn add_span(cover: &mut [f32], diff: &mut [f32], a: f32, b: f32, w: f32) {
    if b <= a {
        return;
    }
    // Non-negative after clamping by the caller.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (ia, ib) = (a.floor() as usize, b.floor() as usize);
    #[allow(clippy::cast_precision_loss)]
    let (fa, fb) = (ia as f32, ib as f32);
    if ia == ib {
        cover[ia] = (b - a).mul_add(w, cover[ia]);
        return;
    }
    cover[ia] = (fa + 1.0 - a).mul_add(w, cover[ia]);
    if ib > ia + 1 {
        diff[ia + 1] += w;
        diff[ib] -= w;
    }
    if ib < cover.len() {
        cover[ib] = (b - fb).mul_add(w, cover[ib]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::PathSink;

    fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> Path {
        let mut p = Path::new();
        p.move_to(x0, y0);
        p.line_to(x1, y0);
        p.line_to(x1, y1);
        p.line_to(x0, y1);
        p.close();
        p
    }

    #[test]
    fn pixel_aligned_square_is_fully_covered() {
        let m = rasterize(
            &rect(0.0, 0.0, 2.0, 2.0),
            &Transform::IDENTITY,
            FillRule::NonZero,
        );
        assert_eq!((m.width, m.height), (2, 2));
        assert_eq!(m.data, vec![255; 4]);
    }

    #[test]
    fn half_pixel_offset_splits_coverage() {
        let m = rasterize(
            &rect(0.0, 0.0, 2.0, 2.0),
            &Transform::translate(0.5, 0.0),
            FillRule::NonZero,
        );
        assert_eq!((m.width, m.height, m.left), (3, 2, 0));
        assert_eq!(m.data, vec![128, 255, 128, 128, 255, 128]);
    }

    #[test]
    fn fill_rules_differ_on_overlap() {
        let mut p = rect(0.0, 0.0, 4.0, 4.0);
        rect(1.0, 1.0, 3.0, 3.0).replay(&mut p);
        let nz = rasterize(&p, &Transform::IDENTITY, FillRule::NonZero);
        let eo = rasterize(&p, &Transform::IDENTITY, FillRule::EvenOdd);
        assert_eq!(nz.get(1, 1), 255);
        assert_eq!(eo.get(1, 1), 0);
        assert_eq!(eo.get(0, 0), 255);
    }

    #[test]
    fn triangle_has_half_coverage_on_the_diagonal() {
        let mut p = Path::new();
        p.move_to(0.0, 0.0);
        p.line_to(4.0, 0.0);
        p.line_to(0.0, 4.0);
        p.close();
        let m = rasterize(&p, &Transform::IDENTITY, FillRule::NonZero);
        assert_eq!(m.get(0, 0), 255);
        assert_eq!(m.get(3, 0), 128);
        assert_eq!(m.get(3, 3), 0);
        // Area 8 pixels.
        assert!((i64::try_from(m.total()).unwrap() - 8 * 255).abs() < 8);
    }
}
