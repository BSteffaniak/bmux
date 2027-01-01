//! Kitty keyboard protocol (CSI u) encoding and decoding.
//!
//! Implements the encoding and decoding of key events using the CSI u format
//! as specified by the kitty keyboard protocol.
//!
//! CSI u format: `ESC [ <codepoint> ; <modifier> u`
//!
//! For keys that have legacy CSI representations (arrows, nav keys), the
//! xterm-style modifier parameter format is used instead:
//! - Arrows: `ESC [ 1 ; <modifier> <A-D>`
//! - Nav keys: `ESC [ <number> ; <modifier> ~`

use crate::types::{KeyCode, KeyStroke, Modifiers};

/// Compute the CSI u modifier parameter value from modifier flags.
///
/// Per the kitty keyboard protocol specification:
/// `modifier_param = 1 + (shift ? 1 : 0) + (alt ? 2 : 0) + (ctrl ? 4 : 0) + (super ? 8 : 0)`
///
/// bmux's canonical key model preserves Super, Hyper, and Meta as distinct
/// command-like modifiers and encodes them on their Kitty modifier bits.
#[must_use]
pub const fn modifier_param(mods: Modifiers) -> u8 {
    let mut param: u8 = 1;
    if mods.shift {
        param += 1;
    }
    if mods.alt {
        param += 2;
    }
    if mods.ctrl {
        param += 4;
    }
    if mods.super_key {
        param += 8;
    }
    if mods.hyper {
        param += 16;
    }
    if mods.meta {
        param += 32;
    }
    param
}

/// Decode a CSI u modifier parameter value back into modifier flags.
///
/// Returns `None` if `param` is 0 (invalid per spec).
#[must_use]
pub const fn modifiers_from_param(param: u8) -> Option<Modifiers> {
    if param == 0 {
        return None;
    }
    let val = param - 1;
    Some(Modifiers {
        shift: val & 1 != 0,
        alt: val & 2 != 0,
        ctrl: val & 4 != 0,
        super_key: val & 8 != 0,
        hyper: val & 16 != 0,
        meta: val & 32 != 0,
    })
}

/// Map a [`KeyCode`] to its CSI u Unicode codepoint value.
///
/// Returns `None` for keys that should use legacy CSI encoding with modifier
/// parameters (arrows, Home, End, etc.) or that are not representable.
#[must_use]
pub const fn keycode_to_codepoint(key: KeyCode) -> Option<u32> {
    match key {
        KeyCode::Char(c) => Some(c as u32),
        KeyCode::Enter => Some(13),
        KeyCode::Tab => Some(9),
        KeyCode::Backspace => Some(127),
        KeyCode::Escape => Some(27),
        KeyCode::Space => Some(32),
        // These keys use legacy encoding (tilde, SS3, or CSI with modifier params).
        KeyCode::Delete
        | KeyCode::Insert
        | KeyCode::F(_)
        | KeyCode::Up
        | KeyCode::Down
        | KeyCode::Left
        | KeyCode::Right
        | KeyCode::Home
        | KeyCode::End
        | KeyCode::PageUp
        | KeyCode::PageDown => None,
    }
}

/// Map a CSI u codepoint back to a [`KeyCode`].
#[must_use]
pub const fn codepoint_to_keycode(cp: u32) -> Option<KeyCode> {
    match cp {
        13 => Some(KeyCode::Enter),
        9 => Some(KeyCode::Tab),
        127 => Some(KeyCode::Backspace),
        27 => Some(KeyCode::Escape),
        32 => Some(KeyCode::Space),
        // F13 to F35 (the inverse of `key_number_and_final`); the offset is at most 22.
        #[allow(clippy::cast_possible_truncation)]
        57376..=57398 => Some(KeyCode::F(13 + (cp - 57376) as u8)),
        cp if cp > 0 && cp < 0x0011_0000 => {
            // Safety: we check the range is valid for char
            match char::from_u32(cp) {
                Some(c) => Some(KeyCode::Char(c)),
                None => None,
            }
        }
        _ => None,
    }
}

/// Encode a key stroke as a CSI u byte sequence.
///
/// This handles two cases:
/// 1. Keys with CSI u codepoints: `ESC [ <codepoint> ; <modifier> u`
///    (or `ESC [ <codepoint> u` with no modifiers)
/// 2. Keys with legacy CSI representations but needing modifier parameters:
///    - Arrows: `ESC [ 1 ; <modifier> <final>`
///    - Nav keys with tilde: `ESC [ <number> ; <modifier> ~`
///    - Home/End: `ESC [ 1 ; <modifier> <H|F>`
///
/// Returns `None` if the key cannot be encoded in CSI u format (e.g., F5+).
#[must_use]
pub fn encode(stroke: &KeyStroke) -> Option<Vec<u8>> {
    // The protocol reports a shifted letter by its unshifted key, so
    // Shift+J encodes identically in typed (`J`) and binding (`j`) notation.
    let key = match stroke.key {
        KeyCode::Char(ch) if stroke.modifiers.shift => KeyCode::Char(ch.to_ascii_lowercase()),
        key => key,
    };
    // First try CSI u codepoint encoding.
    if let Some(cp) = keycode_to_codepoint(key) {
        let modifier = modifier_param(stroke.modifiers);
        return if modifier == 1 {
            Some(format!("\x1b[{cp}u").into_bytes())
        } else {
            Some(format!("\x1b[{cp};{modifier}u").into_bytes())
        };
    }

    // Fall back to legacy CSI format with modifier parameters.
    encode_modified_legacy(stroke)
}

/// Encode navigation/arrow keys with xterm-style modifier parameters.
fn encode_modified_legacy(stroke: &KeyStroke) -> Option<Vec<u8>> {
    let modifier = modifier_param(stroke.modifiers);

    match stroke.key {
        // Arrows: ESC [ 1 ; <mod> <letter>
        KeyCode::Up => Some(format!("\x1b[1;{modifier}A").into_bytes()),
        KeyCode::Down => Some(format!("\x1b[1;{modifier}B").into_bytes()),
        KeyCode::Right => Some(format!("\x1b[1;{modifier}C").into_bytes()),
        KeyCode::Left => Some(format!("\x1b[1;{modifier}D").into_bytes()),
        // Home/End: ESC [ 1 ; <mod> <H|F>
        KeyCode::Home => Some(format!("\x1b[1;{modifier}H").into_bytes()),
        KeyCode::End => Some(format!("\x1b[1;{modifier}F").into_bytes()),
        // Tilde keys: ESC [ <number> ; <mod> ~
        KeyCode::Insert => Some(format!("\x1b[2;{modifier}~").into_bytes()),
        KeyCode::Delete => Some(format!("\x1b[3;{modifier}~").into_bytes()),
        KeyCode::PageUp => Some(format!("\x1b[5;{modifier}~").into_bytes()),
        KeyCode::PageDown => Some(format!("\x1b[6;{modifier}~").into_bytes()),
        // F-keys with modifier params
        KeyCode::F(n) => encode_modified_fkey(n, modifier),
        _ => None,
    }
}

fn encode_modified_fkey(n: u8, modifier: u8) -> Option<Vec<u8>> {
    // F1-F4 use SS3 encoding without modifiers, but with modifiers switch to CSI format.
    let (number, final_byte) = match n {
        1 => (1, Some(b'P')),
        2 => (1, Some(b'Q')),
        3 => (1, Some(b'R')),
        4 => (1, Some(b'S')),
        5 => (15, None),
        6 => (17, None),
        7 => (18, None),
        8 => (19, None),
        9 => (20, None),
        10 => (21, None),
        11 => (23, None),
        12 => (24, None),
        _ => return None,
    };

    Some(final_byte.map_or_else(
        || format!("\x1b[{number};{modifier}~").into_bytes(),
        |fb| format!("\x1b[1;{modifier}{}", fb as char).into_bytes(),
    ))
}

pub use crate::types::KeyEventKind;

/// Decode result from [`decode`].
///
/// Contains the decoded key stroke, event kind and number of bytes consumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeResult {
    /// The key by what it types: a symbol typed with Shift by that symbol, without Shift, where
    /// the terminal reported it (`CSI 45:95;6u` is Ctrl+`_`), and a letter with Shift kept.
    pub stroke: KeyStroke,
    /// What else the terminal said of a character key.
    pub alternates: KeyAlternates,
    pub kind: KeyEventKind,
    pub consumed: usize,
}

/// Attempt to decode a CSI u or modified xterm sequence from the given bytes.
///
/// Returns `Some(DecodeResult)` on success, or `None` if the bytes do not
/// start with a recognized sequence. Returns `None` for incomplete sequences
/// (the caller should buffer more data and retry).
///
/// Recognized formats:
/// - `ESC [ <codepoint> u` (CSI u, no modifiers)
/// - `ESC [ <codepoint> ; <modifier> u` (CSI u with modifiers)
/// - `ESC [ <codepoint>:<shifted>:<base layout> ; <modifier> u` (CSI u with alternate keys)
/// - `ESC [ 1 ; <modifier> <A-D|H|F|P-S>` (modified arrows/Home/End/F1-F4)
/// - `ESC [ <number> ; <modifier> ~` (modified tilde keys)
/// - `ESC [ 27 ; <modifier> ; <character> ~` (xterm's `modifyOtherKeys`)
/// - `ESC [ <P|Q|S>` (F1, F2 and F4 as kitty sends them)
#[must_use]
pub fn decode(bytes: &[u8]) -> Option<DecodeResult> {
    // Must start with ESC [
    if bytes.len() < 2 || bytes[0] != 0x1b || bytes[1] != b'[' {
        return None;
    }

    let seq = &bytes[2..];
    if seq.is_empty() {
        // Incomplete, need more bytes.
        return None;
    }

    // Find the final byte (alphabetic or tilde).
    let mut final_idx = None;
    for (i, &byte) in seq.iter().enumerate() {
        if byte.is_ascii_alphabetic() || byte == b'~' {
            final_idx = Some(i);
            break;
        }
        // Only digits and semicolons are valid in the parameter area.
        if !byte.is_ascii_digit() && byte != b';' && byte != b':' {
            return None;
        }
    }

    let final_idx = final_idx?; // Incomplete if no final byte found.
    let final_byte = seq[final_idx];
    let params_bytes = &seq[..final_idx];
    let consumed = 2 + final_idx + 1; // ESC + [ + params + final

    // Parse parameters (semicolon-separated numbers).
    // Validate every subparameter; never skip malformed fields and shift modifiers.
    if params_bytes.split(|byte| *byte == b';').any(|field| {
        field.split(|byte| *byte == b':').any(|part| {
            !part.is_empty()
                && std::str::from_utf8(part)
                    .ok()
                    .and_then(|value| value.parse::<u32>().ok())
                    .is_none()
        })
    }) {
        return None;
    }
    let params = parse_params(params_bytes);
    // The second semicolon field is modifiers[:event_type]. Do not confuse
    // alternate key codepoints in the first field with the event kind.
    let kind = match params_bytes.split(|byte| *byte == b';').nth(1) {
        Some(field) => match field.split(|byte| *byte == b':').nth(1) {
            None | Some(b"" | b"1") => KeyEventKind::Press,
            Some(b"2") => KeyEventKind::Repeat,
            Some(b"3") => KeyEventKind::Release,
            _ => return None,
        },
        None => KeyEventKind::Press,
    };
    // Unknown event kinds must not be reinterpreted by a legacy fallback.
    if params_bytes
        .split(|byte| *byte == b';')
        .nth(1)
        .is_some_and(|field| field.split(|byte| *byte == b':').count() > 2)
    {
        return None;
    }

    if final_byte == b'u' {
        // CSI u format: codepoint [; modifier] u
        let codepoint = *params.first()?;
        let modifier_param = params.get(1).copied().unwrap_or(1);
        let modifiers = modifiers_from_param(u8::try_from(modifier_param).ok()?)?;
        let key = codepoint_to_keycode(codepoint)?;
        let (stroke, alternates) = with_alternates(key, modifiers, params_bytes);
        return Some(DecodeResult {
            stroke,
            alternates,
            kind,
            consumed,
        });
    }

    if final_byte == b'~' {
        // Modified tilde key: <number> [; modifier] ~
        let number = *params.first()?;
        let modifier_param = params.get(1).copied().unwrap_or(1);
        let mut modifiers = modifiers_from_param(u8::try_from(modifier_param).ok()?)?;
        let key = match params.get(2) {
            Some(&typed) if number == 27 => {
                let key = codepoint_to_keycode(typed)?;
                // A symbol is the one typed, with Shift.
                if matches!(key, KeyCode::Char(ch) if !ch.is_alphabetic()) {
                    modifiers.shift = false;
                }
                key
            }
            _ => tilde_number_to_keycode(number)?,
        };
        return Some(DecodeResult {
            stroke: KeyStroke::with_modifiers(key, modifiers),
            alternates: KeyAlternates::default(),
            kind,
            consumed,
        });
    }

    if final_byte.is_ascii_alphabetic() {
        // Modified arrow/Home/End or F1-F4: [1] ; <modifier> <final>
        // Format: ESC [ <params> <final>
        let modifier_param = params.get(1).copied().unwrap_or(1);
        let modifiers = modifiers_from_param(u8::try_from(modifier_param).ok()?)?;

        // Only decode if there's a modifier parameter (otherwise it's a plain
        // legacy sequence that the legacy decoder should handle). F1, F2 and F4
        // without one are the protocol's: legacy terminals send them as SS3.
        if params.len() < 2 && !(params.is_empty() && matches!(final_byte, b'P' | b'Q' | b'S')) {
            return None;
        }

        let key = letter_to_keycode(final_byte)?;

        return Some(DecodeResult {
            stroke: KeyStroke::with_modifiers(key, modifiers),
            alternates: KeyAlternates::default(),
            kind,
            consumed,
        });
    }

    None
}

/// The stroke of a character key, and what the first field of its `parameters`
/// (`key[:shifted[:base layout]]`) says beside it.
fn with_alternates(
    key: KeyCode,
    mut modifiers: Modifiers,
    parameters: &[u8],
) -> (KeyStroke, KeyAlternates) {
    let KeyCode::Char(unshifted) = key else {
        return (
            KeyStroke::with_modifiers(key, modifiers),
            KeyAlternates::default(),
        );
    };
    let mut codepoints = parameters
        .split(|byte| *byte == b';')
        .next()
        .unwrap_or_default()
        .split(|byte| *byte == b':')
        .skip(1)
        .map(|codepoint| {
            std::str::from_utf8(codepoint)
                .ok()?
                .parse::<u32>()
                .ok()
                .and_then(codepoint_to_keycode)
                .and_then(|key| match key {
                    KeyCode::Char(ch) => Some(ch),
                    // A key of its own, such as Tab, is no character another key types.
                    _ => None,
                })
        });
    let shifted = codepoints.next().flatten();
    let alternates = KeyAlternates {
        unshifted: Some(unshifted),
        base_layout: codepoints.next().flatten(),
        shift: modifiers.shift,
    };
    // An ASCII letter keeps binding notation: Shift says all that its uppercase does.
    let typed = match shifted {
        Some(shifted) if modifiers.shift && !unshifted.is_ascii_lowercase() => {
            modifiers.shift = shifted.is_uppercase();
            shifted
        }
        _ => unshifted,
    };
    (
        KeyStroke::with_modifiers(KeyCode::Char(typed), modifiers),
        alternates,
    )
}

const fn letter_to_keycode(letter: u8) -> Option<KeyCode> {
    match letter {
        b'A' => Some(KeyCode::Up),
        b'B' => Some(KeyCode::Down),
        b'C' => Some(KeyCode::Right),
        b'D' => Some(KeyCode::Left),
        b'H' => Some(KeyCode::Home),
        b'F' => Some(KeyCode::End),
        b'P' => Some(KeyCode::F(1)),
        b'Q' => Some(KeyCode::F(2)),
        b'R' => Some(KeyCode::F(3)),
        b'S' => Some(KeyCode::F(4)),
        _ => None,
    }
}

const fn tilde_number_to_keycode(number: u32) -> Option<KeyCode> {
    match number {
        2 => Some(KeyCode::Insert),
        3 => Some(KeyCode::Delete),
        5 => Some(KeyCode::PageUp),
        6 => Some(KeyCode::PageDown),
        // tmux and the Linux console number them 1 and 4, rxvt 7 and 8.
        1 | 7 => Some(KeyCode::Home),
        4 | 8 => Some(KeyCode::End),
        // kitty's F3; rxvt numbers F1 to F4 like this.
        11 => Some(KeyCode::F(1)),
        12 => Some(KeyCode::F(2)),
        13 => Some(KeyCode::F(3)),
        14 => Some(KeyCode::F(4)),
        15 => Some(KeyCode::F(5)),
        17 => Some(KeyCode::F(6)),
        18 => Some(KeyCode::F(7)),
        19 => Some(KeyCode::F(8)),
        20 => Some(KeyCode::F(9)),
        21 => Some(KeyCode::F(10)),
        23 => Some(KeyCode::F(11)),
        24 => Some(KeyCode::F(12)),
        25 => Some(KeyCode::F(13)),
        26 => Some(KeyCode::F(14)),
        28 => Some(KeyCode::F(15)),
        29 => Some(KeyCode::F(16)),
        31 => Some(KeyCode::F(17)),
        32 => Some(KeyCode::F(18)),
        33 => Some(KeyCode::F(19)),
        34 => Some(KeyCode::F(20)),
        _ => None,
    }
}

fn parse_params(bytes: &[u8]) -> Vec<u32> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let Ok(s) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    s.split(';')
        .filter_map(|part| {
            if part.is_empty() {
                Some(0) // Empty param defaults to 0 per ECMA-48
            } else {
                part.split(':').next()?.parse::<u32>().ok()
            }
        })
        .collect()
}

pub use crate::encode::{KeyAlternates, flags};

/// Encode a key event as a kitty-protocol terminal does for a program that pushed
/// `keyboard_flags`.
///
/// `application_cursor` is DECCKM, for keys sent in their legacy form. Returns `None` for an
/// event the program did not ask for (a release or repeat without
/// [`flags::REPORT_EVENT_TYPES`] is a press, or nothing), and for keys the protocol cannot
/// encode.
///
/// - Without [`flags::REPORT_ALL_KEYS_AS_ESCAPE_CODES`], text-producing keys (no modifier but
///   Shift) and unmodified Enter, Tab and Backspace send their legacy bytes on press and repeat;
///   a text key's release is an escape code, Enter's, Tab's and Backspace's are not sent.
/// - With [`flags::DISAMBIGUATE_ESCAPE_CODES`], an unmodified functional key (arrows, Home,
///   F1, ...) presses in its legacy form, and every other key is an escape code: Esc is
///   `CSI 27 u`, modified keys `CSI code ; modifiers u` (the arrow, Home, End and F1-F4 forms
///   `CSI 1 ; modifiers X`, the tilde keys `CSI n ; modifiers ~`). Without it, they send their
///   legacy bytes and only their releases are escape codes.
/// - Repeats and releases are `:2` and `:3` on the modifiers (`CSI 119 ; 1 : 3 u`).
/// - Alternate keys add the shifted key of a shifted letter (`CSI 97 : 65 ; 2 u`), and what
///   [`encode_progressive_key`]'s alternates know.
/// - Associated text (with all keys as escape codes) adds a press's or repeat's text
///   (`CSI 97 ; 2 ; 65 u`).
///
/// A key's code is its unshifted form for ASCII letters; other characters arrive as the text
/// they type (`!`, not Shift+`1`), so they are reported by that character, the same on press
/// and release, unless [`encode_progressive_key`] is told the key.
#[must_use]
pub fn encode_progressive(
    stroke: &KeyStroke,
    kind: KeyEventKind,
    keyboard_flags: u8,
    application_cursor: bool,
) -> Option<Vec<u8>> {
    encode_progressive_key(
        stroke,
        KeyAlternates::default(),
        kind,
        keyboard_flags,
        application_cursor,
    )
}

/// [`encode_progressive`] for a key whose `alternates` are known.
///
/// A symbol typed with Shift is then reported as the protocol names it, by its unshifted key
/// with Shift (Ctrl+Shift+`-` is `CSI 45 ; 6 u`, with alternate keys `CSI 45 : 95 ; 6 u`), and
/// alternate keys add the US layout's key where it differs (`CSI 1089 : : 99 ; 5 u`).
#[must_use]
pub fn encode_progressive_key(
    stroke: &KeyStroke,
    alternates: KeyAlternates,
    kind: KeyEventKind,
    keyboard_flags: u8,
    application_cursor: bool,
) -> Option<Vec<u8>> {
    let report_events = keyboard_flags & flags::REPORT_EVENT_TYPES != 0;
    let all_keys = keyboard_flags & flags::REPORT_ALL_KEYS_AS_ESCAPE_CODES != 0;
    let disambiguate = all_keys || keyboard_flags & flags::DISAMBIGUATE_ESCAPE_CODES != 0;
    let kind = match kind {
        KeyEventKind::Release if !report_events => return None,
        KeyEventKind::Repeat if !report_events => KeyEventKind::Press,
        kind => kind,
    };
    let stroke = stroke.binding();
    let mods = stroke.modifiers;
    let only_shift = !(mods.ctrl || mods.alt || mods.super_key || mods.hyper || mods.meta);
    let text_key = matches!(stroke.key, KeyCode::Char(_) | KeyCode::Space) && only_shift;
    let legacy_exempt = matches!(
        stroke.key,
        KeyCode::Enter | KeyCode::Tab | KeyCode::Backspace
    ) && mods.is_empty();
    if !all_keys {
        // The protocol knows no legacy form of F13 and up: press and release are both `CSI u`.
        let legacy_on_press = !matches!(stroke.key, KeyCode::F(13..))
            && (text_key
                || legacy_exempt
                || !disambiguate
                || (mods.is_empty()
                    && kind == KeyEventKind::Press
                    && stroke.key != KeyCode::Escape));
        if kind != KeyEventKind::Release && legacy_on_press {
            return crate::legacy::encode_with_modes(&stroke, application_cursor, false);
        }
        if kind == KeyEventKind::Release && legacy_exempt {
            return None;
        }
    }
    let text = (all_keys
        && keyboard_flags & flags::REPORT_ASSOCIATED_TEXT != 0
        && kind != KeyEventKind::Release
        && text_key)
        .then(|| typed_char(stroke))
        .flatten();
    let KeyCode::Char(ch) = stroke.key else {
        return escape_code(
            stroke.key,
            modifier_param(mods),
            kind,
            Alternates::NONE,
            text,
        );
    };
    let unshifted = alternates
        .unshifted
        .filter(|unshifted| alternates.shift && !mods.shift && *unshifted != ch);
    let (key, shifted, mods) = unshifted.map_or_else(
        || {
            let upper = ch.to_uppercase().next().filter(|upper| *upper != ch);
            (ch, upper.filter(|_| mods.shift), mods)
        },
        |unshifted| {
            let mods = Modifiers {
                shift: true,
                ..mods
            };
            (unshifted, Some(ch), mods)
        },
    );
    let reported = if keyboard_flags & flags::REPORT_ALTERNATE_KEYS == 0 {
        Alternates::NONE
    } else {
        Alternates {
            shifted,
            base_layout: alternates.base_layout.filter(|base| *base != key),
        }
    };
    escape_code(
        KeyCode::Char(key),
        modifier_param(mods),
        kind,
        reported,
        text,
    )
}

/// The text a text-producing key types: a shifted letter is its uppercase.
fn typed_char(stroke: KeyStroke) -> Option<char> {
    match stroke.key {
        KeyCode::Char(ch) if stroke.modifiers.shift => ch.to_uppercase().next(),
        KeyCode::Char(ch) => Some(ch),
        KeyCode::Space => Some(' '),
        _ => None,
    }
}

/// The number and final byte of `key`'s escape code, from the protocol's functional key table.
fn key_number_and_final(key: KeyCode) -> Option<(u32, char)> {
    Some(match key {
        KeyCode::Char(ch) => (u32::from(ch), 'u'),
        KeyCode::Space => (32, 'u'),
        KeyCode::Enter => (13, 'u'),
        KeyCode::Tab => (9, 'u'),
        KeyCode::Backspace => (127, 'u'),
        KeyCode::Escape => (27, 'u'),
        KeyCode::Insert => (2, '~'),
        KeyCode::Delete => (3, '~'),
        KeyCode::PageUp => (5, '~'),
        KeyCode::PageDown => (6, '~'),
        KeyCode::Up => (1, 'A'),
        KeyCode::Down => (1, 'B'),
        KeyCode::Right => (1, 'C'),
        KeyCode::Left => (1, 'D'),
        KeyCode::Home => (1, 'H'),
        KeyCode::End => (1, 'F'),
        KeyCode::F(1) => (1, 'P'),
        KeyCode::F(2) => (1, 'Q'),
        // `CSI R` is a cursor position report: F3 is `CSI 13 ~`.
        KeyCode::F(3) => (13, '~'),
        KeyCode::F(4) => (1, 'S'),
        KeyCode::F(5) => (15, '~'),
        KeyCode::F(6) => (17, '~'),
        KeyCode::F(7) => (18, '~'),
        KeyCode::F(8) => (19, '~'),
        KeyCode::F(9) => (20, '~'),
        KeyCode::F(10) => (21, '~'),
        KeyCode::F(11) => (23, '~'),
        KeyCode::F(12) => (24, '~'),
        // F13 to F35 have private-use codes.
        KeyCode::F(n @ 13..=35) => (57376 + u32::from(n - 13), 'u'),
        KeyCode::F(_) => return None,
    })
}

/// The alternate keys an escape code reports beside the key.
#[derive(Clone, Copy)]
struct Alternates {
    shifted: Option<char>,
    base_layout: Option<char>,
}

impl Alternates {
    const NONE: Self = Self {
        shifted: None,
        base_layout: None,
    };
}

/// `CSI number[:shifted[:base]] ; modifiers[:event] ; text final`, each part left out when it is the
/// default and nothing after it is present (`CSI A`, `CSI 97 u`).
fn escape_code(
    key: KeyCode,
    modifier: u8,
    kind: KeyEventKind,
    alternates: Alternates,
    text: Option<char>,
) -> Option<Vec<u8>> {
    use std::fmt::Write as _;
    let (number, final_char) = key_number_and_final(key)?;
    let event = match kind {
        KeyEventKind::Press => None,
        KeyEventKind::Repeat => Some(2),
        KeyEventKind::Release => Some(3),
    };
    let modifiers_needed = modifier != 1 || event.is_some();
    let mut out = String::from("\x1b[");
    if number != 1 || final_char == 'u' || modifiers_needed || text.is_some() {
        let _ = write!(out, "{number}");
    }
    if let Some(shifted) = alternates.shifted {
        let _ = write!(out, ":{}", u32::from(shifted));
    }
    if let Some(base) = alternates.base_layout {
        let empty = if alternates.shifted.is_none() {
            ":"
        } else {
            ""
        };
        let _ = write!(out, "{empty}:{}", u32::from(base));
    }
    if modifiers_needed {
        let _ = write!(out, ";{modifier}");
        if let Some(event) = event {
            let _ = write!(out, ":{event}");
        }
    }
    if let Some(text) = text {
        if !modifiers_needed {
            out.push(';');
        }
        let _ = write!(out, ";{}", u32::from(text));
    }
    out.push(final_char);
    Some(out.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{KeyCode, KeyStroke, Modifiers};

    const SHIFT: Modifiers = Modifiers {
        shift: true,
        ..Modifiers::NONE
    };
    const CTRL: Modifiers = Modifiers {
        ctrl: true,
        ..Modifiers::NONE
    };
    const ALT: Modifiers = Modifiers {
        alt: true,
        ..Modifiers::NONE
    };
    const CTRL_SHIFT: Modifiers = Modifiers {
        ctrl: true,
        shift: true,
        ..Modifiers::NONE
    };

    /// Flags, key, modifiers, kind, cursor key mode, and the bytes expected.
    type Case = (
        u8,
        KeyCode,
        Modifiers,
        KeyEventKind,
        bool,
        Option<&'static str>,
    );

    /// `key` with `mods` as a `kind` event, encoded for `flags`, as text for readable failures.
    fn progressive(
        flags: u8,
        key: KeyCode,
        mods: Modifiers,
        kind: KeyEventKind,
        cursor: bool,
    ) -> Option<String> {
        encode_progressive(&KeyStroke::with_modifiers(key, mods), kind, flags, cursor)
            .map(|bytes| String::from_utf8(bytes).unwrap())
    }

    /// Flags x key x kind -> exact bytes, as kitty sends them (the protocol's own examples
    /// among them: `ctrl+shift+i` is `CSI 105;6u`, `shift+a` with text is `CSI 97;2;65u`).
    #[test]
    fn progressive_encoding_matches_the_protocol() {
        use KeyEventKind::{Press, Release, Repeat};
        let none = Modifiers::NONE;
        let char = KeyCode::Char;
        let cases: &[Case] = &[
            // Disambiguate: text and Enter/Tab/Backspace stay legacy, the rest escape codes.
            (1, char('a'), none, Press, false, Some("a")),
            (1, char('a'), SHIFT, Press, false, Some("A")),
            (1, char('A'), SHIFT, Press, false, Some("A")),
            (1, char('a'), none, Release, false, None),
            (1, char('a'), none, Repeat, false, Some("a")),
            (1, KeyCode::Escape, none, Press, false, Some("\x1b[27u")),
            (1, char('a'), CTRL, Press, false, Some("\x1b[97;5u")),
            (1, char('a'), ALT, Press, false, Some("\x1b[97;3u")),
            (1, char('i'), CTRL_SHIFT, Press, false, Some("\x1b[105;6u")),
            (1, KeyCode::Enter, none, Press, false, Some("\r")),
            (1, KeyCode::Tab, none, Press, false, Some("\t")),
            (1, KeyCode::Backspace, none, Press, false, Some("\x7f")),
            (1, KeyCode::Enter, CTRL, Press, false, Some("\x1b[13;5u")),
            (1, KeyCode::Tab, SHIFT, Press, false, Some("\x1b[9;2u")),
            (1, KeyCode::Up, none, Press, false, Some("\x1b[A")),
            (1, KeyCode::Up, none, Press, true, Some("\x1bOA")),
            (1, KeyCode::Up, CTRL, Press, false, Some("\x1b[1;5A")),
            (1, KeyCode::F(3), SHIFT, Press, false, Some("\x1b[13;2~")),
            (1, KeyCode::Delete, CTRL, Press, false, Some("\x1b[3;5~")),
            // Event types: text keys press as text, release as escape codes.
            (3, char('w'), none, Press, false, Some("w")),
            (3, char('w'), none, Repeat, false, Some("w")),
            (3, char('w'), none, Release, false, Some("\x1b[119;1:3u")),
            (3, char('w'), SHIFT, Release, false, Some("\x1b[119;2:3u")),
            (3, char('a'), CTRL, Repeat, false, Some("\x1b[97;5:2u")),
            (
                3,
                KeyCode::Escape,
                none,
                Release,
                false,
                Some("\x1b[27;1:3u"),
            ),
            (3, KeyCode::Up, none, Release, false, Some("\x1b[1;1:3A")),
            (3, KeyCode::PageUp, none, Repeat, false, Some("\x1b[5;1:2~")),
            // Enter, Tab and Backspace have no releases without all keys as escape codes.
            (3, KeyCode::Enter, none, Release, false, None),
            (3, KeyCode::Backspace, none, Release, false, None),
            // Event types alone: presses stay legacy, releases are escape codes.
            (2, char('a'), CTRL, Press, false, Some("\x01")),
            (2, char('a'), CTRL, Release, false, Some("\x1b[97;5:3u")),
            // All keys as escape codes.
            (11, char('w'), none, Press, false, Some("\x1b[119u")),
            (11, char('w'), none, Repeat, false, Some("\x1b[119;1:2u")),
            (11, char('w'), none, Release, false, Some("\x1b[119;1:3u")),
            (11, KeyCode::Enter, none, Press, false, Some("\x1b[13u")),
            (
                11,
                KeyCode::Enter,
                none,
                Release,
                false,
                Some("\x1b[13;1:3u"),
            ),
            (11, KeyCode::Up, none, Press, true, Some("\x1b[A")),
            (11, KeyCode::F(1), none, Press, false, Some("\x1b[P")),
            (11, KeyCode::Insert, none, Press, false, Some("\x1b[2~")),
            (8, KeyCode::Space, none, Press, false, Some("\x1b[32u")),
            // Without event types, a repeat is a press and a release is not sent.
            (8, char('w'), none, Repeat, false, Some("\x1b[119u")),
            (8, char('w'), none, Release, false, None),
            // Associated text, on presses and repeats of text keys only.
            (24, char('a'), SHIFT, Press, false, Some("\x1b[97;2;65u")),
            (24, char('a'), none, Press, false, Some("\x1b[97;;97u")),
            (26, char('a'), SHIFT, Release, false, Some("\x1b[97;2:3u")),
            (24, char('a'), CTRL, Press, false, Some("\x1b[97;5u")),
            // Alternate keys: the shifted key of a shifted letter.
            (
                5,
                char('a'),
                CTRL_SHIFT,
                Press,
                false,
                Some("\x1b[97:65;6u"),
            ),
            (5, char('a'), CTRL, Press, false, Some("\x1b[97;5u")),
            (28, char('a'), SHIFT, Press, false, Some("\x1b[97:65;2;65u")),
            (13, KeyCode::F(13), none, Press, false, Some("\x1b[57376u")),
            (1, KeyCode::F(13), none, Press, false, Some("\x1b[57376u")),
            (1, KeyCode::F(5), none, Press, false, Some("\x1b[15~")),
            // Not disambiguated, a modified key keeps its legacy form.
            (2, KeyCode::Left, CTRL, Press, false, Some("\x1b[1;5D")),
            (2, char('/'), CTRL, Press, false, Some("\x1f")),
        ];
        for &(flags, key, mods, kind, cursor, expected) in cases {
            assert_eq!(
                progressive(flags, key, mods, kind, cursor).as_deref(),
                expected,
                "flags {flags} {key:?} {mods:?} {kind:?}"
            );
        }
    }

    /// F13 has no legacy form in the protocol: press and release name the same key, also for a
    /// program that only asked for event types.
    #[test]
    fn f13_is_one_key_with_event_types_alone() {
        for (modifiers, kind, expected) in [
            (Modifiers::NONE, KeyEventKind::Press, "\x1b[57376u"),
            (SHIFT, KeyEventKind::Press, "\x1b[57376;2u"),
            (Modifiers::NONE, KeyEventKind::Release, "\x1b[57376;1:3u"),
        ] {
            assert_eq!(
                progressive(2, KeyCode::F(13), modifiers, kind, false).as_deref(),
                Some(expected)
            );
        }
    }

    /// A key whose alternates are known is named by its unshifted key, and with alternate keys
    /// by its shifted and US-layout keys too; text and legacy presses are as without them.
    #[test]
    fn known_alternates_name_the_key_the_protocol_does() {
        let encode = |flags, key: char, modifiers, alternates| {
            let bytes = encode_progressive_key(
                &KeyStroke::with_modifiers(KeyCode::Char(key), modifiers),
                alternates,
                KeyEventKind::Press,
                flags,
                false,
            );
            String::from_utf8(bytes.unwrap()).unwrap()
        };
        let minus = KeyAlternates {
            unshifted: Some('-'),
            base_layout: Some('-'),
            shift: true,
        };
        assert_eq!(encode(1, '_', CTRL, minus), "\x1b[45;6u");
        assert_eq!(encode(5, '_', CTRL, minus), "\x1b[45:95;6u");
        assert_eq!(encode(1, '_', Modifiers::NONE, minus), "_");
        assert_eq!(encode(28, '_', Modifiers::NONE, minus), "\x1b[45:95;2;95u");
        let cyrillic = KeyAlternates {
            unshifted: Some('с'),
            base_layout: Some('c'),
            shift: false,
        };
        assert_eq!(encode(1, 'с', CTRL, cyrillic), "\x1b[1089;5u");
        assert_eq!(encode(5, 'с', CTRL, cyrillic), "\x1b[1089::99;5u");
        let shifted = KeyAlternates {
            shift: true,
            ..cyrillic
        };
        assert_eq!(encode(5, 'С', CTRL, shifted), "\x1b[1089:1057:99;6u");
        // A character another level types (AltGr) stays the key's name.
        let at = KeyAlternates {
            unshifted: Some('q'),
            base_layout: Some('q'),
            shift: false,
        };
        assert_eq!(encode(8, '@', Modifiers::NONE, at), "\x1b[64u");
    }

    /// What the progressive encoder writes, the decoder reads back as the same event.
    #[test]
    fn progressive_escape_codes_decode_to_the_same_event() {
        for kind in [
            KeyEventKind::Press,
            KeyEventKind::Repeat,
            KeyEventKind::Release,
        ] {
            for (key, mods) in [
                (KeyCode::Char('w'), Modifiers::NONE),
                (KeyCode::Char('a'), CTRL_SHIFT),
                (KeyCode::Escape, ALT),
                (KeyCode::Left, CTRL),
                (KeyCode::PageDown, SHIFT),
            ] {
                let bytes =
                    encode_progressive(&KeyStroke::with_modifiers(key, mods), kind, 11, false)
                        .unwrap();
                let decoded = decode(&bytes).unwrap();
                assert_eq!(
                    (decoded.stroke, decoded.kind, decoded.consumed),
                    (KeyStroke::with_modifiers(key, mods), kind, bytes.len()),
                    "{bytes:?}"
                );
            }
        }
    }

    #[test]
    fn event_kinds_are_preserved_for_all_enhanced_key_forms() {
        for (suffix, kind) in [
            ("", KeyEventKind::Press),
            (":1", KeyEventKind::Press),
            (":2", KeyEventKind::Repeat),
            (":3", KeyEventKind::Release),
        ] {
            for (code, final_byte) in [("97", 'u'), ("1", 'A'), ("3", '~')] {
                let sequence = format!("\x1b[{code};5{suffix}{final_byte}");
                let decoded = decode(sequence.as_bytes()).unwrap();
                assert_eq!(decoded.kind, kind, "{sequence:?}");
                assert!(decoded.stroke.modifiers.ctrl);
                assert_eq!(decoded.consumed, sequence.len());
            }
        }
        assert_eq!(decode(b"\x1b[97u").unwrap().kind, KeyEventKind::Press);
        assert_eq!(
            decode(b"\x1b[97:65;2:3u").unwrap().kind,
            KeyEventKind::Release
        );
        for sequence in [b"\x1b[97;1:0u", b"\x1b[97;1:4u"] {
            assert!(decode(sequence).is_none());
        }
    }

    #[test]
    fn decode_colon_event_and_alternate_key_fields() {
        let event = decode(b"\x1b[97;5:1u").expect("Ctrl-a press subparameter");
        assert_eq!(event.stroke.key, KeyCode::Char('a'));
        assert!(event.stroke.modifiers.ctrl);
        let alternate = decode(b"\x1b[97:65;2u").expect("alternate shifted key");
        assert_eq!(alternate.stroke.key, KeyCode::Char('a'));
        assert!(alternate.stroke.modifiers.shift);
        assert!(decode(b"\x1b[97;bad:1u").is_none());
    }

    /// Tab, Escape and F13 are keys, not what another key types with Shift, so the stroke is the
    /// reported key's, which its own encoding decodes to again.
    #[test]
    fn a_key_that_types_nothing_is_no_shifted_character() {
        for sequence in [
            b"\x1b[2:9;6u".as_slice(),
            b"\x1b[49:27;2u",
            b"\x1b[49:57376;2u",
        ] {
            let stroke = decode(sequence).expect("a stroke").stroke;
            assert!(
                matches!(stroke.key, KeyCode::Char('\u{2}' | '1')),
                "{stroke:?}"
            );
            let again = decode(&encode(&stroke).expect("encoded")).expect("decoded");
            assert_eq!(again.stroke.binding(), stroke.binding());
        }
    }

    #[test]
    fn modifier_param_none() {
        assert_eq!(modifier_param(Modifiers::NONE), 1);
    }

    #[test]
    fn modifier_param_ctrl() {
        assert_eq!(
            modifier_param(Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            }),
            5
        );
    }

    #[test]
    fn modifier_param_command_like_modifiers_are_distinct() {
        assert_eq!(
            modifier_param(Modifiers {
                super_key: true,
                ..Modifiers::NONE
            }),
            9
        );
        assert_eq!(
            modifier_param(Modifiers {
                hyper: true,
                ..Modifiers::NONE
            }),
            17
        );
        assert_eq!(
            modifier_param(Modifiers {
                meta: true,
                ..Modifiers::NONE
            }),
            33
        );
    }

    #[test]
    fn modifier_param_roundtrip() {
        let cases = [
            Modifiers::NONE,
            Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
            Modifiers {
                alt: true,
                ..Modifiers::NONE
            },
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
            Modifiers {
                super_key: true,
                ..Modifiers::NONE
            },
            Modifiers {
                ctrl: true,
                shift: true,
                alt: true,
                super_key: true,
                hyper: true,
                meta: true,
            },
        ];
        for m in &cases {
            let param = modifier_param(*m);
            let decoded = modifiers_from_param(param).expect("valid param");
            assert_eq!(*m, decoded, "roundtrip failed for param {param}");
        }
    }

    #[test]
    fn modifiers_from_param_zero_is_none() {
        assert!(modifiers_from_param(0).is_none());
    }

    #[test]
    fn modifiers_from_param_preserves_hyper_and_meta_distinctly() {
        let hyper = modifiers_from_param(17).expect("valid hyper modifier param");
        assert!(hyper.hyper);
        assert!(!hyper.super_key);
        assert!(!hyper.meta);

        let meta = modifiers_from_param(33).expect("valid meta modifier param");
        assert!(meta.meta);
        assert!(!meta.super_key);
        assert!(!meta.hyper);
    }

    #[test]
    fn encode_ctrl_enter() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Enter,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1b[13;5u");
    }

    #[test]
    fn encode_shift_enter() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Enter,
            Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1b[13;2u");
    }

    #[test]
    fn encode_ctrl_shift_enter() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Enter,
            Modifiers {
                ctrl: true,
                shift: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1b[13;6u");
    }

    #[test]
    fn encode_bare_enter() {
        let stroke = KeyStroke::simple(KeyCode::Enter);
        assert_eq!(encode(&stroke).unwrap(), b"\x1b[13u");
    }

    #[test]
    fn encode_ctrl_tab() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Tab,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1b[9;5u");
    }

    #[test]
    fn encode_ctrl_backspace() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Backspace,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1b[127;5u");
    }

    #[test]
    fn encode_ctrl_up() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Up,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1b[1;5A");
    }

    #[test]
    fn encode_alt_left() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Left,
            Modifiers {
                alt: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1b[1;3D");
    }

    #[test]
    fn encode_ctrl_page_up() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::PageUp,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1b[5;5~");
    }

    #[test]
    fn encode_ctrl_home() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Home,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(encode(&stroke).unwrap(), b"\x1b[1;5H");
    }

    #[test]
    fn decode_ctrl_enter() {
        let result = decode(b"\x1b[13;5u").unwrap();
        assert_eq!(result.consumed, 7);
        assert_eq!(result.stroke.key, KeyCode::Enter);
        assert!(result.stroke.modifiers.ctrl);
        assert!(!result.stroke.modifiers.shift);
    }

    #[test]
    fn decode_shift_enter() {
        let result = decode(b"\x1b[13;2u").unwrap();
        assert_eq!(result.stroke.key, KeyCode::Enter);
        assert!(result.stroke.modifiers.shift);
    }

    #[test]
    fn decode_bare_csi_u_enter() {
        let result = decode(b"\x1b[13u").unwrap();
        assert_eq!(result.stroke.key, KeyCode::Enter);
        assert!(result.stroke.modifiers.is_empty());
    }

    #[test]
    fn decode_ctrl_tab() {
        let result = decode(b"\x1b[9;5u").unwrap();
        assert_eq!(result.stroke.key, KeyCode::Tab);
        assert!(result.stroke.modifiers.ctrl);
    }

    #[test]
    fn decode_ctrl_up() {
        let result = decode(b"\x1b[1;5A").unwrap();
        assert_eq!(result.stroke.key, KeyCode::Up);
        assert!(result.stroke.modifiers.ctrl);
    }

    #[test]
    fn decode_ctrl_page_up() {
        let result = decode(b"\x1b[5;5~").unwrap();
        assert_eq!(result.stroke.key, KeyCode::PageUp);
        assert!(result.stroke.modifiers.ctrl);
    }

    #[test]
    fn decode_shift_arrow_left() {
        let result = decode(b"\x1b[1;2D").unwrap();
        assert_eq!(result.stroke.key, KeyCode::Left);
        assert!(result.stroke.modifiers.shift);
    }

    #[test]
    fn decode_incomplete_returns_none() {
        // Incomplete CSI sequence.
        assert!(decode(b"\x1b[").is_none());
        assert!(decode(b"\x1b[13").is_none());
        assert!(decode(b"\x1b[13;").is_none());
        assert!(decode(b"\x1b[13;5").is_none());
    }

    /// Terminals number Home and End in two ways.
    #[test]
    fn decode_numbered_home_and_end() {
        for (bytes, key) in [
            (b"\x1b[1~", KeyCode::Home),
            (b"\x1b[7~", KeyCode::Home),
            (b"\x1b[4~", KeyCode::End),
            (b"\x1b[8~", KeyCode::End),
        ] {
            assert_eq!(decode(bytes).unwrap().stroke, KeyStroke::simple(key));
        }
        let ctrl_home = decode(b"\x1b[1;5~").unwrap().stroke;
        assert_eq!(ctrl_home, crate::parse_key_stroke("ctrl+home").unwrap());
    }

    /// Xterm's `modifyOtherKeys` names a key by what it types.
    #[test]
    fn decode_xterm_modified_keys() {
        for (bytes, binding) in [
            (&b"\x1b[27;2;32~"[..], "shift+space"),
            (b"\x1b[27;5;32~", "ctrl+space"),
            (b"\x1b[27;5;13~", "ctrl+enter"),
            (b"\x1b[27;6;65~", "ctrl+shift+a"),
            (b"\x1b[27;6;43~", "ctrl+plus"),
        ] {
            let decoded = decode(bytes).unwrap();
            assert_eq!(decoded.consumed, bytes.len());
            assert_eq!(
                decoded.stroke.binding(),
                crate::parse_key_stroke(binding).unwrap(),
                "{binding}"
            );
        }
        assert!(decode(b"\x1b[27;5~").is_none());
    }

    #[test]
    fn decode_not_csi_returns_none() {
        assert!(decode(b"\x1b").is_none());
        assert!(decode(b"hello").is_none());
    }

    #[test]
    fn decode_plain_arrow_returns_none() {
        // Plain arrow without modifier parameter should return None so legacy
        // decoder can handle it.
        assert!(decode(b"\x1b[A").is_none());
    }

    #[test]
    fn roundtrip_ctrl_enter() {
        let original = KeyStroke::with_modifiers(
            KeyCode::Enter,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        let encoded = encode(&original).unwrap();
        let decoded = decode(&encoded).unwrap();
        assert_eq!(decoded.stroke, original);
        assert_eq!(decoded.consumed, encoded.len());
    }

    #[test]
    fn roundtrip_ctrl_shift_tab() {
        let original = KeyStroke::with_modifiers(
            KeyCode::Tab,
            Modifiers {
                ctrl: true,
                shift: true,
                ..Modifiers::NONE
            },
        );
        let encoded = encode(&original).unwrap();
        let decoded = decode(&encoded).unwrap();
        assert_eq!(decoded.stroke, original);
    }

    #[test]
    fn roundtrip_ctrl_up() {
        let original = KeyStroke::with_modifiers(
            KeyCode::Up,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        let encoded = encode(&original).unwrap();
        let decoded = decode(&encoded).unwrap();
        assert_eq!(decoded.stroke, original);
    }

    #[test]
    fn roundtrip_ctrl_page_down() {
        let original = KeyStroke::with_modifiers(
            KeyCode::PageDown,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        let encoded = encode(&original).unwrap();
        let decoded = decode(&encoded).unwrap();
        assert_eq!(decoded.stroke, original);
    }

    #[test]
    fn roundtrip_ctrl_delete() {
        let original = KeyStroke::with_modifiers(
            KeyCode::Delete,
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        let encoded = encode(&original).unwrap();
        let decoded = decode(&encoded).unwrap();
        assert_eq!(decoded.stroke, original);
    }

    #[test]
    fn decode_char_csi_u() {
        // ESC [ 97 ; 5 u = Ctrl+a
        let result = decode(b"\x1b[97;5u").unwrap();
        assert_eq!(result.stroke.key, KeyCode::Char('a'));
        assert!(result.stroke.modifiers.ctrl);
    }

    #[test]
    fn decode_extra_bytes_after_sequence() {
        // Only consume the sequence, leave the rest.
        let result = decode(b"\x1b[13;5ufoo").unwrap();
        assert_eq!(result.consumed, 7);
        assert_eq!(result.stroke.key, KeyCode::Enter);
    }
}
