//! How far a frame drawn by one backend is from another's.
//!
//! The GPU does not give the CPU's bits: it snaps corners to its own grid and works in `f32`.
//! So along an edge (of a triangle, a texel, a band of light) a pixel may show what its
//! neighbour shows on the CPU, and elsewhere a colour may be off by the rounding. Anything else
//! is a difference that can be seen.

use bmux_tui_components::raster3d::FrameBuffer;

/// The most a colour channel may differ by, in steps of 1/255, and still count as the same.
pub const COLOR: u8 = 2;
/// The most a depth may differ by, as a share of itself, and still count as the same.
pub const DEPTH: f64 = 2e-5;
/// How much of a depth's range around a pixel its own may be off by, too: the corners of a
/// surface seen at a slant are snapped to a fraction of a pixel, which moves its depths.
pub const SNAPPED: f64 = 1.0 / 32.0;
/// The most pixels that may show neither what they should nor what a neighbour should, as a
/// share of all.
pub const STRAYS: f64 = 0.001;
/// The most pixels whose depth may be outside what is around them, as a share of all.
///
/// More than
/// [`STRAYS`]: rasterizers find a depth from its triangle's plane in `f32`, and that of a
/// sliver seen edge on is steep enough to be off by 1 part in 10,000.
pub const STRAY_DEPTHS: f64 = 0.005;
/// The fewest pixels whose tag must be the same, as a share of all.
pub const SAME_TAGS: f64 = 0.995;

/// How two frames differ.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Difference {
    /// Pixels compared.
    pub pixels: u64,
    /// Pixels whose colours differ by more than [`COLOR`].
    pub colors: u64,
    /// Of those, the ones whose colour no neighbour has in the reference either.
    pub stray_colors: u64,
    /// Pixels whose tags differ.
    pub tags: u64,
    /// Of those, the ones whose tag no neighbour has in the reference either.
    pub stray_tags: u64,
    /// Pixels whose depths differ by more than [`DEPTH`] and [`SNAPPED`] allow.
    pub depths: u64,
    /// Of those, the ones whose depth is outside what the reference has around them.
    pub stray_depths: u64,
}

fn share(count: u64, of: u64) -> f64 {
    #[allow(clippy::cast_precision_loss)] // Counts of pixels.
    let share = count as f64 / of.max(1) as f64;
    share
}

impl Difference {
    /// Whether the frames are as alike as two renderers' must be; if not, what is wrong.
    ///
    /// # Errors
    ///
    /// The measure that failed, and all of them.
    pub fn verdict(&self) -> Result<(), String> {
        // A few pixels of a tiny frame are a large share of it.
        let few = |count, most| count <= 3 || share(count, self.pixels) <= most;
        let wrong = if !few(self.stray_colors, STRAYS) {
            "colours"
        } else if !few(self.stray_tags, STRAYS) || !few(self.tags, 1.0 - SAME_TAGS) {
            "tags"
        } else if !few(self.stray_depths, STRAY_DEPTHS) {
            "depths"
        } else {
            return Ok(());
        };
        Err(format!("{wrong} differ: {self:?}"))
    }
}

/// Whether no channel of the colours differs by more than [`COLOR`].
#[must_use]
pub const fn alike(a: bmux_color::Rgb, b: bmux_color::Rgb) -> bool {
    a.r.abs_diff(b.r) <= COLOR && a.g.abs_diff(b.g) <= COLOR && a.b.abs_diff(b.b) <= COLOR
}

/// Compare `drawn` with `reference`, telling `stray` each pixel that shows neither what it
/// should nor what a neighbour should.
///
/// # Errors
///
/// When they are not of one size.
pub fn compare(
    reference: &FrameBuffer,
    drawn: &FrameBuffer,
    mut stray: impl FnMut(u16, u16),
) -> Result<Difference, String> {
    let size = reference.pixels();
    if drawn.pixels() != size {
        return Err(format!("{:?} pixels, not {size:?}", drawn.pixels()));
    }
    let mut difference = Difference {
        pixels: u64::from(size.width) * u64::from(size.height),
        ..Difference::default()
    };
    for y in 0..size.height {
        for x in 0..size.width {
            let around = || {
                let rows = y.saturating_sub(1)..=(y + 1).min(size.height - 1);
                rows.flat_map(move |y| {
                    let columns = x.saturating_sub(1)..=(x + 1).min(size.width - 1);
                    columns.map(move |x| (x, y))
                })
            };
            let mut strays = false;
            if let (Some(a), Some(b)) = (reference.pixel(x, y), drawn.pixel(x, y)) {
                let near = |a: bmux_color::Rgb| alike(a, b);
                if !near(a) {
                    difference.colors += 1;
                    if !around().any(|(x, y)| reference.pixel(x, y).is_some_and(near)) {
                        difference.stray_colors += 1;
                        strays = true;
                    }
                }
            }
            let tag = drawn.tag(x, y);
            if reference.tag(x, y) != tag {
                difference.tags += 1;
                if !around().any(|(x, y)| reference.tag(x, y) == tag) {
                    difference.stray_tags += 1;
                    strays = true;
                }
            }
            match (reference.depth(x, y), drawn.depth(x, y)) {
                (Some(a), Some(b)) if (a - b).abs() > a.max(b) * DEPTH => {
                    let depths = around().filter_map(|(x, y)| reference.depth(x, y));
                    let (low, high) = depths.fold((f64::MAX, 0.0_f64), |(low, high), depth| {
                        (low.min(depth), high.max(depth))
                    });
                    let most = a.max(b).mul_add(DEPTH, (high - low) * SNAPPED);
                    difference.depths += u64::from((a - b).abs() > most);
                    if b < low - most || b > high + most {
                        difference.stray_depths += 1;
                        strays = true;
                    }
                }
                (a, b) if a.is_some() != b.is_some() => {
                    difference.depths += 1;
                    if !around().any(|(x, y)| reference.depth(x, y).is_some() == b.is_some()) {
                        difference.stray_depths += 1;
                        strays = true;
                    }
                }
                _ => {}
            }
            if strays {
                stray(x, y);
            }
        }
    }
    Ok(difference)
}
