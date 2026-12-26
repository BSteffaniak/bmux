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
/// and is filtered out, as legacy terminals report none. A press or repeat of a
/// key without an encoding still counts as a key, with no bytes: it can be bound.
fn key_event_to_input_event(
    key: &TermKeyEvent,
    enhanced: bool,
    modes: KeyEncodingModes,
    keyboard_flags: u8,
) -> Option<InputEvent> {
    let Some(stroke) = key_event_to_stroke(key) else {
        // Media keys and modifiers alone bind nothing: they reach the pane only when its
        // program asked for them (kitty keyboard flags).
        return functional_key_bytes(key, enhanced, modes, keyboard_flags)
            .filter(|raw| !raw.is_empty())
            .map(InputEvent::RawBytes);
    };
    let raw = match functional_key_bytes(key, enhanced, modes, keyboard_flags) {
        Some(raw) => raw,
        None => match key_event_to_bytes(key, enhanced, modes, keyboard_flags) {
            Some(raw) => raw,
            None if key.kind == KeyEventKind::Release => return None,
            None => Vec::new(),
        },
    };
    Some(InputEvent::Key(DecodedStroke {
        kind: key.kind,
        stroke,
        unshifted: key.alternates.unshifted,
        us_stroke: key.alternates.us_stroke(stroke),
        raw,
        release: (key.kind != KeyEventKind::Release)
            .then(|| release_bytes(key, enhanced, modes, keyboard_flags))
            .flatten(),
    }))
}

/// The bytes releasing `key` sends, for a pane that asked for releases.
pub(super) fn release_bytes(
    key: &TermKeyEvent,
    enhanced: bool,
    modes: KeyEncodingModes,
    keyboard_flags: u8,
) -> Option<Vec<u8>> {
    if keyboard_flags & bmux_keyboard::encode::flags::REPORT_EVENT_TYPES == 0 {
        return None;
    }
    let release = TermKeyEvent {
        kind: KeyEventKind::Release,
        ..*key
    };
    functional_key_bytes(&release, enhanced, modes, keyboard_flags)
        .or_else(|| key_event_to_bytes(&release, enhanced, modes, keyboard_flags))
        .filter(|bytes| !bytes.is_empty())
}

/// The bytes of a keypad, media or lone modifier key, which encode differently from the
/// main-block keys (`bmux_keyboard::functional`); `None` for any other key. A keypad key
/// still binds as the key it types (keypad `1` as `1`).
fn functional_key_bytes(
    key: &TermKeyEvent,
    enhanced: bool,
    modes: KeyEncodingModes,
    keyboard_flags: u8,
) -> Option<Vec<u8>> {
    use bmux_keyboard::functional::{
        KeypadKey, MediaKey, ModifierKey, encode_keypad, encode_media, encode_modifier,
    };
    use bmux_terminal::event::{KeyCode, KeyEventState, MediaKeyCode, ModifierKeyCode};
    let kind = match key.kind {
        KeyEventKind::Press => StrokeEventKind::Press,
        KeyEventKind::Repeat => StrokeEventKind::Repeat,
        KeyEventKind::Release => StrokeEventKind::Release,
    };
    let modifiers = stroke_modifiers(key.modifiers);
    match key.code {
        KeyCode::Media(media) => {
            let media = match media {
                MediaKeyCode::Play => MediaKey::Play,
                MediaKeyCode::Pause => MediaKey::Pause,
                MediaKeyCode::PlayPause => MediaKey::PlayPause,
                MediaKeyCode::Reverse => MediaKey::Reverse,
                MediaKeyCode::Stop => MediaKey::Stop,
                MediaKeyCode::FastForward => MediaKey::FastForward,
                MediaKeyCode::Rewind => MediaKey::Rewind,
                MediaKeyCode::TrackNext => MediaKey::TrackNext,
                MediaKeyCode::TrackPrevious => MediaKey::TrackPrevious,
                MediaKeyCode::Record => MediaKey::Record,
                MediaKeyCode::LowerVolume => MediaKey::LowerVolume,
                MediaKeyCode::RaiseVolume => MediaKey::RaiseVolume,
                MediaKeyCode::MuteVolume => MediaKey::MuteVolume,
            };
            return Some(encode_media(media, modifiers, kind, keyboard_flags).unwrap_or_default());
        }
        KeyCode::Modifier(modifier) => {
            let modifier = match modifier {
                ModifierKeyCode::LeftShift => ModifierKey::LeftShift,
                ModifierKeyCode::LeftControl => ModifierKey::LeftControl,
                ModifierKeyCode::LeftAlt => ModifierKey::LeftAlt,
                ModifierKeyCode::LeftSuper => ModifierKey::LeftSuper,
                ModifierKeyCode::LeftHyper => ModifierKey::LeftHyper,
                ModifierKeyCode::LeftMeta => ModifierKey::LeftMeta,
                ModifierKeyCode::RightShift => ModifierKey::RightShift,
                ModifierKeyCode::RightControl => ModifierKey::RightControl,
                ModifierKeyCode::RightAlt => ModifierKey::RightAlt,
                ModifierKeyCode::RightSuper => ModifierKey::RightSuper,
                ModifierKeyCode::RightHyper => ModifierKey::RightHyper,
                ModifierKeyCode::RightMeta => ModifierKey::RightMeta,
                ModifierKeyCode::IsoLevel3Shift => ModifierKey::IsoLevel3Shift,
                ModifierKeyCode::IsoLevel5Shift => ModifierKey::IsoLevel5Shift,
            };
            return Some(
                encode_modifier(modifier, modifiers, kind, keyboard_flags).unwrap_or_default(),
            );
        }
        _ => {}
    }
    if !key.state.contains(KeyEventState::KEYPAD) {
        return None;
    }
    let keypad = match key.code {
        KeyCode::Char(character) => KeypadKey::from_char(character)?,
        KeyCode::Enter => KeypadKey::Enter,
        KeyCode::Left => KeypadKey::Left,
        KeyCode::Right => KeypadKey::Right,
        KeyCode::Up => KeypadKey::Up,
        KeyCode::Down => KeypadKey::Down,
        KeyCode::PageUp => KeypadKey::PageUp,
        KeyCode::PageDown => KeypadKey::PageDown,
        KeyCode::Home => KeypadKey::Home,
        KeyCode::End => KeypadKey::End,
        KeyCode::Insert => KeypadKey::Insert,
        KeyCode::Delete => KeypadKey::Delete,
        KeyCode::KeypadBegin => KeypadKey::Begin,
        _ => return None,
    };
    Some(
        encode_keypad(keypad, modifiers, kind, enhanced, modes, keyboard_flags).unwrap_or_default(),
    )
}

/// `modifiers` as the keyboard encoder names them.
const fn stroke_modifiers(
    modifiers: bmux_terminal::event::KeyModifiers,
) -> bmux_keyboard::Modifiers {
    use bmux_terminal::event::KeyModifiers;
    bmux_keyboard::Modifiers {
        ctrl: modifiers.contains(KeyModifiers::CONTROL),
        alt: modifiers.contains(KeyModifiers::ALT),
        shift: modifiers.contains(KeyModifiers::SHIFT),
        super_key: modifiers.contains(KeyModifiers::SUPER),
        hyper: modifiers.contains(KeyModifiers::HYPER),
        meta: modifiers.contains(KeyModifiers::META),
    }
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
    encode_key_event(
        &stroke,
        key.alternates,
        kind,
        enhanced,
        modes,
        keyboard_flags,
    )
}
