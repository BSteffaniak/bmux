//! `sin`, `cos`, `tan` and their argument reduction (fdlibm's `k_sin.c`, `k_cos.c`, `k_tan.c`,
//! `e_rem_pio2.c`, `k_rem_pio2.c`, `s_sin.c`, `s_cos.c`, `s_tan.c`).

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

use super::tables::{IPIO2, PIO2};
use super::{floor, high, scalbn, with_low};

const S1: f64 = -1.666_666_666_666_663_243_48e-1;
const S2: f64 = 8.333_333_333_322_489_461_24e-3;
const S3: f64 = -1.984_126_982_985_794_931_34e-4;
const S4: f64 = 2.755_731_370_707_006_767_89e-6;
const S5: f64 = -2.505_076_025_340_686_341_95e-8;
const S6: f64 = 1.589_690_995_211_550_102_21e-10;

/// sin(x + y) for |x| ≲ π/4, `y` the tail of `x` (`iy == 0`: no tail).
pub(super) fn k_sin(x: f64, y: f64, iy: i32) -> f64 {
    if high(x) & 0x7fff_ffff < 0x3e40_0000 {
        // |x| < 2^-27
        return x;
    }
    let z = x * x;
    let v = z * x;
    let r = S2 + z * (S3 + z * (S4 + z * (S5 + z * S6)));
    if iy == 0 {
        x + v * (S1 + z * r)
    } else {
        x - ((z * (0.5 * y - v * r) - y) - v * S1)
    }
}

const C1: f64 = 4.166_666_666_666_660_190_37e-2;
const C2: f64 = -1.388_888_888_887_410_957_49e-3;
const C3: f64 = 2.480_158_728_947_672_941_78e-5;
const C4: f64 = -2.755_731_435_139_066_330_35e-7;
const C5: f64 = 2.087_572_321_298_174_827_90e-9;
const C6: f64 = -1.135_964_755_778_819_482_65e-11;

/// cos(x + y) for |x| ≲ π/4.
pub(super) fn k_cos(x: f64, y: f64) -> f64 {
    let ix = high(x) & 0x7fff_ffff;
    if ix < 0x3e40_0000 {
        // |x| < 2^-27
        return 1.0;
    }
    let z = x * x;
    let r = z * (C1 + z * (C2 + z * (C3 + z * (C4 + z * (C5 + z * C6)))));
    if ix < 0x3fd3_3333 {
        // |x| < 0.3
        return 1.0 - (0.5 * z - (z * r - x * y));
    }
    let qx = if ix > 0x3fe9_0000 {
        // |x| > 0.78125
        0.281_25
    } else {
        // x / 4
        f64::from_bits(u64::from(ix - 0x0020_0000) << 32)
    };
    let hz = 0.5 * z - qx;
    let a = 1.0 - qx;
    a - (hz - (z * r - x * y))
}

const T: [f64; 13] = [
    3.333_333_333_333_340_919_86e-1,
    1.333_333_333_332_012_426_99e-1,
    5.396_825_397_622_605_213_77e-2,
    2.186_948_829_485_954_245_99e-2,
    8.863_239_823_599_300_057_37e-3,
    3.592_079_107_591_312_353_56e-3,
    1.456_209_454_325_290_255_16e-3,
    5.880_412_408_202_640_968_74e-4,
    2.464_631_348_184_699_068_12e-4,
    7.817_944_429_395_570_923_00e-5,
    7.140_724_913_826_081_903_05e-5,
    -1.855_863_748_552_754_566_54e-5,
    2.590_730_518_636_337_128_84e-5,
];
const PIO4: f64 = 7.853_981_633_974_482_789_99e-1;
const PIO4_LO: f64 = 3.061_616_997_868_383_017_93e-17;

/// tan(x + y) for |x| ≲ π/4 (`odd`: -1/tan instead).
pub(super) fn k_tan(x: f64, y: f64, odd: bool) -> f64 {
    let hx = high(x);
    let big = hx & 0x7fff_ffff >= 0x3FE5_9428;
    let negative = hx >> 31 != 0;
    let (mut x, mut y) = (x, y);
    if big {
        if negative {
            x = -x;
            y = -y;
        }
        x = (PIO4 - x) + (PIO4_LO - y);
        y = 0.0;
    }
    let z = x * x;
    let w = z * z;
    let r = T[1] + w * (T[3] + w * (T[5] + w * (T[7] + w * (T[9] + w * T[11]))));
    let v = z * (T[2] + w * (T[4] + w * (T[6] + w * (T[8] + w * (T[10] + w * T[12])))));
    let s = z * x;
    let r = y + z * (s * (r + v) + y) + s * T[0];
    let w = x + r;
    if big {
        let s = if odd { -1.0 } else { 1.0 };
        #[allow(clippy::suspicious_operation_groupings)] // As fdlibm computes it.
        let v = s - 2.0 * (x + (r - w * w / (w + s)));
        return if negative { -v } else { v };
    }
    if !odd {
        return w;
    }
    // -1/(x + r) has up to 2 ulp error, so compute it accurately.
    let w0 = with_low(w, 0);
    let v = r - (w0 - x);
    let a = -1.0 / w;
    let a0 = with_low(a, 0);
    a0 + a * (1.0 + a0 * w0 + a0 * v)
}

const TOINT: f64 = 1.5 / f64::EPSILON;
const INV_PIO2: f64 = 6.366_197_723_675_813_824_33e-1;
const PIO2_1: f64 = 1.570_796_326_734_125_614_17;
const PIO2_1T: f64 = 6.077_100_506_506_192_249_32e-11;
const PIO2_2: f64 = 6.077_100_506_303_965_976_60e-11;
const PIO2_2T: f64 = 2.022_266_248_795_950_631_54e-21;
const PIO2_3: f64 = 2.022_266_248_711_166_455_80e-21;
const PIO2_3T: f64 = 8.478_427_660_368_899_569_97e-32;
const PIO4_EXACT: f64 = f64::from_bits(0x3FE9_21FB_5444_2D18);

/// `x - n * π/2` as `y[0] + y[1]`, and `n`.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::too_many_lines
)]
pub(super) fn rem_pio2(x: f64) -> (i32, f64, f64) {
    let bits = x.to_bits();
    let negative = bits >> 63 != 0;
    let ix = ((bits >> 32) as u32) & 0x7fff_ffff;
    let near = |k: f64| -> (i32, f64, f64) {
        let n = k as i32;
        if negative {
            let z = x + k * PIO2_1;
            let y0 = z + k * PIO2_1T;
            (-n, y0, (z - y0) + k * PIO2_1T)
        } else {
            let z = x - k * PIO2_1;
            let y0 = z - k * PIO2_1T;
            (n, y0, (z - y0) - k * PIO2_1T)
        }
    };
    let medium = || -> (i32, f64, f64) {
        let mut f = x * INV_PIO2 + TOINT - TOINT;
        let mut n = f as i32;
        let mut r = x - f * PIO2_1;
        let mut w = f * PIO2_1T;
        if r - w < -PIO4_EXACT {
            n -= 1;
            f -= 1.0;
            r = x - f * PIO2_1;
            w = f * PIO2_1T;
        } else if r - w > PIO4_EXACT {
            n += 1;
            f += 1.0;
            r = x - f * PIO2_1;
            w = f * PIO2_1T;
        }
        let mut y0 = r - w;
        let ex = (ix >> 20) as i32;
        let ey = ((y0.to_bits() >> 52) & 0x7ff) as i32;
        if ex - ey > 16 {
            // Second round, good to 118 bits.
            let t = r;
            w = f * PIO2_2;
            r = t - w;
            w = f * PIO2_2T - ((t - r) - w);
            y0 = r - w;
            let ey = ((y0.to_bits() >> 52) & 0x7ff) as i32;
            if ex - ey > 49 {
                // Third round, good to 151 bits: covers every case.
                let t = r;
                w = f * PIO2_3;
                r = t - w;
                w = f * PIO2_3T - ((t - r) - w);
                y0 = r - w;
            }
        }
        (n, y0, (r - y0) - w)
    };
    if ix <= 0x400f_6a7a {
        // |x| ≲ 5π/4
        if ix & 0xfffff == 0x921fb {
            // |x| ~= π/2 or 2π/2: cancellation.
            return medium();
        }
        return if ix <= 0x4002_d97c {
            near(1.0)
        } else {
            near(2.0)
        };
    }
    if ix <= 0x401c_463b {
        // |x| ≲ 9π/4
        if ix <= 0x4015_fdbc {
            if ix == 0x4012_d97c {
                return medium();
            }
            return near(3.0);
        }
        if ix == 0x4019_21fb {
            return medium();
        }
        return near(4.0);
    }
    if ix < 0x4139_21fb {
        // |x| < 2^20 π/2
        return medium();
    }
    if ix >= 0x7ff0_0000 {
        let nan = x - x;
        return (0, nan, nan);
    }
    // z = scalbn(|x|, -ilogb(x) + 23), split into 24-bit pieces.
    let mut z = f64::from_bits((bits & (u64::MAX >> 12)) | ((0x3ff + 23) << 52));
    let mut tx = [0.0; 3];
    for t in tx.iter_mut().take(2) {
        *t = f64::from(z as i32);
        z = (z - *t) * f64::from_bits(0x4170_0000_0000_0000);
    }
    tx[2] = z;
    let mut nx = 3;
    while tx[nx - 1] == 0.0 {
        nx -= 1;
    }
    let (n, y0, y1) = rem_pio2_large(&tx[..nx], (ix >> 20) as i32 - (0x3ff + 23));
    if negative {
        (-n, -y0, -y1)
    } else {
        (n, y0, y1)
    }
}

const TWO24: f64 = 16_777_216.0;
const TWOM24: f64 = 5.960_464_477_539_062_5e-8;

/// Payne–Hanek reduction of `x` (24-bit pieces, scaled by `2^e0`) modulo π/2 in double
/// precision: `(n mod 8, y0, y1)`.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::too_many_lines,
    clippy::many_single_char_names
)]
fn rem_pio2_large(x: &[f64], e0: i32) -> (i32, f64, f64) {
    let jk: usize = 4;
    let jp = jk;
    let jx = x.len() - 1;
    let jv = ((e0 - 3) / 24).max(0);
    let mut q0 = e0 - 24 * (jv + 1);
    let jv = jv as usize;

    let mut f = [0.0_f64; 20];
    let mut q = [0.0_f64; 20];
    let mut fq = [0.0_f64; 20];
    let mut iq = [0_i32; 20];

    // f[0..=jx+jk] = ipio2[jv-jx ..]
    let m = jx + jk;
    for (i, slot) in f.iter_mut().enumerate().take(m + 1) {
        let j = jv as isize - jx as isize + i as isize;
        *slot = if j < 0 {
            0.0
        } else {
            f64::from(IPIO2[j as usize])
        };
    }
    for i in 0..=jk {
        let mut fw = 0.0;
        for j in 0..=jx {
            fw += x[j] * f[jx + i - j];
        }
        q[i] = fw;
    }
    let mut jz = jk;
    let (mut n, mut z, mut ih);
    loop {
        // Distill q[] into iq[] in reverse.
        let mut i = 0;
        let mut j = jz;
        z = q[jz];
        while j > 0 {
            let fw = f64::from((TWOM24 * z) as i32);
            iq[i] = (z - TWO24 * fw) as i32;
            z = q[j - 1] + fw;
            i += 1;
            j -= 1;
        }
        // n
        z = scalbn(z, q0);
        z -= 8.0 * floor(z * 0.125);
        n = z as i32;
        z -= f64::from(n);
        ih = 0;
        if q0 > 0 {
            // iq[jz-1] decides n.
            let i = iq[jz - 1] >> (24 - q0);
            n += i;
            iq[jz - 1] -= i << (24 - q0);
            ih = iq[jz - 1] >> (23 - q0);
        } else if q0 == 0 {
            ih = iq[jz - 1] >> 23;
        } else if z >= 0.5 {
            ih = 2;
        }
        if ih > 0 {
            // q > 0.5
            n += 1;
            let mut carry = 0;
            for slot in iq.iter_mut().take(jz) {
                let j = *slot;
                if carry == 0 {
                    if j != 0 {
                        carry = 1;
                        *slot = 0x100_0000 - j;
                    }
                } else {
                    *slot = 0xff_ffff - j;
                }
            }
            if q0 > 0 {
                match q0 {
                    1 => iq[jz - 1] &= 0x7f_ffff,
                    2 => iq[jz - 1] &= 0x3f_ffff,
                    _ => {}
                }
            }
            if ih == 2 {
                z = 1.0 - z;
                if carry != 0 {
                    z -= scalbn(1.0, q0);
                }
            }
        }
        // Recompute with more terms if the result cancelled to zero.
        if z == 0.0 {
            let mut j = 0;
            for i in (jk..jz).rev() {
                j |= iq[i];
            }
            if j == 0 {
                let mut k = 1;
                while iq[jk - k] == 0 {
                    k += 1;
                }
                for i in jz + 1..=jz + k {
                    f[jx + i] = f64::from(IPIO2[jv + i]);
                    let mut fw = 0.0;
                    for j in 0..=jx {
                        fw += x[j] * f[jx + i - j];
                    }
                    q[i] = fw;
                }
                jz += k;
                continue;
            }
        }
        break;
    }
    // Chop off zero terms.
    if z == 0.0 {
        jz -= 1;
        q0 -= 24;
        while iq[jz] == 0 {
            jz -= 1;
            q0 -= 24;
        }
    } else {
        // Break z into 24-bit pieces if needed.
        z = scalbn(z, -q0);
        if z >= TWO24 {
            let fw = f64::from((TWOM24 * z) as i32);
            iq[jz] = (z - TWO24 * fw) as i32;
            jz += 1;
            q0 += 24;
            iq[jz] = fw as i32;
        } else {
            iq[jz] = z as i32;
        }
    }
    // Integer chunks to floating point.
    let mut fw = scalbn(1.0, q0);
    for i in (0..=jz).rev() {
        q[i] = fw * f64::from(iq[i]);
        fw *= TWOM24;
    }
    // PIo2[0..=jp] * q[jz..=0]
    for i in (0..=jz).rev() {
        let mut fw = 0.0;
        let mut k = 0;
        while k <= jp && k <= jz - i {
            fw += PIO2[k] * q[i + k];
            k += 1;
        }
        fq[jz - i] = fw;
    }
    // Compress fq[] into y0 + y1.
    let mut fw = 0.0;
    for i in (0..=jz).rev() {
        fw += fq[i];
    }
    let y0 = if ih == 0 { fw } else { -fw };
    let mut fw = fq[0] - fw;
    for item in fq.iter().take(jz + 1).skip(1) {
        fw += *item;
    }
    let y1 = if ih == 0 { fw } else { -fw };
    (n & 7, y0, y1)
}

/// `sin(x)`.
#[must_use]
pub fn sin(x: f64) -> f64 {
    let ix = high(x) & 0x7fff_ffff;
    if ix <= 0x3fe9_21fb {
        if ix < 0x3e50_0000 {
            return x;
        }
        return k_sin(x, 0.0, 0);
    }
    if ix >= 0x7ff0_0000 {
        return x - x;
    }
    let (n, y0, y1) = rem_pio2(x);
    match n & 3 {
        0 => k_sin(y0, y1, 1),
        1 => k_cos(y0, y1),
        2 => -k_sin(y0, y1, 1),
        _ => -k_cos(y0, y1),
    }
}

/// `cos(x)`.
#[must_use]
pub fn cos(x: f64) -> f64 {
    let ix = high(x) & 0x7fff_ffff;
    if ix <= 0x3fe9_21fb {
        if ix < 0x3e46_a09e {
            return 1.0;
        }
        return k_cos(x, 0.0);
    }
    if ix >= 0x7ff0_0000 {
        return x - x;
    }
    let (n, y0, y1) = rem_pio2(x);
    match n & 3 {
        0 => k_cos(y0, y1),
        1 => -k_sin(y0, y1, 1),
        2 => -k_cos(y0, y1),
        _ => k_sin(y0, y1, 1),
    }
}

/// `tan(x)`.
#[must_use]
pub fn tan(x: f64) -> f64 {
    let ix = high(x) & 0x7fff_ffff;
    if ix <= 0x3fe9_21fb {
        if ix < 0x3e40_0000 {
            return x;
        }
        return k_tan(x, 0.0, false);
    }
    if ix >= 0x7ff0_0000 {
        return x - x;
    }
    let (n, y0, y1) = rem_pio2(x);
    k_tan(y0, y1, n & 1 != 0)
}
