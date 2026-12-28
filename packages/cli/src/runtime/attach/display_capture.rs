use bmux_error::{Context, Result};
use bmux_recording_protocol::live_files::{
    DisplayTrackClock, SEGMENTS_LOCK_FILE_NAME, display_clock_file_name, display_lock_file_name,
};
use bmux_recording_protocol::{
    DisplayActivityKind, DisplayCursorShape, DisplayTrackEnvelope, DisplayTrackEvent, write_frame,
};
use bmux_terminal::terminal;
use std::collections::VecDeque;
use std::io::{BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::Instant;
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::{Duration, UNIX_EPOCH};
use switchy_fs::sync::File;
use switchy_thread::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use switchy_thread::sync::{Arc, OnceLock, mpsc};
use switchy_thread::thread;
use switchy_uuid::Uuid;

mod terminal_profile;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorVisualShape {
    Block,
    Bar,
    Underline,
}

#[derive(Debug, Clone, Copy)]
struct CursorReplayState {
    shape: CursorVisualShape,
    blink_enabled: bool,
}

impl Default for CursorReplayState {
    fn default() -> Self {
        Self {
            shape: CursorVisualShape::Block,
            blink_enabled: true,
        }
    }
}

fn update_cursor_replay_state(state: &mut CursorReplayState, data: &[u8]) {
    let mut index = 0usize;
    while index + 4 < data.len() {
        if data[index] != 0x1b || data[index + 1] != b'[' {
            index += 1;
            continue;
        }
        let mut cursor = index + 2;
        let mut value: u16 = 0;
        let mut saw_digit = false;
        while cursor < data.len() && data[cursor].is_ascii_digit() {
            saw_digit = true;
            value = value
                .saturating_mul(10)
                .saturating_add(u16::from(data[cursor].saturating_sub(b'0')));
            cursor += 1;
        }
        if cursor + 1 >= data.len() || data[cursor] != b' ' || data[cursor + 1] != b'q' {
            index += 1;
            continue;
        }
        let ps = if saw_digit { value } else { 0 };
        match ps {
            0 | 1 => {
                state.shape = CursorVisualShape::Block;
                state.blink_enabled = true;
            }
            2 => {
                state.shape = CursorVisualShape::Block;
                state.blink_enabled = false;
            }
            3 => {
                state.shape = CursorVisualShape::Underline;
                state.blink_enabled = true;
            }
            4 => {
                state.shape = CursorVisualShape::Underline;
                state.blink_enabled = false;
            }
            5 => {
                state.shape = CursorVisualShape::Bar;
                state.blink_enabled = true;
            }
            6 => {
                state.shape = CursorVisualShape::Bar;
                state.blink_enabled = false;
            }
            _ => {}
        }
        index = cursor + 2;
    }
}

const fn display_cursor_shape_from_visual(shape: CursorVisualShape) -> DisplayCursorShape {
    match shape {
        CursorVisualShape::Block => DisplayCursorShape::Block,
        CursorVisualShape::Bar => DisplayCursorShape::Bar,
        CursorVisualShape::Underline => DisplayCursorShape::Underline,
    }
}

#[derive(Clone, Copy, Debug)]
struct CellMetrics {
    width: u16,
    height: u16,
}

fn infer_cell_metrics(
    window_width: u16,
    window_height: u16,
    cols: u16,
    rows: u16,
) -> Option<CellMetrics> {
    if window_width == 0 || window_height == 0 || cols == 0 || rows == 0 {
        return None;
    }
    let width = (window_width / cols).max(1);
    let height = (window_height / rows).max(1);
    Some(CellMetrics { width, height })
}

fn capture_stream_open_metrics() -> (Option<u16>, Option<u16>, Option<u16>, Option<u16>) {
    let (window_width_px, window_height_px) =
        terminal::window_size().ok().map_or((None, None), |value| {
            (
                (value.width > 0).then_some(value.width),
                (value.height > 0).then_some(value.height),
            )
        });

    let (cell_width_px, cell_height_px) = terminal::size()
        .ok()
        .and_then(|(cols, rows)| {
            let window_width = window_width_px?;
            let window_height = window_height_px?;
            infer_cell_metrics(window_width, window_height, cols, rows)
        })
        .map_or((None, None), |value| {
            (Some(value.width), Some(value.height))
        });

    (
        cell_width_px,
        cell_height_px,
        window_width_px,
        window_height_px,
    )
}

// Display track types are defined in bmux_ipc for cross-module sharing.

const DISPLAY_CAPTURE_QUEUE_CAPACITY: usize = 4096;
const DISPLAY_CAPTURE_SEGMENT_MAX_AGE: Duration = Duration::from_secs(2);
const DISPLAY_CAPTURE_PRUNE_GRACE: Duration = Duration::from_secs(5);
/// How long a new track waits for a cut that looks at its lock at this moment.
const DISPLAY_LOCK_GRACE: Duration = Duration::from_millis(250);

pub(super) struct DisplayCaptureWriter {
    sender: mpsc::SyncSender<DisplayCaptureCommand>,
    queued_commands: Arc<AtomicUsize>,
    worker: Option<thread::JoinHandle<()>>,
    failure: Arc<CaptureFailure>,
}

/// Partial protocol frames cannot safely be resumed. Finalization retains the
/// original cause; recovery requires a new capture, never deleting the old one.
#[derive(Default)]
struct CaptureFailure {
    cause: OnceLock<String>,
    reported: AtomicBool,
}

impl CaptureFailure {
    fn error(&self) -> Option<bmux_error::Error> {
        self.cause
            .get()
            .map(|cause| bmux_error::err!("display capture incomplete: {cause}"))
    }

    fn fail(&self, error: &bmux_error::Error) {
        if self.cause.set(format!("{error:#}")).is_ok() {
            switchy_log::warn!(error = %error, "display capture degraded; recording incomplete; capture writes stopped");
        }
    }

    fn report_once(&self) -> Result<()> {
        if let Some(error) = self.error()
            && !self.reported.swap(true, Ordering::Relaxed)
        {
            return Err(error);
        }
        Ok(())
    }
}

enum DisplayCaptureCommand {
    Event(DisplayTrackEvent),
    Frame {
        data: Arc<[u8]>,
        cursor_state: Option<crate::runtime::attach::state::AttachCursorState>,
        cursor_changed: bool,
    },
    /// Flush without telling the sender: a cut reads the track's clock.
    Sync,
    Flush(mpsc::Sender<Result<()>>),
    Close(mpsc::Sender<Result<()>>),
}

/// Outcome of writing one event into the current segment.
///
/// An empty image update for an already-empty screen writes nothing, and a
/// segment that received no bytes must not age into a rotation, so the caller
/// needs to distinguish the two cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordOutcome {
    Written,
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    Skipped,
}

/// Writes display events into the current segment file.
///
/// This type deliberately owns no rotation state: without a rolling window,
/// segment index, or segment clock there is nothing for a segment-level write
/// to rotate. That makes the "baseline writes must not rotate" invariant a
/// property of the type rather than something callers must remember.
struct DisplaySegmentWriter {
    writer: Option<BufWriter<Box<dyn Write + Send>>>,
    stream_opened_baseline: DisplayTrackEvent,
    latest_resize: Option<(u16, u16)>,
    replay_grid: bmux_terminal_grid::TerminalGridStream,
    cursor_replay_state: CursorReplayState,
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    /// Digest of the image set last written to this segment (none written yet: the empty
    /// set's): a frame showing the same images writes them again only in a new segment.
    last_images: u64,
}

/// Owns the capture clock, segment rotation, and pruning, and delegates every
/// write to [`DisplaySegmentWriter`].
struct DisplayCaptureFileWriter {
    segment: DisplaySegmentWriter,
    recording_path: PathBuf,
    client_id: Uuid,
    rolling_window: Option<Duration>,
    started_at: Instant,
    segment_index: u64,
    segment_start_ns: u64,
    closed_segments: VecDeque<(PathBuf, u64)>,
    /// Set while this writes into a rolling recording, which may be cut at any time.
    live: Option<LiveTrack>,
}

/// Tells the server that this client writes a display track, and up to when it is on disk (see
/// [`bmux_recording_protocol::live_files`]).
struct LiveTrack {
    /// Held locked as long as the track is written; the system lets go of it with the process.
    lock: File,
    lock_path: PathBuf,
    clock_path: PathBuf,
}

impl LiveTrack {
    fn announce(recording_path: &Path, client_id: Uuid) -> Result<Self> {
        let lock_path = recording_path.join(display_lock_file_name(client_id));
        let lock = open_display_track_file(&lock_path)?;
        let deadline = switchy_time::instant_now() + DISPLAY_LOCK_GRACE;
        while lock
            .try_lock()
            .is_err_and(|error| error.kind() == ErrorKind::WouldBlock)
        {
            if switchy_time::instant_now() >= deadline {
                switchy_log::warn!("display track lock {} is taken", lock_path.display());
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        Ok(Self {
            lock,
            lock_path,
            clock_path: recording_path.join(display_clock_file_name(client_id)),
        })
    }

    /// Every frame up to `clock` is on disk.
    fn written_up_to(&self, clock: DisplayTrackClock) -> Result<()> {
        // A reader sees the old clock or the new one, and never a part.
        let next = self.clock_path.with_extension("clock.tmp");
        switchy_fs::sync::write(&next, clock.to_string())
            .and_then(|()| switchy_fs::sync::rename(&next, &self.clock_path))
            .with_context(|| {
                format!(
                    "failed writing display track clock {}",
                    self.clock_path.display()
                )
            })
    }
}

impl Drop for LiveTrack {
    fn drop(&mut self) {
        let _ = switchy_fs::sync::remove_file(&self.lock_path);
        // Closing the file is not enough: a child process being started may hold a copy of it.
        let _ = self.lock.unlock();
    }
}

/// Whether old segments may be removed now.
enum Removal {
    /// Yes, as long as this file is open.
    Allowed(Option<File>),
    /// A cut reads them: remove them later.
    Later,
}

fn may_remove_segments(recording_path: &Path) -> Removal {
    let Ok(lock) = open_display_track_file(&recording_path.join(SEGMENTS_LOCK_FILE_NAME)) else {
        return Removal::Allowed(None);
    };
    match lock.try_lock() {
        Ok(()) => Removal::Allowed(Some(lock)),
        Err(error) if error.kind() == ErrorKind::WouldBlock => Removal::Later,
        // A file system without locks: a cut could not take one either.
        Err(_) => Removal::Allowed(None),
    }
}

impl DisplayCaptureWriter {
    /// Create a display capture writer backed by a dedicated OS thread.  The
    /// attach loop only enqueues events; disk writes, rotation, and pruning are
    /// kept off the interactive hot path.
    pub(super) fn open(
        recording_id: Uuid,
        recording_path: &Path,
        client_id: Uuid,
        rolling_window_secs: Option<u64>,
    ) -> Result<Self> {
        let mut writer = DisplayCaptureFileWriter::open(
            recording_id,
            recording_path,
            client_id,
            rolling_window_secs.map(Duration::from_secs),
        )?;
        let failure = Arc::new(CaptureFailure::default());
        capture_write(
            &mut writer,
            &failure,
            DisplayCaptureFileWriter::record_stream_opened,
        )?;
        let (sender, receiver) = mpsc::sync_channel(DISPLAY_CAPTURE_QUEUE_CAPACITY);
        let queued_commands = Arc::new(AtomicUsize::new(0));
        let worker_queued_commands = Arc::clone(&queued_commands);
        let worker_failure = Arc::clone(&failure);
        let worker = thread::Builder::new()
            .name(format!("bmux-display-capture-{recording_id}"))
            .spawn(move || {
                super::super::priority::lower_current_thread_background();
                display_capture_writer_loop(
                    &mut writer,
                    receiver,
                    &worker_queued_commands,
                    &worker_failure,
                );
            })
            .context("failed spawning display capture writer thread")?;
        Ok(Self {
            sender,
            queued_commands,
            worker: Some(worker),
            failure,
        })
    }

    pub(super) fn record_resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.enqueue(DisplayCaptureCommand::Event(DisplayTrackEvent::Resize {
            cols,
            rows,
        }))
    }

    /// Degraded writers return true so the fanout will deliver the one-shot
    /// error even when it normally skips frame allocation for full queues.
    pub(super) fn has_frame_capacity(&self) -> bool {
        if self.failure.error().is_some() {
            return true;
        }
        if self.queued_commands.load(Ordering::Relaxed) >= DISPLAY_CAPTURE_QUEUE_CAPACITY {
            self.failure
                .fail(&bmux_error::err!("display capture queue capacity exceeded"));
            return false;
        }
        true
    }

    pub(super) fn record_frame(
        &self,
        data: Arc<[u8]>,
        cursor_state: Option<crate::runtime::attach::state::AttachCursorState>,
        cursor_changed: bool,
    ) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if !self.has_frame_capacity() {
            self.record_dropped_event();
            return self.failure.report_once();
        }
        self.enqueue(DisplayCaptureCommand::Frame {
            data,
            cursor_state,
            cursor_changed,
        })
    }

    pub(super) fn record_activity(&self, kind: DisplayActivityKind) -> Result<()> {
        self.enqueue(DisplayCaptureCommand::Event(DisplayTrackEvent::Activity {
            kind,
        }))
    }

    /// Have everything recorded so far written to disk, without waiting for it.
    pub(super) fn request_sync(&self) -> Result<()> {
        self.enqueue(DisplayCaptureCommand::Sync)
    }

    pub(super) fn record_stream_closed(&mut self) -> Result<()> {
        if self.worker.is_none() {
            return self.failure.error().map_or(Ok(()), Err);
        }
        let (sender, receiver) = mpsc::channel();
        self.queued_commands.fetch_add(1, Ordering::Relaxed);
        if let Err(error) = self.sender.send(DisplayCaptureCommand::Close(sender)) {
            self.queued_commands.fetch_sub(1, Ordering::Relaxed);
            return Err(error).context("display capture writer is closed");
        }
        let result = receiver
            .recv()
            .context("display capture writer closed without acknowledgement")?;
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            return Err(bmux_error::err!("display capture writer thread panicked"));
        }
        result
    }

    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    pub(super) fn record_images(
        &self,
        images: &[bmux_attach_image_protocol::AttachPaneImage],
    ) -> Result<()> {
        self.enqueue(DisplayCaptureCommand::Event(
            DisplayTrackEvent::ImageUpdate {
                images: images.to_vec(),
            },
        ))
    }

    pub(super) fn flush(&self) -> Result<()> {
        if let Some(error) = self.failure.error() {
            return Err(error);
        }
        if self.worker.is_none() {
            return Ok(());
        }
        let (sender, receiver) = mpsc::channel();
        self.queued_commands.fetch_add(1, Ordering::Relaxed);
        if let Err(error) = self.sender.send(DisplayCaptureCommand::Flush(sender)) {
            self.queued_commands.fetch_sub(1, Ordering::Relaxed);
            return Err(error).context("display capture writer is closed");
        }
        receiver
            .recv()
            .context("display capture writer closed without flushing")?
    }

    fn enqueue(&self, command: DisplayCaptureCommand) -> Result<()> {
        if self.failure.error().is_some() {
            return self.failure.report_once();
        }
        self.queued_commands.fetch_add(1, Ordering::Relaxed);
        match self.sender.try_send(command) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => {
                self.queued_commands.fetch_sub(1, Ordering::Relaxed);
                self.record_dropped_event();
                self.failure.report_once()
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.queued_commands.fetch_sub(1, Ordering::Relaxed);
                self.failure
                    .fail(&bmux_error::err!("display capture writer is closed"));
                self.failure.report_once()
            }
        }
    }

    fn record_dropped_event(&self) {
        self.failure
            .fail(&bmux_error::err!("display capture queue capacity exceeded"));
    }
}

impl Drop for DisplayCaptureWriter {
    fn drop(&mut self) {
        if self.worker.is_some() {
            let _ = self.record_stream_closed();
        }
    }
}

/// A digest of an image set: equal sets (same images, placements and bytes) have equal digests.
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
fn image_set_digest(images: &[bmux_attach_image_protocol::AttachPaneImage]) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::hash::DefaultHasher::new();
    images.len().hash(&mut hasher);
    for image in images {
        match bmux_codec::to_vec(image) {
            Ok(encoded) => encoded.hash(&mut hasher),
            // An image that does not encode is never taken to be the same as another.
            Err(_) => return u64::MAX ^ hasher.finish(),
        }
    }
    hasher.finish()
}

impl DisplaySegmentWriter {
    /// Swap in a new output file, flushing whatever is still buffered for the
    /// outgoing one first.
    ///
    /// Flushing is folded into the swap so buffered bytes for a closed segment
    /// cannot be dropped by reordering the two steps at a call site. Replay
    /// state (grid, cursor, last resize) is intentionally preserved so the next
    /// segment can emit a self-contained baseline.
    fn replace_output(&mut self, file: switchy_fs::sync::File) -> Result<()> {
        self.flush()?;
        self.writer = Some(BufWriter::new(Box::new(file)));
        // The new segment states the images shown again, as it does the screen.
        #[cfg(any(
            feature = "image-sixel",
            feature = "image-kitty",
            feature = "image-iterm2"
        ))]
        {
            self.last_images = image_set_digest(&[]);
        }
        Ok(())
    }

    /// Write the events that let a replayer start from this segment alone: the
    /// stream-opened metadata, the last known size, and a full repaint.
    ///
    /// All three share `mono_ns` so a segment's opening events carry the exact
    /// segment boundary timestamp instead of drifting later clock reads.
    fn write_baseline(&mut self, mono_ns: u64) -> Result<()> {
        self.write(self.stream_opened_baseline.clone(), mono_ns)?;
        if let Some((cols, rows)) = self.latest_resize {
            self.write(DisplayTrackEvent::Resize { cols, rows }, mono_ns)?;
        }
        let repaint = bmux_terminal_grid::full_screen_repaint_bytes(self.replay_grid.grid());
        if !repaint.is_empty() {
            self.write(DisplayTrackEvent::FrameBytes { data: repaint }, mono_ns)?;
        }
        Ok(())
    }

    fn write_cursor_snapshot(
        &mut self,
        cursor_state: Option<crate::runtime::attach::state::AttachCursorState>,
        mono_ns: u64,
    ) -> Result<RecordOutcome> {
        let (x, y, visible) =
            cursor_state.map_or((0, 0, false), |state| (state.x, state.y, state.visible));
        self.write(
            DisplayTrackEvent::CursorSnapshot {
                x,
                y,
                visible,
                shape: display_cursor_shape_from_visual(self.cursor_replay_state.shape),
                blink_enabled: self.cursor_replay_state.blink_enabled,
            },
            mono_ns,
        )
    }

    fn write(&mut self, event: DisplayTrackEvent, mono_ns: u64) -> Result<RecordOutcome> {
        if let DisplayTrackEvent::Resize { cols, rows } = &event
            && *cols > 0
            && *rows > 0
        {
            self.latest_resize = Some((*cols, *rows));
            let _ = self.replay_grid.resize(*cols, *rows);
        }
        if let DisplayTrackEvent::FrameBytes { data } = &event {
            update_cursor_replay_state(&mut self.cursor_replay_state, data);
            self.replay_grid.process(data);
        }
        #[cfg(any(
            feature = "image-sixel",
            feature = "image-kitty",
            feature = "image-iterm2"
        ))]
        if let DisplayTrackEvent::ImageUpdate { images } = &event {
            let digest = image_set_digest(images);
            if digest == self.last_images {
                return Ok(RecordOutcome::Skipped);
            }
            self.last_images = digest;
        }
        let envelope = DisplayTrackEnvelope { mono_ns, event };
        let writer = self
            .writer
            .as_mut()
            .context("display capture output stopped")?;
        write_frame(writer, &envelope)
            .map_err(|e| bmux_error::err!("display track write_frame failed: {e}"))?;
        Ok(RecordOutcome::Written)
    }

    fn flush(&mut self) -> Result<()> {
        self.writer
            .as_mut()
            .context("display capture output stopped")?
            .flush()
            .context("failed flushing display capture writer")
    }
}

impl DisplayCaptureFileWriter {
    fn open(
        recording_id: Uuid,
        recording_path: &Path,
        client_id: Uuid,
        rolling_window: Option<Duration>,
    ) -> Result<Self> {
        switchy_fs::sync::create_dir_all(recording_path).with_context(|| {
            format!(
                "failed creating recording path {}",
                recording_path.display()
            )
        })?;
        let live = rolling_window
            .map(|_| LiveTrack::announce(recording_path, client_id))
            .transpose()?;
        let display_track_path =
            display_track_output_path(recording_path, client_id, 0, rolling_window);
        let file = open_display_track_file(&display_track_path)?;
        let stream_opened_baseline = capture_stream_opened_event(recording_id, client_id);
        let latest_resize = current_terminal_size();
        let (initial_cols, initial_rows) = latest_resize.unwrap_or((80, 24));
        let replay_grid = bmux_terminal_grid::TerminalGridStream::new(
            initial_cols.max(1),
            initial_rows.max(1),
            bmux_terminal_grid::GridLimits::default(),
        )
        .expect("display capture replay grid dimensions are valid");
        Ok(Self {
            segment: DisplaySegmentWriter {
                writer: Some(BufWriter::new(Box::new(file))),
                stream_opened_baseline,
                latest_resize,
                replay_grid,
                cursor_replay_state: CursorReplayState::default(),
                #[cfg(any(
                    feature = "image-sixel",
                    feature = "image-kitty",
                    feature = "image-iterm2"
                ))]
                last_images: image_set_digest(&[]),
            },
            recording_path: recording_path.to_path_buf(),
            client_id,
            rolling_window,
            started_at: switchy_time::instant_now(),
            segment_index: 0,
            segment_start_ns: 0,
            closed_segments: VecDeque::new(),
            live,
        })
    }

    fn record_stream_opened(&mut self) -> Result<()> {
        self.segment.write_baseline(self.elapsed_ns())?;
        self.sync()
    }

    /// Flush, and tell a cut up to when the track is on disk.
    fn sync(&mut self) -> Result<()> {
        self.flush()?;
        let Some(live) = &self.live else {
            return Ok(());
        };
        let wall = switchy_time::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        live.written_up_to(DisplayTrackClock {
            mono_ns: self.elapsed_ns(),
            wall_epoch_ns: duration_nanos_u64(wall),
        })
    }

    fn elapsed_ns(&self) -> u64 {
        duration_nanos_u64(switchy_time::instant_now().saturating_duration_since(self.started_at))
    }

    fn record_cursor_snapshot(
        &mut self,
        cursor_state: Option<crate::runtime::attach::state::AttachCursorState>,
    ) -> Result<()> {
        let mono_ns = self.elapsed_ns();
        if self.segment.write_cursor_snapshot(cursor_state, mono_ns)? == RecordOutcome::Written {
            self.maybe_rotate(mono_ns)?;
        }
        Ok(())
    }

    /// Record one externally queued event, then consider rotation exactly once.
    ///
    /// This is the only path that can rotate: baseline writes go straight to
    /// [`DisplaySegmentWriter`], which cannot reach rotation at all.
    fn record(&mut self, event: DisplayTrackEvent) -> Result<()> {
        let mono_ns = self.elapsed_ns();
        if self.segment.write(event, mono_ns)? == RecordOutcome::Written {
            self.maybe_rotate(mono_ns)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.segment.flush()
    }

    fn maybe_rotate(&mut self, mono_ns: u64) -> Result<()> {
        if self.rolling_window.is_none() {
            return Ok(());
        }
        let segment_age = Duration::from_nanos(mono_ns.saturating_sub(self.segment_start_ns));
        if segment_age < DISPLAY_CAPTURE_SEGMENT_MAX_AGE {
            return Ok(());
        }
        self.rotate(mono_ns)
    }

    fn rotate(&mut self, end_ns: u64) -> Result<()> {
        let old_path =
            display_track_segment_path(&self.recording_path, self.client_id, self.segment_index);
        self.closed_segments.push_back((old_path, end_ns));
        self.segment_index = self.segment_index.saturating_add(1);
        self.segment_start_ns = end_ns;
        let new_path =
            display_track_segment_path(&self.recording_path, self.client_id, self.segment_index);
        self.segment
            .replace_output(open_display_track_file(&new_path)?)?;
        self.segment.write_baseline(end_ns)?;
        self.sync()?;
        self.prune_closed_segments(end_ns)
    }

    fn prune_closed_segments(&mut self, now_ns: u64) -> Result<()> {
        let Some(window) = self.rolling_window else {
            return Ok(());
        };
        let retention = window.saturating_add(DISPLAY_CAPTURE_PRUNE_GRACE);
        let cutoff_ns = now_ns.saturating_sub(duration_nanos_u64(retention));
        if self
            .closed_segments
            .front()
            .is_none_or(|(_, end_ns)| *end_ns >= cutoff_ns)
        {
            return Ok(());
        }
        // A cut that reads them now gets to finish; the next rotation removes them.
        let Removal::Allowed(_lock) = may_remove_segments(&self.recording_path) else {
            return Ok(());
        };
        while self
            .closed_segments
            .front()
            .is_some_and(|(_, end_ns)| *end_ns < cutoff_ns)
        {
            let Some((path, _)) = self.closed_segments.pop_front() else {
                break;
            };
            if let Err(error) = switchy_fs::sync::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                return Err(error).with_context(|| {
                    format!(
                        "failed removing old display track segment {}",
                        path.display()
                    )
                });
            }
        }
        Ok(())
    }
}

fn capture_write(
    writer: &mut DisplayCaptureFileWriter,
    failure: &CaptureFailure,
    operation: impl FnOnce(&mut DisplayCaptureFileWriter) -> Result<()>,
) -> Result<()> {
    if let Some(error) = failure.error() {
        stop_capture_output(writer);
        return Err(error);
    }
    if let Err(error) = operation(writer) {
        failure.fail(&error);
        stop_capture_output(writer);
        return Err(error).context("display capture incomplete");
    }
    Ok(())
}

fn stop_capture_output(writer: &mut DisplayCaptureFileWriter) {
    if let Some(output) = writer.segment.writer.take() {
        // BufWriter::drop retries buffered writes. Disassemble it instead: the
        // failed tail remains incomplete and must not be appended to or retried.
        let _ = output.into_parts();
    }
    // No cut waits for this track any more.
    writer.live = None;
}

fn display_capture_writer_loop(
    writer: &mut DisplayCaptureFileWriter,
    receiver: mpsc::Receiver<DisplayCaptureCommand>,
    queued_commands: &AtomicUsize,
    failure: &CaptureFailure,
) {
    for command in receiver {
        queued_commands.fetch_sub(1, Ordering::Relaxed);
        match command {
            DisplayCaptureCommand::Event(event) => {
                let _ = capture_write(writer, failure, |writer| writer.record(event));
            }
            DisplayCaptureCommand::Frame {
                data,
                cursor_state,
                cursor_changed,
            } => {
                let _ = capture_write(writer, failure, |writer| {
                    writer.record(DisplayTrackEvent::FrameBytes {
                        data: data.to_vec(),
                    })?;
                    writer.record(DisplayTrackEvent::Activity {
                        kind: DisplayActivityKind::Output,
                    })?;
                    writer.record_cursor_snapshot(cursor_state)?;
                    if cursor_changed {
                        writer.record(DisplayTrackEvent::Activity {
                            kind: DisplayActivityKind::Cursor,
                        })?;
                    }
                    Ok(())
                });
            }
            DisplayCaptureCommand::Sync => {
                let _ = capture_write(writer, failure, DisplayCaptureFileWriter::sync);
            }
            DisplayCaptureCommand::Flush(ack) => {
                let _ = ack.send(capture_write(
                    writer,
                    failure,
                    DisplayCaptureFileWriter::flush,
                ));
            }
            DisplayCaptureCommand::Close(ack) => {
                let result = capture_write(writer, failure, |writer| {
                    writer.record(DisplayTrackEvent::StreamClosed)?;
                    writer.sync()
                });
                let _ = ack.send(result);
                break;
            }
        }
    }
    if failure.error().is_some() {
        stop_capture_output(writer);
    }
}

fn capture_stream_opened_event(recording_id: Uuid, client_id: Uuid) -> DisplayTrackEvent {
    let (cell_width_px, cell_height_px, window_width_px, window_height_px) =
        capture_stream_open_metrics();
    let terminal_profile = terminal_profile::detect_render_profile();
    let terminal_profile_bytes = terminal_profile
        .as_ref()
        .and_then(|p| bmux_ipc::encode(p).ok());
    DisplayTrackEvent::StreamOpened {
        client_id,
        recording_id,
        cell_width_px,
        cell_height_px,
        window_width_px,
        window_height_px,
        terminal_profile: terminal_profile_bytes,
    }
}

fn current_terminal_size() -> Option<(u16, u16)> {
    let Ok((cols, rows)) = terminal::size() else {
        return None;
    };
    (cols > 0 && rows > 0).then_some((cols, rows))
}

fn open_display_track_file(path: &Path) -> Result<switchy_fs::sync::File> {
    switchy_fs::sync::OpenOptions::new()
        .create(true)
        .append(true)
        // Windows locks no file that is opened only for appending.
        .read(true)
        .open(path)
        .with_context(|| format!("failed opening display track {}", path.display()))
}

fn duration_nanos_u64(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos().min(u128::from(u64::MAX))).unwrap_or(u64::MAX)
}

fn display_track_path(recording_path: &Path, client_id: Uuid) -> PathBuf {
    recording_path.join(format!("display-{client_id}.bin"))
}

fn display_track_segment_path(recording_path: &Path, client_id: Uuid, index: u64) -> PathBuf {
    recording_path.join(format!("display-{client_id}.part{index}.bin"))
}

fn display_track_output_path(
    recording_path: &Path,
    client_id: Uuid,
    index: u64,
    rolling_window: Option<Duration>,
) -> PathBuf {
    if rolling_window.is_some() {
        display_track_segment_path(recording_path, client_id, index)
    } else {
        display_track_path(recording_path, client_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_recording_protocol::read_frames;
    use switchy_thread::sync::Mutex;

    struct FailingOutput {
        calls: Arc<AtomicUsize>,
        bytes: Arc<Mutex<Vec<u8>>>,
        successful_writes: usize,
        fail_flush: bool,
    }

    impl Write for FailingOutput {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            if call >= self.successful_writes {
                return Err(std::io::Error::other("injected capture disk full"));
            }
            self.bytes
                .lock()
                .expect("bytes lock")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if self.fail_flush {
                self.calls.fetch_add(1, Ordering::Relaxed);
                return Err(std::io::Error::other("injected capture flush failure"));
            }
            Ok(())
        }
    }

    /// Each encoded event performs a prefix write and a payload write. A
    /// one-byte buffer makes the injected failure independent of OS buffering.
    /// Exercise frame bytes, output activity, cursor snapshot and cursor activity.
    #[test]
    fn capture_failure_stops_frame_activity_and_cursor_writes() {
        for successful_writes in 0..8 {
            let dir = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
            let (mut writer, client_id) = rolling_writer(dir.path());
            writer.rolling_window = None;
            let calls = Arc::new(AtomicUsize::new(0));
            let bytes = Arc::new(Mutex::new(Vec::new()));
            writer.segment.writer = Some(BufWriter::with_capacity(
                1,
                Box::new(FailingOutput {
                    calls: Arc::clone(&calls),
                    bytes: Arc::clone(&bytes),
                    successful_writes,
                    fail_flush: false,
                }),
            ));
            let failure = CaptureFailure::default();
            let (sender, receiver) = mpsc::sync_channel(4);
            let (flush_ack, flush_result) = mpsc::channel();
            let (close_ack, close_result) = mpsc::channel();
            sender
                .try_send(DisplayCaptureCommand::Frame {
                    data: Arc::from(&b"hello"[..]),
                    cursor_state: None,
                    cursor_changed: true,
                })
                .expect("frame queued");
            sender
                .try_send(DisplayCaptureCommand::Event(DisplayTrackEvent::Activity {
                    kind: DisplayActivityKind::Input,
                }))
                .expect("activity queued");
            sender
                .try_send(DisplayCaptureCommand::Flush(flush_ack))
                .expect("flush queued");
            sender
                .try_send(DisplayCaptureCommand::Close(close_ack))
                .expect("close queued");
            let queued = AtomicUsize::new(4);
            display_capture_writer_loop(&mut writer, receiver, &queued, &failure);

            assert_eq!(queued.load(Ordering::Relaxed), 0);
            assert_eq!(calls.load(Ordering::Relaxed), successful_writes + 1);
            assert!(
                writer.segment.writer.is_none(),
                "failed buffers are disarmed"
            );
            assert!(
                failure.report_once().is_err(),
                "one degradation notification"
            );
            assert!(
                failure.report_once().is_ok(),
                "no repeated interactive errors"
            );
            for result in [flush_result, close_result] {
                let error = result
                    .recv()
                    .expect("acknowledged")
                    .expect_err("incomplete capture");
                assert!(error.to_string().contains("incomplete"));
                assert!(error.to_string().contains("injected capture disk full"));
            }
            let data = bytes.lock().expect("bytes lock");
            let events = read_frames::<DisplayTrackEnvelope>(&data).expect("valid prefix");
            assert_eq!(events.frames.len(), successful_writes / 2);
            assert_eq!(events.bytes_remaining, (successful_writes % 2) * 4);
            assert!(
                !events
                    .frames
                    .iter()
                    .any(|event| matches!(event.event, DisplayTrackEvent::StreamClosed))
            );
            drop(data);
            drop(writer);
            assert_eq!(
                calls.load(Ordering::Relaxed),
                successful_writes + 1,
                "drop must not retry"
            );
            assert!(
                display_track_segment_path(dir.path(), client_id, 0).exists(),
                "recording retained"
            );
        }
    }

    /// What a recording holds of a full frame of `paint` in `size` cells, on a terminal that
    /// draws Kitty images.
    #[cfg(feature = "image-kitty")]
    fn recorded_frame(
        size: (u16, u16),
        paint: &dyn Fn(&mut bmux_tui::paint::PaintCx<'_, '_>),
    ) -> Vec<u8> {
        use bmux_attach_pipeline::frame_presenter::{FramePresenter, FrameSpec, Presented};

        let mut presenter = FramePresenter::new();
        presenter.set_image_host(
            bmux_image::host_caps::HostImageCapabilities {
                kitty_graphics: true,
                cell_pixel_width: 8,
                cell_pixel_height: 16,
                ..Default::default()
            },
            bmux_image::ImageConfig::default(),
        );
        let frame = presenter
            .present(
                &FrameSpec {
                    full: true,
                    size,
                    margins: false,
                    host: true,
                },
                |canvas| {
                    paint(canvas.cx());
                    Ok::<_, std::convert::Infallible>(())
                },
            )
            .expect("painted");
        let Presented::Frame(bytes) = frame.presented else {
            panic!("a frame");
        };
        let dir = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
        let client = Uuid::new_v4();
        let mut capture = DisplayCaptureWriter::open(Uuid::new_v4(), dir.path(), client, None)
            .expect("capture opens");
        capture
            .record_frame(bytes.into(), None, false)
            .expect("recorded");
        capture.record_stream_closed().expect("finalized");
        drop(capture);
        segment_events(&display_track_path(dir.path(), client))
            .into_iter()
            .filter_map(|event| match event.event {
                DisplayTrackEvent::FrameBytes { data } => Some(data),
                _ => None,
            })
            .collect::<Vec<_>>()
            .concat()
    }

    /// A recording holds a GPU layer's fallback, never the layer: it records what a frame with
    /// the fallback as an ordinary image does, whatever the window beside it samples.
    #[cfg(feature = "image-kitty")]
    #[test]
    fn a_recording_holds_the_fallback_of_a_gpu_layer() {
        use bmux_tui::damage::Damage;
        use bmux_tui::geometry::Rect;
        use bmux_tui::gpu_layer::{GpuContextToken, GpuLayer};
        use bmux_tui::image::{
            ImageContribution, ImageFit, ImageLifecycle, ImagePayload, ImagePixelFormat,
            ImagePlacement,
        };
        use bmux_tui::native_picture::PictureCapabilities;
        use bmux_tui::paint::{LocalRect, PaintCx};
        use bmux_tui::presentation::PresentationState;

        let area = Rect::new(0, 0, 12, 4);
        let context = GpuContextToken::new(1);
        let payload = ImagePayload::Pixels {
            bytes: [200, 10, 20, 255].repeat(4).into(),
            width: 2,
            height: 2,
            format: ImagePixelFormat::Rgba8,
        };
        let source: Arc<dyn std::any::Any + Send + Sync> = Arc::new(());
        let cells = |cx: &mut PaintCx<'_, '_>| {
            cx.write_line(LocalRect::new(0, 3, 5, 1), &"cells".into());
        };
        let layer = |cx: &mut PaintCx<'_, '_>| {
            cells(cx);
            cx.push_gpu_layer(GpuLayer {
                context,
                key: "view".into(),
                source: Arc::clone(&source),
                destination: Rect::new(2, 0, 4, 2),
                clip: Rect::new(2, 0, 4, 2),
                z: 0,
                generation: 1,
                fallback: Some(payload.clone()),
            });
        };
        let image = |cx: &mut PaintCx<'_, '_>| {
            cells(cx);
            cx.push_image(ImageContribution::Present(ImagePlacement {
                key: "view".into(),
                payload: payload.clone(),
                destination: Rect::new(2, 0, 4, 2),
                fit: ImageFit::Stretch,
                // A layer's fallback keeps its whole bounds, so that hiding a part does not squeeze it.
                allocation: Some(Rect::new(2, 0, 4, 2).into()),
                clip: Rect::new(2, 0, 4, 2),
                lifecycle: ImageLifecycle::Frame,
                z: 0,
            }));
        };
        let mut window = PresentationState::new(area);
        window.set_picture_capabilities(
            PictureCapabilities::CELLS_ONLY.with_shared_gpu(Some(context)),
        );
        let shown = window.prepare(Damage::Full, layer).expect("a frame");
        assert_eq!(shown.gpu_layers().len(), 1, "the window samples it");

        let size = (area.width, area.height);
        let recorded = recorded_frame(size, &layer);
        let has = |text: &[u8]| recorded.windows(text.len()).any(|part| part == text);
        assert!(has(b"cells"));
        assert!(has(b"\x1b_G"), "the fallback's pixels");
        assert_eq!(recorded, recorded_frame(size, &image));
    }

    #[test]
    fn capture_standalone_activity_failure_stops_following_events() {
        let dir = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
        let (mut writer, _) = rolling_writer(dir.path());
        writer.rolling_window = None;
        let calls = Arc::new(AtomicUsize::new(0));
        writer.segment.writer = Some(BufWriter::with_capacity(
            1,
            Box::new(FailingOutput {
                calls: Arc::clone(&calls),
                bytes: Arc::new(Mutex::new(Vec::new())),
                successful_writes: 0,
                fail_flush: false,
            }),
        ));
        let failure = CaptureFailure::default();
        let (sender, receiver) = mpsc::sync_channel(3);
        for kind in [DisplayActivityKind::Input, DisplayActivityKind::Cursor] {
            sender
                .try_send(DisplayCaptureCommand::Event(DisplayTrackEvent::Activity {
                    kind,
                }))
                .expect("activity queued");
        }
        let (ack, result) = mpsc::channel();
        sender
            .try_send(DisplayCaptureCommand::Close(ack))
            .expect("close queued");
        let queued = AtomicUsize::new(3);
        display_capture_writer_loop(&mut writer, receiver, &queued, &failure);
        assert!(result.recv().expect("close acknowledged").is_err());
        assert_eq!(queued.load(Ordering::Relaxed), 0);
        drop(writer);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn capture_flush_failure_is_terminal_and_new_capture_can_recover() {
        let dir = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
        let (mut writer, client_id) = rolling_writer(dir.path());
        writer.rolling_window = None;
        let calls = Arc::new(AtomicUsize::new(0));
        writer.segment.writer = Some(BufWriter::new(Box::new(FailingOutput {
            calls: Arc::clone(&calls),
            bytes: Arc::new(Mutex::new(Vec::new())),
            successful_writes: usize::MAX,
            fail_flush: true,
        })));
        writer
            .record(DisplayTrackEvent::Resize { cols: 80, rows: 24 })
            .expect("buffered event");
        let failure = CaptureFailure::default();
        assert!(capture_write(&mut writer, &failure, DisplayCaptureFileWriter::flush).is_err());
        let failed_calls = calls.load(Ordering::Relaxed);
        assert!(capture_write(&mut writer, &failure, DisplayCaptureFileWriter::flush).is_err());
        drop(writer);
        assert_eq!(calls.load(Ordering::Relaxed), failed_calls);
        assert!(display_track_segment_path(dir.path(), client_id, 0).exists());

        // Recovery deliberately uses a fresh identity, never appending to a
        // failed stream or removing evidence from the previous capture.
        let mut recovered =
            DisplayCaptureWriter::open(Uuid::new_v4(), dir.path(), Uuid::new_v4(), None)
                .expect("fresh capture opens");
        recovered
            .record_activity(DisplayActivityKind::Input)
            .expect("capture usable");
        recovered
            .record_stream_closed()
            .expect("fresh capture finalizes");
        recovered
            .record_stream_closed()
            .expect("finalization is idempotent");
        recovered
            .flush()
            .expect("finalized capture flush is harmless");
    }

    #[test]
    fn capture_queue_overflow_is_bounded_and_reports_incomplete_once() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let mut capture = DisplayCaptureWriter {
            sender,
            queued_commands: Arc::new(AtomicUsize::new(0)),
            worker: None,
            failure: Arc::new(CaptureFailure::default()),
        };
        capture
            .record_activity(DisplayActivityKind::Input)
            .expect("first queued");
        assert!(capture.record_activity(DisplayActivityKind::Input).is_err());
        assert!(capture.record_activity(DisplayActivityKind::Input).is_ok());
        assert_eq!(capture.queued_commands.load(Ordering::Relaxed), 1);
        assert!(receiver.try_recv().is_ok());
        assert!(
            receiver.try_recv().is_err(),
            "nothing more enqueued after degradation"
        );
        assert!(
            capture.flush().is_err(),
            "overflow cannot finalize as complete"
        );
        assert!(capture.record_stream_closed().is_err());
    }

    #[test]
    fn capture_preflight_overflow_cannot_silently_drop_frames() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        let mut capture = DisplayCaptureWriter {
            sender,
            queued_commands: Arc::new(AtomicUsize::new(DISPLAY_CAPTURE_QUEUE_CAPACITY)),
            worker: None,
            failure: Arc::new(CaptureFailure::default()),
        };
        assert!(
            !capture.has_frame_capacity(),
            "preflight detects the full queue"
        );
        assert!(
            capture.has_frame_capacity(),
            "fanout must deliver degradation"
        );
        assert!(
            capture
                .record_frame(Arc::from(&b"frame"[..]), None, false)
                .is_err()
        );
        assert!(
            capture
                .record_frame(Arc::from(&b"frame"[..]), None, false)
                .is_ok()
        );
        assert!(capture.record_stream_closed().is_err());
    }

    #[test]
    fn capture_buffered_failure_does_not_retry_on_drop() {
        let dir = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
        let (mut writer, _) = rolling_writer(dir.path());
        writer.rolling_window = None;
        let calls = Arc::new(AtomicUsize::new(0));
        writer.segment.writer = Some(BufWriter::new(Box::new(FailingOutput {
            calls: Arc::clone(&calls),
            bytes: Arc::new(Mutex::new(Vec::new())),
            successful_writes: 0,
            fail_flush: false,
        })));
        writer
            .record(DisplayTrackEvent::Resize { cols: 80, rows: 24 })
            .expect("buffered event");
        assert_eq!(calls.load(Ordering::Relaxed), 0, "event is still buffered");
        let failure = CaptureFailure::default();
        assert!(capture_write(&mut writer, &failure, DisplayCaptureFileWriter::flush).is_err());
        drop(writer);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "buffered bytes are never retried"
        );
    }

    const ROLLING_WINDOW: Duration = Duration::from_secs(10);
    const SECOND_NS: u64 = 1_000_000_000;

    fn rolling_writer(dir: &Path) -> (DisplayCaptureFileWriter, Uuid) {
        let client_id = Uuid::new_v4();
        let writer =
            DisplayCaptureFileWriter::open(Uuid::new_v4(), dir, client_id, Some(ROLLING_WINDOW))
                .expect("rolling display capture writer opens");
        (writer, client_id)
    }

    fn segment_events(path: &Path) -> Vec<DisplayTrackEnvelope> {
        let bytes = std::fs::read(path).expect("segment file is readable");
        let result =
            read_frames::<DisplayTrackEnvelope>(&bytes).expect("segment frames decode cleanly");
        assert_eq!(result.bytes_remaining, 0, "segment must not be truncated");
        result.frames
    }

    /// Rotation must advance by exactly one segment per call, and the new
    /// segment must open with its own baseline.
    #[test]
    fn rotate_advances_exactly_one_segment() {
        let dir = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
        let (mut writer, client_id) = rolling_writer(dir.path());

        writer
            .rotate(50 * SECOND_NS)
            .expect("rotation past the segment age succeeds");

        assert_eq!(writer.segment_index, 1);
        assert_eq!(writer.closed_segments.len(), 1);
        assert_eq!(writer.segment_start_ns, 50 * SECOND_NS);
        assert!(display_track_segment_path(dir.path(), client_id, 1).exists());
    }

    /// A rotation baseline is stamped at the segment boundary, so seeking to a
    /// segment start yields a coherent stream-opened/resize/repaint prefix.
    #[test]
    fn segment_baseline_events_share_boundary_timestamp() {
        let dir = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
        let (mut writer, client_id) = rolling_writer(dir.path());
        let boundary_ns = 7 * SECOND_NS;

        writer.rotate(boundary_ns).expect("rotation succeeds");
        writer.flush().expect("flush succeeds");

        let events = segment_events(&display_track_segment_path(dir.path(), client_id, 1));
        assert!(
            !events.is_empty(),
            "a rotated segment starts with a baseline"
        );
        for envelope in &events {
            assert_eq!(
                envelope.mono_ns, boundary_ns,
                "baseline events carry the segment boundary timestamp"
            );
        }
        assert!(matches!(
            events.first().map(|envelope| &envelope.event),
            Some(DisplayTrackEvent::StreamOpened { .. })
        ));
    }

    /// Aged events must rotate at most once each and prune old segments, so a
    /// long rolling-window capture stays bounded in segment count and disk use.
    ///
    /// This exercises the rotation/pruning policy, not the old recursion: the
    /// recursion is now prevented structurally (baseline writes go through
    /// [`DisplaySegmentWriter`], which cannot reach rotation), so there is no
    /// runtime path left for a test to drive into it.
    #[test]
    fn rolling_window_capture_stays_bounded() {
        let dir = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
        let (mut writer, client_id) = rolling_writer(dir.path());

        for step in 0..40_u64 {
            let mono_ns = step * 5 * SECOND_NS;
            let outcome = writer
                .segment
                .write(
                    DisplayTrackEvent::FrameBytes {
                        data: format!("frame {step}\r\n").into_bytes(),
                    },
                    mono_ns,
                )
                .expect("segment write succeeds");
            assert_eq!(outcome, RecordOutcome::Written);
            writer
                .maybe_rotate(mono_ns)
                .expect("rotation stays bounded across many segments");
        }
        writer.flush().expect("flush succeeds");

        assert_eq!(
            writer.segment_index, 39,
            "each aged event rotates at most once"
        );
        assert!(
            writer.closed_segments.len() < 5,
            "pruning bounds retained segments, got {}",
            writer.closed_segments.len()
        );
        assert!(
            !display_track_segment_path(dir.path(), client_id, 0).exists(),
            "segments older than the retention window are pruned"
        );
    }

    fn clock(dir: &Path, client_id: Uuid) -> DisplayTrackClock {
        std::fs::read_to_string(dir.join(display_clock_file_name(client_id)))
            .expect("the clock is readable")
            .parse()
            .expect("a clock")
    }

    /// A cut reads what was drawn before it asked, and sees which clients write.
    #[test]
    fn a_sync_puts_every_frame_on_disk_and_says_so() {
        let dir = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
        let client_id = Uuid::new_v4();
        let mut capture =
            DisplayCaptureWriter::open(Uuid::new_v4(), dir.path(), client_id, Some(10))
                .expect("capture opens");
        let lock_path = dir.path().join(display_lock_file_name(client_id));
        assert!(
            File::open(&lock_path)
                .expect("lock file")
                .try_lock_shared()
                .is_err_and(|error| error.kind() == ErrorKind::WouldBlock),
            "the client holds its lock while it writes"
        );
        let opened = clock(dir.path(), client_id);
        capture
            .record_frame(Arc::from(&b"the last line"[..]), None, false)
            .expect("frame queued");
        capture.request_sync().expect("sync queued");
        bmux_test_support::wait::until("the track to be on disk", || {
            clock(dir.path(), client_id) != opened
        });
        let synced = clock(dir.path(), client_id);
        assert!(synced.wall_epoch_ns >= opened.wall_epoch_ns);
        let events = segment_events(&display_track_segment_path(dir.path(), client_id, 0));
        let frame = events
            .iter()
            .find(|frame| {
                matches!(&frame.event, DisplayTrackEvent::FrameBytes { data }
                    if data.as_slice() == b"the last line")
            })
            .expect("the frame is on disk");
        assert!(frame.mono_ns <= synced.mono_ns);

        capture.record_stream_closed().expect("capture closes");
        assert!(!lock_path.exists(), "a closed track is not waited for");
    }

    /// Old segments stay while a cut reads them, and go afterwards.
    #[test]
    fn segments_a_cut_reads_are_not_pruned() {
        let dir = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
        let (mut writer, client_id) = rolling_writer(dir.path());
        let first = display_track_segment_path(dir.path(), client_id, 0);
        let cut = open_display_track_file(&dir.path().join(SEGMENTS_LOCK_FILE_NAME))
            .expect("lock file opens");
        cut.try_lock_shared().expect("the cut locks");
        writer.rotate(5 * SECOND_NS).expect("rotates");
        writer.rotate(50 * SECOND_NS).expect("rotates");
        assert!(first.exists(), "a cut reads it");
        // Not by closing it: a program that another test starts meanwhile has the file open, and
        // with it the lock, for a moment.
        cut.unlock().expect("the cut is done");
        drop(cut);
        writer.rotate(55 * SECOND_NS).expect("rotates");
        assert!(!first.exists(), "the cut is done");
    }

    /// An empty image update for an already-empty screen writes nothing, so it
    /// must not age the segment into a rotation.
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    #[test]
    fn empty_image_update_does_not_rotate() {
        let dir = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
        let (mut writer, _client_id) = rolling_writer(dir.path());

        let outcome = writer
            .segment
            .write(
                DisplayTrackEvent::ImageUpdate { images: Vec::new() },
                50 * SECOND_NS,
            )
            .expect("empty image update succeeds");

        assert_eq!(outcome, RecordOutcome::Skipped);
        assert_eq!(
            writer.segment_index, 0,
            "a skipped write must not trigger rotation"
        );
    }

    /// A frame showing the images the segment last recorded records nothing more; a change,
    /// or a new segment, records them.
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    #[test]
    fn unchanged_images_are_recorded_once_per_segment() {
        let dir = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
        let (mut writer, client_id) = rolling_writer(dir.path());
        let image = |row: u16| bmux_attach_image_protocol::AttachPaneImage {
            id: 1,
            protocol: bmux_attach_image_protocol::AttachImageProtocol::Sixel,
            raw_data: std::sync::Arc::from(vec![7_u8; 4096]),
            compression: bmux_attach_image_protocol::CompressionId::None,
            position_row: row,
            position_col: 0,
            cell_rows: 2,
            cell_cols: 2,
            pixel_width: 16,
            pixel_height: 32,
        };
        let update = |images: Vec<_>, writer: &mut DisplayCaptureFileWriter| {
            writer
                .segment
                .write(DisplayTrackEvent::ImageUpdate { images }, SECOND_NS)
                .expect("image update succeeds")
        };
        assert_eq!(update(vec![image(0)], &mut writer), RecordOutcome::Written);
        assert_eq!(update(vec![image(0)], &mut writer), RecordOutcome::Skipped);
        assert_eq!(update(vec![image(1)], &mut writer), RecordOutcome::Written);
        let next = display_track_segment_path(dir.path(), client_id, 1);
        let file = open_display_track_file(&next).expect("next segment opens");
        writer.segment.replace_output(file).expect("segment swaps");
        assert_eq!(
            update(vec![image(1)], &mut writer),
            RecordOutcome::Written,
            "a new segment records the images shown"
        );
        assert_eq!(update(Vec::new(), &mut writer), RecordOutcome::Written);
        assert_eq!(update(Vec::new(), &mut writer), RecordOutcome::Skipped);
    }
}
