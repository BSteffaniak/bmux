//! TOML dates and times: offset date-times, local date-times, local dates and local times.

use std::fmt;
use std::str::FromStr;

/// A TOML date-time. Which parts are present tells its kind: date, time and offset (an
/// offset date-time), date and time (local date-time), date only, or time only.
#[derive(PartialEq, Eq, PartialOrd, Ord, Copy, Clone, Debug)]
pub struct Datetime {
    pub date: Option<Date>,
    pub time: Option<Time>,
    pub offset: Option<Offset>,
}

/// A calendar date.
#[derive(PartialEq, Eq, PartialOrd, Ord, Copy, Clone, Debug)]
pub struct Date {
    pub year: u16,
    pub month: u8,
    pub day: u8,
}

/// A time of day; seconds may be omitted.
#[derive(PartialEq, Eq, PartialOrd, Ord, Copy, Clone, Debug)]
pub struct Time {
    pub hour: u8,
    pub minute: u8,
    pub second: Option<u8>,
    pub nanosecond: Option<u32>,
}

/// A UTC offset.
#[derive(PartialEq, Eq, PartialOrd, Ord, Copy, Clone, Debug)]
pub enum Offset {
    /// `Z`.
    Z,
    /// `+HH:MM` or `-HH:MM`, in minutes east of UTC.
    Custom { minutes: i16 },
}

impl Datetime {
    const EMPTY: Self = Self {
        date: None,
        time: None,
        offset: None,
    };

    /// The placeholder an unreadable date-time decodes to while its error is reported.
    pub(crate) const fn empty() -> Self {
        Self::EMPTY
    }
}

impl From<Date> for Datetime {
    fn from(date: Date) -> Self {
        Self {
            date: Some(date),
            ..Self::EMPTY
        }
    }
}

impl From<Time> for Datetime {
    fn from(time: Time) -> Self {
        Self {
            time: Some(time),
            ..Self::EMPTY
        }
    }
}

impl fmt::Display for Datetime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(date) = &self.date {
            write!(f, "{date}")?;
        }
        if let Some(time) = &self.time {
            if self.date.is_some() {
                f.write_str("T")?;
            }
            write!(f, "{time}")?;
        }
        if let Some(offset) = &self.offset {
            write!(f, "{offset}")?;
        }
        Ok(())
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)?;
        if let Some(second) = self.second.or(self.nanosecond.map(|_| 0)) {
            write!(f, ":{second:02}")?;
        }
        if let Some(nanosecond) = self.nanosecond {
            let digits = format!("{nanosecond:09}");
            let digits = digits.trim_end_matches('0');
            write!(f, ".{}", if digits.is_empty() { "0" } else { digits })?;
        }
        Ok(())
    }
}

impl fmt::Display for Offset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Z => f.write_str("Z"),
            Self::Custom { minutes } => {
                let sign = if minutes < 0 { '-' } else { '+' };
                let minutes = minutes.unsigned_abs();
                write!(f, "{sign}{:02}:{:02}", minutes / 60, minutes % 60)
            }
        }
    }
}

/// Text that is not a TOML date-time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatetimeParseError {
    what: Option<&'static str>,
    expected: Option<&'static str>,
}

impl DatetimeParseError {
    const fn new() -> Self {
        Self {
            what: None,
            expected: None,
        }
    }

    const fn what(mut self, what: &'static str) -> Self {
        self.what = Some(what);
        self
    }

    const fn expected(mut self, expected: &'static str) -> Self {
        self.expected = Some(expected);
        self
    }
}

impl fmt::Display for DatetimeParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.what {
            Some(what) => write!(f, "invalid {what}")?,
            None => f.write_str("invalid datetime")?,
        }
        if let Some(expected) = self.expected {
            write!(f, ", expected {expected}")?;
        }
        Ok(())
    }
}

impl std::error::Error for DatetimeParseError {}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Part {
    Digits,
    Dash,
    Colon,
    Dot,
    T,
    Space,
    Z,
    Plus,
    Unknown,
}

#[derive(Copy, Clone)]
struct Piece<'s> {
    part: Part,
    text: &'s str,
}

impl Piece<'_> {
    fn is(self, part: Part) -> Result<(), DatetimeParseError> {
        if self.part == part {
            Ok(())
        } else {
            Err(DatetimeParseError::new())
        }
    }
}

#[derive(Copy, Clone)]
struct Pieces<'s> {
    rest: &'s str,
}

impl<'s> Iterator for Pieces<'s> {
    type Item = Piece<'s>;

    fn next(&mut self) -> Option<Piece<'s>> {
        let (part, len) = match self.rest.as_bytes().first()? {
            b'0'..=b'9' => (
                Part::Digits,
                self.rest
                    .bytes()
                    .position(|b| !b.is_ascii_digit())
                    .unwrap_or(self.rest.len()),
            ),
            b'-' => (Part::Dash, 1),
            b':' => (Part::Colon, 1),
            b'T' | b't' => (Part::T, 1),
            b' ' => (Part::Space, 1),
            b'Z' | b'z' => (Part::Z, 1),
            b'+' => (Part::Plus, 1),
            b'.' => (Part::Dot, 1),
            _ => (Part::Unknown, self.rest.len()),
        };
        let (text, rest) = self.rest.split_at(len);
        self.rest = rest;
        Some(Piece { part, text })
    }
}

impl Pieces<'_> {
    fn peek_part(self) -> Option<Part> {
        let mut ahead = self;
        ahead.next().map(|piece| piece.part)
    }
}

/// The next piece, which must be `part`; `what`/`expected` describe the failure.
fn expect<'s>(
    pieces: &mut Pieces<'s>,
    part: Part,
    what: Option<&'static str>,
    expected: &'static str,
) -> Result<Piece<'s>, DatetimeParseError> {
    let error = || {
        let error = DatetimeParseError::new().expected(expected);
        match what {
            Some(what) => error.what(what),
            None => error,
        }
    };
    let piece = pieces.next().ok_or_else(error)?;
    piece.is(part).map_err(|_| error())?;
    Ok(piece)
}

fn number<T: FromStr>(piece: Piece<'_>) -> Result<T, DatetimeParseError> {
    piece.text.parse().map_err(|_| DatetimeParseError::new())
}

fn require_len(
    piece: Piece<'_>,
    len: usize,
    what: &'static str,
    expected: &'static str,
) -> Result<(), DatetimeParseError> {
    if piece.text.len() == len {
        Ok(())
    } else {
        Err(DatetimeParseError::new().what(what).expected(expected))
    }
}

fn out_of_range(what: &'static str, expected: &'static str) -> DatetimeParseError {
    DatetimeParseError::new().what(what).expected(expected)
}

impl FromStr for Datetime {
    type Err = DatetimeParseError;

    fn from_str(text: &str) -> Result<Self, DatetimeParseError> {
        let mut result = Self::EMPTY;
        let mut pieces = Pieces { rest: text };
        let first = expect(&mut pieces, Part::Digits, None, "year or hour")?;
        let separator = pieces
            .next()
            .ok_or_else(|| DatetimeParseError::new().expected("`-` (YYYY-MM) or `:` (HH:MM)"))?;
        match separator.part {
            Part::Dash => result.date = Some(parse_date(first, &mut pieces)?),
            Part::Colon => pieces = Pieces { rest: text },
            _ => {
                return Err(DatetimeParseError::new().expected("`-` (YYYY-MM) or `:` (HH:MM)"));
            }
        }
        let has_time = if result.date.is_some() {
            match pieces.next() {
                Some(piece) if matches!(piece.part, Part::T | Part::Space) => true,
                Some(_) => {
                    return Err(DatetimeParseError::new()
                        .what("date-time")
                        .expected("`T` between date and time"));
                }
                None => false,
            }
        } else {
            true
        };
        if has_time {
            result.time = Some(parse_time(&mut pieces)?);
        }
        if result.date.is_some() && result.time.is_some() {
            result.offset = parse_offset(&mut pieces)?;
        }
        if !pieces.rest.is_empty() {
            return Err(DatetimeParseError::new());
        }
        Ok(result)
    }
}

fn parse_date(year: Piece<'_>, pieces: &mut Pieces<'_>) -> Result<Date, DatetimeParseError> {
    let what = Some("date");
    let month = expect(pieces, Part::Digits, what, "month")?;
    expect(pieces, Part::Dash, what, "`-` (MM-DD)")?;
    let day = expect(pieces, Part::Digits, what, "day")?;
    require_len(year, 4, "date", "a four-digit year (YYYY)")?;
    require_len(month, 2, "date", "a two-digit month (MM)")?;
    require_len(day, 2, "date", "a two-digit day (DD)")?;
    let date = Date {
        year: number(year)?,
        month: number(month)?,
        day: number(day)?,
    };
    if !(1..=12).contains(&date.month) {
        return Err(out_of_range("date", "month between 01 and 12"));
    }
    let leap = date.year.is_multiple_of(4)
        && (!date.year.is_multiple_of(100) || date.year.is_multiple_of(400));
    let (max_day, expected) = match date.month {
        2 if leap => (29, "day between 01 and 29"),
        2 => (28, "day between 01 and 28"),
        4 | 6 | 9 | 11 => (30, "day between 01 and 30"),
        _ => (31, "day between 01 and 31"),
    };
    if !(1..=max_day).contains(&date.day) {
        return Err(out_of_range("date", expected));
    }
    Ok(date)
}

fn parse_time(pieces: &mut Pieces<'_>) -> Result<Time, DatetimeParseError> {
    let what = Some("time");
    let hour = expect(pieces, Part::Digits, what, "hour")?;
    expect(pieces, Part::Colon, what, "`:` (HH:MM)")?;
    let minute = expect(pieces, Part::Digits, what, "minute")?;
    let second = if pieces.peek_part() == Some(Part::Colon) {
        pieces.next();
        Some(expect(pieces, Part::Digits, what, "second")?)
    } else {
        None
    };
    let fraction = if second.is_some() && pieces.peek_part() == Some(Part::Dot) {
        pieces.next();
        Some(expect(pieces, Part::Digits, what, "nanosecond")?)
    } else {
        None
    };
    require_len(hour, 2, "time", "a two-digit hour (HH)")?;
    require_len(minute, 2, "time", "a two-digit minute (MM)")?;
    if let Some(second) = second {
        require_len(second, 2, "time", "a two-digit second (SS)")?;
    }
    let time = Time {
        hour: number(hour)?,
        minute: number(minute)?,
        second: second.map(number).transpose()?,
        nanosecond: fraction.map(|fraction| nanoseconds(fraction.text)),
    };
    if time.hour > 23 {
        return Err(out_of_range("time", "hour between 00 and 23"));
    }
    if time.minute > 59 {
        return Err(out_of_range("time", "minute between 00 and 59"));
    }
    if time.second.unwrap_or(0) > 60 {
        return Err(out_of_range("time", "second between 00 and 60"));
    }
    if time.nanosecond.unwrap_or(0) > 999_999_999 {
        return Err(out_of_range("time", "nanoseconds overflowed"));
    }
    Ok(time)
}

fn parse_offset(pieces: &mut Pieces<'_>) -> Result<Option<Offset>, DatetimeParseError> {
    let Some(piece) = pieces.next() else {
        return Ok(None);
    };
    let sign: i16 = match piece.part {
        Part::Z => return Ok(Some(Offset::Z)),
        Part::Plus => 1,
        Part::Dash => -1,
        _ => {
            return Err(DatetimeParseError::new()
                .what("offset")
                .expected("`Z`, +OFFSET, -OFFSET"));
        }
    };
    let what = Some("offset");
    let hours = expect(pieces, Part::Digits, what, "hour")?;
    expect(pieces, Part::Colon, what, "`:` (HH:MM)")?;
    let minutes = expect(pieces, Part::Digits, what, "minute")?;
    require_len(hours, 2, "offset", "a two-digit hour (HH)")?;
    require_len(minutes, 2, "offset", "a two-digit minute (MM)")?;
    let hours: u8 = number(hours)?;
    let minutes: u8 = number(minutes)?;
    if hours > 23 {
        return Err(out_of_range("offset", "hours between 00 and 23"));
    }
    if minutes > 59 {
        return Err(out_of_range("offset", "minutes between 00 and 59"));
    }
    let total = sign * (i16::from(hours) * 60 + i16::from(minutes));
    if !(-24 * 60..=24 * 60).contains(&total) {
        return Err(DatetimeParseError::new().what("offset"));
    }
    Ok(Some(Offset::Custom { minutes: total }))
}

/// Fraction digits as nanoseconds; digits past the ninth are dropped.
fn nanoseconds(digits: &str) -> u32 {
    (0..9).fold(0, |value, index| {
        let digit = digits
            .as_bytes()
            .get(index)
            .map_or(0, |&b| u32::from(b - b'0'));
        value * 10 + digit
    })
}
