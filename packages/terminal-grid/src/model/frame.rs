//! Frames: how a grid's state reaches a replica of it without its output being parsed again.
//!
//! A grid records damage as it writes: each row carries the epoch it last changed in, scrolls
//! are logged as moves of rows within a screen, and lines entering history are counted. A frame
//! for a replica at some [`ReplicaCursor`] carries what changed since: the moves, then every row
//! changed since (at its final position, with its final content), the history lines pushed
//! since, the palette entries the replica lacks, and the terminal state. A replica applies it
//! by moving and overwriting rows, never by parsing, so its cost follows screen size and frame
//! rate, not how much a program wrote: intermediate states are never sent.
//!
//! A replica that cannot be brought forward exactly (it is new, its epoch fell out of the move
//! log, or the grid was reset or resized) is sent a reset frame, which replaces its whole state.
//!
//! A replica records the damage its frames bring as a grid that wrote it would, so it can write
//! frames for replicas of its own: frames relay through it.
//!
//! What only the program's further output could bring back is not sent, since a replica parses
//! none: the cursor saved on the alternate screen, which snapshots carry.
//!
//! Frames are bytes, written straight into a caller's buffer ([`TerminalGrid::write_frame_since`])
//! and applied straight from it ([`TerminalGrid::apply_frame`]), each row decoded into the
//! storage of the row it replaces: building and applying a frame allocates nothing once the
//! buffers are warm, beyond the history lines a replica keeps. Rows, lines and moves are
//! varint-encoded by hand (they are the volume); new palette entries and the terminal state,
//! small and rare, are `bmux_codec` positional blobs.

use super::{
    Cell, CellText, Cursor, GridMode, LogicalLine, PhysicalRow, SavedCursor, TerminalGrid,
    TerminalState, ViewportScroll, pending_cells_bytes,
};
use crate::snapshot::{
    CursorSnapshot, ScrollRegionSnapshot, TerminalStateSnapshot, main_saved_cursor,
    main_saved_position,
};
use crate::style::{Hyperlink, LinkId, Style, StyleId, StylePalette};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::OnceLock;

/// Moves kept for replicas behind the grid; one further behind is sent a reset frame.
const MAX_LOGGED_MOVES: usize = 4096;

/// The frame encoding written and accepted: 2 since styles carry underline styles and colors.
const FRAME_VERSION: u8 = 2;
/// Version 2 followed by the kitty keyboard flag stacks: written only while a program holds
/// keyboard flags, so every other frame stays version 2, which replicas that predate the
/// keyboard protocol still apply. Both are accepted.
const FRAME_VERSION_KEYBOARD_MODES: u8 = 3;
/// Version 3 followed by how the program asked for the terminal to look: the cursor's appearance
/// (`DECSCUSR` shape, `OSC 12` color), then its colors (`OSC 4`, `10`, `11`). Written only while
/// a program set any of it, with the keyboard flag stacks before it (empty or not), so other
/// frames keep the versions replicas that predate it apply. All are accepted.
const FRAME_VERSION_APPEARANCE: u8 = 4;

const FLAG_RESET: u8 = 1;
const FLAG_HISTORY_CLEARED: u8 = 2;
const FLAG_PENDING_HISTORY: u8 = 4;
/// The frame's new styles name hyperlinks, sent after them.
const FLAG_LINKS: u8 = 8;
/// The program asked for focus events (mode 1004). A flag, not a section: replicas that predate it
/// ignore flags they do not know.
const FLAG_FOCUS_EVENTS: u8 = 16;
/// The program turned off the wheel's cursor keys (mode 1007). A flag for the same reason.
const FLAG_ALTERNATE_SCROLL_OFF: u8 = 32;

/// The program asked for color scheme updates (mode 2031). A flag for the same reason.
const FLAG_COLOR_SCHEME_UPDATES: u8 = 64;

const LINE_COMPACT: u8 = 0;
const LINE_CELLS: u8 = 1;

/// Where a replica is: the last frame it applied. A new replica is at the default, which is
/// behind everything, so its first frame is a reset frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaCursor {
    /// The damage epoch the replica's rows are current to.
    pub epoch: u64,
    /// History lines pushed by the grid that the replica has been sent (or skipped).
    pub history: u64,
    /// Palette entries the replica holds.
    pub styles: u32,
}

/// What a frame written by [`TerminalGrid::write_committed_frame_since`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommittedFrameSummary {
    /// Underlying delta/reset frame summary.
    pub summary: FrameSummary,
    /// Grid revision encoded in the frame.
    pub revision: u64,
    /// Whether the frame came from the committed synchronized-update relay grid rather than the
    /// live grid. Pass this back on the next call so the cursor tracks the right epoch space.
    pub from_committed: bool,
    /// Whether the encoded frame itself reflects an unclosed synchronized update.
    pub sync_update_active: bool,
}

/// What a frame written by [`TerminalGrid::write_frame_since`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameSummary {
    /// The replica's cursor once it applies the frame.
    pub next: ReplicaCursor,
    /// The frame replaces the replica's whole state.
    pub reset: bool,
    pub moves: usize,
    pub rows: usize,
    pub history: usize,
    pub styles: usize,
}

impl FrameSummary {
    /// Whether the frame changes nothing but terminal state.
    #[must_use]
    pub const fn is_state_only(&self) -> bool {
        !self.reset && self.moves == 0 && self.rows == 0 && self.history == 0 && self.styles == 0
    }
}

/// What applying a frame did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameApplied {
    /// The frame replaced the replica's whole state.
    pub reset: bool,
}

/// Why a frame could not be applied: the replica must be sent a reset frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, switchy_error_derive::Error)]
pub enum FrameApplyError {
    #[error("frame base does not match the replica")]
    BaseMismatch,
    #[error("frame is malformed: {0}")]
    Malformed(&'static str),
}

/// Which screen a row or move belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameScreen {
    Main,
    Alternate,
}

impl FrameScreen {
    const fn code(self) -> u8 {
        match self {
            Self::Main => 0,
            Self::Alternate => 1,
        }
    }

    const fn from_code(code: u8) -> Result<Self, FrameApplyError> {
        match code {
            0 => Ok(Self::Main),
            1 => Ok(Self::Alternate),
            _ => Err(FrameApplyError::Malformed("unknown screen")),
        }
    }
}

/// Rows `top..=bottom` of a screen moved by `rows`, positive toward `top`. Rows moved out of
/// the region are dropped (history arrives as lines); rows exposed are always sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameMove {
    screen: FrameScreen,
    top: u16,
    bottom: u16,
    rows: i32,
}

/// Autowrap and the pending wrap, live and saved with the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct FrameWrap {
    autowrap: bool,
    pending: bool,
    saved_pending: bool,
}

/// The grid's terminal state, sent whole in every frame (it is small), written from a borrowed
/// view of the grid and read back owned: both serialize the same fields in the same order.
/// What is `saved` is the main screen's.
#[derive(Serialize)]
struct FrameStateRef<'a> {
    alternate: bool,
    cursor: CursorSnapshot,
    saved_cursor: CursorSnapshot,
    wrap: FrameWrap,
    characters: crate::CharacterState,
    saved_characters: crate::CharacterState,
    current_style: Style,
    terminal_state: TerminalStateRef<'a>,
    scroll_region: Option<ScrollRegionSnapshot>,
    protocol: &'a crate::ProtocolState,
    total_scrolled_rows: u64,
    history_truncated: bool,
}

/// A [`TerminalStateSnapshot`] written from the grid, its tab stops borrowed.
#[derive(Serialize)]
// These independently saved DEC/ANSI flags are not mutually exclusive states.
#[allow(clippy::struct_excessive_bools)]
struct TerminalStateRef<'a> {
    version: u8,
    origin_mode: bool,
    insert_mode: bool,
    saved_style: Style,
    saved_origin_mode: bool,
    saved_autowrap: bool,
    tab_stops: &'a Option<Vec<u16>>,
}

#[derive(Deserialize)]
struct FrameState {
    alternate: bool,
    cursor: CursorSnapshot,
    saved_cursor: CursorSnapshot,
    wrap: FrameWrap,
    characters: crate::CharacterState,
    saved_characters: crate::CharacterState,
    current_style: Style,
    terminal_state: TerminalStateSnapshot,
    scroll_region: Option<ScrollRegionSnapshot>,
    protocol: crate::ProtocolState,
    total_scrolled_rows: u64,
    history_truncated: bool,
}

/// What a grid records for its replicas (see the module documentation).
#[derive(Debug, Clone, Default)]
pub(super) struct Damage {
    /// The last sealed epoch: changes since belong to `epoch + 1`.
    epoch: u64,
    /// Moves in the epochs they happened in, oldest first.
    moves: VecDeque<(u64, FrameMove)>,
    /// The first epoch whose moves are all still logged.
    moves_from: u64,
    /// The last epoch the grid was reset or resized in: replicas before it get a reset frame.
    reset_at: u64,
    /// Lines pushed into history, ever.
    history_pushed: u64,
    /// The last epoch history was cleared in, and `history_pushed` then.
    history_cleared: Option<(u64, u64)>,
    /// The last epoch the open history line changed in.
    pending_at: u64,
    /// When true, `moves` is not appended (for leaf replicas that never relay delta frames).
    suppress_moves: bool,
}

impl Damage {
    const fn open(&self) -> u64 {
        self.epoch + 1
    }
}

impl PhysicalRow {
    /// Seal this row's change, if it has one, into `epoch`.
    fn seal(&mut self, epoch: u64) {
        if std::mem::take(&mut self.fresh) {
            self.stamp = epoch;
        }
    }
}

impl TerminalGrid {
    /// Control whether this grid logs row-scroll moves for downstream delta-frame replicas.
    ///
    /// Defaults to `true`. Leaf client replicas that never relay frames may disable this to
    /// avoid retaining an unused move history. While moves go unlogged, every frame
    /// [`Self::write_frame_since`] writes is a reset frame; logging again starts from a reset,
    /// so no replica is ever sent a delta missing the moves made meanwhile.
    pub fn set_record_frame_moves(&mut self, enabled: bool) {
        if enabled != self.damage.suppress_moves {
            return;
        }
        self.damage.suppress_moves = !enabled;
        if enabled {
            self.log_reset();
        } else {
            self.damage.moves.clear();
            self.damage.moves.shrink_to_fit();
        }
    }

    /// Note that rows `top..=bottom` of the active screen moved by `rows` (positive up), for
    /// replicas.
    pub(super) fn log_move(&mut self, top: usize, bottom: usize, rows: i64) {
        if self.damage.suppress_moves {
            return;
        }
        let screen = match self.mode {
            GridMode::Main => FrameScreen::Main,
            GridMode::Alternate => FrameScreen::Alternate,
        };
        let (Ok(top), Ok(bottom), Ok(rows)) = (
            u16::try_from(top),
            u16::try_from(bottom),
            i32::try_from(rows),
        ) else {
            self.log_reset();
            return;
        };
        self.log_frame_move(FrameMove {
            screen,
            top,
            bottom,
            rows,
        });
    }

    /// Note a move of rows of either screen, for replicas.
    fn log_frame_move(&mut self, movement: FrameMove) {
        if self.damage.suppress_moves {
            return;
        }
        let FrameMove {
            screen,
            top,
            bottom,
            rows,
        } = movement;
        let open = self.damage.open();
        // Scrolling a region again the same way within an epoch is one longer scroll: rows moved
        // out are gone either way, and every row exposed is sent.
        if let Some((epoch, last)) = self.damage.moves.back_mut()
            && *epoch == open
            && (last.screen, last.top, last.bottom) == (screen, top, bottom)
            && (last.rows > 0) == (rows > 0)
        {
            last.rows = last.rows.saturating_add(rows);
            return;
        }
        // Room is made first: one move over the limit would double the buffer for good.
        while self.damage.moves.len() >= MAX_LOGGED_MOVES {
            if let Some((epoch, _)) = self.damage.moves.pop_front() {
                self.damage.moves_from = epoch + 1;
            }
        }
        self.damage.moves.push_back((
            open,
            FrameMove {
                screen,
                top,
                bottom,
                rows,
            },
        ));
    }

    /// Note a change replicas cannot follow row by row (a resize, a reset): each is sent a reset
    /// frame next.
    pub(super) fn log_reset(&mut self) {
        self.damage.reset_at = self.damage.open();
        self.damage.moves.clear();
        self.damage.moves_from = self.damage.open();
    }

    /// Note that a line entered history.
    pub(super) const fn log_history_push(&mut self) {
        self.damage.history_pushed += 1;
    }

    /// Note that history was cleared.
    pub(super) const fn log_history_clear(&mut self) {
        self.damage.history_cleared = Some((self.damage.open(), self.damage.history_pushed));
        self.log_pending_change();
    }

    /// Note that the open history line changed.
    pub(super) const fn log_pending_change(&mut self) {
        self.damage.pending_at = self.damage.open();
    }

    /// Replica bookkeeping to carry across a reset that rebuilds the grid, noting the reset.
    pub(super) fn take_damage_for_reset(&mut self) -> Damage {
        let mut damage = std::mem::take(&mut self.damage);
        damage.reset_at = damage.open();
        damage.moves.clear();
        damage.moves_from = damage.open();
        damage.history_cleared = Some((damage.open(), damage.history_pushed));
        damage
    }

    pub(super) fn restore_damage(&mut self, damage: Damage) {
        self.damage = damage;
    }

    /// The modes a frame says as flags.
    fn mode_flags(&self) -> u8 {
        (u8::from(self.protocol.focus_events) * FLAG_FOCUS_EVENTS)
            | (u8::from(self.protocol.alternate_scroll_off) * FLAG_ALTERNATE_SCROLL_OFF)
            | (u8::from(self.protocol.color_scheme_updates) * FLAG_COLOR_SCHEME_UPDATES)
    }

    /// Write into `out` (cleared first) the frame that brings a replica at `base` level with
    /// this grid, sealing the changes so far into an epoch, and say what it holds. At most
    /// `max_history_lines` history lines are sent; older ones the replica lacks are skipped, and
    /// it marks its history truncated.
    pub fn write_frame_since(
        &mut self,
        base: ReplicaCursor,
        max_history_lines: usize,
        out: &mut Vec<u8>,
    ) -> FrameSummary {
        let sealed = self.damage.open();
        for row in self.main_rows.iter_mut().chain(self.alt_rows.iter_mut()) {
            row.seal(sealed);
        }
        self.damage.epoch = sealed;
        let reset = base.epoch == 0
            || self.damage.suppress_moves
            || base.epoch > sealed
            || base.epoch < self.damage.reset_at
            || base.epoch + 1 < self.damage.moves_from
            || base.styles as usize > self.palette.len();
        let since = if reset { 0 } else { base.epoch };
        let (history_cleared, history_from) = match self.damage.history_cleared {
            _ if reset => (true, 0),
            Some((epoch, pushed)) if epoch > since => (true, pushed.max(base.history)),
            _ => (false, base.history),
        };
        let unsent = usize::try_from(self.damage.history_pushed.saturating_sub(history_from))
            .unwrap_or(usize::MAX);
        let history = unsent.min(self.main_history.len()).min(max_history_lines);
        let pending = reset || self.damage.pending_at > since;
        let next = ReplicaCursor {
            epoch: sealed,
            history: self.damage.history_pushed,
            styles: u32::try_from(self.palette.len()).unwrap_or(u32::MAX),
        };

        // Size the buffer once: each changed row or line takes about its width (text and a few
        // bytes of runs), plus the header and state.
        let changed = self
            .main_rows
            .iter()
            .chain(self.alt_rows.iter())
            .filter(|row| row.stamp > since)
            .count();
        // The hyperlinks the new styles name: a replica holds every link its styles name, as
        // the grid does.
        let styles = &self.palette.styles()[if reset { 0 } else { base.styles as usize }..];
        let links = frame_links(&self.palette, styles);
        out.clear();
        out.reserve(512 + (changed + history + usize::from(pending)) * (self.width + 16));
        let version = self.frame_version();
        out.push(version);
        out.push(
            (u8::from(reset) * FLAG_RESET)
                | (u8::from(history_cleared) * FLAG_HISTORY_CLEARED)
                | (u8::from(pending) * FLAG_PENDING_HISTORY)
                | (u8::from(!links.is_empty()) * FLAG_LINKS)
                | self.mode_flags(),
        );
        for cursor in [base, next] {
            put_cursor(out, cursor);
        }
        put(out, self.revision);
        put(out, self.content_revision);
        put(out, self.width as u64);
        put(out, self.height as u64);
        put_blob(out, &styles);
        if !links.is_empty() {
            put_blob(out, &links);
        }

        let mut moves = 0;
        let moves_at = out.len();
        put_placeholder(out);
        if !reset {
            // In the order of their epochs: the log keeps thousands, a frame needs its last few.
            let unsent = self
                .damage
                .moves
                .partition_point(|(epoch, _)| *epoch <= since);
            for (_, movement) in self.damage.moves.range(unsent..) {
                out.push(movement.screen.code());
                put(out, u64::from(movement.top));
                put(out, u64::from(movement.bottom));
                put_signed(out, i64::from(movement.rows));
                moves += 1;
            }
        }
        patch(out, moves_at, moves);

        let rows = self.write_rows_since(since, out);

        put(out, history as u64);
        for line in self
            .main_history
            .iter()
            .skip(self.main_history.len() - history)
        {
            write_line(out, &line.cells());
        }
        put(
            out,
            self.main_history.len().max(self.relayed_history) as u64,
        );
        if pending {
            write_line(out, &self.pending_history_cells);
        }
        put_blob(out, &self.frame_state());
        self.put_protocol_sections(version, out);
        FrameSummary {
            next,
            reset,
            moves,
            rows,
            history,
            styles: styles.len(),
        }
    }

    /// Write into `out` (cleared first) the frame bringing a replica at `(base, from_committed)`
    /// level with this grid's latest committed state.
    ///
    /// When [`Self::set_retain_committed_sync_frame`] is enabled and the program has used
    /// synchronized updates (DEC mode 2026), frames are relayed through the committed snapshot so
    /// an in-progress update is never sent while a finished frame is available. The snapshot
    /// keeps the screen only: relayed frames carry no history lines whatever
    /// `max_history_lines` allows, and the replica marks the history it lacks truncated.
    pub fn write_committed_frame_since(
        &mut self,
        base: ReplicaCursor,
        from_committed: bool,
        max_history_lines: usize,
        out: &mut Vec<u8>,
    ) -> CommittedFrameSummary {
        if self.synchronized.committed.is_some() && !self.synchronized.open {
            self.sync_committed_grid();
        }
        if let Some(committed) = self.synchronized.committed.as_mut() {
            let base = if from_committed {
                base
            } else {
                ReplicaCursor::default()
            };
            let summary = committed
                .grid
                .write_frame_since(base, max_history_lines, out);
            let revision = committed.grid.revision;
            CommittedFrameSummary {
                summary,
                revision,
                from_committed: true,
                sync_update_active: false,
            }
        } else {
            let base = if from_committed {
                ReplicaCursor::default()
            } else {
                base
            };
            let summary = self.write_frame_since(base, max_history_lines, out);
            CommittedFrameSummary {
                summary,
                revision: self.revision,
                from_committed: false,
                sync_update_active: self.synchronized.open,
            }
        }
    }

    /// Write every row of either screen changed since epoch `since`, after their count.
    fn write_rows_since(&self, since: u64, out: &mut Vec<u8>) -> usize {
        let mut rows = 0;
        let rows_at = out.len();
        put_placeholder(out);
        let main = self.main_rows.iter().map(|row| (FrameScreen::Main, row));
        let alternate = self
            .alt_rows
            .iter()
            .map(|row| (FrameScreen::Alternate, row));
        let mut index = [0_u64; 2];
        for (screen, row) in main.chain(alternate) {
            let slot = &mut index[usize::from(screen.code())];
            if row.stamp > since {
                out.push(screen.code());
                put(out, *slot);
                out.push(u8::from(row.wrapped));
                write_line(out, &row.cells);
                rows += 1;
            }
            *slot += 1;
        }
        patch(out, rows_at, rows);
        rows
    }

    /// The frame encoding for this grid's state: the oldest that carries it.
    const fn frame_version(&self) -> u8 {
        if !self.cursor_appearance.is_default() || self.program_colors.is_some() {
            FRAME_VERSION_APPEARANCE
        } else if self.protocol.keyboard_modes.is_empty() {
            FRAME_VERSION
        } else {
            FRAME_VERSION_KEYBOARD_MODES
        }
    }

    /// The protocol state's own sections `version` carries: the keyboard flag stacks, then the
    /// cursor's appearance and the program's colors.
    fn put_protocol_sections(&self, version: u8, out: &mut Vec<u8>) {
        if version >= FRAME_VERSION_KEYBOARD_MODES {
            put_blob(out, &self.protocol.keyboard_modes);
        }
        if version >= FRAME_VERSION_APPEARANCE {
            put_blob(out, &self.cursor_appearance);
            match &self.program_colors {
                Some(colors) => put_blob(out, colors.as_ref()),
                None => put_blob(out, &crate::ProgramColors::default()),
            }
        }
    }

    fn frame_state(&self) -> FrameStateRef<'_> {
        let cursor = |cursor: Cursor| CursorSnapshot {
            row: u16::try_from(cursor.row).unwrap_or(u16::MAX),
            col: u16::try_from(cursor.col).unwrap_or(u16::MAX),
            visible: cursor.visible,
        };
        let saved = &self.saved_cursors.main;
        FrameStateRef {
            alternate: self.mode == GridMode::Alternate,
            cursor: cursor(self.cursor),
            saved_cursor: main_saved_position(saved),
            wrap: FrameWrap {
                autowrap: self.autowrap,
                pending: self.pending_wrap,
                saved_pending: saved.pending_wrap,
            },
            characters: self.characters,
            saved_characters: saved.characters,
            current_style: self.current_style,
            terminal_state: TerminalStateRef {
                version: TerminalStateSnapshot::VERSION,
                origin_mode: self.terminal_state.origin_mode,
                insert_mode: self.terminal_state.insert_mode,
                saved_style: saved.style,
                saved_origin_mode: saved.origin_mode,
                saved_autowrap: saved.autowrap,
                tab_stops: &self.terminal_state.tab_stops,
            },
            scroll_region: self
                .scroll_region
                .map(|(top, bottom)| ScrollRegionSnapshot {
                    top: u16::try_from(top).unwrap_or(u16::MAX),
                    bottom: u16::try_from(bottom).unwrap_or(u16::MAX),
                }),
            protocol: &self.protocol,
            total_scrolled_rows: self.total_scrolled_rows,
            history_truncated: self.history_truncated,
        }
    }

    /// Apply a frame written by [`Self::write_frame_since`] for this replica's `cursor`, and
    /// advance it. A replica that sees an error must be sent a reset frame.
    ///
    /// # Errors
    /// Returns an error when the frame is not for `cursor` or is malformed.
    pub fn apply_frame(
        &mut self,
        frame: &[u8],
        cursor: &mut ReplicaCursor,
    ) -> Result<FrameApplied, FrameApplyError> {
        let mut input = Reader::new(frame);
        let version = input.byte()?;
        if !matches!(
            version,
            FRAME_VERSION | FRAME_VERSION_KEYBOARD_MODES | FRAME_VERSION_APPEARANCE
        ) {
            return Err(FrameApplyError::Malformed("unknown frame version"));
        }
        let flags = input.byte()?;
        let reset = flags & FLAG_RESET != 0;
        let base = input.cursor()?;
        let next = input.cursor()?;
        if !reset && base != *cursor {
            return Err(FrameApplyError::BaseMismatch);
        }
        let revision = input.number()?;
        let content_revision = input.number()?;
        let width = input.size()?;
        let height = input.size()?;
        if width == 0 || height == 0 {
            return Err(FrameApplyError::Malformed("zero dimensions"));
        }
        let styles: Vec<Style> = input.blob()?;
        if reset {
            // This grid's own replicas (it may relay frames on) are sent a reset frame next.
            self.log_reset();
            self.palette = StylePalette::from_styles(styles);
            self.width = width;
            self.height = height;
            self.main_rows = std::iter::repeat_with(PhysicalRow::new)
                .take(height)
                .collect();
            self.alt_rows = vec![PhysicalRow::new(); height];
            self.viewport_scroll = ViewportScroll::Unknown;
        } else {
            if (width, height) != (self.width, self.height) {
                return Err(FrameApplyError::Malformed("size changed without a reset"));
            }
            for style in styles {
                self.palette.push(style);
            }
        }
        if flags & FLAG_LINKS != 0 {
            let links: Vec<Hyperlink> = input.blob()?;
            for link in links {
                self.palette.add_link(link);
            }
        }
        let palette = self.palette.len();
        for _ in 0..input.count()? {
            let movement = FrameMove {
                screen: FrameScreen::from_code(input.byte()?)?,
                top: input.narrow()?,
                bottom: input.narrow()?,
                rows: i32::try_from(input.signed()?)
                    .map_err(|_| FrameApplyError::Malformed("move too long"))?,
            };
            self.apply_move(movement)?;
        }
        for _ in 0..input.count()? {
            let screen = FrameScreen::from_code(input.byte()?)?;
            let index = input.size()?;
            let wrapped = input.byte()? != 0;
            let rows: &mut dyn std::ops::IndexMut<usize, Output = PhysicalRow> = match screen {
                FrameScreen::Main => &mut self.main_rows,
                FrameScreen::Alternate => &mut self.alt_rows,
            };
            if index >= height {
                return Err(FrameApplyError::Malformed("row outside the screen"));
            }
            let target = &mut rows[index];
            read_line(&mut input, &mut target.cells, palette)?;
            target.wrapped = wrapped;
            target.changed = true;
            target.fresh = true;
        }
        self.apply_history(&mut input, flags, base, next, palette, reset)?;
        let state: FrameState = input.blob()?;
        self.apply_state(state)?;
        self.protocol.focus_events = flags & FLAG_FOCUS_EVENTS != 0;
        self.protocol.alternate_scroll_off = flags & FLAG_ALTERNATE_SCROLL_OFF != 0;
        self.protocol.color_scheme_updates = flags & FLAG_COLOR_SCHEME_UPDATES != 0;
        self.protocol.keyboard_modes = if version >= FRAME_VERSION_KEYBOARD_MODES {
            input.blob()?
        } else {
            bmux_terminal_protocol::keyboard_mode::KeyboardModeState::default()
        };
        let (cursor_appearance, colors) = if version >= FRAME_VERSION_APPEARANCE {
            (input.blob()?, input.blob()?)
        } else {
            Default::default()
        };
        self.cursor_appearance = cursor_appearance;
        self.install_colors(colors);
        if !input.is_empty() {
            return Err(FrameApplyError::Malformed("trailing bytes"));
        }
        self.revision = revision;
        self.content_revision = content_revision;
        *cursor = next;
        Ok(FrameApplied { reset })
    }

    fn apply_move(&mut self, movement: FrameMove) -> Result<(), FrameApplyError> {
        let (top, bottom) = (usize::from(movement.top), usize::from(movement.bottom));
        if top > bottom || bottom >= self.height {
            return Err(FrameApplyError::Malformed("move outside the screen"));
        }
        let span = bottom - top + 1;
        let shift = usize::try_from(movement.rows.unsigned_abs())
            .unwrap_or(usize::MAX)
            .min(span);
        let up = movement.rows > 0;
        match movement.screen {
            FrameScreen::Main => {
                self.main_rows.make_contiguous();
                rotate_region(
                    &mut self.main_rows.as_mut_slices().0[top..=bottom],
                    shift,
                    up,
                );
            }
            FrameScreen::Alternate => rotate_region(&mut self.alt_rows[top..=bottom], shift, up),
        }
        let active = match movement.screen {
            FrameScreen::Main => GridMode::Main,
            FrameScreen::Alternate => GridMode::Alternate,
        };
        if active == self.mode {
            self.viewport_scroll = self
                .viewport_scroll
                .then(top, bottom, i64::from(movement.rows));
        }
        self.log_frame_move(movement);
        Ok(())
    }

    fn apply_history(
        &mut self,
        input: &mut Reader<'_>,
        flags: u8,
        base: ReplicaCursor,
        next: ReplicaCursor,
        palette: usize,
        reset: bool,
    ) -> Result<(), FrameApplyError> {
        if flags & FLAG_HISTORY_CLEARED != 0 {
            self.log_history_clear();
            let retained: usize = self
                .main_history
                .iter()
                .map(LogicalLine::history_bytes)
                .sum();
            self.history_bytes = self.history_bytes.saturating_sub(retained);
            self.main_history.clear();
            self.main_history_projected_rows = OnceLock::from(0);
        }
        let lines = input.size()?;
        let mut cells = Vec::new();
        for _ in 0..lines {
            read_line(input, &mut cells, palette)?;
            self.push_history_line(LogicalLine::from_slice(&cells));
        }
        let retained = input.size()?;
        if self.limits.scrollback_rows == 0 {
            self.relayed_history = retained;
        }
        // Lines the grid pushed that this frame does not carry leave a gap in the replica's
        // history; a reset frame starts it over, marked only by what it skips.
        let skipped = if reset {
            lines < retained
        } else {
            next.history.saturating_sub(base.history) > lines as u64
        };
        if reset {
            self.history_truncated = false;
        }
        self.history_truncated |= skipped;
        while self.main_history.len() > retained {
            let Some(line) = self.main_history.pop_front() else {
                break;
            };
            self.history_bytes = self.history_bytes.saturating_sub(line.history_bytes());
            if let Some(count) = self.main_history_projected_rows.get_mut() {
                *count = count.saturating_sub(line.projected_row_count(self.width));
            }
        }
        if flags & FLAG_PENDING_HISTORY != 0 {
            self.log_pending_change();
            let mut pending = std::mem::take(&mut self.pending_history_cells);
            self.history_bytes = self
                .history_bytes
                .saturating_sub(pending_cells_bytes(&pending));
            read_line(input, &mut pending, palette)?;
            self.history_bytes = self
                .history_bytes
                .saturating_add(pending_cells_bytes(&pending));
            self.pending_history_cells = pending;
        }
        Ok(())
    }

    fn apply_state(&mut self, state: FrameState) -> Result<(), FrameApplyError> {
        if usize::from(state.cursor.row) >= self.height
            || usize::from(state.cursor.col) >= self.width
        {
            return Err(FrameApplyError::Malformed("cursor outside the screen"));
        }
        let mode = if state.alternate {
            GridMode::Alternate
        } else {
            GridMode::Main
        };
        if mode != self.mode {
            // The other screen's rows replace these; a renderer redraws.
            self.viewport_scroll = ViewportScroll::Unknown;
            self.mode = mode;
        }
        self.cursor = Cursor {
            row: usize::from(state.cursor.row),
            col: usize::from(state.cursor.col),
            visible: state.cursor.visible,
        };
        self.saved_cursors.main = main_saved_cursor(
            state.saved_cursor,
            state.wrap.saved_pending,
            state.saved_characters,
            &state.terminal_state,
        );
        // Frames do not carry it: one from a snapshot would not follow the source's.
        self.saved_cursors.alternate = SavedCursor::default();
        self.autowrap = state.wrap.autowrap;
        self.pending_wrap = state.wrap.pending;
        self.characters = state.characters;
        self.current_style = state.current_style;
        self.terminal_state = TerminalState::from_snapshot(state.terminal_state);
        self.scroll_region = state
            .scroll_region
            .map(|region| (usize::from(region.top), usize::from(region.bottom)));
        self.protocol = state.protocol;
        self.total_scrolled_rows = state.total_scrolled_rows;
        self.history_truncated |= state.history_truncated;
        Ok(())
    }
}

/// Move `rows` by `shift` toward the start (`up`) or the end, filling the rows exposed at the
/// other end with blank ones while preserving each row's `Vec<Cell>` allocation capacity.
fn rotate_region(rows: &mut [PhysicalRow], shift: usize, up: bool) {
    let len = rows.len();
    let exposed = if up {
        rows.rotate_left(shift);
        &mut rows[len - shift..]
    } else {
        rows.rotate_right(shift);
        &mut rows[..shift]
    };
    for row in exposed {
        row.cells.clear();
        row.wrapped = false;
        row.changed = true;
        row.fresh = true;
        row.stamp = 0;
    }
}

/// Write `cells` as a line: compactly (text, style runs, wide cells, text ends only when some
/// cell is not one character) when every cell is one or two columns wide, each two-column cell
/// followed by a continuation of its style and no other continuation; else cell by cell.
fn write_line(out: &mut Vec<u8>, cells: &[Cell]) {
    let Some(shape) = compact_shape(cells) else {
        out.push(LINE_CELLS);
        put(out, cells.len() as u64);
        for cell in cells {
            out.push(u8::from(cell.wide_continuation));
            put(out, u64::from(cell.width));
            put(out, u64::from(cell.style.0));
            let text = cell.text();
            put(out, text.len() as u64);
            out.extend_from_slice(text.as_bytes());
        }
        return;
    };
    let logical = || cells.iter().filter(|cell| !cell.wide_continuation);
    out.push(LINE_COMPACT);
    put(out, shape.len as u64);
    put(out, u64::from(cells.first().map_or(0, |cell| cell.style.0)));
    put(out, shape.runs as u64);
    put(out, shape.wide as u64);
    out.push(u8::from(!shape.single));
    put(out, shape.text as u64);
    if shape.single && shape.wide == 0 && shape.text == shape.len {
        // One byte a cell, as ASCII is: in one go.
        out.extend(cells.iter().map(|cell| cell.text().as_bytes()[0]));
    } else {
        for cell in logical() {
            // One byte (nearly every cell) without a copy call.
            match cell.text().as_bytes() {
                [byte] => out.push(*byte),
                text => out.extend_from_slice(text),
            }
        }
    }
    if shape.runs > 0 {
        let mut current = cells.first().map_or(0, |cell| cell.style.0);
        for (index, cell) in (0_u64..).zip(logical()) {
            if cell.style.0 != current {
                put(out, index);
                put(out, u64::from(cell.style.0));
                current = cell.style.0;
            }
        }
    }
    if shape.wide > 0 {
        for (index, cell) in (0_u64..).zip(logical()) {
            if cell.width == 2 {
                put(out, index);
            }
        }
    }
    if !shape.single {
        let mut end = 0;
        for cell in logical() {
            end += cell.text().len() as u64;
            put(out, end);
        }
    }
}

/// What the compact form of a line holds, or `None` when it cannot hold the cells exactly.
struct CompactShape {
    len: usize,
    runs: usize,
    wide: usize,
    text: usize,
    single: bool,
}

fn compact_shape(cells: &[Cell]) -> Option<CompactShape> {
    let mut shape = CompactShape {
        len: 0,
        runs: 0,
        wide: 0,
        text: 0,
        single: true,
    };
    let mut current = cells.first().map(|cell| cell.style);
    let mut iter = cells.iter();
    while let Some(cell) = iter.next() {
        if cell.wide_continuation || !(1..=2).contains(&cell.width) {
            return None;
        }
        if cell.width == 2 {
            let continuation = iter.next()?;
            if !continuation.wide_continuation || continuation.style != cell.style {
                return None;
            }
            shape.wide += 1;
        }
        let text = cell.text();
        shape.single &= text.len() == 1 || text.chars().count() == 1;
        shape.text += text.len();
        if current != Some(cell.style) {
            shape.runs += 1;
            current = Some(cell.style);
        }
        shape.len += 1;
    }
    Some(shape)
}

/// Read a line written by [`write_line`] into `cells` (cleared first, its storage kept), its
/// styles checked against a palette of `palette` entries.
fn read_line(
    input: &mut Reader<'_>,
    cells: &mut Vec<Cell>,
    palette: usize,
) -> Result<(), FrameApplyError> {
    let style_id = |id: u64| match u32::try_from(id) {
        Ok(id) if (id as usize) < palette.max(1) => Ok(StyleId(id)),
        _ => Err(FrameApplyError::Malformed("style outside the palette")),
    };
    let malformed = FrameApplyError::Malformed("line inconsistent");
    cells.clear();
    match input.byte()? {
        LINE_CELLS => read_each_cell(input, cells, style_id),
        LINE_COMPACT => {
            let len = input.size()?;
            let mut style = style_id(input.number()?)?;
            let (runs, wide) = (input.size()?, input.size()?);
            let ends = input.byte()? != 0;
            let length = input.size()?;
            let text = std::str::from_utf8(input.take(length)?).map_err(|_| malformed)?;
            // The run, wide and end lists follow one another; read them side by side.
            let mut run_list = input.clone();
            input.skip_numbers(runs * 2)?;
            let mut wide_list = input.clone();
            input.skip_numbers(wide)?;
            let mut end_list = input.clone();
            if ends {
                input.skip_numbers(len)?;
            }
            // Text of single-character cells that is all ASCII is one byte per cell.
            let ascii = !ends && text.is_ascii();
            if ascii && wide == 0 {
                if text.len() != len {
                    return Err(malformed);
                }
                return read_ascii_cells(cells, text.as_bytes(), style, runs, || {
                    Ok((run_list.size()?, style_id(run_list.number()?)?))
                });
            }
            let (mut runs_left, mut wide_left) = (runs, wide);
            let mut next_run = None;
            if runs_left > 0 {
                next_run = Some((run_list.number()?, run_list.number()?));
                runs_left -= 1;
            }
            let mut next_wide = None;
            if wide_left > 0 {
                next_wide = Some(wide_list.number()?);
                wide_left -= 1;
            }
            cells.reserve(len + wide);
            let mut chars = text.char_indices();
            let mut start = 0_usize;
            for index in 0..len as u64 {
                if let Some((first, run_style)) = next_run
                    && first == index
                {
                    style = style_id(run_style)?;
                    next_run = None;
                    if runs_left > 0 {
                        next_run = Some((run_list.number()?, run_list.number()?));
                        runs_left -= 1;
                    }
                }
                let end = if ascii {
                    start + 1
                } else if ends {
                    usize::try_from(end_list.number()?).map_err(|_| malformed)?
                } else {
                    chars
                        .next()
                        .map(|(offset, ch)| offset + ch.len_utf8())
                        .ok_or(malformed)?
                };
                let cell_text = text.get(start..end).ok_or(malformed)?;
                let two = next_wide == Some(index);
                if two {
                    next_wide = None;
                    if wide_left > 0 {
                        next_wide = Some(wide_list.number()?);
                        wide_left -= 1;
                    }
                }
                cells.push(Cell::with_text(
                    CellText::from_str(cell_text),
                    style,
                    if two { 2 } else { 1 },
                ));
                if two {
                    cells.push(Cell::spacer(style));
                }
                start = end;
            }
            if start != text.len() || next_run.is_some() || next_wide.is_some() {
                return Err(malformed);
            }
            Ok(())
        }
        _ => Err(FrameApplyError::Malformed("unknown line form")),
    }
}

/// Read a line written cell by cell into `cells`.
fn read_each_cell(
    input: &mut Reader<'_>,
    cells: &mut Vec<Cell>,
    style_id: impl Fn(u64) -> Result<StyleId, FrameApplyError>,
) -> Result<(), FrameApplyError> {
    let malformed = FrameApplyError::Malformed("line inconsistent");
    for _ in 0..input.size()? {
        let continuation = input.byte()? != 0;
        let width = u8::try_from(input.number()?).map_err(|_| malformed)?;
        let style = style_id(input.number()?)?;
        let length = input.size()?;
        let text = std::str::from_utf8(input.take(length)?).map_err(|_| malformed)?;
        cells.push(if continuation {
            Cell::spacer(style)
        } else {
            Cell::with_text(CellText::from_str(text), style, width)
        });
    }
    Ok(())
}

/// Read a line of one ASCII character a cell into `cells`, a run of one style at a time: `text`
/// begins in `style`, and each `next_run` says where the next style begins.
fn read_ascii_cells(
    cells: &mut Vec<Cell>,
    text: &[u8],
    mut style: StyleId,
    runs: usize,
    mut next_run: impl FnMut() -> Result<(usize, StyleId), FrameApplyError>,
) -> Result<(), FrameApplyError> {
    let malformed = FrameApplyError::Malformed("line inconsistent");
    cells.reserve(text.len());
    let mut start = 0;
    for run in 0..=runs {
        let (end, next) = if run < runs {
            next_run()?
        } else {
            (text.len(), style)
        };
        // Runs begin in order, inside the line; only the first may begin with it.
        if end < start || (end == start && run > 0) {
            return Err(malformed);
        }
        let text = text.get(start..end).ok_or(malformed)?;
        cells.extend(
            text.iter()
                .map(|&byte| Cell::with_text(CellText::ascii(byte), style, 1)),
        );
        (start, style) = (end, next);
    }
    Ok(())
}

/// Append `value` as a LEB128 varint.
fn put(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let low = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(low);
            return;
        }
        out.push(low | 0x80);
    }
}

/// Append `value` zigzag-encoded.
fn put_signed(out: &mut Vec<u8>, value: i64) {
    put(out, ((value << 1) ^ (value >> 63)).cast_unsigned());
}

fn put_cursor(out: &mut Vec<u8>, cursor: ReplicaCursor) {
    put(out, cursor.epoch);
    put(out, cursor.history);
    put(out, u64::from(cursor.styles));
}

/// Reserve room for a count written later by [`patch`]: a fixed four bytes.
fn put_placeholder(out: &mut Vec<u8>) {
    out.extend_from_slice(&[0; 4]);
}

fn patch(out: &mut [u8], at: usize, count: usize) {
    let count = u32::try_from(count).unwrap_or(u32::MAX);
    out[at..at + 4].copy_from_slice(&count.to_le_bytes());
}

/// Append `value` as a positional `bmux_codec` blob after its length (four bytes).
/// The hyperlinks `styles` name that `palette` holds, each once.
fn frame_links<'a>(palette: &'a StylePalette, styles: &[Style]) -> Vec<&'a Hyperlink> {
    if styles.iter().all(|style| style.link.is_none()) {
        return Vec::new();
    }
    let named: std::collections::BTreeSet<LinkId> =
        styles.iter().filter_map(|style| style.link).collect();
    named
        .into_iter()
        .filter_map(|id| palette.link(id))
        .collect()
}

fn put_blob<T: Serialize + ?Sized>(out: &mut Vec<u8>, value: &T) {
    let at = out.len();
    put_placeholder(out);
    // Plain data with no failing serializations.
    let _ = bmux_codec::append_positional(value, out);
    let length = out.len() - at - 4;
    patch(out, at, length);
}

/// A frame being read.
#[derive(Clone)]
struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    const fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    fn byte(&mut self) -> Result<u8, FrameApplyError> {
        let (&first, rest) = self
            .bytes
            .split_first()
            .ok_or(FrameApplyError::Malformed("frame ends early"))?;
        self.bytes = rest;
        Ok(first)
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], FrameApplyError> {
        if length > self.bytes.len() {
            return Err(FrameApplyError::Malformed("frame ends early"));
        }
        let (taken, rest) = self.bytes.split_at(length);
        self.bytes = rest;
        Ok(taken)
    }

    fn number(&mut self) -> Result<u64, FrameApplyError> {
        let mut value = 0_u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(FrameApplyError::Malformed("number too long"))
    }

    fn signed(&mut self) -> Result<i64, FrameApplyError> {
        let value = self.number()?;
        Ok((value >> 1).cast_signed() ^ -((value & 1).cast_signed()))
    }

    fn size(&mut self) -> Result<usize, FrameApplyError> {
        usize::try_from(self.number()?).map_err(|_| FrameApplyError::Malformed("size too large"))
    }

    fn narrow(&mut self) -> Result<u16, FrameApplyError> {
        u16::try_from(self.number()?).map_err(|_| FrameApplyError::Malformed("value too large"))
    }

    fn count(&mut self) -> Result<usize, FrameApplyError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize)
    }

    fn cursor(&mut self) -> Result<ReplicaCursor, FrameApplyError> {
        Ok(ReplicaCursor {
            epoch: self.number()?,
            history: self.number()?,
            styles: u32::try_from(self.number()?)
                .map_err(|_| FrameApplyError::Malformed("palette too large"))?,
        })
    }

    fn skip_numbers(&mut self, count: usize) -> Result<(), FrameApplyError> {
        for _ in 0..count {
            self.number()?;
        }
        Ok(())
    }

    fn blob<T: serde::de::DeserializeOwned>(&mut self) -> Result<T, FrameApplyError> {
        let length = self.count()?;
        bmux_codec::from_positional_bytes(self.take(length)?)
            .map_err(|_| FrameApplyError::Malformed("undecodable state"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GridLimits;

    /// The move log keeps its newest 4,096 moves in a buffer for just as many. A replica that
    /// lacks exactly those still gets a delta, and one that lacks one more a reset frame.
    #[test]
    fn a_full_move_log_keeps_its_newest_moves_without_growing() {
        const SCROLLS: usize = MAX_LOGGED_MOVES + 100;
        let new_grid = || TerminalGrid::new(12, 3, GridLimits::default()).unwrap();
        let mut grid = new_grid();
        let mut frame = Vec::new();
        grid.process(b"a\r\nb\r\nc");
        let mut next = grid
            .write_frame_since(ReplicaCursor::default(), usize::MAX, &mut frame)
            .next;

        // One scroll an epoch, so none joins the move before it.
        let mut replicas = Vec::new();
        for scroll in 1..=SCROLLS {
            grid.process(format!("\r\nline {scroll}").as_bytes());
            let lacks = SCROLLS - scroll;
            if lacks == MAX_LOGGED_MOVES || lacks == MAX_LOGGED_MOVES + 1 {
                let mut replica = (lacks, new_grid(), ReplicaCursor::default());
                next = grid
                    .write_frame_since(replica.2, usize::MAX, &mut frame)
                    .next;
                replica.1.apply_frame(&frame, &mut replica.2).unwrap();
                replicas.push(replica);
            } else {
                next = grid.write_frame_since(next, usize::MAX, &mut frame).next;
            }
        }

        let moves = &grid.damage.moves;
        assert_eq!(moves.len(), MAX_LOGGED_MOVES);
        assert_eq!(moves.capacity(), MAX_LOGGED_MOVES);
        let oldest = next.epoch + 1 - MAX_LOGGED_MOVES as u64;
        assert!(
            moves
                .iter()
                .map(|(epoch, _)| *epoch)
                .eq(oldest..=next.epoch)
        );
        assert_eq!(grid.damage.moves_from, oldest);

        assert_eq!(replicas.len(), 2);
        for (lacks, mut replica, mut cursor) in replicas {
            let summary = grid.write_frame_since(cursor, usize::MAX, &mut frame);
            let logged = lacks == MAX_LOGGED_MOVES;
            assert_eq!(summary.reset, !logged, "lacks {lacks}: {summary:?}");
            assert_eq!(summary.moves, if logged { lacks } else { 0 });
            replica.apply_frame(&frame, &mut cursor).unwrap();
            assert_eq!(replica.snapshot(0, 100_000), grid.snapshot(0, 100_000));
        }
    }

    /// Lines of every shape (one style, several, other text, wide cells, empty) read back as they
    /// were written, and one-byte text whose runs are out of order or past the line is refused.
    #[test]
    fn lines_read_back_as_written_and_misplaced_runs_are_refused() {
        let text = |text: &str, style| Cell::with_text(CellText::from_str(text), StyleId(style), 1);
        let wide = |style| {
            [
                Cell::with_text(CellText::from_str("\u{4e2d}"), StyleId(style), 2),
                Cell::spacer(StyleId(style)),
            ]
        };
        let plain: Vec<Cell> = "plain".chars().map(|ch| text(&ch.to_string(), 1)).collect();
        let runs = vec![text("a", 1), text("b", 2), text("c", 2), text("d", 0)];
        let accent = vec![text("a", 1), text("\u{e9}", 1), text("b", 2)];
        let combined = vec![text("e\u{301}", 1), text("b", 1)];
        let mixed = [vec![text("a", 1)], wide(2).to_vec(), vec![text("b", 2)]].concat();
        let ascii_wide = vec![
            Cell::with_text(CellText::from_str("a"), StyleId(1), 2),
            Cell::spacer(StyleId(1)),
        ];
        for cells in [vec![], plain, runs, accent, combined, mixed, ascii_wide] {
            let mut line = Vec::new();
            write_line(&mut line, &cells);
            let mut read = vec![text("old", 0)];
            let mut input = Reader::new(&line);
            read_line(&mut input, &mut read, 3).unwrap();
            assert_eq!(read, cells);
            assert!(input.byte().is_err(), "all of {cells:?} is read");
        }

        for (runs, valid) in [
            (&[(1, 2), (2, 0)][..], true),
            (&[(2, 2), (1, 0)], false),
            (&[(1, 2), (1, 0)], false),
            (&[(3, 2)], false),
            (&[(9, 2)], false),
            (&[(1, 7)], false),
        ] {
            let mut line = vec![
                LINE_COMPACT,
                3,
                1,
                u8::try_from(runs.len()).unwrap(),
                0,
                0,
                3,
            ];
            line.extend_from_slice(b"abc");
            for &(first, style) in runs {
                line.extend([first, style]);
            }
            let read = read_line(&mut Reader::new(&line), &mut Vec::new(), 3);
            assert_eq!(read.is_ok(), valid, "{runs:?}");
        }
        // Less text than cells.
        let short = [LINE_COMPACT, 3, 1, 0, 0, 0, 2, b'a', b'b'];
        assert!(read_line(&mut Reader::new(&short), &mut Vec::new(), 3).is_err());
    }
}
