//! Canonical prefix codes of VP8L (RFC 9649 section 3.7.2), decoded with a
//! two-level lookup table.

use super::bits::BitReader;

/// Bits resolved by the first-level table.
const ROOT_BITS: u32 = 8;
const MAX_CODE_LENGTH: usize = 15;

#[derive(Clone, Copy, Default)]
struct Entry {
    /// Code length, or for a first-level link, `ROOT_BITS` plus the bits of
    /// its second-level table.
    bits: u8,
    /// Symbol, or for a link, the offset of its second-level table.
    value: u16,
}

/// A prefix code ready for decoding.
pub(super) struct HuffmanTree {
    table: Vec<Entry>,
}

impl HuffmanTree {
    /// Build the canonical code for `code_lengths` (zero means unused),
    /// charging the table to `budget` bytes. Codes must be complete, except a
    /// code of exactly one symbol, which takes no bits to decode.
    pub(super) fn build(code_lengths: &[u8], budget: &mut u64) -> Result<Self, String> {
        let mut count = [0u16; MAX_CODE_LENGTH + 1];
        for &len in code_lengths {
            let len = usize::from(len);
            if len > MAX_CODE_LENGTH {
                return Err("invalid prefix code length".into());
            }
            count[len] += 1;
        }
        let used = code_lengths.len() - usize::from(count[0]);
        if used == 0 {
            return Err("empty prefix code".into());
        }
        // Symbols sorted by code length, then by value.
        let mut offset = [0usize; MAX_CODE_LENGTH + 2];
        for len in 1..=MAX_CODE_LENGTH {
            offset[len + 1] = offset[len] + usize::from(count[len]);
        }
        let mut sorted = vec![0u16; used];
        for (symbol, &len) in code_lengths.iter().enumerate() {
            if len > 0 {
                let slot = &mut offset[usize::from(len)];
                sorted[*slot] = symbol as u16;
                *slot += 1;
            }
        }
        if used == 1 {
            charge(budget, 1)?;
            return Ok(Self {
                table: vec![Entry {
                    bits: 0,
                    value: sorted[0],
                }],
            });
        }
        // Kraft equality: the code must be neither over-subscribed nor incomplete.
        let mut open: i32 = 1;
        for &n in &count[1..] {
            open = (open << 1) - i32::from(n);
            if open < 0 {
                return Err("over-subscribed prefix code".into());
            }
        }
        if open != 0 {
            return Err("incomplete prefix code".into());
        }

        let root_size = 1usize << ROOT_BITS;
        charge(budget, root_size)?;
        let mut table = vec![Entry::default(); root_size];
        let mut key = 0u32;
        let mut symbols = sorted.iter().copied();
        for len in 1..=ROOT_BITS {
            for _ in 0..count[len as usize] {
                let entry = Entry {
                    bits: len as u8,
                    value: symbols.next().unwrap_or(0),
                };
                replicate(&mut table, key as usize, 1 << len, root_size, entry);
                key = next_key(key, len);
            }
        }
        let mask = root_size as u32 - 1;
        let mut low = u32::MAX;
        let mut sub_start = 0;
        let mut sub_size = 0;
        for len in ROOT_BITS + 1..=MAX_CODE_LENGTH as u32 {
            while count[len as usize] > 0 {
                if key & mask != low {
                    let sub_bits = next_table_bits(&count, len);
                    sub_size = 1usize << sub_bits;
                    sub_start = table.len();
                    charge(budget, sub_size)?;
                    table.resize(sub_start + sub_size, Entry::default());
                    low = key & mask;
                    table[low as usize] = Entry {
                        bits: (sub_bits + ROOT_BITS) as u8,
                        value: u16::try_from(sub_start).map_err(|_| "prefix code too large")?,
                    };
                }
                let entry = Entry {
                    bits: (len - ROOT_BITS) as u8,
                    value: symbols.next().unwrap_or(0),
                };
                replicate(
                    &mut table,
                    sub_start + (key >> ROOT_BITS) as usize,
                    1 << (len - ROOT_BITS),
                    sub_size,
                    entry,
                );
                key = next_key(key, len);
                count[len as usize] -= 1;
            }
        }
        Ok(Self { table })
    }

    /// Whether the code has a single symbol, which takes no bits.
    pub(super) fn is_single(&self) -> bool {
        self.table.len() == 1
    }

    /// Decode one symbol (as libwebp's `ReadSymbol`; the caller fills the window).
    #[inline]
    pub(super) fn read(&self, br: &mut BitReader<'_>) -> u16 {
        if self.table.len() == 1 {
            return self.table[0].value;
        }
        let mut entry = self.table[(br.prefetch() & 0xff) as usize];
        if u32::from(entry.bits) > ROOT_BITS {
            br.advance(ROOT_BITS);
            let sub_bits = u32::from(entry.bits) - ROOT_BITS;
            let index = usize::from(entry.value) + (br.prefetch() & ((1 << sub_bits) - 1)) as usize;
            entry = self.table[index];
        }
        br.advance(u32::from(entry.bits));
        entry.value
    }
}

fn charge(budget: &mut u64, entries: usize) -> Result<(), String> {
    let bytes = entries as u64 * std::mem::size_of::<Entry>() as u64;
    *budget = budget
        .checked_sub(bytes)
        .ok_or("WebP prefix codes exceed the working budget")?;
    Ok(())
}

/// Store `entry` at `table[start + k * step]` for every `k * step < size`.
fn replicate(table: &mut [Entry], start: usize, step: usize, size: usize, entry: Entry) {
    let mut at = 0;
    while at < size {
        table[start + at] = entry;
        at += step;
    }
}

/// The next bit-reversed code of length `len` after `key`.
const fn next_key(key: u32, len: u32) -> u32 {
    let mut step = 1 << (len - 1);
    while key & step != 0 {
        step >>= 1;
    }
    if step == 0 {
        key
    } else {
        (key & (step - 1)) + step
    }
}

/// Bits of the second-level table starting with the codes of length `len`.
fn next_table_bits(count: &[u16; MAX_CODE_LENGTH + 1], mut len: u32) -> u32 {
    let mut left = 1i32 << (len - ROOT_BITS);
    while (len as usize) < MAX_CODE_LENGTH {
        left -= i32::from(count[len as usize]);
        if left <= 0 {
            break;
        }
        len += 1;
        left <<= 1;
    }
    len - ROOT_BITS
}

#[cfg(test)]
mod tests {
    use super::{BitReader, HuffmanTree};

    /// Canonical codes (RFC 9649 section 3.7.2.1.1): `(code, length)` per symbol.
    fn canonical(lengths: &[u8]) -> Vec<(u32, u8)> {
        let mut next = [0u32; 17];
        let mut count = [0u32; 17];
        for &l in lengths {
            count[usize::from(l)] += 1;
        }
        count[0] = 0;
        let mut code = 0;
        for len in 1..17 {
            code = (code + count[len - 1]) << 1;
            next[len] = code;
        }
        lengths
            .iter()
            .map(|&l| {
                let c = next[usize::from(l)];
                next[usize::from(l)] += 1;
                (c, l)
            })
            .collect()
    }

    /// Pack symbols LSB-first, each code most significant bit first.
    fn encode(codes: &[(u32, u8)], symbols: &[usize]) -> Vec<u8> {
        let (mut out, mut acc, mut n) = (Vec::new(), 0u64, 0);
        for &s in symbols {
            let (code, len) = codes[s];
            for i in (0..len).rev() {
                acc |= u64::from((code >> i) & 1) << n;
                n += 1;
                if n == 8 {
                    out.push(acc as u8);
                    acc = 0;
                    n = 0;
                }
            }
        }
        out.push(acc as u8);
        out.extend_from_slice(&[0; 8]);
        out
    }

    #[test]
    fn two_level_tables_decode_canonical_codes() {
        // A complete code with lengths 1..=15 plus a second of length 15, and
        // unused symbols.
        let mut lengths: Vec<u8> = (1..=15).collect();
        lengths.extend([15, 0, 0]);
        let codes = canonical(&lengths);
        let symbols: Vec<usize> = (0..lengths.len())
            .filter(|&s| lengths[s] > 0)
            .chain([15, 3, 14, 0, 9])
            .collect();
        let data = encode(&codes, &symbols);
        let tree = HuffmanTree::build(&lengths, &mut { u64::MAX }).unwrap();
        let mut br = BitReader::new(&data);
        for &s in &symbols {
            br.fill();
            assert_eq!(usize::from(tree.read(&mut br)), s);
        }
        assert!(!br.eos());
    }

    #[test]
    fn many_long_codes_decode() {
        // 2^9 symbols of length 9, then split some into length 12.
        let mut lengths = vec![9u8; 512];
        for l in lengths.iter_mut().skip(500) {
            *l = 0;
        }
        // 12 slots of length 9 freed = 12 * 8 codes of length 12.
        lengths.extend(std::iter::repeat_n(12u8, 96));
        let codes = canonical(&lengths);
        let symbols: Vec<usize> = (0..lengths.len())
            .filter(|&s| lengths[s] > 0)
            .rev()
            .collect();
        let data = encode(&codes, &symbols);
        let tree = HuffmanTree::build(&lengths, &mut { u64::MAX }).unwrap();
        let mut br = BitReader::new(&data);
        for &s in &symbols {
            br.fill();
            assert_eq!(usize::from(tree.read(&mut br)), s);
        }
    }
}
