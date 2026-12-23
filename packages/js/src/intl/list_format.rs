//! `Intl.ListFormat`.

use super::{IntlKind, options_object, plain_object, sv};
use crate::builtins::arg;
use crate::runtime::Runtime;
use crate::value::{Gc, JsResult, Throw, Value};

/// `Intl.ListFormat` internal slots.
#[derive(Debug, Clone)]
pub struct ListFormat {
    locale: String,
    data_locale: String,
    ty: &'static str,
    style: &'static str,
}

impl ListFormat {
    /// `CreatePartsFromList`.
    fn partition(&self, items: &[String]) -> Vec<(String, String)> {
        let data = super::locale_data(&self.data_locale);
        let kind = match self.ty {
            "disjunction" => "or",
            "unit" => "unit",
            _ => "standard",
        };
        let key = match self.style {
            "long" => kind.to_string(),
            s => format!("{kind}-{s}"),
        };
        let patterns = data
            .lists
            .iter()
            .find(|(k, _)| *k == key)
            .or_else(|| data.lists.iter().find(|(k, _)| *k == kind))
            .map_or(["{0}, {1}", "{0}, {1}", "{0}, {1}", "{0}, {1}"], |x| {
                x.1.map(super::data::Str::get)
            });
        let element = |s: &String| ("element".to_string(), s.clone());
        match items.len() {
            0 => Vec::new(),
            1 => vec![element(&items[0])],
            n => {
                // Build from the end: end pattern for the last two, middle, then start.
                let mut parts = apply(
                    if n == 2 { patterns[3] } else { patterns[2] },
                    vec![element(&items[n - 2])],
                    vec![element(&items[n - 1])],
                );
                for i in (0..n - 2).rev() {
                    let pat = if i == 0 { patterns[0] } else { patterns[1] };
                    parts = apply(pat, vec![element(&items[i])], parts);
                }
                parts
            }
        }
    }
}

/// Substitutes `{0}` and `{1}` with part lists.
fn apply(
    pattern: &str,
    a: Vec<(String, String)>,
    b: Vec<(String, String)>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let (mut a, mut b) = (Some(a), Some(b));
    let mut rest = pattern;
    while let Some(i) = rest.find('{') {
        if i > 0 {
            out.push(("literal".into(), rest[..i].to_string()));
        }
        let tail = &rest[i..];
        if tail.starts_with("{0}") {
            out.extend(a.take().unwrap_or_default());
        } else if tail.starts_with("{1}") {
            out.extend(b.take().unwrap_or_default());
        }
        rest = &tail[3.min(tail.len())..];
    }
    if !rest.is_empty() {
        out.push(("literal".into(), rest.to_string()));
    }
    out
}

pub(super) fn install(rt: &mut Runtime, intl: Gc) {
    let (_, proto) = super::make_service(rt, intl, "ListFormat", 0, ctor);
    rt.intrinsics.intl_list_format_prototype = proto;
    rt.define_method(proto, "format", 1, format);
    rt.define_method(proto, "formatToParts", 1, format_to_parts);
    rt.define_method(proto, "resolvedOptions", 0, resolved_options);
}

fn ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    let Some(nt) = nt else {
        return rt.type_error("Constructor Intl.ListFormat requires 'new'");
    };
    let requested = super::canonicalize_locale_list(rt, &arg(args, 0))?;
    let options = options_object(rt, &arg(args, 1))?;
    super::locale_matcher(rt, options)?;
    let r = super::resolve_locale(&requested, &[]);
    let ty = super::string_option(rt, options, "type", &["conjunction", "disjunction", "unit"])?;
    let style = super::string_option(rt, options, "style", &["long", "short", "narrow"])?;
    let f = ListFormat {
        locale: r.locale,
        data_locale: r.data_locale,
        ty: match ty.as_deref() {
            Some("disjunction") => "disjunction",
            Some("unit") => "unit",
            _ => "conjunction",
        },
        style: match style.as_deref() {
            Some("short") => "short",
            Some("narrow") => "narrow",
            _ => "long",
        },
    };
    let p = rt.intrinsics.intl_list_format_prototype;
    Ok(Value::Object(super::new_service(
        rt,
        Some(nt),
        p,
        IntlKind::ListFormat(f),
    )?))
}

fn this_lf(rt: &mut Runtime, this: &Value, what: &str) -> JsResult<ListFormat> {
    super::this_slots(rt, this, what, |k| match k {
        IntlKind::ListFormat(f) => Some(f),
        _ => None,
    })
    .map(|(_, f)| f)
}

/// `StringListFromIterable`.
fn string_list(rt: &mut Runtime, v: &Value) -> JsResult<Vec<String>> {
    if v.is_undefined() {
        return Ok(Vec::new());
    }
    let (it, next) = rt.get_iterator(v)?;
    let mut out = Vec::new();
    while let Some(x) = rt.iterator_step_value(&it, &next)? {
        let Value::String(s) = x else {
            let e = rt
                .type_error::<()>("list items must be strings")
                .unwrap_err();
            if let Throw::Value(_) = &e
                && let Ok(Some(m)) = rt.get_method(&it, crate::atoms::names::RETURN.into())
            {
                let _ = rt.call(&m, &it, &[]);
            }
            return Err(e);
        };
        out.push(s.to_rust_string(&rt.heap));
    }
    Ok(out)
}

fn format(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let f = this_lf(rt, this, "Intl.ListFormat.prototype.format")?;
    let items = string_list(rt, &arg(args, 0))?;
    Ok(sv(
        rt,
        &f.partition(&items)
            .into_iter()
            .map(|p| p.1)
            .collect::<String>(),
    ))
}

fn format_to_parts(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let f = this_lf(rt, this, "Intl.ListFormat.prototype.formatToParts")?;
    let items = string_list(rt, &arg(args, 0))?;
    let parts = f.partition(&items);
    super::parts_array(rt, &parts, None)
}

fn resolved_options(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let f = this_lf(rt, this, "Intl.ListFormat.prototype.resolvedOptions")?;
    let fields = vec![
        ("locale", sv(rt, &f.locale)),
        ("type", sv(rt, f.ty)),
        ("style", sv(rt, f.style)),
    ];
    plain_object(rt, fields)
}
