//! CLDR plural rules (the rule language of UTS #35 Part 3) and `Intl.PluralRules`.

use super::decimal::Num;
use super::number_format::{DigitOptions, digit_fields, digit_options, to_intl_value};
use super::{IntlKind, coerce_options, plain_object, sv};
use crate::builtins::arg;
use crate::runtime::Runtime;
use crate::value::{Gc, JsResult, Value};

/// Plural operands of a formatted number (`n i v w f t`, `c`/`e` always 0).
#[derive(Debug, Clone, Copy)]
struct Operands {
    /// Integer digits (saturating).
    i: u128,
    /// Whether there is a non-zero fraction.
    has_fraction: bool,
    v: u128,
    w: u128,
    f: u128,
    t: u128,
    /// The compact or scientific exponent (`c` / `e`).
    e: u128,
}

fn operands(int: &str, frac: &str, e: u32) -> Operands {
    let parse = |s: &str| -> u128 {
        s.bytes().fold(0u128, |a, b| {
            a.saturating_mul(10).saturating_add(u128::from(b - b'0'))
        })
    };
    let trimmed = frac.trim_end_matches('0');
    Operands {
        i: parse(int),
        has_fraction: !trimmed.is_empty(),
        v: frac.len() as u128,
        w: trimmed.len() as u128,
        f: parse(frac),
        t: parse(trimmed),
        e: u128::from(e),
    }
}

/// Evaluates one relation `expr op range_list`.
fn relation(rel: &str, o: Operands) -> bool {
    let (lhs, neg, rhs) = if let Some((a, b)) = rel.split_once("!=") {
        (a.trim(), true, b.trim())
    } else if let Some((a, b)) = rel.split_once('=') {
        (a.trim(), false, b.trim())
    } else {
        return false;
    };
    let (operand, modulo) = match lhs.split_once('%') {
        Some((a, m)) => (a.trim(), m.trim().parse::<u128>().ok()),
        None => (lhs, None),
    };
    // `n` is only an integer when it has no fraction.
    let (value, integral) = match operand {
        "n" => (o.i, !o.has_fraction),
        "i" => (o.i, true),
        "v" => (o.v, true),
        "w" => (o.w, true),
        "f" => (o.f, true),
        "t" => (o.t, true),
        "c" | "e" => (o.e, true),
        _ => (0, true),
    };
    let value = modulo.map_or(value, |m| if m == 0 { value } else { value % m });
    let hit = integral
        && rhs.split(',').any(|r| {
            let r = r.trim();
            match r.split_once("..") {
                Some((a, b)) => {
                    let (a, b) = (
                        a.parse::<u128>().unwrap_or(1),
                        b.parse::<u128>().unwrap_or(0),
                    );
                    (a..=b).contains(&value)
                }
                None => r.parse::<u128>().is_ok_and(|x| x == value),
            }
        });
    hit != neg
}

fn condition(rule: &str, o: Operands) -> bool {
    rule.split(" or ")
        .any(|and| and.split(" and ").all(|r| relation(r, o)))
}

/// The plural category of a formatted number (integer and fraction digit strings).
#[must_use]
pub fn category(rules: super::data::Plural, int: &str, frac: &str) -> &'static str {
    category_with_exponent(rules, int, frac, 0)
}

/// The plural category of a formatted number with a compact or scientific exponent.
#[must_use]
pub fn category_with_exponent(
    rules: super::data::Plural,
    int: &str,
    frac: &str,
    e: u32,
) -> &'static str {
    let o = operands(int, frac, e);
    for (cat, rule) in rules.iter() {
        if cat == "other" || condition(rule, o) {
            return cat;
        }
    }
    "other"
}

/// `Intl.PluralRules` internal slots.
#[derive(Debug, Clone)]
pub struct PluralRules {
    locale: String,
    data_locale: String,
    ordinal: bool,
    digits: DigitOptions,
    notation: &'static str,
    compact_display: &'static str,
}

impl PluralRules {
    fn rules(&self) -> super::data::Plural {
        let d = super::locale_data(&self.data_locale);
        if self.ordinal { d.ordinal } else { d.cardinal }
    }

    /// `ResolvePlural`.
    #[must_use]
    pub fn select(&self, x: &Num) -> &'static str {
        if !matches!(x, Num::Finite { .. }) {
            return "other";
        }
        let mag = if x.is_negative() {
            x.negate()
        } else {
            x.clone()
        };
        if self.notation != "standard" {
            let nf = super::number_format::NumberFormat::for_plural(
                &self.data_locale,
                &self.digits,
                self.notation,
                self.compact_display,
            );
            let (e, d) = nf.exponent_digits(&mag);
            // The operands are of the whole number (1.2M is i = 1200000), with c = e = 6.
            let shift = usize::try_from(e.max(0)).unwrap_or(0);
            let mut digits = format!("{}{}", d.int, d.frac);
            let point = d.int.len() + shift;
            while digits.len() < point {
                digits.push('0');
            }
            let (int, frac) = digits.split_at(point);
            return category_with_exponent(
                self.rules(),
                int.trim_start_matches('0').max("0"),
                frac,
                e.unsigned_abs(),
            );
        }
        let d = self.digits.format(&mag, false);
        category(self.rules(), &d.int, &d.frac)
    }
}

pub(super) fn install(rt: &mut Runtime, intl: Gc) {
    let (_, proto) = super::make_service(rt, intl, "PluralRules", 0, ctor);
    rt.intrinsics.intl_plural_rules_prototype = proto;
    rt.define_method(proto, "select", 1, select);
    rt.define_method(proto, "selectRange", 2, select_range);
    rt.define_method(proto, "resolvedOptions", 0, resolved_options);
}

fn ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    let Some(nt) = nt else {
        return rt.type_error("Constructor Intl.PluralRules requires 'new'");
    };
    let requested = super::canonicalize_locale_list(rt, &arg(args, 0))?;
    let options = coerce_options(rt, &arg(args, 1))?;
    super::locale_matcher(rt, options)?;
    let ty = super::string_option(rt, options, "type", &["cardinal", "ordinal"])?;
    let notation = super::string_option(
        rt,
        options,
        "notation",
        &["standard", "scientific", "engineering", "compact"],
    )?;
    let notation = match notation.as_deref() {
        Some("scientific") => "scientific",
        Some("engineering") => "engineering",
        Some("compact") => "compact",
        _ => "standard",
    };
    let compact_display = super::string_option(rt, options, "compactDisplay", &["short", "long"])?;
    let compact_display = if compact_display.as_deref() == Some("long") {
        "long"
    } else {
        "short"
    };
    let digits = digit_options(rt, options, 0, 3, notation == "compact")?;
    let r = super::resolve_locale(&requested, &[]);
    let pr = PluralRules {
        locale: r.locale,
        data_locale: r.data_locale,
        ordinal: ty.as_deref() == Some("ordinal"),
        digits,
        notation,
        compact_display,
    };
    let p = rt.intrinsics.intl_plural_rules_prototype;
    let g = super::new_service(rt, Some(nt), p, IntlKind::PluralRules(Box::new(pr)))?;
    Ok(Value::Object(g))
}

fn this_pr(rt: &mut Runtime, this: &Value, what: &str) -> JsResult<PluralRules> {
    super::this_slots(rt, this, what, |k| match k {
        IntlKind::PluralRules(p) => Some(*p),
        _ => None,
    })
    .map(|(_, p)| p)
}

fn select(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let pr = this_pr(rt, this, "Intl.PluralRules.prototype.select")?;
    let n = to_intl_value(rt, &arg(args, 0))?;
    Ok(sv(rt, pr.select(&n)))
}

fn select_range(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let pr = this_pr(rt, this, "Intl.PluralRules.prototype.selectRange")?;
    let (a, b) = (arg(args, 0), arg(args, 1));
    if a.is_undefined() || b.is_undefined() {
        return rt.type_error("start and end are required");
    }
    let x = to_intl_value(rt, &a)?;
    let y = to_intl_value(rt, &b)?;
    if matches!(x, Num::NaN) || matches!(y, Num::NaN) {
        return rt.range_error("invalid range: NaN");
    }
    // CLDR plural ranges: the end's category for the locales built in.
    Ok(sv(rt, pr.select(&y)))
}

fn resolved_options(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let pr = this_pr(rt, this, "Intl.PluralRules.prototype.resolvedOptions")?;
    let cats: Vec<Value> = ["zero", "one", "two", "few", "many", "other"]
        .iter()
        .filter(|c| pr.rules().iter().any(|(k, _)| k == **c))
        .map(|c| sv(rt, c))
        .collect();
    let cats = Value::Object(rt.new_array(cats));
    let mut f: Vec<(&str, Value)> = vec![
        ("locale", sv(rt, &pr.locale)),
        (
            "type",
            sv(rt, if pr.ordinal { "ordinal" } else { "cardinal" }),
        ),
        ("notation", sv(rt, pr.notation)),
    ];
    if pr.notation == "compact" {
        f.push(("compactDisplay", sv(rt, pr.compact_display)));
    }
    f.extend(digit_fields(&pr.digits));
    f.push(("pluralCategories", cats));
    f.push(("roundingIncrement", Value::from(pr.digits.increment)));
    f.push(("roundingMode", sv(rt, pr.digits.mode.name())));
    f.push(("roundingPriority", sv(rt, pr.digits.priority)));
    f.push((
        "trailingZeroDisplay",
        sv(
            rt,
            if pr.digits.strip_if_integer {
                "stripIfInteger"
            } else {
                "auto"
            },
        ),
    ));
    plain_object(rt, f)
}

#[cfg(test)]
mod tests {
    use super::category;

    #[test]
    fn english_rules() {
        let card = super::super::data::en().cardinal;
        let ord = super::super::data::en().ordinal;
        assert_eq!(category(card, "1", ""), "one");
        assert_eq!(category(card, "1", "0"), "other");
        assert_eq!(category(card, "2", ""), "other");
        assert_eq!(category(ord, "1", ""), "one");
        assert_eq!(category(ord, "22", ""), "two");
        assert_eq!(category(ord, "13", ""), "other");
        assert_eq!(category(ord, "103", ""), "few");
    }
}
