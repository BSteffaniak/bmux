//! ECMA-402's versions of the locale-sensitive methods of other built-ins:
//! `Number`, `BigInt` and `Date` `toLocale*String`, `String.prototype.localeCompare`,
//! `toLocaleUpperCase` and `toLocaleLowerCase` (installed over the ECMA-262 ones).

use std::cell::RefCell;
use std::rc::Rc;

use super::collator::Collator;
use super::date_time_format::DateTimeFormat;
use super::decimal::Num;
use super::number_format::NumberFormat;
use super::sv;
use crate::builtins::arg;
use crate::object::ObjectKind;
use crate::runtime::Runtime;
use crate::string::JsStr;
use crate::value::{Gc, JsResult, Value};

thread_local! {
    /// Formatters for the default locale and options (the common `toLocaleString()` call).
    static DEFAULTS: RefCell<Defaults> = RefCell::new(Defaults::default());
}

#[derive(Default)]
struct Defaults {
    number: Option<Rc<NumberFormat>>,
    collator: Option<Rc<Collator>>,
    dates: [Option<Rc<DateTimeFormat>>; 3],
}

/// Points an existing built-in method at a new implementation (no new function object, so
/// documents pay nothing at startup).
fn replace(rt: &mut Runtime, obj: Gc, name: &'static str, f: crate::object::NativeFnPtr) {
    let key = rt.atoms.key_str(name);
    if let Some((_, p)) = rt.heap.obj(obj).get_named(
        &rt.shapes,
        match key {
            crate::value::PropertyKey::Atom(a) => a,
            crate::value::PropertyKey::Index(_) => return,
        },
    ) && let crate::object::Slot::LazyBuiltin(i) = p.slot
    {
        rt.lazy_builtins[i as usize].f = crate::runtime::LazyFn::Builtin(f);
        return;
    }
    if let Some((_, p)) = rt.heap.obj(obj).get_named(
        &rt.shapes,
        match key {
            crate::value::PropertyKey::Atom(a) => a,
            crate::value::PropertyKey::Index(_) => return,
        },
    ) && let crate::object::Slot::Data(v) = p.slot
        && let Some(g) = v.get().as_object()
        && let ObjectKind::Native(n) = &mut rt.heap.obj_mut(g).kind
    {
        n.imp = crate::object::NativeImpl::Builtin(f);
        return;
    }
    rt.define_method(obj, name, 0, f);
}

pub(super) fn install(rt: &mut Runtime) {
    let np = rt.intrinsics.number_prototype;
    replace(rt, np, "toLocaleString", number_to_locale_string);
    if let Ok(Value::Object(b)) = rt.get_global("BigInt")
        && let Ok(Value::Object(bp)) = rt.get(b, crate::atoms::names::PROTOTYPE.into())
    {
        replace(rt, bp, "toLocaleString", bigint_to_locale_string);
    }
    if let Ok(Value::Object(d)) = rt.get_global("Date")
        && let Ok(Value::Object(dp)) = rt.get(d, crate::atoms::names::PROTOTYPE.into())
    {
        replace(rt, dp, "toLocaleString", date_to_locale_string);
        replace(rt, dp, "toLocaleDateString", date_to_locale_date_string);
        replace(rt, dp, "toLocaleTimeString", date_to_locale_time_string);
    }
    let sp = rt.intrinsics.string_prototype;
    replace(rt, sp, "localeCompare", locale_compare);
    replace(rt, sp, "toLocaleUpperCase", to_locale_upper_case);
    replace(rt, sp, "toLocaleLowerCase", to_locale_lower_case);
}

fn this_number(rt: &mut Runtime, this: &Value) -> JsResult<f64> {
    match this {
        Value::Number(n) => Ok(*n),
        Value::Object(g) => match rt.heap.obj(*g).kind {
            ObjectKind::Number(n) => Ok(n),
            _ => rt.type_error("Number.prototype.toLocaleString requires that 'this' be a Number"),
        },
        _ => rt.type_error("Number.prototype.toLocaleString requires that 'this' be a Number"),
    }
}

fn format_number(rt: &mut Runtime, x: &Num, locales: &Value, options: &Value) -> JsResult<Value> {
    if locales.is_undefined() && options.is_undefined() {
        let cached = DEFAULTS.with(|d| d.borrow().number.clone());
        let nf = if let Some(nf) = cached {
            nf
        } else {
            {
                let nf = Rc::new(NumberFormat::new(rt, locales, options)?);
                DEFAULTS.with(|d| d.borrow_mut().number = Some(nf.clone()));
                nf
            }
        };
        return Ok(sv(rt, &nf.format(x)));
    }
    let nf = NumberFormat::new(rt, locales, options)?;
    Ok(sv(rt, &nf.format(x)))
}

fn number_to_locale_string(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let x = this_number(rt, this)?;
    format_number(rt, &Num::from_f64(x), &arg(args, 0), &arg(args, 1))
}

fn bigint_to_locale_string(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let b = match this {
        Value::BigInt(b) => *b,
        Value::Object(g) => match &rt.heap.obj(*g).kind {
            ObjectKind::BigInt(b) => *b,
            _ => return rt.type_error("BigInt.prototype.toLocaleString requires a BigInt"),
        },
        _ => return rt.type_error("BigInt.prototype.toLocaleString requires a BigInt"),
    };
    let n = Num::from_bigint(b.get(&rt.heap));
    format_number(rt, &n, &arg(args, 0), &arg(args, 1))
}

fn date_string(rt: &mut Runtime, this: &Value, args: &[Value], kind: usize) -> JsResult<Value> {
    let Value::Object(g) = this else {
        return rt.type_error("this is not a Date object.");
    };
    let ObjectKind::Date(t) = rt.heap.obj(*g).kind else {
        return rt.type_error("this is not a Date object.");
    };
    if t.is_nan() {
        return Ok(sv(rt, "Invalid Date"));
    }
    let (required, defaults) = [("any", "all"), ("date", "date"), ("time", "time")][kind];
    let (locales, options) = (arg(args, 0), arg(args, 1));
    let dtf = if locales.is_undefined() && options.is_undefined() {
        if let Some(f) = DEFAULTS.with(|d| d.borrow().dates[kind].clone()) {
            f
        } else {
            {
                let f = Rc::new(DateTimeFormat::new(
                    rt, &locales, &options, required, defaults,
                )?);
                DEFAULTS.with(|d| d.borrow_mut().dates[kind] = Some(f.clone()));
                f
            }
        }
    } else {
        Rc::new(DateTimeFormat::new(
            rt, &locales, &options, required, defaults,
        )?)
    };
    let s: String = dtf.partition_pattern(t).into_iter().map(|p| p.1).collect();
    Ok(sv(rt, &s))
}

fn date_to_locale_string(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    date_string(rt, this, args, 0)
}

fn date_to_locale_date_string(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    date_string(rt, this, args, 1)
}

fn date_to_locale_time_string(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    date_string(rt, this, args, 2)
}

fn this_string(rt: &mut Runtime, this: &Value, method: &str) -> JsResult<JsStr> {
    if this.is_nullish() {
        return rt.type_error(&format!(
            "String.prototype.{method} called on null or undefined"
        ));
    }
    rt.to_string(this)
}

fn locale_compare(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let s = this_string(rt, this, "localeCompare")?;
    let t = rt.to_string(&arg(args, 0))?;
    let (locales, options) = (arg(args, 1), arg(args, 2));
    let c = if locales.is_undefined() && options.is_undefined() {
        if let Some(c) = DEFAULTS.with(|d| d.borrow().collator.clone()) {
            c
        } else {
            {
                let c = Rc::new(Collator::new(rt, &locales, &options)?);
                DEFAULTS.with(|d| d.borrow_mut().collator = Some(c.clone()));
                c
            }
        }
    } else {
        Rc::new(Collator::new(rt, &locales, &options)?)
    };
    Collator::check_room(rt, s, t)?;
    Ok(Value::Number(
        match c.compare(s.units(&rt.heap), t.units(&rt.heap)) {
            std::cmp::Ordering::Less => -1.0,
            std::cmp::Ordering::Equal => 0.0,
            std::cmp::Ordering::Greater => 1.0,
        },
    ))
}

/// The language of the case mapping locale (`TransformCase`).
fn case_language(rt: &mut Runtime, locales: &Value) -> JsResult<String> {
    let list = super::canonicalize_locale_list(rt, locales)?;
    let first = list
        .first()
        .cloned()
        .unwrap_or_else(|| super::DEFAULT_LOCALE.to_string());
    Ok(first.split('-').next().unwrap_or("en").to_string())
}

fn ccc(c: u32) -> u8 {
    char::from_u32(c).map_or(0, switchy_unicode_normalization::canonical_combining_class)
}

/// `Soft_Dotted` letters (the common ones).
fn soft_dotted(c: u32) -> bool {
    matches!(
        c,
        0x69 | 0x6A
            | 0x12F
            | 0x249
            | 0x268
            | 0x29D
            | 0x2B2
            | 0x3F3
            | 0x456
            | 0x458
            | 0x1D62
            | 0x1D96
            | 0x1DA4
            | 0x1DA8
            | 0x1E2D
            | 0x1ECB
            | 0x2071
            | 0x2148
            | 0x2149
            | 0x2C7C
            | 0x1DF1A
    ) || (0x1D422..=0x1D6A5).contains(&c) && matches!((c - 0x1D422) % 26, 0 | 1)
}

/// `More_Above`: a class-230 mark follows `cps[i]` before a base character (class 0).
fn more_above(cps: &[u32], i: usize) -> bool {
    for &c in &cps[i + 1..] {
        match ccc(c) {
            0 => return false,
            230 => return true,
            _ => {}
        }
    }
    false
}

fn push_cp(out: &mut Vec<u16>, c: u32) {
    crate::lexer::push_utf16(out, c);
}

fn transform_case(rt: &mut Runtime, this: &Value, args: &[Value], upper: bool) -> JsResult<Value> {
    let s = this_string(
        rt,
        this,
        if upper {
            "toLocaleUpperCase"
        } else {
            "toLocaleLowerCase"
        },
    )?;
    let lang = case_language(rt, &arg(args, 0))?;
    if !matches!(lang.as_str(), "tr" | "az" | "lt") {
        return Ok(Value::String(crate::builtins::string::case_map(
            s,
            upper,
            &mut rt.heap,
        )));
    }
    rt.text_room(s, 12)?;
    let units = s.units(&rt.heap);
    let mut cps: Vec<u32> = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        let (c, n) =
            crate::string::code_point_at(units, i).unwrap_or_else(|| (u32::from(units[i]), 1));
        cps.push(c);
        i += n;
    }
    // Ordinary text is mapped in runs (context such as final sigma stays intact).
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut pending: Vec<u16> = Vec::new();
    let flush = |out: &mut Vec<u16>, pending: &mut Vec<u16>| {
        if !pending.is_empty() {
            let mapped = crate::builtins::string::case_map_units(pending, upper);
            pending.clear();
            out.extend_from_slice(&mapped);
        }
    };
    let mut skip_dot: Option<usize> = None;
    for (i, &c) in cps.iter().enumerate() {
        if skip_dot == Some(i) {
            continue;
        }
        let special: Option<Vec<u32>> = if matches!(lang.as_str(), "tr" | "az") {
            match (upper, c) {
                (true, 0x69) => Some(vec![0x130]),
                (false, 0x130) => Some(vec![0x69]),
                (false, 0x49) => {
                    // I followed by U+0307 (across marks that are not class 230) is a plain i.
                    let mut j = i + 1;
                    while j < cps.len() && !matches!(ccc(cps[j]), 0 | 230) {
                        j += 1;
                    }
                    if cps.get(j) == Some(&0x307) {
                        skip_dot = Some(j);
                        Some(vec![0x69])
                    } else {
                        Some(vec![0x131])
                    }
                }
                (false, 0x307) if i > 0 => {
                    // After I (handled above) the dot was removed; elsewhere it stays.
                    None
                }
                _ => None,
            }
        } else if upper {
            // Lithuanian: a dot above after a soft-dotted letter is dropped.
            if c == 0x307 {
                let base = cps[..i].iter().rev().find(|&&p| matches!(ccc(p), 0 | 230));
                if base.is_some_and(|&b| soft_dotted(b)) {
                    Some(Vec::new())
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            match c {
                0x49 if more_above(&cps, i) => Some(vec![0x69, 0x307]),
                0x4A if more_above(&cps, i) => Some(vec![0x6A, 0x307]),
                0x12E if more_above(&cps, i) => Some(vec![0x12F, 0x307]),
                0xCC => Some(vec![0x69, 0x307, 0x300]),
                0xCD => Some(vec![0x69, 0x307, 0x301]),
                0x128 => Some(vec![0x69, 0x307, 0x303]),
                _ => None,
            }
        };
        match special {
            Some(v) => {
                flush(&mut out, &mut pending);
                for x in v {
                    push_cp(&mut out, x);
                }
            }
            None => push_cp(&mut pending, c),
        }
    }
    flush(&mut out, &mut pending);
    Ok(Value::String(JsStr::from_units(out, &mut rt.heap)))
}

fn to_locale_upper_case(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    transform_case(rt, this, args, true)
}

fn to_locale_lower_case(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    transform_case(rt, this, args, false)
}
