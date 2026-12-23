//! Generates the `Intl` locale data (`src/intl/data/en.rs`, `locales.rs`, `supplemental.rs`)
//! from CLDR JSON (the `cldr-json` repository, tag `49.0.0`).
//!
//! ```sh
//! # A directory with supplemental/*.json, bcp47/*.json and main/<locale>/*.json taken from
//! # cldr-core, cldr-bcp47, cldr-numbers-full, cldr-dates-full, cldr-units-full and
//! # cldr-misc-full (see the crate README for the file list).
//! BMUX_JS_CLDR_DIR=/path/to/cldr cargo test -p bmux_js --test generate_intl -- --ignored
//! ```

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The locales generated besides `en` (built in only with the `intl-locales` feature).
const LOCALES: &[&str] = &[
    "ar", "de", "es", "fr", "hi", "it", "ja", "ko", "nl", "pl", "pt", "ru", "sv", "tr", "zh",
];

/// The units ECMA-402 sanctions (`IsSanctionedSingleUnitIdentifier`) with their CLDR keys.
const UNITS: &[(&str, &str)] = &[
    ("acre", "area-acre"),
    ("bit", "digital-bit"),
    ("byte", "digital-byte"),
    ("celsius", "temperature-celsius"),
    ("centimeter", "length-centimeter"),
    ("day", "duration-day"),
    ("degree", "angle-degree"),
    ("fahrenheit", "temperature-fahrenheit"),
    ("fluid-ounce", "volume-fluid-ounce"),
    ("foot", "length-foot"),
    ("gallon", "volume-gallon"),
    ("gigabit", "digital-gigabit"),
    ("gigabyte", "digital-gigabyte"),
    ("gram", "mass-gram"),
    ("hectare", "area-hectare"),
    ("hour", "duration-hour"),
    ("inch", "length-inch"),
    ("kilobit", "digital-kilobit"),
    ("kilobyte", "digital-kilobyte"),
    ("kilogram", "mass-kilogram"),
    ("kilometer", "length-kilometer"),
    ("liter", "volume-liter"),
    ("megabit", "digital-megabit"),
    ("megabyte", "digital-megabyte"),
    ("meter", "length-meter"),
    ("microsecond", "duration-microsecond"),
    ("mile", "length-mile"),
    ("mile-scandinavian", "length-mile-scandinavian"),
    ("milliliter", "volume-milliliter"),
    ("millimeter", "length-millimeter"),
    ("millisecond", "duration-millisecond"),
    ("minute", "duration-minute"),
    ("month", "duration-month"),
    ("nanosecond", "duration-nanosecond"),
    ("ounce", "mass-ounce"),
    ("percent", "concentr-percent"),
    ("petabyte", "digital-petabyte"),
    ("pound", "mass-pound"),
    ("second", "duration-second"),
    ("stone", "mass-stone"),
    ("terabit", "digital-terabit"),
    ("terabyte", "digital-terabyte"),
    ("week", "duration-week"),
    ("yard", "length-yard"),
    ("year", "duration-year"),
];

// ----- a minimal JSON reader -----

#[derive(Debug, Clone)]
enum Json {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    /// Arrays are parsed but no CLDR field the generator reads is one.
    #[allow(dead_code)]
    Arr(Vec<Self>),
    Obj(Vec<(String, Self)>),
}

impl Json {
    fn get(&self, k: &str) -> &Self {
        static NULL: Json = Json::Null;
        match self {
            Self::Obj(v) => v.iter().find(|(a, _)| a == k).map_or(&NULL, |(_, b)| b),
            _ => &NULL,
        }
    }

    fn path(&self, ks: &[&str]) -> &Self {
        ks.iter().fold(self, |j, k| j.get(k))
    }

    fn s(&self) -> &str {
        match self {
            Self::Str(s) | Self::Num(s) => s,
            _ => "",
        }
    }

    fn is_true(&self) -> bool {
        matches!(self, Self::Bool(true)) || self.s() == "true"
    }

    fn entries(&self) -> &[(String, Self)] {
        match self {
            Self::Obj(v) => v,
            _ => &[],
        }
    }
}

struct Reader<'a> {
    b: &'a [u8],
    i: usize,
}

impl Reader<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn value(&mut self) -> Json {
        self.ws();
        match self.b[self.i] {
            b'{' => {
                self.i += 1;
                let mut v = Vec::new();
                loop {
                    self.ws();
                    if self.b[self.i] == b'}' {
                        self.i += 1;
                        return Json::Obj(v);
                    }
                    let Json::Str(k) = self.value() else {
                        panic!("key")
                    };
                    self.ws();
                    assert_eq!(self.b[self.i], b':');
                    self.i += 1;
                    let val = self.value();
                    v.push((k, val));
                    self.ws();
                    if self.b[self.i] == b',' {
                        self.i += 1;
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut v = Vec::new();
                loop {
                    self.ws();
                    if self.b[self.i] == b']' {
                        self.i += 1;
                        return Json::Arr(v);
                    }
                    v.push(self.value());
                    self.ws();
                    if self.b[self.i] == b',' {
                        self.i += 1;
                    }
                }
            }
            b'"' => {
                self.i += 1;
                let mut s = String::new();
                loop {
                    let c = self.b[self.i];
                    self.i += 1;
                    match c {
                        b'"' => return Json::Str(s),
                        b'\\' => {
                            let e = self.b[self.i];
                            self.i += 1;
                            match e {
                                b'n' => s.push('\n'),
                                b't' => s.push('\t'),
                                b'u' => {
                                    let h =
                                        std::str::from_utf8(&self.b[self.i..self.i + 4]).unwrap();
                                    self.i += 4;
                                    let mut c = u32::from_str_radix(h, 16).unwrap();
                                    if (0xD800..0xDC00).contains(&c) {
                                        let l =
                                            std::str::from_utf8(&self.b[self.i + 2..self.i + 6])
                                                .unwrap();
                                        self.i += 6;
                                        c = 0x1_0000
                                            + ((c - 0xD800) << 10)
                                            + (u32::from_str_radix(l, 16).unwrap() - 0xDC00);
                                    }
                                    s.push(char::from_u32(c).unwrap());
                                }
                                other => s.push(char::from(other)),
                            }
                        }
                        _ => {
                            // Copy one UTF-8 sequence.
                            let start = self.i - 1;
                            let len = match c {
                                0..=0x7f => 1,
                                0xc0..=0xdf => 2,
                                0xe0..=0xef => 3,
                                _ => 4,
                            };
                            s.push_str(std::str::from_utf8(&self.b[start..start + len]).unwrap());
                            self.i = start + len;
                        }
                    }
                }
            }
            b't' => {
                self.i += 4;
                Json::Bool(true)
            }
            b'f' => {
                self.i += 5;
                Json::Bool(false)
            }
            b'n' => {
                self.i += 4;
                Json::Null
            }
            _ => {
                let start = self.i;
                while self.i < self.b.len()
                    && matches!(
                        self.b[self.i],
                        b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'
                    )
                {
                    self.i += 1;
                }
                Json::Num(String::from_utf8(self.b[start..self.i].to_vec()).unwrap())
            }
        }
    }
}

fn load(dir: &Path, rel: &str) -> Json {
    let text = std::fs::read(dir.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"));
    Reader { b: &text, i: 0 }.value()
}

// ----- output helpers -----

/// The strings and pair lists of the locale file being generated: every string of its tables
/// sits once in `text`, and the tables hold packed `Str`s and `PairList`s into it (see
/// `intl::data`), so they cost no load-time relocation per string.
#[derive(Default)]
struct Pool {
    /// `Str`'s text-selector bit for this file.
    other: u32,
    text: String,
    strings: BTreeMap<String, u32>,
    pairs: Vec<(u32, u32)>,
    lists: BTreeMap<Vec<(u32, u32)>, u32>,
}

thread_local! {
    static POOL: std::cell::RefCell<Pool> = std::cell::RefCell::new(Pool::default());
}

/// Starts a new file's pool (`other`: the `intl-locales` text).
fn begin_pool(other: bool) {
    POOL.with(|p| {
        *p.borrow_mut() = Pool {
            other: if other { 1 << 31 } else { 0 },
            ..Pool::default()
        };
    });
}

/// The packed `Str` of `s`.
fn str_raw(s: &str) -> u32 {
    POOL.with(|p| {
        let mut p = p.borrow_mut();
        if let Some(&raw) = p.strings.get(s) {
            return raw;
        }
        let start = u32::try_from(p.text.len()).unwrap();
        let len = u32::try_from(s.len()).unwrap();
        assert!(len < 1 << 10, "a locale string under 1 KiB: {s:?}");
        assert!(start < 1 << 21, "the locale text under 2 MiB");
        let raw = p.other | start << 10 | len;
        p.text.push_str(s);
        p.strings.insert(s.to_string(), raw);
        raw
    })
}

/// A string as generated code (`s(raw)`).
fn q(s: &str) -> String {
    format!("s({})", str_raw(s))
}

/// A list of string pairs as generated code (`p(raw)`).
fn pair_list(v: &[(&str, &str)]) -> String {
    let pairs: Vec<(u32, u32)> = v.iter().map(|(a, b)| (str_raw(a), str_raw(b))).collect();
    let raw = POOL.with(|p| {
        let mut p = p.borrow_mut();
        if let Some(&raw) = p.lists.get(&pairs) {
            return raw;
        }
        let start = u32::try_from(p.pairs.len()).unwrap();
        let len = u32::try_from(pairs.len()).unwrap();
        assert!(len < 1 << 7, "a pair list under 128 pairs");
        assert!(start < 1 << 24, "the pair table under 2^24 pairs");
        let raw = p.other | start << 7 | len;
        p.pairs.extend_from_slice(&pairs);
        p.lists.insert(pairs, raw);
        raw
    });
    format!("p({raw})")
}

/// The file's text and pair table, and the constructors its tables use.
fn pool_rs() -> String {
    POOL.with(|p| {
        let p = p.borrow();
        let mut s = String::new();
        writeln!(s, "const fn s(raw: u32) -> Str {{ Str::new(raw) }}").unwrap();
        writeln!(
            s,
            "const fn p(raw: u32) -> PairList {{ PairList::new(raw) }}\n"
        )
        .unwrap();
        writeln!(s, "/// Every string of this file's tables.").unwrap();
        writeln!(s, "pub static TEXT: &str = {:?};\n", p.text).unwrap();
        writeln!(s, "/// Every pair list of this file's tables.").unwrap();
        write!(s, "pub static PAIRS: [(Str, Str); {}] = [", p.pairs.len()).unwrap();
        for (a, b) in &p.pairs {
            write!(s, "(s({a}), s({b})), ").unwrap();
        }
        writeln!(s, "];").unwrap();
        s
    })
}

fn plural(j: &Json, prefix: &str) -> String {
    let mut v = Vec::new();
    for cat in ["zero", "one", "two", "few", "many", "other"] {
        let text = j.get(&format!("{prefix}{cat}")).s();
        if !text.is_empty() {
            v.push((cat, text));
        }
    }
    pair_list(&v)
}

fn compact(j: &Json) -> String {
    let mut out = String::from("&[");
    for (k, v) in j.entries() {
        // `1000-count-one` (also `-alt-...` variants, skipped).
        let Some((pow, cat)) = k.split_once("-count-") else {
            continue;
        };
        if cat.contains('-') || v.s() == "0" {
            continue;
        }
        let power = pow.len() - 1;
        write!(out, "({power}, {}, {}), ", q(cat), q(v.s())).unwrap();
    }
    out.push(']');
    out
}

fn locale_rs(dir: &Path, loc: &str, rules: &(Json, Json), day_rules: &Json) -> String {
    let main = |file: &str| load(dir, &format!("main/{loc}/{file}.json"));
    let numbers = main("numbers");
    let n = numbers.path(&["main", loc, "numbers"]);
    let sym = n.get("symbols-numberSystem-latn");
    let dec = n.path(&["decimalFormats-numberSystem-latn"]);
    let cur = n.get("currencyFormats-numberSystem-latn");
    let mut s = String::new();
    writeln!(s, "pub static DATA: LocaleData = LocaleData {{").unwrap();
    writeln!(s, "    tag: {},", q(loc)).unwrap();
    writeln!(s, "    numbers: NumberData {{").unwrap();
    for (field, key) in [
        ("decimal", "decimal"),
        ("group", "group"),
        ("percent", "percentSign"),
        ("plus", "plusSign"),
        ("minus", "minusSign"),
        ("approximately", "approximatelySign"),
        ("exponential", "exponential"),
        ("infinity", "infinity"),
        ("nan", "nan"),
    ] {
        writeln!(s, "        {field}: {},", q(sym.get(key).s())).unwrap();
    }
    writeln!(
        s,
        "        min_grouping: {},",
        n.get("minimumGroupingDigits").s()
    )
    .unwrap();
    writeln!(
        s,
        "        decimal_pattern: {},",
        q(dec.get("standard").s())
    )
    .unwrap();
    writeln!(
        s,
        "        percent_pattern: {},",
        q(n.path(&["percentFormats-numberSystem-latn", "standard"])
            .s())
    )
    .unwrap();
    let alpha = |k: &str| {
        let a = cur.get(&format!("{k}-alphaNextToNumber")).s();
        if a.is_empty() {
            cur.get(k).s().to_string()
        } else {
            a.to_string()
        }
    };
    writeln!(
        s,
        "        currency_pattern: {},",
        q(cur.get("standard").s())
    )
    .unwrap();
    writeln!(
        s,
        "        currency_alpha_pattern: {},",
        q(&alpha("standard"))
    )
    .unwrap();
    writeln!(
        s,
        "        accounting_pattern: {},",
        q(cur.get("accounting").s())
    )
    .unwrap();
    writeln!(
        s,
        "        accounting_alpha_pattern: {},",
        q(&alpha("accounting"))
    )
    .unwrap();
    writeln!(
        s,
        "        compact_short: {},",
        compact(dec.path(&["short", "decimalFormat"]))
    )
    .unwrap();
    writeln!(
        s,
        "        compact_long: {},",
        compact(dec.path(&["long", "decimalFormat"]))
    )
    .unwrap();
    writeln!(
        s,
        "        currency_unit: {},",
        plural(cur, "unitPattern-count-")
    )
    .unwrap();
    writeln!(s, "    }},").unwrap();
    // Currencies.
    let currencies = main("currencies");
    writeln!(s, "    currencies: &[").unwrap();
    for (code, c) in currencies
        .path(&["main", loc, "numbers", "currencies"])
        .entries()
    {
        let narrow = c.get("symbol-alt-narrow").s();
        writeln!(
            s,
            "        Currency {{ code: {}, symbol: {}, narrow: {}, name: {}, plural: {} }},",
            q(code),
            q(c.get("symbol").s()),
            q(if narrow.is_empty() {
                c.get("symbol").s()
            } else {
                narrow
            }),
            q(c.get("displayName").s()),
            plural(c, "displayName-count-")
        )
        .unwrap();
    }
    writeln!(s, "    ],").unwrap();
    // Units.
    let units = main("units");
    let u = units.path(&["main", loc, "units"]);
    writeln!(s, "    units: &[").unwrap();
    for (id, key) in UNITS {
        write!(s, "        Unit {{ id: {}, widths: [", q(id)).unwrap();
        for w in ["long", "short", "narrow"] {
            let x = u.path(&[w, key]);
            write!(
                s,
                "UnitWidth {{ name: {}, patterns: {}, per: {} }}, ",
                q(x.get("displayName").s()),
                plural(x, "unitPattern-count-"),
                q(x.get("perUnitPattern").s())
            )
            .unwrap();
        }
        writeln!(s, "] }},").unwrap();
    }
    writeln!(s, "    ],").unwrap();
    let per = |w: &str| q(u.path(&[w, "per", "compoundUnitPattern"]).s());
    writeln!(
        s,
        "    per_pattern: [{}, {}, {}],",
        per("long"),
        per("short"),
        per("narrow")
    )
    .unwrap();
    // Plural rules.
    let rule_list = |j: &Json| {
        let mut v = Vec::new();
        let r = j.get(loc);
        let mut other = false;
        for (k, rule) in r.entries() {
            let cat = k.trim_start_matches("pluralRule-count-");
            let cond = rule.s().split('@').next().unwrap_or("").trim();
            if cat == "other" {
                other = true;
            } else {
                v.push((cat, cond));
            }
        }
        if other {
            v.push(("other", ""));
        }
        pair_list(&v)
    };
    writeln!(s, "    cardinal: {},", rule_list(&rules.0)).unwrap();
    writeln!(s, "    ordinal: {},", rule_list(&rules.1)).unwrap();
    // Dates.
    let greg = main("ca-gregorian");
    let g = greg.path(&["main", loc, "dates", "calendars", "gregorian"]);
    let names = |j: &Json, keys: &[&str]| -> String {
        let v: Vec<String> = keys.iter().map(|k| q(j.get(k).s())).collect();
        format!("[{}]", v.join(", "))
    };
    let month_keys: Vec<String> = (1..=12).map(|i| i.to_string()).collect();
    let mk: Vec<&str> = month_keys.iter().map(String::as_str).collect();
    let dk = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
    writeln!(s, "    dates: DateData {{").unwrap();
    let both = |what: &str, keys: &[&str]| {
        let mut out = String::from("[");
        for ctx in ["format", "stand-alone"] {
            out.push('[');
            for w in ["wide", "abbreviated", "narrow"] {
                write!(out, "{}, ", names(g.path(&[what, ctx, w]), keys)).unwrap();
            }
            out.push_str("], ");
        }
        out.push(']');
        out
    };
    writeln!(s, "        months: {},", both("months", &mk)).unwrap();
    writeln!(s, "        days: {},", both("days", &dk)).unwrap();
    let dp = g.path(&["dayPeriods", "format"]);
    write!(s, "        am_pm: [").unwrap();
    for w in ["wide", "abbreviated", "narrow"] {
        write!(s, "{}, ", names(dp.get(w), &["am", "pm"])).unwrap();
    }
    writeln!(s, "],").unwrap();
    write!(s, "        day_periods: &[").unwrap();
    for (k, _) in dp.get("wide").entries() {
        if k == "am" || k == "pm" || k.contains("-alt") {
            continue;
        }
        let v: Vec<String> = ["wide", "abbreviated", "narrow"]
            .iter()
            .map(|w| q(dp.path(&[w, k]).s()))
            .collect();
        write!(s, "({}, [{}]), ", q(k), v.join(", ")).unwrap();
    }
    writeln!(s, "],").unwrap();
    write!(s, "        day_period_rules: &[").unwrap();
    let hour = |t: &str| {
        t.split(':')
            .next()
            .unwrap_or("0")
            .parse::<u8>()
            .unwrap_or(0)
    };
    for (k, r) in day_rules.get(loc).entries() {
        let at = r.get("_at").s();
        if at.is_empty() {
            write!(
                s,
                "({}, {}, {}), ",
                q(k),
                hour(r.get("_from").s()),
                hour(r.get("_before").s())
            )
            .unwrap();
        } else {
            write!(s, "({}, {}, {}), ", q(k), hour(at), hour(at)).unwrap();
        }
    }
    writeln!(s, "],").unwrap();
    write!(s, "        eras: [").unwrap();
    for w in ["eraNames", "eraAbbr", "eraNarrow"] {
        write!(s, "{}, ", names(g.path(&["eras", w]), &["0", "1"])).unwrap();
    }
    writeln!(s, "],").unwrap();
    let four = |j: &Json| names(j, &["full", "long", "medium", "short"]);
    writeln!(s, "        date: {},", four(g.get("dateFormats"))).unwrap();
    writeln!(s, "        time: {},", four(g.get("timeFormats"))).unwrap();
    writeln!(s, "        date_time: {},", four(g.get("dateTimeFormats"))).unwrap();
    write!(s, "        skeletons: &[").unwrap();
    for (k, v) in g.path(&["dateTimeFormats", "availableFormats"]).entries() {
        if k.contains("-alt-") || k.contains("-count-") {
            continue;
        }
        write!(s, "({}, {}), ", q(k), q(v.s())).unwrap();
    }
    writeln!(s, "],").unwrap();
    let tzn = main("timeZoneNames");
    let tz = tzn.path(&["main", loc, "dates", "timeZoneNames"]);
    writeln!(s, "        gmt_format: {},", q(tz.get("gmtFormat").s())).unwrap();
    writeln!(s, "        gmt_zero: {},", q(tz.get("gmtZeroFormat").s())).unwrap();
    writeln!(s, "        hour_format: {},", q(tz.get("hourFormat").s())).unwrap();
    let iv = g.path(&["dateTimeFormats", "intervalFormats"]);
    write!(s, "        intervals: &[").unwrap();
    for (sk, fields) in iv.entries() {
        if sk.starts_with("interval") || sk.contains("-alt-") {
            continue;
        }
        let v: Vec<(&str, &str)> = fields
            .entries()
            .iter()
            .map(|(f, p)| (f.as_str(), p.s()))
            .collect();
        write!(s, "({}, {}), ", q(sk), pair_list(&v)).unwrap();
    }
    writeln!(s, "],").unwrap();
    writeln!(
        s,
        "        interval_fallback: {},",
        q(iv.get("intervalFormatFallback").s())
    )
    .unwrap();
    writeln!(s, "    }},").unwrap();
    // Relative time.
    let fields = main("dateFields");
    writeln!(s, "    relative: &[").unwrap();
    for (k, f) in fields.path(&["main", loc, "dates", "fields"]).entries() {
        let base = k.split('-').next().unwrap_or("");
        if ![
            "year", "quarter", "month", "week", "day", "hour", "minute", "second",
        ]
        .contains(&base)
            || k.contains("Of")
        {
            continue;
        }
        let mut rel = String::from("&[");
        for (rk, rv) in f.entries() {
            if let Some(n) = rk.strip_prefix("relative-type-") {
                write!(rel, "({n}, {}), ", q(rv.s())).unwrap();
            }
        }
        rel.push(']');
        writeln!(
            s,
            "        RelativeField {{ field: {}, relative: {rel}, future: {}, past: {} }},",
            q(k),
            plural(
                f.get("relativeTime-type-future"),
                "relativeTimePattern-count-"
            ),
            plural(
                f.get("relativeTime-type-past"),
                "relativeTimePattern-count-"
            )
        )
        .unwrap();
    }
    writeln!(s, "    ],").unwrap();
    // Lists.
    let lists = main("listPatterns");
    writeln!(s, "    lists: &[").unwrap();
    for (k, l) in lists.path(&["main", loc, "listPatterns"]).entries() {
        let kind = k.trim_start_matches("listPattern-type-");
        writeln!(
            s,
            "        ({}, [{}, {}, {}, {}]),",
            q(kind),
            q(l.get("start").s()),
            q(l.get("middle").s()),
            q(l.get("end").s()),
            q(l.get("2").s())
        )
        .unwrap();
    }
    writeln!(s, "    ],").unwrap();
    writeln!(s, "}};").unwrap();
    s
}

const HEADER: &str = "// @generated by tools/generate_intl.rs from CLDR 49.0.0 (cldr-json).\n\
// Do not edit by hand. CLDR data is under the Unicode License v3.\n\n\
#![cfg_attr(rustfmt, rustfmt::skip)]\n\n";

/// A sorted pair table as a `Pairs`: the strings in one literal and their end offsets, so the
/// table costs no load-time relocation per entry (a `&[(&str, &str)]` costs two, and 32 bytes).
fn pairs(name: &str, v: &[(String, String)]) -> String {
    let mut s = format!("pub static {name}: super::Pairs = super::Pairs::new(\n    concat!(\n");
    for (a, b) in v {
        writeln!(s, "        {a:?}, {b:?},").unwrap();
    }
    s.push_str("    ),\n    &[\n");
    let mut end = 0;
    for (a, b) in v {
        let key_end = end + a.len();
        end = key_end + b.len();
        writeln!(s, "        {key_end}, {end},").unwrap();
    }
    s.push_str("    ],\n);\n\n");
    s
}

fn supplemental_rs(dir: &Path) -> String {
    let mut s = String::from(HEADER);
    let aliases = load(dir, "supplemental/aliases.json");
    let meta = aliases.path(&["supplemental", "metadata", "alias"]);
    for (name, key) in [
        ("LANGUAGE_ALIASES", "languageAlias"),
        ("SCRIPT_ALIASES", "scriptAlias"),
        ("TERRITORY_ALIASES", "territoryAlias"),
        ("VARIANT_ALIASES", "variantAlias"),
        ("SUBDIVISION_ALIASES", "subdivisionAlias"),
    ] {
        let mut v: Vec<(String, String)> = meta
            .get(key)
            .entries()
            .iter()
            .map(|(k, e)| (k.clone(), e.get("_replacement").s().to_string()))
            .collect();
        v.sort();
        s.push_str(&pairs(name, &v));
    }
    let likely = load(dir, "supplemental/likelySubtags.json");
    // Only language (or language-script) to region: what region alias replacement needs.
    let mut v: Vec<(String, String)> = likely
        .path(&["supplemental", "likelySubtags"])
        .entries()
        .iter()
        .filter(|(k, _)| {
            let parts: Vec<&str> = k.split('-').collect();
            let region = |p: &str| {
                (p.len() == 2 && p.chars().all(|c| c.is_ascii_uppercase()))
                    || (p.len() == 3 && p.chars().all(|c| c.is_ascii_digit()))
            };
            *k != "und"
                && !parts.iter().any(|p| region(p))
                && (parts[0] != "und" || parts.len() == 2)
        })
        .filter_map(|(k, e)| {
            let region = e.s().split('-').find(|p| {
                p.len() == 2 && p.chars().all(|c| c.is_ascii_uppercase())
                    || p.len() == 3 && p.chars().all(|c| c.is_ascii_digit())
            })?;
            Some((k.clone(), region.to_string()))
        })
        .collect();
    v.sort();
    s.push_str(&pairs("LIKELY_REGIONS", &v));
    let ns = load(dir, "supplemental/numberingSystems.json");
    let mut v: Vec<(String, String)> = ns
        .path(&["supplemental", "numberingSystems"])
        .entries()
        .iter()
        .filter(|(_, e)| e.get("_type").s() == "numeric")
        .map(|(k, e)| (k.clone(), e.get("_digits").s().to_string()))
        .collect();
    v.sort();
    s.push_str(&pairs("NUMBERING_SYSTEMS", &v));
    let cd = load(dir, "supplemental/currencyData.json");
    let mut v: Vec<(String, String)> = cd
        .path(&["supplemental", "currencyData", "fractions"])
        .entries()
        .iter()
        .filter(|(k, _)| k != "DEFAULT")
        .map(|(k, e)| (k.clone(), e.get("_digits").s().to_string()))
        .collect();
    v.sort();
    s.push_str(&pairs("CURRENCY_DIGITS", &v));
    // bcp47 keyword values and their aliases.
    let mut values: Vec<(String, String)> = Vec::new();
    let mut value_aliases: Vec<(String, String)> = Vec::new();
    for file in [
        "calendar",
        "collation",
        "measure",
        "number",
        "timezone",
        "currency",
        "variant",
        "transform",
        "transform_ime",
        "transform_keyboard",
        "transform_mt",
        "transform_private_use",
    ] {
        let j = load(dir, &format!("bcp47/{file}.json"));
        for (ext, keys) in j.get("keyword").entries() {
            for (key, vals) in keys.entries() {
                let full = format!("{ext}-{key}");
                for (val, meta) in vals.entries() {
                    if val.starts_with('_') {
                        continue;
                    }
                    if meta.get("_deprecated").is_true() {
                        let pref = meta.get("_preferred").s();
                        if !pref.is_empty() {
                            value_aliases.push((format!("{full}-{val}"), pref.to_string()));
                        }
                        continue;
                    }
                    values.push((full.clone(), val.clone()));
                    for alias in meta.get("_alias").s().split_whitespace() {
                        let alias = alias.to_ascii_lowercase();
                        if alias.contains('/') || alias == *val {
                            continue;
                        }
                        value_aliases.push((format!("{full}-{alias}"), val.clone()));
                    }
                }
            }
        }
    }
    values.sort();
    value_aliases.sort();
    value_aliases.dedup_by(|a, b| a.0 == b.0);
    s.push_str(&pairs("KEYWORD_VALUES", &values));
    s.push_str(&pairs("KEYWORD_VALUE_ALIASES", &value_aliases));
    s
}

#[test]
#[ignore = "regenerates src/intl/data from BMUX_JS_CLDR_DIR"]
fn generate_intl_data() {
    let dir = PathBuf::from(std::env::var("BMUX_JS_CLDR_DIR").expect("set BMUX_JS_CLDR_DIR"));
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/intl/data");
    let plurals = load(&dir, "supplemental/plurals.json");
    let ordinals = load(&dir, "supplemental/ordinals.json");
    let rules = (
        plurals
            .path(&["supplemental", "plurals-type-cardinal"])
            .clone(),
        ordinals
            .path(&["supplemental", "plurals-type-ordinal"])
            .clone(),
    );
    let days = load(&dir, "supplemental/dayPeriods.json");
    let day_rules = days.path(&["supplemental", "dayPeriodRuleSet"]).clone();
    let prelude = format!(
        "{HEADER}#![allow(clippy::unreadable_literal)] // Packed string and pair-list positions.\n\nuse super::{{Currency, DateData, LocaleData, NumberData, PairList, RelativeField, Str, Unit, UnitWidth}};\n\n"
    );
    begin_pool(false);
    let en = locale_rs(&dir, "en", &rules, &day_rules);
    std::fs::write(out.join("en.rs"), format!("{prelude}{en}\n{}", pool_rs())).unwrap();
    begin_pool(true);
    let mut all = String::from(&prelude);
    let mut list = String::from(
        "/// Every built-in locale, sorted by tag.\npub static ALL: &[&LocaleData] = &[",
    );
    let mut tags: BTreeMap<&str, String> = BTreeMap::new();
    tags.insert("en", "&super::en::DATA".into());
    for loc in LOCALES {
        let body = locale_rs(&dir, loc, &rules, &day_rules).replacen(
            "pub static DATA",
            &format!("pub static {}", loc.to_uppercase()),
            1,
        );
        all.push_str(&body);
        tags.insert(loc, format!("&{}", loc.to_uppercase()));
    }
    for v in tags.values() {
        write!(list, "{v}, ").unwrap();
    }
    list.push_str("];\n");
    all.push_str(&list);
    all.push('\n');
    all.push_str(&pool_rs());
    std::fs::write(out.join("locales.rs"), all).unwrap();
    std::fs::write(out.join("supplemental.rs"), supplemental_rs(&dir)).unwrap();
}
