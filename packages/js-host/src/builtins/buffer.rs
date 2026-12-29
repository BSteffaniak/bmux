//! The functions of the host under Node's `buffer` and `string_decoder`: text to bytes and back,
//! searching, comparing, copying, and numbers in bytes.
//!
//! What scripts give is checked here once more: a range is cut to the bytes there are, and room
//! for a result is asked for before it is made.

use bmux_js::heap::StrUnits;
use bmux_js::host::Rooted;
use bmux_js::module::ModuleFailure;
use bmux_js::value::Throw;
use bmux_js::{Gc, JsResult, Runtime, Value};
use memchr::memmem;

use crate::modules::exception;

/// The longest string `Buffer` makes, as in Node (`buffer.constants.MAX_STRING_LENGTH`).
const MAX_STRING: usize = 536_870_888;

/// What bytes and text are to each other. `buffer.js` has the names, in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    Utf8,
    Ucs2,
    Latin1,
    Ascii,
    Base64,
    Base64Url,
    Hex,
}

const ENCODINGS: [Encoding; 7] = [
    Encoding::Utf8,
    Encoding::Ucs2,
    Encoding::Latin1,
    Encoding::Ascii,
    Encoding::Base64,
    Encoding::Base64Url,
    Encoding::Hex,
];

/// `$body` with `$units` as an iterator of the UTF-16 code units of `$text`.
macro_rules! with_units {
    ($text:expr, $units:ident => $body:expr) => {
        match $text {
            StrUnits::Latin1(bytes) => {
                let $units = bytes.iter().map(|&b| u16::from(b));
                $body
            }
            StrUnits::Utf16(units) => {
                let $units = units.iter().copied();
                $body
            }
        }
    };
}

/// The value of a base64 digit of either alphabet.
const fn sextet(unit: u16) -> Option<u32> {
    Some(match unit {
        0x41..=0x5a => unit as u32 - 0x41,
        0x61..=0x7a => unit as u32 - 0x61 + 26,
        0x30..=0x39 => unit as u32 - 0x30 + 52,
        0x2b | 0x2d => 62,
        0x2f | 0x5f => 63,
        _ => return None,
    })
}

/// Up to `max` bytes of base64 text: what is no digit is left out, `=` ends it. As in Node, only
/// the low byte of a character counts.
pub fn from_base64(units: impl Iterator<Item = u16>, max: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let (mut bits, mut count) = (0_u32, 0);
    for unit in units {
        let unit = unit & 0xff;
        if unit == 0x3d || out.len() == max {
            break;
        }
        let Some(value) = sextet(unit) else {
            continue;
        };
        bits = bits << 6 | value;
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count).to_le_bytes()[0]);
            bits &= (1 << count) - 1;
        }
    }
    out
}

/// As in Node, only the low byte of a character counts.
fn hex_digit(unit: u16) -> Option<u8> {
    let digit = char::from(unit.to_le_bytes()[0]).to_digit(16)?;
    u8::try_from(digit).ok()
}

/// Up to `max` bytes of hexadecimal text, to the first pair that is none.
fn from_hex(mut units: impl Iterator<Item = u16>, max: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < max
        && let (Some(high), Some(low)) = (units.next(), units.next())
        && let (Some(high), Some(low)) = (hex_digit(high), hex_digit(low))
    {
        out.push(high << 4 | low);
    }
    out
}

/// Up to `max` bytes of `units` in UTF-8, in whole characters. Lone surrogates are U+FFFD.
fn to_utf8(units: impl Iterator<Item = u16>, max: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for unit in char::decode_utf16(units) {
        let mut place = [0; 4];
        let bytes = unit
            .unwrap_or(char::REPLACEMENT_CHARACTER)
            .encode_utf8(&mut place)
            .as_bytes();
        if out.len() + bytes.len() > max {
            break;
        }
        out.extend_from_slice(bytes);
    }
    out
}

/// Up to `max` bytes of `text`.
fn encode(text: StrUnits<'_>, encoding: Encoding, max: usize) -> Vec<u8> {
    let plain = |bytes: &[u8]| bytes[..bytes.len().min(max)].to_vec();
    match (encoding, text) {
        (Encoding::Latin1 | Encoding::Ascii, StrUnits::Latin1(bytes)) => plain(bytes),
        (Encoding::Utf8, StrUnits::Latin1(bytes)) if bytes.is_ascii() => plain(bytes),
        (Encoding::Latin1 | Encoding::Ascii, StrUnits::Utf16(units)) => {
            units.iter().take(max).map(|u| u.to_le_bytes()[0]).collect()
        }
        (Encoding::Utf8, _) => with_units!(text, units => to_utf8(units, max)),
        (Encoding::Ucs2, _) => {
            with_units!(text, units => units.take(max / 2).flat_map(u16::to_le_bytes).collect())
        }
        (Encoding::Base64 | Encoding::Base64Url, _) => {
            with_units!(text, units => from_base64(units, max))
        }
        (Encoding::Hex, _) => with_units!(text, units => from_hex(units, max)),
    }
}

/// How many bytes `text` takes; for base64 by its length alone, as in Node.
fn encoded_length(text: StrUnits<'_>, encoding: Encoding) -> usize {
    let length = text.len();
    match encoding {
        Encoding::Utf8 => match text {
            StrUnits::Latin1(bytes) => length + bytes.iter().filter(|b| !b.is_ascii()).count(),
            StrUnits::Utf16(units) => char::decode_utf16(units.iter().copied())
                .map(|unit| unit.map_or(3, char::len_utf8))
                .sum(),
        },
        Encoding::Ucs2 => length * 2,
        Encoding::Latin1 | Encoding::Ascii => length,
        Encoding::Base64 | Encoding::Base64Url => {
            let padding = |back: usize| {
                length > back && with_units!(text, units => units.rev().nth(back - 1)) == Some(0x3d)
            };
            let marks = match (padding(1), padding(2)) {
                (true, true) => 2,
                (true, false) => 1,
                _ => 0,
            };
            (length - marks) * 3 / 4
        }
        Encoding::Hex => length / 2,
    }
}

fn to_base64(bytes: &[u8], url: bool) -> Vec<u8> {
    let digits: &[u8; 64] = if url {
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
    } else {
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
    };
    let mut out = Vec::with_capacity(bytes.len().div_ceil(3) * 4);
    let digit = |bits: u32, at: u32| digits[(bits >> at & 63) as usize];
    let (triples, rest) = bytes.as_chunks::<3>();
    for &[a, b, c] in triples {
        let bits = u32::from_be_bytes([0, a, b, c]);
        out.extend([
            digit(bits, 18),
            digit(bits, 12),
            digit(bits, 6),
            digit(bits, 0),
        ]);
    }
    if let Some(&a) = rest.first() {
        let b = rest.get(1).copied();
        let bits = u32::from_be_bytes([0, a, b.unwrap_or(0), 0]);
        out.extend([digit(bits, 18), digit(bits, 12)]);
        if b.is_some() {
            out.push(digit(bits, 6));
        }
        while !url && !out.len().is_multiple_of(4) {
            out.push(b'=');
        }
    }
    out
}

fn to_hex(bytes: &[u8]) -> Vec<u8> {
    let digit = |b: u8| b"0123456789abcdef"[usize::from(b)];
    bytes
        .iter()
        .flat_map(|b| [digit(b >> 4), digit(b & 15)])
        .collect()
}

/// Decoded text, one byte a character if that is enough.
#[derive(Debug, PartialEq, Eq)]
enum Text {
    Latin1(Vec<u8>),
    Utf16(Vec<u16>),
}

fn decode(bytes: &[u8], encoding: Encoding) -> Text {
    match encoding {
        Encoding::Utf8 if bytes.is_ascii() => Text::Latin1(bytes.to_vec()),
        Encoding::Utf8 => {
            let mut units = Vec::with_capacity(bytes.len());
            for chunk in bytes.utf8_chunks() {
                units.extend(chunk.valid().encode_utf16());
                if !chunk.invalid().is_empty() {
                    units.push(0xfffd);
                }
            }
            Text::Utf16(units)
        }
        Encoding::Ucs2 => {
            let (pairs, _) = bytes.as_chunks::<2>();
            Text::Utf16(pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect())
        }
        Encoding::Latin1 => Text::Latin1(bytes.to_vec()),
        Encoding::Ascii => Text::Latin1(bytes.iter().map(|b| b & 0x7f).collect()),
        Encoding::Base64 => Text::Latin1(to_base64(bytes, false)),
        Encoding::Base64Url => Text::Latin1(to_base64(bytes, true)),
        Encoding::Hex => Text::Latin1(to_hex(bytes)),
    }
}

/// How many bytes at the end of `bytes` may be the start of a character, and how many it takes.
fn unfinished(bytes: &[u8], encoding: Encoding) -> (usize, usize) {
    match encoding {
        Encoding::Utf8 => {
            let last = bytes.iter().rev().take(3);
            let Some(back) = last.clone().position(|b| b & 0xc0 != 0x80) else {
                return (0, 0);
            };
            let whole = match last.clone().nth(back) {
                Some(0xc0..=0xdf) => 2,
                Some(0xe0..=0xef) => 3,
                Some(0xf0..=0xf7) => 4,
                _ => 0,
            };
            if back + 1 < whole {
                (back + 1, whole)
            } else {
                (0, 0)
            }
        }
        Encoding::Ucs2 => {
            let (pairs, odd) = bytes.as_chunks::<2>();
            match pairs.last() {
                _ if !odd.is_empty() => (1, 2),
                Some([_, 0xd8..=0xdb]) => (2, 4),
                _ => (0, 0),
            }
        }
        Encoding::Base64 | Encoding::Base64Url => match bytes.len() % 3 {
            0 => (0, 0),
            rest => (rest, 3),
        },
        _ => (0, 0),
    }
}

/// Where a search for `needle` bytes from `offset` (from the end if negative) starts in `length`
/// bytes, or its result.
fn search_start(length: usize, needle: usize, offset: i64, forward: bool) -> Result<usize, i64> {
    let size = i64::try_from(length).unwrap_or(i64::MAX);
    let wanted = i64::try_from(needle).unwrap_or(i64::MAX);
    let from = if offset >= 0 {
        if offset.saturating_add(wanted) <= size {
            offset
        } else if needle == 0 {
            size
        } else if forward {
            -1
        } else {
            size - 1
        }
    } else if offset + size >= 0 {
        size + offset
    } else if forward || needle == 0 {
        0
    } else {
        -1
    };
    if needle == 0 {
        return Err(from);
    }
    match usize::try_from(from) {
        Ok(from) if needle <= length && (!forward || from + needle <= length) => Ok(from),
        _ => Err(-1),
    }
}

/// Where `needle` is in `bytes`: the first place from `offset` on, or the last one up to it.
/// Text of two bytes a character is only looked for where characters begin.
fn find(bytes: &[u8], needle: &[u8], offset: i64, wide: bool, forward: bool) -> i64 {
    let from = match search_start(bytes.len(), needle.len(), offset, forward) {
        Ok(from) => from,
        Err(result) => return result,
    };
    let found = if wide {
        let (units, _) = bytes.as_chunks::<2>();
        let (wanted, _) = needle.as_chunks::<2>();
        if units.len() < wanted.len() || wanted.is_empty() {
            return -1;
        }
        let at = if forward {
            let from = from / 2;
            units
                .windows(wanted.len())
                .skip(from)
                .position(|w| w == wanted)
                .map(|at| at + from)
        } else {
            let last = (from / 2).min(units.len() - wanted.len());
            units[..last + wanted.len()]
                .windows(wanted.len())
                .rposition(|w| w == wanted)
        };
        at.map(|at| at * 2)
    } else if forward {
        memmem::find(&bytes[from..], needle).map(|at| at + from)
    } else {
        memmem::rfind(&bytes[..(from + needle.len()).min(bytes.len())], needle)
    };
    found.and_then(|at| i64::try_from(at).ok()).unwrap_or(-1)
}

/// Fills `bytes` with `pattern` again and again.
fn fill(bytes: &mut [u8], pattern: &[u8]) {
    match *pattern {
        [] => {}
        [byte] => bytes.fill(byte),
        _ => {
            for part in bytes.chunks_mut(pattern.len()) {
                part.copy_from_slice(&pattern[..part.len()]);
            }
        }
    }
}

/// How a number lies in bytes.
#[derive(Clone, Copy)]
struct Layout {
    size: usize,
    big: bool,
    kind: Kind,
}

#[derive(Clone, Copy)]
enum Kind {
    Unsigned,
    Signed,
    Float,
}

impl Layout {
    /// The least and the greatest value; nothing bounds floating-point numbers.
    fn range(self) -> (f64, f64) {
        let bits = i32::try_from(8 * self.size).unwrap_or(0);
        match self.kind {
            Kind::Float => (f64::NEG_INFINITY, f64::INFINITY),
            Kind::Unsigned => (0.0, 2_f64.powi(bits) - 1.0),
            Kind::Signed => (-2_f64.powi(bits - 1), 2_f64.powi(bits - 1) - 1.0),
        }
    }

    #[allow(clippy::cast_precision_loss)] // At most 48 bits.
    fn read(self, bytes: &[u8]) -> f64 {
        let mut whole = [0; 8];
        whole[..self.size].copy_from_slice(bytes);
        if self.big {
            whole[..self.size].reverse();
        }
        let bits = u64::from_le_bytes(whole);
        match self.kind {
            Kind::Unsigned => bits as f64,
            Kind::Signed => {
                let above = 64 - 8 * self.size;
                ((bits << above).cast_signed() >> above) as f64
            }
            Kind::Float if self.size == 4 => {
                let [a, b, c, d, ..] = whole;
                f64::from(f32::from_le_bytes([a, b, c, d]))
            }
            Kind::Float => f64::from_bits(bits),
        }
    }

    fn write(self, value: f64, bytes: &mut [u8]) {
        #[allow(clippy::cast_possible_truncation)] // The nearest is what is meant.
        let whole = match self.kind {
            Kind::Float if self.size == 4 => u64::from((value as f32).to_bits()),
            Kind::Float => value.to_bits(),
            _ => (value as i64).cast_unsigned(),
        };
        let whole = whole.to_le_bytes();
        bytes.copy_from_slice(&whole[..self.size]);
        if self.big {
            bytes.reverse();
        }
    }
}

/// A place in bytes: a whole number that is not negative. Missing ones are 0.
fn place(value: Option<&Value>) -> Option<usize> {
    match value {
        None | Some(Value::Undefined) => Some(0),
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Checked.
        Some(Value::Number(n)) if *n >= 0.0 && n.fract() == 0.0 && *n < 4_294_967_296.0 => {
            Some(*n as usize)
        }
        _ => None,
    }
}

fn at(args: &[Value], i: usize) -> Value {
    args.get(i).cloned().unwrap_or_default()
}

/// The place in argument `i`; what is none is behind all bytes.
fn end(args: &[Value], i: usize) -> usize {
    place(args.get(i)).unwrap_or(usize::MAX)
}

#[allow(clippy::cast_precision_loss)] // Sizes are far below 2^53.
const fn number(value: usize) -> Value {
    Value::Number(value as f64)
}

fn encoding(args: &[Value], i: usize) -> Encoding {
    let chosen = place(args.get(i)).and_then(|at| ENCODINGS.get(at));
    chosen.copied().unwrap_or(Encoding::Utf8)
}

/// The part from `from` to `to`, as far as it is there.
fn part(bytes: &[u8], from: usize, to: usize) -> &[u8] {
    let to = to.min(bytes.len());
    &bytes[from.min(to)..to]
}

fn part_mut(bytes: &mut [u8], from: usize, to: usize) -> &mut [u8] {
    let to = to.min(bytes.len());
    &mut bytes[from.min(to)..to]
}

/// The bytes of a string or view, up to `max`, after asking for the room they take.
fn bytes_from(
    rt: &mut Runtime,
    value: &Value,
    encoding: Encoding,
    max: usize,
) -> JsResult<Vec<u8>> {
    if let Value::String(text) = value {
        let size = encoded_length(rt.string_parts(*text), encoding);
        rt.want_room(size.min(max))?;
        return Ok(encode(rt.string_parts(*text), encoding, max));
    }
    let size = rt.bytes_of(value).map_or(0, <[u8]>::len).min(max);
    rt.want_room(size)?;
    Ok(rt
        .bytes_of(value)
        .map_or_else(Vec::new, |b| part(b, 0, size).to_vec()))
}

fn too_long(rt: &mut Runtime) -> Throw {
    let failure = ModuleFailure {
        class: "Error",
        message: format!("Cannot create a string longer than {MAX_STRING:#x} characters"),
        code: Some("ERR_STRING_TOO_LONG"),
    };
    exception(rt, &failure)
}

/// `(bytes, encoding, from, to)`: the text of that part.
fn text_of(rt: &mut Runtime, args: &[Value]) -> JsResult<Value> {
    let encoding = encoding(args, 1);
    let (from, to) = (end(args, 2), end(args, 3));
    let view = at(args, 0);
    let size = rt.bytes_of(&view).map_or(0, |b| part(b, from, to).len());
    let (least, most) = match encoding {
        // The characters of UTF-8 can take three bytes each; then two bytes hold them.
        Encoding::Utf8 => (size / 3, size * 2),
        Encoding::Ucs2 => (size / 2, size),
        Encoding::Latin1 | Encoding::Ascii => (size, size),
        Encoding::Base64 | Encoding::Base64Url => (size / 3 * 4, size / 3 * 4 + 4),
        Encoding::Hex => (size * 2, size * 2),
    };
    if least > MAX_STRING {
        return Err(too_long(rt));
    }
    // Decoded, and then as a string.
    rt.want_room(2 * most)?;
    let decoded = decode(
        rt.bytes_of(&view).map_or(&[], |b| part(b, from, to)),
        encoding,
    );
    let length = match &decoded {
        Text::Latin1(text) => text.len(),
        Text::Utf16(units) => units.len(),
    };
    if length > MAX_STRING {
        return Err(too_long(rt));
    }
    Ok(match decoded {
        Text::Latin1(text) => rt.string_from_latin1(&text),
        Text::Utf16(units) => rt.string_from_units(&units),
    })
}

/// The functions `buffer.js` is made of. `prototype` is that of buffers.
pub fn functions(rt: &mut Runtime, prototype: &Value) -> Value {
    let roots = rt.root_table();
    let functions = rt.new_object();
    let _kept = roots.root(Value::Object(functions));
    let prototype = roots.root(prototype.clone());
    // `(text, encoding)`: a new buffer.
    rt.define_function(functions, "from", 2, move |rt, _, args| {
        let bytes = bytes_from(rt, &at(args, 0), encoding(args, 1), usize::MAX)?;
        rt.new_uint8_array_with(&prototype.value(), &bytes)
    });
    rt.define_function(functions, "text", 4, |rt, _, args| text_of(rt, args));
    // `(bytes, text, encoding, from, count)`: how many were written.
    rt.define_function(functions, "write", 5, |rt, _, args| {
        let view = at(args, 0);
        let (from, count) = (end(args, 3), end(args, 4));
        let room = rt
            .bytes_of(&view)
            .map_or(0, |b| part(b, from, usize::MAX).len());
        let bytes = bytes_from(rt, &at(args, 1), encoding(args, 2), room.min(count))?;
        if let Some(target) = rt.bytes_of_mut(&view) {
            part_mut(target, from, from.saturating_add(bytes.len())).copy_from_slice(&bytes);
        }
        Ok(number(bytes.len()))
    });
    rt.define_function(functions, "lengthOf", 2, |rt, _, args| {
        let Some(Value::String(text)) = args.first() else {
            return Ok(number(0));
        };
        Ok(number(encoded_length(
            rt.string_parts(*text),
            encoding(args, 1),
        )))
    });
    define_parts(rt, functions);
    // `(prototype, badRead, badWrite)`: the methods that read and write numbers.
    rt.define_function(functions, "numbers", 3, |rt, _, args| {
        define_numbers(rt, args)?;
        Ok(Value::Undefined)
    });
    Value::Object(functions)
}

/// The names and layouts of numbers. Those without a size are of as many bytes as is asked for.
const NUMBERS: [(&str, Kind, usize); 10] = [
    ("UInt", Kind::Unsigned, 0),
    ("UInt8", Kind::Unsigned, 1),
    ("UInt16", Kind::Unsigned, 2),
    ("UInt32", Kind::Unsigned, 4),
    ("Int", Kind::Signed, 0),
    ("Int8", Kind::Signed, 1),
    ("Int16", Kind::Signed, 2),
    ("Int32", Kind::Signed, 4),
    ("Float", Kind::Float, 4),
    ("Double", Kind::Float, 8),
];

fn define_numbers(rt: &mut Runtime, args: &[Value]) -> JsResult<()> {
    let Value::Object(prototype) = at(args, 0) else {
        return Ok(());
    };
    let roots = rt.root_table();
    let (bad_read, bad_write) = (roots.root(at(args, 1)), roots.root(at(args, 2)));
    for (name, kind, size) in NUMBERS {
        for (order, big) in [("LE", false), ("BE", true)] {
            let order = if size == 1 { "" } else { order };
            if size == 1 && big {
                continue;
            }
            let layout = Layout { size, big, kind };
            let read = format!("read{name}{order}");
            let failed = bad_read.clone();
            let reader = rt.create_function(&read, 1, move |rt, this, args| {
                read_number(rt, this, args, layout, &failed)
            });
            let write = format!("write{name}{order}");
            let failed = bad_write.clone();
            let writer = rt.create_function(&write, 1, move |rt, this, args| {
                write_number(rt, this, args, layout, &failed)
            });
            for (name, method) in [(read, reader), (write, writer)] {
                let key = rt.key(&name);
                rt.create_data_property(prototype, key, method.clone())?;
                let other = name.replace("UInt", "Uint");
                if other != name {
                    let key = rt.key(&other);
                    rt.create_data_property(prototype, key, method)?;
                }
            }
        }
    }
    Ok(())
}

/// `layout`, or that of as many bytes as argument `i` says.
fn with_count(layout: Layout, args: &[Value], i: usize) -> Option<Layout> {
    if layout.size > 0 {
        return Some(layout);
    }
    let size = place(args.get(i)).filter(|size| (1..=6).contains(size))?;
    // Where they are must be said, too.
    let said = !matches!(args.get(i - 1), None | Some(Value::Undefined));
    said.then_some(Layout { size, ..layout })
}

/// The size a call is about, and whether that was an argument, for the errors.
fn asked(layout: Layout, args: &[Value], i: usize) -> [Value; 2] {
    if layout.size > 0 {
        [number(layout.size), Value::Bool(false)]
    } else {
        [at(args, i), Value::Bool(true)]
    }
}

/// `(place, size)`
fn read_number(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    layout: Layout,
    failed: &Rooted,
) -> JsResult<Value> {
    if let Some(layout) = with_count(layout, args, 1)
        && let Some(from) = place(args.first())
        && let Some(bytes) = rt.bytes_of(this)
        && let Some(bytes) = bytes.get(from..from + layout.size)
    {
        return Ok(Value::Number(layout.read(bytes)));
    }
    let [size, chosen] = asked(layout, args, 1);
    rt.call(&failed.value(), this, &[at(args, 0), size, chosen])
}

/// `(value, place, size)`
fn write_number(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    layout: Layout,
    failed: &Rooted,
) -> JsResult<Value> {
    let value = rt.to_number(&at(args, 0))?;
    let sized = with_count(layout, args, 2);
    if let Some(layout) = sized
        && let (low, high) = layout.range()
        && !(value < low || value > high)
        && let Some(from) = place(args.get(1))
        && let Some(bytes) = rt.bytes_of_mut(this)
        && let Some(bytes) = bytes.get_mut(from..from + layout.size)
    {
        layout.write(value, bytes);
        return Ok(number(from + layout.size));
    }
    let [size, chosen] = asked(layout, args, 2);
    let count = end(args, 2).min(6);
    let of_count = if layout.size > 0 {
        layout
    } else {
        Layout {
            size: count,
            ..layout
        }
    };
    let (low, high) = of_count.range();
    let args = [
        Value::Number(value),
        at(args, 1),
        size,
        chosen,
        Value::Number(low),
        Value::Number(high),
    ];
    rt.call(&failed.value(), this, &args)
}

/// Those that look at and change bytes.
fn define_parts(rt: &mut Runtime, functions: Gc) {
    // `(bytes, value, from, encoding, forward)`: where a string, view or byte is, or -1.
    rt.define_function(functions, "find", 5, |rt, _, args| {
        let (value, encoding) = (at(args, 1), encoding(args, 3));
        #[allow(clippy::cast_possible_truncation)] // Saturates.
        let from = rt.to_number(&at(args, 2))? as i64;
        let forward = matches!(args.get(4), Some(Value::Bool(true)));
        let needle = if let Value::Number(_) = value {
            vec![rt.to_uint32(&value)?.to_le_bytes()[0]]
        } else {
            bytes_from(rt, &value, encoding, usize::MAX)?
        };
        let wide = encoding == Encoding::Ucs2 && !matches!(value, Value::Number(_));
        let bytes = rt.bytes_of(&at(args, 0)).unwrap_or_default();
        #[allow(clippy::cast_precision_loss)] // Sizes are far below 2^53.
        let found = find(bytes, &needle, from, wide, forward) as f64;
        Ok(Value::Number(found))
    });
    // `(one, other, from, to, from, to)`: -1, 0 or 1.
    rt.define_function(functions, "compare", 6, |rt, _, args| {
        let bytes = |value: usize, range: usize| {
            let bytes = args.get(value).and_then(|view| rt.bytes_of(view));
            part(
                bytes.unwrap_or_default(),
                end(args, range),
                end(args, range + 1),
            )
        };
        let order = bytes(0, 2).cmp(bytes(1, 4));
        Ok(Value::Number(f64::from(order as i8)))
    });
    // `(source, target, at, from, to)`: how many were copied.
    rt.define_function(functions, "copy", 5, |rt, _, args| {
        let (source, target) = (at(args, 0), at(args, 1));
        let (to, from) = (end(args, 2), end(args, 3));
        let room = rt
            .bytes_of(&target)
            .map_or(0, |b| part(b, to, usize::MAX).len());
        let until = end(args, 4).min(from.saturating_add(room));
        let size = rt
            .bytes_of(&source)
            .map_or(0, |b| part(b, from, until).len());
        // They may be parts of the same buffer.
        rt.want_room(size)?;
        let bytes = rt
            .bytes_of(&source)
            .map_or_else(Vec::new, |b| part(b, from, until).to_vec());
        if let Some(target) = rt.bytes_of_mut(&target) {
            part_mut(target, to, to.saturating_add(size)).copy_from_slice(&bytes);
        }
        Ok(number(size))
    });
    // `(bytes, value, encoding, from, to)`: whether there was something to fill them with.
    rt.define_function(functions, "fill", 5, |rt, _, args| {
        let (view, from, to) = (at(args, 0), end(args, 3), end(args, 4));
        let size = rt.bytes_of(&view).map_or(0, |b| part(b, from, to).len());
        let pattern = bytes_from(rt, &at(args, 1), encoding(args, 2), usize::MAX)?;
        if let Some(bytes) = rt.bytes_of_mut(&view) {
            fill(part_mut(bytes, from, to), &pattern);
        }
        Ok(Value::Bool(size == 0 || !pattern.is_empty()))
    });
    // `(bytes, size)`: turns around each `size` bytes.
    rt.define_function(functions, "swap", 2, |rt, _, args| {
        let size = end(args, 1).clamp(1, 8);
        if let Some(bytes) = rt.bytes_of_mut(&at(args, 0)) {
            bytes.chunks_exact_mut(size).for_each(<[u8]>::reverse);
        }
        Ok(Value::Undefined)
    });
    rt.define_function(functions, "isAscii", 1, |rt, _, args| {
        let ascii = rt.bytes_of(&at(args, 0)).is_none_or(<[u8]>::is_ascii);
        Ok(Value::Bool(ascii))
    });
    rt.define_function(functions, "isUtf8", 1, |rt, _, args| {
        let bytes = rt.bytes_of(&at(args, 0)).unwrap_or_default();
        Ok(Value::Bool(std::str::from_utf8(bytes).is_ok()))
    });
    // `(bytes, encoding)`: how many bytes at the end wait for more, times 8, plus how many the
    // character takes.
    rt.define_function(functions, "unfinished", 2, |rt, _, args| {
        let bytes = rt.bytes_of(&at(args, 0)).unwrap_or_default();
        let (waiting, whole) = unfinished(bytes, encoding(args, 1));
        Ok(number(waiting * 8 + whole))
    });
    // `(object, hidden, target)`: puts the properties of `object` that are no elements into
    // `target`; whether there are any.
    rt.define_function(functions, "extras", 3, |rt, _, args| {
        let (Value::Object(object), Value::Object(target)) = (at(args, 0), at(args, 2)) else {
            return Ok(Value::Bool(false));
        };
        let hidden = matches!(args.get(1), Some(Value::Bool(true)));
        let mut any = false;
        for key in rt.own_property_keys(object)? {
            if matches!(key, bmux_js::value::PropertyKey::Index(_)) {
                continue;
            }
            let property = rt.get_own_property(object, key)?;
            if property.is_some_and(|p| hidden || p.enumerable == Some(true)) {
                let value = rt.get_v(&Value::Object(object), key)?;
                rt.create_data_property(target, key, value)?;
                any = true;
            }
        }
        Ok(Value::Bool(any))
    });
}

#[cfg(test)]
mod tests {
    use super::{
        Encoding, Kind, Layout, StrUnits, Text, decode, encode, encoded_length, find, unfinished,
    };

    fn encoded(text: &str, encoding: Encoding, max: usize) -> Vec<u8> {
        let units: Vec<u16> = text.encode_utf16().collect();
        let bytes = encode(StrUnits::Utf16(&units), encoding, max);
        if let Ok(latin1) = units
            .iter()
            .map(|&u| u8::try_from(u))
            .collect::<Result<Vec<_>, _>>()
        {
            assert_eq!(encode(StrUnits::Latin1(&latin1), encoding, max), bytes);
        }
        bytes
    }

    #[test]
    fn text_becomes_whole_characters() {
        assert_eq!(encoded("a\u{20ac}b", Encoding::Utf8, 3), b"a");
        assert_eq!(
            encoded("a\u{20ac}b", Encoding::Utf8, 4),
            "a\u{20ac}".as_bytes()
        );
        assert_eq!(encoded("\u{e9}b", Encoding::Utf8, 9), "\u{e9}b".as_bytes());
        assert_eq!(encoded("ab", Encoding::Ucs2, 3), b"a\0");
        assert_eq!(encoded("\u{141}", Encoding::Latin1, 9), b"A");
        assert_eq!(encoded("61 6", Encoding::Hex, 9), b"a");
        assert_eq!(encoded("616", Encoding::Hex, 9), b"a");
        assert_eq!(encoded("6162", Encoding::Hex, 1), b"a");
        assert_eq!(
            encode(StrUnits::Utf16(&[0xd83d]), Encoding::Utf8, 9),
            "\u{fffd}".as_bytes()
        );
    }

    #[test]
    fn base64_takes_what_node_takes() {
        for (text, bytes) in [
            ("YWJj", "abc"),
            ("YW Jj\n!ZGVm", "abcdef"),
            ("YQ", "a"),
            ("YWI=", "ab"),
            ("YQ==YQ==", "a"),
            ("Y", ""),
            ("=", ""),
        ] {
            assert_eq!(
                encoded(text, Encoding::Base64, 99),
                bytes.as_bytes(),
                "{text}"
            );
        }
        assert_eq!(encoded("_-+/", Encoding::Base64Url, 99), [0xff, 0xef, 0xbf]);
        assert_eq!(encoded("YWJj", Encoding::Base64, 2), b"ab");
        for size in 0..5 {
            let bytes = &[0xfb, 0xff, 0x61, 0x62, 0x63][..size];
            for encoding in [Encoding::Base64, Encoding::Base64Url] {
                let Text::Latin1(text) = decode(bytes, encoding) else {
                    panic!("base64 is ASCII");
                };
                assert_eq!(encode(StrUnits::Latin1(&text), encoding, 99), bytes);
                assert_eq!(encoded_length(StrUnits::Latin1(&text), encoding), size);
            }
        }
    }

    #[test]
    fn searches_begin_where_they_are_told() {
        let bytes = b"abcabc";
        assert_eq!(find(bytes, b"c", 3, false, true), 5);
        assert_eq!(find(bytes, b"c", -9, false, true), 2);
        assert_eq!(find(bytes, b"c", 9, false, true), -1);
        assert_eq!(find(bytes, b"a", 2, false, false), 0);
        assert_eq!(find(bytes, b"bc", -1, false, false), 4);
        assert_eq!(find(bytes, b"a", -7, false, false), -1);
        assert_eq!(find(bytes, b"", 9, false, true), 6);
        assert_eq!(find(b"", b"a", 0, false, false), -1);
        assert_eq!(find(b"\0a\0a\0", b"a\0", 0, true, true), -1);
        assert_eq!(find(b"a\0b\0a\0", b"a\0", 9, true, false), 4);
        assert_eq!(find(b"a", b"a\0", 0, true, true), -1);
    }

    #[test]
    fn unfinished_characters_are_counted() {
        assert_eq!(unfinished(b"a\xe2\x82", Encoding::Utf8), (2, 3));
        assert_eq!(unfinished(b"\xe2\x82\xac", Encoding::Utf8), (0, 0));
        assert_eq!(unfinished(b"\x80\x80\x80\x80", Encoding::Utf8), (0, 0));
        assert_eq!(unfinished(b"\xf0\x9f\x98", Encoding::Utf8), (3, 4));
        assert_eq!(unfinished(b"a\0\x3d\xd8", Encoding::Ucs2), (2, 4));
        assert_eq!(unfinished(b"a\0b", Encoding::Ucs2), (1, 2));
        assert_eq!(unfinished(b"abcd", Encoding::Base64), (1, 3));
    }

    #[test]
    fn numbers_go_in_and_out() {
        for (kind, big, value, bytes) in [
            (Kind::Unsigned, true, 258.0, &[1, 2][..]),
            (Kind::Signed, false, -2.0, &[254, 255, 255]),
            (
                Kind::Unsigned,
                true,
                1_108_152_157_446.0,
                &[1, 2, 3, 4, 5, 6],
            ),
            (Kind::Float, true, 1.5, &[0x3f, 0xc0, 0, 0]),
            (Kind::Float, false, -2.0, &[0, 0, 0, 0, 0, 0, 0, 0xc0]),
        ] {
            let layout = Layout {
                size: bytes.len(),
                big,
                kind,
            };
            let mut out = vec![0; layout.size];
            layout.write(value, &mut out);
            assert_eq!(out, bytes);
            assert_eq!(layout.read(bytes).to_bits(), value.to_bits());
        }
        let layout = |kind, size| Layout {
            size,
            big: false,
            kind,
        };
        assert_eq!(layout(Kind::Signed, 1).range(), (-128.0, 127.0));
        assert_eq!(layout(Kind::Unsigned, 2).range(), (0.0, 65535.0));
    }
}
