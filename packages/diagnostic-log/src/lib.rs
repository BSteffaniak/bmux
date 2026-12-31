#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Domain-agnostic diagnostic log writers: segmented files, a size-limited log
//! that processes share, and writes on a thread of their own. Old logs are
//! pruned while the process runs, but never those of another process that still
//! runs.

mod background;
mod follow;
mod prune;
mod shared;
#[cfg(test)]
mod tests;

pub use background::{BackgroundGuard, BackgroundWriter, QueueLimit};
pub use follow::LogFollower;
pub use shared::{SegmentLimit, SharedLog, newest_segment};

use serde::{Deserialize, Serialize};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use switchy_fs::sync::{File, OpenOptions};
use switchy_thread::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use switchy_thread::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use switchy_time::Instant;

const MANIFEST_FILE_NAME: &str = "manifest.json";
const LATEST_LINK_NAME: &str = "latest";
const LATEST_LOG_LINK_NAME: &str = "latest.log";
const FORMAT_VERSION: u32 = 1;

/// Diagnostic log layout mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticLogMode {
    /// Write rotated segments under a per-process run directory.
    Segmented,
    /// Append all output to one [`SharedLog`], `{file_prefix}.log`. Each write
    /// must pass whole lines, and at most a segment of them.
    Unified,
    /// Disable this log sink.
    Off,
}

/// Configuration for one diagnostic log sink.
#[derive(Debug, Clone)]
pub struct DiagnosticLogConfig {
    /// Root directory for this scope. Segmented logs create `runs/` here;
    /// unified logs write directly here.
    pub root_dir: PathBuf,
    /// Short scope name, for example `server` or `client`.
    pub kind: String,
    /// Filename prefix for segment/unified files.
    pub file_prefix: String,
    /// Identifier of this run, never used by another one.
    pub run_id: String,
    /// Logging mode.
    pub mode: DiagnosticLogMode,
    /// Size at which a file is rotated. `0` rotates it only if
    /// `max_total_bytes` asks for it; see [`Self::segment_limit`].
    pub segment_bytes: u64,
    /// How many days after its last write a rotated file, or the run of a
    /// process that ended, is kept. `0` keeps them indefinitely.
    pub retention_days: u64,
    /// Maximum total size of the logs under this scope, the live ones
    /// included. `0` disables size pruning.
    pub max_total_bytes: u64,
    /// How often to prune, besides at the start and after each rotation. Zero
    /// disables it.
    pub prune_interval: Duration,
    /// Optional process/domain subject identifier to write into the manifest.
    pub subject_id: Option<String>,
}

impl DiagnosticLogConfig {
    /// How long a segment gets, and how many of that length fit the total.
    ///
    /// Of a bounded total a segment takes half at most. Else a full one would
    /// have to go as soon as the next begins, and all of the log with it.
    #[must_use]
    pub fn segment_limit(&self) -> SegmentLimit {
        let unlimited = |limit| if limit == 0 { u64::MAX } else { limit };
        let total = unlimited(self.max_total_bytes);
        let mut bytes = unlimited(self.segment_bytes);
        if self.max_total_bytes > 0 {
            bytes = bytes.min(total / 2).max(1);
        }
        SegmentLimit {
            bytes,
            segments: usize::try_from(total / bytes).unwrap_or(usize::MAX),
        }
    }
}

/// On-disk manifest for segmented diagnostic logs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiagnosticLogManifest {
    pub format_version: u32,
    pub kind: String,
    pub run_id: String,
    pub pid: u32,
    pub subject_id: Option<String>,
    pub started_epoch_ms: u64,
    pub ended_epoch_ms: Option<u64>,
    /// The segments that were not pruned.
    pub segments: Vec<String>,
    /// Bytes ever written, those of pruned segments included.
    pub total_segment_bytes: u64,
    pub dropped_events: u64,
}

/// Shared writer suitable for tracing sinks.
#[derive(Clone, Debug)]
pub struct DiagnosticLogWriter {
    inner: Arc<Mutex<DiagnosticLogState>>,
}

/// Lightweight control handle for updating metadata without owning
/// finalization. It never waits for the disk.
#[derive(Clone, Debug)]
pub struct DiagnosticLogControl {
    shared: Arc<Shared>,
}

/// Handle that finalizes the manifest when dropped.
#[derive(Debug)]
pub struct DiagnosticLogHandle {
    inner: Arc<Mutex<DiagnosticLogState>>,
    shared: Arc<Shared>,
}

/// What is reached without [`DiagnosticLogState`]'s lock, which is held while
/// the disk is written to. The locks in here never are.
#[derive(Debug)]
struct Shared {
    active_path: Option<PathBuf>,
    subject_id: Mutex<Option<String>>,
    /// To the upkeep thread, until the log is finished.
    upkeep: Mutex<Option<Sender<Upkeep>>>,
}

/// Work for the upkeep thread, so that nobody who logs waits for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Upkeep {
    Prune,
    WriteManifest,
}

#[derive(Debug)]
struct DiagnosticLogState {
    shared: Arc<Shared>,
    run_dir: Option<PathBuf>,
    manifest_path: Option<PathBuf>,
    file_prefix: String,
    segment_limit_bytes: u64,
    segment_index: usize,
    segment_bytes: u64,
    manifest: Option<DiagnosticLogManifest>,
    /// The manifest is final: the process may end during a later write of it.
    finished: bool,
    writer: Option<BufWriter<File>>,
    /// The log of [`DiagnosticLogMode::Unified`].
    unified: Option<SharedLog>,
    /// Marks the run as a live process's while it is open.
    #[allow(dead_code, reason = "held for its lock")]
    run_lock: Option<File>,
}

/// Errors from diagnostic log setup.
#[derive(Debug, switchy_error_derive::Error)]
pub enum DiagnosticLogError {
    #[error("failed creating log directory {path}")]
    CreateDir { path: String, source: io::Error },
    #[error("failed opening log file {path}")]
    OpenFile { path: String, source: io::Error },
    #[error("failed writing log file")]
    WriteLog(#[source] io::Error),
    #[error("failed writing manifest {path}")]
    WriteManifest { path: String, source: io::Error },
    #[error("failed serializing manifest")]
    SerializeManifest(#[source] serde_json::Error),
}

impl DiagnosticLogWriter {
    /// Create a writer and lifecycle handle for the configured sink. Old logs
    /// are pruned by a thread of its own, until the handle is dropped.
    ///
    /// # Errors
    ///
    /// Returns an error if directories, files, or the initial manifest cannot be created.
    pub fn start(
        config: DiagnosticLogConfig,
    ) -> Result<(Self, DiagnosticLogHandle), DiagnosticLogError> {
        let limits = prune::Limits {
            retention: (config.retention_days > 0)
                .then(|| Duration::from_secs(config.retention_days.saturating_mul(24 * 60 * 60))),
            max_total_bytes: config.max_total_bytes,
        };
        let interval = config.prune_interval;
        let (state, scope) = match config.mode {
            DiagnosticLogMode::Off => (DiagnosticLogState::new(None, &config), None),
            DiagnosticLogMode::Unified => {
                let scope = prune::Scope::File {
                    first: unified_path(&config),
                };
                (DiagnosticLogState::start_unified(&config)?, Some(scope))
            }
            DiagnosticLogMode::Segmented => {
                let runs_dir = config.root_dir.join("runs");
                let scope = prune::Scope::Runs {
                    own: runs_dir.join(&config.run_id),
                    runs_dir,
                    prefix: config.file_prefix.clone(),
                };
                (DiagnosticLogState::start_segmented(config)?, Some(scope))
            }
        };
        let shared = Arc::clone(&state.shared);
        let inner = Arc::new(Mutex::new(state));
        if let Some(scope) = scope {
            let (sender, tasks) = mpsc::channel();
            let state = Arc::downgrade(&inner);
            // Never joined: the disk may hang. Without it the log still works.
            let started = switchy_thread::thread::Builder::new()
                .name("bmux-log-upkeep".to_owned())
                .spawn(move || run_upkeep(&state, &tasks, &scope, limits, interval));
            if started.is_ok() {
                *lock(&shared.upkeep) = Some(sender);
            }
        }
        Ok((
            Self {
                inner: Arc::clone(&inner),
            },
            DiagnosticLogHandle { inner, shared },
        ))
    }
}

impl Shared {
    fn request(&self, task: Upkeep) {
        if let Some(upkeep) = lock(&self.upkeep).as_ref() {
            let _ = upkeep.send(task);
        }
    }
}

/// Nothing panics halfway through a change under one of these locks.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Prunes and writes metadata until the log is finished.
fn run_upkeep(
    state: &Weak<Mutex<DiagnosticLogState>>,
    tasks: &Receiver<Upkeep>,
    scope: &prune::Scope,
    limits: prune::Limits,
    interval: Duration,
) {
    let mut requested = vec![Upkeep::Prune];
    let mut pruned_at = Instant::now();
    loop {
        if requested.contains(&Upkeep::WriteManifest)
            && let Some(state) = state.upgrade()
        {
            let _ = lock(&state).write_manifest();
        }
        if requested.contains(&Upkeep::Prune) {
            let deleted = prune::prune(scope, limits, || {
                let state = state.upgrade()?;
                lock(&state).active_segment()
            });
            if !deleted.is_empty()
                && let Some(state) = state.upgrade()
            {
                lock(&state).forget_segments(&deleted);
            }
            pruned_at = Instant::now();
        }
        let next = if interval.is_zero() {
            tasks.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            tasks.recv_timeout(interval.saturating_sub(pruned_at.elapsed()))
        };
        requested = match next {
            Ok(task) => vec![task],
            Err(RecvTimeoutError::Timeout) => vec![Upkeep::Prune],
            Err(RecvTimeoutError::Disconnected) => return,
        };
        // One pass serves all who asked meanwhile.
        requested.extend(tasks.try_iter());
    }
}

impl DiagnosticLogControl {
    /// Update the manifest subject identifier.
    pub fn set_subject_id(&self, subject_id: impl Into<String>) {
        *lock(&self.shared.subject_id) = Some(subject_id.into());
        self.shared.request(Upkeep::WriteManifest);
    }

    /// Return the active log path for this handle: the run directory of a
    /// segmented log, the first segment's path of a unified one.
    #[must_use]
    pub fn active_path(&self) -> Option<PathBuf> {
        self.shared.active_path.clone()
    }
}

impl DiagnosticLogHandle {
    /// Return a non-owning control handle for metadata updates.
    #[must_use]
    pub fn control(&self) -> DiagnosticLogControl {
        DiagnosticLogControl {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Update the manifest subject identifier.
    pub fn set_subject_id(&self, subject_id: impl Into<String>) {
        self.control().set_subject_id(subject_id);
    }

    /// Return the active log path for this handle.
    #[must_use]
    pub fn active_path(&self) -> Option<PathBuf> {
        self.control().active_path()
    }
}

impl Drop for DiagnosticLogHandle {
    fn drop(&mut self) {
        // Ends the upkeep thread.
        *lock(&self.shared.upkeep) = None;
        if let Ok(mut guard) = self.inner.lock() {
            guard.finish();
        }
    }
}

impl Write for DiagnosticLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("diagnostic log writer lock poisoned"))?;
        guard.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("diagnostic log writer lock poisoned"))?;
        guard.flush()
    }
}

impl DiagnosticLogState {
    fn new(active_path: Option<PathBuf>, config: &DiagnosticLogConfig) -> Self {
        Self {
            shared: Arc::new(Shared {
                active_path,
                subject_id: Mutex::new(config.subject_id.clone()),
                upkeep: Mutex::default(),
            }),
            run_dir: None,
            manifest_path: None,
            file_prefix: config.file_prefix.clone(),
            segment_limit_bytes: config.segment_limit().bytes,
            segment_index: 0,
            segment_bytes: 0,
            manifest: None,
            finished: false,
            writer: None,
            unified: None,
            run_lock: None,
        }
    }

    fn start_unified(config: &DiagnosticLogConfig) -> Result<Self, DiagnosticLogError> {
        create_dir_all(&config.root_dir)?;
        let path = unified_path(config);
        let mut state = Self::new(Some(path.clone()), config);
        // The log enforces its size itself, with every write. Only its age is
        // left to the upkeep thread.
        state.unified = Some(SharedLog::new(path, config.segment_limit()));
        Ok(state)
    }

    fn start_segmented(config: DiagnosticLogConfig) -> Result<Self, DiagnosticLogError> {
        let run_dir = config.root_dir.join("runs").join(&config.run_id);
        create_dir_all(&run_dir)?;
        let mut state = Self::new(Some(run_dir.clone()), &config);
        // Before the manifest is written: a run that has one but is not locked
        // counts as dead.
        state.run_lock = prune::lock_run(&run_dir);
        state.manifest_path = Some(run_dir.join(MANIFEST_FILE_NAME));
        state.run_dir = Some(run_dir.clone());
        state.manifest = Some(DiagnosticLogManifest {
            format_version: FORMAT_VERSION,
            kind: config.kind,
            run_id: config.run_id,
            pid: switchy_process::id(),
            subject_id: config.subject_id,
            started_epoch_ms: now_epoch_ms(),
            ended_epoch_ms: None,
            segments: Vec::new(),
            total_segment_bytes: 0,
            dropped_events: 0,
        });
        state.open_next_segment()?;
        state.write_start_marker()?;
        state.write_manifest()?;
        replace_latest_link(&config.root_dir.join(LATEST_LINK_NAME), &run_dir);
        Ok(state)
    }

    fn write_start_marker(&mut self) -> Result<(), DiagnosticLogError> {
        let Some(manifest) = self.manifest.as_ref() else {
            return Ok(());
        };
        let marker = format!(
            "diagnostic_log.started kind={} run_id={} pid={} started_epoch_ms={}\n",
            manifest.kind, manifest.run_id, manifest.pid, manifest.started_epoch_ms
        );
        self.write(marker.as_bytes())
            .map_err(DiagnosticLogError::WriteLog)?;
        self.flush().map_err(DiagnosticLogError::WriteLog)
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(unified) = &mut self.unified {
            return unified.write(buf);
        }
        if self.should_rotate(buf.len()) {
            self.open_next_segment()
                .map_err(|error| io::Error::other(error.to_string()))?;
            self.shared.request(Upkeep::Prune);
        }
        if let Some(writer) = self.writer.as_mut() {
            writer.write_all(buf)?;
            let written = u64::try_from(buf.len()).unwrap_or(u64::MAX);
            self.segment_bytes = self.segment_bytes.saturating_add(written);
            if let Some(manifest) = self.manifest.as_mut() {
                manifest.total_segment_bytes = manifest.total_segment_bytes.saturating_add(written);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(writer) = self.writer.as_mut() {
            writer.flush()?;
        }
        Ok(())
    }

    fn should_rotate(&self, incoming_len: usize) -> bool {
        exceeds(self.segment_limit_bytes, self.segment_bytes, incoming_len)
    }

    fn open_next_segment(&mut self) -> Result<(), DiagnosticLogError> {
        if let Some(writer) = self.writer.as_mut() {
            let _ = writer.flush();
        }
        let Some(run_dir) = self.run_dir.as_ref() else {
            return Ok(());
        };
        // It is there, unless somebody deleted the logs.
        create_dir_all(run_dir)?;
        let file_name = format!("{}_{:06}.log", self.file_prefix, self.segment_index);
        self.segment_index = self.segment_index.saturating_add(1);
        let file_path = run_dir.join(&file_name);
        self.writer = Some(open_append(&file_path)?);
        self.segment_bytes =
            switchy_fs::sync::metadata(&file_path).map_or(0, |metadata| metadata.len());
        if let Some(manifest) = self.manifest.as_mut() {
            manifest.segments.push(file_name);
        }
        replace_latest_link(&run_dir.join(LATEST_LOG_LINK_NAME), &file_path);
        self.write_manifest()?;
        Ok(())
    }

    /// The name of the segment that is written to.
    fn active_segment(&self) -> Option<String> {
        self.manifest.as_ref()?.segments.last().cloned()
    }

    fn forget_segments(&mut self, deleted: &[PathBuf]) {
        if let (Some(manifest), Some(run_dir)) = (self.manifest.as_mut(), self.run_dir.as_ref()) {
            manifest
                .segments
                .retain(|segment| !deleted.contains(&run_dir.join(segment)));
            let _ = self.write_manifest();
        }
    }

    fn finish(&mut self) {
        if let Some(writer) = self.writer.as_mut() {
            let _ = writer.flush();
        }
        if let Some(manifest) = self.manifest.as_mut() {
            manifest.ended_epoch_ms = Some(now_epoch_ms());
            let _ = self.write_manifest();
            self.finished = true;
        }
    }

    fn write_manifest(&mut self) -> Result<(), DiagnosticLogError> {
        if self.finished {
            return Ok(());
        }
        let (Some(manifest_path), Some(manifest)) =
            (self.manifest_path.as_ref(), self.manifest.as_mut())
        else {
            return Ok(());
        };
        manifest
            .subject_id
            .clone_from(&lock(&self.shared.subject_id));
        let bytes =
            serde_json::to_vec_pretty(manifest).map_err(DiagnosticLogError::SerializeManifest)?;
        switchy_fs::sync::write(manifest_path, bytes).map_err(|source| {
            DiagnosticLogError::WriteManifest {
                path: manifest_path.display().to_string(),
                source,
            }
        })
    }
}

fn unified_path(config: &DiagnosticLogConfig) -> PathBuf {
    config.root_dir.join(format!("{}.log", config.file_prefix))
}

fn open_append(path: &Path) -> Result<BufWriter<File>, DiagnosticLogError> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map(BufWriter::new)
        .map_err(|source| DiagnosticLogError::OpenFile {
            path: path.display().to_string(),
            source,
        })
}

fn create_dir_all(path: &Path) -> Result<(), DiagnosticLogError> {
    switchy_fs::sync::create_dir_all(path).map_err(|source| DiagnosticLogError::CreateDir {
        path: path.display().to_string(),
        source,
    })
}

/// Whether a segment of `bytes` must be left for a new one to keep to `limit`
/// with `incoming` more. An empty one never: nothing else would hold them.
fn exceeds(limit: u64, bytes: u64, incoming: usize) -> bool {
    bytes > 0 && bytes.saturating_add(u64::try_from(incoming).unwrap_or(u64::MAX)) > limit
}

fn now_epoch_ms() -> u64 {
    system_time_epoch_ms(switchy_time::now()).unwrap_or(0)
}

fn system_time_epoch_ms(time: SystemTime) -> Option<u64> {
    let duration = time.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(duration.as_millis()).ok()
}

/// Point the link to `target_path`. It is made under another name and renamed,
/// so that who follows it never finds it missing.
fn replace_latest_link(link_path: &Path, target_path: &Path) {
    let mut name = std::ffi::OsString::from(".");
    name.push(link_path.file_name().unwrap_or_default());
    name.push(format!(".{}", switchy_process::id()));
    let new_path = link_path.with_file_name(name);
    let _ = remove_link(&new_path);
    if make_link(target_path, &new_path).is_err()
        || switchy_fs::sync::rename(&new_path, link_path).is_ok()
    {
        return;
    }
    // Windows may refuse to rename over a link to a directory.
    let _ = remove_link(link_path);
    if switchy_fs::sync::rename(&new_path, link_path).is_err() {
        let _ = remove_link(&new_path);
    }
}

#[cfg(unix)]
fn make_link(target_path: &Path, link_path: &Path) -> io::Result<()> {
    switchy_fs::sync::symlink(target_path, link_path)
}

/// Windows links to files and to directories differ: neither kind opens the other's target.
#[cfg(windows)]
fn make_link(target_path: &Path, link_path: &Path) -> io::Result<()> {
    if target_path.is_dir() {
        std::os::windows::fs::symlink_dir(target_path, link_path)
    } else {
        std::os::windows::fs::symlink_file(target_path, link_path)
    }
}

#[cfg(unix)]
fn remove_link(link_path: &Path) -> io::Result<()> {
    switchy_fs::sync::remove_file(link_path)
}

#[cfg(windows)]
fn remove_link(link_path: &Path) -> io::Result<()> {
    // Each call removes links of its own kind only.
    switchy_fs::sync::remove_file(link_path).or_else(|_| switchy_fs::sync::remove_dir(link_path))
}
