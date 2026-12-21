//! Shortest round-trip decimal digits of a double: Ryū (Ulf Adams, "Ryū: fast float-to-string
//! conversion", PLDI 2018), written from the paper.
//!
//! [`shortest`] gives the fewest decimal digits that read back as the same double, and of those
//! the ones closest to it (ties to even), which is what `Number::toString` asks for.

use super::tables::{DOUBLE_POW5_INV_SPLIT, DOUBLE_POW5_SPLIT};

const MANTISSA_BITS: u32 = 52;
const EXPONENT_BIAS: i32 = 1023;
const POW5_INV_BITCOUNT: i32 = 125;
const POW5_BITCOUNT: i32 = 125;

/// `ceil(log2(5^e))` for `0 <= e <= 3528` (1 for `e == 0`).
#[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
const fn pow5bits(e: i32) -> i32 {
    (((e as u32) * 1_217_359) >> 19) as i32 + 1
}

/// `floor(log10(2^e))` for `0 <= e <= 1650`.
#[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
const fn log10_pow2(e: i32) -> i32 {
    (((e as u32) * 78_913) >> 18) as i32
}

/// `floor(log10(5^e))` for `0 <= e <= 2620`.
#[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
const fn log10_pow5(e: i32) -> i32 {
    (((e as u32) * 732_923) >> 20) as i32
}

const fn pow5_factor(mut value: u64) -> u32 {
    let mut count = 0;
    while value.is_multiple_of(5) {
        value /= 5;
        count += 1;
    }
    count
}

const fn multiple_of_power_of_5(value: u64, p: u32) -> bool {
    pow5_factor(value) >= p
}

const fn multiple_of_power_of_2(value: u64, p: u32) -> bool {
    value & ((1 << p) - 1) == 0
}

/// `(m * mul) >> j` for a 128-bit `mul` (`[low, high]`) and `j >= 64`.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn mul_shift(m: u64, mul: &[u64; 2], j: i32) -> u64 {
    let low = u128::from(m) * u128::from(mul[0]);
    let high = u128::from(m) * u128::from(mul[1]);
    (((low >> 64) + high) >> (j - 64)) as u64
}

/// A finite positive double as `digits * 10^exponent` with the fewest digits.
pub struct Decimal {
    pub digits: u64,
    pub exponent: i32,
}

/// The shortest decimal that rounds to `x` (finite and positive).
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::too_many_lines,
    clippy::many_single_char_names, // Names follow the paper.
    clippy::similar_names
)]
pub fn shortest(x: f64) -> Decimal {
    let bits = x.to_bits();
    let ieee_mantissa = bits & ((1 << MANTISSA_BITS) - 1);
    let ieee_exponent = ((bits >> MANTISSA_BITS) & 0x7FF) as u32;
    let (e2, m2) = if ieee_exponent == 0 {
        (1 - EXPONENT_BIAS - MANTISSA_BITS as i32 - 2, ieee_mantissa)
    } else {
        (
            ieee_exponent as i32 - EXPONENT_BIAS - MANTISSA_BITS as i32 - 2,
            (1 << MANTISSA_BITS) | ieee_mantissa,
        )
    };
    let accept_bounds = m2 & 1 == 0;
    // The interval of decimals that read back as `x`: [mm, mp] around mv = 4 * m2.
    let mv = 4 * m2;
    let mm_shift = u64::from(ieee_mantissa != 0 || ieee_exponent <= 1);

    let (mut vr, mut vp, mut vm, e10);
    let mut vm_trailing_zeros = false;
    let mut vr_trailing_zeros = false;
    if e2 >= 0 {
        let q = log10_pow2(e2) - i32::from(e2 > 3);
        e10 = q;
        let k = POW5_INV_BITCOUNT + pow5bits(q) - 1;
        let i = -e2 + q + k;
        let mul = &DOUBLE_POW5_INV_SPLIT[q as usize];
        vr = mul_shift(4 * m2, mul, i);
        vp = mul_shift(4 * m2 + 2, mul, i);
        vm = mul_shift(4 * m2 - 1 - mm_shift, mul, i);
        if q <= 21 {
            // Only one of mp, mv and mm can be a multiple of 5, if any.
            if mv % 5 == 0 {
                vr_trailing_zeros = multiple_of_power_of_5(mv, q as u32);
            } else if accept_bounds {
                vm_trailing_zeros = multiple_of_power_of_5(mv - 1 - mm_shift, q as u32);
            } else {
                vp -= u64::from(multiple_of_power_of_5(mv + 2, q as u32));
            }
        }
    } else {
        let q = log10_pow5(-e2) - i32::from(-e2 > 1);
        e10 = q + e2;
        let i = -e2 - q;
        let k = pow5bits(i) - POW5_BITCOUNT;
        let j = q - k;
        let mul = &DOUBLE_POW5_SPLIT[i as usize];
        vr = mul_shift(4 * m2, mul, j);
        vp = mul_shift(4 * m2 + 2, mul, j);
        vm = mul_shift(4 * m2 - 1 - mm_shift, mul, j);
        if q <= 1 {
            // mv = 4 * m2 always has at least two trailing zero bits.
            vr_trailing_zeros = true;
            if accept_bounds {
                vm_trailing_zeros = mm_shift == 1;
            } else {
                vp -= 1;
            }
        } else if q < 63 {
            vr_trailing_zeros = multiple_of_power_of_2(mv, q as u32);
        }
    }

    // Remove digits while the interval still holds a shorter decimal.
    let mut removed = 0;
    let output = if vm_trailing_zeros || vr_trailing_zeros {
        let mut last_removed = 0;
        while vp / 10 > vm / 10 {
            vm_trailing_zeros &= vm % 10 == 0;
            vr_trailing_zeros &= last_removed == 0;
            last_removed = vr % 10;
            vr /= 10;
            vp /= 10;
            vm /= 10;
            removed += 1;
        }
        if vm_trailing_zeros {
            while vm % 10 == 0 {
                vr_trailing_zeros &= last_removed == 0;
                last_removed = vr % 10;
                vr /= 10;
                vm /= 10;
                removed += 1;
            }
        }
        if vr_trailing_zeros && last_removed == 5 && vr % 2 == 0 {
            // Exactly halfway: round to even.
            last_removed = 4;
        }
        vr + u64::from((vr == vm && (!accept_bounds || !vm_trailing_zeros)) || last_removed >= 5)
    } else {
        // The common case: no trailing zeros to track.
        let mut round_up = false;
        if vp / 100 > vm / 100 {
            round_up = vr % 100 >= 50;
            vr /= 100;
            vp /= 100;
            vm /= 100;
            removed += 2;
        }
        while vp / 10 > vm / 10 {
            round_up = vr % 10 >= 5;
            vr /= 10;
            vp /= 10;
            vm /= 10;
            removed += 1;
        }
        vr + u64::from(vr == vm || round_up)
    };
    Decimal {
        digits: output,
        exponent: e10 + removed,
    }
}

#[cfg(test)]
mod tests {
    use super::shortest;

    /// The standard library's shortest round-trip digits and exponent (`d.ddde±x`).
    fn reference(x: f64) -> (u64, i32) {
        let s = format!("{x:e}");
        let (mantissa, exp) = s.split_once('e').unwrap();
        let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
        let frac = i32::try_from(digits.len()).unwrap() - 1;
        (digits.parse().unwrap(), exp.parse::<i32>().unwrap() - frac)
    }

    #[track_caller]
    fn check(x: f64) {
        let d = shortest(x);
        let (mut digits, mut exponent) = (d.digits, d.exponent);
        while digits % 10 == 0 {
            digits /= 10;
            exponent += 1;
        }
        let (want, want_exp) = reference(x);
        if (digits, exponent) == (want, want_exp) {
            return;
        }
        // Two shortest candidates equally close to `x`: ECMAScript takes the even one, while
        // the standard library rounds the tie up.
        let back: f64 = format!("{digits}e{exponent}").parse().unwrap();
        assert!(
            exponent == want_exp
                && digits + 1 == want
                && digits.is_multiple_of(2)
                && back.to_bits() == x.to_bits(),
            "{x:e} ({:#x}): ours {digits}e{exponent}, std {want}e{want_exp}",
            x.to_bits()
        );
    }

    #[test]
    fn matches_the_standard_library() {
        for x in [
            f64::MIN_POSITIVE,
            f64::MAX,
            f64::EPSILON,
            f64::from_bits(1),
            f64::from_bits(0x000F_FFFF_FFFF_FFFF),
            0.1,
            0.3,
            1.0 / 3.0,
            123.456,
            1e21,
            1e22,
            1e23,
            5e-324,
            9_007_199_254_740_993.0,
            2.0_f64.powi(60),
            299_792_458.0,
        ] {
            check(x);
        }
        let mut s: u64 = 0x2545_F491_4F6C_DD1D;
        for _ in 0..1_000_000 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            let x = f64::from_bits(s & 0x7FFF_FFFF_FFFF_FFFF);
            if x.is_finite() && x > 0.0 {
                check(x);
            }
        }
        // Every power of two and small integers times powers of ten.
        for e in -1074_i32..1024 {
            let x = if e < -1022 {
                f64::from_bits(1 << (e + 1074))
            } else {
                f64::from_bits(u64::try_from(e + 1023).unwrap() << 52)
            };
            check(x);
        }
        for m in 1..2000_u32 {
            for e in [-300, -20, -5, 0, 5, 20, 300] {
                let x: f64 = format!("{m}e{e}").parse().unwrap();
                check(x);
            }
        }
    }
}
