//! Durable keyed execution admission. Committed intent precedes process effects.
use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
    TerminalCaptureCursor as CaptureCursor, TerminalExecutionRef as ExecutionRef,
    TerminalLaunchPhase as LaunchPhase, TerminalLaunchReceipt as LaunchReceipt,
    TerminalLaunchReservation as LaunchReservation, TerminalProgramOptions as ProgramOptions,
    TerminalRecoveryError as RecoveryError,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use switchy_thread::sync::Mutex;

use super::execution::Authorization;

#[derive(Deserialize, Serialize)]
struct StoredReservation {
    version: u32,
    receipt: LaunchReceipt,
    #[serde(default)]
    environment:
        Option<Vec<bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry>>,
}
/// One activation's durable reservation store and its open health.
#[derive(Default)]
pub(crate) struct ReservationAuthority {
    store: OnceLock<Mutex<Result<ReservationStore, String>>>,
    health: OnceLock<Result<(), String>>,
}
pub(crate) fn activate(
    host: &crate::runtime::PaneRuntimeHost,
    context: &bmux_plugin_sdk::NativeLifecycleContext,
) {
    activate_at(
        host,
        &PathBuf::from(&context.connection.state_dir).join("pane-executions-v4"),
    );
}

/// Open the activation's store in `domain` (as [`activate`] does in the server's state
/// directory), retiring what a previous server left launched.
pub(crate) fn activate_at(host: &crate::runtime::PaneRuntimeHost, domain: &Path) {
    let opened = open_activation_store(host, domain).map_err(|error| format!("{error:?}"));
    if let Ok(store) = &opened
        && let Err(error) = store.retire_orphans()
    {
        switchy_log::warn!(
            ?error,
            "could not retire executions orphaned by a previous server"
        );
    }
    let authority = host.reservations();
    let _ = authority
        .health
        .set(opened.as_ref().map(|_| ()).map_err(Clone::clone));
    let _ = authority.store.set(Mutex::new(opened));
}

/// Recorded on executions a previous server left unfinished. Their sessions
/// were swept by `session_control::activate` before this store opened.
pub(crate) const ORPHANED_EXECUTION: &str =
    "server stopped before the execution ended; exit status lost; session swept on recovery";

fn with_store<T>(
    host: &crate::runtime::PaneRuntimeHost,
    action: impl FnOnce(&ReservationStore) -> Result<T, RecoveryError>,
) -> Result<T, RecoveryError> {
    let store = host
        .reservations()
        .store
        .get()
        .ok_or_else(|| RecoveryError::Unavailable {
            reason: "execution authority not activated".into(),
        })?
        .lock()
        .map_err(failed)?;
    let store = store
        .as_ref()
        .map_err(|reason| RecoveryError::RecoveryRequired {
            reason: reason.clone(),
        })?;
    action(store)
}
pub(crate) async fn reserve(
    host: &crate::runtime::PaneRuntimeHost,
    mutation: switchy_uuid::Uuid,
    options: ProgramOptions,
    authorize: impl Fn(switchy_uuid::Uuid) -> Authorization,
) -> Result<LaunchReservation, RecoveryError> {
    let _admission = super::managed_idle::admit(host).map_err(failed)?;
    crate::readiness::check_admission(host).map_err(failed)?;
    reserve_authorized(host, mutation, options, None, authorize).await
}
pub(crate) async fn reserve_environment(
    host: &crate::runtime::PaneRuntimeHost,
    mutation: switchy_uuid::Uuid,
    options: ProgramOptions,
    environment: Vec<bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry>,
    authorize: impl Fn(switchy_uuid::Uuid) -> Authorization,
) -> Result<LaunchReservation, RecoveryError> {
    super::environment::validate(&environment)
        .map_err(|reason| RecoveryError::OperationFailed { reason })?;
    if !options.env.is_empty() {
        return Err(RecoveryError::Conflict {
            reason: "complete environment cannot include overlay".into(),
        });
    }
    reserve_authorized(host, mutation, options, Some(environment), authorize).await
}

/// Reserve `mutation` once the caller may create the session it reserves:
/// the one already reserved under it, or a new one. The store's lock is
/// released while authorization is awaited; a reservation committed for
/// another session meanwhile is authorized in turn.
async fn reserve_authorized(
    host: &crate::runtime::PaneRuntimeHost,
    mutation: switchy_uuid::Uuid,
    options: ProgramOptions,
    environment: Option<
        Vec<bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry>,
    >,
    authorize: impl Fn(switchy_uuid::Uuid) -> Authorization,
) -> Result<LaunchReservation, RecoveryError> {
    loop {
        let session = with_store(host, |store| store.admission_session(mutation, &options))?;
        authorize(session).await.map_err(denied)?;
        if let Some(reservation) = with_store(host, |store| {
            store.reserve_for(mutation, options.clone(), environment.clone(), session)
        })? {
            return Ok(reservation);
        }
    }
}
pub(crate) async fn launch(
    host: &crate::runtime::PaneRuntimeHost,
    reservation: &LaunchReservation,
    authorize: impl Fn(switchy_uuid::Uuid) -> Authorization + Send + Sync + 'static,
) -> Result<LaunchReceipt, RecoveryError> {
    launch_named(host, reservation, None, authorize).await
}
pub(super) async fn launch_named(
    host: &crate::runtime::PaneRuntimeHost,
    reservation: &LaunchReservation,
    name: Option<String>,
    authorize: impl Fn(switchy_uuid::Uuid) -> Authorization + Send + Sync + 'static,
) -> Result<LaunchReceipt, RecoveryError> {
    let _admission = super::managed_idle::admit(host).map_err(failed)?;
    // A reservation's session never changes once committed.
    let session = with_store(host, |store| {
        Ok(store
            .read(reservation.launch_mutation_id)?
            .receipt
            .reservation
            .execution
            .session_id)
    })?;
    authorize(session).await.map_err(denied)?;
    // Drop storage mutex before awaiting runtime work: capture callbacks must
    // be able to persist progress while launch waits for startup publication.
    let admitted = with_store(host, |store| {
        let mut stored = store.read(reservation.launch_mutation_id)?;
        if serde_json::to_vec(&reservation).map_err(failed)?
            != serde_json::to_vec(&stored.receipt.reservation).map_err(failed)?
        {
            return Err(RecoveryError::Conflict {
                reason: "reservation does not match committed admission".into(),
            });
        }
        if !matches!(stored.receipt.phase, LaunchPhase::Reserved) {
            return Ok((false, stored.receipt));
        }
        stored.receipt.phase = LaunchPhase::Launching;
        stored.receipt.revision += 1;
        store.commit(&stored)?;
        Ok((true, stored.receipt))
    })?;
    if !admitted.0 {
        if matches!(
            admitted.1.phase,
            LaunchPhase::Launching | LaunchPhase::Uncertain
        ) {
            return Err(RecoveryError::RecoveryRequired {
                reason:
                    "launch intent already committed; reconcile retained identity, never relaunch"
                        .into(),
            });
        }
        return Ok(admitted.1);
    }
    let environment = with_store(host, |store| {
        Ok(store.read(reservation.launch_mutation_id)?.environment)
    })?;
    let result = if let Some(environment) = environment {
        super::execution::create_reserved_environment(
            host,
            name,
            reservation.options.clone(),
            Some(&reservation.execution),
            Some(environment),
            authorize,
        )
        .await
    } else {
        super::execution::create_reserved(
            host,
            name,
            reservation.options.clone(),
            Some(&reservation.execution),
            authorize,
        )
        .await
    };
    with_store(host, |store| {
        let mut stored = store.read(reservation.launch_mutation_id)?;
        stored.receipt.revision += 1;
        match result {
            Ok(reference) if reference == reservation.execution => {
                stored.receipt.phase = LaunchPhase::Running;
            }
            Ok(_) => {
                stored.receipt.phase = LaunchPhase::Uncertain;
                stored.receipt.error = Some("runtime identity differs from admission".into());
            }
            Err(error) => {
                stored.receipt.phase = LaunchPhase::Uncertain;
                stored.receipt.error =
                    Some(format!("launch effect requires reconciliation: {error:?}"));
            }
        }
        store.commit(&stored)?;
        Ok(stored.receipt)
    })
}

fn validate_authority_directory(directory: &Path) -> Result<(), RecoveryError> {
    match switchy_fs::sync::symlink_metadata(directory) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(failed(
            "execution authority path is not a regular directory",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(failed(error)),
    }
}

fn open_activation_store(
    host: &crate::runtime::PaneRuntimeHost,
    domain: &Path,
) -> Result<ReservationStore, RecoveryError> {
    // Validate only the owned domain and target components, not arbitrary
    // ancestors: macOS /tmp and /var are legitimate platform aliases.
    validate_authority_directory(domain)?;
    if super::managed_scope::selected(host)
        .map_err(failed)?
        .is_some()
    {
        validate_authority_directory(&domain.join("targets"))?;
    }
    let root = super::managed_scope::execution_root(host, domain).map_err(failed)?;
    open_scoped_store(
        &root,
        super::managed_scope::selected(host)
            .map_err(failed)?
            .as_ref(),
    )
}

fn open_scoped_store(
    root: &Path,
    scope: Option<&super::managed_scope::Scope>,
) -> Result<ReservationStore, RecoveryError> {
    let mut store = ReservationStore::open(root)?;
    if let Some(scope) = scope {
        let lock_path = root.join("owner.lock");
        let options = crate::platform::files::private_file_no_follow(
            switchy_fs::sync::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false),
        );
        let owner = options.open(lock_path).map_err(failed)?;
        let owner = OwnerLock::try_new(owner).map_err(|error| {
            failed(format!(
                "managed execution target already has a writer: {error}"
            ))
        })?;
        let marker = root.join("managed-target.json");
        verify_or_create_marker(&marker, &scope.identity)?;
        store.owner_lock = Some(owner);
    }
    Ok(store)
}

fn verify_or_create_marker(marker: &Path, expected: &str) -> Result<(), RecoveryError> {
    match switchy_fs::sync::symlink_metadata(marker) {
        Ok(metadata) if !metadata.is_file() || metadata.len() > 131_072 => {
            return Err(failed(
                "managed target marker is not a bounded regular file",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    let root = marker
        .parent()
        .ok_or_else(|| failed("managed target marker parent unavailable"))?;
    match switchy_fs::sync::read(marker) {
        Ok(identity)
            if serde_json::from_slice::<String>(&identity).ok().as_deref() == Some(expected) => {}
        Ok(_) => return Err(failed("managed execution target identity mismatch")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if crate::dir_order::read_dir_sorted(root)
                .map_err(failed)?
                .any(|entry| entry.map_or(true, |entry| entry.file_name() != "owner.lock"))
            {
                return Err(failed(
                    "managed execution store has authority but no identity marker",
                ));
            }
            crate::atomic_state::commit(marker, &expected).map_err(failed)?;
        }
        Err(error) => return Err(failed(error)),
    }
    Ok(())
}

/// Diagnostic-only inventory. No old/foreign authority is adopted or deleted.
pub(crate) fn retained_authority(host: &crate::runtime::PaneRuntimeHost) -> Vec<String> {
    let Ok(Some(scope)) = super::managed_scope::selected(host) else {
        return Vec::new();
    };
    let Ok(readiness) = crate::readiness::snapshot(host) else {
        return vec!["execution scope unavailable".into()];
    };
    let domain = PathBuf::from(readiness.state_dir).join("pane-executions-v4");
    let mut retained = Vec::new();
    match crate::dir_order::read_dir_sorted(&domain) {
        Ok(entries) => {
            if entries
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().starts_with("launch-"))
            {
                retained.push(
                    "legacy execution authority retained; explicit legacy target recovery required"
                        .into(),
                );
            }
        }
        Err(error) => retained.push(format!("legacy execution inventory unavailable: {error}")),
    }
    match crate::dir_order::read_dir_sorted(domain.join("targets")) {
        Ok(entries) => {
            let mut count = 0;
            for entry in entries {
                match entry {
                    Ok(entry) if entry.file_name().to_str() != Some(scope.target.as_str()) => {
                        count += 1;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        retained.push(format!("retained target inventory incomplete: {error}"));
                    }
                }
            }
            if count != 0 {
                retained.push(format!("{count} other execution target directories retained; select their exact owner for recovery"));
            }
        }
        Err(error) => retained.push(format!("retained target inventory unavailable: {error}")),
    }
    retained
}

/// Open this activation's store at `domain` (test fixture only).
#[cfg(test)]
pub(crate) fn activate_at_for_test(host: &crate::runtime::PaneRuntimeHost, domain: &Path) {
    let opened = open_activation_store(host, domain).map_err(|error| format!("{error:?}"));
    let authority = host.reservations();
    let _ = authority
        .health
        .set(opened.as_ref().map(|_| ()).map_err(Clone::clone));
    let _ = authority.store.set(Mutex::new(opened));
}

pub(crate) fn check_authority(host: &crate::runtime::PaneRuntimeHost) -> bmux_error::Result<()> {
    if super::managed_scope::selected(host)
        .map_err(bmux_error::Error::msg)?
        .is_some()
    {
        host.reservations()
            .health
            .get()
            .ok_or_else(|| bmux_error::err!("managed execution authority not activated"))?
            .as_ref()
            .map_err(|reason| {
                bmux_error::err!("managed execution authority unavailable: {reason}")
            })?;
    }
    Ok(())
}

pub(crate) fn idle_blocker(host: &crate::runtime::PaneRuntimeHost) -> Option<String> {
    with_store(host, |store| {
        for entry in crate::dir_order::read_dir_sorted(&store.root).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("launch-") && name.ends_with(".json") {
                let stored: StoredReservation = serde_json::from_slice(&switchy_fs::sync::read(entry.path()).map_err(failed)?).map_err(failed)?;
                if stored.version != 4 || !matches!(stored.receipt.phase, LaunchPhase::Retired) {
                    return Ok(Some("retained execution admission or recovery authority requires this runtime".into()));
                }
            } else if name.starts_with("resolve-") && name.ends_with(".json") {
                use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalResolutionReceipt;
                let stored: (u32, Vec<u8>, Option<TerminalResolutionReceipt>) = serde_json::from_slice(&switchy_fs::sync::read(entry.path()).map_err(failed)?).map_err(failed)?;
                if stored.0 != 4 || stored.2.is_none_or(|receipt| receipt.recovery_required) {
                    return Ok(Some("unresolved execution resolution requires recovery".into()));
                }
            } else if name.starts_with("input-") && name.ends_with(".json") {
                use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalInputPhase;
                let stored: StoredInput = serde_json::from_slice(&switchy_fs::sync::read(entry.path()).map_err(failed)?).map_err(failed)?;
                if stored.version != 4 || matches!(stored.receipt.phase, TerminalInputPhase::Accepted | TerminalInputPhase::Writing | TerminalInputPhase::Uncertain) {
                    return Ok(Some("unresolved input authority requires recovery".into()));
                }
            }
        }
        Ok(None)
    }).unwrap_or_else(|error| Some(format!("execution authority cannot prove idle safety: {error:?}")))
}

/// The exclusive lock on a target's `owner.lock`, released when its store is dropped.
///
/// Released explicitly: the lock belongs to the open file, and a child this process is
/// starting shares that until it executes. Closing alone would refuse the target to its next
/// owner for as long. No child is given the lock on purpose.
struct OwnerLock(switchy_fs::sync::File);

impl OwnerLock {
    /// Lock `file`, without waiting.
    fn try_new(file: switchy_fs::sync::File) -> std::io::Result<Self> {
        file.try_lock()?;
        Ok(Self(file))
    }
}

impl Drop for OwnerLock {
    fn drop(&mut self) {
        // On failure, closing the file still releases it.
        let _ = self.0.unlock();
    }
}

pub(super) struct ReservationStore {
    root: PathBuf,
    // An OS lock, not a PID receipt: another live writer cannot open this target.
    owner_lock: Option<OwnerLock>,
}
impl ReservationStore {
    pub(super) fn open(root: &Path) -> Result<Self, RecoveryError> {
        // Reject symlinks in this owned component. Ancestors above the domain
        // may be platform aliases and are not ownership evidence.
        validate_authority_directory(root)?;
        // Durably: a store whose directory a power cut loses forgets every launch it admitted.
        bmux_plugin::filesystem::create_dir_all_durable(root).map_err(failed)?;
        crate::platform::files::restrict_directory(root).map_err(failed)?;
        Ok(Self {
            root: root.to_path_buf(),
            owner_lock: None,
        })
    }
    /// Retire every launch a previous server left in flight. No live pane can
    /// own it in this activation: the process that ran it is gone and its
    /// session was swept, so its exit status is lost. Unfinished input
    /// receipts are rejected and the launch is retired so it never blocks
    /// managed idle. Capture evidence is kept as-is (incomplete).
    fn retire_orphans(&self) -> Result<usize, RecoveryError> {
        use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalInputPhase;
        let mut retired = 0;
        for entry in crate::dir_order::read_dir_sorted(&self.root).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(mutation) = name
                .strip_prefix("launch-")
                .and_then(|rest| rest.strip_suffix(".json"))
                .and_then(|id| id.parse::<switchy_uuid::Uuid>().ok())
            else {
                continue;
            };
            let mut stored = self.read(mutation)?;
            if !matches!(
                stored.receipt.phase,
                LaunchPhase::Launching | LaunchPhase::Running | LaunchPhase::Uncertain
            ) {
                continue;
            }
            let token = stored.receipt.reservation.execution.execution_token;
            for input in crate::dir_order::read_dir_sorted(&self.root).map_err(failed)? {
                let input = input.map_err(failed)?;
                if !input
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("input-{token}-"))
                {
                    continue;
                }
                let mut receipt: StoredInput =
                    serde_json::from_slice(&switchy_fs::sync::read(input.path()).map_err(failed)?)
                        .map_err(failed)?;
                if matches!(
                    receipt.receipt.phase,
                    TerminalInputPhase::Accepted
                        | TerminalInputPhase::Writing
                        | TerminalInputPhase::Uncertain
                ) {
                    receipt.receipt.phase = TerminalInputPhase::Rejected;
                    receipt.receipt.revision += 1;
                    receipt.receipt.error = Some(ORPHANED_EXECUTION.into());
                    crate::atomic_state::commit(&input.path(), &receipt).map_err(failed)?;
                }
            }
            stored.receipt.phase = LaunchPhase::Retired;
            stored.receipt.revision += 1;
            stored.receipt.exit_code = None;
            stored.receipt.exit_signal = None;
            stored.receipt.cleanup_complete = true;
            stored.receipt.error = Some(ORPHANED_EXECUTION.into());
            self.commit(&stored)?;
            retired += 1;
        }
        Ok(retired)
    }

    fn read(&self, mutation: switchy_uuid::Uuid) -> Result<StoredReservation, RecoveryError> {
        let bytes = switchy_fs::sync::read(self.root.join(format!("launch-{mutation}.json")))
            .map_err(failed)?;
        let stored: StoredReservation = serde_json::from_slice(&bytes).map_err(failed)?;
        if stored.version != 4 && stored.version != 5 {
            return Err(RecoveryError::RecoveryRequired {
                reason: "unsupported execution authority format".into(),
            });
        }
        if (stored.version == 5) != stored.environment.is_some() {
            return Err(RecoveryError::RecoveryRequired {
                reason: "invalid execution environment format".into(),
            });
        }
        if let Some(environment) = &stored.environment {
            super::environment::validate(environment)
                .map_err(|reason| RecoveryError::RecoveryRequired { reason })?;
        }
        Ok(stored)
    }
    fn commit(&self, stored: &StoredReservation) -> Result<(), RecoveryError> {
        crate::atomic_state::commit(
            &self.root.join(format!(
                "launch-{}.json",
                stored.receipt.reservation.launch_mutation_id
            )),
            stored,
        )
        .map_err(failed)
    }
    /// Reserve `mutation` with no authorization to await, as the store's
    /// own tests do.
    #[cfg(test)]
    pub(super) fn reserve(
        &self,
        mutation: switchy_uuid::Uuid,
        options: ProgramOptions,
        authorize: impl Fn(switchy_uuid::Uuid) -> Result<(), RecoveryError>,
    ) -> Result<LaunchReservation, RecoveryError> {
        let session = self.admission_session(mutation, &options)?;
        authorize(session)?;
        self.reserve_for(mutation, options, None, session)?
            .ok_or_else(|| failed("reservation changed during authorization"))
    }
    /// The session `mutation` reserves, to authorize before reserving it: the
    /// one already reserved, or a new one when the store admits another.
    pub(super) fn admission_session(
        &self,
        mutation: switchy_uuid::Uuid,
        options: &ProgramOptions,
    ) -> Result<switchy_uuid::Uuid, RecoveryError> {
        if switchy_fs::exists(self.root.join(format!("launch-{mutation}.json"))) {
            return Ok(self
                .read(mutation)?
                .receipt
                .reservation
                .execution
                .session_id);
        }
        self.admit_new(options)?;
        Ok(crate::ids::new_uuid())
    }
    /// Capacity and option checks for a new reservation.
    fn admit_new(&self, options: &ProgramOptions) -> Result<(), RecoveryError> {
        if crate::dir_order::read_dir_sorted(&self.root)
            .map_err(failed)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(failed)?
            .into_iter()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("launch-"))
            .take(128)
            .count()
            >= 128
        {
            return Err(RecoveryError::Capacity {
                reason: "execution authority capacity exhausted".into(),
            });
        }
        super::execution::validate_options(options).map_err(|error| RecoveryError::InvalidOptions {
            reason: format!("{error:?}"),
        })
    }
    /// Reserve `mutation` for `session`, which the caller was authorized to
    /// create. `None` when `mutation` already reserves another session.
    pub(super) fn reserve_for(
        &self,
        mutation: switchy_uuid::Uuid,
        options: ProgramOptions,
        environment: Option<
            Vec<bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry>,
        >,
        session: switchy_uuid::Uuid,
    ) -> Result<Option<LaunchReservation>, RecoveryError> {
        let path = self.root.join(format!("launch-{mutation}.json"));
        if switchy_fs::exists(&path) {
            let stored = self.read(mutation)?;
            if stored.receipt.reservation.execution.session_id != session {
                return Ok(None);
            }
            if serde_json::to_vec(&environment).map_err(failed)?
                != serde_json::to_vec(&stored.environment).map_err(failed)?
            {
                return Err(RecoveryError::Conflict {
                    reason: "conflicting environment semantics".into(),
                });
            }
            if serde_json::to_vec(&options).map_err(failed)?
                != serde_json::to_vec(&stored.receipt.reservation.options).map_err(failed)?
            {
                return Err(RecoveryError::Conflict {
                    reason: "conflicting launch mutation identity".into(),
                });
            }
            return Ok(Some(stored.receipt.reservation));
        }
        self.admit_new(&options)?;
        let execution = ExecutionRef {
            session_id: session,
            pane_id: crate::ids::new_uuid(),
            execution_token: crate::ids::new_uuid(),
        };
        let reservation = LaunchReservation {
            initial_cursor: CaptureCursor {
                execution: execution.clone(),
                spool_generation: crate::ids::new_uuid(),
                offset: 0,
            },
            execution,
            launch_mutation_id: mutation,
            revision: 1,
            options,
        };
        self.commit(&StoredReservation {
            version: if environment.is_some() { 5 } else { 4 },
            environment,
            receipt: LaunchReceipt {
                reservation: reservation.clone(),
                phase: LaunchPhase::Reserved,
                revision: 1,
                exit_code: None,
                exit_signal: None,
                cleanup_complete: false,
                error: None,
            },
        })?;
        Ok(Some(reservation))
    }
}
fn denied(error: impl std::fmt::Display) -> RecoveryError {
    RecoveryError::Denied {
        reason: error.to_string(),
    }
}
fn failed(error: impl std::fmt::Display) -> RecoveryError {
    RecoveryError::OperationFailed {
        reason: error.to_string(),
    }
}

pub(super) fn create_capture(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
) -> Result<super::durable_capture::DurableCapture, RecoveryError> {
    with_store(host, |store| {
        super::durable_capture::DurableCapture::create_limited(
            &store
                .root
                .join(format!("capture-{}", reference.execution_token)),
            super::durable_capture::Limits::of(host.sessions().capture_limit_bytes()),
        )
        .map_err(failed)
    })
}

fn find(
    store: &ReservationStore,
    reference: &ExecutionRef,
) -> Result<StoredReservation, RecoveryError> {
    for entry in crate::dir_order::read_dir_sorted(&store.root).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("launch-") || !name.ends_with(".json") {
            continue;
        }
        let mutation = name
            .trim_start_matches("launch-")
            .trim_end_matches(".json")
            .parse::<switchy_uuid::Uuid>()
            .map_err(failed)?;
        let stored = store.read(mutation)?;
        if stored.receipt.reservation.execution == *reference {
            return Ok(stored);
        }
    }
    Err(RecoveryError::NotFound {
        reason: "execution has no durable admission".into(),
    })
}
/// Record the live `status` of `stored`'s execution in its launch receipt, committing a
/// new revision when anything changed.
fn record_status(
    store: &ReservationStore,
    stored: &mut StoredReservation,
    status: bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalExecutionStatus,
) -> Result<(), RecoveryError> {
    let previous = serde_json::to_vec(&stored.receipt).map_err(failed)?;
    stored.receipt.exit_code = status.exit_code;
    stored.receipt.exit_signal = status.signal;
    stored.receipt.cleanup_complete = status.cleanup_complete;
    stored.receipt.error = status.error;
    if status.terminal_session_ended {
        stored.receipt.phase = LaunchPhase::Exited;
    }
    if serde_json::to_vec(&stored.receipt).map_err(failed)? != previous {
        stored.receipt.revision += 1;
        store.commit(stored)?;
    }
    Ok(())
}

/// Record how the durable launch of `ending` ended, once its session was killed and its
/// pane shut down. The pane leaves the manager with the session, so no later
/// reconciliation could observe the exit: without this the receipt would stay
/// running until the next server retired it as orphaned, its exit status lost.
/// Executions without a durable launch, and launches already settled, are left alone.
pub(crate) fn settle_ended(
    host: &crate::runtime::PaneRuntimeHost,
    ending: &super::execution::Ending,
) {
    let Ok(status) = ending.status() else {
        return;
    };
    match with_store(host, |store| settle_in(store, ending.reference(), status)) {
        Ok(()) | Err(RecoveryError::Unavailable { .. }) => {}
        Err(error) => {
            switchy_log::warn!(?error, "could not record a killed session's execution end");
        }
    }
}

/// [`settle_ended`] on `store`.
fn settle_in(
    store: &ReservationStore,
    reference: &ExecutionRef,
    status: bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalExecutionStatus,
) -> Result<(), RecoveryError> {
    let mut stored = match find(store, reference) {
        Ok(stored) => stored,
        Err(RecoveryError::NotFound { .. }) => return Ok(()),
        Err(error) => return Err(error),
    };
    if !matches!(
        stored.receipt.phase,
        LaunchPhase::Launching | LaunchPhase::Running | LaunchPhase::Uncertain
    ) {
        return Ok(());
    }
    record_status(store, &mut stored, status)
}

pub(crate) fn reconcile(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
) -> Result<
    bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalReconciliation,
    RecoveryError,
> {
    use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
        TerminalCaptureIntegrity, TerminalReconciliation, TerminalSessionEnd,
    };
    let current = super::execution::status(host, reference);
    with_store(host, |store| {
        let mut stored = find(store, reference)?;
        let root = store
            .root
            .join(format!("capture-{}", reference.execution_token));
        let recovering = current.is_err();
        let boundary = if switchy_fs::exists(&root) {
            Some(if recovering {
                super::durable_capture::DurableCapture::validate_recovery(&root).map_err(failed)?
            } else {
                super::durable_capture::DurableCapture::boundary(&root).map_err(failed)?
            })
        } else {
            None
        };
        let mut ended = false;
        let mut recovery = matches!(
            stored.receipt.phase,
            LaunchPhase::Launching | LaunchPhase::Uncertain
        );
        if let Ok(status) = current {
            ended = status.terminal_session_ended;
            record_status(store, &mut stored, status)?;
            recovery = stored.receipt.error.is_some();
        } else if !matches!(
            stored.receipt.phase,
            LaunchPhase::Reserved | LaunchPhase::Retired | LaunchPhase::Exited
        ) {
            recovery = true;
        } else {
            ended = matches!(
                stored.receipt.phase,
                LaunchPhase::Exited | LaunchPhase::Retired
            );
        }
        let complete = boundary
            .as_ref()
            .is_some_and(super::durable_capture::Boundary::complete);
        // Ended without an error, but holding only the newest output: no later
        // recovery can complete it.
        let cut = !complete
            && boundary
                .as_ref()
                .is_some_and(super::durable_capture::Boundary::ended);
        // A launch retired after its server died never reaches capture EOF.
        let orphaned = matches!(stored.receipt.phase, LaunchPhase::Retired)
            && stored.receipt.error.as_deref() == Some(ORPHANED_EXECUTION);
        recovery |= boundary
            .as_ref()
            .is_some_and(|boundary| boundary.error.is_some());
        let mut oldest = stored.receipt.reservation.initial_cursor.clone();
        oldest.offset = boundary
            .as_ref()
            .map_or(0, |boundary| boundary.oldest().raw);
        let mut continuation = oldest.clone();
        continuation.offset = boundary.as_ref().map_or(0, |boundary| boundary.bytes);
        Ok(TerminalReconciliation {
            launch: stored.receipt,
            capture_complete: complete,
            oldest_cursor: oldest,
            continuation_cursor: continuation,
            recovery_required: recovery,
            session_end: if recovery {
                TerminalSessionEnd::RecoveryRequired
            } else if ended {
                TerminalSessionEnd::Ended
            } else {
                TerminalSessionEnd::Active
            },
            terminal_session_ended: ended,
            capture_integrity: if complete {
                TerminalCaptureIntegrity::Complete
            } else if recovery || orphaned || cut {
                TerminalCaptureIntegrity::Incomplete
            } else {
                TerminalCaptureIntegrity::Capturing
            },
            // Original recording event timestamps are not stored in the raw spool.
            timing_complete: false,
        })
    })
}
pub(crate) fn capture(
    host: &crate::runtime::PaneRuntimeHost,
    cursor: CaptureCursor,
    max_bytes: u32,
) -> Result<
    bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalCaptureResponse,
    RecoveryError,
> {
    use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
        TerminalCaptureBatch, TerminalCaptureGap, TerminalCaptureResponse,
    };
    with_store(host, |store| {
        let stored = find(store, &cursor.execution)?;
        let oldest = stored.receipt.reservation.initial_cursor;
        if cursor.spool_generation != oldest.spool_generation {
            return Ok(TerminalCaptureResponse::Gap {
                value: TerminalCaptureGap {
                    requested: cursor,
                    oldest: oldest.clone(),
                    continuation: oldest,
                    reason: "capture generation mismatch; snapshot repair unavailable".into(),
                    encoded_grid: None,
                    snapshot_cursor: None,
                },
            });
        }
        let root = store
            .root
            .join(format!("capture-{}", cursor.execution.execution_token));
        let (boundary, bytes) =
            super::durable_capture::DurableCapture::read(&root, cursor.offset, max_bytes)
                .map_err(failed)?;
        if cursor.offset < boundary.oldest().raw {
            let mut held = oldest;
            held.offset = boundary.oldest().raw;
            return Ok(TerminalCaptureResponse::Gap {
                value: TerminalCaptureGap {
                    requested: cursor,
                    oldest: held.clone(),
                    continuation: held,
                    reason: "the capture reached its limit and dropped its oldest output".into(),
                    encoded_grid: None,
                    snapshot_cursor: None,
                },
            });
        }
        let mut continuation = cursor.clone();
        continuation.offset += u64::try_from(bytes.len()).map_err(failed)?;
        Ok(TerminalCaptureResponse::Batch {
            value: TerminalCaptureBatch {
                complete: continuation.offset == boundary.bytes,
                cursor,
                continuation,
                data: bytes,
            },
        })
    })
}

pub(crate) fn capture_events(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    _format: bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1::TerminalCaptureFormat,
    offset: u64,
    max_bytes: u32,
) -> Result<
    bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1::TerminalEventBatch,
    RecoveryError,
> {
    with_store(host, |store| {
        find(store, reference)?;
        let root = store
            .root
            .join(format!("capture-{}", reference.execution_token));
        let (boundary, data) =
            super::durable_capture::DurableCapture::read_events(&root, offset, max_bytes)
                .map_err(failed)?;
        if let Some(error) = boundary.error {
            return Err(failed(error));
        }
        if offset < boundary.oldest().stream {
            return Err(failed(format!(
                "capture gap: the capture reached its limit and holds events from offset {}",
                boundary.oldest().stream
            )));
        }
        let continuation = offset + u64::try_from(data.len()).map_err(failed)?;
        Ok(bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1::TerminalEventBatch {
            execution: reference.clone(),
            format: bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1::TerminalCaptureFormat::OrderedEventsV1,
            offset, continuation, data,
            eof: boundary.eof && continuation == boundary.stream_bytes,
        })
    })
}

fn extent_of(
    boundary: &super::durable_capture::Boundary,
) -> bmux_pane_runtime_plugin_api::pane_runtime_capture_v1::CaptureExtent {
    bmux_pane_runtime_plugin_api::pane_runtime_capture_v1::CaptureExtent {
        oldest_offset: boundary.oldest().stream,
        end_offset: boundary.stream_bytes,
        dropped_bytes: boundary.oldest().raw,
        output_bytes: boundary.bytes,
        limit_bytes: boundary.limits.raw,
        nearly_full: boundary.nearly_full(),
        eof: boundary.eof,
    }
}

fn capture_root(
    store: &ReservationStore,
    reference: &ExecutionRef,
) -> Result<std::path::PathBuf, RecoveryError> {
    find(store, reference)?;
    Ok(store
        .root
        .join(format!("capture-{}", reference.execution_token)))
}

/// What `reference`'s capture holds now.
pub(crate) fn capture_extent(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
) -> Result<bmux_pane_runtime_plugin_api::pane_runtime_capture_v1::CaptureExtent, RecoveryError> {
    with_store(host, |store| {
        let root = capture_root(store, reference)?;
        super::durable_capture::DurableCapture::boundary(&root)
            .map(|boundary| extent_of(&boundary))
            .map_err(failed)
    })
}

/// Stored events from `offset`, or from the oldest held when `offset` was dropped.
pub(crate) fn capture_part(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    offset: u64,
    max_bytes: u32,
) -> Result<bmux_pane_runtime_plugin_api::pane_runtime_capture_v1::CapturePart, RecoveryError> {
    with_store(host, |store| {
        let root = capture_root(store, reference)?;
        let (boundary, data) =
            super::durable_capture::DurableCapture::read_events(&root, offset, max_bytes)
                .map_err(failed)?;
        if let Some(error) = &boundary.error {
            return Err(failed(error));
        }
        Ok(bmux_pane_runtime_plugin_api::pane_runtime_capture_v1::CapturePart {
            offset: offset.max(boundary.oldest().stream),
            extent: extent_of(&boundary),
            data,
        })
    })
}

#[derive(Serialize, Deserialize)]
struct StoredInput {
    version: u32,
    data: Vec<u8>,
    receipt: bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalInputReceipt,
}
pub(crate) fn input_receipt(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    mutation: switchy_uuid::Uuid,
) -> Result<
    bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalInputReceipt,
    RecoveryError,
> {
    with_store(host, |store| {
        find(store, reference)?;
        let bytes = switchy_fs::sync::read(store.root.join(format!(
            "input-{}-{mutation}.json",
            reference.execution_token
        )))
        .map_err(failed)?;
        let stored: StoredInput = serde_json::from_slice(&bytes).map_err(failed)?;
        if stored.version != 4 || stored.receipt.execution != *reference {
            return Err(RecoveryError::RecoveryRequired {
                reason: "unsupported or mismatched input receipt".into(),
            });
        }
        Ok(stored.receipt)
    })
}
fn validate_input_authority(
    reference: &ExecutionRef,
    launch: &LaunchReceipt,
    state: &bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalExecutionStatus,
    capture_error: bool,
) -> Result<(), RecoveryError> {
    use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
        TerminalCaptureIntegrity, TerminalExecutionPhase,
    };
    if launch.reservation.execution != *reference || state.execution != *reference {
        return Err(RecoveryError::RecoveryRequired {
            reason: "stale execution input authority".into(),
        });
    }
    if !matches!(launch.phase, LaunchPhase::Running)
        || !matches!(state.phase, TerminalExecutionPhase::Running)
        || state.terminal_session_ended
        || launch.error.is_some()
        || state.error.is_some()
        || matches!(
            state.capture_integrity,
            TerminalCaptureIntegrity::Incomplete
        )
        || capture_error
    {
        return Err(RecoveryError::RecoveryRequired {
            reason: "execution authority is not currently writable; reconcile/resolve before input"
                .into(),
        });
    }
    Ok(())
}

fn validate_fresh_input(
    host: &crate::runtime::PaneRuntimeHost,
    store: &ReservationStore,
    reference: &ExecutionRef,
) -> Result<(), RecoveryError> {
    // Move recording's pre-send reconcile admission here, nearer
    // the effect. Read identical launch/runtime/capture authority
    // without mutating reconciliation state. Existing receipts
    // still replay unchanged before this fresh-effect check.
    let launch = find(store, reference)?;
    let state = super::execution::status(host, reference).map_err(|error| {
        RecoveryError::RecoveryRequired {
            reason: format!("input authority unavailable: {error:?}"),
        }
    })?;
    let capture_root = store
        .root
        .join(format!("capture-{}", reference.execution_token));
    let capture_error = switchy_fs::exists(&capture_root)
        && super::durable_capture::DurableCapture::boundary(&capture_root)
            .map_err(failed)?
            .error
            .is_some();
    validate_input_authority(reference, &launch.receipt, &state, capture_error)?;
    Ok(())
}

pub(crate) fn send_admitted(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    mutation: switchy_uuid::Uuid,
    data: Vec<u8>,
    authority: super::input_authority::InputAuthority,
) -> Result<
    bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalInputReceipt,
    RecoveryError,
> {
    use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
        TerminalInputPhase, TerminalInputReceipt,
    };
    let _admission = super::managed_idle::admit(host).map_err(failed)?;
    if data.len() > 65536 {
        return Err(RecoveryError::InvalidOptions {
            reason: "input exceeds 65536 bytes".into(),
        });
    }
    let claim = with_store(host, |store| {
        find(store, reference)?;
        let path = store.root.join(format!(
            "input-{}-{mutation}.json",
            reference.execution_token
        ));
        match switchy_fs::sync::read(&path) {
            Ok(bytes) => {
                let stored: StoredInput = serde_json::from_slice(&bytes).map_err(failed)?;
                if stored.version != 4 || stored.receipt.execution != *reference {
                    return Err(RecoveryError::RecoveryRequired {
                        reason: "input receipt unsupported".into(),
                    });
                }
                if stored.data != data {
                    return Err(RecoveryError::Conflict {
                        reason: "conflicting input mutation".into(),
                    });
                }
                Ok((false, stored))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                validate_fresh_input(host, store, reference)?;
                let count = crate::dir_order::read_dir_sorted(&store.root)
                    .map_err(failed)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(failed)?
                    .into_iter()
                    .filter(|entry| entry.file_name().to_string_lossy().starts_with("input-"))
                    .take(4096)
                    .count();
                if count >= 4096 {
                    return Err(RecoveryError::Capacity {
                        reason: "retained input receipt capacity exhausted".into(),
                    });
                }
                let stored = StoredInput {
                    version: 4,
                    data: data.clone(),
                    receipt: TerminalInputReceipt {
                        execution: reference.clone(),
                        input_mutation_id: mutation,
                        revision: 1,
                        phase: TerminalInputPhase::Writing,
                        admitted_bytes: u64::try_from(data.len()).map_err(failed)?,
                        acknowledged_bytes: 0,
                        error: None,
                    },
                };
                crate::atomic_state::commit(&path, &stored).map_err(failed)?;
                Ok((true, stored))
            }
            Err(error) => Err(failed(error)),
        }
    })?;
    if !claim.0 {
        return Ok(claim.1.receipt);
    }
    let result = super::execution::send_acknowledged(host, reference, data, authority);
    with_store(host, |store| {
        let mut stored = claim.1;
        stored.receipt.revision += 1;
        match result {
            Ok(()) => {
                stored.receipt.phase = TerminalInputPhase::Completed;
                stored.receipt.acknowledged_bytes = stored.receipt.admitted_bytes;
            }
            Err(error) => {
                stored.receipt.phase = TerminalInputPhase::Uncertain;
                stored.receipt.error = Some(format!("{error:?}"));
            }
        }
        crate::atomic_state::commit(
            &store.root.join(format!(
                "input-{}-{mutation}.json",
                reference.execution_token
            )),
            &stored,
        )
        .map_err(failed)?;
        Ok(stored.receipt)
    })
}

pub(crate) fn retire(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    mutation: switchy_uuid::Uuid,
    expected: u64,
) -> Result<
    bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalRetirementReceipt,
    RecoveryError,
> {
    use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
        TerminalInputPhase, TerminalRetirementReceipt,
    };
    let _admission = super::managed_idle::admit(host).map_err(failed)?;
    with_store(host, |store| {
        let path = store.root.join(format!(
            "retire-{}-{mutation}.json",
            reference.execution_token
        ));
        match switchy_fs::sync::read(&path) {
            Ok(bytes) => {
                let retained: (u32, u64, TerminalRetirementReceipt) =
                    serde_json::from_slice(&bytes).map_err(failed)?;
                if retained.0 != 4 || retained.1 != expected || retained.2.execution != *reference {
                    return Err(RecoveryError::Conflict {
                        reason: "conflicting retirement mutation".into(),
                    });
                }
                let mut stored = find(store, reference)?;
                if stored.receipt.revision == expected {
                    stored.receipt.phase = LaunchPhase::Retired;
                    stored.receipt.revision = retained.2.revision;
                    store.commit(&stored)?;
                } else if stored.receipt.revision != retained.2.revision
                    || !matches!(stored.receipt.phase, LaunchPhase::Retired)
                {
                    return Err(RecoveryError::RecoveryRequired {
                        reason: "retirement intent conflicts with retained authority".into(),
                    });
                }
                return Ok(retained.2);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(failed(error)),
        }
        let mut stored = find(store, reference)?;
        if stored.receipt.revision != expected {
            return Err(RecoveryError::RevisionConflict {
                actual_revision: stored.receipt.revision,
            });
        }
        let root = store
            .root
            .join(format!("capture-{}", reference.execution_token));
        let boundary =
            super::durable_capture::DurableCapture::boundary(&root).map_err(failed)?;
        if !boundary.eof
            || boundary.error.is_some()
            || !matches!(stored.receipt.phase, LaunchPhase::Exited)
            || stored.receipt.error.is_some()
        {
            return Err(RecoveryError::RecoveryRequired {
                reason: "retirement requires retained terminal end and durable ended capture"
                    .into(),
            });
        }
        for entry in crate::dir_order::read_dir_sorted(&store.root).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("input-{}-", reference.execution_token))
            {
                continue;
            }
            let input: StoredInput =
                serde_json::from_slice(&switchy_fs::sync::read(entry.path()).map_err(failed)?)
                    .map_err(failed)?;
            if input.version != 4
                || matches!(
                    input.receipt.phase,
                    TerminalInputPhase::Writing
                        | TerminalInputPhase::Accepted
                        | TerminalInputPhase::Uncertain
                )
            {
                return Err(RecoveryError::RecoveryRequired {
                    reason: "unresolved input receipts prevent retirement".into(),
                });
            }
        }
        // Commit a durable retirement intent before changing the launch receipt.
        // Retry can finish this transition; no canonical spool/evidence is deleted.
        let receipt = TerminalRetirementReceipt {
            execution: reference.clone(),
            retirement_mutation_id: mutation,
            revision: expected + 1,
            retired: true,
        };
        crate::atomic_state::commit(&path, &(4_u32, expected, &receipt)).map_err(failed)?;
        stored.receipt.phase = LaunchPhase::Retired;
        stored.receipt.revision = receipt.revision;
        store.commit(&stored)?;
        Ok(receipt)
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "the activation's host handles travel explicitly beside the resolution facts"
)]
pub(crate) async fn resolve(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    mutation: switchy_uuid::Uuid,
    expected: u64,
    action: bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalResolutionAction,
    input: Option<switchy_uuid::Uuid>,
    grace: u32,
    ctx: &bmux_plugin_sdk::NativeServiceContext,
) -> Result<
    bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalResolutionReceipt,
    RecoveryError,
> {
    use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
        TerminalResolutionAction, TerminalResolutionReceipt,
    };
    let _admission = super::managed_idle::admit(host).map_err(failed)?;
    let request = serde_json::to_vec(&(reference, mutation, expected, &action, input, grace))
        .map_err(failed)?;
    let claim = with_store(host, |store| {
        let path = store.root.join(format!(
            "resolve-{}-{mutation}.json",
            reference.execution_token
        ));
        match switchy_fs::sync::read(&path) {
            Ok(bytes) => {
                let retained: (u32, Vec<u8>, Option<TerminalResolutionReceipt>) =
                    serde_json::from_slice(&bytes).map_err(failed)?;
                if retained.0 != 4 || retained.1 != request {
                    return Err(RecoveryError::Conflict {
                        reason: "conflicting resolution mutation".into(),
                    });
                }
                retained
                    .2
                    .map(|receipt| (false, Some(receipt)))
                    .ok_or_else(|| RecoveryError::RecoveryRequired {
                        reason: "resolution intent unsettled; no effect replay".into(),
                    })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let stored = find(store, reference)?;
                if stored.receipt.revision != expected {
                    return Err(RecoveryError::RevisionConflict {
                        actual_revision: stored.receipt.revision,
                    });
                }
                if matches!(action, TerminalResolutionAction::CancelUnstarted)
                    && !matches!(stored.receipt.phase, LaunchPhase::Reserved)
                {
                    return Err(RecoveryError::RecoveryRequired {
                        reason: "launch intent already exists; cannot cancel as unstarted".into(),
                    });
                }
                crate::atomic_state::commit(
                    &path,
                    &(4_u32, &request, None::<TerminalResolutionReceipt>),
                )
                .map_err(failed)?;
                Ok((true, None))
            }
            Err(error) => Err(failed(error)),
        }
    })?;
    if let Some(receipt) = claim.1 {
        return Ok(receipt);
    }
    let effect = match &action {
        TerminalResolutionAction::TerminateOwnedExecution => {
            super::execution::terminate(host, reference, grace, || {
                crate::handlers::execution::authorize(ctx, reference, "pane.close")
            })
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
        }
        TerminalResolutionAction::CancelUnstarted => Ok(()),
        TerminalResolutionAction::AcknowledgeUncertainInput => {
            if input.is_none() {
                Err("input mutation is required".into())
            } else {
                Ok(())
            }
        }
    };
    settle_resolution(
        host, reference, mutation, expected, action, input, request, effect,
    )
}

#[allow(clippy::too_many_arguments)] // One durable settlement record: its owner plus the request facts it commits.
fn settle_resolution(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    mutation: switchy_uuid::Uuid,
    expected: u64,
    action: bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalResolutionAction,
    input: Option<switchy_uuid::Uuid>,
    request: Vec<u8>,
    effect: Result<(), String>,
) -> Result<
    bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalResolutionReceipt,
    RecoveryError,
> {
    use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
        TerminalInputPhase, TerminalResolutionAction, TerminalResolutionReceipt,
    };
    with_store(host, |store| {
        let mut stored = find(store, reference)?;
        if stored.receipt.revision != expected {
            return Err(RecoveryError::RevisionConflict {
                actual_revision: stored.receipt.revision,
            });
        }
        if effect.is_ok() {
            match action {
                TerminalResolutionAction::CancelUnstarted => {
                    stored.receipt.phase = LaunchPhase::Failed;
                    stored.receipt.error = Some("unstarted launch explicitly cancelled".into());
                }
                TerminalResolutionAction::AcknowledgeUncertainInput => {
                    let id = input.ok_or_else(|| RecoveryError::InvalidOptions {
                        reason: "input mutation required".into(),
                    })?;
                    let path = store
                        .root
                        .join(format!("input-{}-{id}.json", reference.execution_token));
                    let mut value: StoredInput =
                        serde_json::from_slice(&switchy_fs::sync::read(&path).map_err(failed)?)
                            .map_err(failed)?;
                    if value.version != 4 || value.receipt.execution != *reference {
                        return Err(RecoveryError::RecoveryRequired {
                            reason: "input authority mismatch".into(),
                        });
                    }
                    if !matches!(
                        value.receipt.phase,
                        TerminalInputPhase::Writing | TerminalInputPhase::Uncertain
                    ) {
                        return Err(RecoveryError::Conflict {
                            reason: "input is not uncertain".into(),
                        });
                    }
                    value.receipt.phase = TerminalInputPhase::Rejected;
                    value.receipt.revision += 1;
                    value.receipt.error = Some(
                        "uncertainty explicitly acknowledged; consumption not asserted".into(),
                    );
                    crate::atomic_state::commit(&path, &value).map_err(failed)?;
                }
                TerminalResolutionAction::TerminateOwnedExecution => {}
            }
        }
        stored.receipt.revision += 1;
        store.commit(&stored)?;
        let receipt = TerminalResolutionReceipt {
            execution: reference.clone(),
            resolution_mutation_id: mutation,
            revision: stored.receipt.revision,
            action,
            input_mutation_id: input,
            cleanup_complete: stored.receipt.cleanup_complete,
            recovery_required: effect.is_err(),
            error: effect.err(),
        };
        crate::atomic_state::commit(
            &store.root.join(format!(
                "resolve-{}-{mutation}.json",
                reference.execution_token
            )),
            &(4_u32, request, Some(&receipt)),
        )
        .map_err(failed)?;
        Ok(receipt)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_directory_validation_accepts_platform_alias_ancestors_but_not_owned_symlinks() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = ReservationStore::open(root.path()).unwrap();
        assert_eq!(store.root, root.path());
        #[cfg(unix)]
        {
            let alias = root.path().join("owned-alias");
            std::os::unix::fs::symlink(root.path(), &alias).unwrap();
            assert!(ReservationStore::open(&alias).is_err());
            assert!(validate_authority_directory(&alias).is_err());
        }
        #[cfg(target_os = "macos")]
        {
            let alias_root = switchy_fs::standard::temp_dir::Builder::new()
                .prefix("bmux-authority-alias-")
                .tempdir_in("/tmp")
                .unwrap();
            assert!(ReservationStore::open(alias_root.path()).is_ok());
        }
    }

    #[test]
    #[cfg(not(feature = "simulator"))]
    fn a_copy_of_the_open_lock_does_not_outlive_its_owner() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let scope = super::super::managed_scope::Scope {
            target: "a".repeat(64),
            identity: "{}".into(),
        };
        drop(open_scoped_store(root.path(), Some(&scope)).unwrap());
        let file = std::fs::File::open(root.path().join("owner.lock")).unwrap();
        // What a child holds between fork and exec: the same open file.
        let inherited = file.try_clone().unwrap();
        let mut owner = ReservationStore::open(root.path()).unwrap();
        owner.owner_lock = Some(OwnerLock::try_new(file.into()).unwrap());
        assert!(open_scoped_store(root.path(), Some(&scope)).is_err());
        drop(owner);
        assert!(open_scoped_store(root.path(), Some(&scope)).is_ok());
        drop(inherited);
    }

    #[test]
    fn managed_target_writer_lock_excludes_other_owner_until_drop() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let scope = super::super::managed_scope::Scope {
            target: "a".repeat(64),
            identity: "{}".into(),
        };
        let first = open_scoped_store(root.path(), Some(&scope)).unwrap();
        assert!(open_scoped_store(root.path(), Some(&scope)).is_err());
        drop(first);
        let reopened = open_scoped_store(root.path(), Some(&scope)).unwrap();
        drop(reopened);
        let mismatch = super::super::managed_scope::Scope {
            target: scope.target,
            identity: "{\"different\":true}".into(),
        };
        assert!(open_scoped_store(root.path(), Some(&mismatch)).is_err());
        assert!(
            open_scoped_store(
                root.path(),
                Some(&super::super::managed_scope::Scope {
                    target: "a".repeat(64),
                    identity: "{}".into()
                })
            )
            .is_ok()
        );
    }

    #[test]
    fn target_stores_never_adopt_legacy_or_foreign_receipts() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let legacy = ReservationStore::open(root.path()).unwrap();
        let target_a = ReservationStore::open(&root.path().join("targets").join("a")).unwrap();
        let target_b = ReservationStore::open(&root.path().join("targets").join("b")).unwrap();
        let options = ProgramOptions {
            program: "/bin/sh".into(),
            args: vec![],
            cwd: None,
            env: std::collections::BTreeMap::new(),
            cols: 80,
            rows: 24,
        };
        let mutation = crate::ids::new_uuid();
        let retained = legacy
            .reserve(mutation, options.clone(), |_| Ok(()))
            .unwrap();
        assert!(target_a.read(mutation).is_err());
        assert!(target_b.read(mutation).is_err());
        let selected = target_a.reserve(mutation, options, |_| Ok(())).unwrap();
        assert_ne!(
            selected.execution.execution_token,
            retained.execution.execution_token
        );
        assert!(target_b.read(mutation).is_err());
        assert_eq!(
            legacy.read(mutation).unwrap().receipt.reservation.execution,
            retained.execution
        );
    }

    #[test]
    fn target_marker_cannot_replace_retained_or_mismatched_authority() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let marker = root.path().join("managed-target.json");
        verify_or_create_marker(&marker, "{\"target\":\"a\"}").unwrap();
        verify_or_create_marker(&marker, "{\"target\":\"a\"}").unwrap();
        assert!(verify_or_create_marker(&marker, "{\"target\":\"b\"}").is_err());
        let retained = switchy_fs::standard::temp_dir::tempdir().unwrap();
        switchy_fs::sync::write(retained.path().join("launch-retained.json"), b"unknown").unwrap();
        assert!(
            verify_or_create_marker(&retained.path().join("managed-target.json"), "{}").is_err()
        );
        assert!(!retained.path().join("managed-target.json").exists());
    }

    #[test]
    fn reopened_launch_admission_preserves_identity_phase_and_unknown_outcome() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let mutation = crate::ids::new_uuid();
        let options = ProgramOptions {
            program: "/bin/sh".into(),
            args: vec![],
            cwd: None,
            env: std::collections::BTreeMap::new(),
            cols: 80,
            rows: 24,
        };
        let store = ReservationStore::open(root.path()).unwrap();
        let reservation = store
            .reserve(mutation, options.clone(), |_| Ok(()))
            .unwrap();
        // Both sides of the launch-effect acknowledgment must survive owner loss.
        for phase in [
            LaunchPhase::Launching,
            LaunchPhase::Running,
            LaunchPhase::Uncertain,
        ] {
            let mut stored = store.read(mutation).unwrap();
            stored.receipt.phase = phase;
            stored.receipt.revision += 1;
            store.commit(&stored).unwrap();
            let expected = serde_json::to_vec(&stored.receipt).unwrap();
            let reopened = ReservationStore::open(root.path()).unwrap();
            let retry = reopened
                .reserve(mutation, options.clone(), |_| Ok(()))
                .unwrap();
            assert_eq!(
                serde_json::to_vec(&retry).unwrap(),
                serde_json::to_vec(&reservation).unwrap()
            );
            let retained = reopened.read(mutation).unwrap();
            assert_eq!(serde_json::to_vec(&retained.receipt).unwrap(), expected);
            assert!(retained.receipt.exit_code.is_none());
            assert!(retained.receipt.exit_signal.is_none());
            assert!(!retained.receipt.cleanup_complete);
            let mut conflicting = options.clone();
            conflicting.args.push("different launch".into());
            assert!(matches!(
                reopened.reserve(mutation, conflicting, |_| Ok(())),
                Err(RecoveryError::Conflict { .. })
            ));
        }
    }

    #[test]
    fn input_admission_checks_running_exact_token_recovery_and_end() {
        use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
            TerminalCaptureIntegrity, TerminalExecutionPhase, TerminalExecutionStatus,
        };
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = ReservationStore::open(root.path()).unwrap();
        let reservation = store
            .reserve(
                crate::ids::new_uuid(),
                ProgramOptions {
                    program: "/bin/echo".into(),
                    args: vec![],
                    cwd: None,
                    env: std::collections::BTreeMap::new(),
                    cols: 80,
                    rows: 24,
                },
                |_| Ok(()),
            )
            .unwrap();
        let reference = reservation.execution.clone();
        let mut launch = store.read(reservation.launch_mutation_id).unwrap().receipt;
        launch.phase = LaunchPhase::Running;
        let mut state = TerminalExecutionStatus {
            execution: reference.clone(), phase: TerminalExecutionPhase::Running,
            lifecycle: bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalLifecycle::ConventionalTerminalSession,
            session_end: bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalSessionEnd::Active,
            terminal_session_ended: false, capture_integrity: TerminalCaptureIntegrity::Capturing,
            exit_code: None, signal: None, output_drained: false, output_watermark: 0, cleanup_complete: false, error: None,
        };
        assert!(validate_input_authority(&reference, &launch, &state, false).is_ok());
        assert!(validate_input_authority(&reference, &launch, &state, true).is_err());
        state.execution.execution_token = crate::ids::new_uuid();
        assert!(validate_input_authority(&reference, &launch, &state, false).is_err());
        state.execution = reference.clone();
        state.terminal_session_ended = true;
        assert!(validate_input_authority(&reference, &launch, &state, false).is_err());
        state.terminal_session_ended = false;
        state.phase = TerminalExecutionPhase::Exited;
        assert!(validate_input_authority(&reference, &launch, &state, false).is_err());
        state.phase = TerminalExecutionPhase::Running;
        launch.phase = LaunchPhase::Uncertain;
        assert!(validate_input_authority(&reference, &launch, &state, false).is_err());
        launch.phase = LaunchPhase::Running;
        state.error = Some("capture failed".into());
        assert!(validate_input_authority(&reference, &launch, &state, false).is_err());
    }

    #[test]
    fn a_killed_sessions_end_settles_only_its_unsettled_launch() {
        use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
            TerminalCaptureIntegrity, TerminalExecutionPhase, TerminalExecutionStatus,
            TerminalLifecycle, TerminalSessionEnd,
        };
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = ReservationStore::open(root.path()).unwrap();
        let reservation = store
            .reserve(
                crate::ids::new_uuid(),
                ProgramOptions {
                    program: "cat".into(),
                    args: vec![],
                    cwd: None,
                    env: std::collections::BTreeMap::new(),
                    cols: 80,
                    rows: 24,
                },
                |_| Ok(()),
            )
            .unwrap();
        let reference = reservation.execution.clone();
        let mut stored = store.read(reservation.launch_mutation_id).unwrap();
        stored.receipt.phase = LaunchPhase::Running;
        stored.receipt.revision += 1;
        store.commit(&stored).unwrap();
        let ended = TerminalExecutionStatus {
            execution: reference.clone(),
            phase: TerminalExecutionPhase::Exited,
            lifecycle: TerminalLifecycle::ConventionalTerminalSession,
            session_end: TerminalSessionEnd::Ended,
            terminal_session_ended: true,
            capture_integrity: TerminalCaptureIntegrity::Complete,
            exit_code: None,
            signal: Some("SIGKILL".into()),
            output_drained: true,
            output_watermark: 0,
            cleanup_complete: true,
            error: None,
        };
        // Another execution's end, or none recorded at all, changes nothing.
        let mut stranger = reference.clone();
        stranger.execution_token = crate::ids::new_uuid();
        settle_in(&store, &stranger, ended.clone()).unwrap();
        let unchanged = store.read(reservation.launch_mutation_id).unwrap().receipt;
        assert!(matches!(unchanged.phase, LaunchPhase::Running));

        settle_in(&store, &reference, ended.clone()).unwrap();
        let settled = store.read(reservation.launch_mutation_id).unwrap().receipt;
        assert!(matches!(settled.phase, LaunchPhase::Exited));
        assert_eq!(settled.exit_signal.as_deref(), Some("SIGKILL"));
        assert!(settled.cleanup_complete);
        assert_eq!(settled.revision, unchanged.revision + 1);

        // A settled launch is history: a later end never rewrites it.
        let mut later = ended;
        later.signal = Some("SIGTERM".into());
        settle_in(&store, &reference, later).unwrap();
        let kept = store.read(reservation.launch_mutation_id).unwrap().receipt;
        assert_eq!(
            serde_json::to_vec(&kept).unwrap(),
            serde_json::to_vec(&settled).unwrap()
        );
    }

    #[test]
    fn keyed_admission_preserves_identity_rejects_conflict_and_corruption() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = ReservationStore::open(root.path()).unwrap();
        let mutation = crate::ids::new_uuid();
        let options = ProgramOptions {
            program: "/bin/echo".into(),
            args: vec!["literal".into()],
            env: std::collections::BTreeMap::new(),
            cwd: None,
            rows: 24,
            cols: 80,
        };
        let first = store
            .reserve(mutation, options.clone(), |_| Ok(()))
            .unwrap();
        let reopened = ReservationStore::open(root.path()).unwrap();
        assert_eq!(
            first,
            reopened
                .reserve(mutation, options.clone(), |_| Ok(()))
                .unwrap()
        );
        let mut conflict = options;
        conflict.args.push("different".into());
        assert!(matches!(
            store.reserve(mutation, conflict, |_| Ok(())),
            Err(RecoveryError::Conflict { .. })
        ));
        let path = root.path().join(format!("launch-{mutation}.json"));
        switchy_fs::sync::write(path, b"corrupt").unwrap();
        assert!(store.read(mutation).is_err());
    }
}
