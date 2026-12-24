//! `Intl.Collator`.
//!
//! An approximation of the CLDR root collation: primary weights order
//! whitespace, punctuation, symbols, digits (by value) and letters (by script, then by base
//! letter after canonical decomposition and case folding); secondary weights are the
//! combining marks; tertiary weights are case (lowercase first unless `caseFirst: "upper"`).

use super::{IntlKind, KeySpec, coerce_options, plain_object, sv};
use crate::builtins::arg;
use crate::object::NativeImpl;
use crate::runtime::Runtime;
use crate::string::JsStr;
use crate::unicode;
use crate::value::{Gc, JsResult, Value};
use std::cmp::Ordering;

/// `Intl.Collator` internal slots.
#[derive(Debug, Clone)]
pub struct Collator {
    locale: String,
    usage: &'static str,
    sensitivity: &'static str,
    ignore_punctuation: bool,
    collation: String,
    numeric: bool,
    case_first: String,
}

/// One collation element: (primary, secondary, tertiary).
type Element = (u32, u32, u8);

fn is_combining(c: u32) -> bool {
    matches!(unicode::general_category(c), "Mn" | "Me" | "Mc")
}

/// The primary group and weight of a base character.
fn primary(c: u32) -> u32 {
    let gc = unicode::general_category(c);
    let group: u32 = match gc.as_bytes()[0] {
        b'Z' | b'C' => 1,
        b'P' => 2,
        b'S' => 3,
        b'N' => 4,
        _ => 5,
    };
    let within = if group == 5 {
        // Letters: by script, then by the case-folded code point.
        (u32::from(unicode::script(c)) << 21) | unicode::simple_fold(c)
    } else if gc == "Nd" {
        char::from_u32(c)
            .and_then(|ch| ch.to_digit(10))
            .unwrap_or(0)
    } else {
        c
    };
    (group << 28) | (within & 0x0FFF_FFFF)
}

impl Collator {
    #[allow(clippy::many_single_char_names)] // c, n, i, d, m: code point walking.
    fn elements(&self, s: &[u16]) -> Vec<Element> {
        let nfd = switchy_unicode_normalization::normalize_utf16(
            s,
            switchy_unicode_normalization::Form::Nfd,
        );
        let units: &[u16] = &nfd;
        let upper_first = self.case_first == "upper";
        let mut out: Vec<Element> = Vec::with_capacity(units.len());
        let mut i = 0;
        while i < units.len() {
            let (c, n) =
                crate::string::code_point_at(units, i).unwrap_or_else(|| (u32::from(units[i]), 1));
            i += n;
            if is_combining(c) {
                if let Some(last) = out.last_mut() {
                    // Accumulate the marks of the preceding base character.
                    last.1 = last.1.wrapping_mul(0x1_0001).wrapping_add(c);
                }
                continue;
            }
            let gc = unicode::general_category(c);
            if self.ignore_punctuation && (gc.starts_with('P') || gc.starts_with('Z')) {
                continue;
            }
            if self.numeric && gc == "Nd" {
                // A run of digits weighs as its numeric value: leading zeros dropped, then by
                // length, then digit by digit.
                let mut digits = vec![
                    char::from_u32(c)
                        .and_then(|ch| ch.to_digit(10))
                        .unwrap_or(0),
                ];
                while i < units.len() {
                    let (d, m) = crate::string::code_point_at(units, i).unwrap_or((0, 1));
                    if unicode::general_category(d) != "Nd" {
                        break;
                    }
                    digits.push(
                        char::from_u32(d)
                            .and_then(|ch| ch.to_digit(10))
                            .unwrap_or(0),
                    );
                    i += m;
                }
                let start = digits
                    .iter()
                    .position(|&d| d != 0)
                    .unwrap_or_else(|| digits.len().saturating_sub(1));
                let sig = &digits[start..];
                out.push((
                    (4 << 28) | (0x100 + u32::try_from(sig.len()).unwrap_or(0xFFFF)),
                    0,
                    0,
                ));
                for d in sig {
                    out.push(((4 << 28) | d, 0, 0));
                }
                continue;
            }
            // Expansions for a few letters (root collation).
            let base = match c {
                0xDF => vec![0x73, 0x73],
                0xE6 | 0xC6 => vec![0x61, 0x65],
                0x153 | 0x152 => vec![0x6F, 0x65],
                _ => vec![c],
            };
            let lower = unicode::simple_fold(c) == c;
            let tertiary = match (lower, upper_first) {
                (true, false) | (false, true) => 1,
                _ => 2,
            };
            let tertiary = if gc.starts_with('L') { tertiary } else { 0 };
            for b in base {
                out.push((primary(b), 0, tertiary));
            }
        }
        out
    }

    /// Checks the heap bound for the elements [`Self::compare`] makes of long strings.
    ///
    /// # Errors
    ///
    /// * They would not fit.
    pub(crate) fn check_room(rt: &mut Runtime, a: JsStr, b: JsStr) -> JsResult<()> {
        let units = a.len(&rt.heap) + b.len(&rt.heap);
        if units < crate::runtime::LONG_TEXT {
            return Ok(());
        }
        // Its UTF-16 form and its decomposition (up to twice as long), and as many elements.
        rt.reserve_heap(units * (2 + 2 * (2 + size_of::<Element>())))
    }

    /// `CompareStrings`.
    #[must_use]
    #[allow(clippy::many_single_char_names)] // a, b, x, y, p, s, t: the levels compared.
    pub fn compare(&self, a: &[u16], b: &[u16]) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        let (x, y) = (self.elements(a), self.elements(b));
        let level = |f: fn(&Element) -> u32| -> Ordering { x.iter().map(f).cmp(y.iter().map(f)) };
        let p = level(|e| e.0);
        if p != Ordering::Equal {
            return p;
        }
        let accent = matches!(self.sensitivity, "accent" | "variant");
        let case = matches!(self.sensitivity, "case" | "variant");
        if accent {
            let s = level(|e| e.1);
            if s != Ordering::Equal {
                return s;
            }
        }
        if case {
            let t = level(|e| u32::from(e.2));
            if t != Ordering::Equal {
                return t;
            }
        }
        Ordering::Equal
    }

    /// The collator `localeCompare` uses.
    ///
    /// # Errors
    ///
    /// * Invalid locales or options.
    pub(crate) fn new(rt: &mut Runtime, locales: &Value, options: &Value) -> JsResult<Self> {
        let requested = super::canonicalize_locale_list(rt, locales)?;
        let options = coerce_options(rt, options)?;
        let usage = super::string_option(rt, options, "usage", &["sort", "search"])?;
        super::locale_matcher(rt, options)?;
        let collation = super::extension_value_option(rt, options, "collation")?;
        let numeric = super::bool_option(rt, options, "numeric")?.map(|b| b.to_string());
        let case_first =
            super::string_option(rt, options, "caseFirst", &["upper", "lower", "false"])?;
        let r = super::resolve_locale(
            &requested,
            &[
                KeySpec {
                    key: "co",
                    supported: &|_, v| super::COLLATIONS.contains(&v),
                    default: "default".into(),
                    option: collation,
                },
                KeySpec {
                    key: "kf",
                    supported: &|_, v| matches!(v, "upper" | "lower" | "false"),
                    default: "false".into(),
                    option: case_first,
                },
                KeySpec {
                    key: "kn",
                    supported: &|_, v| matches!(v, "true" | "false"),
                    default: "false".into(),
                    option: numeric,
                },
            ],
        );
        let sensitivity = super::string_option(
            rt,
            options,
            "sensitivity",
            &["base", "accent", "case", "variant"],
        )?;
        let ignore = super::bool_option(rt, options, "ignorePunctuation")?.unwrap_or(false);
        let usage = if usage.as_deref() == Some("search") {
            "search"
        } else {
            "sort"
        };
        Ok(Self {
            locale: r.locale.clone(),
            usage,
            sensitivity: match sensitivity.as_deref() {
                Some("base") => "base",
                Some("accent") => "accent",
                Some("case") => "case",
                _ => "variant",
            },
            ignore_punctuation: ignore,
            collation: r.key("co").unwrap_or("default").to_string(),
            numeric: r.key("kn") == Some("true"),
            case_first: r.key("kf").unwrap_or("false").to_string(),
        })
    }
}

pub(super) fn install(rt: &mut Runtime, intl: Gc) {
    let (_, proto) = super::make_service(rt, intl, "Collator", 0, ctor);
    rt.intrinsics.intl_collator_prototype = proto;
    let k = rt.atoms.key_str("compare");
    crate::builtins::getter(rt, proto, k, "compare", compare_getter);
    rt.define_method(proto, "resolvedOptions", 0, resolved_options);
}

fn ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    let c = Collator::new(rt, &arg(args, 0), &arg(args, 1))?;
    let p = rt.intrinsics.intl_collator_prototype;
    let nt = nt
        .cloned()
        .or_else(|| rt.current_callee().map(Value::Object));
    let g = super::new_service(rt, nt.as_ref(), p, IntlKind::Collator(c))?;
    Ok(Value::Object(g))
}

fn this_collator(rt: &mut Runtime, this: &Value, what: &str) -> JsResult<(Gc, Collator)> {
    super::this_slots(rt, this, what, |k| match k {
        IntlKind::Collator(c) => Some(c),
        _ => None,
    })
}

fn compare_getter(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (g, _) = this_collator(rt, this, "get Intl.Collator.prototype.compare")?;
    Ok(super::bound_function(rt, g, |rt| {
        Value::Object(rt.native_fn_with(
            "",
            2,
            NativeImpl::Builtin(bound_compare),
            false,
            vec![Value::Object(g)],
        ))
    }))
}

fn bound_compare(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let target = crate::runtime::native_data(rt, 0);
    let (_, c) = this_collator(rt, &target, "compare")?;
    let a = rt.to_string(&arg(args, 0))?;
    let b = rt.to_string(&arg(args, 1))?;
    Collator::check_room(rt, a, b)?;
    Ok(Value::Number(
        match c.compare(a.units(&rt.heap), b.units(&rt.heap)) {
            Ordering::Less => -1.0,
            Ordering::Equal => 0.0,
            Ordering::Greater => 1.0,
        },
    ))
}

fn resolved_options(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (_, c) = this_collator(rt, this, "Intl.Collator.prototype.resolvedOptions")?;
    let fields = vec![
        ("locale", sv(rt, &c.locale)),
        ("usage", sv(rt, c.usage)),
        ("sensitivity", sv(rt, c.sensitivity)),
        ("ignorePunctuation", Value::Bool(c.ignore_punctuation)),
        ("collation", sv(rt, &c.collation)),
        ("numeric", Value::Bool(c.numeric)),
        ("caseFirst", sv(rt, &c.case_first)),
    ];
    plain_object(rt, fields)
}
