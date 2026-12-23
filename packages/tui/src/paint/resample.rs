//! Drawing pictures through projections other than integer translations: the cell resampler.
//! See [`crate::resample`] for the model.

use std::collections::BTreeMap;
use std::mem::discriminant;

use super::{LocalRect, PaintCx, SizedCell, translate_and_clip};
use crate::buffer::{Buffer, Cell as CompactCell, Tables};
use crate::geometry::{Point, Rect};
use crate::link::LinkKey;
use crate::native_picture::{
    OWNED, PictureCapabilities, PicturePath, StagedNative, TOUCHED, UNTOUCHED,
};
use crate::picture::{
    Coverage, Effect, NativeOp, Op, Picture, PictureError, PictureReplayError, ReplayPath,
};
use crate::projection::{Projection, ProjectionClass};
use crate::resample::{
    Class, ColorSummary, DENSITY, Family, GlyphSummary, PictureMapping, ProjectedDraw,
    ResampleOptions, SubcellGlyphs, axis_aligned, best_block_glyph, compose_box, dot_bit,
    dot_glyph, dots, floor, projected_area,
};
use crate::style::{Color, Style};
use crate::subcell::braille_glyph;

/// Slack for comparisons of footprint sizes, so exact scales are not misread by rounding.
const EPSILON: f64 = 1.0e-9;

impl PaintCx<'_, '_> {
    /// This context's local coordinates to terminal cells: a translation by its origin, in
    /// whole cells. A context keeps that origin as integers (the projection's integer
    /// translation class, unboxed), so painting never evaluates it in floating point.
    #[must_use]
    pub fn projection(&self) -> Projection {
        Projection::offset(i64::from(self.origin_x), self.origin_y)
    }

    /// Paint `paint` (in its local coordinates, clipped to the local rectangle `bounds`) through
    /// `projection`, which maps them to this context's, and return the mapping it landed with
    /// (for routing input to it, as [`crate::component::EventCx::with_projection`] does).
    ///
    /// An integer translation paints directly, as a child at that offset clipped to `bounds`
    /// ([`Self::with_child`]): nothing is recorded. Any other projection records the paint into
    /// a picture ([`Self::record_picture`]) and resamples it
    /// ([`Self::draw_picture_resampled`] with the default options). Both are exactly what
    /// drawing a picture of the paint through `projection` produces.
    ///
    /// # Errors
    /// Returns a [`PictureError`] when a projection other than an integer translation needs a
    /// recording that does not fit the default budget; nothing is painted then.
    pub fn paint_projected(
        &mut self,
        projection: &Projection,
        bounds: Rect,
        paint: impl FnOnce(&mut PaintCx<'_, '_>),
    ) -> Result<PictureMapping, PictureError> {
        let mapping = PictureMapping::new(
            bounds,
            *projection,
            [i64::from(self.origin_x), self.origin_y],
            self.clip,
        );
        if let Some([dx, dy]) = projection.translation() {
            // A translation beyond this context's coordinates places nothing it can show.
            if let Ok(dx) = i32::try_from(dx) {
                let local = LocalRect::new(
                    i32::from(bounds.x),
                    i64::from(bounds.y),
                    bounds.width,
                    bounds.height,
                );
                self.with_child(dx, dy, local, paint);
            }
            return Ok(mapping);
        }
        let picture = self.record_picture(bounds, paint)?;
        if !mapping.visible().is_empty() {
            self.resample(&picture, projection, &mapping, ResampleOptions::DEFAULT);
        }
        Ok(mapping)
    }

    /// What the presenter of this frame draws besides cells (see [`crate::native_picture`]): a
    /// projected draw it covers is also staged for the presenter, over its resampled cells.
    #[must_use]
    pub const fn picture_capabilities(&self) -> PictureCapabilities {
        self.frame.picture_capabilities()
    }

    /// Resample `picture` through `projection` (to this context) with `mapping`, whose visible
    /// cells are not empty, and stage it for the presenter when the frame's capabilities cover
    /// the projection, with the fallback cells the resampler replaced outright.
    fn resample(
        &mut self,
        picture: &Picture,
        projection: &Projection,
        mapping: &PictureMapping,
        options: ResampleOptions,
    ) {
        let native =
            self.frame.picture_capabilities().path(projection.class()) != PicturePath::Cells;
        let visible = mapping.visible();
        let at = i32::try_from(i64::from(visible.x) - i64::from(self.origin_x))
            .ok()
            .map(|x| {
                LocalRect::new(
                    x,
                    i64::from(visible.y) - self.origin_y,
                    visible.width,
                    visible.height,
                )
            });
        if native && let Some(at) = at {
            self.native_under(at);
        }
        let owned = {
            let mut target = Target::new(self, mapping.visible());
            if native {
                target.track_owned();
            }
            Resampler::new(picture, mapping, options).draw(&mut target);
            target.owned
        };
        let (Some(owned), Some(at)) = (owned, at) else {
            return;
        };
        let fallback = Buffer::region_of(
            self.frame.buffer(),
            visible,
            Rect::new(0, 0, visible.width, visible.height),
        );
        self.native_picture(NativeOp {
            picture: picture.clone(),
            projection: *projection,
            at,
            fallback: std::sync::Arc::new(fallback),
            owned: owned.into(),
        });
    }

    /// Stage a native draw of `picture` through `projection` (from its local cells to this
    /// context's) over the cells this context already holds, which hold the draw's fallback:
    /// cells painted from a producer that resampled the picture elsewhere (another process).
    /// The draw owns the cells of `shown` (local row runs) inside its visible cells, so it shows
    /// there unless something painted over them later changes them, or a later occlusion
    /// covers them, exactly as a draw staged by [`Self::draw_picture_resampled`]. Cells are
    /// not touched.
    ///
    /// Under a frame whose capabilities draw `projection` through cells (a terminal's) this
    /// does nothing, at the cost of one capability test. It is recorded like every native
    /// draw, so a replay stages it under the replaying frame's capabilities.
    pub fn stage_picture_over_cells(
        &mut self,
        picture: &Picture,
        projection: &Projection,
        shown: &[LocalRect],
    ) {
        if !recording!(self)
            && self.frame.picture_capabilities().path(projection.class()) == PicturePath::Cells
        {
            return;
        }
        let mapping = self.picture_mapping(picture, projection);
        let visible = mapping.visible();
        if visible.is_empty() {
            return;
        }
        let Ok(x) = i32::try_from(i64::from(visible.x) - i64::from(self.origin_x)) else {
            return;
        };
        let y = i64::from(visible.y) - self.origin_y;
        let width = usize::from(visible.width);
        // Another process painted these cells: those the draw shows hold its fallback
        // (`OWNED`), the rest stay hidden. Nothing was captured under them here, so the
        // draw's edge cells show the fallback rather than an underlay.
        let mut owned = vec![UNTOUCHED; width * usize::from(visible.height)];
        for run in shown {
            let placed = translate_and_clip(self.origin_x, self.origin_y, *run, visible);
            for row in placed.y..placed.bottom() {
                let start =
                    usize::from(row - visible.y) * width + usize::from(placed.x - visible.x);
                if let Some(cells) = owned.get_mut(start..start + usize::from(placed.width)) {
                    cells.fill(OWNED);
                }
            }
        }
        let fallback = Buffer::region_of(
            self.frame.buffer(),
            visible,
            Rect::new(0, 0, visible.width, visible.height),
        );
        self.native_picture(NativeOp {
            picture: picture.clone(),
            projection: *projection,
            at: LocalRect::new(x, y, visible.width, visible.height),
            fallback: std::sync::Arc::new(fallback),
            owned: owned.into(),
        });
    }

    /// Capture the cells of `at` (local) under a native draw about to be resampled there, for
    /// the draw staged after its cells; recorded as an operation that a replay issues before
    /// those cells, so the replaying frame's cells are captured (see
    /// [`crate::native_picture::NativePicture::underlays`]).
    pub(crate) fn native_under(&mut self, at: LocalRect) {
        if recording!(self) {
            let area = translate_and_clip(self.origin_x, self.origin_y, at, self.frame.area())
                .intersection(self.clip);
            if let Some(recorder) = self.frame.recorder_mut() {
                recorder.native_under(area);
            }
            self.record_op(
                Effect::None,
                None,
                |_| Op::NativeUnder(at),
                |cx| cx.capture_native_under(at),
            );
            return;
        }
        self.capture_native_under(at);
    }

    /// [`Self::native_under`] without recording: capture the cells now, when the frame's
    /// presenter draws pictures at all.
    pub(crate) fn capture_native_under(&mut self, at: LocalRect) {
        if self.frame.picture_capabilities() == PictureCapabilities::CELLS_ONLY {
            return;
        }
        let area = translate_and_clip(self.origin_x, self.origin_y, at, self.frame.area())
            .intersection(self.clip);
        self.frame.capture_native_under(area);
    }

    /// Stage a native draw ([`crate::native_picture::NativePicture`]) of `op` here, when the
    /// frame's capabilities cover its projection; recorded as an operation, so a replay stages
    /// it again under the replaying frame's capabilities.
    pub(crate) fn native_picture(&mut self, op: NativeOp) {
        if recording!(self) {
            let recorded = Op::NativePicture(Box::new(op.clone()));
            self.record_op(Effect::None, None, |_| recorded, |cx| cx.native_picture(op));
            return;
        }
        let path = self
            .frame
            .picture_capabilities()
            .path(op.projection.class());
        if path == PicturePath::Cells {
            return;
        }
        let mapping = self.picture_mapping(&op.picture, &op.projection);
        let visible = mapping.visible();
        if visible.is_empty() {
            return;
        }
        let placed = translate_and_clip(self.origin_x, self.origin_y, op.at, self.frame.area())
            .intersection(visible);
        let (fallback, owned) = if placed.is_empty() {
            (
                Buffer::empty(Rect::new(visible.x, visible.y, 0, 0)),
                Vec::new(),
            )
        } else {
            let left = i64::from(self.origin_x) + i64::from(op.at.x);
            let top = self.origin_y + op.at.y;
            let from = Rect::new(
                u16::try_from(i64::from(placed.x) - left).unwrap_or(0),
                u16::try_from(i64::from(placed.y) - top).unwrap_or(0),
                placed.width,
                placed.height,
            );
            let stride = usize::from(op.at.width);
            let mut owned =
                Vec::with_capacity(usize::from(placed.width) * usize::from(placed.height));
            for row in from.y..from.bottom() {
                let start = usize::from(row) * stride + usize::from(from.x);
                owned.extend_from_slice(
                    op.owned
                        .get(start..start + usize::from(from.width))
                        .unwrap_or_default(),
                );
            }
            (Buffer::region_of(&op.fallback, from, placed), owned)
        };
        let under = if placed.is_empty() {
            None
        } else {
            self.frame.take_native_under(placed)
        };
        let (image_boundary, occlusions_before) = self.frame.layer_counts();
        self.frame.stage_native_picture(StagedNative {
            picture: op.picture,
            mapping,
            path,
            image_boundary,
            fallback,
            owned,
            under,
            occlusions_before,
        });
    }

    /// The mapping [`Self::draw_picture_resampled`] would draw `picture` through `projection`
    /// with, here: the same visible cells and the same sampling, for routing pointer input into
    /// the picture without painting it.
    #[must_use]
    pub fn picture_mapping(&self, picture: &Picture, projection: &Projection) -> PictureMapping {
        PictureMapping::new(
            picture.bounds(),
            *projection,
            [i64::from(self.origin_x), self.origin_y],
            self.clip,
        )
    }

    /// Draw `picture` through `projection` (from its local coordinates to this context's),
    /// clipped by this context's clip, resampling its cells as [`crate::resample`] describes, and
    /// return the mapping it was drawn with. An integer translation draws exactly as
    /// [`Self::draw_picture`].
    ///
    /// # Errors
    /// [`PictureReplayError::OutOfRange`] for an integer translation outside this context's
    /// coordinates.
    pub fn draw_picture_resampled(
        &mut self,
        picture: &Picture,
        projection: &Projection,
        options: ResampleOptions,
    ) -> Result<ProjectedDraw, PictureReplayError> {
        let mapping = self.picture_mapping(picture, projection);
        if projection.class() == ProjectionClass::IntegerTranslate {
            let Some([x, y]) = projection.translation() else {
                return Err(PictureReplayError::OutOfRange);
            };
            let x = i32::try_from(x).map_err(|_| PictureReplayError::OutOfRange)?;
            let path = self.draw_picture(picture, x, y);
            return Ok(ProjectedDraw { path, mapping });
        }
        if mapping.visible().is_empty() {
            return Ok(ProjectedDraw {
                path: ReplayPath::Clipped,
                mapping,
            });
        }
        self.resample(picture, projection, &mapping, options);
        Ok(ProjectedDraw {
            path: ReplayPath::Resampled,
            mapping,
        })
    }
}

/// The context a resampled draw paints into, addressed in terminal cells (the resampler's
/// geometry is the mapping's, in terminal cells) and clipped to the visible cells, with no
/// inherited style (the picture's cells carry theirs).
///
/// Every call is translated into the drawing context's local coordinates before it reaches the
/// [`PaintCx`], so a resampled draw is recorded as any paint is: relative to its context. A
/// picture recorded through the frame at an offset then holds the same operations as one recorded
/// from scratch at the origin, and the picture cache confirms a component drawing resampled
/// content wherever it moves. The resampler only reaches the context through this type, so no
/// call can bypass the translation.
struct Target<'frame, 'buffer> {
    cx: PaintCx<'frame, 'buffer>,
    /// While a native draw is pending, per visible cell (row-major), what the resampler did to
    /// it ([`crate::native_picture::UNTOUCHED`], `TOUCHED` or `OWNED`: replaced outright, the
    /// cells the native draw owns).
    owned: Option<Vec<u8>>,
}

impl<'frame, 'buffer> Target<'frame, 'buffer> {
    /// A context over `parent`'s frame with `parent`'s origin, clipped to `visible` (terminal
    /// cells inside `parent`'s clip). When a visible cell has no local coordinate in `parent`
    /// (left of or above its origin, or beyond `u16` cells from it; only a context whose clip
    /// reaches outside its own area has such cells), the context's origin is the terminal's
    /// instead: the draw is the same, recorded relative to the terminal.
    fn new(parent: &'frame mut PaintCx<'_, 'buffer>, visible: Rect) -> Self {
        let fits = |start: u16, end: u16, origin: i64| {
            i64::from(start) >= origin && i64::from(end) - origin <= i64::from(u16::MAX)
        };
        let local = fits(visible.x, visible.right(), i64::from(parent.origin_x))
            && fits(visible.y, visible.bottom(), parent.origin_y);
        let (origin_x, origin_y) = if local {
            (parent.origin_x, parent.origin_y)
        } else {
            (0, 0)
        };
        Self {
            cx: PaintCx {
                frame: &mut *parent.frame,
                origin_x,
                origin_y,
                clip: visible,
                inherited_style: Style::new(),
            },
            owned: None,
        }
    }

    /// Note which visible cells the resampler replaces outright.
    fn track_owned(&mut self) {
        let clip = self.cx.clip;
        self.owned = Some(vec![
            UNTOUCHED;
            usize::from(clip.width) * usize::from(clip.height)
        ]);
    }

    /// Note that `width` cells from terminal cell `(x, y)` were replaced outright.
    fn own(&mut self, x: u16, y: u16, width: u16) {
        self.mark(x, y, width, OWNED);
    }

    /// Note that `width` cells from terminal cell `(x, y)` were written as `state`, unless
    /// they were replaced outright already.
    fn mark(&mut self, x: u16, y: u16, width: u16, state: u8) {
        let clip = self.cx.clip;
        let Some(owned) = self.owned.as_mut() else {
            return;
        };
        if y < clip.y || y >= clip.bottom() {
            return;
        }
        let row = usize::from(y - clip.y) * usize::from(clip.width);
        let start = x.max(clip.x);
        let end = x.saturating_add(width).min(clip.right());
        for column in start..end {
            let cell = &mut owned[row + usize::from(column - clip.x)];
            *cell = (*cell).max(state);
        }
    }

    /// The visible cells, in terminal cells.
    const fn clip(&self) -> Rect {
        self.cx.clip
    }

    /// The local column of terminal column `x`.
    fn x(&self, x: u16) -> i32 {
        i32::try_from(i64::from(x) - i64::from(self.cx.origin_x)).unwrap_or(i32::MAX)
    }

    /// The local row of terminal row `y`.
    fn y(&self, y: u16) -> i64 {
        i64::from(y) - self.cx.origin_y
    }

    /// The local rectangle of terminal rectangle `rect`, a rectangle of visible cells (every
    /// visible cell has a local coordinate, see [`Self::new`]).
    fn rect(&self, rect: Rect) -> Rect {
        debug_assert!(
            rect.is_empty() || self.cx.clip.intersection(rect) == rect,
            "the resampler registers only visible cells: {rect:?} outside {:?}",
            self.cx.clip
        );
        let x = u16::try_from(self.x(rect.x)).unwrap_or(u16::MAX);
        let y = u16::try_from(self.y(rect.y)).unwrap_or(u16::MAX);
        Rect::new(x, y, rect.width, rect.height)
    }

    /// [`Self::rect`] as a [`LocalRect`].
    fn local(&self, rect: Rect) -> LocalRect {
        LocalRect::terminal(self.rect(rect))
    }

    fn link(&mut self, uri: &str, id: Option<&str>) -> Option<LinkKey> {
        self.cx.link(uri, id)
    }

    fn occlude(&mut self, area: Rect) {
        let area = self.local(area);
        self.cx.occlude(area);
    }

    fn push_hit(&mut self, mut region: crate::hit::HitRegion) {
        region.area = self.rect(region.area);
        self.cx.push_hit(region);
    }

    fn set_focus_scope(&mut self, scope: Option<crate::focus::FocusScopeId>) {
        self.cx.set_focus_scope(scope);
    }

    fn push_semantic(&mut self, mut region: crate::semantic::SemanticRegion) {
        region.area = self.rect(region.area);
        self.cx.push_semantic(region);
    }

    fn push_selection_scope(&mut self, mut scope: crate::selection::SelectionScope) {
        scope.area = self.rect(scope.area);
        scope.initiation_area = self.rect(scope.initiation_area);
        self.cx.push_selection_scope(scope);
    }

    fn push_selection_fragment(&mut self, mut fragment: crate::selection::SelectionFragment) {
        fragment.area = self.rect(fragment.area);
        self.cx.push_selection_fragment(fragment);
    }

    /// Draw the frame's cursor with `style`.
    fn set_cursor_style(&mut self, style: crate::frame::CursorStyle) {
        self.cx.set_cursor_style(style);
    }

    /// A cursor at terminal cell `position`; none outside the visible cells, as the context's clip
    /// would leave none.
    fn set_cursor(&mut self, position: Point, visible: bool) {
        if !self.cx.clip.contains(position) {
            return;
        }
        let local = self.rect(Rect::new(position.x, position.y, 1, 1));
        self.cx.set_cursor(Point::new(local.x, local.y), visible);
    }

    fn declare_images(&mut self) {
        self.cx.declare_images();
    }

    fn push_damage(&mut self, area: Rect) {
        let area = self.local(area);
        self.cx.push_damage(area);
    }

    fn declare_metadata_availability(&mut self, area: Rect, selection: bool, semantics: bool) {
        let area = self.local(area);
        self.cx
            .declare_metadata_availability(area, selection, semantics);
    }

    fn replace_cells<'symbol>(
        &mut self,
        x: u16,
        y: u16,
        cells: impl IntoIterator<Item = SizedCell<'symbol>>,
    ) {
        let (local_x, local_y) = (self.x(x), self.y(y));
        if self.owned.is_none() {
            self.cx.replace_cells(local_x, local_y, cells);
            return;
        }
        let mut width = 0_u16;
        self.cx.replace_cells(
            local_x,
            local_y,
            cells.into_iter().inspect(|cell| {
                width = width.saturating_add(u16::from(cell.width.max(1)));
            }),
        );
        self.own(x, y, width);
    }

    fn restyle(&mut self, x: u16, y: u16, style: Style) {
        let area = LocalRect::new(self.x(x), self.y(y), 1, 1);
        self.cx.restyle(area, style);
        self.mark(x, y, 1, TOUCHED);
    }

    fn set_cell(&mut self, terminal_x: u16, terminal_y: u16, symbol: &str, style: Style) {
        let (x, y) = (self.x(terminal_x), self.y(terminal_y));
        self.cx.set_cell(x, y, symbol, style);
        // A drawn-over glyph may repair a wide grapheme beside it.
        self.mark(terminal_x.saturating_sub(1), terminal_y, 3, TOUCHED);
    }
}

/// A source cell under a sample: its first column, what it draws and how it covers the frame.
#[derive(Clone, Copy)]
struct Source<'picture> {
    x: u16,
    y: u16,
    width: u8,
    symbol: &'picture str,
    style: Style,
    coverage: Coverage,
    class: Class,
    /// The sample's position inside the glyph (`0..1` across all its columns).
    fx: f64,
    fy: f64,
}

/// What a terminal cell gets.
#[derive(Clone, Copy)]
enum Out<'picture> {
    /// Left as it is.
    Skip,
    /// The continuation of the wide glyph to its left.
    Continuation,
    /// Written with `coverage` (opaque, drawn over or restyled).
    Cell {
        glyph: Glyph<'picture>,
        width: u8,
        style: Style,
        coverage: Coverage,
    },
}

#[derive(Clone, Copy)]
enum Glyph<'picture> {
    Source(&'picture str),
    Char(char),
}

/// One terminal cell's corners mapped back to the picture: top left, top right, bottom left,
/// bottom right.
type Corners = [[f64; 2]; 4];

struct Resampler<'picture, 'mapping> {
    picture: &'picture Picture,
    mapping: &'mapping PictureMapping,
    options: ResampleOptions,
    axis_aligned: bool,
    visible: Rect,
    /// The centre samples of the visible cells, row by row.
    samples: Vec<Option<[f64; 2]>>,
    /// The picture's link keys, mapped to the keys this frame gave them.
    links: BTreeMap<LinkKey, Option<LinkKey>>,
    /// On an axis-aligned grid, per visible column and row: whether it is the one that draws the
    /// narrow glyph its samples land in ([`PictureMapping::anchor_column`], `anchor_row`).
    anchor_columns: Vec<bool>,
    anchor_rows: Vec<bool>,
    /// The last source cells looked up, by the local cell a sample landed in (replaced in turn):
    /// neighbouring samples mostly land in the same few.
    recent: std::cell::RefCell<Recent<'picture>>,
    /// A minified cell's tally, kept between cells so its storage is not refilled for each.
    summary: std::cell::RefCell<Summary<'picture>>,
    /// The picture's compact cells and their tables, read without resolving whole cells.
    cells: &'picture [CompactCell],
    tables: &'picture Tables,
    /// The picture's bounds as `[left, top, right, bottom]`.
    edges: [f64; 4],
}

/// Recently looked-up source cells by the local cell a sample landed in, and the slot to replace
/// next.
type Recent<'picture> = ([Option<(Point, SourceCell<'picture>)>; 4], usize);

/// What [`Source`] holds apart from where the sample is inside the glyph.
#[derive(Clone, Copy)]
struct SourceCell<'picture> {
    x: u16,
    width: u8,
    symbol: &'picture str,
    style: Style,
    coverage: Coverage,
    class: Class,
}

/// Every ASCII character as a string, so a one-byte cell's symbol needs no decoding.
static ASCII: [&str; 128] = {
    const ALL: &str = "\0\u{1}\u{2}\u{3}\u{4}\u{5}\u{6}\u{7}\u{8}\t\n\u{b}\u{c}\r\u{e}\u{f}\u{10}\u{11}\u{12}\u{13}\u{14}\u{15}\u{16}\u{17}\u{18}\u{19}\u{1a}\u{1b}\u{1c}\u{1d}\u{1e}\u{1f} !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~\u{7f}";
    let mut table = [""; 128];
    let mut index = 0;
    while index < 128 {
        let (_, rest) = ALL.as_bytes().split_at(index);
        let (byte, _) = rest.split_at(1);
        table[index] = match std::str::from_utf8(byte) {
            Ok(text) => text,
            Err(_) => "",
        };
        index += 1;
    }
    table
};

impl<'picture, 'mapping> Resampler<'picture, 'mapping> {
    fn new(
        picture: &'picture Picture,
        mapping: &'mapping PictureMapping,
        options: ResampleOptions,
    ) -> Self {
        let visible = mapping.visible();
        let width = usize::from(visible.width);
        let mut samples = vec![None; width * usize::from(visible.height)];
        let rows = samples.chunks_exact_mut(width.max(1));
        for (y, row) in (visible.y..visible.bottom()).zip(rows) {
            // The cells' centres, as `PictureMapping::sample` maps them.
            #[allow(clippy::cast_precision_loss)] // Below a cell coordinate's 65,536.
            let x = |column: usize| f64::from(visible.x) + column as f64 + 0.5;
            mapping.local_row(x, f64::from(y) + 0.5, row);
        }
        let axis_aligned = axis_aligned(mapping.terminal_projection());
        let (mut anchor_columns, mut anchor_rows) = (Vec::new(), Vec::new());
        if axis_aligned {
            anchor_columns = (visible.x..visible.right())
                .zip(&samples)
                .map(|(x, sample)| {
                    sample
                        .and_then(|sample| floor(sample[0]))
                        .is_some_and(|column| {
                            mapping.anchor_column(column, 1) == Some(i64::from(x))
                        })
                })
                .collect();
            anchor_rows = (visible.y..visible.bottom())
                .zip(samples.iter().step_by(width.max(1)))
                .map(|(y, sample)| {
                    sample
                        .and_then(|sample| floor(sample[1]))
                        .is_some_and(|row| mapping.anchor_row(row) == Some(i64::from(y)))
                })
                .collect();
        }
        Self {
            picture,
            mapping,
            options,
            axis_aligned,
            visible,
            samples,
            links: BTreeMap::new(),
            anchor_columns,
            anchor_rows,
            recent: std::cell::RefCell::new(([None; 4], 0)),
            summary: std::cell::RefCell::new(Summary::default()),
            cells: picture.inner().raster.raw_cells(),
            tables: picture.inner().raster.tables(),
            edges: {
                let bounds = picture.bounds();
                [
                    f64::from(bounds.x),
                    f64::from(bounds.y),
                    f64::from(bounds.right()),
                    f64::from(bounds.bottom()),
                ]
            },
        }
    }

    /// The centre sample of terminal cell `(x, y)`, visible or not (from the visible cells'
    /// samples where it can).
    fn any_sample(&self, x: i64, y: i64) -> Option<[f64; 2]> {
        match (u16::try_from(x), u16::try_from(y)) {
            (Ok(column), Ok(row)) if self.visible.contains(Point::new(column, row)) => {
                self.sample(column, row)
            }
            _ => self.mapping.sample(x, y),
        }
    }

    /// Whether terminal cell `(x, y)` draws the glyph of `width` columns its sample lands in,
    /// whose first column is `leader`.
    fn draws_glyph(&self, x: u16, y: u16, leader: [i64; 2], width: u8) -> bool {
        if self.axis_aligned && width == 1 {
            let column = usize::from(x - self.visible.x);
            let row = usize::from(y - self.visible.y);
            return self.anchor_columns[column] && self.anchor_rows[row];
        }
        self.mapping
            .anchor_cell_with(leader, width, |x, y| self.any_sample(x, y))
            == Some((i64::from(x), i64::from(y)))
    }

    /// The centre sample of visible cell `(x, y)`.
    fn sample(&self, x: u16, y: u16) -> Option<[f64; 2]> {
        if !self.visible.contains(Point::new(x, y)) {
            return None;
        }
        let row = usize::from(y - self.visible.y);
        let column = usize::from(x - self.visible.x);
        self.samples[row * usize::from(self.visible.width) + column]
    }

    /// Paint into `cx`, addressed in terminal cells and clipped to the visible cells (the
    /// projected bounds inside the drawing context's clip, as a child's clip is its rectangle
    /// inside its parent's).
    fn draw(mut self, cx: &mut Target<'_, '_>) {
        let picture = self.picture;
        for (key, link) in picture.links().iter() {
            let given = cx.link(&link.uri, link.id.as_deref());
            self.links.insert(key, given);
        }
        // Occlusions hide the frame's earlier metadata; the picture's own is already culled.
        for (_, area) in picture.occlusions() {
            let rects = if self.axis_aligned {
                self.clipped(self.axis_cells(*area), self.visible)
                    .into_iter()
                    .collect()
            } else {
                self.sampled_runs(*area)
            };
            for rect in rects {
                cx.occlude(rect);
            }
        }
        self.paint_cells(cx);
        self.metadata(cx);
    }

    /// Every channel but cells, in the order a paint would leave them.
    ///
    /// Geometry is computed without the clip and clipped only as it is registered (as any paint's
    /// is), so drawing through a clip registers exactly what a recording of the unclipped draw
    /// replays through it.
    fn metadata(&self, cx: &mut Target<'_, '_>) {
        let picture = self.picture;
        for region in picture.hits().regions() {
            for rect in self.hit_rects(region.area) {
                let mut region = region.clone();
                region.area = rect;
                cx.push_hit(region);
            }
        }
        if let Some(scope) = picture.focus_scope() {
            cx.set_focus_scope(Some(scope.clone()));
        }
        for region in picture.semantics().regions() {
            if let Some(area) = self.clipped(self.bounds_of(region.area), cx.clip()) {
                let mut region = region.clone();
                region.area = area;
                cx.push_semantic(region);
            }
        }
        let selection = picture.selection();
        for scope in selection.scopes() {
            if let Some(area) = self.clipped(self.bounds_of(scope.area), cx.clip()) {
                let mut scope = scope.clone();
                scope.initiation_area = self
                    .clipped(self.bounds_of(scope.initiation_area), cx.clip())
                    .unwrap_or_else(|| Rect::new(area.x, area.y, 0, 0));
                scope.area = area;
                cx.push_selection_scope(scope);
            }
        }
        if self.axis_aligned {
            for fragment in selection.fragments() {
                // A fragment registers only whole, as a paint registers it.
                let Some(cells) = self.axis_cells(fragment.area) else {
                    continue;
                };
                let Some(area) = self.clipped(Some(cells), cx.clip()) else {
                    continue;
                };
                if [
                    i64::from(area.x),
                    i64::from(area.y),
                    i64::from(area.right()),
                    i64::from(area.bottom()),
                ] == cells
                {
                    let mut fragment = fragment.clone();
                    fragment.area = area;
                    cx.push_selection_fragment(fragment);
                }
            }
        }
        if let Some(cursor) = picture.cursor() {
            let local = [i64::from(cursor.position.x), i64::from(cursor.position.y)];
            let shown = self.mapping.anchor_cell(local, 1).or_else(|| {
                let centre = [
                    f64::from(cursor.position.x) + 0.5,
                    f64::from(cursor.position.y) + 0.5,
                ];
                self.mapping
                    .terminal_cell(centre)
                    .map(|cell| (i64::from(cell.x), i64::from(cell.y)))
            });
            if let Some((x, y)) = shown
                && let (Ok(x), Ok(y)) = (u16::try_from(x), u16::try_from(y))
            {
                cx.set_cursor(Point::new(x, y), cursor.visible);
                cx.set_cursor_style(cursor.style);
            }
        }
        if picture.images_declared() {
            cx.declare_images();
        }
        for area in picture.damage() {
            if let Some(area) = projected_area(self.mapping, *area, cx.clip()) {
                cx.push_damage(area);
            }
        }
        for availability in picture.metadata_availability() {
            if let Some(area) = self.clipped(self.bounds_of(availability.area), cx.clip()) {
                cx.declare_metadata_availability(
                    area,
                    availability.selection,
                    availability.semantics,
                );
            }
        }
    }

    /// The terminal cells sampling the local rectangle `area` on an axis-aligned grid; see
    /// [`PictureMapping::axis_cells`].
    fn axis_cells(&self, area: Rect) -> Option<[i64; 4]> {
        self.mapping.axis_cells(area)
    }

    /// The rectangles a hit region over the local rectangle `area` registers, in terminal cells
    /// inside the visible ones: on an axis-aligned grid the one rectangle of cells sampling it,
    /// otherwise a run per row. A region no cell samples anywhere keeps the cell its centre
    /// projects into, so it stays reachable.
    fn hit_rects(&self, area: Rect) -> Vec<Rect> {
        if area.is_empty() {
            return Vec::new();
        }
        if self.axis_aligned {
            if let Some(cells) = self.axis_cells(area) {
                return self
                    .clipped(Some(cells), self.visible)
                    .into_iter()
                    .collect();
            }
        } else {
            let runs = self.sampled_runs(area);
            if !runs.is_empty() || self.sampled_anywhere(area) {
                return runs;
            }
        }
        let centre = [
            f64::from(area.x) + f64::from(area.width) / 2.0,
            f64::from(area.y) + f64::from(area.height) / 2.0,
        ];
        self.mapping
            .terminal_cell(centre)
            .filter(|cell| self.visible.contains(*cell))
            .map(|cell| Rect::new(cell.x, cell.y, 1, 1))
            .into_iter()
            .collect()
    }

    /// The visible cells sampling the local rectangle `area`, a run per row.
    fn sampled_runs(&self, area: Rect) -> Vec<Rect> {
        let mut runs = Vec::new();
        let Some(search) = projected_area(self.mapping, area, self.visible) else {
            return runs;
        };
        for y in search.y..search.bottom() {
            let mut x = search.x;
            while x < search.right() {
                if !self.samples_into(x, y, area) {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < search.right() && self.samples_into(x, y, area) {
                    x += 1;
                }
                runs.push(Rect::new(start, y, x - start, 1));
            }
        }
        runs
    }

    /// Whether any cell, visible or not, samples the local rectangle `area`. Only small projected
    /// areas are searched; a larger one is taken to be sampled.
    fn sampled_anywhere(&self, area: Rect) -> bool {
        const SEARCHED: i64 = 4096;
        let Some([left, top, right, bottom]) = self.mapping.projected_cells(area) else {
            return true;
        };
        if (right - left).saturating_mul(bottom - top) > SEARCHED {
            return true;
        }
        (top..bottom).any(|y| {
            (left..right).any(|x| {
                self.mapping
                    .sample(x, y)
                    .and_then(|sample| self.mapping.local_cell(sample))
                    .is_some_and(|cell| area.contains(cell))
            })
        })
    }

    /// The terminal rectangle of cells a region over the local rectangle `area` is bounded by,
    /// unclipped; see [`PictureMapping::region_cells`].
    fn bounds_of(&self, area: Rect) -> Option<[i64; 4]> {
        self.mapping.region_cells(area)
    }

    /// `cells` (`[left, top, right, bottom)`) inside `clip`.
    #[allow(clippy::unused_self)] // A method for symmetry with the other geometry helpers.
    fn clipped(&self, cells: Option<[i64; 4]>, clip: Rect) -> Option<Rect> {
        crate::resample::clip_cells(cells?, clip)
    }

    /// Whether visible cell `(x, y)` samples a point of the local rectangle `area`.
    fn samples_into(&self, x: u16, y: u16, area: Rect) -> bool {
        self.sample(x, y)
            .and_then(|sample| self.mapping.local_cell(sample))
            .is_some_and(|cell| area.contains(cell))
    }

    /// The local corners of each visible cell edge on terminal row `y`: one more than the
    /// visible width.
    fn corner_row(&self, y: u16) -> Vec<Option<[f64; 2]>> {
        let y = i64::from(y);
        (i64::from(self.visible.x)..=i64::from(self.visible.right()))
            .map(|x| {
                #[allow(clippy::cast_precision_loss)] // Terminal coordinates are far inside 2^52.
                let point = [x as f64, y as f64];
                self.mapping.local_point(point)
            })
            .collect()
    }

    fn paint_cells(&self, cx: &mut Target<'_, '_>) {
        let width = usize::from(self.visible.width);
        let mut top = self.corner_row(self.visible.y);
        let mut outs = Vec::with_capacity(width);
        for y in self.visible.y..self.visible.bottom() {
            let bottom = self.corner_row(y + 1);
            outs.clear();
            let mut index = 0;
            while index < width {
                let x = self.visible.x + u16::try_from(index).unwrap_or(u16::MAX);
                let corners = match (top[index], top[index + 1], bottom[index], bottom[index + 1]) {
                    (Some(top_left), Some(top_right), Some(bottom_left), Some(bottom_right)) => {
                        Some([top_left, top_right, bottom_left, bottom_right])
                    }
                    _ => None,
                };
                let out = corners.map_or(Out::Skip, |corners| self.cell(x, y, corners));
                outs.push(out);
                index += 1;
                if matches!(out, Out::Cell { width: 2, .. }) {
                    outs.push(Out::Continuation);
                    index += 1;
                }
            }
            self.write_row(cx, y, &outs);
            top = bottom;
        }
    }

    /// Write one row's cells: runs of opaque cells as one row write, the others one by one.
    fn write_row(&self, cx: &mut Target<'_, '_>, y: u16, outs: &[Out<'picture>]) {
        let mut text = String::new();
        let mut run: Vec<(Glyph<'picture>, u8, Style)> = Vec::new();
        let mut run_start = 0;
        let flush = |cx: &mut Target<'_, '_>,
                     run: &mut Vec<(Glyph<'picture>, u8, Style)>,
                     text: &mut String,
                     start: u16| {
            if run.is_empty() {
                return;
            }
            text.clear();
            let mut ranges = Vec::with_capacity(run.len());
            for (glyph, _, _) in run.iter() {
                if let Glyph::Char(glyph) = glyph {
                    let begin = text.len();
                    text.push(*glyph);
                    ranges.push(begin..text.len());
                } else {
                    ranges.push(0..0);
                }
            }
            cx.replace_cells(
                start,
                y,
                run.iter()
                    .zip(&ranges)
                    .map(|((glyph, width, style), range)| SizedCell {
                        symbol: match glyph {
                            Glyph::Source(symbol) => symbol,
                            Glyph::Char(_) => &text[range.clone()],
                        },
                        width: *width,
                        style: *style,
                    }),
            );
            run.clear();
        };
        for (x, out) in (self.visible.x..).zip(outs) {
            match *out {
                Out::Continuation => {}
                Out::Cell {
                    glyph,
                    width,
                    style,
                    coverage: Coverage::Opaque,
                } => {
                    if run.is_empty() {
                        run_start = x;
                    }
                    run.push((glyph, width, style));
                }
                Out::Cell {
                    glyph,
                    style,
                    coverage,
                    ..
                } => {
                    flush(cx, &mut run, &mut text, run_start);
                    if coverage == Coverage::Restyle {
                        cx.restyle(x, y, style);
                    } else {
                        let mut buffer = [0; 4];
                        let symbol = match glyph {
                            Glyph::Source(symbol) => symbol,
                            Glyph::Char(glyph) => glyph.encode_utf8(&mut buffer),
                        };
                        cx.set_cell(x, y, symbol, style);
                    }
                }
                Out::Skip => flush(cx, &mut run, &mut text, run_start),
            }
        }
        flush(cx, &mut run, &mut text, run_start);
    }

    /// The source cell under the local point `point`: the first column of the glyph it lands in.
    fn source(&self, point: [f64; 2]) -> Option<Source<'picture>> {
        let landed = self.landed(point)?;
        let mut recent = self.recent.borrow_mut();
        let (entries, next) = &mut *recent;
        let found =
            if let Some((_, found)) = entries.iter().flatten().find(|(cell, _)| *cell == landed) {
                *found
            } else {
                let found = self.source_cell(landed)?;
                entries[*next] = Some((landed, found));
                *next = (*next + 1) % entries.len();
                found
            };
        drop(recent);
        Some(Source {
            x: found.x,
            y: landed.y,
            width: found.width,
            symbol: found.symbol,
            style: found.style,
            coverage: found.coverage,
            class: found.class,
            fx: {
                let fx = point[0] - f64::from(found.x);
                if found.width == 2 { fx * 0.5 } else { fx }
            },
            fy: point[1] - f64::from(landed.y),
        })
    }

    /// The index in `summary` of the distinct cell the local point `point` lands in, looked up
    /// and added when it is new; `None` outside the picture.
    fn sampled_cell(&self, summary: &mut Summary<'picture>, point: [f64; 2]) -> Option<usize> {
        let landed = self.landed(point)?;
        let distinct = summary.distinct;
        if let Some(index) = summary.cells[..distinct]
            .iter()
            .position(|sampled| sampled.is_some_and(|sampled| sampled.at == landed))
        {
            return Some(index);
        }
        let cell = self.source_cell(landed)?;
        *summary.cells.get_mut(distinct)? = Some(Sampled {
            at: landed,
            cell,
            samples: 0,
            inked: 0,
        });
        summary.distinct += 1;
        Some(distinct)
    }

    /// The local cell holding the local point `point`, inside the bounds
    /// ([`PictureMapping::local_cell`]): compared as floats, so the cast truncates a non-negative
    /// value inside the bounds, which is its floor.
    fn landed(&self, point: [f64; 2]) -> Option<Point> {
        let [left, top, right, bottom] = self.edges;
        if !(point[0] >= left && point[0] < right && point[1] >= top && point[1] < bottom) {
            return None;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(Point::new(point[0] as u16, point[1] as u16))
    }

    /// The glyph local cell `landed` (inside the bounds) belongs to.
    fn source_cell(&self, landed: Point) -> Option<SourceCell<'picture>> {
        let bounds = self.picture.bounds();
        let row = usize::from(landed.y - bounds.y) * usize::from(bounds.width);
        let mut x = landed.x;
        let mut cell = *self.cells.get(row + usize::from(x - bounds.x))?;
        while cell.is_wide_continuation() {
            if x <= bounds.x || landed.x - x >= 3 {
                return None;
            }
            x -= 1;
            cell = *self.cells.get(row + usize::from(x - bounds.x))?;
        }
        let (symbol, class) = match cell.single_byte() {
            Some(b' ') => (" ", Class::Blank),
            Some(byte) if byte.is_ascii() => (ASCII[usize::from(byte)], Class::Text),
            _ => {
                let index = row + usize::from(x - bounds.x);
                let symbol = self.tables.text(&self.cells[index]);
                (symbol, crate::resample::classify(symbol))
            }
        };
        Some(SourceCell {
            x,
            width: cell.width().max(1),
            symbol,
            style: self.tables.style(cell),
            coverage: coverage_at(self.picture, x, landed.y),
            class,
        })
    }

    /// `style` naming the links this frame gave.
    fn relink(&self, mut style: Style) -> Style {
        if let Some(key) = style.link {
            style.link = self.links.get(&key).copied().flatten();
        }
        style
    }

    /// What visible cell `(x, y)` gets, given its corners mapped back.
    fn cell(&self, x: u16, y: u16, corners: Corners) -> Out<'picture> {
        let Some(sample) = self.sample(x, y) else {
            return Out::Skip;
        };
        let (mut min, mut max) = (corners[0], corners[0]);
        for corner in &corners[1..] {
            for axis in 0..2 {
                min[axis] = min[axis].min(corner[axis]);
                max[axis] = max[axis].max(corner[axis]);
            }
        }
        let across = max[0] - min[0];
        let down = max[1] - min[1];
        let area = footprint_area(&corners);
        let magnified = if self.axis_aligned {
            across <= 1.0 + EPSILON && down <= 1.0 + EPSILON
        } else {
            area <= 1.0 + EPSILON
        };
        if magnified {
            self.magnify(x, y, sample, &corners)
        } else {
            self.minify(&corners, across, down, area)
        }
    }

    /// A terminal cell covering at most one picture cell: show the cell it samples.
    fn magnify(&self, x: u16, y: u16, sample: [f64; 2], corners: &Corners) -> Out<'picture> {
        let Some(source) = self.source(sample) else {
            return Out::Skip;
        };
        let coverage = match source.coverage {
            Coverage::Transparent => return Out::Skip,
            Coverage::Dependent => Coverage::Opaque,
            coverage => coverage,
        };
        let style = self.relink(source.style);
        let cell = |glyph, width| Out::Cell {
            glyph,
            width,
            style,
            coverage,
        };
        if coverage == Coverage::Restyle {
            return cell(Glyph::Char(' '), 1);
        }
        let glyph = match source.class {
            Class::Blank => Glyph::Char(' '),
            Class::Shade(_) => Glyph::Source(source.symbol),
            Class::Text => {
                let leader = [i64::from(source.x), i64::from(source.y)];
                if !self.draws_glyph(x, y, leader, source.width) {
                    Glyph::Char(' ')
                } else if source.width == 1 {
                    Glyph::Source(source.symbol)
                } else if source.width == 2
                    && x.checked_add(1)
                        .is_none_or(|next| next >= self.visible.right())
                {
                    // Its continuation would fall outside the visible cells (the clip): the
                    // glyph is dropped and the cell left alone, as the exact path leaves it.
                    return Out::Skip;
                } else if source.width == 2
                    && self
                        .mapping
                        .sample(i64::from(x) + 1, i64::from(y))
                        .and_then(|next| self.source(next))
                        .is_some_and(|next| next.x == source.x && next.y == source.y)
                {
                    return cell(Glyph::Source(source.symbol), 2);
                } else {
                    Glyph::Char(' ')
                }
            }
            Class::Box {
                family, rounded, ..
            } if self.axis_aligned => self.box_glyph(&source, corners, family, rounded),
            Class::Box { .. } | Class::Braille(_) => {
                let mask = self.dot_mask(corners, SubcellGlyphs::Braille, source.class);
                if mask == 0 {
                    Glyph::Char(' ')
                } else {
                    Glyph::Char(braille_glyph(mask))
                }
            }
            Class::Block(_) => {
                let mut occupancy = 0_u64;
                for row in 0..8_u32 {
                    for column in 0..8_u32 {
                        let point = bilinear(
                            corners,
                            (f64::from(column) + 0.5) / 8.0,
                            (f64::from(row) + 0.5) / 8.0,
                        );
                        if self.inked_like(point, source.class) {
                            occupancy |= 1 << (row * 8 + column);
                        }
                    }
                }
                Glyph::Char(best_block_glyph(occupancy))
            }
        };
        cell(glyph, 1)
    }

    /// Whether the local point `point` lands on ink of a cell of the same class as `class`.
    fn inked_like(&self, point: [f64; 2], class: Class) -> bool {
        self.source(point).is_some_and(|source| {
            source.coverage != Coverage::Transparent
                && discriminant(&source.class) == discriminant(&class)
                && source.class.inked_at(source.fx, source.fy)
        })
    }

    /// The dot mask of `glyphs` over a terminal cell, each dot set where it lands on ink of a cell
    /// of `class`'s kind.
    fn dot_mask(&self, corners: &Corners, glyphs: SubcellGlyphs, class: Class) -> u8 {
        let (across, down) = dots(glyphs);
        let mut mask = 0;
        for row in 0..down {
            for column in 0..across {
                let point = bilinear(
                    corners,
                    (f64::from(column) + 0.5) / f64::from(across),
                    (f64::from(row) + 0.5) / f64::from(down),
                );
                if self.inked_like(point, class) {
                    mask |= dot_bit(glyphs, column, row);
                }
            }
        }
        mask
    }

    /// A box-drawing glyph redrawn on an axis-aligned grid: the arms crossing the terminal cell's
    /// edges, and the joint when the cell holds the sampled glyph's centre lines.
    // Exact comparisons: a joint on the cell's far edge belongs to it (the tie rule of `holds`).
    #[allow(clippy::float_cmp)]
    fn box_glyph(
        &self,
        source: &Source<'picture>,
        corners: &Corners,
        family: Family,
        rounded: bool,
    ) -> Glyph<'picture> {
        use crate::resample::glyphs::{DOWN, LEFT, RIGHT, UP};
        let [top_left, top_right, bottom_left, _] = *corners;
        let centre_x = f64::from(source.x) + 0.5;
        let centre_y = f64::from(source.y) + 0.5;
        let Class::Box { arms: own, .. } = source.class else {
            return Glyph::Char(' ');
        };
        let mut arms = 0;
        // Horizontal stroke: through the row's centre line, when this cell's rows hold it.
        let (y0, y1) = (top_left[1], bottom_left[1]);
        if holds(y0, y1, centre_y) {
            let (x0, x1) = (top_left[0], top_right[0]);
            let (low, high) = (x0.min(x1), x0.max(x1));
            let delta = (high - low) * 1.0e-6;
            let low_side = self.horizontal_stroke(low + delta, source.y);
            // A joint on the far edge leaves through it only along its own arm.
            let high_side = if high == centre_x {
                own & RIGHT != 0
            } else {
                self.horizontal_stroke(high - delta, source.y)
            };
            let (left, right) = if x0 <= x1 {
                (low_side, high_side)
            } else {
                (high_side, low_side)
            };
            arms |= if left { LEFT } else { 0 } | if right { RIGHT } else { 0 };
        }
        let (x0, x1) = (top_left[0], top_right[0]);
        if holds(x0, x1, centre_x) {
            let (low, high) = (y0.min(y1), y0.max(y1));
            let delta = (high - low) * 1.0e-6;
            let low_side = self.vertical_stroke(low + delta, source.x);
            let high_side = if high == centre_y {
                own & DOWN != 0
            } else {
                self.vertical_stroke(high - delta, source.x)
            };
            let (up, down) = if y0 <= y1 {
                (low_side, high_side)
            } else {
                (high_side, low_side)
            };
            arms |= if up { UP } else { 0 } | if down { DOWN } else { 0 };
        }
        compose_box(arms, family, rounded).map_or(Glyph::Char(' '), Glyph::Char)
    }

    /// Whether a horizontal box stroke covers local column position `x` on row `row`.
    fn horizontal_stroke(&self, x: f64, row: u16) -> bool {
        use crate::resample::glyphs::{LEFT, RIGHT};
        self.source([x, f64::from(row) + 0.5])
            .is_some_and(|source| match source.class {
                Class::Box { arms, .. } if source.coverage != Coverage::Transparent => {
                    (arms & LEFT != 0 && source.fx <= 0.5)
                        || (arms & RIGHT != 0 && source.fx >= 0.5)
                }
                _ => false,
            })
    }

    /// Whether a vertical box stroke covers local row position `y` in column `column`.
    fn vertical_stroke(&self, y: f64, column: u16) -> bool {
        use crate::resample::glyphs::{DOWN, UP};
        self.source([f64::from(column) + 0.5, y])
            .is_some_and(|source| match source.class {
                Class::Box { arms, .. } if source.coverage != Coverage::Transparent => {
                    (arms & UP != 0 && source.fy <= 0.5) || (arms & DOWN != 0 && source.fy >= 0.5)
                }
                _ => false,
            })
    }

    /// A terminal cell covering several picture cells: summarize them.
    fn minify(&self, corners: &Corners, across: f64, down: f64, area: f64) -> Out<'picture> {
        let glyphs = match self.options.glyphs {
            GlyphSummary::Auto if self.axis_aligned && area <= 2.0 + EPSILON => {
                GlyphSummary::Representative
            }
            GlyphSummary::Auto => GlyphSummary::Subcell(SubcellGlyphs::Braille),
            glyphs => glyphs,
        };
        let (dots_across, dots_down) = match glyphs {
            GlyphSummary::Subcell(set) => dots(set),
            _ => (2, 2),
        };
        // One sample per picture cell under each dot, up to two per dot each way.
        let per_dot =
            if across > f64::from(dots_across) + EPSILON || down > f64::from(dots_down) + EPSILON {
                2
            } else {
                1
            };
        let (columns, rows) = (dots_across * per_dot, dots_down * per_dot);
        let mut summary = self.summary.borrow_mut();
        summary.clear();
        // Each distinct cell under the samples is looked up once; a sample only tests its ink.
        for row in 0..rows {
            for column in 0..columns {
                let point = bilinear(
                    corners,
                    (f64::from(column) + 0.5) / f64::from(columns),
                    (f64::from(row) + 0.5) / f64::from(rows),
                );
                let Some(index) = self.sampled_cell(&mut summary, point) else {
                    summary.transparent += 1;
                    continue;
                };
                let Some(sampled) = summary.cells[index].as_mut() else {
                    continue;
                };
                sampled.samples += 1;
                let cell = sampled.cell;
                if cell.coverage == Coverage::Transparent {
                    continue;
                }
                let fx = point[0] - f64::from(cell.x);
                let fx = if cell.width == 2 { fx * 0.5 } else { fx };
                let fy = point[1] - f64::from(sampled.at.y);
                if cell.class.summary_inked_at(fx, fy) {
                    sampled.inked += 1;
                    if let GlyphSummary::Subcell(set) = glyphs {
                        summary.mask |= dot_bit(set, column / per_dot, row / per_dot);
                    }
                }
            }
        }
        summary.tally();
        let total = u32::from(columns) * u32::from(rows);
        if summary.transparent * 2 > total {
            return Out::Skip;
        }
        // The most common coverage of the shown samples, ties to the more opaque.
        let coverage = if summary.opaque >= summary.overlay && summary.opaque >= summary.restyle {
            Coverage::Opaque
        } else if summary.overlay >= summary.restyle {
            Coverage::Overlay
        } else {
            Coverage::Restyle
        };
        let fg = if summary.inked > 0 {
            summary.fg.pick(self.options.colors)
        } else {
            summary.other_fg.pick(self.options.colors)
        };
        let mut style = Style::new();
        style.fg = fg;
        // An opaque summary replaces the frame's cell, so its background is the opaque samples'
        // (a drawn-over sample's unset background would erase the frame's); the others patch,
        // and an unset background among them keeps the frame's.
        style.bg = if coverage == Coverage::Opaque {
            summary.opaque_bg.pick(self.options.colors)
        } else {
            summary.bg.pick(self.options.colors)
        };
        let glyph = if coverage == Coverage::Restyle {
            Glyph::Char(' ')
        } else {
            match glyphs {
                GlyphSummary::Subcell(set) => Glyph::Char(dot_glyph(set, summary.mask)),
                GlyphSummary::Density => {
                    let shown = total - summary.transparent;
                    let level = (summary.inked * 8 + shown) / (2 * shown.max(1));
                    Glyph::Char(DENSITY[usize::try_from(level.min(4)).unwrap_or(4)])
                }
                GlyphSummary::Representative | GlyphSummary::Auto => summary
                    .symbols
                    .most_common()
                    .map_or(Glyph::Char(' '), Glyph::Source),
            }
        };
        Out::Cell {
            glyph,
            width: 1,
            style,
            coverage,
        }
    }
}

/// The most samples a minified cell takes: two per dot each way of a 2x4 grid.
const MAX_SAMPLES: usize = 32;

/// A distinct cell under a minified cell's samples: where a sample landed, its glyph, and how many
/// samples landed there and on its ink.
#[derive(Clone, Copy)]
struct Sampled<'picture> {
    at: Point,
    cell: SourceCell<'picture>,
    samples: u32,
    inked: u32,
}

/// What a minified cell's samples hold.
struct Summary<'picture> {
    cells: [Option<Sampled<'picture>>; MAX_SAMPLES],
    distinct: usize,
    transparent: u32,
    opaque: u32,
    overlay: u32,
    restyle: u32,
    inked: u32,
    mask: u8,
    bg: Tally<Option<Color>>,
    /// The backgrounds of the opaque samples alone.
    opaque_bg: Tally<Option<Color>>,
    fg: Tally<Option<Color>>,
    other_fg: Tally<Option<Color>>,
    symbols: Tally<&'picture str>,
}

impl Default for Summary<'_> {
    fn default() -> Self {
        Self {
            cells: [None; MAX_SAMPLES],
            distinct: 0,
            transparent: 0,
            opaque: 0,
            overlay: 0,
            restyle: 0,
            inked: 0,
            mask: 0,
            bg: Tally::default(),
            opaque_bg: Tally::default(),
            fg: Tally::default(),
            other_fg: Tally::default(),
            symbols: Tally::default(),
        }
    }
}

impl Summary<'_> {
    /// Empty it for the next cell, keeping its storage.
    const fn clear(&mut self) {
        self.distinct = 0;
        self.transparent = 0;
        self.opaque = 0;
        self.overlay = 0;
        self.restyle = 0;
        self.inked = 0;
        self.mask = 0;
        self.bg.len = 0;
        self.opaque_bg.len = 0;
        self.fg.len = 0;
        self.other_fg.len = 0;
        self.symbols.len = 0;
    }

    /// Count the distinct cells' samples, in the order they were first sampled: coverage, the
    /// background of every sample, and the foreground (and glyph) of the inked ones.
    fn tally(&mut self) {
        for index in 0..self.distinct {
            let Some(sampled) = self.cells[index] else {
                continue;
            };
            let cell = sampled.cell;
            match cell.coverage {
                Coverage::Transparent => {
                    self.transparent += sampled.samples;
                    continue;
                }
                Coverage::Opaque | Coverage::Dependent => {
                    self.opaque += sampled.samples;
                    self.opaque_bg.add(cell.style.bg, sampled.samples);
                }
                Coverage::Overlay => self.overlay += sampled.samples,
                Coverage::Restyle => self.restyle += sampled.samples,
            }
            self.bg.add(cell.style.bg, sampled.samples);
            if sampled.inked > 0 {
                self.inked += sampled.inked;
                self.fg.add(cell.style.fg, sampled.inked);
                if cell.width == 1 && !matches!(cell.class, Class::Blank) {
                    self.symbols.add(cell.symbol, sampled.inked);
                }
            }
            if sampled.samples > sampled.inked {
                self.other_fg
                    .add(cell.style.fg, sampled.samples - sampled.inked);
            }
        }
    }
}

/// Values counted in sample order, without allocating (a cell takes at most [`MAX_SAMPLES`]).
struct Tally<T> {
    entries: [Option<(T, u32)>; MAX_SAMPLES],
    len: usize,
}

impl<T> Default for Tally<T> {
    fn default() -> Self {
        Self {
            entries: [const { None }; MAX_SAMPLES],
            len: 0,
        }
    }
}

impl<T: Copy + PartialEq> Tally<T> {
    /// Count `value` `times` more.
    fn add(&mut self, value: T, times: u32) {
        for (seen, count) in self.entries[..self.len].iter_mut().flatten() {
            if *seen == value {
                *count += times;
                return;
            }
        }
        if let Some(slot) = self.entries.get_mut(self.len) {
            *slot = Some((value, times));
            self.len += 1;
        }
    }

    fn counted(&self) -> impl Iterator<Item = (T, u32)> + '_ {
        self.entries[..self.len].iter().flatten().copied()
    }

    /// The most common value; earlier values win ties.
    fn most_common(&self) -> Option<T> {
        self.counted()
            .fold(None::<(T, u32)>, |best, (value, count)| match best {
                Some((_, most)) if most >= count => best,
                _ => Some((value, count)),
            })
            .map(|(value, _)| value)
    }
}

impl Tally<Option<Color>> {
    /// The colour chosen: `None` when it is unset or nothing was counted.
    fn pick(&self, summary: ColorSummary) -> Option<Color> {
        if summary == ColorSummary::Average
            && let Some(mean) = self.mean()
        {
            return Some(mean);
        }
        self.most_common().flatten()
    }

    /// The mean of the counted colours when every one is 24-bit.
    fn mean(&self) -> Option<Color> {
        let mut sums = [0_u32; 3];
        let mut total = 0_u32;
        for (color, count) in self.counted() {
            let Some(Color::Rgb(r, g, b)) = color else {
                return None;
            };
            for (sum, channel) in sums.iter_mut().zip([r, g, b]) {
                *sum += u32::from(channel) * count;
            }
            total += count;
        }
        if total == 0 {
            return None;
        }
        let channel = |sum: u32| u8::try_from((sum + total / 2) / total).unwrap_or(u8::MAX);
        Some(Color::Rgb(
            channel(sums[0]),
            channel(sums[1]),
            channel(sums[2]),
        ))
    }
}

/// The coverage of the picture's local cell `(x, y)`.
#[inline]
fn coverage_at(picture: &Picture, x: u16, y: u16) -> Coverage {
    picture.coverage(x, y)
}

/// The point at `(u, v)` (fractions across and down) of a terminal cell mapped back.
fn bilinear(corners: &Corners, across: f64, down: f64) -> [f64; 2] {
    let [top_left, top_right, bottom_left, bottom_right] = *corners;
    let lerp = |from: f64, to: f64, t: f64| t.mul_add(to - from, from);
    let axis = |axis: usize| {
        lerp(
            lerp(top_left[axis], top_right[axis], across),
            lerp(bottom_left[axis], bottom_right[axis], across),
            down,
        )
    };
    [axis(0), axis(1)]
}

/// The area, in picture cells, of a terminal cell mapped back (the shoelace formula over its
/// corners in order).
fn footprint_area(corners: &Corners) -> f64 {
    let [top_left, top_right, bottom_left, bottom_right] = *corners;
    let ring = [top_left, top_right, bottom_right, bottom_left];
    let mut twice = 0.0_f64;
    for index in 0..4 {
        let from = ring[index];
        let to = ring[(index + 1) % 4];
        twice = from[0].mul_add(to[1], (-to[0]).mul_add(from[1], twice));
    }
    twice.abs() / 2.0
}

/// Whether the interval between `a` and `b` (either order) holds `value`: above its low end and
/// at most its high end, so a centre line on the boundary of two cells belongs to the upper or
/// left one.
fn holds(a: f64, b: f64, value: f64) -> bool {
    let (low, high) = (a.min(b), a.max(b));
    low < value && value <= high
}

#[cfg(test)]
mod tests {
    #[test]
    fn ascii_symbols_are_their_bytes() {
        for byte in 0..128_u8 {
            assert_eq!(super::ASCII[usize::from(byte)].as_bytes(), [byte]);
        }
    }
}
