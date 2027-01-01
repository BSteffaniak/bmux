//! Command-line policy; runtime settings remain authoritative at the selected service.
use bmux_cli_args::Parser;
use bmux_performance_plugin_api::{performance_commands, performance_state};
use bmux_performance_state::{PerformanceRecordingLevel, PerformanceRuntimeSettings};
use bmux_plugin_sdk::author::Call;
use bmux_plugin_sdk::{NativeCommandContext, PluginCommandError};

bmux_cli_args::args! {
struct Cli {
    command: PerfCommand [subcommand],
}
}

impl Parser for Cli {
    fn command() -> bmux_cli_args::Command {
        <Self as bmux_cli_args::Args>::augment_args(bmux_cli_args::Command::new("bmux perf"))
    }
}

bmux_cli_args::value_enum! {
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PerfProfileArg {
    Basic,
    Detailed,
    Trace,
}
}

bmux_cli_args::subcommands! {
#[derive(Clone, Debug)]
enum PerfCommand {
    /// Show current runtime performance telemetry settings
    Status {
        /// Print output as JSON
        json: bool [.long()],
    } [],
    /// Enable runtime performance telemetry
    On {
        /// Capture profile level
        profile: PerfProfileArg [.long().default_value("detailed")],
        /// Print output as JSON
        json: bool [.long()],
    } [],
    /// Disable runtime performance telemetry
    Off {
        /// Print output as JSON
        json: bool [.long()],
    } [],
}
}

const fn performance_level_name(level: PerformanceRecordingLevel) -> &'static str {
    match level {
        PerformanceRecordingLevel::Off => "off",
        PerformanceRecordingLevel::Basic => "basic",
        PerformanceRecordingLevel::Detailed => "detailed",
        PerformanceRecordingLevel::Trace => "trace",
    }
}

const fn profile_to_level(profile: PerfProfileArg) -> PerformanceRecordingLevel {
    match profile {
        PerfProfileArg::Basic => PerformanceRecordingLevel::Basic,
        PerfProfileArg::Detailed => PerformanceRecordingLevel::Detailed,
        PerfProfileArg::Trace => PerformanceRecordingLevel::Trace,
    }
}

fn print_performance_settings(settings: &PerformanceRuntimeSettings) {
    switchy_process::println!(
        "runtime performance recording level: {}",
        performance_level_name(settings.recording_level)
    );
    switchy_process::println!("window ms: {}", settings.window_ms);
    switchy_process::println!("max events/sec: {}", settings.max_events_per_sec);
    switchy_process::println!(
        "max payload bytes/sec: {}",
        settings.max_payload_bytes_per_sec
    );
}

pub async fn run(cx: &Call, context: &NativeCommandContext) -> Result<i32, PluginCommandError> {
    let leaf = context
        .command
        .strip_prefix("perf-")
        .ok_or_else(|| PluginCommandError::unknown_command(&context.command))?;
    let cli = Cli::try_parse_from(
        ["bmux perf", leaf]
            .into_iter()
            .chain(context.arguments.iter().map(String::as_str)),
    )
    .map_err(|error| PluginCommandError::new(i32::from(error.exit_code()), error.to_string()))?;
    let (level, json) = match cli.command {
        PerfCommand::Status { json } => (None, json),
        PerfCommand::On { profile, json } => (Some(profile_to_level(profile)), json),
        PerfCommand::Off { json } => (Some(PerformanceRecordingLevel::Off), json),
    };
    let host = cx.require_host(&context.command)?.clone();
    let mut settings: PerformanceRuntimeSettings =
        performance_state::v1::Client::remote(host.clone())
            .get_settings()
            .await
            .map_err(|error| PluginCommandError::failed(error.to_string()))?
            .into();
    if let Some(level) = level {
        settings.recording_level = level;
        settings = performance_commands::v1::Client::remote(host)
            .set_settings(settings.into())
            .await
            .map_err(|error| PluginCommandError::failed(error.to_string()))?
            .into();
    }
    if json {
        switchy_process::println!("{}", serde_json::to_string_pretty(&settings)?);
    } else {
        match level {
            Some(PerformanceRecordingLevel::Off) => {
                switchy_process::println!("runtime performance telemetry disabled");
            }
            Some(_) => switchy_process::println!(
                "runtime performance telemetry enabled ({})",
                performance_level_name(settings.recording_level)
            ),
            None => (),
        }
        print_performance_settings(&settings);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_perf_status_json_flag() {
        let cli = Cli::try_parse_from(["bmux perf", "status", "--json"]).expect("valid CLI args");
        let command = cli.command;
        assert!(matches!(command, PerfCommand::Status { json: true }));
    }

    #[test]
    fn parses_perf_on_defaults_to_detailed_profile() {
        let cli = Cli::try_parse_from(["bmux perf", "on"]).expect("valid CLI args");
        let command = cli.command;
        assert!(matches!(
            command,
            PerfCommand::On {
                profile: PerfProfileArg::Detailed,
                json: false,
            }
        ));
    }

    #[test]
    fn parses_perf_on_with_trace_profile() {
        let cli = Cli::try_parse_from(["bmux perf", "on", "--profile", "trace", "--json"])
            .expect("valid CLI args");
        let command = cli.command;
        assert!(matches!(
            command,
            PerfCommand::On {
                profile: PerfProfileArg::Trace,
                json: true,
            }
        ));
    }

    #[test]
    fn parses_perf_off_json_flag() {
        let cli = Cli::try_parse_from(["bmux perf", "off", "--json"]).expect("valid CLI args");
        let command = cli.command;
        assert!(matches!(command, PerfCommand::Off { json: true }));
    }
}
