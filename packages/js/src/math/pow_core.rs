//! The correctly rounded core of `pow` for finite `x > 0`, `x != 1`, finite `y != 0`.
//!
//! The result is computed in double-double arithmetic (about 2^-92 relative error): integer
//! exponents up to [`POWERING_LIMIT`] by binary powering, everything else as
//! `exp(y * log(x))` with double-double kernels. When the double-double value is too close to a
//! rounding boundary to decide (and always for subnormal results), integer exponents are
//! settled exactly with big integers. Only IEEE 754 additions, multiplications and divisions
//! (no fused multiply-add) are used, so the results are the same on every platform.

// Exact float comparisons and the error-free transformations below are IEEE 754 semantics on
// purpose; a fused multiply-add would change them.
// Short names follow the usual mathematical notation. The compile-time tables convert small
// loop indices with `as` (`From` is not usable in constant evaluation).
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::float_cmp,
    clippy::suboptimal_flops,
    clippy::many_single_char_names,
    clippy::similar_names
)]

use crate::bigint::BigInt;

/// Integer exponents up to this magnitude use binary powering (and the exact fallback).
const POWERING_LIMIT: f64 = 1100.0;

/// A double-double value `hi + lo` with `|lo| <= ulp(hi) / 2`.
#[derive(Clone, Copy)]
struct Dd {
    hi: f64,
    lo: f64,
}

/// `ln 2` as a double-double.
const LN2: Dd = Dd {
    hi: f64::from_bits(0x3FE6_2E42_FEFA_39EF),
    lo: f64::from_bits(0x3C7A_BC9E_3B39_803F),
};

const fn two_sum(a: f64, b: f64) -> Dd {
    let s = a + b;
    let bb = s - a;
    let e = (a - (s - bb)) + (b - bb);
    Dd { hi: s, lo: e }
}

const fn quick_two_sum(a: f64, b: f64) -> Dd {
    let s = a + b;
    Dd {
        hi: s,
        lo: b - (s - a),
    }
}

/// Dekker's split of `a` into two 26-bit halves.
const fn split(a: f64) -> (f64, f64) {
    let t = 134_217_729.0 * a;
    let hi = t - (t - a);
    (hi, a - hi)
}

const fn two_prod(a: f64, b: f64) -> Dd {
    let p = a * b;
    let (ah, al) = split(a);
    let (bh, bl) = split(b);
    let e = ((ah * bh - p) + ah * bl + al * bh) + al * bl;
    Dd { hi: p, lo: e }
}

impl Dd {
    const fn from(x: f64) -> Self {
        Self { hi: x, lo: 0.0 }
    }

    const fn add(self, o: Self) -> Self {
        let s = two_sum(self.hi, o.hi);
        let t = two_sum(self.lo, o.lo);
        let s = quick_two_sum(s.hi, s.lo + t.hi);
        quick_two_sum(s.hi, s.lo + t.lo)
    }

    const fn mul(self, o: Self) -> Self {
        let p = two_prod(self.hi, o.hi);
        quick_two_sum(p.hi, p.lo + (self.hi * o.lo + self.lo * o.hi))
    }

    const fn mul_f(self, b: f64) -> Self {
        let p = two_prod(self.hi, b);
        quick_two_sum(p.hi, p.lo + self.lo * b)
    }

    const fn div(self, o: Self) -> Self {
        let q1 = self.hi / o.hi;
        let r = self.add(o.mul_f(-q1));
        let q2 = r.hi / o.hi;
        let r = r.add(o.mul_f(-q2));
        let q3 = r.hi / o.hi;
        quick_two_sum(q1, q2).add(Self::from(q3))
    }

    /// `self * 2^n` for small `n` (exact).
    fn scale(self, n: i32) -> Self {
        let f = f64::from_bits(u64::try_from(0x3ff + n).unwrap_or(0x3ff) << 52);
        Self {
            hi: self.hi * f,
            lo: self.lo * f,
        }
    }
}

/// `x = m * 2^e` with `m` in `[1, 2)` for finite `x > 0`.
fn frexp(x: f64) -> (f64, i32) {
    let (x, bias) = if x < f64::MIN_POSITIVE {
        (x * f64::from_bits(0x4350_0000_0000_0000), 54) // 2^54
    } else {
        (x, 0)
    };
    let bits = x.to_bits();
    let e = i32::try_from((bits >> 52) & 0x7ff).unwrap_or(0) - 1023 - bias;
    (
        f64::from_bits((bits & 0x000f_ffff_ffff_ffff) | 0x3ff0_0000_0000_0000),
        e,
    )
}

/// A double-double times a power of two kept apart (the value is `v * 2^e`, `v` near 1).
#[derive(Clone, Copy)]
struct Scaled {
    v: Dd,
    e: i64,
}

impl Scaled {
    fn normalized(v: Dd, e: i64) -> Self {
        let (_, k) = frexp(v.hi.abs());
        Self {
            v: v.scale(-k),
            e: e + i64::from(k),
        }
    }

    fn mul(self, o: Self) -> Self {
        Self::normalized(self.v.mul(o.v), self.e + o.e)
    }
}

/// `x^n` for an integer `n >= 1` by binary powering.
fn powi(x: f64, mut n: u64) -> Scaled {
    let (m, e) = frexp(x);
    let mut base = Scaled {
        v: Dd::from(m),
        e: i64::from(e),
    };
    let mut acc: Option<Scaled> = None;
    loop {
        if n & 1 == 1 {
            acc = Some(acc.map_or(base, |a| a.mul(base)));
        }
        n >>= 1;
        if n == 0 {
            break;
        }
        base = base.mul(base);
    }
    acc.unwrap_or(base)
}

/// `ln v` for `v` in `[0.5, 2]` by the `atanh` series in full double-double (for the tables,
/// at compile time).
const fn ln_series(v: f64) -> Dd {
    let s = Dd::from(v - 1.0).div(two_sum(v, 1.0));
    let s2 = s.mul(s);
    let mut p = Dd::from(0.0);
    let mut n = 40;
    while n > 0 {
        n -= 1;
        p = p
            .mul(s2)
            .add(Dd::from(1.0).div(Dd::from((2 * n + 1) as f64)));
    }
    let r = s.mul(p);
    Dd {
        hi: r.hi * 2.0,
        lo: r.lo * 2.0,
    }
}

/// `exp v` for `v` in `[0, 1]` by its Taylor series in full double-double (compile time).
const fn exp_series(v: f64) -> Dd {
    let mut p = Dd::from(1.0);
    let mut n = 30;
    while n > 0 {
        p = p.mul_f(v).div(Dd::from(n as f64)).add(Dd::from(1.0));
        n -= 1;
    }
    p
}

/// First index of the logarithm table: `m` in `[sqrt(1/2), sqrt 2)` rounds to `i / 128`.
const LN_FIRST: usize = 90;

/// `1/c` for `c = i / 128` (rounded), and `ln(1/c)` (as rounded) in double-double.
const LN_TABLE: [(f64, Dd); 93] = {
    let mut t = [(0.0, Dd::from(0.0)); 93];
    let mut k = 0;
    while k < 93 {
        let inv = 128.0 / ((k + LN_FIRST) as f64);
        t[k] = (inv, ln_series(inv));
        k += 1;
    }
    t
};

/// `2^(j/64)` in double-double.
const EXP2_TABLE: [Dd; 64] = {
    let mut t = [Dd::from(0.0); 64];
    let mut j = 0;
    while j < 64 {
        // j ln2 / 64 rounded: the error is far below the table's.
        let x = LN2.mul_f(j as f64 / 64.0);
        let e = exp_series(x.hi);
        // exp(hi + lo) = exp(hi) (1 + lo)
        t[j] = e.add(e.mul_f(x.lo));
        j += 1;
    }
    t
};

/// `(-1)^(n+1) / n` for the `log1p` series terms `n` in `1..=7` (double-double).
const LOG1P: [Dd; 8] = {
    let mut t = [Dd::from(0.0); 8];
    let mut n = 1;
    while n < 8 {
        let c = Dd::from(1.0).div(Dd::from(n as f64));
        t[n] = if n % 2 == 1 {
            c
        } else {
            Dd {
                hi: -c.hi,
                lo: -c.lo,
            }
        };
        n += 1;
    }
    t
};

/// `(-1)^(n+1) / n` for the `log1p` series terms `n` in `8..=16` (doubles).
const LOG1P_TAIL: [f64; 9] = {
    let mut t = [0.0; 9];
    let mut i = 0;
    while i < 9 {
        let n = i + 8;
        t[i] = if n % 2 == 1 {
            1.0 / n as f64
        } else {
            -1.0 / n as f64
        };
        i += 1;
    }
    t
};

/// `1/n!` for `n` in `0..=12`.
const INV_FACTORIAL: [Dd; 13] = {
    let mut t = [Dd::from(0.0); 13];
    let mut n = 0;
    while n < 13 {
        t[n] = Dd::from(1.0).div(Dd::from(factorial(n as u32) as f64));
        n += 1;
    }
    t
};

/// `ln x` for finite `x > 0` as a double-double, and the binary exponent it reduced by.
fn ln(x: f64) -> (Dd, i32) {
    let (mut m, mut k) = frexp(x);
    if m > std::f64::consts::SQRT_2 {
        m *= 0.5;
        k += 1;
    }
    // m = c (1 + r) with c = i / 128 from the table, |r| <= 2^-7.5.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // m in [0.7, 1.42).
    let i = ((m * 128.0).round() as usize).clamp(LN_FIRST, LN_FIRST + 92);
    let (inv, ln_inv) = LN_TABLE[i - LN_FIRST];
    let p = two_prod(m, inv);
    let r = two_sum(p.hi - 1.0, p.lo);
    // log1p(r): terms from r^8 on in doubles, the rest in double-double.
    let mut tail = 0.0;
    for &c in LOG1P_TAIL.iter().rev() {
        tail = tail * r.hi + c;
    }
    let mut q = Dd::from(tail);
    for c in LOG1P[1..].iter().rev() {
        q = q.mul(r).add(*c);
    }
    let lnm = q.mul(r).add(Dd {
        hi: -ln_inv.hi,
        lo: -ln_inv.lo,
    });
    (LN2.mul_f(f64::from(k)).add(lnm), k)
}

/// `exp(t)` for a double-double `t` with `|t| < 800`.
fn exp(t: Dd) -> Scaled {
    let n = (t.hi * (64.0 / LN2.hi)).round();
    // r = t - n ln2 / 64, with both products exact as double-doubles.
    let r = t
        .add(two_prod(-n, LN2.hi * (1.0 / 64.0)))
        .add(two_prod(-n, LN2.lo * (1.0 / 64.0)));
    // expm1(r), |r| <= 2^-7.4: terms from r^7 on in doubles.
    let mut tail = 0.0;
    for c in INV_FACTORIAL[7..].iter().rev() {
        tail = tail * r.hi + c.hi;
    }
    let mut p = Dd::from(tail);
    for c in INV_FACTORIAL[1..7].iter().rev() {
        p = p.mul(r).add(*c);
    }
    let q = p.mul(r);
    #[allow(clippy::cast_possible_truncation)] // |n| < 80 000.
    let n = n as i64;
    let j = usize::try_from(n.rem_euclid(64)).unwrap_or(0);
    let e = EXP2_TABLE[j];
    Scaled::normalized(e.add(e.mul(q)), n.div_euclid(64))
}

const fn factorial(n: u32) -> u32 {
    let mut f = 1;
    let mut i = 2;
    while i <= n {
        f *= i;
        i += 1;
    }
    f
}

/// Rounds `v * 2^e` to a double when that is certainly the correctly rounded result of the
/// true value (within `rel_err` of `v`, relatively); `None` when it is too close to call or not
/// normal.
fn round_checked(s: Scaled, rel_err: f64) -> Option<f64> {
    let Scaled { v, e } = s;
    // v.hi in [1, 2) after normalization (or exactly 2 after rounding up).
    let ulp = f64::EPSILON * if v.hi >= 2.0 { 2.0 } else { 1.0 };
    let below = if v.hi == 1.0 || v.hi == 2.0 {
        ulp / 2.0
    } else {
        ulp
    };
    let err = v.hi * rel_err;
    let gap = if v.lo >= 0.0 { ulp } else { below };
    if (gap / 2.0 - v.lo.abs()).abs() <= err {
        return None;
    }
    let exp = e + i64::from(frexp(v.hi).1);
    if exp > 1023 {
        return Some(f64::INFINITY);
    }
    if exp < -1022 {
        return None;
    }
    let k = i32::try_from(e).ok()?;
    Some(v.hi * f64::from_bits(u64::try_from(0x3ff + k.clamp(-1022, 1023)).ok()? << 52))
}

/// `num / den * 2^exp2` correctly rounded (ties to even), including subnormals and overflow.
fn round_exact(num: &BigInt, den: &BigInt, exp2: i64) -> f64 {
    // Find q with 2^(bits-1) <= q, about 66 significant bits, and a sticky remainder.
    let nb = i64::try_from(num.bit_len()).unwrap_or(0);
    let db = i64::try_from(den.bit_len()).unwrap_or(0);
    let shift = 66 - (nb - db);
    let scaled = if shift >= 0 {
        num.shl(usize::try_from(shift).unwrap_or(0))
    } else {
        num.shr_floor(usize::try_from(-shift).unwrap_or(0))
    };
    let lost = shift < 0
        && scaled
            .shl(usize::try_from(-shift).unwrap_or(0))
            .cmp_big(num)
            != std::cmp::Ordering::Equal;
    let (q, r) = scaled
        .divrem(den)
        .unwrap_or_else(|| (BigInt::from_i64(0), BigInt::from_i64(0)));
    let sticky = lost || r.cmp_big(&BigInt::from_i64(0)) != std::cmp::Ordering::Equal;
    // value = q * 2^(exp2 - shift) (plus a sticky fraction); q has 66 or 67 bits.
    let qb = i64::try_from(q.bit_len()).unwrap_or(0);
    let top = exp2 - shift + qb - 1; // exponent of the leading bit
    if top > 1023 {
        return f64::INFINITY;
    }
    // Keep 53 bits, or fewer for subnormals.
    let keep = if top >= -1022 { 53 } else { 53 - (-1022 - top) };
    if keep < 0 {
        return 0.0;
    }
    let drop = usize::try_from(qb - keep).unwrap_or(0);
    let kept = q.shr_floor(drop);
    let rest = q.sub(&kept.shl(drop));
    let half = BigInt::from_i64(1).shl(drop.max(1) - 1);
    let mut mant = u64::try_from(kept.to_i64_wrapping()).unwrap_or(0);
    let round_up = drop > 0
        && match rest.cmp_big(&half) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Equal => sticky || mant & 1 == 1,
            std::cmp::Ordering::Less => false,
        };
    if round_up {
        mant += 1;
    }
    // mant * 2^(exp2 - shift + drop), exact in a double (at most 2^53, scaled within range).
    let e = exp2 - shift + i64::try_from(drop).unwrap_or(0);
    #[allow(clippy::cast_precision_loss)] // mant <= 2^53: exact.
    let m = mant as f64;
    super::scalbn(m, i32::try_from(e.clamp(-2200, 2200)).unwrap_or(0))
}

/// `x^n` exactly rounded for an integer `n` with `0 < |n| <= POWERING_LIMIT`.
fn powi_exact(x: f64, n: i64) -> f64 {
    let (m, e) = frexp(x);
    // x = mi * 2^(e - 52)
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // m in [1, 2).
    let mi = BigInt::from_u64((m * 4_503_599_627_370_496.0) as u64);
    let p = mi.pow(n.unsigned_abs());
    let exp2 = (i64::from(e) - 52) * n;
    let one = BigInt::from_i64(1);
    if n > 0 {
        round_exact(&p, &one, exp2)
    } else {
        round_exact(&one, &p, exp2)
    }
}

/// `x^y` for finite `x > 0`, `x != 1`, finite `y != 0`, correctly rounded except possibly in
/// near-halfway cases of non-integer exponents (below 2^-88 of an ulp).
pub(super) fn pow_positive(x: f64, y: f64) -> f64 {
    let integer = y == y.trunc() && y.abs() <= POWERING_LIMIT;
    let (r, rel_err) = if integer {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // |y| <= 1100.
        let s = powi(x, y.abs() as u64);
        let s = if y < 0.0 {
            Scaled::normalized(Dd::from(1.0).div(s.v), -s.e)
        } else {
            s
        };
        // At most 2 log2(1100) + 1 products and a quotient, each within 2^-104.
        (s, f64::from_bits(0x3970_0000_0000_0000)) // 2^-104 * 2^8 = 2^-96
    } else {
        let (l, k) = ln(x);
        let t = l.mul_f(y);
        if t.hi > 710.0 {
            return f64::INFINITY;
        }
        if t.hi < -746.0 {
            return 0.0;
        }
        // The logarithm's error (about 2^-103 of |k ln 2| + 1) grows by |y|; exp adds its own.
        let ulp_scale = y.abs() * (f64::from(k.abs()) + 1.0) + t.hi.abs() + 1.0;
        (exp(t), ulp_scale * f64::from_bits(0x3970_0000_0000_0000)) // * 2^-96
    };
    if let Some(v) = round_checked(r, rel_err) {
        return v;
    }
    if integer {
        #[allow(clippy::cast_possible_truncation)] // |y| <= 1100.
        return powi_exact(x, y as i64);
    }
    super::scalbn(r.v.hi, i32::try_from(r.e.clamp(-2200, 2200)).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::{pow_positive, powi_exact};

    #[test]
    #[allow(clippy::float_cmp, clippy::cast_precision_loss)]
    fn integer_powers_match_the_exact_rounding() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20_000 {
            let x = f64::from_bits(0x3FE0_0000_0000_0000 | (next() >> 12))
                * 2.0_f64.powi((next() % 40) as i32 - 20);
            let n = i64::try_from(next() % 121).unwrap_or(0) - 60;
            if n == 0 || x == 1.0 {
                continue;
            }
            assert_eq!(pow_positive(x, n as f64), powi_exact(x, n), "{x:e} ** {n}");
        }
    }
}
