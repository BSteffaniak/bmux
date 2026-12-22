//! Inverse transforms (RFC 6386 section 14): the Walsh-Hadamard transform of
//! the second-order luma DC block and the 4x4 inverse DCT, with libwebp's
//! exact fixed-point arithmetic.

use super::predict::BPS;
use crate::lanes::transpose4;

#[inline(always)]
const fn mul1(a: i32) -> i32 {
    (a.wrapping_mul(20091) >> 16).wrapping_add(a)
}

#[inline(always)]
const fn mul2(a: i32) -> i32 {
    a.wrapping_mul(35468) >> 16
}

/// Inverse WHT of `input`, writing each output to the DC slot of one of the
/// 16 luma blocks in `coeffs`.
pub(super) fn inverse_wht(input: &[i16; 16], coeffs: &mut [i16]) {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let a0 = i32::from(input[i]) + i32::from(input[12 + i]);
        let a1 = i32::from(input[4 + i]) + i32::from(input[8 + i]);
        let a2 = i32::from(input[4 + i]) - i32::from(input[8 + i]);
        let a3 = i32::from(input[i]) - i32::from(input[12 + i]);
        tmp[i] = a0 + a1;
        tmp[8 + i] = a0 - a1;
        tmp[4 + i] = a3 + a2;
        tmp[12 + i] = a3 - a2;
    }
    for i in 0..4 {
        let dc = tmp[i * 4] + 3;
        let a0 = dc + tmp[3 + i * 4];
        let a1 = tmp[1 + i * 4] + tmp[2 + i * 4];
        let a2 = tmp[1 + i * 4] - tmp[2 + i * 4];
        let a3 = dc - tmp[3 + i * 4];
        let block = i * 4;
        coeffs[block * 16] = ((a0 + a1) >> 3) as i16;
        coeffs[(block + 1) * 16] = ((a3 + a2) >> 3) as i16;
        coeffs[(block + 2) * 16] = ((a0 - a1) >> 3) as i16;
        coeffs[(block + 3) * 16] = ((a3 - a2) >> 3) as i16;
    }
}

/// One 1-D inverse DCT of four lanes: input `k` of lane `i` is `s[k][i]`, output `k` goes to
/// `[k][i]`.
#[inline(always)]
fn pass(s: &[[i32; 4]; 4], bias: i32) -> [[i32; 4]; 4] {
    let mut out = [[0; 4]; 4];
    for i in 0..4 {
        let a = s[0][i] + bias + s[2][i];
        let b = s[0][i] + bias - s[2][i];
        let c = mul2(s[1][i]) - mul1(s[3][i]);
        let d = mul1(s[1][i]) + mul2(s[3][i]);
        out[0][i] = a + d;
        out[1][i] = b + c;
        out[2][i] = b - c;
        out[3][i] = a - d;
    }
    out
}

/// Add the inverse DCT of `input` to the 4x4 block at `buf[at..]`.
#[inline(always)] // Compiled for the tier of `reconstruct`.
pub(super) fn add_inverse_dct(input: &[i16; 16], buf: &mut [u8], at: usize) {
    let mut rows = [[0; 4]; 4];
    for (row, input) in rows.iter_mut().zip(input.as_chunks::<4>().0) {
        *row = input.map(i32::from);
    }
    // Columns (lane = column), then rows (lane = row, after transposing).
    let [a, b, c, d] = pass(&rows, 0);
    let [a, b, c, d] = pass(&transpose4(a, b, c, d), 4);
    for (i, row) in transpose4(a, b, c, d).iter().enumerate() {
        let start = at + i * BPS;
        let pixels: &mut [u8; 4] = (&mut buf[start..start + 4]).try_into().expect("four");
        let predicted = pixels.map(i32::from);
        for x in 0..4 {
            pixels[x] = (predicted[x] + (row[x] >> 3)).clamp(0, 255) as u8;
        }
    }
}
