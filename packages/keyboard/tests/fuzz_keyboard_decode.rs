//! Deterministic adversarial fuzzer for `bmux_keyboard` CSI-u and legacy
//! escape decoders, plus `encode -> decode` round-trip checks.

use bmux_keyboard::{KeyCode, KeyStroke, Modifiers, encode, legacy};
use std::time::{Duration, Instant};

struct XorShift64(u64);

impl XorShift64 {
    const fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x0123_4567_89ab_cdef
        } else {
            seed
        })
    }

    const fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    #[allow(clippy::cast_possible_truncation)]
    const fn next_u32(&mut self) -> u32 {
        self.next_u64() as u32
    }

    fn pick<T: Copy>(&mut self, slice: &[T]) -> T {
        let index = (self.next_u32() as usize) % slice.len();
        slice[index]
    }

    fn range(&mut self, lo: usize, hi_exclusive: usize) -> usize {
        if hi_exclusive <= lo {
            return lo;
        }
        lo + (self.next_u32() as usize) % (hi_exclusive - lo)
    }
}

fn generate_key_bytes(rng: &mut XorShift64) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    match rng.next_u32() % 5 {
        0 => {
            // Structured CSI-u fuzz
            out.extend_from_slice(b"\x1b[");
            let len = rng.range(1, 20);
            for _ in 0..len {
                out.push(rng.pick(b"0123456789;:u~ABCDFHOPQRS"));
            }
            out.push(rng.pick(b"u~ABCDFH"));
        }
        1 => {
            // SS3 / ESC prefix
            out.push(0x1b);
            let len = rng.range(0, 8);
            for _ in 0..len {
                #[allow(clippy::cast_possible_truncation)]
                out.push(rng.next_u32() as u8);
            }
        }
        2 => {
            // Huge numeric parameters
            out.extend_from_slice(b"\x1b[999999999999;999999999999u");
        }
        3 => {
            // Surrogate / invalid unicode codepoints in CSI-u
            out.extend_from_slice(rng.pick(&[
                b"\x1b[55296;5u".as_slice(),
                b"\x1b[0;0u".as_slice(),
                b"\x1b[1114112u".as_slice(),
                b"\x1b[;5u".as_slice(),
                b"\x1b[97:65;2:1u".as_slice(),
            ]));
        }
        _ => {
            let len = rng.range(0, 24);
            for _ in 0..len {
                #[allow(clippy::cast_possible_truncation)]
                out.push(rng.next_u32() as u8);
            }
        }
    }
    out
}

#[test]
fn fuzz_keyboard_decoders_never_panic_and_bound_consumed_len() {
    let started = Instant::now();
    let mut rng = XorShift64::new(0xfeed_face_dead_beef);

    for _ in 0..10_000 {
        let bytes = generate_key_bytes(&mut rng);
        if let Some(decoded) = legacy::decode_escape(&bytes) {
            assert!(decoded.consumed <= bytes.len());
        }
        if let Some(&first) = bytes.first() {
            let _ = legacy::decode_single(first);
        }
        #[cfg(feature = "csi-u")]
        if let Some(decoded) = bmux_keyboard::csi_u::decode(&bytes) {
            assert!(decoded.consumed <= bytes.len());
        }
    }

    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn fuzz_keyboard_encode_decode_stability() {
    let keys = [
        KeyCode::Char('a'),
        KeyCode::Char('Z'),
        KeyCode::Char('1'),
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
        KeyCode::F(12),
    ];

    for &key in &keys {
        for bits in 0..64_u8 {
            let modifiers = Modifiers {
                shift: bits & 1 != 0,
                alt: bits & 2 != 0,
                ctrl: bits & 4 != 0,
                super_key: bits & 8 != 0,
                hyper: bits & 16 != 0,
                meta: bits & 32 != 0,
            };
            let stroke = KeyStroke::with_modifiers(key, modifiers);

            if let Some(encoded) = encode::encode_key(&stroke, false) {
                if encoded.first() == Some(&0x1b) {
                    let _ = legacy::decode_escape(&encoded);
                } else if encoded.len() == 1 {
                    let _ = legacy::decode_single(encoded[0]);
                }
            }

            #[cfg(feature = "csi-u")]
            if let Some(encoded) = bmux_keyboard::csi_u::encode(&stroke) {
                let decoded = bmux_keyboard::csi_u::decode(&encoded).unwrap_or_else(|| {
                    panic!("failed to decode encoded CSI-u for {stroke:?}: {encoded:?}")
                });
                assert_eq!(decoded.consumed, encoded.len());
            }
        }
    }
}
