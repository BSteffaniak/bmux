use bmux_cli_args::{Args as _, Parser as _, Value as _};
use bmux_cli_schema::{Cli, LogLevel};
use bmux_config::{BmuxConfig, ConfigLoadOverrides, ConfigPaths};
use bmux_error::{Context, Result};
use bmux_plugin_sdk::perf_telemetry::{PhaseChannel, PhasePayload, emit as emit_phase_timing};
use std::sync::Arc;
use switchy_log::Level;
use switchy_time::Instant;

use super::plugin_runtime::{RuntimeCommandState, build_runtime_command_state};
use super::{
    effective_enabled_plugins, install_enabled_client_adapters,
    plugin_commands::PluginCommandRegistry, scan_available_plugins,
};

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub(super) enum ParsedRuntimeCli {
    BuiltIn {
        cli: Cli,
        log_level: LogLevel,
        verbose: bool,
        config_overrides: ConfigLoadOverrides,
        /// Explicitly resolved command state (and runtime owner) for this
        /// process; built-in commands carry it instead of rediscovering it.
        command_state: Option<RuntimeCommandState>,
    },
    ImmediateExit {
        code: u8,
        output: String,
        stderr: bool,
    },
    Plugin {
        target: Option<String>,
        log_level: LogLevel,
        plugin_id: String,
        command_name: String,
        arguments: Vec<String>,
        command_state: Option<RuntimeCommandState>,
        config_overrides: ConfigLoadOverrides,
    },
}

#[derive(Debug, Clone, Default)]
struct RawRuntimeOverrides {
    config_path: Option<std::path::PathBuf>,
}

pub(super) fn parse_runtime_cli(
    runtime_owner: Option<&crate::runtime_owner::RuntimeOwner>,
) -> Result<ParsedRuntimeCli> {
    super::startup_future_marker("parse.enter", 0);
    let total_started = Instant::now();
    let argv = super::script_name::arguments();
    if let Some(version) = version_request(&argv) {
        return Ok(version);
    }
    parse_configured_runtime_cli(&argv, runtime_owner, total_started)
}

/// Parse with the loaded configuration and the scanned plugin registry: every
/// command line except a bare version request.
fn parse_configured_runtime_cli(
    argv: &[std::ffi::OsString],
    runtime_owner: Option<&crate::runtime_owner::RuntimeOwner>,
    total_started: Instant,
) -> Result<ParsedRuntimeCli> {
    let argv_started = Instant::now();
    super::startup_future_marker("parse.raw_overrides.before", 0);
    let host_argv = &argv[..host_arguments_end(argv)];
    let raw_overrides = apply_runtime_override_from_raw_args(host_argv)?;
    super::startup_future_marker("parse.raw_overrides.after", 0);
    let argv_us = argv_started.elapsed().as_micros();
    let slot_started = Instant::now();
    // Resolve the active slot (if any) before loading config, so that
    // slot-aware paths / env propagation apply to the rest of bootstrap.
    super::startup_future_marker("parse.slot.before", 0);
    let slot_state = super::slot::active_slot();
    super::startup_future_marker("parse.slot.after", 0);
    if let super::slot::ActiveSlotState::Resolved { slot, .. } = &*slot_state {
        // Propagate BMUX_SLOT_NAME so child processes (daemon, sandboxed
        // re-execs, etc.) inherit the active slot name.
        // SAFETY: CLI bootstrap, before threads spawn.
        unsafe { std::env::set_var(bmux_slots::SLOT_NAME_ENV, &slot.name) };
    }
    if let super::slot::ActiveSlotState::Unknown { name, known, .. } = &*slot_state {
        bmux_error::bail!(
            "active slot {name:?} is not declared in the slot manifest (known: {known:?}). \
             Add it to slots.toml or unset BMUX_SLOT_NAME."
        );
    }
    let slot_us = slot_started.elapsed().as_micros();
    super::startup_future_marker("parse.before_config", 0);
    let config_started = Instant::now();
    let config_overrides = config_overrides(raw_overrides.config_path, &slot_state);
    // Neither a broken configuration nor a broken plugin dependency graph may
    // strand the local installation: the few static commands that repair it run
    // without both, when asked to (`--core-builtins-only`) or when either fails.
    // Never retry a plugin callback, synthesize a plugin registry, or invoke any
    // other command without the normal selected host authority.
    if argv.iter().any(|arg| arg == "--core-builtins-only")
        && let Some(cli) = repair_command(argv)
        && cli.core_builtins_only
    {
        return Ok(without_plugins(cli, config_overrides));
    }
    let (config, paths) = match load_config(&config_overrides, &slot_state) {
        Ok(loaded) => loaded,
        Err(error) => return repair_or(argv, config_overrides, error),
    };
    super::startup_future_marker("parse.after_config", 0);
    let config_us = config_started.elapsed().as_micros();
    let scan_started = Instant::now();
    super::startup_future_marker("parse.scan.before", 0);
    let registry = match scan_available_plugins(&config, &paths) {
        Ok(registry) => Arc::new(registry),
        Err(error) => return repair_or(argv, config_overrides, error),
    };
    super::startup_future_marker("parse.scan.after", 0);
    let scan_us = scan_started.elapsed().as_micros();
    let state_started = Instant::now();
    super::startup_future_marker("parse.command_state.before", 0);
    super::startup_future_marker("parse.registry.before_build", 0);
    let commands = match super::plugin_runtime::installed::check(&config, &registry) {
        Ok(commands) => commands,
        Err(error) => return repair_or(argv, config_overrides, error),
    };
    super::startup_future_marker("parse.registry.after_build", 0);
    let commands_us = state_started.elapsed().as_micros();
    let command_state = match build_runtime_command_state(
        config.clone(),
        paths,
        Arc::clone(&registry),
        runtime_owner,
    ) {
        Ok(command_state) => command_state,
        Err(error) => return repair_or(argv, config_overrides, error),
    };
    super::startup_future_marker("parse.command_state.after", 0);
    install_enabled_client_adapters(&config, &registry, &command_state.paths);
    super::startup_future_marker("parse.after_client_adapters", 0);
    let state_us = state_started.elapsed().as_micros();
    super::startup_future_marker("parse.before_registry_parse", 0);
    let parse_started = Instant::now();
    let parsed = match parse_runtime_cli_with_commands(
        argv,
        &commands,
        commands_us,
        Some(command_state),
        config_overrides.clone(),
    ) {
        // Their commands and bmux's own do not fit together.
        Err(error) if command_tree(&commands).is_err() => {
            return repair_or(argv, config_overrides, error);
        }
        parsed => parsed?,
    };
    emit_parse_phase_timing(
        argv_us,
        slot_us,
        config_us,
        scan_us,
        state_us,
        parse_started.elapsed().as_micros(),
        total_started.elapsed().as_micros(),
    );
    Ok(parsed)
}

/// The command in `argv` if it is one that finds or repairs what is wrong with an
/// installation, on this host.
fn repair_command(argv: &[std::ffi::OsString]) -> Option<Cli> {
    use bmux_cli_schema::{Command, ConfigCommand, ConfigProfilesCommand};
    let cli = Cli::try_parse_from(argv).ok()?;
    let repairs = cli.target.is_none()
        && matches!(
            cli.command,
            Some(
                Command::Doctor { .. }
                    | Command::Config {
                        command: ConfigCommand::Path { .. }
                            | ConfigCommand::Get { .. }
                            | ConfigCommand::Set { .. }
                            | ConfigCommand::Unset { .. }
                            | ConfigCommand::Profiles {
                                command: ConfigProfilesCommand::Lint { .. }
                            }
                    }
            )
        );
    repairs.then_some(cli)
}

/// What to do when `error` keeps bmux from starting: run the command in `argv` if it is a
/// [`repair_command`], else say which those are.
fn repair_or(
    argv: &[std::ffi::OsString],
    config_overrides: ConfigLoadOverrides,
    error: bmux_error::Error,
) -> Result<ParsedRuntimeCli> {
    if let Some(cli) = repair_command(argv) {
        // Not only what the command itself finds may be wrong.
        switchy_process::eprintln!(
            "bmux warning: bmux cannot start with its configuration: {error:#}"
        );
        return Ok(without_plugins(cli, config_overrides));
    }
    Err(error.context(
        "bmux cannot start with its configuration (`bmux doctor` shows what is wrong; \
         `bmux config set KEY VALUE` and `bmux config unset KEY` repair a setting)",
    ))
}

/// Run `cli` with neither a configuration nor plugins loaded for it.
fn without_plugins(cli: Cli, config_overrides: ConfigLoadOverrides) -> ParsedRuntimeCli {
    ParsedRuntimeCli::BuiltIn {
        verbose: cli.verbose,
        log_level: resolve_log_level(
            cli.verbose,
            cli.log_level,
            switchy_env::var("BMUX_LOG_LEVEL").ok().as_deref(),
        ),
        cli,
        config_overrides,
        command_state: None,
    }
}

/// The layers over and under the configuration file: `config_path` on top.
fn config_overrides(
    config_path: Option<std::path::PathBuf>,
    slot_state: &super::slot::ActiveSlotState,
) -> ConfigLoadOverrides {
    let mut config_overrides = ConfigLoadOverrides::from_env_with_cli(config_path);
    // When a slot is active and `inherit_base = true`, layer the shared
    // `<config_root>/base.toml` underneath the slot's config.
    if let super::slot::ActiveSlotState::Resolved { slot, .. } = slot_state
        && slot.inherit_base
    {
        config_overrides.base_config_path = Some(bmux_slots::default_base_config_path());
    }
    config_overrides
}

/// Loads the active slot's configuration, or the default one.
fn load_config(
    config_overrides: &ConfigLoadOverrides,
    slot_state: &super::slot::ActiveSlotState,
) -> Result<(BmuxConfig, ConfigPaths)> {
    let paths = super::slot::active_paths(slot_state);
    let config = BmuxConfig::load_with_paths_and_overrides(&paths, config_overrides)?;
    Ok((config, paths))
}

/// Where bmux's own arguments end: what follows a command that parses its
/// arguments itself is not bmux's, even where it reads like a bmux option.
/// Which command that is takes a configuration, so one is loaded for it when
/// such an option follows the command's name.
fn host_arguments_end(argv: &[std::ffi::OsString]) -> usize {
    let all = argv.len();
    let Some(command) = leading_global_prefix_len(argv) else {
        return all;
    };
    let is_override = |arg: &std::ffi::OsString| {
        arg.to_str().is_some_and(|arg| {
            let flag = arg.split_once('=').map_or(arg, |(flag, _)| flag);
            matches!(flag, "--runtime" | "--config")
        })
    };
    if !argv[command..].iter().any(is_override) {
        return all;
    }
    // Whatever is wrong here is reported when the arguments are parsed.
    let forwarded = || -> Result<Option<usize>> {
        let leading = apply_runtime_override_from_raw_args(&argv[..command])?;
        let slot = super::slot::active_slot();
        let overrides = config_overrides(leading.config_path, &slot);
        let (mut config, paths) = load_config(&overrides, &slot)?;
        let registry = scan_available_plugins(&config, &paths)?;
        config.plugins.enabled = effective_enabled_plugins(&config, &registry);
        let commands = PluginCommandRegistry::build(&config, &registry)?;
        Ok(forwarded_arguments_start(argv, &commands))
    };
    forwarded().ok().flatten().unwrap_or(all)
}

/// Where the arguments of the command in `argv` start, if it declares
/// `forward-help`: that is a command which parses all of them itself.
fn forwarded_arguments_start(
    argv: &[std::ffi::OsString],
    commands: &PluginCommandRegistry,
) -> Option<usize> {
    let raw = argv[leading_global_prefix_len(argv)?..]
        .iter()
        .map(|arg| arg.to_str().map(ToString::to_string))
        .collect::<Option<Vec<_>>>()?;
    let resolved = commands.resolve(&raw)?;
    let schema = &resolved.schema;
    (schema.forward_help && schema.arguments.iter().all(|argument| !argument.required))
        .then(|| argv.len() - resolved.arguments.len())
}

/// `bmux --version` (or `-V`) alone: the version is the static schema's, so
/// answer it before loading configuration or scanning plugins, which no
/// version output depends on. Anything else on the line takes the full path,
/// where a plugin command may own the arguments.
fn version_request(argv: &[std::ffi::OsString]) -> Option<ParsedRuntimeCli> {
    let [_, flag] = argv else {
        return None;
    };
    if flag != "--version" && flag != "-V" {
        return None;
    }
    let error = Cli::try_parse_from(argv).err()?;
    (error.kind() == bmux_cli_args::ErrorKind::DisplayVersion).then(|| {
        ParsedRuntimeCli::ImmediateExit {
            code: 0,
            output: error.to_string(),
            stderr: false,
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn emit_parse_phase_timing(
    argv_us: u128,
    slot_us: u128,
    config_us: u128,
    scan_us: u128,
    state_us: u128,
    parse_us: u128,
    total_us: u128,
) {
    let payload = PhasePayload::new("parse_runtime_cli")
        .field("argv_us", argv_us)
        .field("slot_us", slot_us)
        .field("config_us", config_us)
        .field("scan_us", scan_us)
        .field("state_us", state_us)
        .field("parse_us", parse_us)
        .field("total_us", total_us)
        .finish();
    emit_phase_timing(PhaseChannel::Plugin, &payload);
}

fn apply_runtime_override_from_raw_args(
    argv: &[std::ffi::OsString],
) -> Result<RawRuntimeOverrides> {
    let mut overrides = RawRuntimeOverrides::default();
    let mut index = 1usize;
    while index < argv.len() {
        let arg = argv[index].to_string_lossy();
        if arg == "--" {
            break;
        }
        if let Some(value) = arg.strip_prefix("--runtime=") {
            let runtime = validate_runtime_name(value)?;
            // SAFETY: this runs during CLI bootstrap before background tasks/threads are spawned.
            unsafe { std::env::set_var("BMUX_RUNTIME_NAME", runtime) };
            index += 1;
            continue;
        }
        if arg == "--runtime" {
            let Some(value) = argv.get(index + 1) else {
                bmux_error::bail!("--runtime requires a value")
            };
            let runtime = validate_runtime_name(&value.to_string_lossy())?;
            // SAFETY: this runs during CLI bootstrap before background tasks/threads are spawned.
            unsafe { std::env::set_var("BMUX_RUNTIME_NAME", runtime) };
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--config=") {
            let path = resolve_cli_path_override(value, "--config")?;
            overrides.config_path = Some(std::path::PathBuf::from(path));
            index += 1;
            continue;
        }
        if arg == "--config" {
            let Some(value) = argv.get(index + 1) else {
                bmux_error::bail!("--config requires a value")
            };
            let path = resolve_cli_path_override(&value.to_string_lossy(), "--config")?;
            overrides.config_path = Some(std::path::PathBuf::from(path));
            index += 2;
            continue;
        }
        index += 1;
    }
    Ok(overrides)
}

fn resolve_cli_path_override(value: &str, flag: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bmux_error::bail!("{flag} requires a non-empty path")
    }
    let path = std::path::PathBuf::from(trimmed);
    let resolved = if switchy_fs::is_absolute(&path) {
        path
    } else {
        switchy_env::current_dir()
            .with_context(|| format!("failed resolving relative path for {flag}"))?
            .join(path)
    };
    Ok(resolved.to_string_lossy().into_owned())
}

fn validate_runtime_name(value: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bmux_error::bail!("runtime name cannot be empty")
    }
    if trimmed == "default" {
        return Ok(trimmed.to_string());
    }
    if trimmed
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Ok(trimmed.to_string());
    }
    bmux_error::bail!("runtime name can only include letters, numbers, '-', '_' or '.'")
}

/// Parse with the commands of the enabled plugins in `registry`, as starting does.
#[cfg(test)]
pub(super) fn parse_runtime_cli_with_registry(
    argv: &[std::ffi::OsString],
    config: &BmuxConfig,
    registry: &bmux_plugin::PluginRegistry,
    command_state: Option<RuntimeCommandState>,
    config_overrides: ConfigLoadOverrides,
) -> Result<ParsedRuntimeCli> {
    let mut command_config = config.clone();
    command_config.plugins.enabled = command_state.as_ref().map_or_else(
        || effective_enabled_plugins(config, registry),
        |state| state.enabled_plugins.clone(),
    );
    let registry_started = Instant::now();
    let command_registry = PluginCommandRegistry::build(&command_config, registry)
        .context("failed building plugin CLI command registry")?;
    let registry_us = registry_started.elapsed().as_micros();
    parse_runtime_cli_with_commands(
        argv,
        &command_registry,
        registry_us,
        command_state,
        config_overrides,
    )
}

#[allow(clippy::too_many_lines)] // Single parse flow keeps fast-path/fallback ownership clear.
fn parse_runtime_cli_with_commands(
    argv: &[std::ffi::OsString],
    command_registry: &PluginCommandRegistry,
    registry_us: u128,
    command_state: Option<RuntimeCommandState>,
    config_overrides: ConfigLoadOverrides,
) -> Result<ParsedRuntimeCli> {
    super::startup_future_marker("parse.registry.enter", 0);
    let total_started = Instant::now();
    let resolve_started = Instant::now();
    if let Some(raw_args) = argv
        .iter()
        .skip(1)
        .map(|arg| arg.to_str().map(ToString::to_string))
        .collect::<Option<Vec<_>>>()
        && let Some(resolved) = command_registry.resolve(&raw_args)
        // Installed leaves use the same tree for direct and prefixed invocations,
        // including inherited globals, help, validation and default handling.
        && !command_registry.installs_leaf(&Cli::command(), &raw_args[..raw_args.len() - resolved.arguments.len()], &resolved.plugin_id)
    {
        let normalized = match PluginCommandRegistry::validate_arguments(
            &resolved.schema,
            &resolved.arguments,
        ) {
            Ok(arguments) => arguments,
            Err(error) => {
                if let Some(error) = error.downcast_ref::<bmux_cli_args::Error>() {
                    return Ok(ParsedRuntimeCli::ImmediateExit {
                        code: error.exit_code(),
                        output: error.to_string(),
                        stderr: error.use_stderr(),
                    });
                }
                return Err(error);
            }
        };
        let verbose = raw_args.iter().any(|arg| arg == "--verbose" || arg == "-v");
        let log_level = resolve_log_level(
            verbose,
            None,
            switchy_env::var("BMUX_LOG_LEVEL").ok().as_deref(),
        );
        if !raw_args.iter().any(|arg| arg == "--core-builtins-only") {
            emit_parse_with_registry_phase_timing(
                registry_us,
                resolve_started.elapsed().as_micros(),
                0,
                0,
                total_started.elapsed().as_micros(),
            );
            return Ok(ParsedRuntimeCli::Plugin {
                target: None,
                log_level,
                plugin_id: resolved.plugin_id,
                command_name: resolved.command_name,
                arguments: normalized,
                command_state,
                config_overrides,
            });
        }
    }
    let resolve_us = resolve_started.elapsed().as_micros();
    super::startup_future_marker("parse.before_command_tree", 0);
    let augment_started = Instant::now();
    let command = command_tree(command_registry)?;
    let augment_us = augment_started.elapsed().as_micros();
    super::startup_future_marker("parse.before_matches", 0);
    let matches_started = Instant::now();
    // A command that parses its arguments itself gets every one of them, also
    // those that mean something to bmux.
    let host_end = forwarded_arguments_start(argv, command_registry).unwrap_or(argv.len());
    let matches = match command.try_get_matches_from(argv[..host_end].iter().cloned()) {
        Ok(matches) => matches,
        Err(error) => {
            return Ok(match error.kind() {
                bmux_cli_args::ErrorKind::DisplayHelp
                | bmux_cli_args::ErrorKind::DisplayVersion => ParsedRuntimeCli::ImmediateExit {
                    code: 0,
                    output: error.to_string(),
                    stderr: false,
                },
                _ => ParsedRuntimeCli::ImmediateExit {
                    code: 2,
                    output: error.to_string(),
                    stderr: true,
                },
            });
        }
    };
    let matches_us = matches_started.elapsed().as_micros();
    emit_parse_with_registry_phase_timing(
        registry_us,
        resolve_us,
        augment_us,
        matches_us,
        total_started.elapsed().as_micros(),
    );
    let verbose = matches.flag("verbose");
    let log_level = resolve_log_level(
        verbose,
        matches
            .value("log_level")
            .and_then(|level| LogLevel::parse(level).ok()),
        switchy_env::var("BMUX_LOG_LEVEL").ok().as_deref(),
    );
    let core_builtins_only = matches.flag("core_builtins_only");
    if !core_builtins_only {
        let (path, leaf_matches) = matches.selected_path();
        if let Some(resolved) = command_registry.resolve_exact_path(&path) {
            // Existing host leaves can be proxied by plugins with a trailing
            // argument contract. Their host matches do not contain that
            // contract's IDs. Preserve the validated raw leaf arguments instead
            // of silently dropping flags after a leading global option.
            let arguments = leading_global_prefix_len(argv)
                .and_then(|start| {
                    argv[start..]
                        .iter()
                        .map(|arg| arg.to_str().map(ToString::to_string))
                        .collect::<Option<Vec<_>>>()
                })
                .and_then(|raw| command_registry.resolve(&raw))
                .filter(|raw| {
                    resolved
                        .schema
                        .arguments
                        .iter()
                        .any(|arg| arg.trailing_var_arg)
                        && raw.plugin_id == resolved.plugin_id
                        && raw.command_name == resolved.command_name
                })
                .map_or_else(
                    || {
                        PluginCommandRegistry::normalize_arguments_from_matches(
                            &resolved.schema,
                            leaf_matches,
                        )
                    },
                    |raw| raw.arguments,
                );
            return Ok(ParsedRuntimeCli::Plugin {
                target: matches.value("connection_target").map(ToOwned::to_owned),
                log_level,
                plugin_id: resolved.plugin_id,
                command_name: resolved.command_name,
                arguments,
                command_state,
                config_overrides,
            });
        }
    }

    let cli =
        Cli::from_matches(&matches).map_err(|error| bmux_error::Error::msg(error.to_string()))?;
    Ok(ParsedRuntimeCli::BuiltIn {
        cli,
        log_level,
        verbose,
        config_overrides,
        command_state,
    })
}

/// The whole command tree bmux parses: the declared commands, then the
/// enabled plugins' commands.
pub(super) fn command_tree(
    command_registry: &PluginCommandRegistry,
) -> Result<bmux_cli_args::Command> {
    // Declarations number arguments and subcommands from one counter. A global
    // declared after the subcommand field must remain after local options,
    // independent of how many commands are static in this build.
    let command = stable_trailing_globals(Cli::command());
    #[cfg(feature = "bench")]
    let command = command.subcommand(
        bmux_cli_args::Command::new("bench")
            .about("Portable terminal benchmarks (also available as bmux-bench)")
            .disable_help_flag(true)
            .arg(
                bmux_cli_args::Arg::new("arguments")
                    .num_args(0, usize::MAX)
                    .trailing_var_arg(true)
                    .allow_hyphen_values(true),
            ),
    );
    super::startup_future_marker("parse.after_command_tree", 0);
    command_registry
        .augment_command(command)
        .context("failed augmenting CLI with plugin commands")
}

fn stable_trailing_globals(root: bmux_cli_args::Command) -> bmux_cli_args::Command {
    let Some(last_child) = root
        .get_subcommands()
        .map(bmux_cli_args::Command::get_display_order)
        .max()
    else {
        return root;
    };
    // The generated --help flag has order 999. Reserve the preceding
    // slots for trailing host globals, retaining their relative order.
    let mut trailing: Vec<_> = root
        .get_arguments()
        .filter(|arg| arg.is_global() && arg.get_display_order() > last_child)
        .map(|arg| (arg.get_display_order(), arg.get_id().to_owned()))
        .collect();
    trailing.sort_unstable();
    let first = 999usize.saturating_sub(trailing.len());
    root.mut_args(|arg| {
        if let Some(index) = trailing.iter().position(|(_, id)| *id == arg.get_id()) {
            arg.display_order(first + index)
        } else {
            arg
        }
    })
}

/// Locate the selected path after validated leading host options. Unknown or
/// variadic options deliberately retain the matches fallback.
fn leading_global_prefix_len(argv: &[std::ffi::OsString]) -> Option<usize> {
    let root = Cli::command();
    let mut index = 1;
    while let Some(value) = argv.get(index) {
        let value = value.to_str()?;
        if !value.starts_with('-') {
            return Some(index);
        }
        let (flag, inline) = value
            .split_once('=')
            .map_or((value, false), |(flag, _)| (flag, true));
        let argument = root.get_arguments().find(|argument| {
            argument
                .get_long()
                .is_some_and(|long| flag.strip_prefix("--") == Some(long))
                || argument
                    .get_short()
                    .is_some_and(|short| flag == format!("-{short}"))
        })?;
        let (min, max) = argument.value_count_range();
        if min != max || max > 1 {
            return None;
        }
        index += 1 + usize::from(!inline && max == 1);
    }
    None
}

#[cfg(test)]
mod proxy_argument_tests {
    use super::*;
    use bmux_plugin::PluginRegistry;

    #[test]
    fn a_command_that_parses_its_arguments_gets_all_of_them() {
        let mut plugins = PluginRegistry::new();
        plugins
            .register_bundled_manifest(
                r#"
id = "fixture.runner"
name = "Runner"
version = "1.0.0"
owns_namespaces = ["runner"]
[[commands]]
name = "runner"
path = ["runner"]
summary = "Run a program"
expose_in_cli = true
forward_help = true
[[commands.arguments]]
name = "args"
kind = "string"
position = 0
multiple = true
trailing_var_arg = true
allow_hyphen_values = true
"#,
            )
            .unwrap();
        let mut config = BmuxConfig::default();
        config.plugins.enabled.push("fixture.runner".into());
        for arguments in [
            &[][..],
            &["--help"],
            &["-V"],
            &["--log-level", "loud"],
            &["-v", "--target", "x"],
            &["--", "-odd.js"],
            &["a.js", "--", "--config=b", "--runtime", ""],
        ] {
            let argv: Vec<_> = ["bmux", "--log-level", "warn", "runner"]
                .iter()
                .chain(arguments)
                .map(std::ffi::OsString::from)
                .collect();
            let parsed = parse_runtime_cli_with_registry(
                &argv,
                &config,
                &plugins,
                None,
                ConfigLoadOverrides::default(),
            )
            .unwrap();
            let ParsedRuntimeCli::Plugin {
                target,
                arguments: received,
                ..
            } = parsed
            else {
                panic!("{arguments:?} did not reach the command");
            };
            assert_eq!(received, arguments);
            assert_eq!(target, None);
        }
    }

    #[test]
    fn descriptor_cli_preserves_defaults_repeats_aliases_and_help() {
        let mut plugins = PluginRegistry::new();
        plugins
            .register_bundled_manifest(
                r#"
id = "fixture.owner"
name = "Fixture"
version = "1.0.0"
owns_namespaces = ["fixture"]
[[commands]]
name = "internal-name"
path = ["fixture", "inspect"]
aliases = [["fixture", "show"]]
summary = "Inspect fixture"
expose_in_cli = true
[[commands.arguments]]
name = "lines"
long = "lines"
kind = "integer"
default_value = "50"
[[commands.arguments]]
name = "mode"
long = "mode"
kind = "choice"
choice_values = ["normal", "quick"]
choice_aliases = { fast = "quick" }
[[commands.arguments]]
name = "include"
long = "include"
kind = "string"
multiple = true
"#,
            )
            .unwrap();
        let mut config = BmuxConfig::default();
        config.plugins.enabled.push("fixture.owner".into());
        let parse = |argv: &[&str]| {
            parse_runtime_cli_with_registry(
                &argv
                    .iter()
                    .map(std::ffi::OsString::from)
                    .collect::<Vec<_>>(),
                &config,
                &plugins,
                None,
                bmux_config::ConfigLoadOverrides::default(),
            )
            .unwrap()
        };
        for prefix in [vec!["bmux"], vec!["bmux", "--runtime", "default"]] {
            let mut argv = prefix;
            argv.extend(["fixture", "show"]);
            let mut help = argv.clone();
            help.push("--help");
            let ParsedRuntimeCli::ImmediateExit {
                code: 0,
                stderr: false,
                output,
            } = parse(&help)
            else {
                panic!("expected help")
            };
            assert!(output.contains("bmux fixture show"), "{output}");
            assert!(output.contains("--runtime"));
            assert!(output.contains("50"));
            let mut invalid = argv.clone();
            invalid.extend(["--mode", "invalid"]);
            assert!(matches!(
                parse(&invalid),
                ParsedRuntimeCli::ImmediateExit {
                    code: 2,
                    stderr: true,
                    ..
                }
            ));
            argv.extend(["--mode=fast", "--include", "first", "--include=last"]);
            let ParsedRuntimeCli::Plugin {
                command_name,
                arguments,
                ..
            } = parse(&argv)
            else {
                panic!("expected plugin command")
            };
            assert_eq!(command_name, "internal-name");
            assert_eq!(
                arguments,
                [
                    "--lines",
                    "50",
                    "--mode",
                    "quick",
                    "--include",
                    "first",
                    "--include",
                    "last"
                ]
            );
        }
    }

    #[test]
    fn leading_globals_preserve_host_leaf_proxy_flags() {
        let mut registry = PluginRegistry::new();
        registry.register_bundled_manifest(
            "id='fixture.proxy'\nname='Proxy'\nversion='1.0.0'\nowns_namespaces=['terminal']\n[[commands]]\nname='terminal-doctor'\nsummary='Proxy diagnostic'\npath=['terminal','doctor']\nexpose_in_cli=true\n[[commands.arguments]]\nname='args'\nkind='string'\nposition=0\nmultiple=true\ntrailing_var_arg=true\nallow_hyphen_values=true\n",
        ).unwrap();
        let mut config = BmuxConfig::default();
        config.plugins.enabled.push("fixture.proxy".into());
        let argv = [
            "bmux",
            "--runtime",
            "default",
            "--target",
            "local",
            "--config",
            "/tmp/owned.toml",
            "terminal",
            "doctor",
            "--json",
            "--trace",
        ]
        .map(std::ffi::OsString::from);
        let parsed = parse_runtime_cli_with_registry(
            &argv,
            &config,
            &registry,
            None,
            ConfigLoadOverrides::default(),
        )
        .unwrap();
        match parsed {
            ParsedRuntimeCli::Plugin { arguments, .. } => {
                assert_eq!(arguments, ["--json", "--trace"]);
            }
            other => panic!("expected proxy, got {other:?}"),
        }
    }
}

fn emit_parse_with_registry_phase_timing(
    registry_us: u128,
    resolve_us: u128,
    augment_us: u128,
    matches_us: u128,
    total_us: u128,
) {
    let payload = PhasePayload::new("parse_runtime_cli_with_registry")
        .field("command_registry_us", registry_us)
        .field("resolve_us", resolve_us)
        .field("command_augment_us", augment_us)
        .field("command_matches_us", matches_us)
        .field("total_us", total_us)
        .finish();
    emit_phase_timing(PhaseChannel::Plugin, &payload);
}

pub(super) fn resolve_log_level(
    verbose: bool,
    cli_level: Option<LogLevel>,
    env_level: Option<&str>,
) -> LogLevel {
    if let Some(level) = cli_level {
        return level;
    }
    if verbose {
        return LogLevel::Debug;
    }
    if let Some(raw) = env_level
        && let Some(level) = parse_log_level(raw)
    {
        return level;
    }
    LogLevel::Info
}

pub(super) fn parse_log_level(raw: &str) -> Option<LogLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "error" => Some(LogLevel::Error),
        "warn" | "warning" => Some(LogLevel::Warn),
        "info" => Some(LogLevel::Info),
        "debug" => Some(LogLevel::Debug),
        "trace" => Some(LogLevel::Trace),
        _ => None,
    }
}

pub(super) const fn event_level(level: LogLevel) -> Level {
    match level {
        LogLevel::Error => Level::ERROR,
        LogLevel::Warn => Level::WARN,
        LogLevel::Info => Level::INFO,
        LogLevel::Debug => Level::DEBUG,
        LogLevel::Trace => Level::TRACE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_start_help_keeps_trailing_global_after_last_local_option() {
        let help = stable_trailing_globals(Cli::command())
            .try_get_matches_from(["bmux", "help", "server", "start"])
            .unwrap_err()
            .to_string();
        let local = help.find("--no-rolling-capture-images").unwrap();
        let global = help.find("--log-level").unwrap();
        assert!(local < global && global < help.find("-h, --help").unwrap());
    }

    #[test]
    fn version_alone_answers_without_plugins() {
        let argv = |args: &[&str]| {
            args.iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>()
        };
        for flag in ["--version", "-V"] {
            let Some(ParsedRuntimeCli::ImmediateExit {
                code,
                output,
                stderr,
            }) = version_request(&argv(&["bmux", flag]))
            else {
                panic!("{flag} is answered statically");
            };
            assert_eq!(code, 0);
            assert!(!stderr);
            assert_eq!(
                output.trim(),
                format!("bmux {}", bmux_cli_schema::version())
            );
        }
        // Anything else may belong to a plugin command and takes the full path.
        assert!(version_request(&argv(&["bmux", "plugin", "--version"])).is_none());
        assert!(version_request(&argv(&["bmux", "--verbose", "--version"])).is_none());
        assert!(version_request(&argv(&["bmux"])).is_none());
    }

    #[test]
    fn raw_arg_config_override_returns_resolved_path() {
        let args = vec![
            std::ffi::OsString::from("bmux"),
            std::ffi::OsString::from("--config"),
            std::ffi::OsString::from("./test.toml"),
        ];
        let overrides = apply_runtime_override_from_raw_args(&args).expect("apply overrides");
        let path = overrides.config_path.expect("config path override set");
        assert!(path.ends_with("test.toml"));
    }
}
