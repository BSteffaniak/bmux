//! Keys beyond the main block: the numeric keypad, media keys and modifier keys on their own.
//!
//! Legacy terminals send keypad keys as the characters they type, or, in application keypad
//! mode (DECKPAM, `ESC =`), as `SS3` sequences; they send nothing for media keys or modifiers
//! alone. Programs that pushed kitty keyboard flags get the protocol's private-use key numbers
//! for each, so they can tell keypad `1` from `1`, or see Shift pressed on its own.

use crate::encode::{KeyEncodingModes, flags};
use crate::types::{KeyCode, KeyEventKind, KeyStroke, Modifiers};

/// A key on the numeric keypad.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeypadKey {
    /// A digit, `0` to `9`.
    Digit(u8),
    Decimal,
    Divide,
    Multiply,
    Subtract,
    Add,
    Enter,
    Equal,
    Separator,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Insert,
    Delete,
    /// The center key with Num Lock off (`5`).
    Begin,
}

/// A media or volume key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKey {
    Play,
    Pause,
    PlayPause,
    Reverse,
    Stop,
    FastForward,
    Rewind,
    TrackNext,
    TrackPrevious,
    Record,
    LowerVolume,
    RaiseVolume,
    MuteVolume,
}

/// A modifier key pressed or released on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModifierKey {
    LeftShift,
    LeftControl,
    LeftAlt,
    LeftSuper,
    LeftHyper,
    LeftMeta,
    RightShift,
    RightControl,
    RightAlt,
    RightSuper,
    RightHyper,
    RightMeta,
    IsoLevel3Shift,
    IsoLevel5Shift,
}

impl KeypadKey {
    /// The keypad key for `character` typed on it (Num Lock on), if it is one.
    #[must_use]
    pub const fn from_char(character: char) -> Option<Self> {
        Some(match character {
            '0'..='9' => Self::Digit(character as u8 - b'0'),
            '.' => Self::Decimal,
            '/' => Self::Divide,
            '*' => Self::Multiply,
            '-' => Self::Subtract,
            '+' => Self::Add,
            '=' => Self::Equal,
            ',' => Self::Separator,
            _ => return None,
        })
    }

    /// The kitty keyboard protocol's number for this key.
    #[must_use]
    pub const fn kitty_number(self) -> u32 {
        match self {
            Self::Digit(digit) => 57399 + digit as u32,
            Self::Decimal => 57409,
            Self::Divide => 57410,
            Self::Multiply => 57411,
            Self::Subtract => 57412,
            Self::Add => 57413,
            Self::Enter => 57414,
            Self::Equal => 57415,
            Self::Separator => 57416,
            Self::Left => 57417,
            Self::Right => 57418,
            Self::Up => 57419,
            Self::Down => 57420,
            Self::PageUp => 57421,
            Self::PageDown => 57422,
            Self::Home => 57423,
            Self::End => 57424,
            Self::Insert => 57425,
            Self::Delete => 57426,
            Self::Begin => 57427,
        }
    }

    /// The main-block key this keypad key types like, for legacy encoding and bindings.
    #[must_use]
    pub const fn main_key(self) -> KeyCode {
        match self {
            Self::Digit(digit) => KeyCode::Char((b'0' + digit) as char),
            Self::Decimal => KeyCode::Char('.'),
            Self::Divide => KeyCode::Char('/'),
            Self::Multiply => KeyCode::Char('*'),
            Self::Subtract => KeyCode::Char('-'),
            Self::Add => KeyCode::Char('+'),
            Self::Equal => KeyCode::Char('='),
            Self::Separator => KeyCode::Char(','),
            Self::Enter => KeyCode::Enter,
            Self::Left => KeyCode::Left,
            Self::Right => KeyCode::Right,
            Self::Up => KeyCode::Up,
            Self::Down => KeyCode::Down,
            Self::PageUp => KeyCode::PageUp,
            Self::PageDown => KeyCode::PageDown,
            Self::Home => KeyCode::Home,
            Self::End => KeyCode::End,
            Self::Insert => KeyCode::Insert,
            Self::Delete => KeyCode::Delete,
            // Legacy terminals send `CSI E` for it; see [`encode_keypad`].
            Self::Begin => KeyCode::Char('5'),
        }
    }

    /// The final byte of this key's `SS3` sequence in application keypad mode, for the keys
    /// that type characters.
    const fn application_final(self) -> Option<u8> {
        Some(match self {
            Self::Digit(digit) => b'p' + digit,
            Self::Decimal => b'n',
            Self::Divide => b'o',
            Self::Multiply => b'j',
            Self::Subtract => b'm',
            Self::Add => b'k',
            Self::Enter => b'M',
            Self::Equal => b'X',
            Self::Separator => b'l',
            _ => return None,
        })
    }
}

impl MediaKey {
    /// The kitty keyboard protocol's number for this key.
    #[must_use]
    pub const fn kitty_number(self) -> u32 {
        match self {
            Self::Play => 57428,
            Self::Pause => 57429,
            Self::PlayPause => 57430,
            Self::Reverse => 57431,
            Self::Stop => 57432,
            Self::FastForward => 57433,
            Self::Rewind => 57434,
            Self::TrackNext => 57435,
            Self::TrackPrevious => 57436,
            Self::Record => 57437,
            Self::LowerVolume => 57438,
            Self::RaiseVolume => 57439,
            Self::MuteVolume => 57440,
        }
    }
}

impl ModifierKey {
    /// The kitty keyboard protocol's number for this key.
    #[must_use]
    pub const fn kitty_number(self) -> u32 {
        match self {
            Self::LeftShift => 57441,
            Self::LeftControl => 57442,
            Self::LeftAlt => 57443,
            Self::LeftSuper => 57444,
            Self::LeftHyper => 57445,
            Self::LeftMeta => 57446,
            Self::RightShift => 57447,
            Self::RightControl => 57448,
            Self::RightAlt => 57449,
            Self::RightSuper => 57450,
            Self::RightHyper => 57451,
            Self::RightMeta => 57452,
            Self::IsoLevel3Shift => 57453,
            Self::IsoLevel5Shift => 57454,
        }
    }
}

/// `CSI number ; modifiers[:event] u`, leaving out what is the default.
fn kitty_code(number: u32, modifiers: Modifiers, kind: KeyEventKind) -> Vec<u8> {
    use std::fmt::Write as _;
    let modifier = 1
        + u8::from(modifiers.shift)
        + 2 * u8::from(modifiers.alt)
        + 4 * u8::from(modifiers.ctrl)
        + 8 * u8::from(modifiers.super_key)
        + 16 * u8::from(modifiers.hyper)
        + 32 * u8::from(modifiers.meta);
    let event = match kind {
        KeyEventKind::Press => None,
        KeyEventKind::Repeat => Some(2),
        KeyEventKind::Release => Some(3),
    };
    let mut out = format!("\x1b[{number}");
    if modifier != 1 || event.is_some() {
        let _ = write!(out, ";{modifier}");
        if let Some(event) = event {
            let _ = write!(out, ":{event}");
        }
    }
    out.push('u');
    out.into_bytes()
}

/// The kind a program sees: without event reporting it sees presses only (a repeat is a
/// press), and no releases.
const fn reported_kind(kind: KeyEventKind, keyboard_flags: u8) -> Option<KeyEventKind> {
    if keyboard_flags & flags::REPORT_EVENT_TYPES != 0 {
        return Some(kind);
    }
    match kind {
        KeyEventKind::Release => None,
        KeyEventKind::Press | KeyEventKind::Repeat => Some(KeyEventKind::Press),
    }
}

/// The bytes a keypad key sends to a program in `modes` that pushed `keyboard_flags`.
///
/// With kitty flags (`DISAMBIGUATE_ESCAPE_CODES` or more) keypad keys are their own key
/// numbers, except that a key typing text sends that text (its release is still its number)
/// unless the program asked for every key as an escape code. Otherwise, in application keypad mode, the keys that type characters send `SS3`
/// sequences (`SS3 q` for 1) when unmodified, and the others what the main-block key sends;
/// in normal keypad mode every key sends what its main-block twin does.
#[must_use]
pub fn encode_keypad(
    key: KeypadKey,
    modifiers: Modifiers,
    kind: KeyEventKind,
    enhanced: bool,
    modes: KeyEncodingModes,
    keyboard_flags: u8,
) -> Option<Vec<u8>> {
    let kind = reported_kind(kind, keyboard_flags)?;
    if keyboard_flags & (flags::DISAMBIGUATE_ESCAPE_CODES | flags::REPORT_ALL_KEYS_AS_ESCAPE_CODES)
        != 0
    {
        if keyboard_flags & flags::REPORT_ALL_KEYS_AS_ESCAPE_CODES == 0
            && kind != KeyEventKind::Release
            && (Modifiers {
                shift: false,
                ..modifiers
            })
            .is_empty()
            && key.application_final().is_some()
            && let KeyCode::Char(typed) = key.main_key()
        {
            return Some(typed.to_string().into_bytes());
        }
        return Some(kitty_code(key.kitty_number(), modifiers, kind));
    }
    if kind == KeyEventKind::Release {
        return None;
    }
    if modes.application_keypad
        && modifiers.is_empty()
        && let Some(final_byte) = key.application_final()
    {
        return Some(vec![0x1b, b'O', final_byte]);
    }
    if key == KeypadKey::Begin {
        return Some(b"\x1b[E".to_vec());
    }
    let main_key = key.main_key();
    let mut modifiers = modifiers;
    if matches!(main_key, KeyCode::Char(_))
        && !(modifiers.super_key || modifiers.hyper || modifiers.meta)
    {
        // xterm makes control codes of the main block's digits (Ctrl+6), not of the keypad's.
        modifiers.ctrl = false;
    }
    crate::encode::encode_key_with_modes(
        &KeyStroke::with_modifiers(main_key, modifiers),
        enhanced,
        modes,
    )
}

/// The bytes a media key sends: its key number to a program that pushed kitty flags, nothing
/// to any other (legacy terminals have no encoding for them).
#[must_use]
pub fn encode_media(
    key: MediaKey,
    modifiers: Modifiers,
    kind: KeyEventKind,
    keyboard_flags: u8,
) -> Option<Vec<u8>> {
    if keyboard_flags & (flags::DISAMBIGUATE_ESCAPE_CODES | flags::REPORT_ALL_KEYS_AS_ESCAPE_CODES)
        == 0
    {
        return None;
    }
    let kind = reported_kind(kind, keyboard_flags)?;
    Some(kitty_code(key.kitty_number(), modifiers, kind))
}

/// The bytes a modifier key pressed or released on its own sends: its key number to a program
/// that asked for every key as an escape code (`REPORT_ALL_KEYS_AS_ESCAPE_CODES`), nothing to
/// any other.
#[must_use]
pub fn encode_modifier(
    key: ModifierKey,
    modifiers: Modifiers,
    kind: KeyEventKind,
    keyboard_flags: u8,
) -> Option<Vec<u8>> {
    if keyboard_flags & flags::REPORT_ALL_KEYS_AS_ESCAPE_CODES == 0 {
        return None;
    }
    let kind = reported_kind(kind, keyboard_flags)?;
    Some(kitty_code(key.kitty_number(), modifiers, kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    const APPLICATION: KeyEncodingModes = KeyEncodingModes {
        application_cursor: false,
        application_keypad: true,
    };
    const NORMAL: KeyEncodingModes = KeyEncodingModes {
        application_cursor: false,
        application_keypad: false,
    };
    const PRESS: KeyEventKind = KeyEventKind::Press;

    #[test]
    fn keypad_types_characters_in_normal_mode_and_ss3_in_application_mode() {
        let one = KeypadKey::Digit(1);
        let none = Modifiers::NONE;
        assert_eq!(
            encode_keypad(one, none, PRESS, false, NORMAL, 0),
            Some(b"1".to_vec())
        );
        assert_eq!(
            encode_keypad(one, none, PRESS, false, APPLICATION, 0),
            Some(b"\x1bOq".to_vec())
        );
        assert_eq!(
            encode_keypad(KeypadKey::Enter, none, PRESS, false, APPLICATION, 0),
            Some(b"\x1bOM".to_vec())
        );
        assert_eq!(
            encode_keypad(KeypadKey::Enter, none, PRESS, false, NORMAL, 0),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            encode_keypad(KeypadKey::Add, none, PRESS, false, APPLICATION, 0),
            Some(b"\x1bOk".to_vec())
        );
        // Navigation keys (Num Lock off) send what the cursor keys send.
        assert_eq!(
            encode_keypad(KeypadKey::Up, none, PRESS, false, APPLICATION, 0),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_keypad(KeypadKey::Begin, none, PRESS, false, NORMAL, 0),
            Some(b"\x1b[E".to_vec())
        );
        // Ctrl makes control codes of the main block's digits only.
        let ctrl = Modifiers { ctrl: true, ..none };
        assert_eq!(
            encode_keypad(KeypadKey::Digit(6), ctrl, PRESS, false, NORMAL, 0),
            Some(b"6".to_vec())
        );
        assert_eq!(
            encode_keypad(KeypadKey::Left, ctrl, PRESS, false, NORMAL, 0),
            Some(b"\x1b[1;5D".to_vec())
        );
        // No releases for legacy programs.
        assert_eq!(
            encode_keypad(one, none, KeyEventKind::Release, false, NORMAL, 0),
            None
        );
    }

    #[test]
    fn kitty_programs_see_keypad_media_and_modifier_key_numbers() {
        let none = Modifiers::NONE;
        let disambiguate = flags::DISAMBIGUATE_ESCAPE_CODES;
        assert_eq!(
            encode_keypad(KeypadKey::Digit(1), none, PRESS, true, NORMAL, disambiguate),
            Some(b"1".to_vec()),
            "a key typing text types it"
        );
        let every_key = disambiguate | flags::REPORT_ALL_KEYS_AS_ESCAPE_CODES;
        assert_eq!(
            encode_keypad(KeypadKey::Digit(1), none, PRESS, true, NORMAL, every_key),
            Some(b"\x1b[57400u".to_vec())
        );
        assert_eq!(
            encode_keypad(KeypadKey::Up, none, PRESS, true, NORMAL, disambiguate),
            Some(b"\x1b[57419u".to_vec())
        );
        let events = disambiguate | flags::REPORT_EVENT_TYPES;
        let digit = |kind| encode_keypad(KeypadKey::Digit(1), none, kind, true, NORMAL, events);
        assert_eq!(digit(KeyEventKind::Repeat), Some(b"1".to_vec()));
        assert_eq!(
            digit(KeyEventKind::Release),
            Some(b"\x1b[57400;1:3u".to_vec())
        );
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        };
        assert_eq!(
            encode_keypad(KeypadKey::Enter, ctrl, PRESS, true, NORMAL, disambiguate),
            Some(b"\x1b[57414;5u".to_vec())
        );
        assert_eq!(
            encode_media(MediaKey::PlayPause, none, PRESS, disambiguate),
            Some(b"\x1b[57430u".to_vec())
        );
        assert_eq!(encode_media(MediaKey::PlayPause, none, PRESS, 0), None);
        // Modifiers alone only for programs that asked for every key.
        let shift = Modifiers {
            shift: true,
            ..Modifiers::NONE
        };
        assert_eq!(
            encode_modifier(ModifierKey::LeftShift, shift, PRESS, disambiguate),
            None
        );
        let all = disambiguate | flags::REPORT_ALL_KEYS_AS_ESCAPE_CODES | flags::REPORT_EVENT_TYPES;
        assert_eq!(
            encode_modifier(ModifierKey::LeftShift, shift, PRESS, all),
            Some(b"\x1b[57441;2u".to_vec())
        );
        assert_eq!(
            encode_modifier(ModifierKey::RightControl, none, KeyEventKind::Release, all),
            Some(b"\x1b[57448;1:3u".to_vec())
        );
    }

    #[test]
    fn keypad_characters_round_trip() {
        for character in "0123456789./*-+=,".chars() {
            let key = KeypadKey::from_char(character).unwrap();
            assert_eq!(key.main_key(), KeyCode::Char(character));
        }
        assert_eq!(KeypadKey::from_char('a'), None);
    }
}
