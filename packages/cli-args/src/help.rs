//! Help text for a command.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::command::{Arg, Command};
use crate::style::Paint;

/// Width help is laid out for.
const WIDTH: usize = 100;
/// Indentation of entries and the gap between an entry and its help.
const TAB: &str = "  ";
const TAB_WIDTH: usize = TAB.len();
/// Indentation of help placed on the line below its entry.
const NEXT_LINE_INDENT: &str = "        ";
/// Room a short flag takes before a long one: `-s, `.
const SHORT_SIZE: usize = 4;

impl Command {
    /// Renders help: the full text for `--help` when it differs, else the summary.
    pub(crate) fn render_help(&self, long: bool, paint: Paint) -> String {
        let long = long && self.long_help_exists();
        let mut out = String::new();
        if let Some(about) = if long {
            self.about.long_or_short()
        } else {
            self.about.short()
        } {
            out.push_str(&about);
            out.push('\n');
        }
        let _ = write!(out, "\n{} {}", paint.usage("Usage:"), self.usage(paint));
        let shows = |arg: &&Arg| !arg.hide;
        let positionals = self.positionals().filter(shows).collect::<Vec<_>>();
        let options = self.options().filter(shows).collect::<Vec<_>>();
        if !positionals.is_empty() || !options.is_empty() || self.has_visible_subcommands() {
            out.push_str("\n\n");
            let mut sections = Vec::new();
            if self.has_visible_subcommands() {
                sections.push(format!(
                    "{}\n{}",
                    paint.header("Commands:"),
                    self.render_subcommands(paint)
                ));
            }
            if !positionals.is_empty() {
                sections.push(format!(
                    "{}\n{}",
                    paint.header("Arguments:"),
                    render_args(&positionals, long, true, paint)
                ));
            }
            if !options.is_empty() {
                sections.push(format!(
                    "{}\n{}",
                    paint.header("Options:"),
                    render_args(&options, long, false, paint)
                ));
            }
            out.push_str(&sections.join("\n\n"));
        }
        if let Some(after) = &self.after_help {
            out.push_str("\n\n");
            out.push_str(after);
        }
        if let Some(position) = out.find('\n')
            && out[..position].trim().is_empty()
        {
            out.drain(..=position);
        }
        let mut out = out.trim_end().to_owned();
        out.push('\n');
        out
    }

    pub(crate) fn render_version(&self) -> String {
        format!(
            "{} {}\n",
            self.name,
            self.version.as_deref().unwrap_or_default()
        )
    }

    fn render_subcommands(&self, paint: Paint) -> String {
        let mut ordered = BTreeMap::new();
        for sub in self.visible_subcommands() {
            ordered.insert((sub.get_display_order(), sub.name.to_string()), sub);
        }
        let longest = ordered
            .keys()
            .map(|(_, name)| name.chars().count())
            .fold(2, usize::max);
        let next_line = ordered.values().any(|sub| {
            let help = sub.about.short_or_long().unwrap_or_default();
            wraps(longest, help.chars().count())
        });
        let mut lines = Vec::new();
        for ((_, name), sub) in &ordered {
            let mut line = format!("{TAB}{}", paint.literal(name));
            let about = sub.about.short_or_long().unwrap_or_default();
            if !next_line {
                let padding = longest + TAB_WIDTH - name.chars().count();
                let _ = write!(line, "{:padding$}", "");
            }
            line.push_str(&indent_help(&about, next_line, longest));
            lines.push(line);
        }
        lines.join("\n")
    }
}

/// Whether help this wide must move below its entries.
fn wraps(longest: usize, help_width: usize) -> bool {
    let taken = longest + TAB_WIDTH * 2;
    #[allow(clippy::cast_precision_loss)] // Widths are tiny.
    let crowded = (taken as f32 / WIDTH as f32) > 0.40;
    WIDTH >= taken && crowded && help_width > WIDTH - taken
}

/// Help after an entry: on the same line, or indented on the next.
fn indent_help(help: &str, next_line: bool, longest: usize) -> String {
    let spaces = if next_line {
        TAB.len() + NEXT_LINE_INDENT.len()
    } else {
        longest + TAB_WIDTH * 2
    };
    let mut out = String::new();
    if next_line {
        let _ = write!(out, "\n{TAB}{NEXT_LINE_INDENT}");
    }
    out.push_str(&help.replace('\n', &format!("\n{:spaces$}", "")));
    out
}

fn sort_key(arg: &Arg, positional: bool) -> (usize, String) {
    if positional {
        return (arg.index.unwrap_or(0), String::new());
    }
    let key = arg.short.map_or_else(
        || {
            arg.long
                .as_ref()
                .map_or_else(|| format!("{{{}", arg.id), ToString::to_string)
        },
        |short| {
            let mut key = short.to_ascii_lowercase().to_string();
            key.push(if short.is_ascii_lowercase() { '0' } else { '1' });
            key
        },
    );
    (arg.get_display_order(), key)
}

fn render_args(args: &[&Arg], long: bool, positional: bool, paint: Paint) -> String {
    let mut longest = 2;
    let mut ordered = BTreeMap::new();
    for arg in args {
        let width = arg.plain().chars().count();
        let width = if arg.long.is_some() {
            width + SHORT_SIZE
        } else {
            width
        };
        longest = longest.max(width);
        ordered.insert(sort_key(arg, positional), *arg);
    }
    let next_line = long
        || args.iter().any(|arg| {
            let help = arg.help.short_or_long().unwrap_or_default();
            wraps(
                longest,
                help.chars().count() + spec_values(arg, long).chars().count(),
            )
        });
    let mut out = String::new();
    for (position, arg) in ordered.values().enumerate() {
        if position != 0 {
            out.push('\n');
            if next_line && long {
                out.push('\n');
            }
        }
        render_arg(&mut out, arg, long, next_line, longest, paint);
    }
    out
}

fn render_arg(
    out: &mut String,
    arg: &Arg,
    long: bool,
    next_line: bool,
    longest: usize,
    paint: Paint,
) {
    out.push_str(TAB);
    if let Some(short) = arg.short {
        out.push_str(&paint.literal(&format!("-{short}")));
    } else if arg.long.is_some() {
        out.push_str("    ");
    }
    if let Some(name) = &arg.long {
        if arg.short.is_some() {
            out.push_str(", ");
        }
        out.push_str(&paint.literal(&format!("--{name}")));
    }
    out.push_str(&arg.render_suffix(None, paint));
    if !(long || next_line) {
        let rendered = arg.plain().chars().count();
        let padding = if arg.is_positional() {
            longest + TAB_WIDTH - rendered
        } else {
            let own = rendered + SHORT_SIZE;
            let gap = if arg.long.is_some() {
                TAB_WIDTH
            } else {
                TAB_WIDTH + 4
            };
            longest + gap - own
        };
        let _ = write!(out, "{:padding$}", "");
    }
    let about = if long {
        arg.help.long_or_short()
    } else {
        arg.help.short_or_long()
    }
    .unwrap_or_default()
    .into_owned();
    let spec = spec_values(arg, long);
    let spaces = if next_line {
        TAB.len() + NEXT_LINE_INDENT.len()
    } else {
        longest + TAB_WIDTH * 2
    };
    let trailing = " ".repeat(spaces);
    if next_line {
        let _ = write!(out, "\n{TAB}{NEXT_LINE_INDENT}");
    }
    let mut help = about;
    let mut help_empty = help.is_empty();
    let specs_below = long;
    if !spec.is_empty() && !specs_below {
        if !help_empty {
            help.push(' ');
        }
        help.push_str(&spec);
        help_empty = help.is_empty();
    }
    out.push_str(&help.replace('\n', &format!("\n{trailing}")));
    let listed = long
        && arg
            .possible()
            .iter()
            .any(|value| value.help.short().is_some());
    if listed {
        let values = arg.possible();
        let widest = values
            .iter()
            .map(|value| value.name.chars().count())
            .max()
            .unwrap_or_default();
        let dash_spaces = spaces + TAB_WIDTH - "- ".len();
        let value_indent = " ".repeat(dash_spaces + "- ".len());
        if !help_empty {
            let _ = write!(out, "\n\n{:dash_spaces$}", "");
        }
        out.push_str("Possible values:");
        for value in values {
            let mut entry = paint.literal(&value.name);
            if let Some(help) = value.help.short() {
                let padding = widest - value.name.chars().count();
                let _ = write!(entry, ": {:padding$}", "");
                entry.push_str(&help);
            }
            let _ = write!(
                out,
                "\n{:dash_spaces$}- {}",
                "",
                entry.replace('\n', &format!("\n{value_indent}"))
            );
        }
    }
    if !spec.is_empty() && specs_below {
        let mut below = String::new();
        if !help_empty || listed {
            below.push_str("\n\n");
        }
        below.push_str(&spec);
        out.push_str(&below.replace('\n', &format!("\n{trailing}")));
    }
}

/// The bracketed facts after an argument's help: default and possible values.
fn spec_values(arg: &Arg, long: bool) -> String {
    let mut specs = Vec::new();
    if arg.takes_values() && !arg.defaults.is_empty() {
        let defaults = arg
            .defaults
            .iter()
            .map(|value| quote_spaces(value))
            .collect::<Vec<_>>()
            .join(" ");
        specs.push(format!("[default: {defaults}]"));
    }
    let listed_below = long
        && arg
            .possible()
            .iter()
            .any(|value| value.help.short().is_some());
    if !listed_below && !arg.possible().is_empty() && arg.takes_values() {
        let values = arg
            .possible()
            .iter()
            .map(|value| quote_spaces(&value.name))
            .collect::<Vec<_>>()
            .join(", ");
        specs.push(format!("[possible values: {values}]"));
    }
    specs.join(if long { "\n" } else { " " })
}

fn quote_spaces(value: &str) -> String {
    if value.contains(char::is_whitespace) {
        format!("{value:?}")
    } else {
        value.to_owned()
    }
}
