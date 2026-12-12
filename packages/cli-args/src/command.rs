//! The command tree: commands, their arguments and accepted values.

use std::borrow::Cow;

use crate::doc::Help;

/// Owned or static text.
pub type Str = Cow<'static, str>;

/// What an argument does when it is given.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    /// A switch: present or absent.
    Flag,
    /// One occurrence holding its values.
    Set,
    /// Every occurrence adds its values.
    Append,
    /// Prints help.
    Help,
    /// Prints the version.
    Version,
}

impl Action {
    pub(crate) const fn takes_values(self) -> bool {
        matches!(self, Self::Set | Self::Append)
    }
}

/// Why a value was refused.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Rejection {
    /// The value is malformed for this reason.
    Reason(String),
    /// The value is empty where one is required.
    Missing,
}

/// Checks one value of an argument.
pub type ValueCheck = fn(&str) -> Result<(), Rejection>;

/// Checks one value of an argument and gives the value to keep.
pub type ValueParse = fn(&str) -> Result<String, Rejection>;

/// One accepted value of an argument.
#[derive(Clone, Debug)]
pub struct PossibleValue {
    pub(crate) name: Str,
    pub(crate) aliases: Vec<Str>,
    pub(crate) help: Help,
}

impl PossibleValue {
    #[must_use]
    pub fn new(name: impl Into<Str>) -> Self {
        Self {
            name: name.into(),
            aliases: Vec::new(),
            help: Help::default(),
        }
    }

    #[must_use]
    pub fn aliases<I: IntoIterator<Item = S>, S: Into<Str>>(mut self, aliases: I) -> Self {
        self.aliases.extend(aliases.into_iter().map(Into::into));
        self
    }

    /// Help from documentation lines.
    #[must_use]
    pub fn doc(mut self, lines: &'static [&'static str]) -> Self {
        self.help = Help::Doc(lines);
        self
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn matches(&self, value: &str) -> bool {
        self.name == value || self.aliases.iter().any(|alias| alias == value)
    }
}

/// How the values of an argument are checked.
#[derive(Clone, Debug, Default)]
pub enum Values {
    #[default]
    Any,
    Possible(Vec<PossibleValue>),
    Check(ValueCheck),
    Parse(ValueParse),
}

/// The number of values one occurrence takes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Arity {
    pub(crate) min: usize,
    pub(crate) max: usize,
}

impl Arity {
    pub(crate) const fn exactly(count: usize) -> Self {
        Self {
            min: count,
            max: count,
        }
    }

    pub(crate) const fn is_multiple(self) -> bool {
        self.max > 1
    }

    pub(crate) const fn takes_values(self) -> bool {
        self.max > 0
    }
}

/// One declared argument: an option, a flag or a positional value.
#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)] // Each switch is an independent declaration property.
pub struct Arg {
    pub(crate) id: Str,
    pub(crate) long: Option<Str>,
    pub(crate) short: Option<char>,
    pub(crate) index: Option<usize>,
    pub(crate) value_name: Option<Str>,
    pub(crate) value_names: Vec<Str>,
    pub(crate) upper_id_value_name: bool,
    pub(crate) help: Help,
    pub(crate) action: Option<Action>,
    pub(crate) arity: Option<Arity>,
    pub(crate) required: bool,
    pub(crate) defaults: Vec<Str>,
    pub(crate) default_missing: Vec<Str>,
    pub(crate) values: Values,
    pub(crate) delimiter: Option<char>,
    pub(crate) global: bool,
    pub(crate) hide: bool,
    pub(crate) trailing: bool,
    pub(crate) allow_hyphen_values: bool,
    pub(crate) last: bool,
    pub(crate) require_equals: bool,
    pub(crate) conflicts: Vec<Str>,
    pub(crate) requires: Vec<Str>,
    pub(crate) groups: Vec<Str>,
    pub(crate) display_order: Option<usize>,
}

impl Arg {
    #[must_use]
    pub fn new(id: impl Into<Str>) -> Self {
        Self {
            id: id.into(),
            long: None,
            short: None,
            index: None,
            value_name: None,
            value_names: Vec::new(),
            upper_id_value_name: false,
            help: Help::default(),
            action: None,
            arity: None,
            required: false,
            defaults: Vec::new(),
            default_missing: Vec::new(),
            values: Values::Any,
            delimiter: None,
            global: false,
            hide: false,
            trailing: false,
            allow_hyphen_values: false,
            last: false,
            require_equals: false,
            conflicts: Vec::new(),
            requires: Vec::new(),
            groups: Vec::new(),
            display_order: None,
        }
    }

    /// The long flag: the id in kebab case (`web_assets` is `--web-assets`).
    #[must_use]
    pub fn long(mut self) -> Self {
        self.long = Some(crate::typed::kebab_case(&self.id).into());
        self
    }

    #[must_use]
    pub fn long_named(mut self, long: impl Into<Str>) -> Self {
        self.long = Some(long.into());
        self
    }

    /// The short flag: the id's first character.
    #[must_use]
    pub fn short(mut self) -> Self {
        self.short = self.id.chars().next();
        self
    }

    #[must_use]
    pub const fn short_named(mut self, short: char) -> Self {
        self.short = Some(short);
        self
    }

    /// Replaces the id other declarations and decoding refer to; values are
    /// then named by the id as written.
    #[must_use]
    pub fn id(mut self, id: impl Into<Str>) -> Self {
        self.id = id.into();
        self.upper_id_value_name = false;
        self
    }

    /// The 1-based position of a positional argument.
    #[must_use]
    pub const fn index(mut self, index: usize) -> Self {
        self.index = Some(index);
        self
    }

    #[must_use]
    pub fn value_name(mut self, name: impl Into<Str>) -> Self {
        self.value_name = Some(name.into());
        self
    }

    /// Names each value of one occurrence in turn (`<ROW> <COL>`); the last
    /// name repeats for further values.
    #[must_use]
    pub fn value_names<I: IntoIterator<Item = S>, S: Into<Str>>(mut self, names: I) -> Self {
        self.value_names = names.into_iter().map(Into::into).collect();
        self
    }

    /// Names values after the id in upper case unless named otherwise.
    #[must_use]
    pub const fn value_name_from_id(mut self) -> Self {
        self.upper_id_value_name = true;
        self
    }

    /// One-line help.
    #[must_use]
    pub fn help(mut self, help: impl Into<Str>) -> Self {
        self.help = Help::Text {
            short: Some(help.into()),
            long: None,
        };
        self
    }

    /// Help from documentation lines: the first paragraph is the summary.
    #[must_use]
    pub fn doc(mut self, lines: &'static [&'static str]) -> Self {
        self.help = Help::Doc(lines);
        self
    }

    #[must_use]
    pub const fn action(mut self, action: Action) -> Self {
        self.action = Some(action);
        self
    }

    /// How many values one occurrence takes; `max` of `usize::MAX` is unbounded.
    #[must_use]
    pub const fn num_args(mut self, min: usize, max: usize) -> Self {
        self.arity = Some(Arity { min, max });
        self
    }

    #[must_use]
    pub const fn required(mut self, required: bool) -> Self {
        self.required = required;
        self
    }

    #[must_use]
    pub fn default_value(mut self, value: impl Into<Str>) -> Self {
        self.defaults = vec![value.into()];
        self
    }

    /// The value used when the option is given without one.
    #[must_use]
    pub fn default_missing_value(mut self, value: impl Into<Str>) -> Self {
        self.default_missing = vec![value.into()];
        self
    }

    #[must_use]
    pub fn possible_values(mut self, values: impl IntoIterator<Item = PossibleValue>) -> Self {
        self.values = Values::Possible(values.into_iter().collect());
        self
    }

    /// Rejects values `check` refuses, quoting its reason.
    #[must_use]
    pub fn check(mut self, check: ValueCheck) -> Self {
        self.values = Values::Check(check);
        self
    }

    /// Keeps what `parse` makes of each value, rejecting values it refuses.
    #[must_use]
    pub fn parse_with(mut self, parse: ValueParse) -> Self {
        self.values = Values::Parse(parse);
        self
    }

    #[must_use]
    pub const fn value_delimiter(mut self, delimiter: char) -> Self {
        self.delimiter = Some(delimiter);
        self
    }

    /// Also accepted by every subcommand.
    #[must_use]
    pub const fn global(mut self, global: bool) -> Self {
        self.global = global;
        self
    }

    #[must_use]
    pub const fn hide(mut self, hide: bool) -> Self {
        self.hide = hide;
        self
    }

    /// Every argument after the first value belongs to this argument.
    #[must_use]
    pub const fn trailing_var_arg(mut self, trailing: bool) -> Self {
        self.trailing = trailing;
        self
    }

    #[must_use]
    pub const fn allow_hyphen_values(mut self, allow: bool) -> Self {
        self.allow_hyphen_values = allow;
        self
    }

    /// Only accepted after `--`.
    #[must_use]
    pub const fn last(mut self, last: bool) -> Self {
        self.last = last;
        self
    }

    #[must_use]
    pub const fn require_equals(mut self, require: bool) -> Self {
        self.require_equals = require;
        self
    }

    #[must_use]
    pub fn conflicts_with(mut self, id: impl Into<Str>) -> Self {
        self.conflicts.push(id.into());
        self
    }

    #[must_use]
    pub fn conflicts_with_all<I: IntoIterator<Item = S>, S: Into<Str>>(mut self, ids: I) -> Self {
        self.conflicts.extend(ids.into_iter().map(Into::into));
        self
    }

    /// Joins a group: at most one argument of a group may be given, and
    /// `conflicts_with` may name the group in place of its members.
    #[must_use]
    pub fn group(mut self, group: impl Into<Str>) -> Self {
        self.groups.push(group.into());
        self
    }

    #[must_use]
    pub fn requires(mut self, id: impl Into<Str>) -> Self {
        self.requires.push(id.into());
        self
    }

    #[must_use]
    pub const fn display_order(mut self, order: usize) -> Self {
        self.display_order = Some(order);
        self
    }

    #[must_use]
    pub fn get_id(&self) -> &str {
        &self.id
    }

    #[must_use]
    pub fn get_long(&self) -> Option<&str> {
        self.long.as_deref()
    }

    #[must_use]
    pub const fn get_short(&self) -> Option<char> {
        self.short
    }

    #[must_use]
    pub const fn is_global(&self) -> bool {
        self.global
    }

    #[must_use]
    pub const fn get_display_order(&self) -> usize {
        match self.display_order {
            Some(order) => order,
            None => DEFAULT_ORDER,
        }
    }

    /// The one-line help.
    #[must_use]
    pub fn get_help(&self) -> Option<String> {
        self.help.short().map(std::borrow::Cow::into_owned)
    }

    #[must_use]
    pub const fn is_hidden(&self) -> bool {
        self.hide
    }

    #[must_use]
    pub const fn is_required(&self) -> bool {
        self.required
    }

    /// Whether the argument is a switch that takes no value.
    #[must_use]
    pub fn is_flag(&self) -> bool {
        self.action_kind() == Action::Flag
    }

    /// Whether this is a positional argument (no flag).
    #[must_use]
    pub const fn is_positional_arg(&self) -> bool {
        self.is_positional()
    }

    /// The accepted values, when the argument lists them.
    pub fn possible_value_names(&self) -> impl Iterator<Item = &str> {
        self.possible().iter().map(PossibleValue::name)
    }

    pub fn get_default_values(&self) -> impl Iterator<Item = &str> {
        self.defaults.iter().map(AsRef::as_ref)
    }

    /// Whether the argument may be given more than once or declares a value
    /// count other than one.
    #[must_use]
    pub fn is_repeatable(&self) -> bool {
        self.action_kind() == Action::Append
            || self
                .arity
                .is_some_and(|arity| arity.max != 1 || arity.min > 1)
    }

    /// The fewest and most values one occurrence takes.
    #[must_use]
    pub fn value_count_range(&self) -> (usize, usize) {
        let arity = self.arity();
        (arity.min, arity.max)
    }

    /// Rejects values `check` refuses, unless values already have rules.
    #[must_use]
    pub(crate) fn check_if_unchecked(self, check: ValueCheck) -> Self {
        if self.has_value_rules() {
            self
        } else {
            self.check(check)
        }
    }

    pub(crate) const fn has_value_rules(&self) -> bool {
        !matches!(self.values, Values::Any)
    }

    pub(crate) const fn has_default(&self) -> bool {
        !self.defaults.is_empty()
    }

    #[must_use]
    pub(crate) const fn action_if_unset(mut self, action: Action) -> Self {
        if self.action.is_none() {
            self.action = Some(action);
        }
        self
    }

    #[must_use]
    pub(crate) const fn required_if_unset(mut self, required: bool) -> Self {
        self.required |= required;
        self
    }

    /// The name of the value at `position` within one occurrence.
    pub(crate) fn value_name_at(&self, position: usize) -> std::borrow::Cow<'_, str> {
        self.value_names
            .get(position)
            .or_else(|| self.value_names.last())
            .map_or_else(
                || self.value_name_or_id(),
                |name| std::borrow::Cow::Borrowed(name),
            )
    }

    pub(crate) fn in_group(&self, group: &str) -> bool {
        self.groups.iter().any(|own| own == group)
    }

    pub(crate) fn shares_group(&self, other: &Self) -> bool {
        self.groups.iter().any(|group| other.in_group(group))
    }

    pub(crate) fn value_name_or_id(&self) -> std::borrow::Cow<'_, str> {
        match &self.value_name {
            Some(name) => std::borrow::Cow::Borrowed(name),
            None if self.upper_id_value_name => std::borrow::Cow::Owned(self.id.to_uppercase()),
            None => std::borrow::Cow::Borrowed(&self.id),
        }
    }

    pub(crate) const fn is_positional(&self) -> bool {
        self.long.is_none() && self.short.is_none()
    }

    pub(crate) fn action_kind(&self) -> Action {
        self.action.unwrap_or_else(|| {
            if self.arity.is_some_and(|arity| arity.max == 0) {
                Action::Flag
            } else if self.is_positional()
                && self.arity.is_some_and(|arity| arity.max == usize::MAX)
            {
                Action::Append
            } else {
                Action::Set
            }
        })
    }

    pub(crate) fn arity(&self) -> Arity {
        self.arity.unwrap_or_else(|| {
            if self.action_kind().takes_values() {
                Arity::exactly(1)
            } else {
                Arity::exactly(0)
            }
        })
    }

    pub(crate) fn takes_values(&self) -> bool {
        self.arity().takes_values()
    }

    pub(crate) fn is_multiple(&self) -> bool {
        self.arity().is_multiple() || self.action_kind() == Action::Append
    }

    pub(crate) fn possible(&self) -> &[PossibleValue] {
        match &self.values {
            Values::Possible(values) => values,
            Values::Any | Values::Check(_) | Values::Parse(_) => &[],
        }
    }
}

/// Display order of items declared without one (also the help flag's).
pub const DEFAULT_ORDER: usize = 999;

/// A command: its arguments and subcommands.
#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)] // Each switch is an independent declaration property.
pub struct Command {
    pub(crate) name: Str,
    pub(crate) bin_name: Option<String>,
    pub(crate) about: Help,
    pub(crate) after_help: Option<Str>,
    pub(crate) version: Option<Str>,
    pub(crate) args: Vec<Arg>,
    pub(crate) subcommands: Vec<Self>,
    pub(crate) aliases: Vec<Str>,
    pub(crate) display_order: Option<usize>,
    pub(crate) next_order: usize,
    pub(crate) hide: bool,
    pub(crate) help_flag: bool,
    pub(crate) help_subcommand: bool,
    pub(crate) subcommand_required: bool,
    pub(crate) arg_required_else_help: bool,
    pub(crate) external_subcommands: bool,
    pub(crate) no_binary_name: bool,
    pub(crate) prepared: bool,
}

impl Command {
    #[must_use]
    pub fn new(name: impl Into<Str>) -> Self {
        Self {
            name: name.into(),
            bin_name: None,
            about: Help::default(),
            after_help: None,
            version: None,
            args: Vec::new(),
            subcommands: Vec::new(),
            aliases: Vec::new(),
            display_order: None,
            next_order: 0,
            hide: false,
            help_flag: true,
            help_subcommand: true,
            subcommand_required: false,
            arg_required_else_help: false,
            external_subcommands: false,
            no_binary_name: false,
            prepared: false,
        }
    }

    /// One-line description.
    #[must_use]
    pub fn about(mut self, about: impl Into<Str>) -> Self {
        let long = match &mut self.about {
            Help::Text { long, .. } => long.take(),
            doc @ Help::Doc(_) => doc.long().map(|long| Str::Owned(long.into_owned())),
            Help::None => None,
        };
        self.about = Help::Text {
            short: Some(about.into()),
            long,
        };
        self
    }

    /// Description shown by `--help`.
    #[must_use]
    pub fn long_about(mut self, long_about: impl Into<Str>) -> Self {
        let short = match &mut self.about {
            Help::Text { short, .. } => short.take(),
            doc @ Help::Doc(_) => doc.short().map(|short| Str::Owned(short.into_owned())),
            Help::None => None,
        };
        self.about = Help::Text {
            short,
            long: Some(long_about.into()),
        };
        self
    }

    /// Description from documentation lines: the first paragraph is the summary.
    #[must_use]
    pub fn doc(mut self, lines: &'static [&'static str]) -> Self {
        self.about = Help::Doc(lines);
        self
    }

    #[must_use]
    pub fn after_help(mut self, text: impl Into<Str>) -> Self {
        self.after_help = Some(text.into());
        self
    }

    #[must_use]
    pub fn version(mut self, version: impl Into<Str>) -> Self {
        self.version = Some(version.into());
        self
    }

    #[must_use]
    pub fn arg(mut self, mut arg: Arg) -> Self {
        // Positional arguments are ordered by position and take no slot.
        if arg.display_order.is_none() && !arg.is_positional() {
            arg.display_order = Some(self.next_order);
            self.next_order += 1;
        }
        self.args.push(arg);
        self
    }

    #[must_use]
    pub fn subcommand(mut self, mut subcommand: Self) -> Self {
        if subcommand.display_order.is_none() {
            subcommand.display_order = Some(self.next_order);
            self.next_order += 1;
        }
        self.subcommands.push(subcommand);
        self
    }

    #[must_use]
    pub fn alias(mut self, alias: impl Into<Str>) -> Self {
        self.aliases.push(alias.into());
        self
    }

    #[must_use]
    pub const fn display_order(mut self, order: usize) -> Self {
        self.display_order = Some(order);
        self
    }

    #[must_use]
    pub const fn hide(mut self, hide: bool) -> Self {
        self.hide = hide;
        self
    }

    #[must_use]
    pub const fn disable_help_flag(mut self, disable: bool) -> Self {
        self.help_flag = !disable;
        self
    }

    #[must_use]
    pub const fn disable_help_subcommand(mut self, disable: bool) -> Self {
        self.help_subcommand = !disable;
        self
    }

    #[must_use]
    pub const fn subcommand_required(mut self, required: bool) -> Self {
        self.subcommand_required = required;
        self
    }

    /// Shows help instead of running when given no arguments.
    #[must_use]
    pub const fn arg_required_else_help(mut self, required: bool) -> Self {
        self.arg_required_else_help = required;
        self
    }

    /// Accepts unknown subcommands, keeping their arguments verbatim.
    #[must_use]
    pub const fn allow_external_subcommands(mut self, allow: bool) -> Self {
        self.external_subcommands = allow;
        self
    }

    /// Parses command lines that start with the first argument rather than
    /// the program path.
    #[must_use]
    pub const fn no_binary_name(mut self, no_binary_name: bool) -> Self {
        self.no_binary_name = no_binary_name;
        self
    }

    #[must_use]
    pub fn get_name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn get_display_order(&self) -> usize {
        match self.display_order {
            Some(order) => order,
            None => DEFAULT_ORDER,
        }
    }

    pub fn get_arguments(&self) -> impl Iterator<Item = &Arg> {
        self.args.iter()
    }

    pub fn get_subcommands(&self) -> impl Iterator<Item = &Self> {
        self.subcommands.iter()
    }

    #[must_use]
    pub const fn has_subcommands(&self) -> bool {
        !self.subcommands.is_empty()
    }

    /// The one-line description.
    #[must_use]
    pub fn get_about(&self) -> Option<String> {
        self.about.short().map(std::borrow::Cow::into_owned)
    }

    #[must_use]
    pub const fn is_hidden(&self) -> bool {
        self.hide
    }

    #[must_use]
    pub fn has_about(&self) -> bool {
        self.about.short().is_some()
    }

    /// Finds a subcommand by name or alias.
    #[must_use]
    pub fn find_subcommand(&self, name: &str) -> Option<&Self> {
        self.subcommands.iter().find(|sub| sub.answers_to(name))
    }

    pub fn find_subcommand_mut(&mut self, name: &str) -> Option<&mut Self> {
        self.subcommands.iter_mut().find(|sub| sub.answers_to(name))
    }

    /// Rewrites every argument in place.
    #[must_use]
    pub fn mut_args(mut self, mut rewrite: impl FnMut(Arg) -> Arg) -> Self {
        self.args = std::mem::take(&mut self.args)
            .into_iter()
            .map(&mut rewrite)
            .collect();
        self
    }

    /// Rewrites every subcommand in place.
    #[must_use]
    pub fn mut_subcommands(mut self, mut rewrite: impl FnMut(Self) -> Self) -> Self {
        self.subcommands = std::mem::take(&mut self.subcommands)
            .into_iter()
            .map(&mut rewrite)
            .collect();
        self
    }

    pub(crate) fn answers_to(&self, name: &str) -> bool {
        self.name == name || self.aliases.iter().any(|alias| alias == name)
    }

    pub(crate) fn find_arg(&self, id: &str) -> Option<&Arg> {
        self.args.iter().find(|arg| arg.id == id)
    }

    pub(crate) fn positionals(&self) -> impl Iterator<Item = &Arg> {
        self.args.iter().filter(|arg| arg.is_positional())
    }

    pub(crate) fn options(&self) -> impl Iterator<Item = &Arg> {
        self.args.iter().filter(|arg| !arg.is_positional())
    }

    pub(crate) fn positional_at(&self, index: usize) -> Option<&Arg> {
        self.positionals().find(|arg| arg.index == Some(index))
    }

    pub(crate) fn visible_subcommands(&self) -> impl Iterator<Item = &Self> {
        self.subcommands.iter().filter(|sub| !sub.hide)
    }

    pub(crate) fn has_visible_subcommands(&self) -> bool {
        self.visible_subcommands().next().is_some()
    }

    /// The name shown in usage lines: the binary path down to this command.
    pub(crate) fn usage_name(&self) -> &str {
        self.bin_name.as_deref().unwrap_or(&self.name)
    }

    /// The flag suggested in "For more information" lines.
    pub(crate) const fn help_hint(&self) -> Option<&'static str> {
        if self.help_flag {
            Some("--help")
        } else if self.has_subcommands() && self.help_subcommand {
            Some("help")
        } else {
            None
        }
    }

    /// Adds the generated help, version and help-subcommand entries, numbers
    /// positionals and names this command's subcommands for usage lines.
    pub(crate) fn prepare(&mut self) {
        if self.prepared {
            return;
        }
        self.prepared = true;
        let long_help_exists = self.long_help_exists();
        if self.help_flag {
            let mut help = Arg::new("help")
                .short_named('h')
                .long_named("help")
                .action(Action::Help);
            help.help = if long_help_exists {
                Help::Text {
                    short: Some("Print help (see more with '--help')".into()),
                    long: Some("Print help (see a summary with '-h')".into()),
                }
            } else {
                Help::Text {
                    short: Some("Print help".into()),
                    long: None,
                }
            };
            self.args.push(help);
        }
        if self.version.is_some() {
            self.args.push(
                Arg::new("version")
                    .short_named('V')
                    .long_named("version")
                    .action(Action::Version)
                    .help("Print version"),
            );
        }
        if self.has_subcommands() && self.help_subcommand {
            let mut help = Self::new("help")
                .about("Print this message or the help of the given subcommand(s)")
                .disable_help_flag(true)
                .arg(
                    Arg::new("subcommand")
                        .action(Action::Append)
                        .num_args(0, usize::MAX)
                        .value_name("COMMAND")
                        .help("Print help for the subcommand(s)"),
                );
            help.help_subcommand = false;
            help.display_order = None;
            self.subcommands.push(help);
        }
        let mut next_index = 1;
        for arg in self.args.iter_mut().filter(|arg| arg.is_positional()) {
            if arg.index.is_none() {
                arg.index = Some(next_index);
            }
            next_index = arg.index.unwrap_or(next_index) + 1;
        }
        let usage_name = self.usage_name().to_owned();
        let globals = self
            .args
            .iter()
            .filter(|arg| arg.global)
            .cloned()
            .collect::<Vec<_>>();
        for sub in &mut self.subcommands {
            if sub.bin_name.is_none() {
                sub.bin_name = Some(format!("{usage_name} {}", sub.name));
            }
            if sub.name == "help" && self.help_subcommand {
                continue;
            }
            for global in &globals {
                if sub.find_arg(&global.id).is_none() {
                    sub.args.push(global.clone());
                }
            }
        }
    }

    /// Whether `--help` shows more than `-h`.
    pub(crate) fn long_help_exists(&self) -> bool {
        let shows_long = |arg: &Arg| {
            !arg.hide
                && (arg.help.long().is_some()
                    || arg
                        .possible()
                        .iter()
                        .any(|value| value.help.short().is_some()))
        };
        self.about.long().is_some() || self.args.iter().any(shows_long)
    }
}
