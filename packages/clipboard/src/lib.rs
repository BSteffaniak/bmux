#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

#[cfg(not(feature = "simulator"))]
mod native;
#[cfg(feature = "simulator")]
#[path = "simulator.rs"]
mod native;
mod shared;
#[cfg(not(feature = "simulator"))]
mod wayland_display;

/// Direct desktop clipboard operations. Unlike the application-level helpers,
/// these never start a clipboard command or redirect to a different desktop.
pub mod native_text {
    /// Own the primary selection (what middle-click pastes on Linux) with text. Platforms
    /// without one refuse.
    ///
    /// # Errors
    /// Returns the native backend error, or unavailability where there is no primary
    /// selection.
    pub use super::native::copy_primary_text as write_primary;
    /// Publish text using the native backend.
    ///
    /// # Errors
    /// Returns the native backend error if ownership cannot be acquired.
    pub use super::native::copy_text as write;
    /// Read the primary selection's text (what middle-click pastes on Linux).
    ///
    /// # Errors
    /// Returns the native backend error, or unavailability where there is no primary
    /// selection.
    pub use super::native::read_primary_text as read_primary;
    /// Read the native text flavor, distinguishing absence from empty text.
    ///
    /// # Errors
    /// Returns the native backend error if the clipboard cannot be read.
    pub use super::native::read_text as read;
}
pub use shared::{desktop, machine, read_payload_to_share};

use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use switchy_env::var_os;
use switchy_process::{Command, Stdio};
use switchy_thread::{sync::mpsc, thread};
use switchy_time::Instant;
#[cfg(not(feature = "simulator"))]
use wayland_display::unique_wayland_display;

/// The system whose clipboard this is.
#[cfg(not(feature = "simulator"))]
const SYSTEM: &str = std::env::consts::OS;
/// Simulated machines find their desktop, if they have one, as Linux does, on every host.
#[cfg(feature = "simulator")]
const SYSTEM: &str = "linux";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClipboardCommand {
    program: &'static str,
    args: &'static [&'static str],
}

#[derive(Debug, Clone, PartialEq, Eq, switchy_error_derive::Error)]
pub enum ClipboardError {
    #[error("clipboard backend not available on {os}")]
    BackendUnavailable { os: String },
    #[error("clipboard backend '{backend}' failed: {message}")]
    BackendFailed { backend: String, message: String },
    #[error("clipboard command '{program}' failed: {message}")]
    CommandFailed { program: String, message: String },
}

/// Stable, backend-independent failure classification for retry policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardErrorKind {
    Unavailable,
    OperationalFailure,
}

impl ClipboardError {
    /// Classify absence separately from a backend that was selected but failed.
    #[must_use]
    pub const fn kind(&self) -> ClipboardErrorKind {
        match self {
            Self::BackendUnavailable { .. } => ClipboardErrorKind::Unavailable,
            Self::BackendFailed { .. } | Self::CommandFailed { .. } => {
                ClipboardErrorKind::OperationalFailure
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clipboard {
    command: ClipboardCommand,
}

impl Clipboard {
    /// Create a new clipboard handle by detecting the platform clipboard backend.
    ///
    /// # Errors
    ///
    /// Returns [`ClipboardError::BackendUnavailable`] if no supported clipboard
    /// command is found on the current platform.
    pub fn new() -> Result<Self, ClipboardError> {
        Self::for_os(SYSTEM, command_exists)
    }

    fn for_os<F>(os: &str, mut exists: F) -> Result<Self, ClipboardError>
    where
        F: FnMut(&str) -> bool,
    {
        let displays = ClipboardDisplays::detect();
        detect_backend(os, &mut |program| {
            displays.supports(os, program) && exists(program)
        })
        .map(|command| Self { command })
        .ok_or_else(|| ClipboardError::BackendUnavailable { os: os.to_string() })
    }

    /// Copy text to the system clipboard.
    ///
    /// Spawns the platform clipboard command, writes `text` to its stdin,
    /// and waits for it to exit.
    ///
    /// # Errors
    ///
    /// Returns [`ClipboardError::CommandFailed`] if the clipboard command
    /// cannot be spawned, stdin writing fails, or the command exits with a
    /// non-zero status.
    pub fn copy_text(&self, text: &str) -> Result<(), ClipboardError> {
        let displays = ClipboardDisplays::detect();
        copy_with_commands(
            std::iter::once(self.command)
                .chain(
                    clipboard_commands(SYSTEM)
                        .iter()
                        .copied()
                        .filter(|command| {
                            *command != self.command && command_exists(command.program)
                        }),
                )
                .filter(|command| displays.supports(SYSTEM, command.program)),
            Vec::new(),
            |command| run_copy_command(command, text),
        )
    }
}

/// How long a clipboard command may take before it counts as failed.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

fn run_copy_command(command: ClipboardCommand, text: &str) -> Result<(), ClipboardError> {
    run_copy_command_within(command, text, COMMAND_TIMEOUT)
}

/// Copy `text` with `command`, and wait for that program only: `wl-copy`, `xclip` and `xsel` leave
/// a process behind to own the text, which keeps their stderr open until something else is copied.
fn run_copy_command_within(
    command: ClipboardCommand,
    text: &str,
    timeout: Duration,
) -> Result<(), ClipboardError> {
    let deadline = Instant::now() + timeout;
    let left = || deadline.saturating_duration_since(Instant::now());
    let mut process = Command::new(command.program);
    process
        .args(command.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if command.program == "wl-copy" && var_os("WAYLAND_DISPLAY").is_none() {
        // Do not mutate the process environment: plugins and other threads share it. Without a
        // display to name, an empty one keeps the real `wl-copy` from trying `wayland-0`, which
        // may be somebody's desktop on the far side of an SSH session.
        process.env(
            "WAYLAND_DISPLAY",
            recovered_wayland_display().unwrap_or_default(),
        );
    }
    let failed = |message| ClipboardError::CommandFailed {
        program: command.program.to_string(),
        message,
    };
    let mut child = process.spawn().map_err(|error| failed(error.to_string()))?;
    // Each pipe has a thread of its own, which ends with the pipe. The one for stderr lasts as
    // long as the process left behind: closing the pipe earlier could end that process.
    let (wrote, written) = mpsc::channel();
    if let Some(mut stdin) = child.stdin.take() {
        let text = text.to_owned();
        thread::spawn(move || {
            let result = stdin
                .write_all(text.as_bytes())
                .and_then(|()| stdin.flush());
            // Closed before the result is told: the command reads to the end of the text.
            drop(stdin);
            let _ = wrote.send(result);
        });
    }
    let (complain, complaints) = mpsc::channel();
    if let Some(mut stderr) = child.stderr.take() {
        thread::spawn(move || {
            let mut buffer = [0; 1024];
            while let Ok(count @ 1..) = stderr.read(&mut buffer) {
                let _ = complain.send(buffer[..count].to_vec());
            }
        });
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if left().is_zero() => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed(format!("no answer within {timeout:?}")));
            }
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(error) => return Err(failed(error.to_string())),
        }
    };
    if !status.success() {
        // What it said is on its way already; a process it left may keep the pipe open.
        let mut stderr = Vec::new();
        while let Ok(part) = complaints.recv_timeout(left().min(Duration::from_millis(100))) {
            stderr.extend(part);
        }
        let stderr = String::from_utf8_lossy(&stderr).trim().to_string();
        return Err(failed(if stderr.is_empty() {
            format!("exit status {status}")
        } else {
            stderr
        }));
    }
    written
        .recv_timeout(left())
        .map_err(|_| failed("it did not read the text".to_string()))?
        .map_err(|error| failed(error.to_string()))
}

fn copy_with_commands(
    commands: impl IntoIterator<Item = ClipboardCommand>,
    mut errors: Vec<String>,
    mut copy: impl FnMut(ClipboardCommand) -> Result<(), ClipboardError>,
) -> Result<(), ClipboardError> {
    for command in commands {
        match copy(command) {
            Ok(()) => return Ok(()),
            Err(error) => errors.push(error.to_string()),
        }
    }
    if errors.is_empty() {
        Err(ClipboardError::BackendUnavailable {
            os: SYSTEM.to_string(),
        })
    } else {
        Err(ClipboardError::BackendFailed {
            backend: "all".to_string(),
            message: errors.join("; "),
        })
    }
}

/// Display hints are not connectivity guarantees. In particular SSH forwarding
/// remains usable; only implicit local Wayland discovery is disabled over SSH.
#[derive(Debug, Default)]
struct ClipboardDisplays {
    wayland: Option<OsString>,
    x11: bool,
}

impl ClipboardDisplays {
    fn detect() -> Self {
        Self {
            wayland: var_os("WAYLAND_DISPLAY")
                .filter(|display| !display.is_empty())
                .or_else(recovered_wayland_display),
            x11: var_os("DISPLAY").is_some_and(|display| !display.is_empty()),
        }
    }

    fn supports(&self, os: &str, program: &str) -> bool {
        os != "linux"
            || match program {
                "wl-copy" | "wl-paste" => self.wayland.is_some(),
                "xclip" | "xsel" => self.x11,
                _ => true,
            }
    }

    fn check_read_available(&self, os: &str) -> Result<(), ClipboardError> {
        if os == "linux" && self.wayland.is_none() && !self.x11 {
            return Err(ClipboardError::BackendUnavailable { os: os.to_string() });
        }
        Ok(())
    }
}

/// Whether this process was started inside an SSH session.
fn ssh_session() -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .any(|name| var_os(name).is_some())
}

fn recovered_wayland_display() -> Option<OsString> {
    if var_os("WAYLAND_DISPLAY").is_some() || ssh_session() {
        return None;
    }
    unique_wayland_display(Path::new(&var_os("XDG_RUNTIME_DIR")?))
}

/// Simulated desktops are X11's.
#[cfg(feature = "simulator")]
const fn unique_wayland_display(_runtime_dir: &Path) -> Option<OsString> {
    None
}

/// Selects the text copy backend.
///
/// `command` copies through the platform's clipboard command (`pbcopy`; `wl-copy`, `xclip` or `xsel`; `clip`) instead of
/// the native clipboard API: for a command on `PATH` that forwards the
/// clipboard elsewhere, and for isolated environments (test fixtures) that must
/// never write a real desktop clipboard. As such a command may need no display, it is tried
/// without one too.
pub const BACKEND_ENV: &str = "BMUX_CLIPBOARD_BACKEND";

/// The value of [`BACKEND_ENV`] that chooses the clipboard command.
pub const COMMAND_BACKEND: &str = "command";

fn command_chosen() -> bool {
    var_os(BACKEND_ENV).is_some_and(|backend| backend == COMMAND_BACKEND)
}

/// Lets [`copy_text`] leave text on the clipboard that outlives this process on X11 and Wayland,
/// where a selection otherwise ends with the process that owns it.
///
/// Call it first thing in `main`, before starting threads: a copy starts this same executable
/// again to own the text (until another program takes the clipboard), and in that process this
/// returns the code to exit with. Everywhere else it returns `None`. Executables that do not call
/// it own copied text themselves, and hand it to a clipboard manager, if there is one, when they
/// exit.
pub use native::run_or_register_keeper;

/// Forget what was copied on the simulated machine this runs on, as when it loses power.
#[cfg(feature = "simulator")]
pub use native::restart_desktop;

/// Copy text to the system clipboard using a one-shot clipboard handle.
///
/// Convenience wrapper that creates a [`Clipboard`] and copies `text` in
/// a single call. With [`BACKEND_ENV`] set to `command`, only clipboard
/// commands are tried.
///
/// # Errors
///
/// Returns [`ClipboardError::BackendUnavailable`] if no clipboard backend
/// is found, or [`ClipboardError::BackendFailed`] / [`ClipboardError::CommandFailed`] if copying fails.
pub fn copy_text(text: &str) -> Result<(), ClipboardError> {
    let displays = ClipboardDisplays::detect();
    let command_chosen = command_chosen();
    let native = if command_chosen {
        Err(format!(
            "native clipboard disabled by {BACKEND_ENV}={COMMAND_BACKEND}"
        ))
    } else {
        displays.check_read_available(SYSTEM)?;
        native::copy_lasting_text(text).map_err(|error| error.to_string())
    };
    match native {
        Ok(()) => Ok(()),
        Err(error) => copy_with_commands(
            clipboard_commands(SYSTEM)
                .iter()
                .copied()
                .filter(|command| {
                    (command_chosen || displays.supports(SYSTEM, command.program))
                        && command_exists(command.program)
                }),
            vec![error],
            |command| run_copy_command(command, text),
        ),
    }
}

fn detect_backend<F>(os: &str, exists: &mut F) -> Option<ClipboardCommand>
where
    F: FnMut(&str) -> bool,
{
    clipboard_commands(os)
        .iter()
        .copied()
        .find(|candidate| exists(candidate.program))
}

fn clipboard_commands(os: &str) -> &'static [ClipboardCommand] {
    match os {
        "macos" => &[ClipboardCommand {
            program: "pbcopy",
            args: &[],
        }],
        "linux" => &[
            ClipboardCommand {
                program: "wl-copy",
                args: &[],
            },
            ClipboardCommand {
                program: "xclip",
                args: &["-selection", "clipboard"],
            },
            ClipboardCommand {
                program: "xsel",
                args: &["--clipboard", "--input"],
            },
        ],
        "windows" => &[ClipboardCommand {
            program: "clip",
            args: &[],
        }],
        _ => &[],
    }
}

fn command_exists(program: &str) -> bool {
    let Some(path) = var_os("PATH") else {
        return false;
    };
    let pathext = windows_path_exts();
    std::env::split_paths(&path).any(|dir| executable_exists_in_dir(&dir, program, &pathext))
}

fn executable_exists_in_dir(dir: &Path, program: &str, pathext: &[OsString]) -> bool {
    if program.contains(std::path::MAIN_SEPARATOR) {
        return is_file(&PathBuf::from(program));
    }

    let candidate = dir.join(program);
    if is_file(&candidate) {
        return true;
    }

    if cfg!(windows) {
        for ext in pathext {
            let mut path = candidate.clone().into_os_string();
            path.push(ext);
            if is_file(Path::new(&path)) {
                return true;
            }
        }
    }

    false
}

fn windows_path_exts() -> Vec<OsString> {
    if !cfg!(windows) {
        return Vec::new();
    }
    var_os("PATHEXT").map_or_else(
        || {
            [".COM", ".EXE", ".BAT", ".CMD"]
                .iter()
                .map(OsString::from)
                .collect()
        },
        |raw| {
            raw.to_string_lossy()
                .split(';')
                .filter(|value| !value.is_empty())
                .map(OsString::from)
                .collect()
        },
    )
}

fn is_file(path: &Path) -> bool {
    switchy_fs::sync::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardPayload {
    Text(String),
    ImagePng(Vec<u8>),
}

impl ClipboardPayload {
    #[must_use]
    pub const fn mime(&self) -> &'static str {
        match self {
            Self::Text(_) => "text/plain",
            Self::ImagePng(_) => "image/png",
        }
    }

    #[must_use]
    pub const fn bytes_len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::ImagePng(bytes) => bytes.len(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardPayloadSource {
    NativeImage,
    FileReference,
    Text,
}

impl ClipboardPayloadSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NativeImage => "native_image",
            Self::FileReference => "file_reference",
            Self::Text => "text",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardReadResult {
    pub payload: ClipboardPayload,
    pub source: ClipboardPayloadSource,
    pub report: ClipboardReadReport,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardReadReport {
    pub prefer_image: bool,
    pub attempts: Vec<ClipboardReadAttempt>,
}

impl ClipboardReadReport {
    #[must_use]
    pub fn attempts_summary(&self) -> String {
        self.attempts
            .iter()
            .map(|attempt| {
                format!(
                    "{}:{}:{}",
                    attempt.backend,
                    attempt.operation,
                    attempt.outcome.as_str()
                )
            })
            .collect::<Vec<_>>()
            .join(",")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardReadAttempt {
    pub backend: &'static str,
    pub operation: &'static str,
    pub outcome: ClipboardReadAttemptOutcome,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardReadAttemptOutcome {
    Selected,
    Unavailable,
    Failed,
}

impl ClipboardReadAttemptOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Selected => "selected",
            Self::Unavailable => "unavailable",
            Self::Failed => "failed",
        }
    }
}

/// Read the current system clipboard, preferring PNG image data when available.
///
/// # Errors
///
/// Returns [`ClipboardError`] if no supported clipboard backend is available or
/// the backend command fails.
pub fn read_payload(prefer_image: bool) -> Result<ClipboardPayload, ClipboardError> {
    read_payload_detailed(prefer_image).map(|result| result.payload)
}

/// Read the current system clipboard with structured backend-attempt diagnostics.
///
/// # Errors
///
/// Returns [`ClipboardError`] if no supported clipboard backend is available or
/// the backend command fails.
#[allow(clippy::too_many_lines)]
pub fn read_payload_detailed(prefer_image: bool) -> Result<ClipboardReadResult, ClipboardError> {
    ClipboardDisplays::detect().check_read_available(SYSTEM)?;
    let mut report = ClipboardReadReport {
        prefer_image,
        attempts: Vec::new(),
    };
    switchy_log::debug!(
        bmux.component = "clipboard.remote_sync",
        prefer_image,
        "clipboard payload read started"
    );
    if prefer_image {
        match read_native_image() {
            Ok(Some(payload)) => {
                report.attempts.push(ClipboardReadAttempt {
                    backend: "native",
                    operation: "get_image",
                    outcome: ClipboardReadAttemptOutcome::Selected,
                    error: None,
                });
                return Ok(clipboard_read_result(
                    payload,
                    ClipboardPayloadSource::NativeImage,
                    report,
                ));
            }
            Ok(None) => {
                report.attempts.push(ClipboardReadAttempt {
                    backend: "native",
                    operation: "get_image",
                    outcome: ClipboardReadAttemptOutcome::Unavailable,
                    error: None,
                });
                switchy_log::debug!(
                    bmux.component = "clipboard.remote_sync",
                    backend = "native",
                    operation = "get_image",
                    outcome = "unavailable",
                    "clipboard backend attempt completed"
                );
            }
            Err(error) => {
                report.attempts.push(ClipboardReadAttempt {
                    backend: "native",
                    operation: "get_image",
                    outcome: ClipboardReadAttemptOutcome::Failed,
                    error: Some(error.to_string()),
                });
                switchy_log::debug!(
                    bmux.component = "clipboard.remote_sync",
                    backend = "native",
                    operation = "get_image",
                    outcome = "failed",
                    error = %error,
                    "clipboard backend attempt completed"
                );
            }
        }
        match read_image_file_reference_payload() {
            Ok(Some(payload)) => {
                report.attempts.push(ClipboardReadAttempt {
                    backend: "native",
                    operation: "get_text_file_reference",
                    outcome: ClipboardReadAttemptOutcome::Selected,
                    error: None,
                });
                return Ok(clipboard_read_result(
                    payload,
                    ClipboardPayloadSource::FileReference,
                    report,
                ));
            }
            Ok(None) => {
                report.attempts.push(ClipboardReadAttempt {
                    backend: "native",
                    operation: "get_text_file_reference",
                    outcome: ClipboardReadAttemptOutcome::Unavailable,
                    error: None,
                });
                switchy_log::debug!(
                    bmux.component = "clipboard.remote_sync",
                    backend = "native",
                    operation = "get_text_file_reference",
                    outcome = "unavailable",
                    "clipboard backend attempt completed"
                );
            }
            Err(error) => {
                report.attempts.push(ClipboardReadAttempt {
                    backend: "native",
                    operation: "get_text_file_reference",
                    outcome: ClipboardReadAttemptOutcome::Failed,
                    error: Some(error.to_string()),
                });
                switchy_log::debug!(
                    bmux.component = "clipboard.remote_sync",
                    backend = "native",
                    operation = "get_text_file_reference",
                    outcome = "failed",
                    error = %error,
                    "clipboard backend attempt completed"
                );
            }
        }
    }
    match read_text() {
        Ok(text) => {
            let payload = ClipboardPayload::Text(text);
            report.attempts.push(ClipboardReadAttempt {
                backend: "native_or_command",
                operation: "get_text",
                outcome: ClipboardReadAttemptOutcome::Selected,
                error: None,
            });
            Ok(clipboard_read_result(
                payload,
                ClipboardPayloadSource::Text,
                report,
            ))
        }
        Err(error) => {
            report.attempts.push(ClipboardReadAttempt {
                backend: "native_or_command",
                operation: "get_text",
                outcome: ClipboardReadAttemptOutcome::Failed,
                error: Some(error.to_string()),
            });
            switchy_log::debug!(
                bmux.component = "clipboard.remote_sync",
                backend = "native_or_command",
                operation = "get_text",
                outcome = "failed",
                error = %error,
                attempts = %report.attempts_summary(),
                "clipboard read completed without supported payload"
            );
            Err(error)
        }
    }
}

fn clipboard_read_result(
    payload: ClipboardPayload,
    source: ClipboardPayloadSource,
    report: ClipboardReadReport,
) -> ClipboardReadResult {
    switchy_log::debug!(
        bmux.component = "clipboard.remote_sync",
        selected_source = source.as_str(),
        selected_mime = payload.mime(),
        bytes_len = payload.bytes_len(),
        attempts = %report.attempts_summary(),
        "clipboard read completed"
    );
    ClipboardReadResult {
        payload,
        source,
        report,
    }
}

/// Read text from the system clipboard.
///
/// # Errors
///
/// Returns [`ClipboardError`] if no supported read backend is available or the
/// backend command fails.
pub fn read_text() -> Result<String, ClipboardError> {
    ClipboardDisplays::detect().check_read_available(SYSTEM)?;
    match native::read_text() {
        Ok(Some(text)) => Ok(text),
        Ok(None) => Err(ClipboardError::BackendFailed {
            backend: "native".to_string(),
            message: shared::NO_TEXT.to_string(),
        }),
        Err(error) => {
            switchy_log::debug!(error = %error, "native text read failed; trying command backend");
            read_text_fallback(error)
        }
    }
}

fn read_text_fallback(native_error: ClipboardError) -> Result<String, ClipboardError> {
    match read_text_command() {
        Err(ClipboardError::BackendUnavailable { .. }) => Err(native_error),
        result => result,
    }
}

fn read_text_command() -> Result<String, ClipboardError> {
    let displays = ClipboardDisplays::detect();
    read_with_commands(
        read_commands(SYSTEM).iter().copied().filter(|command| {
            displays.supports(SYSTEM, command.program) && command_exists(command.program)
        }),
        |command| run_read_command(command, &displays),
    )
}

fn read_commands(os: &str) -> &'static [ClipboardCommand] {
    match os {
        "macos" => &[ClipboardCommand {
            program: "pbpaste",
            args: &[],
        }],
        "linux" => &[
            ClipboardCommand {
                program: "wl-paste",
                args: &["--no-newline"],
            },
            ClipboardCommand {
                program: "xclip",
                args: &["-selection", "clipboard", "-out"],
            },
            ClipboardCommand {
                program: "xsel",
                args: &["--clipboard", "--output"],
            },
        ],
        _ => &[],
    }
}

fn read_with_commands(
    commands: impl IntoIterator<Item = ClipboardCommand>,
    mut read: impl FnMut(ClipboardCommand) -> Result<String, ClipboardError>,
) -> Result<String, ClipboardError> {
    let mut failure = None;
    for command in commands {
        match read(command) {
            // Successful empty output is an empty clipboard, not a reason to
            // try another display (and potentially return unrelated contents).
            Ok(text) => return Ok(text),
            Err(error) => failure = Some(error),
        }
    }
    Err(
        failure.unwrap_or_else(|| ClipboardError::BackendUnavailable {
            os: SYSTEM.to_string(),
        }),
    )
}

fn run_read_command(
    command: ClipboardCommand,
    displays: &ClipboardDisplays,
) -> Result<String, ClipboardError> {
    let ClipboardCommand { program, args } = command;
    switchy_log::debug!(
        bmux.component = "clipboard.remote_sync",
        stage = "command_text",
        program,
        "clipboard command text read attempted"
    );
    let mut process = Command::new(program);
    process
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if program == "wl-paste"
        && let Some(display) = &displays.wayland
    {
        // Includes recovered displays without mutating shared process state.
        process.env("WAYLAND_DISPLAY", display);
    }
    let output = process
        .output()
        .map_err(|error| ClipboardError::CommandFailed {
            program: program.to_string(),
            message: error.to_string(),
        })?;
    if !output.status.success() {
        return Err(ClipboardError::CommandFailed {
            program: program.to_string(),
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    String::from_utf8(output.stdout).map_err(|error| ClipboardError::CommandFailed {
        program: program.to_string(),
        message: error.to_string(),
    })
}

// The auto-detected clipboard paths historically used a 512 MiB decoder budget
// without per-axis limits. Platform clipboard transfers have separate limits.
const CLIPBOARD_DECODE_LIMIT: u64 = 512 * 1024 * 1024;

/// Copy PNG image bytes to the system clipboard when supported.
///
/// # Errors
///
/// Returns [`ClipboardError`] if image clipboard writes are unsupported or fail.
pub fn copy_png_image(bytes: &[u8]) -> Result<(), ClipboardError> {
    let image = bmux_raster::decode(bytes, u32::MAX, u32::MAX, CLIPBOARD_DECODE_LIMIT).map_err(
        |message| ClipboardError::BackendFailed {
            backend: "image".to_string(),
            message,
        },
    )?;
    let (width, height) = (image.width, image.height);
    native::copy_image(&native::NativeImage {
        width: usize::try_from(width).unwrap_or(usize::MAX),
        height: usize::try_from(height).unwrap_or(usize::MAX),
        bytes: image.rgba,
    })
}

fn read_native_image() -> Result<Option<ClipboardPayload>, ClipboardError> {
    native::read_image()?
        .map(|image| encode_native_image_png(&image).map(ClipboardPayload::ImagePng))
        .transpose()
}

fn encode_native_image_png(image: &native::NativeImage) -> Result<Vec<u8>, ClipboardError> {
    let width = u32::try_from(image.width).map_err(|error| ClipboardError::BackendFailed {
        backend: "native".to_string(),
        message: error.to_string(),
    })?;
    let height = u32::try_from(image.height).map_err(|error| ClipboardError::BackendFailed {
        backend: "native".to_string(),
        message: error.to_string(),
    })?;
    if image
        .width
        .checked_mul(image.height)
        .and_then(|n| n.checked_mul(4))
        != Some(image.bytes.len())
    {
        return Err(ClipboardError::BackendFailed {
            backend: "native".into(),
            message: "invalid RGBA clipboard image buffer".into(),
        });
    }
    bmux_raster::encode_png(width, height, 4, &image.bytes).map_err(|message| {
        ClipboardError::BackendFailed {
            backend: "image".into(),
            message,
        }
    })
}

fn read_image_file_reference_payload() -> Result<Option<ClipboardPayload>, ClipboardError> {
    switchy_log::debug!(
        bmux.component = "clipboard.remote_sync",
        stage = "file_reference",
        "clipboard image file-reference fallback attempted"
    );
    if let Some(path) = read_native_image_path_text()? {
        switchy_log::debug!(
            bmux.component = "clipboard.remote_sync",
            stage = "file_reference",
            "clipboard image file-reference candidate found"
        );
        return read_image_file_payload(&path);
    }
    Ok(None)
}

fn read_native_image_path_text() -> Result<Option<PathBuf>, ClipboardError> {
    let Some(text) = native::read_text()? else {
        return Ok(None);
    };
    Ok(image_path_from_text(&text))
}

fn image_path_from_text(text: &str) -> Option<PathBuf> {
    let trimmed = text.trim();
    if let Some(path) = trimmed.strip_prefix("file://") {
        let path = PathBuf::from(percent_decode_file_url_path(path));
        switchy_log::debug!(
            bmux.component = "clipboard.remote_sync",
            stage = "file_reference_text",
            "clipboard text contains file URL"
        );
        return Some(path);
    }
    let path = PathBuf::from(trimmed);
    if switchy_fs::is_absolute(&path) && is_file(&path) {
        switchy_log::debug!(
            bmux.component = "clipboard.remote_sync",
            stage = "file_reference_text",
            "clipboard text contains absolute file path"
        );
        return Some(path);
    }
    None
}

fn read_image_file_payload(path: &Path) -> Result<Option<ClipboardPayload>, ClipboardError> {
    switchy_log::debug!(
        bmux.component = "clipboard.remote_sync",
        stage = "file_reference_read",
        "clipboard image file read attempted"
    );
    let bytes = switchy_fs::sync::read(path).map_err(|error| ClipboardError::BackendFailed {
        backend: "file".to_string(),
        message: error.to_string(),
    })?;
    if is_png(&bytes) {
        switchy_log::debug!(
            bmux.component = "clipboard.remote_sync",
            stage = "file_reference_read",
            bytes_len = bytes.len(),
            "clipboard image file is PNG"
        );
        return Ok(Some(ClipboardPayload::ImagePng(bytes)));
    }
    match bmux_raster::transcode_png_staged(&bytes, u32::MAX, u32::MAX, CLIPBOARD_DECODE_LIMIT) {
        Ok(output) => Ok(Some(ClipboardPayload::ImagePng(output))),
        Err(bmux_raster::TranscodeError::Decode(_)) => {
            switchy_log::debug!(
                bmux.component = "clipboard.remote_sync",
                stage = "file_reference_read",
                bytes_len = bytes.len(),
                "clipboard file-reference payload is not a supported image"
            );
            Ok(None)
        }
        Err(bmux_raster::TranscodeError::Encode(message)) => Err(ClipboardError::BackendFailed {
            backend: "image".into(),
            message,
        }),
    }
}

fn percent_decode_file_url_path(path: &str) -> String {
    let mut bytes = Vec::with_capacity(path.len());
    let raw = path.as_bytes();
    let mut index = 0;
    while index < raw.len() {
        if raw[index] == b'%'
            && index + 2 < raw.len()
            && let Ok(value) = u8::from_str_radix(&path[index + 1..index + 3], 16)
        {
            bytes.push(value);
            index += 3;
            continue;
        }
        bytes.push(raw[index]);
        index += 1;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
}

#[cfg(test)]
mod tests {
    use super::{CLIPBOARD_DECODE_LIMIT, encode_native_image_png, native};
    use super::{
        Clipboard, ClipboardCommand, ClipboardError, clipboard_commands, copy_with_commands,
        detect_backend, image_path_from_text, is_png, percent_decode_file_url_path,
    };
    use std::path::PathBuf;

    #[test]
    fn copy_retries_failed_backends_and_stops_after_success() {
        let mut attempted = Vec::new();
        copy_with_commands(
            clipboard_commands("linux").iter().copied(),
            vec![],
            |command| {
                attempted.push(command.program);
                if command.program == "xclip" {
                    Ok(())
                } else {
                    Err(ClipboardError::CommandFailed {
                        program: command.program.to_string(),
                        message: "no display".to_string(),
                    })
                }
            },
        )
        .expect("second backend should succeed");
        assert_eq!(attempted, ["wl-copy", "xclip"]);
    }

    #[test]
    fn copy_reports_every_failed_backend_including_native_failure() {
        let error = copy_with_commands(
            clipboard_commands("linux").iter().copied(),
            vec!["native write failed".to_string()],
            |command| {
                Err(ClipboardError::CommandFailed {
                    program: command.program.to_string(),
                    message: "unavailable".to_string(),
                })
            },
        )
        .expect_err("all backends fail")
        .to_string();
        for backend in ["native write failed", "wl-copy", "xclip", "xsel"] {
            assert!(error.contains(backend));
        }
    }

    /// `sh` in the place of a clipboard command, given half a minute.
    #[cfg(all(unix, not(feature = "simulator")))]
    fn copy_with_script(args: &'static [&'static str]) -> Result<(), ClipboardError> {
        let command = ClipboardCommand {
            program: "sh",
            args,
        };
        super::run_copy_command_within(command, "text", std::time::Duration::from_secs(30))
    }

    /// As `wl-copy` does: its background process keeps stderr until the clipboard is replaced.
    // Not in simulator builds: it runs real programs.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[test]
    fn a_process_that_stays_to_own_the_text_does_not_hold_up_the_copy() {
        let started = std::time::Instant::now();
        copy_with_script(&["-c", "cat >/dev/null; sleep 20 &"]).unwrap();
        let error =
            copy_with_script(&["-c", "cat >/dev/null; echo refused >&2; sleep 20 & exit 3"])
                .unwrap_err()
                .to_string();
        assert!(error.contains("refused"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(15));
    }

    // Not in simulator builds: it runs real programs.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[test]
    fn a_command_that_hangs_fails() {
        let command = ClipboardCommand {
            program: "sh",
            args: &["-c", "exec sleep 20"],
        };
        // More than a pipe holds, so writing the text hangs too.
        let text = "x".repeat(1 << 20);
        let timeout = std::time::Duration::from_millis(200);
        let error = super::run_copy_command_within(command, &text, timeout)
            .unwrap_err()
            .to_string();
        assert!(error.contains("no answer within 200ms"), "{error}");
    }

    // Not in simulator builds: a simulated machine looks for no display.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[test]
    fn wayland_discovery_requires_one_real_socket() {
        use std::os::unix::net::UnixListener;

        let directory =
            switchy_fs::standard::temp_dir::tempdir().expect("temporary runtime directory");
        let path = directory.path();
        assert_eq!(super::unique_wayland_display(path), None);
        std::fs::write(path.join("wayland-0"), "not a socket").unwrap();
        let _unrelated = UnixListener::bind(
            bmux_socket_path::address(&path.join("wayland-1-swww-daemon.sock")).unwrap(),
        )
        .unwrap();
        assert_eq!(super::unique_wayland_display(path), None);
        let _display =
            UnixListener::bind(bmux_socket_path::address(&path.join("wayland-1")).unwrap())
                .unwrap();
        assert_eq!(
            super::unique_wayland_display(path),
            Some("wayland-1".into())
        );
        let _other_display =
            UnixListener::bind(bmux_socket_path::address(&path.join("wayland-2")).unwrap())
                .unwrap();
        assert_eq!(super::unique_wayland_display(path), None);
    }

    // Not in simulator builds: a simulated machine looks for no display.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[test]
    fn wayland_discovery_does_not_follow_symlinks() {
        use std::os::unix::{fs::symlink, net::UnixListener};

        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let _socket = UnixListener::bind(
            bmux_socket_path::address(&directory.path().join("other-socket")).unwrap(),
        )
        .unwrap();
        symlink("other-socket", directory.path().join("wayland-1")).unwrap();
        assert_eq!(super::unique_wayland_display(directory.path()), None);
    }

    // Not in simulator builds: it runs real programs.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[test]
    fn copy_recovers_missing_display_in_isolated_process() {
        use std::os::unix::{fs::PermissionsExt, net::UnixListener};

        const OUTPUT: &str = "BMUX_CLIPBOARD_TEST_OUTPUT";
        if std::env::var_os(OUTPUT).is_some() {
            if std::env::var_os("BMUX_CLIPBOARD_TEST_NO_DISCOVERY").is_some() {
                assert!(super::recovered_wayland_display().is_none());
            } else {
                // Exercise Wayland recovery explicitly even on macOS, where
                // copy_text correctly selects pbcopy instead of this fixture.
                super::run_copy_command(
                    super::ClipboardCommand {
                        program: "wl-copy",
                        args: &[],
                    },
                    "scrollback text\n",
                )
                .expect("recovered clipboard command");
                assert!(std::env::var_os("WAYLAND_DISPLAY").is_none());
            }
            return;
        }
        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let _socket = UnixListener::bind(
            bmux_socket_path::address(&directory.path().join("wayland-1")).unwrap(),
        )
        .unwrap();
        let command = directory.path().join("wl-copy");
        std::fs::write(
            &command,
            "#!/bin/sh\nread -r text\nprintf '%s\\n%s' \"$WAYLAND_DISPLAY\" \"$text\" > \"$BMUX_CLIPBOARD_TEST_OUTPUT\"\n",
        ).unwrap();
        std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o700)).unwrap();
        let output = directory.path().join("copied");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "tests::copy_recovers_missing_display_in_isolated_process",
            ])
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env_remove("SSH_CONNECTION")
            .env_remove("SSH_CLIENT")
            .env_remove("SSH_TTY")
            .env("XDG_RUNTIME_DIR", directory.path())
            .env("PATH", directory.path())
            .env(OUTPUT, &output);
        assert!(child.status().unwrap().success());
        assert_eq!(
            std::fs::read_to_string(output).unwrap(),
            "wayland-1\nscrollback text"
        );
        child.env("BMUX_CLIPBOARD_TEST_NO_DISCOVERY", "1");
        for key in ["WAYLAND_DISPLAY", "SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
            child.env(key, "explicit");
            assert!(child.status().unwrap().success());
            child.env_remove(key);
        }
    }

    /// A chosen command may reach the user's own machine from a server without any display.
    // Not in simulator builds: it runs real programs.
    #[cfg(all(target_os = "linux", not(feature = "simulator")))]
    #[test]
    fn a_chosen_command_copies_without_a_display_in_isolated_process() {
        use std::os::unix::fs::PermissionsExt as _;

        const OUTPUT: &str = "BMUX_CLIPBOARD_TEST_OUTPUT";
        if std::env::var_os(OUTPUT).is_some() {
            let copied = super::copy_text("text");
            if std::env::var_os(super::BACKEND_ENV).is_some() {
                copied.expect("the chosen command");
            } else {
                let error = copied.expect_err("no display");
                assert_eq!(error.kind(), super::ClipboardErrorKind::Unavailable);
            }
            return;
        }
        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let command = directory.path().join("wl-copy");
        std::fs::write(
            &command,
            "#!/bin/sh\nread -r text\nprintf '%s,%s' \"${WAYLAND_DISPLAY-unset}\" \"$text\" > \"$BMUX_CLIPBOARD_TEST_OUTPUT\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o700)).unwrap();
        let output = directory.path().join("copied");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "tests::a_chosen_command_copies_without_a_display_in_isolated_process",
            ])
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env_remove(super::BACKEND_ENV)
            .env("SSH_CONNECTION", "192.0.2.1 5 192.0.2.2 22")
            .env("XDG_RUNTIME_DIR", directory.path())
            .env("PATH", directory.path())
            .env(OUTPUT, &output);
        assert!(child.status().unwrap().success());
        assert!(!output.exists(), "copied without being chosen");
        child.env(super::BACKEND_ENV, super::COMMAND_BACKEND);
        assert!(child.status().unwrap().success());
        // An empty display: the real `wl-copy` would take a missing one for `wayland-0`.
        assert_eq!(std::fs::read_to_string(output).unwrap(), ",text");
    }

    #[test]
    fn read_selection_requires_matching_displays() {
        for (wayland, x11, expected) in [
            (false, false, vec![]),
            (true, false, vec!["wl-paste"]),
            (false, true, vec!["xclip", "xsel"]),
            (true, true, vec!["wl-paste", "xclip", "xsel"]),
        ] {
            let displays = super::ClipboardDisplays {
                wayland: wayland.then(|| "wayland-forwarded".into()),
                x11,
            };
            let selected: Vec<_> = super::read_commands("linux")
                .iter()
                .filter(|command| displays.supports("linux", command.program))
                .map(|command| command.program)
                .collect();
            assert_eq!(selected, expected);
            assert_eq!(
                displays.check_read_available("linux").is_ok(),
                wayland || x11
            );
            assert!(displays.supports("macos", "pbpaste"));
        }
    }

    #[test]
    fn read_fallback_stops_at_success_including_empty_output() {
        for text in ["", "clipboard text\n"] {
            let mut attempted = Vec::new();
            let result = super::read_with_commands(
                super::read_commands("linux").iter().copied(),
                |command| {
                    attempted.push(command.program);
                    if command.program == "wl-paste" {
                        Err(ClipboardError::CommandFailed {
                            program: command.program.into(),
                            message: "compositor unavailable".into(),
                        })
                    } else {
                        Ok(text.into())
                    }
                },
            )
            .unwrap();
            assert_eq!(result, text);
            assert_eq!(attempted, ["wl-paste", "xclip"]);
        }
    }

    #[test]
    fn read_errors_distinguish_unavailable_from_failed() {
        let unavailable = super::read_with_commands([], |_| unreachable!()).unwrap_err();
        assert_eq!(unavailable.kind(), super::ClipboardErrorKind::Unavailable);
        let failed =
            super::read_with_commands(super::read_commands("linux").iter().copied(), |command| {
                Err(ClipboardError::CommandFailed {
                    program: command.program.into(),
                    message: "connection refused".into(),
                })
            })
            .unwrap_err();
        assert_eq!(failed.kind(), super::ClipboardErrorKind::OperationalFailure);
        assert_eq!(
            ClipboardError::BackendFailed {
                backend: "native".into(),
                message: "connection refused".into(),
            }
            .kind(),
            super::ClipboardErrorKind::OperationalFailure
        );
    }

    #[cfg(all(target_os = "linux", not(feature = "simulator")))]
    fn check_read_child_result(expected: &std::ffi::OsStr) {
        let before = std::env::var_os("WAYLAND_DISPLAY");
        let result = super::read_text_command();
        if expected == "unavailable" {
            assert_eq!(
                result.unwrap_err().kind(),
                super::ClipboardErrorKind::Unavailable
            );
            assert_eq!(
                super::read_text().unwrap_err().kind(),
                super::ClipboardErrorKind::Unavailable
            );
            assert_eq!(
                super::read_payload(true).unwrap_err().kind(),
                super::ClipboardErrorKind::Unavailable
            );
        } else if expected == "failed" {
            assert_eq!(
                result.unwrap_err().kind(),
                super::ClipboardErrorKind::OperationalFailure
            );
        } else {
            assert_eq!(result.unwrap(), expected.to_str().unwrap());
        }
        assert_eq!(std::env::var_os("WAYLAND_DISPLAY"), before);
    }

    #[cfg(all(target_os = "linux", not(feature = "simulator")))]
    fn read_command_fixture() -> switchy_fs::standard::temp_dir::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        for program in ["wl-paste", "xclip", "xsel"] {
            let script = if program == "wl-paste" {
                "#!/bin/sh\n[ -z \"$BMUX_CLIPBOARD_READ_TEST_FAIL\" ] || exit 1\n[ -z \"$BMUX_CLIPBOARD_READ_TEST_EMPTY\" ] || exit 0\nprintf '%s' \"$WAYLAND_DISPLAY\"\n"
            } else if program == "xclip" {
                "#!/bin/sh\n[ \"$BMUX_CLIPBOARD_READ_TEST_FAIL\" != all ] || exit 1\nprintf '%s' \"$DISPLAY\"\n"
            } else {
                "#!/bin/sh\nexit 1\n"
            };
            let path = directory.path().join(program);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        directory
    }

    #[cfg(all(target_os = "linux", not(feature = "simulator")))]
    fn read_fixture_child(directory: &std::path::Path) -> std::process::Command {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "tests::read_display_environment_in_isolated_process",
            ])
            .env("PATH", directory)
            .env("XDG_RUNTIME_DIR", directory);
        for key in [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "SSH_CONNECTION",
            "SSH_CLIENT",
            "SSH_TTY",
            "BMUX_CLIPBOARD_READ_TEST_FAIL",
            "BMUX_CLIPBOARD_READ_TEST_EMPTY",
        ] {
            child.env_remove(key);
        }
        child
    }

    // Not in simulator builds: it runs real programs.
    #[cfg(all(target_os = "linux", not(feature = "simulator")))]
    #[test]
    fn read_display_environment_in_isolated_process() {
        use std::os::unix::net::UnixListener;

        const EXPECTED: &str = "BMUX_CLIPBOARD_READ_TEST_EXPECTED";
        if let Some(expected) = std::env::var_os(EXPECTED) {
            check_read_child_result(&expected);
            return;
        }
        let directory = read_command_fixture();
        // Runs the child with these variables set in order (a later one wins).
        let child_passes = |vars: &[(&str, &str)]| {
            let mut child = read_fixture_child(directory.path());
            for (key, value) in vars {
                child.env(key, value);
            }
            child.status().unwrap().success()
        };
        assert!(child_passes(&[(EXPECTED, "unavailable")]));
        let _socket = UnixListener::bind(
            bmux_socket_path::address(&directory.path().join("wayland-1")).unwrap(),
        )
        .unwrap();
        assert!(child_passes(&[(EXPECTED, "wayland-1")]));
        assert!(child_passes(&[
            (EXPECTED, "wayland-1"),
            ("BMUX_CLIPBOARD_READ_TEST_EMPTY", "1"),
            (EXPECTED, ""),
        ]));
        assert!(child_passes(&[
            ("WAYLAND_DISPLAY", ""),
            ("DISPLAY", ""),
            ("SSH_CONNECTION", "ssh"),
            (EXPECTED, "unavailable"),
        ]));
        for ssh in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
            assert!(child_passes(&[(ssh, "ssh"), (EXPECTED, "unavailable")]));
            assert!(child_passes(&[
                (ssh, "ssh"),
                ("DISPLAY", "localhost:10.0"),
                (EXPECTED, "localhost:10.0"),
            ]));
            assert!(child_passes(&[
                (ssh, "ssh"),
                ("WAYLAND_DISPLAY", "forwarded-wayland"),
                (EXPECTED, "forwarded-wayland"),
            ]));
        }
        assert!(child_passes(&[
            ("WAYLAND_DISPLAY", "broken"),
            ("DISPLAY", "localhost:10.0"),
            ("BMUX_CLIPBOARD_READ_TEST_FAIL", "wayland"),
            (EXPECTED, "localhost:10.0"),
        ]));
        assert!(child_passes(&[
            ("WAYLAND_DISPLAY", "broken"),
            ("DISPLAY", "localhost:10.0"),
            ("BMUX_CLIPBOARD_READ_TEST_FAIL", "all"),
            (EXPECTED, "failed"),
        ]));
        let _other_socket = UnixListener::bind(
            bmux_socket_path::address(&directory.path().join("wayland-2")).unwrap(),
        )
        .unwrap();
        assert!(child_passes(&[(EXPECTED, "unavailable")]));
    }

    #[test]
    fn detect_backend_prefers_wl_copy_on_linux() {
        let backend = detect_backend("linux", &mut |program| {
            matches!(program, "wl-copy" | "xclip")
        });
        assert_eq!(
            backend,
            Some(ClipboardCommand {
                program: "wl-copy",
                args: &[],
            })
        );
    }

    #[test]
    fn detect_backend_falls_back_to_xsel_on_linux() {
        let backend = detect_backend("linux", &mut |program| program == "xsel");
        assert_eq!(
            backend,
            Some(ClipboardCommand {
                program: "xsel",
                args: &["--clipboard", "--input"],
            })
        );
    }

    #[test]
    fn clipboard_new_errors_when_backend_missing() {
        let error = Clipboard::for_os("linux", |_| false).expect_err("backend should be missing");
        assert_eq!(
            error,
            ClipboardError::BackendUnavailable {
                os: "linux".to_string(),
            }
        );
    }

    #[test]
    fn percent_decode_file_url_path_decodes_escaped_bytes() {
        assert_eq!(
            percent_decode_file_url_path("/tmp/image%20one%23.png"),
            "/tmp/image one#.png"
        );
    }

    #[test]
    fn image_file_reference_text_preserves_current_path_rules() {
        assert_eq!(
            image_path_from_text(" file:///tmp/a%20b.png \n"),
            Some(PathBuf::from("/tmp/a b.png"))
        );
        assert_eq!(image_path_from_text("relative.png"), None);
        assert_eq!(image_path_from_text(""), None);
        let directory = switchy_fs::tempdir().unwrap();
        let file = directory.path().join("image.png");
        switchy_fs::sync::write(&file, b"fixture").unwrap();
        assert_eq!(image_path_from_text(file.to_str().unwrap()), Some(file));
        assert_eq!(
            image_path_from_text(directory.path().to_str().unwrap()),
            None
        );
    }

    #[test]
    fn native_rgba_png_conversion_preserves_pixels() {
        let pixels = vec![255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 0, 1, 2, 3, 255];
        let png = encode_native_image_png(&native::NativeImage {
            width: 2,
            height: 2,
            bytes: pixels.clone(),
        })
        .unwrap();
        let decoded = bmux_raster::decode(&png, 2, 2, CLIPBOARD_DECODE_LIMIT).unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 2));
        assert_eq!(decoded.rgba, pixels);
        assert!(
            encode_native_image_png(&native::NativeImage {
                width: 2,
                height: 2,
                bytes: vec![]
            })
            .is_err()
        );
    }

    #[test]
    fn file_reference_preserves_png_and_normalizes_rgb_without_alpha() {
        let dir = switchy_fs::tempdir().unwrap();
        let path = dir.path().join("clipboard.data");
        assert!(
            matches!(super::read_image_file_payload(&path), Err(ClipboardError::BackendFailed { backend, .. }) if backend == "file")
        );

        // The file-reference PNG fast path is a byte pass-through, not validation.
        let signature = b"\x89PNG\r\n\x1a\n";
        switchy_fs::sync::write(&path, signature).unwrap();
        assert!(
            matches!(super::read_image_file_payload(&path).unwrap(), Some(super::ClipboardPayload::ImagePng(bytes)) if bytes == signature)
        );

        // Single 24-bit BGR pixel with one row-padding byte in a Windows BMP.
        let mut bmp = [0_u8; 58];
        bmp[..2].copy_from_slice(b"BM");
        bmp[2] = 58;
        bmp[10] = 54;
        bmp[14] = 40;
        bmp[18] = 1;
        bmp[22] = 1;
        bmp[26] = 1;
        bmp[28] = 24;
        bmp[54..57].copy_from_slice(&[3, 2, 1]);
        switchy_fs::sync::write(&path, bmp).unwrap();
        let Some(super::ClipboardPayload::ImagePng(bytes)) =
            super::read_image_file_payload(&path).unwrap()
        else {
            panic!("expected BMP to PNG conversion");
        };
        assert_eq!(&bytes[24..26], &[8, 2], "expected RGB8 PNG");
        assert_eq!(
            bmux_raster::decode(&bytes, 1, 1, 1 << 20).unwrap().rgba,
            [1, 2, 3, 255]
        );

        // Same format and complete dimensions, but no pixel data. Never classify
        // a failed decode as an encode failure based on a successful header probe.
        switchy_fs::sync::write(&path, &bmp[..54]).unwrap();
        assert!(super::read_image_file_payload(&path).unwrap().is_none());
    }

    #[test]
    fn is_png_detects_png_magic() {
        assert!(is_png(b"\x89PNG\r\n\x1a\nrest"));
        assert!(!is_png(b"not png"));
    }
}
