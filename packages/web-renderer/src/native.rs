//! Native picture draws in browser output: projected pictures a browser draws itself.
//!
//! A frame prepared for a presenter that declared [`PictureCapabilities`] beyond cells lists
//! its projected pictures as native draws ([`PreparedPresentation::native_pictures`]) beside
//! the cells, which always hold the resampled fallback. This module is their browser form:
//! [`BrowserPicture`] is a picture's cells (with which of them draw), identified by the
//! SHA-256 of its encoding so a transport and a renderer reuse it by identity, and
//! [`BrowserNativeDraw`] is one draw: the picture, its projection to frame cells, the frame
//! cells it may cover and the ones where it must not show.
//!
//! The browser draws the cells as always, then each draw it can draw (see
//! [`BrowserNativeDraw::drawable`]) through a CSS `matrix3d` ([`BrowserNativeDraw::css_matrix3d`])
//! clipped to the cells it shows ([`BrowserNativeDraw::clip_path_data`]). Everything else,
//! hit testing included, stays with the cells. The design is F7 of
//! `docs/development/plane-foundation-plan.md`.
use std::sync::Arc;

use bmux_tui::{
    buffer::Buffer,
    geometry::{Point, Rect},
    image::ImageContribution,
    native_picture::{NativePicture, NativeProjections, PictureCapabilities, PicturePath},
    picture::{Picture, PictureCellCoverage},
    presentation::PreparedPresentation,
    projection::{Projection, ProjectionClass},
};
use serde::{Deserialize, Serialize};

use crate::DecodeError;

/// Native draws one frame may carry; later ones are left to their fallback cells.
pub const MAX_NATIVE_DRAWS: usize = 64;
/// Cells one picture may hold.
pub const MAX_PICTURE_CELLS: usize = 65_536;
/// Cells all of a frame's distinct pictures may hold together.
pub const MAX_FRAME_PICTURE_CELLS: usize = 262_144;
/// Hidden row runs one frame's draws may list together.
pub const MAX_HIDDEN_RUNS: usize = 16_384;

/// The token a viewer declares its picture capabilities with, in a transport handshake:
/// `none`, `affine` or `projective`, with `-pixels` appended for the pixel fallback.
#[must_use]
pub const fn capabilities_token(capabilities: PictureCapabilities) -> &'static str {
    match (capabilities.native, capabilities.pixel_fallback) {
        (NativeProjections::None, false) => "none",
        (NativeProjections::None, true) => "none-pixels",
        (NativeProjections::Affine, false) => "affine",
        (NativeProjections::Affine, true) => "affine-pixels",
        (NativeProjections::Projective, false) => "projective",
        (NativeProjections::Projective, true) => "projective-pixels",
    }
}

/// The capabilities a [`capabilities_token`] declares; `None` for anything else.
#[must_use]
pub fn parse_capabilities_token(token: &str) -> Option<PictureCapabilities> {
    let (native, pixel_fallback) = match token.strip_suffix("-pixels") {
        Some(native) => (native, true),
        None => (token, false),
    };
    let native = match native {
        "none" => NativeProjections::None,
        "affine" => NativeProjections::Affine,
        "projective" => NativeProjections::Projective,
        _ => return None,
    };
    Some(PictureCapabilities::native(native).with_pixel_fallback(pixel_fallback))
}

/// How a picture cell draws over what is under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PictureCellPaint {
    /// Background and glyph: it replaces the cell under it.
    Opaque,
    /// Glyph only, over what is under it.
    Glyph,
}

/// A run of picture cells on one row drawing the same way, in the picture's local cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PictureCellRun {
    pub y: u16,
    pub x: u16,
    pub width: u16,
    pub paint: PictureCellPaint,
}

/// A picture's cells, in its local coordinates, and the runs of them that draw. Cells outside
/// every run are transparent (and so are cells it only restyles or blends: the fallback cells
/// under the draw show there).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserPicture {
    id: String,
    bytes: Arc<[u8]>,
    buffer: Buffer,
    runs: Vec<PictureCellRun>,
}

impl BrowserPicture {
    /// The browser form of a recorded picture.
    ///
    /// # Errors
    /// A picture of more than [`MAX_PICTURE_CELLS`] cells.
    pub fn from_picture(picture: &Picture) -> Result<Self, DecodeError> {
        let bounds = picture.bounds();
        if usize::from(bounds.width) * usize::from(bounds.height) > MAX_PICTURE_CELLS {
            return Err(DecodeError::Limit("picture cells"));
        }
        let source = picture.buffer();
        let mut buffer = Buffer::empty(bounds);
        let mut runs = Vec::new();
        for y in bounds.y..bounds.bottom() {
            let mut open: Option<PictureCellRun> = None;
            for x in bounds.x..bounds.right() {
                let point = Point::new(x, y);
                if let Some(cell) = source.get(point) {
                    buffer.set_cell_verbatim(
                        point,
                        cell.symbol.as_str(),
                        cell.style,
                        cell.width(),
                        cell.is_wide_continuation(),
                    );
                }
                let paint = match picture.coverage_at(point) {
                    PictureCellCoverage::Opaque => Some(PictureCellPaint::Opaque),
                    PictureCellCoverage::DrawnOver => Some(PictureCellPaint::Glyph),
                    PictureCellCoverage::Transparent
                    | PictureCellCoverage::Restyled
                    | PictureCellCoverage::Dependent => None,
                };
                match open.as_mut() {
                    Some(run) if Some(run.paint) == paint => run.width += 1,
                    _ => {
                        runs.extend(open.take());
                        open = paint.map(|paint| PictureCellRun {
                            y,
                            x,
                            width: 1,
                            paint,
                        });
                    }
                }
            }
            runs.extend(open);
        }
        Self::new(buffer, runs)
    }

    /// A picture of `buffer`'s cells drawing `runs`, encoded once for its identity.
    pub(crate) fn new(buffer: Buffer, runs: Vec<PictureCellRun>) -> Result<Self, DecodeError> {
        let bytes = crate::wire::encode_picture(&buffer, &runs)?;
        Ok(Self {
            id: switchy_digest::sha256_hex(&bytes),
            bytes: bytes.into(),
            buffer,
            runs,
        })
    }

    /// A picture decoded from `bytes` (already validated).
    pub(crate) fn decoded(bytes: &[u8], buffer: Buffer, runs: Vec<PictureCellRun>) -> Self {
        Self {
            id: switchy_digest::sha256_hex(bytes),
            bytes: bytes.into(),
            buffer,
            runs,
        }
    }

    /// Lowercase SHA-256 of its encoding: equal ids are equal pictures.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Its encoding, which the id digests.
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Its local bounds.
    #[must_use]
    pub fn bounds(&self) -> Rect {
        self.buffer.area()
    }

    /// Its cells over [`Self::bounds`].
    #[must_use]
    pub const fn buffer(&self) -> &Buffer {
        &self.buffer
    }

    /// The runs of cells that draw, sorted by row then column.
    #[must_use]
    pub fn runs(&self) -> &[PictureCellRun] {
        &self.runs
    }

    /// How the local cell `point` draws, `None` where it is transparent.
    #[must_use]
    pub fn paint_at(&self, point: Point) -> Option<PictureCellPaint> {
        let index = self
            .runs
            .partition_point(|run| (run.y, run.x + run.width) <= (point.y, point.x));
        self.runs
            .get(index)
            .filter(|run| run.y == point.y && run.x <= point.x)
            .map(|run| run.paint)
    }

    /// Check runs against the bounds: sorted, nonempty, inside, not overlapping.
    pub(crate) fn validate_runs(bounds: Rect, runs: &[PictureCellRun]) -> Result<(), DecodeError> {
        if runs.len() > MAX_PICTURE_CELLS {
            return Err(DecodeError::Limit("picture runs"));
        }
        let mut previous: Option<(u16, u16)> = None;
        for run in runs {
            let end = run.x.checked_add(run.width);
            if run.width == 0
                || run.y < bounds.y
                || run.y >= bounds.bottom()
                || run.x < bounds.x
                || end.is_none_or(|end| end > bounds.right())
                || previous.is_some_and(|(y, x)| (run.y, run.x) < (y, x))
            {
                return Err(DecodeError::Invalid("picture runs"));
            }
            previous = end.map(|end| (run.y, end));
        }
        Ok(())
    }
}

/// How a browser shows a native draw: the frame staged it for a native draw or for the pixel
/// fallback ([`PicturePath`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DrawPath {
    Native,
    Pixels,
}

/// One projected picture a browser draws itself over the fallback cells.
#[derive(Debug, Clone)]
pub struct BrowserNativeDraw {
    picture: Arc<BrowserPicture>,
    matrix: [f64; 9],
    class: ProjectionClass,
    path: DrawPath,
    visible: Rect,
    hidden: Vec<Rect>,
    /// Shown edge cells where the cell under the picture is drawn under it (row runs).
    underlays: Vec<Rect>,
    /// The cells under the picture at `underlays` (blank elsewhere), over `visible`.
    under: Option<Arc<Buffer>>,
}

impl PartialEq for BrowserNativeDraw {
    fn eq(&self, other: &Self) -> bool {
        self.picture.id == other.picture.id
            && self.matrix.map(f64::to_bits) == other.matrix.map(f64::to_bits)
            && self.path == other.path
            && self.visible == other.visible
            && self.hidden == other.hidden
            && self.underlays == other.underlays
            && self.under == other.under
    }
}

// Matrices compare bitwise and hold no NaN (every constructor validates them).
impl Eq for BrowserNativeDraw {}

impl BrowserNativeDraw {
    /// The browser form of a staged native draw.
    ///
    /// # Errors
    /// A picture over the budget, or a draw the core never stages (a cells path).
    pub fn from_native(draw: &NativePicture) -> Result<Self, DecodeError> {
        let path = match draw.path() {
            PicturePath::Native => DrawPath::Native,
            PicturePath::Pixels => DrawPath::Pixels,
            PicturePath::Cells => return Err(DecodeError::Invalid("cells-path native draw")),
        };
        let mut browser = Self::new(
            Arc::new(BrowserPicture::from_picture(draw.picture())?),
            draw.mapping().terminal_projection().matrix(),
            path,
            draw.visible(),
            draw.hidden().to_vec(),
        )?;
        if !draw.underlays().is_empty() {
            let mut under = Buffer::empty(draw.visible());
            for run in draw.underlays() {
                for x in run.x..run.right() {
                    let point = Point::new(x, run.y);
                    if let Some(cell) = draw.under_cell(point) {
                        under.set_cell(point, cell.symbol.as_str(), cell.style);
                    }
                }
            }
            browser.underlays = draw.underlays().to_vec();
            browser.under = Some(Arc::new(under));
        }
        Ok(browser)
    }

    /// A draw of `picture` through `matrix` (local cells to frame cells), validated.
    pub(crate) fn new(
        picture: Arc<BrowserPicture>,
        matrix: [f64; 9],
        path: DrawPath,
        visible: Rect,
        hidden: Vec<Rect>,
    ) -> Result<Self, DecodeError> {
        let class = Projection::from_matrix(matrix)
            .map_err(|_| DecodeError::Invalid("native draw projection"))?
            .class();
        if class == ProjectionClass::IntegerTranslate {
            return Err(DecodeError::Invalid("native draw projection"));
        }
        if visible.x.checked_add(visible.width).is_none()
            || visible.y.checked_add(visible.height).is_none()
        {
            return Err(DecodeError::Invalid("native draw visible cells"));
        }
        if hidden.len() > MAX_HIDDEN_RUNS {
            return Err(DecodeError::Limit("hidden runs"));
        }
        let mut previous: Option<(u16, u16)> = None;
        for run in &hidden {
            if run.height != 1
                || run.width == 0
                || run.intersection(visible) != *run
                || previous.is_some_and(|(y, x)| (run.y, run.x) < (y, x))
            {
                return Err(DecodeError::Invalid("hidden runs"));
            }
            previous = Some((run.y, run.right()));
        }
        Ok(Self {
            picture,
            matrix,
            class,
            path,
            visible,
            hidden,
            underlays: Vec::new(),
            under: None,
        })
    }

    /// Shown cells along the draw's edges where the cell under the picture (in
    /// [`Self::under`]) is drawn under it, in place of the Canvas's fallback cell, so the
    /// picture's edge shows what lies under it (`NativePicture::underlays`). Row runs sorted
    /// by row and column; empty for a draw decoded from the version-6 wire, which carries
    /// none (version 7 carries them).
    #[must_use]
    pub fn underlays(&self) -> &[Rect] {
        &self.underlays
    }

    /// The cells under the picture at [`Self::underlays`] (blank elsewhere), over
    /// [`Self::visible`].
    #[must_use]
    pub fn under(&self) -> Option<&Buffer> {
        self.under.as_deref()
    }

    /// Give a decoded draw its underlays: `runs` (shown row runs inside [`Self::visible`],
    /// sorted) and `under`, the cells over `visible` (blank off the runs).
    pub(crate) fn set_underlays(
        &mut self,
        runs: Vec<Rect>,
        under: Buffer,
    ) -> Result<(), DecodeError> {
        if runs.is_empty() {
            return Ok(());
        }
        if runs.len() > MAX_HIDDEN_RUNS {
            return Err(DecodeError::Limit("underlay runs"));
        }
        if under.area() != self.visible {
            return Err(DecodeError::Invalid("underlay cells"));
        }
        let mut previous: Option<(u16, u16)> = None;
        for run in &runs {
            if run.height != 1
                || run.width == 0
                || run.intersection(self.visible) != *run
                || previous.is_some_and(|(y, x)| (run.y, run.x) < (y, x))
                || self
                    .hidden
                    .iter()
                    .any(|hidden| !hidden.intersection(*run).is_empty())
            {
                return Err(DecodeError::Invalid("underlay runs"));
            }
            previous = Some((run.y, run.right()));
        }
        self.underlays = runs;
        self.under = Some(Arc::new(under));
        Ok(())
    }

    pub(crate) fn drop_underlays(&mut self) {
        self.underlays.clear();
        self.under = None;
    }

    /// The picture drawn.
    #[must_use]
    pub fn picture(&self) -> &Arc<BrowserPicture> {
        &self.picture
    }

    /// The row-major homography from the picture's local cells to frame cells.
    #[must_use]
    pub const fn matrix(&self) -> [f64; 9] {
        self.matrix
    }

    /// The class of [`Self::matrix`].
    #[must_use]
    pub const fn class(&self) -> ProjectionClass {
        self.class
    }

    /// Whether the frame staged it for a native draw or the pixel fallback.
    #[must_use]
    pub const fn path(&self) -> DrawPath {
        self.path
    }

    /// The frame cells it may cover.
    #[must_use]
    pub const fn visible(&self) -> Rect {
        self.visible
    }

    /// Cells of [`Self::visible`] where it must not show, as row runs sorted by row and column.
    #[must_use]
    pub fn hidden(&self) -> &[Rect] {
        &self.hidden
    }

    /// Whether a presenter declaring `capabilities` draws it itself; otherwise its fallback
    /// cells show.
    #[must_use]
    pub const fn drawable(&self, capabilities: PictureCapabilities) -> bool {
        capabilities.native.covers(self.class)
            || (matches!(self.path, DrawPath::Pixels) && capabilities.pixel_fallback)
    }

    /// Whether it shows at frame cell `cell`.
    #[must_use]
    pub fn shows(&self, cell: Point) -> bool {
        if !self.visible.contains(cell) {
            return false;
        }
        let index = self
            .hidden
            .partition_point(|run| (run.y, run.right()) <= (cell.y, cell.x));
        self.hidden.get(index).is_none_or(|run| !run.contains(cell))
    }

    /// The frame cells it shows at ([`Self::visible`] minus [`Self::hidden`]) as rectangles:
    /// row runs, with runs repeated on consecutive rows merged.
    #[must_use]
    pub fn shown_rects(&self) -> Vec<Rect> {
        let mut rects: Vec<Rect> = Vec::new();
        // Indexes into `rects` of the runs the previous row ended with.
        let mut open: Vec<usize> = Vec::new();
        let mut hidden = self.hidden.iter().peekable();
        for y in self.visible.y..self.visible.bottom() {
            let mut next_open = Vec::new();
            let mut x = self.visible.x;
            let mut row_runs = Vec::new();
            while let Some(run) = hidden.next_if(|run| run.y == y) {
                if run.x > x {
                    row_runs.push((x, run.x - x));
                }
                x = run.right();
            }
            if x < self.visible.right() {
                row_runs.push((x, self.visible.right() - x));
            }
            for (x, width) in row_runs {
                if let Some(&index) = open
                    .iter()
                    .find(|&&index| rects[index].x == x && rects[index].width == width)
                {
                    rects[index].height += 1;
                    next_open.push(index);
                } else {
                    next_open.push(rects.len());
                    rects.push(Rect::new(x, y, width, 1));
                }
            }
            open = next_open;
        }
        rects
    }

    /// The homography from the picture's texture pixels (its bounds at `cell_width` by
    /// `cell_height` pixels per cell, top left at 0, 0) to output pixels whose 0, 0 is the
    /// top left of frame cell `origin`.
    #[must_use]
    pub fn pixel_homography(&self, origin: Point, cell_width: f64, cell_height: f64) -> [f64; 9] {
        let bounds = self.picture.bounds();
        let from_texture = [
            1.0 / cell_width,
            0.0,
            f64::from(bounds.x),
            0.0,
            1.0 / cell_height,
            f64::from(bounds.y),
            0.0,
            0.0,
            1.0,
        ];
        let to_pixels = [
            cell_width,
            0.0,
            -f64::from(origin.x) * cell_width,
            0.0,
            cell_height,
            -f64::from(origin.y) * cell_height,
            0.0,
            0.0,
            1.0,
        ];
        multiply(&to_pixels, &multiply(&self.matrix, &from_texture))
    }

    /// The CSS `matrix3d` (its sixteen values, column-major) placing the picture's texture
    /// (with `transform-origin: 0 0`) over output pixels whose 0, 0 is the top left of frame
    /// cell `origin`. `None` when a corner of the picture lies on or behind the projective
    /// horizon, which a CSS transform cannot show: the fallback cells show instead.
    #[must_use]
    pub fn css_matrix3d(
        &self,
        origin: Point,
        cell_width: f64,
        cell_height: f64,
    ) -> Option<[f64; 16]> {
        let m = self.pixel_homography(origin, cell_width, cell_height);
        let bounds = self.picture.bounds();
        let (width, height) = (
            f64::from(bounds.width) * cell_width,
            f64::from(bounds.height) * cell_height,
        );
        for [u, v] in [[0.0, 0.0], [width, 0.0], [0.0, height], [width, height]] {
            let w = m[6].mul_add(u, m[7].mul_add(v, m[8]));
            if !(w.is_finite() && w > 0.0) {
                return None;
            }
        }
        let m = m.map(|value| value / m[8]);
        let css = [
            m[0], m[3], 0.0, m[6], m[1], m[4], 0.0, m[7], 0.0, 0.0, 1.0, 0.0, m[2], m[5], 0.0, m[8],
        ];
        css.iter().all(|value| value.is_finite()).then_some(css)
    }

    /// SVG path data of the cells it shows, in output pixels whose 0, 0 is the top left of frame
    /// cell `origin`, for a `clip-path: path(...)`. `None` when it shows nowhere.
    #[must_use]
    pub fn clip_path_data(
        &self,
        origin: Point,
        cell_width: f64,
        cell_height: f64,
    ) -> Option<String> {
        let rects = self.shown_rects();
        if rects.is_empty() {
            return None;
        }
        let mut data = String::new();
        for rect in rects {
            let left = (f64::from(rect.x) - f64::from(origin.x)) * cell_width;
            let top = (f64::from(rect.y) - f64::from(origin.y)) * cell_height;
            let right = (f64::from(rect.right()) - f64::from(origin.x)) * cell_width;
            let bottom = (f64::from(rect.bottom()) - f64::from(origin.y)) * cell_height;
            data.push_str(&format!("M{left} {top}H{right}V{bottom}H{left}Z"));
        }
        Some(data)
    }
}

fn multiply(a: &[f64; 9], b: &[f64; 9]) -> [f64; 9] {
    let mut out = [0.0; 9];
    for row in 0..3 {
        for column in 0..3 {
            out[row * 3 + column] = a[row * 3].mul_add(
                b[column],
                a[row * 3 + 1].mul_add(b[3 + column], a[row * 3 + 2] * b[6 + column]),
            );
        }
    }
    out
}

/// A frame's native draws and how its images stack with them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NativeLayer {
    pub(crate) draws: Vec<BrowserNativeDraw>,
    /// Per image placement (in the image scene's order), how many draws lie below it. Empty
    /// when there are no draws.
    pub(crate) image_layers: Vec<u16>,
}

impl NativeLayer {
    /// The native draws of `prepared`, in paint order. A draw over the budget is left to its
    /// fallback cells, which already show what a cell presenter shows.
    pub(crate) fn from_prepared(prepared: &PreparedPresentation) -> Self {
        let mut draws = Vec::new();
        let mut boundaries = Vec::new();
        let mut cells = 0_usize;
        let mut pictures: Vec<Arc<BrowserPicture>> = Vec::new();
        for native in prepared.native_pictures() {
            if draws.len() == MAX_NATIVE_DRAWS {
                break;
            }
            let Ok(mut draw) = BrowserNativeDraw::from_native(native) else {
                continue;
            };
            // One allocation per distinct picture, so equal recordings share it.
            if let Some(shared) = pictures
                .iter()
                .find(|picture| picture.id == draw.picture.id)
            {
                draw.picture = Arc::clone(shared);
            } else {
                let bounds = draw.picture.bounds();
                let size = usize::from(bounds.width) * usize::from(bounds.height);
                if cells + size > MAX_FRAME_PICTURE_CELLS {
                    continue;
                }
                cells += size;
                pictures.push(Arc::clone(&draw.picture));
            }
            draws.push(draw);
            boundaries.push(native.image_boundary());
        }
        if draws.is_empty() {
            return Self::default();
        }
        let contributions = prepared.images();
        let image_layers = prepared
            .image_scene()
            .placements()
            .map(|placement| {
                let key = prepared
                    .image_source(&placement.key)
                    .unwrap_or(&placement.key);
                let index = contributions.iter().rposition(|contribution| {
                    matches!(contribution, ImageContribution::Present(image) if &image.key == key)
                });
                index.map_or(0, |index| {
                    let below = boundaries
                        .iter()
                        .filter(|boundary| **boundary <= index)
                        .count();
                    u16::try_from(below).unwrap_or(u16::MAX)
                })
            })
            .collect();
        Self {
            draws,
            image_layers,
        }
    }

    pub(crate) fn validate(&self, area: Rect, placements: usize) -> Result<(), DecodeError> {
        if self.draws.len() > MAX_NATIVE_DRAWS {
            return Err(DecodeError::Limit("native draws"));
        }
        if self.draws.is_empty() {
            return if self.image_layers.is_empty() {
                Ok(())
            } else {
                Err(DecodeError::Invalid("image layers without native draws"))
            };
        }
        if self.image_layers.len() != placements
            || self
                .image_layers
                .iter()
                .any(|below| usize::from(*below) > self.draws.len())
        {
            return Err(DecodeError::Invalid("image layers"));
        }
        let mut hidden = 0_usize;
        let mut cells = 0_usize;
        let mut seen: Vec<&str> = Vec::new();
        for draw in &self.draws {
            if draw.visible.intersection(area) != draw.visible {
                return Err(DecodeError::Invalid("native draw visible cells"));
            }
            hidden += draw.hidden.len();
            if !seen.contains(&draw.picture.id()) {
                seen.push(draw.picture.id());
                let bounds = draw.picture.bounds();
                cells += usize::from(bounds.width) * usize::from(bounds.height);
            }
        }
        if hidden > MAX_HIDDEN_RUNS {
            return Err(DecodeError::Limit("hidden runs"));
        }
        if cells > MAX_FRAME_PICTURE_CELLS {
            return Err(DecodeError::Limit("picture cells"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tui::{
        damage::Damage,
        paint::{LocalRect, PaintCx},
        picture::PictureRecording,
        presentation::PresentationState,
        projection::Quad,
        style::{Color, Style},
        text::Line,
    };

    const AREA: Rect = Rect::new(0, 0, 32, 12);
    const CARD: Rect = Rect::new(0, 0, 10, 4);

    fn card() -> Picture {
        PictureRecording::new(CARD)
            .record(|cx| {
                cx.fill(
                    LocalRect::new(0, 0, 10, 3),
                    " ",
                    Style::new().bg(Color::Blue),
                );
                cx.write_line(LocalRect::new(1, 1, 8, 1), &Line::from("native"));
                cx.fill(
                    LocalRect::new(0, 3, 6, 1),
                    "=",
                    Style::new().fg(Color::Yellow),
                );
            })
            .expect("the card records")
    }

    fn perspective() -> Projection {
        Projection::quad_to_quad(
            Quad::from_cell_rect(CARD),
            Quad {
                corners: [[4.0, 1.0], [26.0, 2.0], [28.0, 10.0], [2.0, 9.0]],
            },
        )
        .expect("a perspective")
    }

    fn prepared(
        capabilities: PictureCapabilities,
        projection: Projection,
        cover: bool,
    ) -> PreparedPresentation {
        let mut state = PresentationState::new(AREA);
        state.set_picture_capabilities(capabilities);
        state
            .prepare(Damage::Full, move |cx: &mut PaintCx<'_, '_>| {
                cx.fill(LocalRect::terminal(AREA), ".", Style::new().fg(Color::Red));
                cx.draw_picture_projected(&card(), &projection)
                    .expect("a projected draw");
                if cover {
                    cx.write_line(LocalRect::new(10, 5, 5, 1), &Line::from("label"));
                }
            })
            .expect("prepared")
    }

    const PROJECTIVE: PictureCapabilities =
        PictureCapabilities::native(NativeProjections::Projective);

    /// A browser frame made from a window's frame holds a GPU layer's fallback only.
    #[test]
    fn a_gpu_layer_becomes_its_fallback() {
        use bmux_tui::gpu_layer::{GpuContextToken, GpuLayer};
        use bmux_tui::image::{ImagePayload, ImagePixelFormat};
        let context = GpuContextToken::new(1);
        let frame = |capabilities| {
            let mut state = PresentationState::new(AREA);
            state.set_picture_capabilities(capabilities);
            let prepared = state
                .prepare(Damage::Full, |cx: &mut PaintCx<'_, '_>| {
                    cx.write_line(LocalRect::new(0, 0, 5, 1), &Line::from("cells"));
                    cx.push_gpu_layer(GpuLayer {
                        context,
                        key: "view".into(),
                        source: Arc::new(()),
                        destination: CARD,
                        clip: CARD,
                        z: 0,
                        generation: 1,
                        fallback: Some(ImagePayload::Pixels {
                            bytes: vec![1, 2, 3, 255].into(),
                            width: 1,
                            height: 1,
                            format: ImagePixelFormat::Rgba8,
                        }),
                    });
                })
                .expect("prepared");
            let frame = crate::BrowserFrame::from_prepared(1, &prepared).expect("a frame");
            (
                prepared.gpu_layers().len(),
                crate::wire::encode_picture_binary_with_resources(&frame).expect("encodes"),
            )
        };
        let (window, in_window) = frame(PROJECTIVE.with_shared_gpu(Some(context)));
        let (browser, in_browser) = frame(PROJECTIVE);
        assert_eq!((window, browser), (1, 0));
        assert_eq!(in_window, in_browser);
        let requirements = crate::wire::resource_requirements(&in_window).expect("reads");
        assert_eq!(requirements.len(), 1, "the fallback's pixels");
    }

    #[test]
    fn tokens_round_trip_every_capability_set() {
        for native in [
            NativeProjections::None,
            NativeProjections::Affine,
            NativeProjections::Projective,
        ] {
            for pixels in [false, true] {
                let capabilities = PictureCapabilities::native(native).with_pixel_fallback(pixels);
                assert_eq!(
                    parse_capabilities_token(capabilities_token(capabilities)),
                    Some(capabilities)
                );
            }
        }
        for invalid in [
            "",
            "pixels",
            "projective-",
            "Projective",
            "affine-pixels-pixels",
        ] {
            assert_eq!(parse_capabilities_token(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn pictures_keep_cells_and_coverage_runs_and_are_identified_by_content() {
        let picture = BrowserPicture::from_picture(&card()).unwrap();
        assert_eq!(picture.bounds(), CARD);
        assert_eq!(
            picture.paint_at(Point::new(0, 0)),
            Some(PictureCellPaint::Opaque)
        );
        assert_eq!(picture.paint_at(Point::new(9, 3)), None, "never written");
        assert_eq!(
            picture
                .buffer()
                .get(Point::new(1, 1))
                .unwrap()
                .symbol
                .as_str(),
            "n"
        );
        BrowserPicture::validate_runs(CARD, picture.runs()).unwrap();
        // A second recording of the same paint has the same identity.
        assert_eq!(
            BrowserPicture::from_picture(&card()).unwrap().id(),
            picture.id()
        );
        assert_eq!(picture.id().len(), 64);
    }

    #[test]
    fn draws_follow_the_core_staging_and_cells_only_frames_have_none() {
        let cells = prepared(PictureCapabilities::CELLS_ONLY, perspective(), true);
        assert!(NativeLayer::from_prepared(&cells).draws.is_empty());
        let native = prepared(PROJECTIVE, perspective(), true);
        let layer = NativeLayer::from_prepared(&native);
        assert_eq!(layer.draws.len(), 1);
        let draw = &layer.draws[0];
        let core = &native.native_pictures()[0];
        assert_eq!(draw.visible(), core.visible());
        assert_eq!(draw.hidden(), core.hidden());
        assert_eq!(draw.class(), ProjectionClass::Projective);
        for y in AREA.y..AREA.bottom() {
            for x in AREA.x..AREA.right() {
                let cell = Point::new(x, y);
                assert_eq!(draw.shows(cell), core.shows(cell), "{cell:?}");
            }
        }
        // The cells are the cell presenter's: native draws ride beside them.
        assert_eq!(cells.buffer(), native.buffer());
        assert!(layer.validate(AREA, 0).is_ok());
    }

    #[test]
    fn shown_rects_cover_exactly_the_cells_the_draw_shows() {
        let native = prepared(PROJECTIVE, perspective(), true);
        let draw = &NativeLayer::from_prepared(&native).draws[0];
        assert!(!draw.hidden().is_empty(), "the label hides cells");
        let rects = draw.shown_rects();
        for y in AREA.y..AREA.bottom() {
            for x in AREA.x..AREA.right() {
                let cell = Point::new(x, y);
                let covered = rects.iter().filter(|rect| rect.contains(cell)).count();
                assert_eq!(covered, usize::from(draw.shows(cell)), "{cell:?}");
            }
        }
        let data = draw.clip_path_data(Point::new(0, 0), 8.0, 16.0).unwrap();
        assert_eq!(data.matches('M').count(), rects.len());
        let first = rects[0];
        assert!(data.starts_with(&format!(
            "M{} {}H{}",
            f64::from(first.x) * 8.0,
            f64::from(first.y) * 16.0,
            f64::from(first.right()) * 8.0
        )));
    }

    #[test]
    fn css_matrix_maps_texture_corners_through_the_projection() {
        let (cell_width, cell_height) = (8.0, 16.0);
        for projection in [
            perspective(),
            Projection::scale(1.5).unwrap().offset_by(4, 2),
            Projection::rotate(0.2).unwrap().offset_by(8, 1),
        ] {
            let native = prepared(PROJECTIVE, projection, false);
            let draw = &NativeLayer::from_prepared(&native).draws[0];
            let origin = Point::new(2, 1);
            let css = draw
                .css_matrix3d(origin, cell_width, cell_height)
                .expect("drawable");
            for [lx, ly] in [
                [0.0, 0.0],
                [10.0, 0.0],
                [0.0, 4.0],
                [10.0, 4.0],
                [3.5, 1.25],
            ] {
                // CSS applies the column-major matrix to (u, v, 0, 1).
                let (u, v) = (lx * cell_width, ly * cell_height);
                let x = css[0].mul_add(u, css[4].mul_add(v, css[12]));
                let y = css[1].mul_add(u, css[5].mul_add(v, css[13]));
                let w = css[3].mul_add(u, css[7].mul_add(v, css[15]));
                let [fx, fy] = projection.project([lx, ly]).expect("in front");
                let expected = [
                    (fx - f64::from(origin.x)) * cell_width,
                    (fy - f64::from(origin.y)) * cell_height,
                ];
                assert!((x / w - expected[0]).abs() < 1e-6, "{x} {w} {expected:?}");
                assert!((y / w - expected[1]).abs() < 1e-6, "{y} {w} {expected:?}");
            }
            assert_eq!(&css[8..12], &[0.0, 0.0, 1.0, 0.0]);
        }
    }

    #[test]
    fn a_picture_behind_the_horizon_is_left_to_its_fallback() {
        let draw = BrowserNativeDraw::new(
            Arc::new(BrowserPicture::from_picture(&card()).unwrap()),
            // w = 1 - 0.2x: zero at x = 5, inside the picture's ten columns.
            [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, -0.2, 0.0, 1.0],
            DrawPath::Native,
            Rect::new(0, 0, 4, 4),
            Vec::new(),
        )
        .unwrap();
        assert!(draw.css_matrix3d(Point::new(0, 0), 8.0, 16.0).is_none());
        assert!(draw.drawable(PROJECTIVE));
        assert!(!draw.drawable(PictureCapabilities::native(NativeProjections::Affine)));
    }

    #[test]
    fn invalid_draws_are_rejected() {
        let picture = Arc::new(BrowserPicture::from_picture(&card()).unwrap());
        let draw = |matrix, hidden| {
            BrowserNativeDraw::new(
                Arc::clone(&picture),
                matrix,
                DrawPath::Native,
                Rect::new(0, 0, 4, 4),
                hidden,
            )
        };
        let scale = [2.0, 0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 1.0];
        assert!(draw(scale, vec![Rect::new(0, 0, 2, 1)]).is_ok());
        let translate = [1.0, 0.0, 3.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        assert!(draw(translate, Vec::new()).is_err(), "integer translation");
        let nan = [f64::NAN, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        assert!(draw(nan, Vec::new()).is_err());
        for hidden in [
            vec![Rect::new(0, 0, 2, 2)],
            vec![Rect::new(3, 0, 2, 1)],
            vec![Rect::new(2, 1, 1, 1), Rect::new(0, 0, 1, 1)],
            vec![Rect::new(0, 0, 0, 1)],
        ] {
            assert!(draw(scale, hidden.clone()).is_err(), "{hidden:?}");
        }
    }
}
