//! Inline terminal ownership without an alternate screen.

use crate::{
    ansi::{write_ansi_inline_frame, write_ansi_inline_frame_diff},
    buffer::Buffer,
    frame::Cursor,
    geometry::Point,
};
use std::io::{self, Write};

/// Owns raw mode and the rows of one inline interaction.
///
/// The cursor is kept immediately below the rendered region, hidden, except while
/// a frame drawn with [`InlineTerminal::draw_with_cursor`] shows it inside the
/// region (a text input's caret); every later draw, clear and finish first puts
/// it back below the region. Drop clears that region and restores cooked input
/// and cursor visibility. Exclusive terminal
/// output is required while this guard exists; do not print through other writers.
/// Frames must leave a spare column and row. After a terminal resize, callers
/// should remeasure before drawing; rows outside the resized screen are not erased.
pub struct InlineTerminal<W: Write> {
    writer: W,
    rows: u16,
    restore_raw: bool,
    previous: Option<Buffer>,
    /// Where the visible cursor sits inside the region, when a frame placed it there.
    shown: Option<Point>,
}

impl<W: Write> InlineTerminal<W> {
    /// Enter an inline interaction, preserving an already-enabled raw mode.
    ///
    /// # Errors
    /// Returns terminal mode or writer errors.
    pub fn enter(mut writer: W) -> io::Result<Self> {
        let restore_raw = !bmux_terminal::terminal::is_raw_mode_enabled()?;
        if restore_raw {
            bmux_terminal::terminal::enable_raw_mode()?;
        }
        if let Err(error) = writer.write_all(if restore_raw {
            b"\x1b[?25l\x1b[?2004h"
        } else {
            b"\x1b[?25l"
        }) {
            if restore_raw {
                let _ = bmux_terminal::terminal::disable_raw_mode();
            }
            return Err(error);
        }
        Ok(Self {
            writer,
            rows: 0,
            restore_raw,
            previous: None,
            shown: None,
        })
    }

    /// Paint a new inline frame using BMUX's full style/Unicode renderer.
    ///
    /// # Errors
    /// Returns terminal size, invalid frame size, or output errors.
    pub fn draw(&mut self, buffer: &Buffer) -> io::Result<()> {
        self.draw_with_cursor(buffer, None)
    }

    /// Paint a new inline frame and show the terminal cursor at `cursor` (a
    /// frame's cursor request, in buffer coordinates) when it is visible and
    /// inside the frame; otherwise the cursor stays hidden below the region.
    ///
    /// # Errors
    /// Returns terminal size, invalid frame size, or output errors.
    pub fn draw_with_cursor(&mut self, buffer: &Buffer, cursor: Option<Cursor>) -> io::Result<()> {
        let (width, height) = bmux_terminal::terminal::size()?;
        if buffer.area().width >= width || buffer.area().height >= height {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "inline frame must leave a spare terminal row and column",
            ));
        }
        let placed = placed_cursor(buffer, cursor);
        let mut update = Vec::new();
        let mut frame = Vec::new();
        if let Some(previous) = &self.previous
            && previous.area() == buffer.area()
        {
            write_ansi_inline_frame_diff(&mut frame, previous, buffer)?;
        } else {
            // Resize/first paint: clear and repaint in the same buffered update,
            // never flush a blank intermediate frame.
            let rows = self.rows.min(height.saturating_sub(1));
            if rows > 0 {
                write!(frame, "\r\x1b[{rows}A")?;
                for _ in 0..rows {
                    frame.write_all(b"\x1b[2K\r\n")?;
                }
                write!(frame, "\x1b[{rows}A\r")?;
            }
            write_ansi_inline_frame(&mut frame, buffer)?;
        }
        if frame.is_empty() && placed == self.shown {
            return Ok(());
        }
        // Frame output starts below the region, so a shown cursor goes back there
        // first, and is placed again after the frame.
        update.extend_from_slice(&cursor_home(self.rows, self.shown));
        update.extend_from_slice(&frame);
        update.extend_from_slice(&cursor_show(buffer.area().height, placed));
        // Synchronized output is ignored by terminals which do not support it;
        // those terminals still benefit from changed-span writes with no clear.
        let mut transaction = Vec::with_capacity(update.len() + 16);
        transaction.extend_from_slice(b"\x1b[?2026h");
        transaction.extend_from_slice(&update);
        transaction.extend_from_slice(b"\x1b[?2026l");
        if let Err(error) = self
            .writer
            .write_all(&transaction)
            .and_then(|()| self.writer.flush())
        {
            self.previous = None;
            // Where the cursor ended up is unknown; assume it is below the region.
            self.shown = None;
            let _ = self.writer.write_all(b"\x1b[?2026l");
            let _ = self.writer.flush();
            return Err(error);
        }
        self.rows = buffer.area().height;
        self.previous = Some(buffer.clone());
        self.shown = placed;
        Ok(())
    }

    /// Clear the owned region and restore modes, reporting cleanup failures.
    /// Drop remains a best-effort fallback for unwinding and early returns.
    ///
    /// # Errors
    /// Returns the first output or terminal mode restoration error after
    /// attempting every cleanup step.
    pub fn finish(&mut self) -> io::Result<()> {
        let cleared = self.clear();
        let cursor = self
            .writer
            .write_all(if self.restore_raw {
                b"\x1b[?2004l\x1b[0m\x1b[?25h"
            } else {
                b"\x1b[0m\x1b[?25h"
            })
            .and_then(|()| self.writer.flush());
        let raw = if self.restore_raw {
            let result = bmux_terminal::terminal::disable_raw_mode();
            if result.is_ok() {
                self.restore_raw = false;
            }
            result
        } else {
            Ok(())
        };
        cleared.and(cursor).and(raw)
    }

    /// Clear owned visible rows and leave the cursor at their beginning.
    ///
    /// # Errors
    /// Returns terminal size or output errors.
    pub fn clear(&mut self) -> io::Result<()> {
        if self.shown.is_some() {
            let home = cursor_home(self.rows, self.shown.take());
            self.writer.write_all(&home)?;
        }
        if self.rows == 0 {
            return self.writer.flush();
        }
        let height = bmux_terminal::terminal::size()?.1;
        let rows = self.rows.min(height.saturating_sub(1));
        if rows > 0 {
            write!(self.writer, "\r\x1b[{rows}A")?;
            for _ in 0..rows {
                self.writer.write_all(b"\x1b[2K\r\n")?;
            }
            write!(self.writer, "\x1b[{rows}A\r")?;
        }
        self.rows = 0;
        self.previous = None;
        self.writer.flush()
    }
}

impl<W: Write> Drop for InlineTerminal<W> {
    fn drop(&mut self) {
        let _ = self.clear();
        let _ = self.writer.write_all(if self.restore_raw {
            b"\x1b[?2004l\x1b[0m\x1b[?25h"
        } else {
            b"\x1b[0m\x1b[?25h"
        });
        let _ = self.writer.flush();
        if self.restore_raw {
            let _ = bmux_terminal::terminal::disable_raw_mode();
        }
    }
}

/// The cell where `cursor` shows the terminal cursor in `buffer`, when it is visible and inside.
fn placed_cursor(buffer: &Buffer, cursor: Option<Cursor>) -> Option<Point> {
    let area = buffer.area();
    cursor
        .filter(|cursor| cursor.visible && area.contains(cursor.position))
        .map(|cursor| Point::new(cursor.position.x - area.x, cursor.position.y - area.y))
}

/// Hide a cursor `shown` inside a region of `rows` rows and move it back below the region.
fn cursor_home(rows: u16, shown: Option<Point>) -> Vec<u8> {
    let Some(shown) = shown else {
        return Vec::new();
    };
    let mut out = b"\x1b[?25l".to_vec();
    let down = rows.saturating_sub(shown.y);
    if down > 0 {
        out.extend_from_slice(format!("\x1b[{down}B").as_bytes());
    }
    out.push(b'\r');
    out
}

/// Move the cursor from below a region of `rows` rows to `placed` in it and show it.
fn cursor_show(rows: u16, placed: Option<Point>) -> Vec<u8> {
    let Some(placed) = placed else {
        return Vec::new();
    };
    let up = rows.saturating_sub(placed.y);
    let mut out = Vec::new();
    if up > 0 {
        out.extend_from_slice(format!("\x1b[{up}A").as_bytes());
    }
    out.extend_from_slice(format!("\x1b[{}G\x1b[?25h", u32::from(placed.x) + 1).as_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Rect;

    #[test]
    fn a_visible_cursor_inside_the_frame_is_placed_relative_to_it() {
        let buffer = Buffer::empty(Rect::new(0, 0, 10, 3));
        assert_eq!(
            placed_cursor(&buffer, Some(Cursor::visible(Point::new(4, 1)))),
            Some(Point::new(4, 1))
        );
        assert_eq!(
            placed_cursor(&buffer, Some(Cursor::hidden(Point::new(4, 1)))),
            None
        );
        assert_eq!(
            placed_cursor(&buffer, Some(Cursor::visible(Point::new(10, 1)))),
            None
        );
        assert_eq!(
            placed_cursor(&buffer, Some(Cursor::visible(Point::new(0, 3)))),
            None
        );
        assert_eq!(placed_cursor(&buffer, None), None);
    }

    #[test]
    fn showing_and_homing_the_cursor_are_inverse_moves() {
        // From below a 3-row region to row 1, column 4, and back.
        assert_eq!(
            cursor_show(3, Some(Point::new(4, 1))),
            b"\x1b[2A\x1b[5G\x1b[?25h"
        );
        assert_eq!(
            cursor_home(3, Some(Point::new(4, 1))),
            b"\x1b[?25l\x1b[2B\r"
        );
        // Row 0 of a one-row region: one row up and down.
        assert_eq!(
            cursor_show(1, Some(Point::new(0, 0))),
            b"\x1b[1A\x1b[1G\x1b[?25h"
        );
        assert_eq!(
            cursor_home(1, Some(Point::new(0, 0))),
            b"\x1b[?25l\x1b[1B\r"
        );
        // Nothing shown: nothing to move.
        assert_eq!(cursor_show(3, None), b"");
        assert_eq!(cursor_home(3, None), b"");
    }
}
