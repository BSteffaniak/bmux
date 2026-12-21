//! Commands on the focused panel, and keys that run them.

use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};

use super::PanelLayout;
use super::spec::{Direction, PanelMode, PanelRefusal};
use crate::panel_group::PanelGroupAxis;

/// A command on the focused panel, from a key, a menu or a control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PanelCommand {
    /// Focus the next panel in tree order.
    FocusNext,
    /// Focus the previous panel in tree order.
    FocusPrevious,
    /// Focus the nearest panel that way.
    Focus(Direction),
    /// Swap the focused panel with the nearest panel that way.
    Move(Direction),
    /// Grow the focused panel by `cells` along `axis` (its group's axis when `None`).
    Grow(Option<PanelGroupAxis>, u16),
    /// Shrink the focused panel by `cells` along `axis` (its group's axis when `None`).
    Shrink(Option<PanelGroupAxis>, u16),
    /// Give the focused panel its default size.
    ResetSize,
    /// Restore the default layout.
    ResetLayout,
    /// Maximize the focused panel, or restore it.
    ToggleMaximize,
    /// Restore the layout when a panel is maximized (or leave [`PanelMode::Zoom`]).
    RestoreMaximized,
    /// Minimize the focused panel, or restore it.
    ToggleMinimize,
    /// Close the focused panel.
    Close,
    /// Show the next tab of the focused stack.
    NextTab,
    /// Show the previous tab of the focused stack.
    PreviousTab,
}

impl PanelCommand {
    /// A short label for menus and key hints.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::FocusNext => "next panel",
            Self::FocusPrevious => "previous panel",
            Self::Focus(Direction::Left) => "focus left",
            Self::Focus(Direction::Right) => "focus right",
            Self::Focus(Direction::Up) => "focus up",
            Self::Focus(Direction::Down) => "focus down",
            Self::Move(Direction::Left) => "move left",
            Self::Move(Direction::Right) => "move right",
            Self::Move(Direction::Up) => "move up",
            Self::Move(Direction::Down) => "move down",
            Self::Grow(Some(PanelGroupAxis::Horizontal), _) => "wider",
            Self::Grow(Some(PanelGroupAxis::Vertical), _) => "taller",
            Self::Grow(None, _) => "grow",
            Self::Shrink(Some(PanelGroupAxis::Horizontal), _) => "narrower",
            Self::Shrink(Some(PanelGroupAxis::Vertical), _) => "shorter",
            Self::Shrink(None, _) => "shrink",
            Self::ResetSize => "reset size",
            Self::ResetLayout => "reset layout",
            Self::ToggleMaximize => "maximize",
            Self::RestoreMaximized => "restore",
            Self::ToggleMinimize => "minimize",
            Self::Close => "close",
            Self::NextTab => "next tab",
            Self::PreviousTab => "previous tab",
        }
    }
}

impl<K: Ord + Clone> PanelLayout<K> {
    /// Run `command` on the focused panel.
    ///
    /// # Errors
    ///
    /// The command's refusal: nothing focused, or the operation refused.
    pub fn command(&mut self, command: PanelCommand) -> Result<(), PanelRefusal> {
        match command {
            PanelCommand::FocusNext => return self.focus_next(true),
            PanelCommand::FocusPrevious => return self.focus_next(false),
            PanelCommand::Focus(direction) => return self.focus_direction(direction),
            PanelCommand::ResetLayout => {
                self.reset();
                return Ok(());
            }
            PanelCommand::RestoreMaximized => {
                return if self.restore_maximized() {
                    Ok(())
                } else if self.mode == PanelMode::Zoom {
                    self.set_mode(PanelMode::Normal);
                    Ok(())
                } else {
                    Err(PanelRefusal::Unchanged)
                };
            }
            _ => {}
        }
        let focused = self.focus.clone().ok_or(PanelRefusal::Hidden)?;
        match command {
            PanelCommand::Move(direction) => self.move_direction(&focused, direction),
            PanelCommand::Grow(axis, cells) => self.resize(&focused, axis, i32::from(cells.max(1))),
            PanelCommand::Shrink(axis, cells) => {
                self.resize(&focused, axis, -i32::from(cells.max(1)))
            }
            PanelCommand::ResetSize => self.reset_size(&focused),
            // Shown maximized by the zoom mode: restoring leaves the mode.
            PanelCommand::ToggleMaximize
                if self.mode == PanelMode::Zoom && self.maximized() != Some(&focused) =>
            {
                self.set_mode(PanelMode::Normal);
                Ok(())
            }
            PanelCommand::ToggleMaximize => self.toggle_maximize(&focused).map(|_| ()),
            PanelCommand::ToggleMinimize => self.toggle_minimize(&focused).map(|_| ()),
            PanelCommand::Close => self.close(&focused),
            PanelCommand::NextTab => self.cycle_tab(&focused, true),
            PanelCommand::PreviousTab => self.cycle_tab(&focused, false),
            PanelCommand::FocusNext
            | PanelCommand::FocusPrevious
            | PanelCommand::Focus(_)
            | PanelCommand::ResetLayout
            | PanelCommand::RestoreMaximized => Ok(()),
        }
    }
}

/// Keys that run [`PanelCommand`]s: single strokes or sequences after a prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelKeymap {
    bindings: Vec<(Vec<KeyStroke>, PanelCommand)>,
}

/// What a key did in a [`PanelKeymap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeymapOutcome {
    /// Not a panel key; the pending sequence (if any) was dropped.
    Ignored,
    /// The start of a sequence; the next key completes it.
    Pending,
    /// A sequence completed with this command.
    Command(PanelCommand),
}

const fn ctrl(key: KeyCode) -> KeyStroke {
    KeyStroke::with_modifiers(
        key,
        Modifiers {
            ctrl: true,
            alt: false,
            shift: false,
            super_key: false,
            hyper: false,
            meta: false,
        },
    )
}

const fn key(code: KeyCode) -> KeyStroke {
    KeyStroke::simple(code)
}

impl Default for PanelKeymap {
    /// Vim-like window keys after `ctrl+w`: `h` `j` `k` `l` (or arrows) focus, `w`/`W` next
    /// and previous, `H` `J` `K` `L` move, `<` `>` narrower and wider, `-` `+` shorter and
    /// taller, `=` reset size, `R` reset layout, `z` or `o` maximize, `m` minimize, `c` or
    /// `q` close, `t`/`T` next and previous tab; and `esc` restores a maximized panel.
    fn default() -> Self {
        let prefix = ctrl(KeyCode::Char('w'));
        let after = |code, command| (vec![prefix, key(code)], command);
        let mut bindings = vec![
            after(KeyCode::Char('h'), PanelCommand::Focus(Direction::Left)),
            after(KeyCode::Char('j'), PanelCommand::Focus(Direction::Down)),
            after(KeyCode::Char('k'), PanelCommand::Focus(Direction::Up)),
            after(KeyCode::Char('l'), PanelCommand::Focus(Direction::Right)),
            after(KeyCode::Left, PanelCommand::Focus(Direction::Left)),
            after(KeyCode::Down, PanelCommand::Focus(Direction::Down)),
            after(KeyCode::Up, PanelCommand::Focus(Direction::Up)),
            after(KeyCode::Right, PanelCommand::Focus(Direction::Right)),
            after(KeyCode::Char('w'), PanelCommand::FocusNext),
            after(KeyCode::Char('W'), PanelCommand::FocusPrevious),
            after(KeyCode::Char('H'), PanelCommand::Move(Direction::Left)),
            after(KeyCode::Char('J'), PanelCommand::Move(Direction::Down)),
            after(KeyCode::Char('K'), PanelCommand::Move(Direction::Up)),
            after(KeyCode::Char('L'), PanelCommand::Move(Direction::Right)),
            after(
                KeyCode::Char('>'),
                PanelCommand::Grow(Some(PanelGroupAxis::Horizontal), 2),
            ),
            after(
                KeyCode::Char('<'),
                PanelCommand::Shrink(Some(PanelGroupAxis::Horizontal), 2),
            ),
            after(
                KeyCode::Char('+'),
                PanelCommand::Grow(Some(PanelGroupAxis::Vertical), 1),
            ),
            after(
                KeyCode::Char('-'),
                PanelCommand::Shrink(Some(PanelGroupAxis::Vertical), 1),
            ),
            after(KeyCode::Char('='), PanelCommand::ResetSize),
            after(KeyCode::Char('R'), PanelCommand::ResetLayout),
            after(KeyCode::Char('z'), PanelCommand::ToggleMaximize),
            after(KeyCode::Char('o'), PanelCommand::ToggleMaximize),
            after(KeyCode::Char('m'), PanelCommand::ToggleMinimize),
            after(KeyCode::Char('c'), PanelCommand::Close),
            after(KeyCode::Char('q'), PanelCommand::Close),
            after(KeyCode::Char('t'), PanelCommand::NextTab),
            after(KeyCode::Char('T'), PanelCommand::PreviousTab),
        ];
        bindings.push((vec![key(KeyCode::Escape)], PanelCommand::RestoreMaximized));
        Self { bindings }
    }
}

impl PanelKeymap {
    /// No bindings.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            bindings: Vec::new(),
        }
    }

    /// Bind `keys` (one stroke, or a sequence) to `command`, replacing a binding of the same
    /// keys.
    #[must_use]
    pub fn bind(mut self, keys: Vec<KeyStroke>, command: PanelCommand) -> Self {
        self.bindings.retain(|(bound, _)| *bound != keys);
        self.bindings.push((keys, command));
        self
    }

    /// Remove every binding of `command`.
    #[must_use]
    pub fn unbind(mut self, command: PanelCommand) -> Self {
        self.bindings.retain(|(_, bound)| *bound != command);
        self
    }

    /// Every binding, in order.
    #[must_use]
    pub fn bindings(&self) -> &[(Vec<KeyStroke>, PanelCommand)] {
        &self.bindings
    }

    /// The keys bound to `command`, if any.
    #[must_use]
    pub fn keys_for(&self, command: PanelCommand) -> Option<&[KeyStroke]> {
        self.bindings
            .iter()
            .find(|(_, bound)| *bound == command)
            .map(|(keys, _)| keys.as_slice())
    }

    /// Feed `stroke` after the `pending` strokes of a sequence. `pending` is updated: it
    /// grows while a sequence may continue and is cleared otherwise.
    pub fn feed(&self, pending: &mut Vec<KeyStroke>, stroke: KeyStroke) -> KeymapOutcome {
        pending.push(stroke);
        let mut partial = false;
        for (keys, command) in &self.bindings {
            if keys.len() < pending.len() {
                continue;
            }
            if !keys
                .iter()
                .zip(pending.iter())
                .all(|(bound, pressed)| strokes_match(*bound, *pressed))
            {
                continue;
            }
            if keys.len() == pending.len() {
                pending.clear();
                return KeymapOutcome::Command(*command);
            }
            partial = true;
        }
        if partial {
            KeymapOutcome::Pending
        } else {
            pending.clear();
            KeymapOutcome::Ignored
        }
    }
}

/// Whether a pressed stroke matches a bound one. Characters match by the character typed
/// (shift is part of it) with the same ctrl and alt; other keys match exactly.
fn strokes_match(bound: KeyStroke, pressed: KeyStroke) -> bool {
    let pressed = pressed.typed();
    match bound.key {
        KeyCode::Char(ch) => {
            pressed.key == KeyCode::Char(ch)
                && pressed.modifiers.ctrl == bound.modifiers.ctrl
                && pressed.modifiers.alt == bound.modifiers.alt
        }
        _ => {
            pressed.key == bound.key
                && pressed.modifiers.ctrl == bound.modifiers.ctrl
                && pressed.modifiers.alt == bound.modifiers.alt
                && pressed.modifiers.shift == bound.modifiers.shift
        }
    }
}
