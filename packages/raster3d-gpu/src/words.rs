//! What a frame sends to the GPU, gathered into one buffer.

use std::ops::Range;

/// Bytes between the parts of the buffer: what every device allows a binding to start at.
const ALIGNMENT: usize = 256;

/// 32-bit words in parts.
#[derive(Debug, Default)]
pub struct Words(Vec<u32>);

impl Words {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Append `words` as a part of their own (never empty, as bindings may not be), and say
    /// where it is, in bytes.
    pub fn part(&mut self, words: &[u32]) -> Range<u64> {
        self.0
            .resize(self.0.len().next_multiple_of(ALIGNMENT / 4), 0);
        let start = self.0.len();
        self.0.extend_from_slice(words);
        if words.is_empty() {
            self.0.resize(start + ALIGNMENT / 4, 0);
        }
        start as u64 * 4..self.0.len() as u64 * 4
    }

    pub fn bytes(&self) -> &[u8] {
        bytemuck::cast_slice(&self.0)
    }
}

/// `value` as the shaders read it.
#[allow(clippy::cast_possible_truncation)] // Rounding to the GPU's precision is the point.
pub const fn word(value: f64) -> u32 {
    (value as f32).to_bits()
}

/// Four bytes as one word, first byte lowest.
pub const fn packed(bytes: [u8; 4]) -> u32 {
    u32::from_le_bytes(bytes)
}
