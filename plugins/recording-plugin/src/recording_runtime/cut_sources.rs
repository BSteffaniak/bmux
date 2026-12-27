//! What a cut waits for before it reads a rolling recording, and what keeps the segments it reads.
//!
//! Two processes write the files: the server its events, and each attached client its display
//! track. Both write them in batches, so a cut asks for what is still buffered, and waits a
//! limited time for it: a writer that does not answer costs the cut its last moments only.
use super::is_busy;
use super::writer_ack::WriterAck;
use bmux_recording_protocol::live_files::{
    DisplayTrackClock, SEGMENTS_LOCK_FILE_NAME, display_clock_file_name, display_lock_client,
    display_lock_file_name,
};
use std::path::{Path, PathBuf};
use std::time::Duration;
use switchy_fs::sync::File;
use switchy_time::Instant;
use switchy_uuid::Uuid;

/// How long a cut waits for the recording's writer to flush.
const WRITER_LIMIT: Duration = Duration::from_secs(2);
/// How long a cut waits for the clients attached to flush their display tracks.
const DISPLAY_LIMIT: Duration = Duration::from_secs(1);
/// How long a cut waits for a removal of old segments to end.
const REMOVAL_LIMIT: Duration = Duration::from_millis(250);
const POLL: Duration = Duration::from_millis(2);

/// A lock on a recording's segments; see [`SEGMENTS_LOCK_FILE_NAME`].
#[derive(Debug)]
pub(super) struct SegmentsLock(File);

impl Drop for SegmentsLock {
    fn drop(&mut self) {
        // As for an owner lock: a child process being started may hold a copy of the file.
        let _ = self.0.unlock();
    }
}

/// Keep the segments in `dir` from being removed, unless some are being removed right now.
pub(super) fn try_keep_segments(dir: &Path) -> Option<SegmentsLock> {
    let file = crate::platform::open_append(&dir.join(SEGMENTS_LOCK_FILE_NAME)).ok()?;
    file.try_lock_shared().ok()?;
    Some(SegmentsLock(file))
}

/// Keep the segments in `dir` from being removed, after a removal that is under way. `None` where
/// that is not possible; the cut then goes on, and leaves out a segment that is removed while it
/// reads.
pub(super) fn keep_segments(dir: &Path) -> Option<SegmentsLock> {
    let kept = crate::platform::open_append(&dir.join(SEGMENTS_LOCK_FILE_NAME))
        .map_err(|error| format!("{error:#}"))
        .and_then(|file| {
            let deadline = Instant::now() + REMOVAL_LIMIT;
            loop {
                match file.try_lock_shared() {
                    Ok(()) => return Ok(SegmentsLock(file)),
                    Err(error) if is_busy(&error) && Instant::now() < deadline => {
                        switchy_thread::thread::sleep(POLL);
                    }
                    Err(error) => return Err(error.to_string()),
                }
            }
        });
    kept.inspect_err(|error| {
        switchy_log::warn!(
            "segments of {} are not kept for the cut: {error}",
            dir.display()
        );
    })
    .ok()
}

/// Whether old segments may be removed now.
pub(super) enum Removal {
    /// Yes, while this is held.
    Allowed(Option<SegmentsLock>),
    /// A cut reads them: remove them later.
    Later,
}

pub(super) fn may_remove_segments(dir: &Path) -> Removal {
    let Ok(file) = crate::platform::open_append(&dir.join(SEGMENTS_LOCK_FILE_NAME)) else {
        return Removal::Allowed(None);
    };
    match file.try_lock() {
        Ok(()) => Removal::Allowed(Some(SegmentsLock(file))),
        Err(error) if is_busy(&error) => Removal::Later,
        // A file system without locks: a cut could not take one either.
        Err(_) => Removal::Allowed(None),
    }
}

/// What to wait for before a cut reads its sources.
#[derive(Debug, Default)]
pub(super) struct Pending {
    /// The writer's progress, and the last event the cut needs.
    pub(super) writer: Option<(WriterAck, u64)>,
    /// When attached clients were told of the cut, in nanoseconds since the Unix epoch.
    pub(super) displays_since: Option<u64>,
}

impl Pending {
    /// Wait until both writers have written what they had. Waits once: later calls return.
    pub(super) fn wait(&mut self, dir: &Path) {
        if let Some((progress, seq)) = self.writer.take()
            && !until(WRITER_LIMIT, || {
                let state = progress.borrow();
                state.durable_seq >= seq || state.closed || state.error.is_some()
            })
        {
            switchy_log::warn!("the recording's writer is slow; the cut may miss its last events");
        }
        if let Some(since) = self.displays_since.take()
            && !until(DISPLAY_LIMIT, || displays_written_since(dir, since))
        {
            switchy_log::warn!("an attached client is slow; the cut may miss its last frames");
        }
    }
}

/// Poll `done` until it holds; `false` when `limit` passed first.
fn until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        switchy_thread::thread::sleep(POLL);
    }
}

/// Whether every client that writes a display track into `dir` wrote it up to `since`.
fn displays_written_since(dir: &Path, since: u64) -> bool {
    let Ok(entries) = switchy_fs::sync::read_dir_sorted(dir) else {
        return true;
    };
    entries
        .iter()
        .filter_map(|entry| display_lock_client(entry.file_name().to_str()?))
        .all(|client| {
            display_clock(dir, client).is_some_and(|clock| clock.wall_epoch_ns >= since)
                || display_writer(dir, client) != DisplayWriter::Live
        })
}

/// How long after the window an ended track is kept, as clients keep their old segments.
const ENDED_TRACK_GRACE: Duration = Duration::from_secs(5);

/// Remove the display tracks in `dir` whose clients are gone and that last changed before the
/// `window`: a client removes its old segments only while it writes.
pub(super) fn remove_ended_tracks(dir: &Path, window: Duration) {
    let Some(cutoff) = switchy_time::now().checked_sub(window.saturating_add(ENDED_TRACK_GRACE))
    else {
        return;
    };
    let Ok(tracks) = super::display_track_files(dir) else {
        return;
    };
    let ended = tracks
        .into_iter()
        .filter(|(client, files)| {
            let old = |path: &PathBuf| {
                switchy_fs::sync::metadata(path)
                    .and_then(|file| file.modified())
                    .is_ok_and(|at| at < cutoff)
            };
            files.iter().all(old) && display_writer(dir, *client) == DisplayWriter::Ended
        })
        .collect::<Vec<_>>();
    if ended.is_empty() {
        return;
    }
    // A cut that reads them now gets to finish; the next pass removes them.
    let Removal::Allowed(_segments) = may_remove_segments(dir) else {
        return;
    };
    for (client, files) in ended {
        // The clock goes last: it is what says that the track ended.
        let rest = [
            display_lock_file_name(client),
            display_clock_file_name(client),
        ];
        for path in files.into_iter().chain(rest.map(|name| dir.join(name))) {
            if let Err(error) = switchy_fs::sync::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                switchy_log::warn!("failed removing {}: {error}", path.display());
                break;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DisplayWriter {
    /// A client writes the track now.
    Live,
    /// The client that wrote it closed it, or is gone.
    Ended,
    /// The client does not say: it is of an older bmux.
    Unknown,
}

pub(super) fn display_writer(dir: &Path, client: Uuid) -> DisplayWriter {
    let Ok(file) = File::open(dir.join(display_lock_file_name(client))) else {
        return if display_clock(dir, client).is_some() {
            DisplayWriter::Ended
        } else {
            DisplayWriter::Unknown
        };
    };
    match file.try_lock_shared() {
        Err(error) if is_busy(&error) => DisplayWriter::Live,
        Err(_) => DisplayWriter::Unknown,
        Ok(()) => {
            let _ = file.unlock();
            DisplayWriter::Ended
        }
    }
}

pub(super) fn display_clock(dir: &Path, client: Uuid) -> Option<DisplayTrackClock> {
    switchy_fs::sync::read_to_string(dir.join(display_clock_file_name(client)))
        .ok()?
        .parse()
        .ok()
}
