//! Gantt charts (`gantt`): AST, parser, calendar math, and a time-axis layout.
//!
//! Times are milliseconds since 1970-01-01 in a timezone-free (UTC) calendar. Nothing reads a
//! clock: "today" (the `todayMarker` line, and the start of a first task with no start date)
//! comes from [`crate::ParseOptions::today`] or the `gantt.today` configuration value, and is
//! absent otherwise.

use std::collections::BTreeMap;
use std::fmt::Write as _;

#[cfg(feature = "layout")]
use crate::config::{Config, ConfigValue};
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
use crate::model::TaskState;
#[cfg(feature = "layout")]
use crate::model::{LineKind, Role};
use crate::parse_util::{after_keyword_line, lines_from};
#[cfg(feature = "layout")]
use crate::scene::{Anchor, Item, LineItem, Point, PolygonItem, Rect, RectItem, Scene, TextItem};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::Label;
#[cfg(feature = "layout")]
use crate::text::str_cells;
use crate::text::{decode_entities, sanitize};

const SECOND: i64 = 1000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
const WEEK: i64 = 7 * DAY;

/// Where a task starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskStart {
    /// An explicit time.
    At(i64),
    /// `after id1 id2`: the latest end of the referenced tasks.
    After(Vec<String>),
    /// Omitted: the end of the previous task.
    Previous,
}

/// Where a task ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskEnd {
    /// An explicit time.
    At(i64),
    /// A duration from the start.
    Duration(Duration),
    /// `until id1 id2`: the earliest start of the referenced tasks.
    Until(Vec<String>),
}

/// A duration, kept in calendar units so months and years add correctly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Duration {
    /// Fixed milliseconds.
    Millis(i64),
    /// Calendar months.
    Months(i64),
}

/// A gantt task (or milestone / vertical marker).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // Mermaid's task tags are independent flags.
pub struct Task {
    /// Display name.
    pub name: String,
    /// Id (explicit or `task<N>`).
    pub id: String,
    /// Section index.
    pub section: Option<usize>,
    /// `active`.
    pub active: bool,
    /// `done`.
    pub done: bool,
    /// `crit`.
    pub crit: bool,
    /// `milestone`.
    pub milestone: bool,
    /// `vert`: drawn as a vertical marker line.
    pub vert: bool,
    /// Start specification.
    pub start_spec: TaskStart,
    /// End specification.
    pub end_spec: TaskEnd,
    /// Resolved start (ms).
    pub start: i64,
    /// Resolved end (ms).
    pub end: i64,
    /// `click` link.
    pub link: Option<String>,
    /// Source span of the task line.
    pub span: Span,
}

impl Task {
    /// Visual state.
    #[must_use]
    pub const fn state(&self) -> TaskState {
        match (self.crit, self.active, self.done) {
            (true, true, _) => TaskState::CriticalActive,
            (true, _, true) => TaskState::CriticalDone,
            (true, _, _) => TaskState::Critical,
            (_, true, _) => TaskState::Active,
            (_, _, true) => TaskState::Done,
            _ => TaskState::Normal,
        }
    }
}

/// Excluded days.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exclude {
    /// `weekends` (respecting `weekend friday|saturday`).
    Weekends,
    /// A weekday (0 = Sunday).
    Weekday(u8),
    /// A specific day (days since epoch).
    Day(i64),
}

/// A tick interval (`tickInterval 1week`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interval {
    /// Unit.
    pub unit: TimeUnit,
    /// Step.
    pub step: i64,
}

/// Calendar units for ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TimeUnit {
    /// Milliseconds.
    Millisecond,
    /// Seconds.
    Second,
    /// Minutes.
    Minute,
    /// Hours.
    Hour,
    /// Days.
    Day,
    /// Weeks.
    Week,
    /// Months.
    Month,
    /// Years.
    Year,
}

/// A parsed gantt chart.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Gantt {
    /// `title`.
    pub title: Option<String>,
    /// `dateFormat` (default `YYYY-MM-DD`).
    pub date_format: String,
    /// `axisFormat` (strftime-style).
    pub axis_format: Option<String>,
    /// `tickInterval`.
    pub tick_interval: Option<Interval>,
    /// `excludes`.
    pub excludes: Vec<Exclude>,
    /// `includes` (days that are never excluded).
    pub includes: Vec<i64>,
    /// First weekend day: 6 = Saturday (default), 5 = Friday.
    pub weekend_start: u8,
    /// `weekday` that week ticks align to (0 = Sunday).
    pub week_start: u8,
    /// `todayMarker` value: `off`, or a style for the today line.
    pub today_marker: Option<String>,
    /// Today (milliseconds since 1970-01-01 UTC), from the caller or configuration.
    pub today: Option<i64>,
    /// `inclusiveEndDates`.
    pub inclusive_end_dates: bool,
    /// `topAxis`.
    pub top_axis: bool,
    /// Section names.
    pub sections: Vec<String>,
    /// Tasks in source order.
    pub tasks: Vec<Task>,
}

const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

const fn days_in_month(year: i64, month: i64) -> i64 {
    let next = if month == 12 {
        days_from_civil(year + 1, 1, 1)
    } else {
        days_from_civil(year, month + 1, 1)
    };
    next - days_from_civil(year, month, 1)
}

/// Weekday of a day number (0 = Sunday).
fn weekday(days: i64) -> u8 {
    u8::try_from((days + 4).rem_euclid(7)).unwrap_or(0)
}

fn add_months(time: i64, months: i64) -> i64 {
    let days = time.div_euclid(DAY);
    let rest = time.rem_euclid(DAY);
    let (y, m, d) = civil_from_days(days);
    let total = y * 12 + (m - 1) + months;
    let (ny, nm) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    let nd = d.min(days_in_month(ny, nm));
    days_from_civil(ny, nm, nd) * DAY + rest
}

fn add_duration(time: i64, duration: Duration) -> i64 {
    match duration {
        Duration::Millis(ms) => time.saturating_add(ms),
        Duration::Months(months) => add_months(time, months),
    }
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

fn weekday_by_name(name: &str) -> Option<u8> {
    let lower = name.to_ascii_lowercase();
    WEEKDAYS
        .iter()
        .position(|w| {
            w.eq_ignore_ascii_case(&lower)
                || (lower.len() >= 3 && w.to_ascii_lowercase().starts_with(&lower))
        })
        .and_then(|i| u8::try_from(i).ok())
}

/// Parse `text` with a dayjs-style format (`YYYY-MM-DD HH:mm:ss`, `X`, `x`, `MMM`, `Do`, ...).
#[must_use]
#[allow(clippy::too_many_lines)] // One arm per format token.
pub fn parse_date(text: &str, format: &str) -> Option<i64> {
    const TOKENS: [&str; 22] = [
        "YYYY", "YY", "MMMM", "MMM", "MM", "M", "Do", "DD", "D", "HH", "H", "hh", "h", "mm", "m",
        "ss", "s", "SSS", "SS", "S", "X", "x",
    ];
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut year: i64 = 1970;
    let mut month: i64 = 1;
    let mut day: i64 = 1;
    let mut hour: i64 = 0;
    let mut minute: i64 = 0;
    let mut second: i64 = 0;
    let mut millis: i64 = 0;
    let mut pm: Option<bool> = None;
    let mut input = text;
    let mut fmt = format;
    let number = |input: &mut &str, min: usize, max: usize| -> Option<i64> {
        let negative = input.starts_with('-');
        let body: &str = if negative { &input[1..] } else { input };
        let len = body
            .bytes()
            .take(max)
            .take_while(u8::is_ascii_digit)
            .count();
        if len < min {
            return None;
        }
        let value: i64 = body[..len].parse().ok()?;
        *input = &body[len..];
        Some(if negative { -value } else { value })
    };
    while !fmt.is_empty() {
        if fmt.starts_with('A') || fmt.starts_with('a') {
            fmt = &fmt[1..];
            let upper = input.to_ascii_uppercase();
            if upper.starts_with("AM") || upper.starts_with("PM") {
                pm = Some(upper.starts_with("PM"));
                input = &input[2..];
            } else {
                return None;
            }
            continue;
        }
        if let Some(token) = TOKENS.iter().find(|t| fmt.starts_with(**t)) {
            fmt = &fmt[token.len()..];
            match *token {
                "YYYY" => year = number(&mut input, 4, 4)?,
                "YY" => year = 2000 + number(&mut input, 2, 2)?,
                "MMMM" | "MMM" => {
                    let index = MONTHS.iter().position(|m| {
                        let take = if *token == "MMM" { 3 } else { m.len() };
                        input.len() >= take && input[..take].eq_ignore_ascii_case(&m[..take])
                    })?;
                    let take = if *token == "MMM" {
                        3
                    } else {
                        MONTHS[index].len()
                    };
                    input = &input[take..];
                    month = i64::try_from(index).ok()? + 1;
                }
                "MM" => month = number(&mut input, 2, 2)?,
                "M" => month = number(&mut input, 1, 2)?,
                "Do" => {
                    day = number(&mut input, 1, 2)?;
                    let suffix = input.get(..2)?;
                    if !["st", "nd", "rd", "th"].contains(&suffix) {
                        return None;
                    }
                    input = &input[2..];
                }
                "DD" => day = number(&mut input, 2, 2)?,
                "D" => day = number(&mut input, 1, 2)?,
                "HH" | "hh" => hour = number(&mut input, 2, 2)?,
                "H" | "h" => hour = number(&mut input, 1, 2)?,
                "mm" => minute = number(&mut input, 2, 2)?,
                "m" => minute = number(&mut input, 1, 2)?,
                "ss" => second = number(&mut input, 2, 2)?,
                "s" => second = number(&mut input, 1, 2)?,
                "SSS" => millis = number(&mut input, 3, 3)?,
                "SS" => millis = number(&mut input, 2, 2)? * 10,
                "S" => millis = number(&mut input, 1, 1)? * 100,
                "X" => {
                    let secs = number(&mut input, 1, 12)?;
                    let frac = input.strip_prefix('.').map_or(0, |rest| {
                        let digits: String =
                            rest.chars().take_while(char::is_ascii_digit).collect();
                        input = &rest[digits.len()..];
                        format!("{digits:0<3}")[..3].parse::<i64>().unwrap_or(0)
                    });
                    let whole = secs;
                    if !input.is_empty() {
                        return None;
                    }
                    return Some(whole * SECOND + frac);
                }
                _ => {
                    let ms = number(&mut input, 1, 15)?;
                    return input.is_empty().then_some(ms);
                }
            }
            continue;
        }
        let ch = fmt.chars().next()?;
        fmt = &fmt[ch.len_utf8()..];
        if ch == '[' {
            // Escaped literal: [text].
            let end = fmt.find(']')?;
            let literal = &fmt[..end];
            fmt = &fmt[end + 1..];
            input = input.strip_prefix(literal)?;
            continue;
        }
        input = input.strip_prefix(ch)?;
    }
    if !input.is_empty() {
        return None;
    }
    if let Some(pm) = pm {
        hour %= 12;
        if pm {
            hour += 12;
        }
    }
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 24
        || minute > 59
        || second > 60
    {
        return None;
    }
    Some(
        days_from_civil(year, month, day) * DAY
            + hour * HOUR
            + minute * MINUTE
            + second * SECOND
            + millis,
    )
}

/// Parse a duration such as `3d`, `1.5h`, `2w`, `1M`, `500ms`.
#[must_use]
pub fn parse_duration(text: &str) -> Option<Duration> {
    let text = text.trim();
    let split = text.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    let (number, unit) = text.split_at(split);
    let value: f64 = number.parse().ok()?;
    if !value.is_finite() || !(0.0..=1e9).contains(&value) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)] // Bounded above.
    let millis = |scale: i64| Some(Duration::Millis((value * scale as f64).round() as i64));
    match unit {
        "ms" => millis(1),
        "s" => millis(SECOND),
        "m" => millis(MINUTE),
        "h" => millis(HOUR),
        "d" => millis(DAY),
        "w" => millis(WEEK),
        "M" if value.fract() == 0.0 => {
            #[allow(clippy::cast_possible_truncation)] // Bounded above.
            let months = value as i64;
            Some(Duration::Months(months))
        }
        "M" => millis(30 * DAY),
        "y" if value.fract() == 0.0 => {
            #[allow(clippy::cast_possible_truncation)] // Bounded above.
            let months = value as i64 * 12;
            Some(Duration::Months(months))
        }
        "y" => millis(365 * DAY),
        _ => None,
    }
}

fn two(value: i64) -> String {
    format!("{value:02}")
}

/// Format a time with a strftime-style pattern (`%Y-%m-%d`, `%b %d`, `%H:%M`, ...).
#[must_use]
pub fn format_time(time: i64, pattern: &str) -> String {
    let days = time.div_euclid(DAY);
    let rest = time.rem_euclid(DAY);
    let (y, m, d) = civil_from_days(days);
    let (hour, minute, second, millis) = (
        rest / HOUR,
        rest % HOUR / MINUTE,
        rest % MINUTE / SECOND,
        rest % SECOND,
    );
    let month_name = MONTHS[usize::try_from(m - 1).unwrap_or(0)];
    let weekday_name = WEEKDAYS[usize::from(weekday(days))];
    let mut out = String::new();
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        let mut spec = chars.next().unwrap_or('%');
        if matches!(spec, '-' | '_' | '0') {
            spec = chars.next().unwrap_or('%');
        }
        match spec {
            'Y' => out.push_str(&y.to_string()),
            'y' => out.push_str(&two(y.rem_euclid(100))),
            'm' => out.push_str(&two(m)),
            'd' => out.push_str(&two(d)),
            'e' => {
                let _ = write!(out, "{d:>2}");
            }
            'b' | 'h' => out.push_str(&month_name[..3]),
            'B' => out.push_str(month_name),
            'a' => out.push_str(&weekday_name[..3]),
            'A' => out.push_str(weekday_name),
            'H' => out.push_str(&two(hour)),
            'I' => out.push_str(&two(if hour % 12 == 0 { 12 } else { hour % 12 })),
            'M' => out.push_str(&two(minute)),
            'S' => out.push_str(&two(second)),
            'L' => {
                let _ = write!(out, "{millis:03}");
            }
            's' => out.push_str(&time.div_euclid(SECOND).to_string()),
            'Q' => out.push_str(&time.to_string()),
            'p' => out.push_str(if hour < 12 { "AM" } else { "PM" }),
            'j' => {
                let _ = write!(out, "{:03}", days - days_from_civil(y, 1, 1) + 1);
            }
            'w' => out.push_str(&weekday(days).to_string()),
            'u' => out.push_str(&(if weekday(days) == 0 { 7 } else { weekday(days) }).to_string()),
            '%' => out.push('%'),
            other => {
                out.push('%');
                out.push(other);
            }
        }
    }
    out
}

fn parse_interval(text: &str) -> Option<Interval> {
    let text = text.trim();
    let split = text.find(|c: char| !c.is_ascii_digit())?;
    let (number, unit) = text.split_at(split);
    let step: i64 = number.parse().ok().filter(|s| *s > 0)?;
    let unit = match unit {
        "millisecond" => TimeUnit::Millisecond,
        "second" => TimeUnit::Second,
        "minute" => TimeUnit::Minute,
        "hour" => TimeUnit::Hour,
        "day" => TimeUnit::Day,
        "week" => TimeUnit::Week,
        "month" => TimeUnit::Month,
        "year" => TimeUnit::Year,
        _ => return None,
    };
    Some(Interval { unit, step })
}

struct Pending {
    name: String,
    id: Option<String>,
    section: Option<usize>,
    flags: [bool; 5],
    start: TaskStart,
    end: TaskEnd,
    end_explicit_date_only: bool,
    span: Span,
}

/// Parse a gantt chart.
///
/// # Errors
/// Returns the first syntax error: unknown statements, bad dates or durations, unknown task
/// references, or circular `after` dependencies.
#[allow(clippy::too_many_lines)] // One arm per statement keyword.
pub fn parse(pre: &Preprocessed) -> ParseResult<Gantt> {
    let src = pre.body.as_str();
    let mut gantt = Gantt {
        date_format: "YYYY-MM-DD".into(),
        weekend_start: 6,
        ..Gantt::default()
    };
    let mut pending: Vec<Pending> = Vec::new();
    let mut clicks: Vec<(String, String)> = Vec::new();
    let start = after_keyword_line(src, pre.keyword_span.end);
    let header_rest = src[pre.keyword_span.end..start].trim();
    if !header_rest.is_empty() {
        return Err(ParseError::new(
            Span::new(pre.keyword_span.end, start),
            format!("unexpected `{header_rest}` after gantt"),
        ));
    }
    let mut lines: Vec<(Span, String)> = Vec::new();
    for (span, line) in lines_from(src, start) {
        // `;` separates statements too, except inside a task's data.
        lines.push((span, line.trim_end_matches(';').to_string()));
    }
    for (span, line) in lines {
        let (keyword, rest) = line
            .split_once(char::is_whitespace)
            .map_or((line.as_str(), ""), |(k, r)| (k, r.trim()));
        let value_error = |message: String| ParseError::new(span, message);
        match keyword {
            "title" => gantt.title = Some(sanitize(&decode_entities(rest))),
            "dateFormat" => {
                if rest.is_empty() {
                    return Err(value_error(
                        "dateFormat needs a format such as YYYY-MM-DD".into(),
                    ));
                }
                gantt.date_format = rest.to_string();
            }
            "axisFormat" => gantt.axis_format = Some(rest.to_string()),
            "tickInterval" => {
                gantt.tick_interval = Some(parse_interval(rest).ok_or_else(|| {
                    value_error(format!("invalid tickInterval `{rest}`"))
                        .with_help("use a number and a unit, such as 1day, 2week or 1month")
                })?);
            }
            "excludes" | "includes" => {
                for item in rest
                    .split([',', ' '])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let parsed = if item.eq_ignore_ascii_case("weekends") {
                        Some(Exclude::Weekends)
                    } else if let Some(day) = weekday_by_name(item) {
                        Some(Exclude::Weekday(day))
                    } else {
                        parse_date(item, &gantt.date_format)
                            .or_else(|| parse_date(item, "YYYY-MM-DD"))
                            .map(|t| Exclude::Day(t.div_euclid(DAY)))
                    };
                    let Some(parsed) = parsed else {
                        return Err(value_error(format!(
                            "cannot read `{item}` as a date, weekday or `weekends`"
                        )));
                    };
                    if keyword == "includes" {
                        if let Exclude::Day(day) = parsed {
                            gantt.includes.push(day);
                        }
                    } else {
                        gantt.excludes.push(parsed);
                    }
                }
            }
            "weekend" => {
                gantt.weekend_start = match rest.to_ascii_lowercase().as_str() {
                    "friday" => 5,
                    "saturday" => 6,
                    _ => {
                        return Err(value_error(format!(
                            "weekend must be friday or saturday, not `{rest}`"
                        )));
                    }
                };
            }
            "weekday" => {
                gantt.week_start = weekday_by_name(rest)
                    .ok_or_else(|| value_error(format!("unknown weekday `{rest}`")))?;
            }
            "todayMarker" => gantt.today_marker = Some(rest.to_string()),
            "inclusiveEndDates" => gantt.inclusive_end_dates = true,
            "topAxis" => gantt.top_axis = true,
            "section" => gantt.sections.push(sanitize(&decode_entities(rest))),
            "click" => {
                let mut words = rest.split_whitespace();
                let id = words.next().unwrap_or("").to_string();
                let kind = words.next().unwrap_or("");
                if kind == "href" {
                    let url = rest.split('"').nth(1).unwrap_or("").to_string();
                    clicks.push((id, url));
                }
            }
            "displayMode" => {}
            _ => {
                let Some((name, data)) = line.split_once(':') else {
                    return Err(
                        ParseError::new(span, format!("unknown statement `{keyword}`")).with_help(
                            "tasks are written as `Task name : [tags,] [id,] [start,] end`",
                        ),
                    );
                };
                let name = sanitize(&decode_entities(name.trim()));
                let mut items: Vec<&str> = data.split(',').map(str::trim).collect();
                let mut flags = [false; 5];
                while let Some(first) = items.first() {
                    let index = match *first {
                        "active" => 0,
                        "done" => 1,
                        "crit" => 2,
                        "milestone" => 3,
                        "vert" => 4,
                        _ => break,
                    };
                    flags[index] = true;
                    items.remove(0);
                }
                items.retain(|s| !s.is_empty());
                let (id, start_text, end_text) = match items.as_slice() {
                    [end] => (None, None, *end),
                    [start, end] => (None, Some(*start), *end),
                    [id, start, end] => (Some((*id).to_string()), Some(*start), *end),
                    [] if flags[3] || flags[4] => (None, None, "0d"),
                    [] => {
                        return Err(ParseError::new(
                            span,
                            format!("task `{name}` has no duration or end date"),
                        ));
                    }
                    _ => {
                        return Err(ParseError::new(
                            span,
                            format!("task `{name}` has too many fields"),
                        )
                        .with_help("use `[id,] [start,] end`"));
                    }
                };
                let format = gantt.date_format.clone();
                let start_spec = match start_text {
                    None => TaskStart::Previous,
                    Some(text) => {
                        if let Some(ids) = text.strip_prefix("after ") {
                            TaskStart::After(ids.split_whitespace().map(str::to_string).collect())
                        } else {
                            TaskStart::At(parse_date(text, &format).ok_or_else(|| {
                                ParseError::new(
                                    span,
                                    format!("cannot read `{text}` as a date in format `{format}`"),
                                )
                            })?)
                        }
                    }
                };
                let mut date_only = false;
                let end_spec = if let Some(ids) = end_text.strip_prefix("until ") {
                    TaskEnd::Until(ids.split_whitespace().map(str::to_string).collect())
                } else if let Some(time) = parse_date(end_text, &format) {
                    date_only = !format.contains(['H', 'h', 'm', 's', 'X', 'x']);
                    TaskEnd::At(time)
                } else if let Some(duration) = parse_duration(end_text) {
                    TaskEnd::Duration(duration)
                } else {
                    return Err(ParseError::new(
                        span,
                        format!("cannot read `{end_text}` as an end date or duration"),
                    )
                    .with_help("durations look like 3d, 12h, 1w; dates follow the dateFormat"));
                };
                pending.push(Pending {
                    name,
                    id,
                    section: gantt.sections.len().checked_sub(1),
                    flags,
                    start: start_spec,
                    end: end_spec,
                    end_explicit_date_only: date_only,
                    span,
                });
            }
        }
    }
    gantt.today = pre.config.today_ms.or_else(|| {
        pre.config.today.as_deref().and_then(|text| {
            parse_date(text.trim(), &gantt.date_format)
                .or_else(|| parse_date(text.trim(), "YYYY-MM-DD"))
        })
    });
    resolve(&mut gantt, pending)?;
    for (id, url) in clicks {
        if let Some(task) = gantt.tasks.iter_mut().find(|t| t.id == id) {
            task.link = Some(url);
        }
    }
    Ok(gantt)
}

fn is_excluded(gantt: &Gantt, day: i64) -> bool {
    if gantt.includes.contains(&day) {
        return false;
    }
    let wd = weekday(day);
    gantt.excludes.iter().any(|exclude| match exclude {
        Exclude::Weekends => {
            if gantt.weekend_start == 5 {
                wd == 5 || wd == 6
            } else {
                wd == 6 || wd == 0
            }
        }
        Exclude::Weekday(w) => *w == wd,
        Exclude::Day(d) => *d == day,
    })
}

#[allow(clippy::too_many_lines)] // Fixed-point resolution of start / end references.
fn resolve(gantt: &mut Gantt, pending: Vec<Pending>) -> ParseResult<()> {
    let count = pending.len();
    let ids: Vec<String> = pending
        .iter()
        .enumerate()
        .map(|(i, p)| p.id.clone().unwrap_or_else(|| format!("task{}", i + 1)))
        .collect();
    let index_of: BTreeMap<&str, usize> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();
    for p in &pending {
        let refs: Vec<&String> = match (&p.start, &p.end) {
            (TaskStart::After(a), TaskEnd::Until(b)) => a.iter().chain(b).collect(),
            (TaskStart::After(a), _) | (_, TaskEnd::Until(a)) => a.iter().collect(),
            _ => Vec::new(),
        };
        if let Some(missing) = refs.iter().find(|r| !index_of.contains_key(r.as_str())) {
            return Err(ParseError::new(
                p.span,
                format!("unknown task id `{missing}`"),
            ));
        }
    }
    let mut start: Vec<Option<i64>> = vec![None; count];
    let mut end: Vec<Option<i64>> = vec![None; count];
    for _ in 0..=count {
        let mut progress = false;
        for i in 0..count {
            let p = &pending[i];
            if start[i].is_none() {
                start[i] = match &p.start {
                    TaskStart::At(t) => Some(*t),
                    TaskStart::Previous => {
                        if i == 0 {
                            // Mermaid starts an undated first task today.
                            let Some(today) = gantt.today else {
                                return Err(ParseError::new(
                                    p.span,
                                    format!("the first task `{}` needs a start date", p.name),
                                )
                                .with_help(
                                    "write `Task : 2024-01-01, 3d`, or pass today's date in ParseOptions",
                                ));
                            };
                            Some(today.div_euclid(DAY) * DAY)
                        } else {
                            end[i - 1]
                        }
                    }
                    TaskStart::After(refs) => refs
                        .iter()
                        .map(|r| end[index_of[r.as_str()]])
                        .collect::<Option<Vec<i64>>>()
                        .and_then(|v| v.into_iter().max()),
                };
                progress |= start[i].is_some();
            }
            if let (Some(s), None) = (start[i], end[i]) {
                end[i] = match &p.end {
                    TaskEnd::At(t) => {
                        Some(if gantt.inclusive_end_dates && p.end_explicit_date_only {
                            t + DAY
                        } else {
                            *t
                        })
                    }
                    TaskEnd::Duration(d) => {
                        let mut e = add_duration(s, *d);
                        if !gantt.excludes.is_empty() && e > s {
                            // Excluded days do not count toward a duration.
                            let mut day = s.div_euclid(DAY);
                            let mut guard = 0;
                            while day * DAY < e && guard < 100_000 {
                                if is_excluded(gantt, day) {
                                    e += DAY;
                                }
                                day += 1;
                                guard += 1;
                            }
                        }
                        Some(e)
                    }
                    TaskEnd::Until(refs) => refs
                        .iter()
                        .map(|r| start[index_of[r.as_str()]])
                        .collect::<Option<Vec<i64>>>()
                        .and_then(|v| v.into_iter().min()),
                }
                .map(|e| e.max(s));
                progress |= end[i].is_some();
            }
        }
        if !progress {
            break;
        }
    }
    if let Some(i) = (0..count).find(|&i| start[i].is_none() || end[i].is_none()) {
        return Err(ParseError::new(
            pending[i].span,
            format!(
                "task `{}` depends on itself through after / until",
                pending[i].name
            ),
        ));
    }
    for (i, p) in pending.into_iter().enumerate() {
        let (s, e) = (start[i].unwrap_or(0), end[i].unwrap_or(0));
        gantt.tasks.push(Task {
            name: p.name,
            id: ids[i].clone(),
            section: p.section,
            active: p.flags[0],
            done: p.flags[1],
            crit: p.flags[2],
            milestone: p.flags[3],
            vert: p.flags[4],
            start_spec: p.start,
            end_spec: p.end,
            start: s,
            end: e.max(s),
            link: None,
            span: p.span,
        });
    }
    Ok(())
}

#[cfg(feature = "layout")]
const fn unit_millis(unit: TimeUnit) -> i64 {
    match unit {
        TimeUnit::Millisecond => 1,
        TimeUnit::Second => SECOND,
        TimeUnit::Minute => MINUTE,
        TimeUnit::Hour => HOUR,
        TimeUnit::Day => DAY,
        TimeUnit::Week => WEEK,
        TimeUnit::Month => 30 * DAY,
        TimeUnit::Year => 365 * DAY,
    }
}

#[cfg(feature = "layout")]
/// Floor `time` to the interval grid.
fn floor_to(time: i64, interval: Interval, week_start: u8) -> i64 {
    match interval.unit {
        TimeUnit::Month | TimeUnit::Year => {
            let (y, m, _) = civil_from_days(time.div_euclid(DAY));
            let months = if interval.unit == TimeUnit::Year {
                interval.step * 12
            } else {
                interval.step
            };
            let total = y * 12 + m - 1;
            let floored = total - total.rem_euclid(months);
            days_from_civil(floored.div_euclid(12), floored.rem_euclid(12) + 1, 1) * DAY
        }
        TimeUnit::Week => {
            let day = time.div_euclid(DAY);
            let back = (i64::from(weekday(day)) - i64::from(week_start)).rem_euclid(7);
            (day - back) * DAY
        }
        TimeUnit::Day => time.div_euclid(DAY) * DAY,
        unit => {
            let step = unit_millis(unit) * interval.step;
            time - time.rem_euclid(step)
        }
    }
}

#[cfg(feature = "layout")]
fn next_tick(time: i64, interval: Interval) -> i64 {
    match interval.unit {
        TimeUnit::Month => add_months(time, interval.step),
        TimeUnit::Year => add_months(time, interval.step * 12),
        unit => time + unit_millis(unit) * interval.step,
    }
}

#[cfg(feature = "layout")]
/// Tick times in `[t0, t1]`, either for the configured interval or the coarsest-fine-enough
/// standard interval giving at most `target` ticks.
fn ticks(
    t0: i64,
    t1: i64,
    target: i64,
    configured: Option<Interval>,
    week_start: u8,
) -> (Vec<i64>, Interval) {
    const CANDIDATES: [(TimeUnit, i64); 19] = [
        (TimeUnit::Millisecond, 100),
        (TimeUnit::Second, 1),
        (TimeUnit::Second, 5),
        (TimeUnit::Second, 15),
        (TimeUnit::Second, 30),
        (TimeUnit::Minute, 1),
        (TimeUnit::Minute, 5),
        (TimeUnit::Minute, 15),
        (TimeUnit::Minute, 30),
        (TimeUnit::Hour, 1),
        (TimeUnit::Hour, 3),
        (TimeUnit::Hour, 6),
        (TimeUnit::Hour, 12),
        (TimeUnit::Day, 1),
        (TimeUnit::Day, 2),
        (TimeUnit::Week, 1),
        (TimeUnit::Month, 1),
        (TimeUnit::Month, 3),
        (TimeUnit::Year, 1),
    ];
    let span = (t1 - t0).max(1);
    let target = target.max(2);
    let interval = configured.unwrap_or_else(|| {
        CANDIDATES
            .iter()
            .map(|&(unit, step)| Interval { unit, step })
            .find(|i| span / (unit_millis(i.unit) * i.step) <= target)
            .unwrap_or_else(|| Interval {
                unit: TimeUnit::Year,
                step: (span / (365 * DAY) / target).max(1) + 1,
            })
    });
    // A configured interval may be far too fine: thin it so layout stays bounded.
    let approx = span / (unit_millis(interval.unit) * interval.step).max(1);
    let thin = (approx / 400).max(1);
    let interval = Interval {
        unit: interval.unit,
        step: interval.step * thin,
    };
    let mut out = Vec::new();
    let mut t = floor_to(t0, interval, week_start);
    while t <= t1 && out.len() < 1000 {
        if t >= t0 {
            out.push(t);
        }
        let next = next_tick(t, interval);
        if next <= t {
            break;
        }
        t = next;
    }
    (out, interval)
}

#[cfg(feature = "layout")]
const fn default_axis_format(interval: Interval) -> &'static str {
    match interval.unit {
        TimeUnit::Millisecond => "%H:%M:%S.%L",
        TimeUnit::Second | TimeUnit::Minute => "%H:%M:%S",
        TimeUnit::Hour => "%H:%M",
        _ => "%Y-%m-%d",
    }
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(gantt: &Gantt) -> usize {
    gantt.tasks.len() + gantt.sections.len()
}

#[cfg(feature = "layout")]
fn config_number(config: &Config, key: &str) -> Option<f64> {
    config
        .raw
        .get("gantt")
        .and_then(|g| g.get(key))
        .and_then(ConfigValue::as_f64)
}

#[cfg(feature = "layout")]
fn is_compact(config: &Config) -> bool {
    let read = |v: Option<&ConfigValue>| {
        v.and_then(ConfigValue::as_string)
            .is_some_and(|s| s == "compact")
    };
    read(config.raw.get("displayMode"))
        || read(config.raw.get("gantt").and_then(|g| g.get("displayMode")))
}

#[cfg(feature = "layout")]
/// Truncate `text` to `max` cells with an ellipsis.
pub(crate) fn truncate(text: &str, max: usize) -> String {
    if str_cells(text) <= max {
        return text.to_string();
    }
    let mut out = String::new();
    for ch in text.chars() {
        if str_cells(&out) + crate::text::char_cells(ch) + 1 > max {
            break;
        }
        out.push(ch);
    }
    out.push('…');
    out
}

#[cfg(feature = "layout")]
pub(crate) fn text_item(x: f64, y: f64, anchor: Anchor, text: &str, role: Role) -> Item {
    Item::Text(TextItem {
        pos: Point::new(x, y),
        anchor,
        label: Label::plain(text),
        role,
        scale: 1.0,
        ..TextItem::default()
    })
}

#[cfg(feature = "layout")]
/// Assign each task a row: one per task, or (compact) packed per section.
fn rows(gantt: &Gantt, compact: bool) -> (Vec<usize>, Vec<(usize, usize)>) {
    let mut row_of = vec![0usize; gantt.tasks.len()];
    let mut section_rows: Vec<(usize, usize)> = Vec::new();
    let mut next = 0;
    let section_count = gantt.sections.len();
    let groups: Vec<Option<usize>> = std::iter::once(None)
        .chain((0..section_count).map(Some))
        .collect();
    for group in groups {
        let members: Vec<usize> = (0..gantt.tasks.len())
            .filter(|&i| gantt.tasks[i].section == group && !gantt.tasks[i].vert)
            .collect();
        let first = next;
        if compact {
            let mut lanes: Vec<i64> = Vec::new();
            for &i in &members {
                let task = &gantt.tasks[i];
                let lane = lanes
                    .iter()
                    .position(|&end| end <= task.start)
                    .unwrap_or(lanes.len());
                if lane == lanes.len() {
                    lanes.push(task.end);
                } else {
                    lanes[lane] = task.end;
                }
                row_of[i] = first + lane;
            }
            next += lanes.len();
        } else {
            for &i in &members {
                row_of[i] = next;
                next += 1;
            }
        }
        if let Some(section) = group {
            section_rows.push((
                first,
                next.max(first + usize::from(members.is_empty())) - first,
            ));
            if members.is_empty() {
                next += 1;
            }
            let _ = section;
        }
    }
    (row_of, section_rows)
}

#[cfg(feature = "layout")]
/// Lay out a gantt chart.
#[must_use]
pub fn layout(gantt: &Gantt, config: &Config, metrics: &Metrics<'_>) -> Scene {
    if metrics.is_cells() {
        layout_cells(gantt, config)
    } else {
        layout_pixels(gantt, config, metrics)
    }
}

#[cfg(feature = "layout")]
fn time_range(gantt: &Gantt) -> (i64, i64) {
    let t0 = gantt.tasks.iter().map(|t| t.start).min().unwrap_or(0);
    let mut t1 = gantt.tasks.iter().map(|t| t.end).max().unwrap_or(DAY);
    if t1 <= t0 {
        t1 = t0 + DAY;
    }
    (t0, t1)
}

#[cfg(feature = "layout")]
#[allow(clippy::too_many_lines, clippy::cast_precision_loss)] // Times are mapped to floats deliberately.
fn layout_pixels(gantt: &Gantt, config: &Config, metrics: &Metrics<'_>) -> Scene {
    let scale = 0.75;
    let bar_h = config_number(config, "barHeight")
        .unwrap_or(20.0)
        .clamp(4.0, 200.0);
    let gap = config_number(config, "barGap")
        .unwrap_or(4.0)
        .clamp(0.0, 100.0);
    let row_h = bar_h + gap;
    let pad = metrics.diagram_pad.max(8.0);
    let text_w = |t: &str| metrics.text_width(t) * scale;
    let section_w = gantt.sections.iter().map(|s| text_w(s)).fold(0.0, f64::max);
    let left = (section_w + 24.0).max(config_number(config, "leftPadding").unwrap_or(75.0));
    let chart_w = 700.0;
    let title_h = if gantt.title.is_some() { 40.0 } else { 0.0 };
    let axis_h = 24.0;
    let top_axis = gantt.top_axis
        || config
            .raw
            .get("gantt")
            .and_then(|g| g.get("topAxis"))
            .and_then(ConfigValue::as_bool)
            == Some(true);
    let top = pad + title_h + if top_axis { axis_h } else { 8.0 };
    let (t0, t1) = time_range(gantt);
    let x_of = |t: i64| ((t - t0) as f64 / (t1 - t0) as f64).mul_add(chart_w, left);
    let compact = is_compact(config);
    let (row_of, section_rows) = rows(gantt, compact);
    let row_count = row_of
        .iter()
        .copied()
        .max()
        .map_or(0, |m| m + 1)
        .max(section_rows.last().map_or(0, |(f, n)| f + n));
    let chart_h = (row_count as f64).mul_add(row_h, gap);
    let mut scene = Scene {
        units: metrics.units,
        ..Scene::default()
    };
    let mut overflow: f64 = 0.0;
    // Section bands.
    for (index, (first, count)) in section_rows.iter().enumerate() {
        let y = (*first as f64).mul_add(row_h, top);
        let h = *count as f64 * row_h;
        let series = u8::try_from(index % 4).unwrap_or(0);
        scene.items.push(Item::Rect(RectItem {
            rect: Rect::new(pad, y, left + chart_w - pad, h),
            role: Role::SeriesBackground(series),
            ..RectItem::default()
        }));
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(pad + 6.0, y + h / 2.0),
            anchor: Anchor::Start,
            label: Label::plain(&gantt.sections[index]),
            role: Role::Text,
            scale,
            bold: true,
            ..TextItem::default()
        }));
    }
    // Excluded days.
    if !gantt.excludes.is_empty() && t1 - t0 <= 3 * 366 * DAY {
        let style = Style::parse("fill:#80808030,stroke:none");
        let mut day = t0.div_euclid(DAY);
        while day * DAY < t1 {
            if is_excluded(gantt, day) {
                let x0 = x_of((day * DAY).max(t0));
                let x1 = x_of(((day + 1) * DAY).min(t1));
                scene.items.push(Item::Rect(RectItem {
                    rect: Rect::new(x0, top, (x1 - x0).max(0.5), chart_h),
                    role: Role::Grid,
                    style: style.clone(),
                    ..RectItem::default()
                }));
            }
            day += 1;
        }
    }
    // Grid and axis.
    let label_sample = text_w("2024-01-01") + 16.0;
    #[allow(clippy::cast_possible_truncation)] // A small positive count.
    let target = (chart_w / label_sample) as i64;
    let (tick_times, interval) = ticks(t0, t1, target, gantt.tick_interval, gantt.week_start);
    let pattern = gantt
        .axis_format
        .clone()
        .unwrap_or_else(|| default_axis_format(interval).to_string());
    let axis_y = top + chart_h;
    for &t in &tick_times {
        let x = x_of(t);
        scene.items.push(Item::Line(LineItem {
            from: Point::new(x, top),
            to: Point::new(x, axis_y),
            role: Role::Grid,
            ..LineItem::default()
        }));
        let text = format_time(t, &pattern);
        let mut push = |y: f64| {
            scene.items.push(Item::Text(TextItem {
                pos: Point::new(x, y),
                anchor: Anchor::Middle,
                label: Label::plain(&text),
                role: Role::MutedText,
                scale,
                ..TextItem::default()
            }));
        };
        push(axis_y + 12.0);
        if top_axis {
            push(top - 12.0);
        }
    }
    // Tasks.
    for (i, task) in gantt.tasks.iter().enumerate() {
        let (x0, x1) = (x_of(task.start), x_of(task.end));
        if task.vert {
            scene.items.push(Item::Line(LineItem {
                from: Point::new(x0, top),
                to: Point::new(x0, axis_y),
                line: LineKind::Dotted,
                role: Role::Highlight,
                ..LineItem::default()
            }));
            scene.items.push(Item::Text(TextItem {
                pos: Point::new(x0, axis_y + 28.0),
                anchor: Anchor::Middle,
                label: Label::plain(&task.name),
                role: Role::Highlight,
                scale,
                ..TextItem::default()
            }));
            continue;
        }
        let y = (row_of[i] as f64).mul_add(row_h, top) + gap;
        let center_y = y + bar_h / 2.0;
        let label_w = text_w(&task.name);
        let role = Role::Task(task.state());
        let (bar_left, bar_right) = if task.milestone {
            let mid = f64::midpoint(x0, x1);
            let half = bar_h / 2.0;
            scene.items.push(Item::Polygon(PolygonItem {
                points: vec![
                    Point::new(mid, y),
                    Point::new(mid + half, center_y),
                    Point::new(mid, y + bar_h),
                    Point::new(mid - half, center_y),
                ],
                role,
                style: Style::default(),
            }));
            (mid - half, mid + half)
        } else {
            scene.items.push(Item::Rect(RectItem {
                rect: Rect::new(x0, y, (x1 - x0).max(1.0), bar_h),
                radius: 3.0,
                role,
                ..RectItem::default()
            }));
            (x0, x1)
        };
        let fits = !task.milestone && label_w + 8.0 <= bar_right - bar_left;
        let (pos, anchor, text_role) = if fits {
            (
                Point::new(f64::midpoint(bar_left, bar_right), center_y),
                Anchor::Middle,
                role,
            )
        } else if bar_right + 4.0 + label_w <= left + chart_w || bar_left - 4.0 - label_w < left {
            overflow = overflow.max(bar_right + 4.0 + label_w - (left + chart_w));
            (
                Point::new(bar_right + 4.0, center_y),
                Anchor::Start,
                Role::Text,
            )
        } else {
            (
                Point::new(bar_left - 4.0, center_y),
                Anchor::End,
                Role::Text,
            )
        };
        scene.items.push(Item::Text(TextItem {
            pos,
            anchor,
            label: Label::plain(&task.name),
            role: text_role,
            scale,
            ..TextItem::default()
        }));
    }
    if let Some(today) = today_in_range(gantt, t0, t1) {
        let x = x_of(today);
        scene.items.push(Item::Line(LineItem {
            from: Point::new(x, top),
            to: Point::new(x, axis_y),
            role: Role::Highlight,
            style: today_style(gantt),
            ..LineItem::default()
        }));
    }
    let width = left + chart_w + overflow.max(0.0) + pad + 8.0;
    if let Some(title) = &gantt.title {
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(width / 2.0, pad + title_h / 2.0),
            anchor: Anchor::Middle,
            label: Label::plain(title),
            role: Role::Title,
            scale: 1.1,
            bold: true,
            ..TextItem::default()
        }));
    }
    let has_vert_labels = gantt.tasks.iter().any(|t| t.vert);
    scene.width = width;
    scene.height = axis_y + axis_h + if has_vert_labels { 24.0 } else { 0.0 } + pad;
    scene
}

#[cfg(feature = "layout")]
/// Today, when it is known, inside the chart's time range, and not switched off.
fn today_in_range(gantt: &Gantt, t0: i64, t1: i64) -> Option<i64> {
    if gantt.today_marker.as_deref().map(str::trim) == Some("off") {
        return None;
    }
    gantt.today.filter(|today| (t0..=t1).contains(today))
}

#[cfg(feature = "layout")]
/// The today line's style: Mermaid's red line, overlaid with the `todayMarker` style.
fn today_style(gantt: &Gantt) -> Style {
    let mut style = Style::default();
    if let Some(marker) = &gantt.today_marker {
        style.extend(&Style::parse(marker));
    }
    style
}

#[cfg(feature = "layout")]
/// A task's name in cells, prefixed with its state (`!` critical, `✓` done, `▸` active).
fn cell_name(task: &Task) -> String {
    let marker = match task.state() {
        TaskState::Done | TaskState::CriticalDone => "✓ ",
        TaskState::Active | TaskState::CriticalActive => "▸ ",
        _ => "",
    };
    let crit = if task.crit { "!" } else { "" };
    format!("{crit}{marker}{}", task.name)
}

#[allow(
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation
)] // Cell math on small values.
#[cfg(feature = "layout")]
fn layout_cells(gantt: &Gantt, config: &Config) -> Scene {
    let compact = is_compact(config);
    let (row_of, section_rows) = rows(gantt, compact);
    let label_w = gantt
        .tasks
        .iter()
        .filter(|t| !t.vert)
        .map(|t| str_cells(&cell_name(t)) + 2)
        .chain(gantt.sections.iter().map(|s| str_cells(s)))
        .max()
        .unwrap_or(4)
        .clamp(4, 28);
    let chart_x = (label_w + 2) as f64;
    let chart_c: f64 = 60.0;
    let (t0, t1) = time_range(gantt);
    let col_of = |t: i64| chart_x + ((t - t0) as f64 / (t1 - t0) as f64 * chart_c).floor();
    let mut scene = Scene {
        units: crate::scene::Units::Cells,
        ..Scene::default()
    };
    let mut y = 0.0;
    let total_w = chart_x + chart_c + 1.0;
    if let Some(title) = &gantt.title {
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(total_w / 2.0, 0.5),
            anchor: Anchor::Middle,
            label: Label::plain(title),
            role: Role::Title,
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
        y += 2.0;
    }
    // Axis: labels row, then a ruler with tick marks.
    let sample = str_cells(&format_time(
        t0,
        gantt.axis_format.as_deref().unwrap_or("%Y-%m-%d"),
    )) as f64
        + 2.0;
    let (tick_times, interval) = ticks(
        t0,
        t1,
        (chart_c / sample.max(4.0)) as i64,
        gantt.tick_interval,
        gantt.week_start,
    );
    let pattern = gantt
        .axis_format
        .clone()
        .unwrap_or_else(|| default_axis_format(interval).to_string());
    let labels_y = y + 0.5;
    let ruler_y = y + 1.0;
    let mut last_end = f64::NEG_INFINITY;
    let mut tick_cols = Vec::new();
    for &t in &tick_times {
        let col = col_of(t);
        let text = format_time(t, &pattern);
        let width = str_cells(&text) as f64;
        let start = (col - (width / 2.0).floor())
            .max(chart_x)
            .min(total_w - width);
        if start > last_end {
            scene.items.push(text_item(
                start,
                labels_y,
                Anchor::Start,
                &text,
                Role::MutedText,
            ));
            last_end = start + width;
        }
        tick_cols.push(col);
    }
    scene.items.push(Item::Line(LineItem {
        from: Point::new(chart_x, ruler_y),
        to: Point::new(chart_x + chart_c, ruler_y),
        role: Role::Axis,
        ..LineItem::default()
    }));
    y += 2.0;
    // Rows: each section takes a header row, then its task rows.
    let mut row_y: BTreeMap<usize, f64> = BTreeMap::new();
    let mut header_rows = Vec::new();
    let mut current = y;
    let max_row = row_of
        .iter()
        .copied()
        .max()
        .map_or(0, |m| m + 1)
        .max(section_rows.last().map_or(0, |(f, n)| f + n));
    for row in 0..max_row {
        if let Some(section) = section_rows.iter().position(|(first, _)| *first == row) {
            header_rows.push((section, current));
            current += 1.0;
        }
        row_y.insert(row, current);
        current += 1.0;
    }
    let bottom = current;
    for &col in &tick_cols {
        scene.items.push(Item::Line(LineItem {
            from: Point::new(col, ruler_y),
            to: Point::new(col, bottom - 1.0),
            line: LineKind::Dotted,
            role: Role::Grid,
            ..LineItem::default()
        }));
    }
    for (section, row) in header_rows {
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(0.0, row + 0.5),
            anchor: Anchor::Start,
            label: Label::plain(&truncate(&gantt.sections[section], label_w)),
            role: Role::Series(u8::try_from(section % 12).unwrap_or(0)),
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
    }
    for (i, task) in gantt.tasks.iter().enumerate() {
        if task.vert {
            let col = col_of(task.start);
            scene.items.push(Item::Line(LineItem {
                from: Point::new(col, ruler_y),
                to: Point::new(col, bottom - 1.0),
                line: LineKind::Thick,
                role: Role::Highlight,
                ..LineItem::default()
            }));
            scene.items.push(text_item(
                col,
                bottom + 0.5,
                Anchor::Start,
                &task.name,
                Role::Highlight,
            ));
            continue;
        }
        let row = row_y.get(&row_of[i]).copied().unwrap_or(0.0);
        let name = cell_name(task);
        if !compact {
            scene.items.push(text_item(
                1.0,
                row + 0.5,
                Anchor::Start,
                &truncate(&name, label_w - 1),
                Role::Text,
            ));
        }
        let role = Role::Task(task.state());
        if task.milestone {
            let col = col_of(task.start + (task.end - task.start) / 2);
            scene
                .items
                .push(text_item(col, row + 0.5, Anchor::Start, "◆", role));
            if compact {
                scene.items.push(text_item(
                    col + 2.0,
                    row + 0.5,
                    Anchor::Start,
                    &task.name,
                    Role::Text,
                ));
            }
            continue;
        }
        let (c0, c1) = (col_of(task.start), col_of(task.end));
        let width = (c1 - c0).max(1.0);
        scene.items.push(Item::Rect(RectItem {
            rect: Rect::new(c0, row, width, 1.0),
            role,
            ..RectItem::default()
        }));
        if compact {
            scene.items.push(text_item(
                c0 + width + 1.0,
                row + 0.5,
                Anchor::Start,
                &name,
                Role::Text,
            ));
        }
    }
    if let Some(today) = today_in_range(gantt, t0, t1) {
        let col = col_of(today);
        scene.items.push(Item::Line(LineItem {
            from: Point::new(col, ruler_y),
            to: Point::new(col, bottom - 1.0),
            role: Role::Highlight,
            style: today_style(gantt),
            ..LineItem::default()
        }));
    }
    let has_vert = gantt.tasks.iter().any(|t| t.vert);
    let longest_vert = gantt
        .tasks
        .iter()
        .filter(|t| t.vert)
        .map(|t| col_of(t.start) + str_cells(&t.name) as f64)
        .fold(0.0, f64::max);
    let longest_compact = if compact {
        gantt
            .tasks
            .iter()
            .map(|t| col_of(t.end) + str_cells(&t.name) as f64 + 4.0)
            .fold(0.0, f64::max)
    } else {
        0.0
    };
    scene.width = total_w.max(longest_vert).max(longest_compact);
    scene.height = bottom + if has_vert { 1.0 } else { 0.0 };
    scene
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn gantt(source: &str) -> Gantt {
        parse(&preprocess(source).unwrap()).unwrap()
    }

    #[cfg(feature = "layout")]
    fn gantt_with(source: &str, options: &crate::ParseOptions) -> Gantt {
        match crate::parse_with(source, options).unwrap().diagram {
            crate::Diagram::Gantt(gantt) => gantt,
            other => panic!("not a gantt: {other:?}"),
        }
    }

    #[cfg(feature = "layout")]
    #[test]
    fn today_comes_from_the_caller_or_configuration_never_a_clock() {
        let source = "gantt\n    todayMarker stroke:#00f\n    A : 2024-01-01, 5d";
        assert_eq!(gantt(source).today, None);
        let today = parse_date("2024-01-03", "YYYY-MM-DD").unwrap();
        let options = crate::ParseOptions { today: Some(today) };
        let with_today = gantt_with(source, &options);
        assert_eq!(with_today.today, Some(today));
        let scene = layout(&with_today, &Config::default(), &Metrics::pixels());
        assert!(
            scene.items.iter().any(
                |item| matches!(item, Item::Line(line) if line.style.get("stroke") == Some("#00f"))
            ),
            "today line drawn with the todayMarker style"
        );
        let off = gantt_with(
            "gantt\n    todayMarker off\n    A : 2024-01-01, 5d",
            &options,
        );
        let scene = layout(&off, &Config::default(), &Metrics::cells());
        assert!(
            !scene
                .items
                .iter()
                .any(|item| matches!(item, Item::Line(line) if line.role == Role::Highlight))
        );
        // An undated first task starts today, and is an error without one.
        assert!(crate::parse("gantt\n    A : 2d").is_err());
        assert_eq!(
            gantt_with("gantt\n    A : 2d", &options).tasks[0].start,
            today
        );
        let configured = gantt(
            "---\nconfig:\n  gantt:\n    today: 2024-01-03\n---\ngantt\n    A : 2024-01-01, 5d",
        );
        assert_eq!(configured.today, Some(today));
    }

    #[test]
    fn calendar_round_trips() {
        for days in [-800_000, -1, 0, 59, 11_016, 19_723, 2_932_896] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(weekday(0), 4);
        assert_eq!(civil_from_days(days_from_civil(2024, 2, 29)), (2024, 2, 29));
        assert_eq!(
            add_months(days_from_civil(2024, 1, 31) * DAY, 1),
            days_from_civil(2024, 2, 29) * DAY
        );
    }

    #[test]
    fn dates_and_formats() {
        let t = parse_date("2014-01-06", "YYYY-MM-DD").unwrap();
        assert_eq!(format_time(t, "%Y-%m-%d %a %b"), "2014-01-06 Mon Jan");
        assert_eq!(parse_date("06-01-2014", "DD-MM-YYYY"), Some(t));
        assert_eq!(parse_date("1389000000", "X"), Some(1_389_000_000_000));
        assert_eq!(
            parse_date("2014-01-06 13:30", "YYYY-MM-DD HH:mm"),
            Some(t + 13 * HOUR + 30 * MINUTE)
        );
        assert_eq!(parse_date("Jan 6th 2014", "MMM Do YYYY"), Some(t));
        assert!(parse_date("2014-13-01", "YYYY-MM-DD").is_none());
        assert_eq!(parse_duration("1.5d"), Some(Duration::Millis(36 * HOUR)));
        assert_eq!(parse_duration("2M"), Some(Duration::Months(2)));
    }

    #[test]
    fn tasks_resolve() {
        let g = gantt(
            "gantt\n dateFormat YYYY-MM-DD\n excludes weekends\n section A\n a1 :done, a1, 2014-01-06, 3d\n a2 :active, a2, after a1, 2d\n m :milestone, m1, 2014-01-10, 0d\n section B\n b :crit, b1, after a2, until m1\n c : 1d\n",
        );
        let day = |y, m, d| days_from_civil(y, m, d) * DAY;
        assert_eq!(g.tasks[0].end, day(2014, 1, 9));
        assert_eq!(g.tasks[1].start, day(2014, 1, 9));
        // Two working days from Thursday skip the weekend.
        assert_eq!(g.tasks[1].end, day(2014, 1, 11));
        let g2 = gantt("gantt\n excludes weekends\n a : 2014-01-10, 2d");
        assert_eq!(g2.tasks[0].end, day(2014, 1, 14));
        assert!(g.tasks[2].milestone);
        assert_eq!(g.tasks[3].state(), TaskState::Critical);
        assert_eq!(g.tasks[3].end, g.tasks[3].start.max(day(2014, 1, 10)));
        assert_eq!(g.tasks[4].start, g.tasks[3].end);
        assert_eq!(g.tasks[3].section, Some(1));
    }

    #[test]
    fn errors() {
        let bad = |s: &str| parse(&preprocess(s).unwrap()).unwrap_err().message;
        assert!(bad("gantt\n a : after nope, 1d").contains("unknown task id"));
        assert!(bad("gantt\n a : 2020-01-01, banana").contains("banana"));
        assert!(bad("gantt\n a : 1d").contains("start date"));
        assert!(bad("gantt\n a : a, after b, 1d\n b : b, after a, 1d").contains("itself"));
    }
}
