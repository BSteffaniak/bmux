//! A tiny deterministic generator for seeded test inputs.
//!
//! Test inputs must be reproducible from a printed seed, so this is a plain
//! xorshift64 with no global state. It is not uniform enough for statistics
//! (picks use modulo), which does not matter for generating byte streams.

/// Seeded xorshift64 generator.
#[derive(Debug, Clone)]
pub struct XorShift64(u64);

impl XorShift64 {
    /// Substituted for a zero seed, which xorshift would never leave.
    const ZERO_SEED_REPLACEMENT: u64 = 0x9e37_79b9_7f4a_7c15;

    /// A generator starting from `seed` (zero is replaced, since xorshift
    /// would stay at zero forever).
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            Self::ZERO_SEED_REPLACEMENT
        } else {
            seed
        })
    }

    /// The next 64 random bits.
    pub const fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// The low 32 bits of the next draw.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "keeping the low 32 bits is the point"
    )]
    pub const fn next_u32(&mut self) -> u32 {
        self.next_u64() as u32
    }

    /// The next draw as a byte.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "keeping the low 8 bits is the point"
    )]
    pub const fn next_u8(&mut self) -> u8 {
        self.next_u64() as u8
    }

    /// A value in `lo..hi_exclusive`, or `lo` when the range is empty.
    pub fn range(&mut self, lo: usize, hi_exclusive: usize) -> usize {
        if hi_exclusive <= lo {
            return lo;
        }
        let span = (hi_exclusive - lo) as u64;
        lo + usize::try_from(self.next_u64() % span).unwrap_or(0)
    }

    /// `true` with probability `numerator / denominator`.
    pub fn chance(&mut self, numerator: u64, denominator: u64) -> bool {
        denominator != 0 && self.next_u64() % denominator < numerator
    }

    /// A uniformly picked element of a non-empty slice.
    ///
    /// # Panics
    ///
    /// Panics when `items` is empty.
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        assert!(!items.is_empty(), "pick from an empty slice");
        &items[self.range(0, items.len())]
    }

    /// `len` random bytes.
    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next_u8()).collect()
    }
}

/// Seeds for a seeded test: `BMUX_TEST_SEED=<n>` replays one seed, otherwise
/// `BMUX_TEST_SEEDS=<count>` (default `default_count`) runs `1..=count`.
///
/// Failing tests should print the seed so it can be replayed this way.
///
/// # Panics
///
/// Panics when either variable is set but not a number.
#[must_use]
pub fn seeds(default_count: u64) -> Vec<u64> {
    if let Some(seed) = env_u64("BMUX_TEST_SEED") {
        return vec![seed];
    }
    let count = env_u64("BMUX_TEST_SEEDS").unwrap_or(default_count);
    (1..=count).collect()
}

fn env_u64(name: &str) -> Option<u64> {
    let value = std::env::var(name).ok()?;
    Some(
        value
            .parse()
            .unwrap_or_else(|_| panic!("{name}={value} is not an unsigned integer")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_seed_does_not_stick() {
        let mut rng = XorShift64::new(0);
        assert_ne!(rng.next_u64(), 0);
    }

    #[test]
    fn same_seed_same_stream() {
        let mut a = XorShift64::new(42);
        let mut b = XorShift64::new(42);
        assert_eq!(a.bytes(64), b.bytes(64));
    }

    #[test]
    fn range_stays_in_bounds() {
        let mut rng = XorShift64::new(7);
        for _ in 0..1000 {
            let value = rng.range(3, 9);
            assert!((3..9).contains(&value));
        }
        assert_eq!(rng.range(5, 5), 5);
    }
}
