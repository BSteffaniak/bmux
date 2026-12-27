//! Recordings on disk that no writer of this process holds: settling the ones whose owner is
//! gone, listing, pruning and deleting.
//!
//! Nothing here takes a runtime lock, so output goes on while directories are removed. What a
//! running process owns, in this server or another, is never touched (see [`super::ownership`]).
use super::cut_sources::{Removal, may_remove_segments};
use super::ownership::{OWNER_LOCK_FILE_NAME, Owner, OwnerLock, owner_of};
use super::{
    Flow, MANIFEST_FILE_NAME, PROCESS_CAPTURE_FILE_NAME, RecordingOutcome, SegmentEnd,
    compute_total_segment_bytes, epoch_millis_now, list_segment_names, payload_size, read_manifest,
    read_segment, write_settled_manifest,
};
use bmux_error::{Context, Result};
use bmux_plugin_runtime::run_shared::RunShared;
use bmux_recording_protocol::live_files::SEGMENTS_LOCK_FILE_NAME;
use bmux_recording_protocol::{RECORDING_FORMAT_VERSION, RecordingSummary};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use switchy_thread::sync::{Mutex, PoisonError};
use switchy_uuid::Uuid;

/// A recording without a lock file (from an older bmux) may still have a live writer. It counts
/// as abandoned once nothing in it changed for this long.
const UNKNOWN_OWNER_QUIET: Duration = Duration::from_hours(24);
/// How old an abandoned directory without a manifest must be before it is removed: its writer
/// may be creating it right now.
const DEBRIS_QUIET: Duration = Duration::from_mins(1);
/// Directories being removed are renamed to this first, and are no recordings from then on.
const SET_ASIDE_PREFIX: &str = ".deleted-";

/// Removes one directory tree. Tests replace it to hold a removal up.
pub(crate) type RemoveTree = dyn Fn(&Path) -> std::io::Result<()> + Send + Sync;

pub(crate) fn remove_tree(path: &Path) -> std::io::Result<()> {
    match switchy_fs::sync::remove_dir_all(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Every directory directly in `root`, by path; none when `root` does not exist.
fn directories(root: &Path) -> Result<Vec<PathBuf>> {
    let entries = match switchy_fs::sync::read_dir_sorted(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed reading recordings dir {}", root.display()));
        }
    };
    Ok(entries
        .iter()
        .filter_map(|entry| {
            let is_directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
            is_directory.then(|| entry.path())
        })
        .collect())
}

fn file_name(path: &Path) -> &str {
    path.file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default()
}

/// Whether nothing in `dir` changed for `quiet`.
fn quiet_for(dir: &Path, quiet: Duration) -> bool {
    let modified = |path: &Path| {
        switchy_fs::sync::metadata(path)
            .and_then(|data| data.modified())
            .ok()
    };
    let newest = switchy_fs::sync::read_dir_sorted(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| modified(&entry.path()))
        .chain(modified(dir))
        .max();
    newest.is_some_and(|newest| {
        switchy_time::now()
            .duration_since(newest)
            .is_ok_and(|age| age >= quiet)
    })
}

/// The recording in `dir`, marked interrupted first when it is unfinished and its owner is gone.
///
/// # Errors
/// The manifest cannot be read, or the settled one cannot be written.
fn settled_summary(dir: &Path) -> Result<RecordingSummary> {
    let manifest_path = dir.join(MANIFEST_FILE_NAME);
    let summary = read_manifest(&manifest_path)?;
    // A process capture that lost its owner has its own recovery, which compares the recording
    // with what the terminal delivered.
    if summary.ended_epoch_ms.is_some() || switchy_fs::exists(dir.join(PROCESS_CAPTURE_FILE_NAME)) {
        return Ok(summary);
    }
    let owner = owner_of(dir);
    if matches!(owner, Owner::Live) {
        return Ok(summary);
    }
    // Its writer may have finished it since it was read.
    let mut summary = read_manifest(&manifest_path)?;
    if summary.ended_epoch_ms.is_some() {
        return Ok(summary);
    }
    let lock = match owner {
        Owner::Abandoned(lock) => Some(lock),
        _ if quiet_for(dir, UNKNOWN_OWNER_QUIET) => None,
        _ => return Ok(summary),
    };
    let failure = unsettled_failures(|reasons| reasons.get(file_name(dir)).cloned());
    let outcome = failure.as_deref().map_or_else(
        || RecordingOutcome::interrupted("the server that wrote it ended before finishing it"),
        RecordingOutcome::failed,
    );
    let state = outcome.state;
    settle(dir, &mut summary, outcome)?;
    unsettled_failures(|reasons| reasons.remove(file_name(dir)));
    if let Some(lock) = lock {
        lock.finish();
    }
    switchy_log::info!(recording_id = %summary.id, ?state, "settled an abandoned recording");
    Ok(summary)
}

/// Finish the manifest of a recording whose writer is gone from what its segments hold: how many
/// events, how many bytes, and when the last one was. A last frame that was not written whole is
/// cut off, so every reader sees a clean end.
///
/// # Errors
/// The directory cannot be read, or the manifest cannot be written.
pub(super) fn settle(
    dir: &Path,
    summary: &mut RecordingSummary,
    outcome: RecordingOutcome,
) -> Result<()> {
    let segments = list_segment_names(dir)?;
    let mut events = 0_u64;
    let mut payload_bytes = 0_u64;
    let mut last_wall_ms = None;
    if summary.format_version == RECORDING_FORMAT_VERSION {
        for name in &segments {
            let path = dir.join(name);
            let end = read_segment(&path, |event| {
                events = events.saturating_add(1);
                payload_bytes = payload_bytes.saturating_add(payload_size(&event.payload));
                last_wall_ms = last_wall_ms.max(Some(event.wall_epoch_ms));
                Ok(Flow::Continue)
            })?;
            // What a killed writer wrote last may be in memory only: the manifest must not count
            // events that a power cut can still take away.
            if let SegmentEnd::Torn { valid } = end {
                if let Err(error) = cut_off(&path, valid) {
                    switchy_log::warn!(
                        "failed cutting off the torn end of {}: {error}",
                        path.display()
                    );
                }
            } else {
                sync_segment(&path)
                    .with_context(|| format!("failed syncing segment {}", path.display()))?;
            }
        }
        summary.event_count = events;
        summary.payload_bytes = payload_bytes;
    } else {
        // Another version's events are not readable here; when they were written is.
        last_wall_ms = segments
            .iter()
            .filter_map(|name| {
                switchy_fs::sync::metadata(dir.join(name))
                    .ok()?
                    .modified()
                    .ok()
            })
            .max()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .and_then(|modified| u64::try_from(modified.as_millis()).ok());
    }
    if !segments.is_empty() {
        summary.segments = segments;
    }
    summary.total_segment_bytes = compute_total_segment_bytes(dir, &summary.segments);
    summary.ended_epoch_ms = Some(
        last_wall_ms
            .unwrap_or(summary.started_epoch_ms)
            .max(summary.started_epoch_ms),
    );
    write_settled_manifest(&dir.join(MANIFEST_FILE_NAME), summary, outcome)
}

/// Why recordings of this process failed whose manifest could not say so yet, by directory name
/// (their id). Whatever settles one later, such as a listing, takes the reason from here.
fn unsettled_failures<R>(with: impl FnOnce(&mut BTreeMap<String, String>) -> R) -> R {
    // simulation-safe: one per process
    static REASONS: RunShared<Mutex<BTreeMap<String, String>>> = RunShared::new(Mutex::default);
    REASONS.with(|reasons| with(&mut reasons.lock().unwrap_or_else(PoisonError::into_inner)))
}

/// Finish the manifest of a recording whose writer failed; returns whether it is finished. A
/// managed process's recording stays unfinished for its own recovery. On a disk that is still
/// full nothing can be written: the lock file then stays, and a later pass settles it.
pub(super) fn settle_failed(dir: &Path, mut summary: RecordingSummary, reason: &str) -> bool {
    if switchy_fs::exists(dir.join(PROCESS_CAPTURE_FILE_NAME)) {
        return false;
    }
    match settle(dir, &mut summary, RecordingOutcome::failed(reason)) {
        Ok(()) => {
            unsettled_failures(|reasons| reasons.remove(file_name(dir)));
            true
        }
        Err(error) => {
            unsettled_failures(|reasons| {
                reasons.insert(file_name(dir).to_string(), reason.to_string())
            });
            switchy_log::warn!("failed settling recording {}: {error:#}", dir.display());
            false
        }
    }
}

/// [`settle_failed`], unless it was settled when it failed.
pub(super) fn settle_failed_if_unsettled(dir: &Path, reason: &str) {
    let Ok(summary) = read_manifest(&dir.join(MANIFEST_FILE_NAME)) else {
        return;
    };
    if summary.ended_epoch_ms.is_none()
        && let Owner::Abandoned(owner) = owner_of(dir)
        && settle_failed(dir, summary, reason)
    {
        owner.finish();
    }
}

fn sync_segment(path: &Path) -> std::io::Result<()> {
    switchy_fs::sync::OpenOptions::new()
        .write(true)
        .open(path)?
        .sync_all()
}

fn cut_off(path: &Path, len: u64) -> std::io::Result<()> {
    let file = switchy_fs::sync::OpenOptions::new()
        .write(true)
        .open(path)?;
    file.set_len(len)?;
    file.sync_all()
}

/// Every recording in `root`, newest first. Abandoned ones are marked interrupted on the way.
///
/// # Errors
/// The recordings directory cannot be read.
pub fn list_recordings(root: &Path) -> Result<Vec<RecordingSummary>> {
    let mut recordings = directories(root)?
        .iter()
        .filter(|dir| {
            !file_name(dir).starts_with('.') && switchy_fs::exists(dir.join(MANIFEST_FILE_NAME))
        })
        .filter_map(|dir| settled_or_as_written(dir))
        .collect::<Vec<_>>();
    recordings.sort_by_key(|recording| std::cmp::Reverse(recording.started_epoch_ms));
    Ok(recordings)
}

/// The recording in `dir`; as its manifest has it when it cannot be settled (a full or read-only
/// disk), `None` when the manifest cannot be read.
fn settled_or_as_written(dir: &Path) -> Option<RecordingSummary> {
    match settled_summary(dir) {
        Ok(summary) => Some(summary),
        Err(error) => {
            switchy_log::warn!("failed settling recording {}: {error:#}", dir.display());
            read_manifest(&dir.join(MANIFEST_FILE_NAME)).ok()
        }
    }
}

/// How the recording in `dir` ended, when it was not finished by its writer.
pub(crate) fn recording_outcome(dir: &Path) -> Option<RecordingOutcome> {
    #[derive(serde::Deserialize)]
    struct Ended {
        outcome: Option<RecordingOutcome>,
    }
    let bytes = switchy_fs::sync::read(dir.join(MANIFEST_FILE_NAME)).ok()?;
    serde_json::from_slice::<Ended>(&bytes).ok()?.outcome
}

/// Mark abandoned recordings interrupted, remove what interrupted cuts and removals left, and
/// delete recordings that ended more than `retention_days` ago (one that was marked interrupted or
/// failed: that was marked so long ago). Returns how many recordings were deleted. If
/// `retention_days` is 0, recordings are kept forever.
///
/// # Errors
/// Returns an error if the recordings directory cannot be read.
pub fn prune_old_recordings(root_dir: &Path, retention_days: u64) -> Result<usize> {
    prune_recordings(root_dir, retention_days, &remove_tree)
}

pub(crate) fn prune_recordings(
    root: &Path,
    retention_days: u64,
    remove: &RemoveTree,
) -> Result<usize> {
    let retention_ms = retention_days.saturating_mul(24 * 60 * 60 * 1000);
    let cutoff_ms = epoch_millis_now().saturating_sub(retention_ms);
    let mut deleted = 0;
    for dir in directories(root)? {
        let name = file_name(&dir);
        if name.starts_with(SET_ASIDE_PREFIX) {
            remove_or_warn(&dir, remove);
            continue;
        }
        if name.starts_with('.') {
            continue;
        }
        if !switchy_fs::exists(dir.join(MANIFEST_FILE_NAME)) {
            if let Some(aside) = set_aside_debris(&dir) {
                remove_or_warn(&aside, remove);
            }
            continue;
        }
        let Some(summary) = settled_or_as_written(&dir) else {
            continue;
        };
        // One that was settled counts from then, so never in the pass that settles it.
        let settled_ms = recording_outcome(&dir).and_then(|outcome| outcome.settled_epoch_ms);
        if retention_days > 0
            && summary
                .ended_epoch_ms
                .is_some_and(|ended| settled_ms.map_or(ended, |at| at.max(ended)) < cutoff_ms)
            && !matches!(owner_of(&dir), Owner::Live)
            && remove_or_warn(&set_aside(&dir), remove)
        {
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// Remove what earlier removals in `root` left (see [`set_aside`]).
pub(crate) fn sweep_set_aside(root: &Path, remove: &RemoveTree) {
    match directories(root) {
        Ok(dirs) => {
            for dir in dirs {
                if file_name(&dir).starts_with(SET_ASIDE_PREFIX) {
                    remove_or_warn(&dir, remove);
                }
            }
        }
        Err(error) => switchy_log::warn!("{error:#}"),
    }
}

fn remove_or_warn(dir: &Path, remove: &RemoveTree) -> bool {
    match remove(dir) {
        Ok(()) => true,
        Err(error) => {
            switchy_log::warn!("failed removing {}: {error}", dir.display());
            false
        }
    }
}

/// Take a recording directory out of the listing, in one step, before its files are removed.
/// Returns where it is now: where it was, when it cannot be renamed.
fn set_aside(dir: &Path) -> PathBuf {
    let aside = dir.with_file_name(format!("{SET_ASIDE_PREFIX}{}", Uuid::new_v4()));
    match switchy_fs::sync::rename(dir, &aside) {
        Ok(()) => aside,
        Err(error) => {
            switchy_log::warn!("failed setting {} aside: {error}", dir.display());
            dir.to_path_buf()
        }
    }
}

/// Set aside a directory a recording or a cut that never got its manifest left. Anything that
/// does not look like one is left alone.
fn set_aside_debris(dir: &Path) -> Option<PathBuf> {
    if Uuid::parse_str(file_name(dir)).is_err() || !holds_only_recording_files(dir) {
        return None;
    }
    let _lock: Option<OwnerLock> = match owner_of(dir) {
        Owner::Live => return None,
        Owner::Abandoned(lock) => {
            if !quiet_for(dir, DEBRIS_QUIET) {
                return None;
            }
            Some(lock)
        }
        Owner::Unknown => {
            if !quiet_for(dir, UNKNOWN_OWNER_QUIET) {
                return None;
            }
            None
        }
    };
    if switchy_fs::exists(dir.join(MANIFEST_FILE_NAME)) {
        return None;
    }
    Some(set_aside(dir))
}

fn holds_only_recording_files(dir: &Path) -> bool {
    let Ok(entries) = switchy_fs::sync::read_dir_sorted(dir) else {
        return false;
    };
    entries.iter().all(|entry| {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return false;
        };
        name == OWNER_LOCK_FILE_NAME
            || name == SEGMENTS_LOCK_FILE_NAME
            || name == "owner-client-id.txt"
            || name.starts_with("events_")
            || name.starts_with("display-")
            || name.starts_with(".recording-")
    })
}

/// Set aside the runs in a rolling root that nobody writes and no cut reads, of this process and
/// of earlier ones; `sweep_set_aside` removes them.
pub(super) fn set_aside_ended_runs(root: &Path) -> Result<()> {
    for dir in directories(root)? {
        // No cut starts on a run that ended, so its segments stay free once they are.
        if Uuid::parse_str(file_name(&dir)).is_ok()
            && !matches!(owner_of(&dir), Owner::Live)
            && matches!(may_remove_segments(&dir), Removal::Allowed(_))
        {
            set_aside(&dir);
        }
    }
    Ok(())
}

/// Remove the runs in a rolling root that nobody writes and no cut reads.
pub(crate) fn remove_ended_runs(root: &Path, remove: &RemoveTree) {
    if let Err(error) = set_aside_ended_runs(root) {
        switchy_log::warn!("{error:#}");
    }
    sweep_set_aside(root, remove);
}

/// Take the recording `id` out of `root`. The caller removes the returned directory.
///
/// # Errors
/// There is no such recording, or a running server is writing it.
pub(crate) fn set_aside_recording(root: &Path, id: Uuid) -> Result<(RecordingSummary, PathBuf)> {
    let dir = root.join(id.to_string());
    let manifest_path = dir.join(MANIFEST_FILE_NAME);
    if !switchy_fs::exists(&manifest_path) {
        bmux_error::bail!("recording not found: {id}")
    }
    // Held until the directory is out of the way.
    let owner = owner_of(&dir);
    if matches!(owner, Owner::Live) {
        bmux_error::bail!("recording {id} is being written by a running server")
    }
    let summary = read_manifest(&manifest_path)?;
    let aside = set_aside(&dir);
    drop(owner);
    Ok((summary, aside))
}

/// Remove a directory [`set_aside_recording`] returned.
///
/// # Errors
/// Files are left; the next maintenance pass removes them.
pub(crate) fn remove_set_aside(dir: &Path, remove: &RemoveTree) -> Result<()> {
    remove(dir).with_context(|| format!("failed removing recording directory {}", dir.display()))
}

/// Delete every recording in `root` that no running server is writing. Returns how many.
///
/// # Errors
/// The recordings directory cannot be read, or a recording cannot be removed.
pub(crate) fn delete_all_recordings(root: &Path, remove: &RemoveTree) -> Result<usize> {
    let mut deleted = 0;
    for dir in directories(root)? {
        if file_name(&dir).starts_with('.') || !switchy_fs::exists(dir.join(MANIFEST_FILE_NAME)) {
            continue;
        }
        let owner = owner_of(&dir);
        let unfinished = || {
            read_manifest(&dir.join(MANIFEST_FILE_NAME))
                .is_ok_and(|summary| summary.ended_epoch_ms.is_none())
        };
        let may_be_live = match owner {
            Owner::Live => true,
            Owner::Abandoned(_) => false,
            Owner::Unknown => unfinished() && !quiet_for(&dir, UNKNOWN_OWNER_QUIET),
        };
        if may_be_live {
            continue;
        }
        let aside = set_aside(&dir);
        drop(owner);
        remove_set_aside(&aside, remove)?;
        deleted += 1;
    }
    Ok(deleted)
}
