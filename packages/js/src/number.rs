//! Number conversions: `Number::toString`, `StringToNumber`, integer conversions and exact
//! decimal formatting for `toFixed` / `toExponential` / `toPrecision`.

use crate::bigint::BigInt;
use crate::unicode::{is_js_whitespace, is_line_terminator};

mod dtoa;
mod strtod;
// Generated data, kept as the generator writes it.
#[allow(clippy::unreadable_literal)]
#[rustfmt::skip]
mod tables;

/// Shortest round-trip decimal digits and the exponent `n` such that the value is
/// `0.d1d2... * 10^n`. `x` must be finite and positive.
fn shortest_digits(x: f64) -> (String, i32) {
    let d = dtoa::shortest(x);
    let digits = d.digits.to_string();
    let k = i32::try_from(digits.len()).unwrap_or(0);
    (digits, d.exponent + k)
}

/// Appends the decimal digits of `v`.
fn push_u64(out: &mut String, mut v: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + u8::try_from(v % 10).unwrap_or(0);
        v /= 10;
        if v == 0 {
            break;
        }
    }
    for &b in &buf[i..] {
        out.push(char::from(b));
    }
}

/// `Number::toString(x)` in radix 10.
#[must_use]
pub fn number_to_string(x: f64) -> String {
    let mut out = String::with_capacity(24);
    write_number(&mut out, x);
    out
}

/// Appends `Number::toString(x)` in radix 10 to `out`.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::many_single_char_names // The spec's `k`, `n`, `e`, `d`.
)]
pub fn write_number(out: &mut String, x: f64) {
    if x.is_nan() {
        out.push_str("NaN");
        return;
    }
    if x == 0.0 {
        out.push('0');
        return;
    }
    if x.is_infinite() {
        out.push_str(if x > 0.0 { "Infinity" } else { "-Infinity" });
        return;
    }
    let x = if x < 0.0 {
        out.push('-');
        -x
    } else {
        x
    };
    // Integers below 2^53 are their own shortest digits.
    if x < 9_007_199_254_740_992.0 && x.fract() == 0.0 {
        push_u64(out, x as u64);
        return;
    }
    let d = dtoa::shortest(x);
    let mut buf = [0u8; 20];
    let mut start = buf.len();
    let mut v = d.digits;
    loop {
        start -= 1;
        buf[start] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    let digits = &buf[start..];
    let k = digits.len() as i32;
    let n = d.exponent + k;
    let push = |out: &mut String, bytes: &[u8]| {
        for &b in bytes {
            out.push(char::from(b));
        }
    };
    if k <= n && n <= 21 {
        push(out, digits);
        for _ in 0..n - k {
            out.push('0');
        }
    } else if 0 < n && n <= 21 {
        let n = n as usize;
        push(out, &digits[..n]);
        out.push('.');
        push(out, &digits[n..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        for _ in 0..-n {
            out.push('0');
        }
        push(out, digits);
    } else {
        let e = n - 1;
        push(out, &digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            push(out, &digits[1..]);
        }
        out.push('e');
        out.push(if e >= 0 { '+' } else { '-' });
        push_u64(out, u64::from(e.unsigned_abs()));
    }
}

fn next_up(x: f64) -> f64 {
    if x.is_nan() || x == f64::INFINITY {
        return x;
    }
    if x == 0.0 {
        return f64::from_bits(1);
    }
    let bits = x.to_bits();
    if x > 0.0 {
        f64::from_bits(bits + 1)
    } else {
        f64::from_bits(bits - 1)
    }
}

/// `Number.prototype.toString(radix)` for radix other than 10.
#[allow(clippy::float_cmp)] // Exact IEEE comparisons are what the spec requires.
#[must_use]
pub fn number_to_string_radix(x: f64, radix: u32) -> String {
    if radix == 10 || !x.is_finite() || x == 0.0 {
        return number_to_string(x);
    }
    let neg = x < 0.0;
    let x = x.abs();
    let int_part = x.floor();
    let mut fraction = x - int_part;
    let mut delta = (0.5 * (next_up(x) - x)).max(next_up(0.0));
    let mut frac_digits: Vec<u32> = Vec::new();
    let mut int_big = BigInt::from_f64(int_part);
    if fraction >= delta {
        loop {
            fraction *= f64::from(radix);
            delta *= f64::from(radix);
            let digit = fraction.floor();
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let d = digit as u32;
            frac_digits.push(d);
            fraction -= digit;
            if (fraction > 0.5 || (fraction == 0.5 && d & 1 == 1)) && fraction + delta > 1.0 {
                // Round up, propagating carries.
                loop {
                    match frac_digits.pop() {
                        None => {
                            int_big = int_big.add(&BigInt::from_i64(1));
                            break;
                        }
                        Some(d) if d + 1 < radix => {
                            frac_digits.push(d + 1);
                            break;
                        }
                        Some(_) => {}
                    }
                }
                break;
            }
            if fraction < delta {
                break;
            }
        }
    }
    let mut s = String::new();
    if neg {
        s.push('-');
    }
    s.push_str(&int_big.to_string_radix(radix));
    if !frac_digits.is_empty() {
        s.push('.');
        for d in frac_digits {
            s.push(std::char::from_digit(d, radix).unwrap_or('0'));
        }
    }
    s
}

fn is_str_whitespace(c: u16) -> bool {
    is_js_whitespace(u32::from(c)) || is_line_terminator(u32::from(c))
}

/// Trims `StrWhiteSpaceChar` from both ends.
#[must_use]
pub fn trim_whitespace(u: &[u16]) -> &[u16] {
    let start = u
        .iter()
        .position(|&c| !is_str_whitespace(c))
        .unwrap_or(u.len());
    let end = u
        .iter()
        .rposition(|&c| !is_str_whitespace(c))
        .map_or(start, |e| e + 1);
    &u[start..end]
}

/// Trims leading whitespace only.
#[must_use]
pub fn trim_start_whitespace(u: &[u16]) -> &[u16] {
    let start = u
        .iter()
        .position(|&c| !is_str_whitespace(c))
        .unwrap_or(u.len());
    &u[start..]
}

/// Trims trailing whitespace only.
#[must_use]
pub fn trim_end_whitespace(u: &[u16]) -> &[u16] {
    let end = u
        .iter()
        .rposition(|&c| !is_str_whitespace(c))
        .map_or(0, |e| e + 1);
    &u[..end]
}

/// Validates `StrDecimalLiteral` without sign and returns its length in units.
const fn decimal_literal_len(s: &[u8]) -> usize {
    let mut i = 0;
    let int_start = i;
    while i < s.len() && s[i].is_ascii_digit() {
        i += 1;
    }
    let mut any = i > int_start;
    if i < s.len() && s[i] == b'.' {
        i += 1;
        let f = i;
        while i < s.len() && s[i].is_ascii_digit() {
            i += 1;
        }
        any |= i > f;
    }
    if !any {
        return 0;
    }
    if i < s.len() && (s[i] == b'e' || s[i] == b'E') {
        let mut j = i + 1;
        if j < s.len() && (s[j] == b'+' || s[j] == b'-') {
            j += 1;
        }
        let d = j;
        while j < s.len() && s[j].is_ascii_digit() {
            j += 1;
        }
        if j > d {
            i = j;
        }
    }
    i
}

/// `StringToNumber`.
#[must_use]
pub fn string_to_number(units: &[u16]) -> f64 {
    let t = trim_whitespace(units);
    if t.is_empty() {
        return 0.0;
    }
    if t.iter().any(|&c| c > 0x7F) {
        return f64::NAN;
    }
    let s: Vec<u8> = t.iter().map(|&c| u8::try_from(c).unwrap_or(0)).collect();
    if s.len() > 2 && s[0] == b'0' {
        let radix = match s[1] {
            b'x' | b'X' => 16,
            b'o' | b'O' => 8,
            b'b' | b'B' => 2,
            _ => 0,
        };
        if radix != 0 {
            let digits = std::str::from_utf8(&s[2..]).unwrap_or("");
            if digits.chars().all(|c| c.is_digit(radix)) {
                return crate::lexer::radix_to_f64(digits, radix);
            }
            return f64::NAN;
        }
    }
    let (sign, body) = match s[0] {
        b'+' => (1.0, &s[1..]),
        b'-' => (-1.0, &s[1..]),
        _ => (1.0, &s[..]),
    };
    if body == b"Infinity" {
        return sign * f64::INFINITY;
    }
    let n = decimal_literal_len(body);
    if n == 0 || n != body.len() {
        return f64::NAN;
    }
    let text = std::str::from_utf8(body).unwrap_or("");
    sign * parse_decimal(text)
}

/// Parses a validated decimal literal (digits, optional fraction and exponent).
#[must_use]
pub fn parse_decimal(text: &str) -> f64 {
    strtod::parse(text.as_bytes())
}

/// `ToIntegerOrInfinity` on a number.
#[must_use]
pub fn to_integer_or_infinity(x: f64) -> f64 {
    if x.is_nan() {
        return 0.0;
    }
    let t = x.trunc();
    if t == 0.0 { 0.0 } else { t }
}

/// `ToUint32`.
#[must_use]
pub fn to_uint32(x: f64) -> u32 {
    if !x.is_finite() {
        return 0;
    }
    let t = x.trunc();
    let m = t.rem_euclid(4_294_967_296.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let r = m as u32;
    r
}

/// `ToInt32`.
#[must_use]
pub const fn to_int32_from_u32(u: u32) -> i32 {
    u.cast_signed()
}

/// `ToInt32`.
#[must_use]
#[inline]
pub fn to_int32(x: f64) -> i32 {
    // Truncation then wrapping modulo 2^32, exact while the truncated value fits in an i64
    // (NaN converts to 0).
    if x.abs() < 9_223_372_036_854_775_808.0 || x.is_nan() {
        #[allow(clippy::cast_possible_truncation)]
        let r = x as i64 as i32;
        return r;
    }
    to_int32_from_u32(to_uint32(x))
}

/// `ToUint16`.
#[must_use]
pub fn to_uint16(x: f64) -> u16 {
    u16::try_from(to_uint32(x) & 0xFFFF).unwrap_or(0)
}

/// Exact `x * 10^k` rounded half up, for finite `x >= 0`.
fn round_scaled(x: f64, k: i32) -> BigInt {
    let bits = x.to_bits();
    let exp = i64::try_from((bits >> 52) & 0x7FF).unwrap_or(0);
    let frac = bits & ((1 << 52) - 1);
    let (mant, e) = if exp == 0 {
        (frac, -1074i64)
    } else {
        (frac | (1 << 52), exp - 1075)
    };
    let ten = BigInt::from_i64(10);
    let mut num = BigInt::from_u64(mant);
    let mut den = BigInt::from_i64(1);
    if e >= 0 {
        num = num.shl(usize::try_from(e).unwrap_or(0));
    } else {
        den = den.shl(usize::try_from(-e).unwrap_or(0));
    }
    if k >= 0 {
        num = num.mul(&ten.pow(u64::from(k.unsigned_abs())));
    } else {
        den = den.mul(&ten.pow(u64::from(k.unsigned_abs())));
    }
    let two = BigInt::from_i64(2);
    let n2 = num.mul(&two).add(&den);
    let d2 = den.mul(&two);
    n2.divrem(&d2).map_or_else(BigInt::zero, |(q, _)| q)
}

/// An estimate of `floor(log10(x))` for finite `x > 0` (callers correct it by one exactly).
fn decimal_exponent(x: f64) -> i32 {
    shortest_digits(x).1 - 1
}

/// `Number.prototype.toFixed` digits for finite `|x| < 1e21`, `f` in 0..=100.
#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
#[must_use]
pub fn to_fixed(x: f64, f: u32) -> String {
    let neg = x < 0.0;
    let n = round_scaled(x.abs(), i32::try_from(f).unwrap_or(0));
    let mut m = n.to_string_radix(10);
    let f = f as usize;
    if f != 0 {
        if m.len() <= f {
            m = format!("{}{m}", "0".repeat(f + 1 - m.len()));
        }
        let k = m.len();
        m = format!("{}.{}", &m[..k - f], &m[k - f..]);
    }
    if neg && x != 0.0 { format!("-{m}") } else { m }
}

/// Digits `n` (exactly `p` of them) and exponent `e` with `n * 10^(e - p + 1)` closest to `x`,
/// ties to the larger `n`, for finite `x > 0`.
fn precision_digits(x: f64, p: u32) -> (String, i32) {
    let p = i32::try_from(p).unwrap_or(1);
    let mut e = decimal_exponent(x);
    let mut n = round_scaled(x, p - 1 - e);
    let limit = BigInt::from_i64(10).pow(u64::from(p.unsigned_abs()));
    if n.cmp_big(&limit) != std::cmp::Ordering::Less {
        e += 1;
        n = round_scaled(x, p - 1 - e);
    }
    let lower = BigInt::from_i64(10).pow(u64::from((p - 1).unsigned_abs()));
    match n.cmp_big(&lower) {
        std::cmp::Ordering::Less => {
            e -= 1;
            n = round_scaled(x, p - 1 - e);
        }
        std::cmp::Ordering::Equal => {
            // `x` rounded up to the power of ten `10^e`: when `x` is below it, the grid one
            // decade finer may hold a closer `p`-digit value (`9.99..9e(e-1)`).
            let finer = round_scaled(x, p - e);
            if finer.cmp_big(&limit) == std::cmp::Ordering::Less {
                e -= 1;
                n = finer;
            }
        }
        std::cmp::Ordering::Greater => {}
    }
    (n.to_string_radix(10), e)
}

/// `Number.prototype.toExponential` for finite `x`; `None` fraction digits means "as many as
/// necessary".
#[must_use]
pub fn to_exponential(x: f64, f: Option<u32>) -> String {
    let neg = x < 0.0;
    let x = x.abs();
    let (digits, e) = if x == 0.0 {
        ("0".repeat(f.unwrap_or(0) as usize + 1), 0)
    } else if let Some(f) = f {
        precision_digits(x, f + 1)
    } else {
        let (d, n) = shortest_digits(x);
        (d, n - 1)
    };
    let mut s = String::new();
    if neg {
        s.push('-');
    }
    s.push_str(&digits[..1]);
    if digits.len() > 1 {
        s.push('.');
        s.push_str(&digits[1..]);
    }
    s.push('e');
    s.push(if e >= 0 { '+' } else { '-' });
    s.push_str(&e.abs().to_string());
    s
}

/// `Number.prototype.toPrecision` for finite `x`, `p` in 1..=100.
#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
#[must_use]
pub fn to_precision(x: f64, p: u32) -> String {
    let neg = x < 0.0;
    let x = x.abs();
    let (digits, e) = if x == 0.0 {
        ("0".repeat(p as usize), 0)
    } else {
        precision_digits(x, p)
    };
    let pi = i32::try_from(p).unwrap_or(1);
    let mut s = String::new();
    if neg {
        s.push('-');
    }
    if e < -6 || e >= pi {
        s.push_str(&digits[..1]);
        if p > 1 {
            s.push('.');
            s.push_str(&digits[1..]);
        }
        s.push('e');
        s.push(if e >= 0 { '+' } else { '-' });
        s.push_str(&e.abs().to_string());
        return s;
    }
    if e == pi - 1 {
        s.push_str(&digits);
    } else if e >= 0 {
        let k = usize::try_from(e + 1).unwrap_or(0);
        s.push_str(&digits[..k]);
        s.push('.');
        s.push_str(&digits[k..]);
    } else {
        s.push_str("0.");
        s.push_str(&"0".repeat(usize::try_from(-(e + 1)).unwrap_or(0)));
        s.push_str(&digits);
    }
    s
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;

    fn u(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn to_string() {
        assert_eq!(number_to_string(1.0), "1");
        assert_eq!(number_to_string(-0.0), "0");
        assert_eq!(number_to_string(0.1), "0.1");
        assert_eq!(number_to_string(1e21), "1e+21");
        assert_eq!(number_to_string(1e-7), "1e-7");
        assert_eq!(number_to_string(123.456), "123.456");
        assert_eq!(number_to_string(1.5e-6), "0.0000015");
        assert_eq!(number_to_string(2f64.powi(53)), "9007199254740992");
        assert_eq!(
            number_to_string(1.797_693_134_862_315_7e308),
            "1.7976931348623157e+308"
        );
        assert_eq!(number_to_string_radix(255.0, 16), "ff");
        assert_eq!(number_to_string_radix(0.5, 2), "0.1");
        assert_eq!(number_to_string_radix(-10.25, 2), "-1010.01");
    }

    #[test]
    fn from_string() {
        assert_eq!(string_to_number(&u("  12  ")), 12.0);
        assert_eq!(string_to_number(&u("0x1f")), 31.0);
        assert_eq!(string_to_number(&u("-Infinity")), f64::NEG_INFINITY);
        assert_eq!(string_to_number(&u(".5")), 0.5);
        assert_eq!(string_to_number(&u("5.")), 5.0);
        assert_eq!(string_to_number(&u("")), 0.0);
        assert!(string_to_number(&u("1_0")).is_nan());
        assert!(string_to_number(&u("-0x10")).is_nan());
        assert!(string_to_number(&u("infinity")).is_nan());
    }

    #[test]
    fn conversions() {
        assert_eq!(to_int32(4_294_967_295.0), -1);
        assert_eq!(to_uint32(-1.0), 4_294_967_295);
        assert_eq!(to_int32(f64::NAN), 0);
    }

    #[test]
    fn exact_formatting() {
        assert_eq!(to_fixed(1.005, 2), "1.00");
        assert_eq!(to_fixed(1.45, 1), "1.4");
        assert_eq!(to_fixed(0.5, 0), "1");
        assert_eq!(
            to_fixed(1_000_000_000_000_000_128.0, 0),
            "1000000000000000128"
        );
        assert_eq!(to_fixed(0.000_001, 2), "0.00");
        assert_eq!(to_exponential(123_456.0, Some(2)), "1.23e+5");
        assert_eq!(to_exponential(0.00015, None), "1.5e-4");
        assert_eq!(to_precision(123.456, 4), "123.5");
        assert_eq!(to_precision(0.000_123, 2), "0.00012");
        assert_eq!(to_precision(1e21, 3), "1.00e+21");
        assert_eq!(to_precision(99.99, 2), "1.0e+2");
    }
}
