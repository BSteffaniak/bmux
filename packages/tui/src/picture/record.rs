//! What a recording frame keeps: the operations, the coverage of each cell, and the write runs.

use std::sync::Arc;

use super::{
    CellReplayBlocker, Picture, PictureBudget, PictureError, PictureIdentity, PictureInner,
    ThroughDecline,
};
use crate::blend::CellBlend;
use crate::buffer::Buffer;
use crate::focus::FocusScopeId;
use crate::frame::FrameChannels;
use crate::geometry::{Point, Rect};
use crate::hit::{HitId, HitRegion};
use crate::image::ImageContribution;
use crate::link::LinkKey;
use crate::paint::LocalRect;
use crate::selection::{SelectionFragment, SelectionScope, SelectionTextRun};
use crate::semantic::SemanticRegion;
use crate::style::Style;
use crate::text::Line;

/// How a picture's cell depends on the cell under it when the picture is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Coverage {
    /// Never written: the cell under it shows.
    Transparent = 0,
    /// Replaced: the picture's cell, whatever was under it.
    Opaque = 1,
    /// Drawn over: the picture's symbol, in the style under it patched by the picture's style.
    Overlay = 2,
    /// Restyled: the symbol under it, in the style under it patched by the picture's style.
    Restyle = 3,
    /// A function of the cell under it that a patch cannot express (a blend).
    Dependent = 4,
}

impl Coverage {
    const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Opaque,
            2 => Self::Overlay,
            3 => Self::Restyle,
            4 => Self::Dependent,
            _ => Self::Transparent,
        }
    }

    /// The coverage after an operation with `effect` writes a cell covered as `self`.
    const fn then(self, effect: Effect) -> Self {
        match (self, effect) {
            (_, Effect::Replace) => Self::Opaque,
            (_, Effect::None) | (Self::Opaque | Self::Dependent, _) => self,
            (_, Effect::Blend) => Self::Dependent,
            // A restyle of a drawn-over cell patches the patch; a restyle of nothing is a patch.
            (Self::Overlay, Effect::Restyle) | (_, Effect::Overlay | Effect::Text { .. }) => {
                Self::Overlay
            }
            (Self::Transparent | Self::Restyle, Effect::Restyle) => Self::Restyle,
        }
    }
}

/// What an operation does to the cells it reports writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Writes no cells.
    None,
    /// Replaces each cell outright.
    Replace,
    /// Draws a symbol over each cell, patching its style.
    Overlay,
    /// Patches each cell's style, keeping its symbol.
    Restyle,
    /// Blends each cell's colors.
    Blend,
    /// Draws text over the cells of `columns` (the cells it reports writing may be more).
    Text {
        /// The cells the text covers.
        columns: Rect,
    },
}

/// A run of cells of one row with one coverage, in the picture's local columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverRun {
    pub start: u16,
    pub end: u16,
    pub coverage: Coverage,
}

/// Text kept in a recording's string storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sym {
    start: u32,
    len: u32,
}

impl Sym {
    pub fn get(self, text: &str) -> &str {
        let start = self.start as usize;
        text.get(start..start + self.len as usize)
            .unwrap_or_default()
    }
}

/// One cell of a recorded [`crate::paint::PaintCx::replace_cells`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordedCell {
    pub symbol: Sym,
    pub width: u8,
    pub style: Style,
}

/// The context an operation ran in, relative to the picture: its origin, clip and inherited
/// style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpContext {
    pub origin_x: i32,
    pub origin_y: i64,
    pub clip: Rect,
    pub inherited: Style,
}

/// A projected picture staged for the presenter to draw itself ([`crate::native_picture`]): the
/// picture, its projection to the painting context, and the fallback cells the resampler left,
/// covering the local rectangle `at`, with those it replaced outright (the cells the draw owns).
#[derive(Debug, Clone)]
pub struct NativeOp {
    pub picture: Picture,
    pub projection: crate::projection::Projection,
    pub at: LocalRect,
    pub fallback: Arc<Buffer>,
    /// Per cell of `at` (row-major), what the resampler did to it
    /// ([`crate::native_picture::UNTOUCHED`], `TOUCHED`, or `OWNED`: replaced outright).
    pub owned: Arc<[u8]>,
}

impl PartialEq for NativeOp {
    /// The same draw: a picture of the same paint, through the same map, leaving the same cells.
    fn eq(&self, other: &Self) -> bool {
        self.at == other.at
            && self.projection == other.projection
            && *self.fallback == *other.fallback
            && self.owned == other.owned
            && self.picture.same_paint(&other.picture)
    }
}

/// One recorded paint operation, with the arguments it was called with.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    SetCell {
        x: i32,
        y: i64,
        symbol: Sym,
        style: Style,
    },
    ReplaceCell {
        x: i32,
        y: i64,
        symbol: Sym,
        style: Style,
    },
    ReplaceCells {
        x: i32,
        y: i64,
        cells: Box<[RecordedCell]>,
    },
    ReplaceAsciiRun {
        x: i32,
        y: i64,
        bytes: Sym,
        style: Style,
    },
    ReplaceBlanks {
        x: i32,
        y: i64,
        width: u16,
        style: Style,
    },
    Restyle {
        area: LocalRect,
        style: Style,
    },
    Blend {
        area: LocalRect,
        blend: CellBlend,
    },
    WriteSymbols {
        x: i32,
        y: i64,
        text: Sym,
    },
    Fill {
        area: LocalRect,
        symbol: Sym,
        style: Style,
    },
    WriteLine {
        area: LocalRect,
        line: Box<Line>,
    },
    WriteLineWithFallback {
        area: LocalRect,
        line: Box<Line>,
        style: Style,
    },
    SetCursor {
        position: Point,
        visible: bool,
    },
    SetCursorLogical {
        x: u64,
        y: u64,
        visible: bool,
    },
    HideCursor,
    SetCursorStyle(crate::frame::CursorStyle),
    SetFocusScope(Option<FocusScopeId>),
    DeclareMetadataAvailability {
        area: LocalRect,
        selection: bool,
        semantics: bool,
    },
    Occlude(LocalRect),
    OccludeImages(LocalRect),
    DeclareImages,
    PushDamage(LocalRect),
    HintScroll {
        area: LocalRect,
        rows: i64,
    },
    MoveCells {
        area: LocalRect,
        rows: i64,
    },
    CopyCells {
        source: Arc<Buffer>,
        y: u16,
        columns: std::ops::Range<u16>,
    },
    PaintSelectionHighlights {
        highlights: Box<[Rect]>,
        style: Style,
    },
    PushHit(Box<HitRegion>),
    PushFocus {
        id: HitId,
        area: LocalRect,
    },
    Link {
        uri: Sym,
        id: Option<Sym>,
        key: Option<LinkKey>,
    },
    PushSemanticIn {
        area: LocalRect,
        region: Box<SemanticRegion>,
    },
    PushSelectionScope(Box<SelectionScope>),
    PushSelectionFragment(Box<SelectionFragment>),
    PushSelectionTextRun(Box<SelectionTextRun>),
    PushImage(Box<ImageContribution>),
    PushGpuLayer(Box<crate::gpu_layer::GpuLayer>),
    DrawPicture {
        picture: Picture,
        x: i32,
        y: i64,
    },
    NativePicture(Box<NativeOp>),
    /// The frame cells under a native draw about to be resampled into `LocalRect`, captured
    /// before its fallback cells replace them (see [`crate::native_picture`]): replayed before
    /// the cells it precedes, so a replay captures what lies under it in the replaying frame.
    /// The cells path issues it before copying any cell, so a picture whose draw lies over
    /// cells it wrote itself replays through its operations (see [`Recorder::native_under`]).
    NativeUnder(LocalRect),
}

impl Op {
    /// Whether the cells path skips this operation: its effect is in the copied cells.
    pub const fn only_cells(&self) -> bool {
        matches!(
            self,
            Self::SetCell { .. }
                | Self::ReplaceCell { .. }
                | Self::ReplaceCells { .. }
                | Self::ReplaceAsciiRun { .. }
                | Self::ReplaceBlanks { .. }
                | Self::Restyle { .. }
                | Self::Blend { .. }
                | Self::WriteSymbols { .. }
                | Self::Fill { .. }
                | Self::WriteLine { .. }
                | Self::WriteLineWithFallback { .. }
        )
    }

    /// Heap bytes the operation holds beyond its own size (estimated).
    fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        let line = |line: &Line| {
            size_of::<Line>()
                + line
                    .spans
                    .iter()
                    .map(|span| size_of::<crate::text::Span>() + span.content.len())
                    .sum::<usize>()
        };
        match self {
            Self::ReplaceCells { cells, .. } => size_of_val::<[RecordedCell]>(cells),
            Self::WriteLine { line: text, .. } | Self::WriteLineWithFallback { line: text, .. } => {
                line(text)
            }
            Self::CopyCells { source, .. } => size_of::<Buffer>() + source.cells().len() * 16,
            Self::PaintSelectionHighlights { highlights, .. } => size_of_val::<[Rect]>(highlights),
            Self::PushHit(region) => size_of::<HitRegion>() + region.id.as_str().len(),
            Self::PushFocus { id, .. } => id.as_str().len(),
            Self::SetFocusScope(scope) => scope.as_ref().map_or(0, |scope| scope.as_str().len()),
            Self::PushSemanticIn { .. } => size_of::<SemanticRegion>() + 64,
            Self::PushSelectionScope(_) => size_of::<SelectionScope>() + 64,
            Self::PushSelectionFragment(_) => size_of::<SelectionFragment>() + 64,
            Self::PushSelectionTextRun(run) => {
                size_of::<SelectionTextRun>() + 64 + size_of_val(run.cells())
            }
            Self::PushImage(image) => {
                size_of::<ImageContribution>()
                    + match image.as_ref() {
                        ImageContribution::Present(placement) => {
                            placement.key.as_str().len()
                                + crate::grid_fragment::image_payload_bytes(&placement.payload)
                        }
                        ImageContribution::Remove(key) => key.as_str().len(),
                    }
            }
            // The texture is the producer's, not counted.
            Self::PushGpuLayer(layer) => {
                size_of::<crate::gpu_layer::GpuLayer>()
                    + layer.key.as_str().len()
                    + layer
                        .fallback
                        .as_ref()
                        .map_or(0, crate::grid_fragment::image_payload_bytes)
            }
            Self::NativePicture(native) => {
                size_of::<NativeOp>()
                    + size_of::<Buffer>()
                    + native.fallback.cells().len() * 16
                    + native.owned.len()
            }
            Self::DrawPicture { .. }
            | Self::NativeUnder(_)
            | Self::SetCell { .. }
            | Self::ReplaceCell { .. }
            | Self::ReplaceAsciiRun { .. }
            | Self::ReplaceBlanks { .. }
            | Self::Restyle { .. }
            | Self::Blend { .. }
            | Self::WriteSymbols { .. }
            | Self::Fill { .. }
            | Self::SetCursor { .. }
            | Self::SetCursorLogical { .. }
            | Self::HideCursor
            | Self::SetCursorStyle(_)
            | Self::DeclareMetadataAvailability { .. }
            | Self::Occlude(_)
            | Self::OccludeImages(_)
            | Self::DeclareImages
            | Self::PushDamage(_)
            | Self::HintScroll { .. }
            | Self::MoveCells { .. }
            | Self::Link { .. } => 0,
        }
    }
}

/// An operation and the index of its context.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedOp {
    pub context: u32,
    pub op: Op,
}

/// The state of a frame recording a picture.
#[derive(Debug)]
pub struct Recorder {
    /// The cells recorded, in the recording frame's coordinates.
    bounds: Rect,
    /// Where the picture's local origin is in the recording frame: `(0, 0)` for a scratch frame,
    /// the painting context's origin for a paint recorded through a real frame.
    offset: (i32, i64),
    budget: PictureBudget,
    ops: Vec<RecordedOp>,
    contexts: Vec<OpContext>,
    text: String,
    /// Per cell of `bounds`, its [`Coverage`].
    coverage: Vec<u8>,
    /// Per cell of `bounds`, whether a write reported it.
    noted: Vec<bool>,
    /// The cells the operation being recorded reported writing.
    pending: Vec<Rect>,
    /// Replays of pictures in progress, recorded as themselves.
    suppressed: u32,
    /// An operation is being recorded: the operations it issues itself are part of it.
    in_op: bool,
    blocker: Option<CellReplayBlocker>,
    /// A native draw captures cells the picture wrote before it (see [`Self::native_under`]).
    native_over_own: bool,
    bytes: usize,
    overflow: Option<PictureError>,
    /// Keep the operations that only write cells; without them the picture replays through its
    /// cells only ([`Self::cells_only`]).
    keep_cell_ops: bool,
    /// The last symbol found narrow (its bytes, at most 16), so repeats skip the width lookup.
    narrow: ([u8; 16], u8),
}

impl Recorder {
    pub fn new(bounds: Rect, budget: PictureBudget) -> Self {
        let cells = usize::from(bounds.width) * usize::from(bounds.height);
        Self {
            bounds,
            offset: (0, 0),
            budget,
            ops: Vec::new(),
            contexts: Vec::new(),
            text: String::new(),
            coverage: vec![0; cells],
            noted: vec![false; cells],
            pending: Vec::new(),
            suppressed: 0,
            in_op: false,
            blocker: None,
            native_over_own: false,
            bytes: Self::base_bytes(cells),
            overflow: None,
            keep_cell_ops: true,
            narrow: ([0; 16], u8::MAX),
        }
    }

    /// Whether painting `symbol` places a wide grapheme ([`crate::paint::wide_symbol`]),
    /// remembering the last symbol found narrow.
    pub fn wide_symbol(&mut self, symbol: &str) -> Option<CellReplayBlocker> {
        let bytes = symbol.as_bytes();
        let (last, len) = &self.narrow;
        if usize::from(*len) == bytes.len() && last.get(..bytes.len()) == Some(bytes) {
            return None;
        }
        let wide = crate::paint::wide_symbol(symbol);
        if wide.is_none() && bytes.len() <= 16 {
            self.narrow.0[..bytes.len()].copy_from_slice(bytes);
            self.narrow.1 = u8::try_from(bytes.len()).unwrap_or(u8::MAX);
        }
        wide
    }

    /// Record a paint into a real frame whose cells over `bounds` (in its coordinates) are the
    /// picture's, with the picture's local origin at `offset` there.
    pub fn new_through(bounds: Rect, offset: (i32, i64), budget: PictureBudget) -> Self {
        let mut recorder = Self::new(bounds, budget);
        recorder.offset = offset;
        recorder
    }

    /// Where the picture's local origin is in the recording frame.
    pub const fn offset(&self) -> (i32, i64) {
        self.offset
    }

    /// Whether the operations that only write cells are kept (see [`Self::cells_only`]).
    pub const fn keeps_cell_ops(&self) -> bool {
        self.keep_cell_ops
    }

    /// The picture's local bounds.
    fn local_bounds(&self) -> Rect {
        let x = i64::from(self.bounds.x) - i64::from(self.offset.0);
        let y = i64::from(self.bounds.y) - self.offset.1;
        Rect::new(
            u16::try_from(x).unwrap_or(0),
            u16::try_from(y).unwrap_or(0),
            self.bounds.width,
            self.bounds.height,
        )
    }

    /// Fold the cells an operation that only writes cells reported into the coverage, without
    /// keeping the operation: what a cells-only recording does for each of them.
    pub fn push_cells(&mut self, effect: Effect) {
        if self.overflow.is_some() {
            return;
        }
        match effect {
            Effect::Text { columns } => self.cover(columns, effect),
            Effect::None => {}
            _ => {
                for index in 0..self.pending.len() {
                    let area = self.pending[index];
                    self.cover(area, effect);
                }
            }
        }
        self.pending.clear();
    }

    /// Keep only the operations the cells path replays (metadata, occlusions and links): the
    /// picture holds its cells, their coverage and its metadata, and cannot be replayed through
    /// its operations (see [`crate::paint::PaintCx::draw_picture_cells`]).
    pub const fn cells_only(&mut self) {
        self.keep_cell_ops = false;
    }

    /// The length of the recording's text storage, to pass to [`Self::push`].
    pub const fn text_len(&self) -> usize {
        self.text.len()
    }

    /// The bytes a recording of `cells` cells holds before any operation: the raster's cells,
    /// and their coverage and write marks.
    pub const fn base_bytes(cells: usize) -> usize {
        cells.saturating_mul(16 + 2)
    }

    /// Whether operations are recorded now.
    pub const fn is_active(&self) -> bool {
        self.suppressed == 0 && !self.in_op && self.overflow.is_none()
    }

    /// A write reported the cells of `area` (already projected into the scratch frame).
    pub fn noted(&mut self, area: Rect) {
        let area = area.intersection(self.bounds);
        if area.is_empty() {
            return;
        }
        for y in area.y..area.bottom() {
            let start = self.index(area.x, y);
            self.noted[start..start + usize::from(area.width)].fill(true);
        }
        if self.suppressed == 0 {
            self.pending.push(area);
        }
    }

    fn index(&self, x: u16, y: u16) -> usize {
        usize::from(y - self.bounds.y) * usize::from(self.bounds.width)
            + usize::from(x - self.bounds.x)
    }

    /// Start recording one operation: what it paints until [`Self::end`] is part of it.
    pub fn begin(&mut self) {
        self.pending.clear();
        self.in_op = true;
    }

    /// The operation started with [`Self::begin`] has painted.
    pub const fn end(&mut self) {
        self.in_op = false;
    }

    /// Keep `text`, returning where it is kept.
    pub fn intern(&mut self, text: &str) -> Sym {
        let start = u32::try_from(self.text.len()).unwrap_or(u32::MAX);
        self.text.push_str(text);
        Sym {
            start,
            len: u32::try_from(text.len()).unwrap_or(0),
        }
    }

    /// Note why the picture cannot replay through its cells (the first reason is kept).
    pub fn block(&mut self, blocker: CellReplayBlocker) {
        self.blocker.get_or_insert(blocker);
    }

    /// A native draw is about to capture the cells of `area` (recording coordinates) under it.
    /// When the picture already wrote any of them, its cells path, which captures every native
    /// draw's cells before copying any of its own, would capture the wrong ones: the picture
    /// then replays through its operations wherever native draws are presented.
    pub fn native_under(&mut self, area: Rect) {
        let area = area.intersection(self.bounds);
        if self.native_over_own || area.is_empty() {
            return;
        }
        self.native_over_own = (area.y..area.bottom()).any(|y| {
            let start = self.index(area.x, y);
            self.noted[start..start + usize::from(area.width)].contains(&true)
        });
    }

    /// A picture drawn into this recording captures cells under its native draws that it
    /// wrote itself (see [`Self::native_under`]).
    pub const fn native_over_own(&mut self) {
        self.native_over_own = true;
    }

    /// Record `op`, run in `context`, whose cell writes (reported since [`Self::begin`]) had
    /// `effect`. `text_mark` is [`Self::text_len`] from before `op` interned its text: an
    /// operation a cells-only recording drops gives that text back.
    pub fn push(&mut self, context: OpContext, op: Op, effect: Effect, text_mark: usize) {
        if self.overflow.is_some() {
            return;
        }
        self.push_cells(effect);
        if !self.keep_cell_ops && op.only_cells() {
            self.text.truncate(text_mark);
            return;
        }
        if self.contexts.last() != Some(&context) {
            self.contexts.push(context);
            self.bytes += std::mem::size_of::<OpContext>();
        }
        let index = self.contexts.len() - 1;
        self.bytes += std::mem::size_of::<RecordedOp>() + op.heap_bytes();
        self.ops.push(RecordedOp {
            context: u32::try_from(index).unwrap_or(u32::MAX),
            op,
        });
        if self.ops.len() > self.budget.max_operations {
            self.overflow = Some(PictureError::TooManyOperations {
                max: self.budget.max_operations,
            });
        } else if self.bytes + self.text.len() > self.budget.max_bytes {
            self.overflow = Some(PictureError::TooManyBytes {
                max: self.budget.max_bytes,
            });
        }
    }

    fn cover(&mut self, area: Rect, effect: Effect) {
        let area = area.intersection(self.bounds);
        if matches!(effect, Effect::Replace) {
            // Whatever a cell was covered as, replacing it makes it opaque: a memory fill.
            for y in area.y..area.bottom() {
                let start = self.index(area.x, y);
                self.coverage[start..start + usize::from(area.width)].fill(Coverage::Opaque as u8);
            }
            return;
        }
        for y in area.y..area.bottom() {
            let start = self.index(area.x, y);
            for cell in &mut self.coverage[start..start + usize::from(area.width)] {
                let next = Coverage::from_u8(*cell).then(effect);
                if next == Coverage::Dependent {
                    self.blocker
                        .get_or_insert(CellReplayBlocker::BlendedUnderlay);
                }
                *cell = next as u8;
            }
        }
    }

    /// Stop recording operations while a picture is replayed into the frame.
    pub const fn suppress(&mut self) {
        self.suppressed += 1;
    }

    /// Record operations again after [`Self::suppress`].
    pub const fn resume(&mut self) {
        self.suppressed -= 1;
    }

    /// Fold a picture drawn into the frame through its cells, flattened into this cells-only
    /// recording ([`crate::paint::PaintCx::draw_picture_cells`]), into the coverage: its cells
    /// are this recording's, with no nested picture.
    pub fn cover_flattened(&mut self, picture: &Picture, origin: (i64, i64), clip: Rect) {
        self.cover_runs_of(picture, origin, clip);
        self.pending.clear();
    }

    /// Fold a picture drawn into the frame (already recorded as itself) into the coverage: its
    /// cells, at `origin` (scratch coordinates of its local origin) and inside `clip`, cover the
    /// frame's as its own coverage says.
    pub fn cover_picture(&mut self, picture: &Picture, origin: (i64, i64), clip: Rect) {
        self.block(CellReplayBlocker::NestedPicture);
        if let Some(blocker) = picture.inner().blocker {
            self.block(blocker);
        }
        self.cover_runs_of(picture, origin, clip);
    }

    /// Cover the frame's cells as `picture`'s coverage says, drawn with its local origin at
    /// `origin` inside `clip`.
    fn cover_runs_of(&mut self, picture: &Picture, origin: (i64, i64), clip: Rect) {
        let inner = picture.inner();
        let clip = clip.intersection(self.bounds);
        for (row, y) in (inner.bounds.y..inner.bounds.bottom()).enumerate() {
            let Ok(target_y) = u16::try_from(origin.1 + i64::from(y)) else {
                continue;
            };
            if target_y < clip.y || target_y >= clip.bottom() {
                continue;
            }
            let runs = &inner.cover_runs
                [inner.cover_rows[row] as usize..inner.cover_rows[row + 1] as usize];
            for run in runs {
                let effect = match run.coverage {
                    Coverage::Transparent => continue,
                    Coverage::Opaque => Effect::Replace,
                    Coverage::Overlay => Effect::Overlay,
                    Coverage::Restyle => Effect::Restyle,
                    Coverage::Dependent => Effect::Blend,
                };
                let start = (origin.0 + i64::from(run.start)).max(i64::from(clip.x));
                let end = (origin.0 + i64::from(run.end)).min(i64::from(clip.right()));
                if start < end {
                    let start = u16::try_from(start).unwrap_or(0);
                    let end = u16::try_from(end).unwrap_or(0);
                    self.cover(Rect::new(start, target_y, end - start, 1), effect);
                }
            }
        }
    }

    /// The picture: these operations and coverage, `raster` (the scratch frame's cells) and the
    /// metadata it staged.
    pub fn finish(
        self,
        raster: Buffer,
        channels: FrameChannels,
        identity: Option<PictureIdentity>,
    ) -> Result<Picture, PictureError> {
        self.finish_with(raster, channels, identity, false)
    }

    /// The picture of a paint recorded through a real frame ([`Self::new_through`]): `raster`
    /// holds the frame's cells over the bounds after the paint and `base` the cells before it,
    /// both in local coordinates. It is kept only when its cells path is exact: no
    /// [`CellReplayBlocker`], and no cell it drew over or restyled held a wide grapheme. When
    /// every such cell was blank, the frame's cell there is the patch a scratch frame would hold
    /// and the picture draws over anything; otherwise it keeps `base` as its underlay and draws
    /// only over the same cells (see [`super::PictureInner::underlay`]). The underlay counts
    /// toward the byte budget: a picture it would take past the budget is declined.
    pub fn finish_through(
        self,
        raster: Buffer,
        base: Buffer,
        reads_clip: bool,
    ) -> Result<Picture, ThroughDecline> {
        if let Some(error) = self.overflow {
            return Err(ThroughDecline::Budget(error));
        }
        if let Some(blocker) = self.blocker {
            return Err(ThroughDecline::Blocked(blocker));
        }
        let max_bytes = self.budget.max_bytes;
        let mut picture = self
            .finish_with(raster, FrameChannels::default(), None, reads_clip)
            .map_err(ThroughDecline::Budget)?;
        let inner = picture.inner();
        if !inner.has_overlay {
            return Ok(picture);
        }
        // Only the runs it drew over or restyled depend on what was under them.
        let blank = crate::buffer::Cell::BLANK;
        let bounds = inner.bounds;
        let mut over_cells = false;
        for row in 0..usize::from(bounds.height) {
            let y = bounds.y + u16::try_from(row).unwrap_or(u16::MAX);
            let runs = &inner.cover_runs
                [inner.cover_rows[row] as usize..inner.cover_rows[row + 1] as usize];
            for run in runs {
                if !matches!(run.coverage, Coverage::Overlay | Coverage::Restyle) {
                    continue;
                }
                for x in run.start..run.end {
                    match base.raw(Point::new(x, y)) {
                        Some(cell) if !cell.is_narrow() => {
                            return Err(ThroughDecline::DrawsOverUnderlay);
                        }
                        Some(cell) => over_cells |= cell != blank,
                        None => {}
                    }
                }
            }
        }
        if over_cells {
            let area = base.area();
            let bytes = usize::from(area.width)
                * usize::from(area.height)
                * std::mem::size_of::<crate::buffer::Cell>()
                + base.symbol_bytes();
            let Some(inner) = std::sync::Arc::get_mut(&mut picture.0) else {
                unreachable!("a picture just recorded is not shared");
            };
            if inner.bytes + bytes > max_bytes {
                return Err(ThroughDecline::Budget(PictureError::TooManyBytes {
                    max: max_bytes,
                }));
            }
            inner.bytes += bytes;
            inner.underlay = Some(base);
        }
        Ok(picture)
    }

    fn finish_with(
        self,
        raster: Buffer,
        channels: FrameChannels,
        identity: Option<PictureIdentity>,
        reads_clip: bool,
    ) -> Result<Picture, PictureError> {
        if let Some(error) = self.overflow {
            return Err(error);
        }
        let local = self.local_bounds();
        let width = usize::from(self.bounds.width);
        let rows = usize::from(self.bounds.height);
        let mut cover_rows = Vec::with_capacity(rows + 1);
        let mut cover_runs = Vec::new();
        let mut noted_rows = Vec::with_capacity(rows + 1);
        let mut noted_runs = Vec::new();
        let mut has_overlay = false;
        let column = |offset: usize| local.x + u16::try_from(offset).unwrap_or(u16::MAX);
        for row in 0..rows {
            cover_rows.push(u32::try_from(cover_runs.len()).unwrap_or(u32::MAX));
            noted_rows.push(u32::try_from(noted_runs.len()).unwrap_or(u32::MAX));
            let cells = &self.coverage[row * width..(row + 1) * width];
            let mut offset = 0;
            while offset < width {
                let coverage = cells[offset];
                let length = cells[offset..]
                    .iter()
                    .position(|cell| *cell != coverage)
                    .unwrap_or(width - offset);
                let coverage = Coverage::from_u8(coverage);
                has_overlay |= matches!(coverage, Coverage::Overlay | Coverage::Restyle);
                if coverage != Coverage::Transparent {
                    cover_runs.push(CoverRun {
                        start: column(offset),
                        end: column(offset + length),
                        coverage,
                    });
                }
                offset += length;
            }
            let marks = &self.noted[row * width..(row + 1) * width];
            let mut offset = 0;
            while let Some(start) = marks[offset..].iter().position(|mark| *mark) {
                let start = offset + start;
                let end = marks[start..]
                    .iter()
                    .position(|mark| !*mark)
                    .map_or(width, |length| start + length);
                noted_runs.push((column(start), column(end)));
                offset = end;
            }
        }
        cover_rows.push(u32::try_from(cover_runs.len()).unwrap_or(u32::MAX));
        noted_rows.push(u32::try_from(noted_runs.len()).unwrap_or(u32::MAX));
        let metadata_ops = self
            .ops
            .iter()
            .enumerate()
            .filter(|(_, op)| !op.op.only_cells())
            .map(|(index, _)| u32::try_from(index).unwrap_or(u32::MAX))
            .collect();
        let has_links = self.ops.iter().any(|op| matches!(op.op, Op::Link { .. }));
        let bytes = self.bytes
            + self.text.len()
            + raster.symbol_bytes()
            + (cover_runs.len() + noted_runs.len()) * 8;
        Ok(Picture::from_inner(PictureInner {
            underlay: None,
            bounds: local,
            identity,
            raster,
            cover_rows,
            cover_runs,
            noted_rows,
            noted_runs,
            ops: self.ops,
            contexts: self.contexts,
            text: self.text,
            metadata_ops,
            blocker: self.blocker,
            native_over_own: self.native_over_own,
            has_overlay,
            has_links,
            cells_only: !self.keep_cell_ops,
            reads_clip,
            channels,
            bytes,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{Coverage, Effect};
    use crate::geometry::Rect;

    #[test]
    fn coverage_composes_like_the_writes() {
        let text = Effect::Text {
            columns: Rect::new(0, 0, 1, 1),
        };
        let cases = [
            (Coverage::Transparent, Effect::Replace, Coverage::Opaque),
            (Coverage::Dependent, Effect::Replace, Coverage::Opaque),
            (Coverage::Transparent, Effect::Overlay, Coverage::Overlay),
            (Coverage::Restyle, Effect::Overlay, Coverage::Overlay),
            (Coverage::Opaque, Effect::Overlay, Coverage::Opaque),
            (Coverage::Opaque, Effect::Blend, Coverage::Opaque),
            (Coverage::Transparent, Effect::Restyle, Coverage::Restyle),
            (Coverage::Overlay, Effect::Restyle, Coverage::Overlay),
            (Coverage::Restyle, Effect::Restyle, Coverage::Restyle),
            (Coverage::Transparent, Effect::Blend, Coverage::Dependent),
            (Coverage::Overlay, Effect::Blend, Coverage::Dependent),
            (Coverage::Dependent, Effect::Overlay, Coverage::Dependent),
            (Coverage::Transparent, Effect::None, Coverage::Transparent),
            (Coverage::Restyle, text, Coverage::Overlay),
        ];
        for (from, effect, to) in cases {
            assert_eq!(from.then(effect), to, "{from:?} then {effect:?}");
        }
    }
}
