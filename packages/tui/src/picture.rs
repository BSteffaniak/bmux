//! Pictures: retained recordings of a paint, replayed exactly.
//!
//! A [`Picture`] is everything one paint produced, recorded in the painter's local coordinates:
//! its cells (compact, with their own tables), which of them it wrote and how, the write
//! tracking its writes reported, and every metadata channel — cursor, focus scope, hit regions,
//! semantics, selection scopes, fragments and text runs, images and their occlusions, links,
//! damage, scroll hints, moves and metadata availability. It is immutable and cheap to clone
//! (one `Arc`).
//!
//! # Recording
//!
//! [`PictureRecording::record`] (or [`crate::paint::PaintCx::record_picture`] and
//! [`crate::paint::PaintCx::record_component`], which carry the painting context's clock and
//! inherited style) paints a closure or a component into a scratch frame covering the picture's
//! bounds, exactly as [`crate::paint::PaintCx::with_child`] would paint it clipped to those
//! bounds. Every operation the paint issues through its [`crate::paint::PaintCx`] is recorded
//! with its arguments and the context it ran in (origin, clip and inherited style, relative to
//! the picture), so nothing is reconstructed from cells. Recording is bounded by a
//! [`PictureBudget`]; a paint that exceeds it records no picture.
//!
//! # Replay
//!
//! [`crate::paint::PaintCx::draw_picture`] draws a picture at an integer offset, clipped by the
//! context's clip: the result (cells, metadata and write tracking) is the frame a direct paint
//! of the same subtree there would have produced, snapshot for snapshot. There are two paths,
//! and both are exact:
//!
//! - **Cells** (memory-copy class): the picture's cells are copied into the frame in runs, as
//!   memory copies that let a frame without tables of its own adopt the picture's (see
//!   [`crate::buffer`]); cells the paint only drew over (text over an unpainted background,
//!   restyled cells) are layered over the frame's cells exactly as the paint layered them; the
//!   written spans are reported as the paint reported them; and the metadata operations are
//!   replayed in order through the context (they are few and need its transform and clip). A
//!   picture takes this path when its cells do not depend on what is under them in ways a copy
//!   cannot reproduce: it wrote no wide grapheme (whose clipping and repair depend on the clip
//!   and the frame), did not blend unpainted cells, move or copy frame cells, paint terminal-space
//!   selection highlights, or draw other pictures; and only when the frame does not paint over
//!   its committed cells (which reports per write the cells that change), no cell it layers over
//!   holds a wide grapheme, and its links register as they did when it was recorded.
//! - **Operations**: otherwise every recorded operation is issued again, in order, through a
//!   context with the recorded origin, clip and inherited style translated by the offset. This is
//!   the paint itself without layout, text shaping or component code, so it reproduces every
//!   interaction with the frame (drawing over, wide-grapheme repair, occlusion of earlier
//!   metadata, focus-scope inheritance, changed-cell reporting) by construction.
//!
//! # Channels
//!
//! | Channel | Recorded as | Replayed as |
//! | --- | --- | --- |
//! | Cells | final cells (raster), per-cell coverage, and the operations | copied/layered (cells path) or repainted (operations path) |
//! | Written and painted spans | the columns each write reported | reported again, clipped |
//! | Paint-over changes | the operations | repainted (operations path only) |
//! | Cursor, focus scope, hits, semantics, selection scopes/fragments/text runs (runs stay runs), images, occlusions, availability, damage, scroll hints | ordered operations | issued again in order: translated and clipped by the context like any paint |
//! | Links | the registrations and their keys | registered again; cells name the same keys, or keys are remapped (operations path) when the frame's table refuses one |
//! | Moves | the operations | repainted (operations path only) |
//!
//! A picture also keeps the channels as its scratch frame staged them (in local coordinates,
//! clipped to its bounds), for consumers that read a paint rather than replay it.
//!
//! Recording observes only what the paint asks of its own context. A paint that reads frame
//! state it did not produce ([`crate::paint::PaintCx::cursor`],
//! [`crate::paint::PaintCx::selection`], [`crate::paint::PaintCx::focus_scope`]) reads the
//! scratch frame's, and one that reads its clip ([`crate::paint::PaintCx::area`]) sees the
//! picture's bounds: such a paint is recorded as it painted there. A picture keeps the
//! inherited style it was recorded under (part of its environment); record it where it will be
//! drawn. Terminal-space highlights ([`crate::paint::PaintCx::paint_selection_highlights`])
//! keep terminal coordinates, as they do when painted.

pub mod cache;
mod record;

use std::sync::Arc;

use crate::buffer::Buffer;
use crate::component::{Component, Constraints, LayoutCx, LayoutId, LayoutNode};
use crate::focus::FocusScopeId;
use crate::frame::{Cursor, Frame, FrameChannels, SurfaceMetadataAvailability};
use crate::geometry::{Rect, Size};
use crate::hit::HitMap;
use crate::image::ImageContribution;
use crate::paint::{LocalRect, PaintCx};
use crate::selection::SelectionScene;
use crate::semantic::SemanticScene;
use crate::style::Style;

pub(crate) use record::{
    CoverRun, Coverage, Effect, NativeOp, Op, OpContext, RecordedCell, Recorder,
};

/// Limits a recording must fit, checked while it records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureBudget {
    /// Most cells the picture's bounds may cover.
    pub max_cells: usize,
    /// Most paint operations it may record.
    pub max_operations: usize,
    /// Most bytes it may hold (cells, tables, coverage and recorded operations, estimated).
    pub max_bytes: usize,
}

impl PictureBudget {
    /// A million cells, a million operations and 64 MiB.
    pub const DEFAULT: Self = Self {
        max_cells: 1 << 20,
        max_operations: 1 << 20,
        max_bytes: 64 << 20,
    };
}

impl Default for PictureBudget {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Why a paint could not be recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureError {
    /// The bounds cover more cells than the budget allows.
    TooManyCells {
        /// Cells the bounds cover.
        cells: usize,
        /// The budget.
        max: usize,
    },
    /// The paint issued more operations than the budget allows.
    TooManyOperations {
        /// The budget.
        max: usize,
    },
    /// The recording grew past the byte budget.
    TooManyBytes {
        /// The budget.
        max: usize,
    },
}

impl std::fmt::Display for PictureError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooManyCells { cells, max } => {
                write!(
                    formatter,
                    "picture covers {cells} cells, over the budget of {max}"
                )
            }
            Self::TooManyOperations { max } => {
                write!(formatter, "paint issued more than {max} operations")
            }
            Self::TooManyBytes { max } => write!(formatter, "picture grew past {max} bytes"),
        }
    }
}

impl std::error::Error for PictureError {}

/// Why a picture could not be drawn through a projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureReplayError {
    /// The translation does not fit the painting context's coordinates.
    OutOfRange,
}

impl std::fmt::Display for PictureReplayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OutOfRange => write!(formatter, "translation out of range"),
        }
    }
}

impl std::error::Error for PictureReplayError {}

/// Which replay path [`crate::paint::PaintCx::draw_picture_with`] may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PictureReplay {
    /// The cells path when it is exact, the operations path otherwise.
    #[default]
    Auto,
    /// Always issue the recorded operations again.
    Operations,
}

/// The replay path a draw took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayPath {
    /// Nothing of the picture was inside the clip: nothing was drawn, as a paint clipped away
    /// paints nothing.
    Clipped,
    /// Cells were copied and layered; metadata operations were replayed.
    Cells,
    /// Every recorded operation was issued again.
    Operations,
    /// Drawn through a projection other than an integer translation: cells resampled onto the
    /// terminal grid and metadata mapped through the same sampling (see [`crate::resample`]).
    Resampled,
}

/// The identity a picture was recorded for: its component and paint revision, the parts of a
/// picture cache key the bounds and environment do not give.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureIdentity {
    /// The component's identity.
    pub id: LayoutId,
    /// Its paint revision ([`crate::component::ComponentRevision::paint`]).
    pub paint_revision: u64,
}

/// Why a picture replays through its operations rather than its cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellReplayBlocker {
    /// It wrote a wide grapheme: clipping and repairing one depend on the clip and the frame.
    WideGrapheme,
    /// It blended cells it had not painted: the result depends on the frame's colors.
    BlendedUnderlay,
    /// It moved or copied frame cells, or painted terminal-space selection highlights.
    FrameDependent,
    /// It drew other pictures.
    NestedPicture,
}

/// Why a paint recorded through a real frame kept no picture (crate-internal: the picture
/// cache counts them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThroughDecline {
    /// The recording did not fit its budget.
    Budget(PictureError),
    /// Its cells path would not be exact.
    Blocked(CellReplayBlocker),
    /// It drew over or restyled cells holding wide graphemes, whose repair only its operations
    /// know (over other cells that were not blank it keeps a picture of what it painted there,
    /// valid over those cells only: see [`PictureInner::underlay`]).
    DrawsOverUnderlay,
    /// It read frame state it did not produce: the cursor, selection or focus scope staged
    /// before it, or the frame's presentation clock.
    ReadsFrameState,
}

/// How one cell of a [`Picture`] covers the cell under it when the picture is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PictureCellCoverage {
    /// Never written: the cell under it shows.
    Transparent,
    /// Replaced outright.
    Opaque,
    /// Its symbol drawn over the cell under it, whose style its own patches.
    DrawnOver,
    /// The symbol under it kept, restyled by its style.
    Restyled,
    /// A blend of the colours under it.
    Dependent,
}

/// A recording of one paint; see the [module documentation](self).
#[derive(Clone)]
pub struct Picture(Arc<PictureInner>);

impl PartialEq for Picture {
    /// The same recording ([`Self::same`]).
    fn eq(&self, other: &Self) -> bool {
        self.same(other)
    }
}

// Independent facts about a recording, each read on its own by the replay paths.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct PictureInner {
    pub(crate) bounds: Rect,
    pub(crate) identity: Option<PictureIdentity>,
    /// The final cells, over `bounds`.
    pub(crate) raster: Buffer,
    /// Per row of `bounds`, the start of its coverage runs in `cover_runs` (one more entry than
    /// rows).
    pub(crate) cover_rows: Vec<u32>,
    pub(crate) cover_runs: Vec<CoverRun>,
    /// Per row, the start of its reported write runs in `noted_runs`.
    pub(crate) noted_rows: Vec<u32>,
    pub(crate) noted_runs: Vec<(u16, u16)>,
    pub(crate) ops: Vec<record::RecordedOp>,
    pub(crate) contexts: Vec<OpContext>,
    pub(crate) text: String,
    /// The operations the cells path replays: metadata, occlusions and links, in order.
    pub(crate) metadata_ops: Vec<u32>,
    pub(crate) blocker: Option<CellReplayBlocker>,
    /// A native draw captures cells the picture wrote before it: the cells path, which
    /// captures before copying the cells, is not exact where native draws are presented.
    pub(crate) native_over_own: bool,
    pub(crate) has_overlay: bool,
    pub(crate) has_links: bool,
    /// Recorded without the operations that only write cells: replays through its cells only.
    pub(crate) cells_only: bool,
    /// Its paint read its clip ([`crate::paint::PaintCx::area`] and kin): it is reused only
    /// where it is drawn whole, as it was recorded (see [`crate::picture::cache`]).
    pub(crate) reads_clip: bool,
    pub(crate) channels: FrameChannels,
    pub(crate) bytes: usize,
    /// For a picture recorded through a frame that drew over or restyled cells that were not
    /// blank: the frame's cells under it before it painted (local coordinates, as `raster`). Its
    /// cells there are the frame's after it painted, which only the same cells under them
    /// reproduce, so its drawn-over and restyled runs are drawn by copying them, and only where
    /// the cells under them are these.
    pub(crate) underlay: Option<Buffer>,
}

impl std::fmt::Debug for Picture {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Picture")
            .field("bounds", &self.0.bounds)
            .field("identity", &self.0.identity)
            .field("operations", &self.0.ops.len())
            .field("bytes", &self.0.bytes)
            .field("cell_replay_blocker", &self.0.blocker)
            .finish_non_exhaustive()
    }
}

impl Picture {
    pub(crate) fn from_inner(inner: PictureInner) -> Self {
        Self(Arc::new(inner))
    }

    pub(crate) fn inner(&self) -> &PictureInner {
        &self.0
    }

    /// Whether it was recorded over cells it drew over or restyled that were not blank, so it
    /// is drawn only over the same cells (see [`PictureInner::underlay`]).
    pub(crate) fn draws_over_underlay(&self) -> bool {
        self.0.underlay.is_some()
    }

    /// Whether `other` was recorded over the same cells under its drawn-over and restyled runs
    /// (both over none, or the same cells under the same runs).
    pub(crate) fn same_underlay(&self, other: &Self) -> bool {
        let (a, b) = (self.inner(), other.inner());
        match (&a.underlay, &b.underlay) {
            (None, None) => true,
            (Some(mine), Some(theirs)) => {
                a.bounds == b.bounds
                    && a.cover_rows == b.cover_rows
                    && a.cover_runs == b.cover_runs
                    && (0..usize::from(a.bounds.height)).all(|row| {
                        let y = a.bounds.y + u16::try_from(row).unwrap_or(u16::MAX);
                        a.cover_runs[a.cover_rows[row] as usize..a.cover_rows[row + 1] as usize]
                            .iter()
                            .filter(|run| {
                                matches!(run.coverage, Coverage::Overlay | Coverage::Restyle)
                            })
                            .all(|run| {
                                mine.same_run(
                                    theirs,
                                    crate::geometry::Point::new(run.start, y),
                                    run.end - run.start,
                                )
                            })
                    })
            }
            _ => false,
        }
    }

    /// Whether `other` records exactly the paint `self` does, as far as the cells path replays
    /// it: the same bounds, coverage, write runs, metadata operations, and cells wherever it
    /// covers them (the cells it never wrote are not part of it).
    pub(crate) fn same_paint(&self, other: &Self) -> bool {
        let (a, b) = (self.inner(), other.inner());
        if self.same(other) {
            return true;
        }
        if a.bounds != b.bounds
            || a.underlay.is_some() != b.underlay.is_some()
            || !self.same_underlay(other)
            || a.cover_rows != b.cover_rows
            || a.cover_runs != b.cover_runs
            || a.noted_rows != b.noted_rows
            || a.noted_runs != b.noted_runs
            || a.blocker != b.blocker
            || a.metadata_ops.len() != b.metadata_ops.len()
            || a.text != b.text
        {
            return false;
        }
        let same_ops = a
            .metadata_ops
            .iter()
            .zip(&b.metadata_ops)
            .all(|(mine, theirs)| {
                let (mine, theirs) = (&a.ops[*mine as usize], &b.ops[*theirs as usize]);
                let my_context = &a.contexts[mine.context as usize];
                let their_context = &b.contexts[theirs.context as usize];
                my_context == their_context && mine.op == theirs.op
            });
        if !same_ops {
            return false;
        }
        for row in 0..usize::from(a.bounds.height) {
            let y = a.bounds.y + u16::try_from(row).unwrap_or(u16::MAX);
            let runs = &a.cover_runs[a.cover_rows[row] as usize..a.cover_rows[row + 1] as usize];
            for run in runs {
                let start = crate::geometry::Point::new(run.start, y);
                if !a.raster.same_run(&b.raster, start, run.end - run.start) {
                    return false;
                }
            }
        }
        true
    }

    /// Whether `other` records exactly the paint `self` does, every operation included: what
    /// [`Self::same_paint`] compares, and every operation with its context, so any replay path
    /// (the cells, the operations, a resampled draw) draws the two alike.
    pub(crate) fn same_recording(&self, other: &Self) -> bool {
        if self.same(other) {
            return true;
        }
        let (a, b) = (self.inner(), other.inner());
        a.cells_only == b.cells_only
            && a.ops.len() == b.ops.len()
            && a.contexts == b.contexts
            && a.ops == b.ops
            && self.same_paint(other)
    }

    /// The local rectangle the picture covers; nothing it painted lies outside.
    #[must_use]
    pub fn bounds(&self) -> Rect {
        self.0.bounds
    }

    /// The size of [`Self::bounds`].
    #[must_use]
    pub fn size(&self) -> Size {
        self.0.bounds.size()
    }

    /// The identity it was recorded for, if any.
    #[must_use]
    pub fn identity(&self) -> Option<&PictureIdentity> {
        self.0.identity.as_ref()
    }

    /// Whether `self` and `other` are the same recording (clones of one picture).
    #[must_use]
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// The final cells over [`Self::bounds`], as the paint left them over blank cells. Cells it
    /// never wrote are blank here and transparent when it is drawn.
    #[must_use]
    pub fn buffer(&self) -> &Buffer {
        &self.0.raster
    }

    /// How the cell at local `point` covers what is under it when the picture is drawn;
    /// [`PictureCellCoverage::Transparent`] outside the bounds.
    #[must_use]
    pub fn coverage_at(&self, point: crate::geometry::Point) -> PictureCellCoverage {
        if !self.0.bounds.contains(point) {
            return PictureCellCoverage::Transparent;
        }
        match self.coverage(point.x, point.y) {
            Coverage::Transparent => PictureCellCoverage::Transparent,
            Coverage::Opaque => PictureCellCoverage::Opaque,
            Coverage::Overlay => PictureCellCoverage::DrawnOver,
            Coverage::Restyle => PictureCellCoverage::Restyled,
            Coverage::Dependent => PictureCellCoverage::Dependent,
        }
    }

    /// The coverage of the local cell `(x, y)` (transparent outside the rows).
    pub(crate) fn coverage(&self, x: u16, y: u16) -> Coverage {
        let inner = self.inner();
        let row = usize::from(y.saturating_sub(inner.bounds.y));
        let (Some(start), Some(end)) = (inner.cover_rows.get(row), inner.cover_rows.get(row + 1))
        else {
            return Coverage::Transparent;
        };
        let runs = &inner.cover_runs[*start as usize..*end as usize];
        let index = runs.partition_point(|run| run.end <= x);
        runs.get(index)
            .filter(|run| run.start <= x)
            .map_or(Coverage::Transparent, |run| run.coverage)
    }

    /// How many paint operations it recorded.
    #[must_use]
    pub fn operations(&self) -> usize {
        self.0.ops.len()
    }

    /// The bytes it holds (estimated), as charged against its [`PictureBudget`].
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.0.bytes
    }

    /// Why it replays through its operations, or `None` when its cells can be copied.
    #[must_use]
    pub fn cell_replay_blocker(&self) -> Option<CellReplayBlocker> {
        self.0.blocker
    }

    /// The cursor the paint requested, in local coordinates.
    #[must_use]
    pub fn cursor(&self) -> Option<Cursor> {
        self.0.channels.cursor
    }

    /// The hit regions it registered, clipped to its bounds.
    #[must_use]
    pub fn hits(&self) -> &HitMap {
        &self.0.channels.hits
    }

    /// The focus scope it selected last.
    #[must_use]
    pub fn focus_scope(&self) -> Option<&FocusScopeId> {
        self.0.channels.focus_scope.as_ref()
    }

    /// Its semantic regions.
    #[must_use]
    pub fn semantics(&self) -> &SemanticScene {
        &self.0.channels.semantics
    }

    /// Its selection scopes and content (text runs kept as runs).
    #[must_use]
    pub fn selection(&self) -> &SelectionScene {
        &self.0.channels.selection
    }

    /// Its image contributions, in paint order.
    #[must_use]
    pub fn images(&self) -> &[ImageContribution] {
        &self.0.channels.images
    }

    /// Its opaque rectangles, each with the number of images painted before it.
    #[must_use]
    pub fn occlusions(&self) -> &[(usize, Rect)] {
        &self.0.channels.occlusions
    }

    /// Whether it declared its images the complete image set.
    #[must_use]
    pub fn images_declared(&self) -> bool {
        self.0.channels.images_declared
    }

    /// The hyperlinks its cells name.
    #[must_use]
    pub fn links(&self) -> &crate::link::LinkTable {
        &self.0.channels.links
    }

    /// The damage it reported, in paint order.
    #[must_use]
    pub fn damage(&self) -> &[Rect] {
        &self.0.channels.damage
    }

    /// The scroll hints it reported, largest first.
    #[must_use]
    pub fn scroll_hints(&self) -> &[(Rect, i64)] {
        &self.0.channels.scroll_hints
    }

    /// The cell moves it painted.
    #[must_use]
    pub fn moves(&self) -> &[(Rect, i64)] {
        &self.0.channels.moves
    }

    /// Its metadata-availability declarations.
    #[must_use]
    pub fn metadata_availability(&self) -> &[SurfaceMetadataAvailability] {
        &self.0.channels.metadata_availability
    }
}

/// How to record a picture: its bounds, budget, identity and environment.
#[derive(Debug, Clone)]
pub struct PictureRecording {
    bounds: Rect,
    budget: PictureBudget,
    identity: Option<PictureIdentity>,
    clock: Option<crate::clock::PresentationClock>,
    inherited_style: Style,
    cells_only: bool,
    picture_capabilities: crate::native_picture::PictureCapabilities,
}

impl PictureRecording {
    /// Record a paint clipped to the local rectangle `bounds`, with the default budget, no
    /// identity, no presentation clock and no inherited style.
    #[must_use]
    pub const fn new(bounds: Rect) -> Self {
        Self {
            bounds,
            budget: PictureBudget::DEFAULT,
            identity: None,
            clock: None,
            inherited_style: Style::new(),
            cells_only: false,
            picture_capabilities: crate::native_picture::PictureCapabilities::CELLS_ONLY,
        }
    }

    /// Keep only what the cells path replays: the cells, their coverage, the write runs and the
    /// metadata operations, not the operations that only write cells. Such a picture is drawn
    /// only with [`crate::paint::PaintCx::draw_picture_cells`], by a caller that paints the
    /// subtree itself when that declines; it costs about a third of a full recording's memory
    /// and is never handed out (a picture drawn into a recording frame is recorded as itself, and
    /// its replay may need the operations).
    #[must_use]
    pub(crate) const fn cells_only(mut self) -> Self {
        self.cells_only = true;
        self
    }

    /// Record within `budget`.
    #[must_use]
    pub const fn budget(mut self, budget: PictureBudget) -> Self {
        self.budget = budget;
        self
    }

    /// Record the picture for `identity`.
    #[must_use]
    pub fn identity(mut self, identity: PictureIdentity) -> Self {
        self.identity = Some(identity);
        self
    }

    /// Paint with this presentation clock.
    #[must_use]
    pub const fn clock(mut self, clock: Option<crate::clock::PresentationClock>) -> Self {
        self.clock = clock;
        self
    }

    /// Paint with `style` inherited.
    #[must_use]
    pub const fn inherited_style(mut self, style: Style) -> Self {
        self.inherited_style = style;
        self
    }

    /// Paint for a presenter declaring `capabilities`: projected draws they cover are recorded
    /// as native draws ([`crate::native_picture`]), staged again wherever the picture is drawn.
    #[must_use]
    pub const fn picture_capabilities(
        mut self,
        capabilities: crate::native_picture::PictureCapabilities,
    ) -> Self {
        self.picture_capabilities = capabilities;
        self
    }

    /// Record `paint`, which paints in the picture's local coordinates.
    ///
    /// # Errors
    /// Returns a [`PictureError`] when the recording does not fit its budget.
    pub fn record(self, paint: impl FnOnce(&mut PaintCx<'_, '_>)) -> Result<Picture, PictureError> {
        self.record_noting_reads(paint).0
    }

    /// [`Self::record`], and which frame state the paint read ([`crate::frame::READ_CLOCK`] and
    /// kin; nothing when the recording did not fit its budget and nothing was painted).
    pub(crate) fn record_noting_reads(
        self,
        paint: impl FnOnce(&mut PaintCx<'_, '_>),
    ) -> (Result<Picture, PictureError>, u8) {
        let cells = usize::from(self.bounds.width) * usize::from(self.bounds.height);
        if cells > self.budget.max_cells {
            let error = PictureError::TooManyCells {
                cells,
                max: self.budget.max_cells,
            };
            return (Err(error), 0);
        }
        if Recorder::base_bytes(cells) > self.budget.max_bytes {
            // Nothing recorded would fit: do not paint at all.
            let error = PictureError::TooManyBytes {
                max: self.budget.max_bytes,
            };
            return (Err(error), 0);
        }
        let mut buffer = Buffer::empty(self.bounds);
        let (recorder, channels, reads) = {
            let mut frame = Frame::new(&mut buffer);
            frame.set_clock(self.clock);
            frame.set_picture_capabilities(self.picture_capabilities);
            let mut recorder = Recorder::new(self.bounds, self.budget);
            if self.cells_only {
                recorder.cells_only();
            }
            frame.start_recording(recorder);
            if !self.bounds.is_empty() {
                PaintCx::new(&mut frame).with_inherited_style(self.inherited_style, paint);
            }
            let reads = frame.take_reads();
            let (recorder, channels) = frame.finish_recording();
            (recorder, channels, reads)
        };
        let Some(recorder) = recorder else {
            unreachable!("the scratch frame records until finished");
        };
        (recorder.finish(buffer, channels, self.identity), reads)
    }

    /// Lay `component` out to fill the bounds exactly and record its paint there, for its layout
    /// identity and paint revision unless an identity was given.
    ///
    /// # Errors
    /// Returns a [`PictureError`] when the recording does not fit its budget.
    pub fn record_component(
        self,
        component: &(impl Component + ?Sized),
    ) -> Result<Picture, PictureError> {
        let layout = self.layout_component(component);
        self.record_laid_out(component, &layout).0
    }

    /// `component` laid out to fill the bounds exactly, with this recording's clock.
    pub(crate) fn layout_component(&self, component: &(impl Component + ?Sized)) -> LayoutNode {
        let mut layout_cx = self.clock.map_or_else(LayoutCx::new, LayoutCx::with_clock);
        component.layout(Constraints::tight(self.bounds.size()), &mut layout_cx)
    }

    /// [`Self::record_component`] for `component` laid out to `layout` (by
    /// [`Self::layout_component`]), with the frame state its paint read.
    pub(crate) fn record_laid_out(
        mut self,
        component: &(impl Component + ?Sized),
        layout: &LayoutNode,
    ) -> (Result<Picture, PictureError>, u8) {
        let bounds = self.bounds;
        if self.identity.is_none() {
            self.identity = Some(PictureIdentity {
                id: layout.id.clone(),
                paint_revision: component.revision().paint,
            });
        }
        self.record_noting_reads(|cx| {
            cx.with_child(
                i32::from(bounds.x),
                i64::from(bounds.y),
                LocalRect::new(0, 0, bounds.width, bounds.height),
                |cx| component.paint(layout, cx),
            );
        })
    }
}

#[cfg(test)]
mod tests;
