//! Unified key encoding entry point.
//!
//! Dispatches to CSI u or legacy encoding based on whether the terminal
//! supports keyboard enhancement and whether the key event requires it.

#[cfg(feature = "csi-u")]
use crate::csi_u;
use crate::legacy;
use crate::types::{KeyCode, KeyEventKind, KeyStroke, Modifiers};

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

impl KeyAlternates {
    /// `stroke` on a US keyboard, for a key that types a letter of another alphabet than Latin:
    /// Ctrl+`c` for Ctrl+`с` on a Cyrillic layout. `None` for other keys, where the layout's own
    /// character is what is meant (`j` on Dvorak is in the place of `c`, `é` on AZERTY in that
    /// of `2`), and for a US symbol with Shift, which is not known.
    #[must_use]
    pub fn us_stroke(self, stroke: KeyStroke) -> Option<KeyStroke> {
        let (KeyCode::Char(typed), Some(base)) = (stroke.key, self.base_layout) else {
            return None;
        };
        let mut modifiers = stroke.modifiers;
        modifiers.shift |= self.shift;
        if !is_non_latin_letter(typed)
            || !base.is_ascii_graphic()
            || modifiers.shift && !base.is_ascii_alphabetic()
        {
            return None;
        }
        Some(KeyStroke::with_modifiers(KeyCode::Char(base), modifiers))
    }

    /// What `stroke` is to a program that reads legacy bytes. Those have a control code only for
    /// ASCII characters, so Ctrl with a letter of another alphabet is that of the US key in its
    /// place, as kitty sends it.
    fn legacy_stroke(self, stroke: KeyStroke) -> KeyStroke {
        let Modifiers {
            ctrl,
            super_key,
            hyper,
            meta,
            ..
        } = stroke.modifiers;
        self.us_stroke(stroke)
            .filter(|_| ctrl && !(super_key || hyper || meta))
            .filter(|us| matches!(us.key, KeyCode::Char(ch) if legacy::control_code(ch).is_some()))
            .unwrap_or(stroke)
    }
}

/// Whether `ch` is a letter of another alphabet than Latin: neither a Latin letter, with an
/// accent (`é`) or without (`ß`), nor a symbol. The signs of Indic and Southeast Asian scripts,
/// such as a Thai tone mark, have keys of their own among the letters and count as such.
fn is_non_latin_letter(ch: char) -> bool {
    let sign = matches!(
        ch,
        '\u{900}'..='\u{eff}' // Devanagari to Lao
            | '\u{1000}'..='\u{109f}' // Myanmar
            | '\u{1780}'..='\u{17ff}' // Khmer
    ) && !ch.is_numeric();
    (ch.is_alphabetic() || sign)
        && !matches!(
            ch,
            '\0'..='\u{2ff}' // Latin with its supplements and extensions, and phonetic letters
                | '\u{1d00}'..='\u{1dbf}' // phonetic extensions
                | '\u{1e00}'..='\u{1eff}' // Latin extended additional (Vietnamese)
                | '\u{2000}'..='\u{2bff}' // letterlike symbols, Roman numerals, circled letters
                | '\u{2c60}'..='\u{2c7f}' // Latin extended C
                | '\u{a720}'..='\u{a7ff}' // Latin extended D
                | '\u{ab30}'..='\u{ab6f}' // Latin extended E
                | '\u{fb00}'..='\u{fb06}' // Latin ligatures
                | '\u{ff21}'..='\u{ff5a}' // fullwidth Latin
                | '\u{10780}'..='\u{107bf}' // Latin extended F
                | '\u{1d400}'..='\u{1d7ff}' // mathematical letters
                | '\u{1df00}'..='\u{1dfff}' // Latin extended G
                | '\u{1f100}'..='\u{1f1ff}' // enclosed letters
        )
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
/// ([`csi_u::encode_progressive_key`]), `alternates` included. Any other (`keyboard_flags` 0) gets
/// what [`encode_key_with_modes`] gives a press for presses and repeats, and nothing for releases:
/// legacy terminals report no releases. Of `alternates`, only the base layout matters to it:
/// Ctrl with a letter of another alphabet is the control code of the US key in its place.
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
    let _ = keyboard_flags;
    if kind == KeyEventKind::Release {
        return None;
    }
    encode_key_with_modes(&alternates.legacy_stroke(*stroke), enhanced, modes)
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

    /// Only a letter of another alphabet is known by the US key in its place.
    #[test]
    fn only_letters_of_other_alphabets_have_a_us_stroke() {
        let us = |typed| {
            KeyAlternates {
                base_layout: Some('c'),
                ..KeyAlternates::default()
            }
            .us_stroke(KeyStroke::with_modifiers(
                KeyCode::Char(typed),
                Modifiers::NONE,
            ))
            .is_some()
        };
        // With the tone marks of Thai and the virama of Hindi.
        for letter in "сіґψשشქաก\u{e48}\u{e49}\u{94d}".chars() {
            assert!(us(letter), "{letter}");
        }
        for other in "cj2-éèçàùßüöñåøœłığơửªµ²§°£€№ⅷ¿×๑१".chars()
        {
            assert!(!us(other), "{other}");
        }
    }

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
