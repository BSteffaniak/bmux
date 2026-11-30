//! Huffman tables (ITU T.81 annex C) with a 9-bit lookahead, plus a combined
//! run/size/value lookahead for AC coefficients that fit in those 9 bits.

/// Bits examined at once by the lookahead tables.
pub(super) const LOOKAHEAD: u8 = 9;
const LOOKAHEAD_SIZE: usize = 1 << LOOKAHEAD;
/// Lookup entry for codes longer than the lookahead: decode them bit by bit.
const TOO_LONG: i32 = (LOOKAHEAD as i32 + 1) << LOOKAHEAD;

pub(super) struct HuffmanTable {
    /// One past the largest code of each length, left-aligned to 16 bits (-1: none).
    pub(super) max_code: [i32; 18],
    /// Index of a length's first value, less its first code.
    pub(super) offset: [i32; 18],
    /// `length << LOOKAHEAD | value` for codes up to the lookahead length.
    pub(super) lookup: [i32; LOOKAHEAD_SIZE],
    /// For AC tables: `value << 8 | run << 4 | consumed bits`, or zero.
    pub(super) ac_lookup: [i16; LOOKAHEAD_SIZE],
    pub(super) values: [u8; 256],
}

impl HuffmanTable {
    /// Build from a DHT segment's code counts (`counts[1..=16]`) and values.
    pub(super) fn new(counts: &[u8; 17], values: [u8; 256], is_dc: bool) -> Result<Self, String> {
        let mut table = Self {
            max_code: [0; 18],
            offset: [0; 18],
            lookup: [TOO_LONG; LOOKAHEAD_SIZE],
            ac_lookup: [0; LOOKAHEAD_SIZE],
            values,
        };
        let mut sizes = [0_u8; 257];
        let mut codes = [0_u32; 257];
        let mut count = 0;
        for (length, &n) in counts.iter().enumerate().skip(1) {
            for _ in 0..n {
                // Totals were checked against 256 when the segment was read.
                sizes[count] = length as u8;
                count += 1;
            }
        }
        let mut code = 0_u32;
        let mut length = usize::from(sizes[0]);
        let mut p = 0;
        while sizes[p] != 0 {
            while usize::from(sizes[p]) == length {
                codes[p] = code;
                code += 1;
                p += 1;
            }
            table.max_code[length] = (code << (16 - length)) as i32;
            if code >= 1 << length {
                return Err("bad Huffman table".to_owned());
            }
            code <<= 1;
            length += 1;
        }
        p = 0;
        for (length, &n) in counts.iter().enumerate() {
            if n == 0 {
                table.max_code[length] = -1;
            } else {
                table.offset[length] = p as i32 - codes[p] as i32;
                p += usize::from(n);
            }
        }
        table.offset[17] = 0;
        table.max_code[17] = 0x000F_FFFF;

        for (symbol, (&size, &code)) in sizes.iter().zip(&codes).take(count).enumerate() {
            if size > LOOKAHEAD {
                break;
            }
            let first = (code as usize) << (LOOKAHEAD - size);
            let entry = (i32::from(size) << LOOKAHEAD) | i32::from(table.values[symbol]);
            table.lookup[first..first + (1 << (LOOKAHEAD - size))].fill(entry);
        }
        if is_dc {
            if table.values[..count].iter().any(|&value| value > 15) {
                return Err("bad Huffman table".to_owned());
            }
        } else {
            table.fill_ac_lookup(&sizes, &codes, count);
        }
        Ok(table)
    }

    fn fill_ac_lookup(&mut self, sizes: &[u8; 257], codes: &[u32; 257], count: usize) {
        // Symbol 255 doubles as the "no short code" marker, as in the reference decoder.
        const ABSENT: u16 = 255;
        let mut symbols = [ABSENT; LOOKAHEAD_SIZE];
        for (symbol, (&size, &code)) in sizes.iter().zip(codes).take(count).enumerate() {
            if size <= LOOKAHEAD {
                let first = (code as usize) << (LOOKAHEAD - size);
                symbols[first..first + (1 << (LOOKAHEAD - size))].fill(symbol as u16);
            }
        }
        for (bits, (&symbol, entry)) in symbols.iter().zip(&mut self.ac_lookup).enumerate() {
            if symbol >= ABSENT {
                continue;
            }
            let run_size = self.values[usize::from(symbol)];
            let run = i16::from(run_size >> 4);
            let magnitude = i16::from(run_size & 15);
            let length = i16::from(sizes[usize::from(symbol)]);
            if magnitude == 0 || length + magnitude > i16::from(LOOKAHEAD) {
                continue;
            }
            let bits = bits as i16;
            let mut value =
                ((bits << length) & ((1 << LOOKAHEAD) - 1)) >> (i16::from(LOOKAHEAD) - magnitude);
            if value < 1 << (magnitude - 1) {
                value += (!0_i16 << magnitude) + 1;
            }
            if (-128..=127).contains(&value) {
                *entry = (value << 8) + (run << 4) + (length + magnitude);
            }
        }
    }
}

/// The Huffman tables of ITU T.81 annex K.3, which Motion-JPEG frames omit.
pub(super) fn motion_jpeg_table(is_dc: bool, index: usize) -> Option<HuffmanTable> {
    const DC_LUMA: ([u8; 17], &[u8]) = (
        [0, 0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0],
        &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
    );
    const DC_CHROMA: ([u8; 17], &[u8]) = (
        [0, 0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0],
        &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
    );
    const AC_LUMA: ([u8; 17], &[u8]) = (
        [0, 0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7D],
        &[
            0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51,
            0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1,
            0x15, 0x52, 0xD1, 0xF0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18,
            0x19, 0x1A, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39,
            0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57,
            0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x73, 0x74, 0x75,
            0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A, 0x92,
            0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7,
            0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3,
            0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8,
            0xD9, 0xDA, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2,
            0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA,
        ],
    );
    const AC_CHROMA: ([u8; 17], &[u8]) = (
        [0, 0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77],
        &[
            0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07,
            0x61, 0x71, 0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09,
            0x23, 0x33, 0x52, 0xF0, 0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25,
            0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38,
            0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x53, 0x54, 0x55, 0x56,
            0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x73, 0x74,
            0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
            0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5,
            0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA,
            0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6,
            0xD7, 0xD8, 0xD9, 0xDA, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF2,
            0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA,
        ],
    );
    let (counts, symbols) = match (is_dc, index) {
        (true, 0) => DC_LUMA,
        (true, 1) => DC_CHROMA,
        (false, 0) => AC_LUMA,
        (false, 1) => AC_CHROMA,
        _ => return None,
    };
    let mut values = [0; 256];
    values[..symbols.len()].copy_from_slice(symbols);
    HuffmanTable::new(&counts, values, is_dc).ok()
}
