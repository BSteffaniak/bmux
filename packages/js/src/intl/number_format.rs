//! `Intl.NumberFormat`: ECMA-402 with the `NumberFormat` v3 additions (rounding modes and
//! increments, rounding priority, `formatRange`, string and `BigInt` inputs).

use super::decimal::{Num, Rounded, RoundingMode, to_fixed, to_precision};
use super::{IntlKind, KeySpec, coerce_options, data, plain_object, sv};
use crate::builtins::arg;
use crate::object::NativeImpl;
use crate::runtime::Runtime;
use crate::value::{Gc, JsResult, Value};

/// `IsSanctionedSingleUnitIdentifier`.
pub const SANCTIONED_UNITS: &[&str] = &[
    "acre",
    "bit",
    "byte",
    "celsius",
    "centimeter",
    "day",
    "degree",
    "fahrenheit",
    "fluid-ounce",
    "foot",
    "gallon",
    "gigabit",
    "gigabyte",
    "gram",
    "hectare",
    "hour",
    "inch",
    "kilobit",
    "kilobyte",
    "kilogram",
    "kilometer",
    "liter",
    "megabit",
    "megabyte",
    "meter",
    "microsecond",
    "mile",
    "mile-scandinavian",
    "milliliter",
    "millimeter",
    "millisecond",
    "minute",
    "month",
    "nanosecond",
    "ounce",
    "percent",
    "petabyte",
    "pound",
    "second",
    "stone",
    "terabit",
    "terabyte",
    "week",
    "yard",
    "year",
];

const INCREMENTS: &[u32] = &[
    1, 2, 5, 10, 20, 25, 50, 100, 200, 250, 500, 1000, 2000, 2500, 5000,
];

/// How digits are rounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundingType {
    /// Significant digits.
    Significant,
    /// Fraction digits.
    Fraction,
    /// Whichever is more precise.
    MorePrecision,
    /// Whichever is less precise.
    LessPrecision,
}

/// The digit options (`SetNumberFormatDigitOptions`).
#[derive(Debug, Clone)]
pub struct DigitOptions {
    /// `minimumIntegerDigits`.
    pub min_int: u32,
    /// `minimumFractionDigits`, `maximumFractionDigits`.
    pub frac: Option<(u32, u32)>,
    /// `minimumSignificantDigits`, `maximumSignificantDigits`.
    pub sig: Option<(u32, u32)>,
    /// The rounding type.
    pub rounding_type: RoundingType,
    /// `roundingPriority` as resolved.
    pub priority: &'static str,
    /// `roundingIncrement`.
    pub increment: u32,
    /// `roundingMode`.
    pub mode: RoundingMode,
    /// `trailingZeroDisplay: "stripIfInteger"`.
    pub strip_if_integer: bool,
}

/// `SetNumberFormatDigitOptions`.
///
/// # Errors
///
/// * An option is out of range or inconsistent.
#[allow(clippy::similar_names)] // mnfd, mxfd, mnsd, mxsd: the spec's names.
#[allow(clippy::too_many_lines)] // The spec's steps in order.
pub(crate) fn digit_options(
    rt: &mut Runtime,
    options: Gc,
    mnfd_default: u32,
    mut mxfd_default: u32,
    compact: bool,
) -> JsResult<DigitOptions> {
    let min_int =
        super::number_option(rt, options, "minimumIntegerDigits", 1.0, 21.0)?.unwrap_or(1);
    let get = |rt: &mut Runtime, name: &str| {
        let k = rt.atoms.key_str(name);
        rt.get(options, k)
    };
    let mnfd = get(rt, "minimumFractionDigits")?;
    let mxfd = get(rt, "maximumFractionDigits")?;
    let mnsd = get(rt, "minimumSignificantDigits")?;
    let mxsd = get(rt, "maximumSignificantDigits")?;
    let increment =
        super::number_option(rt, options, "roundingIncrement", 1.0, 5000.0)?.unwrap_or(1);
    if !INCREMENTS.contains(&increment) {
        return rt.range_error("invalid roundingIncrement");
    }
    let mode = super::string_option(
        rt,
        options,
        "roundingMode",
        &[
            "ceil",
            "floor",
            "expand",
            "trunc",
            "halfCeil",
            "halfFloor",
            "halfExpand",
            "halfTrunc",
            "halfEven",
        ],
    )?
    .and_then(|s| RoundingMode::parse(&s))
    .unwrap_or(RoundingMode::HalfExpand);
    let priority = match super::string_option(
        rt,
        options,
        "roundingPriority",
        &["auto", "morePrecision", "lessPrecision"],
    )?
    .as_deref()
    {
        Some("morePrecision") => "morePrecision",
        Some("lessPrecision") => "lessPrecision",
        _ => "auto",
    };
    let strip = super::string_option(
        rt,
        options,
        "trailingZeroDisplay",
        &["auto", "stripIfInteger"],
    )?
    .as_deref()
        == Some("stripIfInteger");
    if increment != 1 {
        mxfd_default = mnfd_default;
    }
    let has_sd = !mnsd.is_undefined() || !mxsd.is_undefined();
    let has_fd = !mnfd.is_undefined() || !mxfd.is_undefined();
    let (mut need_sd, mut need_fd) = (true, true);
    if priority == "auto" {
        need_sd = has_sd;
        if need_sd || (!has_fd && compact) {
            need_fd = false;
        }
    }
    let mut sig = None;
    let mut frac = None;
    if need_sd {
        if has_sd {
            let min = super::default_number(rt, &mnsd, 1.0, 21.0, "minimumSignificantDigits")?
                .unwrap_or(1);
            let max =
                super::default_number(rt, &mxsd, f64::from(min), 21.0, "maximumSignificantDigits")?
                    .unwrap_or(21);
            sig = Some((min, max));
        } else {
            sig = Some((1, 21));
        }
    }
    if need_fd {
        if has_fd {
            let min = super::default_number(rt, &mnfd, 0.0, 100.0, "minimumFractionDigits")?;
            let max = super::default_number(rt, &mxfd, 0.0, 100.0, "maximumFractionDigits")?;
            let (min, max) = match (min, max) {
                (None, Some(max)) => (mnfd_default.min(max), max),
                (Some(min), None) => (min, mxfd_default.max(min)),
                (Some(min), Some(max)) => {
                    if min > max {
                        return rt.range_error(
                            "minimumFractionDigits is greater than maximumFractionDigits",
                        );
                    }
                    (min, max)
                }
                (None, None) => (mnfd_default, mxfd_default),
            };
            frac = Some((min, max));
        } else {
            frac = Some((mnfd_default, mxfd_default));
        }
    }
    let (rounding_type, priority) = if !need_sd && !need_fd {
        frac = Some((0, 0));
        sig = Some((1, 2));
        (RoundingType::MorePrecision, "morePrecision")
    } else if priority == "auto" {
        (
            if has_sd {
                RoundingType::Significant
            } else {
                RoundingType::Fraction
            },
            "auto",
        )
    } else if priority == "morePrecision" {
        (RoundingType::MorePrecision, priority)
    } else {
        (RoundingType::LessPrecision, priority)
    };
    if increment != 1 {
        if rounding_type != RoundingType::Fraction {
            return rt.type_error("roundingIncrement requires fraction digit rounding");
        }
        if frac.is_some_and(|(a, b)| a != b) {
            return rt.range_error(
                "roundingIncrement requires equal minimum and maximum fraction digits",
            );
        }
    }
    Ok(DigitOptions {
        min_int,
        frac,
        sig,
        rounding_type,
        priority,
        increment,
        mode,
        strip_if_integer: strip,
    })
}

/// A formatted magnitude: integer and fraction digit strings, and the rounded value.
#[derive(Debug, Clone)]
pub struct Digits {
    /// Integer digits (at least `minimumIntegerDigits`).
    pub int: String,
    /// Fraction digits.
    pub frac: String,
    /// The rounded magnitude.
    pub rounded: Rounded,
}

impl DigitOptions {
    /// `FormatNumericToString` of a magnitude.
    #[must_use]
    pub fn format(&self, x: &Num, negative: bool) -> Digits {
        let mode = if negative { flip(self.mode) } else { self.mode };
        let sig = |(min, max): (u32, u32)| {
            let r = to_precision(x, max, mode);
            let e = if r.is_zero() { 0 } else { r.magnitude() };
            let min_frac = u32::try_from((i64::from(min) - i64::from(e) - 1).max(0)).unwrap_or(0);
            let mag = e - i32::try_from(max).unwrap_or(21) + 1;
            (r, min_frac, mag)
        };
        let fix = |(min, max): (u32, u32)| {
            let r = to_fixed(x, max, self.increment, mode);
            (r, min, -i32::try_from(max).unwrap_or(100))
        };
        let (rounded, min_frac, _) = match self.rounding_type {
            RoundingType::Significant => sig(self.sig.unwrap_or((1, 21))),
            RoundingType::Fraction => fix(self.frac.unwrap_or((0, 3))),
            t => {
                let s = sig(self.sig.unwrap_or((1, 21)));
                let f = fix(self.frac.unwrap_or((0, 3)));
                let pick_s = if t == RoundingType::MorePrecision {
                    s.2 <= f.2
                } else {
                    s.2 > f.2
                };
                if pick_s { s } else { f }
            }
        };
        let (mut int, mut frac) = rounded.split(min_frac, None);
        if self.strip_if_integer && frac.bytes().all(|b| b == b'0') {
            frac.clear();
        }
        while int.len() < self.min_int as usize {
            int.insert(0, '0');
        }
        Digits { int, frac, rounded }
    }
}

/// The rounding mode for the magnitude of a negative number (directed modes mirror).
const fn flip(m: RoundingMode) -> RoundingMode {
    match m {
        RoundingMode::Ceil => RoundingMode::Floor,
        RoundingMode::Floor => RoundingMode::Ceil,
        RoundingMode::HalfCeil => RoundingMode::HalfFloor,
        RoundingMode::HalfFloor => RoundingMode::HalfCeil,
        other => other,
    }
}

/// `Intl.NumberFormat` internal slots.
#[derive(Debug, Clone)]
pub struct NumberFormat {
    pub(crate) locale: String,
    pub(crate) data_locale: String,
    pub(crate) numbering_system: String,
    pub(crate) style: &'static str,
    pub(crate) currency: Option<String>,
    pub(crate) currency_display: &'static str,
    pub(crate) currency_sign: &'static str,
    pub(crate) unit: Option<String>,
    pub(crate) unit_display: &'static str,
    pub(crate) digits: DigitOptions,
    pub(crate) notation: &'static str,
    pub(crate) compact_display: &'static str,
    /// `"always"`, `"auto"`, `"min2"` or `""` (false).
    pub(crate) use_grouping: &'static str,
    pub(crate) sign_display: &'static str,
}

fn intern(s: &str, values: &[&'static str], default: &'static str) -> &'static str {
    values.iter().copied().find(|v| *v == s).unwrap_or(default)
}

/// `IsWellFormedCurrencyCode`.
fn well_formed_currency(s: &str) -> bool {
    s.len() == 3 && s.bytes().all(|b| b.is_ascii_alphabetic())
}

/// `IsWellFormedUnitIdentifier`.
fn well_formed_unit(s: &str) -> bool {
    if SANCTIONED_UNITS.contains(&s) {
        return true;
    }
    s.split_once("-per-")
        .is_some_and(|(a, b)| SANCTIONED_UNITS.contains(&a) && SANCTIONED_UNITS.contains(&b))
}

/// `CurrencyDigits`.
fn currency_digits(code: &str) -> u32 {
    data::supplemental::CURRENCY_DIGITS
        .binary_search_by(|(k, _)| (*k).cmp(code))
        .ok()
        .and_then(|i| data::supplemental::CURRENCY_DIGITS[i].1.parse().ok())
        .unwrap_or(2)
}

/// Whether `nu` is a supported numbering system.
pub(crate) fn supported_nu(_: &str, nu: &str) -> bool {
    super::numbering_digits(nu).is_some()
}

impl NumberFormat {
    /// `InitializeNumberFormat`.
    ///
    /// # Errors
    ///
    /// * Invalid locales or options.
    pub(crate) fn new(rt: &mut Runtime, locales: &Value, options: &Value) -> JsResult<Self> {
        let requested = super::canonicalize_locale_list(rt, locales)?;
        let options = coerce_options(rt, options)?;
        Self::with_options(rt, &requested, options, None)
    }

    #[allow(clippy::similar_names)] // mnfd / mxfd: the spec's names.
    #[allow(clippy::too_many_lines)] // The spec's steps in order.
    pub(crate) fn with_options(
        rt: &mut Runtime,
        requested: &[String],
        options: Gc,
        defaults: Option<(&'static str, &'static str)>,
    ) -> JsResult<Self> {
        super::locale_matcher(rt, options)?;
        let nu = super::extension_value_option(rt, options, "numberingSystem")?;
        let r = super::resolve_locale(
            requested,
            &[KeySpec {
                key: "nu",
                supported: &supported_nu,
                default: "latn".into(),
                option: nu,
            }],
        );
        let style = super::string_option(
            rt,
            options,
            "style",
            &["decimal", "percent", "currency", "unit"],
        )?;
        let style = intern(
            style.as_deref().unwrap_or("decimal"),
            &["decimal", "percent", "currency", "unit"],
            "decimal",
        );
        let currency = super::string_option(rt, options, "currency", &[])?;
        match &currency {
            None if style == "currency" => {
                return rt.type_error("currency is required with currency style");
            }
            Some(c) if !well_formed_currency(c) => {
                return rt.range_error(&format!("invalid currency code: {c}"));
            }
            _ => {}
        }
        let currency_display = super::string_option(
            rt,
            options,
            "currencyDisplay",
            &["code", "symbol", "narrowSymbol", "name"],
        )?;
        let currency_sign =
            super::string_option(rt, options, "currencySign", &["standard", "accounting"])?;
        let unit = super::string_option(rt, options, "unit", &[])?;
        match &unit {
            None if style == "unit" => return rt.type_error("unit is required with unit style"),
            Some(u) if !well_formed_unit(u) => {
                return rt.range_error(&format!("invalid unit: {u}"));
            }
            _ => {}
        }
        let unit_display =
            super::string_option(rt, options, "unitDisplay", &["short", "narrow", "long"])?;
        let notation = super::string_option(
            rt,
            options,
            "notation",
            &["standard", "scientific", "engineering", "compact"],
        )?;
        let notation = intern(
            notation.as_deref().unwrap_or("standard"),
            &["standard", "scientific", "engineering", "compact"],
            "standard",
        );
        let (mnfd, mxfd) = match (style, &currency) {
            ("currency", Some(c)) if notation == "standard" => {
                let d = currency_digits(&c.to_ascii_uppercase());
                (d, d)
            }
            ("percent", _) => (0, 0),
            _ => defaults.map_or((0, 3), |_| (0, 3)),
        };
        let digits = digit_options(rt, options, mnfd, mxfd, notation == "compact")?;
        let compact_display =
            super::string_option(rt, options, "compactDisplay", &["short", "long"])?;
        let use_grouping = grouping_option(
            rt,
            options,
            if notation == "compact" {
                "min2"
            } else {
                "auto"
            },
        )?;
        let sign_display = super::string_option(
            rt,
            options,
            "signDisplay",
            &["auto", "never", "always", "exceptZero", "negative"],
        )?;
        Ok(Self {
            locale: r.locale.clone(),
            data_locale: r.data_locale.clone(),
            numbering_system: r.key("nu").unwrap_or("latn").to_string(),
            style,
            currency: if style == "currency" {
                currency.map(|c| c.to_ascii_uppercase())
            } else {
                None
            },
            currency_display: intern(
                currency_display.as_deref().unwrap_or("symbol"),
                &["code", "symbol", "narrowSymbol", "name"],
                "symbol",
            ),
            currency_sign: intern(
                currency_sign.as_deref().unwrap_or("standard"),
                &["standard", "accounting"],
                "standard",
            ),
            unit: if style == "unit" { unit } else { None },
            unit_display: intern(
                unit_display.as_deref().unwrap_or("short"),
                &["short", "narrow", "long"],
                "short",
            ),
            digits,
            notation,
            compact_display: intern(
                compact_display.as_deref().unwrap_or("short"),
                &["short", "long"],
                "short",
            ),
            use_grouping,
            sign_display: intern(
                sign_display.as_deref().unwrap_or("auto"),
                &["auto", "never", "always", "exceptZero", "negative"],
                "auto",
            ),
        })
    }

    fn data(&self) -> &'static data::LocaleData {
        super::locale_data(&self.data_locale)
    }

    /// A decimal format with these digit options and notation (for plural rules).
    pub(crate) fn for_plural(
        data_locale: &str,
        digits: &DigitOptions,
        notation: &'static str,
        compact_display: &'static str,
    ) -> Self {
        Self {
            locale: data_locale.to_string(),
            data_locale: data_locale.to_string(),
            numbering_system: "latn".into(),
            style: "decimal",
            currency: None,
            currency_display: "symbol",
            currency_sign: "standard",
            unit: None,
            unit_display: "short",
            digits: digits.clone(),
            notation,
            compact_display,
            use_grouping: "",
            sign_display: "auto",
        }
    }

    /// The exponent and digits of a magnitude in this notation.
    pub(crate) fn exponent_digits(&self, x: &Num) -> (i32, Digits) {
        self.digits_of(x, false)
    }

    /// The exponent for a magnitude (`ComputeExponentForMagnitude`).
    fn exponent_for(&self, magnitude: i32) -> i32 {
        match self.notation {
            "scientific" => magnitude,
            "engineering" => magnitude.div_euclid(3) * 3,
            "compact" => {
                let patterns = self.compact_patterns();
                if magnitude < 3 {
                    return 0;
                }
                let max = patterns.iter().map(|p| i32::from(p.0)).max().unwrap_or(0);
                let m = magnitude.min(max);
                patterns
                    .iter()
                    .find(|p| i32::from(p.0) == m)
                    .map_or(0, |p| {
                        m - (i32::try_from(p.2.matches('0').count()).unwrap_or(1) - 1)
                    })
            }
            _ => 0,
        }
    }

    fn compact_patterns(&self) -> &'static [(u8, &'static str, &'static str)] {
        let n = &self.data().numbers;
        if self.compact_display == "long" && self.style != "currency" {
            n.compact_long
        } else {
            n.compact_short
        }
    }

    /// `ComputeExponent` and the formatted digits of `x / 10^exponent`.
    fn digits_of(&self, x: &Num, negative: bool) -> (i32, Digits) {
        if x.is_zero() || self.notation == "standard" {
            return (0, self.digits.format(x, negative));
        }
        let magnitude = x.magnitude();
        let mut exponent = self.exponent_for(magnitude);
        let mut d = self.digits.format(&x.scale(-exponent), negative);
        if !d.rounded.is_zero() && d.rounded.magnitude() != magnitude - exponent {
            exponent = self.exponent_for(magnitude + 1);
            d = self.digits.format(&x.scale(-exponent), negative);
        }
        (exponent, d)
    }

    /// The plural category of a formatted value (for compact, units, currency names).
    fn plural_of(&self, d: &Digits) -> &'static str {
        super::plural::category(self.data().cardinal, &d.int, &d.frac)
    }

    /// `PartitionNumberPattern`: (type, value) parts.
    #[must_use]
    #[allow(clippy::too_many_lines)] // The spec's steps in order.
    pub fn partition(&self, x: &Num) -> Vec<(String, String)> {
        let data = self.data();
        let sym = &data.numbers;
        let negative = x.is_negative();
        let mut parts: Vec<(String, String)> = Vec::new();
        let (body, zero, plural, compact_affix): (
            Vec<(String, String)>,
            bool,
            &'static str,
            Option<&str>,
        ) = match x {
            // NaN shows no sign with `exceptZero`, as zero does.
            Num::NaN => (vec![("nan".into(), sym.nan.into())], true, "other", None),
            Num::Inf(_) => (
                vec![("infinity".into(), sym.infinity.into())],
                false,
                "other",
                None,
            ),
            Num::Finite { .. } => {
                let mag = if self.style == "percent" {
                    x.scale(2)
                } else {
                    x.clone()
                };
                let mag = if negative { mag.negate() } else { mag };
                let (exponent, d) = self.digits_of(&mag, negative);
                let zero = d.rounded.is_zero();
                let plural = self.plural_of(&d);
                let mut body = self.number_parts(&d);
                let mut affix = None;
                match self.notation {
                    "scientific" | "engineering" => {
                        body.push(("exponentSeparator".into(), sym.exponential.into()));
                        if exponent < 0 {
                            body.push(("exponentMinusSign".into(), sym.minus.into()));
                        }
                        body.push((
                            "exponentInteger".into(),
                            self.transliterate(&exponent.unsigned_abs().to_string()),
                        ));
                    }
                    "compact" if exponent != 0 => {
                        let power = u8::try_from(x.magnitude().clamp(0, 255)).unwrap_or(0);
                        let max = self
                            .compact_patterns()
                            .iter()
                            .map(|p| p.0)
                            .max()
                            .unwrap_or(0);
                        let power = if d.rounded.magnitude() + exponent > i32::from(power) {
                            power.saturating_add(1)
                        } else {
                            power
                        }
                        .min(max);
                        affix = self
                            .compact_patterns()
                            .iter()
                            .find(|p| p.0 == power && p.1 == plural)
                            .or_else(|| {
                                self.compact_patterns()
                                    .iter()
                                    .find(|p| p.0 == power && p.1 == "other")
                            })
                            .map(|p| p.2);
                    }
                    _ => {}
                }
                (body, zero, plural, affix)
            }
        };
        // Sign.
        let sign = match self.sign_display {
            "never" => None,
            "always" => Some(negative),
            "exceptZero" => (!zero).then_some(negative),
            "negative" => (negative && !zero).then_some(true),
            _ => negative.then_some(true),
        };
        let accounting =
            self.style == "currency" && self.currency_sign == "accounting" && sign == Some(true);
        // The number with its compact affix.
        let mut number = body;
        if let Some(pat) = compact_affix {
            let (pre, post) = split_zeros(pat);
            let mut v = Vec::new();
            push_affix(&mut v, pre, "compact");
            v.append(&mut number);
            push_affix(&mut v, post, "compact");
            number = v;
        }
        match self.style {
            "currency" => self.currency_parts(&mut parts, number, sign, accounting, plural),
            "unit" => {
                if let Some(s) = sign {
                    parts.push(sign_part(sym, s));
                }
                self.unit_parts(&mut parts, number, plural);
            }
            "percent" => {
                let (pre, post) = pattern_affixes(sym.percent_pattern);
                if let Some(s) = sign {
                    parts.push(sign_part(sym, s));
                }
                self.literal_affix(&mut parts, &pre, None);
                parts.extend(number);
                self.literal_affix(&mut parts, &post, None);
            }
            _ => {
                if let Some(s) = sign {
                    parts.push(sign_part(sym, s));
                }
                parts.extend(number);
            }
        }
        // Adjacent literal or unit text is one part.
        let mut merged: Vec<(String, String)> = Vec::with_capacity(parts.len());
        for (t, v) in parts {
            if let Some(last) = merged.last_mut()
                && last.0 == t
                && (t == "literal" || t == "unit")
            {
                last.1.push_str(&v);
                continue;
            }
            merged.push((t, v));
        }
        merged
    }

    fn literal_affix(
        &self,
        parts: &mut Vec<(String, String)>,
        affix: &str,
        currency: Option<&str>,
    ) {
        let mut lit = String::new();
        for c in affix.chars() {
            let special = match c {
                '%' => Some(("percentSign", self.data().numbers.percent.to_string())),
                '¤' => currency.map(|s| ("currency", s.to_string())),
                _ => None,
            };
            if let Some((t, v)) = special {
                if !lit.is_empty() {
                    parts.push(("literal".into(), std::mem::take(&mut lit)));
                }
                parts.push((t.into(), v));
            } else {
                lit.push(c);
            }
        }
        if !lit.is_empty() {
            parts.push(("literal".into(), lit));
        }
    }

    fn currency_parts(
        &self,
        parts: &mut Vec<(String, String)>,
        number: Vec<(String, String)>,
        sign: Option<bool>,
        accounting: bool,
        plural: &'static str,
    ) {
        let data = self.data();
        let code = self.currency.clone().unwrap_or_default();
        let cur = data.currencies.iter().find(|c| c.code == code);
        if self.currency_display == "name" {
            if let Some(s) = sign {
                parts.push(sign_part(&data.numbers, s));
            }
            let name = cur
                .and_then(|c| {
                    c.plural
                        .iter()
                        .find(|p| p.0 == plural)
                        .or_else(|| c.plural.iter().find(|p| p.0 == "other"))
                })
                .map_or(code.as_str(), |p| p.1);
            let pat = data
                .numbers
                .currency_unit
                .iter()
                .find(|p| p.0 == plural)
                .or_else(|| data.numbers.currency_unit.iter().find(|p| p.0 == "other"))
                .map_or("{0} {1}", |p| p.1);
            fill_pattern(
                parts,
                pat,
                number,
                |v| vec![("currency".into(), v.to_string())],
                name,
            );
            return;
        }
        let symbol = match (self.currency_display, cur) {
            ("code", _) | (_, None) => code.clone(),
            ("narrowSymbol", Some(c)) => c.narrow.to_string(),
            (_, Some(c)) => c.symbol.to_string(),
        };
        let alpha_end = symbol.chars().last().is_some_and(char::is_alphabetic);
        let alpha_start = symbol.chars().next().is_some_and(char::is_alphabetic);
        let n = &data.numbers;
        // An accounting pattern without a negative subpattern shows a minus sign.
        let accounting = accounting && n.accounting_pattern.contains(';');
        // The letter variant applies when a letter of the symbol touches the number.
        let (std_pre, _) = pattern_affixes(n.currency_pattern);
        let before = std_pre.contains('¤');
        let touching = if before { alpha_end } else { alpha_start };
        let pattern = match (accounting, touching) {
            (true, false) => n.accounting_pattern,
            (true, true) => n.accounting_alpha_pattern,
            (false, false) => n.currency_pattern,
            (false, true) => n.currency_alpha_pattern,
        };
        let sub = if accounting {
            pattern.split(';').nth(1).unwrap_or(pattern)
        } else {
            pattern.split(';').next().unwrap_or(pattern)
        };
        let (pre, post) = pattern_affixes(sub);
        if let Some(s) = sign
            && !accounting
        {
            parts.push(sign_part(n, s));
        }
        self.literal_affix(parts, &pre, Some(&symbol));
        parts.extend(number);
        self.literal_affix(parts, &post, Some(&symbol));
    }

    fn unit_parts(
        &self,
        parts: &mut Vec<(String, String)>,
        number: Vec<(String, String)>,
        plural: &'static str,
    ) {
        let data = self.data();
        let unit = self.unit.clone().unwrap_or_default();
        let width = match self.unit_display {
            "long" => 0,
            "narrow" => 2,
            _ => 1,
        };
        let pick = |u: &str| -> Option<&'static data::UnitWidth> {
            data.units
                .iter()
                .find(|x| x.id == u)
                .map(|x| &x.widths[width])
        };
        let pattern_of = |w: &'static data::UnitWidth| -> &'static str {
            w.patterns
                .iter()
                .find(|p| p.0 == plural)
                .or_else(|| w.patterns.iter().find(|p| p.0 == "other"))
                .map_or("{0}", |p| p.1)
        };
        if let Some((a, b)) = unit.split_once("-per-") {
            let (Some(wa), Some(wb)) = (pick(a), pick(b)) else {
                parts.extend(number);
                return;
            };
            // One pattern for the whole compound unit, so its text is one unit part.
            let inner = pattern_of(wa);
            let full = if wb.per.is_empty() {
                let denom = pattern_of(wb).replace("{0}", "").trim().to_string();
                data.per_pattern[width]
                    .replace("{1}", &denom)
                    .replace("{0}", inner)
            } else {
                // `{0}/h` around the numerator's own pattern.
                wb.per.replace("{0}", inner)
            };
            fill_unit(parts, &full, number);
            return;
        }
        match pick(&unit) {
            Some(w) => fill_unit(parts, pattern_of(w), number),
            None => parts.extend(number),
        }
    }

    /// Integer (grouped), decimal and fraction parts of formatted digits.
    fn number_parts(&self, d: &Digits) -> Vec<(String, String)> {
        let sym = &self.data().numbers;
        let (primary, secondary) = grouping_sizes(sym.decimal_pattern);
        let min_group = match self.use_grouping {
            "" => usize::MAX,
            "always" => 1,
            "min2" => 2,
            _ => usize::from(sym.min_grouping.max(1)),
        };
        let mut parts = Vec::new();
        let int = &d.int;
        let grouped =
            int.len() >= primary.saturating_add(min_group) && !self.use_grouping.is_empty();
        if grouped {
            let mut groups: Vec<&str> = Vec::new();
            let mut end = int.len();
            groups.push(&int[end - primary..end]);
            end -= primary;
            while end > 0 {
                let size = secondary.min(end);
                groups.push(&int[end - size..end]);
                end -= size;
            }
            groups.reverse();
            for (i, g) in groups.iter().enumerate() {
                if i > 0 {
                    parts.push(("group".into(), sym.group.to_string()));
                }
                parts.push(("integer".into(), self.transliterate(g)));
            }
        } else {
            parts.push(("integer".into(), self.transliterate(int)));
        }
        if !d.frac.is_empty() {
            parts.push(("decimal".into(), sym.decimal.to_string()));
            parts.push(("fraction".into(), self.transliterate(&d.frac)));
        }
        parts
    }

    fn transliterate(&self, digits: &str) -> String {
        if self.numbering_system == "latn" {
            return digits.to_string();
        }
        let Some(map) = super::numbering_digits(&self.numbering_system) else {
            return digits.to_string();
        };
        let table: Vec<char> = map.chars().collect();
        digits
            .chars()
            .map(|c| {
                c.to_digit(10)
                    .and_then(|d| table.get(d as usize).copied())
                    .unwrap_or(c)
            })
            .collect()
    }

    /// `FormatNumeric`.
    #[must_use]
    pub fn format(&self, x: &Num) -> String {
        self.partition(x).into_iter().map(|(_, v)| v).collect()
    }

    /// `PartitionNumberRangePattern` (shared parts collapse to an approximately sign).
    #[must_use]
    pub fn partition_range(&self, x: &Num, y: &Num) -> Vec<(String, String, &'static str)> {
        let a = self.partition(x);
        let b = self.partition(y);
        if a == b {
            let sym = &self.data().numbers;
            let mut out: Vec<(String, String, &'static str)> = Vec::new();
            let mut inserted = false;
            for (t, v) in a {
                if !inserted && t != "minusSign" && t != "plusSign" {
                    out.push((
                        "approximatelySign".into(),
                        sym.approximately.into(),
                        "shared",
                    ));
                    inserted = true;
                }
                out.push((t, v, "shared"));
            }
            return out;
        }
        // A shared prefix with a sign collapses onto the start (`+$2.90–3.10`).
        let prefix = |p: &[(String, String)]| -> Vec<(String, String)> {
            p.iter()
                .take_while(|(t, _)| t != "integer")
                .cloned()
                .collect()
        };
        let (pa, pb) = (prefix(&a), prefix(&b));
        if pa == pb && pa.iter().any(|(t, _)| t == "plusSign" || t == "minusSign") {
            let mut out: Vec<(String, String, &'static str)> = pa
                .iter()
                .map(|(t, v)| (t.clone(), v.clone(), "shared"))
                .collect();
            out.extend(
                a.into_iter()
                    .skip(pa.len())
                    .map(|(t, v)| (t, v, "startRange")),
            );
            out.push(("literal".into(), "–".into(), "shared"));
            out.extend(
                b.into_iter()
                    .skip(pb.len())
                    .map(|(t, v)| (t, v, "endRange")),
            );
            return out;
        }
        // Bare numbers join with an en dash; numbers with affixes with a spaced one.
        let affixed = a.iter().chain(&b).any(|(t, _)| {
            !matches!(
                t.as_str(),
                "integer" | "group" | "decimal" | "fraction" | "minusSign" | "plusSign"
            )
        });
        let mut out: Vec<(String, String, &'static str)> =
            a.into_iter().map(|(t, v)| (t, v, "startRange")).collect();
        out.push((
            "literal".into(),
            if affixed { " – " } else { "–" }.into(),
            "shared",
        ));
        out.extend(b.into_iter().map(|(t, v)| (t, v, "endRange")));
        out
    }
}

fn sign_part(sym: &data::NumberData, negative: bool) -> (String, String) {
    if negative {
        ("minusSign".into(), sym.minus.into())
    } else {
        ("plusSign".into(), sym.plus.into())
    }
}

/// The (prefix, suffix) text of a number pattern (`¤#,##0.00` gives `¤` and nothing).
fn pattern_affixes(p: &str) -> (String, String) {
    let p = p.split(';').next().unwrap_or(p);
    let is_num = |c: char| matches!(c, '#' | '0' | ',' | '.' | '@');
    let start = p.find(is_num).unwrap_or(p.len());
    let end = p.rfind(is_num).map_or(start, |i| i + 1);
    (p[..start].replace('\'', ""), p[end..].replace('\'', ""))
}

/// Primary and secondary grouping sizes of a decimal pattern.
fn grouping_sizes(p: &str) -> (usize, usize) {
    let int = p.split('.').next().unwrap_or(p);
    let groups: Vec<&str> = int.split(',').collect();
    match groups.len() {
        0 | 1 => (usize::MAX / 4, usize::MAX / 4),
        2 => {
            let g = groups[1].len();
            (g, g)
        }
        n => (groups[n - 1].len(), groups[n - 2].len()),
    }
}

/// Splits a compact pattern around its zeros (`0K` gives nothing and `K`).
fn split_zeros(p: &str) -> (&str, &str) {
    let start = p.find('0').unwrap_or(p.len());
    let end = p.rfind('0').map_or(start, |i| i + 1);
    (&p[..start], &p[end..])
}

fn push_affix(parts: &mut Vec<(String, String)>, text: &str, kind: &str) {
    let text = text.replace('\'', "");
    let trimmed = text.trim();
    if trimmed.is_empty() {
        if !text.is_empty() {
            parts.push(("literal".into(), text));
        }
        return;
    }
    let lead = &text[..text.find(trimmed).unwrap_or(0)];
    let trail = &text[text.find(trimmed).unwrap_or(0) + trimmed.len()..];
    if !lead.is_empty() {
        parts.push(("literal".into(), lead.into()));
    }
    parts.push((kind.into(), trimmed.into()));
    if !trail.is_empty() {
        parts.push(("literal".into(), trail.into()));
    }
}

fn push_unit_text(parts: &mut Vec<(String, String)>, text: &str) {
    if !text.is_empty() {
        push_affix(parts, text, "unit");
    }
}

fn fill_unit(parts: &mut Vec<(String, String)>, pattern: &str, number: Vec<(String, String)>) {
    let (pre, post) = pattern.split_once("{0}").unwrap_or((pattern, ""));
    push_unit_text(parts, pre);
    parts.extend(number);
    push_unit_text(parts, post);
}

/// Fills `{0}` (the number) and `{1}` in a pattern.
fn fill_pattern(
    parts: &mut Vec<(String, String)>,
    pattern: &str,
    number: Vec<(String, String)>,
    one: impl Fn(&str) -> Vec<(String, String)>,
    value: &str,
) {
    let mut number = Some(number);
    let mut rest = pattern;
    while let Some(i) = rest.find('{') {
        if i > 0 {
            parts.push(("literal".into(), rest[..i].to_string()));
        }
        let tail = &rest[i..];
        if tail.starts_with("{0}") {
            parts.extend(number.take().unwrap_or_default());
        } else if tail.starts_with("{1}") {
            parts.extend(one(value));
        }
        rest = &tail[3.min(tail.len())..];
    }
    if !rest.is_empty() {
        parts.push(("literal".into(), rest.to_string()));
    }
}

/// `GetBooleanOrStringNumberFormatOption` for `useGrouping`.
fn grouping_option(rt: &mut Runtime, options: Gc, default: &'static str) -> JsResult<&'static str> {
    let k = rt.atoms.key_str("useGrouping");
    let v = rt.get(options, k)?;
    if v.is_undefined() {
        return Ok(default);
    }
    if matches!(v, Value::Bool(true)) {
        return Ok("always");
    }
    if !v.truthy(&rt.heap) {
        return Ok("");
    }
    let s = rt.to_string(&v)?.to_rust_string(&rt.heap);
    Ok(match s.as_str() {
        "true" | "false" => default,
        "min2" => "min2",
        "auto" => "auto",
        "always" => "always",
        _ => return rt.range_error(&format!("invalid useGrouping: {s}")),
    })
}

/// `(Number.MAX_VALUE + 2^1024) / 2`: the smallest magnitude that rounds to infinity.
const DOUBLE_OVERFLOW: &str = "179769313486231580793728971405303415079934132710037826936173778980444968292764750946649017977587207096330286416692887910946555547851940402630657488671505820681908902000708383676273854845817711531764475730270069855571366959622842914819860834936475292719074168444365510704342711559699508093042880177904174497792";

/// `ToIntlMathematicalValue`.
///
/// # Errors
///
/// * The conversion throws.
pub(crate) fn to_intl_value(rt: &mut Runtime, v: &Value) -> JsResult<Num> {
    let p = rt.to_primitive(v, Some("number"))?;
    match &p {
        Value::BigInt(b) => Ok(Num::from_bigint(b.get(&rt.heap))),
        Value::String(s) => {
            let text = s.to_rust_string(&rt.heap);
            let n = Num::parse(&text).unwrap_or(Num::NaN);
            // Values that would round to ±Infinity as doubles are infinite (halfway between
            // Number.MAX_VALUE and 2^1024 and beyond).
            if matches!(n, Num::Finite { .. }) {
                let bound = Num::parse(DOUBLE_OVERFLOW).unwrap_or(Num::NaN);
                let cmp = if n.is_negative() {
                    n.negate().compare(&bound)
                } else {
                    n.compare(&bound)
                };
                if cmp.is_some_and(|o| o != std::cmp::Ordering::Less) {
                    return Ok(Num::Inf(n.is_negative()));
                }
            }
            Ok(n)
        }
        Value::Symbol(_) => {
            rt.to_number(&p)?;
            Ok(Num::NaN)
        }
        _ => Ok(Num::from_f64(rt.to_number(&p)?)),
    }
}

// ----- the JavaScript object -----

pub(super) fn install(rt: &mut Runtime, intl: Gc) {
    let (_, proto) = super::make_service(rt, intl, "NumberFormat", 0, ctor);
    rt.intrinsics.intl_number_format_prototype = proto;
    let k = rt.atoms.key_str("format");
    crate::builtins::getter(rt, proto, k, "format", format_getter);
    rt.define_method(proto, "formatToParts", 1, format_to_parts);
    rt.define_method(proto, "formatRange", 2, format_range);
    rt.define_method(proto, "formatRangeToParts", 2, format_range_to_parts);
    rt.define_method(proto, "resolvedOptions", 0, resolved_options);
}

fn ctor(rt: &mut Runtime, this: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    let called = nt.is_none();
    let nf = NumberFormat::new(rt, &arg(args, 0), &arg(args, 1))?;
    let p = rt.intrinsics.intl_number_format_prototype;
    let nt = nt
        .cloned()
        .or_else(|| rt.current_callee().map(Value::Object));
    let g = super::new_service(rt, nt.as_ref(), p, IntlKind::NumberFormat(Box::new(nf)))?;
    if called {
        return super::chain_legacy(rt, this, p, g);
    }
    Ok(Value::Object(g))
}

fn this_nf(rt: &mut Runtime, this: &Value, what: &str) -> JsResult<(Gc, NumberFormat)> {
    let p = rt.intrinsics.intl_number_format_prototype;
    let this = super::unwrap_legacy(rt, this, p)?;
    super::this_slots(rt, &this, what, |k| match k {
        IntlKind::NumberFormat(n) => Some(*n),
        _ => None,
    })
}

fn format_getter(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (g, _) = this_nf(rt, this, "get Intl.NumberFormat.prototype.format")?;
    Ok(super::bound_function(rt, g, |rt| {
        Value::Object(rt.native_fn_with(
            "",
            1,
            NativeImpl::Builtin(bound_format),
            false,
            vec![Value::Object(g)],
        ))
    }))
}

fn bound_format(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let target = crate::runtime::native_data(rt, 0);
    let (_, nf) = this_nf(rt, &target, "format")?;
    let x = to_intl_value(rt, &arg(args, 0))?;
    Ok(sv(rt, &nf.format(&x)))
}

fn format_to_parts(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (_, nf) = this_nf(rt, this, "Intl.NumberFormat.prototype.formatToParts")?;
    let x = to_intl_value(rt, &arg(args, 0))?;
    let parts = nf.partition(&x);
    super::parts_array(rt, &parts, None)
}

fn range_args(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    what: &str,
) -> JsResult<(NumberFormat, Num, Num)> {
    let (_, nf) = this_nf(rt, this, what)?;
    let (a, b) = (arg(args, 0), arg(args, 1));
    if a.is_undefined() || b.is_undefined() {
        return rt.type_error("start and end are required");
    }
    let x = to_intl_value(rt, &a)?;
    let y = to_intl_value(rt, &b)?;
    if matches!(x, Num::NaN) || matches!(y, Num::NaN) {
        return rt.range_error("invalid range: NaN");
    }
    Ok((nf, x, y))
}

fn format_range(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (nf, x, y) = range_args(rt, this, args, "Intl.NumberFormat.prototype.formatRange")?;
    let s: String = nf
        .partition_range(&x, &y)
        .into_iter()
        .map(|p| p.1)
        .collect();
    Ok(sv(rt, &s))
}

fn format_range_to_parts(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (nf, x, y) = range_args(
        rt,
        this,
        args,
        "Intl.NumberFormat.prototype.formatRangeToParts",
    )?;
    let parts = nf.partition_range(&x, &y);
    let tv: Vec<(String, String)> = parts.iter().map(|p| (p.0.clone(), p.1.clone())).collect();
    let src: Vec<Option<String>> = parts.iter().map(|p| Some(p.2.to_string())).collect();
    super::parts_array(rt, &tv, Some(("source", &src)))
}

/// The digit fields of `resolvedOptions`, in spec order.
pub(crate) fn digit_fields(d: &DigitOptions) -> Vec<(&'static str, Value)> {
    let mut v = vec![("minimumIntegerDigits", Value::from(d.min_int))];
    if let Some((a, b)) = d.frac
        && d.rounding_type != RoundingType::Significant
    {
        v.push(("minimumFractionDigits", Value::from(a)));
        v.push(("maximumFractionDigits", Value::from(b)));
    }
    if let Some((a, b)) = d.sig
        && d.rounding_type != RoundingType::Fraction
    {
        v.push(("minimumSignificantDigits", Value::from(a)));
        v.push(("maximumSignificantDigits", Value::from(b)));
    }
    v
}

fn resolved_options(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (_, nf) = this_nf(rt, this, "Intl.NumberFormat.prototype.resolvedOptions")?;
    let mut f: Vec<(&str, Value)> = vec![
        ("locale", sv(rt, &nf.locale)),
        ("numberingSystem", sv(rt, &nf.numbering_system)),
        ("style", sv(rt, nf.style)),
    ];
    if let Some(c) = &nf.currency {
        f.push(("currency", sv(rt, c)));
        f.push(("currencyDisplay", sv(rt, nf.currency_display)));
        f.push(("currencySign", sv(rt, nf.currency_sign)));
    }
    if let Some(u) = &nf.unit {
        f.push(("unit", sv(rt, u)));
        f.push(("unitDisplay", sv(rt, nf.unit_display)));
    }
    f.extend(digit_fields(&nf.digits));
    f.push((
        "useGrouping",
        if nf.use_grouping.is_empty() {
            Value::Bool(false)
        } else {
            sv(rt, nf.use_grouping)
        },
    ));
    f.push(("notation", sv(rt, nf.notation)));
    if nf.notation == "compact" {
        f.push(("compactDisplay", sv(rt, nf.compact_display)));
    }
    f.push(("signDisplay", sv(rt, nf.sign_display)));
    f.push(("roundingIncrement", Value::from(nf.digits.increment)));
    f.push(("roundingMode", sv(rt, nf.digits.mode.name())));
    f.push(("roundingPriority", sv(rt, nf.digits.priority)));
    f.push((
        "trailingZeroDisplay",
        sv(
            rt,
            if nf.digits.strip_if_integer {
                "stripIfInteger"
            } else {
                "auto"
            },
        ),
    ));
    plain_object(rt, f)
}
