//! What a pane shows while its worker's screen is not there.

use crate::provider_reason;
use crate::workers::Down;
use bmux_client::AttachSessionError;
use bmux_terminal_grid::{GridLimits, ReplicaCursor, TerminalGridStream};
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
            text.push_str("\r\n  The last input may not have arrived.\r\n");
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
