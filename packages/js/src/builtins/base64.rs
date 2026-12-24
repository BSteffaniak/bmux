//! `Uint8Array` to and from base64 and hex (ES2026): `Uint8Array.fromBase64`,
//! `Uint8Array.fromHex`, and `toBase64`, `toHex`, `setFromBase64`, `setFromHex` on
//! `Uint8Array.prototype`.

use super::arg;
use crate::object::TaKind;
use crate::runtime::Runtime;
use crate::string::JsStr;
use crate::value::{Gc, JsResult, Value};

pub(super) fn install(rt: &mut Runtime) {
    let (c, p) = rt.intrinsics.typed_arrays[TaKind::Uint8.index()];
    rt.define_method(c, "fromBase64", 1, from_base64);
    rt.define_method(c, "fromHex", 1, from_hex);
    rt.define_method(p, "toBase64", 0, to_base64);
    rt.define_method(p, "toHex", 0, to_hex);
    rt.define_method(p, "setFromBase64", 1, set_from_base64);
    rt.define_method(p, "setFromHex", 1, set_from_hex);
}

const STANDARD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const HEX: &[u8; 16] = b"0123456789abcdef";
const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

#[derive(Clone, Copy, PartialEq, Eq)]
enum LastChunk {
    Loose,
    Strict,
    StopBeforePartial,
}

/// What a decoder produced: code units read, bytes, and whether it stopped on a syntax error.
struct Decoded {
    read: usize,
    bytes: Vec<u8>,
    error: bool,
}

/// `GetOptionsObject`.
fn options(rt: &mut Runtime, v: &Value) -> JsResult<Option<Value>> {
    match v {
        Value::Undefined => Ok(None),
        Value::Object(_) => Ok(Some(v.clone())),
        _ => rt.type_error("the options argument must be an object"),
    }
}

fn option(rt: &mut Runtime, opts: Option<&Value>, name: &str) -> JsResult<Value> {
    match opts {
        None => Ok(Value::Undefined),
        Some(o) => {
            let k = rt.atoms.key_str(name);
            rt.get_v(o, k)
        }
    }
}

/// The `alphabet` option: whether it is `base64url`.
fn alphabet(rt: &mut Runtime, opts: Option<&Value>) -> JsResult<bool> {
    match option(rt, opts, "alphabet")? {
        Value::Undefined => Ok(false),
        Value::String(s) if s.eq_str("base64", &rt.heap) => Ok(false),
        Value::String(s) if s.eq_str("base64url", &rt.heap) => Ok(true),
        _ => rt.type_error("alphabet must be \"base64\" or \"base64url\""),
    }
}

fn last_chunk(rt: &mut Runtime, opts: Option<&Value>) -> JsResult<LastChunk> {
    match option(rt, opts, "lastChunkHandling")? {
        Value::Undefined => Ok(LastChunk::Loose),
        Value::String(s) if s.eq_str("loose", &rt.heap) => Ok(LastChunk::Loose),
        Value::String(s) if s.eq_str("strict", &rt.heap) => Ok(LastChunk::Strict),
        Value::String(s) if s.eq_str("stop-before-partial", &rt.heap) => {
            Ok(LastChunk::StopBeforePartial)
        }
        _ => rt.type_error(
            "lastChunkHandling must be \"loose\", \"strict\" or \"stop-before-partial\"",
        ),
    }
}

fn string_arg(rt: &mut Runtime, args: &[Value]) -> JsResult<JsStr> {
    match args.first() {
        Some(Value::String(s)) => Ok(*s),
        _ => rt.type_error("the argument must be a string"),
    }
}

/// `ValidateUint8Array`.
fn uint8_array(rt: &mut Runtime, this: &Value, method: &str) -> JsResult<Gc> {
    if let Value::Object(g) = this
        && rt.typed_array(*g).is_some_and(|t| t.kind == TaKind::Uint8)
    {
        return Ok(*g);
    }
    rt.type_error(&format!(
        "Uint8Array.prototype.{method} requires a Uint8Array"
    ))
}

/// The bytes the array views (`GetUint8ArrayBytes`).
fn array_bytes(rt: &mut Runtime, g: Gc) -> JsResult<Vec<u8>> {
    let Some(len) = rt.ta_length(g) else {
        return rt.type_error("the typed array is detached or out of bounds");
    };
    let t = rt.typed_array(g).expect("typed array");
    // The copy, and what the caller makes of it: at most two digits a byte, and their string.
    rt.reserve_heap(5 * len)?;
    Ok(rt
        .buffer(t.buffer)
        .map(|b| b.bytes[t.offset..t.offset + len].to_vec())
        .unwrap_or_default())
}

/// Writes `bytes` at the start of the array (the caller checked they fit).
fn write_bytes(rt: &mut Runtime, g: Gc, bytes: &[u8]) {
    let t = rt.typed_array(g).expect("typed array");
    if let Some(b) = rt.buffer_mut(t.buffer) {
        b.bytes[t.offset..t.offset + bytes.len()].copy_from_slice(bytes);
    }
}

fn new_uint8_array(rt: &mut Runtime, bytes: &[u8]) -> JsResult<Value> {
    let p = rt.intrinsics.typed_arrays[TaKind::Uint8.index()].1;
    let g = rt.allocate_typed_array(TaKind::Uint8, p, bytes.len() as u64)?;
    write_bytes(rt, g, bytes);
    Ok(Value::Object(g))
}

fn syntax_error<T>(rt: &mut Runtime, what: &str) -> JsResult<T> {
    rt.syntax_error(&format!("invalid {what} string"))
}

const fn skip_whitespace(s: &[u16], mut i: usize) -> usize {
    while i < s.len() && matches!(s[i], 0x09 | 0x0A | 0x0C | 0x0D | 0x20) {
        i += 1;
    }
    i
}

fn sextet(c: u16) -> Option<u32> {
    let b = u8::try_from(c).ok()?;
    STANDARD
        .iter()
        .position(|&x| x == b)
        .and_then(|i| u32::try_from(i).ok())
}

/// `DecodeBase64Chunk`: `None` when `strict` and the padding bits are not zero.
fn decode_chunk(chunk: &[u32], strict: bool) -> Option<Vec<u8>> {
    let mut n = 0u32;
    for i in 0..4 {
        n = (n << 6) | chunk.get(i).copied().unwrap_or(0);
    }
    let b = n.to_be_bytes();
    let keep = match chunk.len() {
        2 => 1,
        3 => 2,
        _ => 3,
    };
    if strict && b[1 + keep..].iter().any(|&x| x != 0) {
        return None;
    }
    Some(b[1..=keep].to_vec())
}

/// `FromBase64`.
fn decode_base64(s: &[u16], url: bool, last: LastChunk, max: usize) -> Decoded {
    let mut out = Decoded {
        read: 0,
        bytes: Vec::new(),
        error: false,
    };
    if max == 0 {
        return out;
    }
    let mut chunk: Vec<u32> = Vec::with_capacity(4);
    let mut i = 0;
    let fail = |mut d: Decoded| {
        d.error = true;
        d
    };
    loop {
        i = skip_whitespace(s, i);
        if i == s.len() {
            if !chunk.is_empty() {
                match last {
                    LastChunk::StopBeforePartial => return out,
                    LastChunk::Loose if chunk.len() > 1 => {
                        out.bytes
                            .extend(decode_chunk(&chunk, false).unwrap_or_default());
                    }
                    _ => return fail(out),
                }
            }
            out.read = s.len();
            return out;
        }
        let mut c = s[i];
        i += 1;
        if c == u16::from(b'=') {
            if chunk.len() < 2 {
                return fail(out);
            }
            i = skip_whitespace(s, i);
            if chunk.len() == 2 {
                if i == s.len() {
                    if last == LastChunk::StopBeforePartial {
                        return out;
                    }
                    return fail(out);
                }
                if s[i] == u16::from(b'=') {
                    i = skip_whitespace(s, i + 1);
                }
            }
            if i < s.len() {
                return fail(out);
            }
            match decode_chunk(&chunk, last == LastChunk::Strict) {
                Some(b) => out.bytes.extend(b),
                None => return fail(out),
            }
            out.read = s.len();
            return out;
        }
        if url {
            if c == u16::from(b'+') || c == u16::from(b'/') {
                return fail(out);
            }
            if c == u16::from(b'-') {
                c = u16::from(b'+');
            } else if c == u16::from(b'_') {
                c = u16::from(b'/');
            }
        }
        let Some(v) = sextet(c) else {
            return fail(out);
        };
        let remaining = max - out.bytes.len();
        if (remaining == 1 && chunk.len() == 2) || (remaining == 2 && chunk.len() == 3) {
            return out;
        }
        chunk.push(v);
        if chunk.len() == 4 {
            out.bytes
                .extend(decode_chunk(&chunk, false).unwrap_or_default());
            chunk.clear();
            out.read = i;
            if out.bytes.len() == max {
                return out;
            }
        }
    }
}

fn hex_digit(c: u16) -> Option<u8> {
    let b = u8::try_from(c).ok()?;
    (b as char).to_digit(16).and_then(|d| u8::try_from(d).ok())
}

/// `FromHex`.
fn decode_hex(s: &[u16], max: usize) -> Decoded {
    let mut out = Decoded {
        read: 0,
        bytes: Vec::new(),
        error: false,
    };
    if !s.len().is_multiple_of(2) {
        out.error = true;
        return out;
    }
    while out.read < s.len() && out.bytes.len() < max {
        let (Some(h), Some(l)) = (hex_digit(s[out.read]), hex_digit(s[out.read + 1])) else {
            out.error = true;
            return out;
        };
        out.read += 2;
        out.bytes.push(h << 4 | l);
    }
    out
}

fn from_base64(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = string_arg(rt, args)?;
    let opts = options(rt, &arg(args, 1))?;
    let url = alphabet(rt, opts.as_ref())?;
    let last = last_chunk(rt, opts.as_ref())?;
    rt.text_room(s, 4)?;
    let d = decode_base64(s.units(&rt.heap), url, last, usize::MAX);
    if d.error {
        return syntax_error(rt, "base64");
    }
    new_uint8_array(rt, &d.bytes)
}

fn from_hex(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = string_arg(rt, args)?;
    rt.text_room(s, 4)?;
    let d = decode_hex(s.units(&rt.heap), usize::MAX);
    if d.error {
        return syntax_error(rt, "hex");
    }
    new_uint8_array(rt, &d.bytes)
}

fn to_base64(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let g = uint8_array(rt, this, "toBase64")?;
    let opts = options(rt, &arg(args, 0))?;
    let url = alphabet(rt, opts.as_ref())?;
    let omit = option(rt, opts.as_ref(), "omitPadding")?.truthy(&rt.heap);
    let bytes = array_bytes(rt, g)?;
    let table = if url { URL } else { STANDARD };
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        let digits = c.len() + 1;
        for k in 0..4 {
            if k < digits {
                out.push(char::from(table[((n >> (18 - 6 * k)) & 63) as usize]));
            } else if !omit {
                out.push('=');
            }
        }
    }
    Ok(Value::String(JsStr::from_text(out, &mut rt.heap)))
}

fn to_hex(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let g = uint8_array(rt, this, "toHex")?;
    let bytes = array_bytes(rt, g)?;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 15)]));
    }
    Ok(Value::String(JsStr::from_text(out, &mut rt.heap)))
}

/// Writes what was decoded, then throws on a syntax error or returns `{ read, written }`.
fn finish_set(rt: &mut Runtime, array: Gc, decoded: &Decoded, what: &str) -> JsResult<Value> {
    write_bytes(rt, array, &decoded.bytes);
    if decoded.error {
        return syntax_error(rt, what);
    }
    let result = rt.new_object();
    let read_key = rt.atoms.key_str("read");
    let written_key = rt.atoms.key_str("written");
    #[allow(clippy::cast_precision_loss)] // String lengths are far below 2^53.
    let (read, written) = (decoded.read as f64, decoded.bytes.len() as f64);
    rt.create_data_property_or_throw(result, read_key, Value::Number(read))?;
    rt.create_data_property_or_throw(result, written_key, Value::Number(written))?;
    Ok(Value::Object(result))
}

fn set_from_base64(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let g = uint8_array(rt, this, "setFromBase64")?;
    let s = string_arg(rt, args)?;
    let opts = options(rt, &arg(args, 1))?;
    let url = alphabet(rt, opts.as_ref())?;
    let last = last_chunk(rt, opts.as_ref())?;
    let Some(len) = rt.ta_length(g) else {
        return rt.type_error("the typed array is detached or out of bounds");
    };
    rt.text_room(s, 4)?;
    let d = decode_base64(s.units(&rt.heap), url, last, len);
    finish_set(rt, g, &d, "base64")
}

fn set_from_hex(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let g = uint8_array(rt, this, "setFromHex")?;
    let s = string_arg(rt, args)?;
    let Some(len) = rt.ta_length(g) else {
        return rt.type_error("the typed array is detached or out of bounds");
    };
    rt.text_room(s, 4)?;
    let d = decode_hex(s.units(&rt.heap), len);
    finish_set(rt, g, &d, "hex")
}

#[cfg(test)]
mod tests {
    use super::{LastChunk, decode_base64, decode_hex};

    fn b64(s: &str, last: LastChunk, max: usize) -> (usize, Vec<u8>, bool) {
        let u: Vec<u16> = s.encode_utf16().collect();
        let d = decode_base64(&u, false, last, max);
        (d.read, d.bytes, d.error)
    }

    #[test]
    fn base64_chunks_and_padding() {
        assert_eq!(b64("aGVsbG8=", LastChunk::Loose, usize::MAX).1, b"hello");
        assert_eq!(b64("aGVsbG8", LastChunk::Loose, usize::MAX).1, b"hello");
        assert!(b64("aGVsbG8", LastChunk::Strict, usize::MAX).2);
        assert_eq!(
            b64("aGVsbG8", LastChunk::StopBeforePartial, usize::MAX),
            (4, b"hel".to_vec(), false)
        );
        assert!(b64("aGVsbG9=", LastChunk::Strict, usize::MAX).2);
        assert_eq!(
            b64(" aG Vs\nbG8= ", LastChunk::Loose, usize::MAX).1,
            b"hello"
        );
        assert_eq!(b64("aGVsbG8=", LastChunk::Loose, 2), (0, Vec::new(), false));
        assert_eq!(
            b64("aGVsbG8=", LastChunk::Loose, 3),
            (4, b"hel".to_vec(), false)
        );
        assert!(b64("a", LastChunk::Loose, usize::MAX).2);
    }

    #[test]
    fn hex() {
        let u: Vec<u16> = "0aFf".encode_utf16().collect();
        assert_eq!(decode_hex(&u, usize::MAX).bytes, vec![0x0a, 0xff]);
        assert!(decode_hex(&u[..3], usize::MAX).error);
    }
}
