//! Socket-controlled sandbox command, executed in the invoking process.
use bmux_cli_args::Parser;
use bmux_error::Result;
use bmux_plugin_sdk::{NativeCommandContext, PluginCommandError};

bmux_cli_args::args! {
struct Args {
    /// Socket path override (default: auto-generated in sandbox temp dir)
    socket: Option<String> [.long()],
    /// Record the session
    record: bool [.long()],
    /// Viewport dimensions as COLSxROWS (default: 80x24)
    viewport: String [.long().default_value("80x24")],
    /// Shell override
    shell: Option<String> [.long()],
    /// Max session lifetime in seconds (default: no limit)
    timeout: Option<u64> [.long()],
}
}

impl Parser for Args {
    fn command() -> bmux_cli_args::Command {
        <Self as bmux_cli_args::Args>::augment_args(bmux_cli_args::Command::new(
            "bmux playbook interactive",
        ))
    }
}

pub(super) fn run(
    host: Option<super::ExecutionHost>,
    ctx: &NativeCommandContext,
) -> Result<i32, PluginCommandError> {
    let args = Args::try_parse_from(
        std::iter::once("bmux playbook interactive")
            .chain(ctx.arguments.iter().map(String::as_str)),
    )
    .map_err(|e| PluginCommandError::new(i32::from(e.exit_code()), e.to_string()))?;
    let host = host.ok_or_else(|| {
        PluginCommandError::unavailable(
            "`bmux playbook interactive` needs a bmux with the playbook plugin built in, not installed",
        )
    })?;
    let viewport = bmux_playbook::parse_viewport_string(&args.viewport)
        .map_err(|e| PluginCommandError::failed(format!("{e:#}")))?;
    host.run_controller(
        args.socket.as_deref(),
        args.record,
        viewport,
        args.shell.as_deref(),
        args.timeout.map(std::time::Duration::from_secs),
    )
    .map(i32::from)
    .map_err(|e| PluginCommandError::failed(format!("{e:#}")))
}
