//! `bmux server save` and `bmux server restore`, run in the invoking CLI
//! process against the server's snapshot plugin.
use crate::declaration::provides::{snapshot_commands, snapshot_state};
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::{NativeCommandContext, PluginCommandError};
use bmux_snapshot_plugin_api::snapshot_types::SnapshotError;
fn domain_error(error: SnapshotError) -> author::Error {
    match error {
        SnapshotError::NotRegistered { message }
        | SnapshotError::LockPoisoned { message }
        | SnapshotError::NoRuntime { message } => author::Error::failed(message),
        SnapshotError::Failed { code, message } => {
            author::Error::failed(format!("snapshot {code}: {message}"))
        }
    }
}
fn listed(entries: &[String]) -> String {
    if entries.is_empty() {
        return "nothing".into();
    }
    entries.join(", ")
}
bmux_cli_args::subcommands! {
enum Action {
    Save [],
    Restore {
        dry_run: bool [.long()],
        yes: bool [.long().conflicts_with("dry_run")],
    } [],
}
}
bmux_cli_args::args! {
struct Cli {
    action: Action [subcommand],
}
}
impl bmux_cli_args::Parser for Cli {
    fn command() -> bmux_cli_args::Command {
        <Self as bmux_cli_args::Args>::augment_args(bmux_cli_args::Command::new("bmux server"))
    }
}
fn parse_action<'a>(
    argv: impl IntoIterator<Item = &'a str>,
) -> Result<Action, bmux_cli_args::Error> {
    use bmux_cli_args::Parser;
    Cli::try_parse_from(argv).map(|cli| cli.action)
}
pub(super) async fn run(
    preflight: Option<fn() -> Result<(), PluginCommandError>>,
    cx: &Call,
    ctx: &NativeCommandContext,
) -> author::Result<i32> {
    if !ctx.invocation_source.is_cli() {
        return Err(author::Error::failed(
            "snapshot maintenance requires a standalone CLI invocation",
        ));
    }
    let action = parse_action(
        ["bmux server", ctx.command.as_str()]
            .into_iter()
            .chain(ctx.arguments.iter().map(String::as_str)),
    )
    .map_err(|e| author::Error::new(i32::from(e.exit_code()), e.to_string()))?;
    if matches!(
        action,
        Action::Restore {
            dry_run: false,
            yes: false
        }
    ) {
        return Err(author::Error::failed(
            "server restore requires either --dry-run or --yes",
        ));
    }
    // Client-side maintenance (file system work) on the blocking pool. Only a
    // host that bundles this plugin offers it; the command works without.
    if let Some(preflight) = preflight {
        author::blocking("snapshot-preflight", preflight).await??;
    }
    let host = cx.require_host("snapshot maintenance")?.clone();
    match action {
        Action::Save => {
            let result = snapshot_commands::v2::Client::remote(host)
                .save_now()
                .await
                .map_err(|e| author::Error::failed(format!("snapshot save dispatch failed: {e}")))?
                .map_err(domain_error)?;
            match result.path {
                Some(path) => switchy_process::println!("snapshot saved: {path}"),
                None => switchy_process::println!("snapshot save requested"),
            }
        }
        Action::Restore { dry_run: true, .. } => {
            let result = snapshot_state::v1::Client::remote(host)
                .restore_dry_run()
                .await
                .map_err(|e| {
                    author::Error::failed(format!("snapshot restore dry-run dispatch failed: {e}"))
                })?
                .map_err(domain_error)?;
            switchy_process::println!(
                "restore dry-run: {} - {}",
                if result.ok { "OK" } else { "FAIL" },
                result.message
            );
            return Ok(i32::from(!result.ok));
        }
        Action::Restore { dry_run: false, .. } => {
            let summary = snapshot_commands::v2::Client::remote(host)
                .restore_apply()
                .await
                .map_err(|e| {
                    author::Error::failed(format!("snapshot restore apply dispatch failed: {e}"))
                })?
                .map_err(domain_error)?;
            switchy_process::println!(
                "restore applied: restored_plugins={}, failed_plugins={}",
                summary.restored_plugins,
                summary.failed_plugins
            );
            if let (Some(brought_back), Some(left)) = (summary.brought_back, summary.left) {
                switchy_process::println!("brought back: {}", listed(&brought_back));
                switchy_process::println!("left as it was: {}", listed(&left));
            }
        }
    }
    Ok(0)
}
#[cfg(test)]
mod tests {
    use super::{Action, parse_action};
    #[test]
    fn restore_modes() {
        assert!(parse_action(["server", "restore", "--dry-run", "--yes"]).is_err());
        assert!(matches!(
            parse_action(["server", "restore", "--dry-run"]),
            Ok(Action::Restore {
                dry_run: true,
                yes: false
            })
        ));
        assert!(matches!(
            parse_action(["server", "restore", "--yes"]),
            Ok(Action::Restore {
                dry_run: false,
                yes: true
            })
        ));
    }
}
