//! `asin`, `acos`, `atan`, `atan2` (fdlibm's `e_asin.c`, `e_acos.c`, `s_atan.c`, `e_atan2.c`).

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

use super::{high, low, with_low};

const PIO2_HI: f64 = 1.570_796_326_794_896_558_00;
const PIO2_LO: f64 = 6.123_233_995_736_766_035_87e-17;
const PS0: f64 = 1.666_666_666_666_666_574_15e-1;
const PS1: f64 = -3.255_658_186_224_009_154_05e-1;
const PS2: f64 = 2.012_125_321_348_629_258_81e-1;
const PS3: f64 = -4.005_553_450_067_941_140_27e-2;
const PS4: f64 = 7.915_349_942_898_145_321_76e-4;
const PS5: f64 = 3.479_331_075_960_211_675_70e-5;
const QS1: f64 = -2.403_394_911_734_414_218_78;
const QS2: f64 = 2.020_945_760_233_505_694_71;
const QS3: f64 = -6.882_839_716_054_532_930_30e-1;
const QS4: f64 = 7.703_815_055_590_193_527_91e-2;

fn r(z: f64) -> f64 {
    let p = z * (PS0 + z * (PS1 + z * (PS2 + z * (PS3 + z * (PS4 + z * PS5)))));
    let q = 1.0 + z * (QS1 + z * (QS2 + z * (QS3 + z * QS4)));
    p / q
}

/// `asin(x)`.
#[must_use]
pub fn asin(x: f64) -> f64 {
    let hx = high(x);
    let ix = hx & 0x7fff_ffff;
    if ix >= 0x3ff0_0000 {
        if (ix.wrapping_sub(0x3ff0_0000) | low(x)) == 0 {
            // asin(±1) = ±π/2
            return x * PIO2_HI;
        }
        return f64::NAN;
    }
    if ix < 0x3fe0_0000 {
        // |x| < 0.5
        if (0x0010_0000..0x3e50_0000).contains(&ix) {
            return x;
        }
        return x + x * r(x * x);
    }
    // 1 > |x| >= 0.5
    let z = (1.0 - x.abs()) * 0.5;
    let s = z.sqrt();
    let rr = r(z);
    let v = if ix >= 0x3fef_3333 {
        // |x| > 0.975
        PIO2_HI - (2.0 * (s + s * rr) - PIO2_LO)
    } else {
        // f + c = sqrt(z)
        let f = with_low(s, 0);
        let c = (z - f * f) / (s + f);
        0.5 * PIO2_HI - (2.0 * s * rr - (PIO2_LO - 2.0 * c) - (0.5 * PIO2_HI - 2.0 * f))
    };
    if hx >> 31 != 0 { -v } else { v }
}

/// `acos(x)`.
#[must_use]
pub fn acos(x: f64) -> f64 {
    let hx = high(x);
    let ix = hx & 0x7fff_ffff;
    if ix >= 0x3ff0_0000 {
        if (ix.wrapping_sub(0x3ff0_0000) | low(x)) == 0 {
            return if hx >> 31 != 0 { 2.0 * PIO2_HI } else { 0.0 };
        }
        return f64::NAN;
    }
    if ix < 0x3fe0_0000 {
        // |x| < 0.5
        if ix <= 0x3c60_0000 {
            return PIO2_HI;
        }
        return PIO2_HI - (x - (PIO2_LO - x * r(x * x)));
    }
    if hx >> 31 != 0 {
        // x < -0.5
        let z = (1.0 + x) * 0.5;
        let s = z.sqrt();
        let w = r(z) * s - PIO2_LO;
        return 2.0 * (PIO2_HI - (s + w));
    }
    // x > 0.5
    let z = (1.0 - x) * 0.5;
    let s = z.sqrt();
    let df = with_low(s, 0);
    let c = (z - df * df) / (s + df);
    let w = r(z) * s + c;
    2.0 * (df + w)
}

const ATAN_HI: [f64; 4] = [
    4.636_476_090_008_060_935_15e-1,
    7.853_981_633_974_482_789_99e-1,
    9.827_937_232_473_290_540_82e-1,
    1.570_796_326_794_896_558_00,
];
const ATAN_LO: [f64; 4] = [
    2.269_877_745_296_168_709_24e-17,
    3.061_616_997_868_383_017_93e-17,
    1.390_331_103_123_099_845_16e-17,
    6.123_233_995_736_766_035_87e-17,
];
const AT: [f64; 11] = [
    3.333_333_333_333_293_180_27e-1,
    -1.999_999_999_987_648_324_76e-1,
    1.428_571_427_250_346_637_11e-1,
    -1.111_111_040_546_235_578_80e-1,
    9.090_887_133_436_506_561_96e-2,
    -7.691_876_205_044_829_994_95e-2,
    6.661_073_137_387_531_206_69e-2,
    -5.833_570_133_790_573_486_45e-2,
    4.976_877_994_615_932_360_17e-2,
    -3.653_157_274_421_691_552_70e-2,
    1.628_582_011_536_578_236_23e-2,
];

/// `atan(x)`.
#[must_use]
pub fn atan(x: f64) -> f64 {
    let hx = high(x);
    let negative = hx >> 31 != 0;
    let ix = hx & 0x7fff_ffff;
    if ix >= 0x4410_0000 {
        // |x| >= 2^66
        if x.is_nan() {
            return x;
        }
        return if negative { -ATAN_HI[3] } else { ATAN_HI[3] };
    }
    let (id, x) = if ix < 0x3fdc_0000 {
        // |x| < 0.4375
        if ix < 0x3e40_0000 {
            return x;
        }
        (None, x)
    } else {
        let x = x.abs();
        if ix < 0x3ff3_0000 {
            if ix < 0x3fe6_0000 {
                // 7/16 <= |x| < 11/16
                (Some(0), (2.0 * x - 1.0) / (2.0 + x))
            } else {
                // 11/16 <= |x| < 19/16
                (Some(1), (x - 1.0) / (x + 1.0))
            }
        } else if ix < 0x4003_8000 {
            // |x| < 2.4375
            (Some(2), (x - 1.5) / (1.0 + 1.5 * x))
        } else {
            // 2.4375 <= |x| < 2^66
            (Some(3), -1.0 / x)
        }
    };
    let z = x * x;
    let w = z * z;
    let s1 = z * (AT[0] + w * (AT[2] + w * (AT[4] + w * (AT[6] + w * (AT[8] + w * AT[10])))));
    let s2 = w * (AT[1] + w * (AT[3] + w * (AT[5] + w * (AT[7] + w * AT[9]))));
    let Some(id) = id else {
        return x - x * (s1 + s2);
    };
    let z = ATAN_HI[id] - (x * (s1 + s2) - ATAN_LO[id] - x);
    if negative { -z } else { z }
}

const PI: f64 = 3.141_592_653_589_793_116_0;
const PI_LO: f64 = 1.224_646_799_147_353_177_2e-16;

/// `atan2(y, x)`.
#[must_use]
#[allow(clippy::many_single_char_names)] // Names follow fdlibm.
pub fn atan2(y: f64, x: f64) -> f64 {
    if x.is_nan() || y.is_nan() {
        return x + y;
    }
    let (mut ix, lx) = (high(x), low(x));
    let (mut iy, ly) = (high(y), low(y));
    if (ix.wrapping_sub(0x3ff0_0000) | lx) == 0 {
        // x = 1
        return atan(y);
    }
    let m = ((iy >> 31) & 1) | ((ix >> 30) & 2);
    ix &= 0x7fff_ffff;
    iy &= 0x7fff_ffff;
    if (iy | ly) == 0 {
        return match m {
            0 | 1 => y,
            2 => PI,
            _ => -PI,
        };
    }
    if (ix | lx) == 0 {
        return if m & 1 != 0 { -PI / 2.0 } else { PI / 2.0 };
    }
    if ix == 0x7ff0_0000 {
        if iy == 0x7ff0_0000 {
            return match m {
                0 => PI / 4.0,
                1 => -PI / 4.0,
                2 => 3.0 * PI / 4.0,
                _ => -3.0 * PI / 4.0,
            };
        }
        return match m {
            0 => 0.0,
            1 => -0.0,
            2 => PI,
            _ => -PI,
        };
    }
    // |y/x| > 2^64
    if ix.wrapping_add(64 << 20) < iy || iy == 0x7ff0_0000 {
        return if m & 1 != 0 { -PI / 2.0 } else { PI / 2.0 };
    }
    // atan(|y/x|) without spurious underflow
    let z = if m & 2 != 0 && iy.wrapping_add(64 << 20) < ix {
        0.0
    } else {
        atan((y / x).abs())
    };
    match m {
        0 => z,
        1 => -z,
        2 => PI - (z - PI_LO),
        _ => (z - PI_LO) - PI,
    }
}
