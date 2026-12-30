#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Unicode-aware terminal text editing primitives.

mod action;
pub use action::TextEditAction;

#[cfg(feature = "keyboard")]
pub mod keyboard;

pub(crate) mod history;
use history::EditKind;
pub use history::{
    MAX_HISTORY_BYTES, MAX_HISTORY_ENTRIES, TextEditState, TextEditTransactionError, UndoGrouping,
    UndoPolicy,
};

pub mod pointer;
pub use pointer::{
    ClickPolicy, ClickRecord, ClickTracker, PointerSelection, SelectionGranularity, line_range_at,
    word_range_at,
};

use std::ops::Range;

/// The time, for what depends on how quickly keys and clicks follow each other.
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
// simulation-safe: only names the type; the reading is `switchy_time`'s
pub fn now() -> std::time::Instant {
    switchy_time::instant_now()
}

/// The time, for what depends on how quickly keys and clicks follow each other.
#[cfg(target_arch = "wasm32")]
#[must_use]
pub fn now() -> web_time::Instant {
    web_time::Instant::now()
}

/// A terminal visual cursor position measured in rows and columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct VisualCursor {
    /// Zero-based visual row.
    pub row: usize,
    /// Zero-based terminal display column.
    pub col: usize,
}

/// A right-edge exclusion on one visual row of a wrapped projection.
///
/// Rows before and after this region retain their full width. An indivisible
/// grapheme that cannot fit beside the region moves to the next row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WrapExclusion {
    /// Zero-based visual row occupied by the region.
    pub row: usize,
    /// Display columns reserved at the right edge.
    pub columns: usize,
}

/// A soft-wrapped text projection and the projected cursor position.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WrapLayout {
    /// Renderable visual lines.
    pub lines: Vec<String>,
    /// Original buffer byte ranges for each visual line.
    pub line_ranges: Vec<Range<usize>>,
    /// Cursor position in the visual line grid.
    pub cursor: VisualCursor,
    /// Optional row and first excluded column, used for cursor affinity at wraps.
    #[cfg_attr(feature = "serde", serde(default))]
    pub exclusion: Option<(usize, usize)>,
}

impl WrapLayout {
    /// Project a cursor using retained ranges. `text` must be the source of this layout.
    #[must_use]
    pub fn cursor_for_byte_index(&self, text: &str, cursor: usize) -> VisualCursor {
        let cursor = cursor.min(text.len());
        let mut row = self
            .line_ranges
            .partition_point(|range| range.start <= cursor)
            .saturating_sub(1);
        let Some(range) = self.line_ranges.get(row) else {
            return VisualCursor { row: 0, col: 0 };
        };
        // Wrapping only splits at grapheme boundaries, so snapping within this
        // visual line avoids scanning every preceding source line.
        let cursor = range.start
            + snap_to_grapheme_boundary(
                &text[range.clone()],
                cursor.min(range.end).saturating_sub(range.start),
            );
        if row > 0
            && self.line_ranges[row].start == cursor
            && !text[..cursor].ends_with('\n')
            && self
                .exclusion
                .is_none_or(|(excluded_row, _)| excluded_row != row - 1)
            && self.line_ranges[row - 1].start < cursor
        {
            row -= 1;
        }
        let Some(range) = self.line_ranges.get(row) else {
            return VisualCursor { row: 0, col: 0 };
        };
        let end = cursor.clamp(range.start, range.end);
        VisualCursor {
            row,
            col: bmux_cell_geometry::display_width(&text[range.start..end]),
        }
    }

    /// Return the source byte index nearest a visual position without rewrapping.
    #[must_use]
    pub fn byte_index_for_position(&self, row: usize, col: usize) -> usize {
        self.lines
            .get(row)
            .zip(self.line_ranges.get(row))
            .map_or_else(
                || self.line_ranges.last().map_or(0, |range| range.end),
                |(line, range)| {
                    range
                        .start
                        .saturating_add(byte_index_for_visual_col(line, col))
                },
            )
    }
}

/// A single-line viewport projection and the projected cursor column.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LineViewport {
    /// Visible text slice rendered into the viewport.
    pub text: String,
    /// Cursor display column within the visible text.
    pub cursor_col: usize,
}

/// Policy for classifying word boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum WordBoundaryPolicy {
    /// Treat whitespace and punctuation as separators.
    #[default]
    Punctuation,
    /// Treat only whitespace as separators.
    Whitespace,
}

impl WordBoundaryPolicy {
    fn is_separator(self, grapheme: &str) -> bool {
        match self {
            Self::Punctuation => {
                grapheme.chars().all(char::is_whitespace)
                    || grapheme.chars().all(|ch| ch.is_ascii_punctuation())
            }
            Self::Whitespace => grapheme.chars().all(char::is_whitespace),
        }
    }
}

/// A selected byte range in a [`TextEditBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TextSelection {
    /// Inclusive selection start byte index.
    pub start: usize,
    /// Exclusive selection end byte index.
    pub end: usize,
}

/// Whether cursor movement should clear or extend the active selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionMode {
    /// Move the cursor and clear any active selection.
    Move,
    /// Move the cursor and extend the selection from its anchor.
    Extend,
}

/// A start/end boundary target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextBoundary {
    /// Start boundary.
    Start,
    /// End boundary.
    End,
}

/// Policy for interpreting start/end editor bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextBoundaryPolicy {
    /// Start/end means the whole buffer.
    Buffer,
    /// Start/end means the current hard line.
    Line,
}

impl TextBoundaryPolicy {
    /// Return the motion represented by this policy and boundary.
    #[must_use]
    pub const fn motion(self, boundary: TextBoundary) -> TextMotion {
        match (self, boundary) {
            (Self::Buffer, TextBoundary::Start) => TextMotion::Start,
            (Self::Buffer, TextBoundary::End) => TextMotion::End,
            (Self::Line, TextBoundary::Start) => TextMotion::LineStart,
            (Self::Line, TextBoundary::End) => TextMotion::LineEnd,
        }
    }

    /// Return the deletion represented by this policy and boundary.
    #[must_use]
    pub const fn delete(self, boundary: TextBoundary) -> TextDelete {
        match (self, boundary) {
            (Self::Buffer, TextBoundary::Start) => TextDelete::ToStart,
            (Self::Buffer, TextBoundary::End) => TextDelete::ToEnd,
            (Self::Line, TextBoundary::Start) => TextDelete::ToLineStart,
            (Self::Line, TextBoundary::End) => TextDelete::ToLineEnd,
        }
    }
}

/// Cursor movement commands for [`TextEditBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextMotion {
    /// Move one grapheme left.
    Left,
    /// Move one grapheme right.
    Right,
    /// Move to the previous word boundary.
    WordLeft,
    /// Move to the next word boundary.
    WordRight,
    /// Move to the start of the buffer.
    Start,
    /// Move to the end of the buffer.
    End,
    /// Move to the start of the current hard line.
    LineStart,
    /// Move to an absolute byte index, snapping to a valid grapheme boundary.
    Absolute(usize),
    /// Move one visual line up using soft wrapping.
    VisualUp,
    /// Move one visual line down using soft wrapping.
    VisualDown,
    /// Move to the end of the current hard line.
    LineEnd,
}

/// Text deletion commands for [`TextEditBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextDelete {
    /// Delete one grapheme before the cursor.
    Backward,
    /// Delete one grapheme at the cursor.
    Forward,
    /// Delete from the cursor to the previous word boundary.
    WordBackward,
    /// Delete from the cursor to the next word boundary.
    WordForward,
    /// Delete from the cursor to the start of the current hard line.
    ToLineStart,
    /// Delete from the cursor to the end of the current hard line.
    ToLineEnd,
    /// Delete from the cursor to the start of the buffer.
    ToStart,
    /// Delete from the cursor to the end of the buffer.
    ToEnd,
}

/// Editor commands that can be produced by key binding layers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextEditCommand {
    /// Insert one character at the cursor.
    Insert(char),
    /// Insert a string at the cursor.
    InsertString(String),
    /// Insert pasted text at the cursor.
    Paste(String),
    /// Move the cursor.
    Move(TextMotion),
    /// Delete text relative to the cursor.
    Delete(TextDelete),
    /// Clear the whole buffer.
    Clear,
}

/// Editable UTF-8 text plus cursor state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TextEditBuffer {
    text: String,
    cursor: usize,
    selection_anchor: Option<usize>,
    desired_visual_col: Option<usize>,
    word_boundary_policy: WordBoundaryPolicy,
    #[cfg_attr(feature = "serde", serde(skip))]
    history: history::EditHistory,
}

impl TextEditBuffer {
    /// Create an empty text buffer.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            selection_anchor: None,
            desired_visual_col: None,
            word_boundary_policy: WordBoundaryPolicy::Punctuation,
            history: history::EditHistory::new(),
        }
    }

    /// Create a text buffer with the cursor at the end of `text`.
    #[must_use]
    pub fn from_text(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.len();
        Self {
            text,
            cursor,
            selection_anchor: None,
            desired_visual_col: None,
            word_boundary_policy: WordBoundaryPolicy::Punctuation,
            history: history::EditHistory::new(),
        }
    }

    /// Return the full buffer text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Return true when the buffer is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Return the cursor byte index.
    #[must_use]
    pub const fn cursor_byte_index(&self) -> usize {
        self.cursor
    }

    /// Return the cursor grapheme index.
    #[must_use]
    pub fn cursor_grapheme_index(&self) -> usize {
        bmux_unicode_segmentation::graphemes(&self.text[..self.cursor]).count()
    }

    /// Return the current word-boundary policy.
    #[must_use]
    pub const fn word_boundary_policy(&self) -> WordBoundaryPolicy {
        self.word_boundary_policy
    }

    /// Set the word-boundary policy used by word movement and deletion.
    pub const fn set_word_boundary_policy(&mut self, policy: WordBoundaryPolicy) {
        self.word_boundary_policy = policy;
    }

    /// Clear all text and reset the cursor.
    pub fn clear(&mut self) {
        self.record_edit(EditKind::Other, Self::clear_unrecorded);
    }

    fn clear_unrecorded(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.selection_anchor = None;
        self.desired_visual_col = None;
    }

    /// Insert one character at the cursor.
    pub fn insert_char(&mut self, ch: char) {
        self.record_edit(EditKind::Insert, |editor| editor.insert_char_unrecorded(ch));
    }

    fn insert_char_unrecorded(&mut self, ch: char) {
        let _ = self.delete_selection_unrecorded();
        self.text.insert(self.cursor, ch);
        self.cursor = self.cursor.saturating_add(ch.len_utf8());
        self.desired_visual_col = None;
    }

    /// Insert a string at the cursor.
    pub fn insert_str(&mut self, value: &str) {
        self.record_edit(EditKind::Insert, |editor| {
            editor.insert_str_unrecorded(value);
        });
    }

    fn insert_str_unrecorded(&mut self, value: &str) {
        let _ = self.delete_selection_unrecorded();
        self.text.insert_str(self.cursor, value);
        self.cursor = self.cursor.saturating_add(value.len());
        self.desired_visual_col = None;
    }

    /// Insert a newline at the cursor.
    pub fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    /// Insert pasted text at the cursor, replacing any active selection.
    ///
    /// Carriage-return line endings are canonicalized to line-feed hard line
    /// breaks because this editor stores hard line breaks as `\n` internally.
    pub fn paste(&mut self, value: &str) {
        self.record_edit(EditKind::Other, |editor| editor.paste_unrecorded(value));
    }

    fn paste_unrecorded(&mut self, value: &str) {
        let _ = self.delete_selection_unrecorded();
        let mut normalized = String::with_capacity(value.len());
        let mut chars = value.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                normalized.push('\n');
            } else {
                normalized.push(ch);
            }
        }
        self.text.insert_str(self.cursor, &normalized);
        self.cursor = self.cursor.saturating_add(normalized.len());
        self.desired_visual_col = None;
    }

    /// Delete the grapheme before the cursor.
    pub fn delete_backward(&mut self) {
        self.record_edit(EditKind::DeleteBackward, Self::delete_backward_unrecorded);
    }

    fn delete_backward_unrecorded(&mut self) {
        if self.delete_selection_unrecorded() {
            return;
        }
        if let Some(start) = previous_grapheme_boundary(&self.text, self.cursor) {
            self.text.drain(start..self.cursor);
            self.cursor = start;
        }
    }

    /// Delete the grapheme at the cursor.
    pub fn delete_forward(&mut self) {
        self.record_edit(EditKind::DeleteForward, Self::delete_forward_unrecorded);
    }

    fn delete_forward_unrecorded(&mut self) {
        if self.delete_selection_unrecorded() {
            return;
        }
        if let Some(end) = next_grapheme_boundary(&self.text, self.cursor) {
            self.text.drain(self.cursor..end);
        }
    }

    /// Return the active selected byte range, if any.
    #[must_use]
    pub fn selection(&self) -> Option<TextSelection> {
        let anchor = self.selection_anchor?;
        if anchor == self.cursor {
            return None;
        }
        Some(TextSelection {
            start: anchor.min(self.cursor),
            end: anchor.max(self.cursor),
        })
    }

    /// Return the active selected text, if any.
    #[must_use]
    pub fn selected_text(&self) -> Option<String> {
        self.selection()
            .map(|selection| self.text[selection.start..selection.end].to_string())
    }

    /// Select the whole buffer.
    pub const fn select_all(&mut self) {
        self.selection_anchor = Some(0);
        self.cursor = self.text.len();
    }

    /// Clear the active selection without moving the cursor.
    pub const fn clear_selection(&mut self) {
        self.selection_anchor = None;
    }

    /// Delete the active selection.
    pub fn delete_selection(&mut self) -> bool {
        self.record_edit(EditKind::Other, Self::delete_selection_unrecorded)
    }

    fn delete_selection_unrecorded(&mut self) -> bool {
        let Some(selection) = self.selection() else {
            self.selection_anchor = None;
            return false;
        };
        self.text.drain(selection.start..selection.end);
        self.cursor = selection.start;
        self.selection_anchor = None;
        self.desired_visual_col = None;
        true
    }

    /// Cut and return the active selection.
    pub fn cut_selection(&mut self) -> Option<String> {
        let selected = self.selected_text()?;
        let deleted = self.delete_selection();
        debug_assert!(deleted);
        Some(selected)
    }

    /// Delete text according to `delete`.
    pub fn delete(&mut self, delete: TextDelete) {
        self.record_edit(EditKind::Other, |editor| editor.delete_unrecorded(delete));
    }

    fn delete_unrecorded(&mut self, delete: TextDelete) {
        if self.delete_selection_unrecorded() {
            return;
        }
        match delete {
            TextDelete::Backward => self.delete_backward_unrecorded(),
            TextDelete::Forward => self.delete_forward_unrecorded(),
            TextDelete::WordBackward => {
                self.delete_range(
                    previous_word_boundary(&self.text, self.cursor, self.word_boundary_policy),
                    self.cursor,
                );
            }
            TextDelete::WordForward => {
                self.delete_range(
                    self.cursor,
                    next_word_boundary(&self.text, self.cursor, self.word_boundary_policy),
                );
            }
            TextDelete::ToLineStart => {
                let start = self.text[..self.cursor]
                    .rfind('\n')
                    .map_or(0, |index| index.saturating_add(1));
                self.delete_range(start, self.cursor);
            }
            TextDelete::ToLineEnd => {
                let end = self.text[self.cursor..]
                    .find('\n')
                    .map_or(self.text.len(), |index| self.cursor.saturating_add(index));
                self.delete_range(self.cursor, end);
            }
            TextDelete::ToStart => self.delete_range(0, self.cursor),
            TextDelete::ToEnd => self.delete_range(self.cursor, self.text.len()),
        }
    }

    /// Apply a text edit command.
    pub fn apply_command(&mut self, command: TextEditCommand) {
        match command {
            TextEditCommand::Insert(ch) => self.insert_char(ch),
            TextEditCommand::InsertString(value) => self.insert_str(&value),
            TextEditCommand::Paste(value) => self.paste(&value),
            TextEditCommand::Move(motion) => self.move_cursor(motion),
            TextEditCommand::Delete(delete) => self.delete(delete),
            TextEditCommand::Clear => self.clear(),
        }
    }

    fn delete_range(&mut self, start: usize, end: usize) {
        if start >= end {
            return;
        }
        self.text.drain(start..end);
        self.cursor = start;
        self.selection_anchor = None;
        self.desired_visual_col = None;
    }

    /// Move the cursor according to `motion`, clearing any active selection.
    pub fn move_cursor(&mut self, motion: TextMotion) {
        self.move_cursor_with_selection(motion, SelectionMode::Move);
    }

    /// Move to a start/end boundary using `policy`.
    pub fn move_to_boundary(&mut self, policy: TextBoundaryPolicy, boundary: TextBoundary) {
        self.move_cursor(policy.motion(boundary));
    }

    /// Delete to a start/end boundary using `policy`.
    pub fn delete_to_boundary(&mut self, policy: TextBoundaryPolicy, boundary: TextBoundary) {
        self.delete(policy.delete(boundary));
    }

    /// Move the cursor according to `motion` and the selection mode.
    pub fn move_cursor_with_selection(&mut self, motion: TextMotion, mode: SelectionMode) {
        let old_cursor = self.cursor;
        let vertical = matches!(motion, TextMotion::VisualUp | TextMotion::VisualDown);
        if !vertical {
            self.desired_visual_col = None;
        }
        let new_cursor = self.motion_position(motion);
        if vertical && self.desired_visual_col.is_none() {
            self.desired_visual_col = Some(self.cursor_visual_col());
        }
        match mode {
            SelectionMode::Move => self.selection_anchor = None,
            SelectionMode::Extend => {
                if self.selection_anchor.is_none() {
                    self.selection_anchor = Some(old_cursor);
                }
            }
        }
        self.cursor = new_cursor;
        if self.selection_anchor == Some(self.cursor) {
            self.selection_anchor = None;
        }
    }

    /// Release the preferred vertical column after the display geometry changes.
    /// The next vertical movement starts from the newly projected cursor column.
    pub const fn reset_preferred_visual_column(&mut self) {
        self.desired_visual_col = None;
    }

    /// Move by displayed rows using the caller's current measured projection.
    ///
    /// `layout` must describe this buffer at the current viewport width. Retain the
    /// preferred column across short rows, just like ordinary vertical movement.
    pub fn move_cursor_in_layout(
        &mut self,
        layout: &WrapLayout,
        delta: isize,
        mode: SelectionMode,
    ) {
        let column = self.desired_visual_col.unwrap_or(layout.cursor.col);
        let row = layout
            .cursor
            .row
            .saturating_add_signed(delta)
            .min(layout.lines.len().saturating_sub(1));
        let target = layout.byte_index_for_position(row, column);
        self.move_cursor_with_selection(TextMotion::Absolute(target), mode);
        self.desired_visual_col = Some(column);
    }

    fn motion_position(&self, motion: TextMotion) -> usize {
        match motion {
            TextMotion::Left => previous_grapheme_boundary(&self.text, self.cursor).unwrap_or(0),
            TextMotion::Right => {
                next_grapheme_boundary(&self.text, self.cursor).unwrap_or(self.text.len())
            }
            TextMotion::WordLeft => {
                previous_word_boundary(&self.text, self.cursor, self.word_boundary_policy)
            }
            TextMotion::WordRight => {
                next_word_boundary(&self.text, self.cursor, self.word_boundary_policy)
            }
            TextMotion::Start => 0,
            TextMotion::End => self.text.len(),
            TextMotion::LineStart => self.text[..self.cursor]
                .rfind('\n')
                .map_or(0, |index| index.saturating_add(1)),
            TextMotion::Absolute(index) => snap_to_grapheme_boundary(&self.text, index),
            TextMotion::VisualUp => self.visual_vertical_position(-1),
            TextMotion::VisualDown => self.visual_vertical_position(1),
            TextMotion::LineEnd => self.text[self.cursor..]
                .find('\n')
                .map_or(self.text.len(), |index| self.cursor.saturating_add(index)),
        }
    }

    fn cursor_visual_col(&self) -> usize {
        self.wrapped_layout(usize::MAX / 4).cursor.col
    }

    fn visual_vertical_position(&self, delta: isize) -> usize {
        let layout = self.wrapped_layout(usize::MAX / 4);
        let current_row = layout.cursor.row;
        let target_row = if delta.is_negative() {
            current_row.saturating_sub(delta.unsigned_abs())
        } else {
            current_row.saturating_add(delta.unsigned_abs())
        };
        let Some(target_line) = layout.lines.get(target_row) else {
            return self.cursor;
        };
        let target_col = self.desired_visual_col.unwrap_or(layout.cursor.col);
        let line_start = self.hard_line_start_for_visual_row(target_row);
        line_start.saturating_add(byte_index_for_visual_col(target_line, target_col))
    }

    fn hard_line_start_for_visual_row(&self, target_row: usize) -> usize {
        self.wrapped_row_start_byte_index(usize::MAX / 4, target_row)
    }

    fn wrapped_row_start_byte_index(&self, width: usize, target_row: usize) -> usize {
        self.wrapped_projection(width)
            .line_starts
            .get(target_row)
            .copied()
            .unwrap_or(self.text.len())
    }

    /// Return a terminal-width single-line viewport ending near the cursor.
    #[must_use]
    pub fn line_viewport(&self, width: usize) -> LineViewport {
        if width == 0 {
            return LineViewport {
                text: String::new(),
                cursor_col: 0,
            };
        }

        let graphemes = grapheme_spans(&self.text);
        let cursor_index = graphemes
            .iter()
            .position(|span| span.start == self.cursor)
            .unwrap_or(graphemes.len());
        let mut start = cursor_index;
        let mut col = 0usize;
        while start > 0 {
            let width_next = graphemes[start - 1].width;
            if col.saturating_add(width_next) > width.saturating_sub(1) {
                break;
            }
            col = col.saturating_add(width_next);
            start -= 1;
        }

        let mut text = String::new();
        let mut used = 0usize;
        let mut cursor_col = 0usize;
        for (index, span) in graphemes.iter().enumerate().skip(start) {
            if index == cursor_index {
                cursor_col = used;
            }
            if used.saturating_add(span.width) > width {
                break;
            }
            text.push_str(&self.text[span.start..span.end]);
            used = used.saturating_add(span.width);
        }
        if cursor_index >= graphemes.len() {
            cursor_col = used.min(width);
        }

        LineViewport { text, cursor_col }
    }

    /// Return the byte index nearest to a single-line viewport column.
    #[must_use]
    pub fn byte_index_for_line_viewport_col(&self, width: usize, col: usize) -> usize {
        let viewport = self.line_viewport(width);
        let visible_start = self
            .text
            .find(&viewport.text)
            .unwrap_or_else(|| self.cursor.min(self.text.len()));
        visible_start.saturating_add(byte_index_for_visual_col(&viewport.text, col))
    }

    /// Move the cursor to a single-line viewport column.
    pub fn move_cursor_to_line_viewport_col(&mut self, width: usize, col: usize) {
        self.move_cursor(TextMotion::Absolute(
            self.byte_index_for_line_viewport_col(width, col),
        ));
    }

    /// Extend selection to a single-line viewport column.
    pub fn select_to_line_viewport_col(&mut self, width: usize, col: usize) {
        self.move_cursor_with_selection(
            TextMotion::Absolute(self.byte_index_for_line_viewport_col(width, col)),
            SelectionMode::Extend,
        );
    }

    /// Return the byte index nearest to a soft-wrapped row and column.
    #[must_use]
    pub fn byte_index_for_wrapped_position(&self, width: usize, row: usize, col: usize) -> usize {
        self.wrapped_layout(width).byte_index_for_position(row, col)
    }

    /// Move the cursor to a soft-wrapped row and column.
    pub fn move_cursor_to_wrapped_position(&mut self, width: usize, row: usize, col: usize) {
        self.move_cursor(TextMotion::Absolute(
            self.byte_index_for_wrapped_position(width, row, col),
        ));
    }

    /// Extend selection to a soft-wrapped row and column.
    pub fn select_to_wrapped_position(&mut self, width: usize, row: usize, col: usize) {
        self.move_cursor_with_selection(
            TextMotion::Absolute(self.byte_index_for_wrapped_position(width, row, col)),
            SelectionMode::Extend,
        );
    }

    /// Return a soft-wrapped projection for `width` terminal columns.
    #[must_use]
    pub fn wrapped_layout(&self, width: usize) -> WrapLayout {
        self.wrapped_layout_with_exclusion(width, None)
    }

    /// Return source-mapped wrapping with an optional right-edge exclusion.
    ///
    /// The exclusion is applied only on its designated visual row; it does not
    /// narrow subsequent rows. Width zero degrades to one display column.
    #[must_use]
    pub fn wrapped_layout_with_exclusion(
        &self,
        width: usize,
        exclusion: Option<WrapExclusion>,
    ) -> WrapLayout {
        let projection = self.wrapped_projection_with_exclusion(width, exclusion);
        let line_ranges = projection
            .lines
            .iter()
            .zip(projection.line_starts.iter().copied())
            .map(|(line, start)| start..start.saturating_add(line.len()))
            .collect();
        let mut layout = WrapLayout {
            lines: projection.lines,
            line_ranges,
            cursor: projection.cursor,
            exclusion: exclusion
                .map(|region| (region.row, width.max(1).saturating_sub(region.columns))),
        };
        layout.cursor = layout.cursor_for_byte_index(&self.text, self.cursor);
        layout
    }

    fn wrapped_projection(&self, width: usize) -> WrappedProjection {
        self.wrapped_projection_with_exclusion(width, None)
    }

    fn wrapped_projection_with_exclusion(
        &self,
        width: usize,
        exclusion: Option<WrapExclusion>,
    ) -> WrappedProjection {
        let width = width.max(1);
        let mut lines = vec![String::new()];
        let mut line_starts = vec![0usize];
        let mut row = 0usize;
        let mut col = 0usize;
        let mut break_after_whitespace: Option<(usize, usize)> = None;
        let spans = grapheme_spans(&self.text);
        let mut index = 0;
        while let Some(span) = spans.get(index) {
            let grapheme = &self.text[span.start..span.end];
            if grapheme == "\n" {
                lines.push(String::new());
                line_starts.push(span.end);
                row += 1;
                col = 0;
                break_after_whitespace = None;
                index += 1;
                continue;
            }
            let excluded = exclusion.filter(|region| region.row == row);
            let available = excluded.map_or(width, |region| width.saturating_sub(region.columns));
            if col.saturating_add(span.width) > available && (col > 0 || excluded.is_some()) {
                let next_start = if col > 0 && is_wrapping_whitespace(grapheme) {
                    index += 1;
                    span.end
                } else if let Some((next_index, split)) = break_after_whitespace
                    && split > line_starts[row]
                    && split < span.start
                {
                    lines[row].truncate(split.saturating_sub(line_starts[row]));
                    index = next_index;
                    split
                } else {
                    span.start
                };
                lines.push(String::new());
                line_starts.push(next_start);
                row += 1;
                col = 0;
                break_after_whitespace = None;
                continue;
            }
            lines[row].push_str(grapheme);
            col = col.saturating_add(span.width);
            index += 1;
            if is_wrapping_whitespace(grapheme) {
                break_after_whitespace = Some((index, span.end));
            }
        }

        if let Some(region) = exclusion
            && row == region.row
            && col >= width.saturating_sub(region.columns)
        {
            lines.push(String::new());
            line_starts.push(self.text.len());
        }
        let cursor = visual_cursor_for_wrapped_lines(&self.text, self.cursor, &lines, &line_starts);
        WrappedProjection {
            lines,
            line_starts,
            cursor,
        }
    }
}

#[derive(Debug, Clone)]
struct WrappedProjection {
    lines: Vec<String>,
    line_starts: Vec<usize>,
    cursor: VisualCursor,
}

fn visual_cursor_for_wrapped_lines(
    text: &str,
    cursor: usize,
    lines: &[String],
    line_starts: &[usize],
) -> VisualCursor {
    let row = line_starts
        .iter()
        .enumerate()
        .rev()
        .find_map(|(row, start)| {
            let cursor_starts_soft_wrapped_row = row > 0
                && *start == cursor
                && !text[..cursor].ends_with('\n')
                && line_starts
                    .get(row.saturating_sub(1))
                    .is_some_and(|previous_start| *previous_start < cursor);
            (*start <= cursor && !cursor_starts_soft_wrapped_row).then_some(row)
        })
        .unwrap_or(0)
        .min(lines.len().saturating_sub(1));
    let line_start = line_starts.get(row).copied().unwrap_or(0);
    let line_end = line_start.saturating_add(lines[row].len()).min(text.len());
    let cursor = cursor.clamp(line_start, line_end);
    VisualCursor {
        row,
        col: bmux_cell_geometry::display_width(&text[line_start..cursor]),
    }
}

fn is_wrapping_whitespace(grapheme: &str) -> bool {
    grapheme != "\n" && grapheme.chars().all(char::is_whitespace)
}

#[derive(Debug, Clone, Copy)]
struct GraphemeSpan {
    start: usize,
    end: usize,
    width: usize,
}

fn grapheme_spans(text: &str) -> Vec<GraphemeSpan> {
    bmux_unicode_segmentation::grapheme_indices(text)
        .map(|(start, grapheme)| GraphemeSpan {
            start,
            end: start.saturating_add(grapheme.len()),
            width: bmux_cell_geometry::grapheme_width(grapheme),
        })
        .collect()
}

fn snap_to_grapheme_boundary(text: &str, index: usize) -> usize {
    let index = index.min(text.len());
    if text.is_char_boundary(index)
        && (index == text.len()
            || bmux_unicode_segmentation::graphemes(&text[index..])
                .next()
                .is_some())
    {
        return index;
    }
    bmux_unicode_segmentation::grapheme_indices(text)
        .map(|(start, _)| start)
        .take_while(|start| *start <= index)
        .last()
        .unwrap_or(0)
}

fn previous_grapheme_boundary(text: &str, cursor: usize) -> Option<usize> {
    bmux_unicode_segmentation::grapheme_indices(&text[..cursor])
        .next_back()
        .map(|(index, _)| index)
}

fn next_grapheme_boundary(text: &str, cursor: usize) -> Option<usize> {
    if cursor >= text.len() {
        return None;
    }
    bmux_unicode_segmentation::grapheme_indices(&text[cursor..])
        .nth(1)
        .map_or(Some(text.len()), |(index, _)| {
            Some(cursor.saturating_add(index))
        })
}

fn previous_word_boundary(text: &str, cursor: usize, policy: WordBoundaryPolicy) -> usize {
    let spans = grapheme_spans(text);
    let mut index = spans
        .iter()
        .position(|span| span.start == cursor)
        .unwrap_or(spans.len());
    while index > 0 && policy.is_separator(&text[spans[index - 1].start..spans[index - 1].end]) {
        index -= 1;
    }
    while index > 0 && !policy.is_separator(&text[spans[index - 1].start..spans[index - 1].end]) {
        index -= 1;
    }
    spans.get(index).map_or(0, |span| span.start)
}

fn next_word_boundary(text: &str, cursor: usize, policy: WordBoundaryPolicy) -> usize {
    let spans = grapheme_spans(text);
    let mut index = spans
        .iter()
        .position(|span| span.start == cursor)
        .unwrap_or(spans.len());
    while index < spans.len() && policy.is_separator(&text[spans[index].start..spans[index].end]) {
        index += 1;
    }
    while index < spans.len() && !policy.is_separator(&text[spans[index].start..spans[index].end]) {
        index += 1;
    }
    spans.get(index).map_or(text.len(), |span| span.start)
}

fn byte_index_for_visual_col(line: &str, target_col: usize) -> usize {
    let mut col = 0usize;
    for (start, grapheme) in bmux_unicode_segmentation::grapheme_indices(line) {
        let width = bmux_cell_geometry::grapheme_width(grapheme);
        if col.saturating_add(width) > target_col {
            return start;
        }
        col = col.saturating_add(width);
    }
    line.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visual_hits_follow_painted_cells_not_scalar_or_byte_counts() {
        let text = "e\u{301}\u{200b}界👩‍💻لا";
        let starts: Vec<_> = bmux_unicode_segmentation::grapheme_indices(text)
            .map(|(i, _)| i)
            .collect();
        for (column, cluster) in [0, 2, 2, 3, 3, 4, 5].into_iter().enumerate() {
            assert_eq!(byte_index_for_visual_col(text, column), starts[cluster]);
        }
        assert_eq!(byte_index_for_visual_col(text, 7), text.len());
    }

    #[test]
    fn inserts_and_deletes_at_cursor() {
        let mut buffer = TextEditBuffer::from_text("ac");
        buffer.move_cursor(TextMotion::Left);
        buffer.insert_char('b');
        assert_eq!(buffer.text(), "abc");
        buffer.delete_backward();
        assert_eq!(buffer.text(), "ac");
        buffer.delete_forward();
        assert_eq!(buffer.text(), "a");
    }

    #[test]
    fn moves_over_combining_grapheme() {
        let mut buffer = TextEditBuffer::from_text("e\u{301}x");
        buffer.move_cursor(TextMotion::Start);
        buffer.move_cursor(TextMotion::Right);
        assert_eq!(buffer.cursor_byte_index(), "e\u{301}".len());
        buffer.delete_backward();
        assert_eq!(buffer.text(), "x");
    }

    #[test]
    fn line_viewport_uses_display_width() {
        let buffer = TextEditBuffer::from_text("a界b");
        let viewport = buffer.line_viewport(3);
        assert_eq!(viewport.text, "b");
        assert_eq!(viewport.cursor_col, 1);
    }

    #[test]
    fn word_movement_skips_whitespace() {
        let mut buffer = TextEditBuffer::from_text("hello, world");
        buffer.move_cursor(TextMotion::WordLeft);
        assert_eq!(buffer.cursor_byte_index(), 7);
        buffer.move_cursor(TextMotion::WordRight);
        assert_eq!(buffer.cursor_byte_index(), buffer.text().len());
    }

    #[test]
    fn exclusion_keeps_cursor_out_of_reserved_cells_at_exact_boundary() {
        let buffer = TextEditBuffer::from_text("abcdefg");
        let layout =
            buffer.wrapped_layout_with_exclusion(12, Some(WrapExclusion { row: 0, columns: 5 }));
        assert_eq!(layout.cursor, VisualCursor { row: 1, col: 0 });
        assert_eq!(
            layout.cursor_for_byte_index(buffer.text(), 7),
            layout.cursor
        );
    }

    #[test]
    fn right_exclusion_reflows_only_its_row_and_preserves_source() {
        let buffer = TextEditBuffer::from_text("abcdefghijklmno");
        let layout =
            buffer.wrapped_layout_with_exclusion(6, Some(WrapExclusion { row: 1, columns: 3 }));
        assert_eq!(layout.lines, ["abcdef", "ghi", "jklmno"]);
        assert_eq!(layout.line_ranges, [0..6, 6..9, 9..15]);
        for cursor in 0..=15 {
            let mut moved = buffer.clone();
            moved.cursor = cursor;
            assert_eq!(
                moved
                    .wrapped_layout_with_exclusion(6, Some(WrapExclusion { row: 1, columns: 3 }))
                    .cursor,
                layout.cursor_for_byte_index(buffer.text(), cursor)
            );
        }
    }

    #[test]
    fn excluded_rows_never_split_or_overlap_wide_graphemes() {
        for text in ["世界👩‍💻e\u{301}", "hello world again", "a\nb\n", ""] {
            let buffer = TextEditBuffer::from_text(text);
            for width in 1..12 {
                for columns in 0..=width {
                    let layout = buffer.wrapped_layout_with_exclusion(
                        width,
                        Some(WrapExclusion { row: 0, columns }),
                    );
                    if let Some(line) = layout.lines.first() {
                        assert!(
                            bmux_cell_geometry::display_width(line.as_str()) <= width - columns
                        );
                    }
                    for range in layout.line_ranges {
                        assert!(text.get(range).is_some());
                    }
                }
            }
        }
    }

    #[test]
    fn wraps_and_projects_cursor() {
        let mut buffer = TextEditBuffer::from_text("ab界c");
        buffer.move_cursor(TextMotion::Left);
        let layout = buffer.wrapped_layout(4);
        assert_eq!(layout.lines, vec!["ab界".to_string(), "c".to_string()]);
        assert_eq!(layout.cursor, VisualCursor { row: 0, col: 4 });
    }

    #[test]
    fn wrapped_layout_prefers_word_boundaries() {
        let buffer = TextEditBuffer::from_text("hello brave world");
        let layout = buffer.wrapped_layout(10);

        assert_eq!(
            layout.lines,
            vec![
                "hello ".to_string(),
                "brave ".to_string(),
                "world".to_string()
            ]
        );
        assert_eq!(layout.cursor, VisualCursor { row: 2, col: 5 });
    }

    #[test]
    fn wrapped_position_hit_testing_uses_word_wrapped_row_starts() {
        let mut buffer = TextEditBuffer::from_text("hello brave world");
        buffer.move_cursor_to_wrapped_position(10, 1, 1);

        assert_eq!(buffer.cursor_byte_index(), "hello b".len());
    }

    #[test]
    fn deletes_words_and_line_ranges() {
        let mut buffer = TextEditBuffer::from_text("hello brave world");
        buffer.delete(TextDelete::WordBackward);
        assert_eq!(buffer.text(), "hello brave ");
        buffer.move_cursor(TextMotion::Start);
        buffer.delete(TextDelete::WordForward);
        assert_eq!(buffer.text(), " brave ");

        let mut buffer = TextEditBuffer::from_text("one two\nthree four");
        buffer.move_cursor(TextMotion::WordLeft);
        buffer.delete(TextDelete::ToLineStart);
        assert_eq!(buffer.text(), "one two\nfour");
        buffer.delete(TextDelete::ToEnd);
        assert_eq!(buffer.text(), "one two\n");
    }

    #[test]
    fn applies_commands() {
        let mut buffer = TextEditBuffer::new();
        buffer.apply_command(TextEditCommand::InsertString("hello world".to_string()));
        buffer.apply_command(TextEditCommand::Delete(TextDelete::WordBackward));
        assert_eq!(buffer.text(), "hello ");
        buffer.apply_command(TextEditCommand::Clear);
        assert!(buffer.is_empty());
    }

    #[test]
    fn word_boundary_policy_can_treat_punctuation_as_word_content() {
        let mut buffer = TextEditBuffer::from_text("hello-world again");

        buffer.move_cursor(TextMotion::WordLeft);
        assert_eq!(buffer.cursor_byte_index(), "hello-world ".len());

        buffer.move_cursor(TextMotion::End);
        buffer.set_word_boundary_policy(WordBoundaryPolicy::Whitespace);
        buffer.move_cursor(TextMotion::WordLeft);
        assert_eq!(buffer.cursor_byte_index(), "hello-world ".len());
    }

    #[test]
    fn word_boundary_policy_affects_word_deletion() {
        let mut buffer = TextEditBuffer::from_text("hello-world again");
        buffer.set_word_boundary_policy(WordBoundaryPolicy::Whitespace);
        buffer.delete(TextDelete::WordBackward);
        assert_eq!(buffer.text(), "hello-world ");
    }

    #[test]
    fn boundary_policy_maps_start_end_to_line_or_buffer() {
        assert_eq!(
            TextBoundaryPolicy::Buffer.motion(TextBoundary::Start),
            TextMotion::Start
        );
        assert_eq!(
            TextBoundaryPolicy::Line.motion(TextBoundary::End),
            TextMotion::LineEnd
        );
        assert_eq!(
            TextBoundaryPolicy::Line.delete(TextBoundary::Start),
            TextDelete::ToLineStart
        );
    }

    #[test]
    fn boundary_policy_helpers_move_and_delete() {
        let mut buffer = TextEditBuffer::from_text("one two\nthree four");
        buffer.move_cursor(TextMotion::WordLeft);
        buffer.move_to_boundary(TextBoundaryPolicy::Line, TextBoundary::Start);
        assert_eq!(buffer.cursor_byte_index(), "one two\n".len());

        buffer.move_cursor(TextMotion::End);
        buffer.delete_to_boundary(TextBoundaryPolicy::Line, TextBoundary::Start);
        assert_eq!(buffer.text(), "one two\n");

        buffer = TextEditBuffer::from_text("one two\nthree four");
        buffer.move_cursor(TextMotion::LineStart);
        buffer.delete_to_boundary(TextBoundaryPolicy::Buffer, TextBoundary::Start);
        assert_eq!(buffer.text(), "three four");
    }

    #[test]
    fn visual_up_down_moves_between_hard_lines() {
        let mut buffer = TextEditBuffer::from_text("one\nthree\nfive");

        buffer.move_cursor(TextMotion::VisualUp);
        assert_eq!(buffer.cursor_byte_index(), "one\nthre".len());
        buffer.move_cursor(TextMotion::VisualUp);
        assert_eq!(buffer.cursor_byte_index(), "one".len());
        buffer.move_cursor(TextMotion::VisualDown);
        assert_eq!(buffer.cursor_byte_index(), "one\nthre".len());
    }

    #[test]
    fn visual_up_down_preserves_desired_column_across_short_lines() {
        let mut buffer = TextEditBuffer::from_text("abcde\nx\n12345");

        buffer.move_cursor(TextMotion::VisualUp);
        assert_eq!(buffer.cursor_byte_index(), "abcde\nx".len());
        buffer.move_cursor(TextMotion::VisualUp);
        assert_eq!(buffer.cursor_byte_index(), "abcde".len());
        buffer.move_cursor(TextMotion::VisualDown);
        buffer.move_cursor(TextMotion::VisualDown);
        assert_eq!(buffer.cursor_byte_index(), buffer.text().len());
    }

    #[test]
    fn combining_marks_have_zero_width_inside_graphemes() {
        let combined = "e\u{301}";
        let mut buffer = TextEditBuffer::from_text(format!("a{combined}b"));
        buffer.move_cursor(TextMotion::Start);
        buffer.move_cursor(TextMotion::Right);
        buffer.move_cursor(TextMotion::Right);

        assert_eq!(buffer.cursor_byte_index(), "a".len() + combined.len());
        assert_eq!(buffer.cursor_grapheme_index(), 2);
        let layout = buffer.wrapped_layout(10);
        assert_eq!(layout.lines, vec![format!("a{combined}b")]);
        assert_eq!(layout.cursor, VisualCursor { row: 0, col: 2 });
    }

    #[test]
    fn zero_width_marks_do_not_advance_layout_columns() {
        let text = "a\u{200d}b";
        let mut buffer = TextEditBuffer::from_text(text);
        buffer.move_cursor(TextMotion::Start);
        buffer.move_cursor(TextMotion::Right);
        buffer.move_cursor(TextMotion::Right);

        assert_eq!(buffer.cursor_byte_index(), "a\u{200d}b".len());
        assert_eq!(
            buffer.wrapped_layout(10).cursor,
            VisualCursor { row: 0, col: 2 }
        );
    }

    #[test]
    fn cjk_wide_chars_wrap_at_column_boundaries() {
        let buffer = TextEditBuffer::from_text("a界b");
        let layout = buffer.wrapped_layout(3);

        assert_eq!(layout.lines, vec!["a界".to_string(), "b".to_string()]);
        assert_eq!(layout.cursor, VisualCursor { row: 1, col: 1 });
    }

    #[test]
    fn emoji_zwj_sequence_moves_and_wraps_as_one_grapheme() {
        let family = "👨‍👩‍👧‍👦";
        let mut buffer = TextEditBuffer::from_text(format!("a{family}b"));
        buffer.move_cursor(TextMotion::Start);
        buffer.move_cursor(TextMotion::Right);
        buffer.move_cursor(TextMotion::Right);

        assert_eq!(buffer.cursor_byte_index(), "a".len() + family.len());
        assert_eq!(buffer.cursor_grapheme_index(), 2);
        let layout = buffer.wrapped_layout(2);
        assert_eq!(
            layout.lines,
            vec!["a".to_string(), family.to_string(), "b".to_string()]
        );
        assert_eq!(layout.cursor, VisualCursor { row: 1, col: 2 });
    }

    #[test]
    fn regional_indicator_flags_and_skin_tone_modifiers_are_single_graphemes() {
        let flag = "🇺🇸";
        let wave = "👋🏽";
        let mut buffer = TextEditBuffer::from_text(format!("{flag}{wave}x"));
        buffer.move_cursor(TextMotion::Start);
        buffer.move_cursor(TextMotion::Right);
        assert_eq!(buffer.cursor_byte_index(), flag.len());
        buffer.move_cursor(TextMotion::Right);
        assert_eq!(buffer.cursor_byte_index(), flag.len() + wave.len());
        assert_eq!(buffer.cursor_grapheme_index(), 2);
    }

    #[test]
    fn mixed_unicode_wrapping_projects_cursor_by_display_width() {
        let text = "a界👋🏽e\u{301}b";
        let mut buffer = TextEditBuffer::from_text(text);
        buffer.move_cursor(TextMotion::Start);
        for _ in 0..4 {
            buffer.move_cursor(TextMotion::Right);
        }

        let layout = buffer.wrapped_layout(4);
        assert_eq!(
            layout.lines,
            vec!["a界".to_string(), "👋🏽e\u{301}b".to_string()]
        );
        assert_eq!(layout.cursor, VisualCursor { row: 1, col: 3 });
    }

    #[test]
    fn retained_cursor_projection_matches_fresh_wrapping() {
        for text in [
            "",
            "hello world again",
            "ab界e\u{301}🙂",
            "a\n\nb\n",
            "ab   cd ",
        ] {
            for width in 1..12 {
                let mut buffer = TextEditBuffer::from_text(text);
                let layout = buffer.wrapped_layout(width);
                for cursor in 0..=text.len() {
                    buffer.move_cursor(TextMotion::Absolute(cursor));
                    assert_eq!(
                        layout.cursor_for_byte_index(text, cursor),
                        buffer.wrapped_layout(width).cursor,
                        "text={text:?} width={width} cursor={cursor}"
                    );
                }
            }
        }
    }

    #[test]
    fn retained_projection_hit_testing_matches_source_geometry() {
        for text in [
            "",
            "hello world again",
            "ab界e\u{301}🙂",
            "a\n\nb\n",
            "ab   cd ",
        ] {
            let buffer = TextEditBuffer::from_text(text);
            for width in 1..12 {
                let layout = buffer.wrapped_layout(width);
                for row in 0..layout.lines.len() + 2 {
                    for col in 0..15 {
                        let expected = layout.lines.get(row).map_or(text.len(), |line| {
                            snap_to_grapheme_boundary(
                                text,
                                buffer.wrapped_row_start_byte_index(width, row)
                                    + byte_index_for_visual_col(line, col),
                            )
                        });
                        assert_eq!(
                            layout.byte_index_for_position(row, col),
                            expected,
                            "text={text:?} width={width} row={row} col={col}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn wrapped_position_hit_testing_moves_cursor() {
        let mut buffer = TextEditBuffer::from_text("ab界cd");

        assert_eq!(buffer.byte_index_for_wrapped_position(4, 0, 3), "ab".len());
        assert_eq!(
            buffer.byte_index_for_wrapped_position(4, 1, 1),
            "ab界c".len()
        );

        buffer.move_cursor_to_wrapped_position(4, 0, 3);
        assert_eq!(buffer.cursor_byte_index(), "ab".len());
    }

    #[test]
    fn wrapped_position_hit_testing_extends_selection() {
        let mut buffer = TextEditBuffer::from_text("hello world");
        buffer.move_cursor(TextMotion::Start);

        buffer.select_to_wrapped_position(20, 0, 5);

        assert_eq!(buffer.selected_text(), Some("hello".to_string()));
    }

    #[test]
    fn line_viewport_hit_testing_moves_cursor_with_unicode() {
        let mut buffer = TextEditBuffer::from_text("a界👋🏽e\u{301}");

        buffer.move_cursor_to_line_viewport_col(20, 3);

        assert_eq!(buffer.cursor_byte_index(), "a界".len());
    }

    #[test]
    fn paste_replaces_selection() {
        let mut buffer = TextEditBuffer::from_text("hello world");
        buffer.move_cursor(TextMotion::Start);
        buffer.move_cursor_with_selection(TextMotion::WordRight, SelectionMode::Extend);

        buffer.paste("goodbye");

        assert_eq!(buffer.text(), "goodbye world");
        assert_eq!(buffer.selection(), None);
        assert_eq!(buffer.cursor_byte_index(), "goodbye".len());
    }

    #[test]
    fn paste_preserves_multiline_text() {
        let mut buffer = TextEditBuffer::from_text("before after");
        buffer.move_cursor(TextMotion::WordLeft);

        buffer.paste("one\ntwo\r\nthree\rbracketed");

        assert_eq!(buffer.text(), "before one\ntwo\nthree\nbracketedafter");
        assert_eq!(
            buffer.cursor_byte_index(),
            "before one\ntwo\nthree\nbracketed".len()
        );
    }

    #[test]
    fn paste_command_replaces_selection() {
        let mut buffer = TextEditBuffer::from_text("hello world");
        buffer.move_cursor(TextMotion::Start);
        buffer.move_cursor_with_selection(TextMotion::WordRight, SelectionMode::Extend);

        buffer.apply_command(TextEditCommand::Paste("goodbye".to_string()));

        assert_eq!(buffer.text(), "goodbye world");
    }

    #[test]
    fn selection_can_be_extended_deleted_and_replaced() {
        let mut buffer = TextEditBuffer::from_text("hello world");
        buffer.move_cursor(TextMotion::Start);
        buffer.move_cursor_with_selection(TextMotion::WordRight, SelectionMode::Extend);
        assert_eq!(buffer.selected_text(), Some("hello".to_string()));

        buffer.insert_str("goodbye");
        assert_eq!(buffer.text(), "goodbye world");
        assert_eq!(buffer.selection(), None);

        buffer.move_cursor(TextMotion::Start);
        buffer.move_cursor_with_selection(TextMotion::WordRight, SelectionMode::Extend);
        assert_eq!(buffer.cut_selection(), Some("goodbye".to_string()));
        assert_eq!(buffer.text(), " world");
    }

    #[test]
    fn select_all_selects_whole_buffer() {
        let mut buffer = TextEditBuffer::from_text("all text");
        buffer.select_all();
        assert_eq!(buffer.selected_text(), Some("all text".to_string()));
        assert!(buffer.delete_selection());
        assert!(buffer.is_empty());
    }
}
