//! Decompression (RFC 1951), resumable whenever the output space runs out.

use std::fmt;

use crate::Format;
use crate::checksum::{Adler32, Crc32};
use crate::tables::{
    CODE_LENGTH_ORDER, CODE_LENGTH_SYMBOLS, DIST_BASE, DIST_EXTRA, END_OF_BLOCK,
    FIXED_DIST_LENGTHS, FIXED_LITLEN_LENGTHS, LENGTH_BASE, LENGTH_EXTRA, MAX_CODE_BITS, MAX_MATCH,
};

/// How much output a caller that recycles its output buffer must keep before the write
/// position: the farthest a DEFLATE match reaches back.
pub const HISTORY: usize = crate::tables::MAX_DISTANCE;

/// Why a stream could not be decompressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InflateError {
    /// The input ended inside the stream.
    Truncated,
    /// The zlib or gzip header is malformed or names an unsupported method or dictionary.
    Header,
    /// A block of the reserved type 3.
    BlockType,
    /// A stored block whose length and its complement disagree.
    StoredLength,
    /// Over-subscribed, incomplete or otherwise unusable Huffman code lengths.
    Codes,
    /// A code that the block's Huffman code leaves unassigned, or a reserved symbol.
    Symbol,
    /// A match reaching back before the start of the output.
    Distance,
    /// The output's checksum or length disagrees with the trailer.
    Checksum,
    /// The output would exceed the caller's limit.
    Limit,
}

impl fmt::Display for InflateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Truncated => "compressed data ends early",
            Self::Header => "invalid compressed stream header",
            Self::BlockType => "invalid compressed block type",
            Self::StoredLength => "invalid stored block length",
            Self::Codes => "invalid Huffman code lengths",
            Self::Symbol => "invalid compressed symbol",
            Self::Distance => "compressed match distance too far back",
            Self::Checksum => "compressed data checksum mismatch",
            Self::Limit => "decompressed data exceeds limit",
        })
    }
}

impl std::error::Error for InflateError {}

/// What an [`Inflater::inflate`] call stopped at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The output slice is full; call again with room after the write position.
    OutputFull,
    /// The stream (and its trailer) is complete.
    Done,
}

// Decode table entries: code length (bits 0-3), extra bits (4-7), kind (8-10), value (16-31).
// A subtable entry holds its index bits where a code length would be.
const KIND_LITERAL: u32 = 0;
const KIND_LENGTH: u32 = 1;
const KIND_END: u32 = 2;
const KIND_SUBTABLE: u32 = 3;
const KIND_INVALID: u32 = 4;
const INVALID_ENTRY: u32 = KIND_INVALID << 8;

const LITLEN_BITS: u32 = 11;
const DIST_BITS: u32 = 8;
const CODE_LENGTH_BITS: u32 = 7;

const fn entry(value: u32, kind: u32, extra: u32) -> u32 {
    (value << 16) | (kind << 8) | (extra << 4)
}
const fn entry_len(entry: u32) -> u32 {
    entry & 0xf
}
const fn entry_extra(entry: u32) -> u32 {
    (entry >> 4) & 0xf
}
const fn entry_kind(entry: u32) -> u32 {
    (entry >> 8) & 0x7
}
const fn entry_value(entry: u32) -> usize {
    (entry >> 16) as usize
}

fn litlen_entry(symbol: usize) -> u32 {
    match symbol {
        0..END_OF_BLOCK => entry(symbol as u32, KIND_LITERAL, 0),
        END_OF_BLOCK => entry(0, KIND_END, 0),
        257..=285 => {
            let i = symbol - 257;
            entry(
                u32::from(LENGTH_BASE[i]),
                KIND_LENGTH,
                u32::from(LENGTH_EXTRA[i]),
            )
        }
        _ => INVALID_ENTRY,
    }
}

fn dist_entry(symbol: usize) -> u32 {
    if symbol < DIST_BASE.len() {
        entry(
            u32::from(DIST_BASE[symbol]),
            KIND_LITERAL,
            u32::from(DIST_EXTRA[symbol]),
        )
    } else {
        INVALID_ENTRY
    }
}

fn code_length_entry(symbol: usize) -> u32 {
    entry(symbol as u32, KIND_LITERAL, 0)
}

/// Fill `table` with a two-level lookup for the canonical code `lengths` describe.
/// An incomplete code is accepted only as a single one-bit code (or, if `allow_empty`,
/// no code at all); its unassigned codes decode as invalid.
fn build_table(
    lengths: &[u8],
    root: u32,
    table: &mut Vec<u32>,
    entry_for: fn(usize) -> u32,
    allow_incomplete: bool,
) -> Result<(), InflateError> {
    let mut count = [0_u16; 16];
    for &length in lengths {
        count[usize::from(length)] += 1;
    }
    count[0] = 0;
    let mut left: i32 = 1;
    for &n in &count[1..] {
        left = (left << 1) - i32::from(n);
        if left < 0 {
            return Err(InflateError::Codes);
        }
    }
    let codes: u16 = count.iter().sum();
    if left > 0 && !(allow_incomplete && (codes == 0 || (codes == 1 && count[1] == 1))) {
        return Err(InflateError::Codes);
    }
    let mut next = [0_u32; 16];
    let mut code = 0_u32;
    for bits in 1..16 {
        code = (code + u32::from(count[bits - 1])) << 1;
        next[bits] = code;
    }
    // Reversed (LSB-first) codes, and the longest code under each root prefix.
    let main = 1_usize << root;
    let mut reversed = [0_u16; 288];
    let mut longest = [0_u8; 1 << LITLEN_BITS];
    for (symbol, &length) in lengths.iter().enumerate() {
        if length > 0 {
            let canonical = next[usize::from(length)];
            next[usize::from(length)] += 1;
            let r = (canonical as u16).reverse_bits() >> (16 - u32::from(length));
            reversed[symbol] = r;
            if u32::from(length) > root {
                let prefix = usize::from(r) & (main - 1);
                longest[prefix] = longest[prefix].max(length);
            }
        }
    }
    table.clear();
    table.resize(main, INVALID_ENTRY);
    for prefix in 0..main {
        if longest[prefix] > 0 {
            let bits = u32::from(longest[prefix]) - root;
            let start = table.len();
            table[prefix] = entry(start as u32, KIND_SUBTABLE, 0) | bits;
            table.resize(start + (1 << bits), INVALID_ENTRY);
        }
    }
    for (symbol, &length) in lengths.iter().enumerate() {
        if length == 0 {
            continue;
        }
        let length = u32::from(length);
        let value = entry_for(symbol) | length;
        let r = usize::from(reversed[symbol]);
        if length <= root {
            for i in (r..main).step_by(1 << length) {
                table[i] = value;
            }
        } else {
            let pointer = table[r & (main - 1)];
            let start = entry_value(pointer);
            let size = 1_usize << entry_len(pointer);
            for i in ((r >> root)..size).step_by(1 << (length - root)) {
                table[start + i] = value;
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Header,
    BlockHeader,
    Stored(usize),
    Huffman,
    Trailer,
    Done,
}

#[derive(Debug, Clone, Copy)]
enum Checksum {
    None,
    Adler(Adler32),
    Crc(Crc32),
}

/// A DEFLATE decompressor for one stream. The caller passes the complete compressed input
/// on every call; output may arrive in as many calls as the caller has room for.
#[derive(Debug, Clone)]
pub struct Inflater {
    format: Format,
    stage: Stage,
    pos: usize,
    bits: u64,
    count: u32,
    last_block: bool,
    pending: Option<(usize, usize)>,
    litlen: Vec<u32>,
    dist: Vec<u32>,
    checksum: Checksum,
    produced: u64,
}

impl Inflater {
    #[must_use]
    pub fn new(format: Format) -> Self {
        Self {
            format,
            stage: Stage::Header,
            pos: 0,
            bits: 0,
            count: 0,
            last_block: false,
            pending: None,
            litlen: Vec::new(),
            dist: Vec::new(),
            checksum: match format {
                Format::Raw => Checksum::None,
                Format::Zlib => Checksum::Adler(Adler32::new()),
                Format::Gzip => Checksum::Crc(Crc32::new()),
            },
            produced: 0,
        }
    }

    /// Accept the stream without verifying its checksum (PNG readers conventionally do).
    #[must_use]
    pub const fn ignoring_checksum(mut self) -> Self {
        self.checksum = Checksum::None;
        self
    }

    /// Input bytes consumed so far (once [`Status::Done`], the stream's length).
    #[must_use]
    pub const fn consumed(&self) -> usize {
        self.pos - (self.count / 8) as usize
    }

    /// Decompress more of `input` into `out[*filled..]`, advancing `filled`.
    /// `out[..*filled]` must hold the stream's most recent output (all of it, or at least
    /// the last [`HISTORY`] bytes): matches copy from there.
    ///
    /// # Errors
    /// Returns an error for a malformed or truncated stream; the inflater is then unusable.
    pub fn inflate(
        &mut self,
        input: &[u8],
        out: &mut [u8],
        filled: &mut usize,
    ) -> Result<Status, InflateError> {
        let start = *filled;
        let result = self.run(input, out, filled);
        let produced = &out[start..*filled];
        self.produced += produced.len() as u64;
        match &mut self.checksum {
            Checksum::None => {}
            Checksum::Adler(adler) => adler.update(produced),
            Checksum::Crc(crc) => crc.update(produced),
        }
        let status = result?;
        if self.stage == Stage::Trailer {
            self.trailer(input)?;
        }
        Ok(if self.stage == Stage::Done {
            Status::Done
        } else {
            status
        })
    }

    fn run(
        &mut self,
        input: &[u8],
        out: &mut [u8],
        filled: &mut usize,
    ) -> Result<Status, InflateError> {
        loop {
            match self.stage {
                Stage::Header => {
                    self.header(input)?;
                    self.stage = Stage::BlockHeader;
                }
                Stage::BlockHeader => {
                    if self.last_block {
                        self.align();
                        self.stage = Stage::Trailer;
                        return Ok(Status::Done);
                    }
                    self.block_header(input)?;
                }
                Stage::Stored(remaining) => {
                    let n = self.stored(input, out, filled, remaining)?;
                    if n < remaining {
                        self.stage = Stage::Stored(remaining - n);
                        return Ok(Status::OutputFull);
                    }
                    self.stage = Stage::BlockHeader;
                }
                Stage::Huffman => {
                    if self.huffman(input, out, filled)? {
                        self.stage = Stage::BlockHeader;
                    } else {
                        return Ok(Status::OutputFull);
                    }
                }
                Stage::Trailer | Stage::Done => return Ok(Status::Done),
            }
        }
    }

    // --- Bit input -------------------------------------------------------------------

    /// Top up the bit buffer to at least 56 bits, or with all remaining input.
    #[inline]
    fn refill(&mut self, input: &[u8]) {
        if let Some(word) = input.get(self.pos..self.pos + 8) {
            let word = u64::from_le_bytes(word.try_into().unwrap_or([0; 8]));
            self.bits |= word << self.count;
            self.pos += ((63 - self.count) >> 3) as usize;
            self.count |= 56;
        } else {
            while self.count <= 56 {
                let Some(&byte) = input.get(self.pos) else {
                    break;
                };
                self.bits |= u64::from(byte) << self.count;
                self.pos += 1;
                self.count += 8;
            }
        }
    }

    #[inline]
    fn consume(&mut self, n: u32) {
        self.bits >>= n;
        self.count -= n;
    }

    fn take(&mut self, input: &[u8], n: u32) -> Result<u32, InflateError> {
        if self.count < n {
            self.refill(input);
            if self.count < n {
                return Err(InflateError::Truncated);
            }
        }
        let value = (self.bits & ((1 << n) - 1)) as u32;
        self.consume(n);
        Ok(value)
    }

    fn align(&mut self) {
        let partial = self.count % 8;
        self.consume(partial);
    }

    fn byte(&mut self, input: &[u8]) -> Result<u8, InflateError> {
        self.take(input, 8).map(|b| b as u8)
    }

    // --- Framing -----------------------------------------------------------------------

    fn header(&mut self, input: &[u8]) -> Result<(), InflateError> {
        match self.format {
            Format::Raw => Ok(()),
            Format::Zlib => {
                let cmf = self.byte(input)?;
                let flg = self.byte(input)?;
                let valid = cmf & 0x0f == 8
                    && cmf >> 4 <= 7
                    && (u16::from(cmf) << 8 | u16::from(flg)) % 31 == 0
                    && flg & 0x20 == 0;
                if valid {
                    Ok(())
                } else {
                    Err(InflateError::Header)
                }
            }
            Format::Gzip => {
                let mut fixed = [0_u8; 10];
                for byte in &mut fixed {
                    *byte = self.byte(input)?;
                }
                let flags = fixed[3];
                if fixed[..3] != [0x1f, 0x8b, 8] || flags & 0xe0 != 0 {
                    return Err(InflateError::Header);
                }
                if flags & 0x04 != 0 {
                    let len = u32::from(self.byte(input)?) | u32::from(self.byte(input)?) << 8;
                    for _ in 0..len {
                        self.byte(input)?;
                    }
                }
                for flag in [0x08, 0x10] {
                    if flags & flag != 0 {
                        while self.byte(input)? != 0 {}
                    }
                }
                if flags & 0x02 != 0 {
                    self.byte(input)?;
                    self.byte(input)?;
                }
                Ok(())
            }
        }
    }

    fn trailer(&mut self, input: &[u8]) -> Result<(), InflateError> {
        match self.format {
            Format::Raw => {}
            Format::Zlib => {
                let mut stored = 0_u32;
                for _ in 0..4 {
                    stored = stored << 8 | u32::from(self.byte(input)?);
                }
                if let Checksum::Adler(adler) = self.checksum
                    && adler.finish() != stored
                {
                    return Err(InflateError::Checksum);
                }
            }
            Format::Gzip => {
                let mut word = [0_u8; 8];
                for byte in &mut word {
                    *byte = self.byte(input)?;
                }
                let crc = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
                let size = u32::from_le_bytes([word[4], word[5], word[6], word[7]]);
                if let Checksum::Crc(computed) = self.checksum
                    && (computed.finish() != crc || self.produced as u32 != size)
                {
                    return Err(InflateError::Checksum);
                }
            }
        }
        self.stage = Stage::Done;
        Ok(())
    }

    // --- Blocks ------------------------------------------------------------------------

    fn block_header(&mut self, input: &[u8]) -> Result<(), InflateError> {
        let header = self.take(input, 3)?;
        self.last_block = header & 1 == 1;
        match header >> 1 {
            0 => {
                self.align();
                let len = self.take(input, 16)?;
                let complement = self.take(input, 16)?;
                if len != !complement & 0xffff {
                    return Err(InflateError::StoredLength);
                }
                self.stage = Stage::Stored(len as usize);
            }
            1 => {
                build_table(
                    &FIXED_LITLEN_LENGTHS,
                    LITLEN_BITS,
                    &mut self.litlen,
                    litlen_entry,
                    false,
                )?;
                build_table(
                    &FIXED_DIST_LENGTHS,
                    DIST_BITS,
                    &mut self.dist,
                    dist_entry,
                    false,
                )?;
                self.stage = Stage::Huffman;
            }
            2 => {
                self.dynamic_tables(input)?;
                self.stage = Stage::Huffman;
            }
            _ => return Err(InflateError::BlockType),
        }
        Ok(())
    }

    fn dynamic_tables(&mut self, input: &[u8]) -> Result<(), InflateError> {
        let litlen_count = self.take(input, 5)? as usize + 257;
        let dist_count = self.take(input, 5)? as usize + 1;
        let code_length_count = self.take(input, 4)? as usize + 4;
        if litlen_count > 286 || dist_count > 30 {
            return Err(InflateError::Codes);
        }
        let mut code_lengths = [0_u8; CODE_LENGTH_SYMBOLS];
        for &symbol in &CODE_LENGTH_ORDER[..code_length_count] {
            code_lengths[symbol] = self.take(input, 3)? as u8;
        }
        let mut table = Vec::with_capacity(1 << CODE_LENGTH_BITS);
        build_table(
            &code_lengths,
            CODE_LENGTH_BITS,
            &mut table,
            code_length_entry,
            false,
        )?;
        let mut lengths = [0_u8; 286 + 30];
        let total = litlen_count + dist_count;
        let mut i = 0;
        while i < total {
            if self.count < 14 {
                self.refill(input);
            }
            let e = table[(self.bits & ((1 << CODE_LENGTH_BITS) - 1)) as usize];
            let len = entry_len(e);
            if entry_kind(e) == KIND_INVALID {
                return Err(InflateError::Codes);
            }
            if len > self.count {
                return Err(InflateError::Truncated);
            }
            self.consume(len);
            let (value, repeat) = match entry_value(e) {
                symbol @ 0..=15 => (symbol as u8, 1),
                16 => {
                    let previous = *lengths[..i].last().ok_or(InflateError::Codes)?;
                    (previous, 3 + self.take(input, 2)? as usize)
                }
                17 => (0, 3 + self.take(input, 3)? as usize),
                _ => (0, 11 + self.take(input, 7)? as usize),
            };
            if i + repeat > total {
                return Err(InflateError::Codes);
            }
            lengths[i..i + repeat].fill(value);
            i += repeat;
        }
        if lengths[END_OF_BLOCK] == 0 {
            return Err(InflateError::Codes);
        }
        build_table(
            &lengths[..litlen_count],
            LITLEN_BITS,
            &mut self.litlen,
            litlen_entry,
            true,
        )?;
        build_table(
            &lengths[litlen_count..total],
            DIST_BITS,
            &mut self.dist,
            dist_entry,
            true,
        )
    }

    fn stored(
        &mut self,
        input: &[u8],
        out: &mut [u8],
        filled: &mut usize,
        remaining: usize,
    ) -> Result<usize, InflateError> {
        let room = out.len() - *filled;
        let n = remaining.min(room);
        let mut copied = 0;
        // Whole bytes still in the bit buffer come first.
        while copied < n && self.count >= 8 {
            out[*filled] = self.bits as u8;
            self.consume(8);
            *filled += 1;
            copied += 1;
        }
        if copied == n {
            return Ok(copied);
        }
        // The bit buffer is empty, but may hold bits of the input bytes copied next.
        self.bits = 0;
        let direct = (n - copied).min(input.len() - self.pos);
        out[*filled..*filled + direct].copy_from_slice(&input[self.pos..self.pos + direct]);
        self.pos += direct;
        *filled += direct;
        copied += direct;
        if copied < n {
            return Err(InflateError::Truncated);
        }
        Ok(copied)
    }

    /// Decode symbols until the block ends (`true`) or the output is full (`false`).
    fn huffman(
        &mut self,
        input: &[u8],
        out: &mut [u8],
        filled: &mut usize,
    ) -> Result<bool, InflateError> {
        let mut pos = *filled;
        let result = self.huffman_at(input, out, &mut pos);
        *filled = pos;
        result
    }

    fn huffman_at(
        &mut self,
        input: &[u8],
        out: &mut [u8],
        pos: &mut usize,
    ) -> Result<bool, InflateError> {
        if let Some((length, distance)) = self.pending.take() {
            let n = length.min(out.len() - *pos);
            copy_match(out, *pos, distance, n);
            *pos += n;
            if n < length {
                self.pending = Some((length - n, distance));
                return Ok(false);
            }
        }
        // Fast loop: each iteration writes at most one match (with up to 8 bytes of slack
        // past it) and reads at most 48 bits, refilled from 8 whole input bytes.
        const OUT_SLACK: usize = MAX_MATCH + 8;
        let litlen = &self.litlen[..];
        let dist = &self.dist[..];
        let (mut bits, mut count, mut in_pos) = (self.bits, self.count, self.pos);
        let in_end = input.len().saturating_sub(8);
        let out_end = out.len().saturating_sub(OUT_SLACK);
        let mut fast_result = None;
        while in_pos <= in_end && *pos <= out_end {
            let word = u64::from_le_bytes(input[in_pos..in_pos + 8].try_into().unwrap_or([0; 8]));
            bits |= word << count;
            in_pos += ((63 - count) >> 3) as usize;
            count |= 56;

            let mut e = litlen[(bits & ((1 << LITLEN_BITS) - 1)) as usize];
            if entry_kind(e) == KIND_SUBTABLE {
                let index = (bits >> LITLEN_BITS) & ((1 << entry_len(e)) - 1);
                e = litlen[entry_value(e) + index as usize];
            }
            let len = entry_len(e);
            bits >>= len;
            count -= len;
            match entry_kind(e) {
                KIND_LITERAL => {
                    out[*pos] = entry_value(e) as u8;
                    *pos += 1;
                    // A second literal fits in the bits left without refilling.
                    let e2 = litlen[(bits & ((1 << LITLEN_BITS) - 1)) as usize];
                    if entry_kind(e2) == KIND_LITERAL {
                        let len2 = entry_len(e2);
                        bits >>= len2;
                        count -= len2;
                        out[*pos] = entry_value(e2) as u8;
                        *pos += 1;
                    }
                }
                KIND_LENGTH => {
                    let extra = entry_extra(e);
                    let length = entry_value(e) + (bits & ((1 << extra) - 1)) as usize;
                    bits >>= extra;
                    count -= extra;
                    let mut d = dist[(bits & ((1 << DIST_BITS) - 1)) as usize];
                    if entry_kind(d) == KIND_SUBTABLE {
                        let index = (bits >> DIST_BITS) & ((1 << entry_len(d)) - 1);
                        d = dist[entry_value(d) + index as usize];
                    }
                    if entry_kind(d) == KIND_INVALID {
                        fast_result = Some(Err(InflateError::Symbol));
                        break;
                    }
                    let dlen = entry_len(d);
                    bits >>= dlen;
                    count -= dlen;
                    let dextra = entry_extra(d);
                    let distance = entry_value(d) + (bits & ((1 << dextra) - 1)) as usize;
                    bits >>= dextra;
                    count -= dextra;
                    if distance > *pos {
                        fast_result = Some(Err(InflateError::Distance));
                        break;
                    }
                    copy_match_fast(out, *pos, distance, length);
                    *pos += length;
                }
                KIND_END => {
                    fast_result = Some(Ok(true));
                    break;
                }
                _ => {
                    fast_result = Some(Err(InflateError::Symbol));
                    break;
                }
            }
        }
        // Give back whole bytes the bit buffer holds beyond what it needs.
        self.bits = bits;
        self.count = count;
        self.pos = in_pos;
        if let Some(result) = fast_result {
            return result;
        }
        self.huffman_slow(input, out, pos)
    }

    /// Symbol by symbol, checking input and output space at every step.
    fn huffman_slow(
        &mut self,
        input: &[u8],
        out: &mut [u8],
        pos: &mut usize,
    ) -> Result<bool, InflateError> {
        loop {
            if *pos == out.len() {
                return Ok(false);
            }
            if self.count < 48 {
                self.refill(input);
            }
            let mut e = self.litlen[(self.bits & ((1 << LITLEN_BITS) - 1)) as usize];
            if entry_kind(e) == KIND_SUBTABLE {
                let index = (self.bits >> LITLEN_BITS) & ((1 << entry_len(e)) - 1);
                e = self.litlen[entry_value(e) + index as usize];
            }
            let len = entry_len(e);
            match entry_kind(e) {
                KIND_INVALID => return Err(self.unassigned(e)),
                _ if len > self.count => return Err(InflateError::Truncated),
                KIND_LITERAL => {
                    self.consume(len);
                    out[*pos] = entry_value(e) as u8;
                    *pos += 1;
                }
                KIND_END => {
                    self.consume(len);
                    return Ok(true);
                }
                _ => {
                    self.consume(len);
                    let extra = entry_extra(e);
                    let length = entry_value(e) + self.take(input, extra)? as usize;
                    if self.count < 28 {
                        self.refill(input);
                    }
                    let mut d = self.dist[(self.bits & ((1 << DIST_BITS) - 1)) as usize];
                    if entry_kind(d) == KIND_SUBTABLE {
                        let index = (self.bits >> DIST_BITS) & ((1 << entry_len(d)) - 1);
                        d = self.dist[entry_value(d) + index as usize];
                    }
                    let dlen = entry_len(d);
                    if entry_kind(d) == KIND_INVALID {
                        return Err(self.unassigned(d));
                    }
                    if dlen > self.count {
                        return Err(InflateError::Truncated);
                    }
                    self.consume(dlen);
                    let distance = entry_value(d) + self.take(input, entry_extra(d))? as usize;
                    if distance > *pos {
                        return Err(InflateError::Distance);
                    }
                    let n = length.min(out.len() - *pos);
                    copy_match(out, *pos, distance, n);
                    *pos += n;
                    if n < length {
                        self.pending = Some((length - n, distance));
                        return Ok(false);
                    }
                }
            }
        }
    }

    /// A reserved symbol, or a code the block's Huffman code leaves unassigned (whose
    /// length is unknown: with fewer bits left than any code has, the input may simply
    /// have been cut short).
    const fn unassigned(&self, entry: u32) -> InflateError {
        let len = entry_len(entry);
        if (len > 0 && len <= self.count) || self.count >= MAX_CODE_BITS as u32 {
            InflateError::Symbol
        } else {
            InflateError::Truncated
        }
    }
}

/// Copy a match of `length` bytes from `distance` back, byte-exact (no writes past it).
fn copy_match(out: &mut [u8], pos: usize, distance: usize, length: usize) {
    let src = pos - distance;
    if distance >= length {
        out.copy_within(src..src + length, pos);
    } else if distance == 1 {
        let byte = out[src];
        out[pos..pos + length].fill(byte);
    } else {
        // Overlapping: the copied prefix repeats with period `distance`; double it.
        let mut copied = 0;
        while copied < length {
            let n = (pos + copied - src).min(length - copied);
            out.copy_within(src..src + n, pos + copied);
            copied += n;
        }
    }
}

/// [`copy_match`], allowed to write up to 8 bytes past the match.
#[inline]
fn copy_match_fast(out: &mut [u8], pos: usize, distance: usize, length: usize) {
    if distance >= 8 {
        let src = pos - distance;
        let mut i = 0;
        while i < length {
            let word: [u8; 8] = out[src + i..src + i + 8].try_into().unwrap_or([0; 8]);
            out[pos + i..pos + i + 8].copy_from_slice(&word);
            i += 8;
        }
    } else {
        copy_match(out, pos, distance, length);
    }
}

/// Decompress a complete stream, failing if it would produce more than `limit` bytes.
///
/// # Errors
/// Returns an error for a malformed or truncated stream or one exceeding `limit`.
pub fn decompress(format: Format, input: &[u8], limit: usize) -> Result<Vec<u8>, InflateError> {
    let mut inflater = Inflater::new(format);
    let mut out = Vec::new();
    let mut filled = 0;
    // One byte past the limit tells "exactly the limit" from "more".
    let cap = limit.saturating_add(1);
    let mut size = input.len().saturating_mul(4).max(1024).min(cap);
    loop {
        out.try_reserve_exact(size - out.len())
            .map_err(|_| InflateError::Limit)?;
        out.resize(size, 0);
        let status = inflater.inflate(input, &mut out, &mut filled)?;
        if filled > limit {
            return Err(InflateError::Limit);
        }
        if status == Status::Done {
            out.truncate(filled);
            return Ok(out);
        }
        size = size.saturating_mul(2).min(cap);
    }
}
