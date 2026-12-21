//! `exp`, `expm1`, `log`, `log1p`, `log2`, `log10` (fdlibm's `e_exp.c`, `s_expm1.c`,
//! `e_log.c`, `s_log1p.c`, `e_log2.c`, `e_log10.c`).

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

use super::{high, scalbn};

const LN2_HI: f64 = 6.931_471_803_691_238_164_90e-1;
const LN2_LO: f64 = 1.908_214_929_270_587_700_02e-10;
const INV_LN2: f64 = 1.442_695_040_888_963_387_00;
const P1: f64 = 1.666_666_666_666_660_190_37e-1;
const P2: f64 = -2.777_777_777_701_559_338_42e-3;
const P3: f64 = 6.613_756_321_437_934_361_17e-5;
const P4: f64 = -1.653_390_220_546_525_153_90e-6;
const P5: f64 = 4.138_136_797_057_238_460_39e-8;

/// `e^x`.
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn exp(x: f64) -> f64 {
    let hx = high(x);
    let negative = hx >> 31 != 0;
    let hx = hx & 0x7fff_ffff;
    if hx >= 0x4086_232b {
        // |x| >= 708.39...
        if x.is_nan() {
            return x;
        }
        if x > 709.782_712_893_383_973_096 {
            return x * f64::from_bits(0x7fe0_0000_0000_0000);
        }
        if x < -745.133_219_101_941_108_42 {
            return 0.0;
        }
    }
    let (k, hi, lo, x) = if hx > 0x3fd6_2e42 {
        // |x| > 0.5 ln2
        let k = if hx >= 0x3ff0_a2b2 {
            // |x| >= 1.5 ln2
            (INV_LN2 * x + if negative { -0.5 } else { 0.5 }) as i32
        } else if negative {
            -1
        } else {
            1
        };
        let hi = x - f64::from(k) * LN2_HI;
        let lo = f64::from(k) * LN2_LO;
        (k, hi, lo, hi - lo)
    } else if hx > 0x3e30_0000 {
        // |x| > 2^-28
        (0, x, 0.0, x)
    } else {
        return 1.0 + x;
    };
    let xx = x * x;
    let c = x - xx * (P1 + xx * (P2 + xx * (P3 + xx * (P4 + xx * P5))));
    let y = 1.0 + (x * c / (2.0 - c) - lo + hi);
    if k == 0 { y } else { scalbn(y, k) }
}

const O_THRESHOLD: f64 = 7.097_827_128_933_839_730_96e2;
const Q1: f64 = -3.333_333_333_333_313_164_28e-2;
const Q2: f64 = 1.587_301_587_254_814_601_65e-3;
const Q3: f64 = -7.936_507_578_674_879_424_73e-5;
const Q4: f64 = 4.008_217_827_329_362_395_52e-6;
const Q5: f64 = -2.010_992_181_836_243_713_26e-7;

/// `e^x - 1`, accurate near zero.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn expm1(x: f64) -> f64 {
    let bits = x.to_bits();
    let hx = ((bits >> 32) as u32) & 0x7fff_ffff;
    let negative = bits >> 63 != 0;
    if hx >= 0x4043_687a {
        // |x| >= 56 ln2
        if x.is_nan() {
            return x;
        }
        if negative {
            return -1.0;
        }
        if x > O_THRESHOLD {
            return x * f64::from_bits(0x7fe0_0000_0000_0000);
        }
    }
    let (k, x, c) = if hx > 0x3fd6_2e42 {
        // |x| > 0.5 ln2
        let (hi, lo, k) = if hx < 0x3ff0_a2b2 {
            // and |x| < 1.5 ln2
            if negative {
                (x + LN2_HI, -LN2_LO, -1)
            } else {
                (x - LN2_HI, LN2_LO, 1)
            }
        } else {
            let k = (INV_LN2 * x + if negative { -0.5 } else { 0.5 }) as i32;
            let t = f64::from(k);
            (x - t * LN2_HI, t * LN2_LO, k)
        };
        let xr = hi - lo;
        (k, xr, (hi - xr) - lo)
    } else if hx < 0x3c90_0000 {
        // |x| < 2^-54
        return x;
    } else {
        (0, x, 0.0)
    };
    let hfx = 0.5 * x;
    let hxs = x * hfx;
    let r1 = 1.0 + hxs * (Q1 + hxs * (Q2 + hxs * (Q3 + hxs * (Q4 + hxs * Q5))));
    let t = 3.0 - r1 * hfx;
    let mut e = hxs * ((r1 - t) / (6.0 - x * t));
    if k == 0 {
        return x - (x * e - hxs);
    }
    e = x * (e - c) - c;
    e -= hxs;
    if k == -1 {
        return 0.5 * (x - e) - 0.5;
    }
    if k == 1 {
        if x < -0.25 {
            return -2.0 * (e - (x + 0.5));
        }
        return 1.0 + 2.0 * (x - e);
    }
    let twopk = f64::from_bits(((0x3ff + k) as u64) << 52);
    if !(0..=56).contains(&k) {
        let y = x - e + 1.0;
        let y = if k == 1024 {
            y * 2.0 * f64::from_bits(0x7fe0_0000_0000_0000)
        } else {
            y * twopk
        };
        return y - 1.0;
    }
    let u = f64::from_bits(((0x3ff - k) as u64) << 52);
    if k < 20 {
        (x - e + (1.0 - u)) * twopk
    } else {
        (x - (e + u) + 1.0) * twopk
    }
}

const LG1: f64 = 6.666_666_666_666_735_130e-1;
const LG2: f64 = 3.999_999_999_940_941_908e-1;
const LG3: f64 = 2.857_142_874_366_239_149e-1;
const LG4: f64 = 2.222_219_843_214_978_396e-1;
const LG5: f64 = 1.818_357_216_161_805_012e-1;
const LG6: f64 = 1.531_383_769_920_937_332e-1;
const LG7: f64 = 1.479_819_860_511_658_591e-1;

/// `x` reduced into `[√2/2, √2)` as `1 + f`, and `k` with `x = 2^k (1 + f)`; `Err` with the
/// result for zero, negative, infinite, NaN and one.
#[allow(clippy::cast_possible_wrap)]
fn reduce(x: f64) -> Result<(i32, f64), f64> {
    let mut bits = x.to_bits();
    let mut hx = (bits >> 32) as u32;
    let mut k = 0;
    if hx < 0x0010_0000 || hx >> 31 != 0 {
        if bits << 1 == 0 {
            return Err(f64::NEG_INFINITY);
        }
        if hx >> 31 != 0 {
            return Err(f64::NAN);
        }
        // Subnormal: scale up.
        k -= 54;
        bits = (x * f64::from_bits(0x4350_0000_0000_0000)).to_bits();
        hx = (bits >> 32) as u32;
    } else if hx >= 0x7ff0_0000 {
        return Err(x);
    } else if hx == 0x3ff0_0000 && bits << 32 == 0 {
        return Err(0.0);
    }
    hx += 0x3ff0_0000 - 0x3fe6_a09e;
    k += (hx >> 20) as i32 - 0x3ff;
    hx = (hx & 0x000f_ffff) + 0x3fe6_a09e;
    let x = f64::from_bits((u64::from(hx) << 32) | (bits & 0xffff_ffff));
    Ok((k, x - 1.0))
}

/// The pieces of `log(1 + f)`: `(hfsq, s, R)` with `log(1 + f) = f - hfsq + s * (hfsq + R)`.
fn kernel(f: f64) -> (f64, f64, f64) {
    let hfsq = 0.5 * f * f;
    let s = f / (2.0 + f);
    let z = s * s;
    let w = z * z;
    let t1 = w * (LG2 + w * (LG4 + w * LG6));
    let t2 = z * (LG1 + w * (LG3 + w * (LG5 + w * LG7)));
    (hfsq, s, t2 + t1)
}

/// The natural logarithm.
#[must_use]
pub fn log(x: f64) -> f64 {
    let (k, f) = match reduce(x) {
        Ok(v) => v,
        Err(v) => return v,
    };
    let (hfsq, s, r) = kernel(f);
    let dk = f64::from(k);
    s * (hfsq + r) + dk * LN2_LO - hfsq + f + dk * LN2_HI
}

/// `log(1 + f)` as `hi + lo` with `hi` exact in its high 32 bits (for `log2` / `log10`).
fn split_log(f: f64) -> (f64, f64) {
    let (hfsq, s, r) = kernel(f);
    let hi = f - hfsq;
    let hi = f64::from_bits(hi.to_bits() & (u64::MAX << 32));
    let lo = f - hi - hfsq + s * (hfsq + r);
    (hi, lo)
}

const IVLN2_HI: f64 = 1.442_695_040_721_446_275_71;
const IVLN2_LO: f64 = 1.675_171_316_488_651_183_53e-10;

/// The base-2 logarithm.
#[must_use]
pub fn log2(x: f64) -> f64 {
    let (k, f) = match reduce(x) {
        Ok(v) => v,
        Err(v) => return v,
    };
    let (hi, lo) = split_log(f);
    let mut val_hi = hi * IVLN2_HI;
    let mut val_lo = (lo + hi) * IVLN2_LO + lo * IVLN2_HI;
    let y = f64::from(k);
    let w = y + val_hi;
    val_lo += (y - w) + val_hi;
    val_hi = w;
    val_lo + val_hi
}

const IVLN10_HI: f64 = 4.342_944_818_781_688_809_39e-1;
const IVLN10_LO: f64 = 2.508_294_671_164_527_522_98e-11;
const LOG10_2HI: f64 = 3.010_299_956_636_117_713_06e-1;
const LOG10_2LO: f64 = 3.694_239_077_158_930_786_16e-13;

/// The base-10 logarithm.
#[must_use]
pub fn log10(x: f64) -> f64 {
    let (k, f) = match reduce(x) {
        Ok(v) => v,
        Err(v) => return v,
    };
    let (hi, lo) = split_log(f);
    let mut val_hi = hi * IVLN10_HI;
    let dk = f64::from(k);
    let y = dk * LOG10_2HI;
    let mut val_lo = dk * LOG10_2LO + (lo + hi) * IVLN10_LO + lo * IVLN10_HI;
    let w = y + val_hi;
    val_lo += (y - w) + val_hi;
    val_hi = w;
    val_lo + val_hi
}

/// `log(1 + x)`, accurate near zero.
#[must_use]
#[allow(clippy::cast_possible_wrap)]
pub fn log1p(x: f64) -> f64 {
    let hx = high(x);
    let mut k = 1;
    let (mut c, mut f) = (0.0, 0.0);
    if hx < 0x3fda_827a || hx >> 31 != 0 {
        // 1 + x < √2
        if hx >= 0xbff0_0000 {
            // x <= -1
            if x == -1.0 {
                return f64::NEG_INFINITY;
            }
            return f64::NAN;
        }
        if hx << 1 < 0x3ca0_0000 << 1 {
            // |x| < 2^-53
            return x;
        }
        if hx <= 0xbfd2_bec4 {
            // √2/2 <= 1 + x < √2
            k = 0;
            c = 0.0;
            f = x;
        }
    } else if hx >= 0x7ff0_0000 {
        return x;
    }
    if k != 0 {
        let u = 1.0 + x;
        let mut hu = high(u);
        hu += 0x3ff0_0000 - 0x3fe6_a09e;
        k = (hu >> 20) as i32 - 0x3ff;
        // Correction term ~ log(1 + x) - log(u), avoiding underflow in c / u.
        if k < 54 {
            c = if k >= 2 { 1.0 - (u - x) } else { x - (u - 1.0) };
            c /= u;
        } else {
            c = 0.0;
        }
        hu = (hu & 0x000f_ffff) + 0x3fe6_a09e;
        let u = f64::from_bits((u64::from(hu) << 32) | (u.to_bits() & 0xffff_ffff));
        f = u - 1.0;
    }
    let (hfsq, s, r) = kernel(f);
    let dk = f64::from(k);
    s * (hfsq + r) + (dk * LN2_LO + c) - hfsq + f + dk * LN2_HI
}

/// `exp(x - k ln2) * 2^(k-1)` for large `x` (`sign * e^x / 2` without overflowing early).
pub(super) fn expo2(x: f64, sign: f64) -> f64 {
    const KLN2: f64 = f64::from_bits(0x4096_2066_151a_dd8b);
    let scale = f64::from_bits(u64::from((0x3ff + 2043 / 2) as u32) << 52);
    exp(x - KLN2) * (sign * scale) * scale
}
