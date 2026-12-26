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
use bmux_snapshot_plugin_api::session_sections::{Torn, remove_sessions, saved_sessions};

/// How often a save captures the sections before it mends what they disagree
/// about itself.
const CAPTURE_ATTEMPTS: usize = 5;
/// Pause before the sections are captured again: a session that is ending or
/// starting is soon in all of them or in none.
const CAPTURE_PAUSE: std::time::Duration = std::time::Duration::from_millis(20);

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
    /// Sessions the last save left out because only some sections had them.
    left_out: BTreeSet<switchy_uuid::Uuid>,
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
        let (sections, left_out) = self.collect_matching_sections().await?;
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
        self.dirty_flag.clear();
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

    pub(crate) fn writes_allowed(&self) -> SnapshotOrchestratorResult<bool> {
        self.lock_status().map(|status| status.writes_allowed)
    }

    fn begin_restore(&self) -> SnapshotOrchestratorResult<()> {
        let mut status = self.lock_status()?;
        if status.restore_started {
            return Err(SnapshotOrchestratorError::Other(
                "snapshot restore has already been attempted for this server instance".into(),
            ));
        }
        status.restore_started = true;
        status.writes_allowed = false;
        Ok(())
    }

    /// Record a restore that was applied. When something in `source` was not
    /// restored, keep `source` in a file of its own: from then on saving
    /// cannot lose it. Without that file, writes stay as they were (blocked,
    /// at startup).
    ///
    /// # Errors
    /// Something was not restored: what, and where it is kept.
    async fn settle_restore(
        &self,
        source: CombinedSnapshotEnvelope,
        failures: &[String],
    ) -> SnapshotOrchestratorResult<()> {
        let error = if failures.is_empty() {
            None
        } else {
            let failures = failures.join("; ");
            Some(match self.keep_source(source).await {
                Ok(kept) => (
                    true,
                    format!(
                        "not everything was restored; what was saved is kept in {}: {failures}",
                        kept.display()
                    ),
                ),
                Err(error) => (
                    false,
                    format!(
                        "not everything was restored, and keeping what was saved failed ({error}): {failures}"
                    ),
                ),
            })
        };
        let mut status = self.lock_status()?;
        status.last_restore_epoch_ms = Some(epoch_millis_now());
        status.writes_allowed |= error.as_ref().is_none_or(|(kept, _)| *kept);
        status.last_restore_error = error.map(|(_, message)| message);
        let error = status.last_restore_error.clone();
        drop(status);
        error.map_or(Ok(()), |error| {
            // The file still holds what could not be restored.
            self.dirty_flag.mark_dirty();
            Err(SnapshotOrchestratorError::Other(error))
        })
    }

    /// Write `source` to a file beside the snapshot that nothing replaces.
    /// The same contents are kept once, however often they are restored.
    async fn keep_source(
        &self,
        source: CombinedSnapshotEnvelope,
    ) -> SnapshotOrchestratorResult<PathBuf> {
        let path = self
            .path
            .clone()
            .ok_or(SnapshotOrchestratorError::Disabled)?;
        on_pool("snapshot-keep", move || {
            let bytes = serde_json::to_vec_pretty(&source)
                .map_err(|error| SnapshotOrchestratorError::Codec(error.to_string()))?;
            let mut copy = 1;
            loop {
                let suffix = if copy == 1 {
                    String::new()
                } else {
                    format!("-{copy}")
                };
                let kept = beside(
                    &path,
                    &format!("unrestored-{:016x}{suffix}", source.checksum),
                );
                match filesystem::publish_new(&kept, &bytes) {
                    Ok(()) => return Ok(kept),
                    Err(_) if switchy_fs::sync::read(&kept).is_ok_and(|held| held == bytes) => {
                        return Ok(kept);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => copy += 1,
                    Err(error) => return Err(SnapshotOrchestratorError::Io(error.to_string())),
                }
            }
        })
        .await
    }

    /// A restore while the server runs could not read the file. Saving goes
    /// on, so move the file out of its way. A managed catalog refuses to
    /// replace what it cannot read itself.
    async fn set_unreadable_aside(
        &self,
        error: SnapshotOrchestratorError,
    ) -> SnapshotOrchestratorError {
        let Some(path) = self.path.clone().filter(|_| self.managed_catalog.is_none()) else {
            return error;
        };
        let moved = on_pool("snapshot-keep", move || {
            let kept = beside(&path, &format!("unreadable-{}", epoch_millis_now()));
            filesystem::rename_new(&path, &kept)
                .map(|()| kept)
                .map_err(|error| SnapshotOrchestratorError::Io(error.to_string()))
        })
        .await;
        self.dirty_flag.mark_dirty();
        SnapshotOrchestratorError::Other(match moved {
            Ok(kept) => format!("{error}; the file is kept in {}", kept.display()),
            Err(moving) => format!("{error}; moving the file aside failed: {moving}"),
        })
    }

    fn lock_status(
        &self,
    ) -> SnapshotOrchestratorResult<switchy_thread::sync::MutexGuard<'_, Status>> {
        self.status
            .lock()
            .map_err(|_| SnapshotOrchestratorError::Other("snapshot status lock poisoned".into()))
    }

    fn record_restore_error(&self, error: &SnapshotOrchestratorError) {
        if let Ok(mut status) = self.status.lock() {
            status.last_restore_error = Some(error.to_string());
            status.writes_allowed = false;
        }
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
        if !torn.unpaired.is_empty() {
            warn!(sessions = ?torn.unpaired, "sessions that are starting or ending are not saved");
            remove_sessions(&mut sections, &torn.unpaired)
                .map_err(|error| SnapshotOrchestratorError::Codec(format!("{error:#}")))?;
        }
        Ok((sections, torn.unpaired))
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
    ) -> SnapshotOrchestratorResult<(RestoreSummary, Vec<String>)> {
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
        let mut failed_ids = BTreeSet::new();
        let mut restored = 0usize;
        let mut failures = Vec::new();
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
            let unavailable = dependencies[&id].iter().find(|dependency| {
                !registered.contains_key(*dependency)
                    || !available_section_ids.contains(*dependency)
                    || failed_ids.contains(*dependency)
                    || !restored_ids.contains(*dependency)
            });
            if let Some(dependency) = unavailable {
                failures.push(format!("{id} needs {dependency}, which was not restored"));
                failed_ids.insert(id.clone());
                warn!(participant = %id, %dependency, "snapshot participant dependency unavailable; restore skipped");
                continue;
            }
            let Some(section) = sections.remove(&id) else {
                continue;
            };
            match participant.restore(section).await {
                Ok(()) => {
                    restored += 1;
                    restored_ids.insert(id);
                }
                Err(err) => {
                    warn!("stateful plugin restore failed for '{id}': {err}");
                    failed_ids.insert(id.clone());
                    failures.push(err);
                }
            }
        }
        for id in sections.keys() {
            warn!("snapshot envelope has section '{id}' with no matching participant — skipped");
        }
        Ok((
            RestoreSummary {
                restored_plugins: restored,
                failed_plugins: failures.len(),
            },
            failures,
        ))
    }
}

/// Dependencies before dependents; ties in id order. Dependencies on
/// unregistered participants are ignored here (restore skips the dependent).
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
    /// kept, and writes go on.
    pub async fn restore_if_present(&self) -> SnapshotOrchestratorResult<Option<RestoreSummary>> {
        if self.path.is_none() {
            return Ok(None);
        }
        self.begin_restore()?;
        let envelope = match self.read_envelope().await {
            Ok(Some(envelope)) => envelope,
            Ok(None) => {
                self.lock_status()?.writes_allowed = true;
                return Ok(None);
            }
            Err(error) => {
                self.record_restore_error(&error);
                return Err(error);
            }
        };
        let (summary, failures) = match self.apply_envelope(envelope.clone()).await {
            Ok(applied) => applied,
            Err(error) => {
                self.record_restore_error(&error);
                return Err(error);
            }
        };
        self.settle_restore(envelope, &failures).await?;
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
                let validated = self.validate_sections(&envelope).await?;
                let section_count = envelope.sections.len();
                let ids = envelope
                    .sections
                    .iter()
                    .map(|s| s.id.clone())
                    .collect::<Vec<_>>()
                    .join(", ");
                let discovered = discovery(&self.managed_catalog).await?;
                let running = self.running_sessions().await?;
                Ok(DryRunReport {
                    ok: true,
                    message: format!(
                        "{section_count} sections, {validated} registered payloads validated: [{ids}]{}{}",
                        if running.is_empty() {
                            String::new()
                        } else {
                            format!(
                                "; not possible while sessions are running ({})",
                                running.join(", ")
                            )
                        },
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

    /// The sessions there are now, by name.
    async fn running_sessions(&self) -> SnapshotOrchestratorResult<Vec<String>> {
        let sections = self.collect_sections().await?;
        Ok(saved_sessions(&sections)
            .unwrap_or_default()
            .into_iter()
            .map(|(id, name)| name.unwrap_or_else(|| id.to_string()))
            .collect())
    }

    /// Restore the saved snapshot into the running server, when no session
    /// runs there. It is refused before anything changes while one does
    /// (restoring would have to stop its programs), or when a participant
    /// rejects its section. Whether saving is on does not change, except that
    /// a restore turns on what a failed startup restore left off.
    ///
    /// # Errors
    /// Persistence is disabled, the restore was refused, the file cannot be
    /// read, or some of it was not restored.
    pub async fn restore_apply(&self) -> SnapshotOrchestratorResult<RestoreSummary> {
        let Some(path) = &self.path else {
            return Err(SnapshotOrchestratorError::Disabled);
        };
        // No save may see, or write, half of the restored state.
        let finalized = self.finalized.lock().await;
        if *finalized {
            return Err(SnapshotOrchestratorError::Other(
                "the server is stopping".into(),
            ));
        }
        let running = self.running_sessions().await?;
        if !running.is_empty() {
            return Err(SnapshotOrchestratorError::Other(format!(
                "nothing was restored: sessions are running ({}), and restoring would stop their programs. \
                 To go back to a saved copy, stop the server, put the copy in place of {}, and start the server",
                running.join(", "),
                path.display()
            )));
        }
        let envelope = match self.read_envelope().await {
            Ok(Some(envelope)) => envelope,
            Ok(None) => return Ok(RestoreSummary::default()),
            // At startup it could not be read either: it stays where it is.
            Err(error) if !self.writes_allowed()? => return Err(error),
            Err(error) => return Err(self.set_unreadable_aside(error).await),
        };
        if let Err(error) = self.validate_sections(&envelope).await {
            // The next save replaces the file.
            return Err(match self.keep_source(envelope).await {
                Ok(kept) => SnapshotOrchestratorError::Other(format!(
                    "nothing was restored: {error}; what was saved is kept in {}",
                    kept.display()
                )),
                Err(keeping) => SnapshotOrchestratorError::Other(format!(
                    "nothing was restored: {error}; keeping what was saved failed: {keeping}"
                )),
            });
        }
        let (summary, failures) = self.apply_envelope(envelope.clone()).await?;
        self.settle_restore(envelope, &failures).await?;
        drop(finalized);
        Ok(summary)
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

/// `path` with `label` in its file name: `NAME.LABEL.json` for `NAME.json`.
fn beside(path: &Path, label: &str) -> PathBuf {
    path.with_extension(format!("{label}.json"))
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
        let (summary, _) = orchestrator.apply_envelope(envelope).await.unwrap();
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
        let (summary, _) = orchestrator.apply_envelope(envelope).await.unwrap();
        assert_eq!(summary.restored_plugins, 2);
        assert_eq!(summary.failed_plugins, 0);
        assert_eq!(
            *restored.lock().unwrap(),
            vec![session_id.to_string(), pane_id.to_string()]
        );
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

        assert!(orchestrator.save_now().await.is_err());
        assert_eq!(std::fs::read(path).unwrap(), original);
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

        let original: CombinedSnapshotEnvelope = envelope;
        // Restoring it again keeps no second copy.
        for _ in 0..2 {
            std::fs::write(&path, &bytes).unwrap();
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
            assert_ne!(std::fs::read(&path).unwrap(), bytes);
            let copy: CombinedSnapshotEnvelope =
                serde_json::from_slice(&std::fs::read(&kept[0]).unwrap()).unwrap();
            assert_eq!(copy, original);
        }
    }

    /// The files kept beside the snapshot file.
    fn files_beside(path: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|entry| entry != path)
            .collect()
    }

    /// Without the copy, the source file is the only place that has what was
    /// not restored: nothing may replace it.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_source_that_cannot_be_kept_is_not_replaced() {
        let tmp = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let (registry, _) = new_registry_with_counter(5);
        let source = bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope::build(vec![
            bmux_snapshot_plugin_api::envelope::SectionV1 {
                id: TEST_ID.as_str().into(),
                version: 1,
                bytes: b"bad".to_vec(),
            },
        ])
        .unwrap();
        let orchestrator = orchestrator_over(None, Arc::new(SnapshotDirtyFlag::new()), registry);
        let orchestrator = BmuxSnapshotOrchestrator {
            // No directory: neither file can be written.
            path: Some(path.join("missing").join("snapshot.json")),
            ..orchestrator
        };
        orchestrator.status.lock().unwrap().writes_allowed = false;
        assert!(
            orchestrator
                .settle_restore(source, &["bad".into()])
                .await
                .is_err()
        );
        assert!(!orchestrator.writes_allowed().unwrap());
    }

    /// The session records, panes and contexts of a fake server, captured by
    /// three participants in the order a server asks them.
    #[derive(Default)]
    struct FakeSessions {
        recorded: Vec<switchy_uuid::Uuid>,
        panes: Vec<switchy_uuid::Uuid>,
        /// Ends once its panes were captured.
        ending: Option<switchy_uuid::Uuid>,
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
    }

    /// Save `sessions`; the saved sessions, and those with panes.
    async fn saved_of(
        sessions: &Arc<Mutex<FakeSessions>>,
        dirty: &Arc<SnapshotDirtyFlag>,
    ) -> (Vec<switchy_uuid::Uuid>, bool) {
        let tmp = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = tmp.path().join(DEFAULT_SNAPSHOT_FILENAME);
        let mut registry = StatefulPluginRegistry::new();
        for id in [
            sections::PANE_RUNTIME_SECTION_ID,
            sections::SESSIONS_SECTION_ID,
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
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        saved.validate().unwrap();
        assert!(sections::Torn::between(&saved.sections).is_empty());
        let ids = sections::saved_sessions(&saved.sections)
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
            ending: Some(id(2)),
        }));
        assert_eq!(saved_of(&sessions, &dirty).await, (vec![id(1)], false));
        // Its record is still there while its programs end (or it starts):
        // it is left out, and saved again in case it was starting.
        *sessions.lock().unwrap() = FakeSessions {
            recorded: vec![id(1), id(2)],
            panes: vec![id(1)],
            ending: None,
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
