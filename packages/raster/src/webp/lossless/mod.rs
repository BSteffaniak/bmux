//! Lossless VP8L decoding (RFC 9649): transforms, color cache, meta prefix
//! codes and LZ77 backward references. Pixels are ARGB `u32`s
//! (`a << 24 | r << 16 | g << 8 | b`).

mod bits;
mod huffman;
mod transform;

use bits::BitReader;
use huffman::HuffmanTree;
use transform::Transform;

use super::{Limits, zeroed};

const SIGNATURE: u8 = 0x2f;
const NUM_LITERAL_CODES: u16 = 256;
const NUM_LENGTH_CODES: u16 = 24;
const NUM_DISTANCE_CODES: usize = 40;
const MAX_CACHE_BITS: u32 = 11;
const CODE_LENGTH_CODES: usize = 19;
const CODE_LENGTH_ORDER: [usize; CODE_LENGTH_CODES] = [
    17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
];

/// `(dy << 4) | (8 - dx)` for the 120 short distance codes (RFC 9649 section 4.2.2).
const CODE_TO_PLANE: [u8; 120] = [
    0x18, 0x07, 0x17, 0x19, 0x28, 0x06, 0x27, 0x29, 0x16, 0x1a, 0x26, 0x2a, 0x38, 0x05, 0x37, 0x39,
    0x15, 0x1b, 0x36, 0x3a, 0x25, 0x2b, 0x48, 0x04, 0x47, 0x49, 0x14, 0x1c, 0x35, 0x3b, 0x46, 0x4a,
    0x24, 0x2c, 0x58, 0x45, 0x4b, 0x34, 0x3c, 0x03, 0x57, 0x59, 0x13, 0x1d, 0x56, 0x5a, 0x23, 0x2d,
    0x44, 0x4c, 0x55, 0x5b, 0x33, 0x3d, 0x68, 0x02, 0x67, 0x69, 0x12, 0x1e, 0x66, 0x6a, 0x22, 0x2e,
    0x54, 0x5c, 0x43, 0x4d, 0x65, 0x6b, 0x32, 0x3e, 0x78, 0x01, 0x77, 0x79, 0x53, 0x5d, 0x11, 0x1f,
    0x64, 0x6c, 0x42, 0x4e, 0x76, 0x7a, 0x21, 0x2f, 0x75, 0x7b, 0x31, 0x3f, 0x63, 0x6d, 0x52, 0x5e,
    0x00, 0x74, 0x7c, 0x41, 0x4f, 0x10, 0x20, 0x62, 0x6e, 0x30, 0x73, 0x7d, 0x51, 0x5f, 0x40, 0x72,
    0x7e, 0x61, 0x6f, 0x50, 0x71, 0x7f, 0x60, 0x70,
];

/// Width, height and alpha hint of a VP8L bitstream.
///
/// # Errors
/// Returns an error for a missing signature or unknown version.
pub(super) fn header(data: &[u8]) -> Result<(u32, u32, bool), String> {
    if data.len() < 5 || data[0] != SIGNATURE {
        return Err("invalid VP8L signature".into());
    }
    let mut br = BitReader::new(&data[1..]);
    let w = br.read(14) + 1;
    let h = br.read(14) + 1;
    let alpha = br.read_bit();
    if br.read(3) != 0 {
        return Err("unsupported VP8L version".into());
    }
    Ok((w, h, alpha))
}

/// Decode a VP8L bitstream (with its header) to ARGB pixels.
///
/// # Errors
/// Returns an error for malformed data or an exceeded working budget.
pub(super) fn decode(data: &[u8], limits: Limits) -> Result<Vec<u32>, String> {
    let (w, h, _) = header(data)?;
    // Read past the header with the same reader, as libwebp does.
    let mut br = BitReader::new(data);
    br.read(8);
    br.read(14);
    br.read(14);
    br.read(4);
    let mut decoder = Decoder {
        br: &mut br,
        budget: limits.work_budget(),
        alpha_plane: false,
    };
    decoder.image_stream(w as usize, h as usize, true)
}

/// Decode a headerless VP8L stream of known size (an `ALPH` payload).
///
/// # Errors
/// Returns an error for malformed data or an exceeded working budget.
pub(super) fn decode_headerless(
    data: &[u8],
    w: u32,
    h: u32,
    limits: Limits,
) -> Result<Vec<u32>, String> {
    let mut br = BitReader::new(data);
    let mut decoder = Decoder {
        br: &mut br,
        budget: limits.work_budget(),
        alpha_plane: true,
    };
    decoder.image_stream(w as usize, h as usize, true)
}

/// The five prefix codes of one meta code: green (with lengths and cache
/// indices), red, blue, alpha and distance.
struct Group {
    trees: [HuffmanTree; 5],
    /// Red, blue and alpha take no bits.
    trivial_literal: bool,
}

const GREEN: usize = 0;
const RED: usize = 1;
const BLUE: usize = 2;
const ALPHA: usize = 3;
const DIST: usize = 4;

/// The prefix codes of an image and the entropy image that selects them.
struct Codes {
    groups: Vec<Group>,
    /// Group index per `1 << bits` square block, when there is more than one.
    meta: Option<(u32, usize, Vec<u32>)>,
}

impl Codes {
    #[inline]
    fn group(&self, x: usize, y: usize) -> &Group {
        match &self.meta {
            Some((bits, xsize, image)) => {
                &self.groups[image[(y >> bits) * xsize + (x >> bits)] as usize]
            }
            None => &self.groups[0],
        }
    }
}

struct Decoder<'r, 'a> {
    br: &'r mut BitReader<'a>,
    budget: u64,
    /// Decoding an `ALPH` plane, where libwebp accepts palette-only streams
    /// whose last symbol runs past the data (its 8-bit alpha path).
    alpha_plane: bool,
}

const fn subsample(size: usize, bits: u32) -> usize {
    (size + (1 << bits) - 1) >> bits
}

impl Decoder<'_, '_> {
    fn charge(&mut self, pixels: usize) -> Result<(), String> {
        self.budget = (pixels as u64)
            .checked_mul(4)
            .and_then(|bytes| self.budget.checked_sub(bytes))
            .ok_or("WebP lossless data exceeds the working budget")?;
        Ok(())
    }

    /// An entropy-coded image (RFC 9649 section 5): the main image when
    /// `level0`, with its transforms applied, else a sub-image.
    fn image_stream(
        &mut self,
        xsize: usize,
        ysize: usize,
        level0: bool,
    ) -> Result<Vec<u32>, String> {
        let mut transforms: Vec<Transform> = Vec::new();
        let mut coded_xsize = xsize;
        if level0 {
            let mut seen = 0u8;
            while self.br.read_bit() {
                let kind = self.br.read(2) as u8;
                if seen & (1 << kind) != 0 {
                    return Err("repeated VP8L transform".into());
                }
                seen |= 1 << kind;
                let transform = self.transform(kind, &mut coded_xsize, ysize)?;
                transforms.push(transform);
            }
        }
        let cache_bits = if self.br.read_bit() {
            let bits = self.br.read(4);
            if !(1..=MAX_CACHE_BITS).contains(&bits) {
                return Err("invalid VP8L color cache size".into());
            }
            bits
        } else {
            0
        };
        let codes = self.codes(coded_xsize, ysize, cache_bits, level0)?;
        let lenient = level0
            && self.alpha_plane
            && cache_bits == 0
            && matches!(transforms.as_slice(), [Transform::ColorIndexing { .. }])
            && codes.groups.iter().all(|g| g.trivial_literal);
        let mut data = self.entropy_coded(coded_xsize, ysize, &codes, cache_bits, lenient)?;
        drop(codes);
        for transform in transforms.iter().rev() {
            data = transform.inverse(data, ysize)?;
        }
        Ok(data)
    }

    fn transform(
        &mut self,
        kind: u8,
        xsize: &mut usize,
        ysize: usize,
    ) -> Result<Transform, String> {
        let width = *xsize;
        Ok(match kind {
            0 | 1 => {
                let bits = self.br.read(3) + 2;
                let data =
                    self.image_stream(subsample(width, bits), subsample(ysize, bits), false)?;
                if kind == 0 {
                    Transform::Predictor { bits, width, data }
                } else {
                    Transform::Color { bits, width, data }
                }
            }
            2 => Transform::SubtractGreen,
            _ => {
                let colors = self.br.read(8) as usize + 1;
                let bits = match colors {
                    0..=2 => 3,
                    3..=4 => 2,
                    5..=16 => 1,
                    _ => 0,
                };
                *xsize = subsample(width, bits);
                let palette = self.image_stream(colors, 1, false)?;
                Transform::ColorIndexing {
                    bits,
                    width,
                    palette: transform::expand_palette(&palette, bits),
                }
            }
        })
    }

    /// The prefix codes of an image, with the entropy image when `meta_allowed`.
    fn codes(
        &mut self,
        xsize: usize,
        ysize: usize,
        cache_bits: u32,
        meta_allowed: bool,
    ) -> Result<Codes, String> {
        let mut meta = None;
        let mut num_groups = 1;
        // Maps a group index in the stream to its stored slot, if it is used.
        let mut mapping: Option<Vec<Option<u32>>> = None;
        if meta_allowed && self.br.read_bit() {
            let bits = self.br.read(3) + 2;
            let (hx, hy) = (subsample(xsize, bits), subsample(ysize, bits));
            let mut image = self.image_stream(hx, hy, false)?;
            let max = image.iter().map(|&p| (p >> 8) & 0xffff).max().unwrap_or(0);
            num_groups = max as usize + 1;
            // Store only the groups the entropy image refers to, in stream order.
            let mut map = vec![None; num_groups];
            for p in &image {
                map[((p >> 8) & 0xffff) as usize] = Some(0);
            }
            let mut used = 0;
            for slot in map.iter_mut().flatten() {
                *slot = used;
                used += 1;
            }
            for p in &mut image {
                *p = map[((*p >> 8) & 0xffff) as usize].unwrap_or(0);
            }
            mapping = Some(map);
            if used > 1 {
                meta = Some((bits, hx, image));
            }
        }
        if self.br.eos() {
            return Err("truncated VP8L prefix codes".into());
        }
        // Each group's five codes take at least 20 bits.
        if self.br.bits_unloaded() + 64 < num_groups as u64 * 20 {
            return Err("truncated VP8L prefix codes".into());
        }
        let green_size = usize::from(NUM_LITERAL_CODES + NUM_LENGTH_CODES)
            + if cache_bits > 0 { 1 << cache_bits } else { 0 };
        let sizes = [green_size, 256, 256, 256, NUM_DISTANCE_CODES];
        let mut groups = Vec::new();
        for i in 0..num_groups {
            let used = mapping.as_ref().is_none_or(|m| m[i].is_some());
            let mut trees = Vec::with_capacity(5);
            for &size in &sizes {
                let mut scratch = u64::MAX;
                let budget = if used { &mut self.budget } else { &mut scratch };
                let tree = read_code(self.br, size, budget)?;
                trees.push(tree);
            }
            if used {
                let trees: [HuffmanTree; 5] = trees
                    .try_into()
                    .map_err(|_| "internal error: prefix code count")?;
                let trivial_literal = [RED, BLUE, ALPHA].iter().all(|&t| trees[t].is_single());
                groups.push(Group {
                    trees,
                    trivial_literal,
                });
            }
        }
        Ok(Codes { groups, meta })
    }

    /// LZ77-coded ARGB pixels with a color cache (RFC 9649 section 5.2.2).
    fn entropy_coded(
        &mut self,
        width: usize,
        height: usize,
        codes: &Codes,
        cache_bits: u32,
        lenient: bool,
    ) -> Result<Vec<u32>, String> {
        let total = width.checked_mul(height).ok_or("VP8L image too large")?;
        self.charge(total)?;
        let mut data = zeroed::<u32>(total)?;
        let cache_size = if cache_bits > 0 {
            1usize << cache_bits
        } else {
            0
        };
        let mut cache = vec![0u32; cache_size];
        let cache_shift = 32 - cache_bits;
        let mut cached = 0;
        let (mut pos, mut x, mut y) = (0, 0, 0);
        let br = &mut *self.br;
        while pos < total {
            let group = codes.group(x, y);
            br.fill();
            let code = group.trees[GREEN].read(br);
            if code < NUM_LITERAL_CODES {
                let red = group.trees[RED].read(br);
                if !group.trivial_literal {
                    br.fill();
                }
                let blue = group.trees[BLUE].read(br);
                let alpha = group.trees[ALPHA].read(br);
                data[pos] = u32::from(alpha) << 24
                    | u32::from(red) << 16
                    | u32::from(code) << 8
                    | u32::from(blue);
                pos += 1;
                x += 1;
                if x == width {
                    x = 0;
                    y += 1;
                }
            } else if code < NUM_LITERAL_CODES + NUM_LENGTH_CODES {
                let length = prefix_value(code - NUM_LITERAL_CODES, br);
                let dist_symbol = group.trees[DIST].read(br);
                br.fill();
                let dist = plane_to_distance(width, prefix_value(dist_symbol, br));
                if br.eos() && !lenient {
                    break;
                }
                if pos < dist || total - pos < length {
                    return Err("invalid VP8L backward reference".into());
                }
                for i in pos..pos + length {
                    data[i] = data[i - dist];
                }
                pos += length;
                x += length;
                while x >= width {
                    x -= width;
                    y += 1;
                }
            } else {
                let key = usize::from(code - NUM_LITERAL_CODES - NUM_LENGTH_CODES);
                if key >= cache_size {
                    return Err("invalid VP8L color cache index".into());
                }
                for &p in &data[cached..pos] {
                    cache[(p.wrapping_mul(0x1e35_a7bd) >> cache_shift) as usize] = p;
                }
                cached = pos;
                data[pos] = cache[key];
                pos += 1;
                x += 1;
                if x == width {
                    x = 0;
                    y += 1;
                }
            }
            if br.eos() {
                break;
            }
        }
        if br.eos() && (!lenient || pos < total) {
            return Err("truncated VP8L image data".into());
        }
        Ok(data)
    }
}

/// A length or distance from its prefix symbol and extra bits (RFC 9649 section 5.2.2).
fn prefix_value(symbol: u16, br: &mut BitReader<'_>) -> usize {
    if symbol < 4 {
        return usize::from(symbol) + 1;
    }
    let extra = u32::from(symbol - 2) >> 1;
    let offset = (2 + usize::from(symbol & 1)) << extra;
    offset + br.read(extra) as usize + 1
}

fn plane_to_distance(width: usize, code: usize) -> usize {
    if code > CODE_TO_PLANE.len() {
        return code - CODE_TO_PLANE.len();
    }
    let plane = CODE_TO_PLANE[code - 1];
    let dy = usize::from(plane >> 4);
    let dx = 8 - i64::from(plane & 0xf);
    let dist = (dy * width) as i64 + dx;
    if dist >= 1 { dist as usize } else { 1 }
}

/// Read one prefix code of `alphabet` symbols (RFC 9649 section 3.7.2.1).
fn read_code(
    br: &mut BitReader<'_>,
    alphabet: usize,
    budget: &mut u64,
) -> Result<HuffmanTree, String> {
    // Simple codes may name symbols up to 255 even in smaller alphabets; those
    // symbols are then dropped.
    let mut lengths = vec![0u8; alphabet.max(256)];
    if br.read_bit() {
        let two = br.read_bit();
        let first_bits = if br.read_bit() { 8 } else { 1 };
        let first = br.read(first_bits);
        lengths[first as usize] = 1;
        if two {
            lengths[br.read(8) as usize] = 1;
        }
    } else {
        let mut length_lengths = [0u8; CODE_LENGTH_CODES];
        let count = br.read(4) as usize + 4;
        for &symbol in &CODE_LENGTH_ORDER[..count] {
            length_lengths[symbol] = br.read(3) as u8;
        }
        let mut scratch = u64::MAX;
        let length_code = HuffmanTree::build(&length_lengths, &mut scratch)?;
        read_code_lengths(br, &length_code, &mut lengths[..alphabet])?;
    }
    if br.eos() {
        return Err("truncated VP8L prefix code".into());
    }
    HuffmanTree::build(&lengths[..alphabet], budget)
}

fn read_code_lengths(
    br: &mut BitReader<'_>,
    length_code: &HuffmanTree,
    lengths: &mut [u8],
) -> Result<(), String> {
    let mut max_symbol = if br.read_bit() {
        let bits = 2 + 2 * br.read(3);
        let max = 2 + br.read(bits) as usize;
        if max > lengths.len() {
            return Err("invalid VP8L code length count".into());
        }
        max
    } else {
        lengths.len()
    };
    let mut previous = 8;
    let mut symbol = 0;
    while symbol < lengths.len() {
        if max_symbol == 0 {
            break;
        }
        max_symbol -= 1;
        br.fill();
        let code = length_code.read(br);
        if br.eos() {
            break;
        }
        if code < 16 {
            lengths[symbol] = code as u8;
            symbol += 1;
            if code != 0 {
                previous = code as u8;
            }
        } else {
            let (extra, base) = match code {
                16 => (2, 3),
                17 => (3, 3),
                _ => (7, 11),
            };
            let repeat = br.read(extra) as usize + base;
            if symbol + repeat > lengths.len() {
                return Err("invalid VP8L code length repeat".into());
            }
            let value = if code == 16 { previous } else { 0 };
            lengths[symbol..symbol + repeat].fill(value);
            symbol += repeat;
        }
    }
    if br.eos() {
        return Err("truncated VP8L code lengths".into());
    }
    Ok(())
}
