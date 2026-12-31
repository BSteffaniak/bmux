// Exact comparisons are the point; the input spread needs no fused multiply-add.
#![allow(clippy::float_cmp, clippy::suboptimal_flops)]

mod exact;

use exact::Exact;

use super::*;
use crate::bigint::BigInt;

/// Distance in units in the last place (0 for equal values, both NaN, or equal zeros).
fn ulps(a: f64, b: f64) -> u64 {
    if a.is_nan() && b.is_nan() || a == b {
        return 0;
    }
    if a.is_nan() || b.is_nan() || a.is_sign_negative() != b.is_sign_negative() {
        return u64::MAX;
    }
    a.to_bits().abs_diff(b.to_bits())
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A value spread evenly over the magnitudes in `[lo, hi]` (logarithmically), random sign
    /// when `signed`.
    #[allow(clippy::cast_precision_loss)]
    fn log_uniform(&mut self, lo: f64, hi: f64, signed: bool) -> f64 {
        let t = (self.next() >> 11) as f64 / (1_u64 << 53) as f64;
        // (With the platform's functions, the inputs would be others on each system.)
        let v = exp(ln(lo) + t * (ln(hi) - ln(lo)));
        if signed && self.next() & 1 == 1 {
            -v
        } else {
            v
        }
    }
}

/// Bits for ordinary numbers, and for the smallest ones, too.
const FEW: usize = 320;
const MANY: usize = 1200;
/// Inputs whose results are judged on every system.
const ALWAYS: usize = 100;

/// A function by three hands: ours, the platform's and by its definition.
struct Case {
    name: &'static str,
    ours: fn(f64) -> f64,
    platform: fn(f64) -> f64,
    exact: fn(&Exact, &BigInt) -> BigInt,
    /// How many units in the last place ours is off at most.
    bound: f64,
}

impl Case {
    const fn new(
        name: &'static str,
        ours: fn(f64) -> f64,
        platform: fn(f64) -> f64,
        exact: fn(&Exact, &BigInt) -> BigInt,
    ) -> Self {
        Self {
            name,
            ours,
            platform,
            exact,
            // What fdlibm promises.
            bound: 1.0,
        }
    }

    const fn within(self, bound: f64) -> Self {
        Self { bound, ..self }
    }

    /// Ours is as close to the true value as it promises, over random inputs.
    ///
    /// The platform's library only tells where to look: it is fast, but promises nothing, and is
    /// further off than ours for some inputs on some systems. Where both agree but for one unit,
    /// ours is taken to be right; else its distance from the true value decides.
    fn check(&self, judge: &Exact, lo: f64, hi: f64, signed: bool) {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ self.name.len() as u64);
        for count in 0..200_000 {
            let x = rng.log_uniform(lo, hi, signed);
            let (ours, platform) = ((self.ours)(x), (self.platform)(x));
            if count >= ALWAYS && ulps(ours, platform) <= 1 {
                continue;
            }
            let off = judge.ulps_off(ours, &(self.exact)(judge, &judge.exactly(x)));
            assert!(
                off <= self.bound,
                "{}({x:e}): {ours:e} is {off} ulps off (the platform has {platform:e})",
                self.name
            );
        }
    }
}

#[test]
fn trigonometry_is_as_exact_as_promised() {
    let judge = Exact::new(FEW);
    let sine = Case::new("sin", sin, f64::sin, Exact::sin);
    sine.check(&judge, 1e-10, 1e6, true);
    sine.check(&judge, 1e6, 1e300, true);
    let cosine = Case::new("cos", cos, f64::cos, Exact::cos);
    cosine.check(&judge, 1e-10, 1e6, true);
    cosine.check(&judge, 1e6, 1e300, true);
    let tangent = Case::new("tan", tan, f64::tan, Exact::tan);
    tangent.check(&judge, 1e-10, 1e6, true);
    tangent.check(&judge, 1e6, 1e300, true);
    Case::new("asin", asin, f64::asin, Exact::asin).check(&judge, 1e-12, 1.0, true);
    Case::new("acos", acos, f64::acos, Exact::acos).check(&judge, 1e-12, 1.0, true);
    Case::new("atan", atan, f64::atan, Exact::atan).check(&judge, 1e-12, 1e30, true);
}

#[test]
fn powers_and_logarithms_are_as_exact_as_promised() {
    let (judge, wide) = (Exact::new(FEW), Exact::new(MANY));
    Case::new("exp", exp, f64::exp, Exact::exp).check(&wide, 1e-12, 709.0, true);
    Case::new("exp_m1", exp_m1, f64::exp_m1, Exact::exp_m1).check(&wide, 1e-12, 709.0, true);
    let natural = Case::new("ln", ln, f64::ln, Exact::ln);
    natural.check(&wide, 1e-300, 1e300, false);
    natural.check(&judge, 0.5, 2.0, false);
    let near_one = Case::new("ln_1p", ln_1p, f64::ln_1p, Exact::ln_1p);
    near_one.check(&wide, 1e-12, 1e300, false);
    near_one.check(&judge, 1e-12, 0.999, true);
    Case::new("log2", log2, f64::log2, Exact::log2).check(&wide, 1e-300, 1e300, false);
    Case::new("log10", log10, f64::log10, Exact::log10).check(&wide, 1e-300, 1e300, false);
    Case::new("cbrt", cbrt, f64::cbrt, Exact::cbrt).check(&wide, 1e-300, 1e300, true);
}

#[test]
fn hyperbolic_functions_are_as_exact_as_promised() {
    let (judge, wide) = (Exact::new(FEW), Exact::new(MANY));
    // (fdlibm combines a rounded `exp_m1` or `ln_1p` by more operations that round. V8 computes the
    // same.)
    Case::new("sinh", sinh, f64::sinh, Exact::sinh)
        .within(2.0)
        .check(&judge, 1e-12, 710.0, true);
    Case::new("cosh", cosh, f64::cosh, Exact::cosh)
        .within(2.0)
        .check(&judge, 1e-12, 710.0, true);
    Case::new("tanh", tanh, f64::tanh, Exact::tanh)
        .within(2.5)
        .check(&judge, 1e-12, 30.0, true);
    Case::new("asinh", asinh, f64::asinh, Exact::asinh).check(&wide, 1e-12, 1e300, true);
    Case::new("acosh", acosh, f64::acosh, Exact::acosh).check(&wide, 1.0, 1e300, false);
    Case::new("atanh", atanh, f64::atanh, Exact::atanh)
        .within(2.0)
        .check(&judge, 1e-12, 0.999_999, true);
}

#[test]
fn two_argument_functions() {
    let judge = Exact::new(MANY);
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let check = |name: &str, (x, y): (f64, f64), (ours, platform): (f64, f64), wanted, bound| {
        let exact: fn(&Exact, &BigInt, &BigInt) -> BigInt = wanted;
        let off = || judge.ulps_off(ours, &exact(&judge, &judge.exactly(x), &judge.exactly(y)));
        // The platform only tells where to look, as for the functions of one argument.
        assert!(
            ulps(ours, platform) <= 1 || off() <= bound,
            "{name}({x:e}, {y:e}): {ours:e} is {} ulps off (the platform has {platform:e})",
            off()
        );
    };
    for _ in 0..200_000 {
        let x = rng.log_uniform(1e-5, 1e5, true);
        let y = rng.log_uniform(1e-5, 1e5, true);
        check(
            "atan2",
            (y, x),
            (atan2(y, x), y.atan2(x)),
            Exact::atan2,
            1.0,
        );
        check(
            "hypot",
            (x, y),
            (hypot(x, y), x.hypot(y)),
            Exact::hypot,
            1.0,
        );
        let b = rng.log_uniform(1e-3, 1e3, false);
        let e = rng.log_uniform(1e-3, 300.0, true);
        // Ours is correctly rounded.
        let powers = (pow(b, e), b.powf(e));
        if powers.0.is_finite() && powers.0 != 0.0 {
            check("pow", (b, e), powers, Exact::pow, 0.5);
        } else {
            assert_eq!(powers.0, powers.1, "pow({b:e}, {e:e})");
        }
    }
}

#[test]
#[allow(clippy::float_cmp)] // Exact special values.
fn special_values() {
    let pi = std::f64::consts::PI;
    assert_eq!(sin(0.0).to_bits(), 0.0_f64.to_bits());
    assert_eq!(sin(-0.0).to_bits(), (-0.0_f64).to_bits());
    assert_eq!(cos(0.0), 1.0);
    assert!(sin(f64::INFINITY).is_nan());
    assert!(cos(f64::NAN).is_nan());
    assert_eq!(tan(-0.0).to_bits(), (-0.0_f64).to_bits());
    assert_eq!(atan(f64::INFINITY), pi / 2.0);
    assert_eq!(atan2(0.0, -0.0), pi);
    assert_eq!(atan2(-0.0, -0.0), -pi);
    assert_eq!(atan2(1.0, 0.0), pi / 2.0);
    assert_eq!(atan2(f64::INFINITY, f64::NEG_INFINITY), 3.0 * pi / 4.0);
    assert_eq!(asin(1.0), pi / 2.0);
    assert_eq!(acos(-1.0), pi);
    assert_eq!(acos(1.0), 0.0);
    assert!(asin(1.5).is_nan());
    assert_eq!(exp(0.0), 1.0);
    assert_eq!(exp(f64::NEG_INFINITY), 0.0);
    assert_eq!(exp(f64::INFINITY), f64::INFINITY);
    assert_eq!(exp(1000.0), f64::INFINITY);
    assert_eq!(exp(-1000.0), 0.0);
    assert_eq!(exp_m1(-0.0).to_bits(), (-0.0_f64).to_bits());
    assert_eq!(exp_m1(f64::NEG_INFINITY), -1.0);
    assert_eq!(ln(1.0), 0.0);
    assert_eq!(ln(0.0), f64::NEG_INFINITY);
    assert!(ln(-1.0).is_nan());
    assert_eq!(ln(f64::INFINITY), f64::INFINITY);
    assert_eq!(ln_1p(-1.0), f64::NEG_INFINITY);
    assert_eq!(ln_1p(-0.0).to_bits(), (-0.0_f64).to_bits());
    assert_eq!(log2(8.0), 3.0);
    assert_eq!(log2(1024.0), 10.0);
    assert_eq!(log10(1000.0), 3.0);
    assert_eq!(log10(1e-5), -5.0);
    assert_eq!(cbrt(27.0), 3.0);
    assert_eq!(cbrt(-8.0), -2.0);
    assert_eq!(cbrt(-0.0).to_bits(), (-0.0_f64).to_bits());
    assert_eq!(sinh(-0.0).to_bits(), (-0.0_f64).to_bits());
    assert_eq!(cosh(0.0), 1.0);
    assert_eq!(tanh(f64::INFINITY), 1.0);
    assert_eq!(tanh(f64::NEG_INFINITY), -1.0);
    assert_eq!(asinh(-0.0).to_bits(), (-0.0_f64).to_bits());
    assert_eq!(acosh(1.0), 0.0);
    assert!(acosh(0.5).is_nan());
    assert_eq!(atanh(1.0), f64::INFINITY);
    assert_eq!(atanh(-1.0), f64::NEG_INFINITY);
    for x in [
        1e-300,
        1e-9,
        0.25,
        0.5,
        0.9,
        0.978_908_567_528_161_8,
        0.999_999,
    ] {
        assert_eq!(atanh(-x), -atanh(x));
        assert_eq!(sinh(-x), -sinh(x));
        assert_eq!(tanh(-x), -tanh(x));
        assert_eq!(asinh(-x), -asinh(x));
        assert_eq!(sin(-x), -sin(x));
        assert_eq!(cos(-x), cos(x));
    }
    assert_eq!(hypot(3.0, 4.0), 5.0);
    assert_eq!(hypot(f64::INFINITY, f64::NAN), f64::INFINITY);
    assert_eq!(pow(2.0, 10.0), 1024.0);
    assert_eq!(pow(-2.0, 3.0), -8.0);
    assert!(pow(-8.0, 1.0 / 3.0).is_nan());
    assert_eq!(pow(0.0, -1.0), f64::INFINITY);
    assert_eq!(pow(-0.0, -3.0), f64::NEG_INFINITY);
    assert_eq!(pow(10.0, -2.0), 0.01);
    assert_eq!(pow(2.0, -1074.0), f64::from_bits(1));
    assert_eq!(pow(2.0, 1024.0), f64::INFINITY);
    // Large arguments reduce exactly (fdlibm's published values).
    assert_eq!(
        sin(1e22).to_bits(),
        (-0.852_200_849_767_188_8_f64).to_bits()
    );
    assert_eq!(cos(1e22).to_bits(), 0.523_214_785_395_139_f64.to_bits());
}

/// The generated π tables match fdlibm's published constants.
#[test]
fn reduction_tables() {
    assert_eq!(
        &tables::IPIO2[..8],
        &[
            0x00A2_F983,
            0x006E_4E44,
            0x0015_29FC,
            0x0027_57D1,
            0x00F5_34DD,
            0x00C0_DB62,
            0x0095_993C,
            0x0043_9041
        ]
    );
    let pio2: Vec<u64> = tables::PIO2.iter().map(|v| v.to_bits()).collect();
    assert_eq!(
        pio2,
        [
            0x3FF9_21FB_4000_0000,
            0x3E74_442D_0000_0000,
            0x3CF8_4698_8000_0000,
            0x3B78_CC51_6000_0000,
            0x39F0_1B83_8000_0000,
            0x387A_2520_4000_0000,
            0x36E3_8222_8000_0000,
            0x3569_F31D_0000_0000,
        ]
    );
}

#[test]
#[allow(clippy::float_cmp)] // Correctly rounded results.
fn pow_is_correctly_rounded() {
    // Found by the differential fuzzer: fdlibm's pow was an ulp off here.
    assert_eq!(pow(0.3, 10.0), 5.904_899_999_999_997_5e-6);
    assert_eq!(pow(364.13, -5.0), 1.562_131_875_600_553_6e-13);
    // Exact results and halfway cases of integer powers.
    assert_eq!(pow(3.0, 33.0), 5_559_060_566_555_523.0);
    assert_eq!(pow(10.0, 22.0), 1e22);
    assert_eq!(pow(10.0, -5.0), 1e-5);
    assert_eq!(
        pow(f64::from(0x0800_0001_u32), 2.0),
        18_014_398_777_917_440.0
    );
    assert_eq!(pow(0.5, 1074.0), f64::from_bits(1));
    assert_eq!(pow(0.5, 1075.0), 0.0);
    assert_eq!(pow(1.5, -1900.0), 0.0);
    assert_eq!(pow(2.0, 0.5), std::f64::consts::SQRT_2);
    assert_eq!(pow(10.0, 308.0), 1e308);
    assert_eq!(pow(10.0, 309.0), f64::INFINITY);
    assert_eq!(pow(10.0, -323.0), 1e-323);
}
