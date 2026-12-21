//! Committed-state bookkeeping: one bit per granule, with word-at-a-time run search.
//!
//! Pure safe code, so its tests run under Miri.

use core::ops::Range;

const BITS: usize = u64::BITS as usize;

/// A fixed-length bitset with a running count of set bits.
#[derive(Debug)]
pub struct Granules {
    words: Box<[u64]>,
    len: usize,
    count: usize,
}

/// The mask of bits `[lo, hi)` within one word (`hi` may be 64).
#[inline]
const fn mask(lo: usize, hi: usize) -> u64 {
    let upper = if hi >= BITS { !0 } else { (1u64 << hi) - 1 };
    upper & !((1u64 << lo) - 1)
}

impl Granules {
    /// `len` clear bits.
    pub fn new(len: usize) -> Self {
        Self {
            words: vec![0; len.div_ceil(BITS)].into_boxed_slice(),
            len,
            count: 0,
        }
    }

    /// The number of bits.
    #[cfg(test)]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// The number of set bits.
    #[inline]
    pub const fn count(&self) -> usize {
        self.count
    }

    /// Bit `index`.
    #[cfg(test)]
    pub fn get(&self, index: usize) -> bool {
        self.words[index / BITS] >> (index % BITS) & 1 == 1
    }

    /// The first index in `[start, end)` whose bit equals `value`.
    #[inline]
    pub fn find(&self, start: usize, end: usize, value: bool) -> Option<usize> {
        debug_assert!(start <= end && end <= self.len);
        if start >= end {
            return None;
        }
        let flip = if value { 0 } else { !0 };
        let mut word = start / BITS;
        let mut bits = (self.words[word] ^ flip) & mask(start % BITS, BITS);
        let last = (end - 1) / BITS;
        loop {
            if bits != 0 {
                let index = word * BITS + bits.trailing_zeros() as usize;
                return (index < end).then_some(index);
            }
            if word == last {
                return None;
            }
            word += 1;
            bits = self.words[word] ^ flip;
        }
    }

    /// The first maximal run of bits equal to `value` within `[start, end)`.
    #[inline]
    pub fn next_run(&self, start: usize, end: usize, value: bool) -> Option<Range<usize>> {
        let first = self.find(start, end, value)?;
        let stop = self.find(first, end, !value).unwrap_or(end);
        Some(first..stop)
    }

    /// Whether every bit in `[start, end)` equals `value` (true when empty).
    #[inline]
    pub fn all(&self, start: usize, end: usize, value: bool) -> bool {
        self.find(start, end, !value).is_none()
    }

    /// Set every bit in `[start, end)` to `value`.
    #[inline]
    pub fn set(&mut self, start: usize, end: usize, value: bool) {
        debug_assert!(start <= end && end <= self.len);
        if start >= end {
            return;
        }
        let first = start / BITS;
        let last = (end - 1) / BITS;
        for word in first..=last {
            let lo = if word == first { start % BITS } else { 0 };
            let hi = if word == last {
                end - last * BITS
            } else {
                BITS
            };
            let m = mask(lo, hi);
            let old = self.words[word];
            let new = if value { old | m } else { old & !m };
            self.words[word] = new;
            // Bits only move in the direction of `value`, so the difference is the change.
            let changed = (old ^ new).count_ones() as usize;
            if value {
                self.count += changed;
            } else {
                self.count -= changed;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny deterministic generator (xorshift), so the model test needs no dependency.
    struct Rng(u64);

    impl Rng {
        const fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        #[allow(clippy::cast_possible_truncation)] // Bounded by `n`.
        const fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[test]
    fn masks() {
        assert_eq!(mask(0, 64), !0);
        assert_eq!(mask(0, 1), 1);
        assert_eq!(mask(63, 64), 1 << 63);
        assert_eq!(mask(4, 8), 0xf0);
        assert_eq!(mask(5, 5), 0);
    }

    #[test]
    fn set_count_and_find_across_words() {
        let mut g = Granules::new(200);
        assert_eq!(g.len(), 200);
        assert!(g.all(0, 200, false));
        g.set(60, 130, true);
        assert_eq!(g.count(), 70);
        assert_eq!(g.find(0, 200, true), Some(60));
        assert_eq!(g.find(60, 200, false), Some(130));
        assert_eq!(g.next_run(0, 200, true), Some(60..130));
        assert_eq!(g.next_run(0, 200, false), Some(0..60));
        assert_eq!(g.next_run(60, 200, false), Some(130..200));
        assert_eq!(g.next_run(0, 100, true), Some(60..100));
        assert!(g.all(60, 130, true));
        assert!(!g.all(59, 130, true));
        // Redundant set changes nothing.
        g.set(70, 80, true);
        assert_eq!(g.count(), 70);
        g.set(64, 128, false);
        assert_eq!(g.count(), 6);
        assert_eq!(g.next_run(0, 200, true), Some(60..64));
        assert_eq!(g.next_run(64, 200, true), Some(128..130));
        assert_eq!(g.next_run(130, 200, true), None);
        // Bits past `len` in the last word never match.
        assert_eq!(g.find(130, 200, true), None);
        g.set(0, 200, false);
        assert_eq!(g.find(0, 200, true), None);
        assert_eq!(g.find(199, 200, false), Some(199));
        assert_eq!(g.find(5, 5, false), None);
    }

    #[test]
    fn exact_word_boundaries() {
        let mut g = Granules::new(128);
        g.set(0, 128, true);
        assert_eq!(g.count(), 128);
        assert_eq!(g.find(0, 128, false), None);
        g.set(127, 128, false);
        assert_eq!(g.next_run(0, 128, false), Some(127..128));
        assert_eq!(g.next_run(0, 128, true), Some(0..127));
    }

    #[test]
    fn random_operations_match_a_model() {
        let len = 333;
        let mut g = Granules::new(len);
        let mut model = vec![false; len];
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let rounds = if cfg!(miri) { 200 } else { 5_000 };
        for _ in 0..rounds {
            let a = rng.below(len + 1);
            let b = rng.below(len + 1);
            let (start, end) = (a.min(b), a.max(b));
            let value = rng.next() & 1 == 1;
            match rng.below(3) {
                0 => {
                    g.set(start, end, value);
                    model[start..end].fill(value);
                }
                1 => {
                    let expected = model[start..end]
                        .iter()
                        .position(|&bit| bit == value)
                        .map(|i| i + start);
                    assert_eq!(g.find(start, end, value), expected);
                }
                _ => {
                    let expected =
                        model[start..end]
                            .iter()
                            .position(|&bit| bit == value)
                            .map(|i| {
                                let first = i + start;
                                let stop = model[first..end]
                                    .iter()
                                    .position(|&bit| bit != value)
                                    .map_or(end, |j| j + first);
                                first..stop
                            });
                    assert_eq!(g.next_run(start, end, value), expected);
                    assert_eq!(
                        g.all(start, end, value),
                        model[start..end].iter().all(|&bit| bit == value)
                    );
                }
            }
            assert_eq!(g.count(), model.iter().filter(|&&bit| bit).count());
        }
        for (index, &bit) in model.iter().enumerate() {
            assert_eq!(g.get(index), bit);
        }
    }
}
