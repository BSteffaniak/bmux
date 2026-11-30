//! Integer inverse DCT (the stb_image / jidctint-style 12-bit fixed point
//! transform), writing clamped samples into rows `stride` apart. Rows that
//! fall outside `out` are dropped. Arithmetic wraps, as in release builds of
//! the reference decoder, so damaged coefficients never trap.
//!
//! Each pass transforms eight independent lanes at once (columns, then rows of
//! the transposed result), which the compiler turns into vector code.

/// Rounding for the first (column) pass's `>> 10`.
const COLUMN_BIAS: i32 = 512;
/// Rounding and the +128 level shift for the second (row) pass's `>> 17`.
const ROW_BIAS: i32 = 512 + 65536 + (128 << 17);

type Matrix = [[i32; 8]; 8];

/// One 1-D transform of the eight lanes `i`: `s[k][i]` is input `k` of lane `i`,
/// and output `k` of lane `i` goes to `out[k][i]`.
#[inline(always)]
fn pass(s: &Matrix, out: &mut Matrix, bias: i32, shift: u32) {
    for i in 0..8 {
        let p1 = s[2][i].wrapping_add(s[6][i]).wrapping_mul(2217);
        let t2 = p1.wrapping_add(s[6][i].wrapping_mul(-7567));
        let t3 = p1.wrapping_add(s[2][i].wrapping_mul(3135));
        let t0 = s[0][i].wrapping_add(s[4][i]) << 12;
        let t1 = s[0][i].wrapping_sub(s[4][i]) << 12;
        let x0 = t0.wrapping_add(t3).wrapping_add(bias);
        let x3 = t0.wrapping_sub(t3).wrapping_add(bias);
        let x1 = t1.wrapping_add(t2).wrapping_add(bias);
        let x2 = t1.wrapping_sub(t2).wrapping_add(bias);

        let p3 = s[7][i].wrapping_add(s[3][i]);
        let p4 = s[5][i].wrapping_add(s[1][i]);
        let p1 = s[7][i].wrapping_add(s[1][i]);
        let p2 = s[5][i].wrapping_add(s[3][i]);
        let p5 = p3.wrapping_add(p4).wrapping_mul(4816);
        let p1 = p5.wrapping_add(p1.wrapping_mul(-3685));
        let p2 = p5.wrapping_add(p2.wrapping_mul(-10497));
        let p3 = p3.wrapping_mul(-8034);
        let p4 = p4.wrapping_mul(-1597);
        let o3 = s[1][i].wrapping_mul(6149).wrapping_add(p1.wrapping_add(p4));
        let o2 = s[3][i]
            .wrapping_mul(12586)
            .wrapping_add(p2.wrapping_add(p3));
        let o1 = s[5][i].wrapping_mul(8410).wrapping_add(p2.wrapping_add(p4));
        let o0 = s[7][i].wrapping_mul(1223).wrapping_add(p1.wrapping_add(p3));
        out[0][i] = x0.wrapping_add(o3) >> shift;
        out[1][i] = x1.wrapping_add(o2) >> shift;
        out[2][i] = x2.wrapping_add(o1) >> shift;
        out[3][i] = x3.wrapping_add(o0) >> shift;
        out[4][i] = x3.wrapping_sub(o0) >> shift;
        out[5][i] = x2.wrapping_sub(o1) >> shift;
        out[6][i] = x1.wrapping_sub(o2) >> shift;
        out[7][i] = x0.wrapping_sub(o3) >> shift;
    }
}

/// Transpose four rows of four, in the interleaving steps vector units provide.
#[inline(always)]
fn transpose4(a: [i32; 4], b: [i32; 4], c: [i32; 4], d: [i32; 4]) -> [[i32; 4]; 4] {
    let ab_even = [a[0], b[0], a[2], b[2]];
    let ab_odd = [a[1], b[1], a[3], b[3]];
    let cd_even = [c[0], d[0], c[2], d[2]];
    let cd_odd = [c[1], d[1], c[3], d[3]];
    [
        [ab_even[0], ab_even[1], cd_even[0], cd_even[1]],
        [ab_odd[0], ab_odd[1], cd_odd[0], cd_odd[1]],
        [ab_even[2], ab_even[3], cd_even[2], cd_even[3]],
        [ab_odd[2], ab_odd[3], cd_odd[2], cd_odd[3]],
    ]
}

#[inline(always)]
fn transpose(m: &Matrix) -> Matrix {
    let half = |r: usize, h: usize| -> [i32; 4] {
        [
            m[r][4 * h],
            m[r][4 * h + 1],
            m[r][4 * h + 2],
            m[r][4 * h + 3],
        ]
    };
    let block = |rows: usize, h: usize| {
        transpose4(
            half(rows, h),
            half(rows + 1, h),
            half(rows + 2, h),
            half(rows + 3, h),
        )
    };
    let (top_left, top_right) = (block(0, 0), block(0, 1));
    let (bottom_left, bottom_right) = (block(4, 0), block(4, 1));
    let mut t = [[0; 8]; 8];
    for c in 0..4 {
        t[c][..4].copy_from_slice(&top_left[c]);
        t[c][4..].copy_from_slice(&bottom_left[c]);
        t[c + 4][..4].copy_from_slice(&top_right[c]);
        t[c + 4][4..].copy_from_slice(&bottom_right[c]);
    }
    t
}

/// Store row `r` of `rows` at `r * stride`, clamped to samples.
#[inline(always)]
fn store(rows: &Matrix, out: &mut [i16], stride: usize) {
    for (r, row) in rows.iter().enumerate() {
        if let Some(target) = out.get_mut(r * stride..r * stride + 8) {
            for (t, &v) in target.iter_mut().zip(row) {
                *t = v.clamp(0, 255) as i16;
            }
        }
    }
}

/// The DC term's sample value.
#[inline(always)]
const fn dc_value(dc: i32) -> i16 {
    let v = dc.wrapping_add(4).wrapping_add(1024) >> 3;
    (if v < 0 {
        0
    } else if v > 255 {
        255
    } else {
        v
    }) as i16
}

/// A block with only a DC coefficient. `None` when the block does not fit.
#[inline]
pub(super) fn dc_only(block: &[i32; 64], out: &mut [i16], stride: usize) -> Option<()> {
    let value = dc_value(block[0]);
    for r in 0..8 {
        out.get_mut(r * stride..r * stride + 8)?.fill(value);
    }
    Some(())
}

/// The full 8x8 transform (falls back to the DC shortcut when it applies).
#[inline]
pub(super) fn full(block: &[i32; 64], out: &mut [i16], stride: usize) {
    // OR-ing every AC term (no early exit) vectorizes.
    if block[1..].iter().fold(0, |any, &c| any | c) == 0 {
        // The reference writes the rows that fit here.
        let value = dc_value(block[0]);
        for r in 0..8 {
            if let Some(target) = out.get_mut(r * stride..r * stride + 8) {
                target.fill(value);
            }
        }
        return;
    }
    let mut rows: Matrix = [[0; 8]; 8];
    for (row, source) in rows.iter_mut().zip(block.as_chunks::<8>().0) {
        row.copy_from_slice(source);
    }
    // Columns (lane = column), then rows (lane = row, after transposing).
    let mut columns = [[0; 8]; 8];
    pass(&rows, &mut columns, COLUMN_BIAS, 10);
    let mut result = [[0; 8]; 8];
    pass(&transpose(&columns), &mut result, ROW_BIAS, 17);
    store(&transpose(&result), out, stride);
}

/// The transform when only the top-left 4x4 coefficients can be non-zero.
#[inline]
pub(super) fn four_by_four(block: &[i32; 64], out: &mut [i16], stride: usize) {
    let mut columns: Matrix = [[0; 8]; 8];
    for c in 0..4 {
        let i0 = (block[c] << 12).wrapping_add(COLUMN_BIAS);
        let i2 = block[16 + c];
        let p1 = i2.wrapping_mul(2217);
        let p3 = i2.wrapping_mul(5352);
        let (x0, x1, x2, x3) = (
            i0.wrapping_add(p3),
            i0.wrapping_add(p1),
            i0.wrapping_sub(p1),
            i0.wrapping_sub(p3),
        );
        let (i4, i3) = (block[24 + c], block[8 + c]);
        let p5 = i4.wrapping_add(i3).wrapping_mul(4816);
        let p1 = p5.wrapping_add(i3.wrapping_mul(-3685));
        let p2 = p5.wrapping_add(i4.wrapping_mul(-10497));
        let t3 = p5.wrapping_add(i3.wrapping_mul(867));
        let t2 = p5.wrapping_add(i4.wrapping_mul(-5945));
        let t1 = p2.wrapping_add(i3.wrapping_mul(-1597));
        let t0 = p1.wrapping_add(i4.wrapping_mul(-8034));
        let values = [
            x0.wrapping_add(t3),
            x1.wrapping_add(t2),
            x2.wrapping_add(t1),
            x3.wrapping_add(t0),
            x3.wrapping_sub(t0),
            x2.wrapping_sub(t1),
            x1.wrapping_sub(t2),
            x0.wrapping_sub(t3),
        ];
        for (r, value) in values.into_iter().enumerate() {
            columns[r][c] = value >> 10;
        }
    }
    let mut rows: Matrix = [[0; 8]; 8];
    for (row, s) in rows.iter_mut().zip(&columns) {
        let t0 = (s[0] << 12).wrapping_add(ROW_BIAS);
        let t2 = s[2].wrapping_mul(2217);
        let t3 = s[2].wrapping_mul(5352);
        let (x0, x3, x1, x2) = (
            t0.wrapping_add(t3),
            t0.wrapping_sub(t3),
            t0.wrapping_add(t2),
            t0.wrapping_sub(t2),
        );
        let p5 = s[3].wrapping_add(s[1]).wrapping_mul(4816);
        let p1 = p5.wrapping_add(s[1].wrapping_mul(-3685));
        let p2 = p5.wrapping_add(s[3].wrapping_mul(-10497));
        let t3 = p5.wrapping_add(s[1].wrapping_mul(867));
        let t2 = p5.wrapping_add(s[3].wrapping_mul(-5945));
        let t1 = p2.wrapping_add(s[1].wrapping_mul(-1597));
        let t0 = p1.wrapping_add(s[3].wrapping_mul(-8034));
        *row = [
            x0.wrapping_add(t3) >> 17,
            x1.wrapping_add(t2) >> 17,
            x2.wrapping_add(t1) >> 17,
            x3.wrapping_add(t0) >> 17,
            x3.wrapping_sub(t0) >> 17,
            x2.wrapping_sub(t1) >> 17,
            x1.wrapping_sub(t2) >> 17,
            x0.wrapping_sub(t3) >> 17,
        ];
    }
    store(&rows, out, stride);
}
