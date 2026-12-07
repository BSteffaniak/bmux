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
#[derive(clap::Parser)]
#[command(name = "bmux server")]
enum Action {
    Save,
    Restore {
        #[arg(long)]
        dry_run: bool,
        #[arg(long, conflicts_with = "dry_run")]
        yes: bool,
    },
}
pub(super) async fn run(
    preflight: Option<fn() -> Result<(), PluginCommandError>>,
    cx: &Call,
    ctx: &NativeCommandContext,
) -> author::Result<i32> {
    use clap::Parser;
    if !ctx.invocation_source.is_cli() {
        return Err(author::Error::failed(
            "snapshot maintenance requires a standalone CLI invocation",
        ));
    }
    let action = Action::try_parse_from(
        ["bmux server", ctx.command.as_str()]
            .into_iter()
            .chain(ctx.arguments.iter().map(String::as_str)),
    )
    .map_err(|e| author::Error::new(e.exit_code(), e.to_string()))?;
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
    let preflight =
        preflight.ok_or_else(|| author::Error::unavailable("missing client maintenance ports"))?;
    // Client-side maintenance (file system work) on the blocking pool.
    author::blocking("snapshot-preflight", preflight).await??;
    let host = cx.require_host("snapshot maintenance")?.clone();
    match action {
        Action::Save => {
            let result = snapshot_commands::v1::Client::remote(host)
                .save_now()
                .await
                .map_err(|e| author::Error::failed(format!("snapshot save dispatch failed: {e}")))?
                .map_err(domain_error)?;
            match result.path {
                Some(path) => println!("snapshot saved: {path}"),
                None => println!("snapshot save requested"),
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
            println!(
                "restore dry-run: {} - {}",
                if result.ok { "OK" } else { "FAIL" },
                result.message
            );
            return Ok(i32::from(!result.ok));
        }
        Action::Restore { dry_run: false, .. } => {
            let summary = snapshot_commands::v1::Client::remote(host)
                .restore_apply()
                .await
                .map_err(|e| {
                    author::Error::failed(format!("snapshot restore apply dispatch failed: {e}"))
                })?
                .map_err(domain_error)?;
            println!(
                "restore applied: restored_plugins={}, failed_plugins={}",
                summary.restored_plugins, summary.failed_plugins
            );
        }
    }
    Ok(0)
}
#[cfg(test)]
mod tests {
    use super::Action;
    use clap::Parser;
    #[test]
    fn restore_modes() {
        assert!(Action::try_parse_from(["server", "restore", "--dry-run", "--yes"]).is_err());
        assert!(matches!(
            Action::try_parse_from(["server", "restore", "--dry-run"]),
            Ok(Action::Restore {
                dry_run: true,
                yes: false
            })
        ));
        assert!(matches!(
            Action::try_parse_from(["server", "restore", "--yes"]),
            Ok(Action::Restore {
                dry_run: false,
                yes: true
            })
        ));
    }
}
