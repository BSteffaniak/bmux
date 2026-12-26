//! Shared base64 encoding/decoding used by both kitty and iterm2 codecs.

const CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// What [`DECODE`] holds for a byte outside the alphabet.
const INVALID: u8 = 0xFF;

/// Each byte's six bits, or [`INVALID`].
const DECODE: [u8; 256] = {
    let mut table = [INVALID; 256];
    let mut value = 0;
    while value < CHARS.len() {
        table[CHARS[value] as usize] = value as u8;
        value += 1;
    }
    table
};

/// The bit of [`DECODE_AT`] that says a byte is outside the alphabet.
const ERROR: u32 = 1 << 31;

/// Each byte's six bits where the first to fourth character of a group puts them, or [`ERROR`].
static DECODE_AT: [[u32; 256]; 4] = {
    let mut tables = [[ERROR; 256]; 4];
    let mut value = 0;
    while value < CHARS.len() {
        let byte = CHARS[value] as usize;
        tables[0][byte] = (value as u32) << 18;
        tables[1][byte] = (value as u32) << 12;
        tables[2][byte] = (value as u32) << 6;
        tables[3][byte] = value as u32;
        value += 1;
    }
    tables
};

/// Simple base64 decoder (standard alphabet, no padding required).
///
/// Bytes outside the alphabet (padding, whitespace, anything else) are skipped wherever they are.
pub fn base64_decode(input: &[u8]) -> Vec<u8> {
    let mut out = vec![0; input.len() / 4 * 3 + 3];
    let mut written = 0;
    let mut rest = input;
    while !rest.is_empty() {
        let read = decode_groups(rest, &mut out[written..]);
        written += read / 4 * 3;
        rest = &rest[read..];

        // The next group holds a byte to skip, or the input ends in it. Go on a byte at a time
        // until a group holds none: where every group does, starting over each time costs more.
        let mut accum: u32 = 0;
        let mut bits: u32 = 0;
        let mut read = 0;
        let mut skipped = false;
        for &byte in rest {
            read += 1;
            let value = DECODE[usize::from(byte)];
            if value == INVALID {
                skipped = true;
                continue;
            }
            accum = (accum << 6) | u32::from(value);
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out[written] = (accum >> bits) as u8;
                written += 1;
                accum &= (1 << bits) - 1;
            }
            if bits == 0 {
                if !skipped {
                    break;
                }
                skipped = false;
            }
        }
        rest = &rest[read..];
    }
    out.truncate(written);
    out
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma = x86::decode_groups_avx2, Ssse3 = x86::decode_groups_ssse3, Neon = arm::decode_groups];
    /// Decode groups of four characters into three bytes each, up to the first group with a byte
    /// outside the alphabet. Returns the characters read, a multiple of four.
    ///
    /// `out` has room for every whole group of `input`.
    fn decode_groups(input: &[u8], out: &mut [u8]) -> usize {
        decode_groups_from(0, input, out)
    }
}

/// [`decode_groups`] for the characters after the first `read`, which are decoded already.
#[inline(always)]
fn decode_groups_from(read: usize, input: &[u8], out: &mut [u8]) -> usize {
    let groups = input[read..].as_chunks::<4>().0;
    let out = out[read / 4 * 3..].as_chunks_mut::<3>().0;
    let mut decoded = 0;
    for (&[a, b, c, d], out) in groups.iter().zip(out) {
        let [first, second, third, fourth] = &DECODE_AT;
        let group = first[usize::from(a)]
            | second[usize::from(b)]
            | third[usize::from(c)]
            | fourth[usize::from(d)];
        if group & ERROR != 0 {
            break;
        }
        let [_, x, y, z] = group.to_be_bytes();
        *out = [x, y, z];
        decoded += 4;
    }
    read + decoded
}

/// Append padded base64 with a cancellation check per at most 3072 input bytes.
/// Cancellation rolls back this call's output; existing prefix bytes survive.
///
/// # Errors
/// * Returns `Interrupted` when the checkpoint requests cancellation.
pub fn base64_encode_into_cancellable(
    input: &[u8],
    out: &mut Vec<u8>,
    mut cancelled: impl FnMut() -> bool,
) -> std::io::Result<()> {
    let original = out.len();
    // All non-final boundaries are multiples of three, preserving exact padding.
    for chunk in input.chunks(3072) {
        if cancelled() {
            out.truncate(original);
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "image encoding cancelled",
            ));
        }
        base64_encode_into(chunk, out);
    }
    if cancelled() {
        out.truncate(original);
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "image encoding cancelled",
        ));
    }
    Ok(())
}

/// Simple base64 encoder (standard alphabet with padding).
pub fn base64_encode(input: &[u8]) -> String {
    let mut out = Vec::with_capacity(input.len().div_ceil(3) * 4);
    base64_encode_into(input, &mut out);
    // The encoder emits only the standard ASCII alphabet and '=' padding.
    String::from_utf8(out).expect("base64 output is ASCII")
}

/// Append standard padded base64 directly to an existing byte buffer.
///
/// Existing bytes are preserved, and empty input appends nothing. Padding is
/// local to this call, so callers must choose protocol chunk boundaries first.
pub fn base64_encode_into(input: &[u8], out: &mut Vec<u8>) {
    let start = out.len();
    out.resize(start + input.len().div_ceil(3) * 4, b'=');
    encode_groups(input, &mut out[start..]);
    let rest = input.as_chunks::<3>().1;
    if !rest.is_empty() {
        let mut last = [0; 3];
        last[..rest.len()].copy_from_slice(rest);
        let end = out.len() - 4;
        // The characters past the input's bits stay padding.
        out[end..=end + rest.len()].copy_from_slice(&encode_group(last)[..=rest.len()]);
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma = x86::encode_groups_avx2, Ssse3 = x86::encode_groups_ssse3, Neon = arm::encode_groups];
    /// Encode every whole group of three bytes of `input` as four characters.
    fn encode_groups(input: &[u8], out: &mut [u8]) {
        encode_groups_from(0, input, out);
    }
}

/// [`encode_groups`] for the bytes after the first `read`, which are encoded already.
#[inline(always)]
fn encode_groups_from(read: usize, input: &[u8], out: &mut [u8]) {
    let groups = input[read..].as_chunks::<3>().0;
    let out = out[read / 3 * 4..].as_chunks_mut::<4>().0;
    for (group, out) in groups.iter().zip(out) {
        *out = encode_group(*group);
    }
}

#[inline(always)]
fn encode_group([x, y, z]: [u8; 3]) -> [u8; 4] {
    let group = u32::from_be_bytes([0, x, y, z]);
    let char_at = |shift: u32| CHARS[(group >> shift & 0x3F) as usize];
    [char_at(18), char_at(12), char_at(6), char_at(0)]
}

/// Twelve bytes from sixteen characters at a time, or twice that. The way of splitting, joining
/// and translating them is Wojciech Muła's and Daniel Lemire's ("Faster Base64 Encoding and
/// Decoding Using AVX2 Instructions").
#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    use super::{decode_groups_from, encode_groups_from};

    /// Repeat sixteen bytes in both halves.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn twice(half: __m128i) -> __m256i {
        _mm256_broadcastsi128_si256(half)
    }

    /// Where each output character's bits are: bytes 1, 0, 2, 1 of every group of three.
    #[target_feature(enable = "ssse3")]
    #[inline]
    fn spread() -> __m128i {
        _mm_setr_epi8(1, 0, 2, 1, 4, 3, 5, 4, 7, 6, 8, 7, 10, 9, 11, 10)
    }

    /// What to add to six bits for their character, by class: 0 for `a-z`, 1 to 10
    /// for a digit, 11 for `+`, 12 for `/`, 13 for `A-Z`.
    #[target_feature(enable = "ssse3")]
    #[inline]
    fn to_character() -> __m128i {
        _mm_setr_epi8(
            71, -4, -4, -4, -4, -4, -4, -4, -4, -4, -4, -19, -16, 65, 0, 0,
        )
    }

    /// The classes a character's low four bits rule out, one bit a class.
    #[target_feature(enable = "ssse3")]
    #[inline]
    fn low_classes() -> __m128i {
        _mm_setr_epi8(
            0x15, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x13, 0x1A, 0x1B, 0x1B,
            0x1B, 0x1A,
        )
    }

    /// The class of a character's high four bits.
    #[target_feature(enable = "ssse3")]
    #[inline]
    fn high_classes() -> __m128i {
        _mm_setr_epi8(
            0x10, 0x10, 0x01, 0x02, 0x04, 0x08, 0x04, 0x08, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10,
            0x10, 0x10,
        )
    }

    /// What to add to a character for its six bits, by its high four bits (one less for `/`).
    #[target_feature(enable = "ssse3")]
    #[inline]
    fn to_bits() -> __m128i {
        _mm_setr_epi8(0, 16, 19, 4, -65, -65, -71, -71, 0, 0, 0, 0, 0, 0, 0, 0)
    }

    /// Close the gaps between groups of three bytes held in four.
    #[target_feature(enable = "ssse3")]
    #[inline]
    fn close() -> __m128i {
        _mm_setr_epi8(2, 1, 0, 6, 5, 4, 10, 9, 8, 14, 13, 12, -1, -1, -1, -1)
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn encode_groups_avx2(input: &[u8], out: &mut [u8]) {
        let mut read = 0;
        for out in out.as_chunks_mut::<32>().0 {
            // Each half reads sixteen bytes and uses twelve.
            let Some(bytes) = input.get(read..).and_then(|rest| rest.first_chunk::<28>()) else {
                break;
            };
            // SAFETY: both loads are inside the 28 bytes, and need no alignment.
            let bytes = unsafe {
                _mm256_inserti128_si256::<1>(
                    // simulation-safe: only the bytes there reach a result, not the address
                    _mm256_castsi128_si256(_mm_loadu_si128(bytes.as_ptr().cast())),
                    // simulation-safe: only the bytes there reach a result, not the address
                    _mm_loadu_si128(bytes.as_ptr().add(12).cast()),
                )
            };
            let bytes = _mm256_shuffle_epi8(bytes, twice(spread()));
            let odd = _mm256_mulhi_epu16(
                _mm256_and_si256(bytes, _mm256_set1_epi32(0x0FC0_FC00)),
                _mm256_set1_epi32(0x0400_0040),
            );
            let even = _mm256_mullo_epi16(
                _mm256_and_si256(bytes, _mm256_set1_epi32(0x003F_03F0)),
                _mm256_set1_epi32(0x0100_0010),
            );
            let bits = _mm256_or_si256(odd, even);
            let upper = _mm256_cmpgt_epi8(_mm256_set1_epi8(26), bits);
            let class = _mm256_or_si256(
                _mm256_subs_epu8(bits, _mm256_set1_epi8(51)),
                _mm256_and_si256(upper, _mm256_set1_epi8(13)),
            );
            let characters =
                _mm256_add_epi8(bits, _mm256_shuffle_epi8(twice(to_character()), class));
            // SAFETY: `out` is 32 writable bytes; the store needs no alignment.
            unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), characters) };
            read += 24;
        }
        encode_groups_from(read, input, out);
    }

    #[target_feature(enable = "ssse3")]
    pub(super) fn encode_groups_ssse3(input: &[u8], out: &mut [u8]) {
        let mut read = 0;
        for out in out.as_chunks_mut::<16>().0 {
            let Some(bytes) = input.get(read..).and_then(|rest| rest.first_chunk::<16>()) else {
                break;
            };
            // SAFETY: `bytes` is 16 readable bytes; the load needs no alignment.
            // simulation-safe: only the bytes there reach a result, not the address
            let bytes = unsafe { _mm_loadu_si128(bytes.as_ptr().cast()) };
            let bytes = _mm_shuffle_epi8(bytes, spread());
            let odd = _mm_mulhi_epu16(
                _mm_and_si128(bytes, _mm_set1_epi32(0x0FC0_FC00)),
                _mm_set1_epi32(0x0400_0040),
            );
            let even = _mm_mullo_epi16(
                _mm_and_si128(bytes, _mm_set1_epi32(0x003F_03F0)),
                _mm_set1_epi32(0x0100_0010),
            );
            let bits = _mm_or_si128(odd, even);
            let upper = _mm_cmpgt_epi8(_mm_set1_epi8(26), bits);
            let class = _mm_or_si128(
                _mm_subs_epu8(bits, _mm_set1_epi8(51)),
                _mm_and_si128(upper, _mm_set1_epi8(13)),
            );
            let characters = _mm_add_epi8(bits, _mm_shuffle_epi8(to_character(), class));
            // SAFETY: `out` is 16 writable bytes; the store needs no alignment.
            unsafe { _mm_storeu_si128(out.as_mut_ptr().cast(), characters) };
            read += 12;
        }
        encode_groups_from(read, input, out);
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn decode_groups_avx2(input: &[u8], out: &mut [u8]) -> usize {
        let mut read = 0;
        for characters in input.as_chunks::<32>().0 {
            // Each store writes 32 bytes, of which 24 are decoded.
            let Some(out) = out
                .get_mut(read / 4 * 3..)
                .and_then(|out| out.first_chunk_mut::<32>())
            else {
                break;
            };
            // SAFETY: `characters` is 32 readable bytes; the load needs no alignment.
            // simulation-safe: only the bytes there reach a result, not the address
            let characters = unsafe { _mm256_loadu_si256(characters.as_ptr().cast()) };
            // Shuffles use an index's low four bits, and its top bit, which the mask clears.
            let mask = _mm256_set1_epi8(0x2F);
            let high = _mm256_and_si256(_mm256_srli_epi32::<4>(characters), mask);
            let low = _mm256_and_si256(characters, mask);
            let outside = _mm256_and_si256(
                _mm256_shuffle_epi8(twice(low_classes()), low),
                _mm256_shuffle_epi8(twice(high_classes()), high),
            );
            if _mm256_testz_si256(outside, outside) == 0 {
                break;
            }
            let slash = _mm256_cmpeq_epi8(characters, _mm256_set1_epi8(0x2F));
            let bits = _mm256_add_epi8(
                characters,
                _mm256_shuffle_epi8(twice(to_bits()), _mm256_add_epi8(slash, high)),
            );
            let pairs = _mm256_maddubs_epi16(bits, _mm256_set1_epi32(0x0140_0140));
            let groups = _mm256_madd_epi16(pairs, _mm256_set1_epi32(0x0001_1000));
            let bytes = _mm256_permutevar8x32_epi32(
                _mm256_shuffle_epi8(groups, twice(close())),
                _mm256_setr_epi32(0, 1, 2, 4, 5, 6, 7, 7),
            );
            // SAFETY: `out` is 32 writable bytes; the store needs no alignment.
            unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), bytes) };
            read += 32;
        }
        decode_groups_from(read, input, out)
    }

    #[target_feature(enable = "ssse3")]
    pub(super) fn decode_groups_ssse3(input: &[u8], out: &mut [u8]) -> usize {
        let mut read = 0;
        for characters in input.as_chunks::<16>().0 {
            // Each store writes 16 bytes, of which 12 are decoded.
            let Some(out) = out
                .get_mut(read / 4 * 3..)
                .and_then(|out| out.first_chunk_mut::<16>())
            else {
                break;
            };
            // SAFETY: `characters` is 16 readable bytes; the load needs no alignment.
            // simulation-safe: only the bytes there reach a result, not the address
            let characters = unsafe { _mm_loadu_si128(characters.as_ptr().cast()) };
            // Shuffles use an index's low four bits, and its top bit, which the mask clears.
            let mask = _mm_set1_epi8(0x2F);
            let high = _mm_and_si128(_mm_srli_epi32::<4>(characters), mask);
            let low = _mm_and_si128(characters, mask);
            let outside = _mm_and_si128(
                _mm_shuffle_epi8(low_classes(), low),
                _mm_shuffle_epi8(high_classes(), high),
            );
            if _mm_movemask_epi8(_mm_cmpeq_epi8(outside, _mm_setzero_si128())) != 0xFFFF {
                break;
            }
            let slash = _mm_cmpeq_epi8(characters, mask);
            let bits = _mm_add_epi8(
                characters,
                _mm_shuffle_epi8(to_bits(), _mm_add_epi8(slash, high)),
            );
            let pairs = _mm_maddubs_epi16(bits, _mm_set1_epi32(0x0140_0140));
            let groups = _mm_madd_epi16(pairs, _mm_set1_epi32(0x0001_1000));
            let bytes = _mm_shuffle_epi8(groups, close());
            // SAFETY: `out` is 16 writable bytes; the store needs no alignment.
            unsafe { _mm_storeu_si128(out.as_mut_ptr().cast(), bytes) };
            read += 16;
        }
        decode_groups_from(read, input, out)
    }
}

/// NEON loads and stores bytes three and four apart, and looks up 64 bytes at once.
#[cfg(target_arch = "aarch64")]
mod arm {
    use std::arch::aarch64::*;

    use super::{CHARS, DECODE, decode_groups_from, encode_groups_from};

    #[target_feature(enable = "neon")]
    #[inline]
    fn table(bytes: &[u8; 64]) -> uint8x16x4_t {
        // SAFETY: `bytes` is 64 readable bytes.
        // simulation-safe: only the bytes there reach a result, not the address
        unsafe { vld1q_u8_x4(bytes.as_ptr()) }
    }

    #[target_feature(enable = "neon")]
    pub(super) fn encode_groups(input: &[u8], out: &mut [u8]) {
        let characters = table(CHARS);
        let mask = vdupq_n_u8(0x3F);
        let mut read = 0;
        for (bytes, out) in input
            .as_chunks::<48>()
            .0
            .iter()
            .zip(out.as_chunks_mut::<64>().0)
        {
            // SAFETY: `bytes` is 48 readable bytes.
            // simulation-safe: only the bytes there reach a result, not the address
            let uint8x16x3_t(x, y, z) = unsafe { vld3q_u8(bytes.as_ptr()) };
            let a = vshrq_n_u8::<2>(x);
            let b = vandq_u8(vsliq_n_u8::<4>(vshrq_n_u8::<4>(y), x), mask);
            let c = vandq_u8(vsliq_n_u8::<2>(vshrq_n_u8::<6>(z), y), mask);
            let d = vandq_u8(z, mask);
            let characters = uint8x16x4_t(
                vqtbl4q_u8(characters, a),
                vqtbl4q_u8(characters, b),
                vqtbl4q_u8(characters, c),
                vqtbl4q_u8(characters, d),
            );
            // SAFETY: `out` is 64 writable bytes.
            unsafe { vst4q_u8(out.as_mut_ptr(), characters) };
            read += 48;
        }
        encode_groups_from(read, input, out);
    }

    #[target_feature(enable = "neon")]
    pub(super) fn decode_groups(input: &[u8], out: &mut [u8]) -> usize {
        const LOW: &[u8; 64] = DECODE.first_chunk().unwrap();
        const HIGH: &[u8; 64] = DECODE.split_at(64).1.first_chunk().unwrap();
        let (low, high) = (table(LOW), table(HIGH));
        let bits = |characters| {
            // An index past a table's end gives zero, so each character is in one at most.
            vorrq_u8(
                vqtbl4q_u8(low, characters),
                vqtbl4q_u8(high, veorq_u8(characters, vdupq_n_u8(64))),
            )
        };
        let mut read = 0;
        for (characters, out) in input
            .as_chunks::<64>()
            .0
            .iter()
            .zip(out.as_chunks_mut::<48>().0)
        {
            // SAFETY: `characters` is 64 readable bytes.
            // simulation-safe: only the bytes there reach a result, not the address
            let uint8x16x4_t(a, b, c, d) = unsafe { vld4q_u8(characters.as_ptr()) };
            // The top bit is set for a byte past both tables, or invalid in one.
            let past = vorrq_u8(vorrq_u8(a, b), vorrq_u8(c, d));
            let (a, b, c, d) = (bits(a), bits(b), bits(c), bits(d));
            let invalid = vorrq_u8(vorrq_u8(a, b), vorrq_u8(c, d));
            if vmaxvq_u8(vorrq_u8(past, invalid)) >= 0x80 {
                break;
            }
            let bytes = uint8x16x3_t(
                vorrq_u8(vshlq_n_u8::<2>(a), vshrq_n_u8::<4>(b)),
                vorrq_u8(vshlq_n_u8::<4>(b), vshrq_n_u8::<2>(c)),
                vorrq_u8(vshlq_n_u8::<6>(c), d),
            );
            // SAFETY: `out` is 48 writable bytes.
            unsafe { vst3q_u8(out.as_mut_ptr(), bytes) };
            read += 64;
        }
        decode_groups_from(read, input, out)
    }
}

/// The code these kernels replaced, a byte at a time, and proof that every version matches it.
#[cfg(test)]
mod reference_tests {
    use bmux_cpu_dispatch::testing::for_each_tier;
    use proptest::prelude::*;

    use super::*;

    fn decode(input: &[u8]) -> Vec<u8> {
        const TABLE: [u8; 256] = {
            let mut t = [255u8; 256];
            let mut i = 0u8;
            loop {
                if i >= 26 {
                    break;
                }
                t[(b'A' + i) as usize] = i;
                t[(b'a' + i) as usize] = i + 26;
                i += 1;
            }
            i = 0;
            loop {
                if i >= 10 {
                    break;
                }
                t[(b'0' + i) as usize] = i + 52;
                i += 1;
            }
            t[b'+' as usize] = 62;
            t[b'/' as usize] = 63;
            t
        };

        let mut out = Vec::with_capacity(input.len() * 3 / 4);
        let mut accum: u32 = 0;
        let mut bits: u32 = 0;

        for &byte in input {
            let val = TABLE[byte as usize];
            if val == 255 {
                continue; // skip padding and whitespace
            }
            accum = (accum << 6) | val as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((accum >> bits) as u8);
                accum &= (1 << bits) - 1;
            }
        }

        out
    }

    fn encode_into(input: &[u8], out: &mut Vec<u8>) {
        const CHARS: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        out.reserve(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
            let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
            let triple = (b0 << 16) | (b1 << 8) | b2;

            out.push(CHARS[((triple >> 18) & 0x3F) as usize]);
            out.push(CHARS[((triple >> 12) & 0x3F) as usize]);
            if chunk.len() > 1 {
                out.push(CHARS[((triple >> 6) & 0x3F) as usize]);
            } else {
                out.push(b'=');
            }
            if chunk.len() > 2 {
                out.push(CHARS[(triple & 0x3F) as usize]);
            } else {
                out.push(b'=');
            }
        }
    }

    fn check_decode(input: &[u8]) {
        let expected = decode(input);
        for_each_tier(|tier| assert_eq!(base64_decode(input), expected, "{tier}: {input:?}"));
    }

    fn check_encode(input: &[u8]) {
        let mut expected = b"prefix".to_vec();
        encode_into(input, &mut expected);
        for_each_tier(|tier| {
            let mut out = b"prefix".to_vec();
            base64_encode_into(input, &mut out);
            assert_eq!(out, expected, "{tier}: {input:?}");
        });
        check_decode(&expected[6..]);
    }

    #[test]
    fn every_length_matches() {
        let input: Vec<u8> = (0..300_u32).map(|i| (i * 167 + 13) as u8).collect();
        for length in 0..=input.len() {
            check_encode(&input[..length]);
            check_decode(&CHARS.repeat(5)[..length]);
        }
    }

    #[test]
    fn every_byte_matches_at_every_place_of_a_block() {
        for byte in 0..=255 {
            check_decode(&[byte; 200]);
            for at in 0..70 {
                let mut input = CHARS.repeat(3);
                input[at] = byte;
                check_decode(&input);
            }
        }
    }

    proptest! {
        #[test]
        fn random_bytes_match(input in proptest::collection::vec(any::<u8>(), 0..600)) {
            check_encode(&input);
            check_decode(&input);
        }

        #[test]
        fn skipped_bytes_match(
            values in proptest::collection::vec(0..64_usize, 0..600),
            skipped in proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..12),
        ) {
            let mut input: Vec<u8> = values.iter().map(|&value| CHARS[value]).collect();
            for (at, byte) in skipped {
                input.insert(at.index(input.len() + 1), byte);
            }
            check_decode(&input);
        }
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;

    #[test]
    fn bounded_steps_cancel_and_rollback_without_padding_changes() {
        let input: Vec<u8> = (0..20_003).map(|i| (i % 251) as u8).collect();
        let expected = base64_encode(&input);
        let mut complete = b"prefix".to_vec();
        let mut steps = 0;
        base64_encode_into_cancellable(&input, &mut complete, || {
            steps += 1;
            false
        })
        .unwrap();
        assert_eq!(&complete[6..], expected.as_bytes());
        assert_eq!(steps, input.len().div_ceil(3072) + 1);
        for stop in 1..=steps {
            let mut actual = b"prefix".to_vec();
            let mut checks = 0;
            let error = base64_encode_into_cancellable(&input, &mut actual, || {
                checks += 1;
                checks == stop
            })
            .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
            assert_eq!(checks, stop);
            assert_eq!(actual, b"prefix");
        }
    }
}
