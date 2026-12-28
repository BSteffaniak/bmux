//! What a pane shows while its worker's screen is not there.

use crate::provider_reason;
use crate::workers::Down;
use bmux_client::AttachSessionError;
use bmux_terminal_grid::{
    Cell, GridLimits, PhysicalRow, ReplicaCursor, TerminalGrid, TerminalGridStream,
};
use std::fmt::Write as _;

/// A text shown in place of a pane's screen, at the pane's size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    text: String,
    size: (u16, u16),
}

/// What there is to say about a pane whose screen is not there.
pub struct PaneNotice<'a> {
    pub machine: &'a str,
    pub pane: Option<&'a str>,
    /// Why its machine is down; `None` while it is only waited for.
    pub down: Option<&'a Down>,
    /// How many inputs were refused.
    pub refused: usize,
    /// An input was on its way when the machine went down.
    pub unconfirmed: bool,
}

impl Notice {
    /// `text` as a terminal is sent it, on a screen of `size` (columns, rows).
    pub const fn new(text: String, size: (u16, u16)) -> Self {
        Self { text, size }
    }

    /// An empty screen without a cursor, while it is too early to say anything.
    pub fn empty(size: (u16, u16)) -> Self {
        Self::new("\x1b[?25l".to_string(), size)
    }

    /// The notice for a pane whose worker is not followed. It says what this viewer sees: that a
    /// machine does not answer is no word about the program that runs there.
    pub fn of_pane(pane: &PaneNotice<'_>, size: (u16, u16)) -> Self {
        let machine = plain(pane.machine);
        let name = plain(pane.pane.unwrap_or("unnamed"));
        // The cursor would show where typing goes, and it goes nowhere.
        let mut text = String::from("\x1b[?25l\r\n");
        match pane.down {
            None => {
                let _ = write!(text, "  waiting for {machine}\r\n");
            }
            Some(Down::Unreachable { reason }) => {
                let _ = write!(
                    text,
                    "  \x1b[1m{machine} is unreachable\x1b[0m\r\n\r\n  \
                     Pane {name} may still be running there.\r\n  \
                     It is shown again once {machine} answers.\r\n\r\n  \
                     \x1b[2m{}\x1b[0m\r\n",
                    plain(reason)
                );
            }
            Some(Down::Refused { reason }) => {
                let _ = write!(
                    text,
                    "  \x1b[1m{machine} cannot show pane {name}\x1b[0m\r\n\r\n  \
                     It is asked again until it can.\r\n\r\n  \
                     \x1b[2m{}\x1b[0m\r\n",
                    plain(reason)
                );
            }
        }
        if pane.unconfirmed {
            text.push_str("\r\n  Input may not have arrived.\r\n");
        }
        if pane.refused > 0 {
            let _ = write!(
                text,
                "\r\n  \x1b[7m Input refused: {} \x1b[0m\r\n  \
                 It is not kept and not sent later.\r\n",
                pane.refused
            );
        }
        Self::new(text, size)
    }

    /// The reset frame that brings a renderer's replica to this notice, and the epoch it leaves
    /// the replica at.
    ///
    /// # Errors
    /// The size is not one a grid can have.
    pub fn frame(&self) -> Result<(Vec<u8>, u64), AttachSessionError> {
        let (columns, rows) = self.size;
        let mut grid = TerminalGridStream::new(columns, rows, GridLimits::default())
            .map_err(|error| provider_reason(format!("status grid failed: {error}")))?;
        grid.process(self.text.as_bytes());
        let mut frame = Vec::new();
        let next = grid
            .grid_mut()
            .write_frame_since(ReplicaCursor::default(), 0, &mut frame)
            .next;
        Ok((frame, next.epoch))
    }
}

/// A pane's screen with a mark over its last line, as a renderer's replica holds it. The program
/// does not know of the mark, so the cursor and the modes stay its own.
pub struct MarkedScreen {
    grid: TerminalGridStream,
    mark: String,
    drawn: (u16, u16),
    /// The marked row, and what it holds.
    row: usize,
    cells: Vec<Cell>,
    /// Where `grid` is as a replica of the screen without the mark.
    screen: ReplicaCursor,
    /// Where the renderer's replica of `grid` is.
    renderer: ReplicaCursor,
}

impl MarkedScreen {
    /// `screen` with `mark`, drawn at `drawn` (columns, rows), with the reset frame that brings a
    /// renderer's replica to it and the epoch that leaves the replica at.
    ///
    /// # Errors
    /// The screen's frame does not apply to a new grid.
    pub fn new(
        screen: &mut TerminalGrid,
        mark: &str,
        drawn: (u16, u16),
    ) -> Result<(Self, Vec<u8>, u64), AttachSessionError> {
        let failed =
            |error: &dyn std::fmt::Display| provider_reason(format!("mark failed: {error}"));
        let mut whole = Vec::new();
        screen.write_frame_since(ReplicaCursor::default(), 0, &mut whole);
        let mut grid =
            TerminalGridStream::new(1, 1, GridLimits::default()).map_err(|error| failed(&error))?;
        let mut at = ReplicaCursor::default();
        grid.grid_mut()
            .apply_frame(&whole, &mut at)
            .map_err(|error| failed(&error))?;
        let columns = grid.grid().width().min(usize::from(drawn.0));
        let row = grid.grid().height().min(usize::from(drawn.1)).max(1);
        let text = mark.chars().take(columns).collect::<String>();
        grid.process(format!("\x1b7\x1b[?6l\x1b[{row}H\x1b[0;7m{text}\x1b8").as_bytes());
        let mut frame = Vec::new();
        let renderer = grid
            .grid_mut()
            .write_frame_since(ReplicaCursor::default(), 0, &mut frame)
            .next;
        let mut marked = Self {
            grid,
            mark: mark.to_string(),
            drawn,
            row: row - 1,
            cells: Vec::new(),
            screen: at,
            renderer,
        };
        marked.cells = marked.marked_row().to_vec();
        Ok((marked, frame, renderer.epoch))
    }

    /// The frame that brings the renderer's replica level with `screen` now, and the epoch it
    /// leaves the replica at. `None` when the replica must get the whole screen: the mark is
    /// another, its row was written or moved, or the screen has another size than it is drawn at.
    /// So it must for a style that is new: the mark's own took the number it would have here.
    pub fn follow(
        &mut self,
        screen: &mut TerminalGrid,
        mark: &str,
        drawn: (u16, u16),
    ) -> Option<(Vec<u8>, u64)> {
        let as_drawn =
            (screen.width(), screen.height()) == (usize::from(drawn.0), usize::from(drawn.1));
        if self.mark != mark || self.drawn != drawn || !as_drawn {
            return None;
        }
        let mut frame = Vec::new();
        let changes = screen.write_frame_since(self.screen, 0, &mut frame);
        if changes.reset || changes.styles > 0 {
            return None;
        }
        self.grid
            .grid_mut()
            .apply_frame(&frame, &mut self.screen)
            .ok()?;
        if self.marked_row() != self.cells {
            return None;
        }
        self.renderer = self
            .grid
            .grid_mut()
            .write_frame_since(self.renderer, 0, &mut frame)
            .next;
        Some((frame, self.renderer.epoch))
    }

    fn marked_row(&self) -> &[Cell] {
        self.grid
            .grid()
            .viewport_row_ref(self.row)
            .map_or(&[], PhysicalRow::cells)
    }
}

/// `text` on one line of bounded length and without control characters: names and reasons come
/// from other machines.
fn plain(text: &str) -> String {
    const MAX_CHARS: usize = 200;
    text.chars()
        .take(MAX_CHARS)
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}
