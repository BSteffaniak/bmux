//! IANA time zones.
//!
//! UTC offsets of named zones at any instant, from the tz database compiled by `tools/generate_tz.rs` (`tz_data`, behind the `intl-tzdb` feature). Each zone is a table
//! of transitions up to the start of its final rules plus those rules (the POSIX TZ footer),
//! which give the transitions of any later year. `UTC`, `Etc/UTC`, `Etc/GMT` and `Etc/GMT±N`
//! are built in without data.

/// How a rule's transition time is measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeKind {
    /// Local wall time (before the transition).
    Wall,
    /// Local standard time.
    Standard,
    /// Universal time.
    Universal,
}

/// Which day of the month a rule applies on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaySpec {
    /// A fixed day.
    Day(u8),
    /// The last given weekday (0 = Sunday).
    Last(u8),
    /// The first given weekday on or after a day.
    OnOrAfter(u8, u8),
    /// The last given weekday on or before a day.
    OnOrBefore(u8, u8),
}

/// A yearly transition rule.
#[derive(Debug, Clone, Copy)]
pub struct RuleSpec {
    /// Month (1-12).
    pub month: u8,
    /// Day.
    pub day: DaySpec,
    /// Seconds after local midnight.
    pub time: i32,
    /// How `time` is measured.
    pub kind: TimeKind,
    /// The daylight saving amount in seconds after this transition.
    pub save: i32,
    /// The abbreviation after this transition.
    pub abbr: &'static str,
}

/// The final rules of a zone: its standard offset and the two yearly transitions.
#[derive(Debug, Clone, Copy)]
pub struct Footer {
    /// Standard offset in seconds.
    pub std: i32,
    /// The rules (each year has one transition of each), in either order.
    pub rules: [RuleSpec; 2],
    /// The first year the rules apply in.
    pub from_year: i32,
}

/// A zone's compiled data.
#[derive(Debug)]
pub struct ZoneData {
    /// Offset types: (total offset in seconds, daylight saving, abbreviation).
    pub types: &'static [(i32, bool, &'static str)],
    /// The type before the first transition.
    pub initial: u16,
    /// Transition instants in seconds since the epoch, ascending.
    pub times: &'static [i64],
    /// The type after each transition.
    pub kinds: &'static [u16],
    /// Rules for instants after the last transition.
    pub footer: Option<Footer>,
}

/// A resolved time zone.
#[derive(Debug, Clone, Copy)]
pub enum Zone {
    /// A fixed offset in seconds (UTC, `Etc/GMT±N`, offset zones), with its abbreviation.
    Fixed(i32),
    /// A named zone with data.
    Named(&'static ZoneData),
}

/// The offset in effect at an instant: (total offset in seconds, daylight saving,
/// abbreviation).
pub type Offset = (i32, bool, &'static str);

const fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

const fn days_in_month(y: i64, m: i64) -> i64 {
    days_from_civil(
        if m == 12 { y + 1 } else { y },
        if m == 12 { 1 } else { m + 1 },
        1,
    ) - days_from_civil(y, m, 1)
}

/// The day number (days since the epoch) of a rule's day in a year.
#[must_use]
pub fn rule_day(year: i64, month: u8, day: DaySpec) -> i64 {
    let m = i64::from(month);
    let weekday = |d: i64| (d + 4).rem_euclid(7);
    match day {
        DaySpec::Day(d) => days_from_civil(year, m, i64::from(d)),
        DaySpec::Last(w) => {
            let last = days_from_civil(year, m, days_in_month(year, m));
            last - (weekday(last) - i64::from(w)).rem_euclid(7)
        }
        DaySpec::OnOrAfter(w, d) => {
            let base = days_from_civil(year, m, i64::from(d));
            base + (i64::from(w) - weekday(base)).rem_euclid(7)
        }
        DaySpec::OnOrBefore(w, d) => {
            let base = days_from_civil(year, m, i64::from(d));
            base - (weekday(base) - i64::from(w)).rem_euclid(7)
        }
    }
}

impl Footer {
    /// The instant (seconds) of `rule`'s transition in `year`, when the save before it is
    /// `prev_save`.
    fn instant(&self, year: i64, rule: &RuleSpec, prev_save: i32) -> i64 {
        let local = rule_day(year, rule.month, rule.day) * 86_400 + i64::from(rule.time);
        match rule.kind {
            TimeKind::Universal => local,
            TimeKind::Standard => local - i64::from(self.std),
            TimeKind::Wall => local - i64::from(self.std) - i64::from(prev_save),
        }
    }

    /// The offset at `t` (seconds).
    fn offset(&self, t: i64) -> Offset {
        let year = 1970 + t.div_euclid(86_400 * 36_524 / 100);
        // Transitions of the years around `t`, in order.
        let mut events: Vec<(i64, &RuleSpec)> = Vec::with_capacity(6);
        for y in year - 1..=year + 1 {
            let (a, b) = (&self.rules[0], &self.rules[1]);
            events.push((self.instant(y, a, b.save), a));
            events.push((self.instant(y, b, a.save), b));
        }
        events.sort_by_key(|e| e.0);
        let mut cur = events[0].1;
        for (at, r) in &events {
            if *at <= t {
                cur = r;
            }
        }
        (self.std + cur.save, cur.save != 0, cur.abbr)
    }
}

impl Zone {
    /// The offset at instant `t` (seconds since the epoch).
    #[must_use]
    pub fn offset_at(&self, t: i64) -> Offset {
        let z = match self {
            Self::Fixed(o) => return (*o, false, ""),
            Self::Named(z) => *z,
        };
        let i = z.times.partition_point(|&x| x <= t);
        // The footer's rules cover the years from `from_year` (explicit transitions cover the
        // ones before).
        if i == z.times.len()
            && let Some(f) = &z.footer
            && t >= days_from_civil(i64::from(f.from_year), 1, 1) * 86_400 - 86_400
        {
            return f.offset(t);
        }
        let ty = if i == 0 { z.initial } else { z.kinds[i - 1] };
        z.types
            .get(usize::from(ty))
            .copied()
            .unwrap_or((0, false, ""))
    }

    /// The offset to subtract from local time `local` (seconds) to get an instant
    /// (ECMA-262 `GetNamedTimeZoneEpochNanoseconds` with the earlier instant in a fold and the
    /// offset before a gap).
    #[must_use]
    pub fn offset_for_local(&self, local: i64) -> i32 {
        let before = self.offset_at(local - 86_400).0;
        let after = self.offset_at(local + 86_400).0;
        let mut candidates: Vec<i64> = [before, after]
            .iter()
            .map(|&o| local - i64::from(o))
            .filter(|&t| i64::from(self.offset_at(t).0) == local - t)
            .collect();
        candidates.sort_unstable();
        candidates
            .first()
            .map_or(before, |t| i32::try_from(local - t).unwrap_or(0))
    }
}

/// Resolves a time zone identifier (case-insensitively): its case-regularized name and zone.
#[must_use]
pub fn lookup(name: &str) -> Option<(String, Zone)> {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "utc" | "gmt" => return Some((name.to_ascii_uppercase(), Zone::Fixed(0))),
        "etc/utc" => return Some(("Etc/UTC".into(), Zone::Fixed(0))),
        "etc/gmt" => return Some(("Etc/GMT".into(), Zone::Fixed(0))),
        _ => {}
    }
    if let Some(n) = lower.strip_prefix("etc/gmt") {
        let sign = match n.as_bytes().first() {
            Some(b'+') => -1,
            Some(b'-') => 1,
            _ => 0,
        };
        let digits = &n[1.min(n.len())..];
        if sign != 0
            && (1..=2).contains(&digits.len())
            && !digits.starts_with('0')
            && let Ok(h) = digits.parse::<i32>()
            && h <= if sign < 0 { 12 } else { 14 }
        {
            return Some((
                format!("Etc/GMT{}{h}", if sign < 0 { '+' } else { '-' }),
                Zone::Fixed(sign * h * 3600),
            ));
        }
    }
    named(name)
}

#[cfg(feature = "intl-tzdb")]
fn named(name: &str) -> Option<(String, Zone)> {
    let names = super::tz_data::NAMES;
    let (n, idx) = names.iter().find(|(n, _)| n.eq_ignore_ascii_case(name))?;
    let z = super::tz_data::ZONES.get(usize::from(*idx))?;
    Some(((*n).to_string(), Zone::Named(z)))
}

#[cfg(not(feature = "intl-tzdb"))]
const fn named(_: &str) -> Option<(String, Zone)> {
    None
}

/// The available (primary) zone identifiers, for `Intl.supportedValuesOf("timeZone")`.
#[must_use]
pub fn available() -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    #[cfg(feature = "intl-tzdb")]
    {
        v.extend(super::tz_data::PRIMARY.iter().map(|s| (*s).to_string()));
    }
    for h in 1..=12 {
        v.push(format!("Etc/GMT+{h}"));
    }
    for h in 1..=14 {
        v.push(format!("Etc/GMT-{h}"));
    }
    v.push("UTC".into());
    v.retain(|s| s != "Etc/UTC" && s != "Etc/GMT");
    v.sort();
    v.dedup();
    v
}

/// The tz database version compiled in (`None` without the `intl-tzdb` feature).
#[must_use]
pub const fn version() -> Option<&'static str> {
    #[cfg(feature = "intl-tzdb")]
    {
        Some(super::tz_data::VERSION)
    }
    #[cfg(not(feature = "intl-tzdb"))]
    {
        None
    }
}

impl crate::runtime::Runtime {
    /// The local time zone's offset at instant `t` (ms), in ms.
    pub(crate) fn utc_offset_ms(&self, t: f64) -> f64 {
        match &self.time_zone {
            #[allow(clippy::cast_possible_truncation)] // Valid time values fit in i64 seconds.
            Some((_, z)) if t.is_finite() => {
                f64::from(z.offset_at((t / 1000.0).floor() as i64).0) * 1000.0
            }
            _ => f64::from(self.tz_offset_minutes) * 60_000.0,
        }
    }

    /// The offset to subtract from local time `t` (ms) to get an instant, in ms.
    pub(crate) fn local_offset_ms(&self, t: f64) -> f64 {
        match &self.time_zone {
            #[allow(clippy::cast_possible_truncation)] // Valid time values fit in i64 seconds.
            Some((_, z)) if t.is_finite() => {
                f64::from(z.offset_for_local((t / 1000.0).floor() as i64)) * 1000.0
            }
            _ => f64::from(self.tz_offset_minutes) * 60_000.0,
        }
    }

    /// The host's default time zone: its name and zone.
    pub(crate) fn default_time_zone(&self) -> (String, Zone) {
        if let Some((n, z)) = &self.time_zone {
            return (n.clone(), *z);
        }
        let off = self.tz_offset_minutes;
        if off == 0 {
            return ("UTC".into(), Zone::Fixed(0));
        }
        let sign = if off < 0 { '-' } else { '+' };
        let a = off.unsigned_abs();
        (
            format!("{sign}{:02}:{:02}", a / 60, a % 60),
            Zone::Fixed(off * 60),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{DaySpec, rule_day};

    #[test]
    fn rule_days() {
        // 2024-03-10 is the second Sunday of March (US DST start).
        assert_eq!(rule_day(2024, 3, DaySpec::OnOrAfter(0, 8)), 19_792);
        // 2024-10-27 is the last Sunday of October.
        assert_eq!(rule_day(2024, 10, DaySpec::Last(0)), 20_023);
    }
}
