//! Shared playbook domain models and real execution runtime.
//!
//! The executor owns action dispatch, scheduling, recording and sandbox lifecycle.
//! Applications supply required primitive adapters and retain terminal/signals and
//! process selection. This domain library never depends on `bmux_cli`.
pub mod diff;
#[cfg(feature = "runtime")]
pub mod display_track;
#[cfg(feature = "runtime")]
pub mod drive;
#[cfg(feature = "runtime")]
pub mod engine;
mod escape;
#[cfg(feature = "host")]
pub mod host;
#[cfg(feature = "runtime")]
pub mod interactive;
#[cfg(feature = "runtime")]
pub mod managed;
pub mod managed_display;
pub mod parse_dsl;
pub mod parse_toml;
pub mod parser;
pub mod program;
#[cfg(feature = "runtime")]
mod real_attach;
mod report;
#[cfg(feature = "runtime")]
mod rt;
#[cfg(feature = "runtime")]
pub mod sandbox;
#[cfg(feature = "runtime")]
pub mod screen;
pub mod subst;
#[cfg(feature = "host")]
pub mod terminal_input;
#[cfg(feature = "runtime")]
pub mod transport;
pub mod types;
#[cfg(feature = "runtime")]
pub mod validation;
#[cfg(feature = "runtime")]
mod visual_terminal;
pub use report::format_result;

/// Parse the viewport override used by batch and interactive playbooks.
/// # Errors
/// Rejects malformed or undersized dimensions.
pub fn parse_viewport_string(viewport: &str) -> bmux_error::Result<(u16, u16)> {
    use bmux_error::Context as _;
    let parts: Vec<&str> = viewport.split('x').collect();
    if parts.len() != 2 {
        bmux_error::bail!(
            "invalid viewport format: expected COLSxROWS (e.g. 80x24), got '{viewport}'"
        );
    }
    let cols: u16 = parts[0]
        .parse()
        .with_context(|| format!("invalid viewport cols: '{}'", parts[0]))?;
    let rows: u16 = parts[1]
        .parse()
        .with_context(|| format!("invalid viewport rows: '{}'", parts[1]))?;
    if cols < 10 || rows < 5 {
        bmux_error::bail!("viewport too small (minimum 10x5): {cols}x{rows}");
    }
    Ok((cols, rows))
}

#[cfg(feature = "runtime")]
mod pacing;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PlaybackSpeed {
    #[default]
    Instant,
    Half,
    Normal,
    Double,
}

impl PlaybackSpeed {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "instant" => Some(Self::Instant),
            "half" => Some(Self::Half),
            "normal" => Some(Self::Normal),
            "double" => Some(Self::Double),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Instant => "instant",
            Self::Half => "half",
            Self::Normal => "normal",
            Self::Double => "double",
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RunOptions {
    pub interactive: bool,
    pub playback_speed: PlaybackSpeed,
}

/// Execute a real playbook using caller-owned infrastructure.
///
/// Dropping this future cancels execution and triggers sandbox emergency cleanup.
/// Signal policy is deliberately left to the caller.
/// # Errors
/// Returns execution, transport, admission or cleanup failures.
#[cfg(feature = "runtime")]
pub async fn run(
    playbook: types::Playbook,
    target_server: bool,
    options: RunOptions,
    host: std::sync::Arc<dyn host::HostAdapter>,
) -> bmux_error::Result<types::PlaybookResult> {
    engine::run_playbook(playbook, target_server, options, host).await
}

/// [`run`] for a command: Ctrl-C ends it, except in a managed run, whose owner
/// stops it through its control file.
///
/// # Errors
/// As [`run`], or interruption.
#[cfg(feature = "runtime")]
pub async fn run_command(
    playbook: types::Playbook,
    target_server: bool,
    options: RunOptions,
    host: std::sync::Arc<dyn host::HostAdapter>,
) -> bmux_error::Result<types::PlaybookResult> {
    let managed = switchy_env::var_os("BMUX_PLAYBOOK_MANAGED_ROOT").is_some();
    // The future is large (notably on Windows); keep it off the caller's stack.
    let run = Box::pin(run(playbook, target_server, options, host));
    if managed {
        return run.await;
    }
    switchy_async::select! {
        result = run => result,
        _ = rt::ctrl_c() => bmux_error::bail!("playbook interrupted by signal"),
    }
}
