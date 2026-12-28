//! In-server ownership of each pane's terminal session.
//!
//! The pane's program is spawned directly on the PTY and becomes the leader of
//! its own session (Unix) or the only member of its own kill-on-close Job Object
//! (Windows). [`SessionControl`] holds that authority for the pane's lifetime:
//! cooperative and forced stops, the post-exit sweep, and release.
//!
//! On Unix each live session also leaves a crash record in
//! `<runtime_dir>/pane-sessions/`. If the server dies without releasing a
//! session (SIGKILL, OOM), the next activation for the same runtime sweeps the
//! recorded sessions before admitting new panes; see [`recover`].
use std::path::{Path, PathBuf};
use switchy_thread::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use switchy_thread::sync::{Arc, Mutex};

use super::durable_capture::{DEFAULT_LIMIT_BYTES, MAX_LIMIT_BYTES, MIN_LIMIT_BYTES};
use crate::platform::session as backend;

pub(super) use backend::Preparation;

/// Directory name for crash records inside the runtime directory.
const RECORDS: &str = "pane-sessions";

/// One activation's session settings and crash-record root.
#[derive(Debug)]
pub(crate) struct SessionAuthority {
    records: Mutex<Option<PathBuf>>,
    /// Who this activation's records name as their server; see [`recover`].
    owner: backend::Owner,
    sweep_on_exit: AtomicBool,
    /// Raw output bytes each execution's capture keeps.
    capture_limit_bytes: AtomicU64,
    /// Shared with each session's control (see [`Self::abandon`]).
    abandoned: Arc<AtomicBool>,
}

impl Default for SessionAuthority {
    fn default() -> Self {
        Self {
            records: Mutex::new(None),
            owner: backend::Owner::new(),
            sweep_on_exit: AtomicBool::new(true),
            capture_limit_bytes: AtomicU64::new(DEFAULT_LIMIT_BYTES),
            abandoned: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl SessionAuthority {
    /// Whether ordinary panes sweep leftover jobs after their shell exits.
    /// Program executions always sweep.
    pub(crate) fn sweep_on_exit(&self) -> bool {
        self.sweep_on_exit.load(Ordering::SeqCst)
    }

    /// Raw output bytes a new execution's capture keeps.
    pub(crate) fn capture_limit_bytes(&self) -> u64 {
        self.capture_limit_bytes.load(Ordering::SeqCst)
    }

    fn records(&self) -> Option<PathBuf> {
        self.records.lock().ok().and_then(|root| root.clone())
    }

    /// Record sessions under `records`, after sweeping those a predecessor recorded there.
    pub(crate) fn install_records(&self, records: PathBuf) {
        recover(&records);
        if let Ok(mut root) = self.records.lock() {
            *root = Some(records);
        }
    }

    /// Set whether ordinary panes sweep leftover jobs after their shell exits (as the
    /// `execution.sweep_on_exit` setting does).
    #[cfg(feature = "simulator")]
    pub(crate) fn set_sweep_on_exit(&self, sweep: bool) {
        self.sweep_on_exit.store(sweep, Ordering::SeqCst);
    }

    /// From now on, act as a server that died: stop, inspect, release and forget nothing, so
    /// what the sessions' processes and records do next is what a crash leaves (the operating
    /// system still closes handles, so a Windows job's kill-on-close still ends its processes).
    #[cfg(feature = "simulator")]
    pub(crate) fn abandon(&self) {
        self.abandoned.store(true, Ordering::SeqCst);
        // A dead server's records name no running server any more.
        self.owner.end();
    }
}

/// Plugin settings under `[plugins.settings."bmux.pane_runtime".execution]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ExecutionSettings {
    pub(crate) sweep_on_exit: bool,
    pub(crate) capture_limit_bytes: u64,
}

impl Default for ExecutionSettings {
    fn default() -> Self {
        Self {
            sweep_on_exit: true,
            capture_limit_bytes: DEFAULT_LIMIT_BYTES,
        }
    }
}

impl ExecutionSettings {
    /// Parse the `execution` table of the plugin's settings.
    ///
    /// # Errors
    /// Unknown keys or values of the wrong type.
    pub(crate) fn parse(settings: Option<&bmux_toml::Value>) -> Result<Self, String> {
        let mut parsed = Self::default();
        let Some(table) = settings.and_then(|settings| settings.get("execution")) else {
            return Ok(parsed);
        };
        let table = table
            .as_table()
            .ok_or("pane runtime `execution` settings must be a table")?;
        for (key, value) in table {
            match key.as_str() {
                "sweep_on_exit" => {
                    parsed.sweep_on_exit = value
                        .as_bool()
                        .ok_or("pane runtime `execution.sweep_on_exit` must be a boolean")?;
                }
                "capture_limit_bytes" => {
                    parsed.capture_limit_bytes = value
                        .as_integer()
                        .and_then(|bytes| u64::try_from(bytes).ok())
                        .filter(|bytes| (MIN_LIMIT_BYTES..=MAX_LIMIT_BYTES).contains(bytes))
                        .ok_or_else(|| {
                            format!(
                                "pane runtime `execution.capture_limit_bytes` must be an integer \
                                 from {MIN_LIMIT_BYTES} to {MAX_LIMIT_BYTES}"
                            )
                        })?;
                }
                other => {
                    return Err(format!(
                        "unknown pane runtime `execution` setting `{other}`"
                    ));
                }
            }
        }
        Ok(parsed)
    }
}

/// Install this activation's settings, then sweep sessions left by a crashed
/// predecessor of the same runtime before any pane is admitted.
pub(crate) fn activate(
    host: &crate::runtime::PaneRuntimeHost,
    context: &bmux_plugin_sdk::NativeLifecycleContext,
    settings: ExecutionSettings,
) {
    let authority = host.sessions();
    authority
        .sweep_on_exit
        .store(settings.sweep_on_exit, Ordering::SeqCst);
    authority
        .capture_limit_bytes
        .store(settings.capture_limit_bytes, Ordering::SeqCst);
    let runtime_dir = Path::new(&context.connection.runtime_dir);
    if switchy_fs::is_absolute(runtime_dir) {
        authority.install_records(runtime_dir.join(RECORDS));
        remove_legacy_supervisor_state(runtime_dir, Path::new(&context.connection.state_dir));
    }
}

/// End every member of the session `leader` started that could not be adopted (its leader
/// exited first), before the leader is reaped; see the backends' `sweep_unadopted`.
pub(crate) fn sweep_unadopted(leader: u32) -> std::io::Result<()> {
    backend::sweep_unadopted(leader)
}

/// How often recovery tries one record before keeping it for a later activation.
const RECOVERY_ATTEMPTS: usize = 3;

/// Sweep every session a server that is gone recorded, then delete its record. Records of a
/// server still running (this activation may be a command run beside it) are left alone.
pub(crate) fn recover(records: &Path) {
    let Ok(entries) = crate::dir_order::read_dir_sorted(records) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            // Interrupted atomic-commit staging files.
            let _ = switchy_fs::sync::remove_file(&path);
            continue;
        }
        // A failed read (a transient I/O error) would leave the gone server's session running
        // until some later activation recovers it: try the record again a few times first.
        let mut recovery = backend::recover_record(&path);
        for _ in 1..RECOVERY_ATTEMPTS {
            if recovery.is_ok() {
                break;
            }
            recovery = backend::recover_record(&path);
        }
        match recovery {
            Ok(crate::platform::RecordRecovery::Swept) => {
                let _ = switchy_fs::sync::remove_file(&path);
            }
            Ok(crate::platform::RecordRecovery::Owned) => {}
            Err(error) => {
                switchy_log::warn!(
                    record = %path.display(),
                    %error,
                    "could not sweep a pane session left by a previous server; keeping its record"
                );
            }
        }
    }
}

/// The out-of-process supervisor this backend replaced left locators, private
/// endpoint directories and retained helper images behind. A new server for the
/// same runtime means the old server, and with it every guardian bound to its
/// lifetime, is gone, so this state is inert and safe to delete.
fn remove_legacy_supervisor_state(runtime_dir: &Path, state_dir: &Path) {
    if let Ok(entries) = crate::dir_order::read_dir_sorted(runtime_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("supervisor-") && name.ends_with(".json") {
                let _ = switchy_fs::sync::remove_file(entry.path());
            }
        }
    }
    if switchy_fs::is_absolute(state_dir) {
        let _ = switchy_fs::sync::remove_dir_all(state_dir.join("auxiliary-images"));
    }
}

/// Authority over one pane's terminal session.
#[derive(Debug)]
pub(crate) struct SessionControl {
    backend: backend::Session,
    leader: u32,
    /// Set, under the execution's session lock, once the leader has exited
    /// and before it is reaped. Signals to the leader pid are refused after.
    leader_exited: AtomicBool,
    /// Set once [`Self::end_lifetime`] gave up authority over the session.
    released: AtomicBool,
    /// The server is acting as dead (see [`SessionAuthority::abandon`]).
    abandoned: Arc<AtomicBool>,
    record: Mutex<Option<PathBuf>>,
}

impl SessionControl {
    /// Platform preparation that must exist before the spawn (Windows: the job).
    ///
    /// # Errors
    /// Native resource creation failures.
    pub(super) fn prepare() -> bmux_error::Result<Preparation> {
        backend::prepare()
    }

    /// Take ownership of a freshly spawned leader.
    ///
    /// # Errors
    /// A crash record that cannot be committed. Without it a crash could leave
    /// HUP-ignoring jobs behind with nothing to find them.
    pub(super) fn adopt(
        host: &crate::runtime::PaneRuntimeHost,
        preparation: Preparation,
        token: switchy_uuid::Uuid,
        leader: u32,
        master: &bmux_pty::PtyMaster,
    ) -> bmux_error::Result<Self> {
        let backend = backend::Session::adopt(preparation, leader, master)?;
        let record = match host.sessions().records() {
            Some(root) => backend.commit_record(&root, token, &host.sessions().owner)?,
            None => None,
        };
        Ok(Self {
            backend,
            leader,
            leader_exited: AtomicBool::new(false),
            released: AtomicBool::new(false),
            abandoned: Arc::clone(&host.sessions().abandoned),
            record: Mutex::new(record),
        })
    }

    fn abandoned(&self) -> bool {
        self.abandoned.load(Ordering::SeqCst)
    }

    /// The leader's serial in the simulated kernel (which no reused pid shares).
    #[cfg(feature = "simulator")]
    pub(crate) fn leader_serial(&self) -> Option<u64> {
        self.backend.leader_serial()
    }

    pub(super) fn leader_exited(&self) -> bool {
        self.leader_exited.load(Ordering::SeqCst)
    }

    /// Call under the execution's session lock before reaping the leader.
    pub(super) fn mark_leader_exited(&self) {
        self.leader_exited.store(true, Ordering::SeqCst);
    }

    /// Ask the leader to stop. `Ok(false)` when cooperative stop is not
    /// supported here or the leader has already exited.
    ///
    /// # Errors
    /// Signal delivery failures.
    pub(super) fn terminate_leader(&self) -> std::io::Result<bool> {
        if self.leader_exited() || self.abandoned() {
            return Ok(false);
        }
        self.backend.terminate_leader(self.leader)
    }

    /// Kill everything in the session, the leader included, and verify that
    /// nothing remains.
    ///
    /// # Errors
    /// Discovery or signal failures, or members that survive verification.
    pub(super) fn force_stop(&self) -> std::io::Result<()> {
        // Authority already given up: nothing left is ours to stop. On Windows closing the
        // job ended it; on Unix the session id may belong to someone else by now.
        if self.released.load(Ordering::SeqCst) || self.abandoned() {
            return Ok(());
        }
        self.backend.sweep()
    }

    /// Whether anything is still running in the session.
    ///
    /// # Errors
    /// Discovery failures.
    pub(super) fn occupied(&self) -> std::io::Result<bool> {
        if self.released.load(Ordering::SeqCst) || self.abandoned() {
            return Ok(false);
        }
        self.backend.occupied()
    }

    /// Leave whatever is still running in the session alone from now on.
    pub(super) fn release_survivors(&self) {
        if self.abandoned() {
            return;
        }
        self.backend.release_survivors();
    }

    /// Give up authority: forget the crash record and release native handles.
    /// Idempotent. Never kills anything by itself on Unix; on Windows closing
    /// the job kills what is left unless [`Self::release_survivors`] ran.
    ///
    /// # Errors
    /// A crash record that cannot be deleted.
    pub(super) fn end_lifetime(&self) -> bmux_error::Result<()> {
        self.released.store(true, Ordering::SeqCst);
        // A dead server's handles still close; its records stay behind.
        self.backend.release();
        if self.abandoned() {
            return Ok(());
        }
        let record = self
            .record
            .lock()
            .map_err(|_| bmux_error::err!("session record lock poisoned"))?
            .take();
        if let Some(record) = record {
            match switchy_fs::sync::remove_file(&record) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(bmux_error::err!(
                        "cannot delete pane session record {}: {error}",
                        record.display()
                    ));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_default_to_sweeping() {
        assert_eq!(
            ExecutionSettings::parse(None).unwrap(),
            ExecutionSettings::default()
        );
        assert!(ExecutionSettings::default().sweep_on_exit);
    }

    #[test]
    fn settings_parse_sweep_on_exit() {
        let settings: bmux_toml::Value =
            bmux_toml::from_str("[execution]\nsweep_on_exit = false\n").unwrap();
        assert!(
            !ExecutionSettings::parse(Some(&settings))
                .unwrap()
                .sweep_on_exit
        );
    }

    #[test]
    fn settings_parse_the_capture_limit_within_its_bounds() {
        let parse = |bytes: &str| {
            let settings: bmux_toml::Value =
                bmux_toml::from_str(&format!("[execution]\ncapture_limit_bytes = {bytes}\n"))
                    .unwrap();
            ExecutionSettings::parse(Some(&settings)).map(|settings| settings.capture_limit_bytes)
        };
        assert_eq!(parse("1048576"), Ok(1_048_576));
        for refused in ["0", "-1", "65535", "268435457", "'64 MiB'"] {
            assert!(parse(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn settings_reject_unknown_keys_and_wrong_types() {
        let unknown: bmux_toml::Value = bmux_toml::from_str("[execution]\nnope = true\n").unwrap();
        assert!(ExecutionSettings::parse(Some(&unknown)).is_err());
        let wrong: bmux_toml::Value =
            bmux_toml::from_str("[execution]\nsweep_on_exit = 1\n").unwrap();
        assert!(ExecutionSettings::parse(Some(&wrong)).is_err());
        let not_table: bmux_toml::Value = bmux_toml::from_str("execution = true\n").unwrap();
        assert!(ExecutionSettings::parse(Some(&not_table)).is_err());
    }

    #[test]
    fn execution_and_padding_settings_parse_together() {
        let settings: bmux_toml::Value =
            bmux_toml::from_str("[execution]\nsweep_on_exit = false\n[padding]\nleft = 2\n")
                .unwrap();
        assert!(
            !ExecutionSettings::parse(Some(&settings))
                .unwrap()
                .sweep_on_exit
        );
        crate::padding::PanePaddingConfig::parse(Some(&settings)).unwrap();
    }

    #[test]
    fn settings_ignore_other_tables() {
        let settings: bmux_toml::Value =
            bmux_toml::from_str("[padding]\nenabled = true\n").unwrap();
        assert_eq!(
            ExecutionSettings::parse(Some(&settings)).unwrap(),
            ExecutionSettings::default()
        );
    }

    #[test]
    fn legacy_supervisor_state_is_removed() {
        let runtime = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let state = switchy_fs::standard::temp_dir::tempdir().unwrap();
        switchy_fs::sync::write(runtime.path().join("supervisor-abc.json"), b"{}").unwrap();
        switchy_fs::sync::write(runtime.path().join("other.json"), b"{}").unwrap();
        switchy_fs::sync::create_dir_all(state.path().join("auxiliary-images/x/y")).unwrap();
        remove_legacy_supervisor_state(runtime.path(), state.path());
        assert!(!runtime.path().join("supervisor-abc.json").exists());
        assert!(runtime.path().join("other.json").exists());
        assert!(!state.path().join("auxiliary-images").exists());
    }
}
