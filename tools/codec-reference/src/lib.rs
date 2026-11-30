//! Shared helpers for the reference generators and benchmarks.

/// Lowercase hexadecimal.
#[must_use]
pub fn hex(data: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(data.len() * 2);
    for b in data {
        write!(s, "{b:02x}").unwrap();
    }
    s
}

/// SHA-256 of `data`, lowercase hexadecimal: how fixtures record decoded pixels.
#[must_use]
pub fn digest(data: &[u8]) -> String {
    use sha2::Digest as _;
    hex(&sha2::Sha256::digest(data))
}

/// One deterministic corruption of `data` for mutation `index` (flip a bit, truncate, or
/// overwrite a byte). The owned codecs' tests apply the same function to the same inputs.
#[must_use]
pub fn mutate(data: &[u8], index: u64) -> Vec<u8> {
    let mut state = index.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut out = data.to_vec();
    if out.is_empty() {
        return out;
    }
    let kind = next() % 3;
    let pos = (next() % out.len() as u64) as usize;
    match kind {
        0 => out[pos] ^= 1 << (next() % 8),
        1 => out.truncate(pos),
        _ => out[pos] = next() as u8,
    }
    out
}
