//! Parsing a command line against a command tree.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::Path;

use crate::command::{Action, Arg, Command, Rejection, Values};
use crate::error::{Error, ErrorKind, Report, values_list};
use crate::matches::{Matched, Matches, ValueSource};
use crate::style::Paint;
use crate::suggest::similar;

/// How an argument was named on the command line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Ident {
    Short,
    Long,
    Index,
}

/// Values collected for an argument whose occurrence is still open.
struct Pending {
    id: String,
    ident: Ident,
    values: Vec<String>,
}

/// What the parser expects next.
#[derive(Clone, Debug, Eq, PartialEq)]
enum State {
    Done,
    Opt(String),
    Pos(String),
}

/// The result of reading one flag.
enum Step {
    NoArg,
    Done,
    Opt(String),
    MaybeHyphenValue,
    AttachedValueNotConsumed,
}

/// The id an external subcommand's matches hold its arguments under.
pub const EXTERNAL_ID: &str = "";

impl Command {
    /// Parses a command line whose first item is the program path (unless
    /// the command has [`no_binary_name`](Self::no_binary_name)).
    ///
    /// # Errors
    /// Returns the help, version or usage error to print instead of running.
    pub fn try_get_matches_from<I, T>(mut self, argv: I) -> Result<Matches, Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString>,
    {
        let mut raw = argv.into_iter().map(Into::into);
        if !self.no_binary_name
            && let Some(program) = raw.next()
            && self.bin_name.is_none()
            && let Some(name) = Path::new(&program)
                .file_name()
                .and_then(|name| name.to_str())
        {
            self.bin_name = Some(name.to_owned());
        }
        let decoded = raw
            .map(OsString::into_string)
            .collect::<Result<Vec<_>, _>>();
        self.prepare();
        let Ok(arguments) = decoded else {
            return Err(Report::new(&self, ErrorKind::InvalidUtf8, |_| {
                "invalid UTF-8 was detected in one or more arguments".to_owned()
            })
            .usage(|paint| self.usage_with_title(&[], paint))
            .finish());
        };
        let mut matches = Matches::default();
        let mut globals = Vec::new();
        parse_command(&mut self, &arguments, 0, &mut matches, &mut globals)?;
        fill_in_globals(&mut matches, &globals, &mut Vec::new());
        Ok(matches)
    }

    /// Help as `--help` (`long`) or `-h` shows it, for the command at `path`.
    #[must_use]
    pub fn render_help_at(self, path: &[&str], long: bool) -> Option<String> {
        self.render_help_at_painted(path, long, Paint::PLAIN)
    }

    /// [`Self::render_help_at`] with terminal styling when `paint` says so.
    #[must_use]
    pub fn render_help_at_painted(
        mut self,
        path: &[&str],
        long: bool,
        paint: Paint,
    ) -> Option<String> {
        self.prepare();
        let mut current = &mut self;
        for name in path {
            let index = current
                .subcommands
                .iter()
                .position(|sub| sub.answers_to(name))?;
            current = &mut current.subcommands[index];
            current.prepare();
        }
        Some(current.render_help(long, paint))
    }
}

/// Parses `args[start..]` for `cmd`, recursing into the selected subcommand.
fn parse_command(
    cmd: &mut Command,
    args: &[String],
    start: usize,
    matches: &mut Matches,
    globals: &mut Vec<String>,
) -> Result<(), Error> {
    cmd.prepare();
    globals.extend(
        cmd.args
            .iter()
            .filter(|arg| arg.global)
            .map(|arg| arg.id.to_string()),
    );
    let mut level = Level {
        cmd: &*cmd,
        matches: &mut *matches,
        pending: None,
    };
    let selected = level.parse(args, start)?;
    let Level { pending, .. } = level;
    if let Some((index, next)) = selected {
        let sub = &mut cmd.subcommands[index];
        let mut sub_matches = Matches::default();
        parse_command(sub, args, next, &mut sub_matches, globals)?;
        matches.subcommand = Some(Box::new((sub.name.to_string(), sub_matches)));
    }
    let mut level = Level {
        cmd,
        matches,
        pending,
    };
    level.resolve_pending()?;
    level.add_defaults()?;
    level.validate()
}

struct Level<'a> {
    cmd: &'a Command,
    matches: &'a mut Matches,
    pending: Option<Pending>,
}

impl Level<'_> {
    /// Reads this command's arguments. Returns the selected subcommand's
    /// index and where its arguments start.
    #[allow(clippy::too_many_lines)] // One loop mirrors the order arguments are read in.
    fn parse(&mut self, args: &[String], start: usize) -> Result<Option<(usize, usize)>, Error> {
        let cmd = self.cmd;
        let positional_count = cmd.positionals().count();
        let contains_last = cmd.args.iter().any(|arg| arg.last);
        let mut pos_counter = 1;
        let mut trailing = false;
        let mut valid_arg_found = false;
        let mut state = State::Done;
        let mut cursor = start;
        while let Some(raw) = args.get(cursor) {
            cursor += 1;
            let remaining = &args[cursor..];
            if !trailing {
                if !matches!(state, State::Opt(_) | State::Pos(_))
                    && let Some(index) = cmd.subcommands.iter().position(|sub| sub.answers_to(raw))
                {
                    if cmd.subcommands[index].name == "help" && cmd.help_subcommand {
                        return Err(help_subcommand(cmd, remaining));
                    }
                    return Ok(Some((index, cursor)));
                }
                if raw == "--" {
                    if !self.allows_hyphen(&state) {
                        trailing = true;
                        continue;
                    }
                } else if let Some(flag) = raw.strip_prefix("--") {
                    let (name, value) = match flag.split_once('=') {
                        Some((name, value)) => (name, Some(value)),
                        None => (flag, None),
                    };
                    match self.parse_long(name, value, &state, pos_counter, &mut valid_arg_found)? {
                        Step::Done => {
                            state = State::Done;
                            continue;
                        }
                        Step::Opt(id) => {
                            state = State::Opt(id);
                            continue;
                        }
                        Step::NoArg => {
                            // The unknown argument is the error to report, not an open option.
                            let _ = self.resolve_pending();
                            return Err(self.did_you_mean_error(name, remaining, trailing));
                        }
                        Step::MaybeHyphenValue | Step::AttachedValueNotConsumed => {}
                    }
                } else if raw.len() > 1 && raw.starts_with('-') {
                    match self.parse_short(&raw[1..], &state, pos_counter, &mut valid_arg_found)? {
                        Ok(Step::Done) => {
                            state = State::Done;
                            continue;
                        }
                        Ok(Step::Opt(id)) => {
                            state = State::Opt(id);
                            continue;
                        }
                        Err(unknown) => {
                            // The unknown argument is the error to report, not an open option.
                            let _ = self.resolve_pending();
                            let suggest_trailing = !trailing && positional_count > 0;
                            return Err(unknown_argument(
                                cmd,
                                &unknown,
                                None,
                                suggest_trailing,
                                |paint| cmd.usage_with_title(&[], paint),
                            ));
                        }
                        Ok(
                            Step::NoArg | Step::MaybeHyphenValue | Step::AttachedValueNotConsumed,
                        ) => {}
                    }
                }
                if let State::Opt(id) = &state {
                    let arg = cmd.find_arg(id).expect("pending option is declared");
                    let pending = self.pending_for(arg, Ident::Long);
                    pending.values.push(raw.clone());
                    if !self.needs_more_values(arg) {
                        state = State::Done;
                    }
                    continue;
                }
            }
            pos_counter = {
                let second_to_last = pos_counter + 1 == positional_count;
                let low_index_multiples = second_to_last
                    && cmd
                        .positionals()
                        .any(|arg| arg.is_multiple() && arg.index != Some(positional_count))
                    && cmd.positionals().last().is_some_and(|arg| !arg.last);
                if low_index_multiples {
                    let skip_current = remaining.first().is_none_or(|next| {
                        cmd.positional_at(pos_counter).is_none_or(|arg| {
                            is_new_arg(next, arg)
                                || cmd.subcommands.iter().any(|sub| sub.answers_to(next))
                        })
                    });
                    if skip_current {
                        pos_counter + 1
                    } else {
                        pos_counter
                    }
                } else if trailing && contains_last {
                    positional_count
                } else {
                    pos_counter
                }
            };
            if let Some(arg) = cmd.positional_at(pos_counter) {
                if arg.last && !trailing {
                    // The unknown argument is the error to report, not an open option.
                    let _ = self.resolve_pending();
                    return Err(unknown_argument(cmd, raw, None, false, |paint| {
                        cmd.usage_with_title(&[], paint)
                    }));
                }
                if arg.trailing {
                    trailing = true;
                }
                let same = self
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.id == *arg.id);
                if !same || !arg.arity().is_multiple() {
                    self.resolve_pending()?;
                }
                self.pending_for(arg, Ident::Index).values.push(raw.clone());
                if arg.is_multiple() {
                    state = State::Pos(arg.id.to_string());
                } else {
                    pos_counter += 1;
                    state = State::Done;
                }
                valid_arg_found = true;
            } else if cmd.external_subcommands {
                self.resolve_pending()?;
                let external = Matches {
                    args: vec![Matched {
                        id: EXTERNAL_ID.to_owned(),
                        source: ValueSource::CommandLine,
                        values: remaining.to_vec(),
                    }],
                    subcommand: None,
                };
                self.matches.subcommand = Some(Box::new((raw.clone(), external)));
                return Ok(None);
            } else {
                // The unknown argument is the error to report, not an open option.
                let _ = self.resolve_pending();
                return Err(self.unmatched_error(raw, trailing));
            }
        }
        Ok(None)
    }

    fn allows_hyphen(&self, state: &State) -> bool {
        match state {
            State::Opt(id) | State::Pos(id) => self
                .cmd
                .find_arg(id)
                .is_some_and(|arg| arg.allow_hyphen_values),
            State::Done => false,
        }
    }

    fn pending_for(&mut self, arg: &Arg, ident: Ident) -> &mut Pending {
        let pending = self.pending.get_or_insert_with(|| Pending {
            id: arg.id.to_string(),
            ident,
            values: Vec::new(),
        });
        debug_assert_eq!(pending.id, *arg.id);
        pending
    }

    fn needs_more_values(&self, arg: &Arg) -> bool {
        let pending = self
            .pending
            .as_ref()
            .filter(|pending| pending.id == *arg.id)
            .map_or(0, |pending| pending.values.len());
        pending < arg.arity().max
    }

    fn parse_long(
        &mut self,
        name: &str,
        value: Option<&str>,
        state: &State,
        pos_counter: usize,
        valid_arg_found: &mut bool,
    ) -> Result<Step, Error> {
        let cmd = self.cmd;
        if self.allows_hyphen(state) {
            return Ok(Step::MaybeHyphenValue);
        }
        if let Some(arg) = cmd.options().find(|arg| arg.long.as_deref() == Some(name)) {
            *valid_arg_found = true;
            if arg.takes_values() {
                return self.parse_option_value(Ident::Long, value, arg, value.is_some());
            }
            if let Some(rest) = value {
                let required = cmd.required_ids();
                let mut used = self
                    .explicit_ids()
                    .into_iter()
                    .filter(|id| {
                        cmd.find_arg(id)
                            .is_none_or(|arg| !(arg.hide || required.contains(id)))
                    })
                    .collect::<Vec<_>>();
                used.push(arg.id.to_string());
                return Err(Report::new(cmd, ErrorKind::TooManyValues, |paint| {
                    format!(
                        "unexpected value '{}' for '{}' found; no more were expected",
                        paint.invalid(rest),
                        paint.literal(&arg.plain())
                    )
                })
                .usage(move |paint| cmd.usage_with_title(&used, paint))
                .finish());
            }
            return self.react(Some(Ident::Long), ValueSource::CommandLine, arg, Vec::new());
        }
        if cmd
            .positional_at(pos_counter)
            .is_some_and(|arg| arg.allow_hyphen_values && !arg.last)
        {
            return Ok(Step::MaybeHyphenValue);
        }
        Ok(Step::NoArg)
    }

    /// Reads a cluster of short flags. `Err` carries an unknown flag.
    fn parse_short(
        &mut self,
        flags: &str,
        state: &State,
        pos_counter: usize,
        valid_arg_found: &mut bool,
    ) -> Result<Result<Step, String>, Error> {
        let cmd = self.cmd;
        if self.allows_hyphen(state) {
            return Ok(Ok(Step::MaybeHyphenValue));
        }
        let known = |ch: char| cmd.options().any(|arg| arg.short == Some(ch));
        if cmd
            .positional_at(pos_counter)
            .is_some_and(|arg| arg.allow_hyphen_values && !arg.last)
            && flags.chars().any(|ch| !known(ch))
        {
            return Ok(Ok(Step::MaybeHyphenValue));
        }
        let mut step = Step::NoArg;
        for (offset, ch) in flags.char_indices() {
            let Some(arg) = cmd.options().find(|arg| arg.short == Some(ch)) else {
                return Ok(Err(format!("-{ch}")));
            };
            *valid_arg_found = true;
            if !arg.takes_values() {
                step = self.react(
                    Some(Ident::Short),
                    ValueSource::CommandLine,
                    arg,
                    Vec::new(),
                )?;
                continue;
            }
            let rest = &flags[offset + ch.len_utf8()..];
            let (value, has_eq) = rest.strip_prefix('=').map_or_else(
                || ((!rest.is_empty()).then_some(rest), false),
                |value| (Some(value), true),
            );
            match self.parse_option_value(Ident::Short, value, arg, has_eq)? {
                Step::AttachedValueNotConsumed => {}
                other => return Ok(Ok(other)),
            }
        }
        Ok(Ok(step))
    }

    fn parse_option_value(
        &mut self,
        ident: Ident,
        attached: Option<&str>,
        arg: &Arg,
        has_eq: bool,
    ) -> Result<Step, Error> {
        if arg.require_equals && !has_eq {
            if arg.arity().min == 0 {
                self.react(Some(ident), ValueSource::CommandLine, arg, Vec::new())?;
                return Ok(if attached.is_some() {
                    Step::AttachedValueNotConsumed
                } else {
                    Step::Done
                });
            }
            let cmd = self.cmd;
            return Err(Report::new(cmd, ErrorKind::NoEquals, |paint| {
                format!(
                    "equal sign is needed when assigning values to '{}'",
                    paint.invalid(&arg.plain())
                )
            })
            .usage(|paint| cmd.usage_with_title(&[], paint))
            .finish());
        }
        if let Some(value) = attached {
            self.react(
                Some(ident),
                ValueSource::CommandLine,
                arg,
                vec![value.to_owned()],
            )?;
            return Ok(Step::Done);
        }
        self.resolve_pending()?;
        self.pending = Some(Pending {
            id: arg.id.to_string(),
            ident,
            values: Vec::new(),
        });
        Ok(Step::Opt(arg.id.to_string()))
    }

    fn resolve_pending(&mut self) -> Result<(), Error> {
        let Some(pending) = self.pending.take() else {
            return Ok(());
        };
        let arg = self
            .cmd
            .find_arg(&pending.id)
            .expect("pending argument is declared");
        self.react(
            Some(pending.ident),
            ValueSource::CommandLine,
            arg,
            pending.values,
        )
        .map(drop)
    }

    /// Records one occurrence of `arg` with its values.
    fn react(
        &mut self,
        ident: Option<Ident>,
        source: ValueSource,
        arg: &Arg,
        mut values: Vec<String>,
    ) -> Result<Step, Error> {
        self.resolve_pending()?;
        let cmd = self.cmd;
        if source == ValueSource::CommandLine {
            self.verify_value_count(arg, &values)?;
        }
        if values.is_empty() {
            values.extend(arg.default_missing.iter().map(ToString::to_string));
        }
        if let Some(delimiter) = arg.delimiter {
            values = values
                .into_iter()
                .flat_map(|value| {
                    if value.contains(delimiter) {
                        value.split(delimiter).map(ToOwned::to_owned).collect()
                    } else {
                        vec![value]
                    }
                })
                .collect();
        }
        let multiple_error = || {
            Report::new(cmd, ErrorKind::ArgumentConflict, |paint| {
                format!(
                    "the argument '{}' cannot be used multiple times",
                    paint.invalid(&arg.plain())
                )
            })
            .usage(|paint| cmd.usage_with_title(&[], paint))
            .finish()
        };
        match arg.action_kind() {
            Action::Set => {
                if self.matches.remove(&arg.id) {
                    return Err(multiple_error());
                }
                self.push_values(arg, values, source)?;
            }
            Action::Append => self.push_values(arg, values, source)?,
            Action::Flag => {
                if values.is_empty() {
                    values.push("true".to_owned());
                }
                if self.matches.remove(&arg.id) {
                    return Err(multiple_error());
                }
                self.push_values(arg, values, source)?;
            }
            Action::Help => {
                let long = ident != Some(Ident::Short);
                return Err(Error::render(ErrorKind::DisplayHelp, |paint| {
                    cmd.render_help(long, paint)
                }));
            }
            Action::Version => {
                return Err(Error::render(ErrorKind::DisplayVersion, |_| {
                    cmd.render_version()
                }));
            }
        }
        Ok(Step::Done)
    }

    fn verify_value_count(&self, arg: &Arg, values: &[String]) -> Result<(), Error> {
        let cmd = self.cmd;
        let arity = arg.arity();
        let actual = values.len();
        let rendered = arg.plain();
        let provided = if actual > 1 {
            " were provided"
        } else {
            " was provided"
        };
        if arity.min > 0 && actual == 0 {
            return Err(invalid_value(cmd, arg, ""));
        }
        if arity.min == arity.max {
            if arity.min != actual {
                return Err(Report::new(cmd, ErrorKind::WrongNumberOfValues, |paint| {
                    format!(
                        "{} values required for '{}' but {}{provided}",
                        paint.valid(&arity.min.to_string()),
                        paint.literal(&rendered),
                        paint.invalid(&actual.to_string())
                    )
                })
                .usage(|paint| cmd.usage_with_title(&[], paint))
                .finish());
            }
        } else if actual < arity.min {
            return Err(Report::new(cmd, ErrorKind::TooFewValues, |paint| {
                format!(
                    "{} values required by '{}'; only {}{provided}",
                    paint.valid(&arity.min.to_string()),
                    paint.literal(&rendered),
                    paint.invalid(&actual.to_string())
                )
            })
            .usage(|paint| cmd.usage_with_title(&[], paint))
            .finish());
        } else if arity.max < actual {
            let last = values.last().map(String::as_str).unwrap_or_default();
            return Err(Report::new(cmd, ErrorKind::TooManyValues, |paint| {
                format!(
                    "unexpected value '{}' for '{}' found; no more were expected",
                    paint.invalid(last),
                    paint.literal(&rendered)
                )
            })
            .usage(|paint| cmd.usage_with_title(&[], paint))
            .finish());
        }
        Ok(())
    }

    fn push_values(
        &mut self,
        arg: &Arg,
        mut values: Vec<String>,
        source: ValueSource,
    ) -> Result<(), Error> {
        for value in &mut values {
            if let Some(kept) = check_value(self.cmd, arg, value)? {
                *value = kept;
            }
        }
        if let Some(matched) = self.matches.get_mut(&arg.id) {
            matched.source = source;
            matched.values.extend(values);
        } else {
            self.matches.args.push(Matched {
                id: arg.id.to_string(),
                source,
                values,
            });
        }
        Ok(())
    }

    fn add_defaults(&mut self) -> Result<(), Error> {
        let cmd = self.cmd;
        for arg in &cmd.args {
            if !arg.defaults.is_empty() && self.matches.get(&arg.id).is_none() {
                let defaults = arg.defaults.iter().map(ToString::to_string).collect();
                self.react(None, ValueSource::Default, arg, defaults)?;
            }
        }
        Ok(())
    }

    fn explicit_ids(&self) -> Vec<String> {
        self.matches
            .args
            .iter()
            .filter(|matched| matched.source == ValueSource::CommandLine)
            .map(|matched| matched.id.clone())
            .collect()
    }

    fn visible_explicit_ids(&self) -> Vec<String> {
        self.explicit_ids()
            .into_iter()
            .filter(|id| self.cmd.find_arg(id).is_some_and(|arg| !arg.hide))
            .collect()
    }

    fn unmatched_error(&self, raw: &str, trailing: bool) -> Error {
        let cmd = self.cmd;
        if trailing && cmd.subcommands.iter().any(|sub| sub.answers_to(raw)) {
            return Report::new(cmd, ErrorKind::UnknownArgument, |paint| {
                format!("unexpected argument '{}' found", paint.invalid(raw))
            })
            .tip(|paint| {
                format!(
                    "subcommand '{}' exists; to use it, remove the '{}' before it",
                    paint.valid(raw),
                    paint.invalid("--")
                )
            })
            .usage(|paint| cmd.usage_with_title(&[], paint))
            .finish();
        }
        let has_positionals = cmd.positionals().next().is_some();
        let suggest_trailing =
            !trailing && has_positionals && raw.starts_with('-') && raw.len() > 1;
        if cmd.has_subcommands() {
            let names = cmd.subcommands.iter().flat_map(|sub| {
                std::iter::once(&*sub.name).chain(sub.aliases.iter().map(AsRef::as_ref))
            });
            let candidates = similar(raw, names);
            if !candidates.is_empty() {
                let mut report = Report::new(cmd, ErrorKind::InvalidSubcommand, |paint| {
                    format!("unrecognized subcommand '{}'", paint.invalid(raw))
                })
                .similar("subcommand", candidates);
                if suggest_trailing {
                    report = report.tip(|paint| {
                        format!(
                            "to pass '{}' as a value, use '{}'",
                            paint.invalid(raw),
                            paint.valid(&format!("{} -- {raw}", cmd.usage_name()))
                        )
                    });
                }
                return report
                    .usage(|paint| cmd.usage_with_title(&[], paint))
                    .finish();
            }
            if !has_positionals {
                return Report::new(cmd, ErrorKind::InvalidSubcommand, |paint| {
                    format!("unrecognized subcommand '{}'", paint.invalid(raw))
                })
                .usage(|paint| cmd.usage_with_title(&[], paint))
                .finish();
            }
        }
        unknown_argument(cmd, raw, None, suggest_trailing, |paint| {
            cmd.usage_with_title(&[], paint)
        })
    }

    fn did_you_mean_error(&mut self, name: &str, remaining: &[String], trailing: bool) -> Error {
        let cmd = self.cmd;
        let longs = |command: &Command| {
            command
                .options()
                .filter_map(|arg| arg.long.as_deref().map(ToOwned::to_owned))
                .collect::<Vec<_>>()
        };
        let own = longs(cmd);
        let suggestion = similar(name, own.iter().map(String::as_str))
            .pop()
            .map(|candidate| (candidate, None))
            .or_else(|| {
                cmd.subcommands
                    .iter()
                    .filter_map(|sub| {
                        let mut sub_longs = longs(sub);
                        if sub.help_flag {
                            sub_longs.push("help".to_owned());
                        }
                        sub_longs.extend(
                            cmd.args
                                .iter()
                                .filter(|arg| arg.global && sub.find_arg(&arg.id).is_none())
                                .filter_map(|arg| arg.long.as_deref().map(ToOwned::to_owned)),
                        );
                        let candidate =
                            similar(name, sub_longs.iter().map(String::as_str)).pop()?;
                        let score = remaining.iter().position(|arg| *arg == *sub.name)?;
                        Some((score, (candidate, Some(sub.name.to_string()))))
                    })
                    .min_by_key(|(score, _)| *score)
                    .map(|(_, suggestion)| suggestion)
            });
        if let Some((candidate, None)) = &suggestion
            && let Some(arg) = cmd
                .options()
                .find(|arg| arg.long.as_deref() == Some(candidate))
            && self.matches.get(&arg.id).is_none()
        {
            self.matches.args.push(Matched {
                id: arg.id.to_string(),
                source: ValueSource::CommandLine,
                values: Vec::new(),
            });
        }
        let used = self
            .explicit_ids()
            .into_iter()
            .filter(|id| cmd.find_arg(id).is_some_and(|arg| !arg.hide))
            .collect::<Vec<_>>();
        let suggest_trailing = (suggestion.is_none()
            || cmd.positionals().any(|arg| arg.last || arg.trailing))
            && !trailing
            && cmd.positionals().next().is_some();
        let suggestion = suggestion.map(|(candidate, sub)| (format!("--{candidate}"), sub));
        unknown_argument(
            cmd,
            &format!("--{name}"),
            suggestion,
            suggest_trailing,
            move |paint| cmd.usage_with_title(&used, paint),
        )
    }

    fn validate(&self) -> Result<(), Error> {
        let cmd = self.cmd;
        let has_subcommand = self.matches.subcommand.is_some();
        let explicit = self.explicit_ids();
        if !has_subcommand && cmd.arg_required_else_help && explicit.is_empty() {
            return Err(Error::render(
                ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand,
                |paint| cmd.render_help(false, paint),
            ));
        }
        if !has_subcommand && cmd.subcommand_required {
            let names = cmd
                .subcommands
                .iter()
                .flat_map(|sub| {
                    std::iter::once(sub.name.to_string())
                        .chain(sub.aliases.iter().map(ToString::to_string))
                })
                .collect::<Vec<_>>();
            return Err(
                Report::new(cmd, ErrorKind::MissingSubcommand, move |paint| {
                    let mut text = format!(
                        "'{}' requires a subcommand but one was not provided",
                        paint.invalid(cmd.usage_name())
                    );
                    values_list(&mut text, "subcommands", &names, paint);
                    text
                })
                .usage(|paint| cmd.usage_with_title(&[], paint))
                .finish(),
            );
        }
        self.validate_conflicts(&explicit)?;
        self.validate_required(&explicit)
    }

    /// Explicit arguments that conflict with `id`, in the order they were given.
    fn conflicts_of(&self, id: &str, explicit: &[String]) -> Vec<String> {
        let cmd = self.cmd;
        // Whether `arg` declares a conflict with `other` by id or by group.
        let declares = |arg: &Arg, other: &Arg| {
            arg.conflicts
                .iter()
                .any(|conflict| *conflict == other.id || other.in_group(conflict))
        };
        let Some(arg) = cmd.find_arg(id) else {
            return Vec::new();
        };
        explicit
            .iter()
            .filter(|other| other.as_str() != id)
            .filter(|other| {
                cmd.find_arg(other).is_some_and(|other| {
                    declares(arg, other) || declares(other, arg) || arg.shares_group(other)
                })
            })
            .cloned()
            .collect()
    }

    fn validate_conflicts(&self, explicit: &[String]) -> Result<(), Error> {
        let cmd = self.cmd;
        for id in explicit.iter().filter(|id| cmd.find_arg(id).is_some()) {
            let conflicts = self.conflicts_of(id, explicit);
            if conflicts.is_empty() {
                continue;
            }
            let former = cmd.find_arg(id).map(Arg::plain).unwrap_or_default();
            let rendered = conflicts
                .iter()
                .filter_map(|conflict| cmd.find_arg(conflict))
                .map(Arg::plain)
                .collect::<Vec<_>>();
            let text = move |paint: Paint| {
                let mut text = format!(
                    "the argument '{}' cannot be used with",
                    paint.invalid(&former)
                );
                if let [only] = rendered.as_slice() {
                    let _ = write!(text, " '{}'", paint.invalid(only));
                } else {
                    text.push(':');
                    for conflict in &rendered {
                        let _ = write!(text, "\n  {}", paint.invalid(conflict));
                    }
                }
                text
            };
            let used = self
                .visible_explicit_ids()
                .into_iter()
                .filter(|used| !conflicts.contains(used))
                .collect::<Vec<_>>();
            let mut usage_ids = used
                .iter()
                .filter_map(|used| cmd.find_arg(used))
                .flat_map(|arg| arg.requires.iter().map(ToString::to_string))
                .filter(|required| !used.contains(required) && !conflicts.contains(required))
                .collect::<Vec<_>>();
            usage_ids.extend(used);
            return Err(Report::new(cmd, ErrorKind::ArgumentConflict, text)
                .usage(move |paint| cmd.usage_with_title(&usage_ids, paint))
                .finish());
        }
        Ok(())
    }

    fn validate_required(&self, explicit: &[String]) -> Result<(), Error> {
        let cmd = self.cmd;
        let mut required = cmd.required_ids();
        for id in explicit {
            if let Some(arg) = cmd.find_arg(id) {
                for needed in cmd.unroll_requirements(
                    &arg.requires
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>(),
                ) {
                    if !required.contains(&needed) {
                        required.push(needed);
                    }
                }
            }
        }
        let present = |id: &str| explicit.iter().any(|given| given == id);
        let mut missing = Vec::new();
        let mut highest_index = 0;
        for id in required.iter().filter(|id| !present(id)) {
            let Some(arg) = cmd.find_arg(id) else {
                continue;
            };
            if !self.conflicts_of(id, explicit).is_empty() {
                continue;
            }
            missing.push(id.clone());
            if !arg.last {
                highest_index = highest_index.max(arg.index.unwrap_or(0));
            }
        }
        for arg in cmd.positionals().filter(|arg| !present(&arg.id)) {
            if arg.index < Some(highest_index) && !missing.iter().any(|id| *id == *arg.id) {
                missing.push(arg.id.to_string());
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        let mut entries = cmd.unroll_requirements(&required);
        entries.extend(missing.iter().cloned());
        let listed = cmd.missing_usage(&entries, &present);
        let text = move |paint: Paint| {
            let mut text = String::from("the following required arguments were not provided:");
            for entry in &listed {
                let _ = write!(text, "\n  {}", paint.valid(entry));
            }
            text
        };
        let mut used = self.visible_explicit_ids();
        used.extend(missing);
        Err(Report::new(cmd, ErrorKind::MissingRequiredArgument, text)
            .usage(move |paint| cmd.usage_with_title_requiring(&used, &required, paint))
            .finish())
    }
}

fn is_new_arg(next: &str, current: &Arg) -> bool {
    !current.allow_hyphen_values && next.starts_with('-') && next.len() > 1
}

fn unknown_argument<'cmd>(
    cmd: &'cmd Command,
    given: &str,
    suggestion: Option<(String, Option<String>)>,
    suggest_trailing: bool,
    usage: impl Fn(Paint) -> String + 'cmd,
) -> Error {
    let quoted = given.to_owned();
    let mut report = Report::new(cmd, ErrorKind::UnknownArgument, move |paint| {
        format!("unexpected argument '{}' found", paint.invalid(&quoted))
    });
    if suggest_trailing {
        let given = given.to_owned();
        report = report.tip(move |paint| {
            format!(
                "to pass '{}' as a value, use '{}'",
                paint.invalid(&given),
                paint.valid(&format!("-- {given}"))
            )
        });
    }
    match suggestion {
        Some((flag, Some(sub))) => {
            report = report
                .tip(move |paint| format!("'{}' exists", paint.valid(&format!("{sub} {flag}"))));
        }
        Some((flag, None)) => report = report.similar("argument", vec![flag]),
        None => {}
    }
    report.usage(usage).finish()
}

fn invalid_value(cmd: &Command, arg: &Arg, value: &str) -> Error {
    let names = arg
        .possible()
        .iter()
        .map(|possible| possible.name.to_string())
        .collect::<Vec<_>>();
    let rendered = arg.plain();
    let suggestion = similar(value, names.iter().map(String::as_str)).pop();
    let value = value.to_owned();
    Report::new(cmd, ErrorKind::InvalidValue, move |paint| {
        let mut text = if value.is_empty() {
            format!(
                "a value is required for '{}' but none was supplied",
                paint.invalid(&rendered)
            )
        } else {
            format!(
                "invalid value '{}' for '{}'",
                paint.invalid(&value),
                paint.literal(&rendered)
            )
        };
        values_list(&mut text, "possible values", &names, paint);
        text
    })
    .similar("value", suggestion.into_iter().collect())
    .finish()
}

/// Checks a value, returning a replacement when the argument normalizes values.
fn check_value(cmd: &Command, arg: &Arg, value: &str) -> Result<Option<String>, Error> {
    let rejected = |rejection| match rejection {
        Rejection::Missing => invalid_value(cmd, arg, ""),
        Rejection::Reason(reason) => Report::new(cmd, ErrorKind::ValueValidation, move |paint| {
            format!(
                "invalid value '{}' for '{}': {reason}",
                paint.invalid(value),
                paint.literal(&arg.plain())
            )
        })
        .finish(),
    };
    match &arg.values {
        Values::Any => Ok(None),
        Values::Possible(possible) => {
            if possible.iter().any(|candidate| candidate.matches(value)) {
                Ok(None)
            } else {
                Err(invalid_value(cmd, arg, value))
            }
        }
        Values::Check(check) => check(value).map(|()| None).map_err(rejected),
        Values::Parse(parse) => parse(value).map(Some).map_err(rejected),
    }
}

/// `help [COMMAND]...`: help for the named command.
fn help_subcommand(cmd: &Command, names: &[String]) -> Error {
    let mut current = cmd.clone();
    for name in names {
        let Some(index) = current
            .subcommands
            .iter()
            .position(|sub| sub.answers_to(name))
        else {
            return Report::new(&current, ErrorKind::InvalidSubcommand, |paint| {
                format!("unrecognized subcommand '{}'", paint.invalid(name))
            })
            .usage(|paint| current.usage_with_title(&[], paint))
            .finish();
        };
        let mut next = current.subcommands.swap_remove(index);
        next.prepare();
        current = next;
    }
    Error::render(ErrorKind::DisplayHelp, |paint| {
        current.render_help(true, paint)
    })
}

/// Shares global arguments across every level: the deepest value given on
/// the command line wins.
fn fill_in_globals(matches: &mut Matches, globals: &[String], values: &mut Vec<Matched>) {
    for id in globals {
        if let Some(matched) = matches.get(id) {
            let chosen = match values.iter().find(|value| value.id == *id) {
                Some(parent)
                    if parent.source == ValueSource::CommandLine
                        && matched.source == ValueSource::Default =>
                {
                    parent.clone()
                }
                _ => matched.clone(),
            };
            match values.iter_mut().find(|value| value.id == *id) {
                Some(existing) => *existing = chosen,
                None => values.push(chosen),
            }
        }
    }
    if let Some(sub) = matches.subcommand.as_deref_mut() {
        fill_in_globals(&mut sub.1, globals, values);
    }
    for value in values.iter() {
        match matches.get_mut(&value.id) {
            Some(existing) => *existing = value.clone(),
            None => matches.args.push(value.clone()),
        }
    }
}
