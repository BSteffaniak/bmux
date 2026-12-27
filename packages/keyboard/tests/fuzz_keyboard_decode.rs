//! Seeded adversarial input for the CSI-u and legacy key decoders, and
//! encode -> decode round trips over every key and modifier combination.
//!
//! Needs the `csi-u` feature (declared as this target's required feature, so
//! without it the target is not built rather than passing vacuously). A
//! failing seed replays with `BMUX_TEST_SEED=<seed>`.

use bmux_keyboard::{KeyCode, KeyStroke, Modifiers, csi_u, encode, legacy};
use bmux_test_support::rng::{XorShift64, seeds};

const DEFAULT_SEEDS: u64 = 64;
const INPUTS_PER_SEED: usize = 2_000;

/// Keys the round trips cover: every `KeyCode` kind, function keys at both
/// ends of the SS3 and tilde ranges.
const KEYS: &[KeyCode] = &[
    KeyCode::Char('a'),
    KeyCode::Char('z'),
    KeyCode::Char('1'),
    KeyCode::Char('/'),
    KeyCode::Char('é'),
    KeyCode::Enter,
    KeyCode::Tab,
    KeyCode::Backspace,
    KeyCode::Escape,
    KeyCode::Space,
    KeyCode::Up,
    KeyCode::Down,
    KeyCode::Left,
    KeyCode::Right,
    KeyCode::Home,
    KeyCode::End,
    KeyCode::PageUp,
    KeyCode::PageDown,
    KeyCode::Insert,
    KeyCode::Delete,
    KeyCode::F(1),
    KeyCode::F(4),
    KeyCode::F(5),
    KeyCode::F(12),
];

/// Keys the legacy round trip covers besides [`KEYS`]: the characters Ctrl makes control codes
/// of, every function key, and one past them.
const LEGACY_KEYS: &[KeyCode] = &[
    KeyCode::Char('@'),
    KeyCode::Char('2'),
    KeyCode::Char('['),
    KeyCode::Char('\\'),
    KeyCode::Char(']'),
    KeyCode::Char('^'),
    KeyCode::Char('6'),
    KeyCode::Char('_'),
    KeyCode::Char('?'),
    KeyCode::F(2),
    KeyCode::F(3),
    KeyCode::F(6),
    KeyCode::F(7),
    KeyCode::F(8),
    KeyCode::F(9),
    KeyCode::F(10),
    KeyCode::F(11),
    KeyCode::F(13),
    KeyCode::F(14),
    KeyCode::F(15),
    KeyCode::F(16),
    KeyCode::F(17),
    KeyCode::F(18),
    KeyCode::F(19),
    KeyCode::F(20),
    KeyCode::F(21),
];

/// Number of modifier flags; combinations are `0..1 << MODIFIER_FLAGS`.
const MODIFIER_FLAGS: u32 = 6;

fn modifiers(bits: u32) -> Modifiers {
    let flag = |index: u32| bits & (1 << index) != 0;
    Modifiers {
        shift: flag(0),
        alt: flag(1),
        ctrl: flag(2),
        super_key: flag(3),
        hyper: flag(4),
        meta: flag(5),
    }
}

fn all_strokes() -> impl Iterator<Item = KeyStroke> {
    KEYS.iter().flat_map(|&key| {
        (0..1 << MODIFIER_FLAGS).map(move |bits| KeyStroke::with_modifiers(key, modifiers(bits)))
    })
}

const CSI_U_PARAM_BYTES: &[u8] = b"0123456789;:u~ABCDFHOPQRS";
const CSI_U_FINALS: &[u8] = b"u~ABCDFH";
const HOSTILE_SEQUENCES: &[&[u8]] = &[
    b"\x1b[999999999999;999999999999u",
    b"\x1b[55296;5u",
    b"\x1b[0;0u",
    b"\x1b[1114112u",
    b"\x1b[;5u",
    b"\x1b[97:65;2:1u",
];

fn generate_key_bytes(rng: &mut XorShift64) -> Vec<u8> {
    let mut out = Vec::new();
    match rng.range(0, 4) {
        0 => {
            out.extend_from_slice(b"\x1b[");
            for _ in 0..rng.range(1, 20) {
                out.push(*rng.pick(CSI_U_PARAM_BYTES));
            }
            out.push(*rng.pick(CSI_U_FINALS));
        }
        1 => {
            out.push(0x1b);
            let len = rng.range(0, 8);
            out.extend(rng.bytes(len));
        }
        2 => out.extend_from_slice(rng.pick(HOSTILE_SEQUENCES)),
        _ => {
            let len = rng.range(0, 24);
            out.extend(rng.bytes(len));
        }
    }
    out
}

#[test]
fn decoders_never_panic_and_bound_consumed_len() {
    for seed in seeds(DEFAULT_SEEDS) {
        let mut rng = XorShift64::new(seed);
        for _ in 0..INPUTS_PER_SEED {
            let bytes = generate_key_bytes(&mut rng);
            if let Some(decoded) = legacy::decode_escape(&bytes) {
                assert!(
                    (1..=bytes.len()).contains(&decoded.consumed),
                    "seed {seed}: legacy consumed {} of {bytes:?}",
                    decoded.consumed
                );
            }
            if let Some(decoded) = csi_u::decode(&bytes) {
                assert!(
                    (1..=bytes.len()).contains(&decoded.consumed),
                    "seed {seed}: CSI-u consumed {} of {bytes:?}",
                    decoded.consumed
                );
            }
            if let Some(&first) = bytes.first() {
                let (_, raw) = legacy::decode_single(first);
                assert_eq!(raw, [first], "seed {seed}: decode_single echo");
            }
        }
    }
}

#[test]
fn csi_u_encoding_round_trips_every_stroke() {
    for stroke in all_strokes() {
        // F13 and up have no CSI-u form; every key here does.
        let encoded =
            csi_u::encode(&stroke).unwrap_or_else(|| panic!("{stroke:?} has no CSI-u encoding"));
        let decoded = csi_u::decode(&encoded)
            .unwrap_or_else(|| panic!("CSI-u {encoded:?} for {stroke:?} does not decode"));
        assert_eq!(decoded.stroke, stroke, "CSI-u {encoded:?}");
        assert_eq!(
            decoded.kind,
            csi_u::KeyEventKind::Press,
            "CSI-u {encoded:?}"
        );
        assert_eq!(decoded.consumed, encoded.len(), "CSI-u {encoded:?}");
    }
}

/// Decode what legacy encoding sent for one key press.
fn decode_legacy(encoded: &[u8]) -> Option<KeyStroke> {
    match encoded {
        [0x1b, ..] => legacy::decode_escape(encoded)
            .filter(|decoded| decoded.consumed == encoded.len())
            .map(|decoded| decoded.stroke),
        [byte] => Some(legacy::decode_single(*byte).0),
        _ => None,
    }
}

fn legacy_encode(key: KeyCode, bits: u32) -> Option<Vec<u8>> {
    encode::encode_key(&KeyStroke::with_modifiers(key, modifiers(bits)), false)
}

/// Some modifier of the stroke leaves its legacy bytes unchanged.
fn modifier_changes_nothing(key: KeyCode, bits: u32) -> bool {
    (0..MODIFIER_FLAGS)
        .filter(|flag| bits & (1 << flag) != 0)
        .any(|flag| legacy_encode(key, bits & !(1 << flag)) == legacy_encode(key, bits))
}

/// The strokes legacy encoding cannot carry through its decoder, and why.
/// Every stroke a rule matches must really be lost, so a rule the encoder or
/// decoder outgrows fails instead of hiding a working round trip.
struct LossyRule {
    why: &'static str,
    loses: fn(KeyCode, u32) -> bool,
}

/// Whether `key` sends one byte (or character) unmodified, not an escape sequence.
const fn sends_a_byte(key: KeyCode) -> bool {
    matches!(
        key,
        KeyCode::Char(_)
            | KeyCode::Enter
            | KeyCode::Tab
            | KeyCode::Backspace
            | KeyCode::Escape
            | KeyCode::Space
    )
}

const LEGACY_LOSSY: &[LossyRule] = &[
    LossyRule {
        why: "a modifier that changes no byte is dropped: legacy has no super or \
         hyper, meta only on navigation and function keys, and no shifted or \
         control form of some other keys",
        loses: modifier_changes_nothing,
    },
    LossyRule {
        why: "Alt on keys that send a byte is an ESC prefix, which the legacy \
         decoder leaves to its caller",
        loses: |key, bits| modifiers(bits).alt && sends_a_byte(key),
    },
    LossyRule {
        why: "keys that share a control code decode as one of them",
        loses: |key, bits| {
            modifiers(bits).ctrl
                && matches!(
                    key,
                    KeyCode::Char('/' | '@' | '2' | '6' | '?' | '[') | KeyCode::Backspace
                )
        },
    },
    LossyRule {
        why: "non-ASCII characters are sent as UTF-8, which the legacy decoder \
         (single bytes and escape sequences) does not decode",
        loses: |key, _| matches!(key, KeyCode::Char(c) if !c.is_ascii()),
    },
    LossyRule {
        why: "a lone ESC starts every escape sequence, so the decoder waits for \
         more bytes (its callers resolve it with a timeout)",
        loses: |key, _| key == KeyCode::Escape,
    },
];

#[test]
fn legacy_encoding_round_trips_except_declared_losses() {
    for &key in KEYS.iter().chain(LEGACY_KEYS) {
        for bits in 0..1 << MODIFIER_FLAGS {
            let stroke = KeyStroke::with_modifiers(key, modifiers(bits));
            let Some(encoded) = legacy_encode(key, bits) else {
                assert_eq!(key, KeyCode::F(21), "has no legacy form");
                continue;
            };
            let decoded = decode_legacy(&encoded);
            match LEGACY_LOSSY.iter().find(|rule| (rule.loses)(key, bits)) {
                Some(LossyRule { why, .. }) => assert_ne!(
                    decoded,
                    Some(stroke),
                    "{stroke:?} round-trips through legacy {encoded:?}, yet is declared lossy: {why}"
                ),
                None => assert_eq!(decoded, Some(stroke), "legacy {encoded:?}"),
            }
        }
    }
}

/// Shift+letter in typed notation (`J` + Shift) is sent exactly as in binding
/// notation (`j` + Shift), by every encoder and with every other modifier.
#[test]
fn typed_and_binding_notations_encode_identically() {
    for letter in 'a'..='z' {
        for bits in 0..1 << MODIFIER_FLAGS {
            let mut mods = modifiers(bits);
            mods.shift = true;
            let binding = KeyStroke::with_modifiers(KeyCode::Char(letter), mods);
            let typed = binding.typed();
            assert_eq!(typed.key, KeyCode::Char(letter.to_ascii_uppercase()));
            assert_eq!(
                csi_u::encode(&typed),
                csi_u::encode(&binding),
                "{binding:?}"
            );
            assert_eq!(
                legacy::encode(&typed),
                legacy::encode(&binding),
                "{binding:?}"
            );
            for enhanced in [false, true] {
                assert_eq!(
                    encode::encode_key(&typed, enhanced),
                    encode::encode_key(&binding, enhanced),
                    "{binding:?} enhanced={enhanced}"
                );
            }
        }
    }
}
