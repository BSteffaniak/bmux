//! `Intl.DateTimeFormat`.
//!
//! The Gregorian calendar: components and date / time styles, skeleton matching against CLDR's available formats, hour cycles, flexible day periods,
//! `formatToParts`, `formatRange` and `formatRangeToParts`.
//!
//! Time zones: offset zones (`+05:30`), `UTC` and `Etc/GMT±N` always, and every IANA zone
//! with the `intl-tzdb` feature (see [`super::tz`]); the default is the host's zone.

use super::{IntlKind, KeySpec, coerce_options, data, plain_object, sv};
use crate::builtins::arg;
use crate::object::NativeImpl;
use crate::runtime::Runtime;
use crate::value::{Gc, JsResult, Value};

const MS_PER_DAY: f64 = 86_400_000.0;

/// The component options in table order.
const COMPONENTS: &[(&str, &[&str])] = &[
    ("weekday", &["narrow", "short", "long"]),
    ("era", &["narrow", "short", "long"]),
    ("year", &["2-digit", "numeric"]),
    ("month", &["2-digit", "numeric", "narrow", "short", "long"]),
    ("day", &["2-digit", "numeric"]),
    ("dayPeriod", &["narrow", "short", "long"]),
    ("hour", &["2-digit", "numeric"]),
    ("minute", &["2-digit", "numeric"]),
    ("second", &["2-digit", "numeric"]),
    ("fractionalSecondDigits", &[]),
    (
        "timeZoneName",
        &[
            "short",
            "long",
            "shortOffset",
            "longOffset",
            "shortGeneric",
            "longGeneric",
        ],
    ),
];

/// `Intl.DateTimeFormat` internal slots.
#[derive(Debug, Clone)]
pub struct DateTimeFormat {
    locale: String,
    data_locale: String,
    calendar: String,
    numbering_system: String,
    time_zone: String,
    /// The zone.
    zone: super::tz::Zone,
    hour_cycle: Option<&'static str>,
    date_style: Option<String>,
    time_style: Option<String>,
    /// Resolved component values (table order), when no style is used.
    components: Vec<(&'static str, String)>,
    pattern: String,
}

fn intern(v: &str, values: &[&'static str]) -> &'static str {
    values.iter().copied().find(|x| *x == v).unwrap_or("")
}

/// Parses an offset time zone (`+05`, `-0530`, `+05:30`): minutes.
fn parse_offset(s: &str) -> Option<i32> {
    let b = s.as_bytes();
    let sign = match b.first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let rest = &s[1..];
    let digits: String = rest.chars().filter(|c| *c != ':').collect();
    if !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let colon = rest.contains(':');
    let (h, m) = match digits.len() {
        2 if !colon => (&digits[..2], "0"),
        4 if !colon || rest.len() == 5 && rest.as_bytes()[2] == b':' => {
            (&digits[..2], &digits[2..])
        }
        _ => return None,
    };
    let (h, m): (i32, i32) = (h.parse().ok()?, m.parse().ok()?);
    if h > 23 || m > 59 {
        return None;
    }
    Some(sign * (h * 60 + m))
}

fn format_offset(minutes: i32) -> String {
    let sign = if minutes < 0 { '-' } else { '+' };
    let a = minutes.unsigned_abs();
    format!("{sign}{:02}:{:02}", a / 60, a % 60)
}

/// Year, month (0-based), day, weekday (0 = Sunday), hour, minute, second, millisecond.
struct Fields {
    year: i64,
    month: usize,
    day: u32,
    weekday: usize,
    hour: u32,
    minute: u32,
    second: u32,
    ms: u32,
}

fn civil_from_days(z: f64) -> (f64, usize, f64) {
    let z = z + 719_468.0;
    let era = (z / 146_097.0).floor();
    let doe = era.mul_add(-146_097.0, z);
    let yoe = ((doe - (doe / 1460.0).floor() + (doe / 36524.0).floor()
        - (doe / 146_096.0).floor())
        / 365.0)
        .floor();
    let y = era.mul_add(400.0, yoe);
    let doy = doe - (365.0f64.mul_add(yoe, (yoe / 4.0).floor()) - (yoe / 100.0).floor());
    let mp = (5.0f64.mul_add(doy, 2.0) / 153.0).floor();
    let d = doy - (153.0f64.mul_add(mp, 2.0) / 5.0).floor() + 1.0;
    let m = if mp < 10.0 { mp + 3.0 } else { mp - 9.0 };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 1..=12.
    (if m <= 2.0 { y + 1.0 } else { y }, (m - 1.0) as usize, d)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Bounded by the modulo.
fn fields(t: f64) -> Fields {
    let days = (t / MS_PER_DAY).floor();
    let ms_in_day = days.mul_add(-MS_PER_DAY, t);
    let (year, month, day) = civil_from_days(days);
    let weekday = (days + 4.0).rem_euclid(7.0) as usize;
    let msd = ms_in_day as u32;
    Fields {
        year: year as i64,
        month,
        day: day as u32,
        weekday,
        hour: msd / 3_600_000,
        minute: msd / 60_000 % 60,
        second: msd / 1000 % 60,
        ms: msd % 1000,
    }
}

/// A pattern token: a field (letter, count) or literal text.
enum Token {
    Field(char, usize),
    Literal(String),
}

fn tokens(pattern: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    let mut lit = String::new();
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            if chars.get(i + 1) == Some(&'\'') {
                lit.push('\'');
                i += 2;
                continue;
            }
            i += 1;
            while i < chars.len() && chars[i] != '\'' {
                lit.push(chars[i]);
                i += 1;
            }
            i += 1;
            continue;
        }
        if c.is_ascii_alphabetic() {
            if !lit.is_empty() {
                out.push(Token::Literal(std::mem::take(&mut lit)));
            }
            let start = i;
            while i < chars.len() && chars[i] == c {
                i += 1;
            }
            out.push(Token::Field(c, i - start));
            continue;
        }
        lit.push(c);
        i += 1;
    }
    if !lit.is_empty() {
        out.push(Token::Literal(lit));
    }
    out
}

/// The field type of a pattern / skeleton letter.
const fn field_type(c: char) -> char {
    match c {
        'c' | 'e' => 'E',
        'L' => 'M',
        'H' | 'K' | 'k' => 'h',
        'a' => 'a',
        'O' | 'v' | 'V' | 'Z' | 'X' | 'x' => 'z',
        other => other,
    }
}

/// The skeleton letters for the requested components.
fn skeleton(components: &[(&'static str, String)], hc: &str) -> Vec<(char, usize)> {
    let mut out = Vec::new();
    for (k, v) in components {
        let entry = match (*k, v.as_str()) {
            ("weekday", "narrow") => ('E', 5),
            ("weekday", "short") => ('E', 3),
            ("weekday", _) => ('E', 4),
            ("era", "narrow") => ('G', 5),
            ("era", "short") => ('G', 1),
            ("era", _) => ('G', 4),
            ("year", "2-digit") => ('y', 2),
            ("year", _) => ('y', 1),
            ("month", "2-digit") => ('M', 2),
            ("month", "numeric") => ('M', 1),
            ("month", "narrow") => ('M', 5),
            ("month", "short") => ('M', 3),
            ("month", _) => ('M', 4),
            ("day", "2-digit") => ('d', 2),
            ("day", _) => ('d', 1),
            ("dayPeriod", "narrow") => ('B', 5),
            ("dayPeriod", "short") => ('B', 1),
            ("dayPeriod", _) => ('B', 4),
            ("hour", v) => (hour_char(hc), if v == "2-digit" { 2 } else { 1 }),
            ("minute", v) => ('m', if v == "2-digit" { 2 } else { 1 }),
            ("second", v) => ('s', if v == "2-digit" { 2 } else { 1 }),
            ("fractionalSecondDigits", v) => ('S', v.parse().unwrap_or(1)),
            ("timeZoneName", "short") => ('z', 1),
            ("timeZoneName", "long") => ('z', 4),
            ("timeZoneName", "shortOffset") => ('O', 1),
            ("timeZoneName", "longOffset") => ('O', 4),
            ("timeZoneName", "shortGeneric") => ('v', 1),
            ("timeZoneName", _) => ('v', 4),
            _ => continue,
        };
        out.push(entry);
    }
    out
}

const fn hour_char(hc: &str) -> char {
    match hc.as_bytes() {
        b"h11" => 'K',
        b"h23" => 'H',
        b"h24" => 'k',
        _ => 'h',
    }
}

const fn is_text(c: char, n: usize) -> bool {
    matches!(field_type(c), 'M') && n >= 3 || matches!(field_type(c), 'E' | 'G' | 'B' | 'a' | 'z')
}

/// The best available pattern whose fields are exactly `want` (by type): its pattern.
fn match_skeleton(d: &data::DateData, want: &[(char, usize)]) -> Option<&'static str> {
    let types: Vec<char> = want.iter().map(|(c, _)| field_type(*c)).collect();
    let mut best: Option<(i32, &'static str)> = None;
    for (sk, pat) in d.skeletons {
        if sk.contains("ddd") {
            continue;
        }
        let toks: Vec<(char, usize)> = tokens(sk)
            .into_iter()
            .filter_map(|t| match t {
                Token::Field(c, n) => Some((c, n)),
                Token::Literal(_) => None,
            })
            .collect();
        let mut st: Vec<char> = toks.iter().map(|(c, _)| field_type(*c)).collect();
        let mut wt = types.clone();
        st.sort_unstable();
        wt.sort_unstable();
        if st != wt {
            continue;
        }
        let mut dist = 0;
        for (c, n) in want {
            let Some((sc, sn)) = toks.iter().find(|(x, _)| field_type(*x) == field_type(*c)) else {
                continue;
            };
            if field_type(*c) == 'h' && sc != c {
                dist += 100;
            }
            if is_text(*c, *n) != is_text(*sc, *sn) {
                dist += 50;
            }
            dist += (i32::try_from(*n).unwrap_or(0) - i32::try_from(*sn).unwrap_or(0)).abs();
        }
        if best.is_none_or(|(b, _)| dist < b) {
            best = Some((dist, pat));
        }
    }
    best.map(|b| b.1)
}

/// Rewrites a pattern's field widths and hour letter to the requested ones.
fn adjust(pattern: &str, want: &[(char, usize)]) -> String {
    let mut out = String::new();
    for t in tokens(pattern) {
        match t {
            Token::Literal(s) => {
                if s.chars().any(|c| c.is_ascii_alphabetic() || c == '\'') {
                    out.push('\'');
                    out.push_str(&s.replace('\'', "''"));
                    out.push('\'');
                } else {
                    out.push_str(&s);
                }
            }
            Token::Field(c, n) => {
                let ty = field_type(c);
                let (c2, n2) = match want.iter().find(|(w, _)| field_type(*w) == ty) {
                    Some(&(w, wn)) => match ty {
                        'M' => (
                            c,
                            if wn <= 2 && n <= 2 {
                                wn.max(n.min(wn))
                            } else {
                                wn
                            },
                        ),
                        'E' | 'd' | 'y' => (c, wn),
                        'h' => (w, if wn == 2 { 2 } else { n }),
                        'm' | 's' => (c, n.max(wn)),
                        _ => (w, wn),
                    },
                    None => (c, n),
                };
                for _ in 0..n2 {
                    out.push(c2);
                }
            }
        }
    }
    out
}

/// Builds the pattern for components.
#[allow(clippy::option_if_let_else, clippy::single_match_else)] // Skeleton, else the parts.
fn build_pattern(d: &data::DateData, components: &[(&'static str, String)], hc: &str) -> String {
    let want = skeleton(components, hc);
    let frac = want.iter().find(|(c, _)| *c == 'S').map(|x| x.1);
    let want: Vec<(char, usize)> = want.into_iter().filter(|(c, _)| *c != 'S').collect();
    let mut pattern = if let Some(p) = match_skeleton(d, &want) {
        adjust(p, &want)
    } else {
        let is_date = |c: char| matches!(field_type(c), 'G' | 'y' | 'M' | 'E' | 'd');
        let date: Vec<(char, usize)> = want.iter().copied().filter(|(c, _)| is_date(*c)).collect();
        let mut time: Vec<(char, usize)> =
            want.iter().copied().filter(|(c, _)| !is_date(*c)).collect();
        let zone: Vec<(char, usize)> = time
            .iter()
            .copied()
            .filter(|(c, _)| field_type(*c) == 'z')
            .collect();
        let part = |w: &[(char, usize)]| -> String {
            if w.is_empty() {
                return String::new();
            }
            match match_skeleton(d, w) {
                Some(p) => adjust(p, w),
                None => {
                    // Field by field, joined by spaces.
                    let mut s = String::new();
                    for (c, n) in w {
                        if !s.is_empty() {
                            s.push(' ');
                        }
                        for _ in 0..*n {
                            s.push(*c);
                        }
                    }
                    s
                }
            }
        };
        let mut tp = part(&time);
        if tp.is_empty() || (!zone.is_empty() && match_skeleton(d, &time).is_none()) {
            time.retain(|(c, _)| field_type(*c) != 'z');
            tp = part(&time);
            let zp: String = zone.iter().map(|(c, n)| c.to_string().repeat(*n)).collect();
            if !zp.is_empty() {
                tp = if tp.is_empty() {
                    zp
                } else {
                    format!("{tp} {zp}")
                };
            }
        }
        let dp = part(&date);
        match (dp.is_empty(), tp.is_empty()) {
            (true, _) => tp,
            (_, true) => dp,
            _ => {
                let month = date
                    .iter()
                    .find(|(c, _)| field_type(*c) == 'M')
                    .map_or(0, |x| x.1);
                let idx = if month >= 4 && date.iter().any(|(c, _)| field_type(*c) == 'E') {
                    0
                } else if month >= 4 {
                    1
                } else if month == 3 {
                    2
                } else {
                    3
                };
                d.date_time[idx].replace("{1}", &dp).replace("{0}", &tp)
            }
        }
    };
    if let Some(n) = frac {
        let s = "S".repeat(n);
        if let Some(i) = pattern.rfind('s') {
            pattern.insert_str(i + 1, &format!(".{s}"));
        } else {
            pattern.push_str(&s);
        }
    }
    pattern
}

/// Replaces the hour letter (and removes or adds the day period) for an hour cycle.
fn apply_hour_cycle(pattern: &str, hc: &str) -> String {
    let h = hour_char(hc);
    let twelve = matches!(h, 'h' | 'K');
    let mut out = String::new();
    let mut had_period = false;
    for t in tokens(pattern) {
        match t {
            Token::Field(c, n) if field_type(c) == 'h' => out.push_str(&h.to_string().repeat(n)),
            Token::Field('a', n) => {
                had_period = true;
                if twelve {
                    out.push_str(&"a".repeat(n));
                } else {
                    // Drop the space before the removed day period.
                    let t = out.trim_end_matches([' ', '\u{202f}', '\u{a0}']).len();
                    out.truncate(t);
                }
            }
            Token::Field('B', n) => {
                had_period = true;
                out.push_str(&"B".repeat(n));
            }
            Token::Field(c, n) => out.push_str(&c.to_string().repeat(n)),
            Token::Literal(s) => {
                if s.chars().any(|c| c.is_ascii_alphabetic() || c == '\'') {
                    out.push('\'');
                    out.push_str(&s.replace('\'', "''"));
                    out.push('\'');
                } else {
                    out.push_str(&s);
                }
            }
        }
    }
    let trimmed = out
        .trim_end_matches([' ', '\u{202f}', '\u{a0}'])
        .to_string();
    let has_hour = tokens(&trimmed)
        .iter()
        .any(|t| matches!(t, Token::Field(c, _) if field_type(*c) == 'h'));
    if twelve && !had_period && has_hour {
        // Insert the day period after the last time field.
        let mut s = trimmed;
        s.push('\u{202f}');
        s.push('a');
        return s;
    }
    trimmed
}

impl DateTimeFormat {
    fn data(&self) -> &'static data::LocaleData {
        super::locale_data(&self.data_locale)
    }

    /// The zone's offset (minutes) and abbreviation at instant `t` (ms).
    fn offset_at(&self, t: f64) -> (i32, &'static str) {
        #[allow(clippy::cast_possible_truncation)] // Valid time values fit in i64 seconds.
        let (secs, _, abbr) = self.zone.offset_at((t / 1000.0).floor() as i64);
        (secs.div_euclid(60), abbr)
    }

    fn digits(&self, s: &str) -> String {
        if self.numbering_system == "latn" {
            return s.to_string();
        }
        let Some(map) = super::numbering_digits(&self.numbering_system) else {
            return s.to_string();
        };
        let table: Vec<char> = map.chars().collect();
        s.chars()
            .map(|c| {
                c.to_digit(10)
                    .and_then(|d| table.get(d as usize).copied())
                    .unwrap_or(c)
            })
            .collect()
    }

    fn zone_name(&self, offset: i32, abbr: &str, n: usize, kind: char) -> String {
        let d = &self.data().dates;
        let utc_like = matches!(
            self.time_zone.as_str(),
            "UTC"
                | "Etc/UTC"
                | "Etc/UCT"
                | "Etc/Universal"
                | "Etc/Zulu"
                | "Universal"
                | "Zulu"
                | "UCT"
        );
        if kind == 'z' && utc_like {
            return if n >= 4 {
                "Coordinated Universal Time".into()
            } else {
                "UTC".into()
            };
        }
        // The North American abbreviations English uses (CLDR's commonly used metazones).
        if n < 4
            && matches!(kind, 'z' | 'v')
            && self.data_locale.starts_with("en")
            && matches!(
                abbr,
                "EST"
                    | "EDT"
                    | "CST"
                    | "CDT"
                    | "MST"
                    | "MDT"
                    | "PST"
                    | "PDT"
                    | "AKST"
                    | "AKDT"
                    | "HST"
                    | "HDT"
            )
        {
            return if kind == 'v' {
                format!("{}T", &abbr[..abbr.len() - 2])
            } else {
                abbr.to_string()
            };
        }
        if offset == 0 {
            return if d.gmt_zero.is_empty() {
                d.gmt_format.replace("{0}", "")
            } else {
                d.gmt_zero.to_string()
            };
        }
        let sign = if offset < 0 { "-" } else { "+" };
        let a = offset.unsigned_abs();
        let body = if n >= 4 {
            format!("{sign}{:02}:{:02}", a / 60, a % 60)
        } else if a.is_multiple_of(60) {
            format!("{sign}{}", a / 60)
        } else {
            format!("{sign}{}:{:02}", a / 60, a % 60)
        };
        d.gmt_format.replace("{0}", &body)
    }

    fn day_period(&self, hour: u32, minute: u32, width: usize) -> String {
        let d = &self.data().dates;
        let idx = match width {
            4 => 0,
            5 => 2,
            _ => 1,
        };
        let h = u8::try_from(hour).unwrap_or(0);
        let rules = d.day_period_rules;
        let key = rules
            .iter()
            .find(|(k, a, b)| a == b && *a == h && minute == 0 && *k != "midnight")
            .or_else(|| {
                rules.iter().find(|(_, a, b)| {
                    a != b
                        && if a < b {
                            h >= *a && h < *b
                        } else {
                            h >= *a || h < *b
                        }
                })
            })
            .map(|r| r.0);
        if let Some(k) = key
            && let Some((_, names)) = d.day_periods.iter().find(|(x, _)| *x == k)
        {
            return names[idx].to_string();
        }
        d.am_pm[idx][usize::from(hour >= 12)].to_string()
    }

    /// `FormatDateTimePattern`: parts of `t` (a valid time value).
    #[must_use]
    pub fn partition_pattern(&self, t: f64) -> Vec<(String, String)> {
        self.partition_with(&self.pattern, t)
    }

    /// `FormatDateTimePattern` with an explicit pattern.
    #[allow(clippy::many_single_char_names, clippy::too_many_lines)] // One arm per field.
    fn partition_with(&self, pattern: &str, t: f64) -> Vec<(String, String)> {
        let (offset, abbr) = self.offset_at(t);
        let f = fields(f64::from(offset).mul_add(60_000.0, t));
        let d = &self.data().dates;
        let mut parts: Vec<(String, String)> = Vec::new();
        let pad = |v: u64, n: usize| format!("{v:0n$}");
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Years are bounded.
        let era_year = if f.year <= 0 {
            (1 - f.year).unsigned_abs()
        } else {
            f.year.unsigned_abs()
        };
        for tok in tokens(pattern) {
            let (ty, val) = match tok {
                Token::Literal(s) => ("literal", s),
                Token::Field(c, n) => match c {
                    'G' => (
                        "era",
                        d.eras[match n {
                            4 => 0,
                            5 => 2,
                            _ => 1,
                        }][usize::from(f.year > 0)]
                        .to_string(),
                    ),
                    'y' => (
                        "year",
                        self.digits(&if n == 2 {
                            pad(era_year % 100, 2)
                        } else {
                            pad(era_year, n)
                        }),
                    ),
                    'M' | 'L' => {
                        let ctx = usize::from(c == 'L');
                        let v = match n {
                            1 | 2 => self.digits(&pad(f.month as u64 + 1, n)),
                            3 => d.months[ctx][1][f.month].to_string(),
                            4 => d.months[ctx][0][f.month].to_string(),
                            _ => d.months[ctx][2][f.month].to_string(),
                        };
                        ("month", v)
                    }
                    'd' => {
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        // 1..=31.
                        let day = u64::from(f.day);
                        ("day", self.digits(&pad(day, n)))
                    }
                    'E' | 'c' | 'e' => {
                        let ctx = usize::from(c != 'E');
                        let w = match n {
                            4 => 0,
                            5 => 2,
                            _ => 1,
                        };
                        ("weekday", d.days[ctx][w][f.weekday].to_string())
                    }
                    'a' => (
                        "dayPeriod",
                        d.am_pm[match n {
                            4 => 0,
                            5 => 2,
                            _ => 1,
                        }][usize::from(f.hour >= 12)]
                        .to_string(),
                    ),
                    'B' => ("dayPeriod", self.day_period(f.hour, f.minute, n)),
                    'h' => (
                        "hour",
                        self.digits(&pad(
                            u64::from(if f.hour.is_multiple_of(12) {
                                12
                            } else {
                                f.hour % 12
                            }),
                            n,
                        )),
                    ),
                    'K' => ("hour", self.digits(&pad(u64::from(f.hour % 12), n))),
                    'H' => ("hour", self.digits(&pad(u64::from(f.hour), n))),
                    'k' => (
                        "hour",
                        self.digits(&pad(u64::from(if f.hour == 0 { 24 } else { f.hour }), n)),
                    ),
                    'm' => ("minute", self.digits(&pad(u64::from(f.minute), n))),
                    's' => ("second", self.digits(&pad(u64::from(f.second), n))),
                    'S' => {
                        let s = format!("{:03}", f.ms);
                        ("fractionalSecond", self.digits(&s[..n.min(3)]))
                    }
                    'z' | 'O' | 'v' | 'V' => ("timeZoneName", self.zone_name(offset, abbr, n, c)),
                    other => ("literal", other.to_string().repeat(n)),
                },
            };
            if ty == "literal"
                && let Some(last) = parts.last_mut().filter(|p| p.0 == "literal")
            {
                last.1.push_str(&val);
                continue;
            }
            parts.push((ty.to_string(), val));
        }
        parts
    }

    /// `InitializeDateTimeFormat` / `CreateDateTimeFormat`.
    ///
    /// # Errors
    ///
    /// * Invalid locales or options.
    #[allow(clippy::too_many_lines)] // The spec's steps in order.
    pub(crate) fn new(
        rt: &mut Runtime,
        locales: &Value,
        options: &Value,
        required: &str,
        defaults: &str,
    ) -> JsResult<Self> {
        let requested = super::canonicalize_locale_list(rt, locales)?;
        let options = coerce_options(rt, options)?;
        super::locale_matcher(rt, options)?;
        let calendar = super::extension_value_option(rt, options, "calendar")?;
        let nu = super::extension_value_option(rt, options, "numberingSystem")?;
        let hour12 = super::bool_option(rt, options, "hour12")?;
        let hc_opt = super::string_option(rt, options, "hourCycle", &["h11", "h12", "h23", "h24"])?
            .filter(|_| hour12.is_none());
        let r = super::resolve_locale(
            &requested,
            &[
                KeySpec {
                    key: "ca",
                    supported: &|_, v| super::CALENDARS.contains(&v),
                    default: "gregory".into(),
                    option: calendar,
                },
                KeySpec {
                    key: "hc",
                    supported: &|_, v| matches!(v, "h11" | "h12" | "h23" | "h24"),
                    default: String::new(),
                    // With `hour12`, `hourCycle` is null: neither it nor `-u-hc-` decides.
                    option: if hour12.is_some() {
                        Some(super::NULL_OPTION.into())
                    } else {
                        hc_opt
                    },
                },
                KeySpec {
                    key: "nu",
                    supported: &super::number_format::supported_nu,
                    default: "latn".into(),
                    option: nu,
                },
            ],
        );
        let k = rt.atoms.key_str("timeZone");
        let tzv = rt.get(options, k)?;
        let (time_zone, zone) = if tzv.is_undefined() {
            rt.default_time_zone()
        } else {
            let s = rt.to_string(&tzv)?.to_rust_string(&rt.heap);
            if let Some(m) = parse_offset(&s) {
                (format_offset(m), super::tz::Zone::Fixed(m * 60))
            } else if let Some(z) = super::tz::lookup(&s) {
                z
            } else {
                return rt.range_error(&format!("Invalid time zone specified: {s}"));
            }
        };
        let mut components: Vec<(&'static str, String)> = Vec::new();
        for (name, values) in COMPONENTS {
            let v = if *name == "fractionalSecondDigits" {
                super::number_option(rt, options, name, 1.0, 3.0)?.map(|n| n.to_string())
            } else {
                super::string_option(rt, options, name, values)?
            };
            if let Some(v) = v {
                components.push((name, v));
            }
        }
        super::string_option(rt, options, "formatMatcher", &["basic", "best fit"])?;
        let date_style = super::string_option(
            rt,
            options,
            "dateStyle",
            &["full", "long", "medium", "short"],
        )?;
        let time_style = super::string_option(
            rt,
            options,
            "timeStyle",
            &["full", "long", "medium", "short"],
        )?;
        let data = super::locale_data(&r.data_locale);
        // The locale's hour cycle: from its short time pattern.
        let locale_hc = if data.dates.time[3].contains('H') {
            "h23"
        } else {
            "h12"
        };
        let hc12 = if data.dates.time[3].contains('K') {
            "h11"
        } else {
            "h12"
        };
        let hc = match (hour12, r.key("hc").filter(|v| !v.is_empty())) {
            (Some(true), _) => hc12,
            (Some(false), _) => "h23",
            (None, Some(v)) => intern(v, &["h11", "h12", "h23", "h24"]),
            (None, None) => locale_hc,
        };
        let pattern = if date_style.is_some() || time_style.is_some() {
            if !components.is_empty() {
                return rt.type_error(
                    "dateStyle and timeStyle can't be combined with other date/time options",
                );
            }
            if required == "date" && time_style.is_some() {
                return rt.type_error("timeStyle is not allowed for a date-only format");
            }
            if required == "time" && date_style.is_some() {
                return rt.type_error("dateStyle is not allowed for a time-only format");
            }
            let idx = |s: &str| match s {
                "full" => 0,
                "long" => 1,
                "medium" => 2,
                _ => 3,
            };
            let dp = date_style
                .as_deref()
                .map(|s| data.dates.date[idx(s)].to_string());
            let tp = time_style
                .as_deref()
                .map(|s| apply_hour_cycle(data.dates.time[idx(s)], hc));
            match (dp, tp) {
                (Some(d), Some(t)) => data.dates.date_time
                    [idx(date_style.as_deref().unwrap_or("short"))]
                .replace("{1}", &d)
                .replace("{0}", &t),
                (Some(d), None) => d,
                (None, Some(t)) => t,
                (None, None) => String::new(),
            }
        } else {
            let has = |names: &[&str]| components.iter().any(|(k, _)| names.contains(k));
            let date_set =
                matches!(required, "date" | "any") && has(&["weekday", "year", "month", "day"]);
            let time_set = matches!(required, "time" | "any")
                && has(&[
                    "dayPeriod",
                    "hour",
                    "minute",
                    "second",
                    "fractionalSecondDigits",
                ]);
            let need = !date_set && !time_set;
            if need && matches!(defaults, "date" | "all") {
                for k in ["year", "month", "day"] {
                    components.push((k, "numeric".into()));
                }
            }
            if need && matches!(defaults, "time" | "all") {
                for k in ["hour", "minute", "second"] {
                    components.push((k, "numeric".into()));
                }
            }
            components.sort_by_key(|(k, _)| COMPONENTS.iter().position(|(n, _)| n == k));
            let built = build_pattern(&data.dates, &components, hc);
            if components.iter().any(|(k, _)| *k == "hour") {
                apply_hour_cycle(&built, hc)
            } else {
                built
            }
        };
        let has_hour = tokens(&pattern)
            .iter()
            .any(|t| matches!(t, Token::Field(c, _) if field_type(*c) == 'h'));
        Ok(Self {
            locale: r.locale.clone(),
            data_locale: r.data_locale.clone(),
            calendar: r.key("ca").unwrap_or("gregory").to_string(),
            numbering_system: r.key("nu").unwrap_or("latn").to_string(),
            time_zone,
            zone,
            hour_cycle: has_hour.then_some(hc),
            date_style,
            time_style,
            components,
            pattern,
        })
    }

    /// `FormatDateTime` of a time value; `RangeError` on an invalid one.
    fn format(&self, rt: &mut Runtime, t: f64) -> JsResult<String> {
        Ok(self.parts(rt, t)?.into_iter().map(|p| p.1).collect())
    }

    fn parts(&self, rt: &mut Runtime, t: f64) -> JsResult<Vec<(String, String)>> {
        let t = time_clip(t);
        if t.is_nan() {
            return rt.range_error("Invalid time value");
        }
        Ok(self.partition_pattern(t))
    }
}

fn time_clip(t: f64) -> f64 {
    if !t.is_finite() || t.abs() > 8.64e15 {
        f64::NAN
    } else {
        t.trunc() + 0.0
    }
}

pub(super) fn install(rt: &mut Runtime, intl: Gc) {
    let (_, proto) = super::make_service(rt, intl, "DateTimeFormat", 0, ctor);
    rt.intrinsics.intl_date_time_format_prototype = proto;
    let k = rt.atoms.key_str("format");
    crate::builtins::getter(rt, proto, k, "format", format_getter);
    rt.define_method(proto, "formatToParts", 1, format_to_parts);
    rt.define_method(proto, "formatRange", 2, format_range);
    rt.define_method(proto, "formatRangeToParts", 2, format_range_to_parts);
    rt.define_method(proto, "resolvedOptions", 0, resolved_options);
}

fn ctor(rt: &mut Runtime, this: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    let called = nt.is_none();
    let dtf = DateTimeFormat::new(rt, &arg(args, 0), &arg(args, 1), "any", "date")?;
    let p = rt.intrinsics.intl_date_time_format_prototype;
    let nt = nt
        .cloned()
        .or_else(|| rt.current_callee().map(Value::Object));
    let g = super::new_service(rt, nt.as_ref(), p, IntlKind::DateTimeFormat(Box::new(dtf)))?;
    if called {
        return super::chain_legacy(rt, this, p, g);
    }
    Ok(Value::Object(g))
}

fn this_dtf(rt: &mut Runtime, this: &Value, what: &str) -> JsResult<(Gc, DateTimeFormat)> {
    let p = rt.intrinsics.intl_date_time_format_prototype;
    let this = super::unwrap_legacy(rt, this, p)?;
    super::this_slots(rt, &this, what, |k| match k {
        IntlKind::DateTimeFormat(d) => Some(*d),
        _ => None,
    })
}

fn date_value(rt: &mut Runtime, v: &Value) -> JsResult<f64> {
    if v.is_undefined() {
        return Ok((rt.clock)());
    }
    rt.to_number(v)
}

fn format_getter(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (g, _) = this_dtf(rt, this, "get Intl.DateTimeFormat.prototype.format")?;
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
    let (_, dtf) = this_dtf(rt, &target, "format")?;
    let t = date_value(rt, &arg(args, 0))?;
    let text = dtf.format(rt, t)?;
    Ok(sv(rt, &text))
}

fn format_to_parts(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (_, dtf) = this_dtf(rt, this, "Intl.DateTimeFormat.prototype.formatToParts")?;
    let t = date_value(rt, &arg(args, 0))?;
    let parts = dtf.parts(rt, t)?;
    super::parts_array(rt, &parts, None)
}

/// A pattern string from tokens (literals quoted when needed).
fn pattern_of(toks: &[Token]) -> String {
    let mut out = String::new();
    for t in toks {
        match t {
            Token::Field(c, n) => out.push_str(&c.to_string().repeat(*n)),
            Token::Literal(s) => {
                if s.chars().any(|c| c.is_ascii_alphabetic() || c == '\'') {
                    out.push('\'');
                    out.push_str(&s.replace('\'', "''"));
                    out.push('\'');
                } else {
                    out.push_str(s);
                }
            }
        }
    }
    out
}

impl DateTimeFormat {
    /// The greatest calendar field (pattern letter type) in which `x` and `y` differ, among
    /// the fields the pattern shows; `None` when they format the same.
    fn greatest_difference(&self, x: f64, y: f64) -> Option<char> {
        let types: Vec<char> = tokens(&self.pattern)
            .iter()
            .filter_map(|t| match t {
                Token::Field(c, _) => Some(field_type(*c)),
                Token::Literal(_) => None,
            })
            .collect();
        let (ox, _) = self.offset_at(x);
        let (oy, _) = self.offset_at(y);
        let a = fields(f64::from(ox).mul_add(60_000.0, x));
        let b = fields(f64::from(oy).mul_add(60_000.0, y));
        let shown = |c: char| types.contains(&c);
        let checks: [(char, bool); 8] = [
            ('G', (a.year > 0) != (b.year > 0)),
            ('y', a.year != b.year),
            ('M', a.month != b.month),
            ('d', a.day != b.day),
            ('a', (a.hour >= 12) != (b.hour >= 12)),
            ('h', a.hour != b.hour),
            ('m', a.minute != b.minute),
            ('s', a.second != b.second),
        ];
        let date_shown = types
            .iter()
            .any(|c| matches!(c, 'y' | 'M' | 'd' | 'E' | 'G'));
        for (c, differs) in checks {
            if !differs {
                continue;
            }
            // A field above what the pattern shows still differs (a later day with only times).
            let visible = shown(c)
                || (c == 'a' && shown('h'))
                || (matches!(c, 'G' | 'y' | 'M' | 'd') && !date_shown && shown('h'));
            if visible {
                return Some(c);
            }
        }
        if types.contains(&'S') && a.ms != b.ms {
            return Some('s');
        }
        None
    }

    /// The interval pattern for a greatest difference, adjusted like the format's pattern.
    fn interval_pattern(&self, diff: char) -> Option<String> {
        let d = &self.data().dates;
        let toks = tokens(&self.pattern);
        let want: Vec<(char, usize)> = toks
            .iter()
            .filter_map(|t| match t {
                Token::Field(c, n) if *c != 'a' => Some((*c, *n)),
                _ => None,
            })
            .collect();
        let mut types: Vec<char> = want.iter().map(|(c, _)| field_type(*c)).collect();
        types.sort_unstable();
        let twelve = want.iter().any(|(c, _)| matches!(c, 'h' | 'K'));
        let entry = d
            .intervals
            .iter()
            .filter(|(sk, _)| {
                let mut st: Vec<char> = sk.chars().filter(|c| *c != 'a').map(field_type).collect();
                st.sort_unstable();
                st.dedup();
                let mut tt = types.clone();
                tt.dedup();
                let hour_ok = !sk.contains(['h', 'H']) || (sk.contains('h') == twelve);
                st == tt && hour_ok
            })
            .min_by_key(|(sk, _)| {
                // Prefer the same text / numeric widths (MMM over M for a short month).
                let toks: Vec<(char, usize)> = tokens(sk)
                    .into_iter()
                    .filter_map(|t| match t {
                        Token::Field(c, n) => Some((c, n)),
                        Token::Literal(_) => None,
                    })
                    .collect();
                want.iter()
                    .map(|(c, n)| {
                        toks.iter()
                            .find(|(x, _)| field_type(*x) == field_type(*c))
                            .map_or(0, |(sc, sn)| {
                                let text = usize::from(is_text(*c, *n) != is_text(*sc, *sn)) * 50;
                                text + n.abs_diff(*sn)
                            })
                    })
                    .sum::<usize>()
            })?;
        let key = match diff {
            'h' | 'a' if !twelve => "H",
            'h' => "h",
            'a' => "a",
            'G' => "G",
            'y' => "y",
            'M' => "M",
            'd' => "d",
            'm' => "m",
            _ => return None,
        };
        let pat = entry.1.iter().find(|(f, _)| *f == key).map(|(_, p)| *p)?;
        let adjusted = adjust(pat, &want);
        Some(if self.hour_cycle.is_some() {
            apply_hour_cycle(&adjusted, self.hour_cycle.unwrap_or("h12"))
        } else {
            adjusted
        })
    }

    /// `PartitionDateTimeRangePattern`.
    #[allow(clippy::too_many_lines)] // The interval split and the fallback.
    fn range(&self, x: f64, y: f64) -> Vec<(String, String, &'static str)> {
        let Some(diff) = self.greatest_difference(x, y) else {
            return self
                .partition_pattern(x)
                .into_iter()
                .map(|(t, v)| (t, v, "shared"))
                .collect();
        };
        if let Some(pat) = self.interval_pattern(diff) {
            let toks = tokens(&pat);
            let mut seen: Vec<char> = Vec::new();
            let mut split = toks.len();
            for (i, t) in toks.iter().enumerate() {
                if let Token::Field(c, _) = t {
                    let ty = field_type(*c);
                    if seen.contains(&ty) {
                        split = i;
                        break;
                    }
                    seen.push(ty);
                }
            }
            if split < toks.len() {
                let first = self.partition_with(&pattern_of(&toks[..split]), x);
                let second = self.partition_with(&pattern_of(&toks[split..]), y);
                let first_types: Vec<String> = first
                    .iter()
                    .filter(|p| p.0 != "literal")
                    .map(|p| p.0.clone())
                    .collect();
                let second_types: Vec<String> = second
                    .iter()
                    .filter(|p| p.0 != "literal")
                    .map(|p| p.0.clone())
                    .collect();
                let mut out: Vec<(String, String, &'static str)> = Vec::new();
                let n = first.len();
                // Fields only one half shows are shared, with the literals that join them to
                // the rest; the separator ending the first half is shared.
                for (i, (t, v)) in first.into_iter().enumerate() {
                    let src = if i + 1 == n && t == "literal" {
                        "shared"
                    } else if t == "literal" {
                        if out.last().is_some_and(|p| p.2 == "shared") {
                            "shared"
                        } else {
                            "startRange"
                        }
                    } else if second_types.contains(&t) {
                        "startRange"
                    } else {
                        "shared"
                    };
                    out.push((t, v, src));
                }
                let mut tagged: Vec<(String, String, &'static str)> = second
                    .into_iter()
                    .map(|(t, v)| {
                        let src = if t != "literal" && !first_types.contains(&t) {
                            "shared"
                        } else {
                            "endRange"
                        };
                        (t, v, src)
                    })
                    .collect();
                // A literal before a shared field is shared.
                for i in (0..tagged.len().saturating_sub(1)).rev() {
                    if tagged[i].0 == "literal" && tagged[i + 1].2 == "shared" {
                        tagged[i].2 = "shared";
                    }
                }
                out.extend(tagged);
                return out;
            }
        }
        let d = &self.data().dates;
        let fallback = if d.interval_fallback.is_empty() {
            "{0} – {1}"
        } else {
            d.interval_fallback
        };
        let mut out = Vec::new();
        let mut rest = fallback;
        while let Some(i) = rest.find('{') {
            if i > 0 {
                out.push(("literal".to_string(), rest[..i].to_string(), "shared"));
            }
            let tail = &rest[i..];
            let (t, src) = if tail.starts_with("{0}") {
                (x, "startRange")
            } else {
                (y, "endRange")
            };
            out.extend(
                self.partition_pattern(t)
                    .into_iter()
                    .map(|(a, b)| (a, b, src)),
            );
            rest = &tail[3.min(tail.len())..];
        }
        if !rest.is_empty() {
            out.push(("literal".to_string(), rest.to_string(), "shared"));
        }
        out
    }
}

fn range_parts(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    what: &str,
) -> JsResult<Vec<(String, String, &'static str)>> {
    let (_, dtf) = this_dtf(rt, this, what)?;
    let (a, b) = (arg(args, 0), arg(args, 1));
    if a.is_undefined() || b.is_undefined() {
        return rt.type_error("startDate and endDate are required");
    }
    let x = time_clip(rt.to_number(&a)?);
    let y = time_clip(rt.to_number(&b)?);
    if x.is_nan() || y.is_nan() {
        return rt.range_error("Invalid time value");
    }
    Ok(dtf.range(x, y))
}

fn format_range(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let parts = range_parts(rt, this, args, "Intl.DateTimeFormat.prototype.formatRange")?;
    Ok(sv(rt, &parts.into_iter().map(|p| p.1).collect::<String>()))
}

fn format_range_to_parts(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let parts = range_parts(
        rt,
        this,
        args,
        "Intl.DateTimeFormat.prototype.formatRangeToParts",
    )?;
    let tv: Vec<(String, String)> = parts.iter().map(|p| (p.0.clone(), p.1.clone())).collect();
    let src: Vec<Option<String>> = parts.iter().map(|p| Some(p.2.to_string())).collect();
    super::parts_array(rt, &tv, Some(("source", &src)))
}

fn resolved_options(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (_, dtf) = this_dtf(rt, this, "Intl.DateTimeFormat.prototype.resolvedOptions")?;
    let mut f: Vec<(&str, Value)> = vec![
        ("locale", sv(rt, &dtf.locale)),
        ("calendar", sv(rt, &dtf.calendar)),
        ("numberingSystem", sv(rt, &dtf.numbering_system)),
        ("timeZone", sv(rt, &dtf.time_zone)),
    ];
    if let Some(hc) = dtf.hour_cycle {
        f.push(("hourCycle", sv(rt, hc)));
        f.push(("hour12", Value::Bool(matches!(hc, "h11" | "h12"))));
    }
    if dtf.date_style.is_none() && dtf.time_style.is_none() {
        for (k, v) in &dtf.components {
            let val = if *k == "fractionalSecondDigits" {
                Value::Number(v.parse().unwrap_or(1.0))
            } else {
                sv(rt, v)
            };
            f.push((k, val));
        }
    }
    if let Some(s) = &dtf.date_style {
        f.push(("dateStyle", sv(rt, s)));
    }
    if let Some(s) = &dtf.time_style {
        f.push(("timeStyle", sv(rt, s)));
    }
    plain_object(rt, f)
}
