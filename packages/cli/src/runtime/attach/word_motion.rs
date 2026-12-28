//! Moving the scrollback cursor from word to word.
//!
//! A word is a run of letters, digits and underscores, or one of other characters that are not
//! blank. It goes on where a row soft-wraps. A motion that leaves the rows on screen scrolls the
//! view, and goes on once the rows it needs are there.
//!
//! What is asked for while the cursor is on its way waits its turn: motions, and the selections
//! and searches that begin where the ones before them end.

use std::collections::VecDeque;
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::Instant;

use bmux_attach_pipeline::{ScrollbackViewportBase, SelectionShape};
use bmux_terminal_grid::{Cell, PhysicalRow};
use switchy_uuid::Uuid;

use super::history_search::{at_rest, jumping, repeat, scrolling, yield_view};
use super::runtime::{attach_pane_inner_size, max_attach_scrollback_for, toggle_attach_selection};
use super::state::{AttachDirtySource, AttachViewState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WordMotion {
    /// To the start of the next word. An empty row counts as one.
    Next,
    /// To the start of this word, or of the one before. An empty row counts as one.
    Previous,
    /// To the end of this word, or of the next one.
    End,
}

/// What is done where the cursor is once it got there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Move {
    Word(WordMotion),
    /// What the key of a selection does.
    Select(SelectionShape),
    /// To the next match, or with `opposite` against the direction of the search.
    Search {
        opposite: bool,
    },
}

const BLANK: u8 = 0;

/// Added to the numbers of rows, so that none is below zero: a narrowed pane wraps its history into
/// more rows than ever scrolled.
const FIRST_ROW: u64 = 1 << 62;

/// How many motions wait at most. A key held down longer than the view keeps up is let go.
const WAITING: usize = 256;

fn class(text: &str) -> u8 {
    match text.chars().next() {
        None => BLANK,
        Some(ch) if ch.is_whitespace() => BLANK,
        Some(ch) if ch.is_alphanumeric() || ch == '_' => 1,
        Some(_) => 2,
    }
}

type Position = (u64, usize);

/// The rows on screen.
struct Rows<'a> {
    shown: &'a [PhysicalRow],
    base: ScrollbackViewportBase,
    width: usize,
}

impl Rows<'_> {
    fn get(&self, line: u64) -> Option<&PhysicalRow> {
        self.shown
            .get(self.base.viewport_row_for_line(line, self.shown.len())?)
    }

    /// The columns of a row its text takes: all of them where it soft-wraps.
    fn end(&self, row: &PhysicalRow) -> usize {
        if row.wrapped() {
            return self.width;
        }
        row.cells()
            .iter()
            .rposition(|cell| class(cell.text()) != BLANK)
            .map_or(0, |last| last + 1)
    }

    /// The kind of character in a column; none in the second half of a wide one, and where a
    /// wide one did not fit at the end of its row.
    fn class_at(&self, line: u64, row: &PhysicalRow, column: usize) -> Option<u8> {
        let cell = row.cells().get(column);
        if cell.is_some_and(Cell::is_wide_continuation) {
            return None;
        }
        let class = cell.map_or(BLANK, |cell| class(cell.text()));
        let left_blank = class == BLANK
            && row.wrapped()
            && column + 1 == self.width
            && self
                .get(line + 1)
                .and_then(|next| next.cells().first())
                .is_some_and(|next| next.width() == 2);
        (!left_blank).then_some(class)
    }
}

/// How far a motion came.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Walk {
    motion: WordMotion,
    line: u64,
    /// The next column to look at going forward, the one after it going back.
    column: usize,
    /// The kind of characters it is going through; none while it looks for a word.
    run: Option<u8>,
    /// The last place it could stop at.
    last: Position,
}

impl Walk {
    fn new(motion: WordMotion, (line, mut column): Position, rows: &Rows<'_>) -> Option<Self> {
        let row = rows.get(line)?;
        while column > 0 && rows.class_at(line, row, column).is_none() {
            column -= 1;
        }
        Some(Self {
            motion,
            line,
            column: if motion == WordMotion::Previous {
                column.min(rows.end(row))
            } else {
                column + 1
            },
            run: (motion == WordMotion::Next)
                .then(|| rows.class_at(line, row, column).unwrap_or(BLANK)),
            last: (line, column),
        })
    }

    /// Where the motion ends; none when it needs rows beyond the ones there are.
    fn go(&mut self, rows: &Rows<'_>) -> Option<Position> {
        if self.motion == WordMotion::Previous {
            self.back(rows)
        } else {
            self.forward(rows)
        }
    }

    fn forward(&mut self, rows: &Rows<'_>) -> Option<Position> {
        loop {
            let row = rows.get(self.line)?;
            let end = rows.end(row);
            while self.column < end {
                let here = (self.line, self.column);
                if let Some(class) = rows.class_at(self.line, row, self.column) {
                    if self.motion == WordMotion::Next {
                        if class != BLANK {
                            self.last = here;
                            if self.run != Some(class) {
                                return Some(here);
                            }
                        }
                        self.run = Some(class);
                    } else if self.run.is_some_and(|run| run != class) {
                        return Some(self.last);
                    } else if class != BLANK {
                        self.run = Some(class);
                        self.last = here;
                    }
                }
                self.column += 1;
            }
            let next = rows.get(self.line + 1)?;
            if !row.wrapped() {
                if self.motion == WordMotion::Next {
                    self.run = Some(BLANK);
                    if rows.end(next) == 0 {
                        return Some((self.line + 1, 0));
                    }
                } else if self.run.is_some() {
                    return Some(self.last);
                }
            }
            self.line += 1;
            self.column = 0;
        }
    }

    fn back(&mut self, rows: &Rows<'_>) -> Option<Position> {
        loop {
            let row = rows.get(self.line)?;
            while self.column > 0 {
                let column = self.column - 1;
                if let Some(class) = rows.class_at(self.line, row, column) {
                    if self.run.is_some_and(|run| run != class) {
                        return Some(self.last);
                    }
                    if class != BLANK {
                        self.run = Some(class);
                        self.last = (self.line, column);
                    }
                }
                self.column = column;
            }
            let line = self.line.checked_sub(1)?;
            let previous = rows.get(line)?;
            let end = rows.end(previous);
            if !previous.wrapped() {
                if self.run.is_some() {
                    return Some(self.last);
                }
                if end == 0 {
                    return Some((line, 0));
                }
            }
            self.line = line;
            self.column = end;
        }
    }

    /// Where to stop when there are no more rows.
    const fn stop(&self) -> Position {
        if matches!(self.motion, WordMotion::Previous) && self.run.is_none() {
            (self.line, 0)
        } else {
            self.last
        }
    }
}

/// Moves of a pane's cursor still to be made.
pub(super) struct WordMoves {
    pane: Uuid,
    /// The one under way, and the offset it scrolled the view from.
    walk: Option<(Walk, usize)>,
    waiting: VecDeque<Move>,
}

/// Move the focused pane's cursor, once the moves before this one are made.
pub(super) fn start(view: &mut AttachViewState, next: Move, now: Instant) {
    let Some(pane) = view
        .focused_pane_id()
        .filter(|pane| view.scrollback_active_for(*pane))
    else {
        return;
    };
    let mut moves = view
        .word_moves
        .take()
        .filter(|moves| moves.pane == pane)
        .unwrap_or(WordMoves {
            pane,
            walk: None,
            waiting: VecDeque::new(),
        });
    if moves.waiting.len() < WAITING {
        moves.waiting.push_back(next);
    }
    view.word_moves = Some(moves);
    settle(view, now);
}

/// Go on with the motions under way, as far as the rows there are allow. True while the view has
/// to be scrolled for them.
pub(super) fn settle(view: &mut AttachViewState, now: Instant) -> bool {
    let Some(mut moves) = view.word_moves.take() else {
        return false;
    };
    let pane = moves.pane;
    while view.focused_pane_id() == Some(pane) {
        // Without a route to the history, the rows there are is all there is.
        let fixed = view.async_services.is_none() || view.captured_alternate.contains(&pane);
        if jumping(view, pane) {
            // From the match on, once the cursor is there.
            view.word_moves = Some(moves);
            return false;
        }
        if !fixed && !at_rest(view, pane) {
            if !view.scrollback_active_for(pane) {
                return false;
            }
            view.word_moves = Some(moves);
            return scrolling(view, pane);
        }
        let (Some((_, height)), Some(scrollback), Some(buffer)) = (
            attach_pane_inner_size(view, pane),
            view.scrollback_for(pane),
            view.pane_buffers.get(&pane),
        ) else {
            return false;
        };
        let (shown, _) = buffer.scrollback_render_window(Some(&scrollback), height);
        let (scrolled, offset) = buffer.scrollback_window.as_ref().map_or_else(
            || {
                let grid = buffer.terminal_grid.grid();
                (grid.total_scrolled_rows(), scrollback.offset)
            },
            |window| (window.total_scrolled_rows, window.scrollback_offset),
        );
        let base =
            ScrollbackViewportBase::from_scrolled_rows(FIRST_ROW.saturating_add(scrolled), offset);
        let rows = Rows {
            shown: &shown,
            base,
            width: buffer.terminal_grid.grid().width(),
        };
        let mut walk = match moves.walk.take() {
            Some((walk, from)) if from == scrollback.offset => {
                // The rows it asked for did not come.
                place(view, pane, base, walk.stop());
                select(view, &moves, now);
                return false;
            }
            Some((walk, _)) => walk,
            None => {
                let motion = match moves.waiting.pop_front() {
                    None => return false,
                    Some(Move::Word(motion)) => motion,
                    Some(Move::Select(shape)) => {
                        toggle_attach_selection(view, shape, now);
                        view.dirty
                            .mark_pane_dirty(pane, AttachDirtySource::Selection);
                        continue;
                    }
                    Some(Move::Search { opposite }) => {
                        repeat(view, opposite, now);
                        continue;
                    }
                };
                let cursor = scrollback.cursor_position(base);
                let Some(walk) = Walk::new(motion, (cursor.line, cursor.col), &rows) else {
                    return false;
                };
                walk
            }
        };
        if let Some(position) = walk.go(&rows) {
            place(view, pane, base, position);
            continue;
        }
        let step = (height / 2).max(1);
        let offset = if fixed {
            scrollback.offset
        } else if walk.motion == WordMotion::Previous {
            let oldest = max_attach_scrollback_for(view, pane);
            scrollback.offset.saturating_add(step).min(oldest)
        } else {
            scrollback.offset.saturating_sub(step)
        };
        if offset == scrollback.offset {
            place(view, pane, base, walk.stop());
            continue;
        }
        view.request_scroll_offset(pane, offset);
        moves.walk = Some((walk, scrollback.offset));
        view.word_moves = Some(moves);
        return true;
    }
    false
}

fn place(view: &mut AttachViewState, pane: Uuid, base: ScrollbackViewportBase, at: Position) {
    let Some((width, height)) = attach_pane_inner_size(view, pane) else {
        return;
    };
    let Some(scrollback) = view.scrollback_for_mut(pane) else {
        return;
    };
    let row = usize::try_from(at.0.saturating_sub(base.top_line())).unwrap_or(usize::MAX);
    scrollback.cursor.row = row.min(height.saturating_sub(1));
    scrollback.cursor.col = at.1.min(width.saturating_sub(1));
    view.dirty
        .mark_pane_dirty(pane, AttachDirtySource::Selection);
}

/// Begin the selections still waiting where the cursor is now.
fn select(view: &mut AttachViewState, moves: &WordMoves, now: Instant) {
    for next in &moves.waiting {
        if let Move::Select(shape) = next {
            toggle_attach_selection(view, *shape, now);
        }
    }
}

/// Leave the view of `pane` and its cursor where they are.
pub(super) fn halt(view: &mut AttachViewState, pane: Uuid) -> Option<WordMoves> {
    yield_view(view, pane);
    view.word_moves.take_if(|moves| moves.pane == pane)
}

/// The user moves the view of `pane` or its cursor another way: it goes on from where it is.
pub(super) fn yield_cursor(view: &mut AttachViewState, pane: Uuid, now: Instant) {
    if let Some(moves) = halt(view, pane)
        && view.focused_pane_id() == Some(pane)
    {
        select(view, &moves, now);
    }
}

/// Whether a selection of `pane` waits for the cursor to get somewhere.
pub(super) fn selecting(view: &AttachViewState, pane: Uuid) -> bool {
    view.word_moves.as_ref().is_some_and(|moves| {
        moves.pane == pane
            && moves
                .waiting
                .iter()
                .any(|next| matches!(next, Move::Select(_)))
    })
}

/// Whether the cursor of `pane` is still on its way.
pub(super) fn under_way(view: &AttachViewState, pane: Uuid) -> bool {
    view.word_moves
        .as_ref()
        .is_some_and(|moves| moves.pane == pane)
}

#[cfg(test)]
#[path = "word_motion/tests.rs"]
mod tests;
