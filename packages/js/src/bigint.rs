//! Arbitrary-precision integers for `BigInt` and exact number formatting.

use std::cmp::Ordering;

/// A signed arbitrary-precision integer (sign and little-endian 32-bit magnitude).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct BigInt {
    neg: bool,
    mag: Vec<u32>,
}

fn trim(v: &mut Vec<u32>) {
    while v.last() == Some(&0) {
        v.pop();
    }
}

fn cmp_mag(a: &[u32], b: &[u32]) -> Ordering {
    if a.len() != b.len() {
        return a.len().cmp(&b.len());
    }
    for i in (0..a.len()).rev() {
        match a[i].cmp(&b[i]) {
            Ordering::Equal => {}
            o => return o,
        }
    }
    Ordering::Equal
}

fn add_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().max(b.len()) + 1);
    let mut carry = 0u64;
    for i in 0..a.len().max(b.len()) {
        let s = u64::from(*a.get(i).unwrap_or(&0)) + u64::from(*b.get(i).unwrap_or(&0)) + carry;
        out.push(low32(s));
        carry = s >> 32;
    }
    if carry != 0 {
        out.push(low32(carry));
    }
    out
}

/// `a - b` where `|a| >= |b|`.
fn sub_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len());
    let mut borrow = 0i64;
    for (i, &ai) in a.iter().enumerate() {
        let mut d = i64::from(ai) - i64::from(*b.get(i).unwrap_or(&0)) - borrow;
        if d < 0 {
            d += 1 << 32;
            borrow = 1;
        } else {
            borrow = 0;
        }
        out.push(u32::try_from(d).unwrap_or(0));
    }
    trim(&mut out);
    out
}

/// The most bits a script's `BigInt` has: operations past it throw a `RangeError`.
///
/// Other engines have such a limit too (`JavaScriptCore` and `QuickJS` this one). The slowest
/// operations on values this long take about a second, and nothing can interrupt them.
pub const MAX_BITS: usize = 1 << 20;

/// Whether `digits` (in `radix`, 2..=36) are certainly more than [`MAX_BITS`] long.
#[must_use]
pub fn too_long(digits: &str, radix: u32) -> bool {
    // Each digit after the first is at least this many bits.
    let least = radix.ilog2() as usize;
    digits.len() > MAX_BITS / least + 1
        && digits.trim_start_matches('0').len() > MAX_BITS / least + 1
}

const fn low32(v: u64) -> u32 {
    (v & 0xFFFF_FFFF) as u32
}

fn mul_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0u32; a.len() + b.len()];
    for (i, &x) in a.iter().enumerate() {
        let mut carry = 0u64;
        for (j, &y) in b.iter().enumerate() {
            let t = u64::from(x) * u64::from(y) + u64::from(out[i + j]) + carry;
            out[i + j] = low32(t);
            carry = t >> 32;
        }
        let mut k = i + b.len();
        while carry != 0 {
            let t = u64::from(out[k]) + carry;
            out[k] = low32(t);
            carry = t >> 32;
            k += 1;
        }
    }
    trim(&mut out);
    out
}

fn divrem_small(a: &[u32], d: u32) -> (Vec<u32>, u32) {
    let mut out = vec![0u32; a.len()];
    let mut rem = 0u64;
    for i in (0..a.len()).rev() {
        let cur = (rem << 32) | u64::from(a[i]);
        out[i] = low32(cur / u64::from(d));
        rem = cur % u64::from(d);
    }
    trim(&mut out);
    (out, low32(rem))
}

/// Schoolbook long division (Knuth algorithm D).
#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn divrem_mag(a: &[u32], b: &[u32]) -> (Vec<u32>, Vec<u32>) {
    if cmp_mag(a, b) == Ordering::Less {
        return (Vec::new(), a.to_vec());
    }
    if b.len() == 1 {
        let (q, r) = divrem_small(a, b[0]);
        let mut r = vec![r];
        trim(&mut r);
        return (q, r);
    }
    let s = b[b.len() - 1].leading_zeros();
    let b = shl_mag(b, s as usize);
    let mut a = shl_mag(a, s as usize);
    a.push(0);
    let n = b.len();
    let m = a.len() - n;
    let mut q = vec![0u32; m];
    let btop = u64::from(b[n - 1]);
    let bsec = u64::from(b[n - 2]);
    for j in (0..m).rev() {
        let num = (u64::from(a[j + n]) << 32) | u64::from(a[j + n - 1]);
        let mut qhat = num / btop;
        let mut rhat = num % btop;
        while qhat > 0xFFFF_FFFF || qhat * bsec > ((rhat << 32) | u64::from(a[j + n - 2])) {
            qhat -= 1;
            rhat += btop;
            if rhat > 0xFFFF_FFFF {
                break;
            }
        }
        // Multiply and subtract.
        let mut borrow = 0i64;
        let mut carry = 0u64;
        for i in 0..n {
            let p = qhat * u64::from(b[i]) + carry;
            carry = p >> 32;
            let t = i64::from(a[i + j]) - borrow - i64::from(low32(p));
            a[i + j] = low32(t.cast_unsigned());
            borrow = i64::from(t < 0);
        }
        let t = i64::from(a[j + n]) - borrow - i64::try_from(carry).unwrap_or(0);
        a[j + n] = low32(t.cast_unsigned());
        if t < 0 {
            qhat -= 1;
            let mut c = 0u64;
            for i in 0..n {
                let s2 = u64::from(a[i + j]) + u64::from(b[i]) + c;
                a[i + j] = low32(s2);
                c = s2 >> 32;
            }
            a[j + n] = a[j + n].wrapping_add(low32(c));
        }
        q[j] = low32(qhat);
    }
    trim(&mut q);
    a.truncate(n);
    let mut r = shr_mag(&a, s as usize);
    trim(&mut r);
    (q, r)
}

fn shl_mag(a: &[u32], bits: usize) -> Vec<u32> {
    if a.is_empty() {
        return Vec::new();
    }
    let words = bits / 32;
    let b = bits % 32;
    let mut out = vec![0u32; words];
    if b == 0 {
        out.extend_from_slice(a);
    } else {
        let mut carry = 0u32;
        for &x in a {
            out.push((x << b) | carry);
            carry = x >> (32 - b);
        }
        if carry != 0 {
            out.push(carry);
        }
    }
    trim(&mut out);
    out
}

fn shr_mag(a: &[u32], bits: usize) -> Vec<u32> {
    let words = bits / 32;
    if words >= a.len() {
        return Vec::new();
    }
    let b = bits % 32;
    let mut out: Vec<u32> = a[words..].to_vec();
    if b != 0 {
        for i in 0..out.len() {
            let hi = out.get(i + 1).copied().unwrap_or(0);
            out[i] = (out[i] >> b) | (hi << (32 - b));
        }
    }
    trim(&mut out);
    out
}

impl BigInt {
    /// Zero.
    #[must_use]
    pub const fn zero() -> Self {
        Self {
            neg: false,
            mag: Vec::new(),
        }
    }

    /// From the bytes of the magnitude, little-endian.
    #[must_use]
    pub fn from_bytes(neg: bool, bytes: &[u8]) -> Self {
        let limb = |part: &[u8]| {
            let mut limb = [0; 4];
            limb[..part.len()].copy_from_slice(part);
            u32::from_le_bytes(limb)
        };
        Self::from_parts(neg, bytes.chunks(4).map(limb).collect())
    }

    fn from_parts(neg: bool, mut mag: Vec<u32>) -> Self {
        trim(&mut mag);
        Self {
            neg: neg && !mag.is_empty(),
            mag,
        }
    }

    /// From a signed 64-bit integer.
    #[must_use]
    pub fn from_i64(v: i64) -> Self {
        let m = v.unsigned_abs();
        Self::from_parts(v < 0, vec![low32(m), low32(m >> 32)])
    }

    /// From an unsigned 64-bit integer.
    #[must_use]
    pub fn from_u64(v: u64) -> Self {
        Self::from_parts(false, vec![low32(v), low32(v >> 32)])
    }

    /// From an integral `f64` (the caller checks integrality and finiteness).
    #[must_use]
    pub fn from_f64(v: f64) -> Self {
        if v == 0.0 || !v.is_finite() {
            return Self::zero();
        }
        let bits = v.to_bits();
        let exp = i64::try_from((bits >> 52) & 0x7FF).unwrap_or(0);
        let frac = bits & ((1 << 52) - 1);
        let (mant, e) = if exp == 0 {
            (frac, -1074)
        } else {
            (frac | (1 << 52), exp - 1075)
        };
        let m = Self::from_u64(mant);
        let r = if e >= 0 {
            m.shl(usize::try_from(e).unwrap_or(0))
        } else {
            m.shr_floor(usize::try_from(-e).unwrap_or(0))
        };
        if v < 0.0 { r.neg() } else { r }
    }

    /// Whether the value is zero.
    #[must_use]
    pub const fn is_zero(&self) -> bool {
        self.mag.is_empty()
    }

    /// Whether the value is negative.
    #[must_use]
    pub const fn is_negative(&self) -> bool {
        self.neg
    }

    /// The magnitude limbs (little endian).
    #[must_use]
    pub fn magnitude(&self) -> &[u32] {
        &self.mag
    }

    /// Negation.
    #[must_use]
    pub fn neg(&self) -> Self {
        Self::from_parts(!self.neg, self.mag.clone())
    }

    /// Absolute value.
    #[must_use]
    pub fn abs(&self) -> Self {
        Self::from_parts(false, self.mag.clone())
    }

    /// Addition.
    #[must_use]
    pub fn add(&self, o: &Self) -> Self {
        if self.neg == o.neg {
            return Self::from_parts(self.neg, add_mag(&self.mag, &o.mag));
        }
        match cmp_mag(&self.mag, &o.mag) {
            Ordering::Equal => Self::zero(),
            Ordering::Greater => Self::from_parts(self.neg, sub_mag(&self.mag, &o.mag)),
            Ordering::Less => Self::from_parts(o.neg, sub_mag(&o.mag, &self.mag)),
        }
    }

    /// Subtraction.
    #[must_use]
    pub fn sub(&self, o: &Self) -> Self {
        self.add(&o.neg())
    }

    /// Multiplication.
    #[must_use]
    pub fn mul(&self, o: &Self) -> Self {
        Self::from_parts(self.neg != o.neg, mul_mag(&self.mag, &o.mag))
    }

    /// Truncating division and remainder; `None` when dividing by zero.
    #[must_use]
    pub fn divrem(&self, o: &Self) -> Option<(Self, Self)> {
        if o.is_zero() {
            return None;
        }
        let (q, r) = divrem_mag(&self.mag, &o.mag);
        Some((
            Self::from_parts(self.neg != o.neg, q),
            Self::from_parts(self.neg, r),
        ))
    }

    /// Exponentiation by a non-negative exponent.
    #[must_use]
    pub fn pow(&self, mut e: u64) -> Self {
        let mut base = self.clone();
        let mut acc = Self::from_i64(1);
        while e > 0 {
            if e & 1 == 1 {
                acc = acc.mul(&base);
            }
            e >>= 1;
            if e > 0 {
                base = base.mul(&base);
            }
        }
        acc
    }

    /// Left shift (multiplication by a power of two).
    #[must_use]
    pub fn shl(&self, bits: usize) -> Self {
        Self::from_parts(self.neg, shl_mag(&self.mag, bits))
    }

    /// Arithmetic right shift (floor division by a power of two).
    #[must_use]
    pub fn shr_floor(&self, bits: usize) -> Self {
        if !self.neg {
            return Self::from_parts(false, shr_mag(&self.mag, bits));
        }
        // floor(-m / 2^k) = -ceil(m / 2^k)
        let q = shr_mag(&self.mag, bits);
        let exact = shl_mag(&q, bits) == self.mag;
        let q = Self::from_parts(false, q);
        let q = if exact { q } else { q.add(&Self::from_i64(1)) };
        q.neg()
    }

    /// Comparison.
    #[must_use]
    pub fn cmp_big(&self, o: &Self) -> Ordering {
        match (self.neg, o.neg) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (false, false) => cmp_mag(&self.mag, &o.mag),
            (true, true) => cmp_mag(&o.mag, &self.mag),
        }
    }

    /// Two's complement limbs of length `n` (sign extended).
    fn twos(&self, n: usize) -> Vec<u32> {
        let mut v = self.mag.clone();
        v.resize(n, 0);
        if self.neg {
            for x in &mut v {
                *x = !*x;
            }
            let mut carry = 1u64;
            for x in &mut v {
                let s = u64::from(*x) + carry;
                *x = low32(s);
                carry = s >> 32;
            }
        }
        v
    }

    fn from_twos(mut v: Vec<u32>) -> Self {
        let neg = v.last().is_some_and(|&x| x & 0x8000_0000 != 0);
        if neg {
            for x in &mut v {
                *x = !*x;
            }
            let mut carry = 1u64;
            for x in &mut v {
                let s = u64::from(*x) + carry;
                *x = low32(s);
                carry = s >> 32;
            }
        }
        Self::from_parts(neg, v)
    }

    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    fn bitop(&self, o: &Self, f: impl Fn(u32, u32) -> u32) -> Self {
        let n = self.mag.len().max(o.mag.len()) + 1;
        let a = self.twos(n);
        let b = o.twos(n);
        Self::from_twos(a.iter().zip(&b).map(|(&x, &y)| f(x, y)).collect())
    }

    /// Bitwise and.
    #[must_use]
    pub fn and(&self, o: &Self) -> Self {
        self.bitop(o, |a, b| a & b)
    }

    /// Bitwise or.
    #[must_use]
    pub fn or(&self, o: &Self) -> Self {
        self.bitop(o, |a, b| a | b)
    }

    /// Bitwise xor.
    #[must_use]
    pub fn xor(&self, o: &Self) -> Self {
        self.bitop(o, |a, b| a ^ b)
    }

    /// Bitwise not (`-x - 1`).
    #[must_use]
    pub fn not(&self) -> Self {
        self.neg().sub(&Self::from_i64(1))
    }

    /// `BigInt.asUintN`.
    #[must_use]
    pub fn as_uint_n(&self, bits: u64) -> Self {
        let bits = usize::try_from(bits).unwrap_or(usize::MAX);
        let words = bits.div_ceil(32).max(1);
        if !self.neg && self.bit_len() <= bits {
            return self.clone();
        }
        let n = words.max(self.mag.len()) + 1;
        let mut v = self.twos(n);
        v.truncate(words);
        if bits % 32 != 0
            && let Some(last) = v.last_mut()
        {
            *last &= (1u32 << (bits % 32)) - 1;
        }
        if bits == 0 {
            v.clear();
        }
        Self::from_parts(false, v)
    }

    /// `BigInt.asIntN`.
    #[must_use]
    pub fn as_int_n(&self, bits: u64) -> Self {
        if bits == 0 {
            return Self::zero();
        }
        let u = self.as_uint_n(bits);
        let top = usize::try_from(bits - 1).unwrap_or(usize::MAX);
        if u.bit(top) {
            u.sub(&Self::from_i64(1).shl(usize::try_from(bits).unwrap_or(usize::MAX)))
        } else {
            u
        }
    }

    fn bit(&self, i: usize) -> bool {
        self.mag
            .get(i / 32)
            .is_some_and(|w| (w >> (i % 32)) & 1 == 1)
    }

    /// Number of significant bits of the magnitude.
    #[must_use]
    pub fn bit_len(&self) -> usize {
        self.mag.last().map_or(0, |&top| {
            (self.mag.len() - 1) * 32 + (32 - top.leading_zeros() as usize)
        })
    }

    /// Nearest `f64` (round half to even).
    #[must_use]
    pub fn to_f64(&self) -> f64 {
        let v = crate::lexer::limbs_to_f64(&self.mag);
        if self.neg { -v } else { v }
    }

    /// The low 64 bits as two's complement.
    #[must_use]
    pub fn to_i64_wrapping(&self) -> i64 {
        let v = self.twos(self.mag.len().max(2) + 1);
        (u64::from(v[0]) | (u64::from(v[1]) << 32)).cast_signed()
    }

    /// Parses digits in `radix` (no sign, no prefix).
    #[must_use]
    pub fn parse_digits(digits: &str, radix: u32) -> Option<Self> {
        if digits.is_empty() {
            return None;
        }
        // As many digits at a time as fit 32 bits.
        let mut mag: Vec<u32> = Vec::new();
        let (mut chunk, mut scale) = (0_u64, 1_u64);
        let mut take = |chunk: u64, scale: u64| {
            let mut carry = chunk;
            for l in &mut mag {
                let v = u64::from(*l) * scale + carry;
                *l = low32(v);
                carry = v >> 32;
            }
            if carry != 0 {
                mag.push(low32(carry));
            }
        };
        for c in digits.chars() {
            chunk = chunk * u64::from(radix) + u64::from(c.to_digit(radix)?);
            scale *= u64::from(radix);
            if scale * u64::from(radix) > u64::from(u32::MAX) {
                take(chunk, scale);
                (chunk, scale) = (0, 1);
            }
        }
        take(chunk, scale);
        Some(Self::from_parts(false, mag))
    }

    /// Formats in `radix` (2..=36).
    #[must_use]
    pub fn to_string_radix(&self, radix: u32) -> String {
        if self.mag.is_empty() {
            return "0".into();
        }
        let mut digits = Vec::new();
        let mut cur = self.mag.clone();
        // Peel off chunks of digits per division for speed.
        let (chunk, chunk_digits) = {
            let mut c = u64::from(radix);
            let mut n = 1;
            while c * u64::from(radix) <= 0xFFFF_FFFF {
                c *= u64::from(radix);
                n += 1;
            }
            (u32::try_from(c).unwrap_or(u32::MAX), n)
        };
        while !cur.is_empty() {
            let (q, mut r) = divrem_small(&cur, chunk);
            cur = q;
            for _ in 0..chunk_digits {
                digits.push(std::char::from_digit(r % radix, radix).unwrap_or('0'));
                r /= radix;
                if cur.is_empty() && r == 0 {
                    break;
                }
            }
        }
        while digits.len() > 1 && digits.last() == Some(&'0') {
            digits.pop();
        }
        if self.neg {
            digits.push('-');
        }
        digits.iter().rev().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(s: &str) -> BigInt {
        let (neg, d) = s.strip_prefix('-').map_or((false, s), |d| (true, d));
        let v = BigInt::parse_digits(d, 10).unwrap();
        if neg { v.neg() } else { v }
    }

    #[test]
    fn arithmetic() {
        let x = b("123456789012345678901234567890");
        let y = b("987654321098765432109876543210");
        assert_eq!(
            x.add(&y).to_string_radix(10),
            "1111111110111111111011111111100"
        );
        assert_eq!(
            x.mul(&y).to_string_radix(10),
            "121932631137021795226185032733622923332237463801111263526900"
        );
        let (q, r) = y.divrem(&x).unwrap();
        assert_eq!(q.to_string_radix(10), "8");
        assert_eq!(r.to_string_radix(10), "9000000000900000000090");
        let (q, r) = b("-7").divrem(&b("2")).unwrap();
        assert_eq!(
            (q.to_string_radix(10), r.to_string_radix(10)),
            ("-3".into(), "-1".into())
        );
        assert_eq!(
            b("2").pow(100).to_string_radix(16),
            "10000000000000000000000000"
        );
        assert_eq!(b("-5").shr_floor(1).to_string_radix(10), "-3");
        assert_eq!(b("-1").and(&b("255")).to_string_radix(10), "255");
        assert_eq!(b("5").not().to_string_radix(10), "-6");
        assert_eq!(b("255").as_int_n(8).to_string_radix(10), "-1");
        assert_eq!(b("-1").as_uint_n(8).to_string_radix(10), "255");
        assert_eq!(
            BigInt::from_f64(1e20).to_string_radix(10),
            "100000000000000000000"
        );
        let big = b("340282366920938463463374607431768211457");
        let (q, r) = big.divrem(&b("18446744073709551617")).unwrap();
        assert_eq!(q.mul(&b("18446744073709551617")).add(&r), big);
    }
}
