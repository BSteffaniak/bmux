use bmux_attach_layout_protocol::{AttachInputModeState, AttachMouseProtocolState};
use bmux_plugin::{ExtensionRect, RenderExtensionLayer, TerminalGraphicFill, TerminalRgba};
use bmux_terminal_grid::{GridLimits, PhysicalRow, TerminalGridStream, TerminalProtocolTracker};
use std::collections::BTreeMap;
use std::time::Duration;
// simulation-safe: times the caller gives
use std::time::Instant;
use switchy_thread::sync::Mutex;

/// How long a pane's synchronized update (DEC mode 2026) may hold its last finished frame.
///
/// After it, what the application has drawn is shown anyway, so one that never ends an update
/// cannot freeze its pane. Ghostty waits as long (its `sync_reset_ms`, restarted as each update
/// begins): applications draw large frames over hundreds of milliseconds (agy writes one in
/// kilobyte pieces about 16 ms apart), and a shorter bound shows them half drawn.
pub const SYNC_UPDATE_TIMEOUT: Duration = Duration::from_secs(1);

/// How long a run of synchronized updates, each beginning as the last finished, may hold a frame.
///
/// After it, what the application has drawn is shown anyway: one that finishes frames but is
/// always inside the next when the client looks still gets drawn.
pub const SYNC_UPDATE_RUN_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a pane's open synchronized update holds its frame back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SyncUpdateHold {
    /// Until it ends (set without a time, as from a snapshot).
    #[default]
    Untimed,
    /// Until [`SYNC_UPDATE_TIMEOUT`] after it began (or [`SYNC_UPDATE_RUN_TIMEOUT`] after the
    /// run of updates it continues began), when the client expires it.
    Since(Instant),
    /// No longer: it outlived its bound.
    Expired,
}
use switchy_uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneRect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AttachCursorState {
    pub x: u16,
    pub y: u16,
    pub visible: bool,
    /// The shape and color the pane's program asked for.
    pub style: bmux_tui::frame::CursorStyle,
}

/// The cursor style a pane's program set (`DECSCUSR`, `OSC 12`), as frames draw it.
#[must_use]
pub fn cursor_style(
    appearance: bmux_terminal_grid::CursorAppearance,
) -> bmux_tui::frame::CursorStyle {
    bmux_tui::frame::CursorStyle {
        color: appearance.color,
        ..bmux_tui::frame::CursorStyle::default().with_decscusr(u16::from(appearance.shape))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttachScrollbackCursor {
    pub row: usize,
    pub col: usize,
}

/// A position in a pane's scrollback, addressed by absolute history line.
///
/// `line` counts rows from the very first row ever scrolled into this pane's
/// history, in the numbering established by
/// [`bmux_terminal_grid::TerminalGrid::total_scrolled_rows`]. It is therefore
/// stable while the view scrolls and while new output arrives, which is what
/// makes it usable as a selection endpoint. Converting to and from a viewport
/// row always goes through [`ScrollbackViewportBase`]; never add a scrollback
/// offset to a viewport row directly, because those two axes count in opposite
/// directions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct AttachScrollbackPosition {
    pub line: u64,
    pub col: usize,
}

/// Mapping between absolute history lines and viewport rows for one rendered
/// pane window.
///
/// `top_line` is the absolute history line drawn on the window's first row.
/// Both the renderer's selection highlight and the copy path must derive their
/// row identity from the same base, or they will disagree about what is
/// selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollbackViewportBase {
    top_line: u64,
}

impl ScrollbackViewportBase {
    /// Base for a window showing `scrollback_offset` rows back from the live
    /// bottom of a grid that has scrolled `total_scrolled_rows` rows into
    /// history.
    #[must_use]
    pub fn from_scrolled_rows(total_scrolled_rows: u64, scrollback_offset: usize) -> Self {
        Self {
            top_line: total_scrolled_rows
                .saturating_sub(u64::try_from(scrollback_offset).unwrap_or(u64::MAX)),
        }
    }

    /// Absolute history line drawn on the window's first row.
    #[must_use]
    pub const fn top_line(self) -> u64 {
        self.top_line
    }

    /// Absolute history line drawn on viewport row `row`.
    #[must_use]
    pub fn line_for_viewport_row(self, row: usize) -> u64 {
        self.top_line
            .saturating_add(u64::try_from(row).unwrap_or(u64::MAX))
    }

    /// Viewport row drawing absolute history line `line`, if it is within
    /// `height` rows of this window's top.
    #[must_use]
    pub fn viewport_row_for_line(self, line: u64, height: usize) -> Option<usize> {
        if line < self.top_line {
            return None;
        }
        let row = usize::try_from(line.saturating_sub(self.top_line)).ok()?;
        (row < height).then_some(row)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollbackCapture {
    pub identity: Uuid,
    pub lines: u64,
    pub truncated: bool,
    pub width: u16,
    pub height: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollbackPin {
    pub capture: Option<ScrollbackCapture>,
    pub pin_id: u64,
    pub total_scrolled_rows: u64,
    pub max_scrollback_offset: usize,
    pub stream_end: u64,
    pub created_epoch_secs: u64,
}

/// What a selection takes between its two ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SelectionShape {
    /// Everything written from one end to the other.
    #[default]
    Characters,
    /// Whole rows.
    Lines,
    /// The same columns of every row.
    Block,
}

/// A stretch of a row where a search found its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchMark {
    /// Absolute history line, in the numbering of the rows shown.
    pub line: u64,
    pub start_col: usize,
    /// The column after the last.
    pub end_col: usize,
    /// The match the cursor is on.
    pub current: bool,
}

/// Per-pane scrollback view position.
///
/// Scrollback history itself is owned by the server (the pane-runtime
/// plugin's `TerminalGrid`); this type only records *where* one client is
/// looking into that history for one pane. The presence of an entry in
/// [`PaneScrollbackViews`] is what makes a pane "in scrollback" — there is
/// deliberately no separate active flag, so the state cannot follow focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneScrollbackView {
    /// Rows scrolled back from the live viewport bottom.
    pub offset: usize,
    /// Viewport-relative selection/navigation cursor.
    pub cursor: AttachScrollbackCursor,
    /// Selection anchor as an absolute history line, when selecting.
    pub selection_anchor: Option<AttachScrollbackPosition>,
    pub selection_shape: SelectionShape,
    /// Logical endpoint and its last physical projection. The physical value
    /// detects selection replacement by input handlers; identity survives eviction
    /// from the bounded display window.
    pub captured_selection: Option<(CapturedHistoryAnchor, AttachScrollbackPosition)>,
    /// Immutable server-side history pin when this pane uses frozen scrollback.
    pub pin: Option<ScrollbackPin>,
    /// The mouse opened this view, by selecting or the wheel: while it shows the live screen,
    /// the pane still takes input.
    pub opened_by_mouse: bool,
}

impl PaneScrollbackView {
    /// Absolute history position of this view's cursor, in `base`'s numbering.
    #[must_use]
    pub fn cursor_position(&self, base: ScrollbackViewportBase) -> AttachScrollbackPosition {
        AttachScrollbackPosition {
            line: base.line_for_viewport_row(self.cursor.row),
            col: self.cursor.col,
        }
    }

    /// Ordered selection bounds, when a selection anchor is set: the first and the last cell, or
    /// for a [`SelectionShape::Block`] the block's upper left and lower right one.
    #[must_use]
    pub fn selection_bounds(
        &self,
        base: ScrollbackViewportBase,
    ) -> Option<(AttachScrollbackPosition, AttachScrollbackPosition)> {
        let anchor = self.selection_anchor?;
        let head = self.cursor_position(base);
        let (mut start, mut end) = if anchor <= head {
            (anchor, head)
        } else {
            (head, anchor)
        };
        match self.selection_shape {
            SelectionShape::Characters => {}
            SelectionShape::Lines => (start.col, end.col) = (0, usize::MAX),
            SelectionShape::Block => {
                (start.col, end.col) = (start.col.min(end.col), start.col.max(end.col));
            }
        }
        Some((start, end))
    }

    /// Shift the selection anchor into a new line numbering.
    ///
    /// Used when the base a selection was created against is replaced by a
    /// different one (for example when the first server scrollback window
    /// arrives for a pane whose local grid started counting from zero).
    pub fn rebase_selection_anchor(
        &mut self,
        from: ScrollbackViewportBase,
        to: ScrollbackViewportBase,
    ) {
        if from == to {
            return;
        }
        if let Some(anchor) = self.selection_anchor.as_mut() {
            anchor.line = if anchor.line >= from.top_line() {
                to.top_line().saturating_add(anchor.line - from.top_line())
            } else {
                to.top_line().saturating_sub(from.top_line() - anchor.line)
            };
        }
    }
}

/// Scrollback view positions keyed by pane id.
///
/// A pane is in scrollback if and only if it has an entry here.
pub type PaneScrollbackViews = BTreeMap<Uuid, PaneScrollbackView>;

/// Surface/layer/capabilities key for retained extension layer snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExtensionRetainedLayerCacheKey {
    pub surface_id: Uuid,
    pub layer: RenderExtensionLayer,
    pub capabilities_key: u64,
}

/// The retained scene of one extension layer last emitted on a surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionRetainedLayerCacheEntry {
    pub surface_id: Uuid,
    pub layer: RenderExtensionLayer,
    /// The extension's scene the snapshot was built from: when the extension answers with the
    /// same allocation again, nothing changed and the snapshot is reused as is.
    pub(crate) scene: Option<std::sync::Arc<bmux_plugin::RenderLayerScene>>,
    pub(crate) snapshot:
        std::sync::Arc<crate::render::extension_retained::ExtensionRetainedLayerSnapshot>,
}

#[derive(Default)]
pub struct PaneLocalZoom {
    /// Keep the authoritative execution replica independent of scene allocation.
    pub preserve_execution_geometry: bool,
    /// A prepared local fragment replaces uniform content paint this frame.
    pub projected: bool,
}

pub struct PaneRenderBuffer {
    pub local_zoom: PaneLocalZoom,
    /// The pane's grid, a leaf replica of the server's: install a new one with
    /// [`Self::set_terminal_grid`].
    pub terminal_grid: TerminalGridStream,
    /// Where the grid is as a replica of the server's (the last frame applied to it).
    pub replica: bmux_terminal_grid::ReplicaCursor,
    pub protocol_tracker: TerminalProtocolTracker,
    /// The host shows the pane's rows as they were last drawn from its grid, at its size: rows
    /// the grid did not change since need not be drawn again. The host's terminal holds what
    /// they show; the renderer keeps no copy.
    pub rows_drawn: bool,
    /// The appearance the drawn rows were resolved with: rows the grid did not change may be
    /// skipped only while it is the same.
    pub drawn_appearance: Option<bmux_appearance::RuntimeAppearance>,
    /// The pane text rules the drawn rows were painted with (their set's key, 0 for none): rows
    /// the grid did not change may be skipped only while it is the same.
    pub drawn_text_rules: u64,
    /// Buffers pane text rules match this pane's rows with, kept from frame to frame.
    pub text_scratch: crate::render::RowTextScratch,
    /// The pane's application is inside a synchronized update (DEC mode 2026) at the end of the
    /// output applied so far: it began a frame and has not finished it.
    pub sync_update_in_progress: bool,
    /// How long the open synchronized update holds the pane's frame back. Rendering reads this,
    /// not the clock: the client expires it ([`Self::expire_sync_update`]).
    pub sync_update_hold: SyncUpdateHold,
    /// When the run of synchronized updates holding the pane began: the first of updates each
    /// beginning before the client saw none open.
    pub sync_update_run_since: Option<Instant>,
    /// How many synchronized updates the pane's program had finished as of its last frame, as
    /// the server counts them.
    pub sync_updates_ended: Option<u64>,
    /// The pane's cursor as of its last drawn (not sync-deferred) live rows, relative to its
    /// content origin (`x` is the column, `y` the row). Recorded whether or not the pane has
    /// focus, and shown in place of the grid's cursor while `sync_update_deferring()` is true,
    /// so mid-redraw cursor jumps do not leak to the host and the cursor follows the pane's
    /// current rect.
    pub last_committed_cursor: Option<AttachCursorState>,
    pub expected_stream_start: Option<u64>,
    /// A caller-owned screen copy, independent of live geometry and history.
    pub retained_screen_copy: bool,
    pub scrollback_window: Option<PaneScrollbackWindow>,
    /// What a search found in the rows the scrollback view shows, in the order of the rows and
    /// their columns.
    pub search_marks: Vec<SearchMark>,
    pub extension_retained_layer_cache: BTreeMap<
        ExtensionRetainedLayerCacheKey,
        BTreeMap<std::sync::Arc<str>, ExtensionRetainedLayerCacheEntry>,
    >,
    pub visual_row_fingerprints: PaneVisualRowFingerprintCache,
}

pub type TerminalGraphicsCache = BTreeMap<u64, TerminalGraphicCacheEntry>;

/// An extension graphic overlay in the frame's image scene: its owner and what it was
/// contributed as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalGraphicCacheEntry {
    pub pane_id: Uuid,
    pub surface_id: Uuid,
    pub source: TerminalGraphicSourceSignature,
    pub placement: TerminalGraphicPlacementSignature,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TerminalGraphicSourceSignature {
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub color: TerminalRgba,
    pub fill: TerminalGraphicFill,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TerminalGraphicPlacementSignature {
    pub cell_rect: ExtensionRect,
    pub z_index: i16,
}

#[derive(Default)]
pub struct PaneVisualRowFingerprintCache {
    inner: Mutex<PaneVisualRowFingerprintState>,
}

#[derive(Default)]
struct PaneVisualRowFingerprintState {
    width: u16,
    height: u16,
    content_revision: Option<u64>,
    rows: Vec<Option<u64>>,
}

impl PaneVisualRowFingerprintCache {
    pub fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            *guard = PaneVisualRowFingerprintState::default();
        }
    }

    pub fn invalidate_rows(&self, reset_rows: bool, content_revision: u64, row_updates: &[u32]) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if reset_rows {
            *guard = PaneVisualRowFingerprintState {
                content_revision: Some(content_revision),
                ..PaneVisualRowFingerprintState::default()
            };
            return;
        }
        guard.content_revision = Some(content_revision);
        for row in row_updates {
            let index = usize::try_from(*row).unwrap_or(usize::MAX);
            if let Some(fingerprint) = guard.rows.get_mut(index) {
                *fingerprint = None;
            }
        }
    }

    pub fn get_or_compute(
        &self,
        width: u16,
        height: u16,
        content_revision: u64,
        row: u16,
        compute: impl FnOnce() -> Option<u64>,
    ) -> Option<u64> {
        if row >= height {
            return None;
        }
        if let Ok(mut guard) = self.inner.lock() {
            guard.ensure_dimensions(width, height, content_revision);
            if let Some(Some(fingerprint)) = guard.rows.get(usize::from(row)) {
                return Some(*fingerprint);
            }
        }

        let fingerprint = compute()?;
        if let Ok(mut guard) = self.inner.lock() {
            guard.ensure_dimensions(width, height, content_revision);
            if let Some(slot) = guard.rows.get_mut(usize::from(row)) {
                *slot = Some(fingerprint);
            }
        }
        Some(fingerprint)
    }
}

impl PaneVisualRowFingerprintState {
    fn ensure_dimensions(&mut self, width: u16, height: u16, content_revision: u64) {
        if self.width == width
            && self.height == height
            && self.content_revision == Some(content_revision)
            && self.rows.len() == usize::from(height)
        {
            return;
        }
        self.width = width;
        self.height = height;
        self.content_revision = Some(content_revision);
        self.rows = vec![None; usize::from(height)];
    }
}

/// A content position within one immutable history capture, independent of width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapturedHistoryAnchor {
    pub capture_id: Uuid,
    pub line_index: u32,
    pub column: usize,
}

pub struct PaneScrollbackWindow {
    /// Complete capture-bound graphics for this exact viewport; never live deltas.
    pub images: Vec<bmux_attach_image_protocol::AttachPaneImage>,
    /// Local projection width, or zero for legacy snapshot windows.
    pub projection_width: usize,
    /// Per-row content origins; empty for legacy physical snapshot windows.
    pub row_anchors: Vec<CapturedHistoryAnchor>,
    /// Where each row begins, as a history search names it. Empty for captures, whose
    /// `row_anchors` say it.
    pub row_places: Vec<bmux_terminal_grid::SearchPlace>,
    /// Palette captured with these rows, independent of live-grid style IDs.
    pub palette: bmux_terminal_grid::StylePalette,
    pub scrollback_offset: usize,
    pub max_scrollback_offset: usize,
    pub total_scrolled_rows: u64,
    /// The height of the live screen `total_scrolled_rows` and `scrollback_offset` count from:
    /// at another height the same numbers name other rows. Zero for captures, which never change.
    pub screen_rows: usize,
    pub rows: Vec<PhysicalRow>,
}

impl PaneScrollbackWindow {
    /// Resolve selection against this projection, clipping an off-window logical
    /// endpoint by content order rather than its obsolete physical row number.
    #[must_use]
    pub fn selection_bounds(
        &self,
        view: &PaneScrollbackView,
    ) -> Option<(AttachScrollbackPosition, AttachScrollbackPosition)> {
        let base = ScrollbackViewportBase::from_scrolled_rows(
            self.total_scrolled_rows,
            self.scrollback_offset,
        );
        let Some((anchor, last_position)) = view
            .captured_selection
            .filter(|(_, position)| Some(*position) == view.selection_anchor)
        else {
            return view.selection_bounds(base);
        };
        let first = *self.row_anchors.first()?;
        if anchor.capture_id != first.capture_id {
            return None;
        }
        // A block keeps its columns wherever its rows end; the rest is clipped to the window.
        let block = view.selection_shape == SelectionShape::Block;
        let clipped = |line, col| AttachScrollbackPosition {
            line,
            col: if block { last_position.col } else { col },
        };
        let position = self.position_for_anchor(anchor).or_else(|| {
            let key = (anchor.line_index, anchor.column);
            if key < (first.line_index, first.column) {
                Some(clipped(base.top_line(), 0))
            } else {
                let last = *self.row_anchors.last()?;
                let row = self.rows.len().checked_sub(1)?;
                let col = self.rows.get(row)?.cells().len().saturating_sub(1);
                (key > (last.line_index, last.column.saturating_add(col)))
                    .then_some(clipped(base.line_for_viewport_row(row), col))
            }
        })?;
        let mut projected = *view;
        // The saved projection is only a change detector, never a row identity.
        debug_assert_eq!(view.selection_anchor, Some(last_position));
        projected.selection_anchor = Some(position);
        projected.selection_bounds(base)
    }
    /// Locate an anchor in this bounded projection; never clamp missing content.
    #[must_use]
    pub fn position_for_anchor(
        &self,
        anchor: CapturedHistoryAnchor,
    ) -> Option<AttachScrollbackPosition> {
        let base = ScrollbackViewportBase::from_scrolled_rows(
            self.total_scrolled_rows,
            self.scrollback_offset,
        );
        self.row_anchors
            .iter()
            .enumerate()
            .find_map(|(row, origin)| {
                if origin.capture_id != anchor.capture_id || origin.line_index != anchor.line_index
                {
                    return None;
                }
                let col = anchor.column.checked_sub(origin.column)?;
                (self.content_anchor(row, col)? == anchor).then_some(AttachScrollbackPosition {
                    line: base.line_for_viewport_row(row),
                    col,
                })
            })
    }

    /// Preserve visible content endpoints when replacing a frozen projection.
    /// Off-window endpoints retain their existing physical numbering until a
    /// complete capture-wide index is available. Scrolling intentionally keeps
    /// the navigation cursor viewport-relative.
    pub fn remap_view_from(&self, previous: &Self, view: &mut PaneScrollbackView) {
        // Snapshot and logical projections do not share row identity. Until
        // the captured live tail carries logical origins, fail closed rather
        // than highlighting/copying unrelated text with stale physical bounds.
        if self.row_anchors.is_empty() != previous.row_anchors.is_empty() {
            view.captured_selection = None;
            view.selection_anchor = None;
            return;
        }
        let old_base = ScrollbackViewportBase::from_scrolled_rows(
            previous.total_scrolled_rows,
            previous.scrollback_offset,
        );
        if view
            .captured_selection
            .is_some_and(|(_, position)| Some(position) != view.selection_anchor)
        {
            view.captured_selection = None;
        }
        if view.captured_selection.is_none()
            && let Some(position) = view.selection_anchor
            && let Some(row) = position
                .line
                .checked_sub(old_base.top_line())
                .and_then(|row| usize::try_from(row).ok())
            && let Some(anchor) = previous.content_anchor(row, position.col)
        {
            view.captured_selection = Some((anchor, position));
        }
        if let Some((anchor, _)) = view.captured_selection {
            if self
                .row_anchors
                .first()
                .is_some_and(|origin| origin.capture_id != anchor.capture_id)
            {
                view.captured_selection = None;
                view.selection_anchor = None;
            } else if let Some(position) = self.position_for_anchor(anchor) {
                view.selection_anchor = Some(position);
                view.captured_selection = Some((anchor, position));
            }
        }
        if previous.scrollback_offset == self.scrollback_offset
            && let Some(anchor) = previous.content_anchor(view.cursor.row, view.cursor.col)
            && let Some(position) = self.position_for_anchor(anchor)
        {
            let base = ScrollbackViewportBase::from_scrolled_rows(
                self.total_scrolled_rows,
                self.scrollback_offset,
            );
            if let Some(row) = position
                .line
                .checked_sub(base.top_line())
                .and_then(|row| usize::try_from(row).ok())
            {
                view.cursor.row = row;
                view.cursor.col = position.col;
            }
        }
    }

    /// Translate a displayed cell into capture coordinates. Padding and wide
    /// continuation cells are not independent selectable content anchors.
    #[must_use]
    pub fn content_anchor(&self, row: usize, column: usize) -> Option<CapturedHistoryAnchor> {
        let mut anchor = *self.row_anchors.get(row)?;
        let cell = self.rows.get(row)?.cells().get(column)?;
        if cell.is_wide_continuation() {
            return None;
        }
        anchor.column = anchor.column.checked_add(column)?;
        Some(anchor)
    }
}

impl PaneRenderBuffer {
    /// Install `grid` as the pane's grid. A pane buffer is a leaf replica that never relays
    /// frames, so its grid logs no row moves for replicas of its own.
    pub fn set_terminal_grid(&mut self, grid: TerminalGridStream) {
        self.terminal_grid = leaf_replica_grid(grid);
    }

    /// Selection bounds in the same numbering as the currently displayed rows.
    #[must_use]
    pub fn scrollback_selection_bounds(
        &self,
        view: &PaneScrollbackView,
    ) -> Option<(AttachScrollbackPosition, AttachScrollbackPosition)> {
        self.scrollback_window
            .as_ref()
            .filter(|window| !window.row_anchors.is_empty())
            .map_or_else(
                || view.selection_bounds(self.scrollback_viewport_base(Some(view))),
                |window| window.selection_bounds(view),
            )
    }

    /// Use a captured palette only when its window is also the displayed one.
    #[must_use]
    pub fn scrollback_palette(
        &self,
        view: Option<&PaneScrollbackView>,
    ) -> &bmux_terminal_grid::StylePalette {
        self.scrollback_window
            .as_ref()
            .filter(|_| view.is_some())
            .map_or_else(
                || self.terminal_grid.grid().palette(),
                |window| &window.palette,
            )
    }

    /// Rows to draw for this pane, plus the line numbering they are drawn in.
    ///
    /// This is the single source of truth for "what is currently on screen for
    /// this pane". Both the renderer's selection highlight and the selection
    /// copy path must go through it, otherwise they can disagree about which
    /// history line each viewport row holds.
    ///
    /// The last published window remains authoritative while the requested
    /// offset is loading. Its rows, palette, images, and selection coordinates
    /// must move together; substituting local rows would leave historical images
    /// fixed over text from a different viewport. Before the first publication,
    /// use the local grid, with no historical images.
    #[must_use]
    pub fn scrollback_render_window(
        &self,
        view: Option<&PaneScrollbackView>,
        height: usize,
    ) -> (Vec<PhysicalRow>, ScrollbackViewportBase) {
        let grid = self.terminal_grid.grid();
        let offset = view.map_or(0, |view| view.offset);
        self.scrollback_window
            .as_ref()
            .filter(|_| view.is_some())
            .map_or_else(
                || {
                    (
                        grid.display_rows(offset, height),
                        ScrollbackViewportBase::from_scrolled_rows(
                            grid.total_scrolled_rows(),
                            offset,
                        ),
                    )
                },
                |window| {
                    (
                        window.rows.clone(),
                        ScrollbackViewportBase::from_scrolled_rows(
                            window.total_scrolled_rows,
                            window.scrollback_offset,
                        ),
                    )
                },
            )
    }

    /// Line numbering currently on screen for this pane.
    #[must_use]
    pub fn scrollback_viewport_base(
        &self,
        view: Option<&PaneScrollbackView>,
    ) -> ScrollbackViewportBase {
        let grid = self.terminal_grid.grid();
        let offset = view.map_or(0, |view| view.offset);
        self.scrollback_window
            .as_ref()
            .filter(|_| view.is_some())
            .map_or_else(
                || ScrollbackViewportBase::from_scrolled_rows(grid.total_scrolled_rows(), offset),
                |window| {
                    ScrollbackViewportBase::from_scrolled_rows(
                        window.total_scrolled_rows,
                        window.scrollback_offset,
                    )
                },
            )
    }
}

impl PaneRenderBuffer {
    /// Forget that the host shows the pane's rows as drawn, so the next frame that draws the
    /// pane draws every row: after its output failed, after the host was changed some other way,
    /// or when the rows no longer correspond (a resize, an alternate-screen switch).
    pub const fn forget_drawn_rows(&mut self) {
        self.rows_drawn = false;
    }

    /// Note whether a synchronized update is open after the output applied so far.
    pub const fn set_sync_update(&mut self, open: bool, now: Instant) {
        self.note_sync_update(open, false, now);
    }

    /// Note whether a synchronized update is open after the output applied so far, and whether
    /// one finished in it (`finished_one`): an update open now then began after that one, and
    /// holds the frame for its own [`SYNC_UPDATE_TIMEOUT`], not what is left of the last one's.
    pub const fn note_sync_update(&mut self, open: bool, finished_one: bool, now: Instant) {
        if open && (!self.sync_update_in_progress || finished_one) {
            self.sync_update_hold = SyncUpdateHold::Since(now);
            if self.sync_update_run_since.is_none() {
                self.sync_update_run_since = Some(now);
            }
        } else if !open {
            self.sync_update_hold = SyncUpdateHold::Untimed;
            self.sync_update_run_since = None;
        }
        self.sync_update_in_progress = open;
    }

    /// Note a frame's synchronized-update state from the server: whether one is open, and how
    /// many its program has finished (a change since the last frame means one finished).
    pub fn note_frame_sync_update(&mut self, open: bool, finished: u64, now: Instant) {
        let finished_one = self
            .sync_updates_ended
            .replace(finished)
            .is_some_and(|seen| seen != finished);
        self.note_sync_update(open, finished_one, now);
    }

    /// Adopt an authoritative synchronized-update state for a stream position (a snapshot or
    /// hydration chunk), for both the renderer and the parser that follows the stream.
    pub const fn adopt_sync_update(&mut self, open: bool, now: Instant) {
        self.protocol_tracker.set_synchronized_update(open);
        self.set_sync_update(open, now);
    }

    /// Whether the pane's last finished frame stays on screen: a synchronized update is open
    /// and has not expired.
    #[must_use]
    pub const fn sync_update_deferring(&self) -> bool {
        self.sync_update_in_progress && !matches!(self.sync_update_hold, SyncUpdateHold::Expired)
    }

    /// Stop the open synchronized update holding the pane's frame back if it has outlived
    /// [`SYNC_UPDATE_TIMEOUT`] at `now`; whether it just expired.
    pub fn expire_sync_update(&mut self, now: Instant) -> bool {
        let due = self
            .sync_update_deadline()
            .is_some_and(|deadline| deadline <= now);
        if due {
            self.sync_update_hold = SyncUpdateHold::Expired;
        }
        due
    }

    /// When an open synchronized update stops holding the pane's frame back.
    #[must_use]
    pub fn sync_update_deadline(&self) -> Option<Instant> {
        match self.sync_update_hold {
            SyncUpdateHold::Since(since) if self.sync_update_in_progress => {
                let deadline = since + SYNC_UPDATE_TIMEOUT;
                Some(
                    self.sync_update_run_since
                        .map_or(deadline, |run| deadline.min(run + SYNC_UPDATE_RUN_TIMEOUT)),
                )
            }
            _ => None,
        }
    }
}

/// `grid` set up as a leaf replica: it logs no row moves, since it never relays frames.
fn leaf_replica_grid(mut grid: TerminalGridStream) -> TerminalGridStream {
    grid.grid_mut().set_record_frame_moves(false);
    grid
}

impl Default for PaneRenderBuffer {
    fn default() -> Self {
        Self {
            local_zoom: PaneLocalZoom::default(),
            terminal_grid: leaf_replica_grid(
                TerminalGridStream::new(80, 24, GridLimits::default())
                    .expect("default pane render grid dimensions are valid"),
            ),
            replica: bmux_terminal_grid::ReplicaCursor::default(),
            protocol_tracker: TerminalProtocolTracker::new(),
            rows_drawn: false,
            drawn_appearance: None,
            drawn_text_rules: 0,
            text_scratch: crate::render::RowTextScratch::default(),
            sync_update_in_progress: false,
            sync_update_hold: SyncUpdateHold::Untimed,
            sync_update_run_since: None,
            sync_updates_ended: None,
            last_committed_cursor: None,
            expected_stream_start: None,
            retained_screen_copy: false,
            scrollback_window: None,
            search_marks: Vec::new(),
            extension_retained_layer_cache: BTreeMap::new(),
            visual_row_fingerprints: PaneVisualRowFingerprintCache::default(),
        }
    }
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct AttachPaneMouseProtocolHints {
    pub mode_hints: BTreeMap<Uuid, AttachMouseProtocolState>,
    pub input_mode_hints: BTreeMap<Uuid, AttachInputModeState>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A pane buffer's grid is a leaf replica however it was installed: it logs no moves, so
    /// any frame written from it is a reset frame.
    #[test]
    fn pane_grids_installed_later_stay_leaf_replicas() {
        let frame_after_a_scroll = |buffer: &mut PaneRenderBuffer| {
            let grid = buffer.terminal_grid.grid_mut();
            let mut bytes = Vec::new();
            let synced = grid
                .write_frame_since(bmux_terminal_grid::ReplicaCursor::default(), 0, &mut bytes)
                .next;
            buffer.terminal_grid.process(b"\x1b[24;1H\r\nscrolled\r\n");
            buffer
                .terminal_grid
                .grid_mut()
                .write_frame_since(synced, 0, &mut bytes)
        };
        let mut buffer = PaneRenderBuffer::default();
        assert!(frame_after_a_scroll(&mut buffer).reset);
        buffer.set_terminal_grid(
            TerminalGridStream::new(40, 6, GridLimits::default()).expect("valid grid"),
        );
        assert!(frame_after_a_scroll(&mut buffer).reset);
    }

    #[test]
    fn captured_window_remaps_selection_and_cursor_across_widths() {
        use bmux_terminal_grid::{GridLimits, TerminalGridStream};
        let capture_id = Uuid::new_v4();
        let window = |width: usize| PaneScrollbackWindow {
            screen_rows: 0,
            images: Vec::new(),
            projection_width: width,
            row_places: Vec::new(),
            row_anchors: (0..6 / width)
                .map(|row| CapturedHistoryAnchor {
                    capture_id,
                    line_index: 0,
                    column: row * width,
                })
                .collect(),
            rows: (0..6 / width)
                .map(|_| {
                    let mut stream = TerminalGridStream::new(
                        u16::try_from(width).unwrap(),
                        1,
                        GridLimits::default(),
                    )
                    .unwrap();
                    stream.process("x".repeat(width).as_bytes());
                    stream.grid().viewport_rows()[0].clone()
                })
                .collect(),
            palette: bmux_terminal_grid::StylePalette::default(),
            scrollback_offset: 1,
            max_scrollback_offset: 10,
            total_scrolled_rows: 10,
        };
        let wide = window(3);
        let narrow = window(2);
        let mut view = PaneScrollbackView {
            captured_selection: None,
            offset: 1,
            cursor: AttachScrollbackCursor { row: 1, col: 2 },
            selection_anchor: Some(AttachScrollbackPosition { line: 10, col: 1 }),
            selection_shape: SelectionShape::Characters,
            pin: None,
            opened_by_mouse: false,
        };
        narrow.remap_view_from(&wide, &mut view);
        assert_eq!(
            view.selection_anchor,
            Some(AttachScrollbackPosition { line: 11, col: 0 })
        );
        assert_eq!(view.cursor, AttachScrollbackCursor { row: 2, col: 1 });
        wide.remap_view_from(&narrow, &mut view);
        assert_eq!(
            view.selection_anchor,
            Some(AttachScrollbackPosition { line: 10, col: 1 })
        );
        assert_eq!(view.cursor, AttachScrollbackCursor { row: 1, col: 2 });
        let mut absent = window(3);
        for origin in &mut absent.row_anchors {
            origin.line_index = 1;
        }
        absent.remap_view_from(&wide, &mut view);
        assert_eq!(view.captured_selection.unwrap().0.line_index, 0);
        assert_eq!(
            absent.selection_bounds(&view).unwrap().0,
            AttachScrollbackPosition { line: 9, col: 0 }
        );
        narrow.remap_view_from(&absent, &mut view);
        assert_eq!(
            view.selection_anchor,
            Some(AttachScrollbackPosition { line: 11, col: 0 })
        );
        // A snapshot transition cannot reuse logical projection row numbers.
        let mut snapshot = window(2);
        snapshot.row_anchors.clear();
        view.selection_anchor = Some(AttachScrollbackPosition { line: 11, col: 0 });
        snapshot.remap_view_from(&narrow, &mut view);
        assert!(view.selection_anchor.is_none());
        assert!(view.captured_selection.is_none());
        view.selection_anchor = Some(AttachScrollbackPosition { line: 10, col: 0 });
        narrow.remap_view_from(&snapshot, &mut view);
        assert!(view.selection_anchor.is_none());
        // Explicitly clearing selection must not resurrect its saved endpoint.
        view.selection_anchor = None;
        wide.remap_view_from(&narrow, &mut view);
        assert!(view.captured_selection.is_none());
        assert!(view.selection_anchor.is_none());
    }

    #[test]
    fn pending_scroll_keeps_displayed_rows_palette_and_coordinates_together() {
        let mut buffer = PaneRenderBuffer::default();
        buffer.terminal_grid.process(b"live");
        let mut captured = TerminalGridStream::new(80, 24, GridLimits::default()).unwrap();
        captured.process(b"captured");
        let rows = captured.grid().viewport_rows();
        buffer.scrollback_window = Some(PaneScrollbackWindow {
            screen_rows: 0,
            images: Vec::new(),
            projection_width: 80,
            row_places: Vec::new(),
            row_anchors: Vec::new(),
            rows: rows.clone(),
            palette: captured.grid().palette().clone(),
            scrollback_offset: 5,
            max_scrollback_offset: 100,
            total_scrolled_rows: 100,
        });
        let mut view = PaneScrollbackView {
            captured_selection: None,
            selection_anchor: None,
            selection_shape: SelectionShape::Characters,
            offset: 5,
            cursor: AttachScrollbackCursor { row: 0, col: 0 },
            pin: None,
            opened_by_mouse: false,
        };
        for requested in [6, 20, 4, 0] {
            view.offset = requested;
            let (displayed, base) = buffer.scrollback_render_window(Some(&view), 24);
            assert_eq!(displayed, rows);
            assert_eq!(base, ScrollbackViewportBase::from_scrolled_rows(100, 5));
            assert_eq!(buffer.scrollback_viewport_base(Some(&view)), base);
            assert!(std::ptr::eq(
                buffer.scrollback_palette(Some(&view)),
                &raw const buffer.scrollback_window.as_ref().unwrap().palette,
            ));
        }
        assert_ne!(buffer.scrollback_render_window(None, 24).0, rows);
    }

    #[test]
    fn selection_rebase_preserves_offsets_on_both_sides_of_viewport() {
        for (line, expected) in [(7, 97), (10, 100), (14, 104)] {
            let mut view = PaneScrollbackView {
                captured_selection: None,
                selection_anchor: Some(AttachScrollbackPosition { line, col: 5 }),
                selection_shape: SelectionShape::Characters,
                offset: 0,
                cursor: AttachScrollbackCursor { row: 0, col: 0 },
                pin: None,
                opened_by_mouse: false,
            };
            view.rebase_selection_anchor(
                ScrollbackViewportBase::from_scrolled_rows(10, 0),
                ScrollbackViewportBase::from_scrolled_rows(100, 0),
            );
            assert_eq!(
                view.selection_anchor,
                Some(AttachScrollbackPosition {
                    line: expected,
                    col: 5,
                })
            );
        }
    }

    #[test]
    fn selection_rebase_saturates_at_history_numbering_bounds() {
        for (line, new_top, expected) in [(0, 2, 0), (20, u64::MAX, u64::MAX)] {
            let mut view = PaneScrollbackView {
                captured_selection: None,
                selection_anchor: Some(AttachScrollbackPosition { line, col: 3 }),
                selection_shape: SelectionShape::Characters,
                offset: 0,
                cursor: AttachScrollbackCursor { row: 0, col: 0 },
                pin: None,
                opened_by_mouse: false,
            };
            view.rebase_selection_anchor(
                ScrollbackViewportBase::from_scrolled_rows(10, 0),
                ScrollbackViewportBase::from_scrolled_rows(new_top, 0),
            );
            assert_eq!(
                view.selection_anchor,
                Some(AttachScrollbackPosition {
                    line: expected,
                    col: 3,
                })
            );
        }
    }

    #[test]
    fn visual_row_fingerprint_cache_reuses_rows_and_invalidates_precisely() {
        let cache = PaneVisualRowFingerprintCache::default();
        let calls = AtomicUsize::new(0);

        let first = cache.get_or_compute(80, 24, 1, 3, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(10)
        });
        let cached = cache.get_or_compute(80, 24, 1, 3, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(11)
        });

        assert_eq!(first, Some(10));
        assert_eq!(cached, Some(10));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        cache.invalidate_rows(false, 2, &[4]);
        let still_cached = cache.get_or_compute(80, 24, 2, 3, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(12)
        });
        assert_eq!(still_cached, Some(10));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        cache.invalidate_rows(false, 3, &[3]);
        let recomputed = cache.get_or_compute(80, 24, 3, 3, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(13)
        });
        assert_eq!(recomputed, Some(13));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn visual_row_fingerprint_cache_recomputes_on_untracked_revision_change() {
        let cache = PaneVisualRowFingerprintCache::default();
        let calls = AtomicUsize::new(0);

        assert_eq!(
            cache.get_or_compute(80, 24, 1, 0, || {
                calls.fetch_add(1, Ordering::SeqCst);
                Some(1)
            }),
            Some(1)
        );
        assert_eq!(
            cache.get_or_compute(80, 24, 2, 0, || {
                calls.fetch_add(1, Ordering::SeqCst);
                Some(2)
            }),
            Some(2)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn visual_row_fingerprint_cache_resets_on_dimension_change() {
        let cache = PaneVisualRowFingerprintCache::default();
        let calls = AtomicUsize::new(0);

        assert_eq!(
            cache.get_or_compute(80, 24, 1, 0, || {
                calls.fetch_add(1, Ordering::SeqCst);
                Some(1)
            }),
            Some(1)
        );
        assert_eq!(
            cache.get_or_compute(81, 24, 1, 0, || {
                calls.fetch_add(1, Ordering::SeqCst);
                Some(2)
            }),
            Some(2)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}

#[cfg(test)]
mod sync_update_tests {
    use super::{PaneRenderBuffer, SYNC_UPDATE_RUN_TIMEOUT, SYNC_UPDATE_TIMEOUT};
    use std::time::{Duration, Instant};

    #[test]
    fn an_open_update_holds_the_frame_until_it_ends_or_times_out() {
        let start = Instant::now();
        let mut buffer = PaneRenderBuffer::default();
        assert!(!buffer.sync_update_deferring());
        buffer.set_sync_update(true, start);
        assert!(!buffer.expire_sync_update(start + Duration::from_millis(10)));
        assert!(buffer.sync_update_deferring());
        assert_eq!(
            buffer.sync_update_deadline(),
            Some(start + SYNC_UPDATE_TIMEOUT)
        );
        // Staying open does not restart the clock; only expiring stops the hold, however much
        // time passes before a render.
        buffer.set_sync_update(true, start + Duration::from_millis(100));
        assert!(buffer.sync_update_deferring());
        assert!(buffer.expire_sync_update(start + SYNC_UPDATE_TIMEOUT));
        assert!(!buffer.sync_update_deferring());
        assert_eq!(buffer.sync_update_deadline(), None, "no further wake");
        assert!(!buffer.expire_sync_update(start + SYNC_UPDATE_TIMEOUT * 2));
        buffer.set_sync_update(false, start + SYNC_UPDATE_TIMEOUT);
        assert!(!buffer.sync_update_deferring());
        assert_eq!(buffer.sync_update_deadline(), None);
        // A fresh update holds again.
        buffer.set_sync_update(true, start + SYNC_UPDATE_TIMEOUT * 3);
        assert!(buffer.sync_update_deferring());
        // A snapshot's state also reaches the parser that follows the stream.
        buffer.adopt_sync_update(true, start);
        assert!(buffer.protocol_tracker.synchronized_update());
    }

    /// An application drawing frame after frame is often inside the next one when the client
    /// looks. Each frame it finished restarts the hold, so the half-drawn next frame is not shown
    /// once the first frame's time is up; a run that never lets the client see none open is
    /// still drawn after [`SYNC_UPDATE_RUN_TIMEOUT`].
    #[test]
    fn each_finished_frame_restarts_the_hold_within_a_bounded_run() {
        let start = Instant::now();
        let step = SYNC_UPDATE_TIMEOUT / 4;
        let at = |steps: u32| start + step * steps;
        let mut buffer = PaneRenderBuffer::default();
        buffer.note_frame_sync_update(true, 0, at(0));
        assert_eq!(
            buffer.sync_update_deadline(),
            Some(at(0) + SYNC_UPDATE_TIMEOUT)
        );
        // Still the same frame: the clock keeps running.
        buffer.note_frame_sync_update(true, 0, at(2));
        assert_eq!(
            buffer.sync_update_deadline(),
            Some(at(0) + SYNC_UPDATE_TIMEOUT)
        );
        // A frame finished and the next began: it gets its own time.
        buffer.note_frame_sync_update(true, 1, at(3));
        assert_eq!(
            buffer.sync_update_deadline(),
            Some(at(3) + SYNC_UPDATE_TIMEOUT)
        );
        assert!(!buffer.expire_sync_update(at(0) + SYNC_UPDATE_TIMEOUT));
        assert!(buffer.sync_update_deferring());
        // An expired hold is restored by the next frame.
        assert!(buffer.expire_sync_update(at(3) + SYNC_UPDATE_TIMEOUT));
        assert!(!buffer.sync_update_deferring());
        buffer.note_frame_sync_update(true, 2, at(8));
        assert!(buffer.sync_update_deferring());
        // Frame after frame, never seen closed: bounded by the run's start.
        let run_end = start + SYNC_UPDATE_RUN_TIMEOUT;
        let mut finished = 2;
        let mut steps = 9;
        while at(steps) < run_end + SYNC_UPDATE_TIMEOUT {
            finished += 1;
            buffer.note_frame_sync_update(true, finished, at(steps));
            assert!(
                buffer.sync_update_deadline() <= Some(run_end),
                "at step {steps}"
            );
            steps += 1;
        }
        assert!(buffer.expire_sync_update(run_end));
        // Seen closed, the run is over: the next update starts a new one.
        buffer.note_frame_sync_update(false, finished + 1, at(steps));
        buffer.note_frame_sync_update(true, finished + 1, at(steps + 1));
        assert_eq!(
            buffer.sync_update_deadline(),
            Some(at(steps + 1) + SYNC_UPDATE_TIMEOUT)
        );
    }

    /// The byte path (chunks the client parses itself) counts finished frames the same way.
    #[test]
    fn the_protocol_tracker_counts_finished_frames() {
        let mut buffer = PaneRenderBuffer::default();
        let start = Instant::now();
        let mut apply = |bytes: &[u8], ms: u64| {
            let _ = buffer.protocol_tracker.process(bytes);
            let open = buffer.protocol_tracker.synchronized_update();
            let finished = buffer.protocol_tracker.synchronized_updates_ended();
            buffer.note_frame_sync_update(open, finished, start + Duration::from_millis(ms));
            buffer.sync_update_deadline()
        };
        assert_eq!(
            apply(b"\x1b[?2026hone", 0),
            Some(start + SYNC_UPDATE_TIMEOUT)
        );
        assert_eq!(
            apply(b" frame\x1b[?2026l\x1b[?2026hnext", 100),
            Some(start + Duration::from_millis(100) + SYNC_UPDATE_TIMEOUT)
        );
        // Bytes that finish no frame keep the clock running.
        assert_eq!(
            apply(b" more", 200),
            Some(start + Duration::from_millis(100) + SYNC_UPDATE_TIMEOUT)
        );
    }
}
