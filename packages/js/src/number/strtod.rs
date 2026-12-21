//! Decimal string to the nearest double (round half to even), owned:
//!
//! 1. Clinger's fast path: up to 2^53 with a power of ten up to 10^22, where one correctly
//!    rounded multiplication or division is exact enough.
//! 2. Eisel–Lemire (Daniel Lemire, "Number Parsing at a Gigabyte per Second", 2021): a 128-bit
//!    product with a truncated power of five decides almost every other input.
//! 3. Otherwise an exact big-integer quotient, rounded once.

use super::tables::POWER_OF_FIVE_128;
use crate::bigint::BigInt;

const POW10: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

/// Digits beyond this many never change the rounding of a double (a halfway point has at most
/// 767 significant digits); the rest only matter as "something non-zero follows".
const MAX_DIGITS: usize = 800;

/// The parts of a decimal literal: significant digits (no leading or trailing zeros) and the
/// power of ten that scales them as an integer.
struct Parsed {
    digits: Vec<u8>,
    /// Whether non-zero digits beyond [`MAX_DIGITS`] were dropped.
    inexact: bool,
    exponent: i64,
}

/// Splits a decimal literal (`digits[.digits][e[+-]digits]`, at least one digit) into its
/// significant digits and exponent.
fn parse_parts(text: &[u8]) -> Parsed {
    let mut digits = Vec::new();
    let mut inexact = false;
    let mut point: i64 = 0;
    let mut seen_point = false;
    let mut i = 0;
    while i < text.len() {
        let c = text[i];
        match c {
            b'0'..=b'9' => {
                if digits.is_empty() && c == b'0' {
                    if seen_point {
                        point -= 1;
                    }
                } else {
                    if !seen_point {
                        point += 1;
                    }
                    if digits.len() < MAX_DIGITS {
                        digits.push(c - b'0');
                    } else if c != b'0' {
                        inexact = true;
                    }
                }
            }
            b'.' => seen_point = true,
            _ => break,
        }
        i += 1;
    }
    let exponent = if i < text.len() && (text[i] == b'e' || text[i] == b'E') {
        i += 1;
        let negative = text.get(i) == Some(&b'-');
        if matches!(text.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let mut e: i64 = 0;
        while let Some(&d) = text.get(i).filter(|d| d.is_ascii_digit()) {
            e = (e * 10 + i64::from(d - b'0')).min(1 << 40);
            i += 1;
        }
        if negative { -e } else { e }
    } else {
        0
    };
    while digits.last() == Some(&0) && !inexact {
        digits.pop();
    }
    let len = i64::try_from(digits.len()).unwrap_or(0);
    Parsed {
        digits,
        inexact,
        exponent: point + exponent - len,
    }
}

/// The nearest double to a decimal literal (`digits[.digits][e[+-]digits]`, at least one
/// digit, no sign).
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn parse(text: &[u8]) -> f64 {
    let p = parse_parts(text);
    if p.digits.is_empty() {
        return 0.0;
    }
    let len = i64::try_from(p.digits.len()).unwrap_or(i64::MAX);
    // The value is below 10^(len + exponent) and at least 10^(len + exponent - 1).
    let magnitude = len + p.exponent;
    if magnitude > 310 {
        return f64::INFINITY;
    }
    if magnitude < -330 {
        return 0.0;
    }
    let head = p.digits.len().min(19);
    let w = p.digits[..head]
        .iter()
        .fold(0_u64, |w, &d| w * 10 + u64::from(d));
    let truncated = p.digits.len() > 19 || p.inexact;
    let q = p.exponent + i64::try_from(p.digits.len() - head).unwrap_or(0);
    if !truncated && w < (1 << 53) {
        if (0..=22).contains(&q) {
            return w as f64 * POW10[usize::try_from(q).unwrap_or(0)];
        }
        if (-22..0).contains(&q) {
            return w as f64 / POW10[usize::try_from(-q).unwrap_or(0)];
        }
        if (23..=37).contains(&q) {
            // Move the excess power into the integer while it stays exact.
            let scaled = 10_u64
                .checked_pow(u32::try_from(q - 22).unwrap_or(u32::MAX))
                .and_then(|s| w.checked_mul(s))
                .filter(|&v| v < (1 << 53));
            if let Some(v) = scaled {
                return v as f64 * 1e22;
            }
        }
    }
    let q = i32::try_from(q).unwrap_or(i32::MAX);
    if let Some(v) = eisel_lemire(q, w) {
        if !truncated {
            return v;
        }
        // The digits after the first nineteen lie strictly between w and w + 1.
        if eisel_lemire(q, w + 1) == Some(v) {
            return v;
        }
    }
    exact(&p)
}

/// Eisel–Lemire: the double nearest `w * 10^q`, or `None` when the truncated product cannot
/// decide it.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]
fn eisel_lemire(q: i32, w: u64) -> Option<f64> {
    if w == 0 || q < -342 {
        return Some(0.0);
    }
    if q > 308 {
        return Some(f64::INFINITY);
    }
    let lz = w.leading_zeros();
    let w = w << lz;
    let row = &POWER_OF_FIVE_128[(q + 342) as usize];
    let first = u128::from(w) * u128::from(row[0]);
    let (mut hi, mut lo) = ((first >> 64) as u64, first as u64);
    // 52 explicit mantissa bits plus three for rounding.
    let mask = u64::MAX >> 55;
    if hi & mask == mask {
        let second = u128::from(w) * u128::from(row[1]);
        let second_hi = (second >> 64) as u64;
        lo = lo.wrapping_add(second_hi);
        if second_hi > lo {
            hi += 1;
        }
    }
    if lo == u64::MAX && !(-27..=55).contains(&q) {
        return None;
    }
    let upper = (hi >> 63) as u32;
    let mut mantissa = hi >> (upper + 64 - 52 - 3);
    let power = (((152_170 + 65_536) * q) >> 16) + 63;
    let mut power2 = power + upper as i32 - lz as i32 + 1023;
    if power2 <= 0 {
        if -power2 + 1 >= 64 {
            return Some(0.0);
        }
        mantissa >>= -power2 + 1;
        mantissa += mantissa & 1;
        mantissa >>= 1;
        power2 = i32::from(mantissa >= (1 << 52));
        return Some(f64::from_bits(mantissa | ((power2 as u64) << 52)));
    }
    if lo <= 1 && (-4..=23).contains(&q) && mantissa & 3 == 1 {
        // Exactly halfway between two doubles: round to even.
        if (mantissa << (upper + 64 - 52 - 3)) == hi {
            mantissa &= !1;
        }
    }
    mantissa += mantissa & 1;
    mantissa >>= 1;
    if mantissa >= (2 << 52) {
        mantissa = 1 << 52;
        power2 += 1;
    }
    mantissa &= !(1 << 52);
    if power2 >= 0x7FF {
        return Some(f64::INFINITY);
    }
    Some(f64::from_bits(mantissa | ((power2 as u64) << 52)))
}

/// The digits as one big integer (with a trailing 1 when non-zero digits were dropped, which
/// keeps the value strictly between its truncation and any halfway point).
fn digits_value(p: &Parsed) -> (BigInt, i64) {
    let mut text: String = p.digits.iter().map(|&d| char::from(b'0' + d)).collect();
    let mut exponent = p.exponent;
    if p.inexact {
        text.push('1');
        exponent -= 1;
    }
    (
        BigInt::parse_digits(&text, 10).unwrap_or_else(BigInt::zero),
        exponent,
    )
}

/// The top bits of `v` (at most 64) and how far they were shifted down, with whether any
/// dropped bit was set.
fn top_bits(v: &BigInt, keep: usize) -> (u64, i64, bool) {
    let len = v.bit_len();
    if len <= keep {
        let mag = v.magnitude();
        let limb = |i: usize| u64::from(mag.get(i).copied().unwrap_or(0));
        return (limb(0) | (limb(1) << 32), 0, false);
    }
    let shift = len - keep;
    let top = v.shr_floor(shift);
    let sticky = top.shl(shift).cmp_big(v).is_ne();
    let mag = top.magnitude();
    let limb = |i: usize| u64::from(mag.get(i).copied().unwrap_or(0));
    (
        limb(0) | (limb(1) << 32),
        i64::try_from(shift).unwrap_or(i64::MAX),
        sticky,
    )
}

/// The exact value, rounded once.
#[allow(clippy::many_single_char_names)] // Numerator, denominator, quotient and so on.
fn exact(p: &Parsed) -> f64 {
    let (n, e10) = digits_value(p);
    let ten = BigInt::from_u64(10);
    if e10 >= 0 {
        let v = n.mul(&ten.pow(e10.unsigned_abs()));
        let (m, shift, sticky) = top_bits(&v, 64);
        return round(m, shift, sticky);
    }
    // n / 10^-e10: scale the numerator so the quotient has 64 significant bits.
    let den = ten.pow(e10.unsigned_abs());
    let nb = i64::try_from(n.bit_len()).unwrap_or(0);
    let db = i64::try_from(den.bit_len()).unwrap_or(0);
    let mut k = 64 - (nb - db);
    loop {
        let (num, d) = if k >= 0 {
            (n.shl(usize::try_from(k).unwrap_or(0)), den.clone())
        } else {
            (n.clone(), den.shl(usize::try_from(-k).unwrap_or(0)))
        };
        let Some((quot, rem)) = num.divrem(&d) else {
            return f64::NAN;
        };
        let bits = quot.bit_len();
        if bits > 64 {
            k -= 1;
            continue;
        }
        if bits < 64 {
            k += 1;
            continue;
        }
        let (m, _, _) = top_bits(&quot, 64);
        return round(m, -k, !rem.is_zero());
    }
}

/// The double nearest `m * 2^shift`, where `sticky` says the exact value is a little more.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn round(m: u64, shift: i64, sticky: bool) -> f64 {
    if m == 0 {
        return 0.0;
    }
    let bits = i64::from(64 - m.leading_zeros());
    // The exponent of the leading bit.
    let lead = bits - 1 + shift;
    if lead > 1023 {
        return f64::INFINITY;
    }
    // Bits of precision available at this exponent (fewer for subnormals).
    let precision = if lead >= -1022 {
        53
    } else {
        53 - (-1022 - lead)
    };
    let drop = bits - precision;
    let (mut kept, mut scale) = if drop <= 0 {
        (m << (-drop), shift + drop)
    } else if drop >= 65 {
        (0, shift + drop)
    } else {
        let kept = if drop == 64 { 0 } else { m >> drop };
        let rem = if drop == 64 { m } else { m & ((1 << drop) - 1) };
        let half = 1_u64 << (drop - 1);
        let up = rem > half || (rem == half && (sticky || kept & 1 == 1));
        (kept + u64::from(up), shift + drop)
    };
    if kept == 0 {
        return 0.0;
    }
    if kept == 1 << 53 {
        kept >>= 1;
        scale += 1;
    }
    // kept < 2^53 is exact; scaling by a power of two is exact for a representable result.
    let v = kept as f64;
    let half = (scale / 2) as i32;
    let rest = (scale - i64::from(half)) as i32;
    v * pow2(half) * pow2(rest)
}

/// `2^e` for `-1022 <= e <= 1023` (beyond, the nearest bound; callers split larger scales).
#[allow(clippy::cast_sign_loss)]
fn pow2(e: i32) -> f64 {
    let e = e.clamp(-1022, 1023);
    f64::from_bits(((e + 1023) as u64) << 52)
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[track_caller]
    fn same(text: &str) {
        let want: f64 = text.parse().unwrap();
        let got = parse(text.as_bytes());
        assert_eq!(got.to_bits(), want.to_bits(), "{text}");
    }

    #[test]
    fn edge_cases() {
        for t in [
            "0",
            "0.0",
            "1",
            "1.5",
            ".5",
            "5.",
            "123456789012345678901234567890",
            "0.1",
            "0.30000000000000004",
            "9007199254740993",
            "9007199254740992.5",
            "1e23",
            "8.98846567431158e307",
            "1.7976931348623157e308",
            "1.7976931348623158e308",
            "1.7976931348623159e308",
            "1e309",
            "2.2250738585072014e-308",
            "2.2250738585072011e-308",
            "4.9406564584124654e-324",
            "2.4703282292062327e-324",
            "2.4703282292062328e-324",
            "1e-400",
            "7.2057594037927933e16",
            "3.4028236692093846346e38",
            "2.47032822920623272088284396434110686182529901307162382212792841250337753635104375932649918180817996189898282347722858865463328355177969898199387398005390939063150356595155702263922908583924491051844359318028499365361525003193704576782492193656236698636584807570015857692699037063119282795585513329278343384093519780155312465972635795746227664652728272200563740064854999770965994704540208281662262378573934507363390079677619305775067401763246736009689513405355374585166611342237666786041621596804619144672918403005300575308490487653917113865916462395249126236538818796362393732804238910186723484976682350898633885879256283027559956575244555072551893136908362547791869486679949683240497058210285131854513962138377228261454376934125320985913276672363281255e-324",
            "1000000000000000000000000000000000000000000000000000000000000",
            "0.000000000000000000000000000000000000000000000000000000000001",
            "1.00000000000000011102230246251565404236316680908203125",
            "1.00000000000000011102230246251565404236316680908203124",
            "1.00000000000000011102230246251565404236316680908203126",
        ] {
            same(t);
        }
        assert_eq!(parse(b"1e999999999999"), f64::INFINITY);
        assert_eq!(parse(b"1e-999999999999"), 0.0);
    }

    #[test]
    fn random_round_trips() {
        // A deterministic generator: every double's shortest and seventeen-digit forms, and
        // random long digit strings.
        let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for _ in 0..200_000 {
            let x = f64::from_bits(next() & 0x7FFF_FFFF_FFFF_FFFF);
            if !x.is_finite() {
                continue;
            }
            same(&format!("{x:e}"));
            same(&format!("{x:.17e}"));
            same(&format!("{x:.25e}"));
        }
        for _ in 0..20_000 {
            let len = 1 + next() % 40;
            let mut t: String = (0..len)
                .map(|_| char::from(b'0' + (next() % 10) as u8))
                .collect();
            let e = i64::try_from(next() % 700).unwrap() - 350;
            t = format!("{t}e{e}");
            same(&t);
        }
    }
}
