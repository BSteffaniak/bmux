//! Entropy-coded segment reader: byte unstuffing, marker detection and Huffman
//! decoding of baseline blocks and progressive scans.
//!
//! Damaged data is decoded the way the reference decoder BMUX used before did:
//! after a marker the stream reads as zero bits, a short final segment sets
//! `overread`, and coefficient arithmetic wraps rather than failing.

use super::huffman::{HuffmanTable, LOOKAHEAD};
use super::markers::Marker;
use super::reader::Reader;
use super::zigzag::UN_ZIGZAG;

pub(super) struct BitReader {
    buffer: u64,
    /// The unread bits, most significant first.
    aligned: u64,
    pub(super) bits_left: u8,
    pub(super) marker: Option<Marker>,
    pub(super) eob_run: i32,
    /// Set once the last byte of the file has been consumed by a refill.
    pub(super) overread: bool,
    pub(super) seen_eoi: bool,
    successive_low_mask: i16,
    spec_start: u8,
    spec_end: u8,
}

const EXHAUSTED: &str = "exhausted JPEG data";
const MARKER_IN_REFINEMENT: &str = "JPEG marker where a refinement bit was expected";

/// Result of decoding a baseline block: one past the last coefficient position.
pub(super) type BlockEnd = usize;

impl BitReader {
    pub(super) const fn new() -> Self {
        Self::progressive(0, 0, 0)
    }

    pub(super) const fn progressive(successive_low: u8, spec_start: u8, spec_end: u8) -> Self {
        Self {
            buffer: 0,
            aligned: 0,
            bits_left: 0,
            marker: None,
            eob_run: 0,
            overread: false,
            seen_eoi: false,
            successive_low_mask: 1 << successive_low,
            spec_start,
            spec_end,
        }
    }

    pub(super) const fn set_progressive(&mut self, successive_low: u8, start: u8, end: u8) {
        self.successive_low_mask = 1 << successive_low;
        self.spec_start = start;
        self.spec_end = end;
    }

    /// Forget buffered bits and any pending marker (at a restart or new scan).
    pub(super) const fn reset(&mut self) {
        self.bits_left = 0;
        self.marker = None;
        self.buffer = 0;
        self.aligned = 0;
        self.eob_run = 0;
    }

    const fn realign(&mut self) {
        self.aligned = self
            .buffer
            .wrapping_shl(64_u32.wrapping_sub(self.bits_left as u32));
    }

    /// Top up the buffer to at least 32 bits, unless a marker ends the segment.
    #[inline(always)]
    pub(super) fn refill(&mut self, reader: &mut Reader<'_>) -> Result<(), &'static str> {
        if self.bits_left >= 32 {
            return Ok(());
        }
        if self.marker.is_none()
            && !self.seen_eoi
            && !self.overread
            && let Ok(bytes) = reader.bytes::<4>()
        {
            if !bytes.contains(&0xFF) {
                self.buffer = (self.buffer << 32) | u64::from(u32::from_be_bytes(bytes));
                self.bits_left += 32;
                self.realign();
                return Ok(());
            }
            reader.rewind(4);
        }
        self.refill_slow(reader)
    }

    /// Refill near markers, stuffed bytes and the end of the data.
    #[inline(never)]
    fn refill_slow(&mut self, reader: &mut Reader<'_>) -> Result<(), &'static str> {
        if self.marker.is_some() || self.seen_eoi {
            // Past a marker the segment reads as zeros.
            self.buffer <<= 32;
            self.bits_left += 32;
            self.realign();
            return Ok(());
        }
        if self.overread {
            return if self.bits_left == 0 {
                Err(EXHAUSTED)
            } else {
                Ok(())
            };
        }
        for _ in 0..4 {
            if self.refill_byte(reader)? {
                return Ok(());
            }
        }
        self.realign();
        Ok(())
    }

    /// Append one unstuffed byte; true when a marker stopped the segment.
    fn refill_byte(&mut self, reader: &mut Reader<'_>) -> Result<bool, &'static str> {
        let byte = reader.byte_or_zero();
        self.overread |= reader.is_eof();
        self.buffer = (self.buffer << 8) | u64::from(byte);
        self.bits_left += 8;
        if byte != 0xFF {
            return Ok(false);
        }
        let mut next = reader.byte_or_zero();
        if next == 0 {
            return Ok(false);
        }
        while next == 0xFF {
            next = reader.byte_or_zero();
        }
        if next == 0 {
            return Ok(false);
        }
        // A marker: the 0xFF was not data.
        self.buffer >>= 8;
        self.bits_left -= 8;
        if self.bits_left != 0 {
            self.realign();
        }
        let marker = Marker::from_code(next);
        self.marker = Some(marker);
        if matches!(marker, Marker::Unknown(_)) {
            return Err("unknown marker in JPEG data");
        }
        if marker == Marker::Eoi {
            self.buffer <<= 8;
            self.bits_left += 8;
            self.realign();
        }
        Ok(true)
    }

    #[inline(always)]
    const fn peek<const N: u32>(&self) -> usize {
        (self.aligned >> (64 - N)) as usize
    }

    #[inline(always)]
    const fn drop_bits(&mut self, count: u8) {
        self.bits_left = self.bits_left.saturating_sub(count);
        self.aligned <<= count;
    }

    #[inline(always)]
    const fn bits(&mut self, count: u8) -> i32 {
        let mask = (1_u64 << count) - 1;
        self.aligned = self.aligned.rotate_left(count as u32);
        self.bits_left = self.bits_left.wrapping_sub(count);
        (self.aligned & mask) as i32
    }

    #[inline(always)]
    const fn bit(&mut self) -> bool {
        let bit = self.aligned >> 63 == 1;
        self.drop_bits(1);
        bit
    }

    /// Decode one Huffman symbol, given its lookahead table entry.
    #[inline(always)]
    fn symbol(&mut self, table: &HuffmanTable, entry: i32) -> Result<i32, &'static str> {
        let mut length = entry >> LOOKAHEAD;
        let mut symbol = entry & ((1 << LOOKAHEAD) - 1);
        if length > i32::from(LOOKAHEAD) {
            symbol = self.peek::<16>() as i32;
            while length < 17 && symbol >= table.max_code[length as usize] {
                length += 1;
            }
            if length == 17 {
                return Err("bad Huffman code in JPEG data");
            }
            symbol >>= 16 - length;
            symbol =
                i32::from(table.values[((symbol + table.offset[length as usize]) & 0xFF) as usize]);
        }
        if length > i32::from(self.bits_left) {
            return Err("JPEG Huffman code runs past the data");
        }
        self.drop_bits(length as u8);
        Ok(symbol)
    }

    #[inline(always)]
    fn dc_difference(
        &mut self,
        reader: &mut Reader<'_>,
        table: &HuffmanTable,
    ) -> Result<i32, &'static str> {
        if self.bits_left < 32 {
            self.refill(reader)?;
        }
        let entry = table.lookup[self.peek::<{ LOOKAHEAD as u32 }>()];
        let size = self.symbol(table, entry)?;
        Ok(if size == 0 {
            0
        } else {
            extend(self.bits(size as u8), size)
        })
    }

    /// Decode and dequantize a baseline block into natural order. Kept out of
    /// line: the decode loop then has the registers to itself.
    #[inline(never)]
    pub(super) fn block(
        &mut self,
        reader: &mut Reader<'_>,
        dc: &HuffmanTable,
        ac: &HuffmanTable,
        quantization: &[i32; 64],
        block: &mut [i32; 64],
        prediction: &mut i32,
    ) -> Result<BlockEnd, &'static str> {
        if self.bits_left < 1 && self.marker.is_some() {
            return Err("JPEG data ends before a block");
        }
        *prediction = prediction.wrapping_add(self.dc_difference(reader, dc)?);
        block[0] = prediction.wrapping_mul(quantization[0]);
        let mut position = 1;
        while position < 64 {
            self.refill(reader)?;
            let bits = self.peek::<{ LOOKAHEAD as u32 }>();
            let fast = ac.ac_lookup[bits];
            if fast != 0 {
                position += ((fast >> 4) & 15) as usize;
                let index = UN_ZIGZAG[position.min(63)] & 63;
                block[index] = i32::from(fast >> 8).wrapping_mul(quantization[index]);
                self.drop_bits((fast & 15) as u8);
                position += 1;
                continue;
            }
            let run_size = self.symbol(ac, ac.lookup[bits])?;
            let run = run_size >> 4;
            let size = run_size & 15;
            if size != 0 {
                position += run as usize;
                let value = extend(self.bits(size as u8), size);
                let index = UN_ZIGZAG[position & 63] & 63;
                block[index] = value.wrapping_mul(quantization[index]);
                position += 1;
            } else if run != 15 {
                return Ok(position);
            } else {
                position += 16;
            }
        }
        Ok(64)
    }

    /// Consume a baseline block whose samples are not needed.
    pub(super) fn skip_block(
        &mut self,
        reader: &mut Reader<'_>,
        dc: &HuffmanTable,
        ac: &HuffmanTable,
    ) -> Result<BlockEnd, &'static str> {
        self.dc_difference(reader, dc)?;
        let mut position = 1;
        while position < 64 {
            self.refill(reader)?;
            let bits = self.peek::<{ LOOKAHEAD as u32 }>();
            let fast = ac.ac_lookup[bits];
            if fast != 0 {
                position += ((fast >> 4) & 15) as usize;
                self.drop_bits((fast & 15) as u8);
                position += 1;
                continue;
            }
            let run_size = self.symbol(ac, ac.lookup[bits])?;
            let run = run_size >> 4;
            let size = run_size & 15;
            if size != 0 {
                position += run as usize;
                self.bits(size as u8);
                position += 1;
            } else if run != 15 {
                return Ok(position);
            } else {
                position += 16;
            }
        }
        Ok(64)
    }

    pub(super) fn dc_first(
        &mut self,
        reader: &mut Reader<'_>,
        table: &HuffmanTable,
        coefficient: &mut i16,
        prediction: &mut i32,
    ) -> Result<(), &'static str> {
        *prediction = prediction.wrapping_add(self.dc_difference(reader, table)?);
        *coefficient = (*prediction as i16).wrapping_mul(self.successive_low_mask);
        Ok(())
    }

    pub(super) fn dc_refine(
        &mut self,
        reader: &mut Reader<'_>,
        coefficient: &mut i16,
    ) -> Result<(), &'static str> {
        if self.bits_left < 1 {
            self.refill(reader)?;
            if self.bits_left < 1 {
                return Err(MARKER_IN_REFINEMENT);
            }
        }
        if self.bit() {
            *coefficient = coefficient.wrapping_add(self.successive_low_mask);
        }
        Ok(())
    }

    pub(super) fn ac_first(
        &mut self,
        reader: &mut Reader<'_>,
        table: &HuffmanTable,
        block: &mut [i16; 64],
    ) -> Result<(), &'static str> {
        let bit = self.successive_low_mask;
        let mut k = usize::from(self.spec_start);
        loop {
            self.refill(reader)?;
            let bits = self.peek::<{ LOOKAHEAD as u32 }>();
            let fast = table.ac_lookup[bits];
            if fast != 0 {
                k += ((fast >> 4) & 15) as usize;
                block[UN_ZIGZAG[k.min(63)] & 63] = (fast >> 8).wrapping_mul(bit);
                self.drop_bits((fast & 15) as u8);
                k += 1;
            } else {
                let run_size = self.symbol(table, table.lookup[bits])?;
                let run = run_size >> 4;
                let size = run_size & 15;
                if size != 0 {
                    k += run as usize;
                    let value = extend(self.bits(size as u8), size);
                    block[UN_ZIGZAG[k & 63] & 63] = (value as i16).wrapping_mul(bit);
                    k += 1;
                } else if run != 15 {
                    self.eob_run = (1 << run) + self.bits(run as u8) - 1;
                    break;
                } else {
                    k += 16;
                }
            }
            if k > usize::from(self.spec_end) {
                break;
            }
        }
        Ok(())
    }

    /// Refine a progressive AC band (ITU T.81 G.1.2.3).
    pub(super) fn ac_refine(
        &mut self,
        reader: &mut Reader<'_>,
        table: &HuffmanTable,
        block: &mut [i16; 64],
    ) -> Result<(), &'static str> {
        let bit = self.successive_low_mask;
        let mut k = self.spec_start;
        if self.eob_run == 0 {
            loop {
                self.refill(reader)?;
                let entry = table.lookup[self.peek::<{ LOOKAHEAD as u32 }>()];
                let run_size = self.symbol(table, entry)?;
                let mut run = run_size >> 4;
                let mut value = 0_i32;
                if run_size & 15 == 0 {
                    if run != 15 {
                        self.eob_run = (1 << run) + self.bits(run as u8);
                        break;
                    }
                } else {
                    value = if self.bit() {
                        i32::from(bit)
                    } else {
                        i32::from(bit.wrapping_neg())
                    };
                }
                if k <= self.spec_end {
                    loop {
                        let coefficient = &mut block[UN_ZIGZAG[usize::from(k) & 63] & 63];
                        if *coefficient != 0 {
                            if self.bits_left < 1 {
                                self.refill(reader)?;
                                if self.bits_left < 1 && self.marker.is_some() {
                                    return Err(MARKER_IN_REFINEMENT);
                                }
                            }
                            if self.bit() && *coefficient & bit == 0 {
                                *coefficient = if *coefficient > 0 {
                                    coefficient.wrapping_add(bit)
                                } else {
                                    coefficient.wrapping_sub(bit)
                                };
                            }
                        } else {
                            run -= 1;
                            if run < 0 {
                                break;
                            }
                        }
                        if k == self.spec_end {
                            break;
                        }
                        k += 1;
                    }
                }
                if value != 0 {
                    block[UN_ZIGZAG[usize::from(k) & 63] & 63] = value as i16;
                }
                k += 1;
                if k > self.spec_end {
                    break;
                }
            }
        }
        if self.eob_run > 0 {
            if block[1..].iter().any(|&c| c != 0) {
                self.refill(reader)?;
                while k <= self.spec_end {
                    let coefficient = &mut block[UN_ZIGZAG[usize::from(k) & 63] & 63];
                    if *coefficient != 0 && self.bit() && *coefficient & bit == 0 {
                        *coefficient = if *coefficient >= 0 {
                            coefficient.wrapping_add(bit)
                        } else {
                            coefficient.wrapping_sub(bit)
                        };
                    }
                    if self.bits_left < 1 {
                        self.refill(reader)?;
                    }
                    k += 1;
                }
            }
            self.eob_run -= 1;
        }
        Ok(())
    }
}

/// Sign-extend a `size`-bit magnitude category value (ITU T.81 F.2.2.1).
#[inline(always)]
const fn extend(value: i32, size: i32) -> i32 {
    value + (((value - (1 << (size - 1))) >> 31) & ((-1 << size) + 1))
}
