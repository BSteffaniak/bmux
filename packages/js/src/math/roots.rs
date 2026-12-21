//! `cbrt` and `hypot` (FreeBSD's `s_cbrt.c`; musl's `hypot.c`).

// Variable names follow the fdlibm sources the code is a port of.
// Constants are written as fdlibm writes them (decimal, more digits than a double holds), and
// every operation rounds on its own: a fused multiply-add would change the results. Exact
// float comparisons and `x - x` (NaN from infinities) are IEEE 754 semantics on purpose.
#![allow(
    clippy::many_single_char_names,
    clippy::excessive_precision,
    clippy::approx_constant,
    clippy::suboptimal_flops,
    clippy::float_cmp,
    clippy::while_float,
    clippy::eq_op,
    clippy::manual_midpoint
)]

use super::high;

const B1: u32 = 715_094_163;
const B2: u32 = 696_219_795;
const P0: f64 = 1.875_951_824_271_770_096_43;
const P1: f64 = -1.884_979_795_433_771_698_75;
const P2: f64 = 1.621_429_720_105_354_466_140;
const P3: f64 = -0.758_397_934_778_766_047_437;
const P4: f64 = 0.145_996_192_886_612_446_982;

/// The cube root.
#[must_use]
pub fn cbrt(x: f64) -> f64 {
    let mut hx = high(x) & 0x7fff_ffff;
    if hx >= 0x7ff0_0000 {
        return x + x;
    }
    let mut bits = x.to_bits();
    if hx < 0x0010_0000 {
        // zero or subnormal
        bits = (x * f64::from_bits(0x4350_0000_0000_0000)).to_bits();
        hx = high(f64::from_bits(bits)) & 0x7fff_ffff;
        if hx == 0 {
            return x;
        }
        hx = hx / 3 + B2;
    } else {
        hx = hx / 3 + B1;
    }
    bits &= 1 << 63;
    bits |= u64::from(hx) << 32;
    let mut t = f64::from_bits(bits);
    // A polynomial approximation of 1/cbrt(r) to 23 bits.
    #[allow(clippy::suspicious_operation_groupings)] // t^3 / x, as fdlibm computes it.
    let r = (t * t) * (t / x);
    t *= (P0 + r * (P1 + r * P2)) + ((r * r) * r) * (P3 + r * P4);
    // Round t away from zero to 23 bits.
    t = f64::from_bits((t.to_bits() + 0x8000_0000) & 0xffff_ffff_c000_0000);
    // One Newton step to 53 bits.
    let s = t * t;
    let r = x / s;
    let w = t + t;
    let r = (r - t) / (w + r);
    t + t * r
}

const SPLIT: f64 = 134_217_729.0; // 2^27 + 1

/// `x * x` as `hi + lo` exactly.
fn square(x: f64) -> (f64, f64) {
    let xc = x * SPLIT;
    let xh = x - xc + xc;
    let xl = x - xh;
    let hi = x * x;
    let lo = xh * xh - hi + 2.0 * xh * xl + xl * xl;
    (hi, lo)
}

/// `sqrt(x * x + y * y)` without undue overflow or underflow.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
pub fn hypot(x: f64, y: f64) -> f64 {
    let mut ux = x.to_bits() & (u64::MAX >> 1);
    let mut uy = y.to_bits() & (u64::MAX >> 1);
    if ux < uy {
        std::mem::swap(&mut ux, &mut uy);
    }
    let ex = (ux >> 52) as i32;
    let ey = (uy >> 52) as i32;
    let (mut x, mut y) = (f64::from_bits(ux), f64::from_bits(uy));
    if ey == 0x7ff {
        return y;
    }
    if ex == 0x7ff || uy == 0 {
        return x;
    }
    if ex - ey > 64 {
        return x + y;
    }
    let mut z = 1.0;
    if ex > 0x3ff + 510 {
        z = f64::from_bits(0x6bb0_0000_0000_0000); // 2^700
        x *= f64::from_bits(0x1430_0000_0000_0000); // 2^-700
        y *= f64::from_bits(0x1430_0000_0000_0000);
    } else if ey < 0x3ff - 450 {
        z = f64::from_bits(0x1430_0000_0000_0000);
        x *= f64::from_bits(0x6bb0_0000_0000_0000);
        y *= f64::from_bits(0x6bb0_0000_0000_0000);
    }
    let (hx, lx) = square(x);
    let (hy, ly) = square(y);
    z * (ly + lx + hy + hx).sqrt()
}
