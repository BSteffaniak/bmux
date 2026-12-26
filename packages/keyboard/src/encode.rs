//! Unified key encoding entry point.
//!
//! Dispatches to CSI u or legacy encoding based on whether the terminal
//! supports keyboard enhancement and whether the key event requires it.

#[cfg(feature = "csi-u")]
use crate::csi_u;
use crate::legacy;
#[cfg(feature = "csi-u")]
use crate::types::KeyCode;
use crate::types::{KeyEventKind, KeyStroke};

/// Progressive enhancement flags a program pushes (`CSI > flags u`), as the kitty keyboard
/// protocol numbers them.
pub mod flags {
    /// Esc, and keys with Ctrl, Alt or other modifiers, as escape codes.
    pub const DISAMBIGUATE_ESCAPE_CODES: u8 = 0b1;
    /// Repeats and releases are reported (`:2`, `:3`).
    pub const REPORT_EVENT_TYPES: u8 = 0b10;
    /// The shifted key is reported beside the key (`97:65`).
    pub const REPORT_ALTERNATE_KEYS: u8 = 0b100;
    /// Every key is an escape code, text-producing keys included.
    pub const REPORT_ALL_KEYS_AS_ESCAPE_CODES: u8 = 0b1000;
    /// Text-producing keys carry their text as code points.
    pub const REPORT_ASSOCIATED_TEXT: u8 = 0b1_0000;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyEncodingModes {
    pub application_cursor: bool,
    pub application_keypad: bool,
}

/// What else is known of a character key's press than the character it types, as the kitty
/// keyboard protocol reports it. All unknown (the default) reports the character alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct KeyAlternates {
    /// What the key types without modifiers (`-` for the key that typed `_`).
    pub unshifted: Option<char>,
    /// What the key in this place types on a US keyboard (`c` for a Cyrillic layout's `с`).
    pub base_layout: Option<char>,
    /// Whether Shift was held: a [`KeyStroke`] of a symbol does not say (`_` has no Shift).
    pub shift: bool,
}

/// Encode a key stroke to raw bytes for writing to a PTY.
///
/// When `enhanced` is true and the key event has modifiers that cannot be
/// represented in legacy encoding, CSI u format is used. Otherwise, legacy
/// VT/xterm encoding is used for maximum compatibility.
///
/// Returns `None` if the key cannot be encoded.
#[must_use]
pub fn encode_key(stroke: &KeyStroke, enhanced: bool) -> Option<Vec<u8>> {
    encode_key_with_modes(stroke, enhanced, KeyEncodingModes::default())
}

/// Encode a key stroke to raw bytes for writing to a PTY using terminal mode
/// context from the attached pane.
#[must_use]
pub fn encode_key_with_modes(
    stroke: &KeyStroke,
    enhanced: bool,
    modes: KeyEncodingModes,
) -> Option<Vec<u8>> {
    #[cfg(feature = "csi-u")]
    if enhanced
        && needs_enhanced_encoding(stroke)
        && let Some(encoded) = csi_u::encode(stroke)
    {
        return Some(encoded);
    }

    let _ = enhanced; // suppress unused warning when csi-u is disabled
    legacy::encode_with_modes(stroke, modes.application_cursor, modes.application_keypad)
}

/// Encode a key event (press, repeat or release) to the bytes the program reads.
///
/// A program that pushed kitty keyboard flags (`keyboard_flags`, the progressive enhancement
/// flags of `CSI > flags u`; see [`flags`]) gets the encoding it asked for
/// ([`csi_u::encode_progressive_key`]), `alternates` included. Any other (`keyboard_flags` 0) gets exactly what
/// [`encode_key_with_modes`] gives a press for presses and repeats, and nothing for releases:
/// legacy terminals report no releases.
#[must_use]
pub fn encode_key_event(
    stroke: &KeyStroke,
    alternates: KeyAlternates,
    kind: KeyEventKind,
    enhanced: bool,
    modes: KeyEncodingModes,
    keyboard_flags: u8,
) -> Option<Vec<u8>> {
    #[cfg(feature = "csi-u")]
    if keyboard_flags != 0 {
        return csi_u::encode_progressive_key(
            stroke,
            alternates,
            kind,
            keyboard_flags,
            modes.application_cursor,
        );
    }
    #[cfg(not(feature = "csi-u"))]
    let _ = (keyboard_flags, alternates);
    if kind == KeyEventKind::Release {
        return None;
    }
    encode_key_with_modes(stroke, enhanced, modes)
}

/// Determine whether a key stroke requires enhanced (CSI u) encoding.
///
/// Returns true when the key has modifiers that legacy encoding would lose, or
/// (navigation and function keys) name differently: Meta and Super.
#[cfg(feature = "csi-u")]
const fn needs_enhanced_encoding(stroke: &KeyStroke) -> bool {
    let mods = stroke.modifiers;
    if mods.is_empty() {
        return false;
    }
    let has_command_like_modifier = mods.super_key || mods.hyper || mods.meta;

    match stroke.key {
        // Chars and Space: legacy handles Ctrl (control codes), the Alt prefix, and Shift+alpha
        // (uppercase). Need CSI u only for command-like modifiers.
        KeyCode::Char(_) | KeyCode::Space => has_command_like_modifier,

        // Tab has a widely-supported legacy Shift+Tab sequence (ESC [ Z), and terminals send
        // Shift+Backspace as Backspace, so only Ctrl or command-like modifiers require CSI u.
        KeyCode::Tab | KeyCode::Backspace => mods.ctrl || has_command_like_modifier,

        // Enter, Escape: legacy only handles the Alt prefix.
        KeyCode::Enter | KeyCode::Escape => mods.ctrl || mods.shift || has_command_like_modifier,

        // Arrows, navigation and F-keys: the same bytes as legacy but for command-like
        // modifiers, whose bits differ (xterm's Meta is the protocol's Super).
        KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right => {
            mods.ctrl || mods.alt || has_command_like_modifier
        }

        KeyCode::Home
        | KeyCode::End
        | KeyCode::PageUp
        | KeyCode::PageDown
        | KeyCode::Insert
        | KeyCode::Delete
        | KeyCode::F(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{KeyCode, KeyStroke, Modifiers};

    /// Shift+Backspace, Ctrl+Space and Shift+Space have legacy bytes, so a program that did not
    /// ask for kitty keys gets those, as xterm sends them, from any host.
    #[test]
    fn shift_backspace_and_modified_space_are_legacy_bytes() {
        let shift = Modifiers {
            shift: true,
            ..Modifiers::NONE
        };
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        };
        for enhanced in [false, true] {
            for (key, modifiers, bytes) in [
                (KeyCode::Backspace, shift, b"\x7f"),
                (KeyCode::Space, ctrl, b"\x00"),
                (KeyCode::Char(' '), ctrl, b"\x00"),
                (KeyCode::Space, shift, b" "),
            ] {
                let stroke = KeyStroke::with_modifiers(key, modifiers);
                assert_eq!(encode_key(&stroke, enhanced).unwrap(), bytes, "{stroke:?}");
            }
        }
    }

    #[test]
    fn plain_enter_uses_legacy() {
        let stroke = KeyStroke::simple(KeyCode::Enter);
        assert_eq!(encode_key(&stroke, true).unwrap(), b"\r");
    }

    #[cfg(feature = "csi-u")]
    #[test]
    fn ctrl_enter_enhanced_uses_csi_u() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Enter,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode_key(&stroke, true).unwrap(), b"\x1b[13;5u");
    }

    #[test]
    fn ctrl_enter_not_enhanced_uses_legacy() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Enter,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        // Legacy encoding silently drops Ctrl modifier for Enter.
        assert_eq!(encode_key(&stroke, false).unwrap(), b"\r");
    }

    #[test]
    fn alt_enter_uses_legacy() {
        // Alt+Enter can be represented in legacy (ESC prefix).
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Enter,
            Modifiers {
                alt: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode_key(&stroke, true).unwrap(), b"\x1b\r");
    }

    #[test]
    fn ctrl_c_uses_legacy_even_enhanced() {
        // Ctrl+C has a well-known legacy encoding (0x03), so it should stay legacy.
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Char('c'),
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode_key(&stroke, true).unwrap(), vec![0x03]);
    }

    #[test]
    fn shift_alpha_produces_uppercase() {
        // Shift+a should produce uppercase 'A' (0x41) via legacy encoding.
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Char('a'),
            Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode_key(&stroke, true).unwrap(), vec![b'A']);
        assert_eq!(encode_key(&stroke, false).unwrap(), vec![b'A']);
    }

    #[test]
    fn shift_alpha_all_letters() {
        for c in b'a'..=b'z' {
            let stroke = KeyStroke::with_modifiers(
                KeyCode::Char(c as char),
                Modifiers {
                    shift: true,
                    ..Modifiers::NONE
                },
            );
            let expected = vec![c - b'a' + b'A'];
            assert_eq!(
                encode_key(&stroke, true).unwrap(),
                expected,
                "shift+{} should produce {}",
                c as char,
                (c - b'a' + b'A') as char,
            );
        }
    }

    #[cfg(feature = "csi-u")]
    #[test]
    fn shift_tab_uses_legacy_backtab_sequence() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Tab,
            Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode_key(&stroke, true).unwrap(), b"\x1b[Z");
    }

    #[cfg(feature = "csi-u")]
    #[test]
    fn shift_up_uses_legacy() {
        // Shift+Up has legacy encoding (modifier param 2).
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Up,
            Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode_key(&stroke, true).unwrap(), b"\x1b[1;2A");
    }

    #[cfg(feature = "csi-u")]
    #[test]
    fn ctrl_up_enhanced_uses_csi_u() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Up,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode_key(&stroke, true).unwrap(), b"\x1b[1;5A");
    }

    #[test]
    fn ctrl_up_not_enhanced_is_xterms_form() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Up,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode_key(&stroke, false).unwrap(), b"\x1b[1;5A");
    }

    #[test]
    fn up_arrow_uses_application_cursor_when_enabled() {
        let stroke = KeyStroke::simple(KeyCode::Up);
        let encoded = encode_key_with_modes(
            &stroke,
            false,
            KeyEncodingModes {
                application_cursor: true,
                application_keypad: false,
            },
        )
        .expect("up arrow should encode");
        assert_eq!(encoded, b"\x1bOA");
    }

    #[cfg(feature = "csi-u")]
    #[test]
    fn ctrl_page_up_enhanced() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::PageUp,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode_key(&stroke, true).unwrap(), b"\x1b[5;5~");
    }
}
