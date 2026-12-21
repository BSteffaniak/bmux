//! Inverse transforms (RFC 6386 section 14): the Walsh-Hadamard transform of
//! the second-order luma DC block and the 4x4 inverse DCT, with libwebp's
//! exact fixed-point arithmetic.

use super::predict::BPS;

#[inline]
const fn mul1(a: i32) -> i32 {
    (a.wrapping_mul(20091) >> 16).wrapping_add(a)
}

#[inline]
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

/// Add the inverse DCT of `input` to the 4x4 block at `buf[at..]`.
pub(super) fn add_inverse_dct(input: &[i16], buf: &mut [u8], at: usize) {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let (i0, i4, i8, i12) = (
            i32::from(input[i]),
            i32::from(input[4 + i]),
            i32::from(input[8 + i]),
            i32::from(input[12 + i]),
        );
        let a = i0 + i8;
        let b = i0 - i8;
        let c = mul2(i4) - mul1(i12);
        let d = mul1(i4) + mul2(i12);
        tmp[i * 4] = a + d;
        tmp[i * 4 + 1] = b + c;
        tmp[i * 4 + 2] = b - c;
        tmp[i * 4 + 3] = a - d;
    }
    for i in 0..4 {
        let dc = tmp[i] + 4;
        let a = dc + tmp[8 + i];
        let b = dc - tmp[8 + i];
        let c = mul2(tmp[4 + i]) - mul1(tmp[12 + i]);
        let d = mul1(tmp[4 + i]) + mul2(tmp[12 + i]);
        let row = at + i * BPS;
        for (x, v) in [a + d, b + c, b - c, a - d].into_iter().enumerate() {
            let p = &mut buf[row + x];
            *p = (i32::from(*p) + (v >> 3)).clamp(0, 255) as u8;
        }
    }
}
