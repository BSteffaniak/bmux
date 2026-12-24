//! Small ES2025 and later additions: `Error.isError`, `Promise.try`, `Math.sumPrecise`,
//! `Math.f16round`, `RegExp.escape` and `Atomics.pause`.

use super::arg;
use super::set_methods::close_on_throw;
use crate::object::ObjectKind;
use crate::runtime::Runtime;
use crate::string::JsStr;
use crate::value::{JsResult, Value};

pub(super) fn install(rt: &mut Runtime) {
    let e = rt.intrinsics.error;
    rt.define_method(e, "isError", 1, is_error);
    let p = rt.intrinsics.promise;
    rt.define_method(p, "try", 1, promise_try);
    let r = rt.intrinsics.regexp;
    rt.define_method(r, "escape", 1, regexp_escape);
    if let Ok(Value::Object(m)) = rt.get_global("Math") {
        rt.define_method(m, "sumPrecise", 1, sum_precise);
        rt.define_method(m, "f16round", 1, f16round);
    }
    if let Ok(Value::Object(a)) = rt.get_global("Atomics") {
        rt.define_method(a, "pause", 0, atomics_pause);
    }
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn is_error(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Bool(matches!(
        args.first(),
        Some(Value::Object(g)) if matches!(rt.heap.obj(*g).kind, ObjectKind::Error(_))
    )))
}

/// `Promise.try` (with the 2026 revision: a promise the callback returns is not wrapped again
/// when it already has the right constructor, as with `PromiseResolve`).
fn promise_try(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    if !this.is_object() {
        return rt.type_error("Promise.try called on a non-object");
    }
    let f = arg(args, 0);
    let rest = args.get(1..).unwrap_or_default();
    match rt.call(&f, &Value::Undefined, rest) {
        Ok(v) => rt.promise_resolve(this, v),
        Err(crate::value::Throw::Value(e)) => {
            let (p, _, reject) = rt.new_promise_capability(this)?;
            rt.call(&reject, &Value::Undefined, &[e])?;
            Ok(p)
        }
        Err(t) => Err(t),
    }
}

fn f16round(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let x = rt.to_number(&arg(args, 0))?;
    Ok(Value::Number(crate::float16::f16_round(x)))
}

fn atomics_pause(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    match args.first() {
        None | Some(Value::Undefined) => {}
        Some(Value::Number(n)) if n.is_finite() && n.fract() == 0.0 => {}
        Some(_) => return rt.type_error("Atomics.pause: the iteration count must be an integer"),
    }
    Ok(Value::Undefined)
}

// ----- RegExp.escape -----

fn regexp_escape(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let Some(Value::String(s)) = args.first() else {
        return rt.type_error("RegExp.escape requires a string");
    };
    let s = *s;
    rt.text_room(s, 6)?;
    let units = s.units(&rt.heap);
    let mut out: Vec<u16> = Vec::with_capacity(units.len() + 8);
    let mut checked = 0;
    let mut i = 0;
    while i < units.len() {
        rt.building(out.len(), &mut checked)?;
        let (cp, n) =
            crate::string::code_point_at(units, i).unwrap_or_else(|| (u32::from(units[i]), 1));
        let first = i == 0;
        let ascii = u8::try_from(cp).ok();
        if first && ascii.is_some_and(|b| b.is_ascii_alphanumeric()) {
            push_hex(&mut out, cp);
        } else {
            encode_for_escape(&mut out, cp, &units[i..i + n]);
        }
        i += n;
    }
    Ok(Value::String(JsStr::from_units(out, &mut rt.heap)))
}

fn push_ascii(out: &mut Vec<u16>, s: &str) {
    out.extend(s.bytes().map(u16::from));
}

/// `\xHH` for code points up to 0xFF, else `\uHHHH` per code unit.
fn push_hex(out: &mut Vec<u16>, cp: u32) {
    if cp <= 0xff {
        push_ascii(out, &format!("\\x{cp:02x}"));
    } else {
        let mut buf = [0u16; 2];
        let c = char::from_u32(cp).unwrap_or('\u{fffd}');
        for u in c.encode_utf16(&mut buf) {
            push_ascii(out, &format!("\\u{:04x}", *u));
        }
    }
}

/// `EncodeForRegExpEscape`.
fn encode_for_escape(out: &mut Vec<u16>, cp: u32, units: &[u16]) {
    const SYNTAX: &str = "^$\\.*+?()[]{}|/";
    const OTHER: &str = ",-=<>#&!%:;@~'`\"";
    let ch = char::from_u32(cp);
    if let Some(c) = ch
        && SYNTAX.contains(c)
    {
        out.push(u16::from(b'\\'));
        out.push(units[0]);
        return;
    }
    let control = match cp {
        0x09 => Some("\\t"),
        0x0A => Some("\\n"),
        0x0B => Some("\\v"),
        0x0C => Some("\\f"),
        0x0D => Some("\\r"),
        _ => None,
    };
    if let Some(s) = control {
        push_ascii(out, s);
        return;
    }
    let lone_surrogate = (0xD800..=0xDFFF).contains(&cp);
    if ch.is_some_and(|c| OTHER.contains(c))
        || crate::unicode::is_js_whitespace(cp)
        || crate::unicode::is_line_terminator(cp)
        || lone_surrogate
    {
        if lone_surrogate {
            push_ascii(out, &format!("\\u{cp:04x}"));
        } else {
            push_hex(out, cp);
        }
        return;
    }
    out.extend_from_slice(units);
}

// ----- Math.sumPrecise -----

/// Limbs of the exact accumulator: bit 0 is 2^-1074 and doubles reach bit 2097, which leaves
/// room for 2^53 additions plus a sign bit in 34 * 64 bits (two's complement).
const LIMBS: usize = 34;

/// An exact sum of finite doubles, as a two's complement fixed-point integer.
struct ExactSum([u64; LIMBS]);

impl ExactSum {
    /// Adds a finite double exactly.
    fn add(&mut self, x: f64) {
        let bits = x.to_bits();
        let exp = (bits >> 52) & 0x7ff;
        let frac = bits & ((1u64 << 52) - 1);
        let (m, shift) = if exp == 0 {
            (frac, 0)
        } else {
            (frac | (1u64 << 52), exp - 1)
        };
        if m == 0 {
            return;
        }
        #[allow(clippy::cast_possible_truncation)] // At most 2046.
        let shift = shift as usize;
        let (limb, off) = (shift / 64, shift % 64);
        let wide = u128::from(m) << off;
        #[allow(clippy::cast_possible_truncation)] // Splitting into two limbs.
        let parts = [wide as u64, (wide >> 64) as u64];
        if x.is_sign_negative() {
            self.sub_at(limb, parts);
        } else {
            self.add_at(limb, parts);
        }
    }

    fn add_at(&mut self, limb: usize, parts: [u64; 2]) {
        let mut carry = false;
        for (i, p) in parts.iter().enumerate() {
            let (s, c1) = self.0[limb + i].overflowing_add(*p);
            let (s, c2) = s.overflowing_add(u64::from(carry));
            self.0[limb + i] = s;
            carry = c1 || c2;
        }
        let mut i = limb + 2;
        while carry && i < LIMBS {
            let (s, c) = self.0[i].overflowing_add(1);
            self.0[i] = s;
            carry = c;
            i += 1;
        }
    }

    fn sub_at(&mut self, limb: usize, parts: [u64; 2]) {
        let mut borrow = false;
        for (i, p) in parts.iter().enumerate() {
            let (s, b1) = self.0[limb + i].overflowing_sub(*p);
            let (s, b2) = s.overflowing_sub(u64::from(borrow));
            self.0[limb + i] = s;
            borrow = b1 || b2;
        }
        let mut i = limb + 2;
        while borrow && i < LIMBS {
            let (s, b) = self.0[i].overflowing_sub(1);
            self.0[i] = s;
            borrow = b;
            i += 1;
        }
    }

    /// The sum rounded to the nearest double (ties to even); exact zero is +0.
    fn to_f64(&self) -> f64 {
        let negative = self.0[LIMBS - 1] >> 63 == 1;
        let mut mag = self.0;
        if negative {
            let mut carry = true;
            for l in &mut mag {
                let (s, c) = (!*l).overflowing_add(u64::from(carry));
                *l = s;
                carry = c;
            }
        }
        let Some(top) = mag.iter().rposition(|&l| l != 0) else {
            return 0.0;
        };
        let p = top * 64 + 63 - mag[top].leading_zeros() as usize;
        let bit = |i: usize| (mag[i / 64] >> (i % 64)) & 1;
        let v = if p < 53 {
            // Exact: a subnormal or the smallest normals.
            #[allow(clippy::cast_precision_loss)] // Fewer than 53 significant bits.
            let m = mag[0] as f64;
            m * f64::from_bits(1)
        } else {
            let lo = p - 52;
            let mut m = 0u64;
            for i in (lo..=p).rev() {
                m = (m << 1) | bit(i);
            }
            let round = bit(lo - 1) == 1;
            let sticky = (0..lo - 1).any(|i| bit(i) == 1);
            let mut e = p;
            if round && (sticky || m & 1 == 1) {
                m += 1;
                if m == 1 << 53 {
                    m >>= 1;
                    e += 1;
                }
            }
            // The top bit's weight is 2^(e - 1074).
            let biased = e as u64 + 1023 - 1074;
            if biased >= 2047 {
                f64::INFINITY
            } else {
                f64::from_bits((biased << 52) | (m & ((1u64 << 52) - 1)))
            }
        };
        if negative { -v } else { v }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SumState {
    MinusZero,
    Finite,
    PlusInfinity,
    MinusInfinity,
    NotANumber,
}

fn sum_precise(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let items = arg(args, 0);
    if !items.is_object() {
        return rt.type_error("Math.sumPrecise requires an iterable object");
    }
    let (it, next) = rt.get_iterator(&items)?;
    let mut state = SumState::MinusZero;
    let mut sum = ExactSum([0; LIMBS]);
    let mut count: u64 = 0;
    while let Some(v) = rt.iterator_step_value(&it, &next)? {
        count += 1;
        if count >= 1 << 53 {
            let e = rt
                .range_error::<()>("Math.sumPrecise: too many values")
                .unwrap_err();
            return Err(close_on_throw(rt, &it, e));
        }
        let Value::Number(n) = v else {
            let e = rt
                .type_error::<()>("Math.sumPrecise: every value must be a number")
                .unwrap_err();
            return Err(close_on_throw(rt, &it, e));
        };
        if state == SumState::NotANumber {
            continue;
        }
        if n.is_nan() {
            state = SumState::NotANumber;
        } else if n == f64::INFINITY {
            state = if state == SumState::MinusInfinity {
                SumState::NotANumber
            } else {
                SumState::PlusInfinity
            };
        } else if n == f64::NEG_INFINITY {
            state = if state == SumState::PlusInfinity {
                SumState::NotANumber
            } else {
                SumState::MinusInfinity
            };
        } else if !(n == 0.0 && n.is_sign_negative())
            && matches!(state, SumState::MinusZero | SumState::Finite)
        {
            state = SumState::Finite;
            sum.add(n);
        }
    }
    Ok(Value::Number(match state {
        SumState::NotANumber => f64::NAN,
        SumState::PlusInfinity => f64::INFINITY,
        SumState::MinusInfinity => f64::NEG_INFINITY,
        SumState::MinusZero => -0.0,
        SumState::Finite => sum.to_f64(),
    }))
}

#[cfg(test)]
mod tests {
    use super::{ExactSum, LIMBS};

    fn sum(xs: &[f64]) -> f64 {
        let mut s = ExactSum([0; LIMBS]);
        for &x in xs {
            s.add(x);
        }
        s.to_f64()
    }

    #[test]
    fn exact_sums_round_once() {
        assert_eq!(sum(&[1e20, 0.1, -1e20]), 0.1);
        assert_eq!(sum(&[0.1, 0.2]), 0.300_000_000_000_000_04);
        assert_eq!(
            sum(&[1.0, 2f64.powi(-53), 2f64.powi(-53)]),
            1.0 + 2f64.powi(-52)
        );
        assert_eq!(sum(&[1.0, 2f64.powi(-53)]), 1.0);
        assert_eq!(sum(&[f64::MAX, f64::MAX, -f64::MAX]), f64::MAX);
        assert_eq!(sum(&[f64::MAX, f64::MAX]), f64::INFINITY);
        assert_eq!(sum(&[-f64::MAX, -f64::MAX]), f64::NEG_INFINITY);
        assert_eq!(sum(&[5e-324, 5e-324]), 1e-323);
        assert_eq!(sum(&[3.0, -3.0]), 0.0);
        assert!(sum(&[3.0, -3.0]).is_sign_positive());
        assert_eq!(sum(&[-5.5, 2.25]), -3.25);
    }
}
