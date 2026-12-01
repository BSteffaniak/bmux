//! The CLI reference page, generated from the declared command tree.

use std::fmt::Write as _;

use bmux_cli_args::{Arg, Command};

/// Renders markdown for `cmd` and every visible subcommand: a heading per
/// command, its usage, argument and option tables, and a subcommand list
/// for the top two levels.
pub(crate) fn render(root_name: &str, cmd: &Command) -> String {
    let mut doc = String::new();
    render_command(&mut doc, cmd, &[root_name], 0);
    doc
}

fn render_command(doc: &mut String, cmd: &Command, path: &[&str], depth: usize) {
    let full_path = path.join(" ");
    let heading = match depth {
        0 => "##",
        1 => "###",
        _ => "####",
    };
    let _ = write!(doc, "{heading} `{full_path}`\n\n");
    if let Some(about) = cmd.get_about() {
        let _ = write!(doc, "{about}\n\n");
    }
    let shown = cmd
        .get_arguments()
        .filter(|arg| !arg.is_hidden())
        .collect::<Vec<_>>();
    let (positionals, flags): (Vec<&Arg>, Vec<&Arg>) =
        shown.iter().partition(|arg| arg.is_positional_arg());
    if !positionals.is_empty() || !flags.is_empty() {
        let mut usage = format!("`{full_path}");
        for positional in &positionals {
            let name = positional.get_id().to_uppercase();
            if positional.is_required() {
                let _ = write!(usage, " <{name}>");
            } else {
                let _ = write!(usage, " [{name}]");
            }
        }
        if !flags.is_empty() {
            usage.push_str(" [OPTIONS]");
        }
        usage.push('`');
        let _ = write!(doc, "**Usage:** {usage}\n\n");
    }
    if !positionals.is_empty() {
        doc.push_str(
            "**Arguments:**\n\n| Name | Description | Required |\n|------|-------------|----------|\n",
        );
        for arg in positionals {
            let required = if arg.is_required() { "yes" } else { "no" };
            let _ = writeln!(
                doc,
                "| `{}` | {} | {required} |",
                table_cell(arg.get_id()),
                table_cell(&arg.get_help().unwrap_or_default()),
            );
        }
        doc.push('\n');
    }
    if !flags.is_empty() {
        doc.push_str(
            "**Options:**\n\n| Flag | Description | Values | Default |\n|------|-------------|--------|---------|\n",
        );
        for arg in flags {
            let names = arg
                .get_short()
                .map(|short| format!("-{short}"))
                .into_iter()
                .chain(arg.get_long().map(|long| format!("--{long}")))
                .collect::<Vec<_>>();
            let defaults = arg.get_default_values().collect::<Vec<_>>().join(", ");
            let default = if defaults.is_empty() {
                String::new()
            } else {
                format!("`{}`", defaults.replace('`', "\\`"))
            };
            let _ = writeln!(
                doc,
                "| `{}` | {} | {} | {} |",
                table_cell(&names.join(", ")),
                table_cell(&arg.get_help().unwrap_or_default()),
                table_cell(&values(arg)),
                table_cell(&default),
            );
        }
        doc.push('\n');
    }
    let subcommands = cmd
        .get_subcommands()
        .filter(|sub| !sub.is_hidden())
        .collect::<Vec<_>>();
    if !subcommands.is_empty() && depth < 2 {
        doc.push_str("**Subcommands:**\n\n");
        for sub in &subcommands {
            let _ = writeln!(
                doc,
                "- `{}` — {}",
                sub.get_name(),
                sub.get_about().unwrap_or_default()
            );
        }
        doc.push('\n');
    }
    for sub in subcommands {
        let mut child = path.to_vec();
        child.push(sub.get_name());
        render_command(doc, sub, &child, depth + 1);
    }
}

/// The Values column: accepted values (a switch is `true` or `false`), then
/// whether the option repeats.
fn values(arg: &Arg) -> String {
    let mut parts = Vec::new();
    let listed = if arg.is_flag() {
        vec!["`true`".to_owned(), "`false`".to_owned()]
    } else {
        arg.possible_value_names()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
    };
    if !listed.is_empty() {
        parts.push(listed.join(", "));
    }
    if arg.is_repeatable() {
        parts.push("repeatable".to_owned());
    }
    parts.join(", ")
}

fn table_cell(value: &str) -> String {
    value.replace('|', "\\|").replace('\n', "<br>")
}
