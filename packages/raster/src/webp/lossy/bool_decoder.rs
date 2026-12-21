//! The boolean entropy decoder of RFC 6386 section 7, with libwebp's
//! end-of-data behavior: past the end it reads zero bytes, and flags `eof`
//! once a byte beyond the data was needed.

pub(super) struct BoolDecoder<'a> {
    data: &'a [u8],
    pos: usize,
    value: u64,
    /// The current range minus one.
    range: u32,
    /// Unread bits buffered in `value`, minus eight.
    bits: i32,
    eof: bool,
}

impl<'a> BoolDecoder<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        let mut decoder = Self {
            data,
            pos: 0,
            value: 0,
            range: 255 - 1,
            bits: -8,
            eof: false,
        };
        decoder.load();
        decoder
    }

    fn load(&mut self) {
        // Seven bytes at a time while eight remain, then byte by byte.
        if let Some(bytes) = self.data.get(self.pos..self.pos + 8) {
            let word = u64::from_be_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            self.pos += 7;
            self.value = (self.value << 56) | (word >> 8);
            self.bits += 56;
        } else if let Some(&byte) = self.data.get(self.pos) {
            self.pos += 1;
            self.value = (self.value << 8) | u64::from(byte);
            self.bits += 8;
        } else if !self.eof {
            self.value <<= 8;
            self.bits += 8;
            self.eof = true;
        } else {
            self.bits = 0;
        }
    }

    /// Decode one boolean whose probability of being zero is `prob / 256`.
    #[inline]
    pub(super) fn bit(&mut self, prob: u8) -> bool {
        let mut range = self.range;
        if self.bits < 0 {
            self.load();
        }
        let pos = self.bits as u32;
        let split = (range * u32::from(prob)) >> 8;
        let bit = (self.value >> pos) > u64::from(split);
        if bit {
            range -= split;
            self.value -= u64::from(split + 1) << pos;
        } else {
            range = split + 1;
        }
        let shift = 7 ^ (31 - range.leading_zeros());
        range <<= shift;
        self.bits -= shift as i32;
        self.range = range - 1;
        bit
    }

    /// An unsigned `n`-bit literal, most significant bit first.
    pub(super) fn literal(&mut self, n: u32) -> u32 {
        (0..n).fold(0, |v, _| (v << 1) | u32::from(self.bit(0x80)))
    }

    /// An `n`-bit magnitude followed by a sign bit.
    pub(super) fn signed(&mut self, n: u32) -> i32 {
        let v = self.literal(n) as i32;
        if self.bit(0x80) { -v } else { v }
    }

    pub(super) fn flag(&mut self) -> bool {
        self.bit(0x80)
    }

    pub(super) const fn eof(&self) -> bool {
        self.eof
    }
}
