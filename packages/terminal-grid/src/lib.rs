//! Neutral structured terminal grid primitives.
//!
//! This crate intentionally contains no bmux pane/session/client/plugin domain
//! types. It models parsed terminal state as bounded styled rows with explicit
//! soft-wrap metadata so retained scrollback can be reflowed on resize without
//! replaying raw PTY bytes.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

mod charset;
mod colors;
pub use charset::CharacterState;
mod filter;
pub use filter::{FilterInterest, FilterVerdict, SequenceFilter, SequenceFilters};
mod frozen;
pub use frozen::FrozenContentRows;
mod model;
mod parser;
mod queries;
mod reflow;
mod render;
mod snapshot;
mod style;
mod vt_parser;

#[cfg(test)]
mod vt_parser_tests;

#[cfg(test)]
mod pointer_shape_tests;

#[cfg(test)]
mod saved_cursor_tests;

#[cfg(test)]
mod state_regression_tests;

#[cfg(test)]
mod rendition_regression_tests;

#[cfg(test)]
mod hyperlink_tests;

#[cfg(test)]
mod ecma48_regression_tests;

#[cfg(test)]
mod frame_tests;
#[cfg(test)]
mod region_history_tests;
#[cfg(test)]
mod stream_compat_tests;

/// The most cells one screen has: a 4K window filled with letters four pixels high, and more.
/// Every budget for a whole screen (a pane's, a frame's) has room for this many.
pub const MAX_SCREEN_CELLS: usize = 786_432;
/// The most columns, and the most rows, one screen has.
pub const MAX_SCREEN_SIDE: u16 = 4096;

pub use colors::{ProgramColors, parse_color_spec};
pub use model::{
    Cell, CommittedFrameSummary, ContentAnchor, ContentBudget, ContentCursor, ContentPosition,
    ContentProjection, ContentRowSource, ContentRows, ContentSelectionRow, Cursor,
    CursorAppearance, FrameApplied, FrameApplyError, FrameSummary, GridLimits, GridMode,
    GridRowWindow, HistoryLineAssembly, HistorySlice, HistorySliceEnd, HistorySliceError,
    MouseProtocolEncoding, MouseProtocolMode, PhysicalRow, ProjectedRows, ProtocolState,
    RegionHistoryScroll, ReplicaCursor, ResizedPositions, ScreenRowSource, ScreenRows,
    ScreenSelectionRow, SearchChunk, SearchMatch, SearchNumbering, SearchPlace, SearchStep,
    SearchText, SelectionCell, SixelModes, TerminalGrid, TerminalGridError, ViewportScroll,
    physical_row_is_blank, screen_row_places,
};
pub use parser::{
    ChunkMark, HeaderValues, IgnoreSequences, MAX_OBSERVED_DCS_BYTES, MAX_OBSERVED_OSC_BYTES,
    ProtocolProcessOutcome, SequenceHeader, SequenceObserver, StreamedString, TerminalGridStream,
    TerminalProtocolTracker,
};
pub use render::{
    content_text, full_screen_repaint_bytes, main_content_text, row_text, visible_text,
    visible_text_lines, visible_text_trimmed,
};
pub use snapshot::{
    CellRunSnapshot, CursorSnapshot, GridSnapshot, RowSnapshot, SavedCursorSnapshot,
    ScrollRegionSnapshot, TerminalStateSnapshot,
};
pub use style::{
    Color, Hyperlink, LinkId, MAX_LINK_ID_BYTES, MAX_LINK_URI_BYTES, Style, StyleId, StylePalette,
    UnderlineStyle,
};
