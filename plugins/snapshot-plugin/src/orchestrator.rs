//! The snapshot orchestrator.
//!
//! Saves one section per participant into a `CombinedSnapshotEnvelope`,
//! written to the configured path with an atomic replace (or into the
//! managed catalog), restores sections in dependency order, and keeps the
//! status record `status()` reports. Participants are the contributions to
//! this plugin's own participant extension point, reached in either
//! packaging mode (see [`crate::participant`]). Durable file IO runs on the
//! host's blocking pool.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use bmux_plugin::filesystem;
use bmux_plugin::owned_extensions::OwnedExtensions;
use bmux_snapshot_plugin_api::extension_points::participant_v1 as participant_point;
use bmux_snapshot_runtime::{
    DryRunReport, RestoreSummary, SnapshotDirtyFlag, SnapshotOrchestratorError,
    SnapshotOrchestratorResult, SnapshotStatusReport,
};
use switchy_log::warn;
use switchy_thread::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use crate::participant::Participant;
use bmux_snapshot_plugin_api::envelope::{CombinedSnapshotEnvelope, SectionV1};
use bmux_snapshot_plugin_api::session_sections::{
    CONTEXTS_SECTION_ID, Torn, WORKSPACES_SECTION_ID, all_sessions, remove_sessions,
    remove_unreadable_sessions, saved_sessions, saved_workspaces, whole_sessions,
};

/// How often a save captures the sections before it mends what they disagree
/// about itself.
const CAPTURE_ATTEMPTS: usize = 5;
/// Pause before the sections are captured again: a session that is ending or
/// starting is soon in all of them or in none.
const CAPTURE_PAUSE: std::time::Duration = std::time::Duration::from_millis(20);

/// How many copies are kept of snapshots whose sessions were all restored, but
/// not everything else. A copy with a session that was not is never removed:
/// it may be the only place that has it.
const COPIES: usize = 5;

/// The debounce-flush loop: its stop signal and its task.
pub(crate) struct Debounce {
    pub(crate) stop: switchy_async::sync::oneshot::Sender<()>,
    pub(crate) task: bmux_plugin_sdk::rt::JoinHandle<()>,
}

/// Internal status bookkeeping.
#[derive(Debug, Default)]
#[allow(clippy::struct_field_names)]
struct Status {
    last_write_epoch_ms: Option<u64>,
    last_restore_epoch_ms: Option<u64>,
    last_restore_error: Option<String>,
    /// The last save failed, though writes are allowed.
    last_save_error: Option<String>,
    writes_allowed: bool,
    restore_started: bool,
    /// The saved file was not restored, as far as it could be: it could not be
    /// read, or the startup restore did not finish.
    unrestored: bool,
    /// What was not restored of a snapshot that could not be copied either:
    /// writes are blocked until it is.
    not_kept: Option<String>,
    /// The copy `last_restore_error` names.
    kept: Option<PathBuf>,
    /// Sessions the last save left out because only some sections had them.
    left_out: BTreeSet<switchy_uuid::Uuid>,
}

impl Status {
    /// What there is to say until the restore that starts now ended: one that
    /// is abandoned changes nothing any more.
    fn unfinished(&mut self) {
        self.writes_allowed = false;
        self.unrestored = true;
        self.not_kept = Some(UNFINISHED.into());
        self.last_restore_error = Some(format!(
            "{UNFINISHED}. {NOTHING_IS_SAVED}. Without that, the file stays as it is for the \
             next start"
        ));
    }
}

/// Default file name used when a parent dir is given but no explicit
/// file — not used today, reserved for future CLI paths.
#[cfg(test)]
pub(crate) const DEFAULT_SNAPSHOT_FILENAME: &str = "bmux-snapshot-v1.json";

/// Run synchronous work (durable file IO) on the host's blocking pool.
async fn on_pool<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> SnapshotOrchestratorResult<T> + Send + 'static,
) -> SnapshotOrchestratorResult<T> {
    bmux_plugin_sdk::author::blocking(name, work)
        .await
        .map_err(|error| SnapshotOrchestratorError::Other(error.message))?
}

fn participant_error(id: &str, details: String) -> SnapshotOrchestratorError {
    SnapshotOrchestratorError::Participant {
        plugin: id.to_owned(),
        details,
    }
}

/// Ends the message of a restore that left the saved file the only place that
/// holds something.
const NOTHING_IS_SAVED: &str =
    "Nothing is saved until a copy of it is kept: `bmux server save` tries that again";

/// What there is to say of a restore that was abandoned.
const UNFINISHED: &str = "a restore did not finish";

/// What applying an envelope came to.
struct Applied {
    summary: RestoreSummary,
    /// What was not restored, in the participants' words.
    failures: Vec<String>,
    /// Sections no loaded plugin takes.
    without_plugin: Vec<String>,
}

/// What a restore into the running server came to.
#[derive(Debug, Default)]
pub struct LiveRestore {
    pub summary: RestoreSummary,
    /// `None` when the sections could not be compared.
    pub changes: Option<LiveChanges>,
}

/// The sessions and workspaces of a server around a restore into it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LiveChanges {
    /// Those that were missing, and are there again.
    pub brought_back: Vec<String>,
    /// Those that were there, and stayed as they were.
    pub left: Vec<String>,
}

/// The sessions and workspaces in `sections`, in words. Those of a section
/// that does not decode are left out.
fn entries(sections: &[SectionV1]) -> BTreeMap<(&'static str, switchy_uuid::Uuid), String> {
    let sessions = saved_sessions(sections).ok().flatten().unwrap_or_default();
    let workspaces = saved_workspaces(sections)
        .ok()
        .flatten()
        .unwrap_or_default();
    let sessions = sessions.into_iter().map(|(id, name)| {
        let session = name.map_or_else(
            || format!("session {id}"),
            |name| format!("session '{name}'"),
        );
        (("session", id), session)
    });
    let workspaces = workspaces
        .into_iter()
        .map(|(id, name)| (("workspace", id), format!("workspace '{name}'")));
    sessions.chain(workspaces).collect()
}

/// `error` for the middle of a sentence.
fn words(error: SnapshotOrchestratorError) -> String {
    match error {
        SnapshotOrchestratorError::Other(error) => error,
        error => error.to_string(),
    }
}

/// The orchestrator. Holds:
///
/// - `path`: snapshot file path (or `None` when persistence is disabled).
/// - `dirty_flag`: dirty marks from participants, flushed by the debounce.
/// - `contributions`: the port to this plugin's own participant point.
/// - `status`: interior-mutable status record.
/// - `saved_last`: the sections in the file, if this instance saved them.
pub struct BmuxSnapshotOrchestrator {
    path: Option<PathBuf>,
    dirty_flag: Arc<SnapshotDirtyFlag>,
    contributions: Option<OwnedExtensions>,
    managed_catalog: Option<Arc<crate::managed_catalog::ManagedCatalog>>,
    status: Mutex<Status>,
    saved_last: Mutex<Option<Vec<SectionV1>>>,
    /// Why nothing is saved, for as long as it is so.
    not_saved: switchy_async::sync::watch::Sender<Option<String>>,
    /// Whether the directory saved to was made durable by this instance.
    durable_directory: Arc<AtomicBool>,
    // Serializes collection and replacement, not just file IO. Once finalized,
    // no writer may observe host teardown state or reopen persistence.
    finalized: switchy_async::sync::Mutex<bool>,
    debounce: Mutex<Option<Debounce>>,
    /// Whether participants were asked to restore since this was last taken.
    restoring_began: AtomicBool,
    /// Flush window of the debounce loop; `None` runs no loop.
    debounce_ms: Option<u64>,
}

impl BmuxSnapshotOrchestrator {
    /// Construct an orchestrator. `path` is `None` when snapshot
    /// persistence is disabled.
    #[must_use]
    pub fn new(path: Option<PathBuf>) -> Self {
        let writes_allowed = path.is_none();
        Self {
            managed_catalog: None,
            path,
            dirty_flag: Arc::new(SnapshotDirtyFlag::new()),
            contributions: None,
            saved_last: Mutex::new(None),
            not_saved: switchy_async::sync::watch::Sender::new(None),
            durable_directory: Arc::new(AtomicBool::new(false)),
            finalized: switchy_async::sync::Mutex::new(false),
            debounce: Mutex::new(None),
            restoring_began: AtomicBool::new(false),
            debounce_ms: None,
            status: Mutex::new(Status {
                writes_allowed,
                ..Status::default()
            }),
        }
    }

    /// Read participants contributed to this plugin's own participant point
    /// through `port`.
    #[must_use]
    pub(crate) fn with_contributions(mut self, port: Option<OwnedExtensions>) -> Self {
        self.contributions = port;
        self
    }

    /// Run a debounce-flush loop with this window (`None`: no loop).
    #[must_use]
    pub(crate) const fn with_debounce_ms(mut self, debounce_ms: Option<u64>) -> Self {
        self.debounce_ms = debounce_ms;
        self
    }

    pub(crate) const fn debounce_ms(&self) -> Option<u64> {
        self.debounce_ms
    }

    /// Report changes through `dirty_flag` (tests share one with the caller).
    #[cfg(test)]
    pub(crate) fn with_dirty_flag(mut self, dirty_flag: Arc<SnapshotDirtyFlag>) -> Self {
        self.dirty_flag = dirty_flag;
        self
    }

    pub(crate) fn dirty_flag(&self) -> Arc<SnapshotDirtyFlag> {
        Arc::clone(&self.dirty_flag)
    }

    pub(crate) fn install_debounce(&self, debounce: Debounce) -> Result<(), String> {
        let mut owner = self
            .debounce
            .lock()
            .map_err(|_| "debounce owner lock poisoned")?;
        if owner.is_some() {
            return Err("snapshot debounce loop already installed".into());
        }
        *owner = Some(debounce);
        Ok(())
    }

    /// Stop the debounce loop and wait for it, including a flush it is
    /// running: a final save that follows never races a debounce write.
    pub(crate) async fn stop_debounce(&self) -> Result<(), String> {
        let owner = self
            .debounce
            .lock()
            .map_err(|_| "debounce owner lock poisoned")?
            .take();
        if let Some(Debounce { stop, task }) = owner {
            let _ = stop.send(());
            match task.await {
                Ok(()) => {}
                // Teardown already stopped the activation's tasks; a flush it
                // had started still holds the lifecycle lock a final save takes.
                Err(error) if error.is_cancelled() || error.is_closed() => {}
                Err(error) => return Err(format!("snapshot debounce loop failed: {error}")),
            }
        }
        Ok(())
    }

    pub(crate) fn with_managed_catalog(
        mut self,
        catalog: Option<crate::managed_catalog::ManagedCatalog>,
    ) -> Self {
        if let Some(catalog) = &catalog {
            self.path = Some(catalog.path().to_path_buf());
        }
        self.managed_catalog = catalog.map(Arc::new);
        self
    }

    /// Every participant: contributions by plugin, each in its declared
    /// order.
    ///
    /// # Errors
    /// The contributions cannot be read, or one participant id is
    /// contributed twice.
    pub(crate) async fn participants(&self) -> SnapshotOrchestratorResult<Vec<Participant>> {
        let mut participants = Vec::new();
        if let Some(port) = &self.contributions {
            let contributions = port
                .contributions::<participant_point::Point>()
                .await
                .map_err(|error| {
                    SnapshotOrchestratorError::Other(format!(
                        "snapshot participants unavailable: {error}"
                    ))
                })?;
            for contribution in contributions {
                for id in contribution.data.participants {
                    participants.push(Participant {
                        port: port.clone(),
                        plugin_id: contribution.plugin_id.clone(),
                        id,
                    });
                }
            }
        }
        let mut seen = BTreeSet::new();
        if participants
            .iter()
            .any(|participant| !seen.insert(participant.id()))
        {
            return Err(SnapshotOrchestratorError::Other(
                "snapshot participants contain duplicate participant IDs".into(),
            ));
        }
        Ok(participants)
    }

    /// Save now unless finalized. Returns the written path (or `None` if
    /// persistence is disabled or finalized).
    ///
    /// # Errors
    /// Writes are blocked, a participant failed, or the file could not be
    /// written; the previous file is kept.
    pub async fn save_now(&self) -> SnapshotOrchestratorResult<Option<PathBuf>> {
        let finalized = self.finalized.lock().await;
        if *finalized {
            return Ok(None);
        }
        let saved = self.save_locked().await;
        drop(finalized);
        self.record_saving(saved.as_ref().err());
        saved
    }

    /// As [`Self::save_now`], for a save that nobody asked for: `None` while
    /// writes are blocked, unless all they wait for is a copy of the file, which
    /// is tried again. A restore that held the lock may have been abandoned, and
    /// then only a save that is asked for replaces the file.
    ///
    /// # Errors
    /// The copy could still not be kept, a participant failed, or the file could
    /// not be written; the previous file is kept.
    pub async fn save_due(&self) -> SnapshotOrchestratorResult<Option<PathBuf>> {
        let finalized = self.finalized.lock().await;
        if *finalized || !self.may_save() {
            return Ok(None);
        }
        let saved = self.save_locked().await;
        drop(finalized);
        self.record_saving(saved.as_ref().err());
        saved
    }

    /// Why nothing is saved, whenever that changes.
    pub(crate) fn not_saved(&self) -> switchy_async::sync::watch::Receiver<Option<String>> {
        self.not_saved.subscribe()
    }

    /// A save or a restore ended, a save with `failed` if it did: have the
    /// status say why nothing is saved, and who shows it. A single failed save
    /// is not shown, as the next, a moment later, may well succeed.
    fn record_saving(&self, failed: Option<&SnapshotOrchestratorError>) {
        let Ok(mut status) = self.lock_status() else {
            return;
        };
        let reason = if status.writes_allowed {
            let failed = failed.map(|error| format!("the last save failed: {error}"));
            let again = status.last_save_error.is_some();
            status.last_save_error.clone_from(&failed);
            if failed.is_some() && !again {
                return;
            }
            failed
        } else {
            // The restore's error says why.
            status.last_save_error = None;
            status.last_restore_error.clone()
        };
        drop(status);
        self.not_saved.send_if_modified(|shown| {
            let changed = *shown != reason;
            *shown = reason;
            changed
        });
    }

    // Caller holds the lifecycle lock across collection and atomic replacement.
    async fn save_locked(&self) -> SnapshotOrchestratorResult<Option<PathBuf>> {
        let Some(path) = self.path.clone() else {
            return Ok(None);
        };
        self.reopen_writes(true).await?;
        // Before collecting: a change made from here on is marked anew, as this
        // save may miss it. Returning early puts the marks back.
        let collecting = self.dirty_flag.take();
        let (sections, left_out) = self.collect_matching_sections().await?;
        if !self.is_saved(&path, &sections).await? {
            let envelope = CombinedSnapshotEnvelope::build(sections)?;
            let saved = envelope.sections.clone();
            let catalog = self.managed_catalog.clone();
            let target = path.clone();
            let durable_directory = Arc::clone(&self.durable_directory);
            on_pool("snapshot-write", move || {
                prepare_directory(&target, &durable_directory)?;
                match catalog {
                    Some(catalog) => catalog.save(&envelope),
                    None => write_envelope_atomic(&target, &envelope),
                }
            })
            .await?;
            *self.saved_last()? = Some(saved);
        }
        collecting.done();
        if let Ok(mut status) = self.status.lock() {
            status.last_write_epoch_ms = Some(epoch_millis_now());
            // One that was starting is whole soon: save again, but not
            // forever for one that stays as it is.
            if !left_out.is_subset(&status.left_out) {
                self.dirty_flag.mark_dirty();
            }
            status.left_out = left_out;
        }
        Ok(Some(path))
    }

    /// Whether the last save wrote just these `sections`, and what it wrote is
    /// still there. Many a change is undone before it is saved, as a command
    /// that has ended is: writing and flushing the same again gains nothing.
    async fn is_saved(
        &self,
        path: &Path,
        sections: &[SectionV1],
    ) -> SnapshotOrchestratorResult<bool> {
        if self.saved_last()?.as_deref() != Some(sections) {
            return Ok(false);
        }
        let catalog = self.managed_catalog.clone();
        let path = path.to_path_buf();
        on_pool("snapshot-check", move || {
            Ok(catalog.map_or_else(
                || switchy_fs::exists(&path),
                |catalog| matches!(catalog.load(), Ok(Some(_))),
            ))
        })
        .await
    }

    fn saved_last(
        &self,
    ) -> SnapshotOrchestratorResult<switchy_thread::sync::MutexGuard<'_, Option<Vec<SectionV1>>>>
    {
        self.saved_last
            .lock()
            .map_err(|_| SnapshotOrchestratorError::Other("saved sections lock poisoned".into()))
    }

    /// Whether the final save was made: nothing is saved any more.
    pub(crate) async fn is_finalized(&self) -> bool {
        *self.finalized.lock().await
    }

    pub(crate) fn writes_allowed(&self) -> SnapshotOrchestratorResult<bool> {
        self.lock_status().map(|status| status.writes_allowed)
    }

    /// Whether a save that nobody asked for may succeed: writes are allowed, or
    /// blocked only for want of a copy, as on a full disk, which may have room
    /// by now.
    pub(crate) fn may_save(&self) -> bool {
        self.lock_status().is_ok_and(|status| {
            status.writes_allowed || (!status.unrestored && status.not_kept.is_some())
        })
    }

    /// Whether the startup restore was begun: before that nothing is saved.
    pub(crate) fn restore_started(&self) -> bool {
        self.lock_status()
            .is_ok_and(|status| status.restore_started)
    }

    fn begin_restore(&self) -> SnapshotOrchestratorResult<()> {
        let mut status = self.lock_status()?;
        if status.restore_started {
            return Err(SnapshotOrchestratorError::Other(
                "snapshot restore has already been attempted for this server instance".into(),
            ));
        }
        status.restore_started = true;
        status.unfinished();
        drop(status);
        Ok(())
    }

    /// Refuse saves until the restore that starts now ended, and say so in the
    /// status: one that is abandoned ends nothing.
    fn block_writes(&self) -> SnapshotOrchestratorResult<()> {
        // The file may be another one by now, put there to be restored.
        *self.saved_last()? = None;
        let mut status = self.lock_status()?;
        status.unfinished();
        drop(status);
        Ok(())
    }

    /// The saved file is restored or not there: the next save may replace it.
    fn allow_writes(&self, kept: Option<PathBuf>) -> SnapshotOrchestratorResult<()> {
        let mut status = self.lock_status()?;
        status.writes_allowed = true;
        status.unrestored = false;
        status.not_kept = None;
        status.last_restore_error = None;
        status.kept = kept;
        drop(status);
        // The debounce loop waits for this while writes are blocked.
        self.dirty_flag.wake();
        Ok(())
    }

    /// `what` was not restored of `source`, the saved file: keep a copy of it,
    /// from when on saving cannot lose it. Without that copy, nothing is saved.
    /// Returns what the person reads.
    async fn give_up(
        &self,
        source: CombinedSnapshotEnvelope,
        what: String,
    ) -> SnapshotOrchestratorError {
        let copied = self.keep_source(source).await;
        let mut status = match self.lock_status() {
            Ok(status) => status,
            Err(error) => return error,
        };
        status.unrestored = false;
        let error = match copied {
            Ok(kept) => {
                let error = format!("{what}. What was saved is kept in {}", kept.display());
                status.writes_allowed = true;
                status.not_kept = None;
                status.kept = Some(kept);
                error
            }
            Err(error) => {
                let error = format!(
                    "{what}. Keeping a copy of what was saved failed: {error}. {NOTHING_IS_SAVED}"
                );
                status.writes_allowed = false;
                status.not_kept = Some(what);
                error
            }
        };
        status.last_restore_error = Some(error.clone());
        drop(status);
        // The file still holds what could not be restored.
        self.dirty_flag.mark_dirty();
        SnapshotOrchestratorError::Other(error)
    }

    /// Saving goes on after a restore that left it off, once that loses
    /// nothing: the file is gone (someone moved it out of the way), or a copy
    /// of it is kept now. Call it with the lifecycle lock held, which every
    /// restore holds too.
    ///
    /// A file that was never restored but can be read by now is only replaced
    /// when someone `asked` for a save.
    ///
    /// # Errors
    /// Nothing is saved: the file cannot be read, or copied, or was never
    /// restored.
    async fn reopen_writes(&self, asked: bool) -> SnapshotOrchestratorResult<()> {
        let (allowed, started, unrestored, not_kept) = {
            let status = self.lock_status()?;
            (
                status.writes_allowed,
                status.restore_started,
                status.unrestored,
                status.not_kept.clone(),
            )
        };
        if allowed {
            return Ok(());
        }
        if !started {
            return Err(SnapshotOrchestratorError::Other(
                "nothing is saved before the startup restore".into(),
            ));
        }
        match self.read_envelope().await {
            Ok(None) => self.allow_writes(None),
            Ok(Some(_)) if unrestored && !asked => Err(SnapshotOrchestratorError::Other(
                "the saved file was not restored, but can be read now: run \
                 `bmux server restore --yes` to restore it, or `bmux server save` to replace it"
                    .into(),
            )),
            Ok(Some(source)) => {
                let what = not_kept.unwrap_or_else(|| {
                    "the saved file could not be read when it was to be restored".into()
                });
                let error = self.give_up(source, what).await;
                if self.writes_allowed()? {
                    Ok(())
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(SnapshotOrchestratorError::Other(self.unreadable(error))),
        }
    }

    /// Apply `source`, the saved file, and end the restore: writes are allowed
    /// again once all of it is restored or a copy of it is kept.
    ///
    /// # Errors
    /// Something was not restored: what, and where it is kept.
    async fn restore_from(
        &self,
        source: CombinedSnapshotEnvelope,
    ) -> SnapshotOrchestratorResult<RestoreSummary> {
        let applied = self.apply_envelope(source.clone()).await;
        self.lock_status()?.last_restore_epoch_ms = Some(epoch_millis_now());
        let applied = match applied {
            Ok(applied) => applied,
            Err(error) => return Err(self.give_up(source, words(error)).await),
        };
        if !applied.failures.is_empty() {
            return Err(self.give_up(source, applied.failures.join("; ")).await);
        }
        if applied.without_plugin.is_empty() {
            self.allow_writes(None)?;
            return Ok(applied.summary);
        }
        // Nothing failed, but the next save has no section for a plugin that is
        // not loaded.
        let sections = applied.without_plugin.join(", ");
        match self.keep_source(source.clone()).await {
            Ok(kept) => {
                warn!(%sections, kept = %kept.display(), "saved sections whose plugins are not loaded are kept in a copy");
                self.allow_writes(Some(kept))?;
                Ok(applied.summary)
            }
            Err(_) => Err(self
                .give_up(source, format!("no loaded plugin restores {sections}"))
                .await),
        }
    }

    /// Write `source` to a file beside the snapshot that nothing replaces. Only
    /// one that holds no session but those running now counts towards the limit
    /// on copies. The same contents are kept once, however often they are
    /// restored.
    async fn keep_source(
        &self,
        source: CombinedSnapshotEnvelope,
    ) -> SnapshotOrchestratorResult<PathBuf> {
        let path = self
            .path
            .clone()
            .ok_or(SnapshotOrchestratorError::Disabled)?;
        let recovered = self.sessions_run(&source).await;
        let catalog = self.managed_catalog.clone();
        let named = self.lock_status()?.kept.clone();
        on_pool("snapshot-keep", move || {
            // A managed target's copy is a catalog of its own, with the identity
            // the entry is only restored for.
            let bytes = copy_bytes(catalog.as_deref(), &source)?;
            let checksum = format!("{:016x}", source.checksum);
            if !recovered {
                let label = copy_label(UNRESTORED, catalog.as_deref());
                return publish_copy(&path, &format!("{label}{checksum}"), &bytes);
            }
            // Named by when it was kept, which orders them: the time of the
            // file itself may be an older one.
            let label = copy_label(LEFTOVER, catalog.as_deref());
            let kept = publish_copy(
                &path,
                &format!("{label}{:016}-{checksum}", epoch_millis_now()),
                &bytes,
            )?;
            remove_old_copies(&path, &label, &kept, named.as_deref(), &bytes);
            Ok(kept)
        })
        .await
    }

    /// Whether every session in `source` runs now. One with a record and no
    /// panes does not: the next save leaves it out. Not known counts as no.
    async fn sessions_run(&self, source: &CombinedSnapshotEnvelope) -> bool {
        let Ok(saved) = all_sessions(&source.sections) else {
            return false;
        };
        saved.is_empty()
            || self.collect_sections().await.is_ok_and(|now| {
                whole_sessions(&now).is_ok_and(|now| now.is_some_and(|now| saved.is_subset(&now)))
            })
    }

    /// The final save, when the saved file was never restored: it stays as it
    /// is for the next start, and what runs now goes to a file of its own.
    /// `None` when nothing runs.
    async fn save_beside(&self, path: PathBuf) -> SnapshotOrchestratorResult<Option<PathBuf>> {
        let (sections, _) = self.collect_matching_sections().await?;
        if all_sessions(&sections).is_ok_and(|sessions| sessions.is_empty()) {
            return Ok(None);
        }
        let envelope = CombinedSnapshotEnvelope::build(sections)?;
        let catalog = self.managed_catalog.clone();
        let durable_directory = Arc::clone(&self.durable_directory);
        let saved = on_pool("snapshot-write", move || {
            prepare_directory(&path, &durable_directory)?;
            let label = copy_label(RUNNING, catalog.as_deref());
            publish_copy(
                &path,
                &format!("{label}{}", epoch_millis_now()),
                &copy_bytes(catalog.as_deref(), &envelope)?,
            )
        })
        .await?;
        warn!(saved = %saved.display(), "the saved file was never restored and stays as it is; what ran is saved beside it");
        Ok(Some(saved))
    }

    /// A restore while the server runs could not read the file, because of
    /// `error`: move it out of the way of saving. Where that fails, and in a
    /// managed catalog, which holds other targets' layouts too, it stays and
    /// nothing is saved.
    async fn set_unreadable_aside(
        &self,
        error: SnapshotOrchestratorError,
    ) -> SnapshotOrchestratorError {
        let error = words(error);
        let moved = match self.path.clone() {
            Some(path) if self.managed_catalog.is_none() => {
                on_pool("snapshot-keep", move || {
                    let kept = beside(&path, &format!("unreadable-{}", epoch_millis_now()));
                    filesystem::rename_new(&path, &kept)
                        .map_err(|error| SnapshotOrchestratorError::Io(error.to_string()))?;
                    Ok(kept)
                })
                .await
            }
            _ => Err(SnapshotOrchestratorError::Other(
                "it holds the layouts of other targets too".into(),
            )),
        };
        let mut status = match self.lock_status() {
            Ok(status) => status,
            Err(error) => return error,
        };
        status.writes_allowed = moved.is_ok();
        status.unrestored = moved.is_err();
        status.not_kept = None;
        let error = match moved {
            Ok(kept) => {
                let error = format!(
                    "the saved file cannot be read: {error}. It is kept in {}",
                    kept.display()
                );
                status.kept = Some(kept);
                error
            }
            Err(moving) => format!(
                "the saved file cannot be read: {error}. It was not moved out of the way: {}. {}",
                words(moving),
                self.until_moved()
            ),
        };
        status.last_restore_error = Some(error.clone());
        drop(status);
        self.dirty_flag.mark_dirty();
        SnapshotOrchestratorError::Other(error)
    }

    /// What to do about a file that cannot be read.
    fn until_moved(&self) -> String {
        let path = self
            .path
            .as_ref()
            .map_or_else(String::new, |path| path.display().to_string());
        let whose = if self.managed_catalog.is_some() {
            " (which holds other targets' layouts too)"
        } else {
            ""
        };
        format!(
            "Nothing is saved until {path}{whose} is moved away; then run `bmux server save`. If \
             it can be read again, restore it with `bmux server restore --yes` or by restarting the \
             server: what runs then is saved beside it"
        )
    }

    fn lock_status(
        &self,
    ) -> SnapshotOrchestratorResult<switchy_thread::sync::MutexGuard<'_, Status>> {
        self.status
            .lock()
            .map_err(|_| SnapshotOrchestratorError::Other("snapshot status lock poisoned".into()))
    }

    /// The saved file cannot be read: it stays where it is, and nothing is
    /// saved. Returns what the person reads.
    fn record_unreadable(&self, error: SnapshotOrchestratorError) -> SnapshotOrchestratorError {
        let error = self.unreadable(error);
        if let Ok(mut status) = self.status.lock() {
            status.writes_allowed = false;
            status.unrestored = true;
            status.not_kept = None;
            status.last_restore_error = Some(error.clone());
        }
        SnapshotOrchestratorError::Other(error)
    }

    fn unreadable(&self, error: SnapshotOrchestratorError) -> String {
        format!(
            "the saved file cannot be read: {}. {}",
            words(error),
            self.until_moved()
        )
    }

    /// Sections that name the same sessions, and the sessions left out for
    /// that. Participants are asked one after the other, so a session that
    /// ends or starts meanwhile may be in some sections only: capture again
    /// until they agree, or until they disagree the same way twice (a session
    /// whose programs take their time to end), then leave those sessions out.
    async fn collect_matching_sections(
        &self,
    ) -> SnapshotOrchestratorResult<(Vec<SectionV1>, BTreeSet<switchy_uuid::Uuid>)> {
        let mut sections = self.collect_sections().await?;
        let mut torn = Torn::between(&sections);
        for _ in 1..CAPTURE_ATTEMPTS {
            if torn.is_empty() {
                break;
            }
            bmux_plugin_sdk::rt::time::sleep(CAPTURE_PAUSE).await;
            sections = self.collect_sections().await?;
            let again = Torn::between(&sections);
            let settled = again == torn;
            torn = again;
            if settled {
                break;
            }
        }
        // A context whose session is in neither would restore as a tab that
        // opens nothing.
        let left_out: BTreeSet<_> = torn.unpaired.into_iter().chain(torn.unknown).collect();
        if !left_out.is_empty() {
            warn!(sessions = ?left_out, "sessions that are starting or ending are not saved");
            remove_sessions(&mut sections, &left_out)
                .map_err(|error| SnapshotOrchestratorError::Codec(format!("{error:#}")))?;
        }
        Ok((sections, left_out))
    }

    /// Gather one section per participant.
    async fn collect_sections(&self) -> SnapshotOrchestratorResult<Vec<SectionV1>> {
        let participants = self.participants().await?;
        let mut sections = Vec::with_capacity(participants.len());
        for participant in &participants {
            let section = participant
                .snapshot()
                .await
                .map_err(|details| participant_error(&participant.id(), details))?;
            sections.push(section);
        }
        Ok(sections)
    }

    /// Read + validate the on-disk envelope. Does not apply it.
    async fn read_envelope(&self) -> SnapshotOrchestratorResult<Option<CombinedSnapshotEnvelope>> {
        let Some(path) = self.path.clone() else {
            return Err(SnapshotOrchestratorError::Disabled);
        };
        let catalog = self.managed_catalog.clone();
        on_pool("snapshot-read", move || {
            if let Some(catalog) = catalog {
                return catalog.load();
            }
            match switchy_fs::sync::read(&path) {
                Ok(bytes) => {
                    let envelope: CombinedSnapshotEnvelope = serde_json::from_slice(&bytes)
                        .map_err(|e| SnapshotOrchestratorError::Codec(e.to_string()))?;
                    envelope.validate()?;
                    Ok(Some(envelope))
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(SnapshotOrchestratorError::Io(err.to_string())),
            }
        })
        .await
    }

    /// Apply every section of an envelope to its matching participant
    /// by routing on `section.id`. Sections without a matching
    /// participant are logged + skipped.
    async fn apply_envelope(
        &self,
        mut envelope: CombinedSnapshotEnvelope,
    ) -> SnapshotOrchestratorResult<Applied> {
        let participants = self.participants().await?;
        self.restoring_began.store(true, Ordering::SeqCst);
        let section_count = envelope.sections.len();
        // One session's record that cannot be read does not cost the others.
        let mut failures = remove_unreadable_sessions(&mut envelope.sections);
        let mut sections = envelope
            .sections
            .into_iter()
            .map(|section| (section.id.clone(), section))
            .collect::<BTreeMap<_, _>>();
        let available_section_ids = sections.keys().cloned().collect::<BTreeSet<_>>();
        if sections.len() != section_count {
            return Err(SnapshotOrchestratorError::Other(
                "snapshot envelope contains duplicate section IDs".into(),
            ));
        }
        let registered = participants
            .iter()
            .map(|participant| (participant.id(), participant))
            .collect::<BTreeMap<_, _>>();
        let mut dependencies = BTreeMap::new();
        for (id, participant) in &registered {
            let mut wanted = participant
                .dependencies()
                .await
                .map_err(|details| participant_error(id, details))?;
            wanted.sort();
            dependencies.insert(id.clone(), wanted);
        }
        // The tabs plugin moves a tab whose workspace does not exist, so the
        // workspaces come first. Only the order: contexts are restored without
        // them too.
        let mut order = dependencies.clone();
        if let Some(before) = order.get_mut(CONTEXTS_SECTION_ID) {
            before.push(WORKSPACES_SECTION_ID.to_owned());
        }
        let restore_order = restore_order(&order)?;
        let mut restored_ids = BTreeSet::new();
        let mut restored = 0usize;
        for id in restore_order {
            // These participants already own shared durable arrangements and
            // catalogs. A historical per-target projection is not authority to
            // replace newer installation-wide state. Keep their live durable
            // authority, while still satisfying dependencies of runtime layout.
            if self.managed_catalog.is_some() && is_shared_durable_section(&id) {
                sections.remove(&id);
                restored_ids.insert(id);
                continue;
            }
            let participant = registered[&id];
            // Nothing was saved for it, so nothing of it can fail to come back.
            let Some(section) = sections.remove(&id) else {
                continue;
            };
            // One that is neither here nor saved has nothing to restore first.
            let unavailable = dependencies[&id].iter().find(|dependency| {
                (registered.contains_key(*dependency)
                    || available_section_ids.contains(*dependency))
                    && !restored_ids.contains(*dependency)
            });
            if let Some(dependency) = unavailable {
                failures.push(format!("{id} needs {dependency}, which was not restored"));
                warn!(participant = %id, %dependency, "snapshot participant dependency unavailable; restore skipped");
                continue;
            }
            match participant.restore(section).await {
                Ok(()) => {
                    restored += 1;
                    restored_ids.insert(id);
                }
                Err(err) => {
                    warn!("stateful plugin restore failed for '{id}': {err}");
                    failures.push(err);
                }
            }
        }
        let without_plugin: Vec<String> = sections
            .into_keys()
            .filter(|id| self.managed_catalog.is_none() || !is_shared_durable_section(id))
            .collect();
        for id in &without_plugin {
            warn!("snapshot envelope has section '{id}' with no matching participant — skipped");
        }
        Ok(Applied {
            summary: RestoreSummary {
                restored_plugins: restored,
                failed_plugins: failures.len(),
            },
            failures,
            without_plugin,
        })
    }
}

/// Dependencies before dependents; ties in id order. Dependencies on
/// unregistered participants are ignored here (restore skips the dependent if
/// the snapshot has a section of theirs).
fn restore_order(
    dependencies: &BTreeMap<String, Vec<String>>,
) -> SnapshotOrchestratorResult<Vec<String>> {
    fn visit(
        id: &str,
        dependencies: &BTreeMap<String, Vec<String>>,
        visiting: &mut BTreeSet<String>,
        visited: &mut BTreeSet<String>,
        ordered: &mut Vec<String>,
    ) -> SnapshotOrchestratorResult<()> {
        if visited.contains(id) {
            return Ok(());
        }
        if !visiting.insert(id.to_string()) {
            return Err(SnapshotOrchestratorError::Other(format!(
                "stateful restore dependency cycle includes '{id}'"
            )));
        }
        if let Some(wanted) = dependencies.get(id) {
            for dependency in wanted {
                if dependencies.contains_key(dependency) {
                    visit(dependency, dependencies, visiting, visited, ordered)?;
                }
            }
        }
        visiting.remove(id);
        visited.insert(id.to_string());
        ordered.push(id.to_string());
        Ok(())
    }

    let mut visiting = BTreeSet::new();
    let mut visited = BTreeSet::new();
    let mut ordered = Vec::with_capacity(dependencies.len());
    for id in dependencies.keys() {
        visit(id, dependencies, &mut visiting, &mut visited, &mut ordered)?;
    }
    Ok(ordered)
}

impl BmuxSnapshotOrchestrator {
    /// Restore from the on-disk snapshot if one exists, once per instance.
    /// `Ok(None)` when persistence is disabled or nothing is saved.
    ///
    /// # Errors
    /// The file cannot be read: writes stay blocked, so that nothing replaces
    /// it. Or some of it was not restored: the rest was, a copy of the file is
    /// kept, and writes go on; without that copy they stay blocked.
    pub async fn restore_if_present(&self) -> SnapshotOrchestratorResult<Option<RestoreSummary>> {
        if self.path.is_none() {
            return Ok(None);
        }
        // Held until it ended, so that a later save that finds writes blocked
        // knows that no restore is under way.
        let finalized = self.finalized.lock().await;
        if *finalized {
            return Ok(None);
        }
        self.begin_restore()?;
        let restored = match self.read_envelope().await {
            Ok(Some(source)) => self.restore_from(source).await.map(Some),
            Ok(None) => self.allow_writes(None).map(|()| None),
            Err(error) => Err(self.record_unreadable(error)),
        };
        drop(finalized);
        self.record_saving(None);
        restored
    }

    /// Decode the saved snapshot and validate each section with its
    /// participant, without applying anything.
    ///
    /// # Errors
    /// Persistence is disabled, the file is unreadable, or a participant
    /// rejects its section.
    pub async fn dry_run(&self) -> SnapshotOrchestratorResult<DryRunReport> {
        if self.path.is_none() {
            return Err(SnapshotOrchestratorError::Disabled);
        }
        let discovery = |catalog: &Option<Arc<crate::managed_catalog::ManagedCatalog>>| {
            let catalog = catalog.clone();
            on_pool("snapshot-discovery", move || {
                catalog.map_or(Ok(None), |catalog| catalog.discovery().map(Some))
            })
        };
        match self.read_envelope().await? {
            Some(envelope) => {
                let validated = self.validate_sections(&envelope).await?;
                let section_count = envelope.sections.len();
                let ids = envelope
                    .sections
                    .iter()
                    .map(|s| s.id.clone())
                    .collect::<Vec<_>>()
                    .join(", ");
                let discovered = discovery(&self.managed_catalog).await?;
                Ok(DryRunReport {
                    ok: true,
                    message: format!(
                        "{section_count} sections, {validated} registered payloads validated: [{ids}]{}",
                        discovered.map_or_else(String::new, |discovery| format!("; {discovery}")),
                    ),
                })
            }
            None => Ok(DryRunReport {
                ok: false,
                message: discovery(&self.managed_catalog)
                    .await?
                    .unwrap_or_else(|| "no snapshot file on disk".into()),
            }),
        }
    }

    /// Restore what is missing of the saved snapshot into the running server:
    /// what is there stays as it is. It is refused before anything changes
    /// when a participant rejects its section.
    ///
    /// No save runs meanwhile: it would replace the file with a state that is
    /// partly the restored one. After a restore that was abandoned, or that
    /// left the file the only place that holds something, none runs before a
    /// copy of the file is kept.
    ///
    /// # Errors
    /// Persistence is disabled, the final save was already made, the restore
    /// was refused, the file cannot be read, or some of it was not restored.
    pub async fn restore_apply(&self) -> SnapshotOrchestratorResult<LiveRestore> {
        self.apply_live(None).await
    }

    /// [`Self::restore_apply`], or the same with what another `target` saved. That one stays
    /// saved where it is, so nothing of it is lost if some of it cannot be restored.
    async fn apply_live(&self, target: Option<String>) -> SnapshotOrchestratorResult<LiveRestore> {
        if self.path.is_none() {
            return Err(SnapshotOrchestratorError::Disabled);
        }
        let finalized = self.finalized.lock().await;
        if *finalized {
            return Err(SnapshotOrchestratorError::Other(
                "the final snapshot is saved; nothing is restored any more".into(),
            ));
        }
        let before;
        let saved;
        let restored;
        if let Some(target) = target {
            let source = self.read_adopted(target).await?;
            self.validate_sections(&source).await?;
            before = self.collect_sections().await;
            saved = Ok(Some(source.clone()));
            restored = self.apply_envelope(source).await.and_then(|applied| {
                if applied.failures.is_empty() {
                    Ok(applied.summary)
                } else {
                    Err(SnapshotOrchestratorError::Other(
                        applied.failures.join("; "),
                    ))
                }
            });
            // It is this server's from now on.
            self.dirty_flag().mark_dirty();
        } else {
            // What runs now can be saved again, whatever comes of this.
            let reopened = self.reopen_writes(false).await;
            before = self.collect_sections().await;
            saved = self.read_envelope().await;
            restored = self.restore_locked(reopened.is_ok()).await;
            self.record_saving(None);
        }
        let summary = restored?;
        let after = self.collect_sections().await;
        drop(finalized);
        let changes = match (before, saved, after) {
            (Ok(before), Ok(Some(saved)), Ok(after)) => {
                let (before, saved) = (entries(&before), entries(&saved.sections));
                let after = entries(&after);
                // One that was closed meanwhile was not left.
                let left = before
                    .iter()
                    .filter(|(id, _)| after.contains_key(id))
                    .map(|(_, entry)| entry.clone())
                    .collect();
                // One that was made meanwhile was not brought back.
                let brought_back = after
                    .into_iter()
                    .filter(|(id, _)| saved.contains_key(id) && !before.contains_key(id))
                    .map(|(_, entry)| entry)
                    .collect();
                Some(LiveChanges { brought_back, left })
            }
            _ => None,
        };
        Ok(LiveRestore { summary, changes })
    }

    async fn read_adopted(
        &self,
        target: String,
    ) -> SnapshotOrchestratorResult<CombinedSnapshotEnvelope> {
        let catalog = self.managed_catalog.clone().ok_or_else(|| {
            SnapshotOrchestratorError::Other("this server shares no saved layouts".into())
        })?;
        on_pool("snapshot-adopt", move || catalog.adopt(&target)).await
    }

    /// [`Self::restore_apply`], or with a `target` what that one saved, in a
    /// task of its own, which ends the restore even if whoever asked for it
    /// leaves: one that is abandoned halfway leaves nothing saved. One that
    /// hangs is, `limit` after they left, as it keeps every save waiting, the
    /// final one too.
    ///
    /// `changed` runs before this answers, unless nothing was restored: also
    /// after a restore that left something out or was abandoned.
    ///
    /// # Errors
    /// As [`Self::restore_apply`], or the restore was abandoned.
    pub async fn restore_to_the_end(
        self: &Arc<Self>,
        limit: std::time::Duration,
        target: Option<String>,
        changed: impl Future<Output = ()> + Send + 'static,
    ) -> SnapshotOrchestratorResult<LiveRestore> {
        let (asking, left) = switchy_async::sync::oneshot::channel::<()>();
        let orchestrator = Arc::clone(self);
        let restoring = bmux_plugin_sdk::rt::spawn_named("snapshot-restore", async move {
            let hangs = async {
                let _ = left.await;
                bmux_plugin_sdk::rt::time::sleep(limit).await;
            };
            let _ = orchestrator.restoring_began.swap(false, Ordering::SeqCst);
            let restored = switchy_async::select! {
                restored = orchestrator.apply_live(target) => restored,
                () = hangs => {
                    warn!("{UNFINISHED} within {limit:?} after whoever asked for it left");
                    orchestrator.record_saving(None);
                    Err(SnapshotOrchestratorError::Other(UNFINISHED.into()))
                }
            };
            if orchestrator.restoring_began.swap(false, Ordering::SeqCst) {
                changed.await;
            }
            restored
        });
        let restored = restoring
            .await
            .map_err(|error| SnapshotOrchestratorError::Other(format!("{UNFINISHED}: {error}")))?;
        drop(asking);
        restored
    }

    // Caller holds the lifecycle lock until every participant has restored.
    async fn restore_locked(&self, saving: bool) -> SnapshotOrchestratorResult<RestoreSummary> {
        self.block_writes()?;
        let source = match self.read_envelope().await {
            Ok(Some(source)) => source,
            Ok(None) => {
                self.allow_writes(None)?;
                return Ok(RestoreSummary::default());
            }
            Err(error) if saving => return Err(self.set_unreadable_aside(error).await),
            // At startup it could not be read either: it stays where it is.
            Err(error) => return Err(self.record_unreadable(error)),
        };
        if let Err(error) = self.validate_sections(&source).await {
            let refused = format!("nothing was restored: {}", words(error));
            return Err(self.give_up(source, refused).await);
        }
        self.restore_from(source).await
    }

    /// Have each section checked by its participant; how many there were.
    async fn validate_sections(
        &self,
        envelope: &CombinedSnapshotEnvelope,
    ) -> SnapshotOrchestratorResult<usize> {
        let participants = self.participants().await?;
        let mut validated = 0;
        for section in &envelope.sections {
            let Some(participant) = participants
                .iter()
                .find(|participant| participant.id() == section.id)
            else {
                continue;
            };
            participant
                .validate(section)
                .await
                .map_err(|details| participant_error(&section.id, details))?;
            validated += 1;
        }
        Ok(validated)
    }

    /// Save the final state and permanently stop writes. Waits for an
    /// in-flight save and prevents later ones, even if this save fails.
    ///
    /// # Errors
    /// A participant could not quiesce or the final save failed.
    pub async fn finalize(&self) -> SnapshotOrchestratorResult<Option<PathBuf>> {
        let mut finalized = self.finalized.lock().await;
        if *finalized {
            return Ok(None);
        }
        // Seal even on failure: teardown must never replace the last good file.
        *finalized = true;
        for participant in &self.participants().await? {
            participant
                .quiesce()
                .await
                .map_err(|details| participant_error(&participant.id(), details))?;
        }
        let saved = self.save_final().await;
        drop(finalized);
        saved
    }

    // A file nobody restored is not replaced on the way out: its sessions
    // would be gone from the next start with nobody told.
    async fn save_final(&self) -> SnapshotOrchestratorResult<Option<PathBuf>> {
        let unrestored = {
            let status = self.lock_status()?;
            status.unrestored && !status.writes_allowed
        };
        if let Some(path) = self.path.clone()
            && unrestored
            && !matches!(self.read_envelope().await, Ok(None))
        {
            return self.save_beside(path).await;
        }
        self.save_locked().await
    }

    /// The status record, with the saved file's presence (file IO: call it
    /// on the blocking pool).
    pub fn status(&self) -> SnapshotStatusReport {
        let enabled = self.path.is_some();
        let path_display = self.path.as_ref().map(|p| p.display().to_string());
        let managed_observation = self.managed_catalog.as_ref().map(|catalog| catalog.load());
        let snapshot_exists = if let Some(observation) = &managed_observation {
            observation.as_ref().is_ok_and(Option::is_some)
        } else {
            self.path.as_ref().is_some_and(switchy_fs::exists)
        };
        let (last_write, last_restore, last_err) = self.status.lock().map_or_default(|s| {
            (
                s.last_write_epoch_ms,
                s.last_restore_epoch_ms,
                match (&s.last_restore_error, &s.last_save_error) {
                    (Some(restore), Some(save)) => Some(format!("{restore}; {save}")),
                    (restore, save) => restore.clone().or_else(|| save.clone()),
                },
            )
        });
        SnapshotStatusReport {
            enabled,
            path: path_display,
            snapshot_exists,
            last_write_epoch_ms: last_write,
            last_restore_epoch_ms: last_restore,
            last_restore_error: managed_observation
                .and_then(Result::err)
                .map(|error| format!("snapshot catalog unavailable: {error}"))
                .or(last_err),
        }
    }
}

// Shared durable authorities are read by their owning plugins, not rolled back
// from an older runtime projection during managed startup.
fn is_shared_durable_section(id: &str) -> bool {
    matches!(id, "bmux.tabs/arrangements" | "bmux.workspaces/catalog")
}

/// `path` with `label` in its file name: `NAME.LABEL.json` for `NAME.json`.
fn beside(path: &Path, label: &str) -> PathBuf {
    path.with_extension(format!("{label}.json"))
}

/// Starts the label of a copy with sessions that were not restored, or that
/// may have some. Only the user removes one.
const UNRESTORED: &str = "unrestored-";
/// Starts the label of a copy whose sessions were all restored.
const LEFTOVER: &str = "leftover-";
/// Starts the label of what ran beside a snapshot that was never restored.
const RUNNING: &str = "running-";

/// Starts the label of a file of `kind`. Targets share a managed catalog's
/// directory, so a target's files are told by its id.
fn copy_label(kind: &str, catalog: Option<&crate::managed_catalog::ManagedCatalog>) -> String {
    catalog.map_or_else(
        || kind.into(),
        |catalog| format!("{kind}{}-", catalog.target()),
    )
}

/// `source` as it can be put back.
fn copy_bytes(
    catalog: Option<&crate::managed_catalog::ManagedCatalog>,
    source: &CombinedSnapshotEnvelope,
) -> SnapshotOrchestratorResult<Vec<u8>> {
    match catalog {
        Some(catalog) => catalog.alone(source),
        None => serde_json::to_vec_pretty(source)
            .map_err(|error| SnapshotOrchestratorError::Codec(error.to_string())),
    }
}

/// Write `bytes` to a file beside `path` named by `label`, or by `label` and a
/// number when that name holds something else.
fn publish_copy(path: &Path, label: &str, bytes: &[u8]) -> SnapshotOrchestratorResult<PathBuf> {
    let mut copy = 1;
    loop {
        let suffix = if copy == 1 {
            String::new()
        } else {
            format!("-{copy}")
        };
        let kept = beside(path, &format!("{label}{suffix}"));
        match filesystem::publish_new(&kept, bytes) {
            Ok(()) => return Ok(kept),
            Err(_) if switchy_fs::sync::read(&kept).is_ok_and(|held| held == bytes) => {
                return Ok(kept);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => copy += 1,
            Err(error) => return Err(SnapshotOrchestratorError::Io(error.to_string())),
        }
    }
}

/// Of the copies beside `path` whose label starts with `label`, remove those
/// that hold the same as `kept`, the newest, and all but the [`COPIES`] newest
/// others; never `named`. One that cannot be removed only takes space.
fn remove_old_copies(path: &Path, label: &str, kept: &Path, named: Option<&Path>, bytes: &[u8]) {
    let (Some(parent), Some(stem)) = (path.parent(), path.file_stem()) else {
        return;
    };
    let start = format!("{}.{label}", stem.to_string_lossy());
    let Ok(entries) = switchy_fs::sync::read_dir_sorted(parent) else {
        return;
    };
    let mut copies: Vec<_> = entries
        .into_iter()
        .map(|entry| entry.path())
        .filter(|file| {
            let name = file.file_name().map(std::ffi::OsStr::to_string_lossy);
            file != kept
                && name.is_some_and(|name| name.starts_with(&start) && name.ends_with(".json"))
        })
        .collect();
    // The name holds the time, in as many digits always: the newest first.
    copies.sort_unstable_by(|left, right| right.cmp(left));
    let (same, others): (Vec<_>, Vec<_>) = copies
        .into_iter()
        .partition(|file| switchy_fs::sync::read(file).is_ok_and(|held| held == bytes));
    for file in same.into_iter().chain(others.into_iter().skip(COPIES - 1)) {
        if Some(file.as_path()) != named
            && let Err(error) = switchy_fs::sync::remove_file(&file)
        {
            warn!(%error, copy = %file.display(), "an old snapshot copy was not removed");
        }
    }
}

fn write_envelope_atomic(
    path: &Path,
    envelope: &CombinedSnapshotEnvelope,
) -> SnapshotOrchestratorResult<()> {
    let bytes = serde_json::to_vec(envelope)
        .map_err(|error| SnapshotOrchestratorError::Codec(error.to_string()))?;
    write_bytes_atomic(path, &bytes)
}

/// Make the directory of `path`, durably the first time this instance saves there.
fn prepare_directory(path: &Path, durable: &AtomicBool) -> SnapshotOrchestratorResult<()> {
    let parent = path
        .parent()
        .ok_or_else(|| SnapshotOrchestratorError::Other("snapshot path has no parent".into()))?;
    if durable.load(Ordering::SeqCst) && switchy_fs::exists(parent) {
        return Ok(());
    }
    filesystem::create_dir_all_durable(parent)
        .map_err(|error| SnapshotOrchestratorError::Io(error.to_string()))?;
    durable.store(true, Ordering::SeqCst);
    Ok(())
}

pub(crate) fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> SnapshotOrchestratorResult<()> {
    filesystem::replace(path, bytes)
        .map_err(|error| SnapshotOrchestratorError::Io(error.to_string()))
}

#[allow(clippy::cast_possible_truncation)]
fn epoch_millis_now() -> u64 {
    switchy_time::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    #[cfg(not(feature = "simulator"))]
    use super::NOTHING_IS_SAVED;
    use super::{BmuxSnapshotOrchestrator, DEFAULT_SNAPSHOT_FILENAME, UNFINISHED};
    use bmux_plugin_sdk::{
        PluginEventKind, StatefulPlugin, StatefulPluginError, StatefulPluginHandle,
        StatefulPluginResult, StatefulPluginSnapshot,
    };
    use bmux_snapshot_plugin_api::extension_points::participant_v1 as point;
    use bmux_snapshot_plugin_api::session_sections as sections;
    use bmux_snapshot_plugin_api::snapshot_participant_types_v1::ParticipantSnapshot;
    use bmux_snapshot_runtime::SnapshotDirtyFlag;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex, RwLock};

    /// Participants in contribution order, as test plugins contribute them.
    #[derive(Default)]
    struct StatefulPluginRegistry(Vec<StatefulPluginHandle>);
    impl StatefulPluginRegistry {
        fn new() -> Self {
            Self::default()
        }
        fn push(&mut self, handle: StatefulPluginHandle) {
            self.0.push(handle);
        }
    }

    /// One participant handle behind the participant point's behavior.
    struct Handle(StatefulPluginHandle);
    impl bmux_plugin::ExtensionInvoker for Handle {
        fn invoke(
            &self,
            _: &str,
            payload: Vec<u8>,
        ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>>
        {
            let fail = |error: StatefulPluginError| bmux_plugin_sdk::PluginError::ServiceProtocol {
                details: error.to_string(),
            };
            let handle = self.0.as_dyn();
            let reply = match bmux_plugin_sdk::decode_service_message(&payload).unwrap() {
                point::Request::RestoreDependencies { .. } => {
                    bmux_plugin_sdk::encode_service_message(
                        &handle
                            .restore_dependencies()
                            .into_iter()
                            .map(|id| id.as_str().to_owned())
                            .collect::<Vec<_>>(),
                    )
                }
                point::Request::Snapshot { participant_id } => {
                    handle.snapshot().map_err(fail).and_then(|saved| {
                        bmux_plugin_sdk::encode_service_message(&ParticipantSnapshot {
                            participant_id,
                            schema_version: saved.version,
                            payload: saved.bytes,
                        })
                    })
                }
                point::Request::Validate { snapshot } => handle
                    .validate_snapshot(&StatefulPluginSnapshot::new(
                        handle.id(),
                        snapshot.schema_version,
                        snapshot.payload,
                    ))
                    .map_err(fail)
                    .and_then(|()| bmux_plugin_sdk::encode_service_message(&())),
                point::Request::Restore { snapshot } => handle
                    .restore_snapshot(StatefulPluginSnapshot::new(
                        handle.id(),
                        snapshot.schema_version,
                        snapshot.payload,
                    ))
                    .map_err(fail)
                    .and_then(|()| bmux_plugin_sdk::encode_service_message(&())),
                point::Request::Quiesce { .. } => handle
                    .prepare_final_snapshot()
                    .map_err(fail)
                    .and_then(|()| bmux_plugin_sdk::encode_service_message(&())),
            };
            Box::pin(async move { reply })
        }
    }

    fn contribute(
        points: &bmux_plugin::ExtensionPoints,
        plugin: &str,
        ids: Vec<String>,
        invoker: Arc<dyn bmux_plugin::ExtensionInvoker>,
    ) {
        points
            .contribute(
                plugin,
                <point::Point as bmux_plugin_sdk::author::ExtensionPoint>::ID,
                &bmux_plugin_sdk::encode_service_message(&point::Data { participants: ids })
                    .unwrap(),
                invoker,
            )
            .unwrap();
    }

    /// Each registered handle contributed by its own test plugin, in order.
    fn points_of(
        registry: &Arc<RwLock<StatefulPluginRegistry>>,
    ) -> Arc<bmux_plugin::ExtensionPoints> {
        let points = Arc::new(bmux_plugin::ExtensionPoints::new());
        points.adopt_owner("bmux.snapshot");
        for (index, handle) in registry.read().unwrap().0.iter().enumerate() {
            contribute(
                &points,
                &format!("test.p{index:02}"),
                vec![handle.as_dyn().id().as_str().to_owned()],
                Arc::new(Handle(handle.clone())),
            );
        }
        points
    }

    /// An orchestrator over `registry`'s participants, reporting changes
    /// through `dirty`. Takes what the old constructor took, so tests read
    /// as before.
    #[allow(clippy::needless_pass_by_value)]
    fn orchestrator_over(
        path: Option<std::path::PathBuf>,
        dirty: Arc<SnapshotDirtyFlag>,
        registry: Arc<RwLock<StatefulPluginRegistry>>,
    ) -> BmuxSnapshotOrchestrator {
        let points = points_of(&registry);
        BmuxSnapshotOrchestrator::new(path)
            .with_dirty_flag(dirty)
            .with_contributions(Some(bmux_plugin::owned_extensions::OwnedExtensions::local(
                points,
                "bmux.snapshot".into(),
            )))
    }

    struct OrderedParticipant {
        id: PluginEventKind,
        dependencies: Vec<PluginEventKind>,
        restored: Arc<Mutex<Vec<String>>>,
    }

    impl StatefulPlugin for OrderedParticipant {
        fn id(&self) -> PluginEventKind {
            self.id.clone()
        }

        fn restore_dependencies(&self) -> Vec<PluginEventKind> {
            self.dependencies.clone()
        }

        fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
            Ok(StatefulPluginSnapshot::new(self.id.clone(), 1, Vec::new()))
        }

        fn restore_snapshot(&self, _snapshot: StatefulPluginSnapshot) -> StatefulPluginResult<()> {
            self.restored.lock().unwrap().push(self.id.to_string());
            Ok(())
        }
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn managed_restore_keeps_shared_durable_layout_authority() {
        let temp = switchy_fs::tempdir().unwrap();
        let restored = Arc::new(Mutex::new(Vec::new()));
        let workspace = PluginEventKind::from_static("bmux.workspaces/catalog");
        let tabs = PluginEventKind::from_static("bmux.tabs/arrangements");
        let runtime = PluginEventKind::from_static("test/runtime-layout");
        let mut registry = StatefulPluginRegistry::new();
        for (id, dependencies) in [
            (workspace.clone(), Vec::new()),
            (tabs.clone(), Vec::new()),
            (runtime.clone(), vec![workspace.clone()]),
        ] {
            registry.push(StatefulPluginHandle::new(OrderedParticipant {
                id,
                dependencies,
                restored: Arc::clone(&restored),
            }));
        }
        let catalog = crate::managed_catalog::ManagedCatalog::new(
            &temp.path().join("legacy.json"),
            "a".repeat(64),
            "{}",
        )
        .unwrap();
        let orchestrator = orchestrator_over(
            None,
            Arc::new(SnapshotDirtyFlag::new()),
            Arc::new(RwLock::new(registry)),
        )
        .with_managed_catalog(Some(catalog));
        let sections = [workspace, tabs, runtime.clone()]
            .into_iter()
            .map(|id| bmux_snapshot_plugin_api::envelope::SectionV1 {
                id: id.to_string(),
                version: 1,
                bytes: Vec::new(),
            })
            .collect();
        let envelope =
            bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope::build(sections).unwrap();
        let summary = orchestrator.apply_envelope(envelope).await.unwrap().summary;
        assert_eq!(summary.restored_plugins, 1);
        assert_eq!(summary.failed_plugins, 0);
        assert_eq!(*restored.lock().unwrap(), vec![runtime.to_string()]);
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shuffled_envelope_restores_dependencies_first() {
        let restored = Arc::new(Mutex::new(Vec::new()));
        let session_id = PluginEventKind::from_static("test/session-state");
        let pane_id = PluginEventKind::from_static("test/pane-state");
        let mut registry = StatefulPluginRegistry::new();
        registry.push(StatefulPluginHandle::new(OrderedParticipant {
            id: pane_id.clone(),
            dependencies: vec![session_id.clone()],
            restored: Arc::clone(&restored),
        }));
        registry.push(StatefulPluginHandle::new(OrderedParticipant {
            id: session_id.clone(),
            dependencies: Vec::new(),
            restored: Arc::clone(&restored),
        }));
        let orchestrator = orchestrator_over(
            None,
            Arc::new(SnapshotDirtyFlag::new()),
            Arc::new(RwLock::new(registry)),
        );
        let envelope = bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope::build(vec![
            bmux_snapshot_plugin_api::envelope::SectionV1 {
                id: pane_id.to_string(),
                version: 1,
                bytes: Vec::new(),
            },
            bmux_snapshot_plugin_api::envelope::SectionV1 {
                id: session_id.to_string(),
                version: 1,
                bytes: Vec::new(),
            },
        ])
        .unwrap();
        let summary = orchestrator.apply_envelope(envelope).await.unwrap().summary;
        assert_eq!(summary.restored_plugins, 2);
        assert_eq!(summary.failed_plugins, 0);
        assert_eq!(
            *restored.lock().unwrap(),
            vec![session_id.to_string(), pane_id.to_string()]
        );
    }

    /// The tabs plugin moves a tab whose workspace does not exist, so the
    /// workspaces are there before the contexts, which do not depend on them.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn workspaces_are_restored_before_contexts_if_they_are_saved() {
        use super::{CONTEXTS_SECTION_ID as CONTEXTS, WORKSPACES_SECTION_ID as WORKSPACES};
        for saved in [&[CONTEXTS, WORKSPACES][..], &[CONTEXTS]] {
            let restored = Arc::new(Mutex::new(Vec::new()));
            let mut registry = StatefulPluginRegistry::new();
            for id in [CONTEXTS, WORKSPACES] {
                registry.push(StatefulPluginHandle::new(OrderedParticipant {
                    id: PluginEventKind::from_static(id),
                    dependencies: Vec::new(),
                    restored: Arc::clone(&restored),
                }));
            }
            let orchestrator = orchestrator_over(
                None,
                Arc::new(SnapshotDirtyFlag::new()),
                Arc::new(RwLock::new(registry)),
            );
            let sections = saved
                .iter()
                .map(|id| bmux_snapshot_plugin_api::envelope::SectionV1 {
                    id: (*id).to_owned(),
                    version: 1,
                    bytes: Vec::new(),
                })
                .collect();
            let envelope =
                bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope::build(sections)
                    .unwrap();
            let summary = orchestrator.apply_envelope(envelope).await.unwrap().summary;
            assert_eq!(summary.failed_plugins, 0);
            let mut expected = saved.to_vec();
            expected.reverse();
            assert_eq!(*restored.lock().unwrap(), expected);
        }
    }

    /// A dependency counts when there is something of it to restore first. A
    /// restore that fails for one keeps a copy of the file, and saving goes on.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_dependency_with_something_to_restore_can_be_missing() {
        /// Whether the dependency is registered, the sections in the file, and
        /// the sections restored (`None`: the restore fails).
        type Case = (
            bool,
            &'static [&'static str],
            Option<&'static [&'static str]>,
        );
        const DEPENDENCY: &str = "test/catalog";
        const DEPENDENT: &str = "test/arrangement";
        let cases: [Case; 5] = [
            (
                true,
                &[DEPENDENT, DEPENDENCY],
                Some(&[DEPENDENCY, DEPENDENT]),
            ),
            // Its plugin is not here, and was not when the file was saved.
            (false, &[DEPENDENT], Some(&[DEPENDENT])),
            // Both plugins came after the file was saved.
            (true, &[], Some(&[])),
            // What the dependent relies on was saved, and cannot come back.
            (false, &[DEPENDENT, DEPENDENCY], None),
            (true, &[DEPENDENT], None),
        ];
        for (registered, saved, expected) in cases {
            let tmp = switchy_fs::tempdir().unwrap();
            let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
            let sections = saved
                .iter()
                .map(|id| bmux_snapshot_plugin_api::envelope::SectionV1 {
                    id: (*id).to_owned(),
                    version: 1,
                    bytes: Vec::new(),
                })
                .collect();
            let source =
                bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope::build(sections)
                    .unwrap();
            switchy_fs::sync::write(&path, serde_json::to_vec(&source).unwrap()).unwrap();
            let restored = Arc::new(Mutex::new(Vec::new()));
            let mut registry = StatefulPluginRegistry::new();
            registry.push(StatefulPluginHandle::new(OrderedParticipant {
                id: PluginEventKind::from_static(DEPENDENT),
                dependencies: vec![PluginEventKind::from_static(DEPENDENCY)],
                restored: Arc::clone(&restored),
            }));
            if registered {
                registry.push(StatefulPluginHandle::new(OrderedParticipant {
                    id: PluginEventKind::from_static(DEPENDENCY),
                    dependencies: Vec::new(),
                    restored: Arc::clone(&restored),
                }));
            }
            let orchestrator = orchestrator_over(
                Some(path.clone()),
                Arc::new(SnapshotDirtyFlag::new()),
                Arc::new(RwLock::new(registry)),
            );
            let case = format!("registered: {registered}, saved: {saved:?}");
            let restore = orchestrator.restore_if_present().await;
            assert_eq!(restore.is_ok(), expected.is_some(), "{case}: {restore:?}");
            let saving = orchestrator.save_now().await;
            assert!(saving.is_ok(), "{case}: {saving:?}");
            let copies: Vec<_> = files_beside(&path)
                .iter()
                .map(|copy| envelope_at(copy))
                .collect();
            if let Some(expected) = expected {
                assert_eq!(*restored.lock().unwrap(), expected, "{case}");
                assert!(copies.is_empty(), "{case}: {copies:?}");
            } else {
                assert_eq!(copies, [source], "{case}");
            }
        }
    }

    #[test]
    fn restore_order_honors_dependencies_over_registration_order() {
        let dependencies = BTreeMap::from([
            ("test/panes".to_owned(), vec!["test/sessions".to_owned()]),
            ("test/sessions".to_owned(), Vec::new()),
        ]);
        assert_eq!(
            super::restore_order(&dependencies).unwrap(),
            vec!["test/sessions".to_owned(), "test/panes".to_owned()]
        );
    }

    #[test]
    fn restore_order_rejects_dependency_cycles() {
        let dependencies = BTreeMap::from([
            ("test/first".to_owned(), vec!["test/second".to_owned()]),
            ("test/second".to_owned(), vec!["test/first".to_owned()]),
        ]);
        assert!(super::restore_order(&dependencies).is_err());
    }

    const TEST_ID: PluginEventKind = PluginEventKind::from_static("bmux.test/snap");

    struct Counter {
        value: Mutex<u32>,
    }

    impl StatefulPlugin for Counter {
        fn id(&self) -> PluginEventKind {
            TEST_ID
        }

        fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
            let v = *self.value.lock().unwrap();
            Ok(StatefulPluginSnapshot::new(
                TEST_ID,
                1,
                v.to_le_bytes().to_vec(),
            ))
        }

        fn validate_snapshot(&self, snapshot: &StatefulPluginSnapshot) -> StatefulPluginResult<()> {
            decode_counter_snapshot(snapshot).map(|_| ())
        }

        fn restore_snapshot(&self, snapshot: StatefulPluginSnapshot) -> StatefulPluginResult<()> {
            *self.value.lock().unwrap() = decode_counter_snapshot(&snapshot)?;
            Ok(())
        }
    }

    fn decode_counter_snapshot(snapshot: &StatefulPluginSnapshot) -> StatefulPluginResult<u32> {
        let bytes: [u8; 4] = snapshot.bytes.as_slice().try_into().map_err(|_| {
            StatefulPluginError::RestoreFailed {
                plugin: TEST_ID.as_str().to_string(),
                details: "expected 4 bytes".into(),
            }
        })?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn new_registry_with_counter(
        value: u32,
    ) -> (Arc<RwLock<StatefulPluginRegistry>>, Arc<Counter>) {
        let counter = Arc::new(Counter {
            value: Mutex::new(value),
        });
        let mut registry = StatefulPluginRegistry::new();
        registry.push(StatefulPluginHandle::from_arc(counter.clone()));
        (Arc::new(RwLock::new(registry)), counter)
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn save_and_restore_round_trip() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let (registry, counter) = new_registry_with_counter(7);
        let dirty = Arc::new(SnapshotDirtyFlag::new());

        let orchestrator = orchestrator_over(
            Some(path.clone()),
            Arc::clone(&dirty),
            Arc::clone(&registry),
        );
        assert!(orchestrator.save_now().await.is_err());
        assert!(
            orchestrator
                .restore_if_present()
                .await
                .expect("initial restore")
                .is_none()
        );

        let saved = orchestrator.save_now().await.expect("save");
        assert_eq!(saved.as_deref(), Some(path.as_path()));
        assert!(switchy_fs::exists(&path));

        // Mutate, then simulate a new server instance restoring the saved file.
        *counter.value.lock().unwrap() = 999;
        let restoring_orchestrator =
            orchestrator_over(Some(path), Arc::clone(&dirty), Arc::clone(&registry));
        let summary = restoring_orchestrator
            .restore_if_present()
            .await
            .expect("restore")
            .unwrap();
        assert_eq!(summary.restored_plugins, 1);
        assert_eq!(summary.failed_plugins, 0);
        assert_eq!(*counter.value.lock().unwrap(), 7);
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn final_snapshot_survives_dirty_teardown_and_restart() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let (registry, counter) = new_registry_with_counter(33);
        let dirty = Arc::new(SnapshotDirtyFlag::new());
        let orchestrator = orchestrator_over(Some(path.clone()), Arc::clone(&dirty), registry);
        orchestrator.restore_if_present().await.unwrap();
        orchestrator.finalize().await.unwrap();
        let saved = switchy_fs::sync::read(&path).unwrap();

        // Teardown mutations must not reach disk, whether a debounced save,
        // explicit save, or duplicate finalization follows them.
        *counter.value.lock().unwrap() = 0;
        dirty.mark_dirty();
        assert!(orchestrator.save_now().await.unwrap().is_none());
        assert!(orchestrator.save_now().await.unwrap().is_none());
        assert!(orchestrator.finalize().await.unwrap().is_none());
        assert_eq!(switchy_fs::sync::read(&path).unwrap(), saved);

        let (registry, restored) = new_registry_with_counter(0);
        let restarted = orchestrator_over(Some(path), dirty, registry);
        restarted.restore_if_present().await.unwrap();
        assert_eq!(*restored.value.lock().unwrap(), 33);
    }

    /// Not in simulator builds: a participant holds a thread while the test goes on, and there
    /// is one thread for all tasks.
    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finalization_waits_for_in_flight_collection() {
        struct BlockingParticipant {
            entered: std::sync::mpsc::Sender<()>,
            release: Mutex<std::sync::mpsc::Receiver<()>>,
            first: std::sync::atomic::AtomicBool,
        }
        impl StatefulPlugin for BlockingParticipant {
            fn id(&self) -> PluginEventKind {
                TEST_ID
            }
            fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
                if self.first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    self.entered.send(()).unwrap();
                    self.release.lock().unwrap().recv().unwrap();
                }
                Ok(StatefulPluginSnapshot::new(TEST_ID, 1, vec![33]))
            }
            fn restore_snapshot(&self, _: StatefulPluginSnapshot) -> StatefulPluginResult<()> {
                Ok(())
            }
        }
        let tmp = switchy_fs::tempdir().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut registry = StatefulPluginRegistry::new();
        registry.push(StatefulPluginHandle::new(BlockingParticipant {
            entered: entered_tx,
            release: Mutex::new(release_rx),
            first: std::sync::atomic::AtomicBool::new(true),
        }));
        let orchestrator = Arc::new(orchestrator_over(
            Some(tmp.path().join(DEFAULT_SNAPSHOT_FILENAME)),
            Arc::new(SnapshotDirtyFlag::new()),
            Arc::new(RwLock::new(registry)),
        ));
        orchestrator.restore_if_present().await.unwrap();
        let saving = Arc::clone(&orchestrator);
        let save = switchy_async::task::spawn(async move { saving.save_now().await });
        let entered = switchy_async::task::spawn_blocking(move || {
            entered_rx.recv_timeout(bmux_test_support::wait::HANG_GUARD)
        });
        entered.await.unwrap().unwrap();
        // Collection holds the same gate that finalization must acquire.
        assert!(orchestrator.finalized.try_lock().is_err());
        let finalizing = Arc::clone(&orchestrator);
        let finalize = switchy_async::task::spawn(async move { finalizing.finalize().await });
        release_tx.send(()).unwrap();
        save.await.unwrap().unwrap();
        finalize.await.unwrap().unwrap();
        assert!(orchestrator.save_now().await.unwrap().is_none());
    }

    #[switchy_async::test]
    async fn failed_final_snapshot_still_seals_writes() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let (registry, _) = new_registry_with_counter(33);
        let orchestrator = orchestrator_over(
            Some(path.clone()),
            Arc::new(SnapshotDirtyFlag::new()),
            registry,
        );
        orchestrator.restore_if_present().await.unwrap();
        // A directory at the destination makes atomic replacement fail.
        switchy_fs::sync::create_dir(&path).unwrap();
        assert!(orchestrator.finalize().await.is_err());
        assert!(orchestrator.save_now().await.unwrap().is_none());
        assert!(orchestrator.finalize().await.unwrap().is_none());
    }

    #[switchy_async::test]
    async fn finalization_quiesces_every_participant_before_capture() {
        struct Participant {
            id: &'static str,
            frozen: Arc<std::sync::atomic::AtomicUsize>,
            fail: bool,
        }
        impl StatefulPlugin for Participant {
            fn id(&self) -> PluginEventKind {
                PluginEventKind::from_static(self.id)
            }
            fn prepare_final_snapshot(&self) -> StatefulPluginResult<()> {
                self.frozen
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if self.fail {
                    return Err(StatefulPluginError::SnapshotFailed {
                        plugin: self.id.into(),
                        details: "injected freeze failure".into(),
                    });
                }
                Ok(())
            }
            fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
                assert_eq!(self.frozen.load(std::sync::atomic::Ordering::SeqCst), 2);
                Ok(StatefulPluginSnapshot::new(self.id(), 1, vec![]))
            }
        }
        for fail in [false, true] {
            let tmp = switchy_fs::tempdir().unwrap();
            let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
            let frozen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut registry = StatefulPluginRegistry::new();
            for id in ["test.first", "test.second"] {
                registry.push(StatefulPluginHandle::new(Participant {
                    id,
                    frozen: Arc::clone(&frozen),
                    fail: fail && id == "test.second",
                }));
            }
            let orchestrator = orchestrator_over(
                Some(path.clone()),
                Arc::new(SnapshotDirtyFlag::new()),
                Arc::new(RwLock::new(registry)),
            );
            orchestrator.restore_if_present().await.unwrap();
            switchy_fs::sync::write(&path, b"last good snapshot").unwrap();
            assert_eq!(orchestrator.finalize().await.is_err(), fail);
            if fail {
                assert_eq!(
                    switchy_fs::sync::read(&path).unwrap(),
                    b"last good snapshot"
                );
            }
            assert!(orchestrator.finalize().await.unwrap().is_none());
            assert_eq!(frozen.load(std::sync::atomic::Ordering::SeqCst), 2);
        }
    }

    #[switchy_async::test]
    async fn disabled_orchestrator_is_noop() {
        let (registry, _) = new_registry_with_counter(0);
        let dirty = Arc::new(SnapshotDirtyFlag::new());
        let orchestrator = orchestrator_over(None, dirty, registry);
        assert!(orchestrator.save_now().await.expect("save").is_none());
        assert!(
            orchestrator
                .restore_if_present()
                .await
                .expect("restore")
                .is_none()
        );
        assert!(orchestrator.dry_run().await.is_err());
        assert!(orchestrator.restore_apply().await.is_err());
        let status = orchestrator.status();
        assert!(!status.enabled);
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn save_clears_dirty_flag() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let (registry, _) = new_registry_with_counter(0);
        let dirty = Arc::new(SnapshotDirtyFlag::new());
        dirty.mark_dirty();
        assert!(dirty.is_dirty());

        let orchestrator = orchestrator_over(Some(path), Arc::clone(&dirty), registry);
        assert!(
            orchestrator
                .restore_if_present()
                .await
                .expect("initial restore")
                .is_none()
        );
        orchestrator.save_now().await.expect("save");
        assert!(!dirty.is_dirty());
    }

    /// A change made while a slow save collects what it was before is saved by
    /// the debounce loop next, with nobody marking anything again.
    ///
    /// Not in simulator builds: a participant holds a thread while the test goes on, and there
    /// is one thread for all tasks.
    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_change_during_a_slow_save_is_saved_by_a_second_one() {
        struct Slow {
            value: std::sync::atomic::AtomicU8,
            entered: std::sync::mpsc::Sender<()>,
            release: Mutex<std::sync::mpsc::Receiver<()>>,
        }
        impl StatefulPlugin for Slow {
            fn id(&self) -> PluginEventKind {
                TEST_ID
            }
            fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
                let value = self.value.load(std::sync::atomic::Ordering::SeqCst);
                self.entered.send(()).unwrap();
                self.release.lock().unwrap().recv().unwrap();
                Ok(StatefulPluginSnapshot::new(TEST_ID, 1, vec![value]))
            }
        }
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let (entered_tx, mut entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let slow = Arc::new(Slow {
            value: 1.into(),
            entered: entered_tx,
            release: Mutex::new(release_rx),
        });
        let mut registry = StatefulPluginRegistry::new();
        registry.push(StatefulPluginHandle::from_arc(slow.clone()));
        let dirty = Arc::new(SnapshotDirtyFlag::new());
        let orchestrator = Arc::new(
            orchestrator_over(
                Some(path.clone()),
                Arc::clone(&dirty),
                Arc::new(RwLock::new(registry)),
            )
            .with_debounce_ms(Some(1)),
        );
        orchestrator.restore_if_present().await.unwrap();
        crate::start_debounce(&orchestrator).unwrap();

        dirty.mark_dirty();
        for expected in [1, 2] {
            entered_rx = switchy_async::task::spawn_blocking(move || {
                entered_rx
                    .recv_timeout(bmux_test_support::wait::HANG_GUARD)
                    .expect("a save collects");
                entered_rx
            })
            .await
            .unwrap();
            if expected == 1 {
                // The save read 1 already.
                slow.value.store(2, std::sync::atomic::Ordering::SeqCst);
                dirty.mark_dirty();
            }
            release_tx.send(()).unwrap();
        }
        orchestrator.stop_debounce().await.unwrap();
        let saved: bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope =
            serde_json::from_slice(&switchy_fs::sync::read(&path).unwrap()).unwrap();
        assert_eq!(saved.sections[0].bytes, [2]);
        assert!(!dirty.is_dirty());
    }

    /// What the file has is not written again; a change is, and so is a file
    /// that is gone.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unchanged_save_leaves_the_file_as_it_is() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let (registry, counter) = new_registry_with_counter(1);
        let dirty = Arc::new(SnapshotDirtyFlag::new());
        let orchestrator = orchestrator_over(Some(path.clone()), Arc::clone(&dirty), registry);
        orchestrator.restore_if_present().await.unwrap();
        orchestrator.save_now().await.unwrap();
        let value = || envelope_at(&path).sections[0].bytes[0];
        assert_eq!(value(), 1);

        // A write would replace this mark.
        switchy_fs::sync::write(&path, "mark").unwrap();
        dirty.mark_dirty();
        assert_eq!(
            orchestrator.save_now().await.unwrap().as_deref(),
            Some(path.as_path())
        );
        assert!(!dirty.is_dirty(), "the change counts as saved");
        assert_eq!(switchy_fs::sync::read(&path).unwrap(), b"mark");

        *counter.value.lock().unwrap() = 2;
        orchestrator.save_now().await.unwrap();
        assert_eq!(value(), 2);
        switchy_fs::sync::remove_file(&path).unwrap();
        orchestrator.save_now().await.unwrap();
        assert_eq!(value(), 2);

        // One that was put in its place and restored is not what was saved.
        write_sections(&path, &[(TEST_ID.as_str(), &[3, 0, 0, 0])]);
        orchestrator.restore_apply().await.unwrap();
        *counter.value.lock().unwrap() = 2;
        orchestrator.save_now().await.unwrap();
        assert_eq!(value(), 2);
    }

    /// A change after the final save is never saved: the loop ends instead of
    /// finding it due again and again.
    #[switchy_async::test]
    async fn the_debounce_loop_ends_at_a_change_after_the_final_save() {
        bmux_plugin_test::clock_in_milliseconds();
        let tmp = switchy_fs::tempdir().unwrap();
        let dirty = Arc::new(SnapshotDirtyFlag::new());
        let orchestrator = Arc::new(
            orchestrator_over(
                Some(tmp.path().join(DEFAULT_SNAPSHOT_FILENAME)),
                Arc::clone(&dirty),
                Arc::new(RwLock::new(StatefulPluginRegistry::new())),
            )
            .with_debounce_ms(Some(1)),
        );
        orchestrator.restore_if_present().await.unwrap();
        crate::start_debounce(&orchestrator).unwrap();
        orchestrator.finalize().await.unwrap();
        dirty.mark_dirty();
        // Kept, so that nothing but the change ends the loop.
        let debounce = orchestrator.debounce.lock().unwrap().take().unwrap();
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, debounce.task)
            .await
            .expect("the loop ends")
            .unwrap();
        drop(debounce.stop);
    }

    /// A due save that finds writes blocked by a restore saves nothing, and the
    /// loop goes on: the change is saved once the restore ended.
    #[switchy_async::test]
    async fn the_debounce_loop_outlasts_a_restore_that_blocked_its_save() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let dirty = Arc::new(SnapshotDirtyFlag::new());
        let orchestrator = Arc::new(
            orchestrator_over(
                Some(path.clone()),
                Arc::clone(&dirty),
                Arc::new(RwLock::new(StatefulPluginRegistry::new())),
            )
            .with_debounce_ms(Some(1)),
        );
        orchestrator.restore_if_present().await.unwrap();
        // As a restore does: the lock is held, and writes are blocked under it.
        let restoring = orchestrator.finalized.lock().await;
        crate::start_debounce(&orchestrator).unwrap();
        dirty.mark_dirty();
        // The loop finds the change due, and waits for the lock.
        switchy_async::time::sleep(std::time::Duration::from_millis(100)).await;
        orchestrator.block_writes().unwrap();
        drop(restoring);
        switchy_async::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !switchy_fs::exists(&path),
            "saved while writes were blocked"
        );
        orchestrator.allow_writes(None).unwrap();
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            while !switchy_fs::exists(&path) {
                switchy_async::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the change is saved");
        orchestrator.stop_debounce().await.unwrap();
    }

    /// Restores once it is released, as it is told to.
    #[cfg(not(feature = "simulator"))]
    struct Restoring {
        entered: std::sync::mpsc::Sender<()>,
        release: Mutex<std::sync::mpsc::Receiver<bool>>,
    }
    #[cfg(not(feature = "simulator"))]
    impl StatefulPlugin for Restoring {
        fn id(&self) -> PluginEventKind {
            TEST_ID
        }
        fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
            Ok(StatefulPluginSnapshot::new(TEST_ID, 1, vec![7]))
        }
        fn restore_snapshot(&self, _: StatefulPluginSnapshot) -> StatefulPluginResult<()> {
            self.entered.send(()).unwrap();
            if self.release.lock().unwrap().recv().unwrap() {
                return Ok(());
            }
            Err(StatefulPluginError::RestoreFailed {
                plugin: TEST_ID.to_string(),
                details: "simulated restore failure".into(),
            })
        }
    }

    /// What a restore has changed so far is never saved over the file it
    /// restores from. After a failed one, a copy of that file is kept first.
    ///
    /// Not in simulator builds: a participant holds a thread while the test goes on, and there
    /// is one thread for all tasks.
    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_waits_for_a_restore_and_follows_a_copy_after_one_that_failed() {
        for succeeds in [true, false] {
            let tmp = switchy_fs::tempdir().unwrap();
            let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let mut registry = StatefulPluginRegistry::new();
            registry.push(StatefulPluginHandle::new(Restoring {
                entered: entered_tx,
                release: Mutex::new(release_rx),
            }));
            let orchestrator = Arc::new(orchestrator_over(
                Some(path.clone()),
                Arc::new(SnapshotDirtyFlag::new()),
                Arc::new(RwLock::new(registry)),
            ));
            orchestrator.restore_if_present().await.unwrap();
            orchestrator.save_now().await.unwrap();
            let source = switchy_fs::sync::read(&path).unwrap();

            let restoring = Arc::clone(&orchestrator);
            let restore =
                switchy_async::task::spawn(async move { restoring.restore_apply().await });
            switchy_async::task::spawn_blocking(move || {
                entered_rx.recv_timeout(bmux_test_support::wait::HANG_GUARD)
            })
            .await
            .unwrap()
            .unwrap();
            assert!(
                orchestrator.finalized.try_lock().is_err(),
                "a save waits for the restore"
            );
            assert!(
                !orchestrator.writes_allowed().unwrap(),
                "an abandoned restore leaves saves refused"
            );
            assert!(
                orchestrator.status().last_restore_error.is_some(),
                "the status says why nothing is saved"
            );
            release_tx.send(succeeds).unwrap();
            assert_eq!(restore.await.unwrap().is_ok(), succeeds);
            assert_eq!(orchestrator.status().last_restore_error.is_none(), succeeds);
            assert!(orchestrator.writes_allowed().unwrap());
            let kept = files_beside(&path);
            assert_eq!(kept.is_empty(), succeeds, "{kept:?}");
            for kept in kept {
                assert_eq!(envelope_at(&kept), envelope_at_bytes(&source));
            }
            orchestrator.save_now().await.unwrap();

            orchestrator.finalize().await.ok();
            assert!(
                orchestrator.restore_apply().await.is_err(),
                "nothing is restored after the final save"
            );
        }
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_participant_snapshot_does_not_replace_existing_file() {
        struct FailingSnapshotter;

        impl StatefulPlugin for FailingSnapshotter {
            fn id(&self) -> PluginEventKind {
                PluginEventKind::from_static("bmux.test/failing-snapshot")
            }

            fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
                Err(StatefulPluginError::SnapshotFailed {
                    plugin: self.id().to_string(),
                    details: "simulated snapshot failure".into(),
                })
            }
        }

        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let original = b"complete previous snapshot";
        switchy_fs::sync::write(&path, original).unwrap();
        let mut registry = StatefulPluginRegistry::new();
        registry.push(StatefulPluginHandle::new(FailingSnapshotter));
        let orchestrator = orchestrator_over(
            Some(path.clone()),
            Arc::new(SnapshotDirtyFlag::new()),
            Arc::new(RwLock::new(registry)),
        );
        orchestrator.status.lock().unwrap().writes_allowed = true;
        orchestrator.dirty_flag().mark_dirty();

        assert!(orchestrator.save_now().await.is_err());
        assert_eq!(switchy_fs::sync::read(path).unwrap(), original);
        assert!(
            orchestrator.dirty_flag().is_dirty(),
            "the changes are still to be saved"
        );
    }

    /// The orchestrator must tolerate snapshot envelopes that
    /// reference participant ids no plugin has registered (e.g. an
    /// older bmux version wrote a section whose owning plugin has
    /// since been removed, or a user disabled one of the bundled
    /// plugins). A malformed registered section still allows independent
    /// participants to restore; the source is kept in a file of its own, and
    /// saving goes on.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_a_partial_restore_leaves_out_is_kept_and_saving_goes_on() {
        use bmux_snapshot_plugin_api::envelope::{CombinedSnapshotEnvelope, SectionV1};
        use std::io::Write;

        // A participant that always fails to restore, used to
        // exercise the orchestrator's "malformed payload" path
        // without panicking.
        const FAILING_ID: PluginEventKind = PluginEventKind::from_static("bmux.test/failing");
        struct FailingRestorer;
        impl StatefulPlugin for FailingRestorer {
            fn id(&self) -> PluginEventKind {
                FAILING_ID
            }
            fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
                Ok(StatefulPluginSnapshot::new(FAILING_ID, 1, vec![]))
            }
            fn validate_snapshot(
                &self,
                _snapshot: &StatefulPluginSnapshot,
            ) -> StatefulPluginResult<()> {
                Err(bmux_plugin_sdk::StatefulPluginError::RestoreFailed {
                    plugin: FAILING_ID.as_str().to_string(),
                    details: "simulated malformed payload".into(),
                })
            }
            fn restore_snapshot(
                &self,
                _snapshot: StatefulPluginSnapshot,
            ) -> StatefulPluginResult<()> {
                Err(bmux_plugin_sdk::StatefulPluginError::RestoreFailed {
                    plugin: FAILING_ID.as_str().to_string(),
                    details: "simulated malformed payload".into(),
                })
            }
        }

        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let (registry, counter) = new_registry_with_counter(5);
        let dirty = Arc::new(SnapshotDirtyFlag::new());

        // Register FailingRestorer into the shared registry alongside
        // the existing Counter participant.
        registry
            .write()
            .unwrap()
            .push(StatefulPluginHandle::new(FailingRestorer));

        // Construct an envelope by hand with three sections:
        //   1. TEST_ID (known id, valid payload: u32::7 little-endian).
        //   2. "bmux.missing/ghost" (no matching participant registered).
        //   3. FAILING_ID (matching participant but its
        //      `restore_snapshot` returns `Err`).
        let envelope = CombinedSnapshotEnvelope::build(vec![
            SectionV1 {
                id: TEST_ID.as_str().to_string(),
                version: 1,
                bytes: 7u32.to_le_bytes().to_vec(),
            },
            SectionV1 {
                id: "bmux.missing/ghost".to_string(),
                version: 42,
                bytes: b"arbitrary-bytes".to_vec(),
            },
            SectionV1 {
                id: FAILING_ID.as_str().to_string(),
                version: 1,
                bytes: b"anything".to_vec(),
            },
        ])
        .expect("envelope builds");

        // Write the envelope to disk directly (bypass the
        // orchestrator's atomic save so we fully control the file
        // contents).
        let bytes = serde_json::to_vec_pretty(&envelope).expect("encode");
        switchy_fs::sync::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = switchy_fs::sync::File::create(&path).unwrap();
        file.write_all(&bytes).unwrap();
        file.sync_all().unwrap();

        let original: CombinedSnapshotEnvelope = envelope;
        // Restoring it again keeps no second copy.
        for _ in 0..2 {
            switchy_fs::sync::write(&path, &bytes).unwrap();
            let orchestrator = orchestrator_over(
                Some(path.clone()),
                Arc::clone(&dirty),
                Arc::clone(&registry),
            );
            let error = orchestrator
                .restore_if_present()
                .await
                .expect_err("what was not restored is reported")
                .to_string();

            // Independent participants still restore.
            assert_eq!(*counter.value.lock().unwrap(), 7);
            let kept = files_beside(&path);
            assert_eq!(kept.len(), 1, "{kept:?}");
            assert!(
                error.contains(kept[0].to_str().unwrap())
                    && error.contains("simulated malformed payload"),
                "{error}"
            );
            assert_eq!(orchestrator.status().last_restore_error.unwrap(), {
                let prefix = "snapshot orchestrator error: ";
                error.strip_prefix(prefix).unwrap().to_owned()
            });

            // Saving goes on, and the copy stays.
            assert!(dirty.is_dirty());
            orchestrator.save_now().await.unwrap();
            assert_ne!(switchy_fs::sync::read(&path).unwrap(), bytes);
            let copy: CombinedSnapshotEnvelope =
                serde_json::from_slice(&switchy_fs::sync::read(&kept[0]).unwrap()).unwrap();
            assert_eq!(copy, original);
        }
    }

    /// The files kept beside the snapshot file.
    fn files_beside(path: &std::path::Path) -> Vec<std::path::PathBuf> {
        switchy_fs::sync::read_dir_sorted(path.parent().unwrap())
            .unwrap()
            .into_iter()
            .map(|entry| entry.path())
            .filter(|entry| entry != path)
            .collect()
    }

    fn envelope_at_bytes(
        bytes: &[u8],
    ) -> bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope {
        serde_json::from_slice(bytes).unwrap()
    }

    fn envelope_at(
        path: &std::path::Path,
    ) -> bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope {
        envelope_at_bytes(&switchy_fs::sync::read(path).unwrap())
    }

    /// Write a snapshot of `sections` (id, payload) to `path`.
    fn write_sections(path: &std::path::Path, sections: &[(&str, &[u8])]) {
        let sections = sections
            .iter()
            .map(
                |(id, bytes)| bmux_snapshot_plugin_api::envelope::SectionV1 {
                    id: (*id).to_owned(),
                    version: 1,
                    bytes: bytes.to_vec(),
                },
            )
            .collect();
        let envelope =
            bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope::build(sections).unwrap();
        switchy_fs::sync::write(path, serde_json::to_vec_pretty(&envelope).unwrap()).unwrap();
    }

    /// Without the copy, the source file is the only place that has what was
    /// not restored: nothing replaces it, and the status says so.
    ///
    /// Not in simulator builds: simulated files have names of any length.
    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_source_that_cannot_be_kept_is_not_replaced() {
        let tmp = switchy_fs::tempdir().unwrap();
        // A copy's longer name is more than a file name may have.
        let path = tmp.path().join(format!("{}.json", "s".repeat(240)));
        for (sections, reason) in [
            // The participant rejects it.
            (
                vec![(TEST_ID.as_str(), &b"bad"[..])],
                "nothing was restored",
            ),
            // No participant is asked.
            (
                vec![
                    (TEST_ID.as_str(), &[7, 0, 0, 0][..]),
                    (TEST_ID.as_str(), &[7, 0, 0, 0][..]),
                ],
                "duplicate",
            ),
            // No plugin takes it.
            (
                vec![("bmux.missing/ghost", &b"?"[..])],
                "bmux.missing/ghost",
            ),
        ] {
            for live in [true, false] {
                let (registry, _) = new_registry_with_counter(5);
                let orchestrator = orchestrator_over(
                    Some(path.clone()),
                    Arc::new(SnapshotDirtyFlag::new()),
                    registry,
                );
                if live {
                    switchy_fs::sync::remove_file(&path).ok();
                    orchestrator.restore_if_present().await.unwrap();
                }
                write_sections(&path, &sections);
                let source = switchy_fs::sync::read(&path).unwrap();
                let error = if live {
                    orchestrator.restore_apply().await.unwrap_err()
                } else {
                    orchestrator.restore_if_present().await.unwrap_err()
                }
                .to_string();
                assert!(
                    error.contains(NOTHING_IS_SAVED) && (!live || error.contains(reason)),
                    "{error}"
                );
                assert!(!orchestrator.writes_allowed().unwrap());
                for _ in 0..2 {
                    let refused = orchestrator.save_now().await.unwrap_err().to_string();
                    assert_eq!(refused.matches("Keeping a copy").count(), 1, "{refused}");
                }
                let status = orchestrator.status().last_restore_error.unwrap();
                assert!(status.contains(NOTHING_IS_SAVED), "{status}");
                assert!(orchestrator.finalize().await.is_err());
                assert_eq!(switchy_fs::sync::read(&path).unwrap(), source);
                assert_eq!(files_beside(&path), Vec::<std::path::PathBuf>::new());
            }
        }

        // Someone moves the file away: there is nothing left to lose.
        let (registry, _) = new_registry_with_counter(5);
        let orchestrator = orchestrator_over(
            Some(path.clone()),
            Arc::new(SnapshotDirtyFlag::new()),
            registry,
        );
        assert!(orchestrator.restore_if_present().await.is_err());
        switchy_fs::sync::rename(&path, tmp.path().join("moved")).unwrap();
        orchestrator.save_now().await.unwrap();
        assert_eq!(envelope_at(&path).sections[0].bytes, 5u32.to_le_bytes());
        assert_eq!(orchestrator.status().last_restore_error, None);
    }

    /// A directory that cannot be written to, as one on a full disk, is tried
    /// again until it can: for the copy of a file that was not wholly restored,
    /// and after a save that worked. No other change is needed.
    #[cfg(unix)]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn saving_goes_on_once_the_directory_can_be_written_to_again() {
        bmux_plugin_test::clock_in_milliseconds();
        for refused in [true, false] {
            let tmp = switchy_fs::tempdir().unwrap();
            let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
            let rights = |mode| {
                switchy_fs::sync::set_permissions(
                    tmp.path(),
                    switchy_fs::Permissions::from_mode(mode),
                )
                .unwrap();
            };
            let (registry, counter) = new_registry_with_counter(5);
            let dirty = Arc::new(SnapshotDirtyFlag::new());
            let orchestrator = Arc::new(
                orchestrator_over(Some(path.clone()), Arc::clone(&dirty), registry)
                    .with_debounce_ms(Some(1)),
            );
            if refused {
                write_sections(&path, &[(TEST_ID.as_str(), &b"bad"[..])]);
                rights(0o500);
                orchestrator.restore_if_present().await.unwrap_err();
                assert!(!orchestrator.writes_allowed().unwrap());
            } else {
                orchestrator.restore_if_present().await.unwrap();
                orchestrator.save_now().await.unwrap();
                rights(0o500);
            }
            let before = switchy_fs::sync::read(&path).unwrap();
            let mut not_saved = orchestrator.not_saved();
            let mut told = async |wanted: bool| {
                switchy_async::time::timeout(
                    bmux_test_support::wait::HANG_GUARD,
                    not_saved.wait_for(|reason| reason.is_some() == wanted),
                )
                .await
                .expect("people are told, or no longer")
                .unwrap();
            };
            crate::start_debounce(&orchestrator).unwrap();
            *counter.value.lock().unwrap() = 6;
            dirty.mark_dirty();
            told(true).await;
            assert_eq!(switchy_fs::sync::read(&path).unwrap(), before);
            let reason = orchestrator.status().last_restore_error.unwrap();
            assert!(reason.contains("Permission denied"), "{reason}");

            rights(0o700);
            switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
                while switchy_fs::sync::read(&path).unwrap() == before {
                    switchy_async::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("saving goes on");
            told(false).await;
            assert_eq!(orchestrator.status().last_restore_error.is_some(), refused);
            assert_eq!(envelope_at(&path).sections[0].bytes, 6u32.to_le_bytes());
            let kept: Vec<_> = files_beside(&path)
                .iter()
                .map(|file| switchy_fs::sync::read(file).unwrap())
                .collect();
            assert_eq!(kept.len(), usize::from(refused));
            if refused {
                assert_eq!(envelope_at_bytes(&kept[0]), envelope_at_bytes(&before));
            }
            orchestrator.stop_debounce().await.unwrap();
        }
    }

    /// A file that cannot be read blocks saving at startup; the sessions that
    /// run since can be saved once it is out of the way.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn saving_starts_once_the_unreadable_file_is_moved_away() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        switchy_fs::sync::write(&path, b"not a snapshot").unwrap();
        let (registry, _) = new_registry_with_counter(5);
        let orchestrator = orchestrator_over(
            Some(path.clone()),
            Arc::new(SnapshotDirtyFlag::new()),
            registry,
        );
        assert!(orchestrator.restore_if_present().await.is_err());
        let status = orchestrator.status().last_restore_error.unwrap();
        assert!(status.contains("is moved away"), "{status}");
        // Neither a save nor a restore moves or replaces it.
        let refused = orchestrator.save_now().await.unwrap_err().to_string();
        assert!(refused.contains("is moved away"), "{refused}");
        assert!(orchestrator.restore_apply().await.is_err());
        assert_eq!(switchy_fs::sync::read(&path).unwrap(), b"not a snapshot");
        assert_eq!(files_beside(&path), Vec::<std::path::PathBuf>::new());

        switchy_fs::sync::rename(&path, tmp.path().join("moved")).unwrap();
        orchestrator.save_now().await.unwrap();
        assert_eq!(envelope_at(&path).sections[0].bytes, 5u32.to_le_bytes());
        assert_eq!(orchestrator.status().last_restore_error, None);
    }

    /// Restores that never end, as when the server's caller goes away.
    struct Stalls(Handle, switchy_thread::sync::mpsc::Sender<()>);

    impl bmux_plugin::ExtensionInvoker for Stalls {
        fn invoke(
            &self,
            operation: &str,
            payload: Vec<u8>,
        ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>>
        {
            if let Ok(point::Request::Restore { .. }) =
                bmux_plugin_sdk::decode_service_message(&payload)
            {
                self.1.send(()).unwrap();
                return Box::pin(std::future::pending());
            }
            self.0.invoke(operation, payload)
        }
    }

    /// Whoever asked for a restore leaves: it goes on to its end all the same,
    /// and saving after it. One that hangs is given up, and people are told.
    ///
    /// Not in simulator builds: a participant holds a thread while the test goes on, and there
    /// is one thread for all tasks.
    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restore_ends_though_whoever_asked_for_it_leaves() {
        // It restores everything, fails at it after it began, or hangs.
        for (hangs, succeeds) in [(false, true), (false, false), (true, false)] {
            let tmp = switchy_fs::tempdir().unwrap();
            let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel();
            let mut limit = bmux_test_support::wait::HANG_GUARD;
            let orchestrator = Arc::new(if hangs {
                limit = std::time::Duration::from_millis(50);
                let (registry, _) = new_registry_with_counter(5);
                let handle = registry.read().unwrap().0[0].clone();
                let points = Arc::new(bmux_plugin::ExtensionPoints::new());
                points.adopt_owner("bmux.snapshot");
                contribute(
                    &points,
                    "test.stalls",
                    vec![TEST_ID.as_str().to_owned()],
                    Arc::new(Stalls(Handle(handle), entered_tx)),
                );
                BmuxSnapshotOrchestrator::new(Some(path.clone())).with_contributions(Some(
                    bmux_plugin::owned_extensions::OwnedExtensions::local(
                        points,
                        "bmux.snapshot".into(),
                    ),
                ))
            } else {
                let mut registry = StatefulPluginRegistry::new();
                registry.push(StatefulPluginHandle::new(Restoring {
                    entered: entered_tx,
                    release: Mutex::new(released),
                }));
                orchestrator_over(
                    Some(path.clone()),
                    Arc::new(SnapshotDirtyFlag::new()),
                    Arc::new(RwLock::new(registry)),
                )
            });
            orchestrator.restore_if_present().await.unwrap();
            orchestrator.save_now().await.unwrap();

            let restoring = Arc::clone(&orchestrator);
            let (tell, told) = switchy_async::sync::oneshot::channel();
            let asking = switchy_async::task::spawn(async move {
                let changed = async move {
                    let _ = tell.send(());
                };
                restoring.restore_to_the_end(limit, None, changed).await
            });
            switchy_async::task::spawn_blocking(move || {
                entered_rx.recv_timeout(bmux_test_support::wait::HANG_GUARD)
            })
            .await
            .unwrap()
            .unwrap();
            asking.abort();
            // It leaves at once, and does not wait for the restore.
            let left = switchy_async::time::timeout(std::time::Duration::from_secs(10), asking);
            assert!(left.await.expect("it leaves").is_err());
            if !hangs {
                release.send(succeeds).unwrap();
            }
            // Other plugins read again, also what one that failed or hangs changed.
            switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, told)
                .await
                .expect("other plugins do not hear of it")
                .unwrap();
            // Only once the restore is over.
            let lock = switchy_async::time::timeout(
                bmux_test_support::wait::HANG_GUARD,
                orchestrator.finalized.lock(),
            );
            drop(lock.await.expect("saves wait for ever"));
            assert_eq!(orchestrator.writes_allowed().unwrap(), !hangs);
            if hangs {
                switchy_async::time::timeout(
                    bmux_test_support::wait::HANG_GUARD,
                    orchestrator.not_saved().wait_for(Option::is_some),
                )
                .await
                .expect("people are told")
                .unwrap();
            }
            orchestrator.save_now().await.unwrap();
            assert!(orchestrator.writes_allowed().unwrap());
        }
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn after_an_abandoned_restore_only_a_save_that_is_asked_for_replaces_the_file() {
        for asked in [true, false] {
            let tmp = switchy_fs::tempdir().unwrap();
            let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
            let (registry, _) = new_registry_with_counter(5);
            let handle = registry.read().unwrap().0[0].clone();
            let (entered_tx, entered_rx) = switchy_thread::sync::mpsc::channel();
            let points = Arc::new(bmux_plugin::ExtensionPoints::new());
            points.adopt_owner("bmux.snapshot");
            contribute(
                &points,
                "test.stalls",
                vec![TEST_ID.as_str().to_owned()],
                Arc::new(Stalls(Handle(handle), entered_tx)),
            );
            let orchestrator = Arc::new(
                BmuxSnapshotOrchestrator::new(Some(path.clone())).with_contributions(Some(
                    bmux_plugin::owned_extensions::OwnedExtensions::local(
                        points,
                        "bmux.snapshot".into(),
                    ),
                )),
            );
            orchestrator.restore_if_present().await.unwrap();
            write_sections(&path, &[(TEST_ID.as_str(), &[7, 0, 0, 0])]);
            let source = envelope_at(&path);

            let restoring = Arc::clone(&orchestrator);
            let restore =
                switchy_async::task::spawn(async move { restoring.restore_apply().await });
            switchy_async::task::spawn_blocking(move || {
                entered_rx.recv_timeout(bmux_test_support::wait::HANG_GUARD)
            })
            .await
            .unwrap()
            .unwrap();
            // The debounce loop saw that saving was allowed and waits for the lock.
            let waiting = Arc::clone(&orchestrator);
            let due = switchy_async::task::spawn(async move { waiting.save_due().await });
            restore.abort();
            assert!(restore.await.is_err());
            assert_eq!(due.await.unwrap().unwrap(), None);
            assert_eq!(files_beside(&path), [] as [std::path::PathBuf; 0]);
            assert!(!orchestrator.writes_allowed().unwrap());
            assert_eq!(envelope_at(&path), source);

            if !asked {
                // The next start restores all of it.
                assert_eq!(orchestrator.finalize().await.unwrap(), None);
                assert_eq!(envelope_at(&path), source);
                continue;
            }
            orchestrator.save_now().await.unwrap();
            let kept = files_beside(&path);
            assert_eq!(kept.len(), 1, "{kept:?}");
            assert_eq!(envelope_at(&kept[0]), source);
            assert_eq!(envelope_at(&path).sections[0].bytes, 5u32.to_le_bytes());
            let status = orchestrator.status().last_restore_error.unwrap();
            assert!(
                status.contains(UNFINISHED) && status.contains(kept[0].to_str().unwrap()),
                "{status}"
            );
        }
    }

    /// The next save has no section for a plugin that is not loaded, so a copy
    /// keeps it; the restore did not fail.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sections_without_their_plugin_are_kept() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        write_sections(
            &path,
            &[
                (TEST_ID.as_str(), &[7, 0, 0, 0]),
                ("bmux.missing/ghost", b"?"),
            ],
        );
        let source = envelope_at(&path);
        let (registry, counter) = new_registry_with_counter(5);
        let orchestrator = orchestrator_over(
            Some(path.clone()),
            Arc::new(SnapshotDirtyFlag::new()),
            registry,
        );
        let summary = orchestrator.restore_if_present().await.unwrap().unwrap();
        assert_eq!((summary.restored_plugins, summary.failed_plugins), (1, 0));
        assert_eq!(*counter.value.lock().unwrap(), 7);
        assert_eq!(orchestrator.status().last_restore_error, None);
        let kept = files_beside(&path);
        assert_eq!(kept.len(), 1, "{kept:?}");
        orchestrator.save_now().await.unwrap();
        assert_eq!(envelope_at(&path).sections.len(), 1);
        assert_eq!(envelope_at(&kept[0]), source);
    }

    /// A snapshot of sessions `ids`, told from others by `value`.
    fn sessions_source(
        ids: &[u128],
        value: u8,
    ) -> bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope {
        use bmux_session_models::{Session, SessionId};
        let records: Vec<_> = ids
            .iter()
            .map(|id| Session::with_id(SessionId(switchy_uuid::Uuid::from_u128(*id)), None))
            .collect();
        let section = |id: &str, bytes| bmux_snapshot_plugin_api::envelope::SectionV1 {
            id: id.to_owned(),
            version: 1,
            bytes,
        };
        bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope::build(vec![
            section(
                sections::SESSIONS_SECTION_ID,
                serde_json::to_vec(&records).unwrap(),
            ),
            section("test/value", vec![value]),
        ])
        .unwrap()
    }

    /// An orchestrator at `path` of a server where `sessions` run.
    fn orchestrator_of(
        path: &std::path::Path,
        sessions: &Arc<Mutex<FakeSessions>>,
    ) -> BmuxSnapshotOrchestrator {
        orchestrator_without(path, sessions, None)
    }

    /// As [`orchestrator_of`], with the plugin of section `missing` not loaded.
    fn orchestrator_without(
        path: &std::path::Path,
        sessions: &Arc<Mutex<FakeSessions>>,
        missing: Option<&str>,
    ) -> BmuxSnapshotOrchestrator {
        let mut registry = StatefulPluginRegistry::new();
        for id in [
            sections::PANE_RUNTIME_SECTION_ID,
            sections::SESSIONS_SECTION_ID,
            sections::CONTEXTS_SECTION_ID,
        ]
        .into_iter()
        .filter(|id| Some(*id) != missing)
        {
            registry.push(StatefulPluginHandle::new(FakeSection(
                id,
                Arc::clone(sessions),
            )));
        }
        orchestrator_over(
            Some(path.to_owned()),
            Arc::new(SnapshotDirtyFlag::new()),
            Arc::new(RwLock::new(registry)),
        )
    }

    fn running(ids: &[u128]) -> Arc<Mutex<FakeSessions>> {
        let ids: Vec<_> = ids
            .iter()
            .map(|id| switchy_uuid::Uuid::from_u128(*id))
            .collect();
        Arc::new(Mutex::new(FakeSessions {
            recorded: ids.clone(),
            panes: ids,
            ..FakeSessions::default()
        }))
    }

    /// Copies whose sessions all run are limited; one with a session nobody
    /// has back is not, however many come after it.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_copies_without_lost_sessions_are_limited() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let other = tmp.path().join("bmux-other.leftover-1.json");
        switchy_fs::sync::write(&other, b"another snapshot's").unwrap();
        let orchestrator = orchestrator_of(&path, &running(&[1, 2]));
        // Each kept in a millisecond of its own, as their names tell.
        let keep = async |source| {
            bmux_plugin_sdk::rt::time::sleep(std::time::Duration::from_millis(3)).await;
            orchestrator.keep_source(source).await.unwrap()
        };
        let lost = keep(sessions_source(&[1, 3], 0)).await;
        let mut copies = Vec::new();
        for value in 0..10 {
            let copy = keep(sessions_source(&[1], value)).await;
            // The time of a file says nothing: one that was moved keeps its own. A simulated
            // file's cannot be set.
            #[cfg(not(feature = "simulator"))]
            std::fs::File::options()
                .write(true)
                .open(&copy)
                .unwrap()
                .set_modified(
                    std::time::UNIX_EPOCH + std::time::Duration::from_secs(1000 - u64::from(value)),
                )
                .unwrap();
            if value == 2 {
                orchestrator.status.lock().unwrap().kept = Some(copy.clone());
            }
            copies.push(copy);
        }
        let exist = |copies: &[std::path::PathBuf]| -> Vec<usize> {
            (0..copies.len())
                .filter(|at| switchy_fs::exists(&copies[*at]))
                .collect()
        };
        assert_eq!(exist(&copies), [2, 5, 6, 7, 8, 9]);
        // The same contents again are the newest now, and there once.
        copies.push(keep(sessions_source(&[1], 5)).await);
        assert_eq!(exist(&copies), [2, 6, 7, 8, 9, 10]);
        copies.push(keep(sessions_source(&[2], 0)).await);
        assert_eq!(exist(&copies), [2, 7, 8, 9, 10, 11]);

        for value in 1..10 {
            assert!(switchy_fs::exists(
                &keep(sessions_source(&[3], value)).await
            ));
        }
        let unrestored = files_beside(&path)
            .iter()
            .filter(|file| file.to_str().unwrap().contains(".unrestored-"))
            .count();
        assert_eq!(unrestored, 10);
        assert!(switchy_fs::exists(&lost) && switchy_fs::exists(&other));
    }

    /// A restore that ended early leaves records without panes, and the next
    /// save leaves those sessions out: the copy is the only place that has them.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_without_panes_or_that_is_not_known_to_run_is_not_recovered() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let source = sessions_source(&[1, 2], 0);
        let label = |kept: &std::path::Path| kept.to_str().unwrap().contains(".unrestored-");

        let sessions = running(&[1, 2]);
        sessions.lock().unwrap().panes.pop();
        let orchestrator = orchestrator_of(&path, &sessions);
        assert!(label(
            &orchestrator.keep_source(source.clone()).await.unwrap()
        ));

        // Neither the pane runtime nor the sessions plugin is there to be asked.
        for missing in [
            sections::PANE_RUNTIME_SECTION_ID,
            sections::SESSIONS_SECTION_ID,
        ] {
            let orchestrator = orchestrator_without(&path, &running(&[1, 2]), Some(missing));
            let kept = orchestrator.keep_source(source.clone()).await.unwrap();
            assert!(label(&kept), "{missing}");
        }

        let orchestrator = orchestrator_of(&path, &running(&[1, 2]));
        assert!(!label(&orchestrator.keep_source(source).await.unwrap()));
    }

    /// The file could not be read when the server started, for want of a
    /// permission say, and can be when it stops: the next start restores it.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_that_was_never_restored_survives_the_final_save() {
        let saved = serde_json::to_vec(&sessions_source(&[3], 0)).unwrap();
        for (ids, at_the_end) in [
            (&[1][..], Some(&saved[..])),
            (&[][..], Some(&saved[..])),
            // It still cannot be read.
            (&[1][..], Some(&b"?"[..])),
            // Someone took it away: there is nothing to keep.
            (&[1][..], None),
        ] {
            let tmp = switchy_fs::tempdir().unwrap();
            let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
            switchy_fs::sync::write(&path, b"?").unwrap();
            let orchestrator = orchestrator_of(&path, &running(ids));
            assert!(orchestrator.restore_if_present().await.is_err());
            match at_the_end {
                Some(bytes) => switchy_fs::sync::write(&path, bytes).unwrap(),
                None => switchy_fs::sync::remove_file(&path).unwrap(),
            }
            let written = orchestrator.finalize().await.unwrap();
            let beside = files_beside(&path);
            let Some(bytes) = at_the_end else {
                assert_eq!((written.as_ref(), beside.len()), (Some(&path), 0));
                assert!(switchy_fs::exists(&path));
                continue;
            };
            assert_eq!(switchy_fs::sync::read(&path).unwrap(), bytes);
            assert_eq!(beside.len(), ids.len(), "{beside:?}");
            assert_eq!(written, beside.first().cloned());
            if let Some(beside) = &written {
                assert!(beside.to_str().unwrap().contains(".running-"));
                assert_eq!(
                    sections::all_sessions(&envelope_at(beside).sections).unwrap(),
                    ids.iter()
                        .map(|id| switchy_uuid::Uuid::from_u128(*id))
                        .collect()
                );
            }
        }
    }

    /// Nor does it have to wait for the next start: a restore that is asked
    /// for takes it, and saving goes on.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_that_can_be_read_again_is_restored_into_the_running_server() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        switchy_fs::sync::write(&path, b"?").unwrap();
        let orchestrator = orchestrator_of(&path, &running(&[1]));
        assert!(orchestrator.restore_if_present().await.is_err());
        assert!(orchestrator.restore_apply().await.is_err());
        assert_eq!(switchy_fs::sync::read(&path).unwrap(), b"?");
        let mut source = sessions_source(&[3], 0);
        source.sections.pop();
        let source =
            bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope::build(source.sections)
                .unwrap();
        switchy_fs::sync::write(&path, serde_json::to_vec(&source).unwrap()).unwrap();
        let restored = orchestrator.restore_apply().await.unwrap();
        assert_eq!(restored.summary.failed_plugins, 0);
        // The fake participants bring nothing back.
        assert_eq!(
            restored.changes,
            Some(super::LiveChanges {
                brought_back: Vec::new(),
                left: vec![format!("session {}", switchy_uuid::Uuid::from_u128(1))],
            })
        );
        assert!(orchestrator.writes_allowed().unwrap());
    }

    /// The person may close one while the restore goes on: it is not there any
    /// more, so it was not left as it was.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_closed_during_a_restore_is_not_listed_as_left() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let sessions = running(&[1, 2]);
        let orchestrator = orchestrator_of(&path, &sessions);
        orchestrator.restore_if_present().await.unwrap();
        orchestrator.save_now().await.unwrap();
        sessions.lock().unwrap().closes = Some(switchy_uuid::Uuid::from_u128(2));
        let restored = orchestrator.restore_apply().await.unwrap();
        assert_eq!(
            restored.changes,
            Some(super::LiveChanges {
                brought_back: Vec::new(),
                left: vec![format!("session {}", switchy_uuid::Uuid::from_u128(1))],
            })
        );
    }

    /// Someone who asks for a save gets one; what it replaces is in a copy.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_that_is_asked_for_replaces_a_file_that_was_never_restored() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        switchy_fs::sync::write(&path, b"?").unwrap();
        let orchestrator = orchestrator_of(&path, &running(&[1]));
        assert!(orchestrator.restore_if_present().await.is_err());
        let source = sessions_source(&[3], 0);
        switchy_fs::sync::write(&path, serde_json::to_vec(&source).unwrap()).unwrap();
        orchestrator.save_now().await.unwrap();
        let kept = files_beside(&path);
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(envelope_at(&kept[0]), source);
        let status = orchestrator.status().last_restore_error.unwrap();
        assert!(status.contains(kept[0].to_str().unwrap()), "{status}");
        orchestrator.finalize().await.unwrap();
        assert_eq!(files_beside(&path), kept);
    }

    /// What another build's server saved joins what runs here, and stays saved there.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_adopted_layout_joins_what_runs_and_stays_saved() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let catalog = |target: &str| {
            crate::managed_catalog::ManagedCatalog::new(
                &path,
                target.repeat(64),
                &format!(r#"{{"build":"{target}"}}"#),
            )
            .unwrap()
        };
        let theirs = sessions_source(&[2, 3], 0);
        catalog("b").save(&theirs).unwrap();
        let orchestrator =
            orchestrator_of(&path, &running(&[1])).with_managed_catalog(Some(catalog("a")));
        orchestrator.restore_if_present().await.unwrap();
        assert!(orchestrator.apply_live(Some("c".repeat(64))).await.is_err());
        // Nothing for other plugins to read again yet.
        assert!(
            !orchestrator
                .restoring_began
                .load(std::sync::atomic::Ordering::SeqCst)
        );
        let restored = orchestrator.apply_live(Some("b".repeat(64))).await.unwrap();
        assert!(
            orchestrator
                .restoring_began
                .load(std::sync::atomic::Ordering::SeqCst)
        );
        // The sessions' section; the fake plugin that gets it starts nothing.
        assert_eq!(restored.summary.restored_plugins, 1);
        let left = format!("session {}", switchy_uuid::Uuid::from_u128(1));
        assert_eq!(restored.changes.unwrap().left, vec![left]);
        assert_eq!(catalog("b").load().unwrap().unwrap(), theirs);
        // It is saved as this server's now, too.
        orchestrator.save_now().await.unwrap();
        assert!(catalog("a").load().unwrap().is_some());
    }

    /// The targets' layouts are in one file, so a copy is an entry of it, and
    /// neither putting it back nor a restore touches the others.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_managed_copy_holds_this_target_and_can_be_put_back() {
        let tmp = switchy_fs::tempdir().unwrap();
        let catalog = |target: &str| {
            crate::managed_catalog::ManagedCatalog::new(
                &tmp.path().join("legacy.json"),
                target.repeat(64),
                r#"{"kind":"test"}"#,
            )
            .unwrap()
        };
        let source = |bytes: &[u8]| {
            bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope::build(vec![
                bmux_snapshot_plugin_api::envelope::SectionV1 {
                    id: TEST_ID.as_str().into(),
                    version: 1,
                    bytes: bytes.to_vec(),
                },
            ])
            .unwrap()
        };
        let (ours, theirs) = (source(b"bad"), source(b"theirs"));
        catalog("a").save(&ours).unwrap();
        catalog("b").save(&theirs).unwrap();
        let (registry, _) = new_registry_with_counter(5);
        let orchestrator = orchestrator_over(None, Arc::new(SnapshotDirtyFlag::new()), registry)
            .with_managed_catalog(Some(catalog("a")));
        let error = orchestrator
            .restore_if_present()
            .await
            .unwrap_err()
            .to_string();
        let kept = orchestrator.status.lock().unwrap().kept.clone().unwrap();
        assert!(error.contains(kept.to_str().unwrap()), "{error}");
        orchestrator.save_now().await.unwrap();
        assert_ne!(catalog("a").load().unwrap().unwrap(), ours);
        assert_eq!(catalog("b").load().unwrap().unwrap(), theirs);

        // Put back as the README says: this target's entry from the copy, the
        // others as they are.
        let read = |path: &std::path::Path| -> serde_json::Value {
            serde_json::from_slice(&switchy_fs::sync::read(path).unwrap()).unwrap()
        };
        let copy = read(&kept);
        assert_eq!(copy["targets"].as_object().unwrap().len(), 1);
        let mut whole = read(catalog("a").path());
        let target = "a".repeat(64);
        whole["targets"][&target] = copy["targets"][&target].clone();
        switchy_fs::sync::write(catalog("a").path(), serde_json::to_vec(&whole).unwrap()).unwrap();
        assert_eq!(catalog("a").load().unwrap().unwrap(), ours);
        assert_eq!(catalog("b").load().unwrap().unwrap(), theirs);

        // One that cannot be read holds the other targets' layouts too.
        switchy_fs::sync::write(catalog("a").path(), b"not a catalog").unwrap();
        let error = orchestrator.restore_apply().await.unwrap_err().to_string();
        assert!(error.contains("other targets"), "{error}");
        assert!(!orchestrator.writes_allowed().unwrap());
        // Nor does the final save touch it; no session runs that it could save.
        assert_eq!(orchestrator.finalize().await.unwrap(), None);
        assert_eq!(
            switchy_fs::sync::read(catalog("a").path()).unwrap(),
            b"not a catalog"
        );
    }

    /// The session records, panes and contexts of a fake server, captured by
    /// three participants in the order a server asks them.
    #[derive(Default)]
    struct FakeSessions {
        recorded: Vec<switchy_uuid::Uuid>,
        panes: Vec<switchy_uuid::Uuid>,
        /// Each bound to a context of the same id.
        tabs: Vec<switchy_uuid::Uuid>,
        /// Ends once its panes were captured.
        ending: Option<switchy_uuid::Uuid>,
        /// Ends once a restore has begun.
        closes: Option<switchy_uuid::Uuid>,
    }

    struct FakeSection(&'static str, Arc<Mutex<FakeSessions>>);

    impl StatefulPlugin for FakeSection {
        fn id(&self) -> PluginEventKind {
            PluginEventKind::from_static(self.0)
        }

        fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
            use bmux_session_models::{Session, SessionId};
            let mut held = self.1.lock().unwrap();
            let bytes = if self.0 == sections::PANE_RUNTIME_SECTION_ID {
                let entries: Vec<_> = held
                    .panes
                    .iter()
                    .map(|id| serde_json::json!({ "session_id": id, "panes": [] }))
                    .collect();
                if let Some(ending) = held.ending.take() {
                    held.panes.retain(|id| *id != ending);
                    held.recorded.retain(|id| *id != ending);
                }
                serde_json::to_vec(&serde_json::json!({ "sessions": entries }))
            } else if self.0 == sections::CONTEXTS_SECTION_ID {
                let bound: BTreeMap<_, _> = held.tabs.iter().map(|id| (*id, *id)).collect();
                serde_json::to_vec(&serde_json::json!({
                    "contexts": {},
                    "session_by_context": bound,
                    "selected_by_client": {},
                    "mru_contexts": [],
                }))
            } else {
                let records: Vec<_> = held
                    .recorded
                    .iter()
                    .map(|id| Session::with_id(SessionId(*id), None))
                    .collect();
                serde_json::to_vec(&records)
            };
            drop(held);
            Ok(StatefulPluginSnapshot::new(self.id(), 1, bytes.unwrap()))
        }

        fn restore_snapshot(&self, _: StatefulPluginSnapshot) -> StatefulPluginResult<()> {
            let mut held = self.1.lock().unwrap();
            if let Some(closed) = held.closes.take() {
                held.panes.retain(|id| *id != closed);
                held.recorded.retain(|id| *id != closed);
            }
            drop(held);
            Ok(())
        }
    }

    /// Save `sessions`; the saved sessions, and those with panes.
    async fn saved_of(
        sessions: &Arc<Mutex<FakeSessions>>,
        dirty: &Arc<SnapshotDirtyFlag>,
    ) -> (Vec<switchy_uuid::Uuid>, bool) {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let mut registry = StatefulPluginRegistry::new();
        for id in [
            sections::PANE_RUNTIME_SECTION_ID,
            sections::SESSIONS_SECTION_ID,
            sections::CONTEXTS_SECTION_ID,
        ] {
            registry.push(StatefulPluginHandle::new(FakeSection(
                id,
                Arc::clone(sessions),
            )));
        }
        let orchestrator = orchestrator_over(
            Some(path.clone()),
            Arc::clone(dirty),
            Arc::new(RwLock::new(registry)),
        );
        orchestrator.restore_if_present().await.unwrap();
        orchestrator.save_now().await.unwrap();
        let first = dirty.is_dirty();
        orchestrator.save_now().await.unwrap();
        assert!(
            !dirty.is_dirty(),
            "a session that stays torn is not saved forever"
        );
        let saved: bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope =
            serde_json::from_slice(&switchy_fs::sync::read(&path).unwrap()).unwrap();
        saved.validate().unwrap();
        assert!(sections::Torn::between(&saved.sections).is_empty());
        let ids = sections::saved_sessions(&saved.sections)
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        (ids, first)
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_that_ends_during_collection_is_in_no_section() {
        let id = switchy_uuid::Uuid::from_u128;
        let dirty = Arc::new(SnapshotDirtyFlag::new());
        // Its panes were captured, and then it was gone.
        let sessions = Arc::new(Mutex::new(FakeSessions {
            recorded: vec![id(1), id(2)],
            panes: vec![id(1), id(2)],
            tabs: vec![id(1)],
            ending: Some(id(2)),
            closes: None,
        }));
        assert_eq!(saved_of(&sessions, &dirty).await, (vec![id(1)], false));
        // Its record is still there while its programs end (or it starts):
        // it is left out, and saved again in case it was starting. So is the
        // tab of a session that is in neither.
        *sessions.lock().unwrap() = FakeSessions {
            recorded: vec![id(1), id(2)],
            panes: vec![id(1)],
            tabs: vec![id(1), id(3)],
            ending: None,
            closes: None,
        };
        assert_eq!(saved_of(&sessions, &dirty).await, (vec![id(1)], true));
    }

    /// A participant contributed by another plugin, through the snapshot
    /// plugin's own participant point: it holds one counter.
    struct Contributed(Arc<Mutex<u32>>);
    impl bmux_plugin::ExtensionInvoker for Contributed {
        fn invoke(
            &self,
            _: &str,
            payload: Vec<u8>,
        ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>>
        {
            use bmux_snapshot_plugin_api::extension_points::participant_v1::Request;
            use bmux_snapshot_plugin_api::snapshot_participant_types_v1::ParticipantSnapshot;
            let request: Request = bmux_plugin_sdk::decode_service_message(&payload).unwrap();
            let value = Arc::clone(&self.0);
            let reply = match request {
                Request::RestoreDependencies { .. } => {
                    bmux_plugin_sdk::encode_service_message(&Vec::<String>::new())
                }
                Request::Snapshot { participant_id } => {
                    bmux_plugin_sdk::encode_service_message(&ParticipantSnapshot {
                        participant_id,
                        schema_version: 1,
                        payload: value.lock().unwrap().to_le_bytes().to_vec(),
                    })
                }
                Request::Validate { .. } | Request::Quiesce { .. } => {
                    bmux_plugin_sdk::encode_service_message(&())
                }
                Request::Restore { snapshot } => {
                    *value.lock().unwrap() =
                        u32::from_le_bytes(snapshot.payload.as_slice().try_into().unwrap());
                    bmux_plugin_sdk::encode_service_message(&())
                }
            };
            Box::pin(async move { reply })
        }
    }

    /// `registry`'s participants plus one other plugin's counter.
    fn contributed_port(
        registry: &Arc<RwLock<StatefulPluginRegistry>>,
        value: &Arc<Mutex<u32>>,
    ) -> bmux_plugin::owned_extensions::OwnedExtensions {
        let points = points_of(registry);
        contribute(
            &points,
            "test.contributor",
            vec!["test.contributed/state".into()],
            Arc::new(Contributed(Arc::clone(value))),
        );
        bmux_plugin::owned_extensions::OwnedExtensions::local(points, "bmux.snapshot".into())
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn contributed_participants_save_and_restore_beside_registered_ones() {
        let tmp = switchy_fs::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let contributed = Arc::new(Mutex::new(41));
        let (registry, counter) = new_registry_with_counter(7);
        let orchestrator = BmuxSnapshotOrchestrator::new(Some(path.clone()))
            .with_contributions(Some(contributed_port(&registry, &contributed)));
        orchestrator.restore_if_present().await.unwrap();
        orchestrator.save_now().await.unwrap();
        let saved: bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope =
            serde_json::from_slice(&switchy_fs::sync::read(&path).unwrap()).unwrap();
        assert_eq!(
            saved
                .sections
                .iter()
                .map(|section| section.id.as_str())
                .collect::<Vec<_>>(),
            ["test.contributed/state", TEST_ID.as_str()]
        );

        *contributed.lock().unwrap() = 0;
        *counter.value.lock().unwrap() = 0;
        let restarted = BmuxSnapshotOrchestrator::new(Some(path))
            .with_contributions(Some(contributed_port(&registry, &contributed)));
        let summary = restarted.restore_if_present().await.unwrap().unwrap();
        assert_eq!((summary.restored_plugins, summary.failed_plugins), (2, 0));
        assert_eq!(*contributed.lock().unwrap(), 41);
        assert_eq!(*counter.value.lock().unwrap(), 7);
        let report = restarted.dry_run().await.unwrap();
        assert!(
            report.message.starts_with("2 sections, 2 registered"),
            "{}",
            report.message
        );
    }
}
