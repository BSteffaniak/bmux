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

/// A string of a generated locale text, packed into 32 bits.
///
/// Bit 31 picks the text (`en`'s, or the `intl-locales` one), bits 10–30 hold the byte offset
/// and bits 0–9 the length. A `&'static str` in a static table costs 16 bytes and a load-time
/// relocation (the loader writes every pointer of a position-independent executable's tables
/// when it starts, dirtying their pages); this costs 4 bytes and none.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Str(u32);

/// [`Str`]'s text selector bit.
const OTHER_TEXT: u32 = 1 << 31;
const STR_LEN_BITS: u32 = 10;

impl Str {
    /// A string from its packed form (generated code only).
    #[must_use]
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// The text.
    #[must_use]
    pub fn get(self) -> &'static str {
        let start = ((self.0 & !OTHER_TEXT) >> STR_LEN_BITS) as usize;
        let len = (self.0 & ((1 << STR_LEN_BITS) - 1)) as usize;
        &text(self.0 & OTHER_TEXT != 0)[start..start + len]
    }
}

impl std::ops::Deref for Str {
    type Target = str;

    fn deref(&self) -> &str {
        self.get()
    }
}

impl std::fmt::Debug for Str {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.get().fmt(f)
    }
}

impl PartialEq<str> for Str {
    fn eq(&self, other: &str) -> bool {
        self.get() == other
    }
}

impl PartialEq<&str> for Str {
    fn eq(&self, other: &&str) -> bool {
        self.get() == *other
    }
}

impl PartialEq<String> for Str {
    fn eq(&self, other: &String) -> bool {
        self.get() == other
    }
}

impl From<Str> for String {
    fn from(s: Str) -> Self {
        s.get().to_string()
    }
}

/// The generated text a [`Str`] or [`PairList`] points into.
fn text(other: bool) -> &'static str {
    #[cfg(feature = "intl-locales")]
    if other {
        return locales::TEXT;
    }
    let _ = other;
    en::TEXT
}

/// The generated pair table a [`PairList`] points into.
fn pair_table(other: bool) -> &'static [(Str, Str)] {
    #[cfg(feature = "intl-locales")]
    if other {
        return &locales::PAIRS;
    }
    let _ = other;
    &en::PAIRS
}

/// A list of string pairs (plural category and text, field and pattern), in 32 bits.
///
/// Bit 31 picks the table (as for [`Str`]), bits 7–30 hold the first pair's index in it and
/// bits 0–6 the count. Costs no load-time relocation, unlike a `&[(&str, &str)]`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PairList(u32);

const LIST_LEN_BITS: u32 = 7;

impl PairList {
    /// A list from its packed form (generated code only).
    #[must_use]
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    fn pairs(self) -> &'static [(Str, Str)] {
        let start = ((self.0 & !OTHER_TEXT) >> LIST_LEN_BITS) as usize;
        let len = (self.0 & ((1 << LIST_LEN_BITS) - 1)) as usize;
        &pair_table(self.0 & OTHER_TEXT != 0)[start..start + len]
    }

    /// Number of pairs.
    #[must_use]
    pub fn len(self) -> usize {
        self.pairs().len()
    }

    /// Whether the list is empty.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.pairs().is_empty()
    }

    /// The pairs in order.
    pub fn iter(self) -> impl Iterator<Item = (&'static str, &'static str)> {
        self.pairs().iter().map(|(a, b)| (a.get(), b.get()))
    }

    /// The value of the first pair whose key is `key`.
    #[must_use]
    pub fn find(self, key: &str) -> Option<&'static str> {
        self.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
    }
}

impl std::fmt::Debug for PairList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// Plural-category keyed strings: (category, text).
pub type Plural = PairList;

/// Number symbols and patterns.
#[derive(Debug)]
pub struct NumberData {
    /// Decimal separator.
    pub decimal: Str,
    /// Grouping separator.
    pub group: Str,
    /// Percent sign.
    pub percent: Str,
    /// Plus sign.
    pub plus: Str,
    /// Minus sign.
    pub minus: Str,
    /// Approximately sign.
    pub approximately: Str,
    /// Exponent separator.
    pub exponential: Str,
    /// Infinity.
    pub infinity: Str,
    /// Not a number.
    pub nan: Str,
    /// Minimum grouping digits.
    pub min_grouping: u8,
    /// Decimal pattern (`#,##0.###`).
    pub decimal_pattern: Str,
    /// Percent pattern.
    pub percent_pattern: Str,
    /// Currency pattern.
    pub currency_pattern: Str,
    /// Currency pattern when the symbol is a letter next to the number.
    pub currency_alpha_pattern: Str,
    /// Accounting pattern.
    pub accounting_pattern: Str,
    /// Accounting pattern for letter symbols.
    pub accounting_alpha_pattern: Str,
    /// Compact short patterns: (power of ten, plural category, pattern).
    pub compact_short: &'static [(u8, Str, Str)],
    /// Compact long patterns.
    pub compact_long: &'static [(u8, Str, Str)],
    /// Currency unit patterns for `currencyDisplay: "name"` (`{0} {1}`).
    pub currency_unit: Plural,
}

/// One currency's display strings.
#[derive(Debug)]
pub struct Currency {
    /// ISO 4217 code.
    pub code: Str,
    /// Symbol.
    pub symbol: Str,
    /// Narrow symbol.
    pub narrow: Str,
    /// Display name.
    pub name: Str,
    /// Plural names.
    pub plural: Plural,
}

/// One unit's patterns in one width.
#[derive(Debug)]
pub struct UnitWidth {
    /// Display name.
    pub name: Str,
    /// Plural patterns (`{0} meters`).
    pub patterns: Plural,
    /// `{0} per meter`, when CLDR has one.
    pub per: Str,
}

/// One unit.
#[derive(Debug)]
pub struct Unit {
    /// The simple unit identifier (`meter`).
    pub id: Str,
    /// Long, short and narrow.
    pub widths: [UnitWidth; 3],
}

/// Gregorian calendar names and patterns.
#[derive(Debug)]
pub struct DateData {
    /// Months: format then stand-alone, each wide, abbreviated, narrow.
    pub months: [[[Str; 12]; 3]; 2],
    /// Weekdays from Sunday: format then stand-alone, each wide, abbreviated, narrow.
    pub days: [[[Str; 7]; 3]; 2],
    /// AM / PM: wide, abbreviated, narrow.
    pub am_pm: [[Str; 2]; 3],
    /// Flexible day periods: (key, wide, abbreviated, narrow), with `from` hours.
    pub day_periods: &'static [(Str, [Str; 3])],
    /// Day period rules: (key, from hour, before hour) or (key, at hour, at hour).
    pub day_period_rules: &'static [(Str, u8, u8)],
    /// Eras (BC, AD): wide, abbreviated, narrow.
    pub eras: [[Str; 2]; 3],
    /// Date patterns: full, long, medium, short.
    pub date: [Str; 4],
    /// Time patterns.
    pub time: [Str; 4],
    /// Date-time glue patterns.
    pub date_time: [Str; 4],
    /// Skeleton to pattern.
    pub skeletons: &'static [(Str, Str)],
    /// `GMT{0}`.
    pub gmt_format: Str,
    /// `GMT`.
    pub gmt_zero: Str,
    /// `+HH:mm;-HH:mm`.
    pub hour_format: Str,
    /// Interval formats: skeleton to (greatest different field, pattern).
    pub intervals: &'static [(Str, PairList)],
    /// `{0} – {1}`.
    pub interval_fallback: Str,
}

/// One relative time field (`year`, `year-short`, ...).
#[derive(Debug)]
pub struct RelativeField {
    /// The field name.
    pub field: Str,
    /// `relative-type-N` texts: (N, text).
    pub relative: &'static [(i8, Str)],
    /// Future patterns.
    pub future: Plural,
    /// Past patterns.
    pub past: Plural,
}

/// All data for one locale.
#[derive(Debug)]
pub struct LocaleData {
    /// The locale tag.
    pub tag: Str,
    /// Numbers.
    pub numbers: NumberData,
    /// Currencies.
    pub currencies: &'static [Currency],
    /// Units.
    pub units: &'static [Unit],
    /// `{0} per {1}` in long, short, narrow.
    pub per_pattern: [Str; 3],
    /// Cardinal plural rules: (category, rule), `other` last.
    pub cardinal: Plural,
    /// Ordinal plural rules.
    pub ordinal: Plural,
    /// Dates.
    pub dates: DateData,
    /// Relative time fields.
    pub relative: &'static [RelativeField],
    /// List patterns: (type-width, start, middle, end, two).
    pub lists: &'static [(Str, [Str; 4])],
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
