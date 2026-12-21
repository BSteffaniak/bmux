//! `sinh`, `cosh`, `tanh`, `asinh`, `acosh`, `atanh` (fdlibm's `e_sinh.c`, `e_cosh.c`,
//! `s_tanh.c`, `s_asinh.c`, `e_acosh.c`, `e_atanh.c`, in the forms musl simplified them to).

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

use super::explog::{exp, expm1, expo2, log, log1p};

const LN2: f64 = 0.693_147_180_559_945_309_417_232_121_458_176_568;

/// The high word of `|x|` and `|x|`.
#[allow(clippy::cast_possible_truncation)]
const fn abs_parts(x: f64) -> (u32, f64) {
    let bits = x.to_bits() & (u64::MAX >> 1);
    ((bits >> 32) as u32, f64::from_bits(bits))
}

/// `sinh(x)`.
#[must_use]
pub fn sinh(x: f64) -> f64 {
    let h = if x.is_sign_negative() { -0.5 } else { 0.5 };
    let (w, absx) = abs_parts(x);
    if w < 0x4086_2e42 {
        // |x| < log(DBL_MAX)
        let t = expm1(absx);
        if w < 0x3ff0_0000 {
            if w < 0x3ff0_0000 - (26 << 20) {
                return x;
            }
            return h * (2.0 * t - t * t / (t + 1.0));
        }
        return h * (t + t / (t + 1.0));
    }
    expo2(absx, 2.0 * h)
}

/// `cosh(x)`.
#[must_use]
pub fn cosh(x: f64) -> f64 {
    let (w, x) = abs_parts(x);
    if w < 0x3fe6_2e42 {
        // |x| < log(2)
        if w < 0x3ff0_0000 - (26 << 20) {
            return 1.0;
        }
        let t = expm1(x);
        return 1.0 + t * t / (2.0 * (1.0 + t));
    }
    if w < 0x4086_2e42 {
        let t = exp(x);
        return 0.5 * (t + 1.0 / t);
    }
    expo2(x, 1.0)
}

/// `tanh(x)`.
#[must_use]
pub fn tanh(x: f64) -> f64 {
    let negative = x.is_sign_negative();
    let (w, x) = abs_parts(x);
    let t = if w > 0x3fe1_93ea {
        // |x| > log(3)/2 or NaN
        if w > 0x4034_0000 {
            // |x| > 20 or NaN
            1.0 - 0.0 / x
        } else {
            let t = expm1(2.0 * x);
            1.0 - 2.0 / (t + 2.0)
        }
    } else if w > 0x3fd0_58ae {
        // |x| > log(5/3)/2
        let t = expm1(2.0 * x);
        t / (t + 2.0)
    } else if w >= 0x0010_0000 {
        let t = expm1(-2.0 * x);
        -t / (t + 2.0)
    } else {
        x
    };
    if negative { -t } else { t }
}

/// The biased exponent of `x`.
#[allow(clippy::cast_possible_truncation)]
const fn exponent(x: f64) -> u32 {
    ((x.to_bits() >> 52) & 0x7ff) as u32
}

/// `asinh(x)`.
#[must_use]
pub fn asinh(x: f64) -> f64 {
    let e = exponent(x);
    let negative = x.is_sign_negative();
    let (_, x) = abs_parts(x);
    let y = if e >= 0x3ff + 26 {
        log(x) + LN2
    } else if e > 0x3ff {
        log(2.0 * x + 1.0 / ((x * x + 1.0).sqrt() + x))
    } else if e >= 0x3ff - 26 {
        log1p(x + x * x / ((x * x + 1.0).sqrt() + 1.0))
    } else {
        x
    };
    if negative { -y } else { y }
}

/// `acosh(x)`.
#[must_use]
pub fn acosh(x: f64) -> f64 {
    let e = exponent(x);
    if e <= 0x3ff {
        return log1p(x - 1.0 + ((x - 1.0) * (x - 1.0) + 2.0 * (x - 1.0)).sqrt());
    }
    if e < 0x3ff + 26 {
        return log(2.0 * x - 1.0 / (x + (x * x - 1.0).sqrt()));
    }
    log(x) + LN2
}

/// `atanh(x)`.
#[must_use]
pub fn atanh(x: f64) -> f64 {
    let e = exponent(x);
    let negative = x.is_sign_negative();
    let (_, y) = abs_parts(x);
    let y = if e < 0x3ff - 1 {
        if e < 0x3ff - 32 {
            y
        } else {
            0.5 * log1p(2.0 * y + 2.0 * y * y / (1.0 - y))
        }
    } else {
        0.5 * log1p(2.0 * (y / (1.0 - y)))
    };
    if negative { -y } else { y }
}
