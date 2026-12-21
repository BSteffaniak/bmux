//! Floating-point math used by `Math` and `**`: an owned port of fdlibm.
//!
//! fdlibm is Sun Microsystems' freely distributable math library; this follows it by way of
//! FreeBSD's msun and musl, whose simplifications some functions take, so every platform
//! computes bit-identical results. Only IEEE 754 basic operations are used (`sqrt`, `floor` and
//! the arithmetic operators are exactly rounded everywhere), and Rust never contracts
//! `a * b + c` into a fused multiply-add.
//!
//! The fdlibm sources carry this notice, kept here as they ask:
//!
//! > Copyright (C) 1993 by Sun Microsystems, Inc. All rights reserved.
//! >
//! > Developed at SunPro, a Sun Microsystems, Inc. business. Permission to use, copy, modify,
//! > and distribute this software is freely granted, provided that this notice is preserved.

mod explog;
mod hyperbolic;
mod inverse;
mod pow;
mod roots;
// Generated data, kept as the generator writes it.
#[allow(clippy::unreadable_literal)]
#[rustfmt::skip]
mod tables;
mod trig;

pub use explog::{exp, expm1 as exp_m1, log as ln, log1p as ln_1p, log2, log10};
pub use hyperbolic::{acosh, asinh, atanh, cosh, sinh, tanh};
pub use inverse::{acos, asin, atan, atan2};
pub use roots::{cbrt, hypot};
pub use trig::{cos, sin, tan};

/// `x ** y` with ECMAScript special cases handled by the caller.
#[must_use]
pub fn pow(x: f64, y: f64) -> f64 {
    pow::pow(x, y)
}

/// `Math.sqrt`: IEEE 754's correctly rounded square root.
#[must_use]
pub fn sqrt(x: f64) -> f64 {
    x.sqrt()
}

/// The high 32 bits of `x`.
#[allow(clippy::cast_possible_truncation)]
const fn high(x: f64) -> u32 {
    (x.to_bits() >> 32) as u32
}

/// The low 32 bits of `x`.
#[allow(clippy::cast_possible_truncation)]
const fn low(x: f64) -> u32 {
    x.to_bits() as u32
}

/// `x` with its low 32 bits replaced.
const fn with_low(x: f64, low: u32) -> f64 {
    f64::from_bits((x.to_bits() & 0xffff_ffff_0000_0000) | low as u64)
}

/// `x` with its high 32 bits replaced.
const fn with_high(x: f64, high: u32) -> f64 {
    f64::from_bits((x.to_bits() & 0xffff_ffff) | ((high as u64) << 32))
}

/// `floor(x)` (exact).
const fn floor(x: f64) -> f64 {
    x.floor()
}

/// `x * 2^n`, rounding once.
#[allow(clippy::cast_sign_loss)]
fn scalbn(x: f64, n: i32) -> f64 {
    let mut y = x;
    let mut n = n;
    if n > 1023 {
        y *= f64::from_bits(0x7fe0_0000_0000_0000);
        n -= 1023;
        if n > 1023 {
            y *= f64::from_bits(0x7fe0_0000_0000_0000);
            n -= 1023;
            n = n.min(1023);
        }
    } else if n < -1022 {
        // Keep the final scale below -53 so the subnormal result rounds only once.
        let down = f64::from_bits(0x0010_0000_0000_0000) * f64::from_bits(0x4340_0000_0000_0000);
        y *= down;
        n += 1022 - 53;
        if n < -1022 {
            y *= down;
            n += 1022 - 53;
            n = n.max(-1022);
        }
    }
    y * f64::from_bits(((0x3ff + n) as u64) << 52)
}

#[cfg(test)]
mod tests;
