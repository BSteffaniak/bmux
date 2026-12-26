pub(crate) mod maintenance;
mod ownership;
pub(crate) mod writer_ack;

pub use maintenance::prune_old_recordings;

use bmux_error::{Context, Result};
use bmux_recording_protocol::{
    DisplayTrackEnvelope, DisplayTrackEvent, RECORDING_FORMAT_VERSION,
    RecordingEventEnvelope as ProtocolRecordingEventEnvelope, RecordingEventKind,
    RecordingPayload as ProtocolRecordingPayload, RecordingProfile, RecordingStatus,
    RecordingSummary, read_frames, write_frame,
};
use bmux_recording_runtime::RecordMeta;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use switchy_uuid::Uuid;

type RecordingPayload = ProtocolRecordingPayload<bmux_ipc::Event, bmux_ipc::ErrorCode>;
type RecordingEventEnvelope = ProtocolRecordingEventEnvelope<bmux_ipc::Event, bmux_ipc::ErrorCode>;

const MANIFEST_FILE_NAME: &str = "manifest.json";
/// Marks the recording of a managed process, whose service finishes and recovers it.
const PROCESS_CAPTURE_FILE_NAME: &str = "process-capture";
const DEFAULT_ROLLING_SEGMENT_MAX_AGE_SECS: u64 = 2;
const RECORDING_QUEUE_CAPACITY: usize = 64;
/// The largest encoded event a recording keeps whole.
const MAX_RECORDING_EVENT_BYTES: usize = 4 * 1024 * 1024;
/// Raw bytes (output, input) longer than this are recorded as several events.
const RECORDING_BYTES_CHUNK: usize = 2 * 1024 * 1024;
/// The source and name of the custom event written in place of one that was too large.
const OMITTED_EVENT_SOURCE: &str = "bmux.recording";
const OMITTED_EVENT_NAME: &str = "event-omitted";

#[derive(Debug)]
pub struct RecordingRuntime {
    root_dir: PathBuf,
    active: Option<ActiveRecording>,
    segment_mb: usize,
    retention_days: u64,
    rolling_window_secs: Option<u64>,
    rolling_segment_max_age_secs: Option<u64>,
    process_capture: bool,
    writer_ack: Option<(Uuid, writer_ack::WriterAck)>,
    /// Where a dynamic activation reports what this runtime keeps, so the
    /// host forwards it; `None` when the host calls the sink directly.
    interest: Option<crate::host_capture::InterestReporter>,
    /// Whether this rolling runtime already removed the runs earlier server
    /// processes left in its root (see [`Self::prune_orphaned_rolling_runs`]).
    orphans_pruned: bool,
    failures: Option<FailureReporter>,
}

/// A recording whose writer stopped on an error, such as a full disk. What it wrote before is
/// kept. The runtime holds it until it is stopped, or another recording starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingFailure {
    pub recording_id: Uuid,
    pub path: PathBuf,
    pub rolling: bool,
    pub reason: String,
    pub failed_epoch_ms: u64,
}

/// Told once about each recording that fails, on its writer's thread, with no lock held.
#[derive(Clone)]
pub(crate) struct FailureReporter(Arc<dyn Fn(&RecordingFailure) + Send + Sync>);

impl FailureReporter {
    pub(crate) fn new(report: impl Fn(&RecordingFailure) + Send + Sync + 'static) -> Self {
        Self(Arc::new(report))
    }
}

impl std::fmt::Debug for FailureReporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FailureReporter")
    }
}

/// Which part of the rolling recording a cut keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutWindow {
    /// The last N seconds before the cut, or the rolling window when `None`.
    LastSeconds(Option<u64>),
    /// Wall-clock milliseconds since the Unix epoch, inclusive; `end` defaults to the cut time.
    Range {
        start_epoch_ms: u64,
        end_epoch_ms: Option<u64>,
    },
}

/// A cut window resolved against the wall clock when the cut was prepared, in milliseconds
/// since the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResolvedCutWindow {
    start: u64,
    end: u64,
    /// When the cut was prepared. Display tracks carry only their own monotonic clock, so
    /// their latest frame is taken to be this instant.
    prepared_at: u64,
}

impl ResolvedCutWindow {
    /// Nanoseconds before the latest display frame at which the window starts and ends.
    const fn display_offsets_ns(&self) -> (u64, u64) {
        let start = self.prepared_at.saturating_sub(self.start);
        let end = self.prepared_at.saturating_sub(self.end);
        (
            start.saturating_mul(1_000_000),
            end.saturating_mul(1_000_000),
        )
    }
}

#[derive(Debug)]
pub struct RecordingCutPlan {
    source_dir: PathBuf,
    output_root: PathBuf,
    name: Option<String>,
    window: ResolvedCutWindow,
    segment_mb: usize,
    session_filter: Option<Uuid>,
    capture_input: bool,
    /// Leave out the bytes typed into panes.
    without_input: bool,
    profile: RecordingProfile,
    event_kinds: Vec<RecordingEventKind>,
}

#[derive(Debug)]
struct ActiveRecording {
    id: Uuid,
    name: Option<String>,
    session_filter: Option<Uuid>,
    capture_input: bool,
    profile: RecordingProfile,
    event_kinds: Vec<RecordingEventKind>,
    started_epoch_ms: u64,
    started_at: Instant,
    seq: AtomicU64,
    event_count: Arc<AtomicU64>,
    payload_bytes: Arc<AtomicU64>,
    sender: mpsc::SyncSender<QueuedEvent>,
    /// Whether the writer keeps a process capture's live output file, which takes output
    /// events' bytes as well as their frames.
    live_output: bool,
    /// Set once, by the writer, when it failed.
    failure: Arc<OnceLock<RecordingFailure>>,
    writer: thread::JoinHandle<Result<RecordingSummary>>,
    path: PathBuf,
}

/// An event on its way to the writer: encoded once, when its size was checked, with what the
/// writer reads of it besides its frame.
#[derive(Debug)]
struct QueuedEvent {
    seq: u64,
    wall_epoch_ms: u64,
    kind: RecordingEventKind,
    /// [`payload_size`] of its payload.
    payload_bytes: u64,
    /// An output event's bytes, for a process capture's live output file.
    live_output: Option<Vec<u8>>,
    /// The encoded envelope, written as one frame.
    encoded: Vec<u8>,
}

/// What a recording with these settings keeps, as the host bridge filters.
fn capture_filter(
    session: Option<Uuid>,
    capture_input: bool,
    kinds: &[RecordingEventKind],
) -> bmux_recording_bridge::CaptureFilter {
    bmux_recording_bridge::CaptureFilter {
        session,
        kinds: kinds.to_vec(),
        capture_input,
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub(crate) summary: RecordingSummary,
    /// How the recording ended when its writer did not finish it; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) outcome: Option<RecordingOutcome>,
}

/// Why a recording ended before its writer finished it. What was written before is kept, and is
/// read, exported and pruned as in any other recording.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecordingOutcome {
    pub(crate) state: RecordingOutcomeState,
    pub(crate) reason: String,
    /// When the manifest was finished with this outcome. Retention counts from then: a recording
    /// that ended long before is listed first, and not deleted unseen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) settled_epoch_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecordingOutcomeState {
    /// The process that wrote it is gone.
    Interrupted,
    /// Its writer stopped on an error.
    Failed,
}

impl RecordingOutcome {
    fn interrupted(reason: &str) -> Self {
        Self {
            state: RecordingOutcomeState::Interrupted,
            reason: reason.to_string(),
            settled_epoch_ms: None,
        }
    }

    pub(crate) fn failed(reason: &str) -> Self {
        Self {
            state: RecordingOutcomeState::Failed,
            reason: reason.to_string(),
            settled_epoch_ms: None,
        }
    }
}

#[derive(Debug, switchy_error_derive::Error)]
pub enum RecordingCutError {
    #[error("active rolling recording directory is missing: {path:?}")]
    ActiveRecordingDirectoryMissing { path: PathBuf },
}

#[must_use]
pub fn cut_missing_active_recording_dir(error: &bmux_error::Error) -> Option<PathBuf> {
    error
        .downcast_ref::<RecordingCutError>()
        .map(|error| match error {
            RecordingCutError::ActiveRecordingDirectoryMissing { path } => path.clone(),
        })
}

impl RecordingRuntime {
    #[must_use]
    pub const fn new(root_dir: PathBuf, segment_mb: usize, retention_days: u64) -> Self {
        Self {
            root_dir,
            active: None,
            segment_mb,
            retention_days,
            rolling_window_secs: None,
            rolling_segment_max_age_secs: None,
            process_capture: false,
            writer_ack: None,
            interest: None,
            orphans_pruned: false,
            failures: None,
        }
    }

    #[must_use]
    pub const fn new_rolling(
        root_dir: PathBuf,
        segment_mb: usize,
        rolling_window_secs: u64,
    ) -> Self {
        Self {
            root_dir,
            active: None,
            segment_mb,
            retention_days: 0,
            rolling_window_secs: Some(rolling_window_secs),
            rolling_segment_max_age_secs: Some(DEFAULT_ROLLING_SEGMENT_MAX_AGE_SECS),
            process_capture: false,
            writer_ack: None,
            interest: None,
            orphans_pruned: false,
            failures: None,
        }
    }

    pub(crate) fn writer_ack(&self, id: Uuid) -> Option<writer_ack::WriterAck> {
        self.writer_ack
            .as_ref()
            .filter(|(recording, _)| *recording == id)
            .map(|(_, acknowledgment)| acknowledgment.clone())
    }

    pub(crate) fn enable_process_capture(&mut self) {
        self.process_capture = true;
    }

    /// Report what this runtime's recordings keep through `interest` from now
    /// on, starting with the active one.
    pub(crate) fn report_interest(
        &mut self,
        interest: crate::host_capture::InterestReporter,
    ) -> Result<()> {
        let filter = self.active.as_ref().map(|active| {
            capture_filter(
                active.session_filter,
                active.capture_input,
                &active.event_kinds,
            )
        });
        interest
            .set(filter)
            .map_err(|error| bmux_error::err!("recording interest not applied: {error}"))?;
        self.interest = Some(interest);
        Ok(())
    }

    /// Start a new recording session.
    ///
    /// # Errors
    /// Returns an error if a recording is already active or if the recording
    /// directory cannot be created.
    pub fn start(
        &mut self,
        session_filter: Option<Uuid>,
        capture_input: bool,
        name: Option<String>,
        profile: RecordingProfile,
        event_kinds: Vec<RecordingEventKind>,
    ) -> Result<RecordingSummary> {
        match &self.active {
            Some(active) if active.failure.get().is_none() => {
                bmux_error::bail!("recording already active")
            }
            // The failure was reported when it happened.
            Some(_) => drop(self.stop(None)),
            None => {}
        }
        // The host forwards what this recording keeps before it becomes
        // active, so it sees the very next event, as a direct sink would.
        if let Some(interest) = &self.interest {
            interest
                .set(Some(capture_filter(
                    session_filter,
                    capture_input,
                    &event_kinds,
                )))
                .map_err(|error| bmux_error::err!("recording interest not applied: {error}"))?;
        }
        let started = self.start_writer(session_filter, capture_input, name, profile, event_kinds);
        if started.is_err()
            && let Some(interest) = &self.interest
        {
            let _ = interest.set(None);
        }
        started
    }

    /// Creates the recordings directory, and sets aside what earlier rolling runs left there.
    fn prepare_root(&mut self) -> Result<()> {
        crate::durable::private_directory(&self.root_dir).with_context(|| {
            format!(
                "failed creating recordings root {}",
                self.root_dir.display()
            )
        })?;
        if self.rolling_window_secs.is_some() && !self.orphans_pruned {
            self.orphans_pruned = true;
            // Runs of processes that are gone; one still running keeps its own. Whoever starts
            // rolling recording removes what is set aside once no lock is held.
            if let Err(error) = maintenance::set_aside_orphaned_runs(&self.root_dir) {
                switchy_log::warn!("{error:#}");
            }
        }
        Ok(())
    }

    fn start_writer(
        &mut self,
        session_filter: Option<Uuid>,
        capture_input: bool,
        name: Option<String>,
        profile: RecordingProfile,
        event_kinds: Vec<RecordingEventKind>,
    ) -> Result<RecordingSummary> {
        self.prepare_root()?;
        let id = Uuid::new_v4();
        let name = normalize_recording_name(name)?;
        let started_epoch_ms = epoch_millis_now();
        let dir = self.root_dir.join(id.to_string());
        crate::durable::private_directory(&dir)
            .with_context(|| format!("failed creating recording dir {}", dir.display()))?;

        crate::platform::sync_directory(&self.root_dir)?;
        let manifest_path = dir.join(MANIFEST_FILE_NAME);
        let summary = RecordingSummary {
            id,
            name: name.clone(),
            format_version: RECORDING_FORMAT_VERSION,
            session_id: session_filter,
            capture_input,
            profile,
            event_kinds: event_kinds.clone(),
            started_epoch_ms,
            ended_epoch_ms: None,
            event_count: 0,
            payload_bytes: 0,
            path: dir.to_string_lossy().to_string(),
            segments: vec!["events_0.bin".to_string()],
            total_segment_bytes: 0,
        };
        // Everything the writer needs is open before the recording is announced, so a start that
        // cannot record fails here, and leaves nothing behind.
        let opened = self.open_writer_files(&dir, &manifest_path, &summary);
        let files = match opened {
            Ok(files) => files,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(error);
            }
        };

        let (tx, rx) = mpsc::sync_channel::<QueuedEvent>(RECORDING_QUEUE_CAPACITY);
        let event_count = Arc::new(AtomicU64::new(0));
        let payload_bytes = Arc::new(AtomicU64::new(0));
        let (progress, acknowledgment) = writer_ack::channel();
        progress.send_modify(|state| state.ready = files.raw.is_some());
        let task = WriterTask {
            rx,
            segment: BufWriter::new(files.segment),
            raw: files.raw,
            recording_dir: dir.clone(),
            manifest_path,
            summary: summary.clone(),
            event_count: Arc::clone(&event_count),
            payload_bytes: Arc::clone(&payload_bytes),
            segment_mb: self.segment_mb,
            rolling_window_secs: self.rolling_window_secs,
            rolling_segment_max_age_secs: self.rolling_segment_max_age_secs,
            progress: progress.clone(),
        };
        let failure = Arc::new(OnceLock::new());
        let run = WriterRun {
            recording_id: id,
            dir: dir.clone(),
            rolling: self.rolling_window_secs.is_some(),
            owner: files.owner,
            failure: Arc::clone(&failure),
            reporter: self.failures.clone(),
        };
        let spawned = thread::Builder::new()
            .name(format!("bmux-recording-{id}"))
            .spawn(move || {
                let mut guard = writer_ack::WriterGuard::new(progress.clone());
                let result = run.run(task, &progress);
                guard.complete(&result);
                result
            });
        let writer = match spawned {
            Ok(writer) => writer,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(error).context("failed to spawn recording writer thread");
            }
        };

        self.writer_ack = Some((id, acknowledgment));
        self.active = Some(ActiveRecording {
            id,
            name,
            session_filter,
            capture_input,
            profile,
            event_kinds,
            started_epoch_ms,
            started_at: Instant::now(),
            seq: AtomicU64::new(0),
            event_count,
            payload_bytes,
            sender: tx,
            live_output: self.process_capture,
            failure,
            writer,
            path: dir,
        });

        Ok(summary)
    }

    /// Own the new recording directory and open the files its writer starts with.
    fn open_writer_files(
        &self,
        dir: &Path,
        manifest_path: &Path,
        summary: &RecordingSummary,
    ) -> Result<WriterFiles> {
        let owner = ownership::OwnerLock::create(dir)?;
        write_manifest(manifest_path, summary)?;
        let segment_path = dir.join("events_0.bin");
        let segment = crate::platform::open_append(&segment_path)
            .and_then(|file| file.sync_all().map(|()| file))
            .with_context(|| format!("failed opening segment {}", segment_path.display()))?;
        let raw = if self.process_capture {
            crate::durable::write_atomic(&dir.join(PROCESS_CAPTURE_FILE_NAME), b"1")?;
            let raw = crate::platform::open_append(&dir.join("output.live"))?;
            raw.sync_all()?;
            Some(BufWriter::new(raw))
        } else {
            None
        };
        crate::platform::sync_directory(dir)?;
        Ok(WriterFiles {
            owner,
            segment,
            raw,
        })
    }

    /// Stop the active recording.
    ///
    /// # Errors
    /// Returns an error if no recording is active or the writer thread panicked.
    pub fn stop(&mut self, recording_id: Option<Uuid>) -> Result<RecordingSummary> {
        let Some(active) = self.active.take() else {
            bmux_error::bail!("no active recording")
        };

        if let Some(id) = recording_id
            && id != active.id
        {
            self.active = Some(active);
            bmux_error::bail!("active recording id does not match requested id")
        }
        // Nothing records here any more; narrowing late only forwards events
        // this runtime drops.
        if let Some(interest) = &self.interest {
            let _ = interest.set(None);
        }

        drop(active.sender);
        let finished = active
            .writer
            .join()
            .map_err(|_| bmux_error::err!("recording writer thread panicked"))?;
        finished.map_err(|error| {
            let reason = active
                .failure
                .get()
                .map_or_else(|| format!("{error:#}"), |failure| failure.reason.clone());
            // The disk that was full then may have room by now.
            maintenance::settle_failed_if_unsettled(&active.path, &reason);
            bmux_error::err!(
                "recording {} failed: {reason}; what was written before is kept in {}",
                active.id,
                active.path.display()
            )
        })
    }

    /// Tell `reporter` about every recording of this runtime that fails from now on.
    pub(crate) fn report_failures(&mut self, reporter: FailureReporter) {
        self.failures = Some(reporter);
    }

    /// The recording this runtime holds, when it failed.
    #[must_use]
    pub fn failure(&self) -> Option<&RecordingFailure> {
        self.active.as_ref()?.failure.get()
    }

    /// Whether this runtime holds the recording `id`, failed or not.
    pub(crate) fn holds(&self, id: Uuid) -> bool {
        self.active.as_ref().is_some_and(|active| active.id == id)
    }

    /// The active recording. One that failed is not active any more (see [`Self::failure`]).
    #[must_use]
    pub fn status(&self) -> RecordingStatus {
        RecordingStatus {
            active: self.held_recording().filter(|_| self.failure().is_none()),
            queue_len: 0,
        }
    }

    /// The recording this runtime holds, failed or not, as far as its writer counted.
    pub(crate) fn held_recording(&self) -> Option<RecordingSummary> {
        self.active.as_ref().map(|active| RecordingSummary {
            id: active.id,
            name: active.name.clone(),
            format_version: RECORDING_FORMAT_VERSION,
            session_id: active.session_filter,
            capture_input: active.capture_input,
            profile: active.profile,
            event_kinds: active.event_kinds.clone(),
            started_epoch_ms: active.started_epoch_ms,
            ended_epoch_ms: None,
            event_count: active.event_count.load(Ordering::SeqCst),
            payload_bytes: active.payload_bytes.load(Ordering::SeqCst),
            path: active.path.to_string_lossy().to_string(),
            segments: vec!["events_0.bin".to_string()],
            total_segment_bytes: active.payload_bytes.load(Ordering::SeqCst),
        })
    }

    /// List all known recordings.
    ///
    /// # Errors
    /// Returns an error if the recording directory cannot be read.
    pub fn list(&self) -> Result<Vec<RecordingSummary>> {
        Self::list_with_active(&self.root_dir, self.status().active)
    }

    /// The recordings in `root`, with what `active`'s writer has counted so far. Takes no
    /// runtime, so none is locked while the directories are read.
    pub(crate) fn list_with_active(
        root: &Path,
        active: Option<RecordingSummary>,
    ) -> Result<Vec<RecordingSummary>> {
        let mut recordings = maintenance::list_recordings(root)?;
        if let Some(active) = active {
            if let Some(index) = recordings.iter().position(|r| r.id == active.id) {
                recordings[index] = active;
            } else {
                recordings.push(active);
                recordings.sort_by_key(|r| std::cmp::Reverse(r.started_epoch_ms));
            }
        }
        Ok(recordings)
    }

    /// Delete a specific recording by ID.
    ///
    /// # Errors
    /// Returns an error if the recording is not found, another running server writes it, or it
    /// cannot be removed.
    pub fn delete(&mut self, recording_id: Uuid) -> Result<RecordingSummary> {
        self.stop_before_delete(Some(recording_id))?;
        let (summary, dir) = maintenance::set_aside_recording(&self.root_dir, recording_id)?;
        maintenance::remove_set_aside(&dir, &maintenance::remove_tree)?;
        Ok(summary)
    }

    /// Delete all recordings no other running server writes.
    ///
    /// # Errors
    /// Returns an error if the recording directory cannot be read or entries removed.
    pub fn delete_all(&mut self) -> Result<usize> {
        self.stop_before_delete(None)?;
        maintenance::delete_all_recordings(&self.root_dir, &maintenance::remove_tree)
    }

    /// Finish the active recording when it is among those to delete: `recording_id`, or all.
    pub(crate) fn stop_before_delete(&mut self, recording_id: Option<Uuid>) -> Result<()> {
        let deletes_active = self
            .active
            .as_ref()
            .is_some_and(|active| recording_id.is_none_or(|id| id == active.id));
        if deletes_active {
            let failed = self.failure().is_some();
            let stopped = self.stop(None);
            // One that failed has nothing left to finish.
            if !failed {
                stopped?;
            }
        }
        Ok(())
    }

    /// Whether [`Self::record`] would keep an event of `kind` with `meta` now.
    #[must_use]
    pub fn accepts(&self, kind: RecordingEventKind, meta: RecordMeta) -> bool {
        self.active.as_ref().is_some_and(|active| {
            active.failure.get().is_none()
                && active
                    .session_filter
                    .is_none_or(|filter| meta.session_id == Some(filter))
                && active.event_kinds.contains(&kind)
                && (!matches!(kind, RecordingEventKind::PaneInputRaw) || active.capture_input)
        })
    }

    /// Record a single event into the active recording.
    ///
    /// # Errors
    /// Returns an error if the recording writer is not accepting events.
    pub fn record(
        &self,
        kind: RecordingEventKind,
        payload: RecordingPayload,
        meta: RecordMeta,
    ) -> Result<bool> {
        let Some(active) = self.active.as_ref() else {
            return Ok(false);
        };

        if let Some(filter) = active.session_filter
            && meta.session_id != Some(filter)
        {
            return Ok(false);
        }

        if !active.event_kinds.contains(&kind) {
            return Ok(false);
        }

        if matches!(kind, RecordingEventKind::PaneInputRaw) && !active.capture_input {
            return Ok(false);
        }

        // Raw bytes are a stream: cut anywhere, the events read in order are the same bytes.
        match payload {
            RecordingPayload::Bytes { data } if data.len() > RECORDING_BYTES_CHUNK => {
                for chunk in data.chunks(RECORDING_BYTES_CHUNK) {
                    let payload = RecordingPayload::Bytes {
                        data: chunk.to_vec(),
                    };
                    active.record(kind, payload, meta)?;
                }
            }
            payload => active.record(kind, payload, meta)?,
        }
        Ok(true)
    }

    /// Prune completed recordings older than the specified retention period.
    /// Returns the number of recordings deleted.
    ///
    /// # Errors
    /// Returns an error if the recordings directory cannot be read.
    pub fn prune(&self, older_than_days: Option<u64>) -> Result<usize> {
        let retention = older_than_days.unwrap_or(self.retention_days);
        maintenance::prune_old_recordings(&self.root_dir, retention)
    }

    /// Get the root recordings directory.
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn active_capture_target(&self) -> Option<(Uuid, PathBuf)> {
        self.active
            .as_ref()
            .filter(|active| active.failure.get().is_none())
            .map(|active| (active.id, active.path.clone()))
    }

    /// Keep the last `window_secs` seconds, from the next recording on.
    pub(crate) const fn set_rolling_window_secs(&mut self, window_secs: u64) {
        self.rolling_window_secs = Some(window_secs);
    }

    pub const fn rolling_window_secs(&self) -> Option<u64> {
        self.rolling_window_secs
    }

    /// Get the configured retention days.
    pub const fn retention_days(&self) -> u64 {
        self.retention_days
    }

    /// Prepare a cut of the rolling recording for the given time window.
    ///
    /// This clones all active-recording metadata needed by the expensive
    /// filesystem work so callers can release the runtime mutex before reading
    /// and copying recording segments.
    ///
    /// # Errors
    /// Returns an error if no recording is active or the requested window is
    /// invalid.
    pub fn prepare_cut(
        &mut self,
        output_root: PathBuf,
        window: CutWindow,
        name: Option<String>,
        without_input: bool,
    ) -> Result<RecordingCutPlan> {
        let active = self
            .active
            .as_ref()
            .ok_or_else(|| bmux_error::err!("no active recording available for cut"))?;
        if !active.path.is_dir() {
            let stale_path = active.path.clone();
            let stale_id = active.id;
            if let Err(error) = self.stop(Some(stale_id)) {
                switchy_log::warn!(
                    "failed clearing stale rolling recording state for {}: {error:#}",
                    stale_id
                );
            }
            return Err(
                RecordingCutError::ActiveRecordingDirectoryMissing { path: stale_path }.into(),
            );
        }
        let name = normalize_recording_name(name)?.or_else(|| active.name.clone());
        let window = resolve_cut_window(window, self.rolling_window_secs, epoch_millis_now())?;

        Ok(RecordingCutPlan {
            source_dir: active.path.clone(),
            output_root,
            name,
            window,
            segment_mb: self.segment_mb,
            session_filter: active.session_filter,
            capture_input: active.capture_input,
            without_input,
            profile: active.profile,
            event_kinds: active.event_kinds.clone(),
        })
    }

    /// Cut a snapshot of the rolling recording for the given time window, leaving out the bytes
    /// typed into panes when `without_input` is set.
    ///
    /// # Errors
    /// Returns an error if no recording is active, the window is invalid,
    /// or file I/O fails.
    pub fn cut(
        &mut self,
        output_root: &Path,
        window: CutWindow,
        name: Option<String>,
        without_input: bool,
    ) -> Result<RecordingSummary> {
        let plan = self.prepare_cut(output_root.to_path_buf(), window, name, without_input)?;
        execute_recording_cut(plan)
    }
}

impl ActiveRecording {
    /// Encode one event and queue it for the writer. An event too large to keep whole is
    /// replaced by a small one that says what was left out, and the recording goes on.
    fn record(
        &self,
        kind: RecordingEventKind,
        payload: RecordingPayload,
        meta: RecordMeta,
    ) -> Result<()> {
        if let Some(failure) = self.failure.get() {
            bmux_error::bail!("recording failed: {}", failure.reason);
        }
        // Sample the clock BEFORE incrementing seq to ensure that if thread A
        // gets seq=N and thread B gets seq=N+1, A's mono_ns <= B's mono_ns
        // (because A read the clock first in wall-clock time, before B could
        // observe the incremented counter).
        let elapsed = self.started_at.elapsed();
        let seq = self.seq.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        let mut envelope = RecordingEventEnvelope {
            seq,
            #[allow(clippy::cast_possible_truncation)]
            mono_ns: elapsed.as_nanos().min(u128::from(u64::MAX)) as u64,
            wall_epoch_ms: epoch_millis_now(),
            session_id: meta.session_id,
            pane_id: meta.pane_id,
            client_id: meta.client_id,
            kind,
            payload,
        };
        let mut encoded =
            bmux_codec::to_vec(&envelope).context("failed encoding bounded recording event")?;
        if encoded.len() > MAX_RECORDING_EVENT_BYTES {
            envelope.payload = omitted_event(kind, encoded.len())?;
            envelope.kind = RecordingEventKind::Custom;
            encoded =
                bmux_codec::to_vec(&envelope).context("failed encoding omitted recording event")?;
        }
        let payload_bytes = payload_size(&envelope.payload);
        let live_output = match envelope.payload {
            RecordingPayload::Bytes { data }
                if self.live_output && kind == RecordingEventKind::PaneOutputRaw =>
            {
                Some(data)
            }
            _ => None,
        };
        let queued = QueuedEvent {
            seq,
            wall_epoch_ms: envelope.wall_epoch_ms,
            kind: envelope.kind,
            payload_bytes,
            live_output,
            encoded,
        };
        // The independent writer never takes the runtime lock. Blocking here
        // applies bounded backpressure rather than silently dropping output.
        // The queue closes only when the writer failed, which reports why.
        self.sender
            .send(queued)
            .map_err(|_| bmux_error::err!("recording writer stopped; output is incomplete"))
    }
}

/// What a recording says where an event of `encoded_bytes` was too large to keep.
fn omitted_event(kind: RecordingEventKind, encoded_bytes: usize) -> Result<RecordingPayload> {
    let detail = serde_json::json!({
        "kind": kind,
        "bytes": encoded_bytes,
        "limit": MAX_RECORDING_EVENT_BYTES,
    });
    Ok(RecordingPayload::Custom {
        source: OMITTED_EVENT_SOURCE.to_string(),
        name: OMITTED_EVENT_NAME.to_string(),
        payload: serde_json::to_vec(&detail)?,
    })
}

/// Execute a prepared recording cut.
///
/// # Errors
/// Returns an error if the cut source cannot be read, contains no events in the
/// requested window, or the cut output cannot be written.
pub fn execute_recording_cut(plan: RecordingCutPlan) -> Result<RecordingSummary> {
    let segment_names = list_segment_names(&plan.source_dir)?;
    let kept = |event: &RecordingEventEnvelope| {
        (plan.window.start..=plan.window.end).contains(&event.wall_epoch_ms)
            && !(plan.without_input && event.kind == RecordingEventKind::PaneInputRaw)
    };
    // The window's first event, found before anything is written: a window without events
    // leaves no cut directory behind.
    let mut first = None;
    for name in &segment_names {
        for_each_recording_event(&plan.source_dir.join(name), |event| {
            if kept(&event) {
                first = Some(event);
                return Ok(Flow::Stop);
            }
            Ok(Flow::Continue)
        })?;
        if first.is_some() {
            break;
        }
    }
    let Some(first) = first else {
        bmux_error::bail!("rolling recording has no events in the requested window")
    };
    let first_mono_ns = first.mono_ns;
    let started_epoch_ms = first.wall_epoch_ms;
    drop(first);

    crate::durable::private_directory(&plan.output_root).with_context(|| {
        format!(
            "failed creating recording cut output root {}",
            plan.output_root.display()
        )
    })?;

    let id = Uuid::new_v4();
    let cut_dir = plan.output_root.join(id.to_string());
    crate::durable::private_directory(&cut_dir).with_context(|| {
        format!(
            "failed creating recording cut directory {}",
            cut_dir.display()
        )
    })?;

    // Held until the manifest is written: a cut that fails removes its directory, and one whose
    // process ends leaves a directory that is known to be abandoned.
    let unfinished = UnfinishedCut::own(&cut_dir)?;

    // One event at a time, from one segment at a time: a cut holds neither the window's events
    // nor more than the segment it reads.
    let mut output = RotatingSegments::open(&cut_dir, plan.segment_mb)?;
    let mut event_count = 0_u64;
    let mut payload_bytes = 0_u64;
    for name in &segment_names {
        for_each_recording_event(&plan.source_dir.join(name), |mut event| {
            if kept(&event) {
                event_count = event_count.saturating_add(1);
                event.seq = event_count;
                event.mono_ns = event.mono_ns.saturating_sub(first_mono_ns);
                payload_bytes = payload_bytes.saturating_add(payload_size(&event.payload));
                output.write(&event)?;
            }
            Ok(Flow::Continue)
        })?;
    }
    let segments = output.finish()?;
    let summary = RecordingSummary {
        id,
        name: plan.name,
        format_version: RECORDING_FORMAT_VERSION,
        session_id: plan.session_filter,
        capture_input: plan.capture_input && !plan.without_input,
        profile: plan.profile,
        event_kinds: plan
            .event_kinds
            .into_iter()
            .filter(|kind| !(plan.without_input && *kind == RecordingEventKind::PaneInputRaw))
            .collect(),
        started_epoch_ms,
        ended_epoch_ms: Some(plan.window.end),
        event_count,
        payload_bytes,
        path: cut_dir.to_string_lossy().to_string(),
        segments,
        total_segment_bytes: 0,
    };

    let (start_offset_ns, end_offset_ns) = plan.window.display_offsets_ns();
    copy_display_tracks_for_cut(&plan.source_dir, &cut_dir, start_offset_ns, end_offset_ns)?;
    copy_owner_client_metadata(&plan.source_dir, &cut_dir)?;

    let mut finalized = summary;
    finalized.total_segment_bytes = compute_total_segment_bytes(&cut_dir, &finalized.segments);
    write_manifest(&cut_dir.join(MANIFEST_FILE_NAME), &finalized)?;
    unfinished.finish();
    Ok(finalized)
}

/// The directory of a cut being written, removed unless the cut is finished.
struct UnfinishedCut {
    dir: Option<PathBuf>,
    owner: Option<ownership::OwnerLock>,
}

impl UnfinishedCut {
    fn own(dir: &Path) -> Result<Self> {
        let mut unfinished = Self {
            dir: Some(dir.to_path_buf()),
            owner: None,
        };
        unfinished.owner = ownership::OwnerLock::create(dir)?;
        Ok(unfinished)
    }

    fn finish(mut self) {
        self.dir = None;
        if let Some(owner) = self.owner.take() {
            owner.finish();
        }
    }
}

impl Drop for UnfinishedCut {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            // Some systems do not remove a directory with an open file.
            self.owner = None;
            if let Err(error) = std::fs::remove_dir_all(&dir) {
                switchy_log::warn!("failed removing unfinished cut {}: {error}", dir.display());
            }
        }
    }
}

/// Resolve a requested window to wall-clock bounds at `now_ms`.
///
/// # Errors
/// Returns an error for a zero-length or inverted window, a window ending in the future, or a
/// last-seconds cut without a configured rolling window.
fn resolve_cut_window(
    window: CutWindow,
    rolling_window_secs: Option<u64>,
    now_ms: u64,
) -> Result<ResolvedCutWindow> {
    let (start_epoch_ms, end_epoch_ms) = match window {
        CutWindow::LastSeconds(seconds) => {
            let seconds = seconds.or(rolling_window_secs).ok_or_else(|| {
                bmux_error::err!("recording cut requires rolling recording mode to be enabled")
            })?;
            if seconds == 0 {
                bmux_error::bail!("recording cut window must be greater than zero seconds")
            }
            (now_ms.saturating_sub(seconds.saturating_mul(1000)), now_ms)
        }
        CutWindow::Range {
            start_epoch_ms,
            end_epoch_ms,
        } => {
            let end_epoch_ms = end_epoch_ms.unwrap_or(now_ms);
            if end_epoch_ms > now_ms {
                bmux_error::bail!(
                    "recording cut end {end_epoch_ms} is in the future (now {now_ms}); cut after it has passed"
                )
            }
            if start_epoch_ms >= end_epoch_ms {
                bmux_error::bail!("recording cut start must be before its end")
            }
            (start_epoch_ms, end_epoch_ms)
        }
    };
    Ok(ResolvedCutWindow {
        start: start_epoch_ms,
        end: end_epoch_ms,
        prepared_at: now_ms,
    })
}

fn normalize_recording_name(name: Option<String>) -> Result<Option<String>> {
    let Some(name) = name else {
        return Ok(None);
    };
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bmux_error::bail!("recording name cannot be empty")
    }
    Ok(Some(trimmed.to_string()))
}

/// What a recording's writer thread owns from the start.
struct WriterFiles {
    owner: Option<ownership::OwnerLock>,
    segment: std::fs::File,
    /// A process capture's live output file.
    raw: Option<BufWriter<std::fs::File>>,
}

struct WriterTask {
    rx: mpsc::Receiver<QueuedEvent>,
    segment: BufWriter<std::fs::File>,
    raw: Option<BufWriter<std::fs::File>>,
    recording_dir: PathBuf,
    manifest_path: PathBuf,
    summary: RecordingSummary,
    event_count: Arc<AtomicU64>,
    payload_bytes: Arc<AtomicU64>,
    segment_mb: usize,
    rolling_window_secs: Option<u64>,
    rolling_segment_max_age_secs: Option<u64>,
    progress: writer_ack::WriterPublisher,
}

/// One run of a recording's writer, and what happens when it fails.
struct WriterRun {
    recording_id: Uuid,
    dir: PathBuf,
    rolling: bool,
    owner: Option<ownership::OwnerLock>,
    failure: Arc<OnceLock<RecordingFailure>>,
    reporter: Option<FailureReporter>,
}

impl WriterRun {
    fn run(
        self,
        task: WriterTask,
        progress: &writer_ack::WriterPublisher,
    ) -> Result<RecordingSummary> {
        let summary = task.summary.clone();
        let written =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Writer::new(task).run()))
                .unwrap_or_else(|_| Err(bmux_error::err!("the recording writer panicked")));
        let error = match written {
            Ok(summary) => {
                if let Some(owner) = self.owner {
                    owner.finish();
                }
                return Ok(summary);
            }
            Err(error) => error,
        };
        // The queue is closed now, so no event waits for this writer any more.
        let reason = format!("{error:#}").chars().take(1024).collect::<String>();
        let failure = self.failure.get_or_init(|| RecordingFailure {
            recording_id: self.recording_id,
            path: self.dir.clone(),
            rolling: self.rolling,
            reason,
            failed_epoch_ms: epoch_millis_now(),
        });
        writer_ack::fail(progress, &failure.reason);
        switchy_log::warn!(
            recording_id = %failure.recording_id,
            reason = %failure.reason,
            "recording failed; what was written before is kept"
        );
        if maintenance::settle_failed(&self.dir, summary, &failure.reason)
            && let Some(owner) = self.owner
        {
            owner.finish();
        }
        if let Some(FailureReporter(report)) = &self.reporter {
            report(failure);
        }
        Err(error)
    }
}

/// The open recording of a writer thread.
struct Writer {
    task: WriterTask,
    segment_name: String,
    segment_index: usize,
    segment_bytes: u64,
    /// When the open segment's first event happened.
    segment_start_wall_ms: Option<u64>,
    /// Closed segments that retention has not removed, with their last event's time.
    closed_segments: VecDeque<(String, u64)>,
    raw_watermark: u64,
    flush_deadline: Option<Instant>,
    written_seq: u64,
}

impl Writer {
    fn new(task: WriterTask) -> Self {
        Self {
            segment_name: task.summary.segments[0].clone(),
            task,
            segment_index: 0,
            segment_bytes: 0,
            segment_start_wall_ms: None,
            closed_segments: VecDeque::new(),
            raw_watermark: 0,
            flush_deadline: None,
            written_seq: 0,
        }
    }

    /// Writes events until every sender is gone.
    fn run(mut self) -> Result<RecordingSummary> {
        loop {
            match self.receive() {
                Ok(event) => self.write(&event)?,
                Err(mpsc::RecvTimeoutError::Timeout) => self.idle()?,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        self.finalize()?;
        Ok(self.task.summary)
    }

    fn receive(&self) -> std::result::Result<QueuedEvent, mpsc::RecvTimeoutError> {
        // Rolling retention has an idle timer. Other recordings arm a single
        // batching deadline only while dirty; idle writers block on events.
        let rx = &self.task.rx;
        if self.task.rolling_window_secs.is_some() {
            rx.recv_timeout(Duration::from_secs(1))
        } else if let Some(deadline) = self.flush_deadline {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        } else {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        }
    }

    fn write(&mut self, event: &QueuedEvent) -> Result<()> {
        self.persist(event)?;
        self.task.event_count.fetch_add(1, Ordering::SeqCst);
        self.task
            .payload_bytes
            .fetch_add(event.payload_bytes, Ordering::SeqCst);
        self.segment_bytes = self.segment_bytes.saturating_add(event.payload_bytes);
        let segment_start_ms = *self
            .segment_start_wall_ms
            .get_or_insert(event.wall_epoch_ms);

        // Periodic flush + manifest update.
        if event.seq.is_multiple_of(128) {
            self.flush()?;
            self.checkpoint()?;
        }

        let limit_bytes = (self.task.segment_mb as u64) * 1024 * 1024;
        let rotate_by_size = limit_bytes > 0 && self.segment_bytes >= limit_bytes;
        let rotate_by_age = self
            .task
            .rolling_segment_max_age_secs
            .is_some_and(|max_age_secs| {
                event.wall_epoch_ms.saturating_sub(segment_start_ms)
                    >= max_age_secs.saturating_mul(1000)
            });
        if rotate_by_size || rotate_by_age {
            self.rotate(event.wall_epoch_ms)?;
        }
        Ok(())
    }

    fn persist(&mut self, event: &QueuedEvent) -> Result<()> {
        write_encoded_frame(&mut self.task.segment, &event.encoded)
            .map_err(|error| bmux_error::err!("recording write_frame failed: {error}"))?;
        self.written_seq = event.seq;
        append_live_output(self.task.raw.as_mut(), event)?;
        self.flush_deadline
            .get_or_insert_with(|| Instant::now() + Duration::from_secs(1));
        if self.task.raw.is_some()
            && event.kind == RecordingEventKind::PaneOutputRaw
            && let Some(data) = &event.live_output
        {
            self.flush()?;
            let watermark = self
                .raw_watermark
                .checked_add(u64::try_from(data.len())?)
                .context("recording raw watermark overflow")?;
            self.raw_watermark = watermark;
            // Both streams are durable before acknowledging output.
            // Input/decorations batch until this boundary or checkpoint;
            // capture EOF is not writer finalization.
            self.task
                .progress
                .send_modify(|state| state.watermark = watermark);
        }
        Ok(())
    }

    /// Flushes the open segment to disk and publishes that every written event is in it.
    fn flush(&mut self) -> Result<()> {
        self.task.segment.flush()?;
        self.task.segment.get_ref().sync_all()?;
        self.flush_deadline = None;
        writer_ack::durable(&self.task.progress, self.written_seq);
        Ok(())
    }

    fn count(&mut self) {
        self.task.summary.event_count = self.task.event_count.load(Ordering::SeqCst);
        self.task.summary.payload_bytes = self.task.payload_bytes.load(Ordering::SeqCst);
    }

    fn checkpoint(&mut self) -> Result<()> {
        self.count();
        write_manifest(&self.task.manifest_path, &self.task.summary)
    }

    /// Closes the open segment, whose last event happened at `end_wall_ms`, and opens the next.
    fn rotate(&mut self, end_wall_ms: u64) -> Result<()> {
        self.flush()?;
        self.segment_index = self.segment_index.saturating_add(1);
        let next = format!("events_{}.bin", self.segment_index);
        self.task.segment = open_next_recording_segment(&self.task.recording_dir, &next)?;
        let closed = std::mem::replace(&mut self.segment_name, next.clone());
        self.closed_segments.push_back((closed, end_wall_ms));
        self.task.summary.segments.push(next);
        self.segment_bytes = 0;
        self.segment_start_wall_ms = None;
        self.retain()?;
        self.checkpoint()
    }

    /// Removes the closed segments that rolling retention no longer keeps.
    fn retain(&mut self) -> Result<()> {
        let Some(window_secs) = self.task.rolling_window_secs else {
            return Ok(());
        };
        prune_closed_segments(
            &self.task.recording_dir,
            &mut self.task.summary,
            &mut self.closed_segments,
            epoch_millis_now(),
            window_secs.saturating_mul(1000),
        )
    }

    fn idle(&mut self) -> Result<()> {
        // Headless readers must observe low-volume startup output too.
        self.flush()?;
        if self.task.rolling_window_secs.is_some() {
            self.retain()?;
            write_manifest(&self.task.manifest_path, &self.task.summary)?;
        }
        Ok(())
    }

    fn finalize(&mut self) -> Result<()> {
        if let Some(raw) = self.task.raw.as_mut() {
            raw.flush()?;
            raw.get_ref().sync_all()?;
        }
        // Final flush and manifest update.
        self.task.segment.flush()?;
        self.task.segment.get_ref().sync_all()?;
        self.count();
        let summary = &mut self.task.summary;
        summary.total_segment_bytes =
            compute_total_segment_bytes(&self.task.recording_dir, &summary.segments);
        summary.ended_epoch_ms = Some(epoch_millis_now());
        write_manifest(&self.task.manifest_path, summary)
    }
}

fn open_next_recording_segment(
    recording_dir: &Path,
    segment_name: &str,
) -> Result<BufWriter<std::fs::File>> {
    let segment_path = recording_dir.join(segment_name);
    let file = crate::platform::open_append(&segment_path)
        .with_context(|| format!("failed opening new segment file {}", segment_path.display()))?;
    Ok(BufWriter::new(file))
}

/// Write an encoded envelope as one length-prefixed frame (as [`write_frame`] does).
fn write_encoded_frame(writer: &mut impl Write, encoded: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(encoded.len()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("frame too large: {} bytes exceeds u32::MAX", encoded.len()),
        )
    })?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(encoded)
}

fn append_live_output(
    raw: Option<&mut BufWriter<std::fs::File>>,
    event: &QueuedEvent,
) -> Result<()> {
    if event.kind == RecordingEventKind::PaneOutputRaw
        && let Some(data) = &event.live_output
        && let Some(raw) = raw
    {
        raw.write_all(data)?;
        raw.flush()?;
        raw.get_ref().sync_all()?;
    }
    Ok(())
}

fn prune_closed_segments(
    recording_dir: &Path,
    summary: &mut RecordingSummary,
    closed_segments: &mut VecDeque<(String, u64)>,
    now_ms: u64,
    window_ms: u64,
) -> Result<()> {
    let cutoff_ms = now_ms.saturating_sub(window_ms);
    let mut removed_any = false;

    while let Some((name, end_ms)) = closed_segments.front().cloned() {
        if end_ms >= cutoff_ms {
            break;
        }
        let _ = closed_segments.pop_front();

        let segment_path = recording_dir.join(&name);
        if let Err(error) = std::fs::remove_file(&segment_path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error).with_context(|| {
                format!("failed removing old segment {}", segment_path.display())
            });
        }

        if let Some(index) = summary.segments.iter().position(|segment| segment == &name) {
            summary.segments.remove(index);
        }
        removed_any = true;
    }

    if removed_any {
        summary.total_segment_bytes = compute_total_segment_bytes(recording_dir, &summary.segments);
    }

    Ok(())
}

/// Compute the total size of all segment files on disk.
fn compute_total_segment_bytes(recording_dir: &Path, segments: &[String]) -> u64 {
    segments
        .iter()
        .map(|name| std::fs::metadata(recording_dir.join(name)).map_or(0, |m| m.len()))
        .sum()
}

fn list_segment_names(recording_dir: &Path) -> Result<Vec<String>> {
    let mut indexed = Vec::new();
    for entry in std::fs::read_dir(recording_dir).with_context(|| {
        format!(
            "failed reading recording directory {}",
            recording_dir.display()
        )
    })? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(rest) = name.strip_prefix("events_") else {
            continue;
        };
        let Some(index_raw) = rest.strip_suffix(".bin") else {
            continue;
        };
        let Ok(index) = index_raw.parse::<u64>() else {
            continue;
        };
        indexed.push((index, name));
    }
    indexed.sort_by_key(|(index, _)| *index);
    Ok(indexed.into_iter().map(|(_, name)| name).collect())
}

#[cfg(test)]
fn read_recording_events(path: &Path) -> Result<Vec<RecordingEventEnvelope>> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("failed reading recording segment {}", path.display()))?;
    let result = read_frames::<RecordingEventEnvelope>(&bytes).map_err(|error| {
        bmux_error::err!(
            "failed parsing recording segment {}: {error}",
            path.display()
        )
    })?;
    Ok(result.frames)
}

/// Whether to go on reading a segment's events.
enum Flow {
    Continue,
    Stop,
}

/// Hand each event of the segment at `path` to `each`, in order, one at a time (a truncated
/// last frame, from a writer that stopped mid-frame, ends the segment).
///
/// # Errors
/// The segment cannot be read, a frame does not decode, or `each` fails.
fn for_each_recording_event(
    path: &Path,
    each: impl FnMut(RecordingEventEnvelope) -> Result<Flow>,
) -> Result<()> {
    match read_segment(path, each)? {
        SegmentEnd::Undecodable { offset, error } => Err(bmux_error::err!(
            "failed parsing recording segment {}: codec deserialize failed at offset {offset}: {error}",
            path.display(),
        )),
        SegmentEnd::Clean | SegmentEnd::Torn { .. } => Ok(()),
    }
}

/// How the events read from a segment ended.
enum SegmentEnd {
    /// At the end of the file, or where the reader stopped.
    Clean,
    /// In a last frame that was not written whole, or in zeros a file system left where data
    /// never arrived. Everything before `valid` is whole.
    Torn { valid: u64 },
    /// At a whole frame that is no event.
    Undecodable { offset: u64, error: String },
}

/// Hand each event of the segment at `path` to `each`, in order, one at a time.
///
/// # Errors
/// The segment cannot be read, or `each` fails.
fn read_segment(
    path: &Path,
    mut each: impl FnMut(RecordingEventEnvelope) -> Result<Flow>,
) -> Result<SegmentEnd> {
    use std::io::Read as _;
    let context = || format!("failed reading recording segment {}", path.display());
    let file = std::fs::File::open(path).with_context(context)?;
    let mut reader = std::io::BufReader::new(file);
    let mut frame = Vec::new();
    let mut offset = 0_u64;
    loop {
        let mut len = [0_u8; 4];
        match read_up_to(&mut reader, &mut len).with_context(context)? {
            0 => return Ok(SegmentEnd::Clean),
            4 => {}
            _ => return Ok(SegmentEnd::Torn { valid: offset }),
        }
        let len = u32::from_le_bytes(len) as usize;
        frame.clear();
        let read = (&mut reader)
            .take(len as u64)
            .read_to_end(&mut frame)
            .with_context(context)?;
        if read < len {
            return Ok(SegmentEnd::Torn { valid: offset });
        }
        // No event encodes to nothing: a zero length is where the data ends.
        if len == 0 {
            return Ok(SegmentEnd::Torn { valid: offset });
        }
        let event: RecordingEventEnvelope = match bmux_codec::from_bytes(&frame) {
            Ok(event) => event,
            Err(error) => {
                return Ok(SegmentEnd::Undecodable {
                    offset: offset + 4,
                    error: error.to_string(),
                });
            }
        };
        offset += 4 + len as u64;
        if matches!(each(event)?, Flow::Stop) {
            return Ok(SegmentEnd::Clean);
        }
    }
}

/// Fill `buffer` as far as the reader goes; returns how far.
fn read_up_to(reader: &mut impl std::io::Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// A cut's segments, written event by event and rotated by payload size.
struct RotatingSegments<'a> {
    recording_dir: &'a Path,
    segment_limit_bytes: u64,
    segment_bytes: u64,
    segment_names: Vec<String>,
    writer: BufWriter<std::fs::File>,
}

impl<'a> RotatingSegments<'a> {
    fn open(recording_dir: &'a Path, segment_mb: usize) -> Result<Self> {
        let segment_name = "events_0.bin".to_string();
        let writer = Self::open_segment(recording_dir, &segment_name)?;
        Ok(Self {
            recording_dir,
            segment_limit_bytes: (segment_mb as u64) * 1024 * 1024,
            segment_bytes: 0,
            segment_names: vec![segment_name],
            writer,
        })
    }

    fn open_segment(recording_dir: &Path, segment_name: &str) -> Result<BufWriter<std::fs::File>> {
        let path = recording_dir.join(segment_name);
        Ok(BufWriter::new(
            crate::platform::open_append(&path).with_context(|| {
                format!("failed opening recording cut segment {}", path.display())
            })?,
        ))
    }

    fn write(&mut self, event: &RecordingEventEnvelope) -> Result<()> {
        write_frame(&mut self.writer, event)
            .map_err(|error| bmux_error::err!("recording cut write_frame failed: {error}"))?;
        self.segment_bytes = self
            .segment_bytes
            .saturating_add(payload_size(&event.payload));
        if self.segment_limit_bytes > 0 && self.segment_bytes >= self.segment_limit_bytes {
            self.writer.flush()?;
            let segment_name = format!("events_{}.bin", self.segment_names.len());
            self.writer = Self::open_segment(self.recording_dir, &segment_name)?;
            self.segment_names.push(segment_name);
            self.segment_bytes = 0;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<String>> {
        self.writer.flush()?;
        Ok(self.segment_names)
    }
}

fn copy_owner_client_metadata(source_dir: &Path, dest_dir: &Path) -> Result<()> {
    let owner_path = source_dir.join("owner-client-id.txt");
    if !owner_path.exists() {
        return Ok(());
    }
    std::fs::copy(&owner_path, dest_dir.join("owner-client-id.txt")).with_context(|| {
        format!(
            "failed copying owner client metadata from {}",
            owner_path.display()
        )
    })?;
    Ok(())
}

fn push_cut_stream_opened_baseline(
    output: &mut Vec<DisplayTrackEnvelope>,
    all_frames: &[DisplayTrackEnvelope],
    kept_first: Option<&DisplayTrackEnvelope>,
) {
    if kept_first.is_some_and(|frame| matches!(frame.event, DisplayTrackEvent::StreamOpened { .. }))
    {
        return;
    }
    if let Some(opened) = all_frames
        .iter()
        .find(|frame| matches!(frame.event, DisplayTrackEvent::StreamOpened { .. }))
        .cloned()
    {
        output.push(DisplayTrackEnvelope {
            mono_ns: 0,
            event: opened.event,
        });
    }
}

fn push_cut_resize_baseline_if_missing(
    output: &mut Vec<DisplayTrackEnvelope>,
    all_frames: &[DisplayTrackEnvelope],
    first_kept_ns: u64,
    kept_has_resize: bool,
) {
    if kept_has_resize {
        return;
    }
    if let Some(resize) = all_frames
        .iter()
        .rev()
        .find(|frame| {
            frame.mono_ns <= first_kept_ns
                && matches!(frame.event, DisplayTrackEvent::Resize { .. })
        })
        .cloned()
    {
        output.push(DisplayTrackEnvelope {
            mono_ns: 0,
            event: resize.event,
        });
    }
}

fn push_cut_full_repaint_baseline_if_needed(
    output: &mut Vec<DisplayTrackEnvelope>,
    all_frames: &[DisplayTrackEnvelope],
    first_kept_ns: u64,
) {
    if first_kept_ns == 0 {
        return;
    }
    let Some((cols, rows)) = display_bounds_at_or_before(all_frames, first_kept_ns) else {
        return;
    };
    let mut terminal_grid = bmux_terminal_grid::TerminalGridStream::new(
        cols.max(1),
        rows.max(1),
        bmux_terminal_grid::GridLimits::default(),
    )
    .expect("recording cut grid dimensions are valid");
    let mut saw_frame_bytes = false;
    for frame in all_frames
        .iter()
        .filter(|frame| frame.mono_ns < first_kept_ns)
    {
        match &frame.event {
            DisplayTrackEvent::Resize { cols, rows } if *cols > 0 && *rows > 0 => {
                let _ = terminal_grid.resize(*cols, *rows);
            }
            DisplayTrackEvent::FrameBytes { data } => {
                terminal_grid.process(data);
                saw_frame_bytes = true;
            }
            _ => {}
        }
    }
    if !saw_frame_bytes {
        return;
    }
    let data = bmux_terminal_grid::full_screen_repaint_bytes(terminal_grid.grid());
    if data.is_empty() {
        return;
    }
    output.push(DisplayTrackEnvelope {
        mono_ns: 0,
        event: DisplayTrackEvent::FrameBytes { data },
    });
}

fn display_bounds_at_or_before(
    all_frames: &[DisplayTrackEnvelope],
    first_kept_ns: u64,
) -> Option<(u16, u16)> {
    let mut bounds = None;
    for frame in all_frames
        .iter()
        .filter(|frame| frame.mono_ns <= first_kept_ns)
    {
        match frame.event {
            DisplayTrackEvent::Resize { cols, rows } if cols > 0 && rows > 0 => {
                bounds = Some((cols, rows));
            }
            DisplayTrackEvent::StreamOpened {
                cell_width_px: Some(cell_width),
                cell_height_px: Some(cell_height),
                window_width_px: Some(window_width),
                window_height_px: Some(window_height),
                ..
            } if cell_width > 0 && cell_height > 0 && window_width > 0 && window_height > 0 => {
                let cols = (window_width / cell_width).max(1);
                let rows = (window_height / cell_height).max(1);
                bounds.get_or_insert((cols, rows));
            }
            _ => {}
        }
    }
    bounds
}

fn push_cut_cursor_snapshot_baseline_if_needed(
    output: &mut Vec<DisplayTrackEnvelope>,
    all_frames: &[DisplayTrackEnvelope],
    kept: &[DisplayTrackEnvelope],
) {
    let Some(first_kept_frame_bytes_ns) = kept.iter().find_map(|frame| {
        matches!(frame.event, DisplayTrackEvent::FrameBytes { .. }).then_some(frame.mono_ns)
    }) else {
        return;
    };

    let first_kept_cursor_snapshot_ns = kept.iter().find_map(|frame| {
        matches!(frame.event, DisplayTrackEvent::CursorSnapshot { .. }).then_some(frame.mono_ns)
    });

    if first_kept_cursor_snapshot_ns
        .is_some_and(|snapshot_ns| snapshot_ns <= first_kept_frame_bytes_ns)
    {
        return;
    }

    let baseline_snapshot = all_frames
        .iter()
        .rev()
        .find(|frame| {
            frame.mono_ns <= first_kept_frame_bytes_ns
                && matches!(frame.event, DisplayTrackEvent::CursorSnapshot { .. })
        })
        .or_else(|| {
            kept.iter()
                .find(|frame| matches!(frame.event, DisplayTrackEvent::CursorSnapshot { .. }))
        });

    if let Some(snapshot) = baseline_snapshot {
        output.push(DisplayTrackEnvelope {
            mono_ns: 0,
            event: snapshot.event.clone(),
        });
    }
}

/// Keep frames from `start_offset_ns` to `end_offset_ns` before the track's latest frame,
/// preceded by the baselines a replayer needs to start there.
fn cut_display_track_frames(
    all_frames: &[DisplayTrackEnvelope],
    start_offset_ns: u64,
    end_offset_ns: u64,
) -> Vec<DisplayTrackEnvelope> {
    if all_frames.is_empty() {
        return Vec::new();
    }

    let last_ns = all_frames.last().map_or(0, |frame| frame.mono_ns);
    let start_ns = last_ns.saturating_sub(start_offset_ns);
    let end_ns = last_ns.saturating_sub(end_offset_ns);
    let mut kept: Vec<DisplayTrackEnvelope> = all_frames
        .iter()
        .filter(|frame| (start_ns..=end_ns).contains(&frame.mono_ns))
        .cloned()
        .collect();
    if kept.is_empty() {
        return Vec::new();
    }

    let first_kept_ns = kept.first().map_or(0, |frame| frame.mono_ns);
    let kept_has_resize = kept
        .iter()
        .any(|frame| matches!(frame.event, DisplayTrackEvent::Resize { .. }));
    let mut output = Vec::new();
    push_cut_stream_opened_baseline(&mut output, all_frames, kept.first());
    push_cut_resize_baseline_if_missing(&mut output, all_frames, first_kept_ns, kept_has_resize);
    push_cut_full_repaint_baseline_if_needed(&mut output, all_frames, first_kept_ns);
    push_cut_cursor_snapshot_baseline_if_needed(&mut output, all_frames, &kept);

    for frame in &mut kept {
        frame.mono_ns = frame.mono_ns.saturating_sub(first_kept_ns);
    }
    output.extend(kept);
    output
}

fn copy_display_tracks_for_cut(
    source_dir: &Path,
    dest_dir: &Path,
    start_offset_ns: u64,
    end_offset_ns: u64,
) -> Result<()> {
    if start_offset_ns <= end_offset_ns {
        return Ok(());
    }
    let mut tracks: BTreeMap<String, Vec<(u64, PathBuf)>> = BTreeMap::new();
    for entry in std::fs::read_dir(source_dir).with_context(|| {
        format!(
            "failed reading recording directory {}",
            source_dir.display()
        )
    })? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let Some((output_name, segment_index)) = parse_display_track_source_name(&name) else {
            continue;
        };
        tracks
            .entry(output_name)
            .or_default()
            .push((segment_index, entry.path()));
    }

    for (output_name, mut segments) in tracks {
        segments.sort_by_key(|(index, _)| *index);
        let mut frames = Vec::new();
        for (_, path) in segments {
            let bytes = std::fs::read(&path)
                .with_context(|| format!("failed reading display track {}", path.display()))?;
            let result = read_frames::<DisplayTrackEnvelope>(&bytes).map_err(|error| {
                bmux_error::err!("failed parsing display track {}: {error}", path.display())
            })?;
            frames.extend(result.frames);
        }
        frames.sort_by_key(|frame| frame.mono_ns);
        let output = cut_display_track_frames(&frames, start_offset_ns, end_offset_ns);

        if output.is_empty() {
            continue;
        }

        let output_path = dest_dir.join(&output_name);
        let mut writer = BufWriter::new(
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&output_path)
                .with_context(|| {
                    format!("failed opening cut display track {}", output_path.display())
                })?,
        );
        for frame in &output {
            write_frame(&mut writer, frame).map_err(|error| {
                bmux_error::err!("failed writing cut display track frame: {error}")
            })?;
        }
        writer.flush()?;
    }
    Ok(())
}

fn parse_display_track_source_name(name: &str) -> Option<(String, u64)> {
    let rest = name.strip_prefix("display-")?.strip_suffix(".bin")?;
    if let Ok(client_id) = rest.parse::<Uuid>() {
        return Some((format!("display-{client_id}.bin"), 0));
    }
    let (client_id_raw, index_raw) = rest.rsplit_once(".part")?;
    let client_id = client_id_raw.parse::<Uuid>().ok()?;
    let index = index_raw.parse::<u64>().ok()?;
    Some((format!("display-{client_id}.bin"), index))
}

fn write_manifest(path: &Path, summary: &RecordingSummary) -> Result<()> {
    write_manifest_with(path, summary, None)
}

/// Write the manifest of a recording its writer did not finish.
fn write_settled_manifest(
    path: &Path,
    summary: &RecordingSummary,
    outcome: RecordingOutcome,
) -> Result<()> {
    let outcome = RecordingOutcome {
        settled_epoch_ms: Some(epoch_millis_now()),
        ..outcome
    };
    write_manifest_with(path, summary, Some(outcome))
}

fn write_manifest_with(
    path: &Path,
    summary: &RecordingSummary,
    outcome: Option<RecordingOutcome>,
) -> Result<()> {
    let payload = Manifest {
        summary: summary.clone(),
        outcome,
    };
    let bytes = serde_json::to_vec_pretty(&payload)?;
    crate::durable::write_atomic(path, &bytes)
        .with_context(|| format!("failed writing recording manifest {}", path.display()))
}

fn read_manifest(path: &Path) -> Result<RecordingSummary> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("failed reading recording manifest {}", path.display()))?;
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    Ok(manifest.summary)
}

/// Approximate content size of a recording payload, used for manifest statistics.
///
/// This measures the size of the primary data fields in each payload variant,
/// not the actual serialized frame size (which includes the 4-byte length prefix
/// and codec envelope overhead). Treat `payload_bytes` in the manifest as
/// an approximate content-size metric, not an exact file-size measurement.
#[allow(clippy::missing_const_for_fn, clippy::cast_possible_truncation)]
fn payload_size(payload: &RecordingPayload) -> u64 {
    match payload {
        RecordingPayload::Bytes { data } | RecordingPayload::Image { data, .. } => {
            data.len() as u64
        }
        RecordingPayload::ServerEvent { .. } => {
            // Estimate: server events are typically small (< 256 bytes).
            // Avoid re-serializing just to measure size.
            128
        }
        RecordingPayload::RequestStart { request_data, .. } => request_data.len() as u64,
        RecordingPayload::RequestDone {
            request_data,
            response_data,
            ..
        } => (request_data.len() + response_data.len()) as u64,
        RecordingPayload::RequestError {
            request_kind,
            message,
            ..
        } => (request_kind.len() + message.len()) as u64,
        RecordingPayload::Custom {
            source,
            name,
            payload,
        } => (source.len() + name.len() + payload.len()) as u64,
    }
}

#[allow(clippy::cast_possible_truncation)]
fn epoch_millis_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::{Manifest, RecordMeta, RecordingPayload, RecordingRuntime};
    use bmux_recording_protocol::{
        DisplayCursorShape, DisplayTrackEnvelope, DisplayTrackEvent, RECORDING_FORMAT_VERSION,
        RecordingEventKind, RecordingProfile, RecordingSummary, read_frames, write_frame,
    };
    use std::fs;
    use std::path::Path;
    use std::path::PathBuf;
    use std::time::Duration;
    use switchy_uuid::Uuid;

    /// Waits until every event recorded so far is flushed to the rolling
    /// segments a cut reads, as the writer publishes it.
    fn wait_until_cuttable(runtime: &RecordingRuntime) {
        let recorded = runtime
            .active
            .as_ref()
            .expect("an active recording")
            .seq
            .load(std::sync::atomic::Ordering::SeqCst);
        let (_, acknowledgment) = runtime.writer_ack.as_ref().expect("a writer");
        bmux_test_support::wait::until("the writer to flush every recorded event", || {
            acknowledgment.borrow().durable_seq >= recorded
        });
    }

    fn temp_dir() -> PathBuf {
        // Nextest runs these fixtures in separate processes: wall-clock samples
        // are not an exclusive directory identity when clocks share resolution.
        let dir = std::env::temp_dir().join(format!("bmux-recording-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("temp dir should be created");
        dir
    }

    /// The events of a recording, read segment by segment.
    fn events_of(summary: &RecordingSummary) -> Vec<super::RecordingEventEnvelope> {
        summary
            .segments
            .iter()
            .flat_map(|segment| {
                super::read_recording_events(&Path::new(&summary.path).join(segment))
                    .expect("segment should be readable")
            })
            .collect()
    }

    #[test]
    fn a_five_mib_image_is_left_out_by_name_and_the_text_after_it_is_kept() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new(root.clone(), 8, 1);
        runtime
            .start(
                None,
                false,
                None,
                RecordingProfile::Full,
                vec![
                    RecordingEventKind::PaneOutputRaw,
                    RecordingEventKind::PaneImage,
                ],
            )
            .unwrap();
        let raw = (0..5 * 1024 * 1024_u32)
            .map(|index| u8::try_from(index % 251).unwrap())
            .collect::<Vec<_>>();
        let output = |data: Vec<u8>| {
            runtime
                .record(
                    RecordingEventKind::PaneOutputRaw,
                    RecordingPayload::Bytes { data },
                    RecordMeta::default(),
                )
                .expect("output is recorded")
        };
        assert!(output(raw.clone()));
        assert!(
            runtime
                .record(
                    RecordingEventKind::PaneImage,
                    RecordingPayload::Image {
                        protocol: 1,
                        position_row: 0,
                        position_col: 0,
                        cell_rows: 40,
                        cell_cols: 100,
                        pixel_width: 1000,
                        pixel_height: 1300,
                        data: raw.clone(),
                    },
                    RecordMeta::default(),
                )
                .expect("an oversized image does not fail the recording")
        );
        assert!(output(b"text after the image".to_vec()));
        assert!(runtime.status().active.is_some());

        let stopped = runtime.stop(None).expect("the recording finishes");
        let events = events_of(&stopped);
        let bytes = events
            .iter()
            .filter_map(|event| match &event.payload {
                RecordingPayload::Bytes { data } => Some(data.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .concat();
        assert_eq!(bytes.len(), raw.len() + b"text after the image".len());
        assert!(bytes.starts_with(&raw) && bytes.ends_with(b"text after the image"));
        let omitted = events
            .iter()
            .find_map(|event| match &event.payload {
                RecordingPayload::Custom {
                    source,
                    name,
                    payload,
                } => Some((event.kind, source.as_str(), name.as_str(), payload)),
                _ => None,
            })
            .expect("the image is named where it was left out");
        assert_eq!(omitted.0, RecordingEventKind::Custom);
        assert_eq!((omitted.1, omitted.2), ("bmux.recording", "event-omitted"));
        let detail: serde_json::Value = serde_json::from_slice(omitted.3).unwrap();
        assert_eq!(detail["kind"], "pane_image");
        assert!(detail["bytes"].as_u64().unwrap() > 5 * 1024 * 1024);
        assert_eq!(
            stopped.event_count,
            events.len() as u64,
            "every kept event is counted"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// Makes the writer of the recording in `dir` fail when it opens its next segment, as it
    /// would on a full disk.
    fn break_next_segment(dir: &str) {
        fs::create_dir(Path::new(dir).join("events_1.bin")).unwrap();
    }

    #[test]
    fn a_writer_that_fails_is_reported_once_and_keeps_what_it_wrote() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new(root.clone(), 1, 1);
        let reported = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let reports = std::sync::Arc::clone(&reported);
        runtime.report_failures(super::FailureReporter::new(move |failure| {
            reports.lock().unwrap().push(failure.clone());
        }));
        let start = |runtime: &mut RecordingRuntime| {
            runtime
                .start(
                    None,
                    false,
                    None,
                    RecordingProfile::Full,
                    vec![RecordingEventKind::PaneOutputRaw],
                )
                .unwrap()
        };
        let started = start(&mut runtime);
        break_next_segment(&started.path);
        record_output(&runtime, b"before");
        record_output(&runtime, &vec![b'x'; 1024 * 1024]);
        bmux_test_support::wait::until("the failure to be reported", || {
            !reported.lock().unwrap().is_empty()
        });

        let failure = runtime.failure().expect("the runtime says so").clone();
        assert_eq!(failure.recording_id, started.id);
        assert!(
            failure.reason.contains("events_1.bin"),
            "{}",
            failure.reason
        );
        assert!(runtime.status().active.is_none(), "it is not active");
        assert!(!runtime.accepts(RecordingEventKind::PaneOutputRaw, RecordMeta::default()));

        // Everything written before is there, and the recording is finished.
        let kept = runtime.list().unwrap().remove(0);
        assert_eq!(kept.event_count, 2);
        assert_eq!(events_of(&kept).len(), 2);
        assert!(kept.ended_epoch_ms.is_some());
        let outcome = super::maintenance::recording_outcome(Path::new(&kept.path)).unwrap();
        assert_eq!(outcome.state, super::RecordingOutcomeState::Failed);
        assert_eq!(outcome.reason, failure.reason);

        let error = runtime.stop(None).unwrap_err().to_string();
        assert!(error.contains(&failure.reason), "{error}");
        assert!(runtime.failure().is_none(), "stopping it ends it");

        // Another recording also replaces a failed one that nobody stopped.
        let started = start(&mut runtime);
        break_next_segment(&started.path);
        record_output(&runtime, &vec![b'x'; 1024 * 1024]);
        bmux_test_support::wait::until("the second failure", || runtime.failure().is_some());
        start(&mut runtime);
        record_output(&runtime, b"after");
        assert_eq!(runtime.stop(None).unwrap().event_count, 1);
        assert_eq!(reported.lock().unwrap().len(), 2, "each failure once");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_failure_the_disk_had_no_room_for_is_not_taken_for_an_interruption() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new(root.clone(), 1, 1);
        let started = runtime
            .start(
                None,
                false,
                None,
                RecordingProfile::Full,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .unwrap();
        // Neither the next segment nor the manifest can be written.
        fs::set_permissions(&started.path, fs::Permissions::from_mode(0o555)).unwrap();
        record_output(&runtime, &vec![b'x'; 1024 * 1024]);
        record_output(&runtime, b"next segment");
        bmux_test_support::wait::until("the failure", || runtime.failure().is_some());
        let reason = runtime.failure().unwrap().reason.clone();
        assert!(runtime.list().unwrap()[0].ended_epoch_ms.is_none());

        // The disk has room again, and a listing settles it before anyone stops it.
        fs::set_permissions(&started.path, fs::Permissions::from_mode(0o755)).unwrap();
        bmux_test_support::wait::until("a listing to settle it", || {
            runtime.list().unwrap()[0].ended_epoch_ms.is_some()
        });
        let outcome = super::maintenance::recording_outcome(Path::new(&started.path)).unwrap();
        assert_eq!(outcome.state, super::RecordingOutcomeState::Failed);
        assert_eq!(outcome.reason, reason);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_start_that_cannot_write_leaves_nothing_behind() {
        let root = temp_dir();
        // No writable root: the recording's directory cannot be made in a file.
        let file = root.join("file");
        fs::write(&file, b"").unwrap();
        let mut runtime = RecordingRuntime::new(file, 1, 1);
        assert!(
            runtime
                .start(None, false, None, RecordingProfile::Full, Vec::new())
                .is_err()
        );
        assert!(runtime.status().active.is_none());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn capture_ready_means_segment_exists_before_return() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new(root.clone(), 8, 1);
        let summary = runtime
            .start(
                None,
                false,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .unwrap();
        assert!(Path::new(&summary.path).join("events_0.bin").is_file());
        runtime.stop(None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    fn write_display_track(path: &Path, frames: &[DisplayTrackEnvelope]) {
        let mut bytes = Vec::new();
        for frame in frames {
            write_frame(&mut bytes, frame).expect("display frame should encode");
        }
        fs::write(path, bytes).expect("display track should write");
    }

    fn read_display_track(path: &Path) -> Vec<DisplayTrackEnvelope> {
        let bytes = fs::read(path).expect("display track should read");
        read_frames::<DisplayTrackEnvelope>(&bytes)
            .expect("display track should decode")
            .frames
    }

    fn stream_opened_frame(mono_ns: u64) -> DisplayTrackEnvelope {
        DisplayTrackEnvelope {
            mono_ns,
            event: DisplayTrackEvent::StreamOpened {
                client_id: Uuid::nil(),
                recording_id: Uuid::nil(),
                cell_width_px: Some(16),
                cell_height_px: Some(35),
                window_width_px: Some(3440),
                window_height_px: Some(2150),
                terminal_profile: None,
            },
        }
    }

    fn resize_frame(mono_ns: u64, cols: u16, rows: u16) -> DisplayTrackEnvelope {
        DisplayTrackEnvelope {
            mono_ns,
            event: DisplayTrackEvent::Resize { cols, rows },
        }
    }

    fn cursor_snapshot_frame(mono_ns: u64, x: u16, y: u16) -> DisplayTrackEnvelope {
        DisplayTrackEnvelope {
            mono_ns,
            event: DisplayTrackEvent::CursorSnapshot {
                x,
                y,
                visible: true,
                shape: DisplayCursorShape::Block,
                blink_enabled: true,
            },
        }
    }

    fn frame_bytes_frame(mono_ns: u64) -> DisplayTrackEnvelope {
        DisplayTrackEnvelope {
            mono_ns,
            event: DisplayTrackEvent::FrameBytes { data: vec![b'x'] },
        }
    }

    // ---------------------------------------------------------------
    // cut_display_track_frames unit tests
    // ---------------------------------------------------------------

    #[test]
    fn cut_empty_input_returns_empty() {
        let result = super::cut_display_track_frames(&[], 10_000_000_000, 0);
        assert_eq!(
            result,
            [] as [bmux_recording_protocol::DisplayTrackEnvelope; 0]
        );
    }

    #[test]
    fn cut_all_frames_within_window() {
        let frames = vec![
            stream_opened_frame(0),
            resize_frame(1_000, 80, 24),
            cursor_snapshot_frame(2_000, 0, 0),
            frame_bytes_frame(3_000),
        ];
        // Window of 1 second easily covers all frames (max mono_ns = 3_000 ns).
        let result = super::cut_display_track_frames(&frames, 1_000_000_000, 0);
        assert_eq!(result.len(), 4);
        // StreamOpened should be first, no extra baselines injected.
        assert!(matches!(
            result[0].event,
            DisplayTrackEvent::StreamOpened { .. }
        ));
        assert!(matches!(
            result[1].event,
            DisplayTrackEvent::Resize { cols: 80, rows: 24 }
        ));
        assert!(matches!(
            result[2].event,
            DisplayTrackEvent::CursorSnapshot { x: 0, y: 0, .. }
        ));
        assert!(matches!(
            result[3].event,
            DisplayTrackEvent::FrameBytes { .. }
        ));
    }

    #[test]
    fn cut_zero_window_keeps_only_last_frame_with_baselines() {
        let frames = vec![
            stream_opened_frame(0),
            resize_frame(1_000, 80, 24),
            cursor_snapshot_frame(2_000, 5, 3),
            frame_bytes_frame(3_000),
        ];
        // Window of 0 ns: cutoff == last_ns, so only the frame at last_ns
        // passes the >= filter, plus injected baselines.
        let result = super::cut_display_track_frames(&frames, 0, 0);
        assert!(
            matches!(result[0].event, DisplayTrackEvent::StreamOpened { .. }),
            "should inject StreamOpened baseline"
        );
        assert!(
            matches!(
                result[1].event,
                DisplayTrackEvent::Resize { cols: 80, rows: 24 }
            ),
            "should inject Resize baseline"
        );
        assert!(
            matches!(
                result[2].event,
                DisplayTrackEvent::CursorSnapshot { x: 5, y: 3, .. }
            ),
            "should inject CursorSnapshot baseline"
        );
        assert!(
            matches!(result[3].event, DisplayTrackEvent::FrameBytes { .. }),
            "should keep the last frame"
        );
        assert_eq!(result.len(), 4);
    }

    #[test]
    fn cut_injects_stream_opened_baseline() {
        // StreamOpened at t=0, frame data at t=30s and t=40s.
        // A 15-second window keeps only the t=40s frame; StreamOpened should
        // be injected as a baseline.
        let frames = vec![
            stream_opened_frame(0),
            resize_frame(1_000, 80, 24),
            cursor_snapshot_frame(2_000, 5, 10),
            frame_bytes_frame(30_000_000_000),
            frame_bytes_frame(40_000_000_000),
        ];
        let result = super::cut_display_track_frames(&frames, 15_000_000_000, 0);
        assert!(
            matches!(result.first(), Some(f) if matches!(f.event, DisplayTrackEvent::StreamOpened { .. })),
            "cut should start with injected StreamOpened baseline"
        );
        // The injected baseline should have mono_ns = 0.
        assert_eq!(result[0].mono_ns, 0);
    }

    #[test]
    fn cut_preserves_stream_opened_when_inside_window() {
        // All events within a tiny time range; window covers everything.
        let frames = vec![
            stream_opened_frame(100),
            resize_frame(200, 80, 24),
            cursor_snapshot_frame(300, 0, 0),
            frame_bytes_frame(400),
        ];
        let result = super::cut_display_track_frames(&frames, 1_000_000_000, 0);
        // Should have exactly one StreamOpened (the original, not a duplicate).
        let opened_count = result
            .iter()
            .filter(|f| matches!(f.event, DisplayTrackEvent::StreamOpened { .. }))
            .count();
        assert_eq!(opened_count, 1);
    }

    #[test]
    fn cut_injects_resize_baseline_when_missing() {
        // Resize at t=1_000 (before window), frames at t=30s and t=40s.
        // 15-second window keeps t=30s+ frames; Resize should be injected.
        let frames = vec![
            stream_opened_frame(0),
            resize_frame(1_000, 120, 40),
            cursor_snapshot_frame(2_000, 10, 5),
            frame_bytes_frame(30_000_000_000),
            frame_bytes_frame(40_000_000_000),
        ];
        let result = super::cut_display_track_frames(&frames, 15_000_000_000, 0);
        let resizes: Vec<(u16, u16)> = result
            .iter()
            .filter_map(|f| match f.event {
                DisplayTrackEvent::Resize { cols, rows } => Some((cols, rows)),
                _ => None,
            })
            .collect();
        assert_eq!(resizes, vec![(120, 40)], "should inject pre-window resize");
        // Injected baseline should have mono_ns = 0.
        let resize_frame = result
            .iter()
            .find(|f| matches!(f.event, DisplayTrackEvent::Resize { .. }))
            .unwrap();
        assert_eq!(resize_frame.mono_ns, 0);
    }

    #[test]
    fn cut_does_not_inject_resize_when_present() {
        // Resize at t=35s is inside the 15-second window (cutoff = 25s).
        let frames = vec![
            stream_opened_frame(0),
            resize_frame(1_000, 80, 24),
            cursor_snapshot_frame(2_000, 0, 0),
            frame_bytes_frame(30_000_000_000),
            resize_frame(35_000_000_000, 120, 40),
            cursor_snapshot_frame(35_000_000_001, 5, 3),
            frame_bytes_frame(40_000_000_000),
        ];
        let result = super::cut_display_track_frames(&frames, 15_000_000_000, 0);
        let resizes: Vec<(u16, u16)> = result
            .iter()
            .filter_map(|f| match f.event {
                DisplayTrackEvent::Resize { cols, rows } => Some((cols, rows)),
                _ => None,
            })
            .collect();
        assert_eq!(
            resizes,
            vec![(120, 40)],
            "only the in-window resize should be present"
        );
    }

    #[test]
    fn cut_injects_cursor_snapshot_baseline_when_missing() {
        // CursorSnapshot at t=2_000 (before window), frames at t=30s and t=40s.
        // 15-second window keeps t=30s+ frames; CursorSnapshot should be injected.
        let frames = vec![
            stream_opened_frame(0),
            resize_frame(1_000, 80, 24),
            cursor_snapshot_frame(2_000, 42, 13),
            frame_bytes_frame(30_000_000_000),
            frame_bytes_frame(40_000_000_000),
        ];
        let result = super::cut_display_track_frames(&frames, 15_000_000_000, 0);
        let snapshots: Vec<(u16, u16)> = result
            .iter()
            .filter_map(|f| match f.event {
                DisplayTrackEvent::CursorSnapshot { x, y, .. } => Some((x, y)),
                _ => None,
            })
            .collect();
        assert_eq!(
            snapshots,
            vec![(42, 13)],
            "should inject pre-window cursor snapshot"
        );
        // Injected baseline should have mono_ns = 0.
        let snapshot_frame = result
            .iter()
            .find(|f| matches!(f.event, DisplayTrackEvent::CursorSnapshot { .. }))
            .unwrap();
        assert_eq!(snapshot_frame.mono_ns, 0);
    }

    #[test]
    fn cut_does_not_inject_cursor_snapshot_when_present_before_first_frame() {
        // CursorSnapshot at t=35s is inside the 15-second window and appears
        // before the first FrameBytes at t=35s+1ns.
        let frames = vec![
            stream_opened_frame(0),
            resize_frame(1_000, 80, 24),
            cursor_snapshot_frame(2_000, 0, 0),
            cursor_snapshot_frame(35_000_000_000, 77, 22),
            frame_bytes_frame(35_000_000_001),
            frame_bytes_frame(40_000_000_000),
        ];
        let result = super::cut_display_track_frames(&frames, 15_000_000_000, 0);
        let snapshots: Vec<(u16, u16)> = result
            .iter()
            .filter_map(|f| match f.event {
                DisplayTrackEvent::CursorSnapshot { x, y, .. } => Some((x, y)),
                _ => None,
            })
            .collect();
        assert_eq!(
            snapshots,
            vec![(77, 22)],
            "only the in-window cursor snapshot should be present"
        );
    }

    #[test]
    fn cut_injects_cursor_snapshot_when_first_snapshot_is_after_first_frame() {
        // CursorSnapshot at t=30s+10us is inside the window but occurs after
        // the first FrameBytes at t=30s, so inject a baseline snapshot.
        let frames = vec![
            stream_opened_frame(0),
            resize_frame(1_000, 80, 24),
            cursor_snapshot_frame(2_000, 5, 3),
            frame_bytes_frame(30_000_000_000),
            cursor_snapshot_frame(30_000_010_000, 77, 22),
            frame_bytes_frame(40_000_000_000),
        ];
        let result = super::cut_display_track_frames(&frames, 15_000_000_000, 0);
        let snapshots: Vec<(u16, u16)> = result
            .iter()
            .filter_map(|f| match f.event {
                DisplayTrackEvent::CursorSnapshot { x, y, .. } => Some((x, y)),
                _ => None,
            })
            .collect();
        assert_eq!(
            snapshots,
            vec![(5, 3), (77, 22)],
            "should prepend baseline snapshot before first frame"
        );
        let first_snapshot = result
            .iter()
            .find(|f| matches!(f.event, DisplayTrackEvent::CursorSnapshot { .. }))
            .expect("snapshot should exist");
        assert_eq!(first_snapshot.mono_ns, 0);
    }

    #[test]
    fn cut_injects_cursor_snapshot_from_earliest_kept_when_no_prior_snapshot_exists() {
        // No CursorSnapshot exists at or before the first in-window frame.
        // Fallback should use the earliest kept snapshot and rebase it to 0.
        let frames = vec![
            stream_opened_frame(0),
            resize_frame(1_000, 80, 24),
            frame_bytes_frame(30_000_000_000),
            cursor_snapshot_frame(35_000_000_000, 77, 22),
            frame_bytes_frame(40_000_000_000),
        ];
        let result = super::cut_display_track_frames(&frames, 15_000_000_000, 0);
        let snapshots: Vec<(u16, u16)> = result
            .iter()
            .filter_map(|f| match f.event {
                DisplayTrackEvent::CursorSnapshot { x, y, .. } => Some((x, y)),
                _ => None,
            })
            .collect();
        assert_eq!(
            snapshots,
            vec![(77, 22), (77, 22)],
            "should inject fallback snapshot and keep original in-window snapshot"
        );
        let first_snapshot = result
            .iter()
            .find(|f| matches!(f.event, DisplayTrackEvent::CursorSnapshot { .. }))
            .expect("snapshot should exist");
        assert_eq!(first_snapshot.mono_ns, 0);
    }

    #[test]
    fn cut_rebases_mono_ns_to_zero() {
        // Events at t=20s, t=30s, t=40s.  15-second window (cutoff=25s)
        // keeps t=30s and t=40s.  After rebasing, they should be at 0 and 10s.
        let frames = vec![
            stream_opened_frame(0),
            resize_frame(1_000, 80, 24),
            cursor_snapshot_frame(2_000, 0, 0),
            frame_bytes_frame(20_000_000_000),
            frame_bytes_frame(30_000_000_000),
            frame_bytes_frame(40_000_000_000),
        ];
        let result = super::cut_display_track_frames(&frames, 15_000_000_000, 0);
        // Baselines are injected at mono_ns = 0.
        // Kept frames should be rebased: first_kept_ns = 30_000_000_000.
        let kept_timestamps: Vec<u64> = result.iter().map(|f| f.mono_ns).collect();
        // StreamOpened baseline, Resize baseline, full repaint baseline,
        // CursorSnapshot baseline, then two rebased FrameBytes at 0 and
        // 10_000_000_000.
        assert_eq!(
            kept_timestamps,
            vec![0, 0, 0, 0, 0, 10_000_000_000],
            "kept frames should be rebased relative to first_kept_ns"
        );
    }

    #[test]
    fn cut_injects_full_repaint_baseline_from_precut_frames() {
        let frames = vec![
            stream_opened_frame(0),
            resize_frame(1_000, 80, 24),
            DisplayTrackEnvelope {
                mono_ns: 2_000,
                event: DisplayTrackEvent::FrameBytes {
                    data: b"hello before cut".to_vec(),
                },
            },
            DisplayTrackEnvelope {
                mono_ns: 30_000_000_000,
                event: DisplayTrackEvent::FrameBytes {
                    data: b" after".to_vec(),
                },
            },
        ];

        let result = super::cut_display_track_frames(&frames, 15_000_000_000, 0);
        let repaint = result
            .iter()
            .find_map(|frame| match &frame.event {
                DisplayTrackEvent::FrameBytes { data } if frame.mono_ns == 0 => Some(data),
                _ => None,
            })
            .expect("cut should inject a repaint frame at t=0");
        let mut grid = bmux_terminal_grid::TerminalGridStream::new(
            80,
            24,
            bmux_terminal_grid::GridLimits::default(),
        )
        .expect("test grid dimensions are valid");
        grid.process(repaint);
        assert!(
            bmux_terminal_grid::visible_text(grid.grid(), 0, grid.grid().height())
                .contains("hello before cut"),
            "repaint baseline should carry visible pre-cut content"
        );
    }

    #[test]
    fn start_record_stop_persists_manifest() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new(root.clone(), 64, 30);
        let summary = runtime
            .start(
                None,
                true,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .expect("recording should start");
        runtime
            .record(
                RecordingEventKind::PaneOutputRaw,
                RecordingPayload::Bytes {
                    data: b"hello".to_vec(),
                },
                RecordMeta {
                    session_id: Some(Uuid::new_v4()),
                    pane_id: Some(Uuid::new_v4()),
                    client_id: None,
                },
            )
            .expect("event should record");
        let stopped = runtime.stop(None).expect("recording should stop");
        assert_eq!(stopped.id, summary.id);
        assert!(stopped.ended_epoch_ms.is_some());
        assert!(stopped.event_count >= 1);
        assert!(
            root.join(stopped.id.to_string())
                .join("manifest.json")
                .exists(),
            "manifest should exist"
        );
    }

    #[test]
    fn start_with_name_persists_name() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new(root.clone(), 64, 30);
        let summary = runtime
            .start(
                None,
                true,
                Some("startup-regression".to_string()),
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .expect("recording should start");
        let stopped = runtime
            .stop(Some(summary.id))
            .expect("recording should stop");
        assert_eq!(stopped.name.as_deref(), Some("startup-regression"));
        let manifest_summary = super::read_manifest(
            &root
                .join(summary.id.to_string())
                .join(super::MANIFEST_FILE_NAME),
        )
        .expect("manifest should parse");
        assert_eq!(manifest_summary.name.as_deref(), Some("startup-regression"));
    }

    #[test]
    fn no_capture_input_suppresses_input_events() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new(root, 64, 30);
        runtime
            .start(
                None,
                false,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneInputRaw],
            )
            .expect("recording should start");
        runtime
            .record(
                RecordingEventKind::PaneInputRaw,
                RecordingPayload::Bytes {
                    data: b"secret".to_vec(),
                },
                RecordMeta {
                    session_id: Some(Uuid::new_v4()),
                    pane_id: Some(Uuid::new_v4()),
                    client_id: Some(Uuid::new_v4()),
                },
            )
            .expect("record should no-op without failure");
        let stopped = runtime.stop(None).expect("recording should stop");
        assert_eq!(stopped.event_count, 0);
    }

    #[test]
    fn delete_removes_manifest_directory() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new(root.clone(), 64, 30);
        let summary = runtime
            .start(
                None,
                true,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .expect("recording should start");
        runtime
            .stop(Some(summary.id))
            .expect("recording should stop");

        let deleted = runtime.delete(summary.id).expect("recording should delete");
        assert_eq!(deleted.id, summary.id);
        assert!(!root.join(summary.id.to_string()).exists());
    }

    #[test]
    fn delete_all_stops_active_and_removes_recordings() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new(root, 64, 30);
        let active = runtime
            .start(
                None,
                true,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .expect("first recording should start");
        let second = runtime
            .start(
                None,
                true,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .err();
        assert!(second.is_some(), "second concurrent recording should fail");

        let _ = runtime
            .stop(Some(active.id))
            .expect("active recording should stop");
        let _ = runtime
            .start(
                None,
                true,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .expect("new active should start");

        let deleted_count = runtime.delete_all().expect("delete all should succeed");
        assert_eq!(deleted_count, 2);
        assert!(runtime.status().active.is_none());
        assert_eq!(
            runtime.list().expect("list should succeed"),
            [] as [bmux_recording_protocol::RecordingSummary; 0]
        );
    }

    #[test]
    fn segment_rotation_creates_files() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new(root.clone(), 64, 30);

        let summary = runtime
            .start(
                None,
                true,
                None,
                RecordingProfile::Full,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .expect("start recording");
        assert_eq!(summary.segments, vec!["events_0.bin"]);

        // Write some events.
        runtime
            .record(
                RecordingEventKind::PaneOutputRaw,
                RecordingPayload::Bytes {
                    data: b"hello".to_vec(),
                },
                RecordMeta {
                    session_id: None,
                    pane_id: None,
                    client_id: None,
                },
            )
            .unwrap();

        let stopped = runtime.stop(None).expect("stop recording");
        assert!(stopped.event_count >= 1);
        assert_ne!(stopped.segments, [] as [std::string::String; 0]);
        // Verify the first segment file exists on disk.
        let seg_path = root.join(stopped.id.to_string()).join(&stopped.segments[0]);
        assert!(
            seg_path.exists(),
            "segment file should exist: {}",
            seg_path.display()
        );
    }

    #[test]
    fn prune_old_recordings_deletes_expired() {
        let root = temp_dir();

        let rec_id = Uuid::new_v4();
        let rec_dir = root.join(rec_id.to_string());
        std::fs::create_dir_all(&rec_dir).unwrap();
        let summary = RecordingSummary {
            id: rec_id,
            name: None,
            format_version: RECORDING_FORMAT_VERSION,
            session_id: None,
            capture_input: true,
            profile: RecordingProfile::Full,
            event_kinds: vec![],
            started_epoch_ms: 1,
            ended_epoch_ms: Some(1_000_000),
            event_count: 0,
            payload_bytes: 0,
            path: rec_dir.to_string_lossy().to_string(),
            segments: vec!["events_0.bin".to_string()],
            total_segment_bytes: 0,
        };
        let manifest = Manifest {
            summary,
            outcome: None,
        };
        std::fs::write(
            rec_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let deleted = super::prune_old_recordings(&root, 1).unwrap();
        assert_eq!(deleted, 1);
        assert!(!rec_dir.exists());
    }

    #[test]
    fn prune_skips_active_recordings() {
        let root = temp_dir();

        let rec_id = Uuid::new_v4();
        let rec_dir = root.join(rec_id.to_string());
        std::fs::create_dir_all(&rec_dir).unwrap();
        let summary = RecordingSummary {
            id: rec_id,
            name: None,
            format_version: RECORDING_FORMAT_VERSION,
            session_id: None,
            capture_input: true,
            profile: RecordingProfile::Full,
            event_kinds: vec![],
            started_epoch_ms: 1,
            ended_epoch_ms: None,
            event_count: 0,
            payload_bytes: 0,
            path: rec_dir.to_string_lossy().to_string(),
            segments: vec!["events_0.bin".to_string()],
            total_segment_bytes: 0,
        };
        let manifest = Manifest {
            summary,
            outcome: None,
        };
        std::fs::write(
            rec_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let deleted = super::prune_old_recordings(&root, 1).unwrap();
        assert_eq!(deleted, 0);
        assert!(rec_dir.exists());
    }

    /// The process the test below kills: it records until then. Does nothing when run as a test.
    #[test]
    fn records_until_killed() {
        let Some(root) = std::env::var_os("BMUX_TEST_RECORD_UNTIL_KILLED") else {
            return;
        };
        let mut runtime = RecordingRuntime::new(PathBuf::from(root), 8, 1);
        runtime
            .start(
                None,
                false,
                None,
                RecordingProfile::Full,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .unwrap();
        // Longer than the test waits, and not for ever if nobody kills it.
        let deadline = std::time::Instant::now() + Duration::from_mins(5);
        while std::time::Instant::now() < deadline {
            record_output(&runtime, b"line\n");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn record_output(runtime: &RecordingRuntime, data: &[u8]) {
        let recorded = runtime
            .record(
                RecordingEventKind::PaneOutputRaw,
                RecordingPayload::Bytes {
                    data: data.to_vec(),
                },
                RecordMeta::default(),
            )
            .expect("output is recorded");
        assert!(recorded, "output is accepted");
    }

    /// A child process that ends with the test, also with one that fails.
    struct KilledOnDrop(std::process::Child);

    impl KilledOnDrop {
        fn kill(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl Drop for KilledOnDrop {
        fn drop(&mut self) {
            self.kill();
        }
    }

    #[test]
    fn a_recording_whose_server_was_killed_is_marked_interrupted() {
        let root = temp_dir();
        let server = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "recording_runtime::tests::records_until_killed",
                "--nocapture",
            ])
            .env("BMUX_TEST_RECORD_UNTIL_KILLED", &root)
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("the recording process starts");
        let mut server = KilledOnDrop(server);
        let recorded = || {
            super::maintenance::list_recordings(&root)
                .unwrap()
                .into_iter()
                .next()
        };
        bmux_test_support::wait::until("the process to write events", || {
            recorded().is_some_and(|recording| recording.event_count >= 128)
        });

        // Its server runs: neither settled, nor pruned, nor deleted.
        let live = recorded().unwrap();
        assert_eq!(live.ended_epoch_ms, None);
        assert_eq!(super::prune_old_recordings(&root, 1).unwrap(), 0);
        let mut other_server = RecordingRuntime::new(root.clone(), 8, 1);
        assert_eq!(other_server.delete_all().unwrap(), 0);
        let refused = other_server.delete(live.id).unwrap_err();
        assert!(refused.to_string().contains("running server"), "{refused}");

        server.kill();
        let dir = root.join(live.id.to_string());
        let segment = dir.join("events_0.bin");
        // The kill may leave any part of a frame; make sure there is one.
        let mut torn = fs::OpenOptions::new().append(true).open(&segment).unwrap();
        std::io::Write::write_all(&mut torn, &[200, 0, 0, 0, 1, 2, 3]).unwrap();
        drop(torn);

        assert_eq!(super::prune_old_recordings(&root, 1).unwrap(), 0);
        let settled = recorded().unwrap();
        let events = events_of(&settled);
        assert_eq!(settled.event_count, events.len() as u64);
        assert!(settled.event_count >= live.event_count);
        assert_eq!(
            settled.ended_epoch_ms,
            events.last().map(|event| event.wall_epoch_ms),
            "it ended at its last event"
        );
        assert_eq!(
            super::maintenance::recording_outcome(&dir).map(|outcome| outcome.state),
            Some(super::RecordingOutcomeState::Interrupted)
        );
        let bytes = fs::read(&segment).unwrap();
        assert_eq!(
            read_frames::<super::RecordingEventEnvelope>(&bytes)
                .unwrap()
                .bytes_remaining,
            0,
            "the torn frame is cut off"
        );

        // It is pruned like any other, but its time counts from when it was marked: one that
        // ended long before is listed first.
        let manifest = dir.join("manifest.json");
        let mut old: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        old["summary"]["ended_epoch_ms"] = 1.into();
        fs::write(&manifest, serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(super::prune_old_recordings(&root, 1).unwrap(), 0);
        old["outcome"]["settled_epoch_ms"] = 1.into();
        fs::write(&manifest, serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(super::prune_old_recordings(&root, 1).unwrap(), 1);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    /// Make everything in `dir`, and `dir`, last changed two days ago.
    fn age(dir: &Path) {
        let old = std::time::SystemTime::now() - Duration::from_hours(48);
        let paths = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .chain([dir.to_path_buf()]);
        for path in paths {
            fs::File::open(path).unwrap().set_modified(old).unwrap();
        }
    }

    #[test]
    fn a_recording_of_an_older_server_is_settled_once_it_was_quiet_for_a_day() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new(root.clone(), 8, 1);
        let started = runtime
            .start(
                None,
                false,
                None,
                RecordingProfile::Full,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .unwrap();
        runtime.stop(None).unwrap();
        // As an older server leaves it when killed: unfinished, and without a lock file.
        let dir = root.join(started.id.to_string());
        super::write_manifest(&dir.join("manifest.json"), &started).unwrap();
        let ended = || super::maintenance::list_recordings(&root).unwrap()[0].ended_epoch_ms;
        assert_eq!(ended(), None, "its server may still run");
        age(&dir);
        assert_eq!(ended(), Some(started.started_epoch_ms));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn maintenance_removes_what_failed_cuts_left_and_nothing_else() {
        let root = temp_dir();
        let abandoned = |files: &[&str]| {
            let dir = root.join(Uuid::new_v4().to_string());
            fs::create_dir(&dir).unwrap();
            for file in files {
                fs::write(dir.join(file), b"x").unwrap();
            }
            dir
        };
        let old_cut = abandoned(&["events_0.bin", "owner.lock"]);
        let older_cut = abandoned(&["events_0.bin"]);
        let unrelated = abandoned(&["events_0.bin", "notes.txt"]);
        for dir in [&old_cut, &older_cut, &unrelated] {
            age(dir);
        }
        let new_cut = abandoned(&["events_0.bin", "owner.lock"]);
        let removed = root.join(".deleted-by-a-killed-server");
        fs::create_dir(&removed).unwrap();

        assert_eq!(super::prune_old_recordings(&root, 0).unwrap(), 0);
        for (dir, kept) in [
            (old_cut, false),
            (older_cut, false),
            (removed, false),
            (unrelated, true),
            (new_cut, true),
        ] {
            assert_eq!(dir.exists(), kept, "{}", dir.display());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prune_zero_retention_keeps_all() {
        let root = temp_dir();

        let rec_id = Uuid::new_v4();
        let rec_dir = root.join(rec_id.to_string());
        std::fs::create_dir_all(&rec_dir).unwrap();
        let summary = RecordingSummary {
            id: rec_id,
            name: None,
            format_version: RECORDING_FORMAT_VERSION,
            session_id: None,
            capture_input: true,
            profile: RecordingProfile::Full,
            event_kinds: vec![],
            started_epoch_ms: 1,
            ended_epoch_ms: Some(1_000_000),
            event_count: 0,
            payload_bytes: 0,
            path: rec_dir.to_string_lossy().to_string(),
            segments: vec!["events_0.bin".to_string()],
            total_segment_bytes: 0,
        };
        let manifest = Manifest {
            summary,
            outcome: None,
        };
        std::fs::write(
            rec_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let deleted = super::prune_old_recordings(&root, 0).unwrap();
        assert_eq!(deleted, 0);
        assert!(rec_dir.exists());
    }

    #[test]
    fn copy_display_tracks_for_cut_injects_baseline_resize_when_window_has_none() {
        let root = temp_dir();
        let source_dir = root.join("source");
        let cut_dir = root.join("cut");
        fs::create_dir_all(&source_dir).expect("source dir should exist");
        fs::create_dir_all(&cut_dir).expect("cut dir should exist");

        let client_id = Uuid::new_v4();
        let display_name = format!("display-{client_id}.bin");
        write_display_track(
            &source_dir.join(&display_name),
            &[
                stream_opened_frame(0),
                resize_frame(1_000, 215, 61),
                DisplayTrackEnvelope {
                    mono_ns: 30_000_000_000,
                    event: DisplayTrackEvent::FrameBytes { data: vec![b'x'] },
                },
                cursor_snapshot_frame(39_000_000_000, 213, 57),
                DisplayTrackEnvelope {
                    mono_ns: 40_000_000_000,
                    event: DisplayTrackEvent::StreamClosed,
                },
            ],
        );

        super::copy_display_tracks_for_cut(&source_dir, &cut_dir, 10_000_000_000, 0)
            .expect("display track copy should succeed");

        let cut_frames = read_display_track(&cut_dir.join(display_name));
        assert!(
            matches!(cut_frames.first(), Some(frame) if matches!(frame.event, DisplayTrackEvent::StreamOpened { .. })),
            "cut track should start with stream_opened"
        );
        assert!(
            matches!(cut_frames.get(1), Some(frame) if matches!(frame.event, DisplayTrackEvent::Resize { cols: 215, rows: 61 })),
            "cut track should include injected baseline resize"
        );
        let resize_count = cut_frames
            .iter()
            .filter(|frame| matches!(frame.event, DisplayTrackEvent::Resize { .. }))
            .count();
        assert_eq!(resize_count, 1);
    }

    #[test]
    fn copy_display_tracks_for_cut_does_not_duplicate_resize_when_window_has_one() {
        let root = temp_dir();
        let source_dir = root.join("source");
        let cut_dir = root.join("cut");
        fs::create_dir_all(&source_dir).expect("source dir should exist");
        fs::create_dir_all(&cut_dir).expect("cut dir should exist");

        let client_id = Uuid::new_v4();
        let display_name = format!("display-{client_id}.bin");
        write_display_track(
            &source_dir.join(&display_name),
            &[
                stream_opened_frame(0),
                resize_frame(1_000, 215, 61),
                DisplayTrackEnvelope {
                    mono_ns: 30_000_000_000,
                    event: DisplayTrackEvent::FrameBytes { data: vec![b'x'] },
                },
                resize_frame(39_500_000_000, 120, 40),
                cursor_snapshot_frame(39_700_000_000, 118, 38),
                DisplayTrackEnvelope {
                    mono_ns: 40_000_000_000,
                    event: DisplayTrackEvent::StreamClosed,
                },
            ],
        );

        super::copy_display_tracks_for_cut(&source_dir, &cut_dir, 10_000_000_000, 0)
            .expect("display track copy should succeed");

        let cut_frames = read_display_track(&cut_dir.join(display_name));
        let resize_values: Vec<(u16, u16)> = cut_frames
            .iter()
            .filter_map(|frame| match frame.event {
                DisplayTrackEvent::Resize { cols, rows } => Some((cols, rows)),
                _ => None,
            })
            .collect();
        assert_eq!(resize_values, vec![(120, 40)]);
    }

    #[test]
    fn rolling_cut_writes_completed_recording() {
        let root = temp_dir();
        let rolling_root = root.join(".rolling");
        let cut_root = root.join("cuts");

        let mut runtime = RecordingRuntime::new_rolling(rolling_root, 64, 300);
        runtime
            .start(
                None,
                true,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .expect("rolling recording should start");

        runtime
            .record(
                RecordingEventKind::PaneOutputRaw,
                RecordingPayload::Bytes {
                    data: b"hello".to_vec(),
                },
                RecordMeta {
                    session_id: None,
                    pane_id: None,
                    client_id: None,
                },
            )
            .expect("rolling event should be accepted");

        wait_until_cuttable(&runtime);

        let cut = runtime
            .cut(&cut_root, super::CutWindow::LastSeconds(None), None, false)
            .expect("rolling cut should succeed");
        assert!(cut.ended_epoch_ms.is_some());
        assert!(cut.event_count >= 1);
        assert!(
            cut_root
                .join(cut.id.to_string())
                .join("manifest.json")
                .exists(),
            "cut manifest should exist"
        );

        let _ = runtime.stop(None).expect("rolling recording should stop");
    }

    #[test]
    fn rolling_start_removes_runs_earlier_servers_left_behind() {
        let root = temp_dir();
        let rolling_root = root.join(".rolling").join("scope");
        let orphan = rolling_root.join(Uuid::new_v4().to_string());
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("events_0.bin"), b"stale").unwrap();
        let unrelated_dir = rolling_root.join("not-a-run");
        std::fs::create_dir_all(&unrelated_dir).unwrap();
        let unrelated_file = rolling_root.join(Uuid::new_v4().to_string());
        std::fs::write(&unrelated_file, b"file").unwrap();

        let mut runtime = RecordingRuntime::new_rolling(rolling_root.clone(), 64, 300);
        let first = runtime
            .start(
                None,
                false,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .expect("rolling recording should start");
        assert!(!orphan.exists(), "an orphaned run is removed");
        assert!(unrelated_dir.exists(), "only recording directories go");
        assert!(unrelated_file.exists(), "files are left alone");
        let first_dir = rolling_root.join(first.id.to_string());
        assert!(first_dir.is_dir());
        let _ = runtime.stop(None).expect("rolling recording should stop");

        // Runs this runtime made itself are not orphans.
        let second = runtime
            .start(
                None,
                false,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .expect("rolling recording should restart");
        assert!(first_dir.is_dir());
        assert!(rolling_root.join(second.id.to_string()).is_dir());
        let _ = runtime.stop(None).expect("rolling recording should stop");
    }

    #[test]
    fn manual_start_keeps_existing_recordings() {
        let root = temp_dir();
        let kept = root.join(Uuid::new_v4().to_string());
        std::fs::create_dir_all(&kept).unwrap();
        let mut runtime = RecordingRuntime::new(root, 64, 30);
        runtime
            .start(
                None,
                false,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .expect("recording should start");
        assert!(kept.is_dir());
        let _ = runtime.stop(None).expect("recording should stop");
    }

    #[test]
    fn cut_windows_resolve_against_the_wall_clock() {
        let now = 1_000_000;
        let last = super::resolve_cut_window(super::CutWindow::LastSeconds(Some(30)), None, now)
            .expect("last seconds");
        assert_eq!((last.start, last.end), (now - 30_000, now));
        let rolling = super::resolve_cut_window(super::CutWindow::LastSeconds(None), Some(60), now)
            .expect("rolling window");
        assert_eq!(rolling.start, now - 60_000);

        let range = super::CutWindow::Range {
            start_epoch_ms: now - 5_000,
            end_epoch_ms: Some(now - 1_000),
        };
        let range = super::resolve_cut_window(range, Some(60), now).expect("range");
        assert_eq!((range.start, range.end), (now - 5_000, now - 1_000));
        assert_eq!(
            range.display_offsets_ns(),
            (5_000_000_000, 1_000_000_000),
            "display tracks measure the range back from their latest frame"
        );

        let open_ended = super::CutWindow::Range {
            start_epoch_ms: now - 5_000,
            end_epoch_ms: None,
        };
        assert_eq!(
            super::resolve_cut_window(open_ended, None, now)
                .expect("open-ended range")
                .end,
            now
        );

        for invalid in [
            super::CutWindow::LastSeconds(Some(0)),
            super::CutWindow::LastSeconds(None),
            super::CutWindow::Range {
                start_epoch_ms: now - 1_000,
                end_epoch_ms: Some(now + 1),
            },
            super::CutWindow::Range {
                start_epoch_ms: now - 1_000,
                end_epoch_ms: Some(now - 1_000),
            },
        ] {
            assert!(
                super::resolve_cut_window(invalid, None, now).is_err(),
                "{invalid:?} should be rejected"
            );
        }
    }

    #[test]
    fn display_cut_keeps_only_frames_inside_a_closed_range() {
        let frames = vec![
            stream_opened_frame(0),
            resize_frame(1_000, 80, 24),
            cursor_snapshot_frame(2_000, 0, 0),
            frame_bytes_frame(10_000_000_000),
            frame_bytes_frame(20_000_000_000),
            frame_bytes_frame(30_000_000_000),
            frame_bytes_frame(40_000_000_000),
        ];
        // From 25s to 15s before the latest frame: [15s, 25s].
        let result = super::cut_display_track_frames(&frames, 25_000_000_000, 15_000_000_000);
        let content: Vec<u64> = result
            .iter()
            .filter(|frame| matches!(frame.event, DisplayTrackEvent::FrameBytes { .. }))
            .map(|frame| frame.mono_ns)
            .collect();
        // The full-repaint baseline plus the 20s frame, rebased to 0.
        assert_eq!(content, vec![0, 0]);
        assert!(
            result.iter().all(|frame| frame.mono_ns == 0),
            "nothing after the range end may be kept"
        );
    }

    #[test]
    fn rolling_range_cut_keeps_only_events_inside_the_range() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new_rolling(root.join(".rolling"), 64, 300);
        runtime
            .start(
                None,
                true,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .expect("rolling recording should start");
        let record = |data: &[u8]| {
            runtime
                .record(
                    RecordingEventKind::PaneOutputRaw,
                    RecordingPayload::Bytes {
                        data: data.to_vec(),
                    },
                    RecordMeta {
                        session_id: None,
                        pane_id: None,
                        client_id: None,
                    },
                )
                .expect("rolling event should be accepted");
        };

        record(b"before");
        std::thread::sleep(Duration::from_millis(50));
        let start = super::epoch_millis_now();
        std::thread::sleep(Duration::from_millis(5));
        record(b"inside");
        std::thread::sleep(Duration::from_millis(5));
        let end = super::epoch_millis_now();
        std::thread::sleep(Duration::from_millis(50));
        record(b"after");
        wait_until_cuttable(&runtime);

        let cut = runtime
            .cut(
                &root.join("cuts"),
                super::CutWindow::Range {
                    start_epoch_ms: start,
                    end_epoch_ms: Some(end),
                },
                None,
                false,
            )
            .expect("range cut should succeed");
        assert_eq!(
            cut.event_count, 1,
            "only the event inside the range is kept"
        );
        assert_eq!(cut.ended_epoch_ms, Some(end));
        assert!(cut.started_epoch_ms >= start);

        let _ = runtime.stop(None).expect("rolling recording should stop");
    }

    /// A cut streams the window's events from segment to segment: events outside the window
    /// and a truncated last frame are left out, the kept ones renumbered from one and rebased to
    /// the first, and the output rotated by size.
    #[test]
    fn a_cut_streams_events_across_segments() {
        let root = temp_dir();
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        let event = |seq: u64, wall: u64, bytes: usize| super::RecordingEventEnvelope {
            seq,
            mono_ns: seq * 1_000,
            wall_epoch_ms: wall,
            session_id: None,
            pane_id: None,
            client_id: None,
            kind: RecordingEventKind::PaneOutputRaw,
            payload: RecordingPayload::Bytes {
                data: vec![u8::try_from(seq).unwrap(); bytes],
            },
        };
        for (segment, range) in [(0_u64, 1..=4_u64), (1, 5..=8)] {
            let mut file = fs::File::create(source.join(format!("events_{segment}.bin"))).unwrap();
            for seq in range {
                write_frame(&mut file, &event(seq, 100 + seq, 600 * 1024)).unwrap();
            }
            if segment == 1 {
                // A writer stopped mid-frame.
                std::io::Write::write_all(&mut file, &[9, 9, 0, 0, 1]).unwrap();
            }
        }
        let plan = super::RecordingCutPlan {
            source_dir: source,
            output_root: root.join("cuts"),
            name: None,
            window: super::ResolvedCutWindow {
                start: 103,
                end: 107,
                prepared_at: 110,
            },
            segment_mb: 1,
            session_filter: None,
            capture_input: false,
            without_input: false,
            profile: RecordingProfile::Functional,
            event_kinds: vec![RecordingEventKind::PaneOutputRaw],
        };
        let cut = super::execute_recording_cut(plan).expect("the cut succeeds");
        assert_eq!(cut.event_count, 5);
        assert_eq!(cut.started_epoch_ms, 103);
        assert_eq!(cut.payload_bytes, 5 * 600 * 1024);
        assert_eq!(cut.segments.len(), 3, "rotated by size: {:?}", cut.segments);
        let events = cut
            .segments
            .iter()
            .flat_map(|segment| {
                super::read_recording_events(&Path::new(&cut.path).join(segment)).unwrap()
            })
            .collect::<Vec<_>>();
        let kept = events
            .iter()
            .map(|event| (event.seq, event.mono_ns, event.wall_epoch_ms))
            .collect::<Vec<_>>();
        assert_eq!(
            kept,
            vec![
                (1, 0, 103),
                (2, 1_000, 104),
                (3, 2_000, 105),
                (4, 3_000, 106),
                (5, 4_000, 107)
            ]
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rolling_cut_with_name_persists_name() {
        let root = temp_dir();
        let rolling_root = root.join(".rolling");
        let cut_root = root.join("cuts");

        let mut runtime = RecordingRuntime::new_rolling(rolling_root, 64, 300);
        runtime
            .start(
                None,
                true,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .expect("rolling recording should start");
        runtime
            .record(
                RecordingEventKind::PaneOutputRaw,
                RecordingPayload::Bytes {
                    data: b"hello".to_vec(),
                },
                RecordMeta {
                    session_id: None,
                    pane_id: None,
                    client_id: None,
                },
            )
            .expect("rolling event should be accepted");
        wait_until_cuttable(&runtime);

        let cut = runtime
            .cut(
                &cut_root,
                super::CutWindow::LastSeconds(None),
                Some("look-at-this-one".to_string()),
                false,
            )
            .expect("rolling cut should succeed");
        assert_eq!(cut.name.as_deref(), Some("look-at-this-one"));

        let _ = runtime.stop(None).expect("rolling recording should stop");
    }

    #[test]
    fn rolling_cut_without_input_keeps_output_and_leaves_out_typed_bytes() {
        let root = temp_dir();
        let cut_root = root.join("cuts");
        let mut runtime = RecordingRuntime::new_rolling(root.join(".rolling"), 64, 300);
        runtime
            .start(
                None,
                true,
                None,
                RecordingProfile::Functional,
                vec![
                    RecordingEventKind::PaneInputRaw,
                    RecordingEventKind::PaneOutputRaw,
                ],
            )
            .expect("rolling recording should start");
        let meta = || RecordMeta {
            session_id: None,
            pane_id: None,
            client_id: None,
        };
        for (kind, data) in [
            (RecordingEventKind::PaneInputRaw, b"hunter2".to_vec()),
            (RecordingEventKind::PaneOutputRaw, b"prompt$ ".to_vec()),
        ] {
            runtime
                .record(kind, RecordingPayload::Bytes { data }, meta())
                .expect("rolling event should be accepted");
        }
        wait_until_cuttable(&runtime);

        let with_input = runtime
            .cut(&cut_root, super::CutWindow::LastSeconds(None), None, false)
            .expect("cut with input");
        let without_input = runtime
            .cut(&cut_root, super::CutWindow::LastSeconds(None), None, true)
            .expect("cut without input");
        let kinds = |summary: &RecordingSummary| -> Vec<RecordingEventKind> {
            summary
                .segments
                .iter()
                .flat_map(|segment| {
                    super::read_recording_events(&Path::new(&summary.path).join(segment))
                        .expect("cut segment should be readable")
                })
                .map(|event| event.kind)
                .collect()
        };
        assert!(kinds(&with_input).contains(&RecordingEventKind::PaneInputRaw));
        let kept = kinds(&without_input);
        assert!(
            kept.contains(&RecordingEventKind::PaneOutputRaw),
            "{kept:?}"
        );
        assert!(
            !kept.contains(&RecordingEventKind::PaneInputRaw),
            "{kept:?}"
        );
        assert!(!without_input.capture_input);
        assert!(
            !without_input
                .event_kinds
                .contains(&RecordingEventKind::PaneInputRaw)
        );

        let _ = runtime.stop(None).expect("rolling recording should stop");
    }

    #[test]
    fn rolling_cut_reports_missing_active_dir_and_clears_stale_active_state() {
        let root = temp_dir();
        let rolling_root = root.join(".rolling");
        let cut_root = root.join("cuts");

        let mut runtime = RecordingRuntime::new_rolling(rolling_root, 64, 300);
        runtime
            .start(
                None,
                true,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .expect("rolling recording should start");

        let active_path = runtime
            .active_capture_target()
            .expect("active target should exist")
            .1;
        let orphaned_path = active_path.with_extension("orphaned");
        std::fs::rename(&active_path, &orphaned_path)
            .expect("active recording dir should be movable");

        let error = runtime
            .cut(&cut_root, super::CutWindow::LastSeconds(None), None, false)
            .expect_err("cut should fail when active dir is missing");
        let missing_path = super::cut_missing_active_recording_dir(&error)
            .expect("error should classify as missing active recording dir");
        assert_eq!(missing_path, active_path);
        assert!(
            runtime.status().active.is_none(),
            "cut should clear stale active runtime state"
        );
    }
}
