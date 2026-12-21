// Exact comparisons are the point; the input spread needs no fused multiply-add.
#![allow(clippy::float_cmp, clippy::suboptimal_flops)]

use super::*;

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
        let v = (lo.ln() + t * (hi.ln() - lo.ln())).exp();
        if signed && self.next() & 1 == 1 {
            -v
        } else {
            v
        }
    }
}

/// The disagreement with the platform's math library over random inputs stays within two ulps,
/// and few inputs disagree by more than one.
fn compare(
    name: &str,
    ours: fn(f64) -> f64,
    reference: fn(f64) -> f64,
    lo: f64,
    hi: f64,
    signed: bool,
) {
    compare_within(name, ours, reference, lo, hi, signed, 2);
}

fn compare_within(
    name: &str,
    ours: fn(f64) -> f64,
    reference: fn(f64) -> f64,
    lo: f64,
    hi: f64,
    signed: bool,
    max: u64,
) {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ name.len() as u64);
    let mut worst = 0;
    let mut over = 0;
    for _ in 0..200_000 {
        let x = rng.log_uniform(lo, hi, signed);
        let d = ulps(ours(x), reference(x));
        if d > 1 {
            over += 1;
        }
        assert!(
            d <= max,
            "{name}({x:e}): ours {:e}, libm {:e}",
            ours(x),
            reference(x)
        );
        worst = worst.max(d);
    }
    // Both are within one ulp of the true value; disagreements by two are vanishingly rare.
    assert!(
        max > 2 || over < 20,
        "{name}: {over} inputs differ by two ulps"
    );
}

#[test]
fn agrees_with_the_platform_library() {
    compare("sin", sin, f64::sin, 1e-10, 1e6, true);
    compare("sin_huge", sin, f64::sin, 1e6, 1e300, true);
    compare("cos", cos, f64::cos, 1e-10, 1e6, true);
    compare("cos_huge", cos, f64::cos, 1e6, 1e300, true);
    compare("tan", tan, f64::tan, 1e-10, 1e6, true);
    compare("tan_huge", tan, f64::tan, 1e6, 1e300, true);
    compare("asin", asin, f64::asin, 1e-12, 1.0, true);
    compare("acos", acos, f64::acos, 1e-12, 1.0, true);
    compare("atan", atan, f64::atan, 1e-12, 1e30, true);
    compare("exp", exp, f64::exp, 1e-12, 709.0, true);
    compare("exp_m1", exp_m1, f64::exp_m1, 1e-12, 709.0, true);
    compare("ln", ln, f64::ln, 1e-300, 1e300, false);
    compare("ln_near_one", ln, f64::ln, 0.5, 2.0, false);
    compare("ln_1p", ln_1p, f64::ln_1p, 1e-12, 1e300, false);
    compare(
        "ln_1p_neg",
        |x| ln_1p(-x),
        |x| (-x).ln_1p(),
        1e-12,
        0.999,
        false,
    );
    compare("log2", log2, f64::log2, 1e-300, 1e300, false);
    compare("log10", log10, f64::log10, 1e-300, 1e300, false);
    compare("sinh", sinh, f64::sinh, 1e-12, 710.0, true);
    compare("cosh", cosh, f64::cosh, 1e-12, 710.0, true);
    // fdlibm's tanh is within 2.5 ulps on [0.1, 0.25] (V8 computes the same).
    compare_within("tanh", tanh, f64::tanh, 1e-12, 30.0, true, 3);
    compare("asinh", asinh, f64::asinh, 1e-12, 1e300, true);
    compare("acosh", acosh, f64::acosh, 1.0, 1e300, false);
    // The platform's atanh is not quite odd near ±1; ours is.
    // fdlibm's atanh rounds within about 2 ulps (log1p of a rounded quotient).
    compare_within("atanh", atanh, f64::atanh, 1e-12, 0.999_999, false, 3);
    compare("cbrt", cbrt, f64::cbrt, 1e-300, 1e300, true);
}

#[test]
fn two_argument_functions() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for _ in 0..200_000 {
        let x = rng.log_uniform(1e-5, 1e5, true);
        let y = rng.log_uniform(1e-5, 1e5, true);
        assert!(ulps(atan2(y, x), y.atan2(x)) <= 2, "atan2({y:e}, {x:e})");
        assert!(ulps(hypot(x, y), x.hypot(y)) <= 1, "hypot({x:e}, {y:e})");
        let b = rng.log_uniform(1e-3, 1e3, false);
        let e = rng.log_uniform(1e-3, 300.0, true);
        // The platform pow is not always correctly rounded; ours is, so they differ by an ulp at most.
        assert!(ulps(pow(b, e), b.powf(e)) <= 1, "pow({b:e}, {e:e})");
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
