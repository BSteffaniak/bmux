//! Usage lines and the textual form of arguments.

use std::fmt::Write as _;

use crate::command::{Action, Arg, Command};
use crate::style::Paint;

impl Arg {
    /// The argument as users write it: `--name <VALUE>`, `-n` or `<NAME>`.
    /// `required` overrides whether a positional renders as required.
    pub(crate) fn render(&self, required: Option<bool>, paint: Paint) -> String {
        let mut out = String::new();
        if let Some(long) = &self.long {
            out.push_str(&paint.literal(&format!("--{long}")));
        } else if let Some(short) = self.short {
            out.push_str(&paint.literal(&format!("-{short}")));
        }
        out.push_str(&self.render_suffix(required, paint));
        out
    }

    /// [`Self::render`] without styling, as messages quote arguments.
    pub(crate) fn plain(&self) -> String {
        self.render(None, Paint::PLAIN)
    }

    /// What follows the flag: ` <VALUE>`, `=<VALUE>`, or a positional's name.
    pub(crate) fn render_suffix(&self, required: Option<bool>, paint: Paint) -> String {
        let mut out = String::new();
        let takes_values = self.takes_values();
        let mut closing = false;
        if takes_values && !self.is_positional() {
            let optional_value = self.arity().min == 0;
            match (self.require_equals, optional_value) {
                (true, true) => {
                    closing = true;
                    out.push_str("[=");
                }
                (true, false) => out.push_str(&paint.literal("=")),
                (false, true) => {
                    closing = true;
                    out.push_str(" [");
                }
                (false, false) => out.push(' '),
            }
        }
        if takes_values || self.is_positional() {
            out.push_str(&self.render_value(required.unwrap_or(self.required)));
        }
        if closing {
            out.push(']');
        }
        out
    }

    fn render_value(&self, required: bool) -> String {
        let arity = self.arity();
        let count = arity.min.max(1);
        let mut out = String::new();
        for position in 0..count {
            let optional = if self.is_positional() {
                !required || arity.min <= position
            } else {
                arity.min != 0 && arity.min <= position
            };
            if position != 0 {
                out.push(' ');
            }
            let name = self.value_name_at(position);
            if optional {
                let _ = write!(out, "[{name}]");
            } else {
                let _ = write!(out, "<{name}>");
            }
        }
        if count < arity.max || (self.is_positional() && self.action_kind() == Action::Append) {
            out.push_str("...");
        }
        out
    }
}

impl Command {
    /// The usage line shown in help, without its `Usage:` title.
    pub(crate) fn usage(&self, paint: Paint) -> String {
        self.usage_requiring(&self.required_ids(), paint)
    }

    fn usage_requiring(&self, required: &[String], paint: Paint) -> String {
        let mut out = self.arg_usage(&[], required, paint);
        if self.has_visible_subcommands() || self.external_subcommands {
            out.push_str(if self.subcommand_required {
                "<COMMAND>"
            } else {
                "[COMMAND]"
            });
        }
        out.trim_end().to_owned()
    }

    /// The usage line of an error, naming the arguments it involves.
    pub(crate) fn usage_with_title(&self, used: &[String], paint: Paint) -> String {
        self.usage_with_title_requiring(used, &self.required_ids(), paint)
    }

    /// As [`Self::usage_with_title`], with arguments a parse made required.
    pub(crate) fn usage_with_title_requiring(
        &self,
        used: &[String],
        required: &[String],
        paint: Paint,
    ) -> String {
        let mut out = paint.usage("Usage:");
        out.push(' ');
        if used.is_empty() {
            out.push_str(&self.usage_requiring(required, paint));
        } else {
            out.push_str(&self.arg_usage(used, required, paint));
            if self.subcommand_required {
                out.push_str("<COMMAND>");
            }
        }
        out.trim_end().to_owned()
    }

    fn arg_usage(&self, used: &[String], required: &[String], paint: Paint) -> String {
        let mut out = String::new();
        let name = self.usage_name();
        if !name.is_empty() {
            let _ = write!(out, "{} ", paint.literal(name));
        }
        if used.is_empty() && self.needs_options_tag() {
            out.push_str("[OPTIONS] ");
        }
        let mut opts: Vec<String> = Vec::new();
        let mut positionals: Vec<Option<String>> = Vec::new();
        let place = |positionals: &mut Vec<Option<String>>, index: usize, text: String| {
            if positionals.len() <= index {
                positionals.resize(index + 1, None);
            }
            positionals[index] = Some(text);
        };
        for id in self.unroll_requirements(required).iter().chain(used) {
            let Some(arg) = self.find_arg(id) else {
                continue;
            };
            let text = arg.render(Some(true), paint);
            match arg.index {
                Some(index) if arg.is_positional() => place(&mut positionals, index, text),
                _ => {
                    if !opts.contains(&text) {
                        opts.push(text);
                    }
                }
            }
        }
        for arg in self.positionals().filter(|arg| !arg.hide) {
            let Some(index) = arg.index else {
                continue;
            };
            let present = positionals.get(index).is_some_and(Option::is_some);
            if present {
                if arg.last
                    && let Some(text) = positionals[index].take()
                {
                    positionals[index] = Some(format!("{} {text}", paint.literal("--")));
                }
            } else {
                let text = if arg.last {
                    format!(
                        "{} {}{}",
                        paint.literal("[--"),
                        arg.render(Some(true), paint),
                        paint.literal("]")
                    )
                } else {
                    arg.render(Some(false), paint)
                };
                place(&mut positionals, index, text);
            }
        }
        for opt in opts {
            out.push_str(&opt);
            out.push(' ');
        }
        for positional in positionals.into_iter().flatten() {
            out.push_str(&positional);
            out.push(' ');
        }
        out
    }

    /// The arguments declared required.
    pub(crate) fn required_ids(&self) -> Vec<String> {
        self.args
            .iter()
            .filter(|arg| arg.required)
            .map(|arg| arg.id.to_string())
            .collect()
    }

    /// Each argument after what it requires.
    pub(crate) fn unroll_requirements(&self, ids: &[String]) -> Vec<String> {
        let mut unrolled = Vec::new();
        for id in ids {
            if let Some(arg) = self.find_arg(id) {
                self.push_requirements(arg, &mut unrolled, &mut vec![id.clone()]);
            }
            unrolled.push(id.clone());
        }
        unrolled
    }

    /// Pushes `arg`'s requirements, each after its own; `visiting` holds the
    /// arguments being expanded so requirement cycles end.
    fn push_requirements(&self, arg: &Arg, ids: &mut Vec<String>, visiting: &mut Vec<String>) {
        for required in &arg.requires {
            if ids.iter().chain(visiting.iter()).any(|id| id == required) {
                continue;
            }
            if let Some(next) = self.find_arg(required) {
                visiting.push(required.to_string());
                self.push_requirements(next, ids, visiting);
                visiting.pop();
            }
            ids.push(required.to_string());
        }
    }

    fn needs_options_tag(&self) -> bool {
        self.options().any(|arg| {
            arg.long.as_deref() != Some("help")
                && arg.long.as_deref() != Some("version")
                && !matches!(arg.action_kind(), Action::Help | Action::Version)
                && !arg.hide
                && !arg.required
        })
    }

    /// How the arguments among `ids` that `present` rejects are written.
    pub(crate) fn missing_usage(
        &self,
        ids: &[String],
        present: &dyn Fn(&str) -> bool,
    ) -> Vec<String> {
        let mut opts: Vec<String> = Vec::new();
        let mut positionals: Vec<Option<String>> = Vec::new();
        for id in ids {
            let Some(arg) = self.find_arg(id) else {
                continue;
            };
            if present(id) {
                continue;
            }
            let text = arg.render(Some(true), Paint::PLAIN);
            match arg.index {
                Some(index) if arg.is_positional() => {
                    if positionals.len() <= index {
                        positionals.resize(index + 1, None);
                    }
                    positionals[index] = Some(text);
                }
                _ => {
                    if !opts.contains(&text) {
                        opts.push(text);
                    }
                }
            }
        }
        opts.into_iter()
            .chain(positionals.into_iter().flatten())
            .collect()
    }
}
