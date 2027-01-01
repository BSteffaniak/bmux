mod cut_sources;
pub(crate) mod maintenance;
mod ownership;
pub(crate) mod writer_ack;

pub use maintenance::prune_old_recordings;

use bmux_error::{Context, Result};
use bmux_pane_runtime_plugin_api::pane_runtime_recorded_events_v1::RecordedEvent;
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
use std::time::{Duration, UNIX_EPOCH};
use switchy_thread::sync::atomic::{AtomicU64, Ordering};
use switchy_thread::sync::{Arc, OnceLock, mpsc};
use switchy_thread::thread;
use switchy_time::Instant;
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
    /// The window ends when the cut was made, and not at an end that was asked for: what a
    /// client drew until it heard of the cut belongs to it.
    open_ended: bool,
}

impl ResolvedCutWindow {
    /// The window's first and last nanosecond on the wall clock, for display frames.
    fn display_bounds_ns(&self) -> (i128, i128) {
        let end = if self.open_ended {
            i128::MAX
        } else {
            nanos(self.end) + 999_999
        };
        (nanos(self.start), end)
    }
}

/// Wall-clock milliseconds in nanoseconds, signed so that differences are exact.
fn nanos(epoch_ms: u64) -> i128 {
    i128::from(epoch_ms) * 1_000_000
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
    /// What the cut waits for before it reads its sources.
    pending: cut_sources::Pending,
    /// Keeps the segments the cut reads until it is done.
    segments: Option<cut_sources::SegmentsLock>,
}

impl RecordingCutPlan {
    /// Attached clients were told of the cut at `epoch_ns`: wait for what they drew until then.
    pub(crate) const fn displays_told_at(&mut self, epoch_ns: u64) {
        self.pending.displays_since = Some(epoch_ns);
    }

    /// Wait, for a limited time, until what was recorded before the cut can be read.
    pub(crate) fn wait_for_sources(&mut self) {
        if self.segments.is_none() {
            self.segments = cut_sources::keep_segments(&self.source_dir);
        }
        self.pending.wait(&self.source_dir);
    }

    /// Whether the cut holds this event.
    fn keeps(&self, event: &RecordingEventEnvelope) -> bool {
        (self.window.start..=self.window.end).contains(&event.wall_epoch_ms)
            && !(self.without_input && event.kind == RecordingEventKind::PaneInputRaw)
    }

    /// Hand the events of the segment `name` to `each`, in order.
    fn for_each_event(
        &self,
        name: &str,
        each: impl FnMut(RecordingEventEnvelope) -> Result<Flow>,
    ) -> Result<()> {
        let read = for_each_recording_event(&self.source_dir.join(name), each);
        // Where a cut cannot keep its segments, the oldest may be gone by now.
        match read {
            Err(error) if self.segments.is_none() && is_not_found(&error) => Ok(()),
            read => read,
        }
    }
}

/// Whether `error` says that a file does not exist.
fn is_not_found(error: &bmux_error::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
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
    sender: mpsc::SyncSender<WriterMessage>,
    /// The last event somebody waits for; the writer flushes when it wrote it.
    flush_up_to: Arc<AtomicU64>,
    /// Whether the writer keeps a process capture's live output file, which takes output
    /// events' bytes as well as their frames.
    live_output: bool,
    /// Set once, by the writer, when it failed.
    failure: Arc<OnceLock<RecordingFailure>>,
    writer: thread::JoinHandle<Result<RecordingSummary>>,
    path: PathBuf,
}

#[derive(Debug)]
enum WriterMessage {
    Event(QueuedEvent),
    /// Wakes an idle writer to look at what it is asked to flush.
    Flush,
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
    /// What it says of a session's layout, if it says anything.
    layout: Option<LayoutChange>,
    /// The encoded envelope, written as one frame.
    encoded: Vec<u8>,
}

/// What a recorded event says of a session's layout. A layout holds until the
/// next one, so whatever drops earlier events (a rolling recording's pruned
/// segments, a cut) must carry the last one on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayoutChange {
    /// The session's whole layout.
    Now(Uuid),
    /// The session closed.
    Closed(Uuid),
}

fn layout_change(payload: &RecordingPayload) -> Option<LayoutChange> {
    Some(match crate::recorded_layout_event(payload)? {
        RecordedEvent::Layout { value } => LayoutChange::Now(value.session_id),
        RecordedEvent::SessionClosed { session_id } => LayoutChange::Closed(session_id),
    })
}

/// Each open session's last layout.
struct LastLayouts<T>(BTreeMap<Uuid, T>);

impl<T> LastLayouts<T> {
    const fn new() -> Self {
        Self(BTreeMap::new())
    }

    fn apply(&mut self, change: LayoutChange, event: impl FnOnce() -> T) {
        match change {
            LayoutChange::Now(session) => {
                self.0.insert(session, event());
            }
            LayoutChange::Closed(session) => {
                self.0.remove(&session);
            }
        }
    }
}

impl LastLayouts<Vec<u8>> {
    /// Keep a written layout, if the recording is a rolling one.
    fn remember(&mut self, event: &QueuedEvent, rolling: bool) {
        if rolling && let Some(change) = event.layout {
            self.apply(change, || event.encoded.clone());
        }
    }

    /// Begin a segment with these: the segments that hold them may be pruned
    /// before it. They keep their sequence numbers, so a cut knows those it has
    /// already.
    fn write(&self, writer: &mut impl Write) -> std::io::Result<()> {
        self.0
            .values()
            .try_for_each(|encoded| write_encoded_frame(writer, encoded))
    }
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

    /// Creates the recordings directory, and sets aside the rolling runs that ended there.
    fn prepare_root(&self) -> Result<()> {
        crate::durable::private_directory(&self.root_dir).with_context(|| {
            format!(
                "failed creating recordings root {}",
                self.root_dir.display()
            )
        })?;
        if self.rolling_window_secs.is_some() {
            // No cut reaches them any more. Whoever starts rolling recording removes what is set
            // aside once no lock is held.
            if let Err(error) = maintenance::set_aside_ended_runs(&self.root_dir) {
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
        let dir = switchy_fs::join(&self.root_dir, id.to_string());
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
                let _ = switchy_fs::sync::remove_dir_all(&dir);
                return Err(error);
            }
        };

        let (tx, rx) = mpsc::sync_channel::<WriterMessage>(RECORDING_QUEUE_CAPACITY);
        let event_count = Arc::new(AtomicU64::new(0));
        let payload_bytes = Arc::new(AtomicU64::new(0));
        let flush_up_to = Arc::new(AtomicU64::new(0));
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
            flush_up_to: Arc::clone(&flush_up_to),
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
                let _ = switchy_fs::sync::remove_dir_all(&dir);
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
            flush_up_to,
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
        let now_ms = match (window, active.failure.get()) {
            // The last seconds of a recording that failed are those before it did.
            (CutWindow::LastSeconds(_), Some(failure)) => failure.failed_epoch_ms,
            _ => epoch_millis_now(),
        };
        let window = resolve_cut_window(window, self.rolling_window_secs, now_ms)?;

        // From here on no segment of the window is removed. While others are being removed, the
        // plan tries again: output waits for the caller's lock, so nothing waits here.
        let segments = cut_sources::try_keep_segments(&active.path);
        let last_event = active.ask_to_flush();
        let writer = self
            .writer_ack
            .as_ref()
            .map(|(_, progress)| (progress.clone(), last_event));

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
            pending: cut_sources::Pending {
                writer,
                displays_since: None,
            },
            segments,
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
    /// Ask the writer to flush everything recorded so far, without waiting for it. Returns the
    /// last event's number, which the writer publishes as durable.
    fn ask_to_flush(&self) -> u64 {
        let seq = self.seq.load(Ordering::SeqCst);
        self.flush_up_to.fetch_max(seq, Ordering::SeqCst);
        // A full queue keeps the writer awake: it looks after each event.
        let _ = self.sender.try_send(WriterMessage::Flush);
        seq
    }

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
        let layout = layout_change(&envelope.payload);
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
            layout,
            encoded,
        };
        // The independent writer never takes the runtime lock. Blocking here
        // applies bounded backpressure rather than silently dropping output.
        // The queue closes only when the writer failed, which reports why.
        self.sender
            .send(WriterMessage::Event(queued))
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
pub fn execute_recording_cut(mut plan: RecordingCutPlan) -> Result<RecordingSummary> {
    plan.wait_for_sources();
    let segment_names = list_segment_names(&plan.source_dir)?;
    // The window's first event, found before anything is written: a window without events
    // leaves no cut directory behind.
    let mut first = None;
    // The layouts the window begins with.
    let mut layouts = LastLayouts::<RecordingEventEnvelope>::new();
    for name in &segment_names {
        plan.for_each_event(name, |event| {
            if plan.keeps(&event) {
                first = Some((event.mono_ns, nanos(event.wall_epoch_ms)));
                return Ok(Flow::Stop);
            }
            if event.wall_epoch_ms < plan.window.start
                && let Some(change) = layout_change(&event.payload)
            {
                layouts.apply(change, || event);
            }
            Ok(Flow::Continue)
        })?;
        if first.is_some() {
            break;
        }
    }
    let Some((first_mono_ns, first_wall_ns)) = first else {
        bmux_error::bail!("rolling recording has no events in the requested window")
    };

    // Events and display frames are placed on one timeline, the wall clock, that begins with
    // whichever came first.
    let tracks = display_tracks_for_cut(&plan.source_dir, &plan.window)?;
    let origin_ns = tracks
        .iter()
        .filter_map(|track| track.first_kept_ns)
        .fold(first_wall_ns, i128::min);
    let first_event_ns = u64::try_from(first_wall_ns - origin_ns).unwrap_or(0);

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

    let started_epoch_ms = u64::try_from(origin_ns / 1_000_000).unwrap_or(0);
    let (segments, event_count, payload_bytes) = write_cut_events(
        &plan,
        &segment_names,
        &cut_dir,
        layouts,
        &CutStart {
            epoch_ms: started_epoch_ms,
            first_mono_ns,
            first_event_ns,
        },
    )?;
    for track in &tracks {
        track.copy(&cut_dir, origin_ns)?;
    }
    copy_owner_client_metadata(&plan.source_dir, &cut_dir)?;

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
        total_segment_bytes: compute_total_segment_bytes(&cut_dir, &segments),
        segments,
    };
    write_manifest(&cut_dir.join(MANIFEST_FILE_NAME), &summary)?;
    unfinished.finish();
    drop(plan.segments);
    Ok(summary)
}

/// Where a cut's timeline begins.
struct CutStart {
    epoch_ms: u64,
    /// When the first event happened, on the clock of the recording it is cut from.
    first_mono_ns: u64,
    /// When the first event happens in the cut: display frames may come before it.
    first_event_ns: u64,
}

/// Write a cut's events, after the `layouts` its window begins with. Returns its
/// segments, and how many events and payload bytes they hold.
///
/// One event at a time, from one segment at a time: a cut holds neither the window's events
/// nor more than the segment it reads.
fn write_cut_events(
    plan: &RecordingCutPlan,
    segment_names: &[String],
    cut_dir: &Path,
    layouts: LastLayouts<RecordingEventEnvelope>,
    start: &CutStart,
) -> Result<(Vec<String>, u64, u64)> {
    let mut output = RotatingSegments::open(cut_dir, plan.segment_mb)?;
    let mut event_count = 0_u64;
    let mut payload_bytes = 0_u64;
    for mut layout in layouts.0.into_values() {
        event_count = event_count.saturating_add(1);
        layout.seq = event_count;
        layout.mono_ns = 0;
        layout.wall_epoch_ms = start.epoch_ms;
        payload_bytes = payload_bytes.saturating_add(payload_size(&layout.payload));
        output.write(&layout)?;
    }
    // The layouts are written in order, unlike events of different panes.
    let mut last_layout_seq = 0;
    for name in segment_names {
        plan.for_each_event(name, |mut event| {
            if plan.keeps(&event) {
                if layout_change(&event.payload).is_some() {
                    // A segment may begin with layouts an earlier one holds.
                    if event.seq <= last_layout_seq {
                        return Ok(Flow::Continue);
                    }
                    last_layout_seq = event.seq;
                }
                event_count = event_count.saturating_add(1);
                event.seq = event_count;
                event.mono_ns = event
                    .mono_ns
                    .saturating_sub(start.first_mono_ns)
                    .saturating_add(start.first_event_ns);
                payload_bytes = payload_bytes.saturating_add(payload_size(&event.payload));
                output.write(&event)?;
            }
            Ok(Flow::Continue)
        })?;
    }
    Ok((output.finish()?, event_count, payload_bytes))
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
            if let Err(error) = switchy_fs::sync::remove_dir_all(&dir) {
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
    let (start_epoch_ms, end_epoch_ms, open_ended) = match window {
        CutWindow::LastSeconds(seconds) => {
            let seconds = seconds.or(rolling_window_secs).ok_or_else(|| {
                bmux_error::err!("recording cut requires rolling recording mode to be enabled")
            })?;
            if seconds == 0 {
                bmux_error::bail!("recording cut window must be greater than zero seconds")
            }
            (
                now_ms.saturating_sub(seconds.saturating_mul(1000)),
                now_ms,
                true,
            )
        }
        CutWindow::Range {
            start_epoch_ms,
            end_epoch_ms,
        } => {
            let open_ended = end_epoch_ms.is_none();
            let end_epoch_ms = end_epoch_ms.unwrap_or(now_ms);
            if end_epoch_ms > now_ms {
                bmux_error::bail!(
                    "recording cut end {end_epoch_ms} is in the future (now {now_ms}); cut after it has passed"
                )
            }
            if start_epoch_ms >= end_epoch_ms {
                bmux_error::bail!("recording cut start must be before its end")
            }
            (start_epoch_ms, end_epoch_ms, open_ended)
        }
    };
    Ok(ResolvedCutWindow {
        start: start_epoch_ms,
        end: end_epoch_ms,
        open_ended,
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

/// Whether a lock was not taken because another holds it.
fn is_busy(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
}

/// What a recording's writer thread owns from the start.
struct WriterFiles {
    owner: Option<ownership::OwnerLock>,
    segment: switchy_fs::sync::File,
    /// A process capture's live output file.
    raw: Option<BufWriter<switchy_fs::sync::File>>,
}

struct WriterTask {
    rx: mpsc::Receiver<WriterMessage>,
    segment: BufWriter<switchy_fs::sync::File>,
    raw: Option<BufWriter<switchy_fs::sync::File>>,
    recording_dir: PathBuf,
    manifest_path: PathBuf,
    summary: RecordingSummary,
    event_count: Arc<AtomicU64>,
    payload_bytes: Arc<AtomicU64>,
    flush_up_to: Arc<AtomicU64>,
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
                .unwrap_or_else(|panic| {
                    // A simulated kill unwinds, and a process that was killed finishes nothing.
                    #[cfg(feature = "simulator")]
                    if panic.is::<switchy_thread::simulator::Killed>() {
                        std::panic::resume_unwind(panic);
                    }
                    drop(panic);
                    Err(bmux_error::err!("the recording writer panicked"))
                });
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
    flushed_seq: u64,
    /// The layouts the next segment of a rolling recording begins with.
    last_layouts: LastLayouts<Vec<u8>>,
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
            flushed_seq: 0,
            last_layouts: LastLayouts::new(),
        }
    }

    /// Writes events until every sender is gone.
    fn run(mut self) -> Result<RecordingSummary> {
        loop {
            match self.receive() {
                Ok(WriterMessage::Event(event)) => {
                    self.write(&event)?;
                    self.flush_if_asked()?;
                }
                Ok(WriterMessage::Flush) => self.flush_if_asked()?,
                Err(mpsc::RecvTimeoutError::Timeout) => self.idle()?,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        self.finalize()?;
        Ok(self.task.summary)
    }

    fn receive(&self) -> std::result::Result<WriterMessage, mpsc::RecvTimeoutError> {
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
        self.last_layouts
            .remember(event, self.task.rolling_window_secs.is_some());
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
        self.flushed_seq = self.written_seq;
        writer_ack::durable(&self.task.progress, self.written_seq);
        Ok(())
    }

    /// Flushes once every event somebody waits for is written.
    fn flush_if_asked(&mut self) -> Result<()> {
        let asked = self.task.flush_up_to.load(Ordering::SeqCst);
        if asked > self.flushed_seq && self.written_seq >= asked {
            self.flush()?;
        }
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
        self.task.segment =
            open_next_recording_segment(&self.task.recording_dir, &next, &self.last_layouts)?;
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
        cut_sources::remove_ended_tracks(
            &self.task.recording_dir,
            Duration::from_secs(window_secs),
        );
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
    layouts: &LastLayouts<Vec<u8>>,
) -> Result<BufWriter<switchy_fs::sync::File>> {
    let segment_path = recording_dir.join(segment_name);
    let file = crate::platform::open_append(&segment_path)
        .with_context(|| format!("failed opening new segment file {}", segment_path.display()))?;
    let mut writer = BufWriter::new(file);
    layouts.write(&mut writer)?;
    Ok(writer)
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
    raw: Option<&mut BufWriter<switchy_fs::sync::File>>,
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
    if closed_segments
        .front()
        .is_none_or(|(_, end_ms)| *end_ms >= cutoff_ms)
    {
        return Ok(());
    }
    // A cut that reads them now gets to finish; the next pass removes them.
    let cut_sources::Removal::Allowed(_segments) = cut_sources::may_remove_segments(recording_dir)
    else {
        return Ok(());
    };
    let mut removed_any = false;

    while let Some((name, end_ms)) = closed_segments.front().cloned() {
        if end_ms >= cutoff_ms {
            break;
        }
        let _ = closed_segments.pop_front();

        let segment_path = recording_dir.join(&name);
        if let Err(error) = switchy_fs::sync::remove_file(&segment_path)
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
        .map(|name| switchy_fs::sync::metadata(recording_dir.join(name)).map_or(0, |m| m.len()))
        .sum()
}

fn list_segment_names(recording_dir: &Path) -> Result<Vec<String>> {
    let mut indexed = Vec::new();
    for entry in switchy_fs::sync::read_dir_sorted(recording_dir).with_context(|| {
        format!(
            "failed reading recording directory {}",
            recording_dir.display()
        )
    })? {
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
    let bytes = switchy_fs::sync::read(path)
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
    /// never arrived, between frames or within one. Everything before `valid` is whole.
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
    let file = switchy_fs::sync::File::open(path).with_context(context)?;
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
            Err(_) if has_hole(&frame, offset + 4) => {
                return Ok(SegmentEnd::Torn { valid: offset });
            }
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

/// Whether part of `frame`, which starts at `start` in its file and is no event, never reached the
/// disk: a power cut can keep a file's length and lose blocks of its data, which then read as
/// zeros, up to the end of the frame or for at least a whole sector.
fn has_hole(frame: &[u8], start: u64) -> bool {
    const SECTOR: usize = 512;
    let into = usize::try_from(start % SECTOR as u64).unwrap_or(0);
    let first = (SECTOR - into) % SECTOR;
    frame.last() == Some(&0)
        || frame
            .get(first..)
            .unwrap_or_default()
            .as_chunks::<SECTOR>()
            .0
            .iter()
            .any(|sector| sector.iter().all(|&byte| byte == 0))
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
    writer: BufWriter<switchy_fs::sync::File>,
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

    fn open_segment(
        recording_dir: &Path,
        segment_name: &str,
    ) -> Result<BufWriter<switchy_fs::sync::File>> {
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
    if !switchy_fs::exists(&owner_path) {
        return Ok(());
    }
    switchy_fs::sync::read(&owner_path)
        .map_err(bmux_error::Error::from)
        .and_then(|owner| {
            crate::durable::write_atomic(&dest_dir.join("owner-client-id.txt"), &owner)
        })
        .with_context(|| {
            format!(
                "failed copying owner client metadata from {}",
                owner_path.display()
            )
        })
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
    first_kept_ns: u64,
) {
    let first_kept_frame_bytes_ns = kept.iter().find_map(|frame| {
        matches!(frame.event, DisplayTrackEvent::FrameBytes { .. }).then_some(frame.mono_ns)
    });
    // Nothing kept is a still screen, which has its cursor too.
    let Some(first_kept_frame_bytes_ns) =
        first_kept_frame_bytes_ns.or_else(|| kept.is_empty().then_some(first_kept_ns))
    else {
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

/// Keep the frames from `start_ns` to `end_ns`, preceded by the baselines a replayer needs to
/// start there. Times are on the track's own clock, whose instant `origin_ns` becomes zero: until
/// the first kept frame, the picture is what the frames before the window left. When none was
/// drawn in the window, that picture is all there is.
fn cut_display_track_frames(
    all_frames: &[DisplayTrackEnvelope],
    (start_ns, end_ns): (i128, i128),
    origin_ns: i128,
) -> Vec<DisplayTrackEnvelope> {
    let mut kept: Vec<DisplayTrackEnvelope> = all_frames
        .iter()
        .filter(|frame| (start_ns..=end_ns).contains(&i128::from(frame.mono_ns)))
        .cloned()
        .collect();
    let first_kept_ns = if let Some(first) = kept.first() {
        first.mono_ns
    } else if all_frames
        .first()
        .is_some_and(|frame| i128::from(frame.mono_ns) < start_ns)
    {
        u64::try_from(start_ns).unwrap_or(u64::MAX)
    } else {
        return Vec::new();
    };

    let kept_has_resize = kept
        .iter()
        .any(|frame| matches!(frame.event, DisplayTrackEvent::Resize { .. }));
    let mut output = Vec::new();
    push_cut_stream_opened_baseline(&mut output, all_frames, kept.first());
    push_cut_resize_baseline_if_missing(&mut output, all_frames, first_kept_ns, kept_has_resize);
    push_cut_full_repaint_baseline_if_needed(&mut output, all_frames, first_kept_ns);
    push_cut_cursor_snapshot_baseline_if_needed(&mut output, all_frames, &kept, first_kept_ns);

    for frame in &mut kept {
        frame.mono_ns = u64::try_from(i128::from(frame.mono_ns) - origin_ns).unwrap_or(0);
    }
    output.extend(kept);
    output
}

/// A client's display track, and where a cut's window lies on it. Its frames are read when they
/// are needed and not kept: a run can have many tracks, and a cut holds one at a time.
struct CutDisplayTrack {
    client: Uuid,
    /// The track's files, in order.
    files: Vec<PathBuf>,
    /// The wall-clock instant of the track's zero, in nanoseconds since the Unix epoch.
    zero_ns: i128,
    /// The window, on the wall clock.
    bounds_ns: (i128, i128),
    /// The instant at which the cut ends, on the wall clock.
    end_ns: i128,
    /// The track's last frame when the cut looked. What its client adds later is left out.
    last_mono_ns: u64,
    /// When the first frame in the window was drawn.
    first_kept_ns: Option<i128>,
    /// The client went on drawing after the track's last frame, so its picture stood still.
    goes_on: bool,
}

impl CutDisplayTrack {
    /// Look at the track of `client`; `None` when it shows nothing in `window`.
    fn find(
        source_dir: &Path,
        client: Uuid,
        files: Vec<PathBuf>,
        window: &ResolvedCutWindow,
    ) -> Result<Option<Self>> {
        let writer = cut_sources::display_writer(source_dir, client);
        let last_written = files.iter().filter_map(|path| modified_ns(path)).max();
        let bounds_ns = window.display_bounds_ns();
        // Every frame was drawn before the file that holds it last changed.
        if writer == cut_sources::DisplayWriter::Ended
            && last_written.is_some_and(|at| at + FILE_TIME_GRAIN_NS < bounds_ns.0)
        {
            return Ok(None);
        }
        let frames = read_track_frames(&files)?;
        let (Some(first), Some(last)) = (frames.first(), frames.last()) else {
            return Ok(None);
        };
        let zero_ns = cut_sources::display_clock(source_dir, client).map_or_else(
            // A client of an older bmux does not say: it wrote its last frame about when the
            // file last changed.
            || last_written.unwrap_or_else(|| nanos(window.end)) - i128::from(last.mono_ns),
            |clock| i128::from(clock.wall_epoch_ns) - i128::from(clock.mono_ns),
        );
        let wall_ns = |frame: &DisplayTrackEnvelope| zero_ns + i128::from(frame.mono_ns);
        let closed = matches!(last.event, DisplayTrackEvent::StreamClosed);
        let goes_on =
            wall_ns(last) > bounds_ns.1 || (!closed && writer != cut_sources::DisplayWriter::Ended);
        let first_kept_ns = frames
            .iter()
            .map(wall_ns)
            .find(|wall| (bounds_ns.0..=bounds_ns.1).contains(wall));
        // Without a frame in the window, the client may still have shown a still picture in it.
        if first_kept_ns.is_none() && !(goes_on && wall_ns(first) < bounds_ns.0) {
            return Ok(None);
        }
        Ok(Some(Self {
            client,
            files,
            zero_ns,
            bounds_ns,
            end_ns: nanos(window.end),
            last_mono_ns: last.mono_ns,
            first_kept_ns,
            goes_on,
        }))
    }

    /// Write the window's part of the track, with `origin_ns` on the wall clock as its zero.
    fn copy(&self, dest_dir: &Path, origin_ns: i128) -> Result<()> {
        let mut frames = read_track_frames(&self.files)?;
        frames.retain(|frame| frame.mono_ns <= self.last_mono_ns);
        let (start, end) = self.bounds_ns;
        let on_track = |wall: i128| wall.saturating_sub(self.zero_ns);
        let mut output = cut_display_track_frames(
            &frames,
            (on_track(start), on_track(end)),
            on_track(origin_ns),
        );
        let Some(last) = output.last() else {
            return Ok(());
        };
        // The picture stays until the cut ends, and not only until it last changed.
        if self.goes_on && !matches!(last.event, DisplayTrackEvent::StreamClosed) {
            output.push(DisplayTrackEnvelope {
                mono_ns: u64::try_from(self.end_ns - origin_ns)
                    .unwrap_or(0)
                    .max(last.mono_ns),
                event: DisplayTrackEvent::StreamClosed,
            });
        }

        let output_path = dest_dir.join(format!("display-{}.bin", self.client));
        let mut writer = BufWriter::new(
            switchy_fs::sync::OpenOptions::new()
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
        Ok(())
    }
}

/// How much earlier than a write a file system may say it was (two seconds on FAT).
const FILE_TIME_GRAIN_NS: i128 = 2_000_000_000;

/// When the file at `path` last changed, in nanoseconds since the Unix epoch.
fn modified_ns(path: &Path) -> Option<i128> {
    let modified = switchy_fs::sync::metadata(path).ok()?.modified().ok()?;
    i128::try_from(modified.duration_since(UNIX_EPOCH).ok()?.as_nanos()).ok()
}

/// The display tracks in `source_dir` that show something in `window`.
fn display_tracks_for_cut(
    source_dir: &Path,
    window: &ResolvedCutWindow,
) -> Result<Vec<CutDisplayTrack>> {
    let mut tracks = Vec::new();
    for (client, files) in display_track_files(source_dir)? {
        tracks.extend(CutDisplayTrack::find(source_dir, client, files, window)?);
    }
    Ok(tracks)
}

/// The files of every display track in `source_dir`, in order, by client.
fn display_track_files(source_dir: &Path) -> Result<BTreeMap<Uuid, Vec<PathBuf>>> {
    let mut segments_of: BTreeMap<Uuid, Vec<(u64, PathBuf)>> = BTreeMap::new();
    for entry in switchy_fs::sync::read_dir_sorted(source_dir).with_context(|| {
        format!(
            "failed reading recording directory {}",
            source_dir.display()
        )
    })? {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some((client, segment)) = parse_display_track_source_name(&name)
            && entry.file_type()?.is_file()
        {
            segments_of
                .entry(client)
                .or_default()
                .push((segment, entry.path()));
        }
    }
    Ok(segments_of
        .into_iter()
        .map(|(client, mut segments)| {
            segments.sort_by_key(|(index, _)| *index);
            let files = segments.into_iter().map(|(_, path)| path).collect();
            (client, files)
        })
        .collect())
}

/// The frames of a track's `files`, in order.
fn read_track_frames(files: &[PathBuf]) -> Result<Vec<DisplayTrackEnvelope>> {
    let mut frames = Vec::new();
    for path in files {
        let bytes = match switchy_fs::sync::read(path) {
            Ok(bytes) => bytes,
            // A client of an older bmux removes its old segments whoever reads them.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed reading display track {}", path.display()));
            }
        };
        let result = read_frames::<DisplayTrackEnvelope>(&bytes).map_err(|error| {
            bmux_error::err!("failed parsing display track {}: {error}", path.display())
        })?;
        frames.extend(result.frames);
    }
    frames.sort_by_key(|frame| frame.mono_ns);
    Ok(frames)
}

/// The client and the segment number of a display track file.
fn parse_display_track_source_name(name: &str) -> Option<(Uuid, u64)> {
    let rest = name.strip_prefix("display-")?.strip_suffix(".bin")?;
    if let Ok(client_id) = rest.parse::<Uuid>() {
        return Some((client_id, 0));
    }
    let (client_id, index) = rest.rsplit_once(".part")?;
    Some((client_id.parse().ok()?, index.parse().ok()?))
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
    let bytes = switchy_fs::sync::read(path)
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
    switchy_time::now()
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

    fn temp_dir() -> PathBuf {
        bmux_test_tmp::scratch_dir("bmux-recording-test")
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

    /// Cuts from `start_offset_ns` to `end_offset_ns` before the last frame, with the first kept
    /// frame as zero.
    fn cut_frames(
        frames: &[DisplayTrackEnvelope],
        start_offset_ns: u64,
        end_offset_ns: u64,
    ) -> Vec<DisplayTrackEnvelope> {
        let last_ns = frames.last().map_or(0, |frame| frame.mono_ns);
        let start_ns = last_ns.saturating_sub(start_offset_ns);
        let end_ns = last_ns.saturating_sub(end_offset_ns);
        let origin_ns = frames
            .iter()
            .find(|frame| frame.mono_ns >= start_ns)
            .map_or(0, |frame| frame.mono_ns);
        super::cut_display_track_frames(frames, (start_ns.into(), end_ns.into()), origin_ns.into())
    }

    /// Cuts the last `seconds` of the display tracks in `source`, as if made now.
    fn cut_tracks(source: &Path, dest: &Path, seconds: u64) {
        let now = super::epoch_millis_now();
        let window =
            super::resolve_cut_window(super::CutWindow::LastSeconds(Some(seconds)), None, now)
                .unwrap();
        let tracks = super::display_tracks_for_cut(source, &window).unwrap();
        let origin = tracks
            .iter()
            .filter_map(|track| track.first_kept_ns)
            .min()
            .expect("a kept frame");
        for track in &tracks {
            track.copy(dest, origin).unwrap();
        }
    }

    #[test]
    fn cut_empty_input_returns_empty() {
        let result = cut_frames(&[], 10_000_000_000, 0);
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
        let result = cut_frames(&frames, 1_000_000_000, 0);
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
        let result = cut_frames(&frames, 0, 0);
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
        let result = cut_frames(&frames, 15_000_000_000, 0);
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
        let result = cut_frames(&frames, 1_000_000_000, 0);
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
        let result = cut_frames(&frames, 15_000_000_000, 0);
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
        let result = cut_frames(&frames, 15_000_000_000, 0);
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
        let result = cut_frames(&frames, 15_000_000_000, 0);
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
        let result = cut_frames(&frames, 15_000_000_000, 0);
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
        let result = cut_frames(&frames, 15_000_000_000, 0);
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
        let result = cut_frames(&frames, 15_000_000_000, 0);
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
        let result = cut_frames(&frames, 15_000_000_000, 0);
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

        let result = cut_frames(&frames, 15_000_000_000, 0);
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

    #[test]
    fn an_event_a_power_cut_left_a_hole_in_ends_a_recording_and_other_damage_does_not() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new(root.clone(), 8, 1);
        let id = runtime
            .start(
                None,
                false,
                None,
                RecordingProfile::Full,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .unwrap()
            .id;
        for _ in 0..8 {
            record_output(&runtime, b"line\n");
        }
        let stopped = runtime.stop(Some(id)).unwrap();
        let dir = root.join(id.to_string());
        let segment = dir.join("events_0.bin");
        let whole = fs::read(&segment).unwrap();
        let ends: Vec<usize> = {
            let mut end = 0;
            std::iter::from_fn(|| {
                let length = whole.get(end..end + 4)?;
                end += 4 + u32::from_le_bytes(length.try_into().unwrap()) as usize;
                Some(end)
            })
            .collect()
        };
        assert_eq!(ends.len(), 8);
        let settle = |bytes: &[u8]| {
            fs::write(&segment, bytes).unwrap();
            let mut summary = stopped.clone();
            super::maintenance::settle(
                &dir,
                &mut summary,
                super::RecordingOutcome::interrupted("a power cut"),
            )
            .unwrap();
            (summary.event_count, fs::read(&segment).unwrap())
        };

        // Zeros from within the sixth event on.
        let mut hole = whole.clone();
        hole[ends[4] + 30..].fill(0);
        let (events, left) = settle(&hole);
        assert_eq!(events, 5);
        assert_eq!(left, whole[..ends[4]], "the hole is cut off");

        // Damage no power cut leaves keeps everything there is.
        let mut damaged = whole.clone();
        damaged[ends[4] + 4..ends[4] + 30].fill(0xff);
        let (events, left) = settle(&damaged);
        assert_eq!(events, 5);
        assert_eq!(left, damaged, "nothing is cut off");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_hole_reaches_the_end_or_fills_a_sector() {
        let mut frame = vec![1_u8; 2000];
        assert!(!super::has_hole(&frame, 100));
        // Zeros that fill no sector of the file.
        frame[100..700].fill(0);
        assert!(!super::has_hole(&frame, 100));
        // The file's sector from 512 to 1024.
        frame[412..924].fill(0);
        assert!(super::has_hole(&frame, 100));
        assert!(super::has_hole(&[1, 0], 0));
        assert!(!super::has_hole(&[], 0));
    }

    /// Make everything in `dir`, and `dir`, last changed two days ago.
    fn age(dir: &Path) {
        let old = std::time::SystemTime::now() - Duration::from_hours(48);
        let paths = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .chain([dir.to_path_buf()]);
        for path in paths {
            let mut options = fs::OpenOptions::new();
            options.read(true);
            // Windows changes times only through a handle opened for it, and opens a
            // directory only when asked to.
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt as _;
                const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
                const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
                options
                    .access_mode(FILE_WRITE_ATTRIBUTES)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
            }
            options.open(path).unwrap().set_modified(old).unwrap();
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

        cut_tracks(&source_dir, &cut_dir, 10);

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

        cut_tracks(&source_dir, &cut_dir, 10);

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

        // Nor does one that a cut still reads.
        let reading = super::cut_sources::try_keep_segments(&first_dir).unwrap();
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
        drop(reading);
        let second_dir = rolling_root.join(second.id.to_string());
        assert!(second_dir.is_dir());
        let _ = runtime.stop(None).expect("rolling recording should stop");

        // Every start removes what ended before, and not only the first.
        super::maintenance::remove_ended_runs(&rolling_root, &super::maintenance::remove_tree);
        assert!(!first_dir.exists());
        assert!(!second_dir.exists());
        assert_eq!(fs::read_dir(&rolling_root).unwrap().count(), 2);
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
        assert_eq!(
            last.display_bounds_ns().1,
            i128::MAX,
            "what clients draw until they hear of the cut belongs to it"
        );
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
            range.display_bounds_ns(),
            (995_000_000_000, 999_000_999_999),
            "a display frame belongs to the millisecond it was drawn in"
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
        let result = cut_frames(&frames, 25_000_000_000, 15_000_000_000);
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

    /// An event of no session, 100 ms plus `seq` after the epoch.
    fn envelope(
        seq: u64,
        kind: RecordingEventKind,
        payload: RecordingPayload,
    ) -> super::RecordingEventEnvelope {
        super::RecordingEventEnvelope {
            seq,
            mono_ns: seq * 1_000,
            wall_epoch_ms: 100 + seq,
            session_id: None,
            pane_id: None,
            client_id: None,
            kind,
            payload,
        }
    }

    /// The layouts of a cut: those its window begins with come first, and a layout a segment
    /// repeats for want of the earlier ones is not taken for a change.
    #[test]
    fn a_cut_begins_with_the_layouts_of_its_window() {
        use bmux_pane_runtime_plugin_api::pane_runtime_recorded_events_v1::{
            EVENT_KIND, RecordedEvent, RecordedLayout, RecordedNode,
        };
        let root = temp_dir();
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        let [kept, closed] = [Uuid::from_u128(1), Uuid::from_u128(2)];
        let change = |seq: u64, recorded: &RecordedEvent| {
            let event = bmux_ipc::Event::PluginBusEvent {
                kind: EVENT_KIND.as_str().to_string(),
                payload: serde_json::to_vec(recorded).unwrap(),
            };
            envelope(
                seq,
                RecordingEventKind::ServerEvent,
                RecordingPayload::ServerEvent { event },
            )
        };
        let layout = |session_id: Uuid, pane: u128| RecordedEvent::Layout {
            value: RecordedLayout {
                session_id,
                size: None,
                layout: vec![RecordedNode::Pane {
                    pane_id: Uuid::from_u128(pane),
                }],
                panes: Vec::new(),
                floating_pane_ids: Vec::new(),
                focused_pane_id: Uuid::from_u128(pane),
                zoomed_pane_id: None,
            },
        };
        let output = |seq: u64| {
            envelope(
                seq,
                RecordingEventKind::PaneOutputRaw,
                RecordingPayload::Bytes { data: vec![1] },
            )
        };
        for (segment, events) in [
            (
                0,
                vec![
                    change(1, &layout(kept, 10)),
                    change(2, &layout(closed, 20)),
                    change(3, &layout(kept, 11)),
                    change(4, &RecordedEvent::SessionClosed { session_id: closed }),
                    output(5),
                    change(6, &layout(kept, 12)),
                ],
            ),
            // It repeats the last layout, with its number.
            (1, vec![change(6, &layout(kept, 12)), output(7)]),
        ] {
            let mut file = fs::File::create(source.join(format!("events_{segment}.bin"))).unwrap();
            for event in &events {
                write_frame(&mut file, event).unwrap();
            }
        }
        let plan = super::RecordingCutPlan {
            source_dir: source,
            output_root: root.join("cuts"),
            name: None,
            window: super::ResolvedCutWindow {
                start: 105,
                end: 107,
                open_ended: false,
            },
            segment_mb: 1,
            session_filter: None,
            capture_input: false,
            without_input: false,
            profile: RecordingProfile::Functional,
            event_kinds: vec![RecordingEventKind::ServerEvent],
            pending: super::cut_sources::Pending::default(),
            segments: None,
        };
        let cut = super::execute_recording_cut(plan).expect("the cut succeeds");
        let events = cut
            .segments
            .iter()
            .flat_map(|segment| {
                super::read_recording_events(&Path::new(&cut.path).join(segment)).unwrap()
            })
            .collect::<Vec<_>>();
        let focused = events
            .iter()
            .map(|event| match crate::recorded_layout_event(&event.payload) {
                Some(RecordedEvent::Layout { value }) => Some(value.focused_pane_id.as_u128()),
                Some(RecordedEvent::SessionClosed { .. }) => panic!("closed before the window"),
                None => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(focused, [Some(11), None, Some(12), None]);
        assert_eq!(cut.event_count, 4);
        assert_eq!(events[0].mono_ns, 0);
        let _ = fs::remove_dir_all(root);
    }

    /// Each segment of a rolling recording begins with the current layouts, so pruning the
    /// earlier ones does not lose them.
    #[test]
    fn a_rolling_segment_begins_with_the_last_layouts() {
        let mut layouts = super::LastLayouts::<Vec<u8>>::new();
        let [a, b] = [Uuid::from_u128(1), Uuid::from_u128(2)];
        layouts.apply(super::LayoutChange::Now(a), || vec![1]);
        layouts.apply(super::LayoutChange::Now(b), || vec![2]);
        layouts.apply(super::LayoutChange::Now(a), || vec![3]);
        layouts.apply(super::LayoutChange::Closed(b), || vec![4]);
        let root = temp_dir();
        fs::create_dir_all(&root).unwrap();
        drop(super::open_next_recording_segment(&root, "events_1.bin", &layouts).unwrap());
        assert_eq!(
            fs::read(root.join("events_1.bin")).unwrap(),
            [1, 0, 0, 0, 3]
        );
        let _ = fs::remove_dir_all(root);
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
        let plan = plan_of(
            &source,
            &root.join("cuts"),
            super::ResolvedCutWindow {
                start: 103,
                end: 107,
                open_ended: false,
            },
        );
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

    fn start_rolling(runtime: &mut RecordingRuntime) -> RecordingSummary {
        runtime
            .start(
                None,
                false,
                None,
                RecordingProfile::Functional,
                vec![RecordingEventKind::PaneOutputRaw],
            )
            .expect("rolling recording should start")
    }

    fn output_of(cut: &RecordingSummary) -> Vec<Vec<u8>> {
        events_of(cut)
            .into_iter()
            .map(|event| match event.payload {
                RecordingPayload::Bytes { data } => data,
                other => panic!("output, not {other:?}"),
            })
            .collect()
    }

    /// Output goes on while it is cut again and again: each cut has every line that was
    /// recorded before it was asked for.
    #[test]
    fn a_cut_in_steady_output_contains_the_last_line() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new_rolling(root.join(".rolling"), 64, 300);
        start_rolling(&mut runtime);
        let runtime = std::sync::Mutex::new(runtime);
        let written = AtomicU64::new(0);
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    let line = written.load(Ordering::SeqCst) + 1;
                    record_output(&runtime.lock().unwrap(), format!("line {line}").as_bytes());
                    written.store(line, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_micros(200));
                }
            });
            // Stops the output however the cuts end.
            let _stop = OnDrop(|| done.store(true, Ordering::SeqCst));
            for _ in 0..20 {
                bmux_test_support::wait::until("some output", || {
                    written.load(Ordering::SeqCst) > 0
                });
                let last = format!("line {}", written.load(Ordering::SeqCst));
                let plan = runtime
                    .lock()
                    .unwrap()
                    .prepare_cut(
                        root.join("cuts"),
                        super::CutWindow::LastSeconds(None),
                        None,
                        false,
                    )
                    .unwrap();
                let cut = super::execute_recording_cut(plan).unwrap();
                assert!(
                    output_of(&cut).contains(&last.clone().into_bytes()),
                    "{last} is missing"
                );
            }
        });
        let _ = fs::remove_dir_all(root);
    }

    struct OnDrop<F: FnMut()>(F);

    impl<F: FnMut()> Drop for OnDrop<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }

    /// The window moves on while a cut waits for its turn. What the cut reads stays until it is
    /// done, and is removed afterwards.
    #[test]
    fn a_cut_keeps_its_segments_from_pruning() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new_rolling(root.join(".rolling"), 1, 1);
        let started = start_rolling(&mut runtime);
        let first_segment = Path::new(&started.path).join("events_0.bin");
        let mebibyte = |byte: u8| vec![byte; 1024 * 1024];
        record_output(&runtime, &mebibyte(1));
        record_output(&runtime, &mebibyte(2));
        let plan = runtime
            .prepare_cut(
                root.join("cuts"),
                super::CutWindow::LastSeconds(None),
                None,
                false,
            )
            .unwrap();
        // Every rotation from here on would prune the cut's segments.
        std::thread::sleep(Duration::from_millis(1_200));
        for byte in 3..6 {
            record_output(&runtime, &mebibyte(byte));
        }
        let writer = runtime.writer_ack.as_ref().unwrap().1.clone();
        bmux_test_support::wait::until("the writer to rotate", || writer.borrow().durable_seq >= 5);
        assert!(first_segment.exists(), "the cut still reads it");

        let cut = super::execute_recording_cut(plan).unwrap();
        let bytes = output_of(&cut)
            .iter()
            .map(|data| data[0])
            .collect::<Vec<_>>();
        assert_eq!(bytes, [1, 2]);
        bmux_test_support::wait::until("the writer to prune", || !first_segment.exists());
        runtime.stop(None).unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// Output waits for the lock a cut is prepared under, so preparing never waits for a removal.
    #[test]
    fn a_cut_waits_for_a_removal_only_after_it_is_prepared() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new_rolling(root.join(".rolling"), 64, 300);
        let started = start_rolling(&mut runtime);
        record_output(&runtime, b"line");
        let removal = super::cut_sources::may_remove_segments(Path::new(&started.path));
        assert!(matches!(
            removal,
            super::cut_sources::Removal::Allowed(Some(_))
        ));
        // It ends before a wait for it would.
        let removing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(removal);
        });
        let mut plan = runtime
            .prepare_cut(
                root.join("cuts"),
                super::CutWindow::LastSeconds(None),
                None,
                false,
            )
            .unwrap();
        assert!(plan.segments.is_none(), "it did not wait");
        removing.join().unwrap();
        plan.wait_for_sources();
        assert!(plan.segments.is_some());
        assert_eq!(
            output_of(&super::execute_recording_cut(plan).unwrap()),
            [b"line"]
        );
        runtime.stop(None).unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// The last seconds of a recording that failed are those before it failed.
    #[test]
    fn a_failed_recording_is_cut_back_from_its_failure() {
        let root = temp_dir();
        let mut runtime = RecordingRuntime::new_rolling(root.join(".rolling"), 1, 300);
        let started = start_rolling(&mut runtime);
        break_next_segment(&started.path);
        record_output(&runtime, b"last words");
        record_output(&runtime, &vec![b'x'; 1024 * 1024]);
        bmux_test_support::wait::until("the failure", || runtime.failure().is_some());
        std::thread::sleep(Duration::from_millis(1_100));
        let cut = runtime
            .cut(
                &root.join("cuts"),
                super::CutWindow::LastSeconds(Some(1)),
                None,
                false,
            )
            .unwrap();
        assert_eq!(output_of(&cut)[0], b"last words");
        assert!(runtime.stop(None).is_err());
        let _ = fs::remove_dir_all(root);
    }

    /// A plan to cut `window` out of `source`.
    fn plan_of(
        source: &Path,
        output_root: &Path,
        window: super::ResolvedCutWindow,
    ) -> super::RecordingCutPlan {
        super::RecordingCutPlan {
            source_dir: source.to_path_buf(),
            output_root: output_root.to_path_buf(),
            name: None,
            window,
            segment_mb: 1,
            session_filter: None,
            capture_input: false,
            without_input: false,
            profile: RecordingProfile::Functional,
            event_kinds: vec![RecordingEventKind::PaneOutputRaw],
            pending: super::cut_sources::Pending::default(),
            segments: None,
        }
    }

    fn write_event(source: &Path, wall_epoch_ms: u64) {
        let mut file = fs::File::create(source.join("events_0.bin")).unwrap();
        let event = super::RecordingEventEnvelope {
            seq: 1,
            mono_ns: 77,
            wall_epoch_ms,
            session_id: None,
            pane_id: None,
            client_id: None,
            kind: RecordingEventKind::PaneOutputRaw,
            payload: RecordingPayload::Bytes {
                data: b"text".to_vec(),
            },
        };
        write_frame(&mut file, &event).unwrap();
    }

    fn write_clock(source: &Path, client: Uuid, mono_ms: u64, wall_epoch_ms: u64) {
        use bmux_recording_protocol::live_files::{DisplayTrackClock, display_clock_file_name};
        let clock = DisplayTrackClock {
            mono_ns: mono_ms * 1_000_000,
            wall_epoch_ns: wall_epoch_ms * 1_000_000,
        };
        fs::write(
            source.join(display_clock_file_name(client)),
            clock.to_string(),
        )
        .unwrap();
    }

    fn lock_display(source: &Path, client: Uuid) -> fs::File {
        use bmux_recording_protocol::live_files::display_lock_file_name;
        let lock = fs::File::create(source.join(display_lock_file_name(client))).unwrap();
        lock.lock().unwrap();
        lock
    }

    /// Output drawn 20 seconds before the cut, and a still screen since: the picture changes in
    /// the cut when its output is recorded, and then stands until the cut ends.
    #[test]
    fn a_still_screen_before_a_cut_keeps_its_time() {
        let root = temp_dir();
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        let client = Uuid::new_v4();
        let _lock = lock_display(&source, client);
        // The client's clock began at wall time 40 000; it wrote its track up to 100 000.
        write_clock(&source, client, 60_000, 100_000);
        let track_name = format!("display-{client}.bin");
        write_display_track(
            &source.join(&track_name),
            &[
                stream_opened_frame(0),
                resize_frame(0, 80, 24),
                frame_bytes_frame(5_000_000_000),
                cursor_snapshot_frame(35_000_000_000, 1, 1),
                frame_bytes_frame(40_000_000_000),
            ],
        );
        write_event(&source, 80_000);
        let window = |start| super::ResolvedCutWindow {
            start,
            end: 100_000,
            open_ended: true,
        };

        let cut = plan_of(&source, &root.join("cuts"), window(70_000));
        let cut = super::execute_recording_cut(cut).unwrap();
        let frames = read_display_track(&Path::new(&cut.path).join(&track_name));
        // The cursor moved at 75 000, and is the first thing in the window.
        assert_eq!(cut.started_epoch_ms, 75_000);
        assert_eq!(events_of(&cut)[0].mono_ns, 5_000_000_000);
        let drawn = frames
            .iter()
            .filter(|frame| matches!(frame.event, DisplayTrackEvent::FrameBytes { .. }))
            .map(|frame| frame.mono_ns)
            .collect::<Vec<_>>();
        assert_eq!(drawn, [0, 5_000_000_000], "what it showed, and the output");
        let last = frames.last().unwrap();
        assert_eq!(last.event, DisplayTrackEvent::StreamClosed);
        assert_eq!(
            last.mono_ns, 25_000_000_000,
            "the picture stands to the end"
        );

        // Nothing was drawn in this window: the cut shows the still picture all along.
        write_event(&source, 90_000);
        let cut = plan_of(&source, &root.join("cuts"), window(85_000));
        let cut = super::execute_recording_cut(cut).unwrap();
        assert_eq!(events_of(&cut)[0].mono_ns, 0);
        let frames = read_display_track(&Path::new(&cut.path).join(&track_name));
        let (last, picture) = frames.split_last().unwrap();
        assert!(picture.iter().all(|frame| frame.mono_ns == 0));
        assert!(
            picture
                .iter()
                .any(|frame| matches!(frame.event, DisplayTrackEvent::FrameBytes { .. }))
        );
        assert!(
            picture
                .iter()
                .any(|frame| matches!(frame.event, DisplayTrackEvent::CursorSnapshot { .. }))
        );
        assert_eq!(last.mono_ns, 10_000_000_000);
        let _ = fs::remove_dir_all(root);
    }

    /// A client that detached before the window shows nothing in it.
    #[test]
    fn a_track_that_ended_before_the_window_is_left_out() {
        let root = temp_dir();
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        let client = Uuid::new_v4();
        write_clock(&source, client, 1_000, 41_000);
        write_display_track(
            &source.join(format!("display-{client}.bin")),
            &[stream_opened_frame(0), frame_bytes_frame(1_000_000_000)],
        );
        write_event(&source, 80_000);
        let plan = plan_of(
            &source,
            &root.join("cuts"),
            super::ResolvedCutWindow {
                start: 70_000,
                end: 100_000,
                open_ended: true,
            },
        );
        let cut = super::execute_recording_cut(plan).unwrap();
        assert!(
            !Path::new(&cut.path)
                .join(format!("display-{client}.bin"))
                .exists()
        );
        let _ = fs::remove_dir_all(root);
    }

    /// Tracks of clients that are gone are neither read for a cut that begins later, nor kept
    /// longer than the window.
    #[test]
    fn tracks_that_ended_long_ago_are_not_read_and_removed() {
        let root = temp_dir();
        let gone = Uuid::new_v4();
        let still_attached = Uuid::new_v4();
        let old_bmux = Uuid::new_v4();
        let _lock = lock_display(&root, still_attached);
        write_clock(&root, gone, 0, 1);
        write_clock(&root, still_attached, 0, 1);
        let track = |client| root.join(format!("display-{client}.part0.bin"));
        for client in [gone, still_attached, old_bmux] {
            // Reading it fails: a whole frame that is none.
            fs::write(track(client), [1, 0, 0, 0, 255]).unwrap();
        }
        age(&root);
        let now = super::epoch_millis_now();
        let window = super::ResolvedCutWindow {
            start: now - 60_000,
            end: now,
            open_ended: true,
        };
        let find = |client| {
            super::CutDisplayTrack::find(&root, client, vec![track(client)], &window)
                .map(|track| track.is_some())
        };
        assert!(!find(gone).unwrap());
        assert!(find(still_attached).is_err(), "it shows a still picture");

        // A cut that reads them keeps them.
        let reading = super::cut_sources::try_keep_segments(&root).unwrap();
        super::cut_sources::remove_ended_tracks(&root, Duration::from_mins(1));
        assert!(track(gone).exists());
        drop(reading);
        super::cut_sources::remove_ended_tracks(&root, Duration::from_hours(72));
        assert!(track(gone).exists(), "the window still shows it");
        super::cut_sources::remove_ended_tracks(&root, Duration::from_mins(1));
        assert!(!track(gone).exists());
        assert!(super::cut_sources::display_clock(&root, gone).is_none());
        assert!(track(still_attached).exists());
        assert!(track(old_bmux).exists(), "its client may still write it");
        let _ = fs::remove_dir_all(root);
    }

    /// The cut waits until an attached client wrote what it drew, but not for ever.
    #[test]
    fn a_cut_waits_for_attached_clients_with_a_limit() {
        let root = temp_dir();
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        let client = Uuid::new_v4();
        let _lock = lock_display(&source, client);
        write_clock(&source, client, 0, 50_000);
        let track = source.join(format!("display-{client}.bin"));
        write_display_track(&track, &[stream_opened_frame(0), resize_frame(0, 80, 24)]);
        write_event(&source, 80_000);
        let window = super::ResolvedCutWindow {
            start: 70_000,
            end: 100_000,
            open_ended: true,
        };
        let cut = || {
            let mut plan = plan_of(&source, &root.join("cuts"), window);
            plan.displays_told_at(100_000 * 1_000_000);
            super::execute_recording_cut(plan).unwrap()
        };

        // This client does not answer.
        let asked = std::time::Instant::now();
        cut();
        assert!(asked.elapsed() < Duration::from_secs(30));

        let cut = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                write_display_track(
                    &track,
                    &[
                        stream_opened_frame(0),
                        resize_frame(0, 80, 24),
                        frame_bytes_frame(49_000_000_000),
                    ],
                );
                write_clock(&source, client, 50_001, 100_001);
            });
            cut()
        });
        let frames =
            read_display_track(&Path::new(&cut.path).join(format!("display-{client}.bin")));
        assert!(frames.iter().any(|frame| {
            matches!(frame.event, DisplayTrackEvent::FrameBytes { .. })
                && frame.mono_ns == 19_000_000_000
        }));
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
    #[cfg_attr(windows, ignore = "Windows moves no directory whose files are open")]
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
