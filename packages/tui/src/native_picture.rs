//! Presenter picture capabilities: projected pictures drawn by the presenter itself.
//!
//! A picture drawn through a projection other than an integer translation
//! ([`crate::paint::PaintCx::draw_picture_resampled`], `draw_picture_projected`,
//! `paint_projected`) is always resampled into cells ([`crate::resample`]). A presenter that can
//! draw pictures at pixel resolution (a GPU window, a browser) declares it with
//! [`PictureCapabilities`], explicitly; the frame authority is told with
//! [`crate::presentation::PresentationState::set_picture_capabilities`]. Each projected draw
//! the capabilities cover then also stages a [`NativePicture`] beside the cells, listed by
//! [`crate::presentation::PreparedPresentation::native_pictures`].
//!
//! The cells always hold the resampled *fallback*, with every metadata channel, so routing,
//! focus, selection and semantics are the same whoever presents, and a presenter that ignores
//! native draws shows exactly what a terminal shows. A native presenter draws the cells, then
//! each native picture in order through its projection, clipped to [`NativePicture::visible`]
//! minus [`NativePicture::hidden`] (cells the fallback did not replace outright, cells painted
//! over after the draw, and occluded cells), above the images before
//! [`NativePicture::image_boundary`] and below the later ones.
//!
//! Along a draw's edges the projected picture covers cells only in part. There the presenter
//! clips the picture at pixel precision (it draws nothing outside the picture) and shows what
//! lies under the picture beside it: the frame's cell where the fallback left it alone, and
//! the cell the fallback replaced ([`NativePicture::underlays`], [`NativePicture::under_cell`])
//! where it did, so no cell-aligned staircase of fallback shows along the edge.
//!
//! [`PicturePath::Pixels`] asks a presenter to rasterize the picture to pixels itself
//! ([`PictureRasterizer`], then [`warp_picture`]) for a projection it cannot draw natively.
//! [`ReferencePresenter`] is the deterministic reference presenter the tests present through.
//! The design is the plan's F7 (`docs/development/plane-foundation-plan.md`).

#[cfg(test)]
mod tests;

use crate::buffer::Buffer;
use crate::capabilities::DisplayCapabilities;
use crate::geometry::{Point, Rect};
use crate::gpu_layer::GpuContextToken;
use crate::picture::{Picture, PictureCellCoverage};
use crate::presentation::PreparedPresentation;
use crate::projection::ProjectionClass;
use crate::resample::PictureMapping;
use crate::style::{Color, Style};

/// The projections a presenter draws pictures through itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NativeProjections {
    /// None: every projected picture is resampled into cells.
    #[default]
    None,
    /// Every class but projective: uniform scales (sub-cell offsets included), rotations,
    /// skews, flips and non-uniform scales.
    Affine,
    /// Every class, perspective included.
    Projective,
}

impl NativeProjections {
    /// Whether a projection of `class` is drawn natively. An integer translation never is: the
    /// exact cell replay already shows it exactly.
    #[must_use]
    pub const fn covers(self, class: ProjectionClass) -> bool {
        match class {
            ProjectionClass::IntegerTranslate => false,
            ProjectionClass::UniformScale | ProjectionClass::Affine => {
                matches!(self, Self::Affine | Self::Projective)
            }
            ProjectionClass::Projective => matches!(self, Self::Projective),
        }
    }
}

/// How one projected picture reaches the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PicturePath {
    /// Resampled into cells only.
    Cells,
    /// Drawn by the presenter through the projection (a textured quad, a CSS transform), over
    /// the fallback cells.
    Native,
    /// Rasterized to pixels by the presenter ([`PictureRasterizer`], [`warp_picture`]) and shown
    /// over the fallback cells.
    Pixels,
}

/// What a presenter can draw besides cells. Declared by the presenter and handed to the frame
/// authority explicitly; never detected. [`Self::CELLS_ONLY`] is the default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct PictureCapabilities {
    /// The projections the presenter draws pictures through itself.
    pub native: NativeProjections,
    /// For a projection beyond [`Self::native`], the presenter rasterizes the picture to pixels
    /// itself and shows them.
    pub pixel_fallback: bool,
    /// The GPU context whose textures the presenter samples itself ([`crate::gpu_layer`]). Only
    /// a presenter in this process has one: it never crosses a process or a wire.
    pub shared_gpu: Option<GpuContextToken>,
    /// What the display shows, for whatever paints differently for it. Undeclared, nothing may
    /// be assumed of it, and what is painted is the same everywhere.
    pub display: Option<DisplayCapabilities>,
}

impl PictureCapabilities {
    /// Cells only: every projected picture is resampled, as for a terminal.
    pub const CELLS_ONLY: Self = Self {
        native: NativeProjections::None,
        pixel_fallback: false,
        shared_gpu: None,
        display: None,
    };

    /// A presenter drawing `native` projections itself, without a pixel fallback.
    #[must_use]
    pub const fn native(native: NativeProjections) -> Self {
        Self {
            native,
            pixel_fallback: false,
            shared_gpu: None,
            display: None,
        }
    }

    /// These capabilities with the pixel fallback on or off.
    #[must_use]
    pub const fn with_pixel_fallback(mut self, pixel_fallback: bool) -> Self {
        self.pixel_fallback = pixel_fallback;
        self
    }

    /// These capabilities with `shared_gpu` as the context whose textures it samples.
    #[must_use]
    pub const fn with_shared_gpu(mut self, shared_gpu: Option<GpuContextToken>) -> Self {
        self.shared_gpu = shared_gpu;
        self
    }

    /// These capabilities with what the display shows.
    #[must_use]
    pub const fn with_display(mut self, display: Option<DisplayCapabilities>) -> Self {
        self.display = display;
        self
    }

    /// Whether the presenter draws nothing but cells itself, whatever its display shows.
    #[must_use]
    pub const fn draws_cells_only(self) -> bool {
        !self.draws_pictures() && self.shared_gpu.is_none()
    }

    /// Whether any projected picture is drawn other than through cells.
    #[must_use]
    pub const fn draws_pictures(self) -> bool {
        !matches!(self.native, NativeProjections::None) || self.pixel_fallback
    }

    /// The path a picture drawn through a projection of `class` takes.
    #[must_use]
    pub const fn path(self, class: ProjectionClass) -> PicturePath {
        if matches!(class, ProjectionClass::IntegerTranslate) {
            PicturePath::Cells
        } else if self.native.covers(class) {
            PicturePath::Native
        } else if self.pixel_fallback {
            PicturePath::Pixels
        } else {
            PicturePath::Cells
        }
    }

    /// What both `self` and `other` allow: a presenter's declaration combined with an
    /// application's policy.
    #[must_use]
    pub fn intersect(self, other: Self) -> Self {
        Self {
            native: self.native.min(other.native),
            pixel_fallback: self.pixel_fallback && other.pixel_fallback,
            shared_gpu: self
                .shared_gpu
                .filter(|_| self.shared_gpu == other.shared_gpu),
            // Of two displays nothing may be assumed.
            display: self.display.filter(|_| self.display == other.display),
        }
    }
}

/// One projected picture a presenter draws itself, over the fallback cells the resampler wrote.
#[derive(Debug, Clone, PartialEq)]
pub struct NativePicture {
    picture: Picture,
    mapping: PictureMapping,
    path: PicturePath,
    image_boundary: usize,
    /// Row runs (height 1) of `mapping.visible()`, sorted by row then column.
    hidden: Vec<Rect>,
    /// Row runs (height 1) of shown cells where the presenter draws `under`'s cell under the
    /// picture instead of the frame's, sorted by row then column.
    underlays: Vec<Rect>,
    /// The cells under the draw before its fallback replaced them (frame coordinates), when
    /// `underlays` is not empty.
    under: Option<std::sync::Arc<Buffer>>,
}

// Projections compare their maps; they hold no NaN (every constructor validates), so equality is
// an equivalence and `PreparedPresentation` keeps its `Eq`.
impl Eq for NativePicture {}

impl NativePicture {
    /// The recording drawn, in its local coordinates ([`Picture::buffer`] and
    /// [`Picture::coverage_at`] give its cells).
    #[must_use]
    pub const fn picture(&self) -> &Picture {
        &self.picture
    }

    /// The draw's mapping: [`PictureMapping::terminal_projection`] from the picture's local cells
    /// to frame cells, and the frame cells it may cover ([`PictureMapping::visible`]).
    #[must_use]
    pub const fn mapping(&self) -> &PictureMapping {
        &self.mapping
    }

    /// The frame cells the draw may cover: its projected bounds inside the clip.
    #[must_use]
    pub const fn visible(&self) -> Rect {
        self.mapping.visible()
    }

    /// Whether the presenter draws it natively or through pixels.
    #[must_use]
    pub const fn path(&self) -> PicturePath {
        self.path
    }

    /// How many of the frame's image contributions came before it: those are below it, later
    /// ones above.
    #[must_use]
    pub const fn image_boundary(&self) -> usize {
        self.image_boundary
    }

    /// Cells of [`Self::visible`] where the draw must not show, as row runs sorted by row and
    /// column: cells its fallback did not replace outright (where the picture is transparent,
    /// drawn over or restyled, the cells under it show), cells that no longer hold that
    /// fallback when the frame was prepared (painted over later), and cells a later occlusion
    /// covers.
    #[must_use]
    pub fn hidden(&self) -> &[Rect] {
        &self.hidden
    }

    /// Whether the draw shows at frame cell `cell`.
    #[must_use]
    pub fn shows(&self, cell: Point) -> bool {
        self.visible().contains(cell) && !in_runs(&self.hidden, cell)
    }

    /// Shown cells along the draw's edges, which the projected picture covers only in part,
    /// where the fallback replaced the cell under the picture: row runs sorted by row and
    /// column. The presenter draws [`Self::under_cell`] there (in place of the frame's cell,
    /// which holds the fallback) and the picture over it, clipped at pixel precision to the
    /// picture, so the cell's part outside the picture shows what lies under the draw.
    ///
    /// Shown edge cells the fallback left alone are not listed: the frame's cell is already
    /// what lies under the picture, so the picture is drawn over it, clipped the same way.
    #[must_use]
    pub fn underlays(&self) -> &[Rect] {
        &self.underlays
    }

    /// The cell under the picture at `cell`, one of [`Self::underlays`]: what the frame held
    /// there before the draw's fallback replaced it. `None` elsewhere.
    #[must_use]
    pub fn under_cell(&self, cell: Point) -> Option<crate::buffer::CellRef<'_>> {
        if !in_runs(&self.underlays, cell) {
            return None;
        }
        self.under.as_deref()?.get(cell)
    }

    /// Whether `other` draws the same thing: the same picture content, mapping, path, image
    /// boundary, hidden cells and underlays. A presenter redraws a draw's cells only when this
    /// is false.
    #[must_use]
    pub fn same_draw(&self, other: &Self) -> bool {
        self.mapping == other.mapping
            && self.path == other.path
            && self.image_boundary == other.image_boundary
            && self.hidden == other.hidden
            && self.underlays == other.underlays
            && self.underlays.iter().all(|run| {
                (run.x..run.right()).all(|x| {
                    let point = Point::new(x, run.y);
                    self.under_cell(point) == other.under_cell(point)
                })
            })
            && self.same_picture(other)
    }

    /// Whether `other` draws a picture with the same content (the same recording, or one
    /// recording the same paint), so a texture of one serves the other.
    #[must_use]
    pub fn same_picture(&self, other: &Self) -> bool {
        self.picture.same_paint(&other.picture)
    }
}

/// A native draw staged on a frame: the draw, the fallback cells it left (frame cells), which of
/// them it replaced outright, and how many occlusions came before it. Its hidden cells are
/// resolved when the frame is prepared.
#[derive(Debug, Clone)]
pub(crate) struct StagedNative {
    pub(crate) picture: Picture,
    pub(crate) mapping: PictureMapping,
    pub(crate) path: PicturePath,
    pub(crate) image_boundary: usize,
    pub(crate) fallback: Buffer,
    /// Per cell of `fallback` (row-major), what the resampler did to it: [`UNTOUCHED`],
    /// [`TOUCHED`] or [`OWNED`] (replaced outright).
    pub(crate) owned: Vec<u8>,
    /// The frame's cells over `fallback`'s area before the draw wrote its fallback, when they
    /// were captured (a frame for a presenter that draws pictures always captures them).
    pub(crate) under: Option<Buffer>,
    pub(crate) occlusions_before: usize,
}

/// A fallback cell the resampler left alone.
pub(crate) const UNTOUCHED: u8 = 0;
/// A fallback cell the resampler drew over or restyled.
pub(crate) const TOUCHED: u8 = 1;
/// A fallback cell the resampler replaced outright: the draw owns it.
pub(crate) const OWNED: u8 = 2;

/// Whether `cell` lies in one of `runs` (row runs sorted by row and column).
fn in_runs(runs: &[Rect], cell: Point) -> bool {
    let index = runs.partition_point(|run| (run.y, run.right()) <= (cell.y, cell.x));
    runs.get(index).is_some_and(|run| run.contains(cell))
}

/// How much of a frame cell a draw's projected picture covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cover {
    /// None of it (or too little to tell from its corners and centre).
    None,
    /// Part of it: the cell lies on the picture's edge.
    Partial,
    /// All of it.
    Full,
}

/// Which cells of `mapping.visible()` the picture's opaque cells cover, row-major.
///
/// Each cell's corners and centre map back into the picture; a point counts where it lands in
/// the picture's bounds on a cell the picture replaces outright (its corners take the cell
/// below and to the right of them, the last row and column their own). A cell all of whose
/// points count lies inside (the preimage of a cell under a projection in front of its horizon
/// is a convex quadrilateral); a cell some of whose points count, or holding a projected corner
/// of the bounds, is on an edge. Points behind a projective horizon do not count.
fn coverage(picture: &Picture, mapping: &PictureMapping) -> Vec<Cover> {
    const SLACK: f64 = 1.0e-9;
    let visible = mapping.visible();
    let bounds = mapping.bounds();
    let (left, top) = (f64::from(bounds.x), f64::from(bounds.y));
    let (right, bottom) = (f64::from(bounds.right()), f64::from(bounds.bottom()));
    let opaque = |point: Option<[f64; 2]>| {
        let Some([x, y]) = point else {
            return false;
        };
        if !(x >= left - SLACK && x <= right + SLACK && y >= top - SLACK && y <= bottom + SLACK) {
            return false;
        }
        // In the bounds, so the cell is a valid `u16` coordinate inside them.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let cell = Point::new(
            (x.floor().clamp(left, right - 1.0)) as u16,
            (y.floor().clamp(top, bottom - 1.0)) as u16,
        );
        picture.coverage_at(cell) == PictureCellCoverage::Opaque
    };
    let (width, height) = (usize::from(visible.width), usize::from(visible.height));
    let mut corners = Vec::with_capacity((width + 1) * (height + 1));
    for y in visible.y..=visible.bottom() {
        for x in visible.x..=visible.right() {
            corners.push(opaque(mapping.local_point([f64::from(x), f64::from(y)])));
        }
    }
    let projected: Vec<[f64; 2]> = [[left, top], [right, top], [right, bottom], [left, bottom]]
        .into_iter()
        .filter_map(|corner| mapping.terminal_projection().project(corner))
        .collect();
    let mut cover = Vec::with_capacity(width * height);
    for (row, y) in (visible.y..visible.bottom()).enumerate() {
        for (column, x) in (visible.x..visible.right()).enumerate() {
            let at = |dx: usize, dy: usize| corners[(row + dy) * (width + 1) + column + dx];
            let (x, y) = (f64::from(x), f64::from(y));
            let points = [
                at(0, 0),
                at(1, 0),
                at(0, 1),
                at(1, 1),
                opaque(mapping.local_point([x + 0.5, y + 0.5])),
            ];
            let count = points.into_iter().filter(|inside| *inside).count();
            cover.push(if count == points.len() {
                Cover::Full
            } else if count > 0
                || projected
                    .iter()
                    .any(|p| p[0] > x && p[0] < x + 1.0 && p[1] > y && p[1] < y + 1.0)
            {
                Cover::Partial
            } else {
                Cover::None
            });
        }
    }
    cover
}

impl StagedNative {
    /// The draw as it shows over `buffer` (the frame's final cells), with `occlusions` the
    /// frame's occlusions in order and `images_before` image contributions added before the
    /// frame's own.
    pub(crate) fn resolve(
        &self,
        buffer: &Buffer,
        occlusions: &[(usize, Rect)],
        images_before: usize,
    ) -> NativePicture {
        let visible = self.mapping.visible();
        let later: Vec<Rect> = occlusions
            .get(self.occlusions_before..)
            .unwrap_or_default()
            .iter()
            .map(|(_, area)| area.intersection(visible))
            .filter(|area| !area.is_empty())
            .collect();
        let fallback_area = self.fallback.area();
        let under = self
            .under
            .as_ref()
            .filter(|under| under.area() == fallback_area);
        let cover = if under.is_some() {
            coverage(&self.picture, &self.mapping)
        } else {
            Vec::new()
        };
        let mut hidden = Vec::new();
        let mut underlays = Vec::new();
        for y in visible.y..visible.bottom() {
            let mut start = None;
            let mut under_start = None;
            for x in visible.x..visible.right() {
                let point = Point::new(x, y);
                let state = if fallback_area.contains(point) {
                    self.owned
                        .get(
                            usize::from(y - fallback_area.y) * usize::from(fallback_area.width)
                                + usize::from(x - fallback_area.x),
                        )
                        .copied()
                        .unwrap_or(TOUCHED)
                } else {
                    TOUCHED
                };
                let owned = state == OWNED;
                let edge = cover
                    .get(
                        usize::from(y - visible.y) * usize::from(visible.width)
                            + usize::from(x - visible.x),
                    )
                    .is_some_and(|cover| *cover == Cover::Partial);
                let occluded = later.iter().any(|area| area.contains(point));
                let kept = fallback_area.contains(point)
                    && self.fallback.same_cell_at(buffer, point)
                    && !occluded;
                let narrow = |cells: &Buffer| {
                    cells
                        .get(point)
                        .is_some_and(|cell| cell.width() == 1 && !cell.is_wide_continuation())
                };
                let (hide, underlay) = match under {
                    // An edge cell the fallback left alone, still holding the cell that was
                    // under the draw: the picture is drawn over it.
                    Some(under) if edge && state == UNTOUCHED => {
                        (occluded || !under.same_cell_at(buffer, point), false)
                    }
                    _ if !kept => (true, false),
                    // An edge cell the fallback replaced: the cell it replaced shows beside the
                    // picture (when both are narrow, so no wide glyph is split).
                    Some(under) if owned && edge => {
                        (false, narrow(under) && narrow(&self.fallback))
                    }
                    _ => (!owned, false),
                };
                match (hide, start) {
                    (true, None) => start = Some(x),
                    (false, Some(from)) => {
                        hidden.push(Rect::new(from, y, x - from, 1));
                        start = None;
                    }
                    _ => {}
                }
                match (underlay, under_start) {
                    (true, None) => under_start = Some(x),
                    (false, Some(from)) => {
                        underlays.push(Rect::new(from, y, x - from, 1));
                        under_start = None;
                    }
                    _ => {}
                }
            }
            if let Some(from) = start {
                hidden.push(Rect::new(from, y, visible.right() - from, 1));
            }
            if let Some(from) = under_start {
                underlays.push(Rect::new(from, y, visible.right() - from, 1));
            }
        }
        let under = (!underlays.is_empty())
            .then(|| under.map(|under| std::sync::Arc::new(under.clone())))
            .flatten();
        NativePicture {
            picture: self.picture.clone(),
            mapping: self.mapping,
            path: self.path,
            image_boundary: self.image_boundary.saturating_add(images_before),
            hidden,
            underlays,
            under,
        }
    }
}

/// Pixels per cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PixelMetrics {
    /// Pixels across one cell.
    pub cell_width: u16,
    /// Pixels down one cell.
    pub cell_height: u16,
}

impl PixelMetrics {
    /// `cell_width` by `cell_height` pixels per cell (each at least one).
    #[must_use]
    pub const fn new(cell_width: u16, cell_height: u16) -> Self {
        Self {
            cell_width: if cell_width == 0 { 1 } else { cell_width },
            cell_height: if cell_height == 0 { 1 } else { cell_height },
        }
    }
}

/// An RGBA image, eight bits per channel, rows top to bottom; alpha 0 is transparent.
#[derive(Clone, PartialEq, Eq)]
pub struct PixelImage {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl std::fmt::Debug for PixelImage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PixelImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl PixelImage {
    /// A transparent image of `width` by `height` pixels.
    #[must_use]
    pub fn transparent(width: u32, height: u32) -> Self {
        let len = usize::try_from(u64::from(width) * u64::from(height) * 4).unwrap_or(0);
        Self {
            width,
            height,
            rgba: vec![0; len],
        }
    }

    /// Width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// The pixels, RGBA, row by row.
    #[must_use]
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    fn index(&self, x: u32, y: u32) -> Option<usize> {
        (x < self.width && y < self.height)
            .then(|| {
                usize::try_from((u64::from(y) * u64::from(self.width) + u64::from(x)) * 4).ok()
            })
            .flatten()
    }

    /// The pixel at `(x, y)`, transparent outside the image.
    #[must_use]
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        self.index(x, y)
            .and_then(|index| self.rgba.get(index..index + 4))
            .map_or([0; 4], |pixel| [pixel[0], pixel[1], pixel[2], pixel[3]])
    }

    /// Set the pixel at `(x, y)`; nothing outside the image.
    pub fn set_pixel(&mut self, x: u32, y: u32, rgba: [u8; 4]) {
        if let Some(index) = self.index(x, y) {
            self.rgba[index..index + 4].copy_from_slice(&rgba);
        }
    }

    /// Fill the rectangle at `(x, y)` of `width` by `height` pixels, clipped to the image.
    pub fn fill(&mut self, x: u32, y: u32, width: u32, height: u32, rgba: [u8; 4]) {
        for row in y..y.saturating_add(height).min(self.height) {
            for column in x..x.saturating_add(width).min(self.width) {
                self.set_pixel(column, row, rgba);
            }
        }
    }

    /// Draw `source` with its top left at `(x, y)`: opaque source pixels replace, transparent
    /// ones leave the pixel under them (the reference draws no partial alpha).
    pub fn draw_over(&mut self, source: &Self, x: u32, y: u32) {
        for row in 0..source.height {
            for column in 0..source.width {
                let pixel = source.pixel(column, row);
                if pixel[3] != 0 {
                    self.set_pixel(x.saturating_add(column), y.saturating_add(row), pixel);
                }
            }
        }
    }
}

/// Renders a picture's cells, at its natural size, into pixels.
///
/// The first step of the pixel fallback ([`PicturePath::Pixels`]), and the texture a native
/// presenter draws through the projection. Real presenters render glyphs with their own font
/// pipeline.
pub trait PictureRasterizer {
    /// The picture's cells as an image of `bounds.width × cell_width` by
    /// `bounds.height × cell_height` pixels, transparent where the picture is transparent
    /// ([`PictureCellCoverage::Transparent`]) and where it only restyles or blends what is under
    /// it (the fallback cells under the draw show there).
    fn rasterize(&mut self, picture: &Picture, metrics: PixelMetrics) -> PixelImage;
}

/// A deterministic [`PictureRasterizer`] for tests and reference output.
///
/// Each cell is its background, with foreground ink as a centred block for any visible glyph.
/// Colours are [`Color::approximate_rgb`]; the terminal's default colours are the fields below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReferenceRasterizer {
    /// The colour of [`Color::Default`] as a foreground.
    pub default_foreground: [u8; 3],
    /// The colour of [`Color::Default`] as a background.
    pub default_background: [u8; 3],
}

impl Default for ReferenceRasterizer {
    fn default() -> Self {
        Self {
            default_foreground: [0xd0, 0xd0, 0xd0],
            default_background: [0x10, 0x10, 0x10],
        }
    }
}

impl ReferenceRasterizer {
    fn rgb(color: Option<Color>, default: [u8; 3]) -> [u8; 4] {
        color
            .and_then(Color::approximate_rgb)
            .map_or([default[0], default[1], default[2], 0xff], |rgb| {
                [rgb.r, rgb.g, rgb.b, 0xff]
            })
    }

    /// Paint one cell (`width` columns) at pixel `(x, y)`: its background when `background`, and
    /// ink for a visible glyph.
    #[allow(clippy::too_many_arguments)] // One cell's geometry, content and policy.
    fn paint_cell(
        self,
        image: &mut PixelImage,
        metrics: PixelMetrics,
        x: u32,
        y: u32,
        width: u8,
        symbol: &str,
        style: Style,
        background: bool,
    ) {
        let (cell_width, cell_height) = (
            u32::from(metrics.cell_width) * u32::from(width.max(1)),
            u32::from(metrics.cell_height),
        );
        let reversed = style.modifiers.contains(crate::style::Modifier::REVERSED);
        let (fg, bg) = if reversed {
            (style.bg, style.fg)
        } else {
            (style.fg, style.bg)
        };
        if background || bg.is_some() {
            let color = if reversed {
                Self::rgb(bg, self.default_foreground)
            } else {
                Self::rgb(bg, self.default_background)
            };
            image.fill(x, y, cell_width, cell_height, color);
        }
        if !symbol.trim().is_empty() {
            let color = if reversed {
                Self::rgb(fg, self.default_background)
            } else {
                Self::rgb(fg, self.default_foreground)
            };
            image.fill(
                x + cell_width / 4,
                y + cell_height / 4,
                (cell_width / 2).max(1),
                (cell_height / 2).max(1),
                color,
            );
        }
    }

    /// Paint `buffer`'s cells (every cell opaque) into `image`, with its area's top left at
    /// pixel `(0, 0)`.
    fn paint_buffer(self, image: &mut PixelImage, buffer: &Buffer, metrics: PixelMetrics) {
        let area = buffer.area();
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                let Some(cell) = buffer.get(Point::new(x, y)) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                self.paint_cell(
                    image,
                    metrics,
                    u32::from(x - area.x) * u32::from(metrics.cell_width),
                    u32::from(y - area.y) * u32::from(metrics.cell_height),
                    cell.width(),
                    cell.symbol.as_str(),
                    cell.style,
                    true,
                );
            }
        }
    }
}

impl PictureRasterizer for ReferenceRasterizer {
    fn rasterize(&mut self, picture: &Picture, metrics: PixelMetrics) -> PixelImage {
        let bounds = picture.bounds();
        let mut image = PixelImage::transparent(
            u32::from(bounds.width) * u32::from(metrics.cell_width),
            u32::from(bounds.height) * u32::from(metrics.cell_height),
        );
        let buffer = picture.buffer();
        for y in bounds.y..bounds.bottom() {
            for x in bounds.x..bounds.right() {
                let point = Point::new(x, y);
                let background = match picture.coverage_at(point) {
                    PictureCellCoverage::Opaque => true,
                    PictureCellCoverage::DrawnOver => false,
                    PictureCellCoverage::Transparent
                    | PictureCellCoverage::Restyled
                    | PictureCellCoverage::Dependent => continue,
                };
                let Some(cell) = buffer.get(point) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                self.paint_cell(
                    &mut image,
                    metrics,
                    u32::from(x - bounds.x) * u32::from(metrics.cell_width),
                    u32::from(y - bounds.y) * u32::from(metrics.cell_height),
                    cell.width(),
                    cell.symbol.as_str(),
                    cell.style,
                    background,
                );
            }
        }
        image
    }
}

/// The texture of `draw`'s picture drawn through the draw's projection.
///
/// `texture` is [`PictureRasterizer::rasterize`] at `metrics`. The result covers
/// [`NativePicture::visible`] in frame pixels (its top left at the visible rectangle's top left
/// cell). Each pixel centre maps back through
/// [`PictureMapping::local_point`] and takes the nearest texel; pixels behind a projective
/// horizon, outside the picture, or in cells where the draw does not show
/// ([`NativePicture::shows`]) are transparent.
#[must_use]
pub fn warp_picture(
    texture: &PixelImage,
    draw: &NativePicture,
    metrics: PixelMetrics,
) -> PixelImage {
    let visible = draw.visible();
    let (cell_width, cell_height) = (
        f64::from(metrics.cell_width),
        f64::from(metrics.cell_height),
    );
    let width = u32::from(visible.width) * u32::from(metrics.cell_width);
    let height = u32::from(visible.height) * u32::from(metrics.cell_height);
    let mut image = PixelImage::transparent(width, height);
    let bounds = draw.picture().bounds();
    let mut locals = vec![None; width as usize];
    for py in 0..height {
        let row = visible.y + u16::try_from(py / u32::from(metrics.cell_height)).unwrap_or(0);
        let fy = f64::from(visible.y).mul_add(cell_height, f64::from(py) + 0.5) / cell_height;
        #[allow(clippy::cast_precision_loss)] // Pixel coordinates are far inside 2^52.
        let fx = |px: usize| f64::from(visible.x).mul_add(cell_width, px as f64 + 0.5) / cell_width;
        draw.mapping().local_row(fx, fy, &mut locals);
        for (px, local) in (0..width).zip(&locals) {
            let column = visible.x + u16::try_from(px / u32::from(metrics.cell_width)).unwrap_or(0);
            if !draw.shows(Point::new(column, row)) {
                continue;
            }
            let Some([lx, ly]) = *local else {
                continue;
            };
            let tx = ((lx - f64::from(bounds.x)) * cell_width).floor();
            let ty = ((ly - f64::from(bounds.y)) * cell_height).floor();
            if !(tx >= 0.0 && ty >= 0.0) {
                continue;
            }
            // Bounded by the checks above and the texture's size below.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let (tx, ty) = (
                tx.min(f64::from(u32::MAX)) as u32,
                ty.min(f64::from(u32::MAX)) as u32,
            );
            let texel = texture.pixel(tx, ty);
            if texel[3] != 0 {
                image.set_pixel(px, py, texel);
            }
        }
    }
    image
}

/// Which source shows at a frame cell's centre in a [`ReferenceFrame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provenance {
    /// The cell grid.
    Cell,
    /// A native draw.
    Native,
    /// A draw rasterized through the pixel fallback.
    Pixels,
}

/// One frame presented by the [`ReferencePresenter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceFrame {
    area: Rect,
    image: PixelImage,
    provenance: Vec<Provenance>,
}

impl ReferenceFrame {
    /// The frame's pixels.
    #[must_use]
    pub const fn image(&self) -> &PixelImage {
        &self.image
    }

    /// The frame area, in cells.
    #[must_use]
    pub const fn area(&self) -> Rect {
        self.area
    }

    /// What shows at the centre of frame cell `cell`.
    #[must_use]
    pub fn provenance(&self, cell: Point) -> Option<Provenance> {
        if !self.area.contains(cell) {
            return None;
        }
        let index = usize::from(cell.y - self.area.y) * usize::from(self.area.width)
            + usize::from(cell.x - self.area.x);
        self.provenance.get(index).copied()
    }
}

/// The reference native presenter: presents a [`PreparedPresentation`] to pixels.
///
/// It declares its capabilities like any presenter. The cell grid is drawn by the [`ReferenceRasterizer`] rules; each native draw the
/// capabilities cover is drawn over its [`NativePicture::underlays`] through [`warp_picture`] (for [`PicturePath::Native`], standing in
/// for a GPU quad or a CSS transform; for [`PicturePath::Pixels`], the pixel fallback itself).
/// Images are not drawn. Deterministic, for tests.
#[derive(Debug, Clone)]
pub struct ReferencePresenter<R = ReferenceRasterizer> {
    metrics: PixelMetrics,
    capabilities: PictureCapabilities,
    cells: ReferenceRasterizer,
    rasterizer: R,
}

impl ReferencePresenter {
    /// A presenter of `metrics` pixels per cell declaring `capabilities`.
    #[must_use]
    pub fn new(metrics: PixelMetrics, capabilities: PictureCapabilities) -> Self {
        Self::with_rasterizer(metrics, capabilities, ReferenceRasterizer::default())
    }
}

impl<R: PictureRasterizer> ReferencePresenter<R> {
    /// A presenter rasterizing pictures with `rasterizer`.
    #[must_use]
    pub fn with_rasterizer(
        metrics: PixelMetrics,
        capabilities: PictureCapabilities,
        rasterizer: R,
    ) -> Self {
        Self {
            metrics,
            capabilities,
            cells: ReferenceRasterizer::default(),
            rasterizer,
        }
    }

    /// The capabilities this presenter declares: what
    /// [`crate::presentation::PresentationState::set_picture_capabilities`] should be given.
    #[must_use]
    pub const fn picture_capabilities(&self) -> PictureCapabilities {
        self.capabilities
    }

    /// Present `prepared`: its cells, then every native draw this presenter's capabilities
    /// cover, in order. A draw it did not declare (staged under other capabilities) is left to
    /// its fallback cells.
    pub fn present(&mut self, prepared: &PreparedPresentation) -> ReferenceFrame {
        let buffer = prepared.buffer();
        let area = buffer.area();
        let metrics = self.metrics;
        let mut image = PixelImage::transparent(
            u32::from(area.width) * u32::from(metrics.cell_width),
            u32::from(area.height) * u32::from(metrics.cell_height),
        );
        self.cells.paint_buffer(&mut image, buffer, metrics);
        let mut provenance =
            vec![Provenance::Cell; usize::from(area.width) * usize::from(area.height)];
        for draw in prepared.native_pictures() {
            let class = draw.mapping().terminal_projection().class();
            let declared = match draw.path() {
                PicturePath::Native => self.capabilities.native.covers(class),
                PicturePath::Pixels => self.capabilities.pixel_fallback,
                PicturePath::Cells => false,
            };
            if !declared {
                continue;
            }
            for run in draw.underlays() {
                for x in run.x..run.right() {
                    let point = Point::new(x, run.y);
                    if let Some(cell) = draw.under_cell(point) {
                        self.cells.paint_cell(
                            &mut image,
                            metrics,
                            u32::from(x - area.x) * u32::from(metrics.cell_width),
                            u32::from(run.y - area.y) * u32::from(metrics.cell_height),
                            1,
                            cell.symbol.as_str(),
                            cell.style,
                            true,
                        );
                    }
                }
            }
            let texture = self.rasterizer.rasterize(draw.picture(), metrics);
            let warped = warp_picture(&texture, draw, metrics);
            let visible = draw.visible();
            let (x, y) = (
                u32::from(visible.x - area.x) * u32::from(metrics.cell_width),
                u32::from(visible.y - area.y) * u32::from(metrics.cell_height),
            );
            image.draw_over(&warped, x, y);
            let source = if draw.path() == PicturePath::Pixels {
                Provenance::Pixels
            } else {
                Provenance::Native
            };
            for row in 0..visible.height {
                for column in 0..visible.width {
                    let centre = warped.pixel(
                        u32::from(column) * u32::from(metrics.cell_width)
                            + u32::from(metrics.cell_width) / 2,
                        u32::from(row) * u32::from(metrics.cell_height)
                            + u32::from(metrics.cell_height) / 2,
                    );
                    if centre[3] != 0 {
                        let index = usize::from(visible.y + row - area.y) * usize::from(area.width)
                            + usize::from(visible.x + column - area.x);
                        provenance[index] = source;
                    }
                }
            }
        }
        ReferenceFrame {
            area,
            image,
            provenance,
        }
    }
}
