#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

//! CLI argument definitions for bmux.
//!
//! This crate declares the structs and enums that define bmux's command-line
//! interface with `bmux_cli_args`.
//! The docs site uses this to auto-generate the CLI reference page.

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DebugRenderLogFormat {
    Text,
    Csv,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TraceFamily {
    Csi,
    Osc,
    Dcs,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingReplayMode {
    Watch,
    Interactive,
    Verify,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingEventKindArg {
    PaneInputRaw,
    PaneOutputRaw,
    ProtocolReplyRaw,
    PaneImage,
    ServerEvent,
    Custom,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingListSortArg {
    Started,
    Name,
    Events,
    Size,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingListOrderArg {
    Asc,
    Desc,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingListStatusArg {
    All,
    Active,
    Done,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingExportFormat {
    Gif,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingRenderMode {
    Font,
    Bitmap,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingPaletteSource {
    Auto,
    Recording,
    Terminal,
    Xterm,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingCursorMode {
    Auto,
    On,
    Off,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingCursorShape {
    Auto,
    Block,
    Bar,
    Underline,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingCursorBlinkMode {
    Auto,
    On,
    Off,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingCursorProfile {
    Auto,
    Ghostty,
    Generic,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingCursorPaintMode {
    Auto,
    Invert,
    Fill,
    Outline,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingCursorTextMode {
    Auto,
    SwapFgBg,
    ForceContrast,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SandboxEnvModeArg {
    Clean,
    Inherit,
    Hermetic,
}
}

fn parse_runtime_name(value: &str) -> Result<String, bmux_cli_args::Rejection> {
    let refuse = |reason: &str| Err(bmux_cli_args::Rejection::Reason(reason.to_string()));
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return refuse("runtime name cannot be empty");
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
    refuse("runtime name can only include letters, numbers, '-', '_' or '.'")
}

bmux_cli_args::args! {
#[derive(Debug)]
pub struct Cli {
    /// Merge an additional config file (highest precedence layer)
    pub config: Option<String> [.long().global(true).value_name("PATH")],

    /// Execute command against a configured target (local or remote)
    pub target: Option<String> [.id("connection_target").long_named("target").global(true)],

    /// Select named runtime instance (default: `default`)
    pub runtime: Option<String> [.long().global(true).parse_with(parse_runtime_name)],

    /// Internal: bypass plugin command dispatch and use core handlers only
    pub core_builtins_only: bool [.long().hide(true).global(true)],

    pub command: Option<Command> [subcommand],

    /// Show the start screen, whatever a start was set to always do
    pub start_screen: bool [.long()],

    /// Enable verbose logging
    pub verbose: bool [.short().long()],

    /// Set log level for file logging
    pub log_level: Option<LogLevel> [.long().global(true)],
}
}

/// The release build flavour this binary was built as (`speed`, `lean`, `plain`, or `plain
/// (fallback from …)`), as `bmux-flavour` (packages/build-flavour) labels its builds; `None`
/// for an ordinary cargo build.
#[must_use]
pub fn build_flavour() -> Option<&'static str> {
    option_env!("BMUX_BUILD_FLAVOUR").filter(|f| !f.is_empty())
}

/// What `bmux --version` prints after `bmux `: the package version, then the build flavour
/// of a flavour build.
#[must_use]
pub fn version() -> String {
    build_flavour().map_or_else(
        || env!("CARGO_PKG_VERSION").to_string(),
        |flavour| format!("{} ({flavour})", env!("CARGO_PKG_VERSION")),
    )
}

impl bmux_cli_args::Parser for Cli {
    fn command() -> bmux_cli_args::Command {
        <Self as bmux_cli_args::Args>::augment_args(
            bmux_cli_args::Command::new("bmux")
                .version(version())
                .about("Server-backed terminal multiplexer CLI"),
        )
    }
}

bmux_cli_args::subcommands! {
#[derive(Clone, Debug)]
pub enum Command {
    /// Attach to a session, or to one of its tabs
    Attach {
        /// Name or id of a session or a tab
        target: Option<String> [],
        /// Private output-only committed-frame channel for an owning local process
        observer_socket: Option<std::path::PathBuf> [.long().hide(true).requires("target").conflicts_with_all(["follow", "global", "web", "web_only", "web_assets"])],
        observer_cols: u16 [.long().hide(true).requires("observer_socket").default_value("80")],
        observer_rows: u16 [.long().hide(true).requires("observer_socket").default_value("24")],
        /// Mirror this terminal view read-only in a browser (assets are prepared lazily)
        web: bool [.hide(cfg!(not(feature = "web"))).long()],
        /// Advanced asset-directory override; also enables browser mirroring
        web_assets: Option<std::path::PathBuf> [.hide(cfg!(not(feature = "web"))).long().value_name("ASSET_DIRECTORY")],
        /// Listener IP (default 127.0.0.1); authentication is opt-in
        web_host: Option<std::net::IpAddr> [.hide(cfg!(not(feature = "web"))).long()],
        /// Optional URL-display IP hint (not a request host restriction)
        web_public_host: Option<std::net::IpAddr> [.hide(cfg!(not(feature = "web"))).long()],
        /// Restrict exact HTTP Host authorities, including ports (repeat or comma-separate)
        web_allowed_hosts: Option<Vec<String>> [.hide(cfg!(not(feature = "web"))).long().value_delimiter(',')],
        /// Browser port (default 8080); zero selects an ephemeral port
        web_port: Option<u16> [.hide(cfg!(not(feature = "web"))).long()],
        /// Browser access: none (default) or token (opt-in)
        web_auth: Option<String> [.hide(cfg!(not(feature = "web"))).long().possible_values(["none", "token"].map(bmux_cli_args::PossibleValue::new))],
        /// Attach without terminal input/output; the first browser controls this view's viewport
        web_only: bool [.hide(cfg!(not(feature = "web"))).long()],
        /// Follow target client UUID and attach to the tab it shows
        follow: Option<String> [.long()],
        /// Keep following as the target switches tabs and sessions (requires --follow)
        global: bool [.long().requires("follow")],
    } [],
    /// Server lifecycle and status tools
    Server {
        command: ServerCommand [subcommand],
    } [],
    /// Logging diagnostics and utilities
    Logs {
        command: LogsCommand [subcommand],
    } [],
    /// Configuration management and inspection
    Config {
        command: ConfigCommand [subcommand],
    } [],
    /// Run system-wide health checks
    Doctor {
        /// Print output as JSON
        json: bool [.long()],
    } [],
    /// Keymap tools and diagnostics
    Keymap {
        command: KeymapCommand [subcommand],
    } [],
    /// GPU, CPU thread and SIMD choices of renderers
    Render {
        command: RenderCommand [subcommand],
    } [],
    /// Shaders that a bterm window draws over its content
    Shaders {
        command: ShadersCommand [subcommand],
    } [],
    /// Terminal capability tools and diagnostics
    Terminal {
        command: TerminalCommand [subcommand],
    } [],
    /// Run bmux in an isolated ephemeral sandbox environment
    Sandbox {
        command: SandboxCommand [subcommand],
    } [],
    /// Manage bmux slots (multi-version installs).
    Slot {
        command: SlotCommand [subcommand],
    } [],
    /// Alias for `bmux slot ...` (same subcommand tree; useful alongside the
    /// standalone `bmux-env` binary for symmetry).
    Env {
        command: SlotCommand [subcommand],
    } [],
    /// Internal sshenv device-seal broker used by panes.
    DeviceSealBroker [.hide(cfg!(not(feature = "device-seal")))],
    External(Vec<String>) [external],
}
}

bmux_cli_args::subcommands! {
/// Slot-management commands.
///
/// Both `bmux slot ...` and `bmux env ...` map to this enum; they are
/// aliases for the same implementation.
#[derive(Clone, Debug)]
pub enum SlotCommand {
    /// List all declared slots and the presentational default.
    List {
        /// Output format.
        format: SlotOutputFormat [.long().default_value("toml")],
    } [],
    /// Show one slot's full resolved detail.
    Show {
        /// Slot name. Defaults to the active slot.
        name: Option<String> [],
        /// Output format.
        format: SlotOutputFormat [.long().default_value("toml")],
    } [],
    /// Print this slot's resolved paths (config/runtime/data/state/log).
    Paths {
        /// Slot name. Defaults to the active slot.
        name: Option<String> [],
    } [],
    /// Validate the slot manifest: names, duplicate runtime dirs, binaries,
    /// per-slot configs.
    Doctor [],
    /// Register a new slot.
    ///
    /// Writes to `~/.config/bmux/slots.toml` and places `bmux-<name>` into
    /// the bin dir. When the manifest is read-only (e.g. under /nix/store)
    /// prints the block and exits with code 77 without touching disk.
    ///
    /// When a slot with the same name already exists, pass `--overwrite`
    /// to replace it. On an interactive TTY you will be prompted for
    /// confirmation unless `--yes` is also passed.
    Install {
        /// Slot name (validates as `[A-Za-z0-9._-]+`, not reserved).
        name: String [],
        /// Path to the source `bmux` binary.
        binary: String [],
        /// Disable base-config inheritance for this slot.
        no_inherit_base: bool [.long()],
        /// Symlink (default) or copy the binary into bin_dir.
        mode: SlotInstallMode [.long().default_value("symlink")],
        /// Destination bin dir for `bmux-<name>`. Defaults to ~/.local/bin
        /// (or `$BMUX_SLOTS_BIN_DIR`).
        bin_dir: Option<std::path::PathBuf> [.long()],
        /// Output format for the printed block.
        format: SlotOutputFormat [.long().default_value("toml")],
        /// Do not modify disk; only print what would happen.
        dry_run: bool [.long()],
        /// Replace an existing slot with the same name. Without this flag
        /// duplicates are refused (after an interactive prompt, if a TTY
        /// is attached).
        overwrite: bool [.long()],
        /// Skip interactive confirmation prompts. When replacing an
        /// existing slot, `--overwrite` is still required.
        yes: bool [.long().short_named('y')],
    } [],
    /// Remove a slot from the manifest and delete its `bmux-<name>` binary.
    Uninstall {
        /// Slot name.
        name: String [],
        /// Also remove the slot's config/data/state/log dirs.
        purge: bool [.long()],
        /// Destination bin dir the slot binary lives in.
        bin_dir: Option<std::path::PathBuf> [.long()],
    } [],
    /// Print shell code that prepends `$BMUX_SLOTS_BIN_DIR` to `PATH`.
    Shell {
        shell: SlotShellKind [.long().default_value("auto")],
    } [],
    /// Run a command with a slot's env applied (re-execs via execvp).
    Exec {
        /// Slot name to activate.
        slot: String [],
        /// Command and arguments.
        argv: Vec<String> [.trailing_var_arg(true).required(true)],
    } [],
    /// Print the resolved env-var set as structured data.
    Print {
        format: SlotPrintFormat [.long().default_value("shell")],
    } [],
}
}

bmux_cli_args::value_enum! {
/// Output format for slot subcommands that support structured output.
#[derive(Debug, Copy, Clone)]
pub enum SlotOutputFormat {
    Toml,
    Json,
    Nix,
}
}

bmux_cli_args::value_enum! {
/// Shell dialect for `bmux slot shell` / `bmux env shell`.
#[derive(Debug, Copy, Clone)]
pub enum SlotShellKind {
    Auto,
    Bash,
    Zsh,
    Fish,
    Nushell,
    Powershell,
    Posix,
}
}

bmux_cli_args::value_enum! {
/// Output format for `bmux slot print` / `bmux env print`.
#[derive(Debug, Copy, Clone)]
pub enum SlotPrintFormat {
    Shell,
    Json,
    Nix,
    Fish,
}
}

bmux_cli_args::value_enum! {
/// Placement mode for the per-slot binary during install.
#[derive(Debug, Copy, Clone)]
pub enum SlotInstallMode {
    /// Symlink into the bin dir (default).
    Symlink,
    /// Copy into the bin dir.
    Copy,
}
}

bmux_cli_args::subcommands! {
#[derive(Clone, Debug)]
pub enum SandboxCommand {
    /// Run bmux in a dev-friendly isolated sandbox using the invoked binary
    Dev {
        /// Snapshot normal settings while isolating all BMUX writable state
        inherit_config: bool [.long()],
        /// Path to bmux binary to execute (default: current executable)
        bmux_bin: Option<String> [.long()],
        /// Sandbox environment mode
        env_mode: SandboxEnvModeArg [.long().default_value("clean")],
        /// Output sandbox metadata as JSON
        json: bool [.long()],
        /// Print fully resolved environment map before executing command
        print_env: bool [.long()],
        /// Kill sandbox command if it exceeds this timeout in seconds
        timeout: Option<u64> [.long()],
        /// Optional human-friendly sandbox label
        name: Option<String> [.long()],
        /// Optional bmux arguments; defaults to interactive startup
        command: Vec<String> [.trailing_var_arg(true).allow_hyphen_values(true).value_name("ARGS")],
    } [],
    /// Attach to a retained inherited-config sandbox
    Attach { sandbox: String [] } [],
    /// Stop only a retained inherited-config sandbox's server
    Stop { sandbox: String [] } [],
    /// Run bmux in an isolated ephemeral environment
    Run {
        /// Path to bmux binary to execute (default: current executable)
        bmux_bin: Option<String> [.long()],
        /// Sandbox environment mode
        env_mode: SandboxEnvModeArg [.long().default_value("clean")],
        /// Keep sandbox directory after command exits
        keep: bool [.long()],
        /// Output sandbox metadata as JSON
        json: bool [.long()],
        /// Print fully resolved environment map before executing command
        print_env: bool [.long()],
        /// Kill sandbox command if it exceeds this timeout in seconds
        timeout: Option<u64> [.long()],
        /// Optional human-friendly sandbox label
        name: Option<String> [.long()],
        /// bmux arguments to execute inside sandbox (pass after --)
        command: Vec<String> [.required(true).num_args(1, usize::MAX).trailing_var_arg(true).allow_hyphen_values(true).value_name("ARGS")],
    } [],
    /// List known sandbox directories and runtime status
    List {
        /// Filter to matching status only
        status: SandboxStatusArg [.long().default_value("all")],
        /// Filter to a sandbox source
        source: SandboxSourceArg [.long().default_value("all")],
        /// Maximum entries to show
        limit: usize [.long().default_value("20")],
        /// Output as JSON
        json: bool [.long()],
    } [],
    /// Show a summary of sandbox runtime and index health
    Status {
        /// Output as JSON
        json: bool [.long()],
    } [],
    /// Inspect a sandbox by id or absolute path
    Inspect {
        /// Sandbox id (bmux-sbx-...) or full path
        sandbox: Option<String> [],
        /// Inspect the most recent sandbox
        latest: bool [.long().conflicts_with_all(["latest_failed", "sandbox"])],
        /// Inspect the most recent failed sandbox
        latest_failed: bool [.long().conflicts_with_all(["latest", "sandbox"])],
        /// Filter source when resolving --latest or --latest-failed
        source: SandboxSourceArg [.long().default_value("all")],
        /// Number of log lines to tail from sandbox logs
        tail: usize [.long().default_value("80")],
        /// Output as JSON
        json: bool [.long()],
    } [],
    /// Print sandbox log tail without full manifest output
    Tail {
        /// Sandbox id (bmux-sbx-...) or full path
        sandbox: Option<String> [],
        /// Tail the most recent sandbox
        latest: bool [.long().conflicts_with_all(["latest_failed", "sandbox"])],
        /// Tail the most recent failed sandbox
        latest_failed: bool [.long().conflicts_with_all(["latest", "sandbox"])],
        /// Filter source when resolving --latest or --latest-failed
        source: SandboxSourceArg [.long().default_value("all")],
        /// Number of log lines to tail from sandbox logs
        tail: usize [.long().default_value("80")],
        /// Output as JSON
        json: bool [.long()],
    } [],
    /// Open sandbox paths and repro context quickly
    Open {
        /// Sandbox id (bmux-sbx-...) or full path
        sandbox: Option<String> [],
        /// Open the most recent sandbox
        latest: bool [.long().conflicts_with_all(["latest_failed", "sandbox"])],
        /// Open the most recent failed sandbox
        latest_failed: bool [.long().conflicts_with_all(["latest", "sandbox"])],
        /// Filter source when resolving --latest or --latest-failed
        source: SandboxSourceArg [.long().default_value("all")],
        /// Output as JSON
        json: bool [.long()],
    } [],
    /// Rerun command from an existing sandbox manifest
    Rerun {
        /// Sandbox id (bmux-sbx-...) or full path
        sandbox: Option<String> [],
        /// Rerun the most recent sandbox
        latest: bool [.long().conflicts_with_all(["latest_failed", "sandbox"])],
        /// Rerun the most recent failed sandbox
        latest_failed: bool [.long().conflicts_with_all(["latest", "sandbox"])],
        /// Filter source when resolving --latest or --latest-failed
        source: SandboxSourceArg [.long().default_value("all")],
        /// Override bmux binary path from manifest
        bmux_bin: Option<String> [.long()],
        /// Override sandbox environment mode from manifest
        env_mode: Option<SandboxEnvModeArg> [.long()],
        /// Keep rerun sandbox directory after command exits
        keep: bool [.long()],
        /// Output sandbox metadata as JSON
        json: bool [.long()],
        /// Print fully resolved environment map before executing command
        print_env: bool [.long()],
        /// Kill rerun command if it exceeds this timeout in seconds
        timeout: Option<u64> [.long()],
        /// Optional human-friendly sandbox label
        name: Option<String> [.long()],
    } [],
    /// One-shot sandbox failure triage summary
    Triage {
        /// Sandbox id (bmux-sbx-...) or full path
        sandbox: Option<String> [],
        /// Triage the most recent sandbox
        latest: bool [.long().conflicts_with_all(["latest_failed", "sandbox"])],
        /// Triage the most recent failed sandbox
        latest_failed: bool [.long().conflicts_with_all(["latest", "sandbox"])],
        /// Filter source when resolving --latest or --latest-failed
        source: SandboxSourceArg [.long().default_value("all")],
        /// Number of log lines to tail from sandbox logs
        tail: usize [.long().default_value("80")],
        /// Rerun command from selected sandbox manifest
        rerun: bool [.long()],
        /// Override bmux binary path from manifest for rerun
        bmux_bin: Option<String> [.long()],
        /// Override sandbox environment mode from manifest for rerun
        env_mode: Option<SandboxEnvModeArg> [.long()],
        /// Keep rerun sandbox directory after command exits
        keep: bool [.long()],
        /// Print fully resolved environment map before rerun command
        print_env: bool [.long()],
        /// Kill rerun command if it exceeds this timeout in seconds
        timeout: Option<u64> [.long()],
        /// Optional human-friendly sandbox label for rerun
        name: Option<String> [.long()],
        /// Bundle selected sandbox diagnostics after triage
        bundle: bool [.long()],
        /// Optional output directory for triage bundle (default: ./sandbox-bundles)
        bundle_output: Option<String> [.long().requires("bundle")],
        /// Fail triage when bundle verification reports unexpected extra artifacts
        bundle_strict_verify: bool [.long().requires("bundle")],
        /// Output as JSON
        json: bool [.long()],
    } [],
    /// Diagnose sandbox readiness and health checks
    Doctor {
        /// Optional sandbox id/path for targeted checks
        id: Option<String> [.long()],
        /// Apply automatic sandbox repair actions
        fix: bool [.long()],
        /// Preview repair actions without mutating state (requires --fix)
        dry_run: bool [.long().requires("fix")],
        /// Output as JSON
        json: bool [.long()],
    } [],
    /// Bundle sandbox diagnostics and logs into a single directory
    Bundle {
        /// Sandbox id (bmux-sbx-...) or full path
        sandbox: String [],
        /// Optional output directory path (default: ./sandbox-bundles)
        output: Option<String> [.long()],
        /// Include environment/context snapshot in bundle
        include_env: bool [.long()],
        /// Include current sandbox index state in bundle
        include_index_state: bool [.long()],
        /// Include doctor checks snapshot in bundle
        include_doctor: bool [.long()],
        /// Verify generated bundle against recorded metadata
        verify: bool [.long()],
        /// Output as JSON
        json: bool [.long()],
    } [],
    /// Verify a sandbox bundle against its recorded metadata
    VerifyBundle {
        /// Bundle directory path
        bundle_dir: String [],
        /// Fail when bundle contains unexpected extra artifacts
        strict: bool [.long()],
        /// Output as JSON
        json: bool [.long()],
    } [],
    /// Clean up sandbox temp directories from sandbox runs
    Cleanup {
        /// Only list orphaned dirs without deleting
        dry_run: bool [.long()],
        /// Remove only failed/aborted sandboxes
        failed_only: bool [.long().conflicts_with("all_status")],
        /// Include both failed and non-failed sandboxes
        all_status: bool [.long().conflicts_with("failed_only")],
        /// Minimum age in seconds before sandbox is eligible for cleanup
        older_than: Option<u64> [.long()],
        /// Filter to a sandbox source
        source: Option<SandboxSourceArg> [.long()],
        /// Output as JSON
        json: bool [.long()],
    } [],
    /// Opinionated cleanup defaults for day-to-day sandbox hygiene
    Clean {
        /// Only list orphaned dirs without deleting
        dry_run: bool [.long()],
        /// Include both failed and non-failed sandboxes
        all_status: bool [.long()],
        /// Minimum age in seconds before sandbox is eligible for cleanup
        older_than: Option<u64> [.long()],
        /// Filter to a sandbox source
        source: Option<SandboxSourceArg> [.long()],
        /// Output as JSON
        json: bool [.long()],
    } [],
    /// Rebuild sandbox index from discovered sandbox manifests
    RebuildIndex {
        /// Output as JSON
        json: bool [.long()],
    } [],
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SandboxStatusArg {
    Running,
    Stopped,
    Failed,
    All,
}
}

bmux_cli_args::value_enum! {
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SandboxSourceArg {
    SandboxCli,
    Playbook,
    RecordingVerify,
    All,
}
}

bmux_cli_args::subcommands! {
#[derive(Clone, Debug)]
pub enum ServerCommand {
    /// Start local bmux server
    Start {
        /// Run server in background daemon mode
        daemon: bool [.long()],
        /// Internal flag used by daemon launcher
        foreground_internal: bool [.long().hide(true)],
        /// Force-enable pane shell integration hooks for this server start
        pane_shell_integration: bool [.long().conflicts_with("no_pane_shell_integration")],
        /// Disable pane shell integration hooks for this server start
        no_pane_shell_integration: bool [.long().conflicts_with("pane_shell_integration")],
        /// Enable hidden rolling recording on server boot for this run
        rolling_recording: bool [.long().conflicts_with("no_rolling_recording")],
        /// Disable hidden rolling recording on server boot for this run
        no_rolling_recording: bool [.long().conflicts_with("rolling_recording").conflicts_with_all([ "rolling_window_secs", "rolling_event_kind_all", "rolling_event_kind", "rolling_capture_input", "no_rolling_capture_input", "rolling_capture_output", "no_rolling_capture_output", "rolling_capture_events", "no_rolling_capture_events", "rolling_capture_protocol_replies", "no_rolling_capture_protocol_replies", "rolling_capture_images", "no_rolling_capture_images" ])],
        /// Override rolling recording window in seconds for this run
        rolling_window_secs: Option<u64> [.long().value_name("SECONDS").conflicts_with("no_rolling_recording")],
        /// Enable all supported rolling event kinds
        rolling_event_kind_all: bool [.long().conflicts_with("rolling_event_kind")],
        /// Explicit rolling event kind allowlist (repeatable)
        rolling_event_kind: Vec<RecordingEventKindArg> [.long().conflicts_with("rolling_event_kind_all")],
        /// Override rolling capture of pane input bytes for this run
        rolling_capture_input: bool [.long().conflicts_with("no_rolling_capture_input")],
        /// Disable rolling capture of pane input bytes for this run
        no_rolling_capture_input: bool [.long().conflicts_with("rolling_capture_input")],
        /// Override rolling capture of pane output bytes for this run
        rolling_capture_output: bool [.long().conflicts_with("no_rolling_capture_output")],
        /// Disable rolling capture of pane output bytes for this run
        no_rolling_capture_output: bool [.long().conflicts_with("rolling_capture_output")],
        /// Override rolling capture of lifecycle/custom events for this run
        rolling_capture_events: bool [.long().conflicts_with("no_rolling_capture_events")],
        /// Disable rolling capture of lifecycle/custom events for this run
        no_rolling_capture_events: bool [.long().conflicts_with("rolling_capture_events")],
        /// Override rolling capture of protocol reply bytes for this run
        rolling_capture_protocol_replies: bool [.long().conflicts_with("no_rolling_capture_protocol_replies")],
        /// Disable rolling capture of protocol reply bytes for this run
        no_rolling_capture_protocol_replies: bool [.long().conflicts_with("rolling_capture_protocol_replies")],
        /// Override rolling capture of extracted pane images for this run
        rolling_capture_images: bool [.long().conflicts_with("no_rolling_capture_images")],
        /// Disable rolling capture of extracted pane images for this run
        no_rolling_capture_images: bool [.long().conflicts_with("rolling_capture_images")],
    } [],
    /// Check server status
    Status {
        /// Print server status as JSON
        json: bool [.long()],
    } [],
    /// Show caller and server control principal identities
    WhoamiPrincipal {
        /// Print principal identity as JSON
        json: bool [.long()],
    } [],
    /// Request graceful server shutdown
    Stop [],
    /// Manage native per-user server login autostart
    Autostart {
        command: ServerAutostartCommand [subcommand],
    } [],
}
}

bmux_cli_args::subcommands! {
#[derive(Clone, Debug)]
pub enum ServerAutostartCommand {
    /// Install or update native per-user login autostart
    Install {
        /// Enable autostart without starting the service immediately
        no_start: bool [.long()],
        /// Executable path to persist in the native service declaration
        executable: Option<String> [.long().value_name("PATH")],
    } [],
    /// Remove bmux-managed native per-user login autostart
    Uninstall [],
    /// Show native autostart declaration, manager, and server status
    Status {
        /// Print status as JSON
        json: bool [.long()],
    } [],
    /// Print the native service declaration without installing it
    Print {
        /// Executable path to render in the native service declaration
        executable: Option<String> [.long().value_name("PATH")],
    } [],
}
}

bmux_cli_args::subcommands! {
#[derive(Clone, Debug)]
pub enum KeymapCommand {
    /// Print compiled keymap and overlap diagnostics
    Doctor {
        /// Print diagnostics as JSON
        json: bool [.long()],
    } [],
    /// Explain effective action for a key chord
    Explain {
        /// Key chord to resolve (e.g. "ctrl+b n", "alt+h", "escape")
        key: String [],
        /// Resolve inside a specific modal mode id
        mode: Option<String> [.long()],
        /// Print output as JSON
        json: bool [.long()],
    } [],
}
}

bmux_cli_args::subcommands! {
#[derive(Clone, Debug)]
pub enum LogsCommand {
    /// Print effective log file path
    Path {
        /// Print output as JSON
        json: bool [.long()],
    } [],
    /// Print effective runtime log level
    Level {
        /// Print output as JSON
        json: bool [.long()],
    } [],
}
}

bmux_cli_args::subcommands! {
#[derive(Clone, Debug)]
pub enum ConfigCommand {
    /// Print the config file path
    Path {
        /// Print output as JSON
        json: bool [.long()],
    } [],
    /// Print the effective configuration
    Show {
        /// Print output as JSON instead of TOML
        json: bool [.long()],
    } [],
    /// Get a configuration value by dotted key path
    Get {
        /// Dotted key path (e.g. plugins.settings.bmux.tab_bar.height, behavior.mouse.enabled)
        key: String [],
        /// Print output as JSON
        json: bool [.long()],
    } [],
    /// Set a configuration value in the config file
    Set {
        /// Dotted key path (e.g. plugins.settings.bmux.tab_bar.height, behavior.mouse.enabled)
        key: String [],
        /// Value to set, as TOML (true, 5, '["a", "b"]'); anything else is a string
        value: String [],
    } [],
    /// Remove a configuration value from the config file, so that its default applies
    Unset {
        /// Dotted key path (e.g. plugins.settings.bmux.tab_bar.height, behavior.mouse.enabled)
        key: String [],
    } [],
    /// Manage composition profiles
    Profiles {
        command: ConfigProfilesCommand [subcommand],
    } [],
    /// Inspect scoped configuration resolution
    Scope {
        command: ConfigScopeCommand [subcommand],
    } [],
}
}

bmux_cli_args::subcommands! {
#[derive(Clone, Debug)]
pub enum ConfigScopeCommand {
    /// Explain scoped source discovery and effective config
    Explain {
        /// Scope name to resolve, e.g. pane, new-pane, or global
        scope: String [.long().default_value("pane")],
        /// Cwd used for discovering local bmux.toml overlays
        cwd: Option<std::path::PathBuf> [.long()],
        /// Print output as JSON
        json: bool [.long()],
    } [],
}
}

bmux_cli_args::subcommands! {
#[derive(Clone, Debug)]
pub enum ConfigProfilesCommand {
    /// List known profile ids
    List {
        /// Print output as JSON
        json: bool [.long()],
    } [],
    /// Show one profile patch and inheritance metadata
    Show {
        /// Profile id
        profile: String [],
        /// Print output as JSON
        json: bool [.long()],
    } [],
    /// Show resolved active profile and effective layers
    Resolve {
        /// Optional forced profile id
        profile: Option<String> [],
        /// Print output as JSON
        json: bool [.long()],
    } [],
    /// Explain layer-by-layer composition changes
    Explain {
        /// Optional forced profile id
        profile: Option<String> [],
        /// Print output as JSON
        json: bool [.long()],
    } [],
    /// Set active profile in config file
    Switch {
        /// Profile id to activate
        profile: String [],
        /// Preview changes without writing config
        dry_run: bool [.long()],
        /// Print output as JSON
        json: bool [.long()],
    } [],
    /// Diff two resolved profile configurations
    Diff {
        /// From profile id
        from: String [],
        /// To profile id
        to: String [],
        /// Print output as JSON
        json: bool [.long()],
    } [],
    /// Validate profile graph and layer rules
    Lint {
        /// Print output as JSON
        json: bool [.long()],
    } [],
    /// Evaluate auto-select rules in current environment
    Evaluate {
        /// Print output as JSON
        json: bool [.long()],
    } [],
}
}

bmux_cli_args::subcommands! {
#[derive(Clone, Debug)]
pub enum RenderCommand {
    /// List GPU adapters, CPU threads and SIMD levels, and what each renderer uses and why
    Backends {
        /// Also draw and compute a test pattern on every GPU adapter and verify the result
        check: bool [.long()],
        /// Print the listing as JSON
        json: bool [.long()],
    } [],
}
}

bmux_cli_args::subcommands! {
#[derive(Clone, Debug)]
pub enum ShadersCommand {
    /// List built-in shaders, the ones in the configuration's `shaders` directory, and whether they work
    List {
        /// Print the listing as JSON
        json: bool [.long()],
    } [],
    /// Read, check and translate shaders without a window; fails when one of them is broken
    Check {
        /// Shader files, directories with a shader.toml, or names of installed shaders
        shaders: Vec<String> [.required(true)],
        /// Print the findings as JSON
        json: bool [.long()],
    } [],
    /// Measure how long the GPU takes for a shader, still, while typing and while scrolling
    Bench {
        /// A shader file, a directory with a shader.toml, or the name of an installed shader
        shader: String [],
        /// Presets to measure; every one, when left out
        presets: Vec<String> [],
        /// Size of the window in pixels, such as 3840x2160; may be given more than once
        size: Vec<String> [.long().value_name("WIDTHxHEIGHT")],
        /// Also print the time of each pass
        passes: bool [.long()],
        /// As it is drawn after "Make it lighter"
        lighter: bool [.long()],
    } [],
}
}

bmux_cli_args::subcommands! {
#[derive(Clone, Debug)]
pub enum TerminalCommand {
    /// Show terminal capability profile used for panes
    Doctor {
        /// Print diagnostics as JSON
        json: bool [.long()],
        /// Include recent protocol trace events
        trace: bool [.long()],
        /// Limit number of trace events shown
        trace_limit: usize [.long().default_value("50")],
        /// Filter trace events by protocol family
        trace_family: Option<TraceFamily> [.long()],
        /// Filter trace events by pane id
        trace_pane: Option<u16> [.long()],
    } [],
    /// Install bmux-256color terminfo entry
    InstallTerminfo {
        /// Proceed without interactive confirmation
        yes: bool [.long()],
        /// Check installability/status without installing
        check: bool [.long()],
    } [],
}
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_names_the_build_flavour() {
        let version = super::version();
        match super::build_flavour() {
            Some(flavour) => assert_eq!(
                version,
                format!("{} ({flavour})", env!("CARGO_PKG_VERSION"))
            ),
            None => assert_eq!(version, env!("CARGO_PKG_VERSION")),
        }
    }

    #[test]
    fn device_seal_help_matches_build() {
        use bmux_cli_args::Parser as _;
        assert_eq!(
            super::Cli::command()
                .render_help_at(&[], true)
                .expect("root help")
                .contains("device-seal-broker"),
            cfg!(feature = "device-seal")
        );
    }

    #[test]
    fn web_help_matches_build() {
        use bmux_cli_args::Parser as _;
        let help = super::Cli::command()
            .render_help_at(&["attach"], true)
            .expect("attach subcommand");
        for flag in [
            "Mirror this terminal view",
            "--web-only",
            "--web-assets",
            "--web-port",
        ] {
            assert_eq!(help.contains(flag), cfg!(feature = "web"), "{flag}");
        }
    }

    #[test]
    fn command_construction_fits_one_megabyte_stack() {
        const CHILD: &str = "BMUX_SCHEMA_STACK_REGRESSION_CHILD";
        if std::env::var_os(CHILD).is_some() {
            std::thread::Builder::new()
                .stack_size(1024 * 1024)
                .spawn(|| {
                    use bmux_cli_args::Parser;
                    let error = super::Cli::try_parse_from(["bmux", "--version"]).unwrap_err();
                    assert_eq!(error.kind(), bmux_cli_args::ErrorKind::DisplayVersion);
                    assert!(
                        super::Cli::try_parse_from([
                            "bmux",
                            "server",
                            "start",
                            "--foreground-internal",
                        ])
                        .is_ok()
                    );
                })
                .unwrap()
                .join()
                .unwrap();
            return;
        }
        // Overflow aborts, rather than unwinds: contain a regression in its own
        // test process so it cannot terminate the rest of the schema suite.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::command_construction_fits_one_megabyte_stack",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    use super::{
        Cli, Command, ConfigCommand, ConfigProfilesCommand, KeymapCommand, LogsCommand,
        RecordingEventKindArg, SandboxCommand, SandboxEnvModeArg, SandboxSourceArg,
        SandboxStatusArg, ServerAutostartCommand, ServerCommand, TerminalCommand, TraceFamily,
    };
    use bmux_cli_args::Parser;

    #[test]
    fn parses_keymap_doctor_subcommand() {
        let cli = Cli::try_parse_from(["bmux", "keymap", "doctor"]).expect("valid CLI args");
        let Some(Command::Keymap { command }) = cli.command else {
            panic!("expected keymap subcommand");
        };
        assert!(matches!(command, KeymapCommand::Doctor { json: false }));
    }

    #[test]
    fn parses_global_config_flag() {
        let cli = Cli::try_parse_from(["bmux", "--config", "./custom.toml", "keymap", "doctor"])
            .expect("valid CLI args");
        assert_eq!(cli.config.as_deref(), Some("./custom.toml"));
    }

    #[test]
    fn parses_keymap_explain_subcommand() {
        let cli = Cli::try_parse_from([
            "bmux", "keymap", "explain", "ctrl+b n", "--mode", "normal", "--json",
        ])
        .expect("valid CLI args");
        let Some(Command::Keymap { command }) = cli.command else {
            panic!("expected keymap subcommand");
        };
        assert!(matches!(
            command,
            KeymapCommand::Explain { key, mode, json }
                if key == "ctrl+b n" && mode.as_deref() == Some("normal") && json
        ));
    }

    #[test]
    fn parses_config_profiles_explain_subcommand() {
        let cli = Cli::try_parse_from([
            "bmux",
            "config",
            "profiles",
            "explain",
            "zellij_compat",
            "--json",
        ])
        .expect("valid CLI args");
        let Some(Command::Config {
            command: ConfigCommand::Profiles { command },
        }) = cli.command
        else {
            panic!("expected config profiles command");
        };
        assert!(matches!(
            command,
            ConfigProfilesCommand::Explain { profile, json }
                if profile.as_deref() == Some("zellij_compat") && json
        ));
    }

    #[test]
    fn parses_config_profiles_switch_dry_run_subcommand() {
        let cli = Cli::try_parse_from([
            "bmux",
            "config",
            "profiles",
            "switch",
            "tmux_compat",
            "--dry-run",
            "--json",
        ])
        .expect("valid CLI args");
        let Some(Command::Config {
            command: ConfigCommand::Profiles { command },
        }) = cli.command
        else {
            panic!("expected config profiles command");
        };
        assert!(matches!(
            command,
            ConfigProfilesCommand::Switch {
                profile,
                dry_run,
                json,
            } if profile == "tmux_compat" && dry_run && json
        ));
    }

    #[test]
    fn parses_global_target_flag() {
        let cli = Cli::try_parse_from(["bmux", "--target", "prod", "list-sessions"])
            .expect("valid CLI args");
        assert_eq!(cli.target.as_deref(), Some("prod"));
        assert!(matches!(cli.command, Some(Command::External(raw)) if raw == ["list-sessions"]));
    }

    #[test]
    fn parses_global_runtime_flag() {
        let cli = Cli::try_parse_from(["bmux", "--runtime", "dev", "server", "status"])
            .expect("valid CLI args");
        assert_eq!(cli.runtime.as_deref(), Some("dev"));
    }

    #[test]
    fn rejects_invalid_runtime_flag() {
        let error = Cli::try_parse_from(["bmux", "--runtime", "dev/runtime", "server", "status"])
            .expect_err("invalid runtime should fail");
        let text = error.to_string();
        assert!(text.contains("invalid value") || text.contains("runtime name"));
    }

    #[test]
    fn parses_keymap_doctor_json_flag() {
        let cli =
            Cli::try_parse_from(["bmux", "keymap", "doctor", "--json"]).expect("valid CLI args");
        let Some(Command::Keymap { command }) = cli.command else {
            panic!("expected keymap subcommand");
        };
        assert!(matches!(command, KeymapCommand::Doctor { json: true }));
    }

    #[test]
    fn parses_server_start_default_foreground() {
        let cli = Cli::try_parse_from(["bmux", "server", "start"]).expect("valid CLI args");
        let Some(Command::Server { command }) = cli.command else {
            panic!("expected server subcommand");
        };
        assert!(matches!(
            command,
            ServerCommand::Start {
                daemon: false,
                foreground_internal: false,
                pane_shell_integration: false,
                no_pane_shell_integration: false,
                rolling_recording: false,
                no_rolling_recording: false,
                rolling_window_secs: None,
                rolling_event_kind_all: false,
                rolling_event_kind,
                rolling_capture_input: false,
                no_rolling_capture_input: false,
                rolling_capture_output: false,
                no_rolling_capture_output: false,
                rolling_capture_events: false,
                no_rolling_capture_events: false,
                rolling_capture_protocol_replies: false,
                no_rolling_capture_protocol_replies: false,
                rolling_capture_images: false,
                no_rolling_capture_images: false,
            } if rolling_event_kind.is_empty()
        ));
    }

    #[test]
    fn parses_server_start_with_rolling_kind_and_category_overrides() {
        let cli = Cli::try_parse_from([
            "bmux",
            "server",
            "start",
            "--rolling-event-kind",
            "protocol-reply-raw",
            "--rolling-event-kind",
            "pane-image",
            "--rolling-capture-input",
            "--no-rolling-capture-events",
        ])
        .expect("valid CLI args");
        let Some(Command::Server { command }) = cli.command else {
            panic!("expected server subcommand");
        };
        assert!(matches!(
            command,
            ServerCommand::Start {
                rolling_event_kind,
                rolling_capture_input: true,
                no_rolling_capture_events: true,
                ..
            } if rolling_event_kind == vec![
                RecordingEventKindArg::ProtocolReplyRaw,
                RecordingEventKindArg::PaneImage,
            ]
        ));
    }

    #[test]
    fn rejects_conflicting_server_start_rolling_capture_flags() {
        let error = Cli::try_parse_from([
            "bmux",
            "server",
            "start",
            "--rolling-capture-output",
            "--no-rolling-capture-output",
        ])
        .expect_err("conflicting rolling capture flags should fail");
        assert!(error.to_string().contains("cannot be used"));
    }

    #[test]
    fn rejects_conflicting_server_start_rolling_kind_flags() {
        let error = Cli::try_parse_from([
            "bmux",
            "server",
            "start",
            "--rolling-event-kind-all",
            "--rolling-event-kind",
            "pane-output-raw",
        ])
        .expect_err("conflicting rolling kind flags should fail");
        assert!(error.to_string().contains("cannot be used"));
    }

    #[test]
    fn parses_server_start_with_rolling_event_kind_all_flag() {
        let cli = Cli::try_parse_from(["bmux", "server", "start", "--rolling-event-kind-all"])
            .expect("valid CLI args");
        let Some(Command::Server { command }) = cli.command else {
            panic!("expected server subcommand");
        };
        assert!(matches!(
            command,
            ServerCommand::Start {
                rolling_event_kind_all: true,
                rolling_event_kind,
                ..
            } if rolling_event_kind.is_empty()
        ));
    }

    #[test]
    fn parses_server_start_with_rolling_window_and_kinds() {
        let cli = Cli::try_parse_from([
            "bmux",
            "server",
            "start",
            "--rolling-window-secs",
            "180",
            "--rolling-event-kind",
            "pane-output-raw",
        ])
        .expect("valid CLI args");
        let Some(Command::Server { command }) = cli.command else {
            panic!("expected server subcommand");
        };
        assert!(matches!(
            command,
            ServerCommand::Start {
                rolling_window_secs: Some(180),
                rolling_event_kind,
                ..
            } if rolling_event_kind == vec![RecordingEventKindArg::PaneOutputRaw]
        ));
    }

    #[test]
    fn rejects_server_start_no_rolling_with_window_override() {
        let error = Cli::try_parse_from([
            "bmux",
            "server",
            "start",
            "--no-rolling-recording",
            "--rolling-window-secs",
            "90",
        ])
        .expect_err("conflicting flags should fail");
        assert!(error.to_string().contains("cannot be used"));
    }

    #[test]
    fn rejects_server_start_no_rolling_with_capture_override() {
        let error = Cli::try_parse_from([
            "bmux",
            "server",
            "start",
            "--no-rolling-recording",
            "--rolling-capture-output",
        ])
        .expect_err("conflicting flags should fail");
        assert!(error.to_string().contains("cannot be used"));
    }

    #[test]
    fn parses_server_start_daemon_flag() {
        let cli =
            Cli::try_parse_from(["bmux", "server", "start", "--daemon"]).expect("valid CLI args");
        let Some(Command::Server { command }) = cli.command else {
            panic!("expected server subcommand");
        };
        assert!(matches!(
            command,
            ServerCommand::Start {
                daemon: true,
                foreground_internal: false,
                rolling_recording: false,
                no_rolling_recording: false,
                rolling_window_secs: None,
                ..
            }
        ));
    }

    #[test]
    fn parses_server_start_with_rolling_recording_flag() {
        let cli = Cli::try_parse_from(["bmux", "server", "start", "--rolling-recording"])
            .expect("valid CLI args");
        let Some(Command::Server { command }) = cli.command else {
            panic!("expected server subcommand");
        };
        assert!(matches!(
            command,
            ServerCommand::Start {
                rolling_recording: true,
                no_rolling_recording: false,
                ..
            }
        ));
    }

    #[test]
    fn parses_server_start_with_no_rolling_recording_flag() {
        let cli = Cli::try_parse_from(["bmux", "server", "start", "--no-rolling-recording"])
            .expect("valid CLI args");
        let Some(Command::Server { command }) = cli.command else {
            panic!("expected server subcommand");
        };
        assert!(matches!(
            command,
            ServerCommand::Start {
                rolling_recording: false,
                no_rolling_recording: true,
                ..
            }
        ));
    }

    #[test]
    fn parses_server_start_with_no_pane_shell_integration_flag() {
        let cli = Cli::try_parse_from(["bmux", "server", "start", "--no-pane-shell-integration"])
            .expect("valid CLI args");
        let Some(Command::Server { command }) = cli.command else {
            panic!("expected server subcommand");
        };
        assert!(matches!(
            command,
            ServerCommand::Start {
                pane_shell_integration: false,
                no_pane_shell_integration: true,
                ..
            }
        ));
    }

    #[test]
    fn rejects_conflicting_server_start_pane_shell_integration_flags() {
        let error = Cli::try_parse_from([
            "bmux",
            "server",
            "start",
            "--pane-shell-integration",
            "--no-pane-shell-integration",
        ])
        .expect_err("conflicting flags should fail");
        assert!(error.to_string().contains("cannot be used"));
    }

    #[test]
    fn parses_server_start_with_rolling_window_override() {
        let cli = Cli::try_parse_from(["bmux", "server", "start", "--rolling-window-secs", "180"])
            .expect("valid CLI args");
        let Some(Command::Server { command }) = cli.command else {
            panic!("expected server subcommand");
        };
        assert!(matches!(
            command,
            ServerCommand::Start {
                rolling_window_secs: Some(180),
                ..
            }
        ));
    }

    #[test]
    fn rejects_conflicting_server_start_rolling_flags() {
        let error = Cli::try_parse_from([
            "bmux",
            "server",
            "start",
            "--rolling-recording",
            "--no-rolling-recording",
        ])
        .expect_err("conflicting flags should fail");
        assert!(error.to_string().contains("cannot be used"));
    }

    #[test]
    fn parses_server_status_subcommand() {
        let cli = Cli::try_parse_from(["bmux", "server", "status"]).expect("valid CLI args");
        let Some(Command::Server { command }) = cli.command else {
            panic!("expected server subcommand");
        };
        assert!(matches!(command, ServerCommand::Status { json: false }));
    }

    #[test]
    fn parses_server_status_json_flag() {
        let cli =
            Cli::try_parse_from(["bmux", "server", "status", "--json"]).expect("valid CLI args");
        let Some(Command::Server { command }) = cli.command else {
            panic!("expected server subcommand");
        };
        assert!(matches!(command, ServerCommand::Status { json: true }));
    }

    #[test]
    fn parses_server_whoami_principal_subcommand() {
        let cli =
            Cli::try_parse_from(["bmux", "server", "whoami-principal"]).expect("valid CLI args");
        let Some(Command::Server { command }) = cli.command else {
            panic!("expected server subcommand");
        };
        assert!(matches!(
            command,
            ServerCommand::WhoamiPrincipal { json: false }
        ));
    }

    #[test]
    fn parses_server_whoami_principal_json_flag() {
        let cli = Cli::try_parse_from(["bmux", "server", "whoami-principal", "--json"])
            .expect("valid CLI args");
        let Some(Command::Server { command }) = cli.command else {
            panic!("expected server subcommand");
        };
        assert!(matches!(
            command,
            ServerCommand::WhoamiPrincipal { json: true }
        ));
    }

    #[test]
    fn parses_server_stop_subcommand() {
        let cli = Cli::try_parse_from(["bmux", "server", "stop"]).expect("valid CLI args");
        let Some(Command::Server { command }) = cli.command else {
            panic!("expected server subcommand");
        };
        assert!(matches!(command, ServerCommand::Stop));
    }

    #[test]
    fn parses_server_autostart_commands() {
        let cli = Cli::try_parse_from([
            "bmux",
            "server",
            "autostart",
            "install",
            "--no-start",
            "--executable",
            "/opt/bmux bin/bmux",
        ])
        .expect("valid autostart install args");
        let Some(Command::Server {
            command: ServerCommand::Autostart { command },
        }) = cli.command
        else {
            panic!("expected server autostart subcommand");
        };
        assert!(matches!(
            command,
            ServerAutostartCommand::Install {
                no_start: true,
                executable: Some(path),
            } if path == "/opt/bmux bin/bmux"
        ));

        let cli = Cli::try_parse_from(["bmux", "server", "autostart", "status", "--json"])
            .expect("valid autostart status args");
        assert!(matches!(
            cli.command,
            Some(Command::Server {
                command: ServerCommand::Autostart {
                    command: ServerAutostartCommand::Status { json: true },
                },
            })
        ));

        let cli = Cli::try_parse_from(["bmux", "server", "autostart", "uninstall"])
            .expect("valid autostart uninstall args");
        assert!(matches!(
            cli.command,
            Some(Command::Server {
                command: ServerCommand::Autostart {
                    command: ServerAutostartCommand::Uninstall,
                },
            })
        ));

        let cli = Cli::try_parse_from(["bmux", "server", "autostart", "print"])
            .expect("valid autostart print args");
        assert!(matches!(
            cli.command,
            Some(Command::Server {
                command: ServerCommand::Autostart {
                    command: ServerAutostartCommand::Print { executable: None },
                },
            })
        ));
    }

    #[test]
    fn parses_logs_path_subcommand() {
        let cli = Cli::try_parse_from(["bmux", "logs", "path"]).expect("valid CLI args");
        let Some(Command::Logs { command }) = cli.command else {
            panic!("expected logs subcommand");
        };
        assert!(matches!(command, LogsCommand::Path { json: false }));
    }

    #[test]
    fn parses_logs_level_subcommand() {
        let cli = Cli::try_parse_from(["bmux", "logs", "level"]).expect("valid CLI args");
        let Some(Command::Logs { command }) = cli.command else {
            panic!("expected logs subcommand");
        };
        assert!(matches!(command, LogsCommand::Level { json: false }));
    }

    /// Plugin-owned command paths are not static leaves: the static grammar
    /// hands them to the plugin dispatcher unparsed.
    #[test]
    fn plugin_owned_paths_parse_as_external_commands() {
        let cases: [&[&str]; 26] = [
            &["bmux", "new-session", "dev"][..],
            &["bmux", "list-sessions"][..],
            &["bmux", "list-sessions", "--json"][..],
            &["bmux", "kill-session", "dev"][..],
            &["bmux", "kill-session", "dev", "--force-local"][..],
            &["bmux", "kill-all-sessions"][..],
            &["bmux", "kill-all-sessions", "--force-local"][..],
            &["bmux", "detach"][..],
            &["bmux", "session", "new", "dev"][..],
            &["bmux", "session", "list"][..],
            &["bmux", "session", "list", "--json"][..],
            &["bmux", "list-clients"][..],
            &["bmux", "list-clients", "--json"][..],
            &["bmux", "session", "clients"][..],
            &["bmux", "session", "clients", "--json"][..],
            &["bmux", "session", "roles", "--scope", "dev"][..],
            &["bmux", "session", "kill", "dev"][..],
            &["bmux", "session", "kill-all"][..],
            &["bmux", "session", "kill-all", "--force-local"][..],
            &["bmux", "session", "attach", "dev"][..],
            &[
                "bmux",
                "session",
                "attach",
                "--follow",
                "550e8400-e29b-41d4-a716-446655440000",
                "--global",
            ][..],
            &["bmux", "session", "detach"][..],
            &[
                "bmux",
                "follow",
                "550e8400-e29b-41d4-a716-446655440000",
                "--global",
            ][..],
            &["bmux", "unfollow"][..],
            &[
                "bmux",
                "session",
                "follow",
                "550e8400-e29b-41d4-a716-446655440000",
                "--global",
            ][..],
            &["bmux", "session", "unfollow"][..],
        ];
        for args in cases {
            assert!(
                matches!(Cli::try_parse_from(args).unwrap().command, Some(Command::External(raw)) if raw == args[1..]),
                "{args:?}"
            );
        }
    }

    #[test]
    fn parses_optional_allowed_hosts() {
        let cli = Cli::try_parse_from([
            "bmux",
            "attach",
            "--web-assets",
            "/assets",
            "--web-host",
            "0.0.0.0",
            "--web-allowed-hosts",
            "bmux.lan:8080,localhost:8080",
            "--web-allowed-hosts",
            "[::1]:8080",
        ])
        .unwrap();
        assert!(
            matches!(cli.command, Some(Command::Attach { web_public_host: None, web_allowed_hosts: Some(hosts), .. })
            if hosts == vec!["bmux.lan:8080", "localhost:8080", "[::1]:8080"])
        );
        let cli = Cli::try_parse_from(["bmux", "attach", "--web-allowed-hosts", "bmux.lan:8080"])
            .expect("network-only options parse without enabling web output");
        assert!(matches!(
            cli.command,
            Some(Command::Attach {
                web: false,
                web_only: false,
                web_assets: None,
                web_allowed_hosts: Some(hosts),
                ..
            }) if hosts == vec!["bmux.lan:8080"]
        ));
    }

    #[test]
    fn web_network_options_parse_ipv4_ipv6_and_reject_hostnames() {
        for ip in ["0.0.0.0", "192.0.2.10", "::", "::1"] {
            let cli = Cli::try_parse_from([
                "bmux",
                "attach",
                "--web-assets",
                "/assets",
                "--web-host",
                ip,
                "--web-public-host",
                "192.0.2.10",
                "--web-auth",
                "token",
            ])
            .unwrap();
            assert!(
                matches!(cli.command, Some(Command::Attach { web_host: Some(host), web_public_host: Some(public), .. })
                if host == ip.parse::<std::net::IpAddr>().unwrap() && public == "192.0.2.10".parse::<std::net::IpAddr>().unwrap())
            );
        }
        let cli = Cli::try_parse_from(["bmux", "attach", "--web-host", "0.0.0.0"])
            .expect("network-only options parse without enabling web output");
        assert!(matches!(
            cli.command,
            Some(Command::Attach {
                web: false,
                web_only: false,
                web_assets: None,
                web_host: Some(host),
                ..
            }) if host == "0.0.0.0".parse::<std::net::IpAddr>().unwrap()
        ));
        for option in ["--web-host", "--web-public-host"] {
            assert!(
                Cli::try_parse_from([
                    "bmux",
                    "attach",
                    "--web-assets",
                    "/assets",
                    option,
                    "example.com"
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn parses_web_listener_options_and_rejects_invalid_values() {
        let cli = Cli::try_parse_from([
            "bmux",
            "attach",
            "dev",
            "--web-assets",
            "/assets",
            "--web-port",
            "0",
            "--web-auth",
            "token",
        ])
        .unwrap();
        assert!(
            matches!(cli.command, Some(Command::Attach { web_port: Some(0), web_auth: Some(ref auth), .. }) if auth == "token")
        );
        assert!(Cli::try_parse_from(["bmux", "attach", "--web-port", "8080"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "bmux",
                "attach",
                "--web-assets",
                "/assets",
                "--web-port",
                "65536"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "bmux",
                "attach",
                "--web-assets",
                "/assets",
                "--web-auth",
                "public"
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_top_level_attach_command() {
        let cli = Cli::try_parse_from(["bmux", "attach", "dev"]).expect("valid CLI args");
        let Some(Command::Attach {
            target,
            follow,
            global,
            web,
            web_assets,
            web_only,
            ..
        }) = cli.command
        else {
            panic!("expected attach command");
        };
        assert!(!web);
        assert!(web_assets.is_none());
        assert!(!web_only);
        assert_eq!(target.as_deref(), Some("dev"));
        assert_eq!(cli.target, None);
        assert_eq!(follow, None);
        assert!(!global);
    }

    #[test]
    fn parses_attach_target_separately_from_connection_target() {
        let cli = Cli::try_parse_from(["bmux", "--target", "prod", "attach", "local://dev"])
            .expect("valid CLI args");
        assert_eq!(cli.target.as_deref(), Some("prod"));
        let Some(Command::Attach { target, .. }) = cli.command else {
            panic!("expected attach command");
        };
        assert_eq!(target.as_deref(), Some("local://dev"));
    }

    #[test]
    fn parses_top_level_attach_follow_command() {
        let cli = Cli::try_parse_from([
            "bmux",
            "attach",
            "--follow",
            "550e8400-e29b-41d4-a716-446655440000",
            "--global",
        ])
        .expect("valid CLI args");
        let Some(Command::Attach {
            target,
            follow,
            global,
            ..
        }) = cli.command
        else {
            panic!("expected attach command");
        };
        assert_eq!(target, None);
        assert_eq!(
            follow.as_deref(),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
        assert!(global);
    }

    #[test]
    fn parses_headless_browser_attach() {
        let cli = Cli::try_parse_from([
            "bmux",
            "attach",
            "dev",
            "--web-assets",
            "/tmp/assets",
            "--web-only",
        ])
        .expect("valid browser-only attachment");
        assert!(matches!(
            cli.command,
            Some(Command::Attach { web_only: true, .. })
        ));
        assert!(Cli::try_parse_from(["bmux", "attach", "dev", "--web-only"]).is_ok());
    }

    #[test]
    fn browser_activation_flags_do_not_require_assets() {
        for (flag, mirror, only) in [("--web", true, false), ("--web-only", false, true)] {
            let cli = Cli::try_parse_from(["bmux", "attach", "dev", flag]).unwrap();
            let Some(Command::Attach {
                web,
                web_only,
                web_assets,
                ..
            }) = cli.command
            else {
                panic!("expected attach command");
            };
            assert_eq!(web, mirror);
            assert_eq!(web_only, only);
            assert!(web_assets.is_none());
        }
        let cli = Cli::try_parse_from([
            "bmux",
            "attach",
            "--web-host",
            "127.0.0.1",
            "--web-public-host",
            "127.0.0.1",
            "--web-port",
            "0",
            "--web-auth",
            "token",
            "--web-allowed-hosts",
            "localhost:8080",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Attach {
                web: false,
                web_only: false,
                web_assets: None,
                ..
            })
        ));
    }

    #[test]
    fn parses_attach_web_assets() {
        let cli = Cli::try_parse_from([
            "bmux",
            "attach",
            "dev",
            "--web-assets",
            "/tmp/browser-assets",
        ])
        .expect("valid browser observation args");
        let Some(Command::Attach { web_assets, .. }) = cli.command else {
            panic!("expected attach command");
        };
        assert_eq!(
            web_assets.as_deref(),
            Some(std::path::Path::new("/tmp/browser-assets"))
        );
    }

    #[test]
    fn parses_top_level_external_hyphenated_command() {
        let cli = Cli::try_parse_from(["bmux", "tool-open", "--name", "editor", "--scope", "dev"])
            .expect("valid CLI args");
        assert!(matches!(
            cli.command,
            Some(Command::External(args))
                if args == vec!["tool-open", "--name", "editor", "--scope", "dev"]
        ));
    }

    #[test]
    fn parses_top_level_external_json_flag() {
        let cli = Cli::try_parse_from(["bmux", "tool-list", "--json"]).expect("valid CLI args");
        assert!(matches!(
            cli.command,
            Some(Command::External(args)) if args == vec!["tool-list", "--json"]
        ));
    }

    #[test]
    fn parses_top_level_external_positional_and_option_args() {
        let cli = Cli::try_parse_from(["bmux", "tool-close", "active", "--scope", "dev"])
            .expect("valid CLI args");
        assert!(matches!(
            cli.command,
            Some(Command::External(args))
                if args == vec!["tool-close", "active", "--scope", "dev"]
        ));
    }

    #[test]
    fn parses_top_level_external_multiword_flag_command() {
        let cli = Cli::try_parse_from(["bmux", "tool-close-all", "--scope", "dev"])
            .expect("valid CLI args");
        assert!(matches!(
            cli.command,
            Some(Command::External(args)) if args == vec!["tool-close-all", "--scope", "dev"]
        ));
    }

    #[test]
    fn parses_top_level_external_single_token_command() {
        let cli = Cli::try_parse_from(["bmux", "tool-close-all"]).expect("valid CLI args");
        assert!(matches!(
            cli.command,
            Some(Command::External(args)) if args == vec!["tool-close-all"]
        ));
    }

    #[test]
    fn parses_top_level_external_boolean_flag() {
        let cli = Cli::try_parse_from(["bmux", "tool-close-all", "--force-local"])
            .expect("valid CLI args");
        assert!(matches!(
            cli.command,
            Some(Command::External(args)) if args == vec!["tool-close-all", "--force-local"]
        ));
    }

    #[test]
    fn parses_top_level_external_target_selector_command() {
        let cli = Cli::try_parse_from(["bmux", "tool-focus", "editor"]).expect("valid CLI args");
        assert!(matches!(
            cli.command,
            Some(Command::External(args)) if args == vec!["tool-focus", "editor"]
        ));
    }

    #[test]
    fn parses_top_level_external_policy_command() {
        let cli = Cli::try_parse_from(["bmux", "roles", "--scope", "dev"]).expect("valid CLI args");
        assert!(matches!(
            cli.command,
            Some(Command::External(args)) if args == vec!["roles", "--scope", "dev"]
        ));
    }

    #[test]
    fn parses_top_level_external_policy_watch_command() {
        let cli = Cli::try_parse_from(["bmux", "roles", "--scope", "dev", "--watch"])
            .expect("valid CLI args");
        assert!(matches!(
            cli.command,
            Some(Command::External(args))
                if args == vec!["roles", "--scope", "dev", "--watch"]
        ));
    }

    #[test]
    fn parses_top_level_external_assign_command() {
        let cli = Cli::try_parse_from([
            "bmux",
            "assign",
            "--scope",
            "dev",
            "--subject",
            "550e8400-e29b-41d4-a716-446655440000",
            "--level",
            "writer",
        ])
        .expect("valid CLI args");
        assert!(matches!(
            cli.command,
            Some(Command::External(args))
                if args == vec![
                    "assign",
                    "--scope",
                    "dev",
                    "--subject",
                    "550e8400-e29b-41d4-a716-446655440000",
                    "--level",
                    "writer",
                ]
        ));
    }

    #[test]
    fn parses_top_level_external_unassign_command() {
        let cli = Cli::try_parse_from([
            "bmux",
            "unassign",
            "--scope",
            "dev",
            "--subject",
            "550e8400-e29b-41d4-a716-446655440000",
        ])
        .expect("valid CLI args");
        assert!(matches!(
            cli.command,
            Some(Command::External(args))
                if args == vec![
                    "unassign",
                    "--scope",
                    "dev",
                    "--subject",
                    "550e8400-e29b-41d4-a716-446655440000",
                ]
        ));
    }

    #[test]
    fn parses_terminal_doctor_subcommand() {
        let cli = Cli::try_parse_from(["bmux", "terminal", "doctor"]).expect("valid CLI args");
        let Some(Command::Terminal { command }) = cli.command else {
            panic!("expected terminal subcommand");
        };
        assert!(matches!(
            command,
            TerminalCommand::Doctor {
                json: false,
                trace: false,
                trace_limit: 50,
                trace_family: None,
                trace_pane: None
            }
        ));
    }

    #[test]
    fn parses_terminal_doctor_json_flag() {
        let cli =
            Cli::try_parse_from(["bmux", "terminal", "doctor", "--json"]).expect("valid CLI args");
        let Some(Command::Terminal { command }) = cli.command else {
            panic!("expected terminal subcommand");
        };
        assert!(matches!(
            command,
            TerminalCommand::Doctor {
                json: true,
                trace: false,
                trace_limit: 50,
                trace_family: None,
                trace_pane: None
            }
        ));
    }

    #[test]
    fn parses_terminal_doctor_trace_flags() {
        let cli = Cli::try_parse_from([
            "bmux",
            "terminal",
            "doctor",
            "--trace",
            "--trace-limit",
            "25",
        ])
        .expect("valid CLI args");
        let Some(Command::Terminal { command }) = cli.command else {
            panic!("expected terminal subcommand");
        };
        assert!(matches!(
            command,
            TerminalCommand::Doctor {
                json: false,
                trace: true,
                trace_limit: 25,
                trace_family: None,
                trace_pane: None
            }
        ));
    }

    #[test]
    fn parses_terminal_doctor_trace_filters() {
        let cli = Cli::try_parse_from([
            "bmux",
            "terminal",
            "doctor",
            "--trace",
            "--trace-family",
            "csi",
            "--trace-pane",
            "2",
        ])
        .expect("valid CLI args");
        let Some(Command::Terminal { command }) = cli.command else {
            panic!("expected terminal subcommand");
        };
        assert!(matches!(
            command,
            TerminalCommand::Doctor {
                json: false,
                trace: true,
                trace_limit: 50,
                trace_family: Some(TraceFamily::Csi),
                trace_pane: Some(2)
            }
        ));
    }

    #[test]
    fn parses_terminal_install_terminfo_flags() {
        let cli = Cli::try_parse_from(["bmux", "terminal", "install-terminfo", "--yes", "--check"])
            .expect("valid CLI args");
        let Some(Command::Terminal { command }) = cli.command else {
            panic!("expected terminal subcommand");
        };
        assert!(matches!(
            command,
            TerminalCommand::InstallTerminfo {
                yes: true,
                check: true
            }
        ));
    }

    #[test]
    fn parses_external_plugin_command_path() {
        let cli = Cli::try_parse_from(["bmux", "vendor", "roles", "dev"]).expect("valid CLI args");
        let Some(Command::External(args)) = cli.command else {
            panic!("expected external plugin command path");
        };
        assert_eq!(args, vec!["vendor", "roles", "dev"]);
    }

    #[test]
    fn parses_sandbox_run_defaults() {
        let cli = Cli::try_parse_from(["bmux", "sandbox", "run", "--", "server", "status"])
            .expect("valid CLI args");
        let Some(Command::Sandbox { command }) = cli.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Run {
                bmux_bin: None,
                env_mode: SandboxEnvModeArg::Clean,
                keep: false,
                json: false,
                print_env: false,
                timeout: None,
                name: None,
                command,
            } if command == vec!["server".to_string(), "status".to_string()]
        ));
    }

    #[test]
    fn parses_sandbox_dev_defaults() {
        let cli = Cli::try_parse_from(["bmux", "sandbox", "dev", "--", "attach"])
            .expect("valid CLI args");
        let Some(Command::Sandbox { command }) = cli.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Dev {
                inherit_config: false,
                bmux_bin: None,
                env_mode: SandboxEnvModeArg::Clean,
                json: false,
                print_env: false,
                timeout: None,
                name: None,
                command,
            } if command == vec!["attach".to_string()]
        ));
    }

    #[test]
    fn parses_sandbox_run_overrides() {
        let cli = Cli::try_parse_from([
            "bmux",
            "sandbox",
            "run",
            "--bmux-bin",
            "./target/debug/bmux",
            "--env-mode",
            "inherit",
            "--keep",
            "--json",
            "--print-env",
            "--timeout",
            "30",
            "--name",
            "my-check",
            "--",
            "attach",
        ])
        .expect("valid CLI args");
        let Some(Command::Sandbox { command }) = cli.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Run {
                bmux_bin: Some(ref bin),
                env_mode: SandboxEnvModeArg::Inherit,
                keep: true,
                json: true,
                print_env: true,
                timeout: Some(30),
                name: Some(ref name),
                command,
            } if bin == "./target/debug/bmux"
                && name == "my-check"
                && command == vec!["attach".to_string()]
        ));
    }

    #[test]
    fn parses_sandbox_list_and_inspect() {
        let list = Cli::try_parse_from([
            "bmux", "sandbox", "list", "--status", "failed", "--source", "playbook", "--limit",
            "5", "--json",
        ])
        .expect("valid list args");
        let Some(Command::Sandbox { command }) = list.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::List {
                status: SandboxStatusArg::Failed,
                source: SandboxSourceArg::Playbook,
                limit: 5,
                json: true,
            }
        ));

        let status = Cli::try_parse_from(["bmux", "sandbox", "status", "--json"])
            .expect("valid status args");
        let Some(Command::Sandbox { command }) = status.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(command, SandboxCommand::Status { json: true }));

        let inspect =
            Cli::try_parse_from(["bmux", "sandbox", "inspect", "bmux-sbx-abc", "--tail", "25"])
                .expect("valid inspect args");
        let Some(Command::Sandbox { command }) = inspect.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Inspect {
                sandbox: Some(target),
                latest: false,
                latest_failed: false,
                source: SandboxSourceArg::All,
                tail: 25,
                json: false,
            } if target == "bmux-sbx-abc"
        ));

        let latest = Cli::try_parse_from(["bmux", "sandbox", "inspect", "--latest", "--json"])
            .expect("valid latest inspect args");
        let Some(Command::Sandbox { command }) = latest.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Inspect {
                sandbox: None,
                latest: true,
                latest_failed: false,
                source: SandboxSourceArg::All,
                tail: 80,
                json: true,
            }
        ));

        let latest_failed = Cli::try_parse_from([
            "bmux",
            "sandbox",
            "inspect",
            "--latest-failed",
            "--tail",
            "40",
        ])
        .expect("valid latest failed inspect args");
        let Some(Command::Sandbox { command }) = latest_failed.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Inspect {
                sandbox: None,
                latest: false,
                latest_failed: true,
                source: SandboxSourceArg::All,
                tail: 40,
                json: false,
            }
        ));

        let latest_by_source = Cli::try_parse_from([
            "bmux", "sandbox", "inspect", "--latest", "--source", "playbook", "--json",
        ])
        .expect("valid latest inspect source args");
        let Some(Command::Sandbox { command }) = latest_by_source.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Inspect {
                sandbox: None,
                latest: true,
                latest_failed: false,
                source: SandboxSourceArg::Playbook,
                tail: 80,
                json: true,
            }
        ));

        let tail = Cli::try_parse_from([
            "bmux",
            "sandbox",
            "tail",
            "--latest-failed",
            "--source",
            "recording-verify",
            "--tail",
            "50",
            "--json",
        ])
        .expect("valid tail args");
        let Some(Command::Sandbox { command }) = tail.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Tail {
                sandbox: None,
                latest: false,
                latest_failed: true,
                source: SandboxSourceArg::RecordingVerify,
                tail: 50,
                json: true,
            }
        ));

        let open = Cli::try_parse_from(["bmux", "sandbox", "open", "--latest", "--json"])
            .expect("valid open args");
        let Some(Command::Sandbox { command }) = open.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Open {
                sandbox: None,
                latest: true,
                latest_failed: false,
                source: SandboxSourceArg::All,
                json: true,
            }
        ));

        let rerun = Cli::try_parse_from([
            "bmux",
            "sandbox",
            "rerun",
            "--latest-failed",
            "--source",
            "playbook",
            "--bmux-bin",
            "./target/debug/bmux",
            "--env-mode",
            "inherit",
            "--keep",
            "--print-env",
            "--timeout",
            "20",
            "--name",
            "rerun-check",
            "--json",
        ])
        .expect("valid rerun args");
        let Some(Command::Sandbox { command }) = rerun.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Rerun {
                sandbox: None,
                latest: false,
                latest_failed: true,
                source: SandboxSourceArg::Playbook,
                bmux_bin: Some(ref bin),
                env_mode: Some(SandboxEnvModeArg::Inherit),
                keep: true,
                json: true,
                print_env: true,
                timeout: Some(20),
                name: Some(ref name),
            } if bin == "./target/debug/bmux" && name == "rerun-check"
        ));

        let triage = Cli::try_parse_from([
            "bmux",
            "sandbox",
            "triage",
            "--source",
            "playbook",
            "--tail",
            "30",
            "--rerun",
            "--bmux-bin",
            "./target/debug/bmux",
            "--env-mode",
            "clean",
            "--keep",
            "--print-env",
            "--timeout",
            "15",
            "--name",
            "triage-rerun",
            "--bundle",
            "--bundle-output",
            "./artifacts",
            "--bundle-strict-verify",
            "--json",
        ])
        .expect("valid triage args");
        let Some(Command::Sandbox { command }) = triage.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Triage {
                sandbox: None,
                latest: false,
                latest_failed: false,
                source: SandboxSourceArg::Playbook,
                tail: 30,
                rerun: true,
                bmux_bin: Some(ref bin),
                env_mode: Some(SandboxEnvModeArg::Clean),
                keep: true,
                print_env: true,
                timeout: Some(15),
                name: Some(ref name),
                bundle: true,
                bundle_output: Some(ref output),
                bundle_strict_verify: true,
                json: true,
            } if bin == "./target/debug/bmux"
                && name == "triage-rerun"
                && output == "./artifacts"
        ));
    }

    #[test]
    fn parses_sandbox_doctor() {
        let cli = Cli::try_parse_from([
            "bmux",
            "sandbox",
            "doctor",
            "--id",
            "bmux-sbx-123",
            "--fix",
            "--dry-run",
            "--json",
        ])
        .expect("valid doctor args");
        let Some(Command::Sandbox { command }) = cli.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Doctor {
                id: Some(id),
                fix: true,
                dry_run: true,
                json: true,
            } if id == "bmux-sbx-123"
        ));
    }

    #[test]
    fn parses_sandbox_bundle() {
        let cli = Cli::try_parse_from([
            "bmux",
            "sandbox",
            "bundle",
            "bmux-sbx-123",
            "--output",
            "./artifacts",
            "--include-env",
            "--include-index-state",
            "--include-doctor",
            "--verify",
            "--json",
        ])
        .expect("valid bundle args");
        let Some(Command::Sandbox { command }) = cli.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Bundle {
                sandbox: target,
                output: Some(output),
                include_env: true,
                include_index_state: true,
                include_doctor: true,
                verify: true,
                json: true,
            } if target == "bmux-sbx-123" && output == "./artifacts"
        ));
    }

    #[test]
    fn parses_sandbox_cleanup_flags() {
        let cli = Cli::try_parse_from([
            "bmux",
            "sandbox",
            "cleanup",
            "--dry-run",
            "--failed-only",
            "--older-than",
            "600",
            "--source",
            "recording-verify",
            "--json",
        ])
        .expect("valid CLI args");
        let Some(Command::Sandbox { command }) = cli.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Cleanup {
                dry_run: true,
                failed_only: true,
                all_status: false,
                older_than: Some(600),
                source: Some(SandboxSourceArg::RecordingVerify),
                json: true,
            }
        ));
    }

    #[test]
    fn parses_sandbox_verify_bundle() {
        let cli = Cli::try_parse_from([
            "bmux",
            "sandbox",
            "verify-bundle",
            "./sandbox-bundles/bmux-sbx-123-456",
            "--strict",
            "--json",
        ])
        .expect("valid verify-bundle args");
        let Some(Command::Sandbox { command }) = cli.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::VerifyBundle {
                bundle_dir,
                strict: true,
                json: true
            }
                if bundle_dir == "./sandbox-bundles/bmux-sbx-123-456"
        ));
    }

    #[test]
    fn parses_sandbox_rebuild_index() {
        let cli = Cli::try_parse_from(["bmux", "sandbox", "rebuild-index", "--json"])
            .expect("valid CLI args");
        let Some(Command::Sandbox { command }) = cli.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::RebuildIndex { json: true }
        ));
    }

    #[test]
    fn parses_sandbox_clean_flags() {
        let cli = Cli::try_parse_from([
            "bmux",
            "sandbox",
            "clean",
            "--dry-run",
            "--all-status",
            "--older-than",
            "300",
            "--source",
            "playbook",
            "--json",
        ])
        .expect("valid CLI args");
        let Some(Command::Sandbox { command }) = cli.command else {
            panic!("expected sandbox command");
        };
        assert!(matches!(
            command,
            SandboxCommand::Clean {
                dry_run: true,
                all_status: true,
                older_than: Some(300),
                source: Some(SandboxSourceArg::Playbook),
                json: true,
            }
        ));
    }
}
