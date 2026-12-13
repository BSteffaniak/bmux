//! Terminal key event adapter.
//!
//! Converts terminal `KeyEvent` types into the bmux-internal `InputEvent`
//! representation, including both the logical `KeyStroke` (for keybind matching)
//! and the raw byte encoding (for PTY forwarding).

use bmux_keyboard::KeyEventKind as StrokeEventKind;
use bmux_keyboard::encode::{KeyEncodingModes, encode_key_event};
use bmux_terminal::event::{Event, KeyEvent as TermKeyEvent, KeyEventKind};
use bmux_terminal::keyboard::key_event_to_stroke;

use super::{DecodedStroke, InputEvent};

/// Convert a terminal [`Event`] into an [`InputEvent`], if applicable.
pub(super) fn terminal_event_to_input_event(
    event: &Event,
    enhanced: bool,
    modes: KeyEncodingModes,
    keyboard_flags: u8,
) -> Option<InputEvent> {
    match event {
        Event::Key(key) => key_event_to_input_event(key, enhanced, modes, keyboard_flags),
        _ => None,
    }
}

/// Convert a terminal [`KeyEvent`] into an [`InputEvent`].
///
/// Produces both the logical `KeyStroke` (for keybind matching) and the raw
/// byte encoding (for PTY forwarding). A release is kept only when the pane
/// asked for releases (kitty keyboard flags); otherwise it encodes to nothing
/// and is filtered out, as legacy terminals report none.
fn key_event_to_input_event(
    key: &TermKeyEvent,
    enhanced: bool,
    modes: KeyEncodingModes,
    keyboard_flags: u8,
) -> Option<InputEvent> {
    let stroke = key_event_to_stroke(key)?;
    let raw = key_event_to_bytes(key, enhanced, modes, keyboard_flags)?;
    Some(InputEvent::Key(DecodedStroke {
        kind: key.kind,
        stroke,
        raw,
    }))
}

/// Encode a terminal `KeyEvent` to raw bytes for PTY forwarding.
///
/// Delegates to `bmux_keyboard::encode::encode_key_event()`: the kitty keyboard
/// encoding the pane asked for when it pushed flags, otherwise exactly the
/// legacy bytes (CSI u only where `enhanced` and a modifier needs it), and no
/// bytes for a release.
fn key_event_to_bytes(
    key: &TermKeyEvent,
    enhanced: bool,
    modes: KeyEncodingModes,
    keyboard_flags: u8,
) -> Option<Vec<u8>> {
    let stroke = key_event_to_stroke(key)?;
    let kind = match key.kind {
        KeyEventKind::Press => StrokeEventKind::Press,
        KeyEventKind::Repeat => StrokeEventKind::Repeat,
        KeyEventKind::Release => StrokeEventKind::Release,
    };
    encode_key_event(&stroke, kind, enhanced, modes, keyboard_flags)
}
