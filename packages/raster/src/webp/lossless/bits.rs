//! The least-significant-bit-first bit reader of VP8L (RFC 9649 section 3).
//!
//! Its state machine is libwebp's: a 64-bit window refilled a byte at a time,
//! so that even the bits a damaged stream reads past its end (and the
//! decoded values libwebp keeps in that case) are reproduced.

const WINDOW_BITS: u32 = 64;

pub(super) struct BitReader<'a> {
    data: &'a [u8],
    /// The window: up to eight bytes of the stream.
    val: u64,
    /// Next byte of `data` to shift into the window.
    pos: usize,
    /// Bits of the window already consumed.
    bit_pos: u32,
    /// Set once more bits were consumed than the data holds.
    eos: bool,
}

impl<'a> BitReader<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        let len = data.len().min(8);
        let mut val = 0;
        for (i, &byte) in data[..len].iter().enumerate() {
            val |= u64::from(byte) << (8 * i);
        }
        Self {
            data,
            val,
            pos: len,
            bit_pos: 0,
            eos: false,
        }
    }

    fn is_end_of_stream(&self) -> bool {
        self.eos || (self.pos == self.data.len() && self.bit_pos > WINDOW_BITS)
    }

    fn set_end_of_stream(&mut self) {
        self.eos = true;
        self.bit_pos = 0;
    }

    fn shift_bytes(&mut self) {
        while self.bit_pos >= 8 {
            let Some(&byte) = self.data.get(self.pos) else {
                break;
            };
            self.val = (self.val >> 8) | u64::from(byte) << 56;
            self.pos += 1;
            self.bit_pos -= 8;
        }
        if self.is_end_of_stream() {
            self.set_end_of_stream();
        }
    }

    /// Make at least 32 bits available in the window, data permitting.
    #[inline]
    pub(super) fn fill(&mut self) {
        if self.bit_pos >= 32 {
            self.shift_bytes();
        }
    }

    /// The unconsumed window bits, least significant first.
    #[inline]
    pub(super) const fn prefetch(&self) -> u64 {
        self.val >> (self.bit_pos & (WINDOW_BITS - 1))
    }

    #[inline]
    pub(super) fn advance(&mut self, n: u32) {
        self.bit_pos += n;
    }

    /// Read `n` (at most 24) bits as an unsigned integer.
    #[inline]
    pub(super) fn read(&mut self, n: u32) -> u32 {
        if self.eos || n > 24 {
            self.set_end_of_stream();
            return 0;
        }
        let value = (self.prefetch() & ((1u64 << n) - 1)) as u32;
        self.bit_pos += n;
        self.shift_bytes();
        value
    }

    pub(super) fn read_bit(&mut self) -> bool {
        self.read(1) == 1
    }

    pub(super) fn eos(&self) -> bool {
        self.is_end_of_stream()
    }

    /// Bits of the data not yet shifted into the window.
    pub(super) fn bits_unloaded(&self) -> u64 {
        (self.data.len() - self.pos) as u64 * 8
    }
}
