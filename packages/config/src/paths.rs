//! Configuration paths for bmux
//!
//! This module handles cross-platform configuration directory resolution.

use std::path::PathBuf;

/// Generated docs metadata for path/environment overrides.
pub struct EnvOverrideDoc {
    /// Environment variable name.
    pub variable: &'static str,
    /// Config or runtime area affected by the override.
    pub scope: &'static str,
    /// Human-readable behavior summary.
    pub description: &'static str,
}

/// How many variables override `[rendering]`.
const RENDERING: usize = bmux_render_policy::ENVIRONMENT_VARIABLES.len();

/// The documentation of the rendering variable at `index`.
const fn rendering(index: usize) -> EnvOverrideDoc {
    let variable = &bmux_render_policy::ENVIRONMENT_VARIABLES[index];
    EnvOverrideDoc {
        variable: variable.name,
        scope: "rendering",
        description: variable.description,
    }
}

/// Names the directory of the user's shaders. bterm sets it for the bmux it starts, whose
/// configuration directory is not the user's.
pub const SHADERS_DIR_ENV: &str = "BMUX_SHADERS_DIR";

/// Path and runtime environment overrides recognized by bmux.
pub static ENV_OVERRIDE_DOCS: &[EnvOverrideDoc] = &[
    EnvOverrideDoc {
        variable: crate::BMUX_CONFIG_ENV,
        scope: "config",
        description: "Merges an additional config file after discovered config (lower precedence than --config).",
    },
    EnvOverrideDoc {
        variable: "BMUX_CONFIG_DIR",
        scope: "config",
        description: "Overrides the config directory root and disables fallback candidate chaining.",
    },
    EnvOverrideDoc {
        variable: "BMUX_RUNTIME_DIR",
        scope: "runtime",
        description: "Overrides the runtime root used for sockets and temp runtime artifacts.",
    },
    EnvOverrideDoc {
        variable: "BMUX_RUNTIME_NAME",
        scope: "runtime",
        description: "Selects the runtime instance name; non-default values use runtime subdirectories.",
    },
    EnvOverrideDoc {
        variable: "BMUX_DATA_DIR",
        scope: "data",
        description: "Overrides the persistent data directory (plugins and runtime identity files).",
    },
    EnvOverrideDoc {
        variable: "BMUX_STATE_DIR",
        scope: "state",
        description: "Overrides the persistent state directory (recordings, traces, and runtime layout state); when BMUX_LOG_DIR is unset, logs default to $BMUX_STATE_DIR/logs.",
    },
    EnvOverrideDoc {
        variable: "BMUX_LOG_DIR",
        scope: "logs",
        description: "Overrides the log directory used by bmux file logging.",
    },
    EnvOverrideDoc {
        variable: SHADERS_DIR_ENV,
        scope: "shaders",
        description: "Overrides the directory of the user's shaders for bterm windows. Defaults to <config_dir>/shaders.",
    },
    EnvOverrideDoc {
        variable: crate::RECORDINGS_DIR_OVERRIDE_ENV,
        scope: "recordings",
        description: "Overrides recording storage root for recording CLI/runtime resolution.",
    },
    EnvOverrideDoc {
        variable: bmux_slots::SLOT_NAME_ENV,
        scope: "slot",
        description: "Forces the active bmux slot. Overrides argv[0] parsing. When unset, the binary's basename (bmux-<slot>) is used.",
    },
    EnvOverrideDoc {
        variable: bmux_slots::SLOTS_MANIFEST_ENV,
        scope: "slot",
        description: "Path to the slot manifest (slots.toml). `-` means read from stdin. Defaults to <config_dir>/slots.toml.",
    },
    EnvOverrideDoc {
        variable: bmux_slots::SLOTS_ROOT_ENV,
        scope: "slot",
        description: "Root directory under which per-slot default dirs are materialized. Defaults to the platform data dir.",
    },
    EnvOverrideDoc {
        variable: bmux_slots::SLOTS_BIN_DIR_ENV,
        scope: "slot",
        description: "Directory containing the bmux-<slot> binaries. Defaults to ~/.local/bin.",
    },
    EnvOverrideDoc {
        variable: bmux_slots::NO_BASE_CONFIG_ENV,
        scope: "config",
        description: "When set to a truthy value, disables merging the shared ~/.config/bmux/base.toml layer for this invocation.",
    },
    EnvOverrideDoc {
        variable: bmux_slots::MANIFEST_READ_ONLY_PREFIXES_ENV,
        scope: "slot",
        description: "Colon-separated path prefixes that, when a manifest file lives under one of them, make write-side helpers refuse to modify the file.",
    },
    rendering(0),
    rendering(1),
    rendering(2),
    rendering(3),
    rendering(4),
    rendering(5),
    rendering(6),
    rendering(7),
    rendering(8),
    rendering(9),
];

// Every rendering variable is listed above.
const _: () = assert!(RENDERING == 10);

/// The variables a program needs from its caller also in an environment made for it, or it does
/// not run properly, or does not find the bmux server of the same directories.
///
/// On Windows, programs load system libraries and make temporary files by these, and the name
/// of the server's pipe has the user's in it ([`ConfigPaths::server_named_pipe`]). Elsewhere
/// there are none.
pub const SYSTEM_ENVIRONMENT: &[&str] = if cfg!(windows) {
    &["SystemRoot", "WINDIR", "TEMP", "TMP", "USER", "USERNAME"]
} else {
    &[]
};

/// Configuration paths for bmux
#[derive(Debug, Clone)]
pub struct ConfigPaths {
    /// Primary (canonical) configuration directory.
    ///
    /// On macOS this is `~/Library/Application Support/bmux`, on Linux
    /// `~/.config/bmux`, etc.  Used by [`ensure_dirs`] to create the
    /// directory structure and passed to plugins as the authoritative
    /// config root.
    pub config_dir: PathBuf,
    /// Ordered list of candidate config directories (primary first).
    ///
    /// File lookups probe each candidate in order and return the first
    /// hit, giving users a fallback chain (e.g. `~/.config/bmux` on
    /// macOS when the native location has no matching file).
    config_dir_candidates: Vec<PathBuf>,
    /// Runtime directory for sockets and temporary files
    pub runtime_dir: PathBuf,
    /// Exact resolved default path eligible for legacy permission migration.
    /// Explicit/custom roots are never inferred to be migration targets.
    managed_runtime_dir: Option<PathBuf>,
    /// Data directory for persistent data
    pub data_dir: PathBuf,
    /// State directory for persisted local state (recordings, layout, traces)
    pub state_dir: PathBuf,
}

impl ConfigPaths {
    /// Create a new `ConfigPaths` with explicit directories.
    ///
    /// The candidate chain defaults to `[config_dir]` (no fallback).
    /// Use [`Default::default`] to get the platform-aware fallback chain.
    #[must_use]
    pub fn new(
        config_dir: PathBuf,
        runtime_dir: PathBuf,
        data_dir: PathBuf,
        state_dir: PathBuf,
    ) -> Self {
        let config_dir_candidates = vec![config_dir.clone()];
        Self {
            config_dir,
            config_dir_candidates,
            runtime_dir,
            managed_runtime_dir: None,
            data_dir,
            state_dir,
        }
    }

    /// Resolve a relative path against the config directory candidate chain.
    ///
    /// Returns the first candidate where `candidate/relative` exists on disk,
    /// or `primary/relative` if none match (so callers always get a usable
    /// path for creation).
    #[must_use]
    pub fn resolve(&self, relative: impl AsRef<std::path::Path>) -> PathBuf {
        let relative = relative.as_ref();
        self.config_dir_candidates
            .iter()
            .map(|dir| dir.join(relative))
            .find(|p| switchy_fs::exists(p))
            .unwrap_or_else(|| self.config_dir.join(relative))
    }

    /// Get the config file path, resolved through the candidate chain.
    #[must_use]
    pub fn config_file(&self) -> PathBuf {
        self.resolve("bmux.toml")
    }

    /// Get the mutable state overlay config file path.
    #[must_use]
    pub fn state_config_file(&self) -> PathBuf {
        self.state_dir().join("config-overlay.toml")
    }

    /// Get the mutable TLS known gateways store path.
    #[must_use]
    pub fn known_gateways_file(&self) -> PathBuf {
        self.state_dir().join("known-gateways.toml")
    }

    /// Add a config directory candidate ahead of existing candidates.
    pub fn prepend_config_dir_candidate(&mut self, path: PathBuf) {
        self.config_dir_candidates
            .retain(|candidate| candidate != &path);
        self.config_dir_candidates.insert(0, path);
        if let Some(primary) = self.config_dir_candidates.first() {
            self.config_dir.clone_from(primary);
        }
    }

    /// Where the user keeps shaders for bterm windows.
    #[must_use]
    pub fn shaders_dir(&self) -> PathBuf {
        switchy_env::var_os(SHADERS_DIR_ENV)
            .filter(|directory| !directory.is_empty())
            .map_or_else(|| self.resolve("shaders"), PathBuf::from)
    }

    /// Get the plugins directory path
    #[must_use]
    pub fn plugins_dir(&self) -> PathBuf {
        self.data_dir.join("plugins")
    }

    /// Where plugins from repositories are installed.
    #[must_use]
    pub fn installed_plugins_dir(&self) -> PathBuf {
        self.data_dir.join("installed-plugins")
    }

    /// Get the sessions directory path
    #[must_use]
    pub fn sessions_dir(&self) -> PathBuf {
        self.runtime_dir.join("sessions")
    }

    /// Get the logs directory path
    #[must_use]
    pub fn logs_dir(&self) -> PathBuf {
        default_log_dir()
    }

    /// Get persisted state root directory path
    #[must_use]
    pub fn state_dir(&self) -> PathBuf {
        self.state_dir.clone()
    }

    /// Get persisted local runtime state file path
    #[must_use]
    pub fn runtime_layout_state_file(&self) -> PathBuf {
        self.state_dir().join("runtime").join("last-layout.json")
    }

    /// Get persisted per-pane scrollback-mode override file path.
    #[must_use]
    pub fn scrollback_mode_state_file(&self) -> PathBuf {
        self.state_dir()
            .join("runtime")
            .join("scrollback-modes.json")
    }

    /// Get persisted protocol trace file path
    #[must_use]
    pub fn protocol_trace_file(&self) -> PathBuf {
        self.state_dir().join("runtime").join("protocol-trace.json")
    }

    /// Get recordings root directory path
    #[must_use]
    pub fn recordings_dir(&self) -> PathBuf {
        switchy_fs::join(switchy_fs::join(self.state_dir(), "runtime"), "recordings")
    }

    /// Get hidden rolling-recording root directory path scoped to this runtime.
    ///
    /// The runtime scope prevents one runtime instance from deleting or
    /// truncating another runtime's rolling buffer.
    #[must_use]
    pub fn rolling_recordings_dir(&self) -> PathBuf {
        let scope = format!(
            "{:016x}",
            stable_fnv1a64(self.runtime_dir.to_string_lossy().as_bytes())
        );
        switchy_fs::join(switchy_fs::join(self.recordings_dir(), ".rolling"), scope)
    }

    /// Get persisted terminfo prompt state file path
    #[must_use]
    pub fn terminfo_prompt_state_file(&self) -> PathBuf {
        self.state_dir()
            .join("runtime")
            .join("terminfo-prompt-state.json")
    }

    /// Get persisted profile principal id file path.
    #[must_use]
    pub fn principal_id_file(&self) -> PathBuf {
        self.data_dir.join("runtime").join("principal-id")
    }

    /// Get the server socket path
    #[must_use]
    pub fn server_socket(&self) -> PathBuf {
        self.runtime_dir.join("server.sock")
    }

    /// Get the plugin-less local terminal socket path.
    ///
    /// No longer than [`Self::server_socket`]'s name, so wherever the server
    /// socket fits the platform's socket path limit, this one does too.
    #[must_use]
    pub fn local_terminal_socket(&self) -> PathBuf {
        self.runtime_dir.join("local.sock")
    }

    /// Get the server pid file path.
    #[must_use]
    pub fn server_pid_file(&self) -> PathBuf {
        self.runtime_dir.join("server.pid")
    }

    /// Get the server named pipe path for Windows transports.
    ///
    /// A process started with an environment of its own finds the same pipe only with the
    /// variables of [`SYSTEM_ENVIRONMENT`].
    ///
    /// The value is deterministic and user-scoped so multiple users on the same
    /// machine do not collide.
    #[must_use]
    pub fn server_named_pipe(&self) -> String {
        let user_raw = switchy_env::var("USER")
            .or_else(|_| switchy_env::var("USERNAME"))
            .unwrap_or_else(|_| "unknown".to_string());
        let user = sanitize_endpoint_component(&user_raw);
        let runtime_hash = stable_fnv1a64(self.runtime_dir.to_string_lossy().as_bytes());
        format!(r"\\.\pipe\bmux-{user}-{runtime_hash:016x}")
    }

    /// Return the candidate config directories in priority order.
    ///
    /// On macOS the candidates are the OS-native `~/Library/Application Support/bmux`
    /// followed by the XDG-style `~/.config/bmux`. On other platforms (where the
    /// native path *is* the XDG path) only one candidate is returned.
    /// When `BMUX_CONFIG_DIR` is set, returns only that single entry.
    #[must_use]
    pub fn config_dir_candidates(&self) -> &[PathBuf] {
        &self.config_dir_candidates
    }

    /// Local IPC keeps owner-private permissions and same-user authentication,
    /// but does not require the user's volume ancestors to be private.
    #[must_use]
    pub const fn local_ipc_policy() -> bmux_ipc::transport::UnixSecurityPolicy {
        bmux_ipc::transport::UnixSecurityPolicy {
            trusted_ancestors: cfg!(not(unix)),
            ..bmux_ipc::transport::UnixSecurityPolicy::strict()
        }
    }

    /// Prepare the resolved runtime directory before writing runtime artifacts.
    ///
    /// Default BMUX-owned paths may migrate safe legacy read/search permissions.
    /// Custom paths retain private-parent checks, and changing the public runtime path does not
    /// carry migration authority to the replacement path. Tightening permissions
    /// does not stop listeners or grant endpoint/lifetime-claim ownership.
    ///
    /// # Errors
    /// Returns an error for unsafe paths, modes, ownership, or filesystem errors.
    pub fn ensure_runtime_dir(&self) -> std::io::Result<()> {
        let migrate = self.managed_runtime_dir.as_ref() == Some(&self.runtime_dir);
        if Self::local_ipc_policy().prepare_private_directory(&self.runtime_dir, migrate)? {
            switchy_log::info!(path = %self.runtime_dir.display(), "migrated legacy runtime directory permissions to 0700");
        }
        Ok(())
    }

    /// Ensure all necessary directories exist
    ///
    /// # Errors
    ///
    /// Returns an error if any directory cannot be created.
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        switchy_fs::sync::create_dir_all(&self.config_dir)?;
        self.ensure_runtime_dir()?;
        switchy_fs::sync::create_dir_all(&self.data_dir)?;
        switchy_fs::sync::create_dir_all(self.state_dir())?;
        switchy_fs::sync::create_dir_all(self.recordings_dir())?;
        switchy_fs::sync::create_dir_all(self.plugins_dir())?;
        switchy_fs::sync::create_dir_all(self.sessions_dir())?;
        switchy_fs::sync::create_dir_all(self.logs_dir())?;
        Ok(())
    }
}

fn default_runtime_root(xdg_runtime_dir: Option<&std::ffi::OsStr>) -> PathBuf {
    #[cfg(unix)]
    {
        if let Some(path) = xdg_runtime_dir.filter(|path| !path.is_empty()) {
            return PathBuf::from(path).join("bmux");
        }
        // Do not use USER/UID environment variables as an identity boundary.
        let user = switchy_fs::sync::current_uid()
            .map_or_else(|_| "bmux".to_owned(), |uid| format!("bmux-{uid}"));
        switchy_env::temp_dir().join(user)
    }
    #[cfg(not(unix))]
    {
        let _ = xdg_runtime_dir;
        switchy_env::temp_dir().join("bmux")
    }
}

fn sanitize_endpoint_component(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            output.push(ch);
        } else {
            output.push('-');
        }
    }

    let trimmed = output.trim_matches('-');
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

fn default_state_dir() -> PathBuf {
    switchy_env::var_os("BMUX_STATE_DIR").map_or_else(usual_state_dir, PathBuf::from)
}

/// Where the user's own bmux keeps its state on this platform. `BMUX_STATE_DIR` says nothing about
/// that: in a pane it is the place of the pane's server.
#[must_use]
pub fn usual_state_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        switchy::fs::directories::home_dir().map_or_else(
            || PathBuf::from(".").join("bmux").join("state"),
            |home| {
                home.join("Library")
                    .join("Application Support")
                    .join("bmux")
                    .join("State")
            },
        )
    }

    #[cfg(target_os = "windows")]
    {
        switchy::fs::directories::data_local_dir().map_or_else(
            || PathBuf::from(".").join("bmux").join("state"),
            |base| base.join("bmux").join("State"),
        )
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        switchy_env::var_os("XDG_STATE_HOME").map_or_else(
            || {
                switchy::fs::directories::home_dir().map_or_else(
                    || PathBuf::from(".").join("bmux").join("state"),
                    |home| home.join(".local").join("state").join("bmux"),
                )
            },
            |base| PathBuf::from(base).join("bmux"),
        )
    }
}

fn default_log_dir() -> PathBuf {
    if let Some(path) = switchy_env::var_os("BMUX_LOG_DIR") {
        return PathBuf::from(path);
    }

    if let Some(path) = switchy_env::var_os("BMUX_STATE_DIR") {
        return PathBuf::from(path).join("logs");
    }

    #[cfg(target_os = "macos")]
    {
        switchy::fs::directories::home_dir().map_or_else(
            || PathBuf::from(".").join("bmux").join("logs"),
            |home| home.join("Library").join("Logs").join("bmux"),
        )
    }

    #[cfg(target_os = "windows")]
    {
        switchy::fs::directories::data_local_dir().map_or_else(
            || PathBuf::from(".").join("bmux").join("logs"),
            |base| base.join("bmux").join("Logs"),
        )
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        default_state_dir().join("logs")
    }
}

fn stable_fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Build the ordered list of candidate config directories.
///
/// The primary (OS-native) directory is always first. On macOS, the XDG-style
/// `~/.config/bmux` is appended as a fallback when it differs from the primary.
fn build_config_dir_candidates() -> Vec<PathBuf> {
    let primary = switchy::fs::directories::config_dir().map_or_else(
        || {
            switchy::fs::directories::home_dir().map_or_else(
                || PathBuf::from(".bmux"),
                |d| d.join(".config").join("bmux"),
            )
        },
        |d| d.join("bmux"),
    );

    #[cfg(target_os = "macos")]
    {
        let mut candidates = vec![primary];
        if let Some(home) = switchy::fs::directories::home_dir() {
            let xdg = home.join(".config").join("bmux");
            if candidates[0] != xdg {
                candidates.push(xdg);
            }
        }
        #[allow(clippy::needless_return)]
        return candidates;
    }

    #[cfg(not(target_os = "macos"))]
    vec![primary]
}

/// Resolve a config directory from an ordered list of candidates.
///
/// Returns the first candidate directory that exists on disk, or the first
/// candidate (the canonical/primary path) if none exist.
#[cfg(test)]
fn resolve_first_existing(candidates: &[PathBuf]) -> PathBuf {
    candidates
        .iter()
        .find(|p| switchy_fs::exists(p))
        .unwrap_or(&candidates[0])
        .clone()
}

impl ConfigPaths {
    /// Build paths from explicit overrides (no env var reads).
    ///
    /// Each `Option` parameter corresponds to an environment variable override.
    /// `None` means "use the platform default" (same as when the env var is unset).
    #[allow(clippy::too_many_lines)]
    pub fn from_overrides(
        runtime_name: &str,
        runtime_dir_override: Option<&std::ffi::OsStr>,
        config_dir_override: Option<&std::ffi::OsStr>,
        data_dir_override: Option<&std::ffi::OsStr>,
    ) -> Self {
        let config_dir_candidates = config_dir_override
            .map_or_else(build_config_dir_candidates, |p| vec![PathBuf::from(p)]);
        let config_dir = config_dir_candidates[0].clone();

        let data_dir = data_dir_override.map_or_else(
            || {
                switchy::fs::directories::data_dir().map_or_else(
                    || {
                        switchy::fs::directories::home_dir().map_or_else(
                            || PathBuf::from(".bmux"),
                            |d| d.join(".local").join("share").join("bmux"),
                        )
                    },
                    |d| d.join("bmux"),
                )
            },
            PathBuf::from,
        );

        let runtime_root = runtime_dir_override.map_or_else(
            || default_runtime_root(switchy_env::var_os("XDG_RUNTIME_DIR").as_deref()),
            PathBuf::from,
        );
        let runtime_dir = if runtime_name == "default" {
            runtime_root
        } else {
            runtime_root.join("runtimes").join(runtime_name)
        };

        let mut paths = Self::new(config_dir, runtime_dir, data_dir, default_state_dir());
        if runtime_dir_override.is_none() {
            paths.managed_runtime_dir = Some(paths.runtime_dir.clone());
        }
        paths.config_dir_candidates = config_dir_candidates;
        paths
    }

    /// Build `ConfigPaths` bound to a specific bmux slot.
    ///
    /// This is the slot-aware equivalent of [`ConfigPaths::default`]. When a
    /// slot is active (resolved via argv[0] parsing or `BMUX_SLOT_NAME`), call
    /// this to produce paths scoped to that slot.
    ///
    /// Per-directory `BMUX_*_DIR` env vars still take precedence as an escape
    /// hatch, so `BMUX_RUNTIME_DIR=/tmp/x` works from within a slot too.
    ///
    /// Legacy `BMUX_RUNTIME_NAME` is honored as a *sub-namespace* inside the
    /// slot's `runtime_dir` (preserving the pre-slots behavior where
    /// `--runtime foo` nested under `runtime_dir/runtimes/foo`).
    #[must_use]
    pub fn for_slot(slot: &bmux_slots::Slot) -> Self {
        // Env-level per-directory overrides still win.
        let runtime_root = switchy_env::var_os("BMUX_RUNTIME_DIR")
            .map_or_else(|| slot.runtime_dir.clone(), PathBuf::from);
        let runtime_name = switchy_env::var("BMUX_RUNTIME_NAME")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "default".to_string());
        let runtime_dir = if runtime_name == "default" {
            runtime_root
        } else {
            runtime_root.join("runtimes").join(&runtime_name)
        };

        let config_dir = switchy_env::var_os("BMUX_CONFIG_DIR")
            .map_or_else(|| slot.config_dir.clone(), PathBuf::from);

        let data_dir = switchy_env::var_os("BMUX_DATA_DIR")
            .map_or_else(|| slot.data_dir.clone(), PathBuf::from);

        let state_dir = switchy_env::var_os("BMUX_STATE_DIR")
            .map_or_else(|| slot.state_dir.clone(), PathBuf::from);

        let mut paths = Self::new(config_dir.clone(), runtime_dir, data_dir, state_dir);
        paths.config_dir_candidates = vec![config_dir];
        paths
    }
}

impl Default for ConfigPaths {
    fn default() -> Self {
        let runtime_name = switchy_env::var("BMUX_RUNTIME_NAME")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "default".to_string());

        Self::from_overrides(
            &runtime_name,
            switchy_env::var_os("BMUX_RUNTIME_DIR").as_deref(),
            switchy_env::var_os("BMUX_CONFIG_DIR").as_deref(),
            switchy_env::var_os("BMUX_DATA_DIR").as_deref(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigPaths, resolve_first_existing, stable_fnv1a64};
    use crate::test_environment::{EnvVarGuard, env_lock};
    use std::path::PathBuf;

    /// Build a `ConfigPaths` with a custom candidate chain for testing.
    fn paths_with_candidates(candidates: Vec<PathBuf>) -> ConfigPaths {
        let mut paths = ConfigPaths::new(
            candidates[0].clone(),
            PathBuf::from("/runtime"),
            PathBuf::from("/data"),
            PathBuf::from("/state"),
        );
        paths.config_dir_candidates = candidates;
        paths
    }

    #[cfg(unix)]
    #[test]
    fn runtime_default_is_user_scoped_and_xdg_is_unchanged() {
        #[cfg(feature = "simulator")]
        let uid = switchy_fs::sync::current_uid().unwrap();
        // SAFETY: geteuid has no preconditions.
        #[cfg(not(feature = "simulator"))]
        let uid = unsafe { libc::geteuid() };
        assert_eq!(
            super::default_runtime_root(None),
            switchy_env::temp_dir().join(format!("bmux-{uid}"))
        );
        assert_eq!(
            super::default_runtime_root(Some(std::ffi::OsStr::new("/run/user/123"))),
            PathBuf::from("/run/user/123/bmux")
        );
        assert_eq!(
            super::default_runtime_root(Some(std::ffi::OsStr::new(""))),
            super::default_runtime_root(None)
        );
    }

    #[cfg(unix)]
    #[test]
    fn runtime_creation_and_managed_legacy_migration() {
        let root = switchy_env::temp_dir().join(format!(
            "bmux-config-runtime-mode-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let runtime = root.join("runtime");
        let mut paths = ConfigPaths::new(root.clone(), runtime.clone(), root.clone(), root.clone());
        paths.ensure_runtime_dir().unwrap();
        assert_eq!(
            switchy_fs::sync::metadata(&runtime)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        switchy_fs::sync::set_permissions(&runtime, switchy_fs::Permissions::from_mode(0o755))
            .unwrap();
        assert!(
            paths.ensure_runtime_dir().is_err(),
            "custom roots must not migrate"
        );
        assert_eq!(
            switchy_fs::sync::metadata(&runtime)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        paths.managed_runtime_dir = Some(runtime.clone());
        switchy_fs::sync::write(runtime.join("retained-state"), b"unchanged").unwrap();
        paths.ensure_runtime_dir().unwrap();
        paths.ensure_runtime_dir().unwrap();
        assert_eq!(
            switchy_fs::sync::metadata(&runtime)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            switchy_fs::sync::read(runtime.join("retained-state")).unwrap(),
            b"unchanged"
        );
        let replacement = root.join("replacement");
        paths.runtime_dir = replacement.clone();
        paths.ensure_runtime_dir().unwrap();
        switchy_fs::sync::set_permissions(&replacement, switchy_fs::Permissions::from_mode(0o755))
            .unwrap();
        assert!(
            paths.ensure_runtime_dir().is_err(),
            "public path mutation cannot transfer migration authority"
        );
        switchy_fs::sync::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn local_runtime_preparation_preserves_shared_ancestor_and_private_child() {
        let root = switchy_env::temp_dir().join(format!(
            "bmux-shared-runtime-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        switchy_fs::sync::create_dir_all(&root).unwrap();
        switchy_fs::sync::set_permissions(&root, switchy_fs::Permissions::from_mode(0o777))
            .unwrap();
        let runtime = root.join("runtime");
        let mut paths = ConfigPaths::new(root.clone(), runtime.clone(), root.clone(), root.clone());
        paths.ensure_runtime_dir().unwrap();
        switchy_fs::sync::set_permissions(&runtime, switchy_fs::Permissions::from_mode(0o755))
            .unwrap();
        paths.managed_runtime_dir = Some(runtime.clone());
        paths.ensure_runtime_dir().unwrap();
        assert_eq!(
            switchy_fs::sync::metadata(&runtime)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            switchy_fs::sync::metadata(&root)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o777
        );
        assert!(!ConfigPaths::local_ipc_policy().trusted_ancestors);
        assert_eq!(
            ConfigPaths::local_ipc_policy().peer,
            bmux_ipc::transport::IdentityPolicy::EffectiveUser
        );
        switchy_fs::sync::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_default_runtime_resolution_selects_migration() {
        let default = ConfigPaths::from_overrides("default", None, None, None);
        assert_eq!(
            default.managed_runtime_dir.as_ref(),
            Some(&default.runtime_dir)
        );
        let named = ConfigPaths::from_overrides("test", None, None, None);
        assert_eq!(named.managed_runtime_dir.as_ref(), Some(&named.runtime_dir));
        let explicit = ConfigPaths::from_overrides(
            "default",
            Some(default.runtime_dir.as_os_str()),
            None,
            None,
        );
        assert!(explicit.managed_runtime_dir.is_none());
    }

    #[test]
    fn server_socket_uses_runtime_dir() {
        let paths = ConfigPaths::new(
            PathBuf::from("/config"),
            PathBuf::from("/runtime"),
            PathBuf::from("/data"),
            PathBuf::from("/state"),
        );
        assert_eq!(paths.server_socket(), PathBuf::from("/runtime/server.sock"));
    }

    #[test]
    fn server_pid_file_uses_runtime_dir() {
        let paths = ConfigPaths::new(
            PathBuf::from("/config"),
            PathBuf::from("/runtime"),
            PathBuf::from("/data"),
            PathBuf::from("/state"),
        );
        assert_eq!(
            paths.server_pid_file(),
            PathBuf::from("/runtime/server.pid")
        );
    }

    #[test]
    fn server_named_pipe_is_stable_for_same_runtime() {
        let paths = ConfigPaths::new(
            PathBuf::from("/config"),
            PathBuf::from("/runtime/path"),
            PathBuf::from("/data"),
            PathBuf::from("/state"),
        );
        assert_eq!(paths.server_named_pipe(), paths.server_named_pipe());
    }

    #[test]
    fn server_named_pipe_changes_with_runtime_dir() {
        let a = ConfigPaths::new(
            PathBuf::from("/config"),
            PathBuf::from("/runtime/a"),
            PathBuf::from("/data"),
            PathBuf::from("/state"),
        );
        let b = ConfigPaths::new(
            PathBuf::from("/config"),
            PathBuf::from("/runtime/b"),
            PathBuf::from("/data"),
            PathBuf::from("/state"),
        );
        assert_ne!(a.server_named_pipe(), b.server_named_pipe());
    }

    #[cfg(windows)]
    #[test]
    fn server_named_pipe_uses_windows_pipe_prefix() {
        let paths = ConfigPaths::new(
            PathBuf::from("C:/config"),
            PathBuf::from("C:/runtime"),
            PathBuf::from("C:/data"),
            PathBuf::from("C:/state"),
        );
        assert!(paths.server_named_pipe().starts_with(r"\\.\pipe\"));
    }

    #[cfg(unix)]
    #[test]
    fn server_socket_file_name_is_server_sock() {
        let paths = ConfigPaths::new(
            PathBuf::from("/config"),
            PathBuf::from("/runtime"),
            PathBuf::from("/data"),
            PathBuf::from("/state"),
        );
        assert!(paths.server_socket().ends_with("server.sock"));
    }

    #[test]
    fn runtime_sockets_are_no_longer_than_the_server_socket() {
        let paths = ConfigPaths::new(
            PathBuf::from("/config"),
            PathBuf::from("/runtime"),
            PathBuf::from("/data"),
            PathBuf::from("/state"),
        );
        let limit = paths.server_socket().as_os_str().len();
        let local = paths.local_terminal_socket();
        assert!(local.starts_with(&paths.runtime_dir));
        assert!(local.as_os_str().len() <= limit, "{}", local.display());
    }

    #[test]
    fn hash_fnv1a_known_vector() {
        assert_eq!(stable_fnv1a64(b"bmux"), 0xbb09_969b_bc2c_17fd);
    }

    // -- resolve_first_existing (the old directory-level helper, kept for unit coverage) --

    #[test]
    fn resolve_first_existing_returns_primary_when_none_exist() {
        let tmp = switchy_env::temp_dir().join("bmux_test_resolve_first_existing");
        let _ = switchy_fs::sync::remove_dir_all(&tmp);
        let primary = tmp.join("primary");
        let fallback = tmp.join("fallback");

        let result = resolve_first_existing(&[primary.clone(), fallback]);
        assert_eq!(result, primary);

        let _ = switchy_fs::sync::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_first_existing_returns_fallback_when_primary_absent() {
        let tmp = switchy_env::temp_dir().join("bmux_test_resolve_fallback");
        let _ = switchy_fs::sync::remove_dir_all(&tmp);
        let primary = tmp.join("primary");
        let fallback = tmp.join("fallback");

        switchy_fs::sync::create_dir_all(&fallback).unwrap();
        let result = resolve_first_existing(&[primary, fallback.clone()]);
        assert_eq!(result, fallback);

        let _ = switchy_fs::sync::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_first_existing_prefers_primary_when_both_exist() {
        let tmp = switchy_env::temp_dir().join("bmux_test_resolve_both");
        let _ = switchy_fs::sync::remove_dir_all(&tmp);
        let primary = tmp.join("primary");
        let fallback = tmp.join("fallback");

        switchy_fs::sync::create_dir_all(&primary).unwrap();
        switchy_fs::sync::create_dir_all(&fallback).unwrap();
        let result = resolve_first_existing(&[primary.clone(), fallback]);
        assert_eq!(result, primary);

        let _ = switchy_fs::sync::remove_dir_all(&tmp);
    }

    // -- ConfigPaths::resolve (file-level candidate chain) --

    #[test]
    fn resolve_returns_primary_path_when_no_candidate_has_file() {
        let tmp = switchy_env::temp_dir().join("bmux_test_resolve_none");
        let _ = switchy_fs::sync::remove_dir_all(&tmp);
        let primary = tmp.join("primary");
        let fallback = tmp.join("fallback");

        switchy_fs::sync::create_dir_all(&primary).unwrap();
        switchy_fs::sync::create_dir_all(&fallback).unwrap();

        let paths = paths_with_candidates(vec![primary.clone(), fallback]);
        assert_eq!(paths.resolve("bmux.toml"), primary.join("bmux.toml"));

        let _ = switchy_fs::sync::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_finds_file_in_fallback_when_primary_lacks_it() {
        let tmp = switchy_env::temp_dir().join("bmux_test_resolve_fallback_file");
        let _ = switchy_fs::sync::remove_dir_all(&tmp);
        let primary = tmp.join("primary");
        let fallback = tmp.join("fallback");

        switchy_fs::sync::create_dir_all(&primary).unwrap();
        switchy_fs::sync::create_dir_all(&fallback).unwrap();
        switchy_fs::sync::write(fallback.join("bmux.toml"), "# fallback").unwrap();

        let paths = paths_with_candidates(vec![primary, fallback.clone()]);
        assert_eq!(paths.resolve("bmux.toml"), fallback.join("bmux.toml"));

        let _ = switchy_fs::sync::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_prefers_primary_when_both_have_file() {
        let tmp = switchy_env::temp_dir().join("bmux_test_resolve_primary_file");
        let _ = switchy_fs::sync::remove_dir_all(&tmp);
        let primary = tmp.join("primary");
        let fallback = tmp.join("fallback");

        switchy_fs::sync::create_dir_all(&primary).unwrap();
        switchy_fs::sync::create_dir_all(&fallback).unwrap();
        switchy_fs::sync::write(primary.join("bmux.toml"), "# primary").unwrap();
        switchy_fs::sync::write(fallback.join("bmux.toml"), "# fallback").unwrap();

        let paths = paths_with_candidates(vec![primary.clone(), fallback]);
        assert_eq!(paths.resolve("bmux.toml"), primary.join("bmux.toml"));

        let _ = switchy_fs::sync::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_works_for_nested_paths() {
        let tmp = switchy_env::temp_dir().join("bmux_test_resolve_nested");
        let _ = switchy_fs::sync::remove_dir_all(&tmp);
        let primary = tmp.join("primary");
        let fallback = tmp.join("fallback");

        switchy_fs::sync::create_dir_all(primary.join("profiles")).unwrap();
        switchy_fs::sync::create_dir_all(fallback.join("profiles")).unwrap();
        switchy_fs::sync::write(fallback.join("profiles").join("dev.toml"), "name='dev'").unwrap();

        let paths = paths_with_candidates(vec![primary.clone(), fallback.clone()]);
        assert_eq!(
            paths.resolve("profiles/dev.toml"),
            fallback.join("profiles").join("dev.toml")
        );

        // Now also create in primary; primary should win.
        switchy_fs::sync::write(primary.join("profiles").join("dev.toml"), "name='dev'").unwrap();
        assert_eq!(
            paths.resolve("profiles/dev.toml"),
            primary.join("profiles").join("dev.toml")
        );

        let _ = switchy_fs::sync::remove_dir_all(&tmp);
    }

    #[test]
    fn config_file_uses_resolve() {
        let tmp = switchy_env::temp_dir().join("bmux_test_config_file_resolve");
        let _ = switchy_fs::sync::remove_dir_all(&tmp);
        let primary = tmp.join("primary");
        let fallback = tmp.join("fallback");

        switchy_fs::sync::create_dir_all(&primary).unwrap();
        switchy_fs::sync::create_dir_all(&fallback).unwrap();
        switchy_fs::sync::write(fallback.join("bmux.toml"), "# config").unwrap();

        let paths = paths_with_candidates(vec![primary, fallback.clone()]);
        assert_eq!(paths.config_file(), fallback.join("bmux.toml"));

        let _ = switchy_fs::sync::remove_dir_all(&tmp);
    }

    #[test]
    fn config_dir_candidates_returns_at_least_one() {
        let paths = ConfigPaths::default();
        assert!(
            !paths.config_dir_candidates().is_empty(),
            "config_dir_candidates must return at least one path"
        );
    }

    #[test]
    fn default_runtime_name_uses_root_runtime_dir() {
        let paths = ConfigPaths::from_overrides(
            "default",
            Some(std::ffi::OsStr::new("/tmp/bmux-runtime-root")),
            None,
            None,
        );
        assert_eq!(paths.runtime_dir, PathBuf::from("/tmp/bmux-runtime-root"));
    }

    #[test]
    fn named_runtime_name_uses_namespaced_runtime_dir() {
        let paths = ConfigPaths::from_overrides(
            "dev",
            Some(std::ffi::OsStr::new("/tmp/bmux-runtime-root")),
            None,
            None,
        );
        assert_eq!(
            paths.runtime_dir,
            PathBuf::from("/tmp/bmux-runtime-root")
                .join("runtimes")
                .join("dev")
        );
    }

    #[test]
    fn missing_runtime_name_defaults_to_default_runtime() {
        let paths = ConfigPaths::from_overrides(
            "default",
            Some(std::ffi::OsStr::new("/tmp/bmux-runtime-root")),
            None,
            None,
        );
        assert_eq!(paths.runtime_dir, PathBuf::from("/tmp/bmux-runtime-root"));
    }

    #[test]
    fn rolling_recordings_dir_is_deterministic_for_same_runtime() {
        let state_dir = PathBuf::from("/tmp/bmux-state-root");
        let first = ConfigPaths::new(
            PathBuf::from("/tmp/bmux-config-a"),
            PathBuf::from("/tmp/bmux-runtime-a"),
            PathBuf::from("/tmp/bmux-data-a"),
            state_dir.clone(),
        );
        let second = ConfigPaths::new(
            PathBuf::from("/tmp/bmux-config-b"),
            PathBuf::from("/tmp/bmux-runtime-a"),
            PathBuf::from("/tmp/bmux-data-b"),
            state_dir,
        );
        assert_eq!(
            first.rolling_recordings_dir(),
            second.rolling_recordings_dir()
        );
    }

    #[test]
    fn rolling_recordings_dir_is_isolated_across_runtime_dirs() {
        let state_dir = PathBuf::from("/tmp/bmux-state-root");
        let left = ConfigPaths::new(
            PathBuf::from("/tmp/bmux-config-a"),
            PathBuf::from("/tmp/bmux-runtime-a"),
            PathBuf::from("/tmp/bmux-data-a"),
            state_dir.clone(),
        );
        let right = ConfigPaths::new(
            PathBuf::from("/tmp/bmux-config-b"),
            PathBuf::from("/tmp/bmux-runtime-b"),
            PathBuf::from("/tmp/bmux-data-b"),
            state_dir,
        );
        assert_ne!(
            left.rolling_recordings_dir(),
            right.rolling_recordings_dir()
        );
    }

    #[test]
    fn logs_dir_defaults_to_state_dir_override_when_log_override_is_unset() {
        let _env_lock = env_lock().lock().expect("env lock should be available");
        let _state_guard = EnvVarGuard::set("BMUX_STATE_DIR", "/tmp/bmux-state-override");
        let _log_guard = EnvVarGuard::unset("BMUX_LOG_DIR");

        let paths = ConfigPaths::new(
            PathBuf::from("/tmp/bmux-config"),
            PathBuf::from("/tmp/bmux-runtime"),
            PathBuf::from("/tmp/bmux-data"),
            PathBuf::from("/tmp/bmux-state"),
        );
        assert_eq!(
            paths.logs_dir(),
            PathBuf::from("/tmp/bmux-state-override/logs")
        );
    }

    #[test]
    fn logs_dir_prefers_explicit_log_dir_override_over_state_dir_override() {
        let _env_lock = env_lock().lock().expect("env lock should be available");
        let _state_guard = EnvVarGuard::set("BMUX_STATE_DIR", "/tmp/bmux-state-override");
        let _log_guard = EnvVarGuard::set("BMUX_LOG_DIR", "/tmp/bmux-log-override");

        let paths = ConfigPaths::new(
            PathBuf::from("/tmp/bmux-config"),
            PathBuf::from("/tmp/bmux-runtime"),
            PathBuf::from("/tmp/bmux-data"),
            PathBuf::from("/tmp/bmux-state"),
        );
        assert_eq!(paths.logs_dir(), PathBuf::from("/tmp/bmux-log-override"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn config_dir_candidates_includes_xdg_fallback_on_macos() {
        let check = || {
            let paths = ConfigPaths::default();
            let candidates = paths.config_dir_candidates();
            assert!(
                candidates.len() >= 2,
                "macOS should have at least 2 candidates (native + XDG), got {candidates:?}"
            );
            let xdg = switchy::fs::directories::home_dir()
                .unwrap()
                .join(".config")
                .join("bmux");
            assert!(
                candidates.contains(&xdg),
                "candidates should include XDG path {xdg:?}, got {candidates:?}"
            );
        };
        #[cfg(not(feature = "simulator"))]
        check();
        // The user of simulated files has the directories they are made with, or none.
        #[cfg(feature = "simulator")]
        {
            use switchy_fs::{directories::DirectoryLocations, simulator};
            let home = PathBuf::from("/Users/me");
            let files = simulator::Filesystem::with_directory_locations(DirectoryLocations {
                config: Some(home.join("Library/Application Support")),
                home: Some(home),
                ..DirectoryLocations::default()
            });
            simulator::with_filesystem(&std::sync::Arc::new(files), check);
        }
    }

    #[test]
    fn for_slot_uses_slot_paths_when_no_env_overrides() {
        let _env_lock = env_lock().lock().expect("env lock should be available");
        let _c = EnvVarGuard::unset("BMUX_CONFIG_DIR");
        let _r = EnvVarGuard::unset("BMUX_RUNTIME_DIR");
        let _n = EnvVarGuard::unset("BMUX_RUNTIME_NAME");
        let _d = EnvVarGuard::unset("BMUX_DATA_DIR");
        let _s = EnvVarGuard::unset("BMUX_STATE_DIR");

        let slot = bmux_slots::Slot {
            name: "dev".into(),
            binary: PathBuf::from("/bin/bmux-dev"),
            inherit_base: true,
            config_dir: PathBuf::from("/cfg/dev"),
            runtime_dir: PathBuf::from("/rt/dev"),
            data_dir: PathBuf::from("/data/dev"),
            state_dir: PathBuf::from("/state/dev"),
            log_dir: PathBuf::from("/state/dev/logs"),
        };
        let paths = ConfigPaths::for_slot(&slot);
        assert_eq!(paths.config_dir, PathBuf::from("/cfg/dev"));
        assert_eq!(paths.runtime_dir, PathBuf::from("/rt/dev"));
        assert_eq!(paths.data_dir, PathBuf::from("/data/dev"));
        assert_eq!(paths.state_dir, PathBuf::from("/state/dev"));
    }

    #[test]
    fn for_slot_honors_env_dir_overrides() {
        let _env_lock = env_lock().lock().expect("env lock should be available");
        let _c = EnvVarGuard::set("BMUX_CONFIG_DIR", "/override/cfg");
        let _r = EnvVarGuard::set("BMUX_RUNTIME_DIR", "/override/rt");
        let _d = EnvVarGuard::set("BMUX_DATA_DIR", "/override/data");
        let _s = EnvVarGuard::set("BMUX_STATE_DIR", "/override/state");
        let _n = EnvVarGuard::unset("BMUX_RUNTIME_NAME");

        let slot = bmux_slots::Slot {
            name: "dev".into(),
            binary: PathBuf::from("/bin/bmux-dev"),
            inherit_base: true,
            config_dir: PathBuf::from("/cfg/dev"),
            runtime_dir: PathBuf::from("/rt/dev"),
            data_dir: PathBuf::from("/data/dev"),
            state_dir: PathBuf::from("/state/dev"),
            log_dir: PathBuf::from("/state/dev/logs"),
        };
        let paths = ConfigPaths::for_slot(&slot);
        assert_eq!(paths.config_dir, PathBuf::from("/override/cfg"));
        assert_eq!(paths.runtime_dir, PathBuf::from("/override/rt"));
        assert_eq!(paths.data_dir, PathBuf::from("/override/data"));
        assert_eq!(paths.state_dir, PathBuf::from("/override/state"));
    }

    #[test]
    fn for_slot_namespaces_under_runtime_name() {
        let _env_lock = env_lock().lock().expect("env lock should be available");
        let _c = EnvVarGuard::unset("BMUX_CONFIG_DIR");
        let _r = EnvVarGuard::unset("BMUX_RUNTIME_DIR");
        let _n = EnvVarGuard::set("BMUX_RUNTIME_NAME", "alt");
        let _d = EnvVarGuard::unset("BMUX_DATA_DIR");
        let _s = EnvVarGuard::unset("BMUX_STATE_DIR");

        let slot = bmux_slots::Slot {
            name: "dev".into(),
            binary: PathBuf::from("/bin/bmux-dev"),
            inherit_base: true,
            config_dir: PathBuf::from("/cfg/dev"),
            runtime_dir: PathBuf::from("/rt/dev"),
            data_dir: PathBuf::from("/data/dev"),
            state_dir: PathBuf::from("/state/dev"),
            log_dir: PathBuf::from("/state/dev/logs"),
        };
        let paths = ConfigPaths::for_slot(&slot);
        assert_eq!(
            paths.runtime_dir,
            PathBuf::from("/rt/dev").join("runtimes").join("alt")
        );
    }
}
