//! `Intl.RelativeTimeFormat`.

use super::decimal::Num;
use super::number_format::NumberFormat;
use super::{IntlKind, KeySpec, coerce_options, plain_object, sv};
use crate::builtins::arg;
use crate::runtime::Runtime;
use crate::value::{Gc, JsResult, Value};

/// `Intl.RelativeTimeFormat` internal slots.
#[derive(Debug, Clone)]
pub struct RelativeTimeFormat {
    locale: String,
    data_locale: String,
    numbering_system: String,
    style: &'static str,
    numeric: &'static str,
    nf: NumberFormat,
}

const UNITS: &[&str] = &[
    "second", "minute", "hour", "day", "week", "month", "quarter", "year",
];

impl RelativeTimeFormat {
    /// `PartitionRelativeTimePattern`: parts with the unit of number parts.
    fn partition(
        &self,
        rt: &mut Runtime,
        value: f64,
        unit: &str,
    ) -> JsResult<Vec<(String, String, Option<String>)>> {
        if !value.is_finite() {
            return rt.range_error("relative time value must be finite");
        }
        let singular = unit.strip_suffix('s').unwrap_or(unit);
        if !UNITS.contains(&singular) {
            return rt.range_error(&format!("invalid unit: {unit}"));
        }
        let data = super::locale_data(&self.data_locale);
        let field = match self.style {
            "short" => format!("{singular}-short"),
            "narrow" => format!("{singular}-narrow"),
            _ => singular.to_string(),
        };
        let f = data
            .relative
            .iter()
            .find(|f| f.field == field)
            .or_else(|| data.relative.iter().find(|f| f.field == singular));
        let Some(f) = f else {
            return Ok(vec![(
                "literal".into(),
                format!("{value} {singular}"),
                None,
            )]);
        };
        if self.numeric == "auto" && value.fract() == 0.0 && value.abs() <= 3.0 {
            #[allow(clippy::cast_possible_truncation)] // |value| <= 3.
            let n = value as i8;
            if let Some((_, text)) = f.relative.iter().find(|(k, _)| *k == n) {
                return Ok(vec![("literal".into(), (*text).to_string(), None)]);
            }
        }
        let past = value < 0.0 || (value == 0.0 && value.is_sign_negative());
        let x = Num::from_f64(value.abs());
        let parts = self.nf.partition(&x);
        let int: String = parts
            .iter()
            .filter(|p| p.0 == "integer")
            .map(|p| p.1.as_str())
            .collect();
        let frac: String = parts
            .iter()
            .filter(|p| p.0 == "fraction")
            .map(|p| p.1.as_str())
            .collect();
        let cat = super::plural::category(data.cardinal, &int, &frac);
        let patterns = if past { f.past } else { f.future };
        let pattern = patterns
            .iter()
            .find(|p| p.0 == cat)
            .or_else(|| patterns.iter().find(|p| p.0 == "other"))
            .map_or("{0}", |p| p.1);
        let (before, after) = pattern.split_once("{0}").unwrap_or((pattern, ""));
        let mut out = Vec::new();
        if !before.is_empty() {
            out.push(("literal".into(), before.to_string(), None));
        }
        for (t, v) in parts {
            out.push((t, v, Some(singular.to_string())));
        }
        if !after.is_empty() {
            out.push(("literal".into(), after.to_string(), None));
        }
        Ok(out)
    }
}

pub(super) fn install(rt: &mut Runtime, intl: Gc) {
    let (_, proto) = super::make_service(rt, intl, "RelativeTimeFormat", 0, ctor);
    rt.intrinsics.intl_relative_time_format_prototype = proto;
    rt.define_method(proto, "format", 2, format);
    rt.define_method(proto, "formatToParts", 2, format_to_parts);
    rt.define_method(proto, "resolvedOptions", 0, resolved_options);
}

fn ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    let Some(nt) = nt else {
        return rt.type_error("Constructor Intl.RelativeTimeFormat requires 'new'");
    };
    let requested = super::canonicalize_locale_list(rt, &arg(args, 0))?;
    let options = coerce_options(rt, &arg(args, 1))?;
    super::locale_matcher(rt, options)?;
    let nu = super::extension_value_option(rt, options, "numberingSystem")?;
    let r = super::resolve_locale(
        &requested,
        &[KeySpec {
            key: "nu",
            supported: &super::number_format::supported_nu,
            default: "latn".into(),
            option: nu,
        }],
    );
    let style = super::string_option(rt, options, "style", &["long", "short", "narrow"])?;
    let numeric = super::string_option(rt, options, "numeric", &["always", "auto"])?;
    // The number format: the resolved locale with its numbering system.
    let empty = rt.new_object_with(None, crate::object::ObjectKind::Ordinary);
    let nk = rt.atoms.key_str("numberingSystem");
    let nu_value = r.key("nu").unwrap_or("latn").to_string();
    let value = sv(rt, &nu_value);
    rt.create_data_property_or_throw(empty, nk, value)?;
    let nf = NumberFormat::with_options(rt, std::slice::from_ref(&r.data_locale), empty, None)?;
    let f = RelativeTimeFormat {
        locale: r.locale.clone(),
        data_locale: r.data_locale.clone(),
        numbering_system: nu_value,
        style: match style.as_deref() {
            Some("short") => "short",
            Some("narrow") => "narrow",
            _ => "long",
        },
        numeric: if numeric.as_deref() == Some("auto") {
            "auto"
        } else {
            "always"
        },
        nf,
    };
    let p = rt.intrinsics.intl_relative_time_format_prototype;
    Ok(Value::Object(super::new_service(
        rt,
        Some(nt),
        p,
        IntlKind::RelativeTimeFormat(Box::new(f)),
    )?))
}

fn this_rtf(rt: &mut Runtime, this: &Value, what: &str) -> JsResult<RelativeTimeFormat> {
    super::this_slots(rt, this, what, |k| match k {
        IntlKind::RelativeTimeFormat(f) => Some(*f),
        _ => None,
    })
    .map(|(_, f)| f)
}

fn args_of(rt: &mut Runtime, args: &[Value]) -> JsResult<(f64, String)> {
    let v = rt.to_number(&arg(args, 0))?;
    let u = rt.to_string(&arg(args, 1))?.to_rust_string(&rt.heap);
    Ok((v, u))
}

fn format(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let f = this_rtf(rt, this, "Intl.RelativeTimeFormat.prototype.format")?;
    let (v, u) = args_of(rt, args)?;
    let parts = f.partition(rt, v, &u)?;
    Ok(sv(rt, &parts.into_iter().map(|p| p.1).collect::<String>()))
}

fn format_to_parts(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let f = this_rtf(rt, this, "Intl.RelativeTimeFormat.prototype.formatToParts")?;
    let (v, u) = args_of(rt, args)?;
    let parts = f.partition(rt, v, &u)?;
    let tv: Vec<(String, String)> = parts.iter().map(|p| (p.0.clone(), p.1.clone())).collect();
    let units: Vec<Option<String>> = parts.iter().map(|p| p.2.clone()).collect();
    super::parts_array(rt, &tv, Some(("unit", &units)))
}

fn resolved_options(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let f = this_rtf(
        rt,
        this,
        "Intl.RelativeTimeFormat.prototype.resolvedOptions",
    )?;
    let fields = vec![
        ("locale", sv(rt, &f.locale)),
        ("style", sv(rt, f.style)),
        ("numeric", sv(rt, f.numeric)),
        ("numberingSystem", sv(rt, &f.numbering_system)),
    ];
    plain_object(rt, fields)
}
