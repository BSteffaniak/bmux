//! Typed declarations: how a field's type shapes its argument and how parsed
//! values become that type.

use std::ffi::OsString;
use std::fmt::Display;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;

use crate::command::{Action, Arg, Command, PossibleValue, Rejection};
use crate::error::{Error, ErrorKind};
use crate::matches::Matches;

/// A set of arguments decoded from one command's matches.
pub trait Args: Sized {
    /// Adds these arguments (and any subcommands) to `cmd`.
    fn augment_args(cmd: Command) -> Command;

    /// Decodes parsed values.
    ///
    /// # Errors
    /// Returns an error when the matches lack a value the declaration requires.
    fn from_matches(matches: &Matches) -> Result<Self, Error>;
}

/// A choice among subcommands.
pub trait Subcommand: Sized {
    /// Adds the subcommands to `cmd`.
    fn augment_subcommands(cmd: Command) -> Command;

    /// Whether `name` selects one of these subcommands.
    fn has_subcommand(name: &str) -> bool;

    /// Decodes the selected subcommand, if it is one of these.
    ///
    /// # Errors
    /// Returns an error when the selected subcommand's values do not decode.
    fn from_subcommand(name: &str, matches: &Matches) -> Result<Option<Self>, Error>;
}

/// A whole command line.
pub trait Parser: Args {
    /// The command tree.
    fn command() -> Command;

    /// Parses a command line whose first item is the program path.
    ///
    /// # Errors
    /// Returns the help, version or usage error to print instead of running.
    fn try_parse_from<I, T>(argv: I) -> Result<Self, Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString>,
    {
        let matches = Self::command().try_get_matches_from(argv)?;
        Self::from_matches(&matches)
    }

    /// Parses this process's command line, printing help or errors and
    /// exiting when it does not describe a run.
    #[must_use]
    fn parse() -> Self {
        Self::try_parse_from(std::env::args_os()).unwrap_or_else(|error| error.exit())
    }
}

/// An enum whose variants are an argument's accepted values, named in
/// kebab case.
pub trait ValueEnum: Sized + Copy + 'static {
    /// Every variant with its identifier and documentation lines.
    fn variants() -> &'static [(Self, &'static str, &'static [&'static str])];

    /// The value users write for this variant.
    #[must_use]
    fn name(self) -> String
    where
        Self: PartialEq,
    {
        Self::variants()
            .iter()
            .find(|(variant, _, _)| *variant == self)
            .map(|(_, ident, _)| kebab_case(ident))
            .unwrap_or_default()
    }
}

/// A value type: how its values are checked and parsed.
pub trait Value: Sized {
    /// Sets how values are checked, unless the declaration already did.
    #[must_use]
    fn configure(arg: Arg) -> Arg {
        arg
    }

    /// Parses a value that passed [`Self::configure`]'s checks.
    ///
    /// # Errors
    /// Returns why the value is refused.
    fn parse(value: &str) -> Result<Self, Rejection>;
}

impl Value for String {
    fn parse(value: &str) -> Result<Self, Rejection> {
        Ok(value.to_owned())
    }
}

impl Value for PathBuf {
    fn configure(arg: Arg) -> Arg {
        arg.check_if_unchecked(|value| Self::parse(value).map(drop))
    }

    fn parse(value: &str) -> Result<Self, Rejection> {
        if value.is_empty() {
            Err(Rejection::Missing)
        } else {
            Ok(Self::from(value))
        }
    }
}

impl Value for OsString {
    fn parse(value: &str) -> Result<Self, Rejection> {
        Ok(Self::from(value))
    }
}

/// `true` or `false`, as an option's value (`--probe=false`).
impl Value for bool {
    fn configure(arg: Arg) -> Arg {
        if arg.has_value_rules() {
            return arg;
        }
        arg.possible_values([PossibleValue::new("true"), PossibleValue::new("false")])
    }

    fn parse(value: &str) -> Result<Self, Rejection> {
        match value {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(Rejection::Reason(format!("invalid value '{value}'"))),
        }
    }
}

/// Values parsed with [`FromStr`], rejected with its error's text.
macro_rules! from_str_values {
    ($($ty:ty),* $(,)?) => {$(
        impl Value for $ty {
            fn configure(arg: Arg) -> Arg {
                arg.check_if_unchecked(|value| <Self as Value>::parse(value).map(drop))
            }

            fn parse(value: &str) -> Result<Self, Rejection> {
                from_str(value)
            }
        }
    )*};
}

from_str_values!(usize, isize, f32, f64, IpAddr, SocketAddr, u64, u128, char);

/// Integers read as `i64` and then bounded by their type's range.
macro_rules! bounded_values {
    ($($ty:ty),* $(,)?) => {$(
        impl Value for $ty {
            fn configure(arg: Arg) -> Arg {
                arg.check_if_unchecked(|value| <Self as Value>::parse(value).map(drop))
            }

            fn parse(value: &str) -> Result<Self, Rejection> {
                bounded(value, i64::from(<$ty>::MIN), i64::from(<$ty>::MAX))
                    .and_then(|wide| <$ty>::try_from(wide).map_err(|error| Rejection::Reason(error.to_string())))
            }
        }
    )*};
}

bounded_values!(u8, u16, u32, i8, i16, i32, i64);

fn from_str<T: FromStr>(value: &str) -> Result<T, Rejection>
where
    T::Err: Display,
{
    value
        .parse()
        .map_err(|error: T::Err| Rejection::Reason(error.to_string()))
}

fn bounded(value: &str, min: i64, max: i64) -> Result<i64, Rejection> {
    let wide = from_str::<i64>(value)?;
    if (min..=max).contains(&wide) {
        Ok(wide)
    } else {
        Err(Rejection::Reason(format!("{wide} is not in {min}..={max}")))
    }
}

impl<T: ValueEnum> Value for T {
    fn configure(arg: Arg) -> Arg {
        if arg.has_value_rules() {
            return arg;
        }
        arg.possible_values(
            T::variants()
                .iter()
                .map(|(_, ident, docs)| PossibleValue::new(kebab_case(ident)).doc(docs)),
        )
    }

    fn parse(value: &str) -> Result<Self, Rejection> {
        T::variants()
            .iter()
            .find(|(_, ident, _)| kebab_eq(ident, value))
            .map(|(variant, _, _)| *variant)
            .ok_or_else(|| Rejection::Reason(format!("invalid value '{value}'")))
    }
}

/// How a field's type shapes its argument and reads its values.
pub trait Field: Sized {
    /// Completes a declaration: action, whether it is required, value checks.
    #[must_use]
    fn declare(arg: Arg) -> Arg;

    /// Reads the field from parsed values.
    ///
    /// # Errors
    /// Returns an error when a required value is absent or malformed.
    fn decode(matches: &Matches, id: &str) -> Result<Self, Error>;
}

impl Field for bool {
    fn declare(arg: Arg) -> Arg {
        arg.action_if_unset(Action::Flag)
    }

    fn decode(matches: &Matches, id: &str) -> Result<Self, Error> {
        Ok(matches.flag(id))
    }
}

fn decode_error(id: &str, rejection: Rejection) -> Error {
    let reason = match rejection {
        Rejection::Reason(reason) => reason,
        Rejection::Missing => "missing value".to_owned(),
    };
    let message = format!("error: argument '{id}' did not decode: {reason}\n");
    Error::render(ErrorKind::ValueValidation, |_| message.clone())
}

fn decode_one<T: Value>(matches: &Matches, id: &str) -> Result<Option<T>, Error> {
    matches
        .value(id)
        .map(|value| T::parse(value).map_err(|rejection| decode_error(id, rejection)))
        .transpose()
}

fn decode_all<T: Value>(matches: &Matches, id: &str) -> Result<Option<Vec<T>>, Error> {
    matches
        .values(id)
        .map(|values| {
            values
                .iter()
                .map(|value| T::parse(value).map_err(|rejection| decode_error(id, rejection)))
                .collect()
        })
        .transpose()
}

/// Plain single values: required unless they have a default.
macro_rules! single_fields {
    ($($ty:ty),* $(,)?) => {$(
        impl Field for $ty {
            fn declare(arg: Arg) -> Arg {
                let required = !arg.has_default();
                <$ty as Value>::configure(arg.action_if_unset(Action::Set).required_if_unset(required))
            }

            fn decode(matches: &Matches, id: &str) -> Result<Self, Error> {
                decode_one(matches, id)?.ok_or_else(|| decode_error(id, Rejection::Missing))
            }
        }
    )*};
}

single_fields!(
    String, OsString, PathBuf, usize, isize, f32, f64, IpAddr, SocketAddr, u64, u128, char, u8,
    u16, u32, i8, i16, i32, i64
);

/// Wraps a value enum so it can be a plain field.
impl<T: ValueEnum> Field for T {
    fn declare(arg: Arg) -> Arg {
        let required = !arg.has_default();
        T::configure(arg.action_if_unset(Action::Set).required_if_unset(required))
    }

    fn decode(matches: &Matches, id: &str) -> Result<Self, Error> {
        decode_one(matches, id)?.ok_or_else(|| decode_error(id, Rejection::Missing))
    }
}

impl<T: Value> Field for Option<T> {
    fn declare(arg: Arg) -> Arg {
        T::configure(arg.action_if_unset(Action::Set))
    }

    fn decode(matches: &Matches, id: &str) -> Result<Self, Error> {
        decode_one(matches, id)
    }
}

impl<T: Value> Field for Vec<T> {
    fn declare(arg: Arg) -> Arg {
        T::configure(arg.action_if_unset(Action::Append))
    }

    fn decode(matches: &Matches, id: &str) -> Result<Self, Error> {
        Ok(decode_all(matches, id)?.unwrap_or_default())
    }
}

impl<T: Value> Field for Option<Vec<T>> {
    fn declare(arg: Arg) -> Arg {
        T::configure(arg.action_if_unset(Action::Append))
    }

    fn decode(matches: &Matches, id: &str) -> Result<Self, Error> {
        decode_all(matches, id)
    }
}

/// A field holding the selected subcommand.
pub trait SubcommandField: Sized {
    /// Adds the subcommands, making one required unless the field is optional.
    #[must_use]
    fn augment(cmd: Command) -> Command;

    /// Decodes the selected subcommand.
    ///
    /// # Errors
    /// Returns an error when a required subcommand is absent.
    fn decode(matches: &Matches) -> Result<Self, Error>;
}

fn selected<T: Subcommand>(matches: &Matches) -> Result<Option<T>, Error> {
    match matches.subcommand() {
        Some((name, sub)) => T::from_subcommand(name, sub),
        None => Ok(None),
    }
}

impl<T: Subcommand> SubcommandField for T {
    fn augment(cmd: Command) -> Command {
        T::augment_subcommands(cmd)
            .subcommand_required(true)
            .arg_required_else_help(true)
    }

    fn decode(matches: &Matches) -> Result<Self, Error> {
        selected(matches)?.ok_or_else(|| {
            Error::render(ErrorKind::MissingSubcommand, |_| {
                "error: a subcommand is required\n".to_owned()
            })
        })
    }
}

impl<T: Subcommand> SubcommandField for Option<T> {
    fn augment(cmd: Command) -> Command {
        T::augment_subcommands(cmd)
    }

    fn decode(matches: &Matches) -> Result<Self, Error> {
        selected(matches)
    }
}

/// Converts a Rust identifier (`PaneInputRaw`, `web_assets`) to kebab case
/// (`pane-input-raw`, `web-assets`).
#[must_use]
pub fn kebab_case(ident: &str) -> String {
    kebab_chars(ident).collect()
}

/// Whether `value` is `ident` in kebab case, without allocating.
#[must_use]
pub fn kebab_eq(ident: &str, value: &str) -> bool {
    kebab_chars(ident).eq(value.chars())
}

fn kebab_chars(ident: &str) -> impl Iterator<Item = char> + '_ {
    let chars = ident.chars().collect::<Vec<_>>();
    (0..chars.len()).flat_map(move |index| {
        let ch = chars[index];
        let previous = index.checked_sub(1).map(|previous| chars[previous]);
        let next = chars.get(index + 1).copied();
        let boundary = ch.is_uppercase()
            && previous.is_some_and(|previous| {
                previous.is_lowercase()
                    || previous.is_ascii_digit()
                    || (previous.is_uppercase() && next.is_some_and(char::is_lowercase))
            });
        let dash = boundary.then_some('-');
        let mapped = if ch == '_' {
            '-'
        } else {
            ch.to_ascii_lowercase()
        };
        dash.into_iter().chain(std::iter::once(mapped))
    })
}

#[cfg(test)]
mod tests {
    use super::{kebab_case, kebab_eq};

    #[test]
    fn kebab_case_matches_derive_naming() {
        assert_eq!(kebab_case("PaneInputRaw"), "pane-input-raw");
        assert_eq!(kebab_case("SwapFgBg"), "swap-fg-bg");
        assert_eq!(kebab_case("web_assets"), "web-assets");
        assert_eq!(kebab_case("HTTPServer"), "http-server");
        assert_eq!(kebab_case("Toml"), "toml");
        assert!(kebab_eq("RecordingVerify", "recording-verify"));
        assert!(!kebab_eq("RecordingVerify", "recordingverify"));
    }
}
