//! Intra prediction (RFC 6386 sections 12.2 and 12.3) in a work buffer of
//! stride [`BPS`] whose row above and column left of each block hold its
//! neighbours.

pub(super) const BPS: usize = 32;

// 16x16 luma and 8x8 chroma modes (`DC_PRED` .. `TM_PRED`), and the DC
// variants for missing edges.
pub(super) const DC_PRED: u8 = 0;
pub(super) const TM_PRED: u8 = 1;
pub(super) const V_PRED: u8 = 2;
pub(super) const H_PRED: u8 = 3;
pub(super) const DC_NO_TOP: u8 = 4;
pub(super) const DC_NO_LEFT: u8 = 5;
pub(super) const DC_NO_TOP_LEFT: u8 = 6;

// 4x4 luma modes, in the order of the mode probability tables.
const B_DC: u8 = 0;
const B_TM: u8 = 1;
const B_VE: u8 = 2;
const B_HE: u8 = 3;
const B_RD: u8 = 4;
const B_VR: u8 = 5;
const B_LD: u8 = 6;
const B_VL: u8 = 7;
const B_HD: u8 = 8;

#[inline]
fn avg3(a: u8, b: u8, c: u8) -> u8 {
    ((u16::from(a) + 2 * u16::from(b) + u16::from(c) + 2) >> 2) as u8
}

#[inline]
fn avg2(a: u8, b: u8) -> u8 {
    ((u16::from(a) + u16::from(b) + 1) >> 1) as u8
}

fn fill(buf: &mut [u8], at: usize, size: usize, value: u8) {
    for row in 0..size {
        buf[at + row * BPS..at + row * BPS + size].fill(value);
    }
}

fn true_motion(buf: &mut [u8], at: usize, size: usize) {
    let top_left = i32::from(buf[at - BPS - 1]);
    for y in 0..size {
        let left = i32::from(buf[at + y * BPS - 1]);
        for x in 0..size {
            let top = i32::from(buf[at - BPS + x]);
            buf[at + y * BPS + x] = (top + left - top_left).clamp(0, 255) as u8;
        }
    }
}

/// Predict a 16x16 luma (`size` 16) or 8x8 chroma (`size` 8) block.
pub(super) fn predict_block(buf: &mut [u8], at: usize, size: usize, mode: u8) {
    let shift = size.trailing_zeros();
    match mode {
        TM_PRED => true_motion(buf, at, size),
        V_PRED => {
            for y in 0..size {
                buf.copy_within(at - BPS..at - BPS + size, at + y * BPS);
            }
        }
        H_PRED => {
            for y in 0..size {
                let left = buf[at + y * BPS - 1];
                buf[at + y * BPS..at + y * BPS + size].fill(left);
            }
        }
        DC_NO_TOP => {
            let sum: u32 = (0..size).map(|y| u32::from(buf[at + y * BPS - 1])).sum();
            fill(buf, at, size, ((sum + (1 << (shift - 1))) >> shift) as u8);
        }
        DC_NO_LEFT => {
            let sum: u32 = buf[at - BPS..at - BPS + size]
                .iter()
                .map(|&v| u32::from(v))
                .sum();
            fill(buf, at, size, ((sum + (1 << (shift - 1))) >> shift) as u8);
        }
        DC_NO_TOP_LEFT => fill(buf, at, size, 0x80),
        _ => {
            let top: u32 = buf[at - BPS..at - BPS + size]
                .iter()
                .map(|&v| u32::from(v))
                .sum();
            let left: u32 = (0..size).map(|y| u32::from(buf[at + y * BPS - 1])).sum();
            fill(
                buf,
                at,
                size,
                ((top + left + size as u32) >> (shift + 1)) as u8,
            );
        }
    }
}

/// Predict a 4x4 luma block with 4x4 mode `mode`.
pub(super) fn predict4(buf: &mut [u8], at: usize, mode: u8) {
    let top = at - BPS;
    let x = buf[top - 1];
    let [a, b, c, d, e, f, g, h] = [0, 1, 2, 3, 4, 5, 6, 7].map(|i| buf[top + i]);
    let [i, j, k, l] = [0, 1, 2, 3].map(|r| buf[at + r * BPS - 1]);
    let mut out = [[0u8; 4]; 4];
    match mode {
        B_DC => {
            let sum: u32 = [a, b, c, d, i, j, k, l].iter().map(|&v| u32::from(v)).sum();
            out = [[((sum + 4) >> 3) as u8; 4]; 4];
        }
        B_TM => {
            true_motion(buf, at, 4);
            return;
        }
        B_VE => {
            let row = [avg3(x, a, b), avg3(a, b, c), avg3(b, c, d), avg3(c, d, e)];
            out = [row; 4];
        }
        B_HE => {
            out = [
                [avg3(x, i, j); 4],
                [avg3(i, j, k); 4],
                [avg3(j, k, l); 4],
                [avg3(k, l, l); 4],
            ];
        }
        B_RD => {
            let diag = [
                avg3(j, k, l),
                avg3(i, j, k),
                avg3(x, i, j),
                avg3(a, x, i),
                avg3(b, a, x),
                avg3(c, b, a),
                avg3(d, c, b),
            ];
            for (yy, row) in out.iter_mut().enumerate() {
                for (xx, v) in row.iter_mut().enumerate() {
                    *v = diag[3 + xx - yy];
                }
            }
        }
        B_LD => {
            let diag = [
                avg3(a, b, c),
                avg3(b, c, d),
                avg3(c, d, e),
                avg3(d, e, f),
                avg3(e, f, g),
                avg3(f, g, h),
                avg3(g, h, h),
            ];
            for (yy, row) in out.iter_mut().enumerate() {
                for (xx, v) in row.iter_mut().enumerate() {
                    *v = diag[xx + yy];
                }
            }
        }
        B_VR => {
            out[0] = [avg2(x, a), avg2(a, b), avg2(b, c), avg2(c, d)];
            out[1] = [avg3(i, x, a), avg3(x, a, b), avg3(a, b, c), avg3(b, c, d)];
            out[2] = [avg3(j, i, x), out[0][0], out[0][1], out[0][2]];
            out[3] = [avg3(k, j, i), out[1][0], out[1][1], out[1][2]];
        }
        B_VL => {
            out[0] = [avg2(a, b), avg2(b, c), avg2(c, d), avg2(d, e)];
            out[1] = [avg3(a, b, c), avg3(b, c, d), avg3(c, d, e), avg3(d, e, f)];
            out[2] = [out[0][1], out[0][2], out[0][3], avg3(e, f, g)];
            out[3] = [out[1][1], out[1][2], out[1][3], avg3(f, g, h)];
        }
        B_HD => {
            out[0] = [avg2(i, x), avg3(i, x, a), avg3(x, a, b), avg3(a, b, c)];
            out[1] = [avg2(j, i), avg3(j, i, x), out[0][0], out[0][1]];
            out[2] = [avg2(k, j), avg3(k, j, i), out[1][0], out[1][1]];
            out[3] = [avg2(l, k), avg3(l, k, j), out[2][0], out[2][1]];
        }
        _ => {
            // Horizontal-up.
            out[0] = [avg2(i, j), avg3(i, j, k), avg2(j, k), avg3(j, k, l)];
            out[1] = [avg2(j, k), avg3(j, k, l), avg2(k, l), avg3(k, l, l)];
            out[2] = [avg2(k, l), avg3(k, l, l), l, l];
            out[3] = [l; 4];
        }
    }
    for (r, row) in out.iter().enumerate() {
        buf[at + r * BPS..at + r * BPS + 4].copy_from_slice(row);
    }
}
