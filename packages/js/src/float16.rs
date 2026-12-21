//! IEEE 754 binary16 conversions (`Float16Array`, `DataView` float16 access,
//! `Math.f16round`), rounding directly from binary64 so no double rounding occurs.

/// 2^-14, the smallest normal binary16 value.
const MIN_NORMAL: f64 = 6.103_515_625e-5;
/// 2^-24, the binary16 subnormal unit.
const SUBNORMAL_UNIT: f64 = 5.960_464_477_539_063e-8;

/// Rounds a double to the nearest binary16 value (ties to even) and returns its bits.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Values are range-checked.
pub fn f64_to_f16_bits(x: f64) -> u16 {
    let sign: u16 = if x.is_sign_negative() { 0x8000 } else { 0 };
    if x.is_nan() {
        return 0x7e00;
    }
    let a = x.abs();
    // Halfway between the largest finite value (65504) and 65536 rounds to infinity.
    if a >= 65520.0 {
        return sign | 0x7c00;
    }
    if a < MIN_NORMAL {
        // Subnormal (or zero): units of 2^-24, exact to scale.
        let m = (a * 16_777_216.0).round_ties_even() as u16;
        return sign | m;
    }
    let bits = a.to_bits();
    let e = ((bits >> 52) & 0x7ff) as i32 - 1023;
    // The 52-bit fraction keeps its top 10 bits; the rest rounds half to even.
    let frac = bits & ((1u64 << 52) - 1);
    let mut m = (frac >> 42) as u32;
    let rest = frac & ((1u64 << 42) - 1);
    let half = 1u64 << 41;
    if rest > half || (rest == half && m & 1 == 1) {
        m += 1;
    }
    let mut e = e + 15;
    if m == 1024 {
        m = 0;
        e += 1;
    }
    if e >= 31 {
        return sign | 0x7c00;
    }
    sign | ((e as u16) << 10) | m as u16
}

/// The double value of binary16 bits.
#[must_use]
pub fn f16_bits_to_f64(h: u16) -> f64 {
    let sign = if h & 0x8000 == 0 { 1.0 } else { -1.0 };
    let e = u64::from((h >> 10) & 0x1f);
    let m = h & 0x3ff;
    let v = match e {
        0 => f64::from(m) * SUBNORMAL_UNIT,
        31 if m == 0 => f64::INFINITY,
        31 => return f64::NAN,
        _ => f64::from_bits(((e + 1008) << 52) | (u64::from(m) << 42)),
    };
    sign * v
}

/// `Math.f16round`.
#[must_use]
pub fn f16_round(x: f64) -> f64 {
    f16_bits_to_f64(f64_to_f16_bits(x))
}

#[cfg(test)]
mod tests {
    use super::{f16_bits_to_f64, f16_round, f64_to_f16_bits};

    #[test]
    fn round_trips_every_value() {
        for h in 0..=u16::MAX {
            let v = f16_bits_to_f64(h);
            if v.is_nan() {
                continue;
            }
            assert_eq!(f64_to_f16_bits(v), h, "{h:#x}");
        }
    }

    #[test]
    fn rounds_ties_to_even_without_double_rounding() {
        assert_eq!(f16_round(65504.0), 65504.0);
        assert_eq!(f16_round(65519.99), 65504.0);
        assert_eq!(f16_round(65520.0), f64::INFINITY);
        assert_eq!(f16_round(1.0 + 2f64.powi(-11)), 1.0);
        assert_eq!(f16_round(1.001_464_843_75), 1.001_953_125);
        // Just above the halfway point: a float32 intermediate would round to the tie first.
        assert_eq!(
            f16_round(1.0 + 2f64.powi(-11) + 2f64.powi(-40)),
            1.0 + 2f64.powi(-10)
        );
        assert_eq!(f16_round(2f64.powi(-25)), 0.0);
        assert_eq!(f16_round(2f64.powi(-25) * 1.5), 2f64.powi(-24));
        assert!(f16_round(-0.0).is_sign_negative());
        assert!(f16_round(f64::NAN).is_nan());
    }
}
