//! What DECSC saves of the cursor, kept once for each screen as xterm does: a program that saves
//! its cursor on the alternate screen leaves the one mode 1049 saved for the shell alone.

use super::{Cursor, GridMode, clamp_cursor_to_dimensions};
use crate::CharacterState;
use crate::style::Style;

/// One screen's saved cursor (DECSC, `CSI s`, modes 1048 and 1049), with the state DECRC brings
/// back with it. The default is what DECRC restores while nothing was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// These independently saved DEC flags are not mutually exclusive states.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct SavedCursor {
    /// Whether mode 1048 is reported set: the program saved a cursor, and did not restore it by
    /// resetting that mode.
    pub(crate) saved: bool,
    pub(crate) row: usize,
    pub(crate) col: usize,
    pub(crate) pending_wrap: bool,
    pub(crate) characters: CharacterState,
    pub(crate) style: Style,
    pub(crate) origin_mode: bool,
    pub(crate) autowrap: bool,
}

impl Default for SavedCursor {
    fn default() -> Self {
        Self {
            saved: false,
            row: 0,
            col: 0,
            pending_wrap: false,
            characters: CharacterState::default(),
            style: Style::default(),
            origin_mode: false,
            autowrap: true,
        }
    }
}

impl SavedCursor {
    /// The saved position. DECSC does not save visibility, so the cursor is a hidden one.
    pub(crate) const fn position(&self) -> Cursor {
        Cursor {
            row: self.row,
            col: self.col,
            visible: false,
        }
    }

    /// Follow a resize of the screen from `old_width` to `width` by `height`, `position` being
    /// where the saved position went.
    ///
    /// A pending wrap keeps the cursor on the character it follows: a wider screen has the
    /// column after it, and a narrower one moved the character.
    pub(super) fn resize(
        &mut self,
        position: Cursor,
        old_width: usize,
        width: usize,
        height: usize,
    ) {
        let position = clamp_cursor_to_dimensions(position, width, height);
        (self.row, self.col) = (position.row, position.col);
        if self.pending_wrap && width > old_width && self.col + 1 < width {
            self.col += 1;
            self.pending_wrap = false;
        } else if width < old_width {
            self.pending_wrap = false;
        }
    }
}

/// Each screen's saved cursor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SavedCursors {
    /// The main screen's, which mode 1049 also saves on entry and restores on leaving.
    pub(crate) main: SavedCursor,
    pub(crate) alternate: SavedCursor,
}

impl SavedCursors {
    pub(crate) const fn of(&self, mode: GridMode) -> &SavedCursor {
        match mode {
            GridMode::Main => &self.main,
            GridMode::Alternate => &self.alternate,
        }
    }

    pub(crate) const fn of_mut(&mut self, mode: GridMode) -> &mut SavedCursor {
        match mode {
            GridMode::Main => &mut self.main,
            GridMode::Alternate => &mut self.alternate,
        }
    }
}
