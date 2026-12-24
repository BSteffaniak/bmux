//! `Number`, `BigInt`, `parseInt` and `parseFloat`.

use super::{arg, make_ctor};
use crate::atoms::symbols;
use crate::bigint::BigInt;
use crate::object::ObjectKind;
use crate::runtime::Runtime;
use crate::shape::{CONFIGURABLE, WRITABLE};
use crate::string::JsStr;
use crate::value::{JsResult, Value};

pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let np = rt.new_object_with(Some(op), ObjectKind::Number(0.0));
    rt.intrinsics.number_prototype = np;
    let n = make_ctor(rt, "Number", 1, number_ctor, np);
    rt.intrinsics.number = n;
    for (name, v) in [
        ("EPSILON", f64::EPSILON),
        ("MAX_SAFE_INTEGER", 9_007_199_254_740_991.0),
        ("MIN_SAFE_INTEGER", -9_007_199_254_740_991.0),
        ("MAX_VALUE", f64::MAX),
        ("MIN_VALUE", f64::from_bits(1)),
        ("NaN", f64::NAN),
        ("NEGATIVE_INFINITY", f64::NEG_INFINITY),
        ("POSITIVE_INFINITY", f64::INFINITY),
    ] {
        let k = rt.atoms.key_str(name);
        rt.define_value(n, k, Value::Number(v), 0);
    }
    rt.define_method(n, "isFinite", 1, is_finite);
    rt.define_method(n, "isInteger", 1, is_integer);
    rt.define_method(n, "isNaN", 1, is_nan);
    rt.define_method(n, "isSafeInteger", 1, is_safe_integer);
    let pf = rt.define_method_eager(n, "parseFloat", 1, parse_float);
    let pi = rt.define_method_eager(n, "parseInt", 2, parse_int);
    let g = rt.intrinsics.global;
    let k = rt.atoms.key_str("parseFloat");
    rt.define_value(g, k, Value::Object(pf), WRITABLE | CONFIGURABLE);
    let k = rt.atoms.key_str("parseInt");
    rt.define_value(g, k, Value::Object(pi), WRITABLE | CONFIGURABLE);
    rt.define_method(np, "toExponential", 1, to_exponential);
    rt.define_method(np, "toFixed", 1, to_fixed);
    rt.define_method(np, "toLocaleString", 0, to_locale_string);
    rt.define_method(np, "toPrecision", 1, to_precision);
    rt.define_method(np, "toString", 1, to_string);
    rt.define_method(np, "valueOf", 0, value_of);

    let bp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.bigint_prototype = bp;
    let b = make_ctor(rt, "BigInt", 1, bigint_ctor, bp);
    rt.intrinsics.bigint = b;
    rt.define_method(b, "asIntN", 2, as_int_n);
    rt.define_method(b, "asUintN", 2, as_uint_n);
    rt.define_method(bp, "toLocaleString", 0, bigint_to_locale_string);
    rt.define_method(bp, "toString", 0, bigint_to_string);
    rt.define_method(bp, "valueOf", 0, bigint_value_of);
    let string_value = Value::string_in("BigInt", &mut rt.heap);
    rt.define_value(
        bp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );
}

fn number_ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    let n = if args.is_empty() {
        0.0
    } else {
        match rt.to_numeric(&args[0])? {
            Value::BigInt(b) => b.get(&rt.heap).to_f64(),
            Value::Number(n) => n,
            _ => f64::NAN,
        }
    };
    match nt {
        None => Ok(Value::Number(n)),
        Some(nt) => {
            let np = rt.intrinsics.number_prototype;
            let p = rt.proto_from_ctor(Some(nt), np)?;
            Ok(Value::Object(
                rt.new_object_with(Some(p), ObjectKind::Number(n)),
            ))
        }
    }
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn is_finite(_: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Bool(
        matches!(arg(args, 0), Value::Number(n) if n.is_finite()),
    ))
}

#[allow(clippy::float_cmp)] // Exact IEEE comparisons are what the spec requires.
#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn is_integer(_: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Bool(
        matches!(arg(args, 0), Value::Number(n) if n.is_finite() && n.trunc() == n),
    ))
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn is_nan(_: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Bool(
        matches!(arg(args, 0), Value::Number(n) if n.is_nan()),
    ))
}

#[allow(clippy::float_cmp)] // Exact IEEE comparisons are what the spec requires.
#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn is_safe_integer(
    _: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    Ok(Value::Bool(
        matches!(arg(args, 0), Value::Number(n) if n.is_finite() && n.trunc() == n && n.abs() <= 9_007_199_254_740_991.0),
    ))
}

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn parse_float(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = rt.to_string(&arg(args, 0))?;
    let t = crate::number::trim_start_whitespace(s.units(&rt.heap));
    let text: String = t
        .iter()
        .take_while(|&&c| c < 0x80)
        .map(|&c| char::from(u8::try_from(c).unwrap_or(0)))
        .collect();
    let (sign, body) = match text.as_bytes().first() {
        Some(b'-') => (-1.0, &text[1..]),
        Some(b'+') => (1.0, &text[1..]),
        _ => (1.0, text.as_str()),
    };
    if body.starts_with("Infinity") {
        return Ok(Value::Number(sign * f64::INFINITY));
    }
    // Longest prefix that is a StrDecimalLiteral.
    let b = body.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let mut any = i > 0;
    if i < b.len() && b[i] == b'.' {
        let mut j = i + 1;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > i + 1 || any {
            any |= j > i + 1;
            i = j;
        }
    }
    if !any {
        return Ok(Value::Number(f64::NAN));
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let d = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > d {
            i = j;
        }
    }
    Ok(Value::Number(
        sign * crate::number::parse_decimal(&body[..i]),
    ))
}

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn parse_int(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = rt.to_string(&arg(args, 0))?;
    let mut radix = rt.to_int32(&arg(args, 1))?;
    let t = crate::number::trim_start_whitespace(s.units(&rt.heap));
    let mut i = 0;
    let mut sign = 1.0;
    if let Some(&c) = t.first()
        && (c == u16::from(b'-') || c == u16::from(b'+'))
    {
        if c == u16::from(b'-') {
            sign = -1.0;
        }
        i = 1;
    }
    let mut strip_prefix = true;
    if radix != 0 {
        if !(2..=36).contains(&radix) {
            return Ok(Value::Number(f64::NAN));
        }
        if radix != 16 {
            strip_prefix = false;
        }
    } else {
        radix = 10;
    }
    if strip_prefix
        && t.len() >= i + 2
        && t[i] == u16::from(b'0')
        && (t[i + 1] == u16::from(b'x') || t[i + 1] == u16::from(b'X'))
    {
        i += 2;
        radix = 16;
    }
    let r = radix.unsigned_abs();
    let digits: String = t[i..]
        .iter()
        .map_while(|&c| char::from_u32(u32::from(c)).filter(|ch| ch.is_digit(r)))
        .collect();
    if digits.is_empty() {
        return Ok(Value::Number(f64::NAN));
    }
    let v = if r == 10 {
        // Decimal digits may be rounded per the spec (beyond 20 digits); use exact parsing.
        crate::number::parse_decimal(&digits)
    } else if r.is_power_of_two() {
        crate::lexer::radix_to_f64(&digits, r)
    } else {
        // More than 1024 digits past the leading zeros are over 2^1024, in any radix.
        let digits = digits.trim_start_matches('0');
        match digits.len() {
            0 => 0.0,
            1026.. => f64::INFINITY,
            _ => BigInt::parse_digits(digits, r).map_or(f64::NAN, |b| b.to_f64()),
        }
    };
    Ok(Value::Number(sign * v))
}

fn this_number(rt: &mut Runtime, this: &Value, method: &str) -> JsResult<f64> {
    match this {
        Value::Number(n) => Ok(*n),
        Value::Object(g) => match &rt.heap.obj(*g).kind {
            ObjectKind::Number(n) => Ok(*n),
            _ => rt.type_error(&format!(
                "Number.prototype.{method} requires that 'this' be a Number"
            )),
        },
        _ => rt.type_error(&format!(
            "Number.prototype.{method} requires that 'this' be a Number"
        )),
    }
}

fn to_exponential(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let x = this_number(rt, this, "toExponential")?;
    let fd = arg(args, 0);
    let f = rt.to_integer(&fd)?;
    if !x.is_finite() {
        return Ok(Value::string_in(
            crate::number::number_to_string(x),
            &mut rt.heap,
        ));
    }
    if !(0.0..=100.0).contains(&f) {
        return rt.range_error("toExponential() argument must be between 0 and 100");
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let digits = if fd.is_undefined() {
        None
    } else {
        Some(f as u32)
    };
    Ok(Value::string_in(
        crate::number::to_exponential(x, digits),
        &mut rt.heap,
    ))
}

fn to_fixed(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let x = this_number(rt, this, "toFixed")?;
    let f = rt.to_integer(&arg(args, 0))?;
    if !f.is_finite() || !(0.0..=100.0).contains(&f) {
        return rt.range_error("toFixed() digits argument must be between 0 and 100");
    }
    if !x.is_finite() || x.abs() >= 1e21 {
        return Ok(Value::string_in(
            crate::number::number_to_string(x),
            &mut rt.heap,
        ));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(Value::string_in(
        crate::number::to_fixed(x, f as u32),
        &mut rt.heap,
    ))
}

fn to_precision(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let x = this_number(rt, this, "toPrecision")?;
    let pv = arg(args, 0);
    if pv.is_undefined() {
        return Ok(Value::string_in(
            crate::number::number_to_string(x),
            &mut rt.heap,
        ));
    }
    let p = rt.to_integer(&pv)?;
    if !x.is_finite() {
        return Ok(Value::string_in(
            crate::number::number_to_string(x),
            &mut rt.heap,
        ));
    }
    if !(1.0..=100.0).contains(&p) {
        return rt.range_error("toPrecision() argument must be between 1 and 100");
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(Value::string_in(
        crate::number::to_precision(x, p as u32),
        &mut rt.heap,
    ))
}

fn to_string(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let x = this_number(rt, this, "toString")?;
    let r = arg(args, 0);
    let radix = if r.is_undefined() {
        10.0
    } else {
        rt.to_integer(&r)?
    };
    if !(2.0..=36.0).contains(&radix) {
        return rt.range_error("toString() radix must be between 2 and 36");
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(Value::string_in(
        crate::number::number_to_string_radix(x, radix as u32),
        &mut rt.heap,
    ))
}

fn to_locale_string(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let x = this_number(rt, this, "toLocaleString")?;
    Ok(Value::string_in(
        crate::number::number_to_string(x),
        &mut rt.heap,
    ))
}

fn value_of(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Number(this_number(rt, this, "valueOf")?))
}

#[allow(clippy::float_cmp)] // Exact IEEE comparisons are what the spec requires.
fn bigint_ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    if nt.is_some() {
        return rt.type_error("BigInt is not a constructor");
    }
    let prim = rt.to_primitive(&arg(args, 0), Some("number"))?;
    if let Value::Number(n) = prim {
        if !n.is_finite() || n.trunc() != n {
            return rt.range_error(
                "The number cannot be converted to a BigInt because it is not an integer",
            );
        }
        return Ok(Value::bigint_in(BigInt::from_f64(n), &mut rt.heap));
    }
    Ok(Value::BigInt(rt.to_bigint(&prim)?))
}

fn as_int_n(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let bits = rt.to_index(&arg(args, 0))?;
    let b = rt.to_bigint(&arg(args, 1))?;
    if bits > crate::bigint::MAX_BITS as u64 {
        // Every value is in range.
        return Ok(Value::BigInt(b));
    }
    Ok(Value::bigint_in(
        b.get(&rt.heap).as_int_n(bits),
        &mut rt.heap,
    ))
}

fn as_uint_n(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let bits = rt.to_index(&arg(args, 0))?;
    let b = rt.to_bigint(&arg(args, 1))?;
    if bits > crate::bigint::MAX_BITS as u64 {
        if b.get(&rt.heap).is_negative() {
            return rt.range_error("Maximum BigInt size exceeded");
        }
        return Ok(Value::BigInt(b));
    }
    Ok(Value::bigint_in(
        b.get(&rt.heap).as_uint_n(bits),
        &mut rt.heap,
    ))
}

fn this_bigint(rt: &mut Runtime, this: &Value) -> JsResult<crate::string::JsBigInt> {
    match this {
        Value::BigInt(b) => Ok(*b),
        Value::Object(g) => match &rt.heap.obj(*g).kind {
            ObjectKind::BigInt(b) => Ok(*b),
            _ => rt.type_error("not a BigInt"),
        },
        _ => rt.type_error("not a BigInt"),
    }
}

fn bigint_to_string(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let b = this_bigint(rt, this)?;
    let r = arg(args, 0);
    let radix = if r.is_undefined() {
        10.0
    } else {
        rt.to_integer(&r)?
    };
    if !(2.0..=36.0).contains(&radix) {
        return rt.range_error("toString() radix must be between 2 and 36");
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(Value::String(JsStr::from_text(
        b.get(&rt.heap).to_string_radix(radix as u32),
        &mut rt.heap,
    )))
}

fn bigint_to_locale_string(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let b = this_bigint(rt, this)?;
    Ok(Value::String(JsStr::from_text(
        b.get(&rt.heap).to_string_radix(10),
        &mut rt.heap,
    )))
}

fn bigint_value_of(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    Ok(Value::BigInt(this_bigint(rt, this)?))
}
