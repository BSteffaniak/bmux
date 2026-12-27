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
    writes_allowed: bool,
    restore_started: bool,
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

/// The orchestrator. Holds:
///
/// - `path`: snapshot file path (or `None` when persistence is disabled).
/// - `dirty_flag`: dirty marks from participants, flushed by the debounce.
/// - `contributions`: the port to this plugin's own participant point.
/// - `status`: interior-mutable status record.
pub struct BmuxSnapshotOrchestrator {
    path: Option<PathBuf>,
    dirty_flag: Arc<SnapshotDirtyFlag>,
    contributions: Option<OwnedExtensions>,
    managed_catalog: Option<Arc<crate::managed_catalog::ManagedCatalog>>,
    status: Mutex<Status>,
    /// Whether the directory saved to was made durable by this instance.
    durable_directory: Arc<AtomicBool>,
    // Serializes collection and replacement, not just file IO. Once finalized,
    // no writer may observe host teardown state or reopen persistence.
    finalized: switchy_async::sync::Mutex<bool>,
    debounce: Mutex<Option<Debounce>>,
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
            durable_directory: Arc::new(AtomicBool::new(false)),
            finalized: switchy_async::sync::Mutex::new(false),
            debounce: Mutex::new(None),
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
        saved
    }

    // Caller holds the lifecycle lock across collection and atomic replacement.
    async fn save_locked(&self) -> SnapshotOrchestratorResult<Option<PathBuf>> {
        let Some(path) = self.path.clone() else {
            return Ok(None);
        };
        if !self.writes_allowed()? {
            return Err(SnapshotOrchestratorError::Other(
                "snapshot writes are blocked until startup restore completes successfully".into(),
            ));
        }
        // Before collecting: a change made from here on is marked anew, as this
        // save may miss it. Returning early puts the marks back.
        let collecting = self.dirty_flag.take();
        let sections = self.collect_sections().await?;
        let envelope = CombinedSnapshotEnvelope::build(sections)?;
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
        if let Ok(mut status) = self.status.lock() {
            status.last_write_epoch_ms = Some(epoch_millis_now());
        }
        collecting.done();
        Ok(Some(path))
    }

    pub(crate) fn writes_allowed(&self) -> SnapshotOrchestratorResult<bool> {
        self.status
            .lock()
            .map(|status| status.writes_allowed)
            .map_err(|_| SnapshotOrchestratorError::Other("snapshot status lock poisoned".into()))
    }

    fn begin_restore(&self) -> SnapshotOrchestratorResult<()> {
        let mut status = self.status.lock().map_err(|_| {
            SnapshotOrchestratorError::Other("snapshot status lock poisoned".into())
        })?;
        if status.restore_started {
            return Err(SnapshotOrchestratorError::Other(
                "snapshot restore has already been attempted for this server instance".into(),
            ));
        }
        status.restore_started = true;
        status.writes_allowed = false;
        Ok(())
    }

    /// Refuse saves until [`Self::record_restore_result`] records a success, and
    /// say so in the status: a restore that is abandoned records no result.
    fn block_writes(&self) -> SnapshotOrchestratorResult<()> {
        self.status
            .lock()
            .map(|mut status| {
                status.writes_allowed = false;
                status.last_restore_error =
                    Some("a restore did not finish; nothing is saved until one succeeds".into());
            })
            .map_err(|_| SnapshotOrchestratorError::Other("snapshot status lock poisoned".into()))
    }

    fn record_restore_result(&self, summary: RestoreSummary) -> SnapshotOrchestratorResult<()> {
        let mut status = self.status.lock().map_err(|_| {
            SnapshotOrchestratorError::Other("snapshot status lock poisoned".into())
        })?;
        status.last_restore_epoch_ms = Some(epoch_millis_now());
        if summary.failed_plugins == 0 {
            status.last_restore_error = None;
            status.writes_allowed = true;
            return Ok(());
        }
        status.last_restore_error = Some(format!(
            "{} snapshot participant(s) failed to restore; writes remain blocked to preserve the source snapshot",
            summary.failed_plugins
        ));
        Err(SnapshotOrchestratorError::Other(
            status
                .last_restore_error
                .clone()
                .expect("partial restore records an error"),
        ))
    }

    fn record_restore_error(&self, error: &SnapshotOrchestratorError) {
        if let Ok(mut status) = self.status.lock() {
            status.last_restore_error = Some(error.to_string());
            status.writes_allowed = false;
        }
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
        envelope: CombinedSnapshotEnvelope,
    ) -> SnapshotOrchestratorResult<RestoreSummary> {
        let participants = self.participants().await?;
        let section_count = envelope.sections.len();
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
        let restore_order = restore_order(&dependencies)?;
        let mut restored_ids = BTreeSet::new();
        let mut restored = 0usize;
        let mut failed = 0usize;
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
                failed += 1;
                warn!(participant = %id, %dependency, "snapshot participant dependency unavailable; restore skipped");
                continue;
            }
            match participant.restore(section).await {
                Ok(()) => {
                    restored += 1;
                    restored_ids.insert(id);
                }
                Err(err) => {
                    failed += 1;
                    warn!("stateful plugin restore failed for '{id}': {err}");
                }
            }
        }
        for id in sections.keys() {
            warn!("snapshot envelope has section '{id}' with no matching participant — skipped");
        }
        Ok(RestoreSummary {
            restored_plugins: restored,
            failed_plugins: failed,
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
    /// File-level failures, or participant failures; either keeps writes
    /// blocked so partial state cannot replace the source snapshot.
    pub async fn restore_if_present(&self) -> SnapshotOrchestratorResult<Option<RestoreSummary>> {
        if self.path.is_none() {
            return Ok(None);
        }
        self.begin_restore()?;
        let envelope = match self.read_envelope().await {
            Ok(Some(envelope)) => envelope,
            Ok(None) => {
                self.status
                    .lock()
                    .map_err(|_| {
                        SnapshotOrchestratorError::Other("snapshot status lock poisoned".into())
                    })?
                    .writes_allowed = true;
                return Ok(None);
            }
            Err(error) => {
                self.record_restore_error(&error);
                return Err(error);
            }
        };
        let summary = match self.apply_envelope(envelope).await {
            Ok(summary) => summary,
            Err(error) => {
                self.record_restore_error(&error);
                return Err(error);
            }
        };
        self.record_restore_result(summary)?;
        Ok(Some(summary))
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
                let participants = self.participants().await?;
                let mut validated = 0usize;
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

    /// Apply the saved snapshot as a replace of each participant's state.
    ///
    /// No save runs meanwhile: it would replace the file with a state that is
    /// partly the restored one. None runs after a restore that failed or was
    /// abandoned either.
    ///
    /// # Errors
    /// As [`Self::restore_if_present`]; persistence disabled is an error, and
    /// so is a final save that was already made.
    pub async fn restore_apply(&self) -> SnapshotOrchestratorResult<RestoreSummary> {
        if self.path.is_none() {
            return Err(SnapshotOrchestratorError::Disabled);
        }
        let finalized = self.finalized.lock().await;
        if *finalized {
            return Err(SnapshotOrchestratorError::Other(
                "the final snapshot is saved; nothing is restored any more".into(),
            ));
        }
        let restored = self.restore_locked().await;
        drop(finalized);
        restored
    }

    // Caller holds the lifecycle lock until every participant has restored.
    async fn restore_locked(&self) -> SnapshotOrchestratorResult<RestoreSummary> {
        // Restoration replaces each participant's state rather than merging it.
        let envelope = match self.read_envelope().await {
            Ok(Some(envelope)) => envelope,
            Ok(None) => return Ok(RestoreSummary::default()),
            Err(error) => {
                self.record_restore_error(&error);
                return Err(error);
            }
        };
        self.block_writes()?;
        let summary = match self.apply_envelope(envelope).await {
            Ok(summary) => summary,
            Err(error) => {
                self.record_restore_error(&error);
                return Err(error);
            }
        };
        self.record_restore_result(summary)?;
        Ok(summary)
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
        let saved = self.save_locked().await;
        drop(finalized);
        saved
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
                s.last_restore_error.clone(),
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

fn write_envelope_atomic(
    path: &Path,
    envelope: &CombinedSnapshotEnvelope,
) -> SnapshotOrchestratorResult<()> {
    let bytes = serde_json::to_vec_pretty(envelope)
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
    use super::{BmuxSnapshotOrchestrator, DEFAULT_SNAPSHOT_FILENAME};
    use bmux_plugin_sdk::{
        PluginEventKind, StatefulPlugin, StatefulPluginError, StatefulPluginHandle,
        StatefulPluginResult, StatefulPluginSnapshot,
    };
    use bmux_snapshot_plugin_api::extension_points::participant_v1 as point;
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
        let temp = switchy_fs::standard::temp_dir::tempdir().unwrap();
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
        let summary = orchestrator.apply_envelope(envelope).await.unwrap();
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
        let summary = orchestrator.apply_envelope(envelope).await.unwrap();
        assert_eq!(summary.restored_plugins, 2);
        assert_eq!(summary.failed_plugins, 0);
        assert_eq!(
            *restored.lock().unwrap(),
            vec![session_id.to_string(), pane_id.to_string()]
        );
    }

    /// A dependency counts when there is something of it to restore first. A
    /// restore that fails refuses every save of this server and, as the file
    /// stays, of the next ones.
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
            let tmp = switchy_fs::standard::temp_dir::tempdir().unwrap();
            let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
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
            let source = serde_json::to_vec(&envelope).unwrap();
            std::fs::write(&path, &source).unwrap();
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
            assert_eq!(saving.is_ok(), expected.is_some(), "{case}: {saving:?}");
            if let Some(expected) = expected {
                assert_eq!(*restored.lock().unwrap(), expected, "{case}");
            } else {
                assert_eq!(std::fs::read(&path).unwrap(), source, "{case}");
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
        let tmp = switchy_fs::standard::temp_dir::tempdir().unwrap();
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
        assert!(path.exists());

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
        let tmp = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let (registry, counter) = new_registry_with_counter(33);
        let dirty = Arc::new(SnapshotDirtyFlag::new());
        let orchestrator = orchestrator_over(Some(path.clone()), Arc::clone(&dirty), registry);
        orchestrator.restore_if_present().await.unwrap();
        orchestrator.finalize().await.unwrap();
        let saved = std::fs::read(&path).unwrap();

        // Teardown mutations must not reach disk, whether a debounced save,
        // explicit save, or duplicate finalization follows them.
        *counter.value.lock().unwrap() = 0;
        dirty.mark_dirty();
        assert!(orchestrator.save_now().await.unwrap().is_none());
        assert!(orchestrator.save_now().await.unwrap().is_none());
        assert!(orchestrator.finalize().await.unwrap().is_none());
        assert_eq!(std::fs::read(&path).unwrap(), saved);

        let (registry, restored) = new_registry_with_counter(0);
        let restarted = orchestrator_over(Some(path), dirty, registry);
        restarted.restore_if_present().await.unwrap();
        assert_eq!(*restored.value.lock().unwrap(), 33);
    }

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
        let tmp = switchy_fs::standard::temp_dir::tempdir().unwrap();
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
        let tmp = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let (registry, _) = new_registry_with_counter(33);
        let orchestrator = orchestrator_over(
            Some(path.clone()),
            Arc::new(SnapshotDirtyFlag::new()),
            registry,
        );
        orchestrator.restore_if_present().await.unwrap();
        // A directory at the destination makes atomic replacement fail.
        std::fs::create_dir(&path).unwrap();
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
            let tmp = switchy_fs::standard::temp_dir::tempdir().unwrap();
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
            std::fs::write(&path, b"last good snapshot").unwrap();
            assert_eq!(orchestrator.finalize().await.is_err(), fail);
            if fail {
                assert_eq!(std::fs::read(&path).unwrap(), b"last good snapshot");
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
        let tmp = switchy_fs::standard::temp_dir::tempdir().unwrap();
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
        let tmp = switchy_fs::standard::temp_dir::tempdir().unwrap();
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
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.sections[0].bytes, [2]);
        assert!(!dirty.is_dirty());
    }

    /// What a restore has changed so far is never saved over the file it
    /// restores from, nor is what a failed one has.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_waits_for_a_restore_and_none_follows_one_that_failed() {
        struct Restoring {
            entered: std::sync::mpsc::Sender<()>,
            release: Mutex<std::sync::mpsc::Receiver<bool>>,
        }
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
        for succeeds in [true, false] {
            let tmp = switchy_fs::standard::temp_dir::tempdir().unwrap();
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
            let source = std::fs::read(&path).unwrap();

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
            assert_eq!(orchestrator.save_now().await.is_ok(), succeeds);
            if !succeeds {
                assert_eq!(std::fs::read(&path).unwrap(), source);
            }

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

        let tmp = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let original = b"complete previous snapshot";
        std::fs::write(&path, original).unwrap();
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
        assert_eq!(std::fs::read(path).unwrap(), original);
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
    /// participants to restore, but the overall restore fails and snapshot
    /// writes remain blocked so degraded state cannot replace the source.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn partial_restore_blocks_snapshot_replacement() {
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

        let tmp = switchy_fs::standard::temp_dir::tempdir().unwrap();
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
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&bytes).unwrap();
        file.sync_all().unwrap();

        let original_bytes = std::fs::read(&path).unwrap();
        let orchestrator = orchestrator_over(
            Some(path.clone()),
            Arc::clone(&dirty),
            Arc::clone(&registry),
        );

        let error = orchestrator
            .restore_if_present()
            .await
            .expect_err("partial restore must fail");
        assert!(
            error
                .to_string()
                .contains("1 snapshot participant(s) failed to restore")
        );

        // Independent participants still restore before the failure is
        // reported, but no subsequent save may replace the source snapshot.
        assert_eq!(*counter.value.lock().unwrap(), 7);
        assert!(orchestrator.dry_run().await.is_err());
        assert!(orchestrator.save_now().await.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original_bytes);
        let status = orchestrator.status();
        assert!(status.last_restore_error.is_some());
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
        let tmp = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let contributed = Arc::new(Mutex::new(41));
        let (registry, counter) = new_registry_with_counter(7);
        let orchestrator = BmuxSnapshotOrchestrator::new(Some(path.clone()))
            .with_contributions(Some(contributed_port(&registry, &contributed)));
        orchestrator.restore_if_present().await.unwrap();
        orchestrator.save_now().await.unwrap();
        let saved: bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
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
