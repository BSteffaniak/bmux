//! Locale data for `Intl`, generated from CLDR by `tools/generate_intl.rs`.
//!
//! `en` is always built in; the `intl-locales` feature adds the other generated locales.

mod en;
#[cfg(feature = "intl-locales")]
mod locales;
pub mod supplemental;

/// A sorted table of string pairs, packed into one string.
///
/// Every key and value sits in one string, with the byte offset where each ends. A
/// `&[(&str, &str)]` costs 32 bytes and two load-time relocations per
/// entry (the loader writes every pointer of a position-independent executable's tables when
/// it starts); this costs 8 bytes and none.
#[derive(Debug)]
pub struct Pairs {
    text: &'static str,
    /// `ends[2 * i]` ends key `i`, `ends[2 * i + 1]` its value (and starts key `i + 1`).
    ends: &'static [u32],
}

impl Pairs {
    /// A table over `text` split at `ends` (generated code only).
    #[must_use]
    pub const fn new(text: &'static str, ends: &'static [u32]) -> Self {
        Self { text, ends }
    }

    /// Number of pairs.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.ends.len() / 2
    }

    /// Whether the table is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    const fn at(&self, i: usize) -> usize {
        self.ends[i] as usize
    }

    /// Key `i`.
    #[must_use]
    pub fn key(&self, i: usize) -> &'static str {
        let start = if i == 0 { 0 } else { self.at(2 * i - 1) };
        &self.text[start..self.at(2 * i)]
    }

    /// Pair `i`.
    #[must_use]
    pub fn get(&self, i: usize) -> (&'static str, &'static str) {
        (self.key(i), &self.text[self.at(2 * i)..self.at(2 * i + 1)])
    }

    /// The pairs in order.
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &'static str)> + '_ {
        (0..self.len()).map(|i| self.get(i))
    }

    /// The first index whose key fails `pred` (keys are sorted; see `slice::partition_point`).
    pub fn partition_point(&self, pred: impl Fn(&str) -> bool) -> usize {
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if pred(self.key(mid)) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// The index of `key`, or where it would go (see `slice::binary_search`).
    ///
    /// # Errors
    ///
    /// `Err(index)` when `key` is not in the table.
    pub fn binary_search(&self, key: &str) -> Result<usize, usize> {
        let i = self.partition_point(|k| k < key);
        if i < self.len() && self.key(i) == key {
            Ok(i)
        } else {
            Err(i)
        }
    }

    /// The value for `key`.
    #[must_use]
    pub fn lookup(&self, key: &str) -> Option<&'static str> {
        self.binary_search(key).ok().map(|i| self.get(i).1)
    }
}

/// Plural-category keyed strings: (category, text).
pub type Plural = &'static [(&'static str, &'static str)];

/// Number symbols and patterns.
#[derive(Debug)]
pub struct NumberData {
    /// Decimal separator.
    pub decimal: &'static str,
    /// Grouping separator.
    pub group: &'static str,
    /// Percent sign.
    pub percent: &'static str,
    /// Plus sign.
    pub plus: &'static str,
    /// Minus sign.
    pub minus: &'static str,
    /// Approximately sign.
    pub approximately: &'static str,
    /// Exponent separator.
    pub exponential: &'static str,
    /// Infinity.
    pub infinity: &'static str,
    /// Not a number.
    pub nan: &'static str,
    /// Minimum grouping digits.
    pub min_grouping: u8,
    /// Decimal pattern (`#,##0.###`).
    pub decimal_pattern: &'static str,
    /// Percent pattern.
    pub percent_pattern: &'static str,
    /// Currency pattern.
    pub currency_pattern: &'static str,
    /// Currency pattern when the symbol is a letter next to the number.
    pub currency_alpha_pattern: &'static str,
    /// Accounting pattern.
    pub accounting_pattern: &'static str,
    /// Accounting pattern for letter symbols.
    pub accounting_alpha_pattern: &'static str,
    /// Compact short patterns: (power of ten, plural category, pattern).
    pub compact_short: &'static [(u8, &'static str, &'static str)],
    /// Compact long patterns.
    pub compact_long: &'static [(u8, &'static str, &'static str)],
    /// Currency unit patterns for `currencyDisplay: "name"` (`{0} {1}`).
    pub currency_unit: Plural,
}

/// One currency's display strings.
#[derive(Debug)]
pub struct Currency {
    /// ISO 4217 code.
    pub code: &'static str,
    /// Symbol.
    pub symbol: &'static str,
    /// Narrow symbol.
    pub narrow: &'static str,
    /// Display name.
    pub name: &'static str,
    /// Plural names.
    pub plural: Plural,
}

/// One unit's patterns in one width.
#[derive(Debug)]
pub struct UnitWidth {
    /// Display name.
    pub name: &'static str,
    /// Plural patterns (`{0} meters`).
    pub patterns: Plural,
    /// `{0} per meter`, when CLDR has one.
    pub per: &'static str,
}

/// One unit.
#[derive(Debug)]
pub struct Unit {
    /// The simple unit identifier (`meter`).
    pub id: &'static str,
    /// Long, short and narrow.
    pub widths: [UnitWidth; 3],
}

/// Gregorian calendar names and patterns.
#[derive(Debug)]
pub struct DateData {
    /// Months: format then stand-alone, each wide, abbreviated, narrow.
    pub months: [[[&'static str; 12]; 3]; 2],
    /// Weekdays from Sunday: format then stand-alone, each wide, abbreviated, narrow.
    pub days: [[[&'static str; 7]; 3]; 2],
    /// AM / PM: wide, abbreviated, narrow.
    pub am_pm: [[&'static str; 2]; 3],
    /// Flexible day periods: (key, wide, abbreviated, narrow), with `from` hours.
    pub day_periods: &'static [(&'static str, [&'static str; 3])],
    /// Day period rules: (key, from hour, before hour) or (key, at hour, at hour).
    pub day_period_rules: &'static [(&'static str, u8, u8)],
    /// Eras (BC, AD): wide, abbreviated, narrow.
    pub eras: [[&'static str; 2]; 3],
    /// Date patterns: full, long, medium, short.
    pub date: [&'static str; 4],
    /// Time patterns.
    pub time: [&'static str; 4],
    /// Date-time glue patterns.
    pub date_time: [&'static str; 4],
    /// Skeleton to pattern.
    pub skeletons: &'static [(&'static str, &'static str)],
    /// `GMT{0}`.
    pub gmt_format: &'static str,
    /// `GMT`.
    pub gmt_zero: &'static str,
    /// `+HH:mm;-HH:mm`.
    pub hour_format: &'static str,
    /// Interval formats: skeleton to (greatest different field, pattern).
    pub intervals: &'static [(&'static str, &'static [(&'static str, &'static str)])],
    /// `{0} – {1}`.
    pub interval_fallback: &'static str,
}

/// One relative time field (`year`, `year-short`, ...).
#[derive(Debug)]
pub struct RelativeField {
    /// The field name.
    pub field: &'static str,
    /// `relative-type-N` texts: (N, text).
    pub relative: &'static [(i8, &'static str)],
    /// Future patterns.
    pub future: Plural,
    /// Past patterns.
    pub past: Plural,
}

/// All data for one locale.
#[derive(Debug)]
pub struct LocaleData {
    /// The locale tag.
    pub tag: &'static str,
    /// Numbers.
    pub numbers: NumberData,
    /// Currencies.
    pub currencies: &'static [Currency],
    /// Units.
    pub units: &'static [Unit],
    /// `{0} per {1}` in long, short, narrow.
    pub per_pattern: [&'static str; 3],
    /// Cardinal plural rules: (category, rule), `other` last.
    pub cardinal: Plural,
    /// Ordinal plural rules.
    pub ordinal: Plural,
    /// Dates.
    pub dates: DateData,
    /// Relative time fields.
    pub relative: &'static [RelativeField],
    /// List patterns: (type-width, start, middle, end, two).
    pub lists: &'static [(&'static str, [&'static str; 4])],
}

/// Every built-in locale.
#[must_use]
pub fn all() -> &'static [&'static LocaleData] {
    #[cfg(feature = "intl-locales")]
    {
        locales::ALL
    }
    #[cfg(not(feature = "intl-locales"))]
    {
        static ALL: [&LocaleData; 1] = [&en::DATA];
        &ALL
    }
}

/// The data of a built-in locale tag (`en`, `de`, ...).
#[must_use]
pub fn get(tag: &str) -> Option<&'static LocaleData> {
    all().iter().copied().find(|d| d.tag == tag)
}

/// The `en` data (also the fallback).
#[must_use]
pub fn en() -> &'static LocaleData {
    &en::DATA
}
