//! Exact decimal values for `Intl.NumberFormat` and `Intl.PluralRules`.
//!
//! The mathematical value of a double, a `BigInt` or a numeric string, and ECMA-402 rounding (`ToRawPrecision`,
//! `ToRawFixed`, rounding modes and increments) on it.

use std::cmp::Ordering;

use crate::bigint::BigInt;

/// An Intl mathematical value.
#[derive(Debug, Clone)]
pub enum Num {
    /// Not a number.
    NaN,
    /// An infinity (negative when `true`).
    Inf(bool),
    /// `±n × 10^exp` with `n` non-negative.
    Finite {
        /// Negative (including -0).
        neg: bool,
        /// The coefficient.
        n: BigInt,
        /// The decimal exponent.
        exp: i32,
    },
}

fn ten() -> BigInt {
    BigInt::from_u64(10)
}

fn pow10(e: u32) -> BigInt {
    ten().pow(u64::from(e))
}

impl Num {
    /// The exact value of a double.
    #[must_use]
    pub fn from_f64(x: f64) -> Self {
        if x.is_nan() {
            return Self::NaN;
        }
        if x.is_infinite() {
            return Self::Inf(x < 0.0);
        }
        let neg = x.is_sign_negative();
        let bits = x.abs().to_bits();
        let be = i32::try_from((bits >> 52) & 0x7ff).unwrap_or(0);
        let frac = bits & ((1u64 << 52) - 1);
        let (m, e) = if be == 0 {
            (frac, -1074)
        } else {
            (frac | (1u64 << 52), be - 1075)
        };
        let mb = BigInt::from_u64(m);
        if e >= 0 {
            Self::Finite {
                neg,
                n: mb.shl(e.unsigned_abs() as usize),
                exp: 0,
            }
        } else {
            // m × 2^e = m × 5^-e × 10^e.
            let five = BigInt::from_u64(5).pow(u64::from(e.unsigned_abs()));
            Self::Finite {
                neg,
                n: mb.mul(&five),
                exp: e,
            }
        }
    }

    /// The value of a `BigInt`.
    #[must_use]
    pub fn from_bigint(b: &BigInt) -> Self {
        Self::Finite {
            neg: b.is_negative(),
            n: b.abs(),
            exp: 0,
        }
    }

    /// Parses a `StringNumericLiteral` exactly (`None` when it is not one, which means NaN).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let t = s.trim_matches(|c: char| {
            crate::unicode::is_js_whitespace(c as u32)
                || crate::unicode::is_line_terminator(c as u32)
        });
        if t.is_empty() {
            return Some(Self::Finite {
                neg: false,
                n: BigInt::from_u64(0),
                exp: 0,
            });
        }
        for (p, radix) in [
            ("0x", 16),
            ("0X", 16),
            ("0o", 8),
            ("0O", 8),
            ("0b", 2),
            ("0B", 2),
        ] {
            if let Some(d) = t.strip_prefix(p) {
                if d.is_empty() || !d.chars().all(|c| c.is_digit(radix)) {
                    return None;
                }
                if crate::bigint::too_long(d, radix) {
                    return Some(Self::Inf(false));
                }
                return Some(Self::from_bigint(&BigInt::parse_digits(d, radix)?));
            }
        }
        let (neg, body) = match t.as_bytes()[0] {
            b'-' => (true, &t[1..]),
            b'+' => (false, &t[1..]),
            _ => (false, t),
        };
        if body == "Infinity" {
            return Some(Self::Inf(neg));
        }
        let (mant, e) = body
            .find(['e', 'E'])
            .map_or((body, None), |i| (&body[..i], Some(&body[i + 1..])));
        let (int, frac) = mant.split_once('.').unwrap_or((mant, ""));
        if (int.is_empty() && frac.is_empty())
            || !int.bytes().all(|b| b.is_ascii_digit())
            || !frac.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let mut exp: i64 = -i64::try_from(frac.len()).unwrap_or(i64::MAX / 4);
        if let Some(e) = e {
            let (en, ed) = match e.as_bytes().first() {
                Some(b'-') => (true, &e[1..]),
                Some(b'+') => (false, &e[1..]),
                _ => (false, e),
            };
            if ed.is_empty() || !ed.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let v: i64 = ed.parse().unwrap_or(i64::MAX / 4).min(1 << 40);
            exp += if en { -v } else { v };
        }
        let digits = format!("{int}{frac}");
        let digits = digits.trim_start_matches('0');
        if crate::bigint::too_long(digits, 10) {
            return Some(Self::Inf(neg));
        }
        let n = if digits.is_empty() {
            BigInt::from_u64(0)
        } else {
            BigInt::parse_digits(digits, 10)?
        };
        // Out of any representable range: still exact enough for formatting.
        let exp = i32::try_from(exp.clamp(-100_000, 100_000)).unwrap_or(0);
        Some(Self::Finite { neg, n, exp })
    }

    /// Whether the value is negative (including -0 and -∞).
    #[must_use]
    pub const fn is_negative(&self) -> bool {
        matches!(self, Self::Inf(true) | Self::Finite { neg: true, .. })
    }

    /// Whether the value is zero.
    #[must_use]
    pub const fn is_zero(&self) -> bool {
        matches!(self, Self::Finite { n, .. } if n.is_zero())
    }

    /// The negated value.
    #[must_use]
    pub fn negate(&self) -> Self {
        match self {
            Self::NaN => Self::NaN,
            Self::Inf(n) => Self::Inf(!n),
            Self::Finite { neg, n, exp } => Self::Finite {
                neg: !neg,
                n: n.clone(),
                exp: *exp,
            },
        }
    }

    /// The (decimal digits, exponent) of the magnitude: value = digits × 10^exp, with no
    /// trailing zeros in `digits` ("0" for zero).
    #[must_use]
    pub fn digits(&self) -> (String, i32) {
        let Self::Finite { n, exp, .. } = self else {
            return ("0".into(), 0);
        };
        if n.is_zero() {
            return ("0".into(), 0);
        }
        let s = n.to_string_radix(10);
        let t = s.trim_end_matches('0');
        let exp = exp + i32::try_from(s.len() - t.len()).unwrap_or(0);
        (t.to_string(), exp)
    }

    /// `floor(log10(|x|))` for a non-zero finite value.
    #[must_use]
    pub fn magnitude(&self) -> i32 {
        let (d, e) = self.digits();
        e + i32::try_from(d.len()).unwrap_or(0) - 1
    }

    /// Multiplies by 10^k.
    #[must_use]
    pub fn scale(&self, k: i32) -> Self {
        match self {
            Self::Finite { neg, n, exp } => Self::Finite {
                neg: *neg,
                n: n.clone(),
                exp: exp + k,
            },
            other => other.clone(),
        }
    }

    /// Compares two finite or infinite values (NaN is unordered).
    #[must_use]
    #[allow(clippy::many_single_char_names)] // Two values' signs, coefficients, exponents.
    pub fn compare(&self, o: &Self) -> Option<Ordering> {
        type Key = (i8, Option<(bool, BigInt, i32)>);
        let key = |v: &Self| -> Option<Key> {
            match v {
                Self::NaN => None,
                Self::Inf(true) => Some((-1, None)),
                Self::Inf(false) => Some((1, None)),
                Self::Finite { neg, n, exp } => Some((0, Some((*neg, n.clone(), *exp)))),
            }
        };
        let (a, b) = (key(self)?, key(o)?);
        if a.0 != b.0 {
            return Some(a.0.cmp(&b.0));
        }
        let (Some((an, ac, ae)), Some((bn, bc, be))) = (a.1, b.1) else {
            return Some(Ordering::Equal);
        };
        let sa = if ac.is_zero() {
            0
        } else if an {
            -1
        } else {
            1
        };
        let sb = if bc.is_zero() {
            0
        } else if bn {
            -1
        } else {
            1
        };
        if sa != sb || sa == 0 {
            return Some(sa.cmp(&sb));
        }
        let m = ae.min(be);
        let x = ac.mul(&pow10((ae - m).unsigned_abs()));
        let y = bc.mul(&pow10((be - m).unsigned_abs()));
        let c = x.cmp_big(&y);
        Some(if sa < 0 { c.reverse() } else { c })
    }
}

/// A rounding mode (`roundingMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundingMode {
    /// Toward +∞.
    Ceil,
    /// Toward -∞.
    Floor,
    /// Away from zero.
    Expand,
    /// Toward zero.
    Trunc,
    /// Ties toward +∞.
    HalfCeil,
    /// Ties toward -∞.
    HalfFloor,
    /// Ties away from zero (the default).
    HalfExpand,
    /// Ties toward zero.
    HalfTrunc,
    /// Ties to even.
    HalfEven,
}

impl RoundingMode {
    /// Parses the option value.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "ceil" => Self::Ceil,
            "floor" => Self::Floor,
            "expand" => Self::Expand,
            "trunc" => Self::Trunc,
            "halfCeil" => Self::HalfCeil,
            "halfFloor" => Self::HalfFloor,
            "halfExpand" => Self::HalfExpand,
            "halfTrunc" => Self::HalfTrunc,
            "halfEven" => Self::HalfEven,
            _ => return None,
        })
    }

    /// The option value.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ceil => "ceil",
            Self::Floor => "floor",
            Self::Expand => "expand",
            Self::Trunc => "trunc",
            Self::HalfCeil => "halfCeil",
            Self::HalfFloor => "halfFloor",
            Self::HalfExpand => "halfExpand",
            Self::HalfTrunc => "halfTrunc",
            Self::HalfEven => "halfEven",
        }
    }

    /// (round up on any remainder?, on a tie?) for a magnitude, given the sign.
    const fn unsigned(self, negative: bool) -> Unsigned {
        match (self, negative) {
            (Self::Ceil, false) | (Self::Floor, true) | (Self::Expand, _) => Unsigned::Infinity,
            (Self::Ceil, true) | (Self::Floor, false) | (Self::Trunc, _) => Unsigned::Zero,
            (Self::HalfCeil, false) | (Self::HalfFloor, true) | (Self::HalfExpand, _) => {
                Unsigned::HalfInfinity
            }
            (Self::HalfCeil, true) | (Self::HalfFloor, false) | (Self::HalfTrunc, _) => {
                Unsigned::HalfZero
            }
            (Self::HalfEven, _) => Unsigned::HalfEven,
        }
    }
}

#[derive(Clone, Copy)]
enum Unsigned {
    Infinity,
    Zero,
    HalfInfinity,
    HalfZero,
    HalfEven,
}

/// A rounded magnitude: the integer `q` of units `increment × 10^pos`.
#[derive(Debug, Clone)]
pub struct Rounded {
    /// Digits of the magnitude (no sign), possibly with trailing zeros.
    pub n: BigInt,
    /// Their exponent.
    pub exp: i32,
}

impl Rounded {
    /// (integer digits, fraction digits) with at least `min_frac` fraction digits (trailing
    /// zeros past it are dropped).
    #[must_use]
    pub fn split(&self, min_frac: u32, max_frac: Option<u32>) -> (String, String) {
        let s = self.n.to_string_radix(10);
        let (int, mut frac) = if self.exp >= 0 {
            let mut s = s;
            if s != "0" {
                s.push_str(&"0".repeat(self.exp.unsigned_abs() as usize));
            }
            (s, String::new())
        } else {
            let f = self.exp.unsigned_abs() as usize;
            let s = format!("{s:0>width$}", width = f + 1);
            let (a, b) = s.split_at(s.len() - f);
            (a.to_string(), b.to_string())
        };
        let min = min_frac as usize;
        while frac.len() > min && frac.ends_with('0') {
            frac.pop();
        }
        if let Some(m) = max_frac {
            frac.truncate(m as usize);
        }
        while frac.len() < min {
            frac.push('0');
        }
        (int, frac)
    }

    /// Whether the rounded value is zero.
    #[must_use]
    pub const fn is_zero(&self) -> bool {
        self.n.is_zero()
    }

    /// The number of significant digits (trailing zeros not counted).
    #[must_use]
    pub fn magnitude(&self) -> i32 {
        if self.n.is_zero() {
            return 0;
        }
        let s = self.n.to_string_radix(10);
        self.exp + i32::try_from(s.len()).unwrap_or(0) - 1
    }
}

/// Rounds the magnitude of `x` to a multiple of `increment × 10^pos`.
#[must_use]
#[allow(clippy::many_single_char_names)] // The spec's n, q, r, m.
pub fn round_at(x: &Num, pos: i32, increment: u32, mode: RoundingMode) -> Rounded {
    let Num::Finite { neg, n, exp } = x else {
        return Rounded {
            n: BigInt::from_u64(0),
            exp: 0,
        };
    };
    let m = (*exp).min(pos);
    let a = n.mul(&pow10((exp - m).unsigned_abs()));
    let unit = BigInt::from_u64(u64::from(increment)).mul(&pow10((pos - m).unsigned_abs()));
    let (q, r) = a
        .divrem(&unit)
        .unwrap_or_else(|| (BigInt::from_u64(0), BigInt::from_u64(0)));
    let up = if r.is_zero() {
        false
    } else {
        let twice = r.shl(1);
        let half = twice.cmp_big(&unit);
        match mode.unsigned(*neg) {
            Unsigned::Infinity => true,
            Unsigned::Zero => false,
            Unsigned::HalfInfinity => half != Ordering::Less,
            Unsigned::HalfZero => half == Ordering::Greater,
            Unsigned::HalfEven => {
                half == Ordering::Greater
                    || (half == Ordering::Equal
                        && !q
                            .divrem(&BigInt::from_u64(2))
                            .is_some_and(|(_, r)| r.is_zero()))
            }
        }
    };
    let q = if up { q.add(&BigInt::from_u64(1)) } else { q };
    Rounded {
        n: q.mul(&BigInt::from_u64(u64::from(increment))),
        exp: pos,
    }
}

/// `ToRawPrecision`: rounded to `max` significant digits (the caller strips zeros to `min`).
/// Returns the rounded value and its magnitude after rounding.
#[must_use]
pub fn to_precision(x: &Num, max: u32, mode: RoundingMode) -> Rounded {
    if x.is_zero() {
        return Rounded {
            n: BigInt::from_u64(0),
            exp: 0,
        };
    }
    let e = x.magnitude();
    let pos = e - i32::try_from(max).unwrap_or(21) + 1;
    round_at(x, pos, 1, mode)
}

/// `ToRawFixed`: rounded to `max` fraction digits with an increment.
#[must_use]
pub fn to_fixed(x: &Num, max: u32, increment: u32, mode: RoundingMode) -> Rounded {
    round_at(x, -i32::try_from(max).unwrap_or(100), increment, mode)
}

#[cfg(test)]
mod tests {
    use super::{Num, RoundingMode, to_fixed, to_precision};

    #[test]
    fn exact_doubles_and_rounding() {
        let x = Num::from_f64(1.005);
        // 1.005 is 1.00499999999999989... so it rounds down.
        assert_eq!(
            to_fixed(&x, 2, 1, RoundingMode::HalfExpand).split(0, None),
            ("1".into(), String::new())
        );
        let y = Num::parse("1.005").unwrap();
        assert_eq!(
            to_fixed(&y, 2, 1, RoundingMode::HalfExpand).split(2, None),
            ("1".into(), "01".into())
        );
        let z = Num::from_f64(123_456.0);
        assert_eq!(
            to_precision(&z, 2, RoundingMode::HalfExpand).split(0, None),
            ("120000".into(), String::new())
        );
        let w = Num::from_f64(2.5);
        assert_eq!(
            to_fixed(&w, 0, 1, RoundingMode::HalfEven).split(0, None).0,
            "2"
        );
        assert_eq!(
            to_fixed(&Num::from_f64(-2.5), 0, 1, RoundingMode::HalfCeil)
                .split(0, None)
                .0,
            "2"
        );
        assert_eq!(
            to_fixed(&Num::from_f64(1.23), 1, 5, RoundingMode::HalfExpand).split(1, None),
            ("1".into(), "0".into())
        );
        assert_eq!(
            to_fixed(&Num::from_f64(1.27), 1, 5, RoundingMode::HalfExpand).split(1, None),
            ("1".into(), "5".into())
        );
    }
}
