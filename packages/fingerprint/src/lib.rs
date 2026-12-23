//! A fast fixed-key hasher for fingerprints within one build: layout fingerprints, identity
//! lookups, and the contents of an image.
//!
//! It mixes 8-byte words with a multiply each, and long byte strings 64 bytes at a time,
//! so a short key costs a few instructions a word and a long one a fraction of `SipHash`'s time.
//! It has a fixed key, so the same input hashes the same in every process.
//!
//! It is not keyed against chosen inputs. Where someone else chooses them, take an equal
//! fingerprint as a hint and compare the inputs themselves.
//!
//! The values are not a format: do not store them or send them to another build.

#![forbid(unsafe_code)]
#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use std::hash::Hasher;

/// See the [module documentation](self).
#[derive(Debug, Clone, Copy)]
pub struct Fingerprint(u64);

impl Fingerprint {
    const K: u64 = 0x517c_c1b7_2722_0a95;

    /// A hasher that has hashed nothing.
    #[must_use]
    pub const fn new() -> Self {
        Self(LANES[0])
    }

    const fn mix(&mut self, word: u64) {
        self.0 = folded_product(self.0 ^ word, Self::K);
    }

    /// Mix whole blocks. Each lane waits only for itself, so the CPU works on all of them at
    /// once; a lane multiplies two words together.
    fn mix_blocks(&mut self, blocks: &[[u8; BLOCK]]) {
        let mut lanes = LANES;
        for block in blocks {
            let words = block.as_chunks::<8>().0;
            for (lane, (pair, key)) in lanes
                .iter_mut()
                .zip(words.as_chunks::<2>().0.iter().zip(KEYS))
            {
                let [a, b] = pair.map(u64::from_le_bytes);
                *lane = folded_product(a ^ *lane, b ^ key);
            }
        }
        for lane in lanes {
            self.mix(lane);
        }
        self.mix(blocks.len() as u64);
    }
}

impl Default for Fingerprint {
    fn default() -> Self {
        Self::new()
    }
}

/// Both halves of `a * b` in one word. The low half alone would lose the highest bits: they
/// only carry upward.
#[allow(clippy::cast_possible_truncation)] // The low half, then the high one.
#[inline]
const fn folded_product(a: u64, b: u64) -> u64 {
    let product = a as u128 * b as u128;
    product as u64 ^ (product >> 64) as u64
}

/// The bytes [`Fingerprint::mix_blocks`] takes at a time: two words a lane.
const BLOCK: usize = LANES.len() * 16;

/// Where each lane starts: digits of pi, as are [`KEYS`].
const LANES: [u64; 4] = [
    0x243f_6a88_85a3_08d3,
    0x1319_8a2e_0370_7344,
    0xa409_3822_299f_31d0,
    0x082e_fa98_ec4e_6c89,
];

/// What each lane mixes into every second word. It differs from [`LANES`], or changing either
/// word of a pair the same way would look the same.
const KEYS: [u64; 4] = [
    0x4528_21e6_38d0_1377,
    0xbe54_66cf_34e9_0c6c,
    0xc0ac_29b7_c97c_50dd,
    0x3f84_d5b5_b547_0917,
];

impl Hasher for Fingerprint {
    fn write(&mut self, bytes: &[u8]) {
        let (blocks, bytes) = bytes.as_chunks::<BLOCK>();
        if !blocks.is_empty() {
            self.mix_blocks(blocks);
        }
        let (chunks, rest) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.mix(u64::from_le_bytes(*chunk));
        }
        let mut word = [0; 8];
        word[..rest.len()].copy_from_slice(rest);
        self.mix(u64::from_le_bytes(word) ^ (rest.len() as u64) << 56);
    }

    fn write_u8(&mut self, value: u8) {
        self.mix(u64::from(value));
    }

    fn write_u16(&mut self, value: u16) {
        self.mix(u64::from(value));
    }

    fn write_u32(&mut self, value: u32) {
        self.mix(u64::from(value));
    }

    fn write_u64(&mut self, value: u64) {
        self.mix(value);
    }

    fn write_usize(&mut self, value: usize) {
        self.mix(value as u64);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// What `hash` writes, fingerprinted.
pub fn fingerprint(hash: impl FnOnce(&mut Fingerprint)) -> u64 {
    let mut state = Fingerprint::new();
    hash(&mut state);
    state.finish()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn of(bytes: &[u8]) -> u64 {
        fingerprint(|state| state.write(bytes))
    }

    #[test]
    fn every_bit_and_the_length_count() {
        for length in [1, 7, 8, 63, 64, 65, 200, 512] {
            let mut bytes = vec![0; length];
            let mut seen = HashSet::from([of(&bytes)]);
            for bit in 0..length * 8 {
                bytes[bit / 8] ^= 1 << (bit % 8);
                assert!(seen.insert(of(&bytes)), "bit {bit} of {length} bytes");
                bytes[bit / 8] ^= 1 << (bit % 8);
            }
        }
        let zeros = [0; 1024];
        let lengths: HashSet<_> = (0..=zeros.len()).map(|n| of(&zeros[..n])).collect();
        assert_eq!(lengths.len(), zeros.len() + 1);
    }

    #[test]
    fn moved_blocks_count() {
        let bytes: Vec<u8> = (0..=255).collect();
        let mut moved = bytes.clone();
        moved.rotate_left(BLOCK);
        assert_ne!(of(&bytes), of(&moved));
        moved.copy_from_slice(&bytes);
        moved[..32].rotate_left(16);
        assert_ne!(of(&bytes), of(&moved));
    }

    /// The same in every process and on every architecture: simulations compare runs.
    #[test]
    fn values_are_fixed() {
        let bytes: Vec<u8> = (0..200).collect();
        assert_eq!(
            [of(b"bmux"), of(&bytes)],
            [0x97db_19f7_4204_364b, 0xc5aa_ecee_bc85_3932]
        );
    }
}

#[cfg(test)]
mod bench {
    use std::hash::DefaultHasher;
    use std::hint::black_box;

    use bmux_cpu_dispatch::testing::{report_header, report_throughput};

    use super::*;

    /// For `scripts/bench-kernels.sh`.
    #[test]
    #[ignore = "benchmark"]
    fn bench_kernels() {
        let bytes: Vec<u8> = (0..1_u64 << 20).flat_map(u64::to_le_bytes).collect();
        report_header();
        for (label, length) in [
            ("64 B", 64),
            ("1 KiB", 1 << 10),
            ("64 KiB", 64 << 10),
            ("8 MiB", 8 << 20),
        ] {
            // Short keys many times over, so a run is long enough to time.
            let keys = bytes[..(1 << 20).max(length)].chunks_exact(length);
            let total = keys.len() * length;
            report_throughput(&format!("SipHash-1-3, {label}"), total, || {
                for key in keys.clone() {
                    let mut hasher = DefaultHasher::new();
                    hasher.write(black_box(key));
                    black_box(hasher.finish());
                }
            });
            report_throughput(&format!("Fingerprint, {label}"), total, || {
                for key in keys.clone() {
                    black_box(of(black_box(key)));
                }
            });
        }
    }

    fn of(bytes: &[u8]) -> u64 {
        fingerprint(|state| state.write(bytes))
    }
}
