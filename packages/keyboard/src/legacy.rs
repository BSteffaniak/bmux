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
/// The bytes are xterm's:
/// - Ctrl maps letters, and the other characters xterm knows a control code for
///   (`Ctrl+\\`, `Ctrl+/`, `Ctrl+6`, ...), to that code; on any other character it is lost
/// - Alt prepends ESC (0x1b) for chars, Enter, Tab, Backspace, Escape
/// - Ctrl+Backspace is 0x08, Backspace 0x7f
/// - Shift+Tab maps to the legacy back-tab sequence (`ESC [ Z`)
/// - Shift on alphabetic chars maps to uppercase (A-Z)
/// - Arrows, navigation and function keys carry Shift, Alt, Ctrl and Meta as a modifier
///   parameter (`CSI 1 ; 5 D` for Ctrl+Left, `CSI 15 ; 2 ~` for Shift+F5)
/// - Super and Hyper, which xterm does not report, are silently lost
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
            if ctrl && let Some(code) = control_code(c) {
                push_alt(&mut out);
                out.push(code);
                return Some(out);
            }

            push_alt(&mut out);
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
            // Ctrl turns it into the other of the two codes a Backspace key has had.
            out.push(if ctrl { 0x08 } else { 0x7f });
            Some(out)
        }
        KeyCode::Escape => {
            push_alt(&mut out);
            out.push(0x1b);
            Some(out)
        }
        KeyCode::Space => {
            push_alt(&mut out);
            // Terminals send NUL for Ctrl+Space (also Ctrl+@).
            out.push(if ctrl { 0x00 } else { b' ' });
            Some(out)
        }
        key => {
            let modifier = modifier_param(stroke.modifiers);
            if let Some(letter) = code_of(LETTER_KEYS, key) {
                Some(match modifier {
                    Some(modifier) => {
                        format!("\x1b[1;{modifier}{}", char::from(letter)).into_bytes()
                    }
                    None if application_cursor || matches!(key, KeyCode::F(_)) => {
                        vec![0x1b, b'O', letter]
                    }
                    None => vec![0x1b, b'[', letter],
                })
            } else {
                let number = code_of(TILDE_KEYS, key)?;
                Some(
                    modifier
                        .map_or_else(
                            || format!("\x1b[{number}~"),
                            |modifier| format!("\x1b[{number};{modifier}~"),
                        )
                        .into_bytes(),
                )
            }
        }
    }
}

/// Keys sent as `CSI letter` or `SS3 letter`, and `CSI 1 ; modifier letter` with modifiers.
const LETTER_KEYS: &[(u8, KeyCode)] = &[
    (b'A', KeyCode::Up),
    (b'B', KeyCode::Down),
    (b'C', KeyCode::Right),
    (b'D', KeyCode::Left),
    (b'H', KeyCode::Home),
    (b'F', KeyCode::End),
    (b'P', KeyCode::F(1)),
    (b'Q', KeyCode::F(2)),
    (b'R', KeyCode::F(3)),
    (b'S', KeyCode::F(4)),
];

/// Keys sent as `CSI number ~`, and `CSI number ; modifier ~` with modifiers.
///
/// F13 to F20 are the VT220 numbers, which xterm sends for those keys. Its terminfo entry
/// instead names Shift+F1 (`CSI 1 ; 2 P`) `kf13`, for keyboards without the key; sending that
/// would make the two keys one. xterm's numbers from F21 on are, by its own source, made up,
/// so those keys have no legacy form.
const TILDE_KEYS: &[(u8, KeyCode)] = &[
    (2, KeyCode::Insert),
    (3, KeyCode::Delete),
    (5, KeyCode::PageUp),
    (6, KeyCode::PageDown),
    (15, KeyCode::F(5)),
    (17, KeyCode::F(6)),
    (18, KeyCode::F(7)),
    (19, KeyCode::F(8)),
    (20, KeyCode::F(9)),
    (21, KeyCode::F(10)),
    (23, KeyCode::F(11)),
    (24, KeyCode::F(12)),
    (25, KeyCode::F(13)),
    (26, KeyCode::F(14)),
    (28, KeyCode::F(15)),
    (29, KeyCode::F(16)),
    (31, KeyCode::F(17)),
    (32, KeyCode::F(18)),
    (33, KeyCode::F(19)),
    (34, KeyCode::F(20)),
];

fn code_of(table: &[(u8, KeyCode)], key: KeyCode) -> Option<u8> {
    table
        .iter()
        .find_map(|(code, candidate)| (*candidate == key).then_some(*code))
}

fn key_of(table: &[(u8, KeyCode)], code: u8) -> Option<KeyCode> {
    table
        .iter()
        .find_map(|(candidate, key)| (*candidate == code).then_some(*key))
}

/// The control code Ctrl makes of `c`, as xterm sends it (X's own translation of the keys, and
/// `Ctrl+?`, which xterm adds). `None` for a character Ctrl does not change.
pub(crate) const fn control_code(c: char) -> Option<u8> {
    Some(match c {
        'a'..='z' | 'A'..='Z' => c as u8 & 0x1f,
        ' ' | '@' | '`' | '2' => 0x00,
        '[' | '{' | '3' => 0x1b,
        '\\' | '|' | '4' => 0x1c,
        ']' | '}' | '5' => 0x1d,
        '^' | '~' | '6' => 0x1e,
        '_' | '/' | '7' => 0x1f,
        '?' | '8' => 0x7f,
        _ => return None,
    })
}

const SHIFT_BIT: u8 = 1;
const ALT_BIT: u8 = 2;
const CTRL_BIT: u8 = 4;
/// The kitty keyboard protocol uses this bit for Super, and another for Meta.
const META_BIT: u8 = 8;

/// xterm's modifier parameter: 1 plus the modifiers held. `None` without any it reports.
const fn modifier_param(modifiers: Modifiers) -> Option<u8> {
    let mut param = 1;
    if modifiers.shift {
        param += SHIFT_BIT;
    }
    if modifiers.alt {
        param += ALT_BIT;
    }
    if modifiers.ctrl {
        param += CTRL_BIT;
    }
    if modifiers.meta {
        param += META_BIT;
    }
    if param == 1 { None } else { Some(param) }
}

/// The modifiers of a parameter [`modifier_param`] makes (2 to 16).
fn modifiers_of_param(param: u8) -> Option<Modifiers> {
    (2..=16).contains(&param).then(|| {
        let bits = param - 1;
        Modifiers {
            shift: bits & SHIFT_BIT != 0,
            alt: bits & ALT_BIT != 0,
            ctrl: bits & CTRL_BIT != 0,
            meta: bits & META_BIT != 0,
            ..Modifiers::NONE
        }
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
        // Several keys send each of these; the character of the code's caret notation names it.
        0x1c..=0x1f => KeyStroke::with_modifiers(
            KeyCode::Char(char::from(byte | 0x40)),
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        ),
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
    let (stroke, consumed) = match parse_escape(bytes) {
        Parsed::Key(stroke, consumed) => (stroke, consumed),
        Parsed::Incomplete => return None,
        Parsed::Unknown => (KeyStroke::simple(KeyCode::Escape), 1),
    };
    Some(LegacyDecodeResult {
        stroke,
        raw: bytes[..consumed].to_vec(),
        consumed,
    })
}

enum Parsed {
    /// A key, and the bytes its sequence takes.
    Key(KeyStroke, usize),
    /// The start of a known sequence.
    Incomplete,
    Unknown,
}

fn parse_escape(bytes: &[u8]) -> Parsed {
    match bytes {
        [] | [0x1b] | [0x1b, b'O' | b'['] => Parsed::Incomplete,
        [0x1b, b'O', letter, ..] => key_of(LETTER_KEYS, *letter).map_or(Parsed::Unknown, |key| {
            Parsed::Key(KeyStroke::simple(key), 3)
        }),
        [0x1b, b'[', parameters @ ..] => parse_csi(parameters),
        _ => Parsed::Unknown,
    }
}

/// Parse what follows `CSI`, of which there is at least one byte.
fn parse_csi(bytes: &[u8]) -> Parsed {
    const INTRODUCER: usize = 2;
    let (number, digits) = leading_number(bytes);
    let Some(number) = number else {
        return match bytes[0] {
            b'Z' => Parsed::Key(
                KeyStroke::with_modifiers(
                    KeyCode::Tab,
                    Modifiers {
                        shift: true,
                        ..Modifiers::NONE
                    },
                ),
                INTRODUCER + 1,
            ),
            // F1 to F4 without modifiers are `SS3` sequences only.
            letter => match key_of(LETTER_KEYS, letter) {
                Some(key) if !matches!(key, KeyCode::F(_)) => {
                    Parsed::Key(KeyStroke::simple(key), INTRODUCER + 1)
                }
                _ => Parsed::Unknown,
            },
        };
    };
    let tilde_key = key_of(TILDE_KEYS, number);
    match bytes.get(digits) {
        // More digits may follow the first.
        None if number == 1
            || tilde_key.is_some()
            || TILDE_KEYS.iter().any(|(known, _)| known / 10 == number) =>
        {
            Parsed::Incomplete
        }
        Some(b'~') => tilde_key.map_or(Parsed::Unknown, |key| {
            Parsed::Key(KeyStroke::simple(key), INTRODUCER + digits + 1)
        }),
        Some(b';') if number == 1 || tilde_key.is_some() => {
            let rest = &bytes[digits + 1..];
            if rest.is_empty() {
                return Parsed::Incomplete;
            }
            let (Some(param), param_digits) = leading_number(rest) else {
                return Parsed::Unknown;
            };
            let Some(&last) = rest.get(param_digits) else {
                // 1 is no parameter of a sequence, but starts those from 10 on.
                return if param <= 16 {
                    Parsed::Incomplete
                } else {
                    Parsed::Unknown
                };
            };
            let key = match last {
                b'~' => tilde_key,
                letter if number == 1 => key_of(LETTER_KEYS, letter),
                _ => None,
            };
            key.zip(modifiers_of_param(param))
                .map_or(Parsed::Unknown, |(key, modifiers)| {
                    Parsed::Key(
                        KeyStroke::with_modifiers(key, modifiers),
                        INTRODUCER + digits + 1 + param_digits + 1,
                    )
                })
        }
        _ => Parsed::Unknown,
    }
}

/// The number of one or two digits, without leading zeros, that `bytes` start with, and its
/// length. A third digit is left over, which ends no sequence.
fn leading_number(bytes: &[u8]) -> (Option<u8>, usize) {
    match bytes {
        [tens @ b'1'..=b'9', ones @ b'0'..=b'9', ..] => {
            (Some((tens - b'0') * 10 + (ones - b'0')), 2)
        }
        [digit @ b'1'..=b'9', ..] => (Some(digit - b'0'), 1),
        _ => (None, 0),
    }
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
    fn escape_and_backspace_carry_alt_and_ctrl_as_xterm_sends_them() {
        for (key, ctrl, alt, shift, bytes) in [
            (KeyCode::Escape, false, true, false, b"\x1b\x1b".as_slice()),
            (KeyCode::Escape, true, false, true, b"\x1b"),
            (KeyCode::Backspace, false, false, true, b"\x7f"),
            (KeyCode::Backspace, true, false, false, b"\x08"),
            (KeyCode::Backspace, true, false, true, b"\x08"),
            (KeyCode::Backspace, false, true, false, b"\x1b\x7f"),
            (KeyCode::Backspace, true, true, false, b"\x1b\x08"),
        ] {
            let modifiers = Modifiers {
                ctrl,
                alt,
                shift,
                ..Modifiers::NONE
            };
            let stroke = KeyStroke::with_modifiers(key, modifiers);
            assert_eq!(encode(&stroke).unwrap(), bytes, "{stroke:?}");
        }
    }

    #[test]
    fn encode_f1() {
        let stroke = KeyStroke::simple(KeyCode::F(1));
        assert_eq!(encode(&stroke).unwrap(), b"\x1bOP");
    }

    fn sent(key: KeyCode, modifiers: Modifiers) -> String {
        let bytes = encode(&KeyStroke::with_modifiers(key, modifiers)).unwrap();
        String::from_utf8(bytes).unwrap()
    }

    const SHIFT: Modifiers = Modifiers {
        shift: true,
        ..Modifiers::NONE
    };
    const ALT: Modifiers = Modifiers {
        alt: true,
        ..Modifiers::NONE
    };
    const CTRL: Modifiers = Modifiers {
        ctrl: true,
        ..Modifiers::NONE
    };
    const META: Modifiers = Modifiers {
        meta: true,
        ..Modifiers::NONE
    };

    #[test]
    fn unmodified_special_keys_send_xterms_sequences() {
        for (key, normal, application) in [
            (KeyCode::Up, "\x1b[A", "\x1bOA"),
            (KeyCode::Down, "\x1b[B", "\x1bOB"),
            (KeyCode::Right, "\x1b[C", "\x1bOC"),
            (KeyCode::Left, "\x1b[D", "\x1bOD"),
            (KeyCode::Home, "\x1b[H", "\x1bOH"),
            (KeyCode::End, "\x1b[F", "\x1bOF"),
            (KeyCode::Insert, "\x1b[2~", "\x1b[2~"),
            (KeyCode::Delete, "\x1b[3~", "\x1b[3~"),
            (KeyCode::PageUp, "\x1b[5~", "\x1b[5~"),
            (KeyCode::PageDown, "\x1b[6~", "\x1b[6~"),
            (KeyCode::F(1), "\x1bOP", "\x1bOP"),
            (KeyCode::F(2), "\x1bOQ", "\x1bOQ"),
            (KeyCode::F(3), "\x1bOR", "\x1bOR"),
            (KeyCode::F(4), "\x1bOS", "\x1bOS"),
            (KeyCode::F(5), "\x1b[15~", "\x1b[15~"),
            (KeyCode::F(6), "\x1b[17~", "\x1b[17~"),
            (KeyCode::F(7), "\x1b[18~", "\x1b[18~"),
            (KeyCode::F(8), "\x1b[19~", "\x1b[19~"),
            (KeyCode::F(9), "\x1b[20~", "\x1b[20~"),
            (KeyCode::F(10), "\x1b[21~", "\x1b[21~"),
            (KeyCode::F(11), "\x1b[23~", "\x1b[23~"),
            (KeyCode::F(12), "\x1b[24~", "\x1b[24~"),
            (KeyCode::F(13), "\x1b[25~", "\x1b[25~"),
            (KeyCode::F(14), "\x1b[26~", "\x1b[26~"),
            (KeyCode::F(15), "\x1b[28~", "\x1b[28~"),
            (KeyCode::F(16), "\x1b[29~", "\x1b[29~"),
            (KeyCode::F(17), "\x1b[31~", "\x1b[31~"),
            (KeyCode::F(18), "\x1b[32~", "\x1b[32~"),
            (KeyCode::F(19), "\x1b[33~", "\x1b[33~"),
            (KeyCode::F(20), "\x1b[34~", "\x1b[34~"),
        ] {
            let stroke = KeyStroke::simple(key);
            assert_eq!(sent(key, Modifiers::NONE), normal, "{key:?}");
            assert_eq!(
                encode_with_modes(&stroke, true, false).unwrap(),
                application.as_bytes(),
                "{key:?} in application cursor mode"
            );
        }
        assert_eq!(encode(&KeyStroke::simple(KeyCode::F(21))), None);
    }

    #[test]
    fn modified_special_keys_send_xterms_modifier_parameter() {
        let all = Modifiers {
            shift: true,
            alt: true,
            ctrl: true,
            ..META
        };
        for (key, modifiers, expected) in [
            (KeyCode::Up, ALT, "\x1b[1;3A"),
            (KeyCode::Down, META, "\x1b[1;9B"),
            (KeyCode::Right, CTRL, "\x1b[1;5C"),
            (KeyCode::Left, CTRL, "\x1b[1;5D"),
            (KeyCode::Home, SHIFT, "\x1b[1;2H"),
            (KeyCode::End, all, "\x1b[1;16F"),
            (KeyCode::Insert, SHIFT, "\x1b[2;2~"),
            (KeyCode::Delete, CTRL, "\x1b[3;5~"),
            (KeyCode::PageUp, ALT, "\x1b[5;3~"),
            (KeyCode::PageDown, CTRL, "\x1b[6;5~"),
            (KeyCode::F(1), SHIFT, "\x1b[1;2P"),
            (KeyCode::F(3), CTRL, "\x1b[1;5R"),
            (KeyCode::F(4), ALT, "\x1b[1;3S"),
            (KeyCode::F(5), SHIFT, "\x1b[15;2~"),
            (KeyCode::F(12), CTRL, "\x1b[24;5~"),
            (KeyCode::F(13), SHIFT, "\x1b[25;2~"),
        ] {
            assert_eq!(sent(key, modifiers), expected, "{key:?} {modifiers:?}");
            // DECCKM changes only the unmodified form.
            assert_eq!(
                encode_with_modes(&KeyStroke::with_modifiers(key, modifiers), true, false).unwrap(),
                expected.as_bytes(),
                "{key:?} {modifiers:?} in application cursor mode"
            );
        }
        // xterm reports neither Super nor Hyper.
        let super_hyper = Modifiers {
            super_key: true,
            hyper: true,
            ..Modifiers::NONE
        };
        assert_eq!(sent(KeyCode::Left, super_hyper), "\x1b[D");
        assert_eq!(sent(KeyCode::F(5), super_hyper), "\x1b[15~");
    }

    #[test]
    fn ctrl_sends_the_control_codes_xterm_does() {
        for (characters, code) in [
            ("@`2 ", 0x00),
            ("aA", 0x01),
            ("zZ", 0x1a),
            ("[{3", 0x1b),
            ("\\|4", 0x1c),
            ("]}5", 0x1d),
            ("^~6", 0x1e),
            ("_/7", 0x1f),
            ("?8", 0x7f),
            // Without a control code, Ctrl changes nothing.
            ("1", b'1'),
            ("-", b'-'),
            ("=", b'='),
        ] {
            for character in characters.chars() {
                let key = KeyCode::Char(character);
                assert_eq!(
                    encode(&KeyStroke::with_modifiers(key, CTRL)).unwrap(),
                    [code],
                    "Ctrl+{character}"
                );
                let ctrl_alt = Modifiers { alt: true, ..CTRL };
                assert_eq!(
                    encode(&KeyStroke::with_modifiers(key, ctrl_alt)).unwrap(),
                    [0x1b, code],
                    "Ctrl+Alt+{character}"
                );
            }
        }
        for (code, character) in [(0x1c, '\\'), (0x1d, ']'), (0x1e, '^'), (0x1f, '_')] {
            assert_eq!(
                decode_single(code).0,
                KeyStroke::with_modifiers(KeyCode::Char(character), CTRL)
            );
        }
    }

    /// Every sequence the encoder makes is waited for byte by byte, then taken whole, whatever
    /// follows it.
    #[test]
    fn every_special_key_sequence_decodes_incrementally() {
        for &(_, key) in LETTER_KEYS.iter().chain(TILDE_KEYS) {
            for param in 1..=16 {
                let stroke = KeyStroke::with_modifiers(
                    key,
                    modifiers_of_param(param).unwrap_or(Modifiers::NONE),
                );
                for application_cursor in [false, true] {
                    let encoded = encode_with_modes(&stroke, application_cursor, false).unwrap();
                    for end in 1..encoded.len() {
                        assert_eq!(decode_escape(&encoded[..end]), None, "{encoded:?} at {end}");
                    }
                    for next in [b"".as_slice(), b"x", b"~", b"\x1b[A"] {
                        assert_eq!(
                            decode_escape(&[&encoded, next].concat()),
                            Some(LegacyDecodeResult {
                                stroke,
                                raw: encoded.clone(),
                                consumed: encoded.len(),
                            })
                        );
                    }
                }
            }
        }
    }

    /// What no key sends is not waited for, so input after it is not held back.
    #[test]
    fn sequences_of_no_key_are_a_bare_escape_at_once() {
        for bytes in [
            b"\x1b[4".as_slice(),
            b"\x1b[0",
            b"\x1b[1A",
            b"\x1b[P",
            b"\x1b[1;1A",
            b"\x1b[1;0",
            b"\x1b[1;17",
            b"\x1b[2;5A",
            b"\x1b[16~",
            b"\x1b[150",
            b"\x1b[1;5x",
            b"\x1bOx",
        ] {
            let decoded = decode_escape(bytes).unwrap_or_else(|| panic!("{bytes:?} waits"));
            assert_eq!(decoded.stroke, KeyStroke::simple(KeyCode::Escape));
            assert_eq!(decoded.consumed, 1, "{bytes:?}");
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
