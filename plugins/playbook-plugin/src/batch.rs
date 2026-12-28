use bmux_cli_args::Parser;
use bmux_error::{Context, Result};
use bmux_playbook::RunOptions;
use bmux_playbook::types::{Playbook, PlaybookResult};
use bmux_plugin::HostRuntimeApi;
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::{NativeCommandContext, PluginCliCommandRequest, PluginCommandError};
use std::io::Write as _;
use std::time::Duration;
const RECORDER: &str = "bmux.recording";

bmux_cli_args::args! {
struct Args {
    /// Path to playbook file, or `-` for stdin
    source: String [],
    /// Output results as JSON
    json: bool [.long()],
    /// Run visual interactive live tour (TTY; non-TTY falls back to prompt controls)
    interactive: bool [.long()],
    /// Deterministic presentation pacing; automation defaults to instant
    playback_speed: String [.long().default_value("instant").possible_values(
        ["instant", "half", "normal", "double"].map(bmux_cli_args::PossibleValue::new),
    )],
    /// Run against the live server instead of an ephemeral sandbox
    target_server: bool [.long()],
    /// Record the playbook execution (overrides playbook config)
    record: bool [.long()],
    /// Export the recording as a GIF to the given path (implies --record)
    export_gif: Option<String> [.long()],
    /// Override viewport dimensions as COLSxROWS (e.g. 120x40)
    viewport: Option<String> [.long()],
    /// Override max playbook timeout in seconds
    timeout: Option<u64> [.long()],
    /// Override shell
    shell: Option<String> [.long()],
    /// Define a variable (repeatable). Format: KEY=VALUE
    vars: Vec<String> [.long_named("var")],
    /// Print step-by-step progress to stderr
    verbose: bool [.long().short()],
}
}

impl Parser for Args {
    fn command() -> bmux_cli_args::Command {
        <Self as bmux_cli_args::Args>::augment_args(bmux_cli_args::Command::new(
            "bmux playbook run",
        ))
    }
}

/// A parsed run: what to execute, and how to report it.
struct Prepared {
    playbook: Playbook,
    target_server: bool,
    options: RunOptions,
    report: Report,
}

/// What to do with a run's result.
struct Report {
    json: bool,
    export_gif: Option<String>,
}

/// `bmux playbook run`. Reading the playbook and reporting block, and the GIF
/// export runs another plugin's command, so both run on the blocking pool inside
/// this command's entry; the run itself is a task.
pub(super) async fn run(
    host: super::ExecutionHost,
    cx: &Call,
    ctx: NativeCommandContext,
) -> author::Result<i32> {
    let (ctx, prepared) = cx
        .blocking_entered("playbook-read", move || {
            let prepared = prepare(&ctx);
            (ctx, prepared)
        })
        .await?;
    let Some(prepared) = prepared? else {
        return Ok(0);
    };
    let report = prepared.report;
    let result = bmux_playbook::run_command(
        prepared.playbook,
        prepared.target_server,
        prepared.options,
        host,
    )
    .await
    .map_err(failed)?;
    cx.blocking_entered("playbook-report", move || report.write(&ctx, &result))
        .await?
        .map(i32::from)
        .map_err(failed)
}

/// Recording is another plugin's, which may not be there.
pub(super) fn require_recorder(ctx: &NativeCommandContext) -> Result<()> {
    bmux_error::ensure!(
        ctx.registered_plugins
            .iter()
            .any(|plugin| plugin.id == RECORDER),
        "recording needs the recording plugin; get it with `bmux plugin install {RECORDER}`"
    );
    Ok(())
}

fn failed(error: bmux_error::Error) -> PluginCommandError {
    PluginCommandError::failed(format!("{error:#}"))
}

fn prepare(ctx: &NativeCommandContext) -> Result<Option<Prepared>, PluginCommandError> {
    let args = Args::try_parse_from(
        std::iter::once("bmux playbook run").chain(ctx.arguments.iter().map(String::as_str)),
    )
    .map_err(|e| PluginCommandError::new(i32::from(e.exit_code()), e.to_string()))?;
    read(ctx, args).map_err(failed)
}

/// The run `args` ask for; `None` when they only probe for this runner.
fn read(ctx: &NativeCommandContext, args: Args) -> Result<Option<Prepared>> {
    let Args {
        source,
        json,
        interactive,
        playback_speed,
        target_server,
        record,
        export_gif,
        viewport,
        timeout,
        shell,
        vars,
        verbose,
    } = args;
    let source = source.as_str();
    let playback_speed = playback_speed.as_str();
    let viewport = viewport.as_deref();
    let shell = shell.as_deref();
    let cli_vars = &vars;
    if let Some(probe) = std::env::var_os("BMUX_PLAYBOOK_PROTOCOL_PROBE") {
        let probe = std::path::PathBuf::from(probe);
        bmux_error::ensure!(probe.is_absolute(), "worker probe path must be absolute");
        std::fs::write(probe, b"bmux-playbook-worker-v1")?;
        return Ok(None);
    }
    let parsed = if source == "-" {
        bmux_playbook::parser::parse_stdin().context("failed parsing playbook from stdin")
    } else {
        bmux_playbook::parser::parse_file(std::path::Path::new(source))
            .with_context(|| format!("failed parsing playbook from {source}"))
    };
    let mut playbook = match parsed {
        Ok(playbook) => playbook,
        Err(error) => {
            if let Some(control) = bmux_playbook::managed::ManagedRun::from_env()? {
                control.publish_failure(&format!("{error:#}"))?;
            }
            return Err(error);
        }
    };

    // CLI flags override playbook config.
    if record || export_gif.is_some() {
        playbook.config.record = true;
    }
    if let Some(vp) = viewport {
        let (cols, rows) = bmux_playbook::parse_viewport_string(vp)?;
        playbook.config.viewport.cols = cols;
        playbook.config.viewport.rows = rows;
    }
    if let Some(secs) = timeout {
        playbook.config.timeout = Duration::from_secs(secs);
    }
    if let Some(sh) = shell {
        playbook.config.shell = Some(sh.to_string());
    }

    // CLI --var overrides @var directives.
    for var_str in cli_vars {
        if let Some(eq_pos) = var_str.find('=') {
            let key = var_str[..eq_pos].to_string();
            let value = var_str[eq_pos + 1..].to_string();
            playbook.config.vars.insert(key, value);
        } else {
            bmux_error::bail!("invalid --var format: expected KEY=VALUE, got '{var_str}'");
        }
    }

    // Another bmux may have plugins this one has not.
    if playbook.config.record && !target_server && playbook.config.binary.is_none() {
        require_recorder(ctx)?;
    }

    // Populate bundled plugin IDs so the sandbox can configure plugins.
    playbook.config.bundled_plugin_ids = ctx
        .registered_plugins
        .iter()
        .filter(|info| info.bundled_static)
        .map(|info| info.id.clone())
        .collect();
    playbook.config.verbose = verbose;

    let speed =
        bmux_playbook::PlaybackSpeed::parse(playback_speed).context("invalid playback speed")?;
    Ok(Some(Prepared {
        playbook,
        target_server,
        options: RunOptions {
            interactive,
            playback_speed: speed,
        },
        report: Report { json, export_gif },
    }))
}

impl Report {
    /// Export and print `result`; returns the command's exit status.
    fn write(&self, ctx: &NativeCommandContext, result: &PlaybookResult) -> Result<u8> {
        // Export GIF if requested and a recording was produced.
        if let Some(gif_path) = self.export_gif.as_deref() {
            if let Some(ref rec_id) = result.recording_id {
                let recording_id_str = rec_id.to_string();
                let args = vec![
                    recording_id_str,
                    "--format".to_string(),
                    "gif".to_string(),
                    "--output".to_string(),
                    gif_path.to_string(),
                ];
                let export = ctx
                    .plugin_command_run(&PluginCliCommandRequest::new(
                        RECORDER.into(),
                        "recording-export".into(),
                        args,
                    ))
                    .map_err(|e| bmux_error::err!("{e}"))
                    .and_then(|response| match response.error {
                        Some(error) => Err(bmux_error::Error::msg(error)),
                        None => Ok(response.exit_code),
                    });
                match export {
                    Ok(_) => {
                        if !self.json {
                            switchy_process::println!("exported GIF: {gif_path}");
                        }
                    }
                    Err(e) => {
                        switchy_process::eprintln!("GIF export failed: {e:#}");
                    }
                }
            } else if !self.json {
                switchy_process::eprintln!("GIF export skipped: no recording was produced");
            }
        }

        if self.json {
            let json_str = serde_json::to_string_pretty(result)
                .context("failed serializing playbook result")?;
            switchy_process::println!("{json_str}");
        } else {
            switchy_process::print!("{}", bmux_playbook::format_result(result));
        }

        // A dynamic library has its own standard output buffer, which nothing
        // flushes when the program exits.
        switchy_process::stdout().flush()?;
        Ok(u8::from(!result.pass))
    }
}

bmux_cli_args::args! {
struct Cleanup {
    /// Only list orphaned dirs without deleting
    dry_run: bool [.long()],
    /// Output as JSON
    json: bool [.long()],
}
}

impl Parser for Cleanup {
    fn command() -> bmux_cli_args::Command {
        <Self as bmux_cli_args::Args>::augment_args(bmux_cli_args::Command::new(
            "bmux playbook cleanup",
        ))
    }
}

/// `bmux playbook cleanup` is `bmux sandbox cleanup` for playbooks' sandboxes.
pub(super) fn cleanup(ctx: &NativeCommandContext) -> Result<i32, PluginCommandError> {
    let args = Cleanup::try_parse_from(
        std::iter::once("bmux playbook cleanup").chain(ctx.arguments.iter().map(String::as_str)),
    )
    .map_err(|e| PluginCommandError::new(i32::from(e.exit_code()), e.to_string()))?;
    let failed = |error: std::io::Error| {
        PluginCommandError::failed(format!("failed running bmux sandbox cleanup: {error}"))
    };
    let mut command = std::process::Command::new(std::env::current_exe().map_err(failed)?);
    command.args(["sandbox", "cleanup", "--source", "playbook"]);
    // As this command always did, whatever `sandbox.cleanup` configures.
    command.args(["--all-status", "--older-than", "300"]);
    if args.dry_run {
        command.arg("--dry-run");
    }
    if args.json {
        command.arg("--json");
    }
    let status = command.status().map_err(failed)?;
    Ok(status.code().unwrap_or(1))
}
#[cfg(test)]
mod tests {
    use super::{Args, Parser};
    #[test]
    fn playback_args() {
        let args = Args::try_parse_from(["run", "demo.dsl", "--interactive"]).unwrap();
        assert!(args.interactive);
        assert_eq!(args.playback_speed, "instant");
        for speed in ["instant", "half", "normal", "double"] {
            assert_eq!(
                Args::try_parse_from(["run", "demo.dsl", "--playback-speed", speed])
                    .unwrap()
                    .playback_speed,
                speed
            );
        }
        assert!(Args::try_parse_from(["run", "demo.dsl", "--playback-speed", "fast"]).is_err());
    }
}
