//! `String` and `String.prototype`.

use std::fmt::Write as _;

use super::iterator::create_string_iterator;
use super::{arg, make_ctor};
use crate::atoms::{names, symbols};
use crate::object::ObjectKind;
use crate::runtime::Runtime;
use crate::string::JsStr;
use crate::value::{JsResult, PropertyKey, Value};

pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let sp = rt.new_object_with(Some(op), ObjectKind::String(JsStr::empty(&rt.heap)));
    rt.intrinsics.string_prototype = sp;
    let s = make_ctor(rt, "String", 1, string_ctor, sp);
    rt.intrinsics.string = s;
    rt.define_method(s, "fromCharCode", 1, from_char_code);
    rt.define_method(s, "fromCodePoint", 1, from_code_point);
    rt.define_method(s, "raw", 1, raw);
    let methods: &[(&str, u32, crate::object::NativeFnPtr)] = &[
        ("at", 1, at),
        ("charAt", 1, char_at),
        ("charCodeAt", 1, char_code_at),
        ("codePointAt", 1, code_point_at),
        ("concat", 1, concat),
        ("endsWith", 1, ends_with),
        ("includes", 1, includes),
        ("indexOf", 1, index_of),
        ("isWellFormed", 0, is_well_formed),
        ("lastIndexOf", 1, last_index_of),
        ("localeCompare", 1, locale_compare),
        ("match", 1, match_),
        ("matchAll", 1, match_all),
        ("normalize", 0, normalize),
        ("padEnd", 1, pad_end),
        ("padStart", 1, pad_start),
        ("repeat", 1, repeat),
        ("replace", 2, replace),
        ("replaceAll", 2, replace_all),
        ("search", 1, search),
        ("slice", 2, slice),
        ("split", 2, split),
        ("startsWith", 1, starts_with),
        ("substring", 2, substring),
        ("substr", 2, substr),
        ("toLowerCase", 0, to_lower_case),
        ("toLocaleLowerCase", 0, to_lower_case),
        ("toUpperCase", 0, to_upper_case),
        ("toLocaleUpperCase", 0, to_upper_case),
        ("toString", 0, to_string),
        ("toWellFormed", 0, to_well_formed),
        ("trim", 0, trim),
        ("trimEnd", 0, trim_end),
        ("trimStart", 0, trim_start),
        ("valueOf", 0, to_string),
        ("anchor", 1, anchor),
        ("big", 0, big),
        ("bold", 0, bold),
        ("fixed", 0, fixed),
        ("italics", 0, italics),
        ("link", 1, link),
        ("small", 0, small),
        ("strike", 0, strike),
        ("sub", 0, sub),
        ("sup", 0, sup),
    ];
    for (n, l, f) in methods {
        rt.define_method(sp, n, *l, *f);
    }
    // Annex B aliases share the function objects.
    for (alias, target) in [("trimLeft", "trimStart"), ("trimRight", "trimEnd")] {
        let tk = rt.atoms.key_str(target);
        let f = rt.get(sp, tk).unwrap_or_default();
        let ak = rt.atoms.key_str(alias);
        rt.define_value(
            sp,
            ak,
            f,
            crate::shape::WRITABLE | crate::shape::CONFIGURABLE,
        );
    }
    rt.define_symbol_method(sp, symbols::ITERATOR, "[Symbol.iterator]", 0, iterator);
}

fn string_ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    let s = if args.is_empty() {
        JsStr::empty(&rt.heap)
    } else {
        match (&args[0], nt) {
            (Value::Symbol(sym), None) => {
                return Ok(Value::String(super::symbol::descriptive_string(rt, *sym)));
            }
            (v, _) => rt.to_string(v)?,
        }
    };
    match nt {
        None => Ok(Value::String(s)),
        Some(nt) => {
            let sp = rt.intrinsics.string_prototype;
            let p = rt.proto_from_ctor(Some(nt), sp)?;
            Ok(Value::Object(
                rt.new_object_with(Some(p), ObjectKind::String(s)),
            ))
        }
    }
}

fn from_char_code(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let mut out = Vec::with_capacity(args.len());
    for a in args {
        let n = rt.to_number(a)?;
        out.push(crate::number::to_uint16(n));
    }
    Ok(Value::String(JsStr::from_units(out, &mut rt.heap)))
}

fn from_code_point(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let mut out = Vec::new();
    for a in args {
        let n = rt.to_number(a)?;
        if n.fract() != 0.0 || !(0.0..=1_114_111.0).contains(&n) {
            return rt.range_error("Invalid code point");
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        crate::lexer::push_utf16(&mut out, n as u32);
    }
    Ok(Value::String(JsStr::from_units(out, &mut rt.heap)))
}

fn raw(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let cooked = rt.to_object(&arg(args, 0))?;
    let r = rt.get(cooked, names::RAW.into())?;
    let literals = rt.to_object(&r)?;
    let len = rt.length_of_array_like(literals)?;
    let mut out: Vec<u16> = Vec::new();
    let mut checked = 0;
    for i in 0..len {
        rt.native_tick()?;
        let k = crate::runtime::ops::index_key(i, &mut rt.atoms);
        let seg = rt.get(literals, k)?;
        rt.to_string(&seg)?.append_to(&mut out, &rt.heap);
        rt.building(out.len(), &mut checked)?;
        if i + 1 == len {
            break;
        }
        if let Some(sub) = args.get(usize::try_from(i + 1).unwrap_or(usize::MAX)) {
            rt.to_string(sub)?.append_to(&mut out, &rt.heap);
        }
    }
    Ok(Value::String(JsStr::from_units(out, &mut rt.heap)))
}

/// `RequireObjectCoercible(this)` + `ToString`.
fn this_str(rt: &mut Runtime, this: &Value, method: &str) -> JsResult<JsStr> {
    if this.is_nullish() {
        return rt.type_error(&format!(
            "String.prototype.{method} called on null or undefined"
        ));
    }
    rt.to_string(this)
}

fn clamp_pos(rt: &mut Runtime, v: &Value, len: usize) -> JsResult<usize> {
    let n = rt.to_integer(v)?;
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    Ok(n.max(0.0).min(len as f64) as usize)
}

fn at(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_str(rt, this, "at")?;
    let n = rt.to_integer(&arg(args, 0))?;
    #[allow(clippy::cast_precision_loss)]
    let k = if n >= 0.0 {
        n
    } else {
        s.len(&rt.heap) as f64 + n
    };
    #[allow(clippy::cast_precision_loss)]
    if k < 0.0 || k >= s.len(&rt.heap) as f64 {
        return Ok(Value::Undefined);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let k = k as usize;
    Ok(Value::String(s.slice(k, k + 1, &mut rt.heap)))
}

fn char_at(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_str(rt, this, "charAt")?;
    let n = rt.to_integer(&arg(args, 0))?;
    #[allow(clippy::cast_precision_loss)]
    if n < 0.0 || n >= s.len(&rt.heap) as f64 {
        return Ok(Value::string_in("", &mut rt.heap));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let k = n as usize;
    Ok(Value::String(s.slice(k, k + 1, &mut rt.heap)))
}

fn char_code_at(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    // A string receiver and an in-range number: the common scanning loop.
    if let (Value::String(s), Some(Value::Number(n))) = (this, args.first()) {
        let u = rt.heap.str_units(*s);
        #[allow(clippy::cast_precision_loss)]
        if *n >= 0.0 && *n < u.len() as f64 {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            return Ok(Value::from(u32::from(u.get(*n as usize).unwrap_or(0))));
        }
    }
    let s = this_str(rt, this, "charCodeAt")?;
    let n = rt.to_integer(&arg(args, 0))?;
    #[allow(clippy::cast_precision_loss)]
    if n < 0.0 || n >= s.len(&rt.heap) as f64 {
        return Ok(Value::Number(f64::NAN));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(Value::from(u32::from(
        rt.heap.str_at(s, n as usize).unwrap_or(0),
    )))
}

fn code_point_at(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let s = this_str(rt, this, "codePointAt")?;
    let n = rt.to_integer(&arg(args, 0))?;
    #[allow(clippy::cast_precision_loss)]
    if n < 0.0 || n >= s.len(&rt.heap) as f64 {
        return Ok(Value::Undefined);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(s.code_point_at(n as usize, &rt.heap)
        .map_or(Value::Undefined, |(c, _)| Value::from(c)))
}

fn concat(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let mut s = this_str(rt, this, "concat")?;
    for a in args {
        let t = rt.to_string(a)?;
        s = rt.concat_strings(s, t)?;
    }
    Ok(Value::String(s))
}

fn is_regexp(rt: &mut Runtime, v: &Value) -> JsResult<bool> {
    let Value::Object(g) = v else {
        return Ok(false);
    };
    let m = rt.get(*g, symbols::MATCH.into())?;
    if !m.is_undefined() {
        return Ok(m.truthy(&rt.heap));
    }
    Ok(matches!(rt.heap.obj(*g).kind, ObjectKind::RegExp(_)))
}

fn search_arg(rt: &mut Runtime, v: &Value, method: &str) -> JsResult<JsStr> {
    if is_regexp(rt, v)? {
        return rt.type_error(&format!(
            "First argument to String.prototype.{method} must not be a regular expression"
        ));
    }
    rt.to_string(v)
}

fn ends_with(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_str(rt, this, "endsWith")?;
    let search = search_arg(rt, &arg(args, 0), "endsWith")?;
    let end = if arg(args, 1).is_undefined() {
        s.len(&rt.heap)
    } else {
        clamp_pos(rt, &arg(args, 1), s.len(&rt.heap))?
    };
    let n = search.len(&rt.heap);
    if n > end {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(
        &s.units(&rt.heap)[end - n..end] == search.units(&rt.heap),
    ))
}

fn starts_with(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let s = this_str(rt, this, "startsWith")?;
    let search = search_arg(rt, &arg(args, 0), "startsWith")?;
    let start = clamp_pos(rt, &arg(args, 1), s.len(&rt.heap))?;
    let n = search.len(&rt.heap);
    if start + n > s.len(&rt.heap) {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(
        &s.units(&rt.heap)[start..start + n] == search.units(&rt.heap),
    ))
}

fn includes(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_str(rt, this, "includes")?;
    let search = search_arg(rt, &arg(args, 0), "includes")?;
    let start = clamp_pos(rt, &arg(args, 1), s.len(&rt.heap))?;
    Ok(Value::Bool(s.find_str(search, start, &rt.heap).is_some()))
}

fn index_of(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_str(rt, this, "indexOf")?;
    let search = rt.to_string(&arg(args, 0))?;
    let start = clamp_pos(rt, &arg(args, 1), s.len(&rt.heap))?;
    #[allow(clippy::cast_precision_loss)]
    Ok(Value::Number(
        s.find_str(search, start, &rt.heap)
            .map_or(-1.0, |i| i as f64),
    ))
}

fn last_index_of(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let s = this_str(rt, this, "lastIndexOf")?;
    let search = rt.to_string(&arg(args, 0))?;
    let n = rt.to_number(&arg(args, 1))?;
    #[allow(clippy::cast_precision_loss)]
    let pos = if n.is_nan() {
        f64::INFINITY
    } else {
        crate::number::to_integer_or_infinity(n)
    };
    let len = s.len(&rt.heap);
    let sl = search.len(&rt.heap);
    if sl > len {
        return Ok(Value::Number(-1.0));
    }
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let start = pos.max(0.0).min((len - sl) as f64) as usize;
    let hay = s.units(&rt.heap);
    for i in (0..=start).rev() {
        if &hay[i..i + sl] == search.units(&rt.heap) {
            #[allow(clippy::cast_precision_loss)]
            return Ok(Value::Number(i as f64));
        }
    }
    Ok(Value::Number(-1.0))
}

fn is_well_formed(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let s = this_str(rt, this, "isWellFormed")?;
    Ok(Value::Bool(String::from_utf16(s.units(&rt.heap)).is_ok()))
}

fn to_well_formed(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let s = this_str(rt, this, "toWellFormed")?;
    rt.text_room(s, 6)?;
    let mut out = Vec::with_capacity(s.len(&rt.heap));
    let u = s.units(&rt.heap);
    let mut i = 0;
    while i < u.len() {
        let (cp, n) = crate::string::code_point_at(u, i).unwrap_or((0xFFFD, 1));
        if (0xD800..0xE000).contains(&cp) {
            out.push(0xFFFD);
        } else {
            out.extend_from_slice(&u[i..i + n]);
        }
        i += n;
    }
    Ok(Value::String(JsStr::from_units(out, &mut rt.heap)))
}

fn locale_compare(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let s = this_str(rt, this, "localeCompare")?;
    let t = rt.to_string(&arg(args, 0))?;
    Ok(Value::Number(
        match s.units(&rt.heap).cmp(t.units(&rt.heap)) {
            std::cmp::Ordering::Less => -1.0,
            std::cmp::Ordering::Equal => 0.0,
            std::cmp::Ordering::Greater => 1.0,
        },
    ))
}

fn delegate(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    sym: crate::value::Atom,
    method: &str,
) -> JsResult<Option<Value>> {
    if this.is_nullish() {
        return rt.type_error(&format!(
            "String.prototype.{method} called on null or undefined"
        ));
    }
    let r = arg(args, 0);
    // Only objects are asked for a custom matcher (primitives' prototypes are not).
    if r.is_object()
        && let Some(m) = rt.get_method(&r, sym.into())?
    {
        let mut call_args = vec![this.clone()];
        call_args.extend(args.iter().skip(1).cloned());
        return Ok(Some(rt.call(&m, &r, &call_args)?));
    }
    Ok(None)
}

fn match_(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if let Some(v) = delegate(
        rt,
        this,
        &args[..args.len().min(1)],
        symbols::MATCH,
        "match",
    )? {
        return Ok(v);
    }
    let s = rt.to_string(this)?;
    let rx = rt.regexp_create(&arg(args, 0), &Value::Undefined)?;
    rt.invoke(&rx, symbols::MATCH.into(), &[Value::String(s)])
}

fn match_all(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if this.is_nullish() {
        return rt.type_error("String.prototype.matchAll called on null or undefined");
    }
    let r = arg(args, 0);
    if r.is_object() {
        if is_regexp(rt, &r)? {
            let Value::Object(rg) = &r else {
                unreachable!()
            };
            let flags = rt.get(*rg, names::FLAGS.into())?;
            if flags.is_nullish() {
                return rt.type_error("matchAll requires flags");
            }
            let f = rt.to_string(&flags)?;
            if !f.units(&rt.heap).contains(&u16::from(b'g')) {
                return rt.type_error("matchAll requires a global RegExp");
            }
        }
        if let Some(m) = rt.get_method(&r, symbols::MATCH_ALL.into())? {
            return rt.call(&m, &r, std::slice::from_ref(this));
        }
    }
    let s = rt.to_string(this)?;
    let string_value = Value::string_in("g", &mut rt.heap);
    let rx = rt.regexp_create(&r, &string_value)?;
    rt.invoke(&rx, symbols::MATCH_ALL.into(), &[Value::String(s)])
}

fn search(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if let Some(v) = delegate(
        rt,
        this,
        &args[..args.len().min(1)],
        symbols::SEARCH,
        "search",
    )? {
        return Ok(v);
    }
    let s = rt.to_string(this)?;
    let rx = rt.regexp_create(&arg(args, 0), &Value::Undefined)?;
    rt.invoke(&rx, symbols::SEARCH.into(), &[Value::String(s)])
}

fn normalize(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_str(rt, this, "normalize")?;
    let f = arg(args, 0);
    let form = if f.is_undefined() {
        JsStr::from_text("NFC", &mut rt.heap)
    } else {
        rt.to_string(&f)?
    };
    let Ok(form) = form
        .to_rust_string(&rt.heap)
        .parse::<switchy_unicode_normalization::Form>()
    else {
        return rt.range_error("The normalization form should be one of NFC, NFD, NFKC, NFKD.");
    };
    // One unit decomposes to at most 18, in the compatibility forms, and to at most 4
    // otherwise (Unicode's own bounds for UTF-16).
    let most = match form {
        _ if matches!(rt.heap.str_units(s), crate::heap::StrUnits::Latin1(_)) => 2,
        switchy_unicode_normalization::Form::Nfkc | switchy_unicode_normalization::Form::Nfkd => 18,
        _ => 4,
    };
    rt.text_room(s, 2 + 4 * most)?;
    Ok(
        match switchy_unicode_normalization::normalize_utf16(s.units(&rt.heap), form) {
            std::borrow::Cow::Borrowed(_) => Value::String(s),
            std::borrow::Cow::Owned(units) => Value::String(JsStr::from_units(units, &mut rt.heap)),
        },
    )
}

fn pad(rt: &mut Runtime, this: &Value, args: &[Value], at_start: bool) -> JsResult<Value> {
    let s = this_str(rt, this, if at_start { "padStart" } else { "padEnd" })?;
    let max = rt.to_length(&arg(args, 0))?;
    let len = s.len(&rt.heap) as u64;
    if max <= len {
        return Ok(Value::String(s));
    }
    if max > (1 << 30) {
        return rt.range_error("Invalid string length");
    }
    // The result (and its buffer) must fit the heap bound.
    rt.reserve_heap(usize::try_from(max).unwrap_or(usize::MAX).saturating_mul(4))?;
    let f = arg(args, 1);
    let filler = if f.is_undefined() {
        rt.heap.unit_str(0x20)
    } else {
        rt.to_string(&f)?
    };
    if filler.is_empty(&rt.heap) {
        return Ok(Value::String(s));
    }
    if max > (1 << 30) {
        return rt.range_error("Invalid string length");
    }
    // The padding and the string go into one buffer and one cell.
    let fill_len = usize::try_from(max - len).unwrap_or(0);
    let mut out = Vec::with_capacity(fill_len + s.len(&rt.heap));
    if !at_start {
        s.append_to(&mut out, &rt.heap);
    }
    let filler_len = filler.len(&rt.heap);
    let mut written = 0;
    while written < fill_len {
        let take = (fill_len - written).min(filler_len);
        rt.heap.extend_units(filler, 0, take, &mut out);
        written += take;
    }
    if at_start {
        s.append_to(&mut out, &rt.heap);
    }
    Ok(Value::String(rt.heap.alloc_str(&out)))
}

fn pad_start(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    pad(rt, this, args, true)
}

fn pad_end(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    pad(rt, this, args, false)
}

fn repeat(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_str(rt, this, "repeat")?;
    let n = rt.to_integer(&arg(args, 0))?;
    if n < 0.0 || n == f64::INFINITY {
        return rt.range_error("Invalid count value");
    }
    if s.is_empty(&rt.heap) || n == 0.0 {
        return Ok(Value::string_in("", &mut rt.heap));
    }
    #[allow(clippy::cast_precision_loss)]
    if n * s.len(&rt.heap) as f64 > f64::from(1u32 << 30) {
        return rt.range_error("Invalid string length");
    }
    // The result (and its buffer) must fit the heap bound.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    rt.reserve_heap(
        (n as usize)
            .saturating_mul(s.len(&rt.heap))
            .saturating_mul(4),
    )?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let out = s.units(&rt.heap).repeat(n as usize);
    Ok(Value::String(JsStr::from_units(out, &mut rt.heap)))
}

/// `GetSubstitution`.
#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
pub fn get_substitution(
    rt: &mut Runtime,
    matched: JsStr,
    s: JsStr,
    position: usize,
    captures: &[Value],
    groups: &Value,
    replacement: JsStr,
) -> JsResult<JsStr> {
    let r: Vec<u16> = rt.heap.str_units(replacement).iter().collect();
    let mut out: Vec<u16> = Vec::new();
    let mut checked = 0;
    let m = captures.len();
    let tail = (position + matched.len(&rt.heap)).min(s.len(&rt.heap));
    let mut i = 0;
    while i < r.len() {
        rt.building(out.len(), &mut checked)?;
        let c = r[i];
        if c != u16::from(b'$') || i + 1 >= r.len() {
            out.push(c);
            i += 1;
            continue;
        }
        let n = r[i + 1];
        match u8::try_from(n).unwrap_or(0) {
            b'$' => {
                out.push(u16::from(b'$'));
                i += 2;
            }
            b'&' => {
                matched.append_to(&mut out, &rt.heap);
                i += 2;
            }
            b'`' => {
                rt.heap
                    .extend_units(s, 0, position.min(s.len(&rt.heap)), &mut out);
                i += 2;
            }
            b'\'' => {
                rt.heap.extend_units(s, tail, usize::MAX, &mut out);
                i += 2;
            }
            d @ b'0'..=b'9' => {
                let d1 = usize::from(d - b'0');
                let two = r
                    .get(i + 2)
                    .and_then(|&x| u8::try_from(x).ok())
                    .filter(u8::is_ascii_digit);
                let (idx, consumed) = match two {
                    Some(d2)
                        if d1 * 10 + usize::from(d2 - b'0') <= m
                            && d1 * 10 + usize::from(d2 - b'0') >= 1 =>
                    {
                        (d1 * 10 + usize::from(d2 - b'0'), 3)
                    }
                    _ => (d1, 2),
                };
                if idx >= 1 && idx <= m {
                    let cap = &captures[idx - 1];
                    if !cap.is_undefined() {
                        let cs = rt.to_string(cap)?;
                        cs.append_to(&mut out, &rt.heap);
                    }
                    i += consumed;
                } else {
                    out.push(c);
                    i += 1;
                }
            }
            b'<' => {
                if groups.is_undefined() {
                    out.push(c);
                    i += 1;
                    continue;
                }
                let rest = &r[i + 2..];
                match rest.iter().position(|&x| x == u16::from(b'>')) {
                    None => {
                        out.push(c);
                        i += 1;
                    }
                    Some(end) => {
                        let name = JsStr::from_units(&rest[..end], &mut rt.heap);
                        let key = rt.key_js(name);
                        let g = rt.to_object(groups)?;
                        let v = rt.get(g, key)?;
                        if !v.is_undefined() {
                            let vs = rt.to_string(&v)?;
                            vs.append_to(&mut out, &rt.heap);
                        }
                        i += end + 3;
                    }
                }
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    Ok(JsStr::from_units(out, &mut rt.heap))
}

fn replace_impl(rt: &mut Runtime, this: &Value, args: &[Value], all: bool) -> JsResult<Value> {
    if this.is_nullish() {
        return rt.type_error("String.prototype.replace called on null or undefined");
    }
    let search_value = arg(args, 0);
    let replace_value = arg(args, 1);
    if search_value.is_object() {
        if all && is_regexp(rt, &search_value)? {
            let Value::Object(rg) = &search_value else {
                unreachable!()
            };
            let flags = rt.get(*rg, names::FLAGS.into())?;
            if flags.is_nullish() {
                return rt.type_error("replaceAll requires flags");
            }
            let f = rt.to_string(&flags)?;
            if !f.units(&rt.heap).contains(&u16::from(b'g')) {
                return rt.type_error("replaceAll must be called with a global RegExp");
            }
        }
        if let Some(m) = rt.get_method(&search_value, symbols::REPLACE.into())? {
            return rt.call(&m, &search_value, &[this.clone(), replace_value]);
        }
    }
    let s = rt.to_string(this)?;
    let search = rt.to_string(&search_value)?;
    let functional = rt.is_callable(&replace_value);
    let replace_str = if functional {
        JsStr::empty(&rt.heap)
    } else {
        rt.to_string(&replace_value)?
    };
    let mut positions = Vec::new();
    let adv = search.len(&rt.heap).max(1);
    let mut p = s.find_str(search, 0, &rt.heap);
    while let Some(pos) = p {
        rt.native_tick_building(positions.capacity() * size_of::<usize>())?;
        positions.push(pos);
        if !all {
            break;
        }
        p = s.find_str(search, pos + adv, &rt.heap);
    }
    let mut out: Vec<u16> = Vec::new();
    let mut checked = 0;
    let mut end = 0;
    for pos in positions {
        rt.heap.extend_units(s, end, pos, &mut out);
        let rep = if functional {
            #[allow(clippy::cast_precision_loss)]
            let r = rt.call(
                &replace_value,
                &Value::Undefined,
                &[
                    Value::String(search),
                    Value::Number(pos as f64),
                    Value::String(s),
                ],
            )?;
            rt.to_string(&r)?
        } else {
            get_substitution(rt, search, s, pos, &[], &Value::Undefined, replace_str)?
        };
        rep.append_to(&mut out, &rt.heap);
        rt.building(out.len(), &mut checked)?;
        end = pos + search.len(&rt.heap);
    }
    out.extend_from_slice(&s.units(&rt.heap)[end.min(s.len(&rt.heap))..]);
    Ok(Value::String(JsStr::from_units(out, &mut rt.heap)))
}

fn replace(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    replace_impl(rt, this, args, false)
}

fn replace_all(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    replace_impl(rt, this, args, true)
}

fn slice(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_str(rt, this, "slice")?;
    let len = s.len(&rt.heap);
    let rel = |rt: &mut Runtime, v: &Value, d: usize| -> JsResult<usize> {
        if v.is_undefined() {
            return Ok(d);
        }
        let n = rt.to_integer(v)?;
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        Ok(if n < 0.0 {
            (len as f64 + n).max(0.0) as usize
        } else {
            n.min(len as f64) as usize
        })
    };
    let from = rel(rt, &arg(args, 0), 0)?;
    let to = rel(rt, &arg(args, 1), len)?;
    Ok(Value::String(if from >= to {
        JsStr::empty(&rt.heap)
    } else {
        s.slice(from, to, &mut rt.heap)
    }))
}

fn split(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if this.is_nullish() {
        return rt.type_error("String.prototype.split called on null or undefined");
    }
    let sep = arg(args, 0);
    let limit = arg(args, 1);
    if sep.is_object()
        && let Some(m) = rt.get_method(&sep, symbols::SPLIT.into())?
    {
        return rt.call(&m, &sep, &[this.clone(), limit]);
    }
    let s = rt.to_string(this)?;
    let lim = if limit.is_undefined() {
        u32::MAX
    } else {
        rt.to_uint32(&limit)?
    };
    let r = rt.to_string(&sep)?;
    if lim == 0 {
        return Ok(Value::Object(rt.new_array(Vec::new())));
    }
    if sep.is_undefined() {
        return Ok(Value::Object(rt.new_array(vec![Value::String(s)])));
    }
    let mut out = Vec::new();
    if r.is_empty(&rt.heap) {
        for i in 0..s.len(&rt.heap).min(lim as usize) {
            rt.loop_tick_building(i as u64, out.capacity() * size_of::<Value>())?;
            out.push(Value::String(s.slice(i, i + 1, &mut rt.heap)));
        }
        return Ok(Value::Object(rt.new_array(out)));
    }
    if s.is_empty(&rt.heap) {
        return Ok(Value::Object(rt.new_array(vec![Value::String(s)])));
    }
    let mut p = 0;
    while let Some(q) = s.find_str(r, p, &rt.heap) {
        rt.native_tick_building(out.capacity() * size_of::<Value>())?;
        out.push(Value::String(s.slice(p, q, &mut rt.heap)));
        if out.len() >= lim as usize {
            return Ok(Value::Object(rt.new_array(out)));
        }
        p = q + r.len(&rt.heap);
    }
    out.push(Value::String(s.slice(p, s.len(&rt.heap), &mut rt.heap)));
    Ok(Value::Object(rt.new_array(out)))
}

fn substring(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_str(rt, this, "substring")?;
    let len = s.len(&rt.heap);
    let a = clamp_pos(rt, &arg(args, 0), len)?;
    let b = if arg(args, 1).is_undefined() {
        len
    } else {
        clamp_pos(rt, &arg(args, 1), len)?
    };
    Ok(Value::String(s.slice(a.min(b), a.max(b), &mut rt.heap)))
}

fn substr(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_str(rt, this, "substr")?;
    let len = s.len(&rt.heap);
    let n = rt.to_integer(&arg(args, 0))?;
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let start = if n < 0.0 {
        (len as f64 + n).max(0.0) as usize
    } else {
        n.min(len as f64) as usize
    };
    let l = arg(args, 1);
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let count = if l.is_undefined() {
        len - start
    } else {
        rt.to_integer(&l)?.max(0.0).min((len - start) as f64) as usize
    };
    Ok(Value::String(s.slice(start, start + count, &mut rt.heap)))
}

pub fn case_map(s: JsStr, upper: bool, heap: &mut crate::heap::Heap) -> JsStr {
    if let crate::heap::StrUnits::Latin1(b) = heap.str_units(s)
        && b.is_ascii()
    {
        let out: Vec<u8> = if upper {
            b.to_ascii_uppercase()
        } else {
            b.to_ascii_lowercase()
        };
        return JsStr(heap.alloc_ascii(&out));
    }
    let out = heap.with_units(s, |u| case_map_units(u, upper));
    JsStr::from_units(out, heap)
}

/// Full Unicode case mapping of UTF-16 text.
#[must_use]
pub fn case_map_units(u: &[u16], upper: bool) -> Vec<u16> {
    // ASCII maps unit for unit (no special casing, no final sigma).
    if u.iter().all(|&c| c < 0x80) {
        return u
            .iter()
            .map(|&c| {
                let b = u8::try_from(c).unwrap_or(0);
                u16::from(if upper {
                    b.to_ascii_uppercase()
                } else {
                    b.to_ascii_lowercase()
                })
            })
            .collect();
    }
    let mut out: Vec<u16> = Vec::with_capacity(u.len());
    let mut mapped = Vec::new();
    let mut next = 0;
    while next < u.len() {
        let at = next;
        let (cp, n) = crate::string::code_point_at(u, at).unwrap_or((0xFFFD, 1));
        next = at + n;
        mapped.clear();
        if upper {
            crate::unicode::full_upper(cp, &mut mapped);
        } else if cp == 0x03A3 {
            // Final sigma: preceded by a cased letter and not followed by one.
            let is_cased = |c: u32| {
                crate::unicode::binary_property("Cased")
                    .is_some_and(|r| crate::unicode::ranges_contain(r, c))
            };
            let is_ignorable = |c: u32| {
                crate::unicode::binary_property("Case_Ignorable")
                    .is_some_and(|r| crate::unicode::ranges_contain(r, c))
            };
            let point = |i: usize| crate::string::code_point_at(u, i).unwrap_or((0xFFFD, 1));
            let mut i = at;
            let before = loop {
                if i == 0 {
                    break false;
                }
                i -= 1;
                // Back over the whole pair a low surrogate ends.
                if i > 0 && point(i - 1).1 == 2 {
                    i -= 1;
                }
                let c = point(i).0;
                if !is_ignorable(c) {
                    break is_cased(c);
                }
            };
            let mut i = next;
            let after = loop {
                if i >= u.len() {
                    break false;
                }
                let (c, n) = point(i);
                if !is_ignorable(c) {
                    break is_cased(c);
                }
                i += n;
            };
            mapped.push(if before && !after { 0x03C2 } else { 0x03C3 });
        } else {
            crate::unicode::full_lower(cp, &mut mapped);
        }
        for &m in &mapped {
            crate::lexer::push_utf16(&mut out, m);
        }
    }
    out
}

fn to_lower_case(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let s = this_str(rt, this, "toLowerCase")?;
    rt.text_room(s, 6)?;
    Ok(Value::String(case_map(s, false, &mut rt.heap)))
}

fn to_upper_case(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let s = this_str(rt, this, "toUpperCase")?;
    rt.text_room(s, 6)?;
    Ok(Value::String(case_map(s, true, &mut rt.heap)))
}

fn to_string(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    match this {
        Value::String(s) => Ok(Value::String(*s)),
        Value::Object(g) => match &rt.heap.obj(*g).kind {
            ObjectKind::String(s) => Ok(Value::String(*s)),
            _ => rt.type_error("String.prototype.toString requires that 'this' be a String"),
        },
        _ => rt.type_error("String.prototype.toString requires that 'this' be a String"),
    }
}

fn trim(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_str(rt, this, "trim")?;
    let units = crate::number::trim_whitespace(s.units(&rt.heap)).to_owned();
    Ok(Value::String(JsStr::from_units(units, &mut rt.heap)))
}

fn trim_start(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_str(rt, this, "trimStart")?;
    let units = crate::number::trim_start_whitespace(s.units(&rt.heap)).to_owned();
    Ok(Value::String(JsStr::from_units(units, &mut rt.heap)))
}

fn trim_end(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_str(rt, this, "trimEnd")?;
    let units = crate::number::trim_end_whitespace(s.units(&rt.heap)).to_owned();
    Ok(Value::String(JsStr::from_units(units, &mut rt.heap)))
}

fn iterator(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_str(rt, this, "[Symbol.iterator]")?;
    Ok(create_string_iterator(rt, s))
}

fn html(
    rt: &mut Runtime,
    this: &Value,
    tag: &str,
    attr: Option<(&str, &Value)>,
) -> JsResult<Value> {
    let s = this_str(rt, this, tag)?;
    let mut out = format!("<{tag}");
    if let Some((name, v)) = attr {
        let val = rt
            .to_string(v)?
            .to_rust_string(&rt.heap)
            .replace('"', "&quot;");
        let _ = write!(out, " {name}=\"{val}\"");
    }
    out.push('>');
    let mut r = JsStr::from_text(out, &mut rt.heap).concat(s, &mut rt.heap);
    r = r.concat(
        JsStr::from_text(format!("</{tag}>"), &mut rt.heap),
        &mut rt.heap,
    );
    Ok(Value::String(r))
}

macro_rules! html_method {
    ($name:ident, $tag:expr) => {
        fn $name(
            rt: &mut Runtime,
            this: &Value,
            _: &[Value],
            _: Option<&Value>,
        ) -> JsResult<Value> {
            html(rt, this, $tag, None)
        }
    };
}

html_method!(big, "big");
html_method!(bold, "b");
html_method!(fixed, "tt");
html_method!(italics, "i");
html_method!(small, "small");
html_method!(strike, "strike");
html_method!(sub, "sub");
html_method!(sup, "sup");

fn anchor(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    html(rt, this, "a", Some(("name", &arg(args, 0))))
}

fn link(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    html(rt, this, "a", Some(("href", &arg(args, 0))))
}

#[allow(dead_code)]
const _K: Option<PropertyKey> = None;
