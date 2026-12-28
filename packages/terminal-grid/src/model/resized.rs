//! Where things attached to the text of the main screen (images) go when a grid takes a new size.

use super::{
    Cell, HistorySliceError, LogicalLine, PhysicalRow, TerminalGrid, logical_width,
    projected_pending_row_count, projected_row_count,
};
use std::cell::OnceCell;

/// Maps positions of a grid's retained main screen to where they are once the grid has another
/// size.
///
/// The live lines are laid out once, and the history is counted once, however many positions are
/// mapped: neither is copied. Rows count from the top of the screen, as it is before and after;
/// negative ones are in the history.
#[derive(Debug)]
pub struct ResizedPositions<'a> {
    grid: &'a TerminalGrid,
    width: usize,
    /// The live rows that a resize keeps: not the blank ones under the cursor and all text.
    source: Vec<PhysicalRow>,
    lines: Vec<LogicalLine>,
    /// The first row of each live line at the new width, then their number.
    starts: Vec<usize>,
    /// The first of those rows that is on screen.
    top: usize,
    /// The first row of each history line at the old and the new width, then their numbers.
    history: OnceCell<Vec<(usize, usize)>>,
}

impl TerminalGrid {
    /// Where positions of the main screen go when the grid takes the size `width` x `height`:
    /// made before [`Self::resize`]. `None` for a size without rows or columns.
    #[must_use]
    pub fn resized_positions(&self, width: u16, height: u16) -> Option<ResizedPositions<'_>> {
        if width == 0 || height == 0 {
            return None;
        }
        let (width, height) = (usize::from(width), usize::from(height));
        let mut source = self.main_rows.iter().cloned().collect::<Vec<_>>();
        Self::trim_resize_rows(&mut source, self.main_cursor());
        let lines = Self::logical_lines(self.pending_history_cells.clone(), &source, self.width);
        let mut starts = Vec::with_capacity(lines.len() + 1);
        let mut rows = 0;
        for line in &lines {
            starts.push(rows);
            rows += projected_row_count(&line.cells(), width);
        }
        starts.push(rows);
        Some(ResizedPositions {
            grid: self,
            width,
            source,
            lines,
            starts,
            top: if self.width == width && self.height == height {
                // Nothing moves, whatever is hidden above the screen.
                projected_pending_row_count(&self.pending_history_cells, width)
            } else {
                rows.saturating_sub(height)
            },
            history: OnceCell::new(),
        })
    }
}

impl ResizedPositions<'_> {
    /// Where the position is after the resize, before the history gives up its oldest lines.
    /// `None` for a row that the history no longer has, and for the second half of a wide
    /// character.
    #[must_use]
    pub fn get(&self, row: i64, column: usize) -> Option<(i64, usize)> {
        if column >= self.grid.width {
            return None;
        }
        let pending =
            projected_pending_row_count(&self.grid.pending_history_cells, self.grid.width);
        if self.grid.width == self.width {
            // No line wraps elsewhere: all rows move together.
            let shift = i64::try_from(self.top).ok()? - i64::try_from(pending).ok()?;
            return row.checked_sub(shift).map(|row| (row, column));
        }
        let (row, column) = if let Ok(row) = usize::try_from(row) {
            self.live(row, column)?
        } else {
            let above = usize::try_from(row.unsigned_abs()).ok()?;
            if let Some(row) = pending.checked_sub(above) {
                self.pending(row, column)?
            } else {
                let (row, column) = self.history(above - pending, column)?;
                return Some((row - i64::try_from(self.top).ok()?, column));
            }
        };
        let row = i64::try_from(row).ok()? - i64::try_from(self.top).ok()?;
        Some((row, column))
    }

    /// A row of the screen. Rows count from the first live line here, as in the next one.
    fn live(&self, row: usize, column: usize) -> Option<(usize, usize)> {
        let rows = self.starts.last().copied()?;
        let Some(source) = self.source.get(row) else {
            // Below the cursor and all text, where resizing drops the blank rows: it stays as
            // far below what is left.
            let row = rows + (row - self.source.len()) + column / self.width;
            return Some((row, column % self.width));
        };
        if source
            .cells()
            .get(column)
            .is_some_and(Cell::is_wide_continuation)
        {
            return None;
        }
        let before = &self.source[..row];
        let line = before.iter().filter(|row| !row.wrapped()).count();
        let first = before
            .iter()
            .rposition(|row| !row.wrapped())
            .map_or(0, |end| end + 1);
        let hidden = if line == 0 {
            logical_width(&self.grid.pending_history_cells)
        } else {
            0
        };
        let logical = hidden + (row - first) * self.grid.width + column;
        let cells = self.lines.get(line)?.cells();
        if logical >= logical_width(&cells) {
            // Past the line's text, as a cursor there; not kept on the screen, so that what
            // moves into the history does not come back at the top.
            return Some((
                self.starts[line] + logical / self.width,
                logical % self.width,
            ));
        }
        let (row, column) = at_width(&cells, self.width, logical)?;
        Some((self.starts[line] + row, column))
    }

    /// A row of the part of the first live line that is hidden above the screen.
    fn pending(&self, row: usize, column: usize) -> Option<(usize, usize)> {
        let cells = &self.grid.pending_history_cells;
        let start =
            crate::reflow::logical_column_for_row_retained(cells, self.grid.width, row, false)?;
        let logical = start + column;
        if crate::reflow::row_for_logical_column_retained(cells, self.grid.width, logical, false)?
            != row
        {
            return None;
        }
        at_width(&self.lines.first()?.cells(), self.width, logical)
    }

    /// The row `above` rows over the end of the finished history, as a row over the first live
    /// line.
    fn history(&self, above: usize, column: usize) -> Option<(i64, usize)> {
        let starts = self.history.get_or_init(|| {
            let mut starts = Vec::with_capacity(self.grid.main_history.len() + 1);
            let (mut old, mut new) = (0, 0);
            for line in &self.grid.main_history {
                starts.push((old, new));
                old += line.projected_row_count(self.grid.width);
                new += line.count_rows(self.width);
            }
            starts.push((old, new));
            starts
        });
        let (old_rows, new_rows) = starts.last().copied()?;
        let row = old_rows.checked_sub(above)?;
        let line = starts.partition_point(|(old, _)| *old <= row) - 1;
        let (old, new) = starts[line];
        let (local, column) = self
            .grid
            .main_history
            .get(line)?
            .position_at_width(row - old, column, self.grid.width, self.width, true)
            .ok()?;
        let row = i64::try_from(new + local).ok()? - i64::try_from(new_rows).ok()?;
        Some((row, column))
    }
}

impl LogicalLine {
    /// Where a position of the line at `width` columns is at `new_width`. With `allow_blank`,
    /// columns past its text have positions too.
    ///
    /// # Errors
    ///
    /// Rejects positions inside wide cells and, without `allow_blank`, past the text.
    pub(super) fn position_at_width(
        &self,
        row: usize,
        column: usize,
        width: usize,
        new_width: usize,
        allow_blank: bool,
    ) -> Result<(usize, usize), HistorySliceError> {
        let cells = self.cells();
        let logical = crate::reflow::logical_column_for_row_retained(&cells, width, row, false)
            .and_then(|start| start.checked_add(column))
            .ok_or(HistorySliceError::Unavailable)?;
        if allow_blank && logical >= logical_width(&cells) {
            return Ok((logical / new_width, logical % new_width));
        }
        if crate::reflow::row_for_logical_column_retained(&cells, width, logical, false)
            != Some(row)
        {
            return Err(HistorySliceError::Unavailable);
        }
        at_width(&cells, new_width, logical).ok_or(HistorySliceError::Unavailable)
    }
}

/// The row and column of a line's column when the line is wrapped at `width`.
fn at_width(cells: &[Cell], width: usize, logical: usize) -> Option<(usize, usize)> {
    let row = crate::reflow::row_for_logical_column_retained(cells, width, logical, false)
        .filter(|row| *row < projected_row_count(cells, width))?;
    let start = crate::reflow::logical_column_for_row_retained(cells, width, row, false)?;
    Some((row, logical.checked_sub(start)?))
}
