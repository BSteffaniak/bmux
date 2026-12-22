//! A fast fixed-key hasher for the framework's own fingerprints: layout fingerprints and
//! identity lookups in the picture cache, and the revisions the composition components declare.
//!
//! It mixes 8-byte words with a multiply and a rotate, so hashing an identity or a style costs a
//! few instructions a word where `SipHash` costs tens; it has a fixed key, so the same input hashes
//! the same in every process. It is not keyed against chosen inputs: it fingerprints the
//! framework's own data between frames, where nothing is chosen to collide.

use std::hash::Hasher;

/// See the [module documentation](self).
#[derive(Debug, Clone, Copy, Default)]
pub struct Fingerprint(u64);

impl Fingerprint {
    const K: u64 = 0x517c_c1b7_2722_0a95;

    /// A hasher that has hashed nothing.
    pub const fn new() -> Self {
        Self(0)
    }

    const fn mix(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}

impl Hasher for Fingerprint {
    fn write(&mut self, bytes: &[u8]) {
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
        report_throughput("SipHash-1-3, 8 MiB", bytes.len(), || {
            let mut hasher = DefaultHasher::new();
            hasher.write(black_box(&bytes));
            black_box(hasher.finish());
        });
        report_throughput("Fingerprint, 8 MiB", bytes.len(), || {
            let mut hasher = Fingerprint::new();
            hasher.write(black_box(&bytes));
            black_box(hasher.finish());
        });
    }
}
