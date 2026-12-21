//! `RegExp` and `RegExp.prototype`.

use std::rc::Rc;

use super::{arg, getter, make_ctor};
use crate::atoms::{names, symbols};
use crate::object::ObjectKind;
use crate::regexp::{RegExpObject, match_at, parse_flags, parse_pattern};
use crate::runtime::Runtime;
use crate::shape::{CONFIGURABLE, WRITABLE};
use crate::string::JsStr;
use crate::value::{Gc, JsResult, PropertyKey, Value};

pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let rp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.regexp_prototype = rp;
    let r = make_ctor(rt, "RegExp", 2, regexp_ctor, rp);
    rt.intrinsics.regexp = r;
    getter(rt, r, symbols::SPECIES.into(), "[Symbol.species]", species);
    rt.define_method(rp, "exec", 1, exec);
    rt.define_method(rp, "test", 1, test);
    rt.define_method(rp, "toString", 0, to_string);
    rt.define_method(rp, "compile", 2, compile);
    let flag_getters: &[(&str, crate::object::NativeFnPtr)] = &[
        ("dotAll", get_dot_all),
        ("flags", get_flags),
        ("global", get_global),
        ("hasIndices", get_has_indices),
        ("ignoreCase", get_ignore_case),
        ("multiline", get_multiline),
        ("source", get_source),
        ("sticky", get_sticky),
        ("unicode", get_unicode),
        ("unicodeSets", get_unicode_sets),
    ];
    for (n, f) in flag_getters {
        let k = rt.atoms.key_str(n);
        getter(rt, rp, k, n, *f);
    }
    rt.define_symbol_method(rp, symbols::MATCH, "[Symbol.match]", 1, symbol_match);
    rt.define_symbol_method(
        rp,
        symbols::MATCH_ALL,
        "[Symbol.matchAll]",
        1,
        symbol_match_all,
    );
    rt.define_symbol_method(rp, symbols::REPLACE, "[Symbol.replace]", 2, symbol_replace);
    rt.define_symbol_method(rp, symbols::SEARCH, "[Symbol.search]", 1, symbol_search);
    rt.define_symbol_method(rp, symbols::SPLIT, "[Symbol.split]", 2, symbol_split);
    let ip = rt.intrinsics.iterator_prototype;
    let rsip = rt.new_object_with(Some(ip), ObjectKind::Ordinary);
    rt.intrinsics.regexp_string_iterator_prototype = rsip;
    rt.define_method(rsip, "next", 0, string_iterator_next);
    rt.define_value(
        rsip,
        symbols::TO_STRING_TAG.into(),
        Value::str("RegExp String Iterator"),
        CONFIGURABLE,
    );
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn species(_: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(this.clone())
}

fn regexp_data(rt: &Runtime, v: &Value) -> Option<RegExpObject> {
    match v {
        Value::Object(g) => match &rt.heap.obj(*g).kind {
            ObjectKind::RegExp(d) => Some((**d).clone()),
            _ => None,
        },
        _ => None,
    }
}

impl Runtime {
    fn regexp_initialize(&mut self, obj: Gc, p: &Value, f: &Value) -> JsResult<Value> {
        let source = if p.is_undefined() {
            JsStr::empty()
        } else {
            self.to_string(p)?
        };
        let flags = if f.is_undefined() {
            JsStr::empty()
        } else {
            self.to_string(f)?
        };
        let fs = match parse_flags(&flags.to_rust_string()) {
            Ok(fs) => fs,
            Err(m) => return self.syntax_error(&format!("Invalid regular expression flags: {m}")),
        };
        let pattern = match parse_pattern(source.units(), fs.parse_flags()) {
            Ok(p) => p,
            Err(m) => {
                return self.syntax_error(&format!("Invalid regular expression: /{source}/: {m}"));
            }
        };
        self.heap.obj_mut(obj).kind = ObjectKind::RegExp(Box::new(RegExpObject {
            source,
            flags,
            pattern: Rc::new(pattern),
            flag_set: fs,
        }));
        self.put_v(
            &Value::Object(obj),
            names::LAST_INDEX.into(),
            Value::from(0),
            true,
        )?;
        Ok(Value::Object(obj))
    }

    fn regexp_alloc(&mut self, nt: Option<&Value>) -> JsResult<Gc> {
        let rp = self.intrinsics.regexp_prototype;
        let proto = self.proto_from_ctor(nt, rp)?;
        let g = self.new_object_with(Some(proto), ObjectKind::Ordinary);
        self.define_value(g, names::LAST_INDEX.into(), Value::from(0), WRITABLE);
        Ok(g)
    }

    /// Creates a regular expression object for a literal.
    pub(crate) fn regexp_create_literal(
        &mut self,
        pattern: &JsStr,
        flags: &JsStr,
    ) -> JsResult<Value> {
        let g = self.regexp_alloc(None)?;
        self.regexp_initialize(
            g,
            &Value::String(pattern.clone()),
            &Value::String(flags.clone()),
        )
    }

    /// `RegExpCreate(P, F)`.
    pub(crate) fn regexp_create(&mut self, p: &Value, f: &Value) -> JsResult<Value> {
        let g = self.regexp_alloc(None)?;
        self.regexp_initialize(g, p, f)
    }
}

fn is_regexp(rt: &mut Runtime, v: &Value) -> JsResult<bool> {
    let Value::Object(g) = v else {
        return Ok(false);
    };
    let m = rt.get(*g, symbols::MATCH.into())?;
    if !m.is_undefined() {
        return Ok(m.truthy());
    }
    Ok(matches!(rt.heap.obj(*g).kind, ObjectKind::RegExp(_)))
}

fn regexp_ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    let pattern = arg(args, 0);
    let flags = arg(args, 1);
    let pattern_is_regexp = is_regexp(rt, &pattern)?;
    let nt = if let Some(nt) = nt {
        nt.clone()
    } else {
        let me = Value::Object(rt.intrinsics.regexp);
        if pattern_is_regexp && flags.is_undefined() {
            let Value::Object(pg) = &pattern else {
                unreachable!()
            };
            let c = rt.get(*pg, names::CONSTRUCTOR.into())?;
            if c.strict_equals(&me) {
                return Ok(pattern);
            }
        }
        me
    };
    let (p, f) = if let Some(d) = regexp_data(rt, &pattern) {
        (
            Value::String(d.source),
            if flags.is_undefined() {
                Value::String(d.flags)
            } else {
                flags
            },
        )
    } else if pattern_is_regexp {
        let Value::Object(pg) = &pattern else {
            unreachable!()
        };
        let src = rt.get(*pg, names::SOURCE.into())?;
        let f = if flags.is_undefined() {
            rt.get(*pg, names::FLAGS.into())?
        } else {
            flags
        };
        (src, f)
    } else {
        (pattern, flags)
    };
    let g = rt.regexp_alloc(Some(&nt))?;
    rt.regexp_initialize(g, &p, &f)
}

fn compile(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let Value::Object(g) = this else {
        return rt.type_error("RegExp.prototype.compile called on incompatible receiver");
    };
    if regexp_data(rt, this).is_none() {
        return rt.type_error("RegExp.prototype.compile called on incompatible receiver");
    }
    let (p, f) = if let Some(d) = regexp_data(rt, &arg(args, 0)) {
        if !arg(args, 1).is_undefined() {
            return rt.type_error("cannot supply flags when constructing one RegExp from another");
        }
        (Value::String(d.source), Value::String(d.flags))
    } else {
        (arg(args, 0), arg(args, 1))
    };
    rt.regexp_initialize(*g, &p, &f)
}

/// `AdvanceStringIndex`.
fn advance(s: &JsStr, i: u64, unicode: bool) -> u64 {
    if !unicode {
        return i + 1;
    }
    let iu = usize::try_from(i).unwrap_or(usize::MAX);
    match s.code_point_at(iu) {
        Some((_, n)) => i + n as u64,
        None => i + 1,
    }
}

#[allow(clippy::cast_precision_loss)]
const fn num(i: usize) -> Value {
    Value::Number(i as f64)
}

/// `RegExpBuiltinExec`.
#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
#[allow(clippy::too_many_lines)] // Result object construction per spec.
fn builtin_exec(rt: &mut Runtime, r: Gc, s: &JsStr) -> JsResult<Value> {
    let Some(d) = regexp_data(rt, &Value::Object(r)) else {
        return rt.type_error("RegExp exec called on incompatible receiver");
    };
    let li = rt.get(r, names::LAST_INDEX.into())?;
    let mut last_index = rt.to_length(&li)?;
    let fs = d.flag_set;
    let global_or_sticky = fs.global || fs.sticky;
    if !global_or_sticky {
        last_index = 0;
    }
    let units = s.units();
    let mf = fs.match_flags();
    let caps = loop {
        if last_index > units.len() as u64 {
            if global_or_sticky {
                rt.put_v(
                    &Value::Object(r),
                    names::LAST_INDEX.into(),
                    Value::from(0),
                    true,
                )?;
            }
            return Ok(Value::Null);
        }
        let mut start = usize::try_from(last_index).unwrap_or(usize::MAX);
        // Unicode matching sees code points: an index inside a surrogate pair starts at the
        // pair (the character that code unit belongs to).
        if mf.unicode
            && start > 0
            && start < units.len()
            && (0xDC00..0xE000).contains(&units[start])
            && (0xD800..0xDC00).contains(&units[start - 1])
        {
            start -= 1;
        }
        match match_at(&d.pattern, units, start, mf) {
            Err(_) => return rt.range_error("regular expression is too complex"),
            Ok(Some(c)) => break c,
            Ok(None) => {
                if fs.sticky {
                    rt.put_v(
                        &Value::Object(r),
                        names::LAST_INDEX.into(),
                        Value::from(0),
                        true,
                    )?;
                    return Ok(Value::Null);
                }
                last_index = advance(s, last_index, mf.unicode);
            }
        }
    };
    let (ms, me) = caps[0].unwrap_or((0, 0));
    if global_or_sticky {
        rt.put_v(&Value::Object(r), names::LAST_INDEX.into(), num(me), true)?;
    }
    let values: Vec<Value> = caps
        .iter()
        .map(|c| match c {
            Some((a, b)) => Value::String(s.slice(*a, *b)),
            None => Value::Undefined,
        })
        .collect();
    let a = rt.new_array(values);
    rt.create_data_property_or_throw(a, names::INDEX.into(), num(ms))?;
    rt.create_data_property_or_throw(a, names::INPUT.into(), Value::String(s.clone()))?;
    let has_names = d.pattern.names.iter().any(Option::is_some);
    let groups = if has_names {
        let g = rt.new_object_with(None, ObjectKind::Ordinary);
        for (i, n) in d.pattern.names.iter().enumerate() {
            if let Some(n) = n {
                let v = match caps[i + 1] {
                    Some((x, y)) => Value::String(s.slice(x, y)),
                    None => Value::Undefined,
                };
                let k = rt.atoms.key_str(n);
                rt.create_data_property_or_throw(g, k, v)?;
            }
        }
        Value::Object(g)
    } else {
        Value::Undefined
    };
    rt.create_data_property_or_throw(a, names::GROUPS.into(), groups)?;
    if fs.has_indices {
        let mut pairs = Vec::new();
        for c in &caps {
            pairs.push(match c {
                Some((x, y)) => Value::Object(rt.new_array(vec![num(*x), num(*y)])),
                None => Value::Undefined,
            });
        }
        let ia = rt.new_array(pairs.clone());
        let ig = if has_names {
            let g = rt.new_object_with(None, ObjectKind::Ordinary);
            for (i, n) in d.pattern.names.iter().enumerate() {
                if let Some(n) = n {
                    let k = rt.atoms.key_str(n);
                    rt.create_data_property_or_throw(g, k, pairs[i + 1].clone())?;
                }
            }
            Value::Object(g)
        } else {
            Value::Undefined
        };
        rt.create_data_property_or_throw(ia, names::GROUPS.into(), ig)?;
        rt.create_data_property_or_throw(a, names::INDICES.into(), Value::Object(ia))?;
    }
    Ok(Value::Object(a))
}

/// `RegExpExec`.
fn regexp_exec(rt: &mut Runtime, r: Gc, s: &JsStr) -> JsResult<Value> {
    let exec = rt.get(r, names::EXEC.into())?;
    if rt.is_callable(&exec) {
        let res = rt.call(&exec, &Value::Object(r), &[Value::String(s.clone())])?;
        if !res.is_object() && !matches!(res, Value::Null) {
            return rt.type_error("exec result must be an object or null");
        }
        return Ok(res);
    }
    builtin_exec(rt, r, s)
}

fn this_regexp_object(rt: &mut Runtime, this: &Value, method: &str) -> JsResult<Gc> {
    match this {
        Value::Object(g) => Ok(*g),
        _ => rt.type_error(&format!(
            "RegExp.prototype.{method} called on incompatible receiver"
        )),
    }
}

fn exec(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if regexp_data(rt, this).is_none() {
        return rt.type_error("RegExp.prototype.exec called on incompatible receiver");
    }
    let s = rt.to_string(&arg(args, 0))?;
    let Value::Object(g) = this else {
        unreachable!()
    };
    builtin_exec(rt, *g, &s)
}

fn test(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "test")?;
    let s = rt.to_string(&arg(args, 0))?;
    Ok(Value::Bool(!matches!(regexp_exec(rt, r, &s)?, Value::Null)))
}

fn to_string(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "toString")?;
    let p = rt.get(r, names::SOURCE.into())?;
    let p = rt.to_string(&p)?;
    let f = rt.get(r, names::FLAGS.into())?;
    let f = rt.to_string(&f)?;
    Ok(Value::String(
        JsStr::from("/")
            .concat(&p)
            .concat(&JsStr::from("/"))
            .concat(&f),
    ))
}

fn flag_getter(
    rt: &mut Runtime,
    this: &Value,
    pick: fn(&crate::regexp::FlagSet) -> bool,
    name: &str,
) -> JsResult<Value> {
    if let Some(d) = regexp_data(rt, this) {
        return Ok(Value::Bool(pick(&d.flag_set)));
    }
    if this.as_object() == Some(rt.intrinsics.regexp_prototype) {
        return Ok(Value::Undefined);
    }
    rt.type_error(&format!(
        "RegExp.prototype.{name} getter called on incompatible receiver"
    ))
}

macro_rules! flag_fn {
    ($fn:ident, $field:ident, $name:expr) => {
        fn $fn(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
            flag_getter(rt, this, |f| f.$field, $name)
        }
    };
}

flag_fn!(get_dot_all, dot_all, "dotAll");
flag_fn!(get_global, global, "global");
flag_fn!(get_has_indices, has_indices, "hasIndices");
flag_fn!(get_ignore_case, ignore_case, "ignoreCase");
flag_fn!(get_multiline, multiline, "multiline");
flag_fn!(get_sticky, sticky, "sticky");
flag_fn!(get_unicode, unicode, "unicode");
flag_fn!(get_unicode_sets, unicode_sets, "unicodeSets");

fn get_flags(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "flags")?;
    let mut out = String::new();
    for (name, c) in [
        ("hasIndices", 'd'),
        ("global", 'g'),
        ("ignoreCase", 'i'),
        ("multiline", 'm'),
        ("dotAll", 's'),
        ("unicode", 'u'),
        ("unicodeSets", 'v'),
        ("sticky", 'y'),
    ] {
        let k = rt.atoms.key_str(name);
        if rt.get(r, k)?.truthy() {
            out.push(c);
        }
    }
    Ok(Value::str(&out))
}

fn escape_source(s: &JsStr) -> JsStr {
    if s.is_empty() {
        return JsStr::from("(?:)");
    }
    let mut out = Vec::new();
    let mut in_class = false;
    let u = s.units();
    let mut i = 0;
    while i < u.len() {
        let c = u[i];
        match c {
            0x5C => {
                out.push(c);
                if let Some(&n) = u.get(i + 1) {
                    out.push(n);
                    i += 1;
                }
            }
            0x5B => {
                in_class = true;
                out.push(c);
            }
            0x5D => {
                in_class = false;
                out.push(c);
            }
            0x2F if !in_class => out.extend("\\/".encode_utf16()),
            0x0A => out.extend("\\n".encode_utf16()),
            0x0D => out.extend("\\r".encode_utf16()),
            0x2028 => out.extend("\\u2028".encode_utf16()),
            0x2029 => out.extend("\\u2029".encode_utf16()),
            _ => out.push(c),
        }
        i += 1;
    }
    JsStr::from_units(out)
}

fn get_source(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if let Some(d) = regexp_data(rt, this) {
        return Ok(Value::String(escape_source(&d.source)));
    }
    if this.as_object() == Some(rt.intrinsics.regexp_prototype) {
        return Ok(Value::str("(?:)"));
    }
    rt.type_error("RegExp.prototype.source getter called on incompatible receiver")
}

fn flags_of(rt: &mut Runtime, r: Gc) -> JsResult<JsStr> {
    let f = rt.get(r, names::FLAGS.into())?;
    rt.to_string(&f)
}

fn has_flag(f: &JsStr, c: u8) -> bool {
    f.units().contains(&u16::from(c))
}

fn bump_last_index(rt: &mut Runtime, r: Gc, s: &JsStr, unicode: bool) -> JsResult<()> {
    let li = rt.get(r, names::LAST_INDEX.into())?;
    let li = rt.to_length(&li)?;
    #[allow(clippy::cast_precision_loss)]
    let next = Value::Number(advance(s, li, unicode) as f64);
    rt.put_v(&Value::Object(r), names::LAST_INDEX.into(), next, true)
}

fn symbol_match(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "[Symbol.match]")?;
    let s = rt.to_string(&arg(args, 0))?;
    let flags = flags_of(rt, r)?;
    if !has_flag(&flags, b'g') {
        return regexp_exec(rt, r, &s);
    }
    let full_unicode = has_flag(&flags, b'u') || has_flag(&flags, b'v');
    rt.put_v(
        &Value::Object(r),
        names::LAST_INDEX.into(),
        Value::from(0),
        true,
    )?;
    let mut matches = Vec::new();
    loop {
        let res = regexp_exec(rt, r, &s)?;
        let Value::Object(rg) = res else {
            return Ok(if matches.is_empty() {
                Value::Null
            } else {
                Value::Object(rt.new_array(matches))
            });
        };
        let m = rt.get(rg, PropertyKey::Index(0))?;
        let ms = rt.to_string(&m)?;
        if ms.is_empty() {
            bump_last_index(rt, r, &s, full_unicode)?;
        }
        matches.push(Value::String(ms));
    }
}

fn symbol_match_all(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "[Symbol.matchAll]")?;
    let s = rt.to_string(&arg(args, 0))?;
    let default = rt.intrinsics.regexp;
    let c = rt.species_constructor(r, default)?;
    let flags = flags_of(rt, r)?;
    let matcher = rt.construct(&c, &[Value::Object(r), Value::String(flags.clone())], None)?;
    let li = rt.get(r, names::LAST_INDEX.into())?;
    let li = rt.to_length(&li)?;
    #[allow(clippy::cast_precision_loss)]
    rt.put_v(
        &matcher,
        names::LAST_INDEX.into(),
        Value::Number(li as f64),
        true,
    )?;
    let global = has_flag(&flags, b'g');
    let unicode = has_flag(&flags, b'u') || has_flag(&flags, b'v');
    let p = rt.intrinsics.regexp_string_iterator_prototype;
    Ok(Value::Object(rt.new_object_with(
        Some(p),
        ObjectKind::RegExpStringIterator(Box::new(crate::object::RegExpStringIteratorData {
            regexp: matcher,
            string: s,
            global,
            unicode,
            done: false,
        })),
    )))
}

fn string_iterator_next(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let Value::Object(it) = this else {
        return rt.type_error("not a RegExp String Iterator");
    };
    let it = *it;
    let (r, s, global, unicode, done) = match &rt.heap.obj(it).kind {
        ObjectKind::RegExpStringIterator(d) => (
            d.regexp.clone(),
            d.string.clone(),
            d.global,
            d.unicode,
            d.done,
        ),
        _ => return rt.type_error("not a RegExp String Iterator"),
    };
    if done {
        return Ok(rt.iter_result(Value::Undefined, true));
    }
    let Value::Object(rg) = r else {
        return Ok(rt.iter_result(Value::Undefined, true));
    };
    let set_done = |rt: &mut Runtime| {
        if let ObjectKind::RegExpStringIterator(d) = &mut rt.heap.obj_mut(it).kind {
            d.done = true;
        }
    };
    let res = regexp_exec(rt, rg, &s)?;
    let Value::Object(m) = res else {
        set_done(rt);
        return Ok(rt.iter_result(Value::Undefined, true));
    };
    if !global {
        set_done(rt);
        return Ok(rt.iter_result(res, false));
    }
    let first = rt.get(m, PropertyKey::Index(0))?;
    let ms = rt.to_string(&first)?;
    if ms.is_empty() {
        bump_last_index(rt, rg, &s, unicode)?;
    }
    Ok(rt.iter_result(res, false))
}

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn symbol_replace(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "[Symbol.replace]")?;
    let s = rt.to_string(&arg(args, 0))?;
    let mut replace_value = arg(args, 1);
    let functional = rt.is_callable(&replace_value);
    if !functional {
        replace_value = Value::String(rt.to_string(&replace_value)?);
    }
    let flags = flags_of(rt, r)?;
    let global = has_flag(&flags, b'g');
    let full_unicode = has_flag(&flags, b'u') || has_flag(&flags, b'v');
    if global {
        rt.put_v(
            &Value::Object(r),
            names::LAST_INDEX.into(),
            Value::from(0),
            true,
        )?;
    }
    let mut results = Vec::new();
    loop {
        let res = regexp_exec(rt, r, &s)?;
        let Value::Object(rg) = res else { break };
        results.push(rg);
        if !global {
            break;
        }
        let m = rt.get(rg, PropertyKey::Index(0))?;
        let ms = rt.to_string(&m)?;
        if ms.is_empty() {
            bump_last_index(rt, r, &s, full_unicode)?;
        }
    }
    let mut acc: Vec<u16> = Vec::new();
    let mut next_pos = 0usize;
    for res in results {
        let ncap = rt.length_of_array_like(res)?.saturating_sub(1);
        let m = rt.get(res, PropertyKey::Index(0))?;
        let matched = rt.to_string(&m)?;
        let pos_v = rt.get(res, names::INDEX.into())?;
        let pos = rt.to_integer(&pos_v)?;
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let position = pos.max(0.0).min(s.len() as f64) as usize;
        let mut captures = Vec::new();
        for n in 1..=ncap {
            let k = crate::runtime::ops::index_key(n, &mut rt.atoms);
            let c = rt.get(res, k)?;
            captures.push(if c.is_undefined() {
                c
            } else {
                Value::String(rt.to_string(&c)?)
            });
        }
        let named = rt.get(res, names::GROUPS.into())?;
        let replacement = if functional {
            let mut call_args = vec![Value::String(matched.clone())];
            call_args.extend(captures.iter().cloned());
            call_args.push(num(position));
            call_args.push(Value::String(s.clone()));
            if !named.is_undefined() {
                call_args.push(named);
            }
            let v = rt.call(&replace_value, &Value::Undefined, &call_args)?;
            rt.to_string(&v)?
        } else {
            let named = if named.is_undefined() {
                named
            } else {
                Value::Object(rt.to_object(&named)?)
            };
            let Value::String(template) = &replace_value else {
                unreachable!()
            };
            let template = template.clone();
            super::string::get_substitution(
                rt, &matched, &s, position, &captures, &named, &template,
            )?
        };
        if position >= next_pos {
            acc.extend_from_slice(&s.units()[next_pos..position]);
            acc.extend_from_slice(replacement.units());
            next_pos = position + matched.len();
        }
    }
    if next_pos < s.len() {
        acc.extend_from_slice(&s.units()[next_pos..]);
    }
    Ok(Value::String(JsStr::from_units(acc)))
}

fn symbol_search(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "[Symbol.search]")?;
    let s = rt.to_string(&arg(args, 0))?;
    let prev = rt.get(r, names::LAST_INDEX.into())?;
    if !prev.same_value(&Value::from(0)) {
        rt.put_v(
            &Value::Object(r),
            names::LAST_INDEX.into(),
            Value::from(0),
            true,
        )?;
    }
    let res = regexp_exec(rt, r, &s)?;
    let cur = rt.get(r, names::LAST_INDEX.into())?;
    if !cur.same_value(&prev) {
        rt.put_v(&Value::Object(r), names::LAST_INDEX.into(), prev, true)?;
    }
    match res {
        Value::Object(g) => rt.get(g, names::INDEX.into()),
        _ => Ok(Value::Number(-1.0)),
    }
}

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn symbol_split(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "[Symbol.split]")?;
    let s = rt.to_string(&arg(args, 0))?;
    let default = rt.intrinsics.regexp;
    let c = rt.species_constructor(r, default)?;
    let flags = flags_of(rt, r)?;
    let unicode = has_flag(&flags, b'u') || has_flag(&flags, b'v');
    let new_flags = if has_flag(&flags, b'y') {
        flags
    } else {
        flags.concat(&JsStr::from("y"))
    };
    let splitter = rt.construct(&c, &[Value::Object(r), Value::String(new_flags)], None)?;
    let Value::Object(sp) = splitter else {
        return rt.type_error("splitter is not an object");
    };
    let lim_v = arg(args, 1);
    let lim = if lim_v.is_undefined() {
        u32::MAX
    } else {
        rt.to_uint32(&lim_v)?
    };
    let mut out = Vec::new();
    if lim == 0 {
        return Ok(Value::Object(rt.new_array(out)));
    }
    let size = s.len() as u64;
    if size == 0 {
        let z = regexp_exec(rt, sp, &s)?;
        if matches!(z, Value::Null) {
            out.push(Value::String(s));
        }
        return Ok(Value::Object(rt.new_array(out)));
    }
    let mut p: u64 = 0;
    let mut q = p;
    while q < size {
        #[allow(clippy::cast_precision_loss)]
        rt.put_v(
            &Value::Object(sp),
            names::LAST_INDEX.into(),
            Value::Number(q as f64),
            true,
        )?;
        let z = regexp_exec(rt, sp, &s)?;
        let Value::Object(zg) = z else {
            q = advance(&s, q, unicode);
            continue;
        };
        let e_v = rt.get(sp, names::LAST_INDEX.into())?;
        let e = rt.to_length(&e_v)?.min(size);
        if e == p {
            q = advance(&s, q, unicode);
            continue;
        }
        let (pu, qu) = (
            usize::try_from(p).unwrap_or(0),
            usize::try_from(q).unwrap_or(0),
        );
        out.push(Value::String(s.slice(pu, qu)));
        if out.len() as u64 == u64::from(lim) {
            return Ok(Value::Object(rt.new_array(out)));
        }
        p = e;
        let ncap = rt.length_of_array_like(zg)?.saturating_sub(1);
        for i in 1..=ncap {
            let k = crate::runtime::ops::index_key(i, &mut rt.atoms);
            out.push(rt.get(zg, k)?);
            if out.len() as u64 == u64::from(lim) {
                return Ok(Value::Object(rt.new_array(out)));
            }
        }
        q = p;
    }
    out.push(Value::String(
        s.slice(usize::try_from(p).unwrap_or(0), s.len()),
    ));
    Ok(Value::Object(rt.new_array(out)))
}
