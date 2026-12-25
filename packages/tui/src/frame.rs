//! Frame render context.

use crate::buffer::{Buffer, CellRef};
use crate::damage::{Damage, DamagePolicy};
use crate::focus::FocusScopeId;
use crate::geometry::{Point, Rect};
use crate::hit::{HitMap, HitRegion};
use crate::image::ImageContribution;
use crate::selection::{
    SelectionFragment, SelectionScene, SelectionScope, SelectionTextRun, paint_selection_highlights,
};
use crate::semantic::{SemanticRegion, SemanticScene};
use crate::style::Style;
use crate::text::Line;

/// Regional producer declaration; absence means ordinary complete metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceMetadataAvailability {
    /// Visible terminal geometry, projected by `PaintCx`.
    pub area: Rect,
    /// Whether logical selection metadata is supplied for this region.
    pub selection: bool,
    /// Whether semantic metadata is supplied for this region.
    pub semantics: bool,
}

/// How a cursor is drawn, as programs ask for it with `DECSCUSR` (`CSI Ps SP q`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CursorShape {
    /// Whatever the terminal (or window) is configured to draw.
    #[default]
    Default,
    /// A filled cell.
    Block,
    /// A line under the cell.
    Underline,
    /// A line at the cell's left edge.
    Bar,
}

/// A cursor's look: its shape, whether it blinks, and its color (`OSC 12`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CursorStyle {
    pub shape: CursorShape,
    /// Whether the program asked for a blinking cursor; meaningless with the
    /// [`CursorShape::Default`] shape, which leaves blinking to the terminal too.
    pub blinking: bool,
    /// The color a program set (`OSC 12`), as RGB; `None` leaves it to the terminal.
    pub color: Option<[u8; 3]>,
}

impl CursorStyle {
    /// The terminal's own cursor: default shape, not blinking, its color.
    pub const DEFAULT: Self = Self {
        shape: CursorShape::Default,
        blinking: false,
        color: None,
    };

    /// The `DECSCUSR` parameter for this style: 0 for the default, else 1-6.
    #[must_use]
    pub const fn decscusr(self) -> u8 {
        let steady = !self.blinking as u8;
        match self.shape {
            CursorShape::Default => 0,
            CursorShape::Block => 1 + steady,
            CursorShape::Underline => 3 + steady,
            CursorShape::Bar => 5 + steady,
        }
    }

    /// The style a `DECSCUSR` parameter asks for (0 and anything unknown is the default; the
    /// color stays as it was).
    #[must_use]
    pub const fn with_decscusr(self, parameter: u16) -> Self {
        let (shape, blinking) = match parameter {
            1 => (CursorShape::Block, true),
            2 => (CursorShape::Block, false),
            3 => (CursorShape::Underline, true),
            4 => (CursorShape::Underline, false),
            5 => (CursorShape::Bar, true),
            6 => (CursorShape::Bar, false),
            _ => (CursorShape::Default, false),
        };
        Self {
            shape,
            blinking,
            color: self.color,
        }
    }
}

/// Cursor requested by a rendered frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Cursor {
    /// Cursor position.
    pub position: Point,
    /// Whether the cursor should be visible.
    pub visible: bool,
    /// How the cursor is drawn.
    #[cfg_attr(feature = "serde", serde(default))]
    pub style: CursorStyle,
}

impl Cursor {
    /// Create a visible cursor at `position`.
    #[must_use]
    pub const fn visible(position: Point) -> Self {
        Self {
            position,
            visible: true,
            style: CursorStyle::DEFAULT,
        }
    }

    /// Create a hidden cursor at `position`.
    #[must_use]
    pub const fn hidden(position: Point) -> Self {
        Self {
            position,
            visible: false,
            style: CursorStyle::DEFAULT,
        }
    }
}

/// Staging container for one frame's cells and interaction metadata.
///
/// A frame owns the buffer being painted plus the cursor, hit, focus-scope,
/// image, selection, semantic, and damage contributions registered while
/// painting. It never accepts writes directly: every contribution flows
/// through the scoped [`crate::paint::PaintCx`] created over it, which
/// applies translation and clipping uniformly. Presenters and offscreen
/// staging code create a frame, paint through a root `PaintCx`, and then read
/// the committed metadata through this type's accessors.
pub struct Frame<'buffer> {
    buffer: &'buffer mut Buffer,
    cursor: Option<Cursor>,
    /// The style of the frame's cursor, whenever it is set.
    cursor_style: CursorStyle,
    hits: HitMap,
    focus_scope: Option<FocusScopeId>,
    images: Vec<ImageContribution>,
    occlusions: Vec<(usize, Rect)>,
    /// This frame's image contributions are its complete image set (see
    /// [`crate::paint::PaintCx::declare_images`]).
    images_declared: bool,
    selection: SelectionScene,
    semantics: SemanticScene,
    /// The targets of the hyperlinks painted cells name.
    links: crate::link::LinkTable,
    damage: Vec<Rect>,
    scroll_hints: Vec<(Rect, i64)>,
    moves: Vec<(Rect, i64)>,
    metadata_availability: Vec<SurfaceMetadataAvailability>,
    clock: Option<crate::clock::PresentationClock>,
    written: Option<WrittenSpans>,
    painted: Option<WrittenSpans>,
    /// A move covered cells painted before it, which then left the painted spans.
    moved_painted: bool,
    over: Option<OverChanges>,
    /// The buffer started as the committed cells: writes report only the cells they change.
    over_committed: bool,
    /// Storage for the changed columns of the row being painted, shared by every row.
    changed_columns: crate::buffer::ChangedColumns,
    /// While this frame records a picture ([`crate::picture`]), what painting it produced.
    /// Read directly by [`crate::paint`]'s recording check, so a frame that records nothing
    /// costs each paint call one field test and no call.
    pub(crate) recorder: Option<Box<crate::picture::Recorder>>,
    /// Which frame state painting read ([`READ_CLOCK`], [`READ_CLIP`], [`READ_STATE`]) since
    /// [`Self::take_reads`]: a picture of a paint that read state it did not produce is reused
    /// only where that state is the same (see [`crate::picture::cache`]).
    reads: std::cell::Cell<u8>,
    /// The picture cache lent to this frame by its driver.
    pub(crate) picture_cache: Option<Box<crate::picture::cache::PictureCache>>,
    /// What the presenter draws besides cells ([`crate::native_picture`]).
    picture_capabilities: crate::native_picture::PictureCapabilities,
    /// Projected pictures staged for the presenter to draw itself, in paint order.
    native_pictures: Vec<crate::native_picture::StagedNative>,
    /// Layers staged for the presenter to sample from its own GPU, in paint order.
    gpu_layers: Vec<crate::gpu_layer::StagedLayer>,
    /// The cells under native draws about to be resampled (terminal rectangle and its cells),
    /// taken by the draw staged after them.
    native_unders: Vec<(Rect, Buffer)>,
}

/// The most captures of cells under native draws a frame keeps waiting for their draws.
const MAX_NATIVE_UNDERS: usize = 64;

/// A paint read the presentation clock ([`crate::paint::PaintCx::clock`],
/// [`crate::paint::PaintCx::layout_cx`]).
pub(crate) const READ_CLOCK: u8 = 1;
/// A paint read its clip ([`crate::paint::PaintCx::area`], [`crate::paint::PaintCx::clip`],
/// [`crate::paint::PaintCx::project_raster_rect`]).
pub(crate) const READ_CLIP: u8 = 2;
/// A paint read metadata other paints staged (the cursor, selection or focus scope).
pub(crate) const READ_STATE: u8 = 4;

/// Every metadata channel a frame staged, taken out of it (for a recorded picture).
#[derive(Debug, Clone, Default)]
pub(crate) struct FrameChannels {
    pub(crate) cursor: Option<Cursor>,
    pub(crate) hits: HitMap,
    pub(crate) focus_scope: Option<FocusScopeId>,
    pub(crate) images: Vec<ImageContribution>,
    pub(crate) occlusions: Vec<(usize, Rect)>,
    pub(crate) images_declared: bool,
    pub(crate) selection: SelectionScene,
    pub(crate) semantics: SemanticScene,
    pub(crate) links: crate::link::LinkTable,
    pub(crate) damage: Vec<Rect>,
    pub(crate) scroll_hints: Vec<(Rect, i64)>,
    pub(crate) moves: Vec<(Rect, i64)>,
    pub(crate) metadata_availability: Vec<SurfaceMetadataAvailability>,
}

/// What a frame painted in place over the last one changed: the cells painted, carried along by
/// later moves, and the moves themselves.
#[derive(Debug)]
pub(crate) struct OverChanges {
    area: Rect,
    dirty: Vec<bool>,
    /// Per row, whether any of its cells may be marked (false only when none is).
    rows: Vec<bool>,
    /// The moves, in order.
    pub(crate) moves: Vec<OverMove>,
}

/// One cell move of a frame painted over the last one.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OverMove {
    pub(crate) area: Rect,
    pub(crate) rows: i64,
    /// No wide grapheme crossed the area's left or right edge, and nothing had been painted
    /// beside them: a terminal can move the area inside left/right margins.
    pub(crate) clean_edges: bool,
}

impl OverChanges {
    /// No changes over `area`.
    pub(crate) fn empty(area: Rect) -> Self {
        Self::new(area)
    }

    fn new(area: Rect) -> Self {
        Self {
            area,
            dirty: vec![false; usize::from(area.width) * usize::from(area.height)],
            rows: vec![false; usize::from(area.height)],
            moves: Vec::new(),
        }
    }

    /// No changes over `area`, reusing this storage.
    pub(crate) fn reuse(mut self, area: Rect) -> Self {
        if self.area == area {
            for (row, marked) in self.rows.iter_mut().enumerate() {
                if std::mem::take(marked) {
                    let start = row * usize::from(area.width);
                    self.dirty[start..start + usize::from(area.width)].fill(false);
                }
            }
            self.moves.clear();
            self
        } else {
            Self::new(area)
        }
    }

    fn index(&self, x: u16, y: u16) -> usize {
        usize::from(y - self.area.y) * usize::from(self.area.width) + usize::from(x - self.area.x)
    }

    /// Mark the cells of `area` changed.
    pub(crate) fn mark(&mut self, area: Rect) {
        let area = area.intersection(self.area);
        for y in area.y..area.bottom() {
            let start = self.index(area.x, y);
            self.dirty[start..start + usize::from(area.width)].fill(true);
            self.rows[usize::from(y - self.area.y)] = true;
        }
    }

    /// Whether any cell of `area` is marked.
    fn any(&self, area: Rect) -> bool {
        let area = area.intersection(self.area);
        (area.y..area.bottom()).any(|y| {
            let start = self.index(area.x, y);
            self.rows[usize::from(y - self.area.y)]
                && self.dirty[start..start + usize::from(area.width)].contains(&true)
        })
    }

    /// Move the marks of `band` by `rows` with the cells; the rows it exposes are unmarked, as a
    /// terminal scroll blanks them too.
    fn shift(&mut self, band: Rect, rows: i64) {
        let band = band.intersection(self.area);
        let height = usize::from(band.height);
        let moved = usize::try_from(rows.unsigned_abs())
            .unwrap_or(usize::MAX)
            .min(height);
        let columns = usize::from(band.width);
        if band.is_empty() {
            return;
        }
        let (first, stride) = (self.index(band.x, band.y), usize::from(self.area.width));
        let row = |offset: usize| first + offset * stride;
        let top = usize::from(band.y - self.area.y);
        if rows > 0 {
            for offset in 0..height - moved {
                let (target, source) = (row(offset), row(offset + moved));
                self.dirty.copy_within(source..source + columns, target);
                // The row keeps its marks outside the band and gains the source's inside it.
                self.rows[top + offset] |= self.rows[top + offset + moved];
            }
            for offset in height - moved..height {
                self.dirty[row(offset)..row(offset) + columns].fill(false);
            }
        } else if rows < 0 {
            for offset in (moved..height).rev() {
                let (target, source) = (row(offset), row(offset - moved));
                self.dirty.copy_within(source..source + columns, target);
                self.rows[top + offset] |= self.rows[top + offset - moved];
            }
            for offset in 0..moved {
                self.dirty[row(offset)..row(offset) + columns].fill(false);
            }
        }
    }

    /// The marked runs of row `y`, left to right.
    pub(crate) fn runs(&self, y: u16) -> impl Iterator<Item = std::ops::Range<u16>> + '_ {
        let start = self.index(self.area.x, y);
        let row = if self.rows[usize::from(y - self.area.y)] {
            &self.dirty[start..start + usize::from(self.area.width)]
        } else {
            &[][..]
        };
        let x0 = self.area.x;
        let mut column = 0;
        std::iter::from_fn(move || {
            let first = column + row[column..].iter().position(|dirty| *dirty)?;
            let end = first
                + row[first..]
                    .iter()
                    .position(|dirty| !*dirty)
                    .unwrap_or(row.len() - first);
            column = end;
            let to = |offset: usize| x0 + u16::try_from(offset).unwrap_or(u16::MAX);
            Some(to(first)..to(end))
        })
    }

    /// The area the changes cover.
    pub(crate) const fn area(&self) -> Rect {
        self.area
    }

    /// How many cells are marked.
    pub(crate) fn marked_cells(&self) -> usize {
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, marked)| **marked)
            .map(|(row, _)| {
                let start = row * usize::from(self.area.width);
                self.dirty[start..start + usize::from(self.area.width)]
                    .iter()
                    .filter(|dirty| **dirty)
                    .count()
            })
            .sum()
    }

    /// Whether nothing is marked.
    pub(crate) fn is_clean(&self) -> bool {
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, marked)| **marked)
            .all(|(row, _)| {
                let start = row * usize::from(self.area.width);
                !self.dirty[start..start + usize::from(self.area.width)].contains(&true)
            })
    }
}

/// The columns each row of a frame's buffer may have been written in, one `start..end` span
/// per row (empty when `start >= end`).
///
/// A span covers every cell a write may change, including the halves of wide graphemes a
/// write next to them repairs, so cells outside every span are exactly as the frame began.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WrittenSpans {
    area: Rect,
    rows: Vec<(u16, u16)>,
}

impl WrittenSpans {
    fn new(area: Rect) -> Self {
        Self {
            area,
            rows: vec![(u16::MAX, 0); usize::from(area.height)],
        }
    }

    /// Note a write to `area`, widened by the wide-grapheme repair a write may do beside it: the
    /// leader left of a continuation it overwrites, and a continuation (and the one after a wide
    /// grapheme it places) to its right.
    fn note(&mut self, area: Rect) {
        let area = area.intersection(self.area);
        if area.is_empty() {
            return;
        }
        let start = area.x.saturating_sub(1).max(self.area.x);
        let end = area.right().saturating_add(2).min(self.area.right());
        for y in area.y..area.bottom() {
            let row = &mut self.rows[usize::from(y - self.area.y)];
            row.0 = row.0.min(start);
            row.1 = row.1.max(end);
        }
    }

    /// Whether any written span meets `area`.
    fn intersects(&self, area: Rect) -> bool {
        let area = area.intersection(self.area);
        (area.y..area.bottom()).any(|y| {
            let (start, end) = self.rows[usize::from(y - self.area.y)];
            start < end && start < area.right() && area.x < end
        })
    }

    /// The written `(y, start..end)` spans, top to bottom.
    pub(crate) fn spans(&self) -> impl Iterator<Item = (u16, std::ops::Range<u16>)> + '_ {
        self.rows
            .iter()
            .zip(self.area.y..)
            .filter(|((start, end), _)| start < end)
            .map(|((start, end), y)| (y, *start..*end))
    }
}

/// A read-only view of a frame's write tracking, for snapshots ([`Frame::tracking`]).
#[cfg(any(test, feature = "testing"))]
pub(crate) struct FrameTracking<'frame> {
    pub(crate) written: Option<&'frame WrittenSpans>,
    pub(crate) painted: Option<&'frame WrittenSpans>,
    pub(crate) moved_painted: bool,
    pub(crate) over: Option<&'frame OverChanges>,
    pub(crate) changes_only: bool,
    pub(crate) pending_spill: &'frame [Point],
}

/// Apply opaque coverage to metadata preceding an overlay, whether staged or retained.
pub(crate) fn occlude_metadata(
    area: Rect,
    cursor: &mut Option<Cursor>,
    hits: &mut HitMap,
    selection: &mut SelectionScene,
    semantics: &mut SemanticScene,
    availability: &mut Vec<SurfaceMetadataAvailability>,
) {
    *availability = availability
        .iter()
        .flat_map(|declaration| {
            crate::image_scene::subtract_rect(declaration.area, area)
                .into_iter()
                .map(|visible| SurfaceMetadataAvailability {
                    area: visible,
                    ..*declaration
                })
        })
        .collect();
    *cursor = cursor.filter(|cursor| !area.contains(cursor.position));
    let mut visible_hits = HitMap::new();
    for hit in hits.regions() {
        for visible in crate::image_scene::subtract_rect(hit.area, area) {
            let mut fragment = hit.clone();
            fragment.area = visible;
            visible_hits.push(fragment);
        }
    }
    *hits = visible_hits;
    for scope in selection.scopes_mut() {
        if !scope.initiation_area.intersection(area).is_empty() {
            // One rectangular initiation area cannot represent a cutout safely.
            scope.initiation_area = Rect::new(0, 0, 0, 0);
        }
    }
    selection.remove_content_in(area);
    let mut visible_semantics = SemanticScene::new();
    for region in semantics.regions() {
        for visible in crate::image_scene::subtract_rect(region.area, area) {
            let mut fragment = region.clone();
            fragment.area = visible;
            visible_semantics.push(fragment);
        }
    }
    *semantics = visible_semantics;
}

impl<'buffer> Frame<'buffer> {
    /// Create a frame that stages painting into `buffer`.
    pub const fn new(buffer: &'buffer mut Buffer) -> Self {
        Self {
            buffer,
            cursor: None,
            cursor_style: CursorStyle::DEFAULT,
            hits: HitMap::new(),
            focus_scope: None,
            images: Vec::new(),
            occlusions: Vec::new(),
            images_declared: false,
            selection: SelectionScene::new(),
            semantics: SemanticScene::new(),
            links: crate::link::LinkTable::new(),
            damage: Vec::new(),
            scroll_hints: Vec::new(),
            moves: Vec::new(),
            metadata_availability: Vec::new(),
            clock: None,
            written: None,
            painted: None,
            moved_painted: false,
            over: None,
            over_committed: false,
            changed_columns: crate::buffer::ChangedColumns::new(),
            recorder: None,
            reads: std::cell::Cell::new(0),
            picture_cache: None,
            picture_capabilities: crate::native_picture::PictureCapabilities::CELLS_ONLY,
            native_pictures: Vec::new(),
            gpu_layers: Vec::new(),
            native_unders: Vec::new(),
        }
    }

    /// Paint this frame for a presenter declaring `capabilities`: projected pictures they cover
    /// are staged as native draws ([`Self::native_pictures`]) beside their resampled cells.
    /// [`crate::native_picture::PictureCapabilities::CELLS_ONLY`] (the default) stages none.
    pub const fn set_picture_capabilities(
        &mut self,
        capabilities: crate::native_picture::PictureCapabilities,
    ) {
        self.picture_capabilities = capabilities;
    }

    /// What the presenter of this frame draws besides cells.
    #[must_use]
    pub const fn picture_capabilities(&self) -> crate::native_picture::PictureCapabilities {
        self.picture_capabilities
    }

    /// The native draws staged so far, in paint order, each with the cells where it does not
    /// show as of the frame's current cells and occlusions.
    #[must_use]
    pub fn native_pictures(&self) -> Vec<crate::native_picture::NativePicture> {
        self.native_pictures
            .iter()
            .map(|staged| staged.resolve(self.buffer, &self.occlusions, 0))
            .collect()
    }

    /// Stage a native draw (see [`crate::paint::PaintCx`]'s projected draws).
    pub(crate) fn stage_native_picture(&mut self, staged: crate::native_picture::StagedNative) {
        self.native_pictures.push(staged);
    }

    /// Keep a copy of the cells of `area` (terminal cells inside the frame), the cells under a
    /// native draw about to be resampled there, for the draw staged after it.
    pub(crate) fn capture_native_under(&mut self, area: Rect) {
        let area = area.intersection(self.buffer.area());
        if area.is_empty() {
            return;
        }
        // Each capture is taken by the draw right after it; the bound only guards a paint
        // that captures without staging.
        if self.native_unders.len() >= MAX_NATIVE_UNDERS {
            self.native_unders.remove(0);
        }
        let under = Buffer::region_of(self.buffer, area, area);
        self.native_unders.push((area, under));
    }

    /// The cells captured under a native draw covering `area` (the most recent capture that
    /// contains it), with every earlier capture dropped.
    pub(crate) fn take_native_under(&mut self, area: Rect) -> Option<Buffer> {
        let index = self
            .native_unders
            .iter()
            .rposition(|(captured, _)| captured.intersection(area) == area)?;
        let (captured, under) = self.native_unders.drain(..=index).next_back()?;
        Some(if captured == area {
            under
        } else {
            Buffer::region_of(&under, area, area)
        })
    }

    /// Take the staged native draws.
    pub(crate) fn take_native_pictures(&mut self) -> Vec<crate::native_picture::StagedNative> {
        std::mem::take(&mut self.native_pictures)
    }

    /// The GPU layers staged so far, in drawing order, less what later occlusions cover. None
    /// unless [`Self::picture_capabilities`] names their context.
    #[must_use]
    pub fn gpu_layers(&self) -> Vec<crate::gpu_layer::PreparedLayer> {
        crate::gpu_layer::resolve_all(self.gpu_layers.clone(), &self.occlusions, 0)
    }

    /// Place `layer` over `bounds`, showing in `shown`, above everything staged so far.
    pub(crate) fn stage_gpu_layer(
        &mut self,
        layer: crate::gpu_layer::GpuLayer,
        bounds: crate::image::ImageBounds,
        shown: Rect,
    ) {
        self.gpu_layers.push(crate::gpu_layer::StagedLayer {
            layer,
            bounds,
            shown,
            images_before: self.images.len(),
            natives_before: self.native_pictures.len(),
            occlusions_before: self.occlusions.len(),
        });
    }

    /// Take the staged GPU layers.
    pub(crate) fn take_gpu_layers(&mut self) -> Vec<crate::gpu_layer::StagedLayer> {
        std::mem::take(&mut self.gpu_layers)
    }

    /// How many image contributions and occlusions are staged: the layering boundaries of a
    /// native draw staged now.
    pub(crate) const fn layer_counts(&self) -> (usize, usize) {
        (self.images.len(), self.occlusions.len())
    }

    /// Note that painting read frame state (`flag`: [`READ_CLOCK`], [`READ_CLIP`] or
    /// [`READ_STATE`]).
    pub(crate) fn note_read(&self, flag: u8) {
        self.reads.set(self.reads.get() | flag);
    }

    /// The frame state read since the last call, cleared.
    pub(crate) const fn take_reads(&self) -> u8 {
        self.reads.replace(0)
    }

    /// Lend `cache` to this frame: components painted through
    /// [`crate::paint::PaintCx::paint_retained`] reuse and refresh its pictures. Take it back
    /// with [`Self::take_picture_cache`] once the frame is painted.
    /// One lending is one frame of the cache: it ages its entries when taken back.
    pub fn lend_picture_cache(&mut self, mut cache: Box<crate::picture::cache::PictureCache>) {
        cache.begin_frame();
        self.picture_cache = Some(cache);
    }

    /// Take back the picture cache lent with [`Self::lend_picture_cache`], ending its frame:
    /// idle entries are dropped and pictures over its memory bound evicted.
    pub fn take_picture_cache(&mut self) -> Option<Box<crate::picture::cache::PictureCache>> {
        let mut cache = self.picture_cache.take()?;
        cache.end_frame();
        Some(cache)
    }

    /// Record everything painting this frame produces into a picture.
    pub(crate) fn start_recording(&mut self, recorder: crate::picture::Recorder) {
        // Writes are noted to the recorder only when the frame does not paint over committed
        // cells (see `note_written`); a picture's scratch frame never does.
        debug_assert!(self.over.is_none(), "a recording frame paints over nothing");
        self.recorder = Some(Box::new(recorder));
    }

    /// The recorder, while this frame records a picture.
    pub(crate) fn recorder_mut(&mut self) -> Option<&mut crate::picture::Recorder> {
        self.recorder.as_deref_mut()
    }

    /// Whether paint operations are being recorded now: the frame records a picture and is not
    /// replaying one into it (a replayed picture is recorded as itself).
    pub(crate) fn is_recording(&self) -> bool {
        self.recorder
            .as_ref()
            .is_some_and(|recorder| recorder.is_active())
    }

    /// Take the recorder and every staged metadata channel, ending the recording.
    pub(crate) fn finish_recording(
        &mut self,
    ) -> (Option<Box<crate::picture::Recorder>>, FrameChannels) {
        let channels = FrameChannels {
            cursor: self.cursor.take(),
            hits: std::mem::take(&mut self.hits),
            focus_scope: self.focus_scope.take(),
            images: std::mem::take(&mut self.images),
            occlusions: std::mem::take(&mut self.occlusions),
            images_declared: std::mem::take(&mut self.images_declared),
            selection: std::mem::take(&mut self.selection),
            semantics: std::mem::take(&mut self.semantics),
            links: std::mem::take(&mut self.links),
            damage: std::mem::take(&mut self.damage),
            scroll_hints: std::mem::take(&mut self.scroll_hints),
            moves: std::mem::take(&mut self.moves),
            metadata_availability: std::mem::take(&mut self.metadata_availability),
        };
        (self.recorder.take(), channels)
    }

    /// Record which cells painting writes, for [`Self::take_written`].
    pub(crate) fn track_writes(&mut self) {
        self.written = Some(WrittenSpans::new(self.buffer.area()));
        self.painted = Some(WrittenSpans::new(self.buffer.area()));
    }

    /// Record which cells change, for a frame painted in place over the last one.
    pub(crate) fn track_over(&mut self, storage: Option<OverChanges>) {
        self.over_committed = true;
        let area = self.buffer.area();
        self.over =
            Some(storage.map_or_else(|| OverChanges::new(area), |storage| storage.reuse(area)));
        self.buffer.log_spill();
    }

    /// Whether writes report only the cells they change: a frame painted over the committed
    /// cells (in place, or repaired from a copy of them) records what changed, and a cell written
    /// as it already was did not change.
    pub(crate) const fn reports_changes_only(&self) -> bool {
        self.over_committed
    }

    /// The buffer starts as the committed cells, so writes report only what they change (see
    /// [`Self::reports_changes_only`]).
    pub(crate) const fn paint_over_committed(&mut self) {
        self.over_committed = true;
    }

    /// The changes since [`Self::track_over`].
    pub(crate) fn take_over(&mut self) -> Option<OverChanges> {
        self.mark_spill();
        self.buffer.stop_spill();
        self.over.take()
    }

    /// Mark the cells writes changed beside the ones they asked for.
    fn mark_spill(&mut self) {
        let spill = self.buffer.take_spill();
        if let Some(over) = self.over.as_mut() {
            for point in spill {
                over.mark(Rect::new(point.x, point.y, 1, 1));
            }
        }
    }

    /// The cells painted since [`Self::track_writes`]: those written, less the ones only moved.
    /// `None` when a move carried painted cells away from where they were painted.
    pub(crate) fn take_painted(&mut self) -> Option<WrittenSpans> {
        self.painted.take().filter(|_| !self.moved_painted)
    }

    /// The cells written since [`Self::track_writes`], or `None` when writes were not tracked.
    pub(crate) const fn take_written(&mut self) -> Option<WrittenSpans> {
        self.written.take()
    }

    fn note_written(&mut self, area: Rect) {
        if let Some(over) = self.over.as_mut() {
            over.mark(area);
        } else if let Some(recorder) = self.recorder.as_deref_mut() {
            // A picture's scratch frame never paints over committed cells. Checked only when
            // nothing is, so a frame painted over the last one pays nothing for recording.
            recorder.noted(area);
        }
        self.note_moved(area);
        if let Some(painted) = self.painted.as_mut() {
            painted.note(area);
        }
    }

    fn note_moved(&mut self, area: Rect) {
        if let Some(written) = self.written.as_mut() {
            written.note(area);
        }
    }

    /// Set the presentation clock shared by every context painting this frame.
    pub const fn set_clock(&mut self, clock: Option<crate::clock::PresentationClock>) {
        self.clock = clock;
    }

    /// The presentation clock of this frame, when its driver supplied one.
    #[must_use]
    pub const fn clock(&self) -> Option<crate::clock::PresentationClock> {
        self.clock
    }

    /// Return the frame area.
    #[must_use]
    pub const fn area(&self) -> Rect {
        self.buffer.area()
    }

    /// Return the current cursor request.
    #[must_use]
    pub const fn cursor(&self) -> Option<Cursor> {
        self.cursor
    }

    /// Return an immutable view of the backing buffer.
    #[must_use]
    pub const fn buffer(&self) -> &Buffer {
        self.buffer
    }

    /// Return registered hit regions.
    #[must_use]
    pub const fn hits(&self) -> &HitMap {
        &self.hits
    }

    /// Return the active focus scope requested by this frame.
    #[must_use]
    pub const fn focus_scope(&self) -> Option<&FocusScopeId> {
        self.focus_scope.as_ref()
    }

    /// Return image lifecycle contributions registered for this frame.
    #[must_use]
    pub fn images(&self) -> &[ImageContribution] {
        &self.images
    }

    /// Regional producer metadata declarations in paint order.
    #[must_use]
    pub fn metadata_availability(&self) -> &[SurfaceMetadataAvailability] {
        &self.metadata_availability
    }

    pub(crate) fn declare_metadata_availability(
        &mut self,
        declaration: SurfaceMetadataAvailability,
    ) {
        if !declaration.area.is_empty() {
            self.metadata_availability.push(declaration);
        }
    }

    /// Staged opaque rectangles with their image paint-order boundary.
    #[must_use]
    pub fn occlusions(&self) -> &[(usize, Rect)] {
        &self.occlusions
    }

    /// Whether this frame's image contributions are its complete image set.
    #[must_use]
    pub const fn images_declared(&self) -> bool {
        self.images_declared
    }

    pub(crate) const fn declare_images(&mut self) {
        self.images_declared = true;
    }

    /// Occlude earlier image contributions by an already projected rectangle, leaving cells and
    /// other metadata alone.
    pub(crate) fn occlude_images(&mut self, area: Rect) {
        let area = area.intersection(self.area());
        if !area.is_empty() {
            self.occlusions.push((self.images.len(), area));
        }
    }

    /// Take this frame's image contributions and occlusions.
    pub(crate) fn take_images(&mut self) -> (Vec<ImageContribution>, Vec<(usize, Rect)>) {
        (
            std::mem::take(&mut self.images),
            std::mem::take(&mut self.occlusions),
        )
    }

    /// Return selection metadata registered for this frame.
    #[must_use]
    pub const fn selection(&self) -> &SelectionScene {
        &self.selection
    }

    /// Return semantic regions registered for this frame.
    #[must_use]
    pub const fn semantics(&self) -> &SemanticScene {
        &self.semantics
    }

    /// The write tracking a snapshot records: the written and painted spans (with whether a move
    /// carried painted cells away), the paint-over changes, whether writes report only the cells
    /// they change, and the spilled cells not yet marked in the changes.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn tracking(&self) -> FrameTracking<'_> {
        FrameTracking {
            written: self.written.as_ref(),
            painted: self.painted.as_ref(),
            moved_painted: self.moved_painted,
            over: self.over.as_ref(),
            changes_only: self.over_committed,
            pending_spill: self.buffer.pending_spill(),
        }
    }

    /// The damage rectangles components reported, unbounded and in paint order.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn damage_regions(&self) -> &[Rect] {
        &self.damage
    }

    /// Return bounded damage requested by rendered components.
    #[must_use]
    pub fn damage(&self, policy: DamagePolicy) -> Damage {
        Damage::regions(self.damage.iter().copied(), self.area(), policy)
    }

    /// The largest scroll a component reported for this frame (see
    /// [`crate::paint::PaintCx::hint_scroll`]): terminal rows whose content
    /// moved by the signed row count relative to the previous frame.
    #[must_use]
    pub fn scroll_hint(&self) -> Option<(Rect, i64)> {
        self.scroll_hints.first().copied()
    }

    /// Every scroll reported while painting, largest first; no two overlap.
    #[must_use]
    pub fn scroll_hints(&self) -> &[(Rect, i64)] {
        &self.scroll_hints
    }

    /// The cell moves painted ([`crate::paint::PaintCx::move_cells`]), in order.
    #[must_use]
    pub fn moves(&self) -> &[(Rect, i64)] {
        &self.moves
    }

    // Every mutator below is reachable only through `crate::paint::PaintCx`,
    // which translates and clips each contribution before staging it here.

    /// Subtract an already projected opaque rectangle from earlier metadata.
    /// Image occlusion is resolved by the retained image scene, not by deleting
    /// source contributions. Cells are cleared with complete wide-cell repair.
    pub(crate) fn occlude(&mut self, area: Rect) {
        let area = area.intersection(self.area());
        if area.is_empty() {
            return;
        }
        self.occlusions.push((self.images.len(), area));
        self.note_written(area);
        self.buffer.fill(area, " ", Style::new());
        occlude_metadata(
            area,
            &mut self.cursor,
            &mut self.hits,
            &mut self.selection,
            &mut self.semantics,
            &mut self.metadata_availability,
        );
    }

    /// The metadata half of [`Self::occlude`]: earlier metadata loses `area` and later images
    /// are ordered after it, but the cells are left alone (a replayed picture brings the cells
    /// the occlusion left, with the writes after it).
    pub(crate) fn occlude_metadata(&mut self, area: Rect) {
        let area = area.intersection(self.area());
        if area.is_empty() {
            return;
        }
        self.occlusions.push((self.images.len(), area));
        occlude_metadata(
            area,
            &mut self.cursor,
            &mut self.hits,
            &mut self.selection,
            &mut self.semantics,
            &mut self.metadata_availability,
        );
    }

    /// The buffer, to write the cells of `area` (a projected, clipped rectangle).
    pub(crate) fn buffer_mut(&mut self, area: Rect) -> &mut Buffer {
        self.note_written(area);
        self.buffer
    }

    /// The buffer, for a write whose extent is known only once it is done; the caller reports it
    /// with [`Self::wrote`].
    /// Empty storage for a row's changed columns, to give back with
    /// [`Self::return_changed_columns`] once the row is painted.
    pub(crate) fn take_changed_columns(&mut self) -> crate::buffer::ChangedColumns {
        std::mem::take(&mut self.changed_columns)
    }

    /// Give back the storage [`Self::take_changed_columns`] lent, for the next row.
    pub(crate) fn return_changed_columns(&mut self, mut changed: crate::buffer::ChangedColumns) {
        changed.clear();
        self.changed_columns = changed;
    }

    pub(crate) const fn buffer_for_write(&mut self) -> &mut Buffer {
        self.buffer
    }

    /// Report the cells of `area` written through [`Self::buffer_for_write`].
    pub(crate) fn wrote(&mut self, area: Rect) {
        self.note_written(area);
    }

    pub(crate) const fn set_cursor(&mut self, mut cursor: Cursor) {
        cursor.style = self.cursor_style;
        self.cursor = Some(cursor);
    }

    /// Draw the frame's cursor (set before or after) with `style`.
    pub(crate) const fn set_cursor_style(&mut self, style: CursorStyle) {
        self.cursor_style = style;
        if let Some(cursor) = &mut self.cursor {
            cursor.style = style;
        }
    }

    pub(crate) fn push_hit(&mut self, mut region: HitRegion) {
        if let Some(scope) = self.focus_scope.as_ref()
            && region.focusable
            && region.focus_scope.is_none()
        {
            region.focus_scope = Some(scope.clone());
        }
        self.hits.push(region);
    }

    pub(crate) fn set_focus_scope(&mut self, scope: Option<FocusScopeId>) {
        if scope.is_some() && scope != self.focus_scope {
            // Selection also obeys scope exclusion. Previously painted scopes
            // remain logical metadata but cannot initiate or autoscroll behind
            // the foreground. Newly painted foreground scopes remain eligible.
            for prior in self.selection.scopes_mut() {
                prior.capture = crate::selection::SelectionCapture::Disabled;
                prior.auto_scroll = crate::selection::SelectionAutoScrollPolicy::disabled();
            }
        }
        self.focus_scope = scope;
    }

    pub(crate) fn push_image(&mut self, contribution: ImageContribution) {
        self.images.push(contribution);
    }

    pub(crate) fn push_semantic(&mut self, region: SemanticRegion) {
        self.semantics.push(region);
    }

    /// Register the hyperlink to `uri` with `id`, returning the key cells name it by; see
    /// [`crate::link::LinkTable::insert`].
    pub fn link(&mut self, uri: &str, id: Option<&str>) -> Option<crate::link::LinkKey> {
        self.links.insert(uri, id)
    }

    /// Take the hyperlinks registered for this frame's cells.
    pub(crate) fn take_links(&mut self) -> crate::link::LinkTable {
        std::mem::take(&mut self.links)
    }

    /// The hyperlinks registered for this frame's cells.
    #[must_use]
    pub const fn links(&self) -> &crate::link::LinkTable {
        &self.links
    }

    /// Keep scroll hints that do not overlap, largest first: a hint overlapping others replaces
    /// them only when it covers more cells than each of them.
    pub(crate) fn hint_scroll(&mut self, area: Rect, rows: i64) {
        let cells = |area: Rect| u32::from(area.width) * u32::from(area.height);
        if rows == 0 || rows.unsigned_abs() >= u64::from(area.height) {
            return;
        }
        let overlaps = |(other, _): &(Rect, i64)| !other.intersection(area).is_empty();
        if self
            .scroll_hints
            .iter()
            .filter(|hint| overlaps(hint))
            .any(|(other, _)| cells(*other) >= cells(area))
        {
            return;
        }
        self.scroll_hints.retain(|hint| !overlaps(hint));
        let at = self
            .scroll_hints
            .partition_point(|(other, _)| cells(*other) >= cells(area));
        self.scroll_hints.insert(at, (area, rows));
    }

    /// Move the cells of an already projected `area` by `rows` (positive up), blanking the rows
    /// it exposes, and report the move as a scroll hint.
    pub(crate) fn move_cells(&mut self, area: Rect, rows: i64) {
        let area = area.intersection(self.area());
        if area.is_empty() || rows == 0 {
            return;
        }
        // Spill logged so far is at positions this move may carry away: mark it first.
        self.mark_spill();
        if let Some(over) = self.over.as_mut() {
            // Margins can hold the move only if no grapheme straddles them on the terminal,
            // which shows what the buffer does wherever nothing was painted yet.
            let edges = [
                Rect::new(area.x.saturating_sub(1), area.y, 2, area.height),
                Rect::new(area.right().saturating_sub(1), area.y, 2, area.height),
            ];
            let clean_edges = !edges.iter().any(|edge| over.any(*edge))
                && self.buffer.band_has_clean_margins(area);
            for y in area.y..area.bottom() {
                let left = Point::new(area.x, y);
                let right = Point::new(area.right().saturating_sub(1), y);
                if self
                    .buffer
                    .get(left)
                    .is_some_and(CellRef::is_wide_continuation)
                {
                    over.mark(Rect::new(left.x.saturating_sub(1), y, 2, 1));
                }
                if self.buffer.get(right).is_some_and(CellRef::is_wide_leader) {
                    over.mark(Rect::new(right.x, y, 2, 1));
                }
            }
            over.shift(area, rows);
            over.moves.push(OverMove {
                area,
                rows,
                clean_edges,
            });
        }
        self.note_moved(area);
        let tracking_over = self.over.is_some();
        if self
            .painted
            .as_ref()
            .is_some_and(|painted| painted.intersects(area))
        {
            self.moved_painted = true;
        }
        // Wide graphemes the edges cut are blanked: painted, not moved.
        if let Some(painted) = self.painted.as_mut() {
            for y in area.y..area.bottom() {
                let left = Point::new(area.x, y);
                let right = Point::new(area.right().saturating_sub(1), y);
                if self
                    .buffer
                    .get(left)
                    .is_some_and(CellRef::is_wide_continuation)
                {
                    painted.note(Rect::new(left.x, y, 1, 1));
                }
                if self.buffer.get(right).is_some_and(CellRef::is_wide_leader) {
                    painted.note(Rect::new(right.x, y, 1, 1));
                }
            }
        }
        self.buffer.move_band(area, rows);
        if tracking_over {
            // The cells the move blanked at its edges were marked where they were, and moved
            // with the marks.
            let _ = self.buffer.take_spill();
        }
        self.moves.push((area, rows));
        self.hint_scroll(area, rows);
    }

    pub(crate) fn push_damage(&mut self, area: Rect) {
        if !area.is_empty() {
            self.damage.push(area);
        }
    }

    pub(crate) fn push_selection_scope(&mut self, scope: SelectionScope) {
        self.selection.push_scope(scope);
    }

    pub(crate) fn push_selection_fragment(&mut self, fragment: SelectionFragment) {
        self.selection.push_fragment(fragment);
    }

    pub(crate) fn push_selection_text_run(&mut self, run: SelectionTextRun) {
        self.selection.push_text_run(run);
    }

    pub(crate) fn paint_selection(&mut self, highlights: &[Rect], style: Style) {
        for highlight in highlights {
            self.note_written(*highlight);
        }
        paint_selection_highlights(self.buffer, highlights, style);
    }

    pub(crate) fn fill(&mut self, area: Rect, symbol: &str, style: Style) {
        let clip = self.buffer.area().intersection(area);
        let symbol = crate::buffer::safe_symbol(symbol);
        // Painted in place over the last frame, a cell filled as it was is not a change: report
        // only the narrow cells that change, as writes of text and blanks do.
        if self.reports_changes_only()
            && !clip.is_empty()
            && crate::buffer::grapheme_width(symbol) == 1
        {
            let mut changed = std::mem::take(&mut self.changed_columns);
            for y in clip.y..clip.bottom() {
                changed.clear();
                for x in clip.x..clip.right() {
                    if !self.buffer.holds_symbol(Point::new(x, y), symbol, 1, style) {
                        changed.note(x, x + 1);
                    }
                }
                for run in changed.runs() {
                    self.note_written(Rect::new(run.start, y, run.end - run.start, 1));
                }
            }
            changed.clear();
            self.changed_columns = changed;
            self.buffer.fill(clip, symbol, style);
            return;
        }
        self.note_written(area);
        self.buffer.fill(area, symbol, style);
    }

    pub(crate) fn write_line_with_fallback_style(&mut self, area: Rect, line: &Line, style: Style) {
        self.note_written(area);
        self.buffer
            .write_line_with_fallback_style(area, line, style);
    }
}

#[cfg(test)]
mod tests {
    use super::{Cursor, Frame};
    use crate::buffer::Buffer;
    use crate::geometry::{Point, Rect};
    use crate::image::{ImageContribution, ImageKey};

    #[test]
    fn occlusion_and_scope_exclusion_share_staged_metadata() {
        use crate::hit::HitRegion;
        use crate::selection::{SelectionCapture, SelectionScope};
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 4));
        let mut frame = Frame::new(&mut buffer);
        frame.push_hit(HitRegion::new("background", Rect::new(0, 0, 8, 4)).focusable(true));
        frame.push_selection_scope(SelectionScope::new(
            "background-selection",
            Rect::new(0, 0, 8, 4),
        ));
        frame.set_cursor(Cursor::visible(Point::new(3, 1)));
        frame.occlude(Rect::new(3, 1, 2, 2));
        assert!(frame.cursor().is_none());
        assert!(frame.hits().hit_test(Point::new(3, 1)).is_none());
        assert!(frame.hits().hit_test(Point::new(0, 0)).is_some());
        frame.set_focus_scope(Some("modal".into()));
        frame.push_selection_scope(SelectionScope::new(
            "foreground-selection",
            Rect::new(3, 1, 2, 2),
        ));
        assert_eq!(
            frame.selection().scopes()[0].capture,
            SelectionCapture::Disabled
        );
        assert_eq!(
            frame.selection().scopes()[1].capture,
            SelectionCapture::Capture
        );
        assert_eq!(frame.occlusions(), &[(0, Rect::new(3, 1, 2, 2))]);
    }

    #[test]
    fn frame_tracks_cursor_request() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 2));
        let mut frame = Frame::new(&mut buffer);

        frame.set_cursor(Cursor::visible(Point::new(1, 1)));

        assert_eq!(frame.cursor(), Some(Cursor::visible(Point::new(1, 1))));
    }

    #[test]
    fn frame_collects_image_contributions_in_render_order() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 2));
        let mut frame = Frame::new(&mut buffer);

        frame.push_image(ImageContribution::Remove(ImageKey::new("first")));
        frame.push_image(ImageContribution::Remove(ImageKey::new("second")));

        assert_eq!(
            frame.images(),
            [
                ImageContribution::Remove(ImageKey::new("first")),
                ImageContribution::Remove(ImageKey::new("second")),
            ]
        );
    }
}
