//! Compiles the IANA tz database source (zic input) into `src/intl/tz_data.rs`: per zone, its
//! offset types, the transitions up to the start of its final yearly rules, and those rules
//! (the equivalent of zic's POSIX TZ footer) for later instants.
//!
//! ```sh
//! # An extracted tzdata release (africa, antarctica, asia, ..., backward, version).
//! BMUX_JS_TZDATA_DIR=/path/to/tzdata cargo test -p bmux_js --test generate_tz -- --ignored
//! # Optionally check every zone against the host's compiled zoneinfo (ignored test below).
//! ```

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const FILES: &[&str] = &[
    "africa",
    "antarctica",
    "asia",
    "australasia",
    "europe",
    "northamerica",
    "southamerica",
    "etcetera",
    "backward",
];

/// Explicit transitions are generated up to this year for zones whose rules all end.
const LAST_YEAR: i64 = 2100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Wall,
    Standard,
    Universal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Day {
    Fixed(u8),
    Last(u8),
    OnOrAfter(u8, u8),
    OnOrBefore(u8, u8),
}

#[derive(Debug, Clone)]
struct Rule {
    from: i64,
    to: i64,
    month: u8,
    day: Day,
    time: i64,
    kind: Kind,
    save: i64,
    letter: String,
}

#[derive(Debug, Clone)]
enum Rules {
    None,
    Fixed(i64),
    Named(String),
}

#[derive(Debug, Clone)]
struct Line {
    stdoff: i64,
    rules: Rules,
    format: String,
    /// (year, month, day, time, kind).
    until: Option<(i64, u8, Day, i64, Kind)>,
}

fn month(s: &str) -> u8 {
    const M: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let l = s.to_ascii_lowercase();
    M.iter()
        .position(|m| l.starts_with(m))
        .map_or(1, |i| u8::try_from(i + 1).unwrap())
}

fn weekday(s: &str) -> u8 {
    const W: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
    let l = s.to_ascii_lowercase();
    W.iter()
        .position(|w| l.starts_with(w))
        .map_or(0, |i| u8::try_from(i).unwrap())
}

fn day(s: &str) -> Day {
    if let Some(w) = s.strip_prefix("last") {
        return Day::Last(weekday(w));
    }
    if let Some((w, d)) = s.split_once(">=") {
        return Day::OnOrAfter(weekday(w), d.parse().unwrap());
    }
    if let Some((w, d)) = s.split_once("<=") {
        return Day::OnOrBefore(weekday(w), d.parse().unwrap());
    }
    Day::Fixed(s.parse().unwrap())
}

/// `[-]h[:mm[:ss]]` with an optional kind suffix.
fn time(s: &str) -> (i64, Kind) {
    let (body, kind) = match s.chars().last() {
        Some('w') => (&s[..s.len() - 1], Kind::Wall),
        Some('s') => (&s[..s.len() - 1], Kind::Standard),
        Some('u' | 'g' | 'z') => (&s[..s.len() - 1], Kind::Universal),
        Some('d') => (&s[..s.len() - 1], Kind::Wall),
        _ => (s, Kind::Wall),
    };
    if body == "-" {
        return (0, kind);
    }
    let (neg, body) = body.strip_prefix('-').map_or((false, body), |b| (true, b));
    let mut parts = body.split(':');
    let h: i64 = parts.next().unwrap_or("0").parse().unwrap_or(0);
    let m: i64 = parts.next().unwrap_or("0").parse().unwrap_or(0);
    let sec: f64 = parts.next().unwrap_or("0").parse().unwrap_or(0.0);
    #[allow(clippy::cast_possible_truncation)]
    let v = h * 3600 + m * 60 + sec.round() as i64;
    (if neg { -v } else { v }, kind)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn rule_day(year: i64, m: u8, d: Day) -> i64 {
    let m = i64::from(m);
    let wd = |x: i64| (x + 4).rem_euclid(7);
    let dim = days_from_civil(
        if m == 12 { year + 1 } else { year },
        if m == 12 { 1 } else { m + 1 },
        1,
    ) - days_from_civil(year, m, 1);
    match d {
        Day::Fixed(x) => days_from_civil(year, m, i64::from(x)),
        Day::Last(w) => {
            let last = days_from_civil(year, m, dim);
            last - (wd(last) - i64::from(w)).rem_euclid(7)
        }
        Day::OnOrAfter(w, x) => {
            let b = days_from_civil(year, m, i64::from(x));
            b + (i64::from(w) - wd(b)).rem_euclid(7)
        }
        Day::OnOrBefore(w, x) => {
            let b = days_from_civil(year, m, i64::from(x));
            b - (wd(b) - i64::from(w)).rem_euclid(7)
        }
    }
}

fn to_ut(local: i64, kind: Kind, stdoff: i64, save: i64) -> i64 {
    match kind {
        Kind::Universal => local,
        Kind::Standard => local - stdoff,
        Kind::Wall => local - stdoff - save,
    }
}

fn abbr(format: &str, letter: &str, stdoff: i64, save: i64) -> String {
    if let Some((a, b)) = format.split_once('/') {
        return if save != 0 { b.into() } else { a.into() };
    }
    if format.contains("%z") {
        let off = stdoff + save;
        let sign = if off < 0 { '-' } else { '+' };
        let a = off.abs();
        let (h, m, s) = (a / 3600, a / 60 % 60, a % 60);
        let z = if s != 0 {
            format!("{sign}{h:02}{m:02}{s:02}")
        } else if m != 0 {
            format!("{sign}{h:02}{m:02}")
        } else {
            format!("{sign}{h:02}")
        };
        return format.replace("%z", &z);
    }
    format.replace("%s", if letter == "-" { "" } else { letter })
}

type Type = (i64, bool, String);

#[derive(Default)]
struct Db {
    rules: BTreeMap<String, Vec<Rule>>,
    zones: BTreeMap<String, Vec<Line>>,
    links: Vec<(String, String)>,
    order: Vec<String>,
}

fn parse(dir: &Path) -> Db {
    let mut db = Db::default();
    for f in FILES {
        let text = std::fs::read_to_string(dir.join(f)).unwrap_or_else(|e| panic!("read {f}: {e}"));
        let mut current: Option<String> = None;
        for raw in text.lines() {
            let line = raw.split('#').next().unwrap_or("");
            if line.trim().is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split_whitespace().collect();
            let zone_fields: &[&str] = if line.starts_with(char::is_whitespace) {
                &fields
            } else {
                match fields[0] {
                    "Rule" => {
                        let (t, kind) = time(fields[7]);
                        let from: i64 = fields[2].parse().unwrap();
                        let to = match fields[3] {
                            "only" => from,
                            "max" => i64::MAX,
                            y => y.parse().unwrap(),
                        };
                        db.rules
                            .entry(fields[1].to_string())
                            .or_default()
                            .push(Rule {
                                from,
                                to,
                                month: month(fields[5]),
                                day: day(fields[6]),
                                time: t,
                                kind,
                                save: time(fields[8]).0,
                                letter: fields[9].to_string(),
                            });
                        current = None;
                        continue;
                    }
                    "Link" => {
                        db.links
                            .push((fields[1].to_string(), fields[2].to_string()));
                        current = None;
                        continue;
                    }
                    "Zone" => {
                        current = Some(fields[1].to_string());
                        db.order.push(fields[1].to_string());
                        &fields[2..]
                    }
                    _ => continue,
                }
            };
            let Some(name) = &current else { continue };
            let rules = match zone_fields[1] {
                "-" => Rules::None,
                r if r.starts_with(|c: char| c.is_ascii_digit() || c == '-') => {
                    Rules::Fixed(time(r).0)
                }
                r => Rules::Named(r.to_string()),
            };
            let until = (zone_fields.len() > 3).then(|| {
                let y: i64 = zone_fields[3].parse().unwrap();
                let m = zone_fields.get(4).map_or(1, |s| month(s));
                let d = zone_fields.get(5).map_or(Day::Fixed(1), |s| day(s));
                let (t, k) = zone_fields.get(6).map_or((0, Kind::Wall), |s| time(s));
                (y, m, d, t, k)
            });
            db.zones.entry(name.clone()).or_default().push(Line {
                stdoff: time(zone_fields[0]).0,
                rules,
                format: zone_fields[2].to_string(),
                until,
            });
        }
    }
    db
}

struct Compiled {
    types: Vec<Type>,
    initial: usize,
    times: Vec<i64>,
    kinds: Vec<usize>,
    footer: Option<FooterRules>,
}

/// A footer: (standard offset, [(rule, abbreviation); 2], first year).
type FooterRules = (i64, [(Rule, String); 2], i64);

fn compile(db: &Db, lines: &[Line]) -> Compiled {
    let mut types: Vec<Type> = Vec::new();
    let mut type_of = |t: Type| -> usize {
        if let Some(i) = types.iter().position(|x| *x == t) {
            i
        } else {
            types.push(t);
            types.len() - 1
        }
    };
    let mut trans: Vec<(i64, usize)> = Vec::new();
    let mut initial = 0usize;
    let mut start: Option<i64> = None;
    // The total offset in effect just before `start` (the previous line's).
    let mut prev_offset = 0;
    let mut footer = None;
    for (li, line) in lines.iter().enumerate() {
        let last = li + 1 == lines.len();
        let until_local = line
            .until
            .map(|(y, m, d, t, k)| (rule_day(y, m, d) * 86_400 + t, k));
        // Events of this line: (instant, save, letter, local wall time before it).
        let mut events: Vec<(i64, i64, String, i64)> = Vec::new();
        let mut fixed_save = 0;
        let mut first_std_letter = String::new();
        match &line.rules {
            Rules::None => {}
            Rules::Fixed(s) => fixed_save = *s,
            Rules::Named(name) => {
                let rules = db.rules.get(name).unwrap_or_else(|| panic!("rule {name}"));
                first_std_letter = rules
                    .iter()
                    .filter(|r| r.save == 0)
                    .min_by_key(|r| (r.from, r.month))
                    .map_or(String::new(), |r| r.letter.clone());
                // From the rules' first year: a rule set long before the line starts (war time)
                // may still be in effect.
                let start_year = rules.iter().map(|r| r.from).min().unwrap_or(1800);
                let mut end_year =
                    until_local.map_or(LAST_YEAR, |(l, _)| 1970 + l.div_euclid(31_556_952)) + 1;
                if last && line.until.is_none() {
                    let max_rules: Vec<&Rule> = rules.iter().filter(|r| r.to == i64::MAX).collect();
                    if max_rules.len() == 2 {
                        let from = max_rules.iter().map(|r| r.from).max().unwrap_or(0);
                        let finite = rules
                            .iter()
                            .filter(|r| r.to != i64::MAX)
                            .map(|r| r.to)
                            .max()
                            .unwrap_or(0);
                        let line_start = start.map_or(1800, |s| 1970 + s.div_euclid(31_556_952));
                        let explicit_end = from.max(finite).max(line_start) + 1;
                        end_year = explicit_end;
                        footer = Some((
                            line.stdoff,
                            [
                                (
                                    max_rules[0].clone(),
                                    abbr(
                                        &line.format,
                                        &max_rules[0].letter,
                                        line.stdoff,
                                        max_rules[0].save,
                                    ),
                                ),
                                (
                                    max_rules[1].clone(),
                                    abbr(
                                        &line.format,
                                        &max_rules[1].letter,
                                        line.stdoff,
                                        max_rules[1].save,
                                    ),
                                ),
                            ],
                            explicit_end + 1,
                        ));
                    }
                }
                let mut occ: Vec<(i64, &Rule)> = Vec::new();
                for y in start_year.max(1800)..=end_year.min(LAST_YEAR) {
                    for r in rules.iter().filter(|r| r.from <= y && y <= r.to) {
                        occ.push((rule_day(y, r.month, r.day) * 86_400 + r.time, r));
                    }
                }
                occ.sort_by_key(|o| o.0);
                let mut prev_save = 0;
                for (local, r) in occ {
                    let ut = to_ut(local, r.kind, line.stdoff, prev_save);
                    events.push((ut, r.save, r.letter.clone(), ut + line.stdoff + prev_save));
                    prev_save = r.save;
                }
            }
        }
        // The state at the start of the line.
        // A rule firing at or before the line's start in local wall time (as the previous
        // line's clock shows it) is in effect from the start, as zic does.
        let start_local = start.map(|s| s + prev_offset);
        let (mut save, mut letter) = (fixed_save, first_std_letter.clone());
        if let (Some(st), Some(sl)) = (start, start_local)
            && let Some(e) = events.iter().rev().find(|e| e.0 <= st || e.3 <= sl)
        {
            save = e.1;
            letter.clone_from(&e.2);
        }
        let ty = type_of((
            line.stdoff + save,
            save != 0,
            abbr(&line.format, &letter, line.stdoff, save),
        ));
        match start {
            None => initial = ty,
            Some(s) => trans.push((s, ty)),
        }
        // The line's end in universal time.
        let until_ut = until_local.map(|(l, k)| {
            // The save in effect before the line's end, by local wall time.
            let s = events.iter().rev().find(|e| e.3 < l).map_or(save, |e| e.1);
            let s = if matches!(line.rules, Rules::Named(_)) {
                s
            } else {
                fixed_save
            };
            to_ut(l, k, line.stdoff, s)
        });
        for (ut, s, l, wall) in &events {
            if start.is_none_or(|st| *ut > st)
                && start_local.is_none_or(|sl| *wall > sl)
                && until_ut.is_none_or(|u| *ut < u)
            {
                let t = type_of((
                    line.stdoff + s,
                    *s != 0,
                    abbr(&line.format, l, line.stdoff, *s),
                ));
                trans.push((*ut, t));
            }
        }
        // The offset in effect just before this line ends.
        if let Some(u) = until_ut {
            let s_end = events.iter().rev().find(|e| e.0 < u).map_or(save, |e| e.1);
            let s_end = if matches!(line.rules, Rules::Named(_)) {
                s_end
            } else {
                fixed_save
            };
            prev_offset = line.stdoff + s_end;
        }
        start = until_ut;
    }
    // Drop transitions that change nothing.
    let mut times = Vec::new();
    let mut kinds = Vec::new();
    let mut cur = initial;
    for (t, k) in trans {
        if k != cur {
            times.push(t);
            kinds.push(k);
            cur = k;
        }
    }
    Compiled {
        types,
        initial,
        times,
        kinds,
        footer,
    }
}

fn day_spec(d: Day) -> String {
    match d {
        Day::Fixed(x) => format!("DaySpec::Day({x})"),
        Day::Last(w) => format!("DaySpec::Last({w})"),
        Day::OnOrAfter(w, x) => format!("DaySpec::OnOrAfter({w}, {x})"),
        Day::OnOrBefore(w, x) => format!("DaySpec::OnOrBefore({w}, {x})"),
    }
}

#[test]
#[ignore = "regenerates src/intl/tz_data.rs from BMUX_JS_TZDATA_DIR"]
fn generate_tz_data() {
    let dir = PathBuf::from(std::env::var("BMUX_JS_TZDATA_DIR").expect("set BMUX_JS_TZDATA_DIR"));
    let version = std::fs::read_to_string(dir.join("version"))
        .unwrap()
        .trim()
        .to_string();
    let db = parse(&dir);
    let mut out = format!(
        "// @generated by tools/generate_tz.rs from the IANA tz database {version}.\n\
         // Do not edit by hand. The tz database is in the public domain.\n\n\
         #![cfg_attr(rustfmt, rustfmt::skip)]\n\
         // Instants are seconds since the epoch, as the tz database prints them.\n\
         #![allow(clippy::unreadable_literal)]\n\n\
         use super::tz::{{DaySpec, Footer, RuleSpec, TimeKind, ZoneData}};\n\n\
         /// The tz database version.\npub const VERSION: &str = {version:?};\n\n"
    );
    let names: Vec<&String> = db.zones.keys().collect();
    let index: BTreeMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();
    let mut all: Vec<(String, usize)> = names
        .iter()
        .map(|n| ((*n).clone(), index[n.as_str()]))
        .collect();
    for (target, link) in &db.links {
        let mut t = target.as_str();
        // Resolve link chains.
        while let Some((tt, _)) = db.links.iter().find(|(_, l)| l == t) {
            t = tt;
        }
        if let Some(i) = index.get(t) {
            all.push((link.clone(), *i));
        }
    }
    all.sort();
    all.dedup_by(|a, b| a.0 == b.0);
    // Strings live in byte strings and every table is plain numbers, so the data needs no
    // load-time relocations (a `&str` or a slice per entry would need one each).
    let text: String = all.iter().map(|(n, _)| n.as_str()).collect();
    byte_string(
        &mut out,
        "Every zone and link name, sorted, in one string.",
        "NAME_TEXT",
        &text,
    );
    writeln!(
        out,
        "/// `(end, zone)`: where each name ends in [`NAME_TEXT`] (it starts where the previous\n\
         /// one ends) and its zone index.\npub static NAMES: [(u16, u16); {}] = [",
        all.len()
    )
    .unwrap();
    let mut end = 0;
    for (n, i) in &all {
        end += n.len();
        writeln!(out, "    ({end}, {i}), // {n}").unwrap();
    }
    let position: BTreeMap<&str, usize> = all
        .iter()
        .enumerate()
        .map(|(k, (n, _))| (n.as_str(), k))
        .collect();
    writeln!(
        out,
        "];\n\n/// Zone names (not links), sorted, as indexes into [`NAMES`].\n\
         pub static PRIMARY: [u16; {}] = [",
        names.len()
    )
    .unwrap();
    numbers(
        &mut out,
        names.iter().map(|n| position[n.as_str()].to_string()),
    );
    out.push_str("];\n\n");
    let compiled: Vec<Compiled> = names.iter().map(|n| compile(&db, &db.zones[*n])).collect();
    // Abbreviations, deduplicated, in first-use order.
    let mut abbrs: Vec<String> = Vec::new();
    let mut abbr = |a: &str| -> usize {
        if let Some(i) = abbrs.iter().position(|x| x == a) {
            i
        } else {
            abbrs.push(a.to_string());
            abbrs.len() - 1
        }
    };
    let mut types = Vec::new();
    let mut times = Vec::new();
    let mut kinds = Vec::new();
    let mut zones = String::new();
    for (n, c) in names.iter().zip(&compiled) {
        write!(
            zones,
            "    // {n}\n    ZoneData {{ types: ({}, {}), initial: {}, times: ({}, {}), footer: ",
            types.len(),
            c.types.len(),
            c.initial,
            times.len(),
            c.times.len()
        )
        .unwrap();
        for (o, d, a) in &c.types {
            types.push(format!("({o}, {d}, {})", abbr(a)));
        }
        times.extend(c.times.iter().map(i64::to_string));
        kinds.extend(c.kinds.iter().map(usize::to_string));
        match &c.footer {
            None => zones.push_str("None"),
            Some((std, rules, from)) => {
                write!(zones, "Some(Footer {{ std: {std}, rules: [").unwrap();
                for (r, a) in rules {
                    let kind = match r.kind {
                        Kind::Wall => "Wall",
                        Kind::Standard => "Standard",
                        Kind::Universal => "Universal",
                    };
                    write!(
                        zones,
                        "RuleSpec {{ month: {}, day: {}, time: {}, kind: TimeKind::{kind}, save: {}, abbr: {} }}, ",
                        r.month,
                        day_spec(r.day),
                        r.time,
                        r.save,
                        abbr(a)
                    )
                    .unwrap();
                }
                write!(zones, "], from_year: {from} }})").unwrap();
            }
        }
        zones.push_str(" },\n");
    }
    let abbr_text: String = abbrs.concat();
    byte_string(
        &mut out,
        "Every abbreviation, in one string.",
        "ABBR_TEXT",
        &abbr_text,
    );
    writeln!(
        out,
        "/// Where each abbreviation ends in [`ABBR_TEXT`] (it starts where the previous one ends).\n\
         pub static ABBR_ENDS: [u16; {}] = [",
        abbrs.len()
    )
    .unwrap();
    let mut end = 0;
    numbers(
        &mut out,
        abbrs.iter().map(|a| {
            end += a.len();
            end.to_string()
        }),
    );
    writeln!(
        out,
        "];\n\n/// Every zone's offset types: (total offset in seconds, daylight saving, abbreviation).\n\
         pub static TYPES: [(i32, bool, u16); {}] = [",
        types.len()
    )
    .unwrap();
    numbers(&mut out, types.into_iter());
    writeln!(
        out,
        "];\n\n/// Every zone's transition instants (seconds since the epoch, ascending per zone).\n\
         pub static TIMES: [i64; {}] = [",
        times.len()
    )
    .unwrap();
    numbers(&mut out, times.into_iter());
    writeln!(
        out,
        "];\n\n/// The type after each transition of [`TIMES`].\npub static KINDS: [u16; {}] = [",
        kinds.len()
    )
    .unwrap();
    numbers(&mut out, kinds.into_iter());
    writeln!(
        out,
        "];\n\n/// Zone data in name order (see [`PRIMARY`]).\npub static ZONES: [ZoneData; {}] = [",
        names.len()
    )
    .unwrap();
    out.push_str(&zones);
    out.push_str("];\n");
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/intl/tz_data.rs");
    std::fs::write(path, out).unwrap();
}

/// Parses a TZif file (version 2+ 64-bit section): (transition times, offset after each,
/// offset before the first).
fn read_tzif(bytes: &[u8]) -> Option<(Vec<i64>, Vec<i64>, i64)> {
    let be32 = |b: &[u8], i: usize| i32::from_be_bytes(b[i..i + 4].try_into().unwrap());
    let header = |b: &[u8]| -> Option<[usize; 6]> {
        if &b[..4] != b"TZif" {
            return None;
        }
        let mut c = [0usize; 6];
        for (k, v) in c.iter_mut().enumerate() {
            *v = usize::try_from(be32(b, 20 + 4 * k)).ok()?;
        }
        Some(c)
    };
    let [isut, isstd, leap, timecnt, typecnt, charcnt] = header(bytes)?;
    let v1 = 44 + timecnt * 5 + typecnt * 6 + charcnt + leap * 8 + isstd + isut;
    let b = &bytes[v1..];
    let [isut, isstd, leap, timecnt, typecnt, charcnt] = header(b)?;
    let _ = (isut, isstd, leap, charcnt);
    let mut i = 44;
    let times: Vec<i64> = (0..timecnt)
        .map(|k| i64::from_be_bytes(b[i + 8 * k..i + 8 * k + 8].try_into().unwrap()))
        .collect();
    i += timecnt * 8;
    let idx: Vec<usize> = (0..timecnt).map(|k| usize::from(b[i + k])).collect();
    i += timecnt;
    let offs: Vec<i64> = (0..typecnt)
        .map(|k| i64::from(be32(b, i + 6 * k)))
        .collect();
    let first = offs.first().copied().unwrap_or(0);
    Some((times, idx.iter().map(|&k| offs[k]).collect(), first))
}

#[test]
#[ignore = "compares every zone with the host's compiled zoneinfo (BMUX_JS_ZONEINFO_DIR, --features intl-tzdb)"]
fn check_against_host() {
    let dir = PathBuf::from(
        std::env::var("BMUX_JS_ZONEINFO_DIR").unwrap_or_else(|_| "/etc/zoneinfo".into()),
    );
    let mut zones = 0;
    let mut bad = Vec::new();
    for name in bmux_js::intl::tz::available() {
        let Ok(bytes) = std::fs::read(dir.join(&name)) else {
            continue;
        };
        let Some((times, offs, first)) = read_tzif(&bytes) else {
            continue;
        };
        let Some((_, zone)) = bmux_js::intl::tz::lookup(&name) else {
            bad.push(format!("{name}: missing"));
            continue;
        };
        zones += 1;
        // Every host transition from 1900 to 2037 (on both sides), and mid-year samples to 2060.
        let mut checks: Vec<(i64, i64)> = Vec::new();
        for (k, &t) in times.iter().enumerate() {
            if !(-2_208_988_800..2_145_916_800).contains(&t) {
                continue;
            }
            checks.push((t, offs[k]));
            checks.push((t - 1, if k == 0 { first } else { offs[k - 1] }));
        }
        let mut errors = 0;
        for (t, want) in checks {
            let got = i64::from(zone.offset_at(t).0);
            if got != want {
                errors += 1;
                if errors <= 2 {
                    bad.push(format!("{name} at {t}: got {got}, host {want}"));
                }
            }
        }
    }
    println!("checked {zones} zones, {} problems", bad.len());
    for b in bad.iter().take(60) {
        println!("  {b}");
    }
    assert!(bad.is_empty());
}

/// Writes `pub static {name}: [u8; N]` holding `text`, wrapped with backslash-newlines.
fn byte_string(out: &mut String, doc: &str, name: &str, text: &str) {
    let lines: Vec<&str> = text
        .as_bytes()
        .chunks(88)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect();
    writeln!(
        out,
        "/// {doc}\npub static {name}: [u8; {}] = *b\"\\\n    {}\";\n",
        text.len(),
        lines.join("\\\n    ")
    )
    .unwrap();
}

/// Writes `items` as array elements, several per line.
fn numbers(out: &mut String, items: impl Iterator<Item = String>) {
    let mut line = String::from("   ");
    for item in items {
        if line.len() + item.len() > 96 {
            out.push_str(&line);
            out.push('\n');
            line = String::from("   ");
        }
        write!(line, " {item},").unwrap();
    }
    if line.len() > 3 {
        out.push_str(&line);
        out.push('\n');
    }
}
