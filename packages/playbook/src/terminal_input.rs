//! The terminal events and screen text a playbook's attach works with.
use bmux_error::{Context as _, Result};
use bmux_keyboard::{KeyCode as BmuxKeyCode, KeyStroke};
use bmux_terminal::event::{
    Event as TermEvent, KeyCode as TermKeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers,
};

/// The terminal input event a terminal's reader yields for `event`, after
/// decoding the SGR mouse report (`ESC [ < b ; x ; y M/m`) it received.
/// # Errors
/// A press, release or drag without a button.
pub fn terminal_event_from_mouse(event: crate::host::MouseEvent) -> Result<TermEvent> {
    use crate::host::{MouseButton, MousePhase};
    use bmux_terminal::event::{
        MouseButton as TermMouseButton, MouseEvent as TermMouseEvent, MouseEventKind,
    };

    let button = || -> Result<TermMouseButton> {
        Ok(
            match event
                .button
                .context("terminal-event phase down, up and drag need a button")?
            {
                MouseButton::Left => TermMouseButton::Left,
                MouseButton::Right => TermMouseButton::Right,
                MouseButton::Middle => TermMouseButton::Middle,
            },
        )
    };
    let kind = match event.phase {
        MousePhase::Down => MouseEventKind::Down(button()?),
        MousePhase::Up => MouseEventKind::Up(button()?),
        MousePhase::Drag => MouseEventKind::Drag(button()?),
        MousePhase::Move => MouseEventKind::Moved,
        MousePhase::ScrollUp => MouseEventKind::ScrollUp,
        MousePhase::ScrollDown => MouseEventKind::ScrollDown,
        MousePhase::ScrollLeft => MouseEventKind::ScrollLeft,
        MousePhase::ScrollRight => MouseEventKind::ScrollRight,
    };
    Ok(TermEvent::Mouse(TermMouseEvent {
        kind,
        column: event.col,
        row: event.row,
        modifiers: KeyModifiers::NONE,
    }))
}

/// The terminal event a terminal's reader yields for `stroke`.
#[must_use]
pub fn terminal_event_from_stroke(stroke: KeyStroke) -> TermEvent {
    let key_code = match stroke.key {
        BmuxKeyCode::Char(c) => TermKeyCode::Char(c),
        BmuxKeyCode::Enter => TermKeyCode::Enter,
        BmuxKeyCode::Tab => TermKeyCode::Tab,
        BmuxKeyCode::Backspace => TermKeyCode::Backspace,
        BmuxKeyCode::Delete => TermKeyCode::Delete,
        BmuxKeyCode::Escape => TermKeyCode::Esc,
        BmuxKeyCode::Space => TermKeyCode::Char(' '),
        BmuxKeyCode::Up => TermKeyCode::Up,
        BmuxKeyCode::Down => TermKeyCode::Down,
        BmuxKeyCode::Left => TermKeyCode::Left,
        BmuxKeyCode::Right => TermKeyCode::Right,
        BmuxKeyCode::Home => TermKeyCode::Home,
        BmuxKeyCode::End => TermKeyCode::End,
        BmuxKeyCode::PageUp => TermKeyCode::PageUp,
        BmuxKeyCode::PageDown => TermKeyCode::PageDown,
        BmuxKeyCode::Insert => TermKeyCode::Insert,
        BmuxKeyCode::F(value) => TermKeyCode::F(value),
    };

    let mut modifiers = KeyModifiers::NONE;
    if stroke.modifiers.ctrl {
        modifiers |= KeyModifiers::CONTROL;
    }
    if stroke.modifiers.alt {
        modifiers |= KeyModifiers::ALT;
    }
    if stroke.modifiers.shift {
        modifiers |= KeyModifiers::SHIFT;
    }
    if stroke.modifiers.super_key {
        modifiers |= KeyModifiers::SUPER;
    }
    if stroke.modifiers.hyper {
        modifiers |= KeyModifiers::HYPER;
    }
    if stroke.modifiers.meta {
        modifiers |= KeyModifiers::META;
    }

    TermEvent::Key(KeyEvent {
        code: key_code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
        alternates: bmux_terminal::event::KeyAlternates::default(),
    })
}

/// The text of the first `rows` rows of `grid`.
#[must_use]
pub fn terminal_grid_to_text(grid: &bmux_terminal_grid::TerminalGrid, rows: usize) -> String {
    terminal_grid_rows_to_text(grid.display_rows(0, rows))
}

pub(crate) fn terminal_grid_rows_to_text(rows: Vec<bmux_terminal_grid::PhysicalRow>) -> String {
    let mut lines = rows
        .into_iter()
        .map(|row| {
            let mut line = String::new();
            for cell in row.cells() {
                if !cell.is_wide_continuation() {
                    line.push_str(cell.text());
                }
            }
            line.trim_end().to_string()
        })
        .collect::<Vec<_>>();

    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }

    lines.join("\n")
}
