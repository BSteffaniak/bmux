//! An owned, minimal ECMA-402 `Intl`: `Collator`, `DateTimeFormat`, `ListFormat`,
//! `NumberFormat`, `PluralRules`, `RelativeTimeFormat` and `Segmenter`, plus
//! `Intl.getCanonicalLocales` and `Intl.supportedValuesOf`.
//!
//! Locale data comes from CLDR through `tools/generate_intl.rs` (`data`); `en` is built in and
//! the `intl-locales` feature adds more. Locale negotiation uses the lookup matcher (best fit is
//! the same), and the default locale is `en-US`.

pub mod collator;
pub mod data;
pub mod date_time_format;
pub mod decimal;
mod integration;
pub mod list_format;
pub mod locale;
pub mod number_format;
pub mod plural;
pub mod relative_time_format;
mod segment_tables;
pub mod segmenter;
pub mod tz;
#[cfg(feature = "intl-tzdb")]
mod tz_data;

use crate::atoms::{names, symbols};
use crate::object::ObjectKind;
use crate::runtime::Runtime;
use crate::shape::{CONFIGURABLE, WRITABLE};
use crate::string::JsStr;
use crate::value::{Gc, JsResult, PropertyKey, Value};

/// A `KeySpec` option value standing for null: the key resolves to its default and the
/// locale's extension keyword for it is dropped.
pub(crate) const NULL_OPTION: &str = "\0";

/// The default locale.
pub const DEFAULT_LOCALE: &str = "en-US";

/// The internal slots of an `Intl` service object.
#[derive(Debug, Clone)]
pub struct IntlObject {
    pub(crate) kind: IntlKind,
    /// A cached bound function (`format`, `compare`).
    pub(crate) bound: Option<Value>,
}

/// Which service an [`IntlObject`] is.
#[derive(Debug, Clone)]
pub(crate) enum IntlKind {
    Collator(collator::Collator),
    DateTimeFormat(Box<date_time_format::DateTimeFormat>),
    ListFormat(list_format::ListFormat),
    NumberFormat(Box<number_format::NumberFormat>),
    PluralRules(Box<plural::PluralRules>),
    RelativeTimeFormat(Box<relative_time_format::RelativeTimeFormat>),
    Segmenter(segmenter::Segmenter),
    Segments(segmenter::Segmenter, Value),
    SegmentIterator(segmenter::Segmenter, Value, usize),
}

impl IntlObject {
    /// The values the collector must trace.
    pub(crate) fn values(&self) -> impl Iterator<Item = &Value> {
        let extra = match &self.kind {
            IntlKind::Segments(_, s) | IntlKind::SegmentIterator(_, s, _) => Some(s),
            _ => None,
        };
        self.bound.iter().chain(extra)
    }
}

/// Installs `Intl` as a lazy global (created by [`materialize`] on first access, so documents
/// that never use it pay nothing) and the locale-sensitive methods of other built-ins.
pub(crate) fn install(rt: &mut Runtime) {
    integration::install(rt);
    let g = rt.intrinsics.global;
    let k = rt.atoms.intern_str("Intl");
    let o = rt.heap.obj_mut(g);
    o.put_named(
        &mut rt.shapes,
        k,
        crate::object::Slot::LazyPrototype,
        WRITABLE | CONFIGURABLE,
    );
}

/// Creates the `Intl` object, stores it in the global's lazy slot and returns it.
pub(crate) fn materialize(rt: &mut Runtime) -> Value {
    let was_native = rt.in_native;
    rt.set_in_native(true);
    let intl = create(rt);
    rt.set_in_native(was_native);
    let k = rt.atoms.intern_str("Intl");
    let g = rt.intrinsics.global;
    let o = rt.heap.obj_mut(g);
    o.replace_named(
        &rt.shapes,
        k,
        crate::object::Slot::Data(crate::value::Val::from(Value::Object(intl))),
    );
    Value::Object(intl)
}

fn create(rt: &mut Runtime) -> Gc {
    let op = rt.intrinsics.object_prototype;
    let intl = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    let tag_value = Value::string_in("Intl", &mut rt.heap);
    rt.define_value(intl, symbols::TO_STRING_TAG.into(), tag_value, CONFIGURABLE);
    rt.define_method(intl, "getCanonicalLocales", 1, get_canonical_locales);
    rt.define_method(intl, "supportedValuesOf", 1, supported_values_of);
    let holder = rt.new_object_with(None, ObjectKind::Ordinary);
    let sym = Value::Symbol(rt.atoms.new_symbol(Some(crate::string::ConstStr::from(
        "IntlLegacyConstructedSymbol",
    ))));
    rt.heap.obj_mut(holder).put_element(
        0,
        crate::object::Slot::Data(crate::value::Val::from(sym)),
        crate::shape::WEC,
    );
    rt.intrinsics.intl_fallback_holder = holder;
    collator::install(rt, intl);
    date_time_format::install(rt, intl);
    list_format::install(rt, intl);
    number_format::install(rt, intl);
    plural::install(rt, intl);
    relative_time_format::install(rt, intl);
    segmenter::install(rt, intl);
    intl
}

/// Creates a service constructor and prototype on `Intl`, with `supportedLocalesOf`.
pub(crate) fn make_service(
    rt: &mut Runtime,
    intl: Gc,
    name: &str,
    length: u32,
    ctor: crate::object::NativeFnPtr,
) -> (Gc, Gc) {
    let op = rt.intrinsics.object_prototype;
    let proto = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    let c = rt.native_fn(name, length, ctor, true);
    rt.define_value(c, names::PROTOTYPE.into(), Value::Object(proto), 0);
    rt.define_value(
        proto,
        names::CONSTRUCTOR.into(),
        Value::Object(c),
        WRITABLE | CONFIGURABLE,
    );
    let k = rt.atoms.key_str(name);
    rt.define_value(intl, k, Value::Object(c), WRITABLE | CONFIGURABLE);
    rt.define_method(c, "supportedLocalesOf", 1, supported_locales_of);
    let tag = format!("Intl.{name}");
    let tag = Value::String(JsStr::from_text(tag, &mut rt.heap));
    rt.define_value(proto, symbols::TO_STRING_TAG.into(), tag, CONFIGURABLE);
    (c, proto)
}

/// Creates a service object with its prototype from `new.target`.
pub(crate) fn new_service(
    rt: &mut Runtime,
    nt: Option<&Value>,
    default_proto: Gc,
    kind: IntlKind,
) -> JsResult<Gc> {
    let proto = rt.proto_from_ctor(nt, default_proto)?;
    Ok(rt.new_object_with(
        Some(proto),
        ObjectKind::Intl(Box::new(IntlObject { kind, bound: None })),
    ))
}

/// The service slots of `v`, when it is an `Intl` object.
pub(crate) fn slots(rt: &Runtime, v: &Value) -> Option<IntlKind> {
    let Value::Object(g) = v else { return None };
    match &rt.heap.obj(*g).kind {
        ObjectKind::Intl(i) => Some(i.kind.clone()),
        _ => None,
    }
}

pub(crate) fn set_slots(rt: &mut Runtime, g: Gc, kind: IntlKind) {
    if let ObjectKind::Intl(i) = &mut rt.heap.obj_mut(g).kind {
        i.kind = kind;
    }
}

/// The cached bound function of an `Intl` object, created by `make` on first use.
pub(crate) fn bound_function(
    rt: &mut Runtime,
    g: Gc,
    make: impl FnOnce(&mut Runtime) -> Value,
) -> Value {
    if let ObjectKind::Intl(i) = &rt.heap.obj(g).kind
        && let Some(b) = &i.bound
    {
        return b.clone();
    }
    let f = make(rt);
    if let ObjectKind::Intl(i) = &mut rt.heap.obj_mut(g).kind {
        i.bound = Some(f.clone());
    }
    f
}

// ----- options -----

/// `CoerceOptionsToObject`.
pub(crate) fn coerce_options(rt: &mut Runtime, options: &Value) -> JsResult<Gc> {
    if options.is_undefined() {
        return Ok(rt.new_object_with(None, ObjectKind::Ordinary));
    }
    rt.to_object(options)
}

/// `GetOptionsObject`.
pub(crate) fn options_object(rt: &mut Runtime, options: &Value) -> JsResult<Gc> {
    match options {
        Value::Undefined => Ok(rt.new_object_with(None, ObjectKind::Ordinary)),
        Value::Object(g) => Ok(*g),
        _ => rt.type_error("options must be an object"),
    }
}

/// `GetOption` for a string option: `None` when undefined.
pub(crate) fn string_option(
    rt: &mut Runtime,
    options: Gc,
    name: &str,
    values: &[&str],
) -> JsResult<Option<String>> {
    let k = rt.atoms.key_str(name);
    let v = rt.get(options, k)?;
    if v.is_undefined() {
        return Ok(None);
    }
    let s = rt.to_string(&v)?.to_rust_string(&rt.heap);
    if !values.is_empty() && !values.contains(&s.as_str()) {
        return rt.range_error(&format!("invalid value {s:?} for option {name}"));
    }
    Ok(Some(s))
}

/// `GetOption` for a boolean option.
pub(crate) fn bool_option(rt: &mut Runtime, options: Gc, name: &str) -> JsResult<Option<bool>> {
    let k = rt.atoms.key_str(name);
    let v = rt.get(options, k)?;
    Ok((!v.is_undefined()).then(|| v.truthy(&rt.heap)))
}

/// `DefaultNumberOption`.
pub(crate) fn default_number(
    rt: &mut Runtime,
    v: &Value,
    min: f64,
    max: f64,
    name: &str,
) -> JsResult<Option<u32>> {
    if v.is_undefined() {
        return Ok(None);
    }
    let n = rt.to_number(v)?;
    if n.is_nan() || n < min || n > max {
        return rt.range_error(&format!("{name} is out of range"));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Range-checked.
    Ok(Some(n.floor() as u32))
}

/// `GetNumberOption`.
pub(crate) fn number_option(
    rt: &mut Runtime,
    options: Gc,
    name: &str,
    min: f64,
    max: f64,
) -> JsResult<Option<u32>> {
    let k = rt.atoms.key_str(name);
    let v = rt.get(options, k)?;
    default_number(rt, &v, min, max, name)
}

// ----- locales -----

/// `CanonicalizeLocaleList`.
pub(crate) fn canonicalize_locale_list(rt: &mut Runtime, locales: &Value) -> JsResult<Vec<String>> {
    if locales.is_undefined() {
        return Ok(Vec::new());
    }
    let o = if matches!(locales, Value::String(_)) {
        rt.new_array(vec![locales.clone()])
    } else {
        rt.to_object(locales)?
    };
    let len = rt.length_of_array_like(o)?;
    let mut seen: Vec<String> = Vec::new();
    for k in 0..len {
        #[allow(clippy::cast_precision_loss)] // Lengths are at most 2^53 - 1.
        let key = rt.to_property_key(&Value::Number(k as f64))?;
        if !rt.has_property(o, key)? {
            continue;
        }
        let v = rt.get(o, key)?;
        if !matches!(v, Value::String(_) | Value::Object(_)) {
            return rt.type_error("locale must be a string or object");
        }
        let tag = rt.to_string(&v)?.to_rust_string(&rt.heap);
        let Some(c) = locale::canonicalize_tag(&tag) else {
            return rt.range_error(&format!("Incorrect locale information provided: {tag}"));
        };
        if !seen.contains(&c) {
            seen.push(c);
        }
    }
    Ok(seen)
}

/// Whether `tag` (without extensions) is an available locale.
fn is_available(tag: &str) -> bool {
    tag == DEFAULT_LOCALE || data::all().iter().any(|d| d.tag == tag)
}

/// Whether `tag` names a language CLDR knows (locale-independent services such as
/// `Segmenter` support all of them).
pub(crate) fn is_known_language(tag: &str) -> bool {
    let lang = tag.split('-').next().unwrap_or("");
    is_available(tag)
        || (!tag.contains('-')
            && data::supplemental::LIKELY_REGIONS
                .binary_search_by(|(k, _)| (*k).cmp(lang))
                .is_ok())
}

/// `BestAvailableLocale` over an availability predicate.
pub(crate) fn best_available_in(tag: &str, available: &dyn Fn(&str) -> bool) -> Option<String> {
    let mut candidate = tag.to_string();
    loop {
        if available(&candidate) {
            return Some(candidate);
        }
        let pos = candidate.rfind('-')?;
        let mut cut = pos;
        if cut >= 2 && candidate.as_bytes()[cut - 2] == b'-' {
            cut -= 2;
        }
        candidate.truncate(cut);
    }
}

/// The tag without its `-u-` extension (and its private use part kept).
fn without_unicode_extension(tag: &str) -> (String, Option<String>) {
    let Some(t) = locale::parse(tag) else {
        return (tag.to_string(), None);
    };
    let mut base = t.clone();
    let u = t.extensions.iter().find(|(c, _)| *c == 'u').cloned();
    base.extensions.retain(|(c, _)| *c != 'u');
    (base.to_tag(), u.map(|(_, s)| s.join("-")))
}

/// The locale data for a resolved locale.
#[must_use]
pub fn locale_data(tag: &str) -> &'static data::LocaleData {
    let lang = tag.split('-').next().unwrap_or("en");
    data::get(lang).unwrap_or_else(data::en)
}

/// A resolved locale: the locale tag and the values of the relevant extension keys.
#[derive(Debug, Clone)]
pub(crate) struct Resolved {
    pub locale: String,
    /// The locale without any extension (for data lookup).
    pub data_locale: String,
    pub keys: Vec<(&'static str, String)>,
}

impl Resolved {
    pub fn key(&self, k: &str) -> Option<&str> {
        self.keys
            .iter()
            .find(|(x, _)| *x == k)
            .map(|(_, v)| v.as_str())
    }
}

/// The values a service supports for a relevant extension key (the first is the default),
/// and an option value the caller read for it.
pub(crate) struct KeySpec<'a> {
    pub key: &'static str,
    pub supported: &'a dyn Fn(&str, &str) -> bool,
    pub default: String,
    pub option: Option<String>,
}

/// `ResolveLocale` with the lookup matcher.
pub(crate) fn resolve_locale(requested: &[String], keys: &[KeySpec<'_>]) -> Resolved {
    resolve_locale_in(requested, keys, &is_available)
}

/// `ResolveLocale` over an availability predicate.
pub(crate) fn resolve_locale_in(
    requested: &[String],
    keys: &[KeySpec<'_>],
    available: &dyn Fn(&str) -> bool,
) -> Resolved {
    let mut found: Option<(String, Option<String>)> = None;
    for tag in requested {
        let (base, ext) = without_unicode_extension(tag);
        if let Some(avail) = best_available_in(&base, available) {
            found = Some((avail, ext));
            break;
        }
    }
    let (found, ext) = found.unwrap_or_else(|| (DEFAULT_LOCALE.to_string(), None));
    let keywords: Vec<(String, String)> = ext
        .as_ref()
        .and_then(|e| locale::parse(&format!("und-u-{e}")))
        .map(|t| t.unicode_keywords())
        .unwrap_or_default();
    let mut added: Vec<(String, String)> = Vec::new();
    let mut out = Vec::new();
    for spec in keys {
        let mut value = spec.default.clone();
        let mut addition: Option<(String, String)> = None;
        if let Some((_, req)) = keywords.iter().find(|(k, _)| k == spec.key) {
            let req = if req.is_empty() { "true" } else { req.as_str() };
            if (spec.supported)(&found, req) {
                value = req.to_string();
                addition = Some((spec.key.to_string(), req.to_string()));
            }
        }
        if spec.option.as_deref() == Some(NULL_OPTION) {
            value.clone_from(&spec.default);
            addition = None;
        } else if let Some(opt) = &spec.option
            && (spec.supported)(&found, opt)
            && *opt != value
        {
            value.clone_from(opt);
            addition = None;
        }
        if let Some(a) = addition {
            added.push(a);
        }
        out.push((spec.key, value));
    }
    let data_locale = found.clone();
    let mut locale = found;
    if !added.is_empty() {
        let mut ext = String::from("-u");
        for (k, v) in &added {
            ext.push('-');
            ext.push_str(k);
            if v != "true" {
                ext.push('-');
                ext.push_str(v);
            }
        }
        // Insert before a private use part.
        let (head, tail) = locale
            .find("-x-")
            .map_or((locale.as_str(), ""), |i| locale.split_at(i));
        locale = locale::canonicalize_tag(&format!("{head}{ext}{tail}"))
            .unwrap_or_else(|| locale.clone());
    }
    Resolved {
        locale,
        data_locale,
        keys: out,
    }
}

/// Reads `localeMatcher` (validated, then unused: lookup and best fit agree).
pub(crate) fn locale_matcher(rt: &mut Runtime, options: Gc) -> JsResult<()> {
    string_option(rt, options, "localeMatcher", &["lookup", "best fit"])?;
    Ok(())
}

/// Validates a `-u-` value option (`numberingSystem`, `calendar`, `collation`): 3-8
/// alphanumerics, possibly several `-`-separated.
pub(crate) fn extension_value_option(
    rt: &mut Runtime,
    options: Gc,
    name: &str,
) -> JsResult<Option<String>> {
    let v = string_option(rt, options, name, &[])?;
    if let Some(s) = &v {
        let ok = !s.is_empty()
            && s.split('-').all(|p| {
                (3..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric())
            });
        if !ok {
            return rt.range_error(&format!("invalid {name}: {s}"));
        }
        return Ok(Some(s.to_ascii_lowercase()));
    }
    Ok(v)
}

/// Numbering systems with simple digit mappings: the digits for `nu`.
#[must_use]
pub fn numbering_digits(nu: &str) -> Option<&'static str> {
    data::supplemental::NUMBERING_SYSTEMS
        .binary_search_by(|(k, _)| (*k).cmp(nu))
        .ok()
        .map(|i| data::supplemental::NUMBERING_SYSTEMS[i].1)
}

fn array_of(rt: &mut Runtime, items: Vec<String>) -> Value {
    let vals = items
        .into_iter()
        .map(|s| Value::String(JsStr::from_text(s, &mut rt.heap)))
        .collect();
    Value::Object(rt.new_array(vals))
}

fn get_canonical_locales(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let list = canonicalize_locale_list(rt, &crate::builtins::arg(args, 0))?;
    Ok(array_of(rt, list))
}

/// `Intl.supportedLocalesOf` shared by every service constructor.
fn supported_locales_of(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    supported_in(rt, args, &is_available)
}

/// `supportedLocalesOf` for services that support every known language.
pub(crate) fn supported_locales_of_any(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    supported_in(rt, args, &is_known_language)
}

fn supported_in(
    rt: &mut Runtime,
    args: &[Value],
    available: &dyn Fn(&str) -> bool,
) -> JsResult<Value> {
    let requested = canonicalize_locale_list(rt, &crate::builtins::arg(args, 0))?;
    let options = coerce_options(rt, &crate::builtins::arg(args, 1))?;
    locale_matcher(rt, options)?;
    let list: Vec<String> = requested
        .into_iter()
        .filter(|t| best_available_in(&without_unicode_extension(t).0, available).is_some())
        .collect();
    Ok(array_of(rt, list))
}

/// Calendars `DateTimeFormat` supports.
pub const CALENDARS: &[&str] = &["gregory", "iso8601"];
/// Collations `Collator` supports besides the default.
pub const COLLATIONS: &[&str] = &["emoji", "eor"];

fn supported_values_of(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let key = rt
        .to_string(&crate::builtins::arg(args, 0))?
        .to_rust_string(&rt.heap);
    let mut list: Vec<String> = match key.as_str() {
        "calendar" => CALENDARS.iter().map(|s| (*s).to_string()).collect(),
        "collation" => COLLATIONS.iter().map(|s| (*s).to_string()).collect(),
        "currency" => data::supplemental::KEYWORD_VALUES
            .iter()
            .filter(|(k, v)| *k == "u-cu" && v.len() == 3)
            .map(|(_, v)| v.to_ascii_uppercase())
            .collect(),
        "numberingSystem" => data::supplemental::NUMBERING_SYSTEMS
            .iter()
            .map(|(k, _)| (*k).to_string())
            .collect(),
        "timeZone" => tz::available(),
        "unit" => number_format::SANCTIONED_UNITS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        _ => return rt.range_error(&format!("invalid key: {key}")),
    };
    list.sort();
    list.dedup();
    Ok(array_of(rt, list))
}

/// The realm's `%Intl%.[[FallbackSymbol]]`.
fn fallback_symbol(rt: &Runtime) -> Value {
    let holder = rt.intrinsics.intl_fallback_holder;
    rt.heap
        .obj(holder)
        .get_element(0)
        .map(|p| p.slot.value())
        .unwrap_or_default()
}

/// Whether `proto` is on `o`'s prototype chain (`OrdinaryHasInstance` for an Intl
/// constructor, whose `prototype` is fixed).
fn inherits(rt: &mut Runtime, o: Gc, proto: Gc) -> JsResult<bool> {
    let mut cur = rt.get_prototype_of(o)?;
    while let Some(p) = cur {
        if p == proto {
            return Ok(true);
        }
        cur = rt.get_prototype_of(p)?;
    }
    Ok(false)
}

/// `ChainNumberFormat` / `ChainDateTimeFormat`: a constructor called as a function on an
/// object inheriting from its prototype stores the new object on it.
pub(crate) fn chain_legacy(
    rt: &mut Runtime,
    this: &Value,
    proto: Gc,
    created: Gc,
) -> JsResult<Value> {
    if let Value::Object(o) = this
        && inherits(rt, *o, proto)?
    {
        let sym = fallback_symbol(rt);
        let key = rt.to_property_key(&sym)?;
        let desc = crate::runtime::ops::PropDesc {
            value: Some(Value::Object(created)),
            writable: Some(false),
            enumerable: Some(false),
            configurable: Some(false),
            ..crate::runtime::ops::PropDesc::default()
        };
        rt.define_property_or_throw(*o, key, desc)?;
        return Ok(this.clone());
    }
    Ok(Value::Object(created))
}

/// `UnwrapNumberFormat` / `UnwrapDateTimeFormat`.
pub(crate) fn unwrap_legacy(rt: &mut Runtime, this: &Value, proto: Gc) -> JsResult<Value> {
    if let Value::Object(o) = this
        && slots(rt, this).is_none()
        && inherits(rt, *o, proto)?
    {
        let sym = fallback_symbol(rt);
        let key = rt.to_property_key(&sym)?;
        return rt.get(*o, key);
    }
    Ok(this.clone())
}

/// `this` as an `Intl` object of the given kind, or a `TypeError`.
pub(crate) fn this_slots<T>(
    rt: &mut Runtime,
    this: &Value,
    what: &str,
    pick: impl Fn(IntlKind) -> Option<T>,
) -> JsResult<(Gc, T)> {
    if let Value::Object(g) = this
        && let Some(k) = slots(rt, this)
        && let Some(t) = pick(k)
    {
        return Ok((*g, t));
    }
    rt.type_error(&format!("{what} called on an incompatible receiver"))
}

/// Builds a plain object from (name, value) pairs in order (`resolvedOptions`).
pub(crate) fn plain_object(rt: &mut Runtime, fields: Vec<(&str, Value)>) -> JsResult<Value> {
    let o = rt.new_object();
    for (k, v) in fields {
        if v.is_undefined() {
            continue;
        }
        let key: PropertyKey = rt.atoms.key_str(k);
        rt.create_data_property_or_throw(o, key, v)?;
    }
    Ok(Value::Object(o))
}

/// A string value.
pub(crate) fn sv(rt: &mut Runtime, s: &str) -> Value {
    rt.string_value(s)
}

/// An array of `{ type, value }` parts (with an optional extra field per part).
pub(crate) fn parts_array(
    rt: &mut Runtime,
    parts: &[(String, String)],
    extra: Option<(&str, &[Option<String>])>,
) -> JsResult<Value> {
    let mut items = Vec::with_capacity(parts.len());
    for (i, (t, v)) in parts.iter().enumerate() {
        let mut fields = vec![("type", sv(rt, t)), ("value", sv(rt, v))];
        if let Some((name, vals)) = extra
            && let Some(Some(x)) = vals.get(i)
        {
            fields.push((name, sv(rt, x)));
        }
        items.push(plain_object(rt, fields)?);
    }
    Ok(Value::Object(rt.new_array(items)))
}
