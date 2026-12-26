use crate::reflow::{NarrowWide, project_logical_line, projected_logical_line_row_count};
mod content;
mod frame;
mod saved_cursor;
pub(crate) use saved_cursor::{SavedCursor, SavedCursors};
mod search;
pub use search::{
    SearchChunk, SearchMatch, SearchNumbering, SearchPlace, SearchStep, SearchText,
    screen_row_places,
};

use crate::snapshot::{GridSnapshot, RowSnapshot};
use crate::style::{Color, Hyperlink, LinkId, Style, StyleId, StylePalette, UnderlineStyle};
pub use content::{
    ContentAnchor, ContentBudget, ContentCursor, ContentPosition, ContentProjection,
    ContentRowSource, ContentRows, ContentSelectionRow, ScreenRowSource, ScreenRows,
    ScreenSelectionRow, SelectionCell,
};
pub use frame::{
    CommittedFrameSummary, FrameApplied, FrameApplyError, FrameSummary, ReplicaCursor,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
// A line's memo, locked only around its own read or write.
// simulation-safe: never held across a switch point
use std::sync::{Mutex, OnceLock};
use switchy_error_derive::Error;

/// Limits for retained terminal state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridLimits {
    /// Retained rows above the live viewport.
    pub scrollback_rows: usize,
}

impl Default for GridLimits {
    fn default() -> Self {
        Self {
            scrollback_rows: 10_000,
        }
    }
}

/// Why a bounded logical-history slice stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistorySliceEnd {
    /// More cells remain in this captured logical line.
    Continue,
    /// The captured logical line ends with a hard break.
    HardBreak,
    /// The pending logical line continues into the live screen.
    Open,
}

/// Borrowed history content; offsets count terminal columns, not UTF-8 bytes.
/// Line indices are valid only within the same grid capture and revision.
#[derive(Debug)]
pub struct HistorySlice<'a> {
    /// Borrowed when the line is stored as cells, decoded when history stores it compactly.
    pub cells: std::borrow::Cow<'a, [Cell]>,
    pub next_cell_offset: usize,
    pub end: HistorySliceEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistorySliceError {
    StaleRevision,
    Unavailable,
    InvalidOffset,
    BudgetExhausted,
}

/// Consumer-owned assembly of one captured logical line. The opaque identity
/// belongs to the caller; terminal algorithms do not interpret it.
#[derive(Debug)]
pub struct HistoryLineAssembly {
    identity: u128,
    line_index: usize,
    next_offset: usize,
    cells: Vec<Cell>,
    remaining_bytes: usize,
    retain_trailing_cells: bool,
    prefix_unavailable: bool,
    end: HistorySliceEnd,
}

impl HistoryLineAssembly {
    #[must_use]
    pub const fn new(
        identity: u128,
        line_index: usize,
        max_bytes: usize,
        prefix_unavailable: bool,
    ) -> Self {
        Self {
            identity,
            line_index,
            next_offset: 0,
            cells: Vec::new(),
            remaining_bytes: max_bytes,
            retain_trailing_cells: false,
            prefix_unavailable,
            end: HistorySliceEnd::Continue,
        }
    }

    /// Preserve all admitted cells, including trailing blanks, in projection and
    /// anchor mapping. This does not allocate or extend the admitted content.
    pub const fn retain_trailing_cells(&mut self) {
        self.retain_trailing_cells = true;
    }

    /// Admit and copy an ordered slice. Failure leaves the assembled content and
    /// continuation unchanged; allocation is fallible and text plus cell metadata
    /// is charged before copying. Styles must already use the consumer's palette.
    ///
    /// # Errors
    /// Rejects another capture/line, gaps, overlaps, malformed column counts,
    /// appends after termination, and exhausted allocation/content budgets.
    pub fn append(
        &mut self,
        identity: u128,
        line_index: usize,
        offset: usize,
        slice: &HistorySlice<'_>,
    ) -> Result<(), HistorySliceError> {
        if identity != self.identity {
            return Err(HistorySliceError::StaleRevision);
        }
        if line_index != self.line_index
            || offset != self.next_offset
            || self.end != HistorySliceEnd::Continue
        {
            return Err(HistorySliceError::InvalidOffset);
        }
        let mut next = offset;
        for cell in slice.cells.iter() {
            if !(1..=2).contains(&cell.width()) {
                return Err(HistorySliceError::InvalidOffset);
            }
            next = next
                .checked_add(usize::from(cell.width()))
                .ok_or(HistorySliceError::InvalidOffset)?;
        }
        if next != slice.next_cell_offset
            || (next == offset && slice.end == HistorySliceEnd::Continue)
        {
            return Err(HistorySliceError::InvalidOffset);
        }
        let charged = history_cells_bytes(&slice.cells);
        let remaining = self
            .remaining_bytes
            .checked_sub(charged)
            .ok_or(HistorySliceError::BudgetExhausted)?;
        let copied = try_clone_cells(&slice.cells).ok_or(HistorySliceError::BudgetExhausted)?;
        self.cells
            .try_reserve_exact(copied.len())
            .map_err(|_| HistorySliceError::BudgetExhausted)?;
        self.cells.extend(copied);
        self.next_offset = next;
        self.remaining_bytes = remaining;
        self.end = slice.end;
        Ok(())
    }

    /// Project a bounded physical-row range after complete assembly.
    ///
    /// # Errors
    /// Returns unavailable for unfinished content and budget exhaustion when
    /// selected row allocation exceeds the caller's projection allowance.
    pub fn project(
        &self,
        width: usize,
        range: std::ops::Range<usize>,
        budget: usize,
    ) -> Result<Vec<PhysicalRow>, HistorySliceError> {
        if width == 0 || self.completed().is_none() {
            return Err(HistorySliceError::Unavailable);
        }
        let count = crate::reflow::projected_logical_line_row_count_retained(
            &self.cells,
            width,
            self.retain_trailing_cells,
        );
        let range = range.start.min(count)..range.end.min(count);
        let metadata = (range.end.saturating_sub(range.start))
            .checked_mul(std::mem::size_of::<PhysicalRow>())
            .and_then(|bytes| {
                bytes.checked_add(crate::reflow::projected_cell_storage_retained(
                    &self.cells,
                    width,
                    range.clone(),
                    self.retain_trailing_cells,
                )?)
            })
            .ok_or(HistorySliceError::BudgetExhausted)?;
        let mut remaining = budget
            .checked_sub(metadata)
            .ok_or(HistorySliceError::BudgetExhausted)?;
        crate::reflow::admit_logical_text_retained(
            &self.cells,
            width,
            range.clone(),
            &mut remaining,
            self.retain_trailing_cells,
        )
        .ok_or(HistorySliceError::BudgetExhausted)?;
        let rows = crate::reflow::try_project_logical_line_window_retained(
            &self.cells,
            width,
            range,
            self.retain_trailing_cells,
        )
        .ok_or(HistorySliceError::BudgetExhausted)?;
        let mut output = Vec::new();
        output
            .try_reserve_exact(rows.len())
            .map_err(|_| HistorySliceError::BudgetExhausted)?;
        for mut row in rows {
            if self.end == HistorySliceEnd::Open {
                row.set_wrapped(true);
            }
            output.push(row);
        }
        Ok(output)
    }

    /// Map a presentation row boundary to a stable logical-column anchor.
    #[must_use]
    pub fn column_for_row(&self, width: usize, row: usize) -> Option<usize> {
        self.completed()?;
        crate::reflow::logical_column_for_row_retained(
            &self.cells,
            width,
            row,
            self.retain_trailing_cells,
        )
    }

    /// Map a stable cell-boundary anchor to its row at another width.
    #[must_use]
    pub fn row_for_column(&self, width: usize, column: usize) -> Option<usize> {
        self.completed()?;
        crate::reflow::row_for_logical_column_retained(
            &self.cells,
            width,
            column,
            self.retain_trailing_cells,
        )
    }

    #[must_use]
    pub fn projected_rows(&self, width: usize) -> usize {
        crate::reflow::projected_logical_line_row_count_retained(
            &self.cells,
            width.max(1),
            self.retain_trailing_cells,
        )
    }

    /// Retained cell/text allocations for cache admission. Shared owners may
    /// conservatively charge this more than once; it excludes allocator headers.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.cells.iter().fold(
            std::mem::size_of::<Self>().saturating_add(
                self.cells
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Cell>()),
            ),
            |bytes, cell| bytes.saturating_add(cell.text.capacity()),
        )
    }

    #[must_use]
    pub const fn next_offset(&self) -> usize {
        self.next_offset
    }

    #[must_use]
    pub const fn prefix_unavailable(&self) -> bool {
        self.prefix_unavailable
    }

    /// Only a terminated line is available for presentation. An Open ending
    /// still continues into the live screen and must not become a hard break.
    #[must_use]
    pub fn completed(&self) -> Option<(&[Cell], HistorySliceEnd)> {
        (self.end != HistorySliceEnd::Continue).then_some((&self.cells, self.end))
    }
}

/// Terminal grid mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridMode {
    Main,
    Alternate,
}

/// Bounded row window requested from a terminal grid projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridRowWindow {
    pub scrollback_offset: usize,
    pub rows: usize,
}

/// Rows projected for a bounded display window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedRows {
    pub rows: Vec<PhysicalRow>,
    pub has_more_above: bool,
}

/// Grid cursor in viewport-relative coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cursor {
    pub row: usize,
    pub col: usize,
    pub visible: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseProtocolMode {
    #[default]
    None,
    Press,
    PressRelease,
    ButtonMotion,
    AnyMotion,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseProtocolEncoding {
    #[default]
    Default,
    Utf8,
    Sgr,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "protocol modes mirror independent DEC/private terminal toggles for stable snapshot encoding"
)]
pub struct ProtocolState {
    /// Independent main/alternate OSC 22 stacks, including unset top entries.
    #[serde(default)]
    pub pointer_shapes: bmux_terminal_protocol::pointer_shape::PointerShapeState,
    /// Independent main/alternate kitty keyboard flag stacks (`CSI > u`, `CSI < u`, `CSI = u`).
    /// Not serialized with the rest: frames encode the protocol state positionally, so they
    /// carry it in a section of their own, and snapshots in a field of their own
    /// ([`crate::GridSnapshot::keyboard_modes`]), both absent while it is empty.
    #[serde(skip)]
    pub keyboard_modes: bmux_terminal_protocol::keyboard_mode::KeyboardModeState,
    /// Whether the program asked to be told when it gains and loses focus (mode 1004). Not
    /// serialized with the rest, as `keyboard_modes`: frames carry it as a flag, and snapshots in
    /// a field of their own ([`crate::GridSnapshot::focus_events`]).
    #[serde(skip)]
    pub focus_events: bool,
    /// Whether the program turned off mode 1007, which is on by default: while it is on, the
    /// wheel sends cursor keys to a program on the alternate screen that does not take the mouse.
    /// Kept as `focus_events` is.
    #[serde(skip)]
    pub alternate_scroll_off: bool,
    #[serde(default)]
    pub mouse_x10: bool,
    #[serde(default)]
    pub mouse_press_release: bool,
    #[serde(default)]
    pub mouse_button_motion: bool,
    #[serde(default)]
    pub mouse_any_motion: bool,
    #[serde(default)]
    pub mouse_utf8: bool,
    #[serde(default)]
    pub mouse_sgr: bool,
    #[serde(default)]
    pub mouse_urxvt: bool,
    #[serde(default)]
    pub application_cursor: bool,
    #[serde(default)]
    pub application_keypad: bool,
    #[serde(default)]
    pub bracketed_paste: bool,
}

/// How a program asked for the cursor to be drawn: its `DECSCUSR` (`CSI Ps SP q`) shape and
/// blinking, and its `OSC 12` color.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CursorAppearance {
    /// The `DECSCUSR` parameter: 0 for the terminal's default, 1/2 blinking/steady block,
    /// 3/4 underline, 5/6 bar.
    pub shape: u8,
    /// The cursor color as RGB; `None` for the terminal's.
    pub color: Option<[u8; 3]>,
}

impl CursorAppearance {
    /// Whether the program left the cursor as the terminal draws it.
    #[must_use]
    pub const fn is_default(&self) -> bool {
        self.shape == 0 && self.color.is_none()
    }
}

impl ProtocolState {
    #[must_use]
    pub const fn mouse_mode(self) -> MouseProtocolMode {
        if self.mouse_any_motion {
            MouseProtocolMode::AnyMotion
        } else if self.mouse_button_motion {
            MouseProtocolMode::ButtonMotion
        } else if self.mouse_press_release {
            MouseProtocolMode::PressRelease
        } else if self.mouse_x10 {
            MouseProtocolMode::Press
        } else {
            MouseProtocolMode::None
        }
    }

    #[must_use]
    pub const fn mouse_encoding(self) -> MouseProtocolEncoding {
        if self.mouse_sgr || self.mouse_urxvt {
            MouseProtocolEncoding::Sgr
        } else if self.mouse_utf8 {
            MouseProtocolEncoding::Utf8
        } else {
            MouseProtocolEncoding::Default
        }
    }
}

/// Bytes of cell text stored inline, without allocating.
/// Text bytes a cell holds inline: with the length and the variant tag, the text is 16 bytes,
/// and a cell 24.
const INLINE_CELL_TEXT: usize = 14;

/// Text of one cell. Nearly always one character, so short text is stored inline: printing
/// does not allocate per cell. Longer grapheme clusters are stored on the heap.
#[derive(Clone)]
enum CellText {
    Inline {
        len: u8,
        bytes: [u8; INLINE_CELL_TEXT],
    },
    /// Text too long to hold inline (long grapheme clusters, rare): boxed so the variant is one
    /// pointer. A `String`, not a `Box<str>`, so appending to a long cluster (a stream of
    /// combining marks) grows amortized instead of copying the whole cluster per mark.
    // The box is deliberate: an unboxed `String` (three words) would widen every cell.
    #[allow(clippy::box_collection)]
    Heap(Box<String>),
}

impl CellText {
    const fn empty() -> Self {
        Self::Inline {
            len: 0,
            bytes: [0; INLINE_CELL_TEXT],
        }
    }

    /// One ASCII byte, written without a copy call (most cells).
    const fn ascii(byte: u8) -> Self {
        debug_assert!(byte.is_ascii());
        let mut bytes = [0; INLINE_CELL_TEXT];
        bytes[0] = byte;
        Self::Inline { len: 1, bytes }
    }

    fn from_str(text: &str) -> Self {
        if let [byte] = text.as_bytes() {
            return Self::ascii(*byte);
        }
        let mut stored = Self::empty();
        if !stored.push_str(text) {
            stored = Self::Heap(Box::new(text.to_owned()));
        }
        stored
    }

    fn from_char(ch: char) -> Self {
        if let Ok(byte) = u8::try_from(ch)
            && byte.is_ascii()
        {
            return Self::ascii(byte);
        }
        let mut bytes = [0; INLINE_CELL_TEXT];
        // At most four bytes, so the length always fits.
        let len = u8::try_from(ch.encode_utf8(&mut bytes).len()).unwrap_or(0);
        Self::Inline { len, bytes }
    }

    /// `text`, inline when it fits, otherwise keeping its allocation.
    fn from_string(text: String) -> Self {
        let mut stored = Self::empty();
        if stored.push_str(&text) {
            stored
        } else {
            Self::Heap(Box::new(text))
        }
    }

    /// A copy, or `None` when its heap storage cannot be allocated.
    fn try_clone(&self) -> Option<Self> {
        match self {
            Self::Inline { len, bytes } => Some(Self::Inline {
                len: *len,
                bytes: *bytes,
            }),
            Self::Heap(text) => {
                let mut copy = String::new();
                copy.try_reserve_exact(text.len()).ok()?;
                copy.push_str(text);
                Some(Self::Heap(Box::new(copy)))
            }
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Inline { len, bytes } => {
                let bytes = &bytes[..usize::from(*len)];
                debug_assert!(std::str::from_utf8(bytes).is_ok());
                // SAFETY: inline bytes are only written by `push_str`, which copies whole
                // `&str`s end to end, so the first `len` bytes are always valid UTF-8.
                unsafe { std::str::from_utf8_unchecked(bytes) }
            }
            Self::Heap(text) => text,
        }
    }

    fn len(&self) -> usize {
        self.as_str().len()
    }

    /// Heap bytes held; inline text lives in the cell itself.
    fn capacity(&self) -> usize {
        match self {
            Self::Inline { .. } => 0,
            Self::Heap(text) => std::mem::size_of::<String>() + text.capacity(),
        }
    }

    /// Append `text` inline; `false` (unchanged) when it does not fit.
    fn push_str(&mut self, text: &str) -> bool {
        match self {
            Self::Inline { len, bytes } => {
                let start = usize::from(*len);
                let end = start + text.len();
                if end > INLINE_CELL_TEXT {
                    return false;
                }
                bytes[start..end].copy_from_slice(text.as_bytes());
                *len = u8::try_from(end).unwrap_or(u8::MAX);
                true
            }
            Self::Heap(stored) => {
                stored.push_str(text);
                true
            }
        }
    }

    fn push(&mut self, ch: char) {
        let mut buffer = [0; 4];
        let text = ch.encode_utf8(&mut buffer);
        if !self.push_str(text) {
            let mut heap = String::with_capacity(self.len() + text.len());
            heap.push_str(self.as_str());
            heap.push_str(text);
            *self = Self::Heap(Box::new(heap));
        }
    }

    /// Hold the text on the heap, however short.
    #[cfg(test)]
    fn move_to_heap(&mut self) {
        *self = Self::Heap(Box::new(self.as_str().to_owned()));
    }
}

impl PartialEq for CellText {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for CellText {}

impl std::fmt::Debug for CellText {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), formatter)
    }
}

/// One display cell. Wide-character spacer cells are represented with
/// `wide_continuation = true` and empty text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    text: CellText,
    style: StyleId,
    width: u8,
    wide_continuation: bool,
}

// Cells are most of a grid's memory traffic: keep them this small.
const _: () = assert!(std::mem::size_of::<Cell>() == 24);

impl Cell {
    #[must_use]
    pub fn new(text: impl Into<String>, style: StyleId, width: u8) -> Self {
        let text = text.into();
        Self::with_text(CellText::from_str(&text), style, width)
    }

    /// A cell holding the one character `ch`, without allocating.
    fn from_char(ch: char, style: StyleId, width: u8) -> Self {
        Self::with_text(CellText::from_char(ch), style, width)
    }

    const fn with_text(text: CellText, style: StyleId, width: u8) -> Self {
        Self {
            text,
            style,
            width: if width == 0 { 1 } else { width },
            wide_continuation: false,
        }
    }

    #[must_use]
    pub const fn spacer(style: StyleId) -> Self {
        Self {
            text: CellText::empty(),
            style,
            width: 0,
            wide_continuation: true,
        }
    }

    #[must_use]
    pub fn blank(style: StyleId) -> Self {
        Self::from_char(' ', style, 1)
    }

    #[must_use]
    pub fn text(&self) -> &str {
        self.text.as_str()
    }

    #[must_use]
    pub const fn style(&self) -> StyleId {
        self.style
    }

    #[must_use]
    pub const fn width(&self) -> u8 {
        self.width
    }

    #[must_use]
    pub const fn is_wide_continuation(&self) -> bool {
        self.wide_continuation
    }

    #[must_use]
    pub fn is_discardable_blank(&self) -> bool {
        self.text.as_str() == " " && self.style == StyleId::DEFAULT && !self.wide_continuation
    }
}

/// What [`PhysicalRow::write_text`] wrote.
struct Written {
    /// The column after the last cell.
    end: usize,
    bytes: usize,
    characters: u64,
}

/// The columns of a character that fills its own cell whatever such character comes before or
/// after it: one that stands apart ([`bmux_unicode_segmentation::stands_apart`]) and is not of zero
/// width. Any other must be joined to the cell before it, or dropped, by
/// [`TerminalGrid::print_char`].
#[inline]
fn lone_width(ch: char) -> Option<u8> {
    if matches!(ch, ' '..='~') {
        return Some(1);
    }
    if !bmux_unicode_segmentation::stands_apart(ch) {
        return None;
    }
    match bmux_cell_geometry::scalar_width(ch) {
        0 => None,
        1 => Some(1),
        _ => Some(2),
    }
}

/// Whether `ch` continues the cluster `text` ends with. Neither is copied when both characters at
/// the boundary stand apart, as nearly all do.
fn joins(text: &str, ch: char) -> bool {
    let apart = bmux_unicode_segmentation::stands_apart;
    if apart(ch) && text.chars().next_back().is_some_and(apart) {
        return false;
    }
    let mut joined = String::with_capacity(text.len() + ch.len_utf8());
    joined.push_str(text);
    joined.push(ch);
    bmux_unicode_segmentation::graphemes(&joined).count() == 1
}

/// One physical terminal row. `wrapped` means this row soft-wraps into the next
/// row and therefore belongs to the same logical line during resize reflow.
#[derive(Debug, Clone)]
pub struct PhysicalRow {
    cells: Vec<Cell>,
    wrapped: bool,
    /// The cells changed since a renderer last took the row's changes (see
    /// [`TerminalGrid::take_viewport_changes`]). A new row starts changed, and the flag moves with
    /// the row when rows scroll.
    changed: bool,
    /// Changed since the grid last sealed its changes for replicas (see [`GridFrame`]).
    fresh: bool,
    /// The epoch the row's last change was sealed into; moves with the row.
    stamp: u64,
}

impl Default for PhysicalRow {
    fn default() -> Self {
        Self {
            cells: Vec::new(),
            wrapped: false,
            changed: true,
            fresh: true,
            stamp: 0,
        }
    }
}

impl PhysicalRow {
    /// Record a change, for the renderer and for replicas.
    const fn mark_changed(&mut self) {
        self.changed = true;
        self.fresh = true;
    }
}

impl PartialEq for PhysicalRow {
    fn eq(&self, other: &Self) -> bool {
        self.cells == other.cells && self.wrapped == other.wrapped
    }
}

impl Eq for PhysicalRow {}

impl PhysicalRow {
    pub(crate) fn allocated_bytes(&self) -> Option<usize> {
        self.cells.iter().try_fold(
            self.cells
                .capacity()
                .checked_mul(std::mem::size_of::<Cell>())?,
            |bytes, cell| bytes.checked_add(cell.text.capacity()),
        )
    }

    pub(crate) fn try_set_projected_cell(
        &mut self,
        col: usize,
        cell: &Cell,
        width: usize,
        narrow: NarrowWide,
    ) -> Option<()> {
        // A two-column glyph cannot be represented on a one-column projection.
        // Clip its glyph rather than publishing a dangling wide leader, unless
        // the projection is a snapshot that must keep it.
        if cell.width == 2 && col + 1 >= width && narrow == NarrowWide::Clip {
            return Some(());
        }
        self.mark_changed();
        let end = col.checked_add(if cell.width == 2 && col + 1 < width {
            2
        } else {
            1
        })?;
        self.cells
            .try_reserve_exact(end.saturating_sub(self.cells.len()))
            .ok()?;
        while self.cells.len() < end {
            // Blank text explicitly; projection can expose gaps after discardable cells have
            // been trimmed.
            self.cells.push(Cell::blank(StyleId::DEFAULT));
        }
        self.cells[col] = Cell {
            text: cell.text.try_clone()?,
            style: cell.style,
            width: cell.width,
            wide_continuation: cell.wide_continuation,
        };
        if end > col + 1 {
            self.cells[col + 1] = Cell::spacer(cell.style);
        }
        self.trim_trailing_blanks();
        Some(())
    }

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Erase the row in place, filled with `style` blanks (none stored for the default style,
    /// whose unwritten columns are implicit), keeping its storage for what is written next.
    pub(crate) fn erase(&mut self, width: usize, style: StyleId) {
        self.cells.clear();
        if style != StyleId::DEFAULT {
            self.cells.resize(width, Cell::blank(style));
        }
        self.wrapped = false;
        self.mark_changed();
    }

    #[must_use]
    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    #[must_use]
    pub const fn wrapped(&self) -> bool {
        self.wrapped
    }

    pub fn set_wrapped(&mut self, wrapped: bool) {
        if self.wrapped != wrapped {
            self.wrapped = wrapped;
            // Nothing a renderer draws changed, but a replica's row must follow.
            self.fresh = true;
        }
    }

    /// Write narrow ASCII cells from `col` in `style`, as one-cell clears and writes of each in
    /// turn do: a wide character the run starts inside or splits at its end is blanked in
    /// `style`, missing columns are filled with blanks, and trailing blanks are trimmed once. A
    /// row that must grow reserves the terminal's `width` at once: rows are reused, so it grows
    /// only once.
    pub(crate) fn write_ascii(&mut self, col: usize, text: &[u8], style: StyleId, width: usize) {
        self.mark_changed();
        let end = col + text.len();
        if col > 0 && self.cells.get(col).is_some_and(Cell::is_wide_continuation) {
            self.cells[col - 1] = Cell::blank(style);
        }
        if self.cells.get(end).is_some_and(Cell::is_wide_continuation) {
            self.cells[end] = Cell::blank(style);
        }
        if self.cells.len() < end {
            if self.cells.capacity() < end {
                self.cells.reserve_exact(width.max(end) - self.cells.len());
            }
            self.cells
                .resize_with(end, || Cell::blank(StyleId::DEFAULT));
        }
        for (cell, &byte) in self.cells[col..end].iter_mut().zip(text) {
            *cell = Cell::with_text(CellText::ascii(byte), style, 1);
        }
        self.trim_trailing_blanks();
    }

    /// Write the characters `text` begins with that have a [`lone_width`] and fit in `width`
    /// columns from `col`, as clearing the cells of each in turn and writing it do (see
    /// [`Self::write_ascii`]).
    fn write_text(&mut self, col: usize, text: &str, style: StyleId, width: usize) -> Written {
        self.mark_changed();
        let mut written = Written {
            end: col,
            bytes: 0,
            characters: 0,
        };
        for ch in text.chars() {
            let Some(columns) = lone_width(ch) else { break };
            let next = written.end + usize::from(columns);
            if next > width {
                break;
            }
            if written.characters == 0 {
                if col > 0 && self.cells.get(col).is_some_and(Cell::is_wide_continuation) {
                    self.cells[col - 1] = Cell::blank(style);
                }
                if self.cells.len() < col {
                    self.cells
                        .resize_with(col, || Cell::blank(StyleId::DEFAULT));
                }
            }
            self.put(
                written.end,
                Cell::with_text(CellText::from_char(ch), style, columns),
                width,
            );
            if columns == 2 {
                self.put(written.end + 1, Cell::spacer(style), width);
            }
            written.end = next;
            written.bytes += ch.len_utf8();
            written.characters += 1;
        }
        if written.characters > 0 {
            if self
                .cells
                .get(written.end)
                .is_some_and(Cell::is_wide_continuation)
            {
                self.cells[written.end] = Cell::blank(style);
            }
            self.trim_trailing_blanks();
        }
        written
    }

    /// Write one cell of a run, at most one past the end. A row that must grow reserves the
    /// terminal's `width` at once.
    #[inline]
    fn put(&mut self, col: usize, cell: Cell, width: usize) {
        if let Some(target) = self.cells.get_mut(col) {
            *target = cell;
            return;
        }
        if self.cells.len() == self.cells.capacity() {
            self.cells
                .reserve_exact(width.max(col + 1) - self.cells.len());
        }
        self.cells.push(cell);
    }

    pub(crate) fn set_cell(&mut self, col: usize, cell: Cell) {
        self.mark_changed();
        // Appending, as printing nearly always is: trailing blanks can only appear if this one
        // is blank.
        if col == self.cells.len() {
            let blank = cell.is_discardable_blank();
            self.cells.push(cell);
            if blank {
                self.trim_trailing_blanks();
            }
            return;
        }
        if self.cells.len() <= col {
            self.cells
                .resize_with(col + 1, || Cell::blank(StyleId::DEFAULT));
        }
        self.cells[col] = cell;
        self.trim_trailing_blanks();
    }

    pub(crate) fn cell_mut(&mut self, col: usize) -> Option<&mut Cell> {
        self.mark_changed();
        self.cells.get_mut(col)
    }

    pub(crate) fn clear_range(&mut self, start: usize, end: usize, style: StyleId) {
        if start >= end {
            return;
        }
        self.mark_changed();
        let start = if self
            .cells
            .get(start)
            .is_some_and(Cell::is_wide_continuation)
        {
            start.saturating_sub(1)
        } else {
            start
        };
        let end = if self.cells.get(end).is_some_and(Cell::is_wide_continuation) {
            end.saturating_add(1)
        } else {
            end
        };
        if style == StyleId::DEFAULT {
            if start >= self.cells.len() {
                return;
            }
            let clamped_end = end.min(self.cells.len());
            for cell in &mut self.cells[start..clamped_end] {
                *cell = Cell::blank(StyleId::DEFAULT);
            }
        } else {
            // A styled erase fill is materialized even past the current row
            // extent, because background color erase must colorize columns that
            // have never been written.
            if self.cells.len() < end {
                self.cells
                    .resize_with(end, || Cell::blank(StyleId::DEFAULT));
            }
            for cell in &mut self.cells[start..end] {
                *cell = Cell::blank(style);
            }
        }
        self.trim_trailing_blanks();
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        self.mark_changed();
        self.cells.truncate(len);
        if self
            .cells
            .last()
            .is_some_and(|cell| cell.width() == 2 && !cell.is_wide_continuation())
        {
            let last = self.cells.len() - 1;
            self.cells[last] = Cell::blank(StyleId::DEFAULT);
        }
        self.trim_trailing_blanks();
    }

    fn trim_trailing_blanks(&mut self) {
        while self.cells.last().is_some_and(Cell::is_discardable_blank) {
            self.cells.pop();
        }
    }

    pub(crate) fn visual_cells(&self, width: usize) -> Vec<Cell> {
        let mut cells = self.cells.clone();
        cells.resize_with(width, || Cell::blank(StyleId::DEFAULT));
        cells
    }
}

#[derive(Debug, Error)]
pub enum TerminalGridError {
    #[error("terminal dimensions must be non-zero")]
    ZeroDimensions,
    #[error("invalid terminal grid snapshot: {0}")]
    InvalidSnapshot(&'static str),
}

/// Scrolls that moved rows from the top of the main screen into history while the rows below the
/// scroll region stayed (see [`TerminalGrid::region_history_scroll`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RegionHistoryScroll {
    /// Rows moved so far, over every such scroll.
    pub rows: u64,
    /// The region's last row in the latest scroll: rows below it did not move.
    pub bottom: usize,
}

/// How a grid's viewport rows moved: what a renderer must do to its copy of the previous frame
/// before redrawing what changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewportScroll {
    /// No row moved.
    #[default]
    None,
    /// Rows `top..=bottom` moved by `rows`, positive toward row `top` (content scrolled up), and
    /// the rows exposed at the other end were blanked. Rows outside the region did not move.
    Region {
        /// First row of the region.
        top: usize,
        /// Last row of the region.
        bottom: usize,
        /// Rows moved, positive up.
        rows: i64,
    },
    /// Rows moved in ways one region scroll does not describe (several regions, a resize, a
    /// screen switch, a reset): the previous frame must be redrawn.
    Unknown,
}

impl ViewportScroll {
    /// This followed by a scroll of rows `top..=bottom` by `rows`.
    #[must_use]
    pub const fn then(self, top: usize, bottom: usize, rows: i64) -> Self {
        match self {
            Self::None => Self::Region { top, bottom, rows },
            Self::Region {
                top: known_top,
                bottom: known_bottom,
                rows: known,
            } if known_top == top && known_bottom == bottom => Self::Region {
                top,
                bottom,
                rows: known.saturating_add(rows),
            },
            Self::Region { .. } | Self::Unknown => Self::Unknown,
        }
    }
}

/// Minimum palette size before automatic dead-style compaction triggers.
const PALETTE_COMPACT_THRESHOLD: usize = 4096;

const fn next_palette_compact_after(len: usize) -> usize {
    let doubled = len.saturating_mul(2);
    if doubled > PALETTE_COMPACT_THRESHOLD {
        doubled
    } else {
        PALETTE_COMPACT_THRESHOLD
    }
}

/// The committed relay grid keeps the screen only (see `TerminalGrid::sync_committed_grid`).
const COMMITTED_SYNC_GRID_LIMITS: GridLimits = GridLimits { scrollback_rows: 0 };

/// Encoding scratch a committed relay keeps between frames; a larger one is released.
const COMMITTED_SYNC_SCRATCH_RETAINED_BYTES: usize = 16 * 1024;

/// Snapshot of the grid as of its last finished synchronized update (or last committed read),
/// kept as a relay replica so downstream clients receive clean delta frames without ever seeing
/// an in-progress update.
#[derive(Debug, Clone)]
struct CommittedSyncGrid {
    grid: TerminalGrid,
    from_source: frame::ReplicaCursor,
    scratch: Vec<u8>,
}

/// The program's synchronized updates (DEC mode 2026), as the source grid follows them; replicas
/// are told them with each frame.
#[derive(Debug, Clone, Default)]
struct SynchronizedUpdates {
    /// One is open: the program began a frame and has not finished it.
    open: bool,
    /// How many the program has finished, so a replica holding an open one can tell a frame
    /// finished and the next began since it last looked.
    ended: u64,
    /// Whether to snapshot the grid into `committed` when synchronized updates open or close.
    retain_committed: bool,
    /// Lazily populated relay grid holding the last finished synchronized frame.
    committed: Option<Box<CommittedSyncGrid>>,
}

/// The DEC and ANSI modes and tab stops the grid follows, beside those with fields of their own.
#[derive(Debug, Clone, Default)]
pub(crate) struct TerminalState {
    pub(crate) origin_mode: bool,
    pub(crate) insert_mode: bool,
    /// `None` is the power-on eight-column pattern; `Some([])` means all cleared.
    pub(crate) tab_stops: Option<Vec<u16>>,
}

impl TerminalState {
    fn from_snapshot(snapshot: crate::TerminalStateSnapshot) -> Self {
        Self {
            origin_mode: snapshot.origin_mode,
            insert_mode: snapshot.insert_mode,
            tab_stops: snapshot.tab_stops,
        }
    }
}

/// Structured terminal state with bounded main-screen scrollback and isolated
/// alternate-screen viewport.
#[derive(Debug, Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "history provenance is independent of terminal protocol flags, not a mutually exclusive mode"
)]
pub struct TerminalGrid {
    width: usize,
    height: usize,
    limits: GridLimits,
    main_history: VecDeque<LogicalLine>,
    /// How many lines history dropped, so that a line keeps its number (see
    /// [`SearchNumbering::Lifetime`]).
    evicted_lines: u64,
    history_bytes: usize,
    history_truncated: bool,
    /// How many history lines the source of the last frame applied retains, when this grid
    /// keeps none itself (a screen-only relay, see `sync_committed_grid`): its frames tell
    /// replicas the source's count, so they mark what they lack as truncated as they would
    /// from the source.
    relayed_history: usize,
    /// Text of history lines dropped since last taken, while collected.
    evicted_text: Option<String>,
    /// The style printing last interned, and its id: printed runs share one style.
    interned_style: Option<(Style, StyleId)>,
    /// Kept by the source grid; replicas are told it with each frame.
    synchronized: SynchronizedUpdates,
    main_history_projected_rows: OnceLock<usize>,
    pending_history_cells: Vec<Cell>,
    main_rows: VecDeque<PhysicalRow>,
    alt_rows: Vec<PhysicalRow>,
    mode: GridMode,
    cursor: Cursor,
    pub(crate) saved_cursors: SavedCursors,
    pub(crate) characters: crate::CharacterState,
    current_style: Style,
    /// The OSC 8 hyperlink open, which `current_style.link` names.
    open_link: Option<Hyperlink>,
    pub(crate) terminal_state: TerminalState,
    palette: StylePalette,
    /// Palette length threshold at which automatic compaction next runs.
    palette_compact_after: usize,
    revision: u64,
    content_revision: u64,
    /// Monotonic invalidation counter for full display erasures.
    display_erase_revision: u64,
    history_erase_revision: u64,
    reset_revision: u64,
    total_scrolled_rows: u64,
    /// Local full-viewport scroll events, including alternate-screen scrolling.
    viewport_scroll_revision: u64,
    /// The scrolls of a region ending above the last row that moved rows into history.
    region_history_scroll: RegionHistoryScroll,
    /// How the viewport's rows moved since a renderer last took it.
    viewport_scroll: ViewportScroll,
    autowrap: bool,
    pending_wrap: bool,
    scroll_region: Option<(usize, usize)>,
    protocol: ProtocolState,
    /// The cursor's shape and color as the program set them (`DECSCUSR`, `OSC 12`).
    cursor_appearance: CursorAppearance,
    /// The colors the program set (`OSC 4`, `10`, `11`); `None` while it set none.
    program_colors: Option<std::sync::Arc<crate::ProgramColors>>,
    /// What replicas are sent frames from.
    damage: frame::Damage,
}

/// Bytes an allocator adds to a line's allocation, for its header and rounding up.
const LINE_ALLOCATION_OVERHEAD: usize = 16;

/// The most bytes a grid's history may count for (see [`LogicalLine::history_bytes`]).
const HISTORY_BYTE_BUDGET: usize = 8 * 1024 * 1024;

#[derive(Debug, Default)]
struct LogicalLine {
    cells: LineCells,
    cached_projection: Mutex<Option<(usize, usize)>>,
}

/// A history line's cells. Most are stored compactly ([`CompactCells`]): history holds many
/// thousands of lines, and a cell is far larger than its text. A line compact storage cannot hold
/// exactly (a width other than one or two, a wide continuation) keeps its cells as they are.
#[derive(Clone)]
enum LineCells {
    Compact(CompactCells),
    Cells(Vec<Cell>),
}

/// Cells as their text, joined, with what each cell adds to it: the runs of cells sharing a
/// style, which cells are two columns wide, and where each cell's text ends (only when some cell
/// is not exactly one character). All of it is one allocation, laid out as the text, then each
/// run's first cell and style, then the wide cells, then the text ends, as little-endian `u32`s.
#[derive(Clone)]
struct CompactCells {
    bytes: Box<[u8]>,
    len: u32,
    text_len: u32,
    /// The first cell's style; the runs hold where it changes.
    style: StyleId,
    runs: u32,
    wide: u32,
    ends: bool,
    /// Cells before the trailing blank ones a projection leaves out.
    projected: u32,
}

impl CompactCells {
    /// `cells` stored compactly, or `None` when compact storage cannot hold them exactly.
    fn encode(cells: &[Cell]) -> Option<Self> {
        let len = u32::try_from(cells.len()).ok()?;
        let style = cells.first().map_or(StyleId::DEFAULT, |cell| cell.style);
        if let Some(bytes) = Self::one_style_ascii(cells, style) {
            return Some(Self {
                projected: u32::try_from(projected_cells(cells)).ok()?,
                bytes,
                len,
                text_len: len,
                style,
                runs: 0,
                wide: 0,
                ends: false,
            });
        }
        // Measure the line, so its one allocation is made at its size.
        let (mut text_len, mut single, mut wide, mut runs) = (0_usize, true, 0_usize, 0_usize);
        let mut current = style;
        for cell in cells {
            if cell.wide_continuation || !(1..=2).contains(&cell.width) {
                return None;
            }
            let text = cell.text();
            text_len += text.len();
            single &= text.len() == 1 || (!text.is_empty() && text.chars().nth(1).is_none());
            wide += usize::from(cell.width == 2);
            if cell.style != current {
                runs += 1;
                current = cell.style;
            }
        }
        let ends = if single { 0 } else { cells.len() };
        let mut bytes = vec![0_u8; text_len + (runs * 2 + wide + ends) * 4];
        let (text, words) = bytes.split_at_mut(text_len);
        let (run_words, rest) = words.split_at_mut(runs * 8);
        let (wide_words, end_words) = rest.split_at_mut(wide * 4);
        let put = |slot: &mut [u8], value: usize| -> Option<()> {
            slot.copy_from_slice(&u32::try_from(value).ok()?.to_le_bytes());
            Some(())
        };
        // One byte a cell, as ASCII is: only the styles need a second look.
        let bytewise = single && text_len == cells.len();
        if bytewise {
            for (byte, cell) in text.iter_mut().zip(cells) {
                *byte = cell.text().as_bytes()[0];
            }
        }
        let (mut offset, mut run, mut wide_cell) = (0_usize, 0_usize, 0_usize);
        current = style;
        let again = if bytewise && runs + wide == 0 {
            &[]
        } else {
            cells
        };
        for (index, cell) in again.iter().enumerate() {
            if !bytewise {
                let cell_text = cell.text().as_bytes();
                text[offset..offset + cell_text.len()].copy_from_slice(cell_text);
                offset += cell_text.len();
            }
            if ends > 0 {
                put(&mut end_words[index * 4..index * 4 + 4], offset)?;
            }
            if cell.width == 2 {
                put(&mut wide_words[wide_cell * 4..wide_cell * 4 + 4], index)?;
                wide_cell += 1;
            }
            if cell.style != current {
                put(&mut run_words[run * 8..run * 8 + 4], index)?;
                put(
                    &mut run_words[run * 8 + 4..run * 8 + 8],
                    cell.style.0 as usize,
                )?;
                run += 1;
                current = cell.style;
            }
        }
        let projected = projected_cells(cells);
        Some(Self {
            bytes: bytes.into_boxed_slice(),
            len,
            text_len: u32::try_from(text_len).ok()?,
            style,
            runs: u32::try_from(runs).ok()?,
            wide: u32::try_from(wide).ok()?,
            ends: ends > 0,
            projected: u32::try_from(projected).ok()?,
        })
    }

    /// The text of `cells` if each is one ASCII character of `style`, as most lines are: read and
    /// written in one pass, which ends with the first block of cells that holds any other.
    fn one_style_ascii(cells: &[Cell], style: StyleId) -> Option<Box<[u8]>> {
        const BLOCK: usize = 32;
        // Told at once of most lines with several styles or other text.
        let ends = [cells.first(), cells.last()];
        if !(ends.into_iter().flatten()).all(|cell| cell.style == style && cell.text().len() == 1) {
            return None;
        }
        let mut bytes = Vec::with_capacity(cells.len());
        for block in cells.chunks(BLOCK) {
            let mut text = [0_u8; BLOCK];
            // Gathered without a branch a cell.
            let mut other = 0_u8;
            for (byte, cell) in text.iter_mut().zip(block) {
                // One byte of text is one ASCII character.
                let one = match &cell.text {
                    CellText::Inline { len, bytes } => {
                        *byte = bytes[0];
                        *len == 1
                    }
                    CellText::Heap(_) => false,
                };
                other |= u8::from(!one)
                    | u8::from(cell.width != 1)
                    | u8::from(cell.wide_continuation)
                    | u8::from(cell.style != style);
            }
            if other != 0 {
                return None;
            }
            bytes.extend_from_slice(&text[..block.len()]);
        }
        Some(bytes.into_boxed_slice())
    }

    fn text(&self) -> &str {
        // Written from whole `&str`s; the slice ends where the text did.
        std::str::from_utf8(&self.bytes[..self.text_len as usize]).unwrap_or_default()
    }

    /// The `count` little-endian words from word `first` after the text.
    fn words(&self, first: usize, count: usize) -> impl Iterator<Item = u32> + '_ {
        let start = self.text_len as usize + first * 4;
        self.bytes[start..start + count * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
    }

    /// Mark every style id referenced by this line as used.
    fn mark_used_styles(&self, used: &mut [bool]) {
        if let Some(slot) = used.get_mut(self.style.0 as usize) {
            *slot = true;
        }
        let runs = self.runs as usize;
        let start = self.text_len as usize;
        for chunk in self.bytes[start..start + runs * 8].as_chunks::<8>().0 {
            let style_id = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]) as usize;
            if let Some(slot) = used.get_mut(style_id) {
                *slot = true;
            }
        }
    }

    /// Remap every style id referenced by this line in place without decoding.
    fn remap_styles(&mut self, remap: &[u32]) {
        if let Some(&new_id) = remap.get(self.style.0 as usize) {
            self.style = StyleId(new_id);
        }
        let runs = self.runs as usize;
        let start = self.text_len as usize;
        for chunk in self.bytes[start..start + runs * 8].as_chunks_mut::<8>().0 {
            let old_id = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]) as usize;
            if let Some(&new_id) = remap.get(old_id) {
                chunk[4..8].copy_from_slice(&new_id.to_le_bytes());
            }
        }
    }

    /// The cells stored.
    fn decode(&self) -> Vec<Cell> {
        let (runs, wide) = (self.runs as usize, self.wide as usize);
        let text = self.text();
        let mut cells = Vec::with_capacity(self.len as usize);
        let mut run_words = self.words(0, runs * 2);
        let mut next_run = run_words.next().zip(run_words.next());
        let mut wide_cells = self.words(runs * 2, wide).peekable();
        let mut ends = self
            .ends
            .then(|| self.words(runs * 2 + wide, self.len as usize));
        let mut chars = text.char_indices();
        let (mut style, mut start) = (self.style, 0_usize);
        for index in 0..self.len {
            if let Some((first, run_style)) = next_run
                && first == index
            {
                style = StyleId(run_style);
                next_run = run_words.next().zip(run_words.next());
            }
            let width = if wide_cells.next_if(|cell| *cell == index).is_some() {
                2
            } else {
                1
            };
            let end = match ends.as_mut() {
                Some(ends) => ends.next().map_or(start, |end| end as usize),
                None => chars
                    .next()
                    .map_or(start, |(offset, ch)| offset + ch.len_utf8()),
            };
            cells.push(Cell::with_text(
                CellText::from_str(&text[start..end]),
                style,
                width,
            ));
            start = end;
        }
        cells
    }

    /// The rows the cells project to at `width`, from their widths alone (no decoding).
    fn projected_row_count(&self, width: usize) -> usize {
        // Cells of one column each fill every row but the last.
        if self.wide == 0 {
            return (self.projected as usize).div_ceil(width.max(1)).max(1);
        }
        let mut wide = self
            .words(self.runs as usize * 2, self.wide as usize)
            .peekable();
        crate::reflow::projected_row_count_from_widths(
            (0..self.projected).map(|index| {
                if wide.next_if(|cell| *cell == index).is_some() {
                    2
                } else {
                    1
                }
            }),
            width,
        )
    }

    /// The bytes [`history_cells_bytes`] charges for the cells once decoded.
    fn decoded_bytes(&self) -> usize {
        (self.len as usize)
            .saturating_mul(std::mem::size_of::<Cell>())
            .saturating_add(self.text_len as usize)
    }
}

impl Default for LineCells {
    fn default() -> Self {
        Self::Cells(Vec::new())
    }
}

impl std::fmt::Debug for LineCells {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_list().entries(self.get().iter()).finish()
    }
}

impl LineCells {
    fn new(cells: Vec<Cell>) -> Self {
        CompactCells::encode(&cells).map_or(Self::Cells(cells), Self::Compact)
    }

    /// `cells` stored, copied only when compact storage cannot hold them.
    fn from_slice(cells: &[Cell]) -> Self {
        CompactCells::encode(cells).map_or_else(|| Self::Cells(cells.to_vec()), Self::Compact)
    }

    /// The cells, decoded when stored compactly.
    fn get(&self) -> std::borrow::Cow<'_, [Cell]> {
        match self {
            Self::Compact(compact) => std::borrow::Cow::Owned(compact.decode()),
            Self::Cells(cells) => std::borrow::Cow::Borrowed(cells),
        }
    }

    /// The bytes the stored cells occupy.
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Compact(compact) => compact.bytes.len(),
            Self::Cells(cells) => cells
                .capacity()
                .saturating_mul(std::mem::size_of::<Cell>())
                .saturating_add(cells.iter().map(|cell| cell.text.capacity()).sum::<usize>()),
        }
    }

    /// How many cells, without decoding them.
    fn len(&self) -> usize {
        match self {
            Self::Compact(compact) => compact.len as usize,
            Self::Cells(cells) => cells.len(),
        }
    }

    /// The bytes [`history_cells_bytes`] charges for these cells, without decoding them.
    fn decoded_bytes(&self) -> usize {
        match self {
            Self::Compact(compact) => compact.decoded_bytes(),
            Self::Cells(cells) => history_cells_bytes(cells),
        }
    }
}

impl Clone for LogicalLine {
    fn clone(&self) -> Self {
        Self {
            cells: self.cells.clone(),
            cached_projection: Mutex::new(
                *self
                    .cached_projection
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            ),
        }
    }
}

impl LogicalLine {
    fn new(cells: Vec<Cell>) -> Self {
        Self {
            cells: LineCells::new(cells),
            cached_projection: Mutex::new(None),
        }
    }

    /// A line of `cells`, borrowed: stored compactly without an intermediate copy.
    fn from_slice(cells: &[Cell]) -> Self {
        Self {
            cells: LineCells::from_slice(cells),
            cached_projection: Mutex::new(None),
        }
    }

    /// The line's cells, decoded when stored compactly.
    fn cells(&self) -> std::borrow::Cow<'_, [Cell]> {
        self.cells.get()
    }

    /// What the line counts for in the history's byte budget: the bytes it stores, itself and its
    /// allocation, so that empty lines count too. A line never changes, nor does its charge.
    fn history_bytes(&self) -> usize {
        self.cells
            .allocated_bytes()
            .saturating_add(std::mem::size_of::<Self>() + LINE_ALLOCATION_OVERHEAD)
    }

    /// The cells that counting the line's rows looks at, at least one.
    fn counting_work(&self) -> usize {
        match &self.cells {
            LineCells::Compact(compact) if compact.wide == 0 => 1,
            cells => cells.len().max(1),
        }
    }

    fn projected_row_count(&self, width: usize) -> usize {
        if let LineCells::Compact(compact) = &self.cells
            && compact.wide == 0
        {
            // A division: cheaper than remembering it.
            return compact.projected_row_count(width);
        }
        let cached = *self
            .cached_projection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((cached_width, rows)) = cached
            && cached_width == width
        {
            return rows;
        }
        // Cells are immutable, so concurrent misses may compute independently.
        // Only publishing the width/count pair needs the cache lock.
        let rows = self.count_rows(width);
        *self
            .cached_projection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((width, rows));
        rows
    }

    /// [`Self::projected_row_count`] at a width the line is not kept at, so not remembered.
    fn count_rows(&self, width: usize) -> usize {
        match &self.cells {
            LineCells::Compact(compact) => compact.projected_row_count(width),
            LineCells::Cells(cells) => projected_logical_line_row_count(cells, width),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CursorAnchor {
    logical_line: usize,
    logical_col: usize,
}

impl TerminalGrid {
    /// Create a new grid.
    ///
    /// # Errors
    ///
    /// Returns an error if width or height is zero.
    pub fn new(width: u16, height: u16, limits: GridLimits) -> Result<Self, TerminalGridError> {
        let width = usize::from(width);
        let height = usize::from(height);
        if width == 0 || height == 0 {
            return Err(TerminalGridError::ZeroDimensions);
        }
        let mut main_rows = VecDeque::new();
        for _ in 0..height {
            main_rows.push_back(PhysicalRow::new());
        }
        Ok(Self {
            width,
            height,
            limits,
            main_history: VecDeque::new(),
            evicted_lines: 0,
            history_bytes: 0,
            history_truncated: false,
            relayed_history: 0,
            evicted_text: None,
            interned_style: None,
            synchronized: SynchronizedUpdates::default(),
            main_history_projected_rows: OnceLock::from(0),
            pending_history_cells: Vec::new(),
            main_rows,
            alt_rows: vec![PhysicalRow::new(); height],
            mode: GridMode::Main,
            cursor: Cursor {
                row: 0,
                col: 0,
                visible: true,
            },
            saved_cursors: SavedCursors::default(),
            characters: crate::CharacterState::default(),
            terminal_state: TerminalState::default(),
            current_style: Style::default(),
            open_link: None,
            palette: StylePalette::default(),
            palette_compact_after: PALETTE_COMPACT_THRESHOLD,
            revision: 0,
            content_revision: 0,
            display_erase_revision: 0,
            history_erase_revision: 0,
            reset_revision: 0,
            total_scrolled_rows: 0,
            viewport_scroll_revision: 0,
            region_history_scroll: RegionHistoryScroll::default(),
            viewport_scroll: ViewportScroll::None,
            autowrap: true,
            pending_wrap: false,
            scroll_region: None,
            protocol: ProtocolState::default(),
            cursor_appearance: CursorAppearance::default(),
            program_colors: None,
            damage: frame::Damage::default(),
        })
    }

    /// Hydrate a grid from a structured snapshot.
    ///
    /// The snapshot may contain either a full retained history or a bounded
    /// slice. Hydration preserves every encoded row, then pads with blank rows
    /// when the slice is shorter than the viewport height.
    ///
    /// # Errors
    ///
    /// Returns an error when the snapshot has zero dimensions or an unknown
    /// screen mode.
    pub fn from_snapshot(
        snapshot: &GridSnapshot,
        limits: GridLimits,
    ) -> Result<Self, TerminalGridError> {
        let width = usize::from(snapshot.width);
        let height = usize::from(snapshot.height);
        if width == 0 || height == 0 {
            return Err(TerminalGridError::ZeroDimensions);
        }
        let mode = match snapshot.mode.as_str() {
            "main" => GridMode::Main,
            "alternate" => GridMode::Alternate,
            _ => return Err(TerminalGridError::InvalidSnapshot("unknown screen mode")),
        };
        snapshot
            .validate_terminal_state()
            .map_err(TerminalGridError::InvalidSnapshot)?;
        let mut palette = StylePalette::from_styles(snapshot.styles.clone());
        for link in &snapshot.links {
            palette.add_link(link.clone());
        }
        let main_snapshot_rows = match mode {
            GridMode::Main => snapshot.rows.as_slice(),
            GridMode::Alternate => snapshot.main_rows.as_deref().unwrap_or_default(),
        };
        // Bounded by the rows this grid retains, however many the snapshot claims.
        let most_blanks = width.saturating_mul(limits.scrollback_rows.saturating_add(height));
        let open_blanks = snapshot.open_history_blanks.map(|blanks| {
            usize::try_from(blanks).map_or(most_blanks, |blanks| blanks.min(most_blanks))
        });
        let (main_history, pending_history_cells, main_rows) =
            hydrate_main_screen(main_snapshot_rows, width, height, open_blanks);
        let mut alt_rows = vec![PhysicalRow::new(); height];
        if mode == GridMode::Alternate {
            for (target, row) in alt_rows.iter_mut().zip(&snapshot.rows) {
                *target = row_from_snapshot(row, width);
            }
        }
        let main_history_projected_rows: usize = main_history
            .iter()
            .map(|line| line.projected_row_count(width))
            .sum();
        let mut grid = Self {
            width,
            height,
            limits,
            history_bytes: main_history
                .iter()
                .map(LogicalLine::history_bytes)
                .sum::<usize>()
                .saturating_add(pending_cells_bytes(&pending_history_cells)),
            history_truncated: snapshot.history_truncated.unwrap_or(true),
            relayed_history: 0,
            // Collection is the caller's runtime choice, not snapshotted state.
            evicted_text: None,
            interned_style: None,
            synchronized: SynchronizedUpdates {
                open: snapshot.synchronized_update,
                ..SynchronizedUpdates::default()
            },
            main_history,
            evicted_lines: 0,
            main_history_projected_rows: OnceLock::from(main_history_projected_rows),
            pending_history_cells,
            main_rows,
            alt_rows,
            mode,
            cursor: Cursor {
                row: usize::from(snapshot.cursor.row),
                col: usize::from(snapshot.cursor.col),
                visible: snapshot.cursor.visible,
            },
            saved_cursors: snapshot.saved_cursors(),
            characters: snapshot.characters,
            terminal_state: TerminalState::from_snapshot(snapshot.terminal_state.clone()),
            current_style: snapshot.current_style,
            open_link: snapshot.open_link.clone(),
            palette_compact_after: next_palette_compact_after(palette.len()),
            palette,
            revision: snapshot.revision,
            content_revision: snapshot.content_revision,
            display_erase_revision: 0,
            history_erase_revision: 0,
            reset_revision: 0,
            viewport_scroll_revision: 0,
            region_history_scroll: RegionHistoryScroll::default(),
            // Rebuilt from a snapshot: nothing is known about how rows moved before it.
            viewport_scroll: ViewportScroll::Unknown,
            total_scrolled_rows: snapshot
                .total_scrolled_rows
                .unwrap_or(u64::from(snapshot.scrollback_rows)),
            autowrap: snapshot.autowrap,
            pending_wrap: snapshot.pending_wrap,
            scroll_region: snapshot
                .scroll_region
                .map(|region| (usize::from(region.top), usize::from(region.bottom))),
            protocol: snapshot.protocol_state(),
            cursor_appearance: snapshot.cursor_appearance,
            program_colors: snapshot.program_colors.clone().received(),
            damage: frame::Damage::default(),
        };
        grid.restore_retained_alternate(snapshot);
        grid.clamp_cursor();
        grid.evict_excess_history();
        Ok(grid)
    }

    fn restore_retained_alternate(&mut self, snapshot: &GridSnapshot) {
        if let Some(rows) = &snapshot.retained_alt_rows {
            self.alt_rows = rows
                .iter()
                .map(|row| row_from_snapshot(row, self.width))
                .collect();
        }
    }

    #[must_use]
    pub const fn width(&self) -> usize {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> usize {
        self.height
    }

    /// Local full-viewport scroll counter for ordered output observers.
    /// Unlike history accounting, this also advances on the alternate screen.
    #[must_use]
    pub const fn viewport_scroll_revision(&self) -> u64 {
        self.viewport_scroll_revision
    }

    /// The scrolls that moved rows into history from a scroll region ending above the last row,
    /// for ordered output observers. [`Self::viewport_scroll_revision`] does not count these.
    #[must_use]
    pub const fn region_history_scroll(&self) -> RegionHistoryScroll {
        self.region_history_scroll
    }

    /// How the viewport's rows moved since this was last taken, and start over. A renderer that
    /// keeps the previous frame on a terminal can move those rows there instead of redrawing
    /// them.
    pub const fn take_viewport_scroll(&mut self) -> ViewportScroll {
        std::mem::replace(&mut self.viewport_scroll, ViewportScroll::None)
    }

    #[must_use]
    pub const fn total_scrolled_rows(&self) -> u64 {
        self.total_scrolled_rows
    }

    #[must_use]
    pub const fn mode(&self) -> GridMode {
        self.mode
    }

    #[must_use]
    pub const fn cursor(&self) -> Cursor {
        self.cursor
    }

    #[must_use]
    pub const fn protocol_state(&self) -> ProtocolState {
        self.protocol
    }

    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    #[must_use]
    pub const fn content_revision(&self) -> u64 {
        self.content_revision
    }

    #[must_use]
    pub fn palette(&self) -> &StylePalette {
        &self.palette
    }

    /// Process a self-contained byte slice with a fresh parser.
    ///
    /// Use [`TerminalGridStream`](crate::TerminalGridStream) for live PTY
    /// streams where escape sequences can be split across chunks.
    pub fn process(&mut self, bytes: &[u8]) {
        crate::parser::process(self, bytes);
    }

    /// Resize the terminal. Main-screen finalized scrollback remains logical
    /// and width-independent; only the live viewport tail is projected to the
    /// new width.
    ///
    /// # Errors
    ///
    /// Returns an error if width or height is zero.
    pub fn resize(&mut self, width: u16, height: u16) -> Result<(), TerminalGridError> {
        self.resize_with_main_row_shift(width, height).map(|_| ())
    }

    fn note_viewport_scroll(&mut self, top: usize, bottom: usize, rows: i64) {
        self.viewport_scroll = self.viewport_scroll.then(top, bottom, rows);
        self.log_move(top, bottom, rows);
    }

    /// Resize, returning the signed main viewport shift for unchanged columns.
    /// Positive values move old viewport positions toward history. The shift
    /// excludes history eviction; width reflow returns `None`.
    ///
    /// # Errors
    /// Returns an error for zero dimensions.
    pub fn resize_with_main_row_shift(
        &mut self,
        width: u16,
        height: u16,
    ) -> Result<Option<i64>, TerminalGridError> {
        let width = usize::from(width);
        let height = usize::from(height);
        if width == 0 || height == 0 {
            return Err(TerminalGridError::ZeroDimensions);
        }
        if self.width == width && self.height == height {
            return Ok(Some(0));
        }
        // A size change rewraps or crops rows; a renderer's previous frame no longer lines up,
        // and replicas start again.
        self.viewport_scroll = ViewportScroll::Unknown;
        self.log_reset();
        let same_width = self.width == width;
        let widened = width > self.width;
        let pending_wrap = self.pending_wrap;
        let main_cursor = self.main_cursor();
        let (resized_main_cursor, row_shift) =
            self.resize_main_viewport(width, height, main_cursor);
        let saved = self.saved_cursors;
        // While the alternate screen shows, the main screen's saved cursor is the cursor leaving
        // it restores, and stays on its text.
        let saved_main = match self.mode {
            GridMode::Main => {
                self.cursor = resized_main_cursor;
                saved.main.position()
            }
            GridMode::Alternate => resized_main_cursor,
        };
        for (cursor, position) in [
            (&mut self.saved_cursors.main, saved_main),
            (
                &mut self.saved_cursors.alternate,
                saved.alternate.position(),
            ),
        ] {
            cursor.resize(position, self.width, width, height);
        }
        if self.width != width {
            self.main_history_projected_rows.take();
        }
        self.width = width;
        self.height = height;
        self.pending_wrap = false;
        self.evict_excess_history();
        self.alt_rows.resize_with(height, PhysicalRow::new);
        // A new size resets the scroll margins to the whole screen, as xterm and tmux do. Kept
        // (even clamped), margins set at the old size outlive it: after a shrink and a grow, a
        // full-screen region (`CSI r`) still ended at the small size's last row, so a program
        // repainting with cursor-down moves (Claude Code) piled every row below it onto that row.
        self.scroll_region = None;
        for row in &mut self.alt_rows {
            row.truncate(width);
            row.set_wrapped(false);
        }
        self.cursor = clamp_cursor_to_dimensions(self.cursor, width, height);
        // A pending wrap keeps the cursor on the character it logically follows. Once widening
        // gives that position a column, the cursor moves onto it, so the next character lands
        // after that one instead of overwriting it.
        if pending_wrap && widened {
            if self.cursor.col + 1 < width {
                self.cursor.col += 1;
            } else {
                self.pending_wrap = true;
            }
        }
        if let Some(stops) = &mut self.terminal_state.tab_stops {
            stops.retain(|&col| usize::from(col) < width);
        }
        self.bump_content_revision();
        Ok(same_width.then_some(row_shift))
    }

    pub fn set_mode(&mut self, mode: GridMode) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.pending_wrap = false;
        self.cursor = Cursor {
            row: 0,
            col: 0,
            visible: self.cursor.visible,
        };
        if mode == GridMode::Alternate {
            self.alt_rows = vec![PhysicalRow::new(); self.height];
        }
        self.bump_content_revision();
    }

    /// Blank cells ending the unfinished history line, which its projected rows leave out.
    pub(crate) fn open_history_blanks(&self) -> u32 {
        let blanks = self
            .pending_history_cells
            .iter()
            .rev()
            .take_while(|cell| cell.is_discardable_blank())
            .count();
        u32::try_from(blanks).unwrap_or(u32::MAX)
    }

    pub(crate) fn retained_alt_rows(&self) -> &[PhysicalRow] {
        &self.alt_rows
    }

    pub(crate) fn set_alternate_mode(&mut self, mode: i64, enabled: bool) {
        if !matches!(mode, 47 | 1047 | 1049) {
            return;
        }
        // The other screen's rows replace these; nothing moved within one screen.
        self.viewport_scroll = ViewportScroll::Unknown;
        if enabled {
            if self.mode == GridMode::Alternate {
                return;
            }
            if mode == 1049 {
                self.save_cursor();
            }
            // 47 retains the existing alternate viewport; 1047/1049 clear it.
            // The cursor keeps its position on every variant, as in xterm.
            self.mode = GridMode::Alternate;
            if mode != 47 {
                self.alt_rows = vec![PhysicalRow::new(); self.height];
                // A cleared alternate screen starts without keyboard flags too.
                self.protocol.keyboard_modes.enter_alternate();
            }
        } else {
            if self.mode == GridMode::Main {
                return;
            }
            self.mode = GridMode::Main;
            if mode != 47 {
                self.alt_rows = vec![PhysicalRow::new(); self.height];
            }
            if mode == 1049 {
                self.restore_cursor();
            }
        }
        // The cursor did not move, so a pending wrap stays pending (1049's exit restores
        // the saved one with the rest of the cursor).
        self.clamp_cursor();
        self.bump_content_revision();
    }

    pub(crate) fn set_cursor_visible(&mut self, visible: bool) {
        self.cursor.visible = visible;
        self.bump_revision();
    }

    /// The main screen's cursor: while the alternate screen shows, the one mode 1049 saved.
    const fn main_cursor(&self) -> Cursor {
        match self.mode {
            GridMode::Main => self.cursor,
            GridMode::Alternate => self.saved_cursors.main.position(),
        }
    }

    /// DECSC: save the cursor for the active screen.
    pub(crate) fn save_cursor(&mut self) {
        *self.saved_cursors.of_mut(self.mode) = SavedCursor {
            saved: true,
            row: self.cursor.row,
            col: self.cursor.col,
            pending_wrap: self.pending_wrap,
            characters: self.characters,
            style: self.current_style,
            origin_mode: self.terminal_state.origin_mode,
            autowrap: self.autowrap,
        };
        self.bump_revision();
    }

    /// DECRC: restore the cursor the active screen saved, which stays saved.
    pub(crate) fn restore_cursor(&mut self) {
        let saved = *self.saved_cursors.of(self.mode);
        // DECSC does not save DECTCEM, so restoring keeps the cursor's
        // current visibility (as xterm does), even with nothing saved.
        self.cursor = Cursor {
            visible: self.cursor.visible,
            ..saved.position()
        };
        self.characters = saved.characters;
        self.current_style = saved.style;
        self.terminal_state.origin_mode = saved.origin_mode;
        self.autowrap = saved.autowrap;
        self.pending_wrap = saved.pending_wrap;
        self.clamp_cursor();
        self.bump_revision();
    }

    /// Mode 1048: save the cursor as DECSC does, or restore it as DECRC does. The mode reads
    /// back as last set; DECRC still finds the cursor a reset restored.
    pub(crate) fn set_cursor_saved(&mut self, saved: bool) {
        if saved {
            self.save_cursor();
        } else {
            self.restore_cursor();
            self.saved_cursors.of_mut(self.mode).saved = false;
        }
    }

    pub(crate) fn set_autowrap(&mut self, enabled: bool) {
        self.autowrap = enabled;
        self.bump_revision();
    }

    pub(crate) fn apply_pointer_shape(
        &mut self,
        operation: bmux_terminal_protocol::pointer_shape::PointerShapeOperation<'_>,
    ) {
        if self
            .protocol
            .pointer_shapes
            .apply(self.mode == GridMode::Alternate, operation)
        {
            self.bump_revision();
        }
    }

    /// The cursor's shape and color as the program set them.
    #[must_use]
    pub const fn cursor_appearance(&self) -> CursorAppearance {
        self.cursor_appearance
    }

    /// `DECSCUSR` (`CSI Ps SP q`): the cursor's shape and blinking.
    pub(crate) fn set_cursor_shape(&mut self, shape: u8) {
        let shape = if shape <= 6 { shape } else { 0 };
        if self.cursor_appearance.shape != shape {
            self.cursor_appearance.shape = shape;
            self.bump_revision();
        }
    }

    /// `OSC 12` (`Some`) or `OSC 112` (`None`): the cursor's color.
    pub(crate) fn set_cursor_color(&mut self, color: Option<[u8; 3]>) {
        if self.cursor_appearance.color != color {
            self.cursor_appearance.color = color;
            self.bump_revision();
        }
    }

    /// The colors the program set over the terminal's own, `None` while it set none. Cells are
    /// painted in [`ProgramColors::resolve`](crate::ProgramColors::resolve)d styles.
    #[must_use]
    pub fn program_colors(&self) -> Option<&crate::ProgramColors> {
        self.program_colors.as_deref()
    }

    /// The color the program set for `slot`, if any.
    #[must_use]
    pub fn program_color(&self, slot: bmux_terminal_protocol::ColorSlot) -> Option<[u8; 3]> {
        match slot {
            bmux_terminal_protocol::ColorSlot::Cursor => self.cursor_appearance.color,
            slot => self.program_colors.as_ref()?.get(slot),
        }
    }

    /// Change the colors the program set (`OSC 4`, `10`, `11` and their resets).
    pub(crate) fn change_colors(&mut self, change: impl FnOnce(&mut crate::ProgramColors)) {
        let mut colors = self.program_colors.as_deref().cloned().unwrap_or_default();
        change(&mut colors);
        if self.install_colors(colors) {
            self.bump_revision();
        }
    }

    /// Draw in `colors`; whether they differ from the ones drawn in before. Every row then
    /// looks different, though no cell changed.
    fn install_colors(&mut self, colors: crate::ProgramColors) -> bool {
        let colors = colors.received();
        if self.program_colors == colors {
            return false;
        }
        self.program_colors = colors;
        for row in self.main_rows.iter_mut().chain(&mut self.alt_rows) {
            row.changed = true;
        }
        true
    }

    /// Apply a kitty keyboard protocol request to the active screen's flag stack.
    pub(crate) fn apply_keyboard_mode(
        &mut self,
        request: bmux_terminal_protocol::keyboard_mode::KeyboardModeRequest,
    ) {
        if self
            .protocol
            .keyboard_modes
            .apply(self.mode == GridMode::Alternate, request)
        {
            self.bump_revision();
        }
    }

    /// The kitty keyboard flags key input to the active screen is encoded with.
    #[must_use]
    pub const fn keyboard_flags(&self) -> u8 {
        self.protocol
            .keyboard_modes
            .current(matches!(self.mode, GridMode::Alternate))
    }

    pub(crate) fn set_mouse_tracking_mode(&mut self, mode: MouseProtocolMode, enabled: bool) {
        let before = self.protocol;
        match mode {
            MouseProtocolMode::None => {}
            MouseProtocolMode::Press => self.protocol.mouse_x10 = enabled,
            MouseProtocolMode::PressRelease => self.protocol.mouse_press_release = enabled,
            MouseProtocolMode::ButtonMotion => self.protocol.mouse_button_motion = enabled,
            MouseProtocolMode::AnyMotion => self.protocol.mouse_any_motion = enabled,
        }
        if self.protocol != before {
            self.bump_revision();
        }
    }

    pub(crate) fn set_mouse_encoding(&mut self, encoding: MouseProtocolEncoding, enabled: bool) {
        let before = self.protocol;
        match encoding {
            MouseProtocolEncoding::Default => {}
            MouseProtocolEncoding::Utf8 => self.protocol.mouse_utf8 = enabled,
            MouseProtocolEncoding::Sgr => self.protocol.mouse_sgr = enabled,
        }
        if self.protocol != before {
            self.bump_revision();
        }
    }

    pub(crate) fn set_mouse_urxvt_encoding(&mut self, enabled: bool) {
        let before = self.protocol;
        self.protocol.mouse_urxvt = enabled;
        if self.protocol != before {
            self.bump_revision();
        }
    }

    pub(crate) fn set_application_cursor(&mut self, enabled: bool) {
        if self.protocol.application_cursor != enabled {
            self.protocol.application_cursor = enabled;
            self.bump_revision();
        }
    }

    pub(crate) fn set_application_keypad(&mut self, enabled: bool) {
        if self.protocol.application_keypad != enabled {
            self.protocol.application_keypad = enabled;
            self.bump_revision();
        }
    }

    /// Soft terminal reset (DECSTR, `CSI ! p`): mouse tracking and encodings, cursor and keypad
    /// modes and bracketed paste return to their defaults. Pointer shapes and kitty keyboard
    /// flags (which only a full reset or the program's own pops clear) are kept.
    /// DECSTR (`CSI ! p`), as xterm does it: input modes, DEC modes, margins, rendition,
    /// character sets and the active screen's saved cursor return to their power-on defaults;
    /// the screen, the cursor's position, tab stops and the pointer shape stay, and so does the
    /// main cursor a program on the alternate screen returns to.
    pub(crate) fn soft_reset(&mut self) {
        self.protocol = ProtocolState {
            pointer_shapes: self.protocol.pointer_shapes,
            keyboard_modes: self.protocol.keyboard_modes,
            ..ProtocolState::default()
        };
        self.terminal_state = TerminalState {
            tab_stops: self.terminal_state.tab_stops.take(),
            ..TerminalState::default()
        };
        self.cursor.visible = true;
        self.autowrap = true;
        self.scroll_region = None;
        self.current_style = Style::default();
        self.open_link = None;
        self.characters = crate::CharacterState::default();
        *self.saved_cursors.of_mut(self.mode) = SavedCursor::default();
        self.bump_revision();
    }

    pub(crate) fn set_bracketed_paste(&mut self, enabled: bool) {
        if self.protocol.bracketed_paste != enabled {
            self.protocol.bracketed_paste = enabled;
            self.bump_revision();
        }
    }

    pub(crate) fn set_focus_events(&mut self, enabled: bool) {
        if self.protocol.focus_events != enabled {
            self.protocol.focus_events = enabled;
            self.bump_revision();
        }
    }

    pub(crate) fn set_alternate_scroll(&mut self, enabled: bool) {
        if self.protocol.alternate_scroll_off == enabled {
            self.protocol.alternate_scroll_off = !enabled;
            self.bump_revision();
        }
    }

    pub(crate) fn set_scroll_region(&mut self, top: Option<usize>, bottom: Option<usize>) {
        let top = top.unwrap_or(0).min(self.height.saturating_sub(1));
        let bottom = bottom.unwrap_or_else(|| self.height.saturating_sub(1));
        let bottom = bottom.min(self.height.saturating_sub(1));
        if top >= bottom {
            return;
        }
        self.scroll_region = Some((top, bottom));
        self.move_cursor_to(0, 0);
    }

    /// DECALN (`ESC # 8`): fill the screen with `E` in the default style, reset the scroll
    /// margins and home the cursor (VT510, xterm).
    pub(crate) fn screen_alignment_pattern(&mut self) {
        const ALIGNMENT_GLYPH: u8 = b'E';
        let width = self.width;
        let pattern = vec![ALIGNMENT_GLYPH; width];
        for row in 0..self.height {
            let row = self.active_row_mut(Self::viewport_absolute_row(row));
            row.erase(width, StyleId::DEFAULT);
            row.write_ascii(0, &pattern, StyleId::DEFAULT, width);
        }
        self.scroll_region = None;
        self.move_cursor_to(0, 0);
        self.bump_content_revision();
    }

    pub(crate) fn set_origin_mode(&mut self, enabled: bool) {
        self.terminal_state.origin_mode = enabled;
        self.move_cursor_to(0, 0);
    }

    pub(crate) fn set_insert_mode(&mut self, enabled: bool) {
        self.terminal_state.insert_mode = enabled;
        self.bump_revision();
    }

    fn cursor_row_bounds(&self) -> (usize, usize) {
        if self.terminal_state.origin_mode {
            self.effective_scroll_region()
        } else {
            (0, self.height - 1)
        }
    }

    pub(crate) fn move_cursor_to(&mut self, row: usize, col: usize) {
        let (top, bottom) = self.cursor_row_bounds();
        self.pending_wrap = false;
        self.cursor.row = row.saturating_add(top).min(bottom);
        self.cursor.col = col.min(self.width - 1);
        self.bump_revision();
    }

    pub(crate) fn move_cursor_column(&mut self, col: usize) {
        self.cursor.col = col.min(self.width - 1);
        self.pending_wrap = false;
        self.bump_revision();
    }

    pub(crate) fn move_cursor_row(&mut self, row: usize) {
        self.move_cursor_to(row, self.cursor.col);
    }

    /// The rows a relative vertical move (CUU, CUD, CNL, CPL and their ECMA-48 twins) stops
    /// at, as in xterm: moving up, the top margin from at or below it; moving down, the bottom
    /// margin from at or above it; otherwise the screen's edge.
    fn relative_row_bounds(&self) -> (usize, usize) {
        let (top, bottom) = self.effective_scroll_region();
        let row = self.cursor.row;
        (
            if row >= top { top } else { 0 },
            if row <= bottom {
                bottom
            } else {
                self.height - 1
            },
        )
    }

    pub(crate) fn move_cursor_relative(&mut self, rows: isize, cols: isize) {
        let (top, bottom) = self.relative_row_bounds();
        self.cursor.row = self
            .cursor
            .row
            .saturating_add_signed(rows)
            .clamp(top, bottom);
        self.move_cursor_column(self.cursor.col.saturating_add_signed(cols));
    }

    pub(crate) fn carriage_return(&mut self) {
        self.pending_wrap = false;
        self.cursor.col = 0;
        self.bump_revision();
    }

    pub(crate) fn backspace(&mut self) {
        self.pending_wrap = false;
        self.cursor.col = self.cursor.col.saturating_sub(1);
        self.bump_revision();
    }

    pub(crate) fn set_tab_stop(&mut self) {
        let mut stops = self.terminal_state.tab_stops.take().unwrap_or_else(|| {
            (8..self.width)
                .step_by(8)
                .map(|col| u16::try_from(col).expect("grid width is u16"))
                .collect()
        });
        let col = u16::try_from(self.cursor.col).expect("cursor column is u16");
        if let Err(index) = stops.binary_search(&col) {
            stops.insert(index, col);
        }
        self.terminal_state.tab_stops = Some(stops);
        self.bump_revision();
    }

    pub(crate) fn clear_tab_stops(&mut self, mode: usize) {
        match mode {
            0 => {
                self.set_tab_stop();
                if let Some(stops) = &mut self.terminal_state.tab_stops {
                    stops.retain(|&col| usize::from(col) != self.cursor.col);
                }
            }
            3 => self.terminal_state.tab_stops = Some(Vec::new()),
            _ => return,
        }
        self.bump_revision();
    }

    pub(crate) fn tab(&mut self) {
        self.pending_wrap = false;
        let next = self.terminal_state.tab_stops.as_ref().map_or_else(
            || ((self.cursor.col / 8) + 1) * 8,
            |stops| {
                stops
                    .iter()
                    .copied()
                    .map(usize::from)
                    .find(|&col| col > self.cursor.col)
                    .unwrap_or(self.width - 1)
            },
        );
        self.cursor.col = next.min(self.width - 1);
        self.bump_revision();
    }

    pub(crate) fn tab_forward(&mut self, count: usize) {
        let steps = count.max(1).min(self.width);
        for _ in 0..steps {
            let before = self.cursor.col;
            self.tab();
            if self.cursor.col == before {
                break;
            }
        }
    }

    pub(crate) fn tab_backward(&mut self, count: usize) {
        self.pending_wrap = false;
        let steps = count.max(1).min(self.width);
        for _ in 0..steps {
            if self.cursor.col == 0 {
                break;
            }
            let prev = self.terminal_state.tab_stops.as_ref().map_or_else(
                || ((self.cursor.col - 1) / 8) * 8,
                |stops| {
                    stops
                        .iter()
                        .copied()
                        .map(usize::from)
                        .rfind(|&col| col < self.cursor.col)
                        .unwrap_or(0)
                },
            );
            self.cursor.col = prev;
        }
        self.bump_revision();
    }

    pub(crate) fn linefeed(&mut self) {
        self.next_row(false);
    }

    /// Continue the line being printed on the next row.
    fn wrap_line(&mut self) {
        let row = self.cursor_absolute_row();
        self.active_row_mut(row).set_wrapped(true);
        self.cursor.col = 0;
        self.next_row(true);
    }

    /// Move the cursor down a row, scrolling at the bottom margin. `continues` says that the
    /// cursor's row runs on into the row it moves to.
    fn next_row(&mut self, continues: bool) {
        self.pending_wrap = false;
        let mut content_changed = false;
        let (top, bottom) = self.effective_scroll_region();
        if self.cursor.row == bottom {
            if self.mode == GridMode::Main && top == 0 {
                if bottom + 1 == self.height {
                    self.scroll_up_one();
                } else {
                    self.scroll_region_into_history(bottom, 1, continues);
                }
            } else {
                self.scroll_region_up(top, bottom, 1, continues);
            }
            content_changed = true;
        } else if self.cursor.row < self.height.saturating_sub(1) {
            self.cursor.row += 1;
        }
        if content_changed {
            self.bump_content_revision();
        } else {
            self.bump_revision();
        }
    }

    pub(crate) fn reverse_index(&mut self) {
        self.pending_wrap = false;
        let mut content_changed = false;
        let (top, bottom) = self.effective_scroll_region();
        if self.cursor.row == top {
            self.scroll_region_down(top, bottom, 1);
            content_changed = true;
        } else {
            self.cursor.row = self.cursor.row.saturating_sub(1);
        }
        if content_changed {
            self.bump_content_revision();
        } else {
            self.bump_revision();
        }
    }

    pub(crate) fn print_char(&mut self, ch: char) {
        if self.extend_grapheme(ch) {
            self.bump_content_revision();
            return;
        }
        let char_width = bmux_cell_geometry::scalar_width(ch);
        if char_width == 0 {
            return;
        }
        self.print_grapheme(CellText::from_char(ch), char_width.min(2));
    }

    /// Print a run of printable ASCII (`0x20..=0x7e`, translated already): exactly what printing
    /// each byte with [`Self::print_char`] does, a row segment at a time. Insert mode and disabled
    /// autowrap take the per-character path.
    pub(crate) fn print_ascii(&mut self, mut text: &[u8]) {
        if self.terminal_state.insert_mode || !self.autowrap {
            for &byte in text {
                self.print_char(char::from(byte));
            }
            return;
        }
        while !text.is_empty() {
            if self.pending_wrap {
                self.pending_wrap = false;
                self.wrap_line();
            }
            let col = self.cursor.col;
            if col >= self.width {
                for &byte in text {
                    self.print_char(char::from(byte));
                }
                return;
            }
            let style = self.printing_style();
            let count = text.len().min(self.width - col);
            let (row, width) = (self.cursor_absolute_row(), self.width);
            self.active_row_mut(row)
                .write_ascii(col, &text[..count], style, width);
            if col + count >= self.width {
                self.cursor.col = self.width - 1;
                self.pending_wrap = true;
            } else {
                self.cursor.col = col + count;
                self.pending_wrap = false;
            }
            // One revision per character, as printing them one by one counts.
            let count_revisions = u64::try_from(count).unwrap_or(u64::MAX);
            self.content_revision = self.content_revision.saturating_add(count_revisions);
            self.revision = self.revision.saturating_add(count_revisions);
            text = &text[count..];
        }
    }

    /// Print a run of text without controls (translated already): exactly what printing each
    /// character with [`Self::print_char`] does, a row segment at a time. Characters that may join
    /// their neighbours, insert mode and disabled autowrap take the per-character path.
    pub(crate) fn print_text(&mut self, mut text: &str) {
        if self.terminal_state.insert_mode || !self.autowrap || self.width < 2 {
            for ch in text.chars() {
                self.print_char(ch);
            }
            return;
        }
        // Whether what the cursor follows is known to end in a character that stands apart, so
        // that another one cannot join it. What was there before this run is not known.
        let mut apart = false;
        while let Some(ch) = text.chars().next() {
            let lone = lone_width(ch);
            if !(apart || ch.is_ascii()) || lone.is_none() || self.cursor.col >= self.width {
                self.print_char(ch);
                apart = lone.is_some();
                text = &text[ch.len_utf8()..];
                continue;
            }
            apart = true;
            if self.pending_wrap {
                self.pending_wrap = false;
                self.wrap_line();
            }
            let style = self.printing_style();
            let (row, col, width) = (self.cursor_absolute_row(), self.cursor.col, self.width);
            let written = self.active_row_mut(row).write_text(col, text, style, width);
            if written.characters == 0 {
                // A wide character does not fit in the last column.
                self.active_row_mut(row).clear_range(col, width, style);
                self.wrap_line();
                continue;
            }
            self.pending_wrap = written.end >= width;
            self.cursor.col = written.end.min(width - 1);
            // One revision per character, as printing them one by one counts.
            self.content_revision = self.content_revision.saturating_add(written.characters);
            self.revision = self.revision.saturating_add(written.characters);
            text = &text[written.bytes..];
        }
    }

    /// The palette's index of the style text is printed in.
    fn printing_style(&mut self) -> StyleId {
        match self.interned_style {
            Some((style, id)) if style == self.current_style => id,
            _ => {
                let id = self.intern_style(self.current_style);
                self.interned_style = Some((self.current_style, id));
                id
            }
        }
    }

    fn print_grapheme(&mut self, text: CellText, char_width: usize) {
        if self.autowrap && self.pending_wrap {
            self.pending_wrap = false;
            self.wrap_line();
        }
        let style = self.printing_style();
        if self.autowrap && self.cursor.col + char_width > self.width {
            let row = self.cursor_absolute_row();
            let col = self.cursor.col;
            let width = self.width;
            self.active_row_mut(row).clear_range(col, width, style);
            self.wrap_line();
        }
        let row = self.cursor_absolute_row();
        let col = self.cursor.col;
        if char_width > self.width - col {
            self.active_row_mut(row).clear_range(col, col + 1, style);
            self.bump_content_revision();
            return;
        }
        if self.terminal_state.insert_mode {
            self.insert_blank_chars(char_width);
        }
        self.active_row_mut(row)
            .clear_range(col, col + char_width, style);
        let cell = Cell::with_text(text, style, u8::try_from(char_width).unwrap_or(1));
        self.active_row_mut(row).set_cell(col, cell);
        if char_width == 2 && col + 1 < self.width {
            self.active_row_mut(row)
                .set_cell(col + 1, Cell::spacer(style));
        }

        if col + char_width >= self.width {
            self.cursor.col = self.width.saturating_sub(1);
            self.pending_wrap = self.autowrap;
        } else {
            self.cursor.col = col + char_width;
            self.pending_wrap = false;
        }
        self.bump_content_revision();
    }

    /// Local invalidation token for consumers retaining non-cell content.
    #[must_use]
    pub const fn display_erase_revision(&self) -> u64 {
        self.display_erase_revision
    }

    /// Local invalidation token for explicit history erasure.
    #[must_use]
    pub const fn history_erase_revision(&self) -> u64 {
        self.history_erase_revision
    }

    /// Local invalidation token for a complete terminal reset.
    #[must_use]
    pub const fn reset_revision(&self) -> u64 {
        self.reset_revision
    }

    pub(crate) fn erase_display(&mut self, mode: usize) {
        let fill = self.erase_style();
        match mode {
            0 => {
                self.erase_line(0);
                for row in self.cursor.row + 1..self.height {
                    self.fill_viewport_row(row, fill);
                }
            }
            1 => {
                for row in 0..self.cursor.row {
                    self.fill_viewport_row(row, fill);
                }
                self.erase_line(1);
            }
            2 => {
                self.display_erase_revision = self.display_erase_revision.wrapping_add(1);
                for row in 0..self.height {
                    self.fill_viewport_row(row, fill);
                }
            }
            3 if self.mode == GridMode::Main => {
                self.history_erase_revision = self.history_erase_revision.wrapping_add(1);
                self.history_truncated |= self.history_line_count() > 0;
                self.hand_over_history();
                self.history_bytes = 0;
                self.evicted_lines += self.main_history.len() as u64;
                self.main_history.clear();
                self.main_history_projected_rows = OnceLock::from(0);
                self.pending_history_cells.clear();
                self.log_history_clear();
            }
            _ => {}
        }
        self.bump_content_revision();
    }

    pub(crate) fn erase_line(&mut self, mode: usize) {
        let width = self.width;
        let col = self.cursor.col;
        let row = self.cursor_absolute_row();
        let fill = self.erase_style();
        let (start, end) = match mode {
            0 => (col, width),
            1 => (0, col.saturating_add(1)),
            2 => (0, width),
            _ => {
                self.bump_content_revision();
                return;
            }
        };
        let target = self.active_row_mut(row);
        target.clear_range(start, end, fill);
        // With its last column erased the row no longer runs on into the next (xterm,
        // libvterm).
        if end == width {
            target.set_wrapped(false);
        }
        self.bump_content_revision();
    }

    pub(crate) fn erase_chars(&mut self, count: usize) {
        let start = self.cursor.col;
        let end = start.saturating_add(count.max(1)).min(self.width);
        let row = self.cursor_absolute_row();
        let fill = self.erase_style();
        self.active_row_mut(row).clear_range(start, end, fill);
        self.bump_content_revision();
    }

    pub(crate) fn insert_blank_chars(&mut self, count: usize) {
        let count = count.max(1).min(self.width.saturating_sub(self.cursor.col));
        let width = self.width;
        let col = self.cursor.col;
        let row = self.cursor_absolute_row();
        let fill = self.erase_style();
        if self
            .active_row_mut(row)
            .cells()
            .get(col)
            .is_some_and(Cell::is_wide_continuation)
        {
            self.active_row_mut(row).clear_range(col, col + 1, fill);
        }
        let mut cells = self.active_row_mut(row).visual_cells(width);
        for index in (col..width).rev() {
            cells[index] = if index >= col.saturating_add(count) {
                cells[index - count].clone()
            } else {
                Cell::blank(fill)
            };
        }
        self.replace_active_row(row, cells);
        self.bump_content_revision();
    }

    pub(crate) fn delete_chars(&mut self, count: usize) {
        let count = count.max(1).min(self.width.saturating_sub(self.cursor.col));
        let width = self.width;
        let col = self.cursor.col;
        let row = self.cursor_absolute_row();
        let fill = self.erase_style();
        self.active_row_mut(row).clear_range(col, col + count, fill);
        let mut cells = self.active_row_mut(row).visual_cells(width);
        for index in col..width {
            cells[index] = if index + count < width {
                cells[index + count].clone()
            } else {
                Cell::blank(fill)
            };
        }
        self.replace_active_row(row, cells);
        self.bump_content_revision();
    }

    pub(crate) fn insert_blank_lines(&mut self, count: usize) {
        let (top, bottom) = self.effective_scroll_region();
        if self.cursor.row < top || self.cursor.row > bottom {
            return;
        }
        self.scroll_region_down(self.cursor.row, bottom, count.max(1));
        self.cursor.col = 0;
        self.pending_wrap = false;
        self.bump_content_revision();
    }

    pub(crate) fn delete_lines(&mut self, count: usize) {
        let (top, bottom) = self.effective_scroll_region();
        if self.cursor.row < top || self.cursor.row > bottom {
            return;
        }
        let count = count.max(1);
        if self.mode == GridMode::Main && self.cursor.row == 0 {
            // Lines deleted from the top of the main screen are saved, as xterm does.
            self.scroll_region_into_history(bottom, count, false);
        } else {
            self.scroll_region_up(self.cursor.row, bottom, count, false);
        }
        self.cursor.col = 0;
        self.pending_wrap = false;
        self.bump_content_revision();
    }

    pub(crate) fn set_graphic_rendition(&mut self, params: &[i64]) {
        let params: &[i64] = if params.is_empty() { &[0] } else { params };
        let mut i = 0;
        while i < params.len() {
            match params[i] {
                // An open hyperlink is not rendition: it stays open.
                0 => {
                    self.current_style = Style {
                        link: self.current_style.link,
                        ..Style::default()
                    };
                }
                1 => self.current_style.bold = true,
                2 => self.current_style.dim = true,
                3 => self.current_style.italic = true,
                4 => self.set_underline(Some(UnderlineStyle::Single)),
                21 => self.set_underline(Some(UnderlineStyle::Double)),
                // `sgr_underline_code(1..=5)`.
                code @ -15..=-11 => self.set_underline(UnderlineStyle::from_sgr(
                    u16::try_from(SGR_UNDERLINE_BASE - code).unwrap_or_default(),
                )),
                7 => self.current_style.inverse = true,
                8 => self.current_style.hidden = true,
                9 => self.current_style.strike = true,
                22 => {
                    self.current_style.bold = false;
                    self.current_style.dim = false;
                }
                23 => self.current_style.italic = false,
                24 => self.set_underline(None),
                27 => self.current_style.inverse = false,
                28 => self.current_style.hidden = false,
                29 => self.current_style.strike = false,
                30..=37 => self.current_style.fg = indexed_color(params[i] - 30),
                39 => self.current_style.fg = None,
                40..=47 => self.current_style.bg = indexed_color(params[i] - 40),
                49 => self.current_style.bg = None,
                90..=97 => self.current_style.fg = indexed_color(params[i] - 90 + 8),
                100..=107 => self.current_style.bg = indexed_color(params[i] - 100 + 8),
                59 => self.current_style.underline_color = None,
                code @ (38 | 48 | 58) => {
                    if let Some((color, consumed)) = parse_extended_color(&params[i + 1..]) {
                        match code {
                            38 => self.current_style.fg = Some(color),
                            48 => self.current_style.bg = Some(color),
                            _ => self.current_style.underline_color = Some(color),
                        }
                        i += consumed;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        self.bump_revision();
    }

    /// Underline in `style`, or none: a style without an underline keeps the default style, so
    /// it equals one that never had one.
    const fn set_underline(&mut self, style: Option<UnderlineStyle>) {
        self.current_style.underline = style.is_some();
        self.current_style.underline_style = match style {
            Some(style) => style,
            None => UnderlineStyle::Single,
        };
    }

    #[must_use]
    pub(crate) const fn current_style(&self) -> Style {
        self.current_style
    }

    #[must_use]
    pub(crate) const fn autowrap(&self) -> bool {
        self.autowrap
    }

    #[must_use]
    pub(crate) const fn pending_wrap(&self) -> bool {
        self.pending_wrap
    }

    #[must_use]
    pub(crate) const fn scroll_region(&self) -> Option<(usize, usize)> {
        self.scroll_region
    }

    #[must_use]
    pub fn viewport_rows(&self) -> Vec<PhysicalRow> {
        match self.mode {
            GridMode::Main => self.main_rows.iter().cloned().collect(),
            GridMode::Alternate => self.alt_rows.clone(),
        }
    }

    /// Keep only the changes since `previous` was last drawn, for a grid rebuilt from a snapshot
    /// of `previous`'s pane (which starts with every row changed): a viewport row that shows what
    /// `previous`'s row at the same position shows (the same text, widths and resolved styles),
    /// and whose change there was already taken, is no longer changed.
    ///
    /// Nothing is unmarked when the grids differ in size or mode, or `previous` has a move not
    /// yet taken: its rows are not then where its drawn rows were. Otherwise the rebuild is not a
    /// move of this grid's rows either.
    pub fn keep_changes_since(&mut self, previous: &Self) {
        if self.width != previous.width
            || self.height != previous.height
            || self.mode != previous.mode
            || self.program_colors != previous.program_colors
            || previous.viewport_scroll != ViewportScroll::None
        {
            return;
        }
        let palette = &self.palette;
        let rows: &mut dyn Iterator<Item = &mut PhysicalRow> = match self.mode {
            GridMode::Main => &mut self.main_rows.iter_mut(),
            GridMode::Alternate => &mut self.alt_rows.iter_mut(),
        };
        for (index, row) in rows.take(self.height).enumerate() {
            let Some(old) = previous.viewport_row_ref(index) else {
                continue;
            };
            let same = row.cells.len() == old.cells.len()
                && row.cells.iter().zip(&old.cells).all(|(cell, old_cell)| {
                    cell.text == old_cell.text
                        && cell.width == old_cell.width
                        && cell.wide_continuation == old_cell.wide_continuation
                        && palette.get(cell.style) == previous.palette.get(old_cell.style)
                });
            if same && !old.changed {
                row.changed = false;
            }
        }
        // The rebuilt rows are where `previous`'s were: rebuilding moved none.
        self.viewport_scroll = ViewportScroll::None;
    }

    #[must_use]
    /// Which viewport rows changed since the last call, top to bottom, clearing the record. Rows
    /// that only moved (scrolled) keep what they recorded; see
    /// [`Self::take_viewport_scroll`] for how they moved.
    pub fn take_viewport_changes(&mut self) -> Vec<bool> {
        let height = self.height;
        let take = |row: &mut PhysicalRow| std::mem::replace(&mut row.changed, false);
        match self.mode {
            GridMode::Main => self.main_rows.iter_mut().take(height).map(take).collect(),
            GridMode::Alternate => self.alt_rows.iter_mut().take(height).map(take).collect(),
        }
    }

    pub fn viewport_row_ref(&self, row: usize) -> Option<&PhysicalRow> {
        match self.mode {
            GridMode::Main => self.main_rows.get(row),
            GridMode::Alternate => self.alt_rows.get(row),
        }
    }

    pub(crate) fn display_rows_unpadded(
        &self,
        scrollback_offset: usize,
        rows: usize,
    ) -> Vec<PhysicalRow> {
        let requested_rows = rows.max(self.height);
        match self.mode {
            GridMode::Main => self.main_display_rows(scrollback_offset, requested_rows),
            GridMode::Alternate => self.alt_display_rows(scrollback_offset, requested_rows),
        }
    }

    #[must_use]
    pub fn display_window(&self, window: GridRowWindow) -> ProjectedRows {
        let requested_rows = window.rows.max(self.height);
        let mut display_rows = self.display_rows_unpadded(window.scrollback_offset, requested_rows);
        let has_more_above =
            window.scrollback_offset.saturating_add(display_rows.len()) < self.display_row_count();
        if display_rows.len() < requested_rows {
            let missing = requested_rows.saturating_sub(display_rows.len());
            display_rows.resize_with(requested_rows, PhysicalRow::new);
            display_rows.rotate_right(missing);
        }
        ProjectedRows {
            rows: display_rows,
            has_more_above,
        }
    }

    #[must_use]
    pub fn display_rows(&self, scrollback_offset: usize, rows: usize) -> Vec<PhysicalRow> {
        self.display_window(GridRowWindow {
            scrollback_offset,
            rows,
        })
        .rows
    }

    #[must_use]
    pub fn scrollback_rows_hint(&self) -> usize {
        match self.mode {
            GridMode::Main => self
                .history_projected_row_count()
                .saturating_add(projected_pending_row_count(
                    &self.pending_history_cells,
                    self.width,
                ))
                .saturating_add(self.main_rows.len().saturating_sub(self.height)),
            GridMode::Alternate => 0,
        }
    }

    #[must_use]
    pub fn main_row_count(&self) -> usize {
        self.history_projected_row_count()
            .saturating_add(projected_pending_row_count(
                &self.pending_history_cells,
                self.width,
            ))
            .saturating_add(self.main_rows.len())
    }

    fn display_row_count(&self) -> usize {
        match self.mode {
            GridMode::Main => self.main_row_count(),
            GridMode::Alternate => self.alt_rows.len(),
        }
    }

    #[must_use]
    pub fn max_scrollback_offset(&self) -> usize {
        self.display_row_count().saturating_sub(self.height)
    }

    /// Materialize all retained main-screen rows.
    ///
    /// This is intentionally named as a slow path. Production render and resize
    /// code should use [`Self::display_rows`] with a bounded row count instead.
    #[must_use]
    pub fn all_main_rows_slow(&self) -> Vec<PhysicalRow> {
        self.display_rows(0, self.main_row_count())
    }

    /// Materialize retained main-screen content rows without viewport padding.
    ///
    /// The returned rows include retained scrollback and the live viewport up to
    /// the cursor/content extent, but exclude unused terminal rectangle rows.
    /// This is intended for transcript-style renderers that need terminal
    /// fidelity without fixed-pane padding.
    #[must_use]
    pub fn main_content_rows(&self) -> Vec<PhysicalRow> {
        let mut rows = self.main_content_rows_unbounded();
        trim_trailing_unused_rows(&mut rows);
        rows
    }

    /// The main screen's rows, by reference, when they are all its content: no history and no
    /// unfinished line above the screen.
    pub(crate) fn screen_only_main_rows(&self) -> Option<&VecDeque<PhysicalRow>> {
        (self.main_history.is_empty() && self.pending_history_cells.is_empty())
            .then_some(&self.main_rows)
    }

    /// Materialize the tail of retained main-screen content rows.
    #[must_use]
    pub fn main_content_tail_rows(&self, max_rows: usize) -> Vec<PhysicalRow> {
        if max_rows == 0 {
            return Vec::new();
        }
        let mut offset = 0;
        loop {
            let mut rows = self.main_display_rows(offset, max_rows);
            let before = rows.len();
            trim_trailing_unused_rows(&mut rows);
            let removed = before - rows.len();
            if removed == 0 || before == 0 {
                return rows;
            }
            offset = offset.saturating_add(removed);
            if !rows.is_empty() {
                return self.main_display_rows(offset, max_rows);
            }
        }
    }

    #[must_use]
    pub fn snapshot(&self, scrollback_offset: usize, rows: usize) -> GridSnapshot {
        GridSnapshot::from_grid(self, scrollback_offset, rows)
    }

    pub(crate) fn reset(&mut self) {
        let width = u16::try_from(self.width).unwrap_or(u16::MAX);
        let height = u16::try_from(self.height).unwrap_or(u16::MAX);
        if let Ok(mut reset) = Self::new(width, height, self.limits) {
            self.hand_over_history();
            reset.evicted_text = self.evicted_text.take();
            // The screen's lines went too, and one that was open.
            reset.evicted_lines = self.search_settled_line() + u64::from(height) + 1;
            reset.revision = self.revision;
            reset.content_revision = self.content_revision;
            reset.display_erase_revision = self.display_erase_revision.wrapping_add(1);
            reset.history_erase_revision = self.history_erase_revision.wrapping_add(1);
            reset.viewport_scroll_revision = self.viewport_scroll_revision;
            reset.region_history_scroll = self.region_history_scroll;
            reset.viewport_scroll = ViewportScroll::Unknown;
            reset.reset_revision = self.reset_revision.wrapping_add(1);
            reset.bump_content_revision();
            reset.restore_damage(self.take_damage_for_reset());
            reset.synchronized.retain_committed = self.synchronized.retain_committed;
            reset.synchronized.committed = self.synchronized.committed.take();
            *self = reset;
        }
    }

    /// Whether the output applied so far leaves a synchronized update (DEC mode 2026) open.
    #[must_use]
    pub const fn synchronized_update(&self) -> bool {
        self.synchronized.open
    }

    /// How many synchronized updates (DEC mode 2026) the output applied so far has finished.
    #[must_use]
    pub const fn synchronized_updates_ended(&self) -> u64 {
        self.synchronized.ended
    }

    /// Control whether this grid retains a relay snapshot of its last finished synchronized
    /// update (DEC mode 2026) for [`Self::write_committed_frame_since`].
    ///
    /// Defaults to `false`. Source grids serving live replicas may enable this so back-to-back
    /// synchronized updates (closing frame N and opening frame N+1 inside one write) still yield
    /// finished frame N rather than exposing partial frame N+1.
    pub fn set_retain_committed_sync_frame(&mut self, enabled: bool) {
        self.synchronized.retain_committed = enabled;
        if !enabled {
            self.synchronized.committed = None;
        }
    }

    /// Revision that [`Self::write_committed_frame_since`] would currently encode.
    ///
    /// When a synchronized update is open and a committed snapshot exists, this is the snapshot's
    /// revision (the last finished frame); otherwise it is the live grid's revision.
    #[must_use]
    pub fn committed_frame_revision(&self) -> u64 {
        match &self.synchronized.committed {
            Some(committed) if self.synchronized.open => committed.grid.revision,
            _ => self.revision,
        }
    }

    /// Force-close an open synchronized update (for example, after a timeout on a program that
    /// never sent CSI ? 2026 l), committing the current grid state so replicas receive it.
    ///
    /// Returns `true` if an open update was closed.
    pub fn reset_synchronized_update(&mut self) -> bool {
        if !self.synchronized.open {
            return false;
        }
        self.synchronized.ended = self.synchronized.ended.wrapping_add(1);
        self.synchronized.open = false;
        self.bump_revision();
        if self.synchronized.retain_committed {
            self.sync_committed_grid();
        }
        true
    }

    /// Open or close a synchronized update.
    ///
    /// Either is a change replicas are sent a frame for, even with no cell changed: a replica
    /// holding its last finished frame learns this way that the next one finished, before the
    /// program begins drawing another.
    pub(crate) fn set_synchronized_update(&mut self, open: bool) {
        if self.synchronized.open == open {
            return;
        }
        if open {
            if self.synchronized.retain_committed {
                self.sync_committed_grid();
            }
            self.synchronized.open = true;
            self.bump_revision();
        } else {
            self.synchronized.ended = self.synchronized.ended.wrapping_add(1);
            self.synchronized.open = false;
            self.bump_revision();
            if self.synchronized.retain_committed {
                self.sync_committed_grid();
            }
        }
    }

    pub(super) fn sync_committed_grid(&mut self) {
        let mut committed = self.synchronized.committed.take().unwrap_or_else(|| {
            // Screen only: the relay holds the last finished frame, not a second copy of the
            // history (`write_committed_frame_since` sends replicas no history lines through
            // it; a history the replica lacks is fetched from the live grid as scrollback).
            let grid = Self::new(
                u16::try_from(self.width).unwrap_or(u16::MAX),
                u16::try_from(self.height).unwrap_or(u16::MAX),
                COMMITTED_SYNC_GRID_LIMITS,
            )
            .expect("committed sync grid matches live grid dimensions");
            Box::new(CommittedSyncGrid {
                grid,
                from_source: frame::ReplicaCursor::default(),
                scratch: Vec::new(),
            })
        });
        if committed.from_source.epoch == 0 || committed.grid.revision != self.revision {
            let _ = self.write_frame_since(committed.from_source, 0, &mut committed.scratch);
            if committed
                .grid
                .apply_frame(&committed.scratch, &mut committed.from_source)
                .is_err()
            {
                committed.from_source = frame::ReplicaCursor::default();
                let _ = self.write_frame_since(committed.from_source, 0, &mut committed.scratch);
                let _ = committed
                    .grid
                    .apply_frame(&committed.scratch, &mut committed.from_source);
            }
            // A full-screen redraw's frame is large; the next is usually a few rows.
            committed.scratch.clear();
            committed
                .scratch
                .shrink_to(COMMITTED_SYNC_SCRATCH_RETAINED_BYTES);
        }
        self.synchronized.committed = Some(committed);
    }

    /// Bytes this grid's committed relay snapshot holds (see
    /// [`Self::set_retain_committed_sync_frame`]): none until a program uses synchronized
    /// updates.
    #[must_use]
    pub fn committed_sync_frame_bytes(&self) -> usize {
        self.synchronized.committed.as_ref().map_or(0, |committed| {
            committed
                .grid
                .retained_capacity_bytes()
                .unwrap_or(usize::MAX)
                .saturating_add(committed.scratch.capacity())
        })
    }

    pub(crate) fn bump_revision(&mut self) {
        self.revision = self.revision.saturating_add(1);
    }

    pub(crate) fn bump_content_revision(&mut self) {
        self.content_revision = self.content_revision.saturating_add(1);
        self.bump_revision();
    }

    const fn cursor_absolute_row(&self) -> usize {
        self.cursor.row
    }

    fn active_row_mut(&mut self, absolute_row: usize) -> &mut PhysicalRow {
        match self.mode {
            GridMode::Main => &mut self.main_rows[absolute_row],
            GridMode::Alternate => &mut self.alt_rows[absolute_row],
        }
    }

    fn replace_active_row(&mut self, absolute_row: usize, cells: Vec<Cell>) {
        let wrapped = self.active_row_mut(absolute_row).wrapped();
        let cells = normalized_visual_cells(cells, self.width);
        let mut row = PhysicalRow::new();
        row.set_wrapped(wrapped);
        for (col, cell) in cells.into_iter().enumerate() {
            row.set_cell(col, cell);
        }
        *self.active_row_mut(absolute_row) = row;
    }

    const fn viewport_absolute_row(row: usize) -> usize {
        row
    }

    /// Interned style used to fill erased or newly exposed cells (BCE).
    fn erase_style(&mut self) -> StyleId {
        let fill = self.current_style.erase_fill();
        if fill == Style::default() {
            return StyleId::DEFAULT;
        }
        self.intern_style(fill)
    }

    fn intern_style(&mut self, mut style: Style) -> StyleId {
        if self.palette.len() >= self.palette_compact_after {
            let _ = self.compact_palette();
        }
        if let Some(link) = style.link {
            self.register_link(link, &mut style);
        }
        self.palette.intern(style)
    }

    /// Make the palette hold the hyperlink a style being interned names: the open one, kept
    /// only once a cell shows it. A style naming a link the grid no longer knows (a saved
    /// cursor's, restored after its link closed and the palette dropped it) shows no link.
    #[cold]
    fn register_link(&mut self, link: LinkId, style: &mut Style) {
        if self.palette.has_link(link) {
            return;
        }
        match &self.open_link {
            Some(open) if open.link_id() == link => {
                self.palette.add_link(open.clone());
            }
            _ => style.link = None,
        }
    }

    /// Open the OSC 8 hyperlink `link` for the cells printed next, or close the open one
    /// (`None`).
    pub(crate) fn set_hyperlink(&mut self, link: Option<Hyperlink>) {
        self.current_style.link = link.as_ref().map(Hyperlink::link_id);
        self.open_link = link;
        self.bump_revision();
    }

    /// The OSC 8 hyperlink open for the cells printed next.
    #[must_use]
    pub const fn open_hyperlink(&self) -> Option<&Hyperlink> {
        self.open_link.as_ref()
    }

    /// Reclaim styles from the palette that are no longer referenced by any live cell
    /// on the main screen, alternate screen, or retained scrollback history.
    ///
    /// Returns the number of dead styles removed. When any style is removed, all live
    /// cell style ids are remapped in place and downstream replicas are scheduled for a
    /// reset frame so their palettes remain consistent.
    pub fn compact_palette(&mut self) -> usize {
        let old_len = self.palette.len();
        if old_len <= 1 {
            self.palette_compact_after = PALETTE_COMPACT_THRESHOLD;
            return 0;
        }
        let mut used = vec![false; old_len];
        used[0] = true; // StyleId::DEFAULT is always id 0.
        for row in self.main_rows.iter().chain(self.alt_rows.iter()) {
            for cell in &row.cells {
                if let Some(slot) = used.get_mut(cell.style.0 as usize) {
                    *slot = true;
                }
            }
        }
        for cell in &self.pending_history_cells {
            if let Some(slot) = used.get_mut(cell.style.0 as usize) {
                *slot = true;
            }
        }
        for line in &self.main_history {
            match &line.cells {
                LineCells::Compact(compact) => compact.mark_used_styles(&mut used),
                LineCells::Cells(cells) => {
                    for cell in cells {
                        if let Some(slot) = used.get_mut(cell.style.0 as usize) {
                            *slot = true;
                        }
                    }
                }
            }
        }
        let live_count = used.iter().filter(|&&is_used| is_used).count();
        self.palette_compact_after = live_count.saturating_mul(2).max(PALETTE_COMPACT_THRESHOLD);
        if live_count == old_len {
            return 0;
        }

        let old_styles = self.palette.styles();
        let mut new_styles = Vec::with_capacity(live_count);
        let mut remap = vec![0_u32; old_len];
        for (old_id, &is_used) in used.iter().enumerate() {
            if is_used {
                let new_id = u32::try_from(new_styles.len()).unwrap_or(u32::MAX);
                remap[old_id] = new_id;
                new_styles.push(old_styles[old_id]);
            }
        }

        for row in self.main_rows.iter_mut().chain(self.alt_rows.iter_mut()) {
            for cell in &mut row.cells {
                if let Some(&new_id) = remap.get(cell.style.0 as usize) {
                    cell.style = StyleId(new_id);
                }
            }
        }
        for cell in &mut self.pending_history_cells {
            if let Some(&new_id) = remap.get(cell.style.0 as usize) {
                cell.style = StyleId(new_id);
            }
        }
        for line in &mut self.main_history {
            match &mut line.cells {
                LineCells::Compact(compact) => compact.remap_styles(&remap),
                LineCells::Cells(cells) => {
                    for cell in cells {
                        if let Some(&new_id) = remap.get(cell.style.0 as usize) {
                            cell.style = StyleId(new_id);
                        }
                    }
                }
            }
        }

        let mut palette = StylePalette::from_styles(new_styles).with_links_of(&self.palette);
        palette.retain_named_links();
        self.palette = palette;
        self.interned_style = None;
        self.log_reset();
        old_len - live_count
    }

    fn fill_viewport_row(&mut self, row: usize, style: StyleId) {
        let width = self.width;
        let absolute = Self::viewport_absolute_row(row);
        self.active_row_mut(absolute).erase(width, style);
    }

    fn effective_scroll_region(&self) -> (usize, usize) {
        self.scroll_region
            .unwrap_or((0, self.height.saturating_sub(1)))
    }

    /// Scroll rows `top..=bottom` up by `count`, dropping the rows that leave. `continues` says
    /// that row `bottom` runs on into the row exposed under it.
    fn scroll_region_up(&mut self, top: usize, bottom: usize, count: usize, continues: bool) {
        if top > bottom || bottom >= self.height {
            return;
        }
        if top == 0 && bottom == self.height.saturating_sub(1) {
            self.viewport_scroll_revision = self
                .viewport_scroll_revision
                .wrapping_add(u64::try_from(count.min(bottom - top + 1)).unwrap_or(u64::MAX));
        }
        let fill = self.erase_style();
        let lines = count.min(bottom - top + 1);
        self.note_viewport_scroll(top, bottom, i64::try_from(lines).unwrap_or(i64::MAX));
        if !continues {
            self.end_line_at(bottom);
        }
        // One rotation of the region's rows, then the exposed rows blanked: O(rows), not
        // O(lines x rows) clones of every cell.
        self.viewport_rows_mut(top, bottom).rotate_left(lines);
        for row in bottom + 1 - lines..=bottom {
            self.fill_viewport_row(row, fill);
        }
    }

    /// Viewport rows `top..=bottom` of the active screen as one slice.
    fn viewport_rows_mut(&mut self, top: usize, bottom: usize) -> &mut [PhysicalRow] {
        let (top, bottom) = (
            Self::viewport_absolute_row(top),
            Self::viewport_absolute_row(bottom),
        );
        match self.mode {
            GridMode::Main => &mut self.main_rows.make_contiguous()[top..=bottom],
            GridMode::Alternate => &mut self.alt_rows[top..=bottom],
        }
    }

    pub(crate) fn scroll_region_down(&mut self, top: usize, bottom: usize, count: usize) {
        if top > bottom || bottom >= self.height {
            return;
        }
        let fill = self.erase_style();
        let lines = count.min(bottom - top + 1);
        self.note_viewport_scroll(top, bottom, -i64::try_from(lines).unwrap_or(i64::MAX));
        self.viewport_rows_mut(top, bottom).rotate_right(lines);
        for row in top..top + lines {
            self.fill_viewport_row(row, fill);
        }
    }

    /// End the line on row `bottom`, the last of rows about to scroll up. What it ran on into
    /// stays below them: still marked, the line would join whatever is printed under it next.
    fn end_line_at(&mut self, bottom: usize) {
        self.active_row_mut(bottom).set_wrapped(false);
    }

    /// Scroll up the active scroll region (SU). Rows leaving the top of the main screen enter
    /// history.
    pub(crate) fn scroll_up(&mut self, count: usize) {
        let (top, bottom) = self.effective_scroll_region();
        if self.mode == GridMode::Main && top == 0 {
            self.scroll_region_into_history(bottom, count, false);
        } else {
            self.scroll_region_up(top, bottom, count, false);
        }
        self.bump_content_revision();
    }

    /// Scroll the main screen's rows `0..=bottom` up by `count`, moving the rows that leave into
    /// history; the rows below stay. `continues` says that row `bottom` runs on into the row
    /// exposed under it.
    fn scroll_region_into_history(&mut self, bottom: usize, count: usize, continues: bool) {
        let lines = count.min(bottom + 1);
        let moved = u64::try_from(lines).unwrap_or(u64::MAX);
        if bottom + 1 == self.height {
            self.viewport_scroll_revision = self.viewport_scroll_revision.wrapping_add(moved);
        } else {
            self.region_history_scroll = RegionHistoryScroll {
                rows: self.region_history_scroll.rows.wrapping_add(moved),
                bottom,
            };
        }
        self.note_viewport_scroll(0, bottom, i64::try_from(lines).unwrap_or(i64::MAX));
        if !continues {
            self.end_line_at(bottom);
        }
        let fill = self.erase_style();
        for _ in 0..lines {
            let mut row = self.main_rows.pop_front().unwrap_or_default();
            self.push_history_row(&mut row);
            row.erase(self.width, fill);
            // Near the end of the screen, where regions end, this moves only the rows below.
            self.main_rows.insert(bottom, row);
        }
        self.total_scrolled_rows = self.total_scrolled_rows.saturating_add(moved);
        self.evict_excess_history();
    }

    /// Scroll the whole main screen up by a row, which enters history: what plain output does
    /// for every line.
    fn scroll_up_one(&mut self) {
        self.viewport_scroll_revision = self.viewport_scroll_revision.wrapping_add(1);
        self.note_viewport_scroll(0, self.height.saturating_sub(1), 1);
        let fill = self.erase_style();
        let mut row = self.main_rows.pop_front().unwrap_or_default();
        self.push_history_row(&mut row);
        row.erase(self.width, fill);
        self.main_rows.push_back(row);
        self.total_scrolled_rows = self.total_scrolled_rows.saturating_add(1);
        self.evict_excess_history();
    }

    /// Whether content before the retained history is unavailable. Legacy
    /// snapshots conservatively report truncation when provenance is unknown.
    #[must_use]
    pub const fn history_truncated(&self) -> bool {
        self.history_truncated
    }

    /// Collect the text of history lines as they leave the grid (beyond the scrollback
    /// limit, or cleared by erasing scrollback or a reset), for [`Self::take_evicted_text`].
    /// With [`crate::content_text`] of what remains, this gives a complete plain-text log of
    /// unbounded output from a bounded grid. Off by default; turning it off discards what was
    /// collected.
    pub fn collect_evicted_text(&mut self, enabled: bool) {
        self.evicted_text = enabled.then(|| self.evicted_text.take().unwrap_or_default());
    }

    /// Text of the history lines that left the grid since last taken, in order, each line
    /// ending in a newline (as [`crate::content_text`] formats lines). Empty unless collected.
    pub fn take_evicted_text(&mut self) -> String {
        self.evicted_text.as_mut().map_or_default(std::mem::take)
    }

    /// Collect the text of all retained history, which is about to be dropped.
    fn hand_over_history(&mut self) {
        if self.evicted_text.is_none() {
            return;
        }
        // One line decoded at a time.
        let lines = std::mem::take(&mut self.main_history);
        for line in &lines {
            self.hand_over_line(&line.cells(), true);
        }
        self.main_history = lines;
        let pending = self.pending_history_cells.clone();
        self.hand_over_line(&pending, false);
    }

    /// Collect the text of `cells`, a whole line (`complete`) or the start of an open one.
    fn hand_over_line(&mut self, cells: &[Cell], complete: bool) {
        let Some(text) = self.evicted_text.as_mut() else {
            return;
        };
        let start = text.len();
        for cell in cells.iter().filter(|cell| !cell.is_wide_continuation()) {
            text.push_str(cell.text());
        }
        if complete {
            let end = text[start..].trim_end().len();
            text.truncate(start + end);
            text.push('\n');
        }
    }

    /// Number of logical lines addressable by `history_slice` in this capture.
    /// Includes the pending open line when present; unrelated to projected rows.
    #[must_use]
    pub fn history_line_count(&self) -> usize {
        self.main_history.len() + usize::from(!self.pending_history_cells.is_empty())
    }

    /// Map a completed-history cell boundary between presentation widths.
    ///
    /// Coordinates are relative to the retained history prefix of this exact
    /// grid capture, not durable identities across mutations. Pending/live rows
    /// are deliberately excluded. `work` bounds cells inspected, including empty
    /// lines, and is charged before scanning each line.
    ///
    /// # Errors
    /// Rejects zero widths, exhausted work, unavailable rows, and positions
    /// inside wide cells or trimmed padding.
    pub fn history_position_at_width(
        &self,
        row: usize,
        column: usize,
        width: usize,
        work: &mut usize,
    ) -> Result<(usize, usize), HistorySliceError> {
        self.map_history_position(row, column, width, work, false)
    }

    fn map_history_position(
        &self,
        row: usize,
        column: usize,
        width: usize,
        work: &mut usize,
        allow_blank: bool,
    ) -> Result<(usize, usize), HistorySliceError> {
        if width == 0 || column >= self.width {
            return Err(HistorySliceError::Unavailable);
        }
        let mut old_start = 0usize;
        let mut new_start = 0usize;
        for line in &self.main_history {
            // Counted at both widths; a line passed over is not decoded.
            let charge = line.counting_work().saturating_mul(2);
            *work = work
                .checked_sub(charge)
                .ok_or(HistorySliceError::BudgetExhausted)?;
            let old_count = line.projected_row_count(self.width);
            let new_count = line.count_rows(width);
            if row < old_start.saturating_add(old_count) {
                // Both anchor conversions scan the line.
                let charge = line.cells.len().max(1).saturating_mul(8);
                *work = work
                    .checked_sub(charge)
                    .ok_or(HistorySliceError::BudgetExhausted)?;
                let local_row = row - old_start;
                let logical = crate::reflow::logical_column_for_row_retained(
                    &line.cells(),
                    self.width,
                    local_row,
                    false,
                )
                .and_then(|start| start.checked_add(column))
                .ok_or(HistorySliceError::Unavailable)?;
                if allow_blank && logical >= logical_width(&line.cells()) {
                    return new_start
                        .checked_add(logical / width)
                        .map(|row| (row, logical % width))
                        .ok_or(HistorySliceError::BudgetExhausted);
                }
                let old_row = crate::reflow::row_for_logical_column_retained(
                    &line.cells(),
                    self.width,
                    logical,
                    false,
                )
                .ok_or(HistorySliceError::Unavailable)?;
                if old_row != local_row {
                    return Err(HistorySliceError::Unavailable);
                }
                let new_row = crate::reflow::row_for_logical_column_retained(
                    &line.cells(),
                    width,
                    logical,
                    false,
                )
                .filter(|row| *row < new_count)
                .ok_or(HistorySliceError::Unavailable)?;
                let start = crate::reflow::logical_column_for_row_retained(
                    &line.cells(),
                    width,
                    new_row,
                    false,
                )
                .ok_or(HistorySliceError::Unavailable)?;
                return Ok((new_start + new_row, logical - start));
            }
            old_start = old_start
                .checked_add(old_count)
                .ok_or(HistorySliceError::BudgetExhausted)?;
            new_start = new_start
                .checked_add(new_count)
                .ok_or(HistorySliceError::BudgetExhausted)?;
        }
        Err(HistorySliceError::Unavailable)
    }

    /// Count padded main-screen rows at a presentation width without using a
    /// cell position as an end marker (the final cell may be a wide continuation).
    ///
    /// # Errors
    /// Rejects zero width and captures exceeding the allocation budget.
    pub fn main_row_count_at_width(
        &self,
        width: usize,
        budget: &mut usize,
    ) -> Result<usize, HistorySliceError> {
        if width == 0 {
            return Err(HistorySliceError::Unavailable);
        }
        let count = self.main_row_count();
        if width == self.width {
            return Ok(count);
        }
        let working = count
            .checked_mul(self.width)
            .and_then(|cells| cells.checked_mul(std::mem::size_of::<Cell>() + 1))
            .ok_or(HistorySliceError::BudgetExhausted)?;
        *budget = budget
            .checked_sub(working)
            .ok_or(HistorySliceError::BudgetExhausted)?;
        let rows = self
            .try_display_rows_charged(0, count, true, budget)
            .ok_or(HistorySliceError::BudgetExhausted)?;
        let mut cells = Vec::new();
        let mut total = 0usize;
        for (index, physical) in rows.iter().enumerate() {
            let text_bytes = physical
                .cells()
                .iter()
                .try_fold(0usize, |total, cell| total.checked_add(cell.text().len()))
                .ok_or(HistorySliceError::BudgetExhausted)?;
            *budget = budget
                .checked_sub(text_bytes)
                .ok_or(HistorySliceError::BudgetExhausted)?;
            cells.extend(row_logical_cells(physical, self.width));
            if !physical.wrapped() || index + 1 == rows.len() {
                total = total
                    .checked_add(crate::reflow::projected_logical_line_row_count_retained(
                        &cells, width, true,
                    ))
                    .ok_or(HistorySliceError::BudgetExhausted)?;
                cells.clear();
            }
        }
        Ok(total)
    }

    /// Map a position in the retained main screen into another presentation width.
    /// Unlike `history_position_at_width`, includes pending and live rows and
    /// preserves explicit row padding. Positions belong to this capture only.
    /// `budget` bounds source materialization; work is bounded by admitted cells.
    ///
    /// # Errors
    /// Rejects unavailable rows, zero widths, wide-cell interiors, and captures
    /// exceeding the caller's allocation budget.
    pub fn main_position_at_width(
        &self,
        row: usize,
        column: usize,
        width: usize,
        budget: &mut usize,
    ) -> Result<(usize, usize), HistorySliceError> {
        let count = self.main_row_count();
        if row >= count || column >= self.width || width == 0 {
            return Err(HistorySliceError::Unavailable);
        }
        if width == self.width {
            let rows = self
                .try_display_rows_charged(count - row - 1, 1, true, budget)
                .ok_or(HistorySliceError::BudgetExhausted)?;
            let physical = rows.first().ok_or(HistorySliceError::Unavailable)?;
            if physical
                .cells()
                .get(column)
                .is_some_and(Cell::is_wide_continuation)
            {
                return Err(HistorySliceError::Unavailable);
            }
            return Ok((row, column));
        }
        // The padded logical working copy can contain every source cell. Charge
        // it separately from the physical snapshot, before allocating either.
        let working = count
            .checked_mul(self.width)
            .and_then(|cells| cells.checked_mul(std::mem::size_of::<Cell>() + 1))
            .ok_or(HistorySliceError::BudgetExhausted)?;
        *budget = budget
            .checked_sub(working)
            .ok_or(HistorySliceError::BudgetExhausted)?;
        let rows = self
            .try_display_rows_charged(0, count, true, budget)
            .ok_or(HistorySliceError::BudgetExhausted)?;
        let mut cells = Vec::new();
        let mut start = 0usize;
        let mut projected_start = 0usize;
        let mut anchor = None;
        for (index, physical) in rows.iter().enumerate() {
            if index == row {
                anchor = Some(
                    (index - start)
                        .checked_mul(self.width)
                        .and_then(|prefix| prefix.checked_add(column))
                        .ok_or(HistorySliceError::BudgetExhausted)?,
                );
            }
            let text_bytes = physical
                .cells()
                .iter()
                .try_fold(0usize, |total, cell| total.checked_add(cell.text().len()))
                .ok_or(HistorySliceError::BudgetExhausted)?;
            *budget = budget
                .checked_sub(text_bytes)
                .ok_or(HistorySliceError::BudgetExhausted)?;
            cells.extend(row_logical_cells(physical, self.width));
            if !physical.wrapped() || index + 1 == rows.len() {
                if let Some(anchor) = anchor {
                    let mapped_row =
                        crate::reflow::row_for_logical_column_retained(&cells, width, anchor, true)
                            .ok_or(HistorySliceError::Unavailable)?;
                    let mapped_start = crate::reflow::logical_column_for_row_retained(
                        &cells, width, mapped_row, true,
                    )
                    .ok_or(HistorySliceError::Unavailable)?;
                    return Ok((projected_start + mapped_row, anchor - mapped_start));
                }
                projected_start = projected_start
                    .checked_add(crate::reflow::projected_logical_line_row_count_retained(
                        &cells, width, true,
                    ))
                    .ok_or(HistorySliceError::BudgetExhausted)?;
                cells.clear();
                start = index + 1;
            }
        }
        Err(HistorySliceError::Unavailable)
    }

    /// Map an execution-relative main-screen position into capture projection
    /// coordinates. Negative rows address retained history, not the alternate
    /// screen. Uses the same logical lines as `captured_anchor_at_width`.
    ///
    /// # Errors
    /// Rejects evicted rows, wide-cell interiors, and exhausted work budgets.
    pub fn captured_position_at_width(
        &self,
        row: i64,
        column: usize,
        width: usize,
        budget: &mut usize,
    ) -> Result<(usize, usize), HistorySliceError> {
        if width == 0 || column >= self.width {
            return Err(HistorySliceError::Unavailable);
        }
        let history = self.history_projected_row_count();
        let pending = projected_pending_row_count(&self.pending_history_cells, self.width);
        let base = history
            .checked_add(pending)
            .ok_or(HistorySliceError::BudgetExhausted)?;
        let absolute = i64::try_from(base)
            .ok()
            .and_then(|base| base.checked_add(row))
            .and_then(|row| usize::try_from(row).ok())
            .ok_or(HistorySliceError::Unavailable)?;
        if absolute < history {
            return self.map_history_position(absolute, column, width, budget, true);
        }
        let mut line_index = self.main_history.len();
        let mut logical = logical_width(&self.pending_history_cells);
        if absolute < base {
            let origin = crate::reflow::logical_column_for_row_retained(
                &self.pending_history_cells,
                self.width,
                absolute - history,
                false,
            )
            .ok_or(HistorySliceError::Unavailable)?;
            return self.captured_anchor_at_width(line_index, origin + column, width, budget);
        }
        let target = absolute - base;
        for (index, physical) in self.main_rows.iter().enumerate() {
            *budget = budget
                .checked_sub(physical.cells().len().max(1))
                .ok_or(HistorySliceError::BudgetExhausted)?;
            if index == target {
                if physical
                    .cells()
                    .get(column)
                    .is_some_and(Cell::is_wide_continuation)
                {
                    return Err(HistorySliceError::InvalidOffset);
                }
                return self.captured_anchor_at_width(line_index, logical + column, width, budget);
            }
            if physical.wrapped() {
                logical = logical
                    .checked_add(self.width)
                    .ok_or(HistorySliceError::BudgetExhausted)?;
            } else {
                line_index += 1;
                logical = 0;
            }
        }
        Err(HistorySliceError::Unavailable)
    }

    /// Resolve a capture-wide logical anchor using the same line boundaries as
    /// history slices followed by main-row slices. Completed history is trimmed;
    /// a pending prefix joins the first main line, whose admitted padding remains.
    /// Unlike resize mapping, this does not discard blank main rows.
    ///
    /// # Errors
    /// Rejects invalid anchors, zero widths, and exhausted materialization budgets.
    pub fn captured_anchor_at_width(
        &self,
        line_index: usize,
        column: usize,
        width: usize,
        budget: &mut usize,
    ) -> Result<(usize, usize), HistorySliceError> {
        if width == 0 {
            return Err(HistorySliceError::Unavailable);
        }
        let mut projected_start = 0usize;
        for (index, line) in self.main_history.iter().enumerate() {
            // Only the line asked for is decoded; the rows of those before it are counted.
            let charge = if index == line_index {
                line.cells.decoded_bytes()
            } else {
                line.counting_work()
            };
            *budget = budget
                .checked_sub(charge)
                .ok_or(HistorySliceError::BudgetExhausted)?;
            if index == line_index {
                return captured_line_position(
                    &line.cells(),
                    column,
                    width,
                    false,
                    projected_start,
                );
            }
            projected_start = projected_start
                .checked_add(line.count_rows(width))
                .ok_or(HistorySliceError::BudgetExhausted)?;
        }
        *budget = budget
            .checked_sub(history_cells_bytes(&self.pending_history_cells))
            .ok_or(HistorySliceError::BudgetExhausted)?;
        let mut cells = try_clone_cells(&self.pending_history_cells)
            .ok_or(HistorySliceError::BudgetExhausted)?;
        let mut index = self.main_history.len();
        for (row_index, row) in self.main_rows.iter().enumerate() {
            let padded = if row.wrapped() {
                self.width
            } else {
                row.cells().len().max(1)
            };
            let charge = padded
                .checked_mul(std::mem::size_of::<Cell>() + 1)
                .and_then(|charge| charge.checked_add(history_cells_bytes(row.cells())))
                .ok_or(HistorySliceError::BudgetExhausted)?;
            *budget = budget
                .checked_sub(charge)
                .ok_or(HistorySliceError::BudgetExhausted)?;
            cells.extend(row_logical_cells(row, padded));
            if !row.wrapped() || row_index + 1 == self.main_rows.len() {
                if index == line_index {
                    return captured_line_position(&cells, column, width, true, projected_start);
                }
                projected_start = projected_start
                    .checked_add(crate::reflow::projected_logical_line_row_count_retained(
                        &cells, width, true,
                    ))
                    .ok_or(HistorySliceError::BudgetExhausted)?;
                cells.clear();
                index += 1;
            }
        }
        Err(HistorySliceError::Unavailable)
    }

    /// Read a bounded slice without allocating or projecting physical rows.
    ///
    /// The caller must bind `revision` and `line_index` to one capture identity;
    /// revisions alone do not identify different grids. Completed retained lines
    /// precede the optional pending line. Evicted lines cannot be reconstructed.
    ///
    /// # Errors
    /// Rejects stale revisions, unavailable lines, offsets inside wide cells,
    /// and budgets that cannot make progress. `max_text_bytes` counts source
    /// UTF-8 only, not serialized metadata or envelope overhead.
    pub fn history_slice(
        &self,
        revision: u64,
        line_index: usize,
        cell_offset: usize,
        max_columns: usize,
        max_text_bytes: usize,
    ) -> Result<HistorySlice<'_>, HistorySliceError> {
        if revision != self.revision {
            return Err(HistorySliceError::StaleRevision);
        }
        let (cells, terminal_end) = if let Some(line) = self.main_history.get(line_index) {
            (line.cells(), HistorySliceEnd::HardBreak)
        } else if line_index == self.main_history.len() && !self.pending_history_cells.is_empty() {
            (
                std::borrow::Cow::Borrowed(self.pending_history_cells.as_slice()),
                HistorySliceEnd::Open,
            )
        } else {
            return Err(HistorySliceError::Unavailable);
        };
        let mut offset = 0_usize;
        let mut start = 0;
        while start < cells.len() && offset < cell_offset {
            offset = offset
                .checked_add(usize::from(cells[start].width()))
                .ok_or(HistorySliceError::InvalidOffset)?;
            start += 1;
        }
        if offset != cell_offset {
            return Err(HistorySliceError::InvalidOffset);
        }
        let mut end = start;
        let mut columns = 0_usize;
        let mut bytes = 0_usize;
        for cell in &cells[start..] {
            let Some(next_columns) = columns.checked_add(usize::from(cell.width())) else {
                break;
            };
            let Some(next_bytes) = bytes.checked_add(cell.text().len()) else {
                break;
            };
            if next_columns > max_columns || next_bytes > max_text_bytes {
                break;
            }
            columns = next_columns;
            bytes = next_bytes;
            end += 1;
        }
        if end == start && start < cells.len() {
            return Err(HistorySliceError::BudgetExhausted);
        }
        let terminal = end == cells.len();
        Ok(HistorySlice {
            cells: match cells {
                std::borrow::Cow::Borrowed(cells) => std::borrow::Cow::Borrowed(&cells[start..end]),
                std::borrow::Cow::Owned(mut cells) => {
                    cells.truncate(end);
                    cells.drain(..start);
                    std::borrow::Cow::Owned(cells)
                }
            },
            next_cell_offset: offset + columns,
            end: if terminal {
                terminal_end
            } else {
                HistorySliceEnd::Continue
            },
        })
    }

    /// Read a bounded fragment of an immutable main-screen row, even while
    /// the alternate screen is active. `Open` means the row soft-wraps into
    /// the next row; `Continue` means another slice of this row is required.
    /// Physical row boundaries and implicit trailing blanks remain significant:
    /// callers join wrapped rows using the capture width, not slice length.
    ///
    /// # Errors
    /// Rejects stale revisions, missing rows, wide-continuation offsets and
    /// budgets too small to return the next complete cell.
    pub fn main_row_slice(
        &self,
        revision: u64,
        row_index: usize,
        cell_offset: usize,
        max_columns: usize,
        max_text_bytes: usize,
    ) -> Result<HistorySlice<'_>, HistorySliceError> {
        if revision != self.revision {
            return Err(HistorySliceError::StaleRevision);
        }
        let row = self
            .main_rows
            .get(row_index)
            .ok_or(HistorySliceError::Unavailable)?;
        let cells = row.cells();
        if cell_offset > cells.len()
            || cells
                .get(cell_offset)
                .is_some_and(Cell::is_wide_continuation)
        {
            return Err(HistorySliceError::InvalidOffset);
        }
        let mut end = cell_offset;
        let mut bytes = 0_usize;
        while let Some(cell) = cells.get(end) {
            let span = usize::from(cell.width()).max(1).min(cells.len() - end);
            let next = end + span;
            let next_bytes = bytes
                .checked_add(cell.text().len())
                .ok_or(HistorySliceError::BudgetExhausted)?;
            if next - cell_offset > max_columns || next_bytes > max_text_bytes {
                break;
            }
            end = next;
            bytes = next_bytes;
        }
        if end == cell_offset && end < cells.len() {
            return Err(HistorySliceError::BudgetExhausted);
        }
        Ok(HistorySlice {
            cells: std::borrow::Cow::Borrowed(&cells[cell_offset..end]),
            next_cell_offset: end,
            end: if end < cells.len() {
                HistorySliceEnd::Continue
            } else if row.wrapped() {
                HistorySliceEnd::Open
            } else {
                HistorySliceEnd::HardBreak
            },
        })
    }

    /// Move a row leaving the screen into history. Its cells are taken (the row keeps its
    /// storage, to be reused) and join the logical line they belong to. A row that is a whole line
    /// is copied out of the row itself; any other line gathers in the pending buffer, which keeps
    /// its storage too, and is copied out at its exact size once complete.
    fn push_history_row(&mut self, row: &mut PhysicalRow) {
        #[cfg(test)]
        if tests::PUSH_CELL_BY_CELL.get() {
            self.push_history_row_cell_by_cell(row);
            return;
        }
        self.log_pending_change();
        let wrapped = row.wrapped();
        let start = self.pending_history_cells.len();
        // Padding is only needed for a soft-wrapped row, written up to the edge: its unstored
        // tail is spaces that belong to the line ([`row_logical_cells`] of the row).
        let padding = if wrapped {
            self.width.saturating_sub(row.cells.len())
        } else {
            0
        };
        row.cells.retain(|cell| !cell.is_wide_continuation());
        // Kept nowhere, a row leaving the screen is final even within an unfinished line, so
        // its text goes at once: an endless line is never held, nor rendered again.
        let handed_over = self.limits.scrollback_rows == 0 && self.evicted_text.is_some();
        if !wrapped && start == 0 && !handed_over {
            let line = LogicalLine::from_slice(without_trailing_blanks(&row.cells));
            row.cells.clear();
            self.push_history_line(line);
            return;
        }
        // Moved in one block: cells moved one by one stall on their own bytes.
        self.pending_history_cells.append(&mut row.cells);
        self.pending_history_cells
            .extend(std::iter::repeat_n(Cell::blank(StyleId::DEFAULT), padding));
        if handed_over {
            self.history_truncated = true;
            let cells = self.pending_history_cells.split_off(start);
            self.hand_over_line(&cells, !wrapped);
            self.evicted_lines += u64::from(!wrapped);
            return;
        }
        self.history_bytes = self
            .history_bytes
            .saturating_add(pending_cells_bytes(&self.pending_history_cells[start..]));
        if !wrapped {
            self.history_bytes = self
                .history_bytes
                .saturating_sub(pending_cells_bytes(&self.pending_history_cells));
            let line =
                LogicalLine::from_slice(without_trailing_blanks(&self.pending_history_cells));
            self.pending_history_cells.clear();
            self.push_history_line(line);
        }
    }

    fn push_history_line(&mut self, line: LogicalLine) {
        self.log_history_push();
        // Without history, a completed line leaves at once.
        if self.limits.scrollback_rows == 0 {
            self.history_truncated = true;
            self.evicted_lines += 1;
            if self.evicted_text.is_some() {
                // Decoded only when the evicted text is collected.
                self.hand_over_line(&line.cells(), true);
            }
            return;
        }
        self.history_bytes = self.history_bytes.saturating_add(line.history_bytes());
        if let Some(count) = self.main_history_projected_rows.get_mut() {
            *count = count.saturating_add(line.projected_row_count(self.width));
        }
        self.main_history.push_back(line);
    }

    /// Every history line and how many rows it takes, the last first: `None` is the open line.
    /// Nothing is decoded, so lines passed over cost little.
    fn retained_lines_reversed(&self) -> impl Iterator<Item = (Option<&LogicalLine>, usize)> {
        let pending = projected_pending_row_count(&self.pending_history_cells, self.width);
        (pending > 0).then_some((None, pending)).into_iter().chain(
            self.main_history
                .iter()
                .rev()
                .map(|line| (Some(line), line.projected_row_count(self.width))),
        )
    }

    /// The cells of a line of [`Self::retained_lines_reversed`].
    fn retained_line_cells<'a>(
        &'a self,
        line: Option<&'a LogicalLine>,
    ) -> std::borrow::Cow<'a, [Cell]> {
        line.map_or(
            std::borrow::Cow::Borrowed(self.pending_history_cells.as_slice()),
            LogicalLine::cells,
        )
    }

    fn history_projected_row_count(&self) -> usize {
        *self.main_history_projected_rows.get_or_init(|| {
            self.main_history
                .iter()
                .map(|line| line.projected_row_count(self.width))
                .sum()
        })
    }

    #[cfg(test)]
    pub(crate) fn try_display_rows(
        &self,
        offset: usize,
        rows: usize,
        main: bool,
    ) -> Option<Vec<PhysicalRow>> {
        let mut remaining = usize::MAX;
        self.try_display_rows_charged(offset, rows, main, &mut remaining)
    }

    pub(crate) fn try_display_rows_charged(
        &self,
        offset: usize,
        rows: usize,
        main: bool,
        remaining: &mut usize,
    ) -> Option<Vec<PhysicalRow>> {
        self.try_project_rows_charged(offset, rows, main, NarrowWide::Clip, remaining)
    }

    /// [`Self::try_display_rows_charged`] for a snapshot, whose history keeps the glyphs a
    /// one-column screen cannot show, so it hydrates whole.
    pub(crate) fn try_snapshot_rows_charged(
        &self,
        offset: usize,
        rows: usize,
        main: bool,
        remaining: &mut usize,
    ) -> Option<Vec<PhysicalRow>> {
        self.try_project_rows_charged(offset, rows, main, NarrowWide::Keep, remaining)
    }

    /// [`Self::try_display_rows_charged`], projecting history with `narrow`.
    fn try_project_rows_charged(
        &self,
        offset: usize,
        rows: usize,
        main: bool,
        narrow: NarrowWide,
        remaining: &mut usize,
    ) -> Option<Vec<PhysicalRow>> {
        let mut selected = Vec::new();
        if !main && self.mode == GridMode::Alternate {
            let end = self.alt_rows.len().saturating_sub(offset);
            let start = end.saturating_sub(rows);
            crate::snapshot::reserve_snapshot_vec(&mut selected, end - start, remaining)?;
            for row in &self.alt_rows[start..end] {
                selected.push(try_clone_row_charged(row, remaining)?);
            }
            return Some(selected);
        }
        let mut skip = offset;
        crate::snapshot::reserve_snapshot_vec(
            &mut selected,
            rows.min(self.main_row_count().saturating_sub(offset)),
            remaining,
        )?;
        for row in self.main_rows.iter().rev() {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if selected.len() == rows {
                break;
            }
            selected.push(try_clone_row_charged(row, remaining)?);
        }
        for (line, count) in self.retained_lines_reversed() {
            if selected.len() == rows {
                break;
            }
            if skip >= count {
                skip -= count;
                continue;
            }
            let pending = line.is_none();
            let cells = self.retained_line_cells(line);
            let cells = &*cells;
            let end = count - skip;
            let start = end.saturating_sub(rows - selected.len());
            // Admit selected cells plus both the destination vector (already
            // charged) and the temporary projection deque before projection.
            let metadata = (end - start)
                .checked_mul(std::mem::size_of::<PhysicalRow>())?
                .checked_add(crate::reflow::projected_cell_storage(
                    cells,
                    self.width,
                    start..end,
                )?)?;
            let mut text_budget = remaining.checked_sub(metadata)?;
            crate::reflow::admit_logical_text(cells, self.width, start..end, &mut text_budget)?;
            let projected = crate::reflow::try_project_logical_line_window_with(
                cells,
                self.width,
                start..end,
                false,
                narrow,
            )?;
            let deque_bytes = projected
                .capacity()
                .checked_mul(std::mem::size_of::<PhysicalRow>())?;
            let allocated = projected.iter().try_fold(deque_bytes, |bytes, row| {
                bytes.checked_add(row.allocated_bytes()?)
            })?;
            *remaining = remaining.checked_sub(allocated)?;
            for mut row in projected.into_iter().rev() {
                if pending {
                    row.set_wrapped(true);
                }
                selected.push(row);
            }
            *remaining = remaining.checked_add(deque_bytes)?;
            skip = 0;
        }
        selected.reverse();
        Some(selected)
    }

    pub(crate) fn main_display_rows(
        &self,
        scrollback_offset: usize,
        requested_rows: usize,
    ) -> Vec<PhysicalRow> {
        if requested_rows == 0 {
            return Vec::new();
        }
        let mut skipped = 0_usize;
        let mut selected = Vec::with_capacity(requested_rows.min(self.height.saturating_mul(2)));
        self.collect_main_rows_reversed(
            scrollback_offset,
            requested_rows,
            &mut skipped,
            &mut selected,
        );
        selected.reverse();
        selected
    }

    fn main_content_rows_unbounded(&self) -> Vec<PhysicalRow> {
        let mut skipped = 0_usize;
        let mut selected = Vec::with_capacity(self.main_row_count());
        self.collect_main_rows_reversed(0, usize::MAX, &mut skipped, &mut selected);
        selected.reverse();
        selected
    }

    fn collect_main_rows_reversed(
        &self,
        scrollback_offset: usize,
        requested_rows: usize,
        skipped: &mut usize,
        selected: &mut Vec<PhysicalRow>,
    ) {
        let skip_live = scrollback_offset
            .saturating_sub(*skipped)
            .min(self.main_rows.len());
        *skipped = skipped.saturating_add(skip_live);
        let end = self.main_rows.len() - skip_live;
        let start = end.saturating_sub(requested_rows.saturating_sub(selected.len()));
        selected.extend(self.main_rows.range(start..end).rev().cloned());
        if selected.len() < requested_rows && !self.pending_history_cells.is_empty() {
            let pending_rows = projected_row_count(&self.pending_history_cells, self.width);
            let selected_start = selected.len();
            collect_projected_line_reversed(
                &self.pending_history_cells,
                pending_rows,
                self.width,
                scrollback_offset,
                requested_rows,
                skipped,
                selected,
            );
            // Every pending-history row continues, including its final row
            // into the live rows. A clipped window must not create a hard break.
            for row in &mut selected[selected_start..] {
                row.set_wrapped(true);
            }
        }
        for line in self.main_history.iter().rev() {
            if selected.len() >= requested_rows {
                break;
            }
            let count = line.projected_row_count(self.width);
            // Passed over whole: not decoded.
            if skipped.saturating_add(count) <= scrollback_offset {
                *skipped += count;
                continue;
            }
            collect_projected_line_reversed(
                &line.cells(),
                count,
                self.width,
                scrollback_offset,
                requested_rows,
                skipped,
                selected,
            );
        }
    }

    fn alt_display_rows(
        &self,
        scrollback_offset: usize,
        requested_rows: usize,
    ) -> Vec<PhysicalRow> {
        let total_rows = self.alt_rows.len();
        let end = total_rows.saturating_sub(scrollback_offset.min(total_rows));
        let start = end.saturating_sub(requested_rows);
        self.alt_rows[start..end].to_vec()
    }

    /// Map a live main-screen cell through the logical lines used by resize.
    /// The returned row is signed relative to the new viewport; negative rows
    /// have moved into history. This does not mutate the source grid.
    ///
    /// # Errors
    /// Rejects invalid dimensions, unavailable/trimmed cells, wide-cell
    /// interiors, and captures exceeding the caller's allocation budget.
    pub fn live_position_after_resize(
        &self,
        row: usize,
        column: usize,
        width: u16,
        height: u16,
        budget: &mut usize,
    ) -> Result<(i64, usize), HistorySliceError> {
        self.position_after_resize(row, column, (width, height), false, budget)
    }

    /// As [`Self::live_position_after_resize`]; with `below`, rows under the cursor and all text
    /// (also under the screen) have positions too.
    fn position_after_resize(
        &self,
        row: usize,
        column: usize,
        (width, height): (u16, u16),
        below: bool,
        budget: &mut usize,
    ) -> Result<(i64, usize), HistorySliceError> {
        if width == 0 || height == 0 || column >= self.width {
            return Err(HistorySliceError::Unavailable);
        }
        if self
            .main_rows
            .get(row)
            .and_then(|row| row.cells().get(column))
            .is_some_and(Cell::is_wide_continuation)
        {
            return Err(HistorySliceError::Unavailable);
        }
        self.charge_resize_working_copy(budget)?;
        let mut capture = self
            .try_clone_charged(budget)
            .ok_or(HistorySliceError::BudgetExhausted)?;
        let main_cursor = self.main_cursor();
        let mut source = std::mem::take(&mut capture.main_rows)
            .into_iter()
            .collect::<Vec<_>>();
        Self::trim_resize_rows(&mut source, main_cursor);
        if row >= source.len() {
            if !below {
                return Err(HistorySliceError::Unavailable);
            }
            // Below the cursor and all text, where resizing drops the blank rows: it stays as
            // far below what is left.
            let width = usize::from(width);
            let total: usize = capture
                .live_logical_lines(&source)
                .iter()
                .map(|line| projected_row_count(&line.cells(), width))
                .sum();
            let absolute = i64::try_from(total + row - source.len() + column / width)
                .map_err(|_| HistorySliceError::BudgetExhausted)?;
            let top = i64::try_from(total.saturating_sub(usize::from(height)))
                .map_err(|_| HistorySliceError::BudgetExhausted)?;
            return Ok((absolute - top, column % width));
        }
        let anchor = capture
            .live_cursor_anchor(
                &source,
                Cursor {
                    row,
                    col: column,
                    visible: true,
                },
            )
            .ok_or(HistorySliceError::Unavailable)?;
        let lines = capture.live_logical_lines(&source);
        let width = usize::from(width);
        let total: usize = lines
            .iter()
            .map(|line| projected_row_count(&line.cells(), width))
            .sum();
        let prefix: usize = lines
            .iter()
            .take(anchor.logical_line)
            .map(|line| projected_row_count(&line.cells(), width))
            .sum();
        let line_cells = lines
            .get(anchor.logical_line)
            .ok_or(HistorySliceError::Unavailable)?
            .cells();
        let cells = &*line_cells;
        if anchor.logical_col >= logical_width(cells) {
            // Use cursor-style virtual columns, but do not clamp the row:
            // placements moved into history must not reappear at the top.
            let absolute = prefix
                .checked_add(anchor.logical_col / width)
                .and_then(|row| i64::try_from(row).ok())
                .ok_or(HistorySliceError::BudgetExhausted)?;
            let top = i64::try_from(total.saturating_sub(usize::from(height)))
                .map_err(|_| HistorySliceError::BudgetExhausted)?;
            return Ok((absolute - top, anchor.logical_col % width));
        }
        let mapped =
            crate::reflow::row_for_logical_column_retained(cells, width, anchor.logical_col, false)
                .filter(|row| *row < projected_row_count(cells, width))
                .ok_or(HistorySliceError::Unavailable)?;
        let start = crate::reflow::logical_column_for_row_retained(cells, width, mapped, false)
            .ok_or(HistorySliceError::Unavailable)?;
        let absolute =
            i64::try_from(prefix + mapped).map_err(|_| HistorySliceError::BudgetExhausted)?;
        let top = i64::try_from(total.saturating_sub(usize::from(height)))
            .map_err(|_| HistorySliceError::BudgetExhausted)?;
        Ok((absolute - top, anchor.logical_col - start))
    }

    /// Map a retained main-screen position through resize. Negative input rows
    /// address history relative to the old viewport. Output is relative to the
    /// new viewport, before retention eviction.
    ///
    /// # Errors
    /// Rejects unavailable anchors, invalid dimensions and exhausted budgets.
    pub fn retained_position_after_resize(
        &self,
        row: i64,
        column: usize,
        width: u16,
        height: u16,
        budget: &mut usize,
    ) -> Result<(i64, usize), HistorySliceError> {
        if row >= 0 {
            return self.position_after_resize(
                usize::try_from(row).map_err(|_| HistorySliceError::Unavailable)?,
                column,
                (width, height),
                true,
                budget,
            );
        }
        if width == 0 || height == 0 || column >= self.width {
            return Err(HistorySliceError::Unavailable);
        }
        let pending = projected_pending_row_count(&self.pending_history_cells, self.width);
        let history = self.history_projected_row_count();
        let absolute = i64::try_from(history + pending)
            .ok()
            .and_then(|base| base.checked_add(row))
            .and_then(|row| usize::try_from(row).ok())
            .ok_or(HistorySliceError::Unavailable)?;
        self.charge_resize_working_copy(budget)?;
        let mut capture = self
            .try_clone_charged(budget)
            .ok_or(HistorySliceError::BudgetExhausted)?;
        let cursor = self.main_cursor();
        let mut source = std::mem::take(&mut capture.main_rows)
            .into_iter()
            .collect::<Vec<_>>();
        Self::trim_resize_rows(&mut source, cursor);
        let lines = capture.live_logical_lines(&source);
        let width = usize::from(width);
        let top = lines
            .iter()
            .map(|line| projected_row_count(&line.cells(), width))
            .sum::<usize>()
            .saturating_sub(usize::from(height));
        let (mapped, col) = if absolute < history {
            let (mapped, col) = self.map_history_position(absolute, column, width, budget, true)?;
            let history_rows: usize = self
                .main_history
                .iter()
                .map(|line| projected_row_count(&line.cells(), width))
                .sum();
            (
                i64::try_from(mapped).map_err(|_| HistorySliceError::BudgetExhausted)?
                    - i64::try_from(history_rows)
                        .map_err(|_| HistorySliceError::BudgetExhausted)?,
                col,
            )
        } else {
            let logical = crate::reflow::logical_column_for_row_retained(
                &self.pending_history_cells,
                self.width,
                absolute - history,
                false,
            )
            .and_then(|start| start.checked_add(column))
            .ok_or(HistorySliceError::Unavailable)?;
            let source_row = crate::reflow::row_for_logical_column_retained(
                &self.pending_history_cells,
                self.width,
                logical,
                false,
            )
            .ok_or(HistorySliceError::Unavailable)?;
            if source_row != absolute - history {
                return Err(HistorySliceError::Unavailable);
            }
            let line_cells = lines[0].cells();
            let cells = &*line_cells;
            let mapped =
                crate::reflow::row_for_logical_column_retained(cells, width, logical, false)
                    .filter(|row| *row < projected_row_count(cells, width))
                    .ok_or(HistorySliceError::Unavailable)?;
            let start = crate::reflow::logical_column_for_row_retained(cells, width, mapped, false)
                .ok_or(HistorySliceError::Unavailable)?;
            (
                i64::try_from(mapped).map_err(|_| HistorySliceError::BudgetExhausted)?,
                logical - start,
            )
        };
        Ok((
            mapped - i64::try_from(top).map_err(|_| HistorySliceError::BudgetExhausted)?,
            col,
        ))
    }

    fn charge_resize_working_copy(&self, budget: &mut usize) -> Result<(), HistorySliceError> {
        let text_bytes = self
            .main_rows
            .iter()
            .flat_map(PhysicalRow::cells)
            .try_fold(0usize, |bytes, cell| bytes.checked_add(cell.text().len()))
            .ok_or(HistorySliceError::BudgetExhausted)?;
        let working = self
            .main_rows
            .len()
            .checked_mul(self.width)
            .and_then(|cells| cells.checked_mul(std::mem::size_of::<Cell>() + 1))
            .and_then(|bytes| bytes.checked_add(text_bytes))
            .and_then(|bytes| bytes.checked_add(history_cells_bytes(&self.pending_history_cells)))
            .ok_or(HistorySliceError::BudgetExhausted)?;
        *budget = budget
            .checked_sub(working)
            .ok_or(HistorySliceError::BudgetExhausted)?;
        Ok(())
    }

    fn trim_resize_rows(source_rows: &mut Vec<PhysicalRow>, main_cursor: Cursor) {
        while source_rows.len() > 1
            && source_rows
                .last()
                .is_some_and(|row| row_is_blank(row) && !row.wrapped())
            && main_cursor.row < source_rows.len().saturating_sub(1)
        {
            source_rows.pop();
        }
    }

    fn resize_main_viewport(
        &mut self,
        new_width: usize,
        new_height: usize,
        main_cursor: Cursor,
    ) -> (Cursor, i64) {
        let pending_rows = if self.pending_history_cells.is_empty() {
            0
        } else {
            projected_row_count(&self.pending_history_cells, self.width)
        };
        let mut source_rows = std::mem::take(&mut self.main_rows)
            .into_iter()
            .collect::<Vec<_>>();
        Self::trim_resize_rows(&mut source_rows, main_cursor);
        let anchor = self.live_cursor_anchor(&source_rows, main_cursor);
        let live_lines = self.live_logical_lines(&source_rows);
        let projected_counts = live_lines
            .iter()
            .map(|line| projected_row_count(&line.cells(), new_width))
            .collect::<Vec<_>>();
        let total_rows = projected_counts
            .iter()
            .fold(0_usize, |total, count| total.saturating_add(*count));
        let keep_start = total_rows.saturating_sub(new_height);
        let mut row_index = 0_usize;
        let mut next_pending = Vec::new();
        let mut next_rows = VecDeque::new();
        for (line, count) in live_lines.into_iter().zip(&projected_counts) {
            let line_start = row_index;
            let line_end = line_start.saturating_add(*count);
            if line_end <= keep_start {
                self.push_history_line(line);
            } else {
                let hidden = keep_start.saturating_sub(line_start);
                for (index, row) in project_logical_line(&line.cells(), new_width)
                    .into_iter()
                    .enumerate()
                {
                    if index < hidden {
                        next_pending.extend(row_logical_cells(&row, new_width));
                    } else {
                        next_rows.push_back(row);
                    }
                }
            }
            row_index = line_end;
        }
        // Only a line that goes on on screen leaves hidden rows, so their trailing blanks are
        // inside it, as a soft-wrapped row scrolling off keeps them.
        self.pending_history_cells = next_pending;
        self.log_pending_change();
        self.history_bytes = self.count_history_bytes();
        while next_rows.len() < new_height {
            next_rows.push_back(PhysicalRow::new());
        }
        while next_rows.len() > new_height {
            if let Some(mut row) = next_rows.pop_front() {
                self.push_history_row(&mut row);
            }
        }
        self.main_rows = next_rows;
        let cursor = Self::restored_live_cursor_anchor(
            main_cursor,
            anchor,
            &projected_counts,
            keep_start,
            new_width,
            new_height,
        );
        // Both counts are bounded by the retained grid allocation.
        let shift = i64::try_from(keep_start).unwrap_or(i64::MAX)
            - i64::try_from(pending_rows).unwrap_or(i64::MAX);
        (cursor, shift)
    }

    fn live_cursor_anchor(
        &self,
        source_rows: &[PhysicalRow],
        main_cursor: Cursor,
    ) -> Option<CursorAnchor> {
        if source_rows.is_empty() {
            return None;
        }
        let mut logical_line = 0_usize;
        let mut run_start = 0_usize;
        let mut prefix_cols = logical_width(&self.pending_history_cells);
        for (index, row) in source_rows.iter().enumerate() {
            if index == main_cursor.row.min(source_rows.len().saturating_sub(1)) {
                return Some(CursorAnchor {
                    logical_line,
                    logical_col: prefix_cols
                        .saturating_add(index.saturating_sub(run_start).saturating_mul(self.width))
                        .saturating_add(main_cursor.col),
                });
            }
            if !row.wrapped() {
                logical_line = logical_line.saturating_add(1);
                run_start = index.saturating_add(1);
                prefix_cols = 0;
            }
        }
        None
    }

    fn live_logical_lines(&mut self, source_rows: &[PhysicalRow]) -> Vec<LogicalLine> {
        let mut lines = Vec::new();
        let mut logical = std::mem::take(&mut self.pending_history_cells);
        self.log_pending_change();
        for row in source_rows {
            logical.extend(row_logical_cells(row, self.width));
            if !row.wrapped() {
                lines.push(LogicalLine::new(trim_trailing_blank_cells(std::mem::take(
                    &mut logical,
                ))));
            }
        }
        if !logical.is_empty() {
            lines.push(LogicalLine::new(trim_trailing_blank_cells(logical)));
        }
        if lines.is_empty() {
            lines.push(LogicalLine::default());
        }
        lines
    }

    fn restored_live_cursor_anchor(
        fallback_cursor: Cursor,
        anchor: Option<CursorAnchor>,
        projected_counts: &[usize],
        keep_start: usize,
        width: usize,
        height: usize,
    ) -> Cursor {
        let Some(anchor) = anchor else {
            return clamp_cursor_to_dimensions(fallback_cursor, width, height);
        };
        let mut absolute_row = 0_usize;
        for (line_index, count) in projected_counts.iter().enumerate() {
            if line_index == anchor.logical_line {
                absolute_row = absolute_row.saturating_add(anchor.logical_col / width.max(1));
                return Cursor {
                    row: absolute_row
                        .saturating_sub(keep_start)
                        .min(height.saturating_sub(1)),
                    col: (anchor.logical_col % width.max(1)).min(width.saturating_sub(1)),
                    visible: fallback_cursor.visible,
                };
            }
            absolute_row = absolute_row.saturating_add(*count);
        }
        clamp_cursor_to_dimensions(fallback_cursor, width, height)
    }

    // Extend the preceding leader before resolving pending wrap. Input may stop
    // between any two UTF-8 bytes, so a grapheme is not necessarily one print call.
    fn extend_grapheme(&mut self, ch: char) -> bool {
        // Printable ASCII always starts a new cluster; keep the common path
        // allocation-free without rescanning the preceding cell.
        if ch.is_ascii() {
            return false;
        }
        let row = self.cursor_absolute_row();
        let Some(mut col) = (if self.pending_wrap {
            Some(self.cursor.col)
        } else {
            self.cursor.col.checked_sub(1)
        }) else {
            return false;
        };
        if self
            .active_row_mut(row)
            .cell_mut(col)
            .is_some_and(|cell| cell.is_wide_continuation())
        {
            col = col.saturating_sub(1);
        }
        let width = self.width;
        let target = self.active_row_mut(row);
        if col < width && col >= target.cells().len() {
            // Rows do not store trailing blanks, but a mark after one joins it as it would a
            // stored space (xterm).
            if !joins(" ", ch) {
                return false;
            }
            let mut text = String::from(' ');
            text.push(ch);
            if bmux_cell_geometry::grapheme_width(&text) != 1 {
                return false;
            }
            target.set_cell(col, Cell::new(text, StyleId::DEFAULT, 1));
            return true;
        }
        let Some(cell) = target.cell_mut(col) else {
            return false;
        };
        let old_width = usize::from(cell.width());
        // Common combining accents do not change cell width. Avoid repeatedly
        // cloning/scanning an arbitrarily long combining sequence (quadratic work).
        if ('\u{300}'..='\u{36f}').contains(&ch) {
            cell.text.push(ch);
            return true;
        }
        if !joins(cell.text(), ch) {
            return false;
        }
        let mut text = cell.text().to_owned();
        text.push(ch);
        let width = bmux_cell_geometry::grapheme_width(&text).max(1);
        if width == old_width {
            cell.text = CellText::from_string(text);
            return true;
        }
        let style = cell.style();
        self.active_row_mut(row).set_cell(col, Cell::blank(style));
        if old_width == 2 {
            self.active_row_mut(row)
                .set_cell(col + 1, Cell::blank(style));
        }
        self.cursor.col = col;
        self.pending_wrap = false;
        // A variation selector can widen the cluster at the right margin. Move
        // the complete cluster, never leave half of it on the previous row.
        let saved_style = self.current_style;
        self.current_style = self.palette.get(style);
        self.print_grapheme(CellText::from_string(text), width);
        self.current_style = saved_style;
        true
    }

    fn clamp_cursor(&mut self) {
        self.cursor.row = self.cursor.row.min(self.height.saturating_sub(1));
        self.cursor.col = self.cursor.col.min(self.width.saturating_sub(1));
    }

    /// Whether either screen contains a cell whose text exceeds a byte limit.
    ///
    /// This borrows existing storage and performs no projection or text cloning.
    /// History is deliberately excluded: a viewport snapshot need not carry it.
    #[must_use]
    pub fn screen_cell_text_exceeds(&self, max_bytes: usize) -> bool {
        self.main_rows
            .iter()
            .chain(self.alt_rows.iter())
            .any(|row| row.cells().iter().any(|cell| cell.text().len() > max_bytes))
    }

    /// Admit aggregate source text for exactly the snapshot's selected rows.
    /// No rows or cell text are cloned. This is a text bound, not a bound on
    /// metadata, parser state, or allocator overhead.
    #[must_use]
    pub fn snapshot_text_fits(&self, offset: usize, rows: usize, max_bytes: usize) -> bool {
        let rows = if rows == usize::MAX {
            self.height
        } else {
            rows.max(self.height)
        };
        let mut remaining = max_bytes;
        let mut admit_main = |offset: usize| -> Option<()> {
            let mut skip = offset;
            let mut needed = rows;
            for row in self.main_rows.iter().rev() {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                if needed == 0 {
                    break;
                }
                for cell in row.cells() {
                    remaining = remaining.checked_sub(cell.text().len())?;
                }
                needed -= 1;
            }
            for (line, count) in self.retained_lines_reversed() {
                if needed == 0 {
                    break;
                }
                if skip >= count {
                    skip -= count;
                    continue;
                }
                let cells = self.retained_line_cells(line);
                let cells = &*cells;
                let end = count - skip;
                let start = end.saturating_sub(needed);
                crate::reflow::admit_logical_text(cells, self.width, start..end, &mut remaining)?;
                needed -= end - start;
                skip = 0;
            }
            Some(())
        };
        if admit_main(if self.mode == GridMode::Main {
            offset
        } else {
            0
        })
        .is_none()
        {
            return false;
        }
        if self.mode == GridMode::Alternate {
            let end = self.alt_rows.len().saturating_sub(offset);
            for row in &self.alt_rows[end.saturating_sub(rows)..end] {
                for cell in row.cells() {
                    let Some(next) = remaining.checked_sub(cell.text().len()) else {
                        return false;
                    };
                    remaining = next;
                }
            }
        }
        true
    }

    /// Clone retained state only after admitting its owned payload. Container
    /// and text reservations are fallible; allocator bookkeeping is excluded.
    pub fn try_clone_with_budget(&self, mut max_bytes: usize) -> Option<Self> {
        self.try_clone_charged(&mut max_bytes)
    }

    /// Bytes a copy by [`Self::try_clone_charged`] is charged for.
    #[must_use]
    pub fn clone_bytes(&self) -> Option<usize> {
        let mut bytes = std::mem::size_of::<Self>();
        let mut charge = |count: usize, size: usize| -> Option<()> {
            bytes = bytes.checked_add(count.checked_mul(size)?)?;
            Some(())
        };
        charge(self.main_history.len(), std::mem::size_of::<LogicalLine>())?;
        charge(self.main_rows.len(), std::mem::size_of::<PhysicalRow>())?;
        charge(self.alt_rows.len(), std::mem::size_of::<PhysicalRow>())?;
        charge(self.palette.styles().len(), std::mem::size_of::<Style>())?;
        charge(
            self.terminal_state.tab_stops.as_ref().map_or(0, Vec::len),
            std::mem::size_of::<u16>(),
        )?;
        // Compact lines clone as they are stored, not decoded.
        for line in &self.main_history {
            charge(line.cells.allocated_bytes(), 1)?;
        }
        let cells = std::iter::once(self.pending_history_cells.as_slice()).chain(
            self.main_rows
                .iter()
                .chain(self.alt_rows.iter())
                .map(PhysicalRow::cells),
        );
        for row in cells {
            charge(row.len(), std::mem::size_of::<Cell>())?;
            for cell in row {
                charge(cell.text.len(), 1)?;
            }
        }
        Some(bytes)
    }

    /// Clone and debit a shared payload budget only on successful allocation.
    /// The remaining budget can admit temporary storage coexisting with this clone.
    pub fn try_clone_charged(&self, budget: &mut usize) -> Option<Self> {
        // Refused before anything is allocated; charged below for what the copy holds.
        budget.checked_sub(self.clone_bytes()?)?;
        let mut main_history = VecDeque::new();
        main_history
            .try_reserve_exact(self.main_history.len())
            .ok()?;
        // Charged above.
        for line in &self.main_history {
            main_history.push_back(line.clone());
        }
        let mut main_rows = VecDeque::new();
        main_rows.try_reserve_exact(self.main_rows.len()).ok()?;
        for row in &self.main_rows {
            main_rows.push_back(try_clone_row(row)?);
        }
        let mut alt_rows = Vec::new();
        alt_rows.try_reserve_exact(self.alt_rows.len()).ok()?;
        for row in &self.alt_rows {
            alt_rows.push(try_clone_row(row)?);
        }
        let mut styles = Vec::new();
        styles.try_reserve_exact(self.palette.styles().len()).ok()?;
        styles.extend_from_slice(self.palette.styles());
        let mut terminal_state = TerminalState {
            tab_stops: None,
            ..self.terminal_state
        };
        if let Some(stops) = &self.terminal_state.tab_stops {
            let mut copy = Vec::new();
            copy.try_reserve_exact(stops.len()).ok()?;
            copy.extend_from_slice(stops);
            terminal_state.tab_stops = Some(copy);
        }
        let mut cloned = Self {
            width: self.width,
            height: self.height,
            limits: self.limits,
            history_bytes: self.history_bytes,
            history_truncated: self.history_truncated,
            relayed_history: self.relayed_history,
            // A bounded copy for presentation does not carry collected text.
            evicted_text: None,
            interned_style: None,
            synchronized: SynchronizedUpdates::default(),
            main_history,
            evicted_lines: self.evicted_lines,
            main_history_projected_rows: OnceLock::new(),
            pending_history_cells: try_clone_cells(&self.pending_history_cells)?,
            main_rows,
            alt_rows,
            mode: self.mode,
            cursor: self.cursor,
            saved_cursors: self.saved_cursors,
            characters: self.characters,
            terminal_state,
            current_style: self.current_style,
            open_link: self.open_link.clone(),
            palette_compact_after: next_palette_compact_after(styles.len()),
            palette: StylePalette::from_styles(styles).with_links_of(&self.palette),
            revision: self.revision,
            content_revision: self.content_revision,
            display_erase_revision: self.display_erase_revision,
            history_erase_revision: self.history_erase_revision,
            reset_revision: self.reset_revision,
            viewport_scroll_revision: self.viewport_scroll_revision,
            region_history_scroll: self.region_history_scroll,
            viewport_scroll: ViewportScroll::Unknown,
            total_scrolled_rows: self.total_scrolled_rows,
            autowrap: self.autowrap,
            pending_wrap: self.pending_wrap,
            scroll_region: self.scroll_region,
            protocol: self.protocol,
            cursor_appearance: self.cursor_appearance,
            program_colors: self.program_colors.clone(),
            damage: self.damage.clone(),
        };
        // The clone's allocations may be tighter; what it evicts must be what it counted.
        cloned.history_bytes = cloned.count_history_bytes();
        // Exact reservations may still receive excess capacity from an allocator.
        // Do not publish that capacity without charging the shared budget.
        *budget = budget.checked_sub(cloned.retained_capacity_bytes()?)?;
        Some(cloned)
    }

    /// Owned allocation capacity plus the grid value, excluding allocator
    /// bookkeeping and allocations owned by callers (for example Arc headers).
    #[must_use]
    pub fn retained_capacity_bytes(&self) -> Option<usize> {
        let mut bytes = std::mem::size_of::<Self>();
        let mut charge = |count: usize, size: usize| -> Option<()> {
            bytes = bytes.checked_add(count.checked_mul(size)?)?;
            Some(())
        };
        charge(
            self.main_history.capacity(),
            std::mem::size_of::<LogicalLine>(),
        )?;
        charge(
            self.main_rows.capacity(),
            std::mem::size_of::<PhysicalRow>(),
        )?;
        charge(self.alt_rows.capacity(), std::mem::size_of::<PhysicalRow>())?;
        charge(self.palette.capacity(), std::mem::size_of::<Style>())?;
        charge(
            self.program_colors
                .as_ref()
                .map_or(0, |colors| colors.retained_bytes()),
            1,
        )?;
        charge(
            self.terminal_state
                .tab_stops
                .as_ref()
                .map_or(0, Vec::capacity),
            std::mem::size_of::<u16>(),
        )?;
        for line in &self.main_history {
            charge(line.cells.allocated_bytes(), 1)?;
        }
        let vectors = std::iter::once(&self.pending_history_cells).chain(
            self.main_rows
                .iter()
                .chain(self.alt_rows.iter())
                .map(|row| &row.cells),
        );
        for cells in vectors {
            charge(cells.capacity(), std::mem::size_of::<Cell>())?;
            for cell in cells {
                charge(cell.text.capacity(), 1)?;
            }
        }
        Some(bytes)
    }

    /// What the retained history counts for, line by line.
    fn count_history_bytes(&self) -> usize {
        self.main_history
            .iter()
            .map(LogicalLine::history_bytes)
            .fold(
                pending_cells_bytes(&self.pending_history_cells),
                usize::saturating_add,
            )
    }

    fn evict_excess_history(&mut self) {
        self.evict_history_to_budget(HISTORY_BYTE_BUDGET);
    }

    // Charge what is stored, not physical projected rows. Evict completed lines first. An oversized open line loses its prefix as
    // a whole; the truncation flag prevents presenting the suffix as complete.
    fn evict_history_to_budget(&mut self, max_bytes: usize) {
        while self.main_history.len() > self.limits.scrollback_rows
            || self.history_bytes > max_bytes
        {
            self.history_truncated = true;
            if let Some(line) = self.main_history.pop_front() {
                self.evicted_lines += 1;
                if self.evicted_text.is_some() {
                    // Decoded only when the evicted text is collected.
                    self.hand_over_line(&line.cells(), true);
                }
                self.history_bytes = self.history_bytes.saturating_sub(line.history_bytes());
                if let Some(count) = self.main_history_projected_rows.get_mut() {
                    *count = count.saturating_sub(line.projected_row_count(self.width));
                }
            } else {
                let pending = std::mem::take(&mut self.pending_history_cells);
                self.log_pending_change();
                // The rest of this open line follows in a later line.
                self.hand_over_line(&pending, false);
                self.history_bytes = 0;
                break;
            }
        }
    }
}

fn history_cells_bytes(cells: &[Cell]) -> usize {
    cells.iter().fold(
        cells.len().saturating_mul(std::mem::size_of::<Cell>()),
        |bytes, cell| bytes.saturating_add(cell.text.len()),
    )
}

/// What the open line counts for in the history's byte budget: its cells as they are stored.
/// The spare room of its buffer, used again by every line, is not counted.
fn pending_cells_bytes(cells: &[Cell]) -> usize {
    cells
        .iter()
        .fold(std::mem::size_of_val(cells), |bytes, cell| {
            bytes.saturating_add(cell.text.capacity())
        })
}

fn try_clone_cells(cells: &[Cell]) -> Option<Vec<Cell>> {
    let mut cloned = Vec::new();
    cloned.try_reserve_exact(cells.len()).ok()?;
    for cell in cells {
        cloned.push(Cell {
            text: cell.text.try_clone()?,
            style: cell.style,
            width: cell.width,
            wide_continuation: cell.wide_continuation,
        });
    }
    Some(cloned)
}

fn try_clone_row_charged(row: &PhysicalRow, remaining: &mut usize) -> Option<PhysicalRow> {
    let bytes = row.cells.iter().try_fold(
        row.cells.len().checked_mul(std::mem::size_of::<Cell>())?,
        |bytes, cell| bytes.checked_add(cell.text.len()),
    )?;
    remaining.checked_sub(bytes)?;
    let cloned = try_clone_row(row)?;
    *remaining = remaining.checked_sub(cloned.allocated_bytes()?)?;
    Some(cloned)
}

fn try_clone_row(row: &PhysicalRow) -> Option<PhysicalRow> {
    Some(PhysicalRow {
        cells: try_clone_cells(&row.cells)?,
        wrapped: row.wrapped,
        changed: row.changed,
        fresh: row.fresh,
        stamp: row.stamp,
    })
}

fn clamp_cursor_to_dimensions(mut cursor: Cursor, width: usize, height: usize) -> Cursor {
    cursor.row = cursor.row.min(height.saturating_sub(1));
    cursor.col = cursor.col.min(width.saturating_sub(1));
    cursor
}

fn normalized_visual_cells(mut cells: Vec<Cell>, width: usize) -> Vec<Cell> {
    cells.resize_with(width, || Cell::blank(StyleId::DEFAULT));
    cells.truncate(width);
    let mut col = 0;
    while col < width {
        if cells[col].is_wide_continuation() {
            let valid_previous =
                col > 0 && !cells[col - 1].is_wide_continuation() && cells[col - 1].width() == 2;
            if !valid_previous {
                cells[col] = Cell::blank(StyleId::DEFAULT);
            }
            col += 1;
            continue;
        }
        if cells[col].width() == 2 {
            if col + 1 >= width {
                cells[col] = Cell::blank(StyleId::DEFAULT);
            } else if cells[col + 1].is_wide_continuation() {
                let style = cells[col].style();
                cells[col + 1] = Cell::spacer(style);
                col += 2;
                continue;
            } else {
                cells[col] = Cell::blank(StyleId::DEFAULT);
            }
        }
        col += 1;
    }
    cells
}

fn row_from_snapshot(snapshot: &RowSnapshot, width: usize) -> PhysicalRow {
    let mut row = PhysicalRow::new();
    row.set_wrapped(snapshot.wrapped);
    for run in &snapshot.runs {
        let mut col = usize::from(run.start_col).min(width.saturating_sub(1));
        for grapheme in bmux_unicode_segmentation::graphemes(&run.text) {
            let char_width = bmux_cell_geometry::grapheme_width(grapheme);
            if char_width == 0 {
                continue;
            }
            if col >= width {
                break;
            }
            row.set_cell(
                col,
                Cell::new(
                    grapheme.to_owned(),
                    run.style,
                    u8::try_from(char_width).unwrap_or(1),
                ),
            );
            if char_width == 2 && col + 1 < width {
                row.set_cell(col + 1, Cell::spacer(run.style));
            }
            col = col.saturating_add(char_width);
        }
    }
    row
}

/// The main screen's history, unfinished history line and rows from its snapshot rows; the
/// unfinished line ends with `open_blanks`, when the snapshot says how many.
fn hydrate_main_screen(
    snapshot_rows: &[RowSnapshot],
    width: usize,
    height: usize,
    open_blanks: Option<usize>,
) -> (VecDeque<LogicalLine>, Vec<Cell>, VecDeque<PhysicalRow>) {
    let rows = snapshot_rows
        .iter()
        .map(|row| row_from_snapshot(row, width))
        .collect::<Vec<_>>();
    let mut history = VecDeque::new();
    let mut pending = Vec::new();
    let viewport_start = rows.len().saturating_sub(height);
    hydrate_logical_history(&rows[..viewport_start], width, &mut history, &mut pending);
    if let Some(blanks) = open_blanks {
        restore_open_history_blanks(&mut pending, blanks);
    }
    let mut main_rows = rows
        .into_iter()
        .skip(viewport_start)
        .collect::<VecDeque<_>>();
    while main_rows.len() < height {
        main_rows.push_front(PhysicalRow::new());
    }
    (history, pending, main_rows)
}

fn hydrate_logical_history(
    rows: &[PhysicalRow],
    width: usize,
    history: &mut VecDeque<LogicalLine>,
    pending: &mut Vec<Cell>,
) {
    for row in rows {
        pending.extend(row_logical_cells(row, width));
        if !row.wrapped() {
            history.push_back(LogicalLine::new(trim_trailing_blank_cells(std::mem::take(
                pending,
            ))));
        }
    }
}

/// End the unfinished history line hydrated from padded rows with the blanks the live one
/// ended with instead.
fn restore_open_history_blanks(pending: &mut Vec<Cell>, blanks: usize) {
    if pending.is_empty() {
        return;
    }
    let kept = pending.len()
        - pending
            .iter()
            .rev()
            .take_while(|cell| cell.is_discardable_blank())
            .count();
    pending.truncate(kept);
    pending.extend(std::iter::repeat_n(Cell::blank(StyleId::DEFAULT), blanks));
}

fn captured_line_position(
    cells: &[Cell],
    column: usize,
    width: usize,
    retain: bool,
    start: usize,
) -> Result<(usize, usize), HistorySliceError> {
    let row = crate::reflow::row_for_logical_column_retained(cells, width, column, retain)
        .filter(|row| {
            *row < crate::reflow::projected_logical_line_row_count_retained(cells, width, retain)
        })
        .ok_or(HistorySliceError::InvalidOffset)?;
    let origin = crate::reflow::logical_column_for_row_retained(cells, width, row, retain)
        .ok_or(HistorySliceError::InvalidOffset)?;
    Ok((
        start
            .checked_add(row)
            .ok_or(HistorySliceError::BudgetExhausted)?,
        column - origin,
    ))
}

fn row_logical_cells(row: &PhysicalRow, width: usize) -> Vec<Cell> {
    row.visual_cells(width)
        .into_iter()
        .filter(|cell| !cell.is_wide_continuation())
        .collect()
}

fn trim_trailing_blank_cells(mut cells: Vec<Cell>) -> Vec<Cell> {
    while cells.last().is_some_and(Cell::is_discardable_blank) {
        cells.pop();
    }
    cells
}

/// `cells` up to the last one that shows something.
fn without_trailing_blanks(cells: &[Cell]) -> &[Cell] {
    &cells[..projected_cells(cells)]
}

/// How many cells come before the trailing blank ones.
fn projected_cells(cells: &[Cell]) -> usize {
    cells
        .iter()
        .rposition(|cell| !cell.is_discardable_blank())
        .map_or(0, |last| last + 1)
}

fn projected_row_count(cells: &[Cell], width: usize) -> usize {
    projected_logical_line_row_count(cells, width)
}

/// Return whether a physical row contains no visible text.
#[must_use]
pub fn physical_row_is_blank(row: &PhysicalRow) -> bool {
    row.cells()
        .iter()
        .filter(|cell| !cell.is_wide_continuation())
        .all(Cell::is_discardable_blank)
}

fn trim_trailing_unused_rows(rows: &mut Vec<PhysicalRow>) {
    while rows.last().is_some_and(physical_row_is_blank) {
        rows.pop();
    }
}

fn projected_pending_row_count(cells: &[Cell], width: usize) -> usize {
    if cells.is_empty() {
        0
    } else {
        projected_row_count(cells, width)
    }
}

fn logical_width(cells: &[Cell]) -> usize {
    cells
        .iter()
        .map(|cell| usize::from(cell.width()).max(1))
        .sum()
}

fn row_is_blank(row: &PhysicalRow) -> bool {
    row.cells().iter().all(Cell::is_discardable_blank)
}

fn collect_projected_line_reversed(
    cells: &[Cell],
    projected_rows: usize,
    width: usize,
    scrollback_offset: usize,
    requested_rows: usize,
    skipped: &mut usize,
    selected: &mut Vec<PhysicalRow>,
) {
    if skipped.saturating_add(projected_rows) <= scrollback_offset {
        *skipped = skipped.saturating_add(projected_rows);
        return;
    }
    let skip = scrollback_offset
        .saturating_sub(*skipped)
        .min(projected_rows);
    let end = projected_rows.saturating_sub(skip);
    let start = end.saturating_sub(requested_rows.saturating_sub(selected.len()));
    *skipped = skipped.saturating_add(skip);
    let rows = crate::reflow::project_logical_line_window(cells, width, start..end);
    selected.extend(rows.into_iter().rev());
}

fn indexed_color(index: i64) -> Option<Color> {
    Some(Color::Indexed(u8::try_from(index).ok()?))
}

/// The normalized SGR code for `SGR 4:kind` (`kind` 1 to 5): below any code a program can
/// send (parameters are unsigned) and the parser's ignored-operation marker, -1.
pub(crate) const fn sgr_underline_code(kind: u16) -> i64 {
    SGR_UNDERLINE_BASE - kind as i64
}

const SGR_UNDERLINE_BASE: i64 = -10;

fn parse_extended_color(params: &[i64]) -> Option<(Color, usize)> {
    match params {
        [5, index, ..] => Some((Color::Indexed(u8::try_from(*index).ok()?), 2)),
        [2, r, g, b, ..] => Some((
            Color::Rgb {
                r: u8::try_from(*r).ok()?,
                g: u8::try_from(*g).ok()?,
                b: u8::try_from(*b).ok()?,
            },
            4,
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// Have [`TerminalGrid::push_history_row`] take the path the tests compare it with.
        pub(super) static PUSH_CELL_BY_CELL: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    impl TerminalGrid {
        /// [`Self::push_history_row`] with every row gathered in the pending buffer, a cell at a
        /// time.
        pub(super) fn push_history_row_cell_by_cell(&mut self, row: &mut PhysicalRow) {
            self.log_pending_change();
            let wrapped = row.wrapped();
            let start = self.pending_history_cells.len();
            // Padding is only needed for a soft-wrapped row, written up to the edge: its unstored
            // tail is spaces that belong to the line ([`row_logical_cells`] of the row).
            let padding = if wrapped {
                self.width.saturating_sub(row.cells.len())
            } else {
                0
            };
            self.pending_history_cells.extend(
                row.cells
                    .drain(..)
                    .filter(|cell| !cell.is_wide_continuation()),
            );
            self.pending_history_cells
                .extend(std::iter::repeat_n(Cell::blank(StyleId::DEFAULT), padding));
            // Kept nowhere, a row leaving the screen is final even within an unfinished line, so
            // its text goes at once: an endless line is never held, nor rendered again.
            if self.limits.scrollback_rows == 0 && self.evicted_text.is_some() {
                self.history_truncated = true;
                let cells = self.pending_history_cells.split_off(start);
                self.hand_over_line(&cells, !wrapped);
                self.evicted_lines += u64::from(!wrapped);
                return;
            }
            self.history_bytes = self
                .history_bytes
                .saturating_add(pending_cells_bytes(&self.pending_history_cells[start..]));
            if !wrapped {
                self.history_bytes = self
                    .history_bytes
                    .saturating_sub(pending_cells_bytes(&self.pending_history_cells));
                let end = self
                    .pending_history_cells
                    .iter()
                    .rposition(|cell| !cell.is_discardable_blank())
                    .map_or(0, |last| last + 1);
                self.pending_history_cells.truncate(end);
                let line = LogicalLine::from_slice(&self.pending_history_cells[..end]);
                self.pending_history_cells.clear();
                self.push_history_line(line);
            }
        }
    }

    /// Everything history holds, how it is stored and what it is charged.
    fn assert_same_history(fast: &TerminalGrid, reference: &TerminalGrid, at: &str) {
        assert_eq!(
            fast.main_history.len(),
            reference.main_history.len(),
            "{at}"
        );
        for (line, expected) in fast.main_history.iter().zip(&reference.main_history) {
            match (&line.cells, &expected.cells) {
                (LineCells::Compact(line), LineCells::Compact(expected)) => {
                    let parts = |cells: &CompactCells| {
                        let CompactCells {
                            bytes,
                            len,
                            text_len,
                            style,
                            runs,
                            wide,
                            ends,
                            projected,
                        } = cells.clone();
                        (bytes, len, text_len, style, runs, wide, ends, projected)
                    };
                    assert_eq!(parts(line), parts(expected), "{at}");
                }
                (LineCells::Cells(line), LineCells::Cells(expected)) => {
                    assert_eq!(line, expected, "{at}");
                }
                _ => panic!("one line is compact, the other not: {at}"),
            }
            assert_eq!(line.history_bytes(), expected.history_bytes(), "{at}");
            assert_eq!(
                line.cells.allocated_bytes(),
                expected.cells.allocated_bytes(),
                "{at}"
            );
            assert_eq!(
                line.projected_row_count(fast.width),
                crate::reflow::projected_logical_line_row_count(&expected.cells(), fast.width),
                "{at}"
            );
        }
        assert_eq!(fast.history_bytes, reference.history_bytes, "{at}");
        assert_eq!(fast.history_bytes, fast.count_history_bytes(), "{at}");
        assert_eq!(
            fast.pending_history_cells, reference.pending_history_cells,
            "{at}"
        );
        assert_eq!(fast.history_truncated, reference.history_truncated, "{at}");
        assert_eq!(fast.evicted_text, reference.evicted_text, "{at}");
        assert_eq!(
            fast.history_projected_row_count(),
            reference.history_projected_row_count(),
            "{at}"
        );
        assert_eq!(fast.total_scrolled_rows, reference.total_scrolled_rows);
        assert_eq!(fast.evicted_lines, reference.evicted_lines);
        for (row, expected) in fast.main_rows.iter().zip(&reference.main_rows) {
            assert_eq!(row.cells, expected.cells, "{at}");
            assert_eq!(row.wrapped, expected.wrapped, "{at}");
        }
    }

    /// Rows leaving the screen are stored and charged exactly as when every one is gathered a cell
    /// at a time: whole lines, wrapped ones, wide cells at the edge, marks, styles and trailing
    /// blanks, with resizes in between.
    #[test]
    fn rows_enter_history_as_cell_by_cell() {
        const PIECES: [&str; 22] = [
            "plain words ",
            "a",
            "a line longer than any of the widths these screens have ",
            "界",
            "端末の描画",
            "e\u{301}",
            "👩\u{200d}💻",
            "x\u{301}\u{302}\u{303}\u{304}\u{305}\u{306}\u{307}\u{308}\u{309}",
            "│─┼",
            "   ",
            "\x1b[1;31m",
            "\x1b[44m",
            "\x1b[0m",
            "\x1b[K",
            "\x1b[44m   \x1b[0m",
            "\x1b[7m \x1b[27m  ",
            "\r\n",
            "\r\n",
            "\r\n\r\n",
            "\x1b[3;1H",
            "\x1b[2J",
            "\t",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = move |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % 1_000_003).unwrap() % below
        };
        let (mut whole, mut open) = (0, 0);
        for round in 0..300 {
            let limits = GridLimits {
                scrollback_rows: [0, 3, 1000][round % 3],
            };
            let mut width = 1 + random(12);
            let mut grids = [(); 2].map(|()| {
                let width = u16::try_from(width).unwrap();
                crate::TerminalGridStream::new(width, 3, limits).unwrap()
            });
            if round % 2 == 0 {
                for grid in &mut grids {
                    grid.grid_mut().collect_evicted_text(true);
                }
            }
            for step in 0..60 {
                let resize = random(12) == 0;
                if resize {
                    width = 1 + random(12);
                }
                let height = u16::try_from(1 + random(4)).unwrap();
                let piece = PIECES[random(PIECES.len())];
                for (index, grid) in grids.iter_mut().enumerate() {
                    PUSH_CELL_BY_CELL.set(index == 1);
                    if resize {
                        grid.resize(u16::try_from(width).unwrap(), height).unwrap();
                    }
                    grid.process(piece.as_bytes());
                }
                PUSH_CELL_BY_CELL.set(false);
                let [fast, reference] = grids.each_ref().map(crate::TerminalGridStream::grid);
                assert_same_history(fast, reference, &format!("{round} {step} {piece:?}"));
                whole += usize::from(fast.pending_history_cells.is_empty());
                open += usize::from(!fast.pending_history_cells.is_empty());
            }
        }
        assert!(whole > 1000 && open > 1000, "{whole} {open}");
    }

    /// Printed lines of `text`, more than `scrollback_rows` of them, in a grid `width` wide.
    fn full_history(width: u16, scrollback_rows: usize, text: &str) -> TerminalGrid {
        let limits = GridLimits { scrollback_rows };
        let mut stream = crate::TerminalGridStream::new(width, 50, limits).unwrap();
        let line = format!("{text}\r\n");
        for _ in 0..scrollback_rows + 60 {
            stream.process(line.as_bytes());
        }
        stream.grid().clone()
    }

    #[test]
    fn a_wide_pane_keeps_its_configured_scrollback() {
        let rows = GridLimits::default().scrollback_rows;
        for text in ["x".repeat(190), "─".repeat(190), "界".repeat(95)] {
            let grid = full_history(190, rows, &text);
            assert_eq!(grid.main_history.len(), rows);
            assert!(grid.history_bytes <= HISTORY_BYTE_BUDGET);
        }
        // Past the budget the oldest lines go: about 29 000 full ASCII lines fit.
        let grid = full_history(190, 40_000, &"x".repeat(190));
        assert!(grid.history_truncated());
        assert_eq!(
            grid.main_history.len(),
            HISTORY_BYTE_BUDGET / grid.main_history[0].history_bytes()
        );
        assert!(grid.main_history.len() > 28_000);
        // What is counted is what is held, but for the room its containers keep to grow.
        let held = grid.retained_capacity_bytes().unwrap();
        assert!(held < 2 * HISTORY_BYTE_BUDGET, "{held}");
    }

    /// Empty lines hold no cells, yet are held.
    #[test]
    fn empty_lines_count_for_the_budget() {
        let grid = full_history(190, 200_000, "");
        assert!(grid.main_history.len() < 200_000);
        assert!(
            grid.main_history.len() * std::mem::size_of::<LogicalLine>() <= HISTORY_BYTE_BUDGET
        );
    }

    /// The open line counts for its cells and the text they hold on the heap, not text inside them.
    #[test]
    fn the_open_line_counts_for_its_cells_and_their_heap() {
        let long = Cell::new("e\u{301}".repeat(12), StyleId::DEFAULT, 1);
        assert!(long.text.capacity() >= 36);
        let cells = [Cell::blank(StyleId::DEFAULT), long];
        assert_eq!(
            pending_cells_bytes(&cells),
            2 * std::mem::size_of::<Cell>() + cells[1].text.capacity()
        );
    }

    /// Whatever adds, evicts, reflows or copies lines, the count is the sum of what is held.
    #[test]
    fn history_bytes_are_the_sum_of_what_is_held() {
        let lines = [
            "plain",
            "",
            "a line that wraps over several rows of the screen",
            "端末の描画端末の描画",
            "e\u{301}\u{302}\u{303}\u{304}\u{305}\u{306}\u{307}\u{308}\u{309}\u{310}",
            "\x1b[31mred\x1b[44m on blue \x1b[0m",
        ];
        let limits = GridLimits {
            scrollback_rows: 1000,
        };
        let mut stream = crate::TerminalGridStream::new(12, 4, limits).unwrap();
        for step in 0..400_usize {
            stream.process(lines[step * 7 % lines.len()].as_bytes());
            if step % 3 != 0 {
                stream.process(b"\r\n");
            }
            if step % 11 == 0 {
                let width = u16::try_from(1 + step * 5 % 23).unwrap();
                stream.resize(width, 4).unwrap();
            }
            let grid = stream.grid();
            assert_eq!(grid.history_bytes, grid.count_history_bytes(), "{step}");
            if step % 50 == 0 {
                // A line stored as cells: longer than its cells need, as a buffer may be.
                let mut cells = Vec::with_capacity(20);
                cells.push(Cell::new("e\u{301}".repeat(12), StyleId::DEFAULT, 3));
                let grid = stream.grid_mut();
                grid.push_history_line(LogicalLine::new(cells));
                assert_eq!(grid.history_bytes, grid.count_history_bytes(), "{step}");
                let mut copy = grid.try_clone_charged(&mut (16 << 20)).unwrap();
                assert_eq!(copy.history_bytes, copy.count_history_bytes(), "{step}");
                let snapshot = GridSnapshot::from_grid(grid, 0, usize::MAX);
                let restored = TerminalGrid::from_snapshot(&snapshot, limits).unwrap();
                assert_eq!(restored.history_bytes, restored.count_history_bytes());
                // Evicted to nothing by bytes, one line at a time, nothing stays charged.
                while copy.history_line_count() > 0 {
                    copy.evict_history_to_budget(copy.history_bytes - 1);
                    assert_eq!(copy.history_bytes, copy.count_history_bytes(), "{step}");
                }
                assert_eq!(copy.history_bytes, 0);
            }
        }
        let grid = stream.grid_mut();
        grid.process(b"\x1b[3J");
        assert_eq!(grid.history_bytes, 0);
    }

    /// A place deep in a full history maps to another width within the budget a pane's resize
    /// has for it, and to the row counting every line gives.
    #[test]
    fn positions_deep_in_a_full_history_map_within_budget() {
        for text in ["x".repeat(190), format!("{}界", "y".repeat(100))] {
            let grid = full_history(190, 10_000, &text);
            let rows = projected_row_count(&grid.main_history[0].cells(), 80);
            let line = 9_990;
            let mut budget = 8 * 1024 * 1024;
            assert_eq!(
                grid.history_position_at_width(line, 85, 80, &mut budget)
                    .unwrap(),
                (line * rows + 1, 5)
            );
            assert_eq!(
                grid.captured_anchor_at_width(line, 85, 80, &mut budget)
                    .unwrap(),
                (line * rows + 1, 5)
            );
        }
    }

    /// Rows are the same whether the lines below them are decoded or only counted.
    #[test]
    fn windows_into_history_are_slices_of_all_of_it() {
        let limits = GridLimits {
            scrollback_rows: 1000,
        };
        let mut stream = crate::TerminalGridStream::new(9, 4, limits).unwrap();
        for index in 0..40 {
            let text = ["", "short", "wraps over a few rows", "端末の描画性能"][index % 4];
            stream.process(format!("{index}{text}\r\n").as_bytes());
        }
        stream.process("an open line that goes on and on, into the history of it".as_bytes());
        let grid = stream.grid();
        assert_ne!(grid.pending_history_cells, []);
        let all = grid.main_content_rows_unbounded();
        for offset in 0..=all.len() {
            for rows in [1, 4, 7] {
                let end = all.len() - offset;
                let expected = &all[end.saturating_sub(rows)..end];
                let cells = |rows: &[PhysicalRow]| -> Vec<(Vec<Cell>, bool)> {
                    rows.iter()
                        .map(|row| (row.cells.clone(), row.wrapped))
                        .collect()
                };
                assert_eq!(
                    cells(&grid.main_display_rows(offset, rows)),
                    cells(expected)
                );
                assert_eq!(
                    cells(&grid.try_display_rows(offset, rows, true).unwrap()),
                    cells(expected),
                    "{offset} {rows}"
                );
            }
        }
    }

    /// Compact storage is the documented layout, byte for byte, whichever way it was written.
    #[test]
    fn compact_cells_are_laid_out_as_documented() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = move |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % 1_000_003).unwrap() % below
        };
        // Each round draws from the first few: ASCII only, then more.
        let texts = [
            "a",
            " ",
            "~",
            "é",
            "│",
            "",
            "e\u{301}",
            "界",
            "👩\u{200d}💻\u{fe0f}\u{301}",
        ];
        for round in 0..20_000 {
            let kinds = [3, 5, 6, 7, texts.len()][round % 5];
            let styles = 1 + u32::try_from(round / 5 % 3).unwrap();
            let cells: Vec<Cell> = (0..random(24))
                .map(|_| {
                    let text = texts[random(kinds)];
                    let style = StyleId(u32::try_from(random(3)).unwrap() % styles);
                    Cell::new(
                        text,
                        style,
                        if text.len() > 3 || text == "界" {
                            2
                        } else {
                            1
                        },
                    )
                })
                .collect();
            let text: String = cells.iter().map(Cell::text).collect();
            let (mut runs, mut wide, mut ends) = (Vec::new(), Vec::new(), Vec::new());
            let mut end = 0;
            for (index, cell) in cells.iter().enumerate() {
                if index > 0 && cells[index - 1].style != cell.style {
                    runs.extend([u32::try_from(index).unwrap(), cell.style.0]);
                }
                if cell.width == 2 {
                    wide.push(u32::try_from(index).unwrap());
                }
                end += cell.text().len();
                ends.push(u32::try_from(end).unwrap());
            }
            if cells.iter().all(|cell| cell.text().chars().count() == 1) {
                ends.clear();
            }
            let mut bytes = text.clone().into_bytes();
            for word in [&runs, &wide, &ends].into_iter().flatten() {
                bytes.extend(word.to_le_bytes());
            }
            let stored = CompactCells::encode(&cells).unwrap();
            assert_eq!(&*stored.bytes, bytes, "{cells:?}");
            assert_eq!(stored.len as usize, cells.len());
            assert_eq!(stored.text_len as usize, text.len());
            assert_eq!(
                stored.style,
                cells.first().map_or(StyleId(0), |cell| cell.style)
            );
            assert_eq!(stored.runs as usize, runs.len() / 2);
            assert_eq!(stored.wide as usize, wide.len());
            assert_eq!(stored.ends, !ends.is_empty(), "{cells:?}");
            assert_eq!(
                stored.projected as usize,
                without_trailing_blanks(&cells).len()
            );
            assert_eq!(stored.decode(), cells);
        }
    }

    /// Streams leave no trailing blanks in a row; whoever builds one may.
    #[test]
    fn built_rows_enter_history_as_cell_by_cell() {
        let red = StyleId(3);
        let rows = [
            vec![],
            vec![Cell::blank(StyleId::DEFAULT); 4],
            vec![Cell::from_char('a', red, 1), Cell::blank(StyleId::DEFAULT)],
            vec![Cell::from_char('a', red, 1), Cell::blank(red)],
            vec![
                Cell::from_char('界', red, 2),
                Cell::spacer(red),
                Cell::blank(StyleId::DEFAULT),
                Cell::blank(StyleId::DEFAULT),
            ],
        ];
        for scrollback_rows in [0, 1, 10] {
            for collect in [false, true] {
                // Every row, ended or not, after every other.
                for order in 0..rows.len() * rows.len() * 4 {
                    let grids = [false, true].map(|cell_by_cell| {
                        let mut grid =
                            TerminalGrid::new(4, 2, GridLimits { scrollback_rows }).unwrap();
                        grid.collect_evicted_text(collect);
                        PUSH_CELL_BY_CELL.set(cell_by_cell);
                        for (index, wrapped) in [
                            (order / 4 % rows.len(), order % 2 == 1),
                            (order / 4 / rows.len(), order / 2 % 2 == 1),
                            (2, false),
                        ] {
                            let mut row = PhysicalRow::new();
                            row.cells.clone_from(&rows[index]);
                            row.set_wrapped(wrapped);
                            grid.push_history_row(&mut row);
                            assert_eq!(row.cells, []);
                        }
                        PUSH_CELL_BY_CELL.set(false);
                        grid
                    });
                    assert_same_history(&grids[0], &grids[1], &format!("{order}"));
                }
            }
        }
    }

    /// Without wide cells the rows are counted by division: the same count at every length.
    #[test]
    fn narrow_lines_count_their_rows_as_cells_do() {
        for len in 0..40 {
            let cells = vec![Cell::from_char('x', StyleId::DEFAULT, 1); len];
            for width in 0..14 {
                assert_eq!(
                    LogicalLine::from_slice(&cells).projected_row_count(width),
                    crate::reflow::projected_logical_line_row_count(&cells, width),
                    "{len} {width}"
                );
            }
        }
    }

    /// Whether a character joins the cluster before it is decided as segmenting the two together
    /// decides it, for every character after a cluster of each kind.
    #[test]
    fn joining_matches_segmenting_the_whole_cluster() {
        for cluster in [
            "",
            "a",
            "가",
            "\u{1100}",
            "e\u{301}",
            "क\u{94d}",
            "👩\u{200d}",
            "🇳",
            "\u{600}",
            "\u{1cf5}",
        ] {
            for ch in '\0'..=char::MAX {
                let mut text = cluster.to_owned();
                text.push(ch);
                let one = bmux_unicode_segmentation::graphemes(&text).count() == 1;
                assert_eq!(joins(cluster, ch), one, "{cluster:?} {ch:?}");
            }
        }
    }

    /// A history line stored compactly decodes to exactly the cells it was given: graphemes of
    /// any length, wide cells, style runs, empty text; a line compact storage cannot hold (a wide
    /// continuation, a zero width) keeps its cells; and both charge the bytes their cells would.
    #[test]
    fn compact_history_lines_decode_to_the_cells_they_hold() {
        let bold = StyleId(3);
        let cells = vec![
            Cell::new("a", StyleId::DEFAULT, 1),
            Cell::new("b", StyleId::DEFAULT, 1),
            Cell::new("界", bold, 2),
            Cell::new("e\u{301}", bold, 1),
            Cell::new("👨‍👩‍👧‍👦", StyleId(9), 2),
            Cell::new("", StyleId(9), 1),
            Cell::new(" ", StyleId::DEFAULT, 1),
        ];
        let line = LogicalLine::new(cells.clone());
        assert!(matches!(line.cells, LineCells::Compact(_)));
        assert_eq!(&*line.cells(), cells.as_slice());
        for width in 1..=12 {
            assert_eq!(
                line.projected_row_count(width),
                crate::reflow::projected_logical_line_row_count(&cells, width),
                "width {width}"
            );
        }
        assert_eq!(line.cells.decoded_bytes(), history_cells_bytes(&cells));
        assert_eq!(line.cells.len(), cells.len());
        let ascii: Vec<Cell> = "plain text"
            .chars()
            .map(|ch| Cell::from_char(ch, bold, 1))
            .collect();
        let line = LogicalLine::new(ascii.clone());
        assert!(matches!(&line.cells, LineCells::Compact(compact) if !compact.ends));
        assert_eq!(&*line.cells(), ascii.as_slice());
        let mut continued = cells;
        continued.push(Cell::spacer(bold));
        let line = LogicalLine::new(continued.clone());
        assert!(matches!(line.cells, LineCells::Cells(_)));
        assert_eq!(&*line.cells(), continued.as_slice());
        assert!(LogicalLine::new(Vec::new()).cells().is_empty());
    }

    #[test]
    fn assembly_rejects_gaps_identity_changes_and_budget_without_partial_commit() {
        let cells = vec![Cell::new("界", StyleId(0), 2)];
        let mut assembly = HistoryLineAssembly::new(7, 0, history_cells_bytes(&cells), true);
        let slice = HistorySlice {
            cells: std::borrow::Cow::Borrowed(&cells),
            next_cell_offset: 2,
            end: HistorySliceEnd::Continue,
        };
        assert_eq!(
            assembly.append(8, 0, 0, &slice),
            Err(HistorySliceError::StaleRevision)
        );
        assert_eq!(
            assembly.append(7, 0, 1, &slice),
            Err(HistorySliceError::InvalidOffset)
        );
        assembly.append(7, 0, 0, &slice).unwrap();
        assert!(assembly.completed().is_none());
        let end = HistorySlice {
            cells: std::borrow::Cow::Borrowed(&cells),
            next_cell_offset: 4,
            end: HistorySliceEnd::HardBreak,
        };
        assert_eq!(
            assembly.append(7, 0, 2, &end),
            Err(HistorySliceError::BudgetExhausted)
        );
        assert_eq!(assembly.next_offset(), 2);
        let end = HistorySlice {
            cells: std::borrow::Cow::Borrowed(&[]),
            next_cell_offset: 2,
            end: HistorySliceEnd::Open,
        };
        assembly.append(7, 0, 2, &end).unwrap();
        assert_eq!(
            assembly.completed(),
            Some((cells.as_slice(), HistorySliceEnd::Open))
        );
        assert!(assembly.prefix_unavailable());
        assert_eq!(
            assembly.append(7, 0, 2, &end),
            Err(HistorySliceError::InvalidOffset)
        );
    }

    #[test]
    fn history_byte_budget_discards_prefix_and_preserves_truncation() {
        let mut grid = TerminalGrid::new(4, 2, GridLimits::default()).unwrap();
        let style = StyleId(0);
        grid.push_history_line(LogicalLine::new(vec![Cell::new("old", style, 1)]));
        grid.push_history_line(LogicalLine::new(vec![Cell::new("new", style, 1)]));
        let budget = grid.main_history.back().unwrap().history_bytes();
        grid.evict_history_to_budget(budget);
        assert_eq!(grid.history_line_count(), 1);
        assert_eq!(grid.main_history.front().unwrap().cells()[0].text(), "new");
        assert!(grid.history_truncated());
        assert!(grid.history_bytes <= budget);
        let snapshot = GridSnapshot::from_grid(&grid, 0, usize::MAX);
        let restored = TerminalGrid::from_snapshot(&snapshot, GridLimits::default()).unwrap();
        assert!(restored.history_truncated());
        assert!(
            grid.try_clone_charged(&mut (1024 * 1024))
                .unwrap()
                .history_truncated()
        );
        let mut legacy = snapshot;
        legacy.history_truncated = None;
        assert!(
            TerminalGrid::from_snapshot(&legacy, GridLimits::default())
                .unwrap()
                .history_truncated()
        );

        grid.pending_history_cells = vec![Cell::new("oversized", style, 1)];
        grid.history_bytes += pending_cells_bytes(&grid.pending_history_cells);
        grid.evict_history_to_budget(1);
        assert_eq!(grid.history_line_count(), 0);
        assert_eq!(grid.pending_history_cells.capacity(), 0);
        assert_eq!(grid.history_bytes, 0);
    }

    #[test]
    fn main_row_slices_preserve_wide_cells_and_wrap_boundaries() {
        let mut grid = TerminalGrid::new(4, 2, GridLimits::default()).unwrap();
        grid.main_rows[0].set_cell(0, Cell::new("界", StyleId::DEFAULT, 2));
        grid.main_rows[0].set_cell(1, Cell::spacer(StyleId::DEFAULT));
        grid.main_rows[0].set_cell(2, Cell::new("x", StyleId::DEFAULT, 1));
        grid.main_rows[0].set_wrapped(true);
        let revision = grid.revision();
        assert_eq!(
            grid.main_row_slice(revision, 0, 0, 1, 10).unwrap_err(),
            HistorySliceError::BudgetExhausted
        );
        assert_eq!(
            grid.main_row_slice(revision, 0, 1, 4, 10).unwrap_err(),
            HistorySliceError::InvalidOffset
        );
        let first = grid.main_row_slice(revision, 0, 0, 2, 3).unwrap();
        assert_eq!(first.cells.len(), 2);
        assert_eq!(first.next_cell_offset, 2);
        assert_eq!(first.end, HistorySliceEnd::Continue);
        let last = grid.main_row_slice(revision, 0, 2, 2, 1).unwrap();
        assert_eq!(last.end, HistorySliceEnd::Open);
        assert_eq!(last.cells[0].text(), "x");
        assert_eq!(
            grid.main_row_slice(revision, 1, 0, 0, 0).unwrap().end,
            HistorySliceEnd::HardBreak
        );
        assert_eq!(
            grid.main_row_slice(revision.wrapping_add(1), 0, 0, 4, 10)
                .unwrap_err(),
            HistorySliceError::StaleRevision
        );
    }

    #[test]
    fn history_slices_preserve_column_boundaries_and_capture_revision() {
        let mut grid = TerminalGrid::new(4, 2, GridLimits::default()).unwrap();
        grid.push_history_line(LogicalLine::new(vec![
            Cell::new("界", StyleId::DEFAULT, 2),
            Cell::new("x", StyleId::DEFAULT, 1),
        ]));
        let revision = grid.revision();
        assert!(matches!(
            grid.history_slice(revision, 0, 1, 4, 20),
            Err(HistorySliceError::InvalidOffset)
        ));
        assert!(matches!(
            grid.history_slice(revision, 0, 0, 1, 20),
            Err(HistorySliceError::BudgetExhausted)
        ));
        assert!(matches!(
            grid.history_slice(revision, 0, 0, 2, 2),
            Err(HistorySliceError::BudgetExhausted)
        ));
        let first = grid.history_slice(revision, 0, 0, 2, 3).unwrap();
        assert_eq!(first.cells[0].text(), "界");
        assert_eq!(first.next_cell_offset, 2);
        assert_eq!(first.end, HistorySliceEnd::Continue);
        let last = grid
            .history_slice(revision, 0, first.next_cell_offset, 1, 1)
            .unwrap();
        assert_eq!(last.cells[0].text(), "x");
        assert_eq!(last.end, HistorySliceEnd::HardBreak);
        grid.pending_history_cells
            .push(Cell::new("z", StyleId::DEFAULT, 1));
        assert_eq!(
            grid.history_slice(revision, 1, 0, 1, 1).unwrap().end,
            HistorySliceEnd::Open
        );
        grid.process(b"a");
        assert!(matches!(
            grid.history_slice(revision, 0, 0, 4, 20),
            Err(HistorySliceError::StaleRevision)
        ));
    }

    #[test]
    fn sparse_wide_history_admission_ignores_unused_columns() {
        let mut grid = TerminalGrid::new(1000, 2, GridLimits::default()).unwrap();
        grid.process(b"a\r\nb\r\nc\r\nd");
        let mut budget = 1000;
        let rows = grid
            .try_display_rows_charged(2, 2, true, &mut budget)
            .unwrap();
        assert_eq!(rows, grid.main_display_rows(2, 2));
        assert!(budget > 0);
    }

    #[test]
    fn charged_projection_rejects_before_history_materialization() {
        let mut grid = TerminalGrid::new(4, 2, GridLimits::default()).unwrap();
        grid.process(b"abcdefghijklmnop");
        crate::reflow::reset_projection_stats();
        let mut budget = 2 * std::mem::size_of::<PhysicalRow>();
        assert!(
            grid.try_display_rows_charged(2, 2, true, &mut budget)
                .is_none()
        );
        assert_eq!(crate::reflow::projection_stats().physical_rows_projected, 0);
        let mut budget = 100_000;
        let rows = grid
            .try_display_rows_charged(2, 2, true, &mut budget)
            .unwrap();
        let actual = rows.capacity() * std::mem::size_of::<PhysicalRow>()
            + rows
                .iter()
                .map(|row| row.allocated_bytes().unwrap())
                .sum::<usize>();
        assert_eq!(100_000 - budget, actual);
        assert_eq!(rows, grid.main_display_rows(2, 2));
    }

    #[test]
    fn retained_capacity_accounts_for_unused_storage_and_clone_debit() {
        let mut grid = TerminalGrid::new(10, 2, GridLimits::default()).unwrap();
        grid.process(b"x");
        let initial = grid.retained_capacity_bytes().unwrap();
        let row = grid.main_rows.front_mut().unwrap();
        let old_cells = row.cells.capacity();
        let old_text = row.cells[0].text.capacity();
        row.cells.reserve_exact(100);
        row.cells[0].text.move_to_heap();
        let extra = (row.cells.capacity() - old_cells) * std::mem::size_of::<Cell>()
            + row.cells[0].text.capacity()
            - old_text;
        assert_eq!(grid.retained_capacity_bytes(), Some(initial + extra));
        let mut budget = 100_000;
        let cloned = grid.try_clone_charged(&mut budget).unwrap();
        assert_eq!(100_000 - budget, cloned.retained_capacity_bytes().unwrap());
        assert_eq!(cloned.snapshot(0, 2), grid.snapshot(0, 2));
        assert!(cloned.retained_capacity_bytes().unwrap() < initial + extra);
    }

    #[test]
    fn logical_line_projection_cache_keeps_width_and_count_coherent() {
        let line = LogicalLine::new(vec![Cell::new("x".to_owned(), StyleId::DEFAULT, 1); 120]);
        std::thread::scope(|scope| {
            for width in [2, 3, 5, 8, 12] {
                let line = &line;
                scope.spawn(move || {
                    for _ in 0..1_000 {
                        assert_eq!(line.projected_row_count(width), 120 / width);
                        assert_eq!(line.clone().projected_row_count(width), 120 / width);
                    }
                });
            }
        });
    }

    #[test]
    fn content_revision_ignores_cursor_only_changes() {
        let mut grid = TerminalGrid::new(10, 2, GridLimits::default()).unwrap();
        let initial_revision = grid.revision();
        let initial_content_revision = grid.content_revision();

        grid.process(b"\x1b[2;4H");

        assert!(grid.revision() > initial_revision);
        assert_eq!(grid.content_revision(), initial_content_revision);
    }

    #[test]
    fn content_revision_tracks_visible_content_changes() {
        let mut grid = TerminalGrid::new(10, 2, GridLimits::default()).unwrap();
        let initial_content_revision = grid.content_revision();

        grid.process(b"x");
        let printed_content_revision = grid.content_revision();
        assert!(printed_content_revision > initial_content_revision);

        grid.process(b"\x1b[K");
        assert!(grid.content_revision() > printed_content_revision);
    }

    #[test]
    fn main_content_rows_excludes_unused_viewport_padding() {
        let mut grid = TerminalGrid::new(10, 5, GridLimits::default()).unwrap();

        grid.process(b"hello\r\nworld");

        let rows = grid.main_content_rows();
        let text = rows.iter().map(row_text).collect::<Vec<_>>();
        assert_eq!(text, vec!["hello", "world"]);
    }

    #[test]
    fn main_content_rows_preserves_intentional_blank_output_lines() {
        let mut grid = TerminalGrid::new(10, 5, GridLimits::default()).unwrap();

        grid.process(b"before\r\n\r\nafter");

        let rows = grid.main_content_rows();
        let text = rows.iter().map(row_text).collect::<Vec<_>>();
        assert_eq!(text, vec!["before", "", "after"]);
    }

    #[test]
    fn single_row_alternate_scroll_clears_content_without_main_history() {
        for sequence in [b"\n".as_slice(), b"\x1bM"] {
            let mut grid = TerminalGrid::new(10, 1, GridLimits::default()).unwrap();
            grid.process(b"main\x1b[?1049halt");
            grid.process(sequence);
            assert_eq!(row_text(&grid.display_rows(0, 1)[0]), "");
            assert_eq!(grid.total_scrolled_rows(), 0);
            assert_eq!(
                grid.viewport_scroll_revision(),
                u64::from(sequence == b"\n")
            );
            grid.process(b"\x1b[?1049l");
            assert_eq!(row_text(&grid.display_rows(0, 1)[0]), "main");
        }
    }

    #[test]
    fn same_width_anchor_mapping_only_materializes_the_selected_row() {
        let mut grid = TerminalGrid::new(80, 3, GridLimits::default()).unwrap();
        for _ in 0..100 {
            grid.process(b"history\r\n");
        }
        let mut budget = 4096;
        assert_eq!(
            grid.main_position_at_width(0, 1, 80, &mut budget).unwrap(),
            (0, 1)
        );
        let mut wide = TerminalGrid::new(4, 1, GridLimits::default()).unwrap();
        wide.process("ab界".as_bytes());
        assert!(wide.main_position_at_width(0, 3, 4, &mut 4096).is_err());
        assert_eq!(
            wide.main_position_at_width(0, 2, 4, &mut 4096).unwrap(),
            (0, 2)
        );
    }

    #[test]
    fn captured_anchor_joins_pending_prefix_without_padding_completed_history() {
        let mut grid = TerminalGrid::new(8, 2, GridLimits::default()).unwrap();
        grid.process(b"x\r\nabcdefghijklmnopqrst");
        assert_eq!(grid.main_history.len(), 1);
        assert_ne!(grid.pending_history_cells, [] as [crate::model::Cell; 0]);
        assert_eq!(
            grid.captured_anchor_at_width(0, 0, 4, &mut 100_000)
                .unwrap(),
            (0, 0)
        );
        assert_eq!(
            grid.captured_anchor_at_width(1, 8, 4, &mut 100_000)
                .unwrap(),
            (3, 0)
        );
        assert!(grid.captured_anchor_at_width(1, 8, 4, &mut 0).is_err());
        assert!(
            grid.captured_anchor_at_width(20, 0, 4, &mut 100_000)
                .is_err()
        );
    }

    #[test]
    fn captured_positions_and_viewport_anchors_share_reflow_coordinates() {
        let mut grid = TerminalGrid::new(8, 2, GridLimits::default()).unwrap();
        grid.process(b"x\r\nabcdefghijklmnopqrst");
        for width in [4, 8, 12] {
            assert_eq!(
                grid.captured_position_at_width(0, 0, width, &mut 100_000)
                    .unwrap(),
                grid.captured_anchor_at_width(1, 8, width, &mut 100_000)
                    .unwrap(),
            );
            assert_eq!(
                grid.captured_position_at_width(-1, 0, width, &mut 100_000)
                    .unwrap(),
                grid.captured_anchor_at_width(1, 0, width, &mut 100_000)
                    .unwrap(),
            );
            assert_eq!(
                grid.captured_position_at_width(-2, 0, width, &mut 100_000)
                    .unwrap(),
                (0, 0)
            );
        }
        assert!(
            grid.captured_position_at_width(-3, 0, 4, &mut 100_000)
                .is_err()
        );
        assert!(
            grid.captured_position_at_width(2, 0, 4, &mut 100_000)
                .is_err()
        );
        assert!(grid.captured_position_at_width(0, 0, 4, &mut 0).is_err());
    }

    #[test]
    fn captured_anchor_preserves_empty_rows_and_rejects_wide_interiors() {
        let mut grid = TerminalGrid::new(8, 3, GridLimits::default()).unwrap();
        grid.process("界\r\n\r\nz".as_bytes());
        assert_eq!(
            grid.captured_anchor_at_width(2, 0, 4, &mut 100_000)
                .unwrap(),
            (2, 0)
        );
        assert!(
            grid.captured_anchor_at_width(0, 1, 4, &mut 100_000)
                .is_err()
        );
        assert!(
            grid.captured_anchor_at_width(0, 0, 0, &mut 100_000)
                .is_err()
        );
    }

    #[test]
    fn projected_main_row_count_accepts_trailing_wide_continuation() {
        let mut grid = TerminalGrid::new(4, 1, GridLimits::default()).unwrap();
        grid.process("ab界".as_bytes());
        assert!(grid.main_position_at_width(0, 3, 2, &mut 100_000).is_err());
        assert_eq!(grid.main_row_count_at_width(2, &mut 100_000).unwrap(), 2);
        assert_eq!(grid.main_row_count_at_width(4, &mut 0).unwrap(), 1);
        assert!(grid.main_row_count_at_width(0, &mut 100_000).is_err());
        assert!(grid.main_row_count_at_width(2, &mut 1).is_err());
    }

    #[test]
    fn live_resize_anchor_uses_trimmed_lines_and_signed_history_rows() {
        let mut grid = TerminalGrid::new(8, 3, GridLimits::default()).unwrap();
        grid.process(b"abcdefghijkl");
        assert_eq!(
            grid.live_position_after_resize(1, 2, 4, 2, &mut 100_000)
                .unwrap(),
            (1, 2)
        );
        assert_eq!(
            grid.live_position_after_resize(0, 0, 4, 2, &mut 100_000)
                .unwrap(),
            (-1, 0)
        );
        assert!(
            grid.live_position_after_resize(2, 0, 4, 2, &mut 100_000)
                .is_err()
        );
        assert!(grid.live_position_after_resize(0, 0, 4, 2, &mut 0).is_err());
        grid.resize(4, 2).unwrap();
        assert_eq!(grid.display_rows(0, 2)[1].cells()[2].text(), "k");
    }

    /// An image may be placed below the cursor and all text (its program homed the cursor), or
    /// below the screen once it shrank.
    #[test]
    fn resize_anchors_below_all_text_keep_their_distance() {
        let mut grid = TerminalGrid::new(8, 6, GridLimits::default()).unwrap();
        grid.process(b"text\x1b[H");
        let at = |row, width, height| {
            grid.retained_position_after_resize(row, 0, width, height, &mut 100_000)
        };
        assert_eq!(at(3, 20, 6), Ok((3, 0)));
        assert_eq!(at(3, 8, 2), Ok((3, 0)));
        assert_eq!(at(9, 8, 6), Ok((9, 0)));
        // The text above takes two rows now.
        assert_eq!(at(3, 2, 6), Ok((4, 0)));
    }

    #[test]
    fn retained_resize_anchor_maps_history_and_pending_prefix() {
        let mut grid = TerminalGrid::new(4, 2, GridLimits::default()).unwrap();
        grid.process(b"old\r\nabcdefghijkl");
        assert_eq!(
            grid.retained_position_after_resize(-1, 0, 8, 2, &mut 100_000)
                .unwrap(),
            (0, 0)
        );
        assert_eq!(
            grid.retained_position_after_resize(-2, 0, 8, 2, &mut 100_000)
                .unwrap(),
            (-1, 0)
        );
        grid.resize(8, 2).unwrap();
        assert_eq!(row_text(&grid.display_rows(0, 2)[0]), "abcdefgh");
    }

    #[test]
    fn resize_working_budget_includes_grapheme_text() {
        let mut grid = TerminalGrid::new(4, 2, GridLimits::default()).unwrap();
        grid.process("a\u{301}\u{302}\u{303}".as_bytes());
        let metadata = 8 * (std::mem::size_of::<Cell>() + 1);
        let mut insufficient = metadata;
        assert!(grid.charge_resize_working_copy(&mut insufficient).is_err());
        let text_bytes: usize = grid
            .main_rows
            .iter()
            .flat_map(PhysicalRow::cells)
            .map(|cell| cell.text().len())
            .sum();
        let mut budget = metadata + text_bytes;
        grid.charge_resize_working_copy(&mut budget).unwrap();
        assert_eq!(budget, 0);
    }

    #[test]
    fn resize_keeps_blanks_ending_the_hidden_part_of_a_line() {
        // At two columns the line's middle row is blank and scrolls above the screen, while
        // the line goes on below it: those blanks are inside the line.
        let mut grid = TerminalGrid::new(
            6,
            1,
            GridLimits {
                scrollback_rows: 100,
            },
        )
        .unwrap();
        grid.process(b"ab  cd");
        grid.resize(2, 1).unwrap();
        grid.process(b"\r\n");
        grid.resize(6, 2).unwrap();
        assert_eq!(crate::content_text(&grid).lines().next(), Some("ab  cd"));
    }

    #[test]
    fn blank_resize_anchor_can_move_into_history_without_cursor_clamping() {
        let mut grid = TerminalGrid::new(8, 3, GridLimits::default()).unwrap();
        grid.process(b"a\r\nbbbbbbbb\r\ncccccccc");
        assert_eq!(
            grid.live_position_after_resize(0, 2, 4, 2, &mut 100_000)
                .unwrap(),
            (-3, 2),
        );
        grid.resize(4, 2).unwrap();
        // Resize accepts cell placements in padding; text lookup stays strict.
        assert!(
            grid.history_position_at_width(0, 2, 8, &mut 100_000)
                .is_err()
        );
        assert_eq!(
            grid.retained_position_after_resize(-3, 2, 8, 2, &mut 100_000)
                .unwrap(),
            (-2, 2)
        );
    }

    #[test]
    fn repeated_resize_preserves_live_content_and_cursor() {
        let mut grid = TerminalGrid::new(12, 3, GridLimits::default()).unwrap();
        grid.process(b"abcdefghi");
        for (width, height) in [(5, 3), (12, 4), (4, 5), (12, 3)] {
            grid.resize(width, height).unwrap();
            let rows = grid.main_content_rows();
            assert_eq!(rows.iter().map(row_text).collect::<String>(), "abcdefghi");
            assert_eq!(grid.cursor.col, 9 % usize::from(width));
            assert_eq!(grid.cursor.row, 9 / usize::from(width));
        }
    }

    #[test]
    fn narrowing_resize_retains_lines_moved_to_history() {
        let mut grid = TerminalGrid::new(5, 4, GridLimits::default()).unwrap();
        grid.process(b"one\r\ntwo\r\nthree\r\nfour");
        crate::reflow::reset_projection_stats();
        grid.resize(2, 1).unwrap();
        let stats = crate::reflow::projection_stats();
        assert_eq!(stats.logical_lines_projected, 1);
        assert_eq!(stats.physical_rows_projected, 2);
        let rows = grid.main_content_rows();
        assert_eq!(
            rows.iter().map(row_text).collect::<Vec<_>>(),
            ["on", "e", "tw", "o", "th", "re", "e", "fo", "ur"]
        );
        assert_eq!(
            rows.iter().map(PhysicalRow::wrapped).collect::<Vec<_>>(),
            [true, false, true, false, true, true, false, true, false]
        );
    }

    #[test]
    fn shrinking_height_does_not_project_lines_moved_to_history() {
        let mut grid = TerminalGrid::new(5, 4, GridLimits::default()).unwrap();
        grid.process(b"one\r\ntwo\r\nthree\r\nfour");
        let before = grid.main_content_rows();
        crate::reflow::reset_projection_stats();
        grid.resize(5, 1).unwrap();
        let stats = crate::reflow::projection_stats();
        assert_eq!(stats.logical_lines_projected, 1);
        assert_eq!(stats.physical_rows_projected, 1);
        assert_eq!(grid.main_content_rows(), before);
    }

    #[test]
    fn display_window_prepends_padding_without_reordering_content() {
        let mut grid = TerminalGrid::new(5, 3, GridLimits::default()).unwrap();
        grid.process(b"one\r\ntwo\r\nthree");
        for mode in [GridMode::Main, GridMode::Alternate] {
            grid.set_mode(mode);
            if mode == GridMode::Alternate {
                grid.process(b"alt\r\ntwo\r\nlast");
            }
            let full = grid.display_rows_unpadded(0, 3);
            for offset in 0..=4 {
                let window = grid.display_window(GridRowWindow {
                    scrollback_offset: offset,
                    rows: 5,
                });
                let retained = 3_usize.saturating_sub(offset);
                assert_eq!(window.rows.len(), 5);
                assert_eq!(&window.rows[5 - retained..], &full[..retained]);
                assert!(
                    window.rows[..5 - retained]
                        .iter()
                        .all(|row| row.cells().is_empty())
                );
                assert!(!window.has_more_above);
            }
        }
    }

    #[test]
    fn main_row_windows_match_retained_slices() {
        let mut grid = TerminalGrid::new(3, 3, GridLimits { scrollback_rows: 4 }).unwrap();
        grid.process("\x1b[31m界e\u{301}\r\n\x1b[44m界界\r\nabc界def界ghi界jkl".as_bytes());
        for width in [3, 2, 7] {
            grid.resize(width, 3).unwrap();
            // Assemble the reference without the window collector under test.
            let mut all = Vec::new();
            for line in &grid.main_history {
                all.extend(crate::reflow::project_logical_line(
                    &line.cells(),
                    grid.width,
                ));
            }
            if !grid.pending_history_cells.is_empty() {
                let mut pending =
                    crate::reflow::project_logical_line(&grid.pending_history_cells, grid.width);
                for row in &mut pending {
                    row.set_wrapped(true);
                }
                all.extend(pending);
            }
            all.extend(grid.main_rows.iter().cloned());
            for offset in (0..=all.len() + 1).chain([usize::MAX]) {
                for requested in [0, 1, 2, 3, 5, usize::MAX] {
                    let end = all.len().saturating_sub(offset);
                    let start = end.saturating_sub(requested);
                    crate::reflow::reset_projection_stats();
                    assert_eq!(
                        grid.main_display_rows(offset, requested),
                        all[start..end],
                        "width {width}, offset {offset}, requested {requested}"
                    );
                    let stats = crate::reflow::projection_stats();
                    assert!(
                        stats.physical_rows_projected <= end - start,
                        "projection exceeded returned window at offset {offset}"
                    );
                    if requested == 0 {
                        assert_eq!(stats.logical_lines_projected, 0);
                    }
                }
            }
        }
    }

    #[test]
    fn projected_history_count_cache_tracks_resize_append_and_eviction() {
        let mut grid = TerminalGrid::new(5, 2, GridLimits { scrollback_rows: 2 }).unwrap();
        grid.process(b"abcdefghij\r\nk\r\nl");
        assert_eq!(grid.history_projected_row_count(), 2);
        grid.resize(3, 2).unwrap();
        assert!(grid.main_history_projected_rows.get().is_none());
        for chunk in [b"m\r\n".as_slice(), b"nopqrst\r\n", b"u\r\n", b"v\r\n"] {
            grid.process(chunk);
            let expected: usize = grid
                .main_history
                .iter()
                .map(|line| line.projected_row_count(grid.width))
                .sum();
            assert_eq!(grid.history_projected_row_count(), expected);
            assert_eq!(grid.main_history_projected_rows.get(), Some(&expected));
            assert_eq!(
                grid.scrollback_rows_hint(),
                grid.all_main_rows_slow().len().saturating_sub(2)
            );
        }
        grid.resize(3, 4).unwrap();
        assert!(grid.main_history_projected_rows.get().is_some());
        grid.process(b"\x1b[3J");
        assert_eq!(grid.history_projected_row_count(), 0);
    }

    #[test]
    fn snapshot_long_history_projects_only_requested_window() {
        let mut grid = TerminalGrid::new(
            10,
            2,
            GridLimits {
                scrollback_rows: 20_000,
            },
        )
        .unwrap();
        let mut original_text = String::new();
        for index in 0..10_000 {
            let row = format!("{index:010}");
            original_text.push_str(&row);
            grid.process(row.as_bytes());
        }
        for completed in [false, true] {
            if completed {
                grid.process(b"\r\nend\r\nlast");
            }
            for offset in [10, 5_000] {
                crate::reflow::reset_projection_stats();
                let snapshot = grid.snapshot(offset, 2);
                assert_eq!(snapshot.rows.len(), 2);
                assert!(snapshot.rows.iter().all(|row| row.wrapped));
                for (index, row) in snapshot.rows.iter().enumerate() {
                    let text: String = row.runs.iter().map(|run| run.text.as_str()).collect();
                    let expected = 10_000 + usize::from(completed) * 2 - offset - 2 + index;
                    assert_eq!(
                        text,
                        format!("{expected:010}"),
                        "completed={completed}, offset={offset}"
                    );
                }
                assert_eq!(crate::reflow::projection_stats().physical_rows_projected, 2);
            }
            let mut resized = grid.clone();
            for width in [5, 20, 10] {
                resized.resize(width, 2).unwrap();
                let full = resized.snapshot(0, 20_010);
                let projected_text: String = full
                    .rows
                    .iter()
                    .flat_map(|row| &row.runs)
                    .map(|run| run.text.as_str())
                    .collect();
                let expected_text = if completed {
                    format!("{original_text}endlast")
                } else {
                    original_text.clone()
                };
                assert_eq!(
                    projected_text, expected_text,
                    "completed={completed}, width={width}"
                );
                let mut recovered = TerminalGrid::from_snapshot(
                    &full,
                    GridLimits {
                        scrollback_rows: 20_000,
                    },
                )
                .unwrap();
                assert_eq!(recovered.snapshot(0, 20_010), full);
                for offset in [10, 1_000] {
                    crate::reflow::reset_projection_stats();
                    let window = resized.snapshot(offset, 2);
                    let end = full.rows.len() - offset;
                    assert_eq!(
                        window.rows,
                        full.rows[end - 2..end],
                        "completed={completed}, width={width}, offset={offset}"
                    );
                    assert_eq!(crate::reflow::projection_stats().physical_rows_projected, 2);
                    assert_eq!(recovered.snapshot(offset, 2).rows, window.rows);
                }
                let mut continued = resized.clone();
                for output in [
                    b"more\r\nnext".as_slice(),
                    b"\x1b[?1049htui",
                    b"\x1b[?1049ltail",
                ] {
                    continued.process(output);
                    recovered.process(output);
                    assert_eq!(recovered.snapshot(0, 20_010), continued.snapshot(0, 20_010));
                }
            }
        }
    }

    #[test]
    fn pending_history_windows_preserve_rows_and_wrap_boundaries() {
        let mut grid = TerminalGrid::new(5, 2, GridLimits::default()).unwrap();
        grid.process(b"old\r\nolder\r\nabcdefghijklmnop");
        let full = grid.snapshot(0, 20);
        assert!(full.rows.len() > 4);
        assert!(full.rows.iter().any(|row| row.wrapped));
        for offset in 0..full.rows.len() {
            for requested in [2, 3, 4] {
                let window = grid.snapshot(offset, requested);
                let end = full.rows.len().saturating_sub(offset);
                let start = end.saturating_sub(requested);
                assert_eq!(
                    window.rows,
                    full.rows[start..end],
                    "offset={offset}, requested={requested}"
                );
            }
        }
    }

    #[test]
    fn scrollback_hint_counts_projected_rows_across_reflow_and_hydration() {
        let limits = GridLimits {
            scrollback_rows: 20,
        };
        let mut grid = TerminalGrid::new(5, 2, limits).unwrap();
        grid.process(b"abcdefghij\r\nk\r\nl");
        assert_eq!(grid.scrollback_rows_hint(), 2);
        for width in [5, 10, 3, 7] {
            grid.resize(width, 2).unwrap();
            let expected = grid.all_main_rows_slow().len().saturating_sub(2);
            assert_eq!(grid.scrollback_rows_hint(), expected);
            let snapshot = grid.snapshot(0, expected.saturating_add(2));
            assert_eq!(usize::try_from(snapshot.scrollback_rows).unwrap(), expected);
            let hydrated = TerminalGrid::from_snapshot(&snapshot, limits).unwrap();
            assert_eq!(hydrated.scrollback_rows_hint(), expected);
            grid.process(b"\x1b[?1049h");
            assert_eq!(grid.scrollback_rows_hint(), 0);
            grid.process(b"\x1b[?1049l");
            assert_eq!(grid.scrollback_rows_hint(), expected);
        }
    }

    #[test]
    fn height_resize_shift_tracks_pending_rows_and_eviction() {
        let mut wrapped = TerminalGrid::new(5, 2, GridLimits::default()).unwrap();
        wrapped.process(b"abcdefghijklmnop");
        assert_ne!(wrapped.pending_history_cells, [] as [crate::model::Cell; 0]);
        let before = wrapped.cursor().row;
        let shift = wrapped.resize_with_main_row_shift(5, 4).unwrap().unwrap();
        assert_eq!(shift, -2);
        assert_eq!(wrapped.cursor().row, before + 2);
        let shift = wrapped.resize_with_main_row_shift(5, 2).unwrap().unwrap();
        assert_eq!(shift, 2);
        assert_eq!(wrapped.cursor().row, before);

        let mut evicted = TerminalGrid::new(5, 4, GridLimits { scrollback_rows: 0 }).unwrap();
        evicted.process(b"a\r\nb\r\nc\r\nd");
        assert_eq!(evicted.resize_with_main_row_shift(5, 2).unwrap(), Some(2));
        assert_eq!(evicted.scrollback_rows_hint(), 0);
        assert_eq!(evicted.cursor().row, 1);
        assert_eq!(evicted.resize_with_main_row_shift(10, 2).unwrap(), None);
    }

    #[test]
    fn main_content_rows_reflows_on_resize() {
        let mut grid = TerminalGrid::new(5, 2, GridLimits::default()).unwrap();
        grid.process(b"abcdefghij");

        grid.resize(10, 5).unwrap();

        let rows = grid.main_content_rows();
        let text = rows.iter().map(row_text).collect::<Vec<_>>();
        assert_eq!(text, vec!["abcdefghij"]);
    }

    #[test]
    fn plain_text_soft_wraps_and_reflows() {
        let mut grid = TerminalGrid::new(
            5,
            2,
            GridLimits {
                scrollback_rows: 20,
            },
        )
        .unwrap();
        grid.process(b"abcdefghij");
        assert_eq!(grid.all_main_rows_slow().len(), 2);
        assert!(grid.all_main_rows_slow()[0].wrapped());
        assert!(!grid.all_main_rows_slow()[1].wrapped());

        grid.resize(10, 2).unwrap();
        let rows = grid.all_main_rows_slow();
        let text_row = rows
            .iter()
            .find(|row| row_text(row) == "abcdefghij")
            .expect("reflowed logical line should be retained");
        assert!(!text_row.wrapped());
    }

    #[test]
    fn resize_reflows_line_split_across_history_and_viewport() {
        let mut grid = TerminalGrid::new(
            5,
            2,
            GridLimits {
                scrollback_rows: 20,
            },
        )
        .unwrap();
        grid.process(b"abcdefghijk");

        grid.resize(10, 2).unwrap();

        let rows = grid.display_rows(0, 2);
        assert_eq!(row_text(&rows[0]), "abcdefghij");
        assert_eq!(row_text(&rows[1]), "k");
    }

    #[test]
    fn hard_newline_does_not_join_during_reflow() {
        let mut grid = TerminalGrid::new(
            5,
            2,
            GridLimits {
                scrollback_rows: 20,
            },
        )
        .unwrap();
        grid.process(b"abc\r\ndef");
        grid.resize(10, 2).unwrap();
        let rows = grid.all_main_rows_slow();
        let texts = rows.iter().map(row_text).collect::<Vec<_>>();
        assert!(texts.windows(2).any(|window| window == ["abc", "def"]));
    }

    #[test]
    fn alternate_screen_is_isolated_from_main_scrollback() {
        let mut grid = TerminalGrid::new(
            5,
            2,
            GridLimits {
                scrollback_rows: 20,
            },
        )
        .unwrap();
        grid.process(b"main");
        grid.set_mode(GridMode::Alternate);
        grid.process(b"alt text wraps");
        grid.resize(8, 2).unwrap();
        grid.set_mode(GridMode::Main);
        assert_eq!(row_text(&grid.viewport_rows()[0]), "main");
    }

    #[test]
    fn alternate_screen_resize_keeps_main_screen_writable_after_exit() {
        let mut grid = TerminalGrid::new(
            5,
            2,
            GridLimits {
                scrollback_rows: 20,
            },
        )
        .unwrap();
        grid.process(b"top\r\nbot");
        grid.save_cursor();
        grid.set_mode(GridMode::Alternate);
        grid.process(b"alternate");

        grid.resize(9, 5).unwrap();
        grid.set_mode(GridMode::Main);
        grid.restore_cursor();
        grid.process(b"\r\nPROMPT");

        assert_eq!(grid.viewport_rows().len(), 5);
        assert_eq!(row_text(&grid.viewport_rows()[0]), "top");
        assert_eq!(row_text(&grid.viewport_rows()[1]), "bot");
        assert_eq!(row_text(&grid.viewport_rows()[2]), "PROMPT");
    }

    #[test]
    fn alternate_screen_resize_preserves_main_cursor_anchor_across_width_reflow() {
        let mut grid = TerminalGrid::new(5, 2, GridLimits::default()).unwrap();
        grid.process(b"abcdefgh");
        grid.save_cursor();
        grid.set_mode(GridMode::Alternate);

        grid.resize(10, 4).unwrap();
        grid.set_mode(GridMode::Main);
        grid.restore_cursor();
        grid.process(b"X");

        assert_eq!(grid.viewport_rows().len(), 4);
        assert_eq!(row_text(&grid.viewport_rows()[0]), "abcdefghX");
    }

    #[test]
    fn repeated_alternate_screen_resizes_leave_both_screens_usable() {
        let mut grid = TerminalGrid::new(8, 3, GridLimits::default()).unwrap();
        for (width, height) in [(16, 6), (4, 2), (12, 5), (7, 4)] {
            grid.save_cursor();
            grid.set_mode(GridMode::Alternate);
            grid.process(b"alternate");
            grid.resize(width, height).unwrap();
            grid.set_mode(GridMode::Main);
            grid.restore_cursor();
            grid.process(b"x");

            assert_eq!(grid.viewport_rows().len(), usize::from(height));
            assert!(grid.cursor().row < usize::from(height));
            assert!(grid.cursor().col < usize::from(width));
        }
    }

    #[test]
    fn sgr_styles_are_interned() {
        let mut grid = TerminalGrid::new(10, 2, GridLimits::default()).unwrap();
        grid.process(b"\x1b[31mred\x1b[0m plain");
        let rows = grid.all_main_rows_slow();
        let red = rows[0].cells()[0].style();
        let plain = rows[0].cells()[3].style();
        assert_ne!(red, plain);
        assert_eq!(grid.palette().get(red).fg, Some(Color::Indexed(1)));
    }

    #[test]
    fn wide_chars_keep_spacer_cells() {
        let mut grid = TerminalGrid::new(4, 2, GridLimits::default()).unwrap();
        grid.process("a界b".as_bytes());
        let rows = grid.all_main_rows_slow();
        assert_eq!(rows[0].cells()[1].text(), "界");
        assert!(rows[0].cells()[2].is_wide_continuation());
    }

    #[test]
    fn combining_chars_attach_to_previous_cell() {
        let mut grid = TerminalGrid::new(5, 2, GridLimits::default()).unwrap();
        grid.process("e\u{301}".as_bytes());

        assert_eq!(grid.all_main_rows_slow()[0].cells()[0].text(), "e\u{301}");
        assert_eq!(grid.cursor().col, 1);
    }

    #[test]
    fn scrollback_limit_bounds_retained_main_rows() {
        let mut grid = TerminalGrid::new(5, 2, GridLimits { scrollback_rows: 1 }).unwrap();
        grid.process(b"1\r\n2\r\n3\r\n4");

        assert_eq!(grid.all_main_rows_slow().len(), 3);
    }

    #[test]
    fn resize_remaps_cursor_to_same_logical_column() {
        let mut grid = TerminalGrid::new(
            10,
            2,
            GridLimits {
                scrollback_rows: 20,
            },
        )
        .unwrap();
        grid.process(b"abcdefg");

        grid.resize(4, 2).unwrap();

        assert_eq!(grid.cursor().col, 3);
        let rows = grid.all_main_rows_slow();
        assert_eq!(row_text(&rows[0]), "abcd");
        assert_eq!(row_text(&rows[1]), "efg");
    }

    #[test]
    fn large_scrollback_resize_and_snapshot_project_only_visible_tail() {
        let mut grid = TerminalGrid::new(
            80,
            20,
            GridLimits {
                scrollback_rows: 5_000,
            },
        )
        .unwrap();
        for index in 0..5_000 {
            grid.process(format!("line-{index:04} payload payload payload\r\n").as_bytes());
        }

        crate::reflow::reset_projection_stats();
        grid.resize(24, 20).unwrap();
        let resize_stats = crate::reflow::projection_stats();
        assert!(
            resize_stats.logical_lines_projected <= 24,
            "resize should project only the live tail, got {resize_stats:?}"
        );

        crate::reflow::reset_projection_stats();
        let snapshot = grid.snapshot(0, 20);
        let snapshot_stats = crate::reflow::projection_stats();
        assert_eq!(snapshot.rows.len(), 20);
        assert!(
            snapshot_stats.logical_lines_projected <= 20,
            "bounded snapshot should project only visible rows, got {snapshot_stats:?}"
        );

        let clamped_snapshot = grid.snapshot(0, usize::MAX);
        assert_eq!(clamped_snapshot.rows.len(), grid.height());
    }

    #[test]
    fn large_scrollback_resize_reflows_and_remains_bounded() {
        let mut grid = TerminalGrid::new(
            80,
            20,
            GridLimits {
                scrollback_rows: 500,
            },
        )
        .unwrap();
        for index in 0..1_500 {
            grid.process(format!("line-{index:04} payload payload payload\r\n").as_bytes());
        }

        grid.resize(24, 20).unwrap();
        assert!(grid.main_history.len() <= 500);
        let narrow_text = crate::visible_text(&grid, 0, 80);
        assert!(narrow_text.contains("line-1499"));
        assert!(narrow_text.contains("payload"));

        grid.resize(100, 20).unwrap();
        assert!(grid.main_history.len() <= 500);
        let wide_text = crate::visible_text(&grid, 0, 40);
        assert!(wide_text.contains("line-1499 payload payload payload"));
    }

    #[test]
    fn compact_palette_reclaims_dead_styles_and_syncs_replicas() {
        let limits = GridLimits {
            scrollback_rows: 10,
        };
        let mut source = TerminalGrid::new(20, 4, limits).unwrap();
        let mut replica = TerminalGrid::new(20, 4, limits).unwrap();
        let mut cursor = crate::ReplicaCursor::default();
        let mut frame = Vec::new();

        // Emit 120 lines with distinct 24-bit foreground colors so earlier lines
        // are evicted from scrollback, leaving their styles unreferenced.
        for index in 0..120_u32 {
            let r = u8::try_from(index % 250).unwrap();
            let g = u8::try_from((index * 3) % 250).unwrap();
            let b = u8::try_from((index * 7) % 250).unwrap();
            source.process(format!("\x1b[38;2;{r};{g};{b}mL{index:03}\x1b[0m\r\n").as_bytes());
        }
        let summary = source.write_frame_since(cursor, usize::MAX, &mut frame);
        assert!(replica.apply_frame(&frame, &mut cursor).is_ok());
        assert_eq!(cursor, summary.next);

        let before_len = source.palette().len();
        assert!(before_len > 100);

        // Snapshot live resolved styles before compaction.
        let before_viewport: Vec<Vec<(String, Style)>> = (0..source.height())
            .map(|row| {
                source
                    .viewport_row_ref(row)
                    .unwrap()
                    .cells()
                    .iter()
                    .map(|c| (c.text().to_owned(), source.palette().get(c.style())))
                    .collect()
            })
            .collect();
        let before_history: Vec<Vec<(String, Style)>> = source
            .main_history
            .iter()
            .map(|line| {
                line.cells()
                    .iter()
                    .map(|c| (c.text().to_owned(), source.palette().get(c.style())))
                    .collect()
            })
            .collect();

        let removed = source.compact_palette();
        assert!(
            removed > 80,
            "expected dead styles to be reclaimed, removed={removed}"
        );
        assert!(source.palette().len() < 30);

        // Verify every live cell (viewport + CompactCells history) resolves to the exact same Style.
        let after_viewport: Vec<Vec<(String, Style)>> = (0..source.height())
            .map(|row| {
                source
                    .viewport_row_ref(row)
                    .unwrap()
                    .cells()
                    .iter()
                    .map(|c| (c.text().to_owned(), source.palette().get(c.style())))
                    .collect()
            })
            .collect();
        let after_history: Vec<Vec<(String, Style)>> = source
            .main_history
            .iter()
            .map(|line| {
                line.cells()
                    .iter()
                    .map(|c| (c.text().to_owned(), source.palette().get(c.style())))
                    .collect()
            })
            .collect();
        assert_eq!(before_viewport, after_viewport);
        assert_eq!(before_history, after_history);

        // Downstream replica receives a reset frame and matches source exactly.
        let summary = source.write_frame_since(cursor, usize::MAX, &mut frame);
        assert!(
            summary.reset,
            "compaction must trigger a replica reset frame"
        );
        assert!(replica.apply_frame(&frame, &mut cursor).is_ok());
        assert_eq!(replica.palette().len(), source.palette().len());
        let replica_viewport: Vec<Vec<(String, Style)>> = (0..replica.height())
            .map(|row| {
                replica
                    .viewport_row_ref(row)
                    .unwrap()
                    .cells()
                    .iter()
                    .map(|c| (c.text().to_owned(), replica.palette().get(c.style())))
                    .collect()
            })
            .collect();
        assert_eq!(after_viewport, replica_viewport);
    }

    #[test]
    fn automatic_palette_compaction_bounds_long_running_truecolor_stream() {
        let mut grid = TerminalGrid::new(16, 4, GridLimits { scrollback_rows: 8 }).unwrap();
        for index in 0..(PALETTE_COMPACT_THRESHOLD + 200) {
            let r = u8::try_from(index & 0xff).unwrap();
            let g = u8::try_from((index >> 8) & 0xff).unwrap();
            let b = u8::try_from((index * 5) & 0xff).unwrap();
            grid.process(format!("\x1b[38;2;{r};{g};{b}mX\r\n").as_bytes());
        }
        assert!(
            grid.palette().len() < 512,
            "automatic compaction should keep palette bounded, got {}",
            grid.palette().len()
        );
    }

    fn row_text(row: &PhysicalRow) -> String {
        row.cells()
            .iter()
            .filter(|cell| !cell.is_wide_continuation())
            .map(Cell::text)
            .collect::<String>()
            .trim_end()
            .to_string()
    }
}
