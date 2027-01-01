use crate::connection::{
    ConnectionContext, ConnectionPolicyScope, ServerRuntimeMetadata, connect_raw,
    connect_raw_with_context, connect_with_context, current_cli_build_id, map_client_connect_error,
    read_server_runtime_metadata, remove_server_runtime_metadata_file,
    write_server_runtime_metadata,
};
use crate::input::{InputProcessor, Keymap, RuntimeAction};
use bmux_client::BmuxClient;
use bmux_config::{BmuxConfig, push_process_config_overrides};
use bmux_error::{Context, Result};
use std::time::Duration;
use switchy_time::Instant;
use switchy_uuid::Uuid;

mod action_dispatch;
pub mod attach;
mod attach_selected;
#[cfg(unix)]
mod bare_terminal;
mod bootstrap;
mod built_in_commands;
mod cli_parse;
#[cfg(all(
    test,
    feature = "bundled-plugins",
    feature = "web",
    feature = "device-seal",
    not(feature = "bench")
))]
mod cli_pin_tests;
#[cfg(test)]
mod cli_styled_output_tests;
#[cfg(all(
    test,
    feature = "bundled-plugins",
    feature = "web",
    feature = "device-seal",
    not(feature = "bench")
))]
mod cli_tree_tests;
mod config_cli;
mod config_watch;
mod device_seal_broker;
mod diagnostics_layer;
mod dispatch;
mod doctor_cli;
#[cfg(feature = "saved-hosts")]
mod kiosk_cli;
mod launch_lease;
mod launch_owner;
mod logs_cli;
mod logs_watch;
mod managed_companion;
mod nested_wait;
mod open_files;
mod perf_telemetry;
mod plugin_commands;
mod plugin_host;
mod plugin_invoke;
mod plugin_kernel;
mod plugin_runtime;
pub mod priority;
#[cfg(feature = "playbook-host")]
pub use plugin_runtime::RuntimeCommandState;
#[cfg(feature = "docs-test")]
pub use plugin_runtime::bundled_cli_command_for_docs;
mod prompt;
mod recording_bridge;
mod render_cli;
mod sandbox_cli;
pub mod script_name;
mod server_autostart;
mod server_commands;
mod server_runtime;
mod session_cli;
mod session_follow;
mod shaders_cli;
pub use plugin_runtime::resolve_plugin_search_paths as plugin_search_roots;
mod shutdown_signals;
pub mod slot;
mod slot_cli;
mod start;
mod startup_ownership;
mod terminal_doctor;
mod terminal_protocol;
#[cfg(feature = "web")]
mod web_attach;

use self::logs_watch::active_log_file_path;
pub use action_dispatch::{ActionDispatchError, ActionDispatchRequest};
pub use attach::runtime::AttachRunOutcome;
use attach::runtime::run_session_attach_with_client;
pub use attach::state::AttachExitReason;
use bootstrap::{
    DefaultAttachOptions, LogProcessScope, init_logging, map_attach_client_error,
    map_cli_client_error, run_default_server_attach, run_server_start, run_session_attach,
};
use built_in_commands::{BuiltInHandlerId, built_in_command_by_handler};
use cli_parse::{ParsedRuntimeCli, event_level, parse_runtime_cli, resolve_log_level};
use config_cli::{
    run_config_get, run_config_path, run_config_profiles_diff, run_config_profiles_evaluate,
    run_config_profiles_explain, run_config_profiles_lint, run_config_profiles_list,
    run_config_profiles_resolve, run_config_profiles_set_active_at_path, run_config_profiles_show,
    run_config_profiles_switch, run_config_scope_explain, run_config_set, run_config_show,
    run_config_unset,
};
use device_seal_broker::run_device_seal_broker;
use dispatch::run_command;
use doctor_cli::run_doctor;
use logs_cli::{run_logs_level, run_logs_path};
pub use plugin_kernel::KernelClientFactory;
use plugin_kernel::{
    EFFECTIVE_LOG_LEVEL, LOG_CONTROL, available_capability_providers,
    available_service_descriptors, core_provided_capabilities, enter_host_kernel_client_factory,
    enter_host_kernel_connection, host_kernel_bridge, service_descriptors_from_declarations,
};
use plugin_runtime::{
    STARTING_WAIT, activate_loaded_plugins, announce_stop_requested, command_accepts_repeat,
    compose_runtime_command_state, deactivate_loaded_plugins, dispatch_event,
    dispatch_stopping_event, effective_enabled_plugins, install_enabled_client_adapters,
    load_enabled_plugins, plugin_command_policy_hints, plugin_event_bridge_loop,
    plugin_host_metadata, plugin_system_event, resolve_plugin_search_paths,
    run_external_plugin_command, run_plugin_keybinding_command,
    run_plugin_keybinding_command_with_state, scan_available_plugins, validate_enabled_plugins,
};
pub use prompt::{
    PromptEvent, PromptField, PromptFormField, PromptFormLayout, PromptFormSection,
    PromptFormValue, PromptOption, PromptPolicy, PromptRequest, PromptResponse, PromptSubmitError,
    PromptValidation, PromptValue, PromptWidth,
};
use sandbox_cli::{
    BundleIncludeOptions, BundleSandboxOptions, InspectTargetOptions, RerunSandboxOptions,
    RunSandboxOptions, TriageBundleOptions, TriageSandboxOptions, run_sandbox_bundle,
    run_sandbox_cleanup, run_sandbox_doctor, run_sandbox_inspect, run_sandbox_list,
    run_sandbox_open, run_sandbox_rebuild_index, run_sandbox_rerun, run_sandbox_run,
    run_sandbox_status, run_sandbox_tail, run_sandbox_triage, run_sandbox_verify_bundle,
};
use server_commands::{
    run_server_status, run_server_stop, run_server_whoami_principal, server_event_name,
};
use server_runtime::{
    cleanup_stale_pid_file, fetch_server_status, read_server_pid_file, remove_server_pid_file,
    server_is_running, wait_until_server_stopped, write_server_pid_file,
};

/// Re-export of [`server_runtime::is_pid_running`] for cross-module callers
/// (e.g. `crate::connection`).
pub fn is_pid_running_crate(pid: u32) -> bmux_error::Result<bool> {
    server_runtime::is_pid_running(pid)
}
use session_cli::attach_quit_failure_status;
use session_follow::run_session_detach;
use session_follow::{parse_session_selector, parse_uuid_value};
use terminal_doctor::{
    check_terminfo_available, merged_runtime_keybindings, resolve_pane_term, run_keymap_doctor,
    run_keymap_explain, run_terminal_doctor, run_terminal_install_terminfo, terminal_profile_name,
};
use terminal_protocol::{
    ProtocolDirection, ProtocolProfile, ProtocolTraceEvent, primary_da_for_profile,
    protocol_profile_name, secondary_da_for_profile, supported_query_names,
};

const SERVER_POLL_INTERVAL: Duration = Duration::from_millis(200);
const SERVER_STATUS_TIMEOUT: Duration = Duration::from_secs(1);
const ATTACH_SCROLLBACK_UNAVAILABLE_STATUS: &str = "scrollback unavailable for focused pane";
const ATTACH_SELECTION_STARTED_STATUS: &str = "selection started";
const ATTACH_SELECTION_CLEARED_STATUS: &str = "selection cleared";
const ATTACH_SELECTION_COPYING_STATUS: &str = "copying selection";
const ATTACH_SELECTION_COPIED_STATUS: &str = "selection copied";
const ATTACH_SELECTION_SENT_STATUS: &str = "selection sent to the terminal's clipboard";
const ATTACH_SELECTION_EMPTY_STATUS: &str = "no selection";
const ATTACH_TRANSIENT_STATUS_TTL: Duration = Duration::from_millis(1800);
const HELP_OVERLAY_SURFACE_ID: Uuid = Uuid::from_u128(1);

pub fn active_runtime_name() -> String {
    switchy_env::var("BMUX_RUNTIME_NAME")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "default".to_string())
}

pub fn initialize_native_plugins(
    config: &BmuxConfig,
    paths: &bmux_config::ConfigPaths,
    runtime: &crate::runtime_owner::RuntimeOwner,
) -> Result<()> {
    plugin_runtime::initialize_native_runtime_state(config.clone(), paths.clone(), runtime)
}

pub async fn run_attach_with_client(
    client: BmuxClient,
    target: Option<&str>,
    follow: Option<&str>,
    global: bool,
) -> Result<AttachRunOutcome> {
    run_session_attach_with_client(client, target, follow, global, None, None).await
}

pub async fn run_attach_with_client_and_frontend(
    client: BmuxClient,
    target: Option<&str>,
    follow: Option<&str>,
    global: bool,
    frontend: attach::frontend_bindings::EmbedderFrontend,
) -> Result<AttachRunOutcome> {
    let retirement = frontend.retirement();
    let outcome = Box::pin(attach::runtime::run_session_attach_with_client_options(
        client,
        target,
        follow,
        global,
        attach::runtime::ClientAttachOptions {
            frontend: Some(frontend),
            ..attach::runtime::ClientAttachOptions::default()
        },
    ))
    .await;
    // The attachment and everything it held of the frontend are gone.
    let retired = retirement.retire().await;
    let outcome = outcome?;
    retired?;
    Ok(outcome)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalProfile {
    Bmux256Color,
    Screen256Color,
    Xterm256Color,
    Conservative,
}

/// Log scope for a built-in command. The default (no subcommand) path attaches
/// as a client.
const fn logging_scope_for_command(command: Option<&bmux_cli_schema::Command>) -> LogProcessScope {
    use bmux_cli_schema::{Command, ServerCommand};
    match command {
        None | Some(Command::Attach { .. }) => LogProcessScope::Client,
        Some(Command::Server {
            command: ServerCommand::Start { .. },
        }) => LogProcessScope::Server,
        Some(_) => LogProcessScope::Command,
    }
}

/// How a plugin-owned command runs in this process. These commands were built
/// in before their owners took them over: interactive sessions draw a terminal
/// UI, so they log to file only and attach as clients, as they always did.
/// Other commands declare `owns-terminal` to log to file only.
fn plugin_command_profile(plugin_id: &str, command_name: &str) -> (bool, LogProcessScope) {
    match (plugin_id, command_name) {
        ("bmux.sessions", "session-attach") | ("bmux.connections", "connect" | "join" | "host") => {
            (true, LogProcessScope::Client)
        }
        ("bmux.connections", "kiosk-attach") => (false, LogProcessScope::Client),
        ("bmux.playbook", "run" | "interactive") | ("bmux.plugin_cli", "logs-watch") => {
            (true, LogProcessScope::Command)
        }
        _ => (false, LogProcessScope::Command),
    }
}

pub fn set_logging_client_id(client_id: impl Into<String>) {
    let control = LOG_CONTROL.get();
    if let Some(control) = control.get() {
        control.set_subject_id(client_id);
    }
}

/// Built-in commands that enter raw terminal mode: the default (no subcommand)
/// attach and `attach` itself. Plugin-owned interactive commands are described
/// by [`plugin_command_profile`].
const fn command_enters_raw_mode(command: Option<&bmux_cli_schema::Command>) -> bool {
    matches!(
        command,
        None | Some(bmux_cli_schema::Command::Attach { .. })
    )
}

/// Print a startup banner on stderr when:
/// - a slot is active,
/// - the slot differs from the manifest's presentational default,
/// - the command enters raw-mode (interactive attach-like flows),
/// - `BMUX_SLOT_BANNER` is not "off",
/// - stderr is a TTY.
fn maybe_print_slot_startup_banner(enters_raw_mode: bool) {
    use switchy_process::IsTerminal as _;
    if switchy_env::var("BMUX_SLOT_BANNER").is_ok_and(|v| v.trim().eq_ignore_ascii_case("off")) {
        return;
    }
    if !enters_raw_mode {
        return;
    }
    if !switchy_process::stderr().is_terminal() {
        return;
    }
    let state = slot::active_slot();
    let slot::ActiveSlotState::Resolved { slot, manifest, .. } = &*state else {
        return;
    };
    let default_name = manifest.resolved_default().map_or("", |s| s.name.as_str());
    if slot.name == default_name {
        return;
    }
    switchy_process::eprintln!("[bmux slot={} @ {}]", slot.name, env!("CARGO_PKG_VERSION"));
}

pub use dispatch::startup_future_marker;

pub async fn run(runtime_owner: Option<crate::runtime_owner::RuntimeOwner>) -> Result<u8> {
    startup_future_marker("runtime.before_parse", 0);
    let parsed = parse_runtime_cli(runtime_owner.as_ref())?;
    startup_future_marker("runtime.after_parse", 0);
    match parsed {
        ParsedRuntimeCli::BuiltIn {
            cli,
            log_level,
            verbose,
            config_overrides,
            command_state,
        } => {
            let _config_override_guard = push_process_config_overrides(config_overrides);
            // The command executes with the state this process resolved at
            // parse time (including its runtime owner); legacy readers on this
            // thread observe that explicit selection, never a lazily rebuilt one.
            let _selected_command_state = command_state
                .as_ref()
                .map(plugin_runtime::SelectedCommandStateGuard::enter);
            let file_only = command_enters_raw_mode(cli.command.as_ref()) || cli.core_builtins_only;
            let logging_scope = logging_scope_for_command(cli.command.as_ref());
            startup_future_marker("runtime.before_logging", 0);
            let _logging_guard = init_logging(
                command_state.as_ref().map(|state| &state.config),
                verbose,
                Some(log_level),
                file_only,
                logging_scope,
            );
            startup_future_marker("runtime.after_logging", 0);
            switchy_log::info!(
                scope = ?logging_scope,
                file_only,
                has_command = cli.command.is_some(),
                core_builtins_only = cli.core_builtins_only,
                "runtime.cli.builtin_start"
            );
            maybe_print_slot_startup_banner(command_enters_raw_mode(cli.command.as_ref()));
            let connection_context = ConnectionContext::new(cli.target.as_deref());

            if let Some(command) = &cli.command {
                startup_future_marker("runtime.before_run_command", 0);
                return Box::pin(run_command(
                    command,
                    connection_context,
                    command_state.as_ref(),
                ))
                .await;
            }

            let options = DefaultAttachOptions {
                start_screen: cli.start_screen,
            };
            run_default_server_attach(options, connection_context).await
        }
        ParsedRuntimeCli::Plugin {
            target,
            log_level,
            plugin_id,
            command_name,
            arguments,
            command_state,
            config_overrides,
        } => {
            let _config_override_guard = push_process_config_overrides(config_overrides);
            let (enters_raw_mode, logging_scope) =
                plugin_command_profile(&plugin_id, &command_name);
            let file_only = enters_raw_mode
                || command_state
                    .as_ref()
                    .is_some_and(|state| state.command_owns_terminal(&plugin_id, &command_name));
            let _logging_guard = init_logging(
                command_state.as_ref().map(|state| &state.config),
                false,
                Some(log_level),
                file_only,
                logging_scope,
            );
            switchy_log::info!(plugin_id, command_name, "runtime.cli.plugin_start");
            maybe_print_slot_startup_banner(enters_raw_mode);
            plugin_runtime::run_plugin_command_with_target(
                command_state.as_ref(),
                &plugin_id,
                &command_name,
                &arguments,
                target.as_deref(),
            )
            .await
        }
        ParsedRuntimeCli::ImmediateExit {
            code,
            output,
            stderr,
        } => {
            if stderr {
                switchy_process::eprint!("{output}");
            } else {
                switchy_process::print!("{output}");
            }
            Ok(code)
        }
    }
}

// ── Playbook commands ────────────────────────────────────────────────────────
