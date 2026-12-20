//! Deterministic elementary functions.
//!
//! The platform math library's transcendental functions may differ in their last bits between
//! systems, so style results (colour conversion, `calc()` trigonometry) would not be
//! reproducible. These implementations use only IEEE-754 basic operations and `sqrt`, which
//! are correctly rounded everywhere.

use std::f64::consts::{FRAC_PI_2, FRAC_PI_4, LN_2, PI};

/// `e^x`.
#[must_use]
pub fn exp(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x > 709.782_712_893_384 {
        return f64::INFINITY;
    }
    if x < -745.133_219_101_941_1 {
        return 0.0;
    }
    // x = k ln2 + r with |r| <= ln2 / 2.
    let k = (x / LN_2).round();
    // Cody-Waite split of ln 2 keeps r accurate for large k.
    let r = k.mul_add(-6.931_471_803_691_238e-1, x);
    let r = k.mul_add(-1.908_214_929_270_587_7e-10, r);
    let mut term = 1.0;
    let mut sum = 1.0;
    for n in 1..=24 {
        term *= r / f64::from(n);
        sum += term;
        if term.abs() < 1e-18 * sum.abs() {
            break;
        }
    }
    scale_by_power_of_two(sum, k)
}

#[allow(clippy::cast_possible_truncation)]
// `k` is bounded by the range checks in `exp` (|k| < 1100).
fn scale_by_power_of_two(value: f64, k: f64) -> f64 {
    let mut k = k as i32;
    let mut result = value;
    while k > 1000 {
        result *= f64::from_bits(((1023 + 1000) as u64) << 52);
        k -= 1000;
    }
    while k < -1000 {
        result *= f64::from_bits(((1023 - 1000) as u64) << 52);
        k += 1000;
    }
    #[allow(clippy::cast_sign_loss)]
    // 1023 + k is within 23..=2023 here.
    let factor = f64::from_bits(((1023 + k) as u64) << 52);
    result * factor
}

/// The natural logarithm.
#[must_use]
pub fn ln(x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return f64::NEG_INFINITY;
    }
    if x.is_infinite() {
        return x;
    }
    // x = m * 2^e with m in [sqrt(1/2), sqrt(2)).
    let mut value = x;
    let mut exponent = 0i32;
    // Normalise subnormals first.
    if value < f64::MIN_POSITIVE {
        value *= 2f64.powi(64);
        exponent -= 64;
    }
    let bits = value.to_bits();
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    // The biased exponent has 11 bits.
    let biased = ((bits >> 52) & 0x7ff) as i32;
    exponent += biased - 1023;
    let mut mantissa = f64::from_bits((bits & !(0x7ff << 52)) | (1023 << 52));
    if mantissa > std::f64::consts::SQRT_2 {
        mantissa /= 2.0;
        exponent += 1;
    }
    let s = (mantissa - 1.0) / (mantissa + 1.0);
    let s2 = s * s;
    let mut term = s;
    let mut sum = 0.0;
    for k in 0..40_u32 {
        let add = term / f64::from(2 * k + 1);
        sum += add;
        if add.abs() < 1e-19 {
            break;
        }
        term *= s2;
    }
    2.0f64.mul_add(sum, f64::from(exponent) * LN_2)
}

/// `x^y`, following IEEE-754 `pow` special cases.
#[must_use]
pub fn pow(x: f64, y: f64) -> f64 {
    if y == 0.0 {
        return 1.0;
    }
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    if x.to_bits() == 1.0_f64.to_bits() {
        return 1.0;
    }
    let y_is_integer = y.fract() == 0.0 && y.abs() < 9.0e15;
    if y_is_integer && y.abs() <= 64.0 {
        #[allow(clippy::cast_possible_truncation)]
        // |y| <= 64.
        return x.powi(y as i32);
    }
    if x < 0.0 {
        if !y_is_integer {
            return f64::NAN;
        }
        let magnitude = pow(-x, y);
        #[allow(clippy::cast_possible_truncation)]
        // |y| < 9e15 fits in i64.
        let odd = (y as i64) % 2 != 0;
        return if odd { -magnitude } else { magnitude };
    }
    if x == 0.0 {
        return if y > 0.0 { 0.0 } else { f64::INFINITY };
    }
    if x.is_infinite() {
        return if y > 0.0 { f64::INFINITY } else { 0.0 };
    }
    exp(y * ln(x))
}

/// The real cube root.
#[must_use]
pub fn cbrt(x: f64) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return x;
    }
    let magnitude = x.abs();
    let mut guess = exp(ln(magnitude) / 3.0);
    // Two Newton steps polish the last bits.
    for _ in 0..2 {
        guess -= (guess * guess).mul_add(guess, -magnitude) / (3.0 * guess * guess);
    }
    guess.copysign(x)
}

/// Reduces `x` to `r` in [-pi/4, pi/4] and the quadrant `x = r + q * pi/2`.
#[allow(clippy::cast_possible_truncation)]
// The quadrant is taken modulo 4.
fn reduce(x: f64) -> (f64, i64) {
    let q = (x / FRAC_PI_2).round();
    // pi/2 split into three parts (Cody-Waite).
    let r = q.mul_add(-1.570_796_326_734_125_6, x);
    let r = q.mul_add(-6.077_100_506_303_966e-11, r);
    let r = q.mul_add(-2.022_266_248_795_950_6e-21, r);
    (r, (q as i64).rem_euclid(4))
}

fn sin_kernel(r: f64) -> f64 {
    let r2 = r * r;
    let mut term = r;
    let mut sum = r;
    let mut n = 1.0;
    loop {
        term *= -r2 / ((n + 1.0) * (n + 2.0));
        n += 2.0;
        sum += term;
        if term.abs() < 1e-20 || n > 40.0 {
            break;
        }
    }
    sum
}

fn cos_kernel(r: f64) -> f64 {
    let r2 = r * r;
    let mut term = 1.0;
    let mut sum = 1.0;
    let mut n = 0.0;
    loop {
        term *= -r2 / ((n + 1.0) * (n + 2.0));
        n += 2.0;
        sum += term;
        if term.abs() < 1e-20 || n > 40.0 {
            break;
        }
    }
    sum
}

/// The sine of `x` radians.
#[must_use]
pub fn sin(x: f64) -> f64 {
    if !x.is_finite() {
        return f64::NAN;
    }
    let (r, q) = reduce(x);
    match q {
        0 => sin_kernel(r),
        1 => cos_kernel(r),
        2 => -sin_kernel(r),
        _ => -cos_kernel(r),
    }
}

/// The cosine of `x` radians.
#[must_use]
pub fn cos(x: f64) -> f64 {
    if !x.is_finite() {
        return f64::NAN;
    }
    let (r, q) = reduce(x);
    match q {
        0 => cos_kernel(r),
        1 => -sin_kernel(r),
        2 => -cos_kernel(r),
        _ => sin_kernel(r),
    }
}

/// The tangent of `x` radians.
#[must_use]
pub fn tan(x: f64) -> f64 {
    sin(x) / cos(x)
}

/// The arc tangent in radians.
#[must_use]
pub fn atan(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x.is_infinite() {
        return FRAC_PI_2.copysign(x);
    }
    let negative = x < 0.0;
    let (mut value, offset) = if x.abs() > 1.0 {
        (1.0 / x.abs(), FRAC_PI_2)
    } else {
        (x.abs(), 0.0)
    };
    // Two argument halvings: atan(v) = 2 atan(v / (1 + sqrt(1 + v^2))).
    let mut doublings = 1.0;
    for _ in 0..2 {
        value /= 1.0 + value.mul_add(value, 1.0).sqrt();
        doublings *= 2.0;
    }
    let v2 = value * value;
    let mut term = value;
    let mut sum = 0.0;
    let mut n = 1.0;
    loop {
        let add = term / n;
        sum += add;
        if add.abs() < 1e-20 || n > 80.0 {
            break;
        }
        term *= -v2;
        n += 2.0;
    }
    let mut result = sum * doublings;
    if offset != 0.0 {
        result = offset - result;
    }
    if negative { -result } else { result }
}

/// The four-quadrant arc tangent of `y / x` in radians.
#[must_use]
pub fn atan2(y: f64, x: f64) -> f64 {
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    if x == 0.0 {
        if y == 0.0 {
            return if x.is_sign_negative() {
                PI.copysign(y)
            } else {
                0.0f64.copysign(y)
            };
        }
        return FRAC_PI_2.copysign(y);
    }
    if x.is_infinite() {
        if y.is_infinite() {
            return if x > 0.0 { FRAC_PI_4 } else { 3.0 * FRAC_PI_4 }.copysign(y);
        }
        return if x > 0.0 {
            0.0f64.copysign(y)
        } else {
            PI.copysign(y)
        };
    }
    let base = atan(y / x);
    if x > 0.0 {
        base
    } else if y >= 0.0 && !y.is_sign_negative() {
        base + PI
    } else {
        base - PI
    }
}

/// The arc sine in radians.
#[must_use]
pub fn asin(x: f64) -> f64 {
    if !(-1.0..=1.0).contains(&x) {
        return f64::NAN;
    }
    atan2(x, x.mul_add(-x, 1.0).sqrt())
}

/// The arc cosine in radians.
#[must_use]
pub fn acos(x: f64) -> f64 {
    if !(-1.0..=1.0).contains(&x) {
        return f64::NAN;
    }
    atan2(x.mul_add(-x, 1.0).sqrt(), x)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-12 * b.abs().max(1.0)
    }

    #[test]
    fn exp_and_ln() {
        assert!(close(exp(1.0), std::f64::consts::E));
        assert!(close(exp(-3.5), 0.030_197_383_422_318_5));
        assert!(close(ln(10.0), std::f64::consts::LN_10));
        assert!(close(ln(0.001), -6.907_755_278_982_137));
        assert!(close(exp(ln(123.456)), 123.456));
    }

    #[test]
    fn powers_and_roots() {
        assert!(close(pow(2.0, 0.5), std::f64::consts::SQRT_2));
        assert!(close(pow(0.5, 2.4), 0.189_464_570_813_799_78));
        assert!(close(cbrt(27.0), 3.0));
        assert!(close(cbrt(-8.0), -2.0));
        assert!(pow(-8.0, 1.0 / 3.0).is_nan());
        assert!(close(pow(-2.0, 3.0), -8.0));
    }

    #[test]
    fn trigonometry() {
        assert!(close(sin(PI / 6.0), 0.5));
        assert!(close(cos(PI / 3.0), 0.5));
        assert!(close(tan(PI / 4.0), 1.0));
        assert!(close(sin(100.0), -0.506_365_641_109_758_8));
        assert!(close(atan(1.0), FRAC_PI_4));
        assert!(close(atan2(-1.0, -1.0), -3.0 * FRAC_PI_4));
        assert!(close(asin(0.5), PI / 6.0));
        assert!(close(acos(0.5), PI / 3.0));
    }
}
