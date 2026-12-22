//! The cell resampler: pictures drawn through any projection, and the mapping that routes
//! pointer input back into them.
//!
//! [`crate::paint::PaintCx::draw_picture_resampled`] (and
//! [`crate::paint::PaintCx::draw_picture_projected`], with the default [`ResampleOptions`]) draws a
//! [`Picture`] through a [`Projection`] of any class. An integer translation takes the exact replay
//! path of [`crate::paint::PaintCx::draw_picture`], unchanged. Every other projection resamples
//! the picture's cells onto the terminal grid:
//!
//! - **Sampling.** Each terminal cell inside the projected bounds and the clip is mapped back to the
//!   picture through the inverse projection at its centre ([`PictureMapping::sample`]); the cell it
//!   lands in is the cell it shows. Cells landing outside the picture, behind a projective
//!   horizon, or on cells the picture never wrote (transparent) are left alone.
//! - **Magnification** (a terminal cell covers at most one picture cell in each axis on an
//!   axis-aligned grid, or at most one cell of area under rotation, skew or perspective). Text is
//!   drawn once per source glyph, in the terminal cell whose sample lies closest to the glyph's
//!   anchor (the centre of its first column; ties go to the upper-left cell); the other cells it
//!   covers show its background. So text keeps reading normally at scale 1 under any sub-cell
//!   offset, spaced out at 2x, and is never repeated. A wide glyph is drawn only where the next
//!   terminal cell samples the same glyph, so it is never split; otherwise its cell shows its
//!   background. Box drawing on an axis-aligned grid is redrawn from the arms that cross each
//!   terminal cell's edges (`┌` at 2x is `┌─` over `│ `); on other grids its strokes are sampled
//!   into Braille dots. Block elements are sampled on an 8x8 grid per terminal cell and redrawn
//!   with the closest block glyph; Braille patterns are sampled dot by dot; shades repeat.
//! - **Minification** (a terminal cell covers more than one picture cell). Each terminal cell
//!   summarizes the picture cells under it from a grid of samples (one or two per dot of the
//!   chosen glyph set): its background is the dominant (or, with [`ColorSummary::Average`], the
//!   averaged) background, its foreground the dominant foreground of the inked samples, and its
//!   glyph is chosen by [`GlyphSummary`]: the most common inked glyph, a density shade, or
//!   sub-cell structure (Braille, quadrant, sextant or half-block dots set where the picture has
//!   ink). Summaries never carry links or modifiers.
//! - **Coverage.** Opaque picture cells replace the frame's; cells the picture drew over are drawn
//!   over (their style a patch, as painted); restyled cells restyle the frame's; blended cells are
//!   drawn as the picture's scratch frame blended them (over blank), not blended again. A summary
//!   takes the most common coverage of its samples (ties to the more opaque), skipping the cell
//!   when most are transparent; an opaque summary takes its background from the opaque samples
//!   alone, so drawn-over samples (no background of their own) never erase the frame's. A wide
//!   glyph whose continuation falls outside the clip is dropped, as the exact path drops it.
//!
//! Everything is deterministic: the same picture, projection, clip and options give the same
//! cells, bit for bit, on every system (IEEE basic operations and fused multiply-adds only, fixed
//! scan orders, ties broken by position).
//!
//! # Metadata through a projection
//!
//! The terminal cells a picture region maps to are the cells whose samples land in it, the cells
//! that show it. Every channel uses that one sampling, so painting and interaction agree:
//!
//! | Channel | Through a resampled projection |
//! | --- | --- |
//! | Hits and focus geometry | one region per row run (vertically equal runs merged) of the cells sampling the region, with the region's id and properties, in the picture's order; a region no cell samples (minified away) keeps the one cell its centre projects to, so it stays reachable. [`crate::hit::Hit::local`] is relative to the run: forward events with [`PictureMapping::forward_mouse`] or route them through [`crate::component::EventCx::with_projection`] instead. |
//! | Focus scope | the picture's scope is selected after its hits (which keep their own scopes), so later hits and earlier selection scopes see it as painted |
//! | Semantics | the bounding rectangle of the cells sampling the region (conservative under rotation) |
//! | Selection scopes | the bounding rectangles of the cells sampling their area and initiation area |
//! | Selection fragments and text runs | runs become fragments; on an axis-aligned grid each fragment covers exactly the cells sampling it, and a fragment no cell samples is dropped (as a partly clipped fragment is); under rotation, skew or perspective fragments are dropped, the scope stays, and pointer input reaches local cells through the mapping |
//! | Cursor | the cell showing the cursor's cell, or the cell its centre projects to |
//! | Occlusions | earlier metadata loses the cells sampling the occluded area |
//! | Images | not resampled: a cell presenter cannot scale images (presenters that can draw pictures natively arrive with F7); the cells the picture painted under them are drawn, and image declarations are kept |
//! | Links | registered again; a magnified cell keeps its link, summaries have none |
//! | Damage | the bounding rectangle of each damaged area's projection (a superset) |
//! | Metadata availability | the bounding rectangle of the cells sampling the area |
//! | Scroll hints and moves | dropped: they describe whole-cell motion, which a resampled picture does not have; its written cells are reported |
//! | Written spans | reported by the writes, as for any paint |
//!
//! [`PictureMapping`] is the inverse-mapping API: the same sampling as the paint, for applications
//! and the plane to forward pointer events into a picture's local coordinates.

pub(crate) mod glyphs;

pub(crate) use glyphs::{
    Class, DENSITY, Family, best_block_glyph, classify, compose_box, dot_bit, dot_glyph, dots,
};

use crate::event::MouseEvent;
use crate::geometry::{Point, Rect, Size};
use crate::hit::HitRegion;
use crate::picture::{Picture, PictureError, PictureRecording, ReplayPath};
use crate::projection::{Projection, ProjectionClass};

/// How a resampled picture summarizes the cells a terminal cell covers when it is minified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum GlyphSummary {
    /// [`Self::Representative`] while a terminal cell covers at most two picture cells on an
    /// axis-aligned grid (mild zoom out, still legible), Braille [`Self::Subcell`] structure
    /// otherwise.
    #[default]
    Auto,
    /// The most common inked glyph under the cell (narrow glyphs only; earlier samples win ties).
    Representative,
    /// A shade (`░▒▓█`) for the fraction of samples with ink.
    Density,
    /// Sub-cell dots set where the picture has ink.
    Subcell(SubcellGlyphs),
}

/// The dot glyphs a [`GlyphSummary::Subcell`] summary draws with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SubcellGlyphs {
    /// 2x4 Braille patterns.
    #[default]
    Braille,
    /// 2x2 quadrant blocks.
    Quadrant,
    /// 2x3 sextants (Symbols for Legacy Computing; not every font has them).
    Sextant,
    /// 1x2 half blocks.
    HalfBlock,
}

/// How a minified cell's colours are chosen from its samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ColorSummary {
    /// The most common colour (earlier samples win ties).
    #[default]
    Dominant,
    /// The mean of 24-bit colours when every sample has one, the dominant colour otherwise.
    Average,
}

/// How [`crate::paint::PaintCx::draw_picture_resampled`] redraws cells that do not map one to one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ResampleOptions {
    /// The glyph of a minified cell.
    pub glyphs: GlyphSummary,
    /// The colours of a minified cell.
    pub colors: ColorSummary,
}

impl ResampleOptions {
    /// [`GlyphSummary::Auto`] glyphs and [`ColorSummary::Dominant`] colours.
    pub const DEFAULT: Self = Self {
        glyphs: GlyphSummary::Auto,
        colors: ColorSummary::Dominant,
    };

    /// The defaults.
    #[must_use]
    pub const fn new() -> Self {
        Self::DEFAULT
    }

    /// Summarize minified glyphs with `glyphs`.
    #[must_use]
    pub const fn glyphs(mut self, glyphs: GlyphSummary) -> Self {
        self.glyphs = glyphs;
        self
    }

    /// Summarize minified colours with `colors`.
    #[must_use]
    pub const fn colors(mut self, colors: ColorSummary) -> Self {
        self.colors = colors;
        self
    }
}

/// Where a picture drawn through a projection landed, and how terminal cells map back into it.
///
/// [`crate::paint::PaintCx::draw_picture_resampled`] returns the mapping it painted with, and
/// [`crate::paint::PaintCx::picture_mapping`] computes the same mapping without painting (for an
/// event handler that recomputes the layout it painted). The paint samples exactly what
/// [`Self::sample`] returns, so a pointer event resolved through the mapping reaches the picture
/// cell drawn under it.
///
/// All of its geometry goes through one projection, from the picture's local cells to terminal
/// cells ([`Self::terminal_projection`]): the drawing projection offset exactly by the context's
/// origin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PictureMapping {
    projection: Projection,
    terminal: Projection,
    origin: [i64; 2],
    visible: Rect,
    bounds: Rect,
}

impl PictureMapping {
    /// The mapping of a picture with `bounds` drawn through `projection` from a context whose local
    /// origin is the terminal cell `origin`, clipped to `clip` (terminal): exactly the mapping
    /// [`crate::paint::PaintCx::draw_picture_resampled`] draws with there, and
    /// [`crate::paint::PaintCx::picture_mapping`] returns, for code that lays out projected
    /// pictures before (or without) painting them and routes input through the same sampling.
    #[must_use]
    pub fn new(bounds: Rect, projection: Projection, origin: [i64; 2], clip: Rect) -> Self {
        let terminal = projection.offset_by(origin[0], origin[1]);
        let visible = if bounds.is_empty() {
            Rect::new(clip.x, clip.y, 0, 0)
        } else {
            projected_cells(&terminal, bounds).map_or(clip, |cells| {
                clip_cells(cells, clip).unwrap_or_else(|| Rect::new(clip.x, clip.y, 0, 0))
            })
        };
        Self {
            projection,
            terminal,
            origin,
            visible,
            bounds,
        }
    }

    /// The projection from the picture's local coordinates to the drawing context's.
    #[must_use]
    pub const fn projection(&self) -> Projection {
        self.projection
    }

    /// The projection from the picture's local coordinates to terminal cells: what every sample,
    /// anchor and covered cell is computed through.
    #[must_use]
    pub const fn terminal_projection(&self) -> &Projection {
        &self.terminal
    }

    /// The terminal cell the drawing context's local origin is at.
    #[must_use]
    pub const fn origin(&self) -> [i64; 2] {
        self.origin
    }

    /// The terminal cells the picture may cover: its projected bounds inside the clip. Nothing
    /// outside them is drawn or reachable.
    #[must_use]
    pub const fn visible(&self) -> Rect {
        self.visible
    }

    /// The picture's local bounds.
    #[must_use]
    pub const fn bounds(&self) -> Rect {
        self.bounds
    }

    /// The local point (fractional) the terminal point `terminal` maps back to, or `None` behind a
    /// projective horizon. Not limited to the visible cells or the picture's bounds.
    #[must_use]
    pub fn local_point(&self, terminal: [f64; 2]) -> Option<[f64; 2]> {
        self.terminal.unproject(terminal)
    }

    /// [`Self::local_point`] of a row of points, each at `x` of its index and `y`.
    pub(crate) fn local_row(&self, x: impl Fn(usize) -> f64, y: f64, out: &mut [Option<[f64; 2]>]) {
        self.terminal.unproject_row(x, y, out);
    }

    /// The local point the centre of terminal cell `(x, y)` samples, whether or not it is visible.
    #[must_use]
    pub fn sample(&self, x: i64, y: i64) -> Option<[f64; 2]> {
        #[allow(clippy::cast_precision_loss)] // Terminal coordinates are far inside 2^52.
        let point = [x as f64 + 0.5, y as f64 + 0.5];
        self.local_point(point)
    }

    /// The local cell terminal cell `terminal` shows: the cell its centre samples, when it is
    /// visible and inside the picture's bounds. The cell of a wide glyph's continuation is
    /// returned as itself.
    #[must_use]
    pub fn to_local(&self, terminal: Point) -> Option<Point> {
        if !self.visible.contains(terminal) {
            return None;
        }
        let sample = self.sample(i64::from(terminal.x), i64::from(terminal.y))?;
        self.local_cell(sample)
    }

    /// The local cell holding the local point `point`, inside the picture's bounds.
    pub(crate) fn local_cell(&self, point: [f64; 2]) -> Option<Point> {
        let x = floor(point[0])?;
        let y = floor(point[1])?;
        let cell = Point::new(u16::try_from(x).ok()?, u16::try_from(y).ok()?);
        self.bounds.contains(cell).then_some(cell)
    }

    /// The terminal cell showing local cell `local`: among the cells sampling it, the one whose
    /// sample lies closest to the cell's centre (ties to the upper left), when it is visible.
    /// `None` when no cell samples it there (minified away, clipped, or behind a horizon).
    /// `to_local(to_terminal(cell)) == Some(cell)` whenever it is `Some`.
    #[must_use]
    pub fn to_terminal(&self, local: Point) -> Option<Point> {
        if !self.bounds.contains(local) {
            return None;
        }
        let (x, y) = self.anchor_cell([i64::from(local.x), i64::from(local.y)], 1)?;
        let point = Point::new(u16::try_from(x).ok()?, u16::try_from(y).ok()?);
        self.visible.contains(point).then_some(point)
    }

    /// The terminal cell the centre of local cell `local` projects into, when it is visible:
    /// where a minified cell appears. Unlike [`Self::to_terminal`], it need not show that cell.
    #[must_use]
    pub fn project_cell(&self, local: Point) -> Option<Point> {
        let centre = [f64::from(local.x) + 0.5, f64::from(local.y) + 0.5];
        let point = self.terminal_cell(centre)?;
        self.visible.contains(point).then_some(point)
    }

    /// The terminal cells (`[left, top, right, bottom)`, unclipped) covering the projection of
    /// the local rectangle `area`, or `None` when a corner is behind a projective horizon.
    pub(crate) fn projected_cells(&self, area: Rect) -> Option<[i64; 4]> {
        projected_cells(&self.terminal, area)
    }

    /// The terminal cells whose samples land in the local rectangle `area`, unclipped, as
    /// `[left, top, right, bottom)`, on an axis-aligned grid (where they form one rectangle).
    /// `None` when no cell samples it.
    pub(crate) fn axis_cells(&self, area: Rect) -> Option<[i64; 4]> {
        if area.is_empty() {
            return None;
        }
        let estimate = self.projected_cells(area)?;
        let columns = axis_span(
            |x| self.sample(x, 0).map(|sample| sample[0]),
            (area.x, area.right()),
            (estimate[0], estimate[2]),
        )?;
        let rows = axis_span(
            |y| self.sample(0, y).map(|sample| sample[1]),
            (area.y, area.bottom()),
            (estimate[1], estimate[3]),
        )?;
        Some([columns.0, rows.0, columns.1, rows.1])
    }

    /// The terminal cells (`[left, top, right, bottom)`, unclipped) a region over the local
    /// rectangle `area` is bounded by: the cells sampling it on an axis-aligned grid, otherwise
    /// the cells covering its projection (a superset of those sampling it). Painting registers
    /// semantics this way and event routing finds visible rectangles this way.
    pub(crate) fn region_cells(&self, area: Rect) -> Option<[i64; 4]> {
        if area.is_empty() {
            return None;
        }
        if axis_aligned(&self.terminal) {
            self.axis_cells(area)
        } else {
            self.projected_cells(area)
        }
    }

    /// The terminal cell containing the projection of the local point `point`.
    pub(crate) fn terminal_cell(&self, point: [f64; 2]) -> Option<Point> {
        let [x, y] = self.terminal.project(point)?;
        let (x, y) = (floor(x)?, floor(y)?);
        Some(Point::new(u16::try_from(x).ok()?, u16::try_from(y).ok()?))
    }

    /// The terminal cell that draws the glyph of `width` columns whose first column is local cell
    /// `leader`: among the nine cells around the projection of the first column's centre, the one
    /// whose sample lands in the glyph closest to that centre (ties to the upper left). `None`
    /// when none of them samples it.
    pub(crate) fn anchor_cell(&self, leader: [i64; 2], width: u8) -> Option<(i64, i64)> {
        self.anchor_cell_with(leader, width, |x, y| self.sample(x, y))
    }

    /// [`Self::anchor_cell`], with `sample` giving [`Self::sample`] (a painter's cache of it).
    /// On an axis-aligned grid the two axes are independent, so the column and the row are chosen
    /// separately: the same cell, from six samples instead of nine.
    pub(crate) fn anchor_cell_with(
        &self,
        leader: [i64; 2],
        width: u8,
        sample: impl Fn(i64, i64) -> Option<[f64; 2]>,
    ) -> Option<(i64, i64)> {
        if axis_aligned(&self.terminal) {
            return Some((
                self.anchor_column(leader[0], width)?,
                self.anchor_row(leader[1])?,
            ));
        }
        #[allow(clippy::cast_precision_loss)] // Cell coordinates are far inside 2^52.
        let anchor = [leader[0] as f64 + 0.5, leader[1] as f64 + 0.5];
        let [px, py] = self.terminal.project(anchor)?;
        let (cx, cy) = (floor(px)?, floor(py)?);
        let mut best: Option<((i64, i64), f64)> = None;
        for y in cy - 1..=cy + 1 {
            for x in cx - 1..=cx + 1 {
                let Some(sample) = sample(x, y) else {
                    continue;
                };
                let (Some(sx), Some(sy)) = (floor(sample[0]), floor(sample[1])) else {
                    continue;
                };
                if sy != leader[1] || sx < leader[0] || sx >= leader[0] + i64::from(width) {
                    continue;
                }
                let (dx, dy) = (sample[0] - anchor[0], sample[1] - anchor[1]);
                let distance = dx.mul_add(dx, dy * dy);
                if best.is_none_or(|(_, closest)| distance < closest) {
                    best = Some(((x, y), distance));
                }
            }
        }
        best.map(|(cell, _)| cell)
    }

    /// On an axis-aligned grid: the terminal column drawing a glyph of `width` columns starting
    /// at local column `column` (see [`Self::anchor_cell`]).
    pub(crate) fn anchor_column(&self, column: i64, width: u8) -> Option<i64> {
        #[allow(clippy::cast_precision_loss)] // Cell coordinates are far inside 2^52.
        let anchor = column as f64 + 0.5;
        self.anchor_axis(
            anchor,
            |terminal| {
                let sample = self.sample(terminal, 0)?[0];
                let cell = floor(sample)?;
                (cell >= column && cell < column + i64::from(width)).then_some(sample)
            },
            0,
        )
    }

    /// On an axis-aligned grid: the terminal row drawing local row `row`.
    pub(crate) fn anchor_row(&self, row: i64) -> Option<i64> {
        #[allow(clippy::cast_precision_loss)] // Cell coordinates are far inside 2^52.
        let anchor = row as f64 + 0.5;
        self.anchor_axis(
            anchor,
            |terminal| {
                let sample = self.sample(0, terminal)?[1];
                (floor(sample)? == row).then_some(sample)
            },
            1,
        )
    }

    /// Among the three terminal positions around the projection of `anchor` on `axis`, the one
    /// whose sample (`sample`, `None` when it lands outside the glyph) is closest to it; ties to
    /// the lower position.
    fn anchor_axis(
        &self,
        anchor: f64,
        sample: impl Fn(i64) -> Option<f64>,
        axis: usize,
    ) -> Option<i64> {
        let mut point = [0.0; 2];
        point[axis] = anchor;
        let centre = floor(self.terminal.project(point)?[axis])?;
        let mut best: Option<(i64, f64)> = None;
        for terminal in centre - 1..=centre + 1 {
            let Some(sample) = sample(terminal) else {
                continue;
            };
            let distance = (sample - anchor) * (sample - anchor);
            if best.is_none_or(|(_, closest)| distance < closest) {
                best = Some((terminal, distance));
            }
        }
        best.map(|(terminal, _)| terminal)
    }

    /// The topmost of `picture`'s hit regions under terminal cell `terminal` (as
    /// [`crate::hit::HitMap::hit_test`] finds it in the picture), with the local cell it was hit
    /// at. `picture` is the picture this mapping drew.
    #[must_use]
    pub fn hit_test<'picture>(
        &self,
        picture: &'picture Picture,
        terminal: Point,
    ) -> Option<(Point, &'picture HitRegion)> {
        let local = self.to_local(terminal)?;
        picture
            .hits()
            .hit_test(local)
            .map(|hit| (local, hit.region))
    }

    /// `event` with its position moved into the picture's local coordinates, or `None` when it is
    /// not over a cell of the picture.
    #[must_use]
    pub fn forward_mouse(&self, mut event: MouseEvent) -> Option<MouseEvent> {
        event.position = self.to_local(event.position)?;
        Some(event)
    }
}

/// The result of drawing a picture through a projection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProjectedDraw {
    /// How it was drawn: [`ReplayPath::Cells`] or [`ReplayPath::Operations`] for an integer
    /// translation, [`ReplayPath::Resampled`] otherwise, [`ReplayPath::Clipped`] when nothing was
    /// visible.
    pub path: ReplayPath,
    /// The mapping it was drawn with.
    pub mapping: PictureMapping,
}

impl Picture {
    /// A thumbnail of the picture at exactly `size` cells: the picture drawn through the scale that
    /// fits its bounds onto `size` (each axis on its own) with `options`, recorded as a new picture
    /// with bounds at the origin. This is the plane's generic `thumbnail` detail level; it keeps
    /// every channel the resampler carries (hits, semantics, selection scopes, links where cells
    /// are magnified). A thumbnail the size of the picture is the picture replayed exactly.
    ///
    /// # Errors
    /// Returns a [`PictureError`] when the thumbnail does not fit the default recording budget.
    pub fn thumbnail(&self, size: Size, options: ResampleOptions) -> Result<Self, PictureError> {
        let recording = PictureRecording::new(Rect::new(0, 0, size.width, size.height));
        let bounds = self.bounds();
        if bounds.is_empty() || size.is_empty() {
            return recording.record(|_| {});
        }
        let sx = f64::from(size.width) / f64::from(bounds.width);
        let sy = f64::from(size.height) / f64::from(bounds.height);
        let projection = Projection::from_affine([
            sx,
            0.0,
            -sx * f64::from(bounds.x),
            0.0,
            sy,
            -sy * f64::from(bounds.y),
        ]);
        recording.record(|cx| {
            if let Ok(projection) = projection {
                // A translation that does not fit is impossible here: bounds and size are cells.
                let _ = cx.draw_picture_resampled(self, &projection, options);
            }
        })
    }
}

/// Whether `projection` keeps rows as rows and columns as columns (no rotation, skew or
/// perspective; flips allowed).
// Exact comparisons: only exact zeros keep the axes.
#[allow(clippy::float_cmp)]
pub(crate) fn axis_aligned(projection: &Projection) -> bool {
    let m = projection.matrix();
    projection.class() != ProjectionClass::Projective && m[1] == 0.0 && m[3] == 0.0
}

/// The floor of `value` as a whole number, when it is finite and far inside `i64`.
pub(crate) fn floor(value: f64) -> Option<i64> {
    let value = value.floor();
    // Range-checked first: the cast is exact for whole numbers inside it.
    #[allow(clippy::cast_possible_truncation)]
    (value.is_finite() && value.abs() < 1.0e15).then_some(value as i64)
}

/// The terminal cells (as `[left, top, right, bottom)`) covering the projection of `bounds`
/// through `projection` (local to terminal), or `None` when a corner is behind a projective
/// horizon.
fn projected_cells(projection: &Projection, bounds: Rect) -> Option<[i64; 4]> {
    let extent = projection.project_cell_rect(bounds)?.bounds();
    Some([
        floor(extent.min[0])?,
        floor(extent.min[1])?,
        floor(extent.max[0].ceil())?,
        floor(extent.max[1].ceil())?,
    ])
}

/// `cells` (`[left, top, right, bottom)`) inside `clip`, or `None` when they miss it.
pub(crate) fn clip_cells(cells: [i64; 4], clip: Rect) -> Option<Rect> {
    let left = cells[0].max(i64::from(clip.x));
    let top = cells[1].max(i64::from(clip.y));
    let right = cells[2].min(i64::from(clip.right()));
    let bottom = cells[3].min(i64::from(clip.bottom()));
    if left >= right || top >= bottom {
        return None;
    }
    Some(Rect::new(
        u16::try_from(left).ok()?,
        u16::try_from(top).ok()?,
        u16::try_from(right - left).ok()?,
        u16::try_from(bottom - top).ok()?,
    ))
}

/// The terminal cells covering the projection of the local rectangle `area`, inside `clip`; all
/// of `clip` when a corner is behind a projective horizon.
pub(crate) fn projected_area(mapping: &PictureMapping, area: Rect, clip: Rect) -> Option<Rect> {
    projected_cells(&mapping.terminal, area).map_or_else(
        || (!clip.is_empty()).then_some(clip),
        |cells| clip_cells(cells, clip),
    )
}

/// The span `[first, last + 1)` of terminal positions whose sample (by `sample`, monotonic in
/// the position on an axis-aligned grid) lands in local cells `range`, given an estimate of it
/// from the projection of the range's edges (within a cell of the truth). `None` when none does.
fn axis_span(
    sample: impl Fn(i64) -> Option<f64>,
    range: (u16, u16),
    estimate: (i64, i64),
) -> Option<(i64, i64)> {
    let inside = |position: i64| {
        sample(position)
            .and_then(floor)
            .is_some_and(|cell| cell >= i64::from(range.0) && cell < i64::from(range.1))
    };
    let (low, high) = (estimate.0 - 2, estimate.1 + 2);
    if high - low <= 64 {
        let first = (low..=high).find(|position| inside(*position))?;
        let last = (first..=high).rev().find(|position| inside(*position))?;
        return Some((first, last + 1));
    }
    let first = (low..=low + 4).find(|position| inside(*position))?;
    let last = (high - 4..=high).rev().find(|position| inside(*position))?;
    Some((first, last + 1))
}

#[cfg(test)]
mod tests;
