//! `bmux drive`: agent-facing terminal driving, executed in the invoking
//! process. Arguments pass through whole; the drive runtime parses them, so
//! its help is written for the agents that read it.
use bmux_plugin_sdk::{NativeCommandContext, PluginCommandError};

pub(super) fn run(
    host: Option<super::ExecutionHost>,
    ctx: &NativeCommandContext,
) -> Result<i32, PluginCommandError> {
    let host = host.ok_or_else(|| {
        PluginCommandError::unavailable(
            "`bmux drive` needs a bmux with the playbook plugin built in, not installed",
        )
    })?;
    host.run_drive(ctx.arguments.clone())
        .map(i32::from)
        .map_err(|e| PluginCommandError::failed(format!("{e:#}")))
}
