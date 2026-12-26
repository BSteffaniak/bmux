//! Legacy VT/xterm encoding and decoding.
//!
//! Implements the traditional terminal escape sequence encoding used before the
//! kitty keyboard protocol. This is the fallback when keyboard enhancement is
//! not available.

use crate::types::{KeyCode, KeyStroke, Modifiers};

/// Encode a key stroke as legacy VT/xterm bytes.
///
/// Returns `None` if the key cannot be represented in legacy encoding.
///
/// What modifiers do, as in xterm:
/// - Ctrl with a letter, Space, ASCII punctuation from `@` to `~`, `?`, `/` or a digit from
///   2 to 8 is a control byte
/// - Alt prepends ESC (0x1b) for chars, Enter, Tab, Backspace and Space
/// - Shift+Tab maps to the legacy back-tab sequence (`ESC [ Z`)
/// - Shift on alphabetic chars maps to uppercase (A-Z)
/// - Arrows, navigation and function keys carry all of them as a parameter
///   (`ESC [ 1 ; 5 D`, `ESC [ 15 ; 2 ~`)
/// - Other modifier combinations are silently lost
///
/// F13 and up have no legacy encoding here.
#[must_use]
pub fn encode(stroke: &KeyStroke) -> Option<Vec<u8>> {
    encode_with_modes(stroke, false, false)
}

/// Encode a key stroke as legacy VT/xterm bytes with pane input-mode context.
#[must_use]
pub fn encode_with_modes(
    stroke: &KeyStroke,
    application_cursor: bool,
    _application_keypad: bool,
) -> Option<Vec<u8>> {
    let Modifiers {
        ctrl,
        alt,
        shift,
        super_key: _,
        hyper: _,
        meta: _,
    } = stroke.modifiers;

    let mut out = Vec::new();
    let push_alt = |out: &mut Vec<u8>| {
        if alt {
            out.push(0x1b);
        }
    };

    match stroke.key {
        KeyCode::Char(c) => {
            push_alt(&mut out);
            if ctrl && let Some(byte) = control_byte(c) {
                out.push(byte);
                return Some(out);
            }
            let c = if shift && c.is_ascii_lowercase() {
                c.to_ascii_uppercase()
            } else {
                c
            };
            if c.is_ascii() {
                out.push(c as u8);
            } else {
                let mut buf = [0_u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
            Some(out)
        }
        KeyCode::Enter => {
            push_alt(&mut out);
            out.push(b'\r');
            Some(out)
        }
        KeyCode::Tab => {
            push_alt(&mut out);
            if shift {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                out.push(b'\t');
            }
            Some(out)
        }
        KeyCode::Backspace => {
            push_alt(&mut out);
            out.push(0x7f);
            Some(out)
        }
        KeyCode::Escape => Some(vec![0x1b]),
        KeyCode::Space => {
            push_alt(&mut out);
            // Terminals send NUL for Ctrl+Space (also Ctrl+@).
            out.push(if ctrl { 0x00 } else { b' ' });
            Some(out)
        }
        key if stroke.modifiers.is_empty() => plain_functional(key, application_cursor),
        key => modified_functional(key, stroke.modifiers.param()),
    }
}

/// The control byte Ctrl with `c` types, as xterm sends it: the punctuation around the letters
/// in ASCII has one each (`{` the one of `[`), the digits 2 to 8 are aliases for them, and `/`
/// for `_`.
const fn control_byte(c: char) -> Option<u8> {
    let lower = c.to_ascii_lowercase();
    match lower {
        'a'..='z' => Some(lower as u8 - b'a' + 1),
        '@' | '`' | ' ' | '2' => Some(0x00),
        '[' | '{' | '3' => Some(0x1b),
        '\\' | '|' | '4' => Some(0x1c),
        ']' | '}' | '5' => Some(0x1d),
        '^' | '~' | '6' => Some(0x1e),
        '_' | '7' | '/' => Some(0x1f),
        '?' | '8' => Some(0x7f),
        _ => None,
    }
}

/// How xterm names an arrow, navigation or function key.
enum Functional {
    /// `CSI X`, or `SS3 X` in application cursor mode.
    Cursor(u8),
    /// F1 to F4: `SS3 X`.
    Pf(u8),
    /// `CSI number ~`.
    Tilde(u8),
}

const fn functional(key: KeyCode) -> Option<Functional> {
    Some(match key {
        KeyCode::Up => Functional::Cursor(b'A'),
        KeyCode::Down => Functional::Cursor(b'B'),
        KeyCode::Right => Functional::Cursor(b'C'),
        KeyCode::Left => Functional::Cursor(b'D'),
        KeyCode::Home => Functional::Cursor(b'H'),
        KeyCode::End => Functional::Cursor(b'F'),
        KeyCode::Insert => Functional::Tilde(2),
        KeyCode::Delete => Functional::Tilde(3),
        KeyCode::PageUp => Functional::Tilde(5),
        KeyCode::PageDown => Functional::Tilde(6),
        KeyCode::F(n @ 1..=4) => Functional::Pf(b'P' + n - 1),
        KeyCode::F(5) => Functional::Tilde(15),
        KeyCode::F(n @ 6..=10) => Functional::Tilde(n + 11),
        KeyCode::F(n @ 11..=12) => Functional::Tilde(n + 12),
        _ => return None,
    })
}

fn plain_functional(key: KeyCode, application_cursor: bool) -> Option<Vec<u8>> {
    Some(match functional(key)? {
        Functional::Cursor(letter) if !application_cursor => vec![0x1b, b'[', letter],
        Functional::Cursor(letter) | Functional::Pf(letter) => vec![0x1b, b'O', letter],
        Functional::Tilde(number) => format!("\x1b[{number}~").into_bytes(),
    })
}

/// An arrow, navigation or function key (F1 to F12) with xterm's modifier parameter:
/// `CSI 1 ; modifier X` or `CSI number ; modifier ~`, whatever the cursor key mode.
pub(crate) fn modified_functional(key: KeyCode, modifier: u8) -> Option<Vec<u8>> {
    Some(match functional(key)? {
        Functional::Cursor(letter) | Functional::Pf(letter) => {
            format!("\x1b[1;{modifier}{}", char::from(letter)).into_bytes()
        }
        Functional::Tilde(number) => format!("\x1b[{number};{modifier}~").into_bytes(),
    })
}

/// Decode a single non-escape byte into a [`KeyStroke`].
///
/// Also returns the raw byte in a `Vec` for forwarding purposes.
#[must_use]
pub fn decode_single(byte: u8) -> (KeyStroke, Vec<u8>) {
    let stroke = match byte {
        b'\r' | b'\n' => KeyStroke::simple(KeyCode::Enter),
        b'\t' => KeyStroke::simple(KeyCode::Tab),
        0x7f => KeyStroke::simple(KeyCode::Backspace),
        b' ' => KeyStroke::simple(KeyCode::Space),
        // Terminals send NUL for Ctrl+Space (also Ctrl+@).
        0x00 => KeyStroke::with_modifiers(
            KeyCode::Space,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        ),
        0x01..=0x1a => {
            let character = char::from((byte - 1) + b'a');
            KeyStroke::with_modifiers(
                KeyCode::Char(character),
                Modifiers {
                    ctrl: true,
                    ..Modifiers::NONE
                },
            )
        }
        b'A'..=b'Z' => KeyStroke::with_modifiers(
            KeyCode::Char(char::from(byte).to_ascii_lowercase()),
            Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
        ),
        _ => KeyStroke::simple(KeyCode::Char(char::from(byte))),
    };

    (stroke, vec![byte])
}

/// Decode result from [`decode_escape`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyDecodeResult {
    pub stroke: KeyStroke,
    pub raw: Vec<u8>,
    pub consumed: usize,
}

/// Attempt to decode a legacy escape sequence from the given bytes.
///
/// The bytes should start with `ESC` (0x1b). Returns:
/// - `Some(result)` if a complete sequence was matched (or fallback to bare ESC)
/// - `None` if the bytes are an incomplete prefix of a known sequence
///   (the caller should buffer more data and retry)
#[must_use]
pub fn decode_escape(bytes: &[u8]) -> Option<LegacyDecodeResult> {
    #[allow(clippy::type_complexity)]
    let sequences: &[(&[u8], KeyStroke)] = &[
        (b"\x1bOA", KeyStroke::simple(KeyCode::Up)),
        (b"\x1bOB", KeyStroke::simple(KeyCode::Down)),
        (b"\x1bOC", KeyStroke::simple(KeyCode::Right)),
        (b"\x1bOD", KeyStroke::simple(KeyCode::Left)),
        (b"\x1b[A", KeyStroke::simple(KeyCode::Up)),
        (b"\x1b[B", KeyStroke::simple(KeyCode::Down)),
        (b"\x1b[C", KeyStroke::simple(KeyCode::Right)),
        (b"\x1b[D", KeyStroke::simple(KeyCode::Left)),
        (
            b"\x1b[1;2A",
            KeyStroke::with_modifiers(
                KeyCode::Up,
                Modifiers {
                    shift: true,
                    ..Modifiers::NONE
                },
            ),
        ),
        (
            b"\x1b[1;2B",
            KeyStroke::with_modifiers(
                KeyCode::Down,
                Modifiers {
                    shift: true,
                    ..Modifiers::NONE
                },
            ),
        ),
        (
            b"\x1b[1;2C",
            KeyStroke::with_modifiers(
                KeyCode::Right,
                Modifiers {
                    shift: true,
                    ..Modifiers::NONE
                },
            ),
        ),
        (
            b"\x1b[1;2D",
            KeyStroke::with_modifiers(
                KeyCode::Left,
                Modifiers {
                    shift: true,
                    ..Modifiers::NONE
                },
            ),
        ),
        (b"\x1bOH", KeyStroke::simple(KeyCode::Home)),
        (b"\x1bOF", KeyStroke::simple(KeyCode::End)),
        (b"\x1b[H", KeyStroke::simple(KeyCode::Home)),
        (b"\x1b[F", KeyStroke::simple(KeyCode::End)),
        (b"\x1b[2~", KeyStroke::simple(KeyCode::Insert)),
        (b"\x1b[3~", KeyStroke::simple(KeyCode::Delete)),
        (b"\x1b[5~", KeyStroke::simple(KeyCode::PageUp)),
        (b"\x1b[6~", KeyStroke::simple(KeyCode::PageDown)),
        (
            b"\x1b[Z",
            KeyStroke::with_modifiers(
                KeyCode::Tab,
                Modifiers {
                    shift: true,
                    ..Modifiers::NONE
                },
            ),
        ),
        (b"\x1bOP", KeyStroke::simple(KeyCode::F(1))),
        (b"\x1bOQ", KeyStroke::simple(KeyCode::F(2))),
        (b"\x1bOR", KeyStroke::simple(KeyCode::F(3))),
        (b"\x1bOS", KeyStroke::simple(KeyCode::F(4))),
    ];

    for (pattern, stroke) in sequences {
        if bytes.starts_with(pattern) {
            return Some(LegacyDecodeResult {
                stroke: *stroke,
                raw: pattern.to_vec(),
                consumed: pattern.len(),
            });
        }

        if pattern.starts_with(bytes) {
            // Incomplete prefix of a known pattern -- wait for more data.
            return None;
        }
    }

    // No known pattern matched and none is a prefix. Return bare ESC.
    Some(LegacyDecodeResult {
        stroke: KeyStroke::simple(KeyCode::Escape),
        raw: vec![0x1b],
        consumed: 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{KeyCode, KeyStroke, Modifiers};

    #[test]
    fn encode_plain_enter() {
        let stroke = KeyStroke::simple(KeyCode::Enter);
        assert_eq!(encode(&stroke).unwrap(), b"\r");
    }

    #[test]
    fn encode_alt_enter() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Enter,
            Modifiers {
                alt: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1b\r");
    }

    #[test]
    fn encode_ctrl_c() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Char('c'),
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), vec![0x03]);
    }

    #[test]
    fn encode_plain_char() {
        let stroke = KeyStroke::simple(KeyCode::Char('x'));
        assert_eq!(encode(&stroke).unwrap(), b"x");
    }

    #[test]
    fn encode_shift_alpha_produces_uppercase() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Char('a'),
            Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"A");
    }

    #[test]
    fn encode_shift_various_letters() {
        for (lower, upper) in [('a', b'A'), ('z', b'Z'), ('m', b'M')] {
            let stroke = KeyStroke::with_modifiers(
                KeyCode::Char(lower),
                Modifiers {
                    shift: true,
                    ..Modifiers::NONE
                },
            );
            assert_eq!(
                encode(&stroke).unwrap(),
                vec![upper],
                "shift+{lower} should encode as uppercase"
            );
        }
    }

    #[test]
    fn encode_shift_nonalpha_unchanged() {
        // Shift on non-alphabetic chars should not alter the character.
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Char('1'),
            Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"1");
    }

    #[test]
    fn encode_alt_shift_char() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Char('a'),
            Modifiers {
                alt: true,
                shift: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1bA");
    }

    #[test]
    fn encode_alt_char() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Char('x'),
            Modifiers {
                alt: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1bx");
    }

    #[test]
    fn encode_shift_tab() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Tab,
            Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1b[Z");
    }

    #[test]
    fn encode_alt_shift_tab() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Tab,
            Modifiers {
                alt: true,
                shift: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1b\x1b[Z");
    }

    #[test]
    fn encode_up_arrow() {
        let stroke = KeyStroke::simple(KeyCode::Up);
        assert_eq!(encode(&stroke).unwrap(), b"\x1b[A");
    }

    #[test]
    fn encode_up_arrow_application_cursor() {
        let stroke = KeyStroke::simple(KeyCode::Up);
        assert_eq!(encode_with_modes(&stroke, true, false).unwrap(), b"\x1bOA");
    }

    #[test]
    fn encode_shift_left() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Left,
            Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1b[1;2D");
    }

    #[test]
    fn encode_escape() {
        let stroke = KeyStroke::simple(KeyCode::Escape);
        assert_eq!(encode(&stroke).unwrap(), b"\x1b");
    }

    #[test]
    fn encode_f1() {
        let stroke = KeyStroke::simple(KeyCode::F(1));
        assert_eq!(encode(&stroke).unwrap(), b"\x1bOP");
    }

    /// Modifier flags from xterm's parameter (`5` is Ctrl).
    fn modifiers(param: u8) -> Modifiers {
        let bits = param - 1;
        Modifiers {
            shift: bits & 1 != 0,
            alt: bits & 2 != 0,
            ctrl: bits & 4 != 0,
            super_key: bits & 8 != 0,
            ..Modifiers::NONE
        }
    }

    #[test]
    fn function_keys_encode_as_xterm_sends_them() {
        for (n, plain, ctrl) in [
            (1, "\x1bOP", "\x1b[1;5P"),
            (2, "\x1bOQ", "\x1b[1;5Q"),
            (3, "\x1bOR", "\x1b[1;5R"),
            (4, "\x1bOS", "\x1b[1;5S"),
            (5, "\x1b[15~", "\x1b[15;5~"),
            (6, "\x1b[17~", "\x1b[17;5~"),
            (7, "\x1b[18~", "\x1b[18;5~"),
            (8, "\x1b[19~", "\x1b[19;5~"),
            (9, "\x1b[20~", "\x1b[20;5~"),
            (10, "\x1b[21~", "\x1b[21;5~"),
            (11, "\x1b[23~", "\x1b[23;5~"),
            (12, "\x1b[24~", "\x1b[24;5~"),
        ] {
            let key = KeyCode::F(n);
            assert_eq!(encode(&KeyStroke::simple(key)).unwrap(), plain.as_bytes());
            assert_eq!(
                encode(&KeyStroke::with_modifiers(key, modifiers(5))).unwrap(),
                ctrl.as_bytes()
            );
        }
        assert_eq!(encode(&KeyStroke::simple(KeyCode::F(13))), None);
    }

    /// A modified key is the same sequence in both cursor key modes.
    #[test]
    fn arrows_and_navigation_keys_carry_every_modifier() {
        for (key, number, last) in [
            (KeyCode::Up, 1, 'A'),
            (KeyCode::Down, 1, 'B'),
            (KeyCode::Right, 1, 'C'),
            (KeyCode::Left, 1, 'D'),
            (KeyCode::Home, 1, 'H'),
            (KeyCode::End, 1, 'F'),
            (KeyCode::Insert, 2, '~'),
            (KeyCode::Delete, 3, '~'),
            (KeyCode::PageUp, 5, '~'),
            (KeyCode::PageDown, 6, '~'),
        ] {
            for param in 2..=16 {
                let stroke = KeyStroke::with_modifiers(key, modifiers(param));
                for cursor in [false, true] {
                    assert_eq!(
                        encode_with_modes(&stroke, cursor, false).unwrap(),
                        format!("\x1b[{number};{param}{last}").as_bytes()
                    );
                }
            }
        }
    }

    #[test]
    fn ctrl_with_punctuation_and_digits_is_a_control_byte() {
        for (keys, byte) in [
            ("@` 2", 0x00),
            ("[{3", 0x1b),
            ("\\|4", 0x1c),
            ("]}5", 0x1d),
            ("^~6", 0x1e),
            ("_7/", 0x1f),
            ("?8", 0x7f),
        ] {
            for key in keys.chars() {
                let ctrl = KeyStroke::with_modifiers(KeyCode::Char(key), modifiers(5));
                assert_eq!(encode(&ctrl).unwrap(), [byte], "ctrl+{key}");
                let ctrl_alt = KeyStroke::with_modifiers(KeyCode::Char(key), modifiers(7));
                assert_eq!(encode(&ctrl_alt).unwrap(), [0x1b, byte], "ctrl+alt+{key}");
            }
        }
        // No control byte: the character itself.
        for key in ['1', '9', '0', ';'] {
            let ctrl = KeyStroke::with_modifiers(KeyCode::Char(key), modifiers(5));
            assert_eq!(encode(&ctrl).unwrap(), [key as u8], "ctrl+{key}");
        }
    }

    #[test]
    fn ctrl_space_round_trips_through_nul() {
        let ctrl_space = KeyStroke::with_modifiers(
            KeyCode::Space,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&ctrl_space), Some(vec![0x00]));
        assert_eq!(decode_single(0x00).0, ctrl_space);
    }

    #[test]
    fn decode_single_cr() {
        let (stroke, raw) = decode_single(b'\r');
        assert_eq!(stroke, KeyStroke::simple(KeyCode::Enter));
        assert_eq!(raw, vec![b'\r']);
    }

    #[test]
    fn decode_single_ctrl_a() {
        let (stroke, _) = decode_single(0x01);
        assert_eq!(stroke.key, KeyCode::Char('a'));
        assert!(stroke.modifiers.ctrl);
    }

    #[test]
    fn decode_single_uppercase() {
        let (stroke, _) = decode_single(b'A');
        assert_eq!(stroke.key, KeyCode::Char('a'));
        assert!(stroke.modifiers.shift);
    }

    #[test]
    fn decode_escape_up_arrow() {
        let result = decode_escape(b"\x1b[A").unwrap();
        assert_eq!(result.stroke, KeyStroke::simple(KeyCode::Up));
        assert_eq!(result.consumed, 3);
    }

    #[test]
    fn decode_escape_shift_down() {
        let result = decode_escape(b"\x1b[1;2B").unwrap();
        assert_eq!(result.stroke.key, KeyCode::Down);
        assert!(result.stroke.modifiers.shift);
        assert_eq!(result.consumed, 6);
    }

    #[test]
    fn decode_escape_f1() {
        let result = decode_escape(b"\x1bOP").unwrap();
        assert_eq!(result.stroke, KeyStroke::simple(KeyCode::F(1)));
        assert_eq!(result.consumed, 3);
    }

    #[test]
    fn decode_escape_application_up_arrow() {
        let result = decode_escape(b"\x1bOA").unwrap();
        assert_eq!(result.stroke, KeyStroke::simple(KeyCode::Up));
        assert_eq!(result.consumed, 3);
    }

    #[test]
    fn decode_escape_incomplete() {
        // Incomplete CSI sequence should return None.
        assert!(decode_escape(b"\x1b[").is_none());
        assert!(decode_escape(b"\x1b[1;").is_none());
    }

    #[test]
    fn decode_escape_bare_esc() {
        // Unknown sequence fallback to bare ESC.
        let result = decode_escape(b"\x1bX").unwrap();
        assert_eq!(result.stroke, KeyStroke::simple(KeyCode::Escape));
        assert_eq!(result.consumed, 1);
    }

    #[test]
    fn decode_escape_shift_tab() {
        let result = decode_escape(b"\x1b[Z").unwrap();
        assert_eq!(result.stroke.key, KeyCode::Tab);
        assert!(result.stroke.modifiers.shift);
    }

    #[test]
    fn roundtrip_uppercase_decode_encode() {
        // Decoding uppercase byte then re-encoding should produce the same byte.
        for byte in b'A'..=b'Z' {
            let (stroke, raw) = decode_single(byte);
            let encoded = encode(&stroke).unwrap();
            assert_eq!(
                encoded, raw,
                "roundtrip failed for byte 0x{byte:02x} ('{}')",
                byte as char,
            );
        }
    }
}
