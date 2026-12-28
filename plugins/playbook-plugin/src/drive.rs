//! `bmux drive`: argv goes to the driver, which owns its own sessions. It needs
//! nothing of the program that loaded the plugin but its executable, so it runs
//! the same built in and installed.
use bmux_plugin_sdk::prelude::{NativeCommandContext, PluginCommandError};
use std::io::Write as _;

pub(super) async fn run(ctx: NativeCommandContext) -> Result<i32, PluginCommandError> {
    let bmux = std::env::current_exe().map_err(|error| {
        PluginCommandError::failed(format!("failed resolving the bmux executable: {error}"))
    })?;
    let result = bmux_playbook::drive::cli::run(bmux, ctx.arguments).await;
    // A dynamic library has its own standard output buffer, which nothing
    // flushes when the program exits.
    let _ = switchy_process::stdout().flush();
    result
        .map(i32::from)
        .map_err(|error| PluginCommandError::failed(format!("{error:#}")))
}
