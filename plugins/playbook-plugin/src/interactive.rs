//! Socket-controlled sandbox command, executed in the invoking process.
use bmux_cli_args::Parser;
use bmux_playbook::interactive::{InteractiveOptions, run_interactive};
use bmux_plugin_sdk::{NativeCommandContext, PluginCommandError};
use std::io::Write as _;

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

pub(super) async fn run(
    host: super::ExecutionHost,
    ctx: NativeCommandContext,
) -> Result<i32, PluginCommandError> {
    let args = Args::try_parse_from(
        std::iter::once("bmux playbook interactive")
            .chain(ctx.arguments.iter().map(String::as_str)),
    )
    .map_err(|e| PluginCommandError::new(i32::from(e.exit_code()), e.to_string()))?;
    let failed = |e: bmux_error::Error| PluginCommandError::failed(format!("{e:#}"));
    if args.record {
        super::batch::require_recorder(&ctx).map_err(failed)?;
    }
    let options = InteractiveOptions {
        viewport: bmux_playbook::parse_viewport_string(&args.viewport).map_err(failed)?,
        socket: args.socket,
        record: args.record,
        shell: args.shell,
        session_timeout: args.timeout.map(std::time::Duration::from_secs),
    };
    let result = run_interactive(host, options).await;
    // A dynamic library has its own standard output buffer, which nothing
    // flushes when the program exits.
    let _ = switchy_process::stdout().flush();
    result.map(i32::from).map_err(failed)
}
