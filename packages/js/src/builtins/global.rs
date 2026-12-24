//! Global functions: `eval`, `isNaN`, `isFinite`, URI coding, `globalThis`.

use std::fmt::Write as _;

use super::arg;
use crate::runtime::Runtime;
use crate::shape::{CONFIGURABLE, WRITABLE};
use crate::string::JsStr;
use crate::value::{JsResult, Value};

pub(super) fn install(rt: &mut Runtime) {
    let g = rt.intrinsics.global;
    let k = rt.atoms.key_str("globalThis");
    rt.define_value(g, k, Value::Object(g), WRITABLE | CONFIGURABLE);
    for (name, v) in [("NaN", f64::NAN), ("Infinity", f64::INFINITY)] {
        let k = rt.atoms.key_str(name);
        rt.define_value(g, k, Value::Number(v), 0);
    }
    let k = rt.atoms.key_str("undefined");
    rt.define_value(g, k, Value::Undefined, 0);
    let e = rt.define_method_eager(g, "eval", 1, eval);
    rt.intrinsics.eval = e;
    rt.define_method(g, "isNaN", 1, is_nan);
    rt.define_method(g, "isFinite", 1, is_finite);
    rt.define_method(g, "encodeURI", 1, encode_uri);
    rt.define_method(g, "encodeURIComponent", 1, encode_uri_component);
    rt.define_method(g, "decodeURI", 1, decode_uri);
    rt.define_method(g, "decodeURIComponent", 1, decode_uri_component);
    rt.define_method(g, "escape", 1, escape);
    rt.define_method(g, "unescape", 1, unescape);
}

fn eval(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let x = arg(args, 0);
    let Some(s) = rt.code_for_eval(&x, crate::runtime::CompileKind::IndirectEval)? else {
        return Ok(x);
    };
    rt.indirect_eval(s)
}

fn is_nan(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Bool(rt.to_number(&arg(args, 0))?.is_nan()))
}

fn is_finite(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Bool(rt.to_number(&arg(args, 0))?.is_finite()))
}

const URI_RESERVED: &str = ";/?:@&=+$,";
const URI_UNESCAPED_EXTRA: &str = "-_.!~*'()";

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn encode(rt: &mut Runtime, s: JsStr, keep: &str) -> JsResult<Value> {
    rt.text_room(s, 4)?;
    let u = s.units(&rt.heap);
    let mut out = String::new();
    let mut checked = 0;
    let mut i = 0;
    while i < u.len() {
        rt.building(out.len(), &mut checked)?;
        let c = u[i];
        if c < 0x80 {
            let ch = char::from(u8::try_from(c).unwrap_or(0));
            if ch.is_ascii_alphanumeric() || URI_UNESCAPED_EXTRA.contains(ch) || keep.contains(ch) {
                out.push(ch);
                i += 1;
                continue;
            }
        }
        let (cp, n) = crate::string::code_point_at(u, i).unwrap_or_else(|| (u32::from(c), 1));
        if (0xD800..0xE000).contains(&cp) {
            return rt.uri_error("URI malformed");
        }
        let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
        let mut buf = [0u8; 4];
        for b in ch.encode_utf8(&mut buf).bytes() {
            let _ = write!(out, "%{b:02X}");
        }
        i += n;
    }
    Ok(Value::string_in(&out, &mut rt.heap))
}

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn decode(rt: &mut Runtime, s: JsStr, reserved: &str) -> JsResult<Value> {
    rt.text_room(s, 6)?;
    let u = s.units(&rt.heap);
    let mut out: Vec<u16> = Vec::new();
    let mut i = 0;
    let hex = |c: u16| char::from_u32(u32::from(c)).and_then(|c| c.to_digit(16));
    while i < u.len() {
        if u[i] != u16::from(b'%') {
            out.push(u[i]);
            i += 1;
            continue;
        }
        let start = i;
        let byte = |j: usize| -> Option<u8> {
            let (a, b) = (hex(*u.get(j + 1)?)?, hex(*u.get(j + 2)?)?);
            u8::try_from(a * 16 + b).ok()
        };
        let Some(b0) = byte(i) else {
            return rt.uri_error("URI malformed");
        };
        i += 3;
        if b0 < 0x80 {
            let ch = char::from(b0);
            if reserved.contains(ch) {
                out.extend_from_slice(&u[start..i]);
            } else {
                out.push(u16::from(b0));
            }
            continue;
        }
        let n = if b0 & 0xE0 == 0xC0 {
            2
        } else if b0 & 0xF0 == 0xE0 {
            3
        } else if b0 & 0xF8 == 0xF0 {
            4
        } else {
            return rt.uri_error("URI malformed");
        };
        let mut bytes = vec![b0];
        for _ in 1..n {
            if i >= u.len() || u[i] != u16::from(b'%') {
                return rt.uri_error("URI malformed");
            }
            let Some(b) = byte(i) else {
                return rt.uri_error("URI malformed");
            };
            if b & 0xC0 != 0x80 {
                return rt.uri_error("URI malformed");
            }
            bytes.push(b);
            i += 3;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return rt.uri_error("URI malformed");
        };
        out.extend(text.encode_utf16());
    }
    Ok(Value::String(JsStr::from_units(out, &mut rt.heap)))
}

fn encode_uri(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = rt.to_string(&arg(args, 0))?;
    encode(rt, s, &format!("{URI_RESERVED}#"))
}

fn encode_uri_component(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let s = rt.to_string(&arg(args, 0))?;
    encode(rt, s, "")
}

fn decode_uri(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = rt.to_string(&arg(args, 0))?;
    decode(rt, s, &format!("{URI_RESERVED}#"))
}

fn decode_uri_component(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let s = rt.to_string(&arg(args, 0))?;
    decode(rt, s, "")
}

fn escape(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = rt.to_string(&arg(args, 0))?;
    rt.text_room(s, 4)?;
    let mut out = String::new();
    let mut checked = 0;
    for &c in s.units(&rt.heap) {
        rt.building(out.len(), &mut checked)?;
        if c < 0x80 {
            let ch = char::from(u8::try_from(c).unwrap_or(0));
            if ch.is_ascii_alphanumeric() || "@*_+-./".contains(ch) {
                out.push(ch);
                continue;
            }
        }
        if c < 0x100 {
            let _ = write!(out, "%{c:02X}");
        } else {
            let _ = write!(out, "%u{c:04X}");
        }
    }
    Ok(Value::string_in(&out, &mut rt.heap))
}

fn unescape(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = rt.to_string(&arg(args, 0))?;
    rt.text_room(s, 6)?;
    let u = s.units(&rt.heap);
    let hexv = |c: u16| char::from_u32(u32::from(c)).and_then(|c| c.to_digit(16));
    let mut out = Vec::with_capacity(u.len());
    let mut i = 0;
    while i < u.len() {
        let c = u[i];
        if c == u16::from(b'%') {
            if i + 6 <= u.len() && u[i + 1] == u16::from(b'u') {
                let ds: Option<Vec<u32>> = u[i + 2..i + 6].iter().map(|&d| hexv(d)).collect();
                if let Some(ds) = ds {
                    out.push(u16::try_from(ds.iter().fold(0, |a, d| a * 16 + d)).unwrap_or(0));
                    i += 6;
                    continue;
                }
            }
            if i + 3 <= u.len()
                && let (Some(a), Some(b)) = (hexv(u[i + 1]), hexv(u[i + 2]))
            {
                out.push(u16::try_from(a * 16 + b).unwrap_or(0));
                i += 3;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    Ok(Value::String(JsStr::from_units(out, &mut rt.heap)))
}
