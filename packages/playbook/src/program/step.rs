//! The playbook steps that start, drive and check programs, as both playbook
//! formats read them.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use bmux_error::{Context as _, Result, bail, ensure};

use crate::escape::{bytes_to_c_escaped, escape_single_quote};
use crate::types::SplitDirection;

/// The programs a playbook can start by name.
pub const BUILTIN_PROGRAMS: [&str; 7] = [
    "editor",
    "log",
    "pager",
    "processes",
    "progress",
    "prompt",
    "showcase",
];

/// The wall clock of a program whose playbook states none: 2025-01-01T12:00:00.
pub const DEFAULT_CLOCK_MS: u64 = 1_735_732_800_000;

/// Where a program comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgramSource {
    /// One of [`BUILTIN_PROGRAMS`].
    Builtin(String),
    /// The program file a `@resource` names.
    Resource(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartProgram {
    pub source: ProgramSource,
    /// Open a pane of its own beside the target; without it the program takes
    /// the target pane's place.
    pub split: Option<SplitDirection>,
    pub pane: Option<u32>,
    pub seed: u64,
    /// Milliseconds since 1970, in the program's own (zoneless) wall clock.
    pub clock_ms: u64,
    /// The program's clock follows the machine's instead of `advance`.
    pub real_time: bool,
    pub data: BTreeMap<String, String>,
}

/// How a program should have ended, or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgramState {
    Running,
    /// Ended by itself, with this code when one is given.
    Exited(Option<i32>),
    /// Ended by a signal, by this one when one is given.
    Killed(Option<ProgramSignal>),
}

/// Signals a playbook can send, by the names `kill` knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramSignal {
    Hup,
    Int,
    Quit,
    Kill,
    Usr1,
    Usr2,
    Term,
    /// Only ever the end of a crash; no step sends it.
    Segv,
}

impl ProgramSignal {
    pub const ALL: [Self; 8] = [
        Self::Hup,
        Self::Int,
        Self::Quit,
        Self::Kill,
        Self::Usr1,
        Self::Usr2,
        Self::Term,
        Self::Segv,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Hup => "HUP",
            Self::Int => "INT",
            Self::Quit => "QUIT",
            Self::Kill => "KILL",
            Self::Usr1 => "USR1",
            Self::Usr2 => "USR2",
            Self::Term => "TERM",
            Self::Segv => "SEGV",
        }
    }

    /// # Errors
    /// The name is not one of a signal above.
    pub fn parse(name: &str) -> Result<Self> {
        let upper = name.to_ascii_uppercase();
        let short = upper.strip_prefix("SIG").unwrap_or(&upper);
        Self::ALL
            .into_iter()
            .find(|signal| signal.name() == short)
            .with_context(|| {
                format!("unknown signal '{name}'; use HUP, INT, QUIT, KILL, USR1, USR2 or TERM")
            })
    }
}

/// A step that concerns a program started with `start-program`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgramStep {
    Start(StartProgram),
    /// Let this much of the program's time pass.
    Advance {
        ms: u64,
        pane: Option<u32>,
    },
    /// Change values the program shows; an empty one takes a value away.
    Data {
        values: BTreeMap<String, String>,
        pane: Option<u32>,
    },
    Signal {
        signal: ProgramSignal,
        pane: Option<u32>,
    },
    /// Write `bytes` of output every `ms` of the program's time; 0 ms ends it.
    Slow {
        ms: u64,
        bytes: usize,
        pane: Option<u32>,
    },
    Crash {
        pane: Option<u32>,
    },
    Exit {
        code: i32,
        pane: Option<u32>,
    },
    Assert {
        state: ProgramState,
        pane: Option<u32>,
    },
}

/// Output bytes per piece of a slow program unless a playbook says otherwise.
const DEFAULT_SLOW_BYTES: usize = 64;

/// The prefix of an argument that gives a program data.
pub(crate) const DATA_PREFIX: &str = "data.";

impl ProgramStep {
    /// Whether `action` is one of these steps.
    #[must_use]
    pub fn handles(action: &str) -> bool {
        matches!(
            action,
            "start-program"
                | "advance"
                | "program-data"
                | "program-signal"
                | "program-slow"
                | "program-crash"
                | "program-exit"
                | "assert-program"
        )
    }

    /// Read the step `action` from its arguments. Both formats come here, so
    /// they accept the same and reject the same.
    ///
    /// # Errors
    /// An argument is missing, unknown or malformed.
    pub fn parse(action: &str, args: BTreeMap<String, String>) -> Result<Self> {
        let mut args = Args { action, args };
        let pane = args.number("pane")?;
        let step = match action {
            "start-program" => Self::Start(parse_start(&mut args, pane)?),
            "advance" => Self::Advance {
                ms: args.required("ms")?,
                pane,
            },
            "program-data" => {
                let values = args.data();
                ensure!(!values.is_empty(), "program-data requires data.NAME=VALUE");
                Self::Data { values, pane }
            }
            "program-signal" => {
                let signal = args
                    .take("signal")
                    .context("program-signal requires 'signal'")?;
                let signal = ProgramSignal::parse(&signal)?;
                ensure!(
                    signal != ProgramSignal::Segv,
                    "program-crash ends a program as a memory fault does"
                );
                Self::Signal { signal, pane }
            }
            "program-slow" => {
                let ms = args.required("ms")?;
                let bytes = args.number("bytes")?.unwrap_or(DEFAULT_SLOW_BYTES);
                ensure!(bytes > 0, "program-slow bytes must be at least 1");
                Self::Slow { ms, bytes, pane }
            }
            "program-crash" => Self::Crash { pane },
            "program-exit" => Self::Exit {
                code: exit_code(args.number("code")?.unwrap_or(0))?,
                pane,
            },
            "assert-program" => Self::Assert {
                state: parse_state(&mut args)?,
                pane,
            },
            other => bail!("unknown program action: {other}"),
        };
        args.finish()?;
        Ok(step)
    }

    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Start(_) => "start-program",
            Self::Advance { .. } => "advance",
            Self::Data { .. } => "program-data",
            Self::Signal { .. } => "program-signal",
            Self::Slow { .. } => "program-slow",
            Self::Crash { .. } => "program-crash",
            Self::Exit { .. } => "program-exit",
            Self::Assert { .. } => "assert-program",
        }
    }

    /// The pane the step names, if it names one.
    #[must_use]
    pub const fn pane(&self) -> Option<u32> {
        match self {
            Self::Start(StartProgram { pane, .. })
            | Self::Advance { pane, .. }
            | Self::Data { pane, .. }
            | Self::Signal { pane, .. }
            | Self::Slow { pane, .. }
            | Self::Crash { pane }
            | Self::Exit { pane, .. }
            | Self::Assert { pane, .. } => *pane,
        }
    }

    /// The step as a line of the playbook language.
    #[must_use]
    pub fn to_dsl(&self) -> String {
        let mut line = self.name().to_owned();
        let mut arg = |key: &str, value: &dyn std::fmt::Display| {
            // Writing to a string cannot fail.
            let _ = write!(line, " {key}={value}");
        };
        match self {
            Self::Start(start) => {
                match &start.source {
                    ProgramSource::Builtin(name) => arg("name", name),
                    ProgramSource::Resource(name) => {
                        arg("resource", &format!("'{}'", escape_single_quote(name)));
                    }
                }
                match start.split {
                    None => {}
                    Some(SplitDirection::Vertical) => arg("split", &"vertical"),
                    Some(SplitDirection::Horizontal) => arg("split", &"horizontal"),
                }
                if start.seed != 0 {
                    arg("seed", &start.seed);
                }
                if start.clock_ms != DEFAULT_CLOCK_MS {
                    arg("clock", &format_clock(start.clock_ms));
                }
                if start.real_time {
                    arg("time", &"real");
                }
                data_args(&start.data, &mut arg);
            }
            Self::Advance { ms, .. } => arg("ms", ms),
            Self::Data { values, .. } => data_args(values, &mut arg),
            Self::Signal { signal, .. } => arg("signal", &signal.name()),
            Self::Slow { ms, bytes, .. } => {
                arg("ms", ms);
                if *bytes != DEFAULT_SLOW_BYTES {
                    arg("bytes", bytes);
                }
            }
            Self::Crash { .. } => {}
            Self::Exit { code, .. } => arg("code", code),
            Self::Assert { state, .. } => match state {
                ProgramState::Running => arg("state", &"running"),
                ProgramState::Exited(code) => {
                    arg("state", &"exited");
                    if let Some(code) = code {
                        arg("code", code);
                    }
                }
                ProgramState::Killed(signal) => {
                    arg("state", &"killed");
                    if let Some(signal) = signal {
                        arg("signal", &signal.name());
                    }
                }
            },
        }
        if let Some(pane) = self.pane() {
            arg("pane", &pane);
        }
        line
    }
}

fn parse_start(args: &mut Args<'_>, pane: Option<u32>) -> Result<StartProgram> {
    let source = match (args.take("name"), args.take("resource")) {
        (Some(name), None) => {
            ensure!(
                BUILTIN_PROGRAMS.contains(&name.as_str()),
                "unknown program '{name}'; bmux brings {}; start one of your own with resource=NAME",
                BUILTIN_PROGRAMS.join(", ")
            );
            ProgramSource::Builtin(name)
        }
        (None, Some(resource)) => ProgramSource::Resource(resource),
        _ => bail!("start-program requires either name or resource"),
    };
    let split = match args.take("split").as_deref() {
        None => None,
        Some("vertical" | "v") => Some(SplitDirection::Vertical),
        Some("horizontal" | "h") => Some(SplitDirection::Horizontal),
        Some(other) => bail!("invalid split direction: {other}"),
    };
    let real_time = match args.take("time").as_deref() {
        None | Some("manual") => false,
        Some("real") => true,
        Some(other) => bail!("time must be 'manual' or 'real', got '{other}'"),
    };
    Ok(StartProgram {
        source,
        split,
        pane,
        seed: args.number("seed")?.unwrap_or(0),
        clock_ms: args
            .take("clock")
            .map_or(Ok(DEFAULT_CLOCK_MS), |clock| parse_clock(&clock))?,
        real_time,
        data: args.data(),
    })
}

fn parse_state(args: &mut Args<'_>) -> Result<ProgramState> {
    let state = args
        .take("state")
        .context("assert-program requires 'state'")?;
    let code = args.number("code")?;
    let signal = args
        .take("signal")
        .map(|signal| ProgramSignal::parse(&signal))
        .transpose()?;
    Ok(match (state.as_str(), code, signal) {
        ("running", None, None) => ProgramState::Running,
        ("exited", code, None) => ProgramState::Exited(code),
        ("killed", None, signal) => ProgramState::Killed(signal),
        ("running" | "exited" | "killed", ..) => {
            bail!("code goes with state=exited and signal with state=killed")
        }
        (other, ..) => bail!("state must be running, exited or killed, got '{other}'"),
    })
}

fn data_args(data: &BTreeMap<String, String>, arg: &mut impl FnMut(&str, &dyn std::fmt::Display)) {
    for (key, value) in data {
        arg(
            &format!("{DATA_PREFIX}{key}"),
            &format!("'{}'", escape_text(value)),
        );
    }
}

/// `text` for a quoted argument that is read with C escapes; printable text of
/// any script stays readable.
pub(crate) fn escape_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\\' {
            // Before the closing quote a backslash would escape it.
            escaped.push_str("\\x5c");
        } else if c.is_ascii() {
            let mut buffer = [0; 4];
            escaped.push_str(&bytes_to_c_escaped(c.encode_utf8(&mut buffer).as_bytes()));
        } else {
            escaped.push(c);
        }
    }
    escaped
}

/// An exit code a process can end with.
pub(crate) fn exit_code(code: i64) -> Result<i32> {
    ensure!(
        (0..=255).contains(&code),
        "exit code must be between 0 and 255, got {code}"
    );
    Ok(i32::try_from(code)?)
}

struct Args<'a> {
    action: &'a str,
    args: BTreeMap<String, String>,
}

impl Args<'_> {
    fn take(&mut self, key: &str) -> Option<String> {
        self.args.remove(key)
    }

    fn number<T>(&mut self, key: &str) -> Result<Option<T>>
    where
        T: std::str::FromStr,
        T::Err: std::error::Error + Send + Sync + 'static,
    {
        self.take(key)
            .map(|value| {
                value
                    .parse()
                    .with_context(|| format!("{}: invalid {key} '{value}'", self.action))
            })
            .transpose()
    }

    fn required<T>(&mut self, key: &str) -> Result<T>
    where
        T: std::str::FromStr,
        T::Err: std::error::Error + Send + Sync + 'static,
    {
        self.number(key)?
            .with_context(|| format!("{} requires '{key}'", self.action))
    }

    fn data(&mut self) -> BTreeMap<String, String> {
        let mut data = BTreeMap::new();
        self.args.retain(|key, value| {
            let Some(name) = key.strip_prefix(DATA_PREFIX) else {
                return true;
            };
            data.insert(name.to_owned(), std::mem::take(value));
            false
        });
        data
    }

    fn finish(self) -> Result<()> {
        if let Some(key) = self.args.keys().next() {
            bail!("{} does not take '{key}'", self.action);
        }
        Ok(())
    }
}

const DAY_SECONDS: u64 = 86_400;

/// Milliseconds since 1970 of a `YYYY-MM-DDTHH:MM:SS` wall clock.
fn parse_clock(text: &str) -> Result<u64> {
    let numbers = |text: &str, separator: char| -> Option<[u64; 3]> {
        let parts = text
            .split(separator)
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        parts.try_into().ok()
    };
    let parsed = (|| {
        let (date, time) = text.split_once(['T', ' '])?;
        let [year, month, day] = numbers(date, '-')?;
        let [hour, minute, second] = numbers(time, ':')?;
        let plausible = (1970..=9999).contains(&year)
            && (1..=12).contains(&month)
            && (1..=31).contains(&day)
            && hour < 24
            && minute < 60
            && second < 60;
        if !plausible {
            return None;
        }
        let days = days_from_civil(year, month, day);
        // A day its month lacks comes back as another date.
        (civil_from_days(days) == (year, month, day))
            .then_some((days * DAY_SECONDS + hour * 3600 + minute * 60 + second) * 1000)
    })();
    parsed.with_context(|| format!("invalid clock '{text}'; expected YYYY-MM-DDTHH:MM:SS"))
}

fn format_clock(ms: u64) -> String {
    let time = WallClock::at(ms);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        time.year, time.month, time.day, time.hour, time.minute, time.second
    )
}

/// Days since 1970 of a date from 1970 on, by the proleptic Gregorian calendar.
const fn days_from_civil(year: u64, month: u64, day: u64) -> u64 {
    // Years start in March, so that a leap day is a year's last.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let year_of_era = year % 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

const fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let days = days + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// A wall clock's date and time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WallClock {
    pub year: u64,
    pub month: u64,
    pub day: u64,
    pub hour: u64,
    pub minute: u64,
    pub second: u64,
}

impl WallClock {
    pub(crate) const fn at(ms: u64) -> Self {
        let seconds = ms / 1000;
        let (year, month, day) = civil_from_days(seconds / DAY_SECONDS);
        Self {
            year,
            month,
            day,
            hour: seconds % DAY_SECONDS / 3600,
            minute: seconds % 3600 / 60,
            second: seconds % 60,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn clocks_round_trip_and_reject_what_no_calendar_has() {
        for text in [
            "1970-01-01T00:00:00",
            "2000-02-29T23:59:59",
            "2025-01-01T12:00:00",
            "2100-12-31T06:07:08",
        ] {
            assert_eq!(format_clock(parse_clock(text).unwrap()), text);
        }
        assert_eq!(
            parse_clock("2025-01-01T12:00:00").unwrap(),
            DEFAULT_CLOCK_MS
        );
        for text in [
            "2025-02-29T00:00:00",
            "2025-13-01T00:00:00",
            "1969-12-31T23:59:59",
            "2025-01-01",
            "2025-01-01T24:00:00",
            "noon",
        ] {
            assert!(parse_clock(text).is_err(), "{text}");
        }
    }

    #[test]
    fn steps_survive_being_written_as_dsl() {
        for line in [
            "start-program name=processes",
            "start-program name=log split=horizontal seed=7 clock=2030-05-06T07:08:09 time=real data.line='it\\'s \\e[1m 漢' pane=2",
            "start-program resource='MINE'",
            "advance ms=1500 pane=1",
            "program-data data.a='1' data.b=''",
            "program-signal signal=TERM",
            "program-slow ms=10 bytes=3",
            "program-slow ms=0",
            "program-crash pane=2",
            "program-exit code=3",
            "assert-program state=running",
            "assert-program state=exited code=3",
            "assert-program state=killed signal=SEGV pane=1",
        ] {
            let action = crate::parse_dsl::parse_action_line(line).unwrap();
            assert_eq!(action.to_dsl(), line);
        }
    }

    #[test]
    fn mistakes_are_named() {
        for (action, given, message) in [
            ("start-program", args(&[]), "either name or resource"),
            (
                "start-program",
                args(&[("name", "htop")]),
                "unknown program",
            ),
            (
                "start-program",
                args(&[("name", "log"), ("sede", "1")]),
                "does not take 'sede'",
            ),
            ("advance", args(&[]), "requires 'ms'"),
            ("program-data", args(&[]), "requires data"),
            (
                "program-exit",
                args(&[("code", "256")]),
                "between 0 and 255",
            ),
            (
                "program-signal",
                args(&[("signal", "STOP")]),
                "unknown signal",
            ),
            (
                "assert-program",
                args(&[("state", "running"), ("code", "1")]),
                "code goes with",
            ),
        ] {
            let error = ProgramStep::parse(action, given).unwrap_err().to_string();
            assert!(error.contains(message), "{action}: {error}");
        }
    }
}
