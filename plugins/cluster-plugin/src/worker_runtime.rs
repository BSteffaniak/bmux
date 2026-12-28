//! Worker-side fencing and bounded execution-output primitives.
//!
//! Concrete pane-runtime orchestration owns local PTY bindings. These helpers
//! enforce the cluster execution authority and cursor invariants independently
//! of that backend so retries and restart reconciliation use one implementation.

use bmux_cluster_plugin_api::cluster_types::{
    CommandId, ExecutionId, WorkerAuthority, WorkerExecution, WorkerExecutionList,
    WorkerExecutionState, WorkerLaunchResult, WorkerOperationClass, WorkerQueryResult,
    WorkerRegistryStats, WorkerServiceError,
};
use bmux_plugin_sdk::rt::time::Instant;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;
use switchy_thread::sync::Mutex;

pub const MAX_CONTROL_LEASE_DURATION_MS: u64 = 5_000;
/// How long the outcome of an input or resize is kept to answer its retries. The attach client
/// sends a command at most seven times over seconds, and gives each up at the transport's 30 s.
const INTERACTIVE_OUTCOME_RETENTION_MS: u64 = 5 * 60 * 1_000;
/// How many of those are kept: about 430 a second for the whole retention, on this worker.
const INTERACTIVE_OUTCOME_CAPACITY: usize = 131_072;
/// Lifecycle outcomes are kept for ADR-0003's 24 hours; there are few.
const LIFECYCLE_OUTCOME_RETENTION_MS: u64 = 24 * 60 * 60 * 1_000;
const LIFECYCLE_OUTCOME_CAPACITY: usize = 16_384;
/// How long a lease's first check waits for this node to learn who leads the lease's term.
const LEADER_OF_TERM_WAIT: Duration = Duration::from_secs(2);
/// How long after its issue time (beyond its duration) an observe lease is still accepted, for
/// clock differences between the issuing node and this one.
const OBSERVE_CLOCK_SKEW_MS: u64 = 30_000;

pub trait WorkerPaneRuntime: Send + Sync {
    /// Starts a local runtime with the requested command, environment, and PTY
    /// dimensions for one committed execution.
    ///
    /// # Errors
    ///
    /// Returns a generated worker error when local runtime creation fails.
    fn launch(
        &self,
        authority: &WorkerAuthority,
        spec: &bmux_cluster_plugin_api::cluster_types::WorkerLaunchSpec,
    ) -> impl std::future::Future<
        Output = Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError>,
    > + Send;

    /// Adopts an existing local pane without restarting its process.
    ///
    /// # Errors
    ///
    /// Returns a generated worker error when the local binding is absent.
    fn adopt(
        &self,
        authority: &WorkerAuthority,
        spec: &bmux_cluster_plugin_api::cluster_types::WorkerAdoptionSpec,
    ) -> impl std::future::Future<
        Output = Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError>,
    > + Send;

    /// Writes input to the exact bound local pane.
    ///
    /// # Errors
    ///
    /// Returns a generated worker error when the local runtime rejects input.
    fn input(
        &self,
        session_id: switchy_uuid::Uuid,
        pane_id: switchy_uuid::Uuid,
        data: &[u8],
    ) -> impl std::future::Future<Output = Result<(), WorkerServiceError>> + Send;

    /// Pushes frames of `targets` (local session, pane) to the connection `client_id`, which
    /// observes them; an empty set stops it.
    ///
    /// # Errors
    ///
    /// Returns a generated worker error when the local runtime refuses the observer.
    fn observe(
        &self,
        client_id: switchy_uuid::Uuid,
        targets: &[(switchy_uuid::Uuid, switchy_uuid::Uuid)],
        max_history_lines: u32,
    ) -> impl std::future::Future<Output = Result<(), WorkerServiceError>> + Send;

    /// Applies the viewport size to the exact bound local pane/session.
    ///
    /// # Errors
    ///
    /// Returns a generated worker error when resize fails.
    fn resize(
        &self,
        session_id: switchy_uuid::Uuid,
        pane_id: switchy_uuid::Uuid,
        cols: u16,
        rows: u16,
    ) -> impl std::future::Future<Output = Result<(), WorkerServiceError>> + Send;

    /// Signals the exact bound local pane process.
    ///
    /// # Errors
    ///
    /// Returns a generated worker error when signal delivery fails.
    fn signal(
        &self,
        session_id: switchy_uuid::Uuid,
        pane_id: switchy_uuid::Uuid,
        signal: bmux_cluster_plugin_api::cluster_types::WorkerSignal,
    ) -> impl std::future::Future<Output = Result<(), WorkerServiceError>> + Send;

    /// Restarts the exact local pane using the supplied launch specification.
    ///
    /// # Errors
    ///
    /// Returns a generated worker error when restart fails.
    fn restart(
        &self,
        session_id: switchy_uuid::Uuid,
        pane_id: switchy_uuid::Uuid,
        spec: &bmux_cluster_plugin_api::cluster_types::WorkerLaunchSpec,
    ) -> impl std::future::Future<
        Output = Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError>,
    > + Send;

    /// Closes the exact local pane binding.
    ///
    /// # Errors
    ///
    /// Returns a generated worker error when close fails.
    fn close(
        &self,
        session_id: switchy_uuid::Uuid,
        pane_id: switchy_uuid::Uuid,
    ) -> impl std::future::Future<Output = Result<(), WorkerServiceError>> + Send;

    /// Reports whether a local runtime binding still exists.
    fn contains(
        &self,
        session_id: switchy_uuid::Uuid,
        pane_id: switchy_uuid::Uuid,
    ) -> impl std::future::Future<Output = bool> + Send;
}

pub struct WorkerRegistry<R, V> {
    local_node_id: String,
    runtime: R,
    verifier: V,
    inner: Mutex<WorkerRegistryInner>,
}

struct WorkerRegistryInner {
    executions: BTreeMap<switchy_uuid::Uuid, WorkerRegistryEntry>,
    fence: WorkerFenceState,
    interactive_outcomes: WorkerCommandDedup<RegistryOutcome>,
    lifecycle_outcomes: WorkerCommandDedup<RegistryOutcome>,
    /// Mutations whose effect is being applied, outside the lock.
    applying: BTreeSet<switchy_uuid::Uuid>,
    /// Executions the local runtime is starting, outside the lock.
    launching: BTreeSet<switchy_uuid::Uuid>,
}

/// Marks one execution as being started until dropped, also when the launch
/// fails or its caller stops waiting for it.
struct LaunchClaim<'a> {
    inner: &'a Mutex<WorkerRegistryInner>,
    execution_id: switchy_uuid::Uuid,
}

impl Drop for LaunchClaim<'_> {
    fn drop(&mut self) {
        self.inner
            .lock()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
            .launching
            .remove(&self.execution_id);
    }
}

impl WorkerRegistryInner {
    /// The outcome already recorded for `command_id`, whichever class it was.
    fn existing_outcome(
        &self,
        command_id: &CommandId,
        fingerprint: &[u8],
    ) -> Result<Option<RegistryOutcome>, WorkerServiceError> {
        let interactive = self.interactive_outcomes.get(command_id, fingerprint)?;
        if interactive.is_some() {
            return Ok(interactive);
        }
        self.lifecycle_outcomes.get(command_id, fingerprint)
    }

    const fn outcomes(
        &mut self,
        class: WorkerOperationClass,
    ) -> &mut WorkerCommandDedup<RegistryOutcome> {
        match class {
            WorkerOperationClass::Lifecycle => &mut self.lifecycle_outcomes,
            WorkerOperationClass::Interactive | WorkerOperationClass::Observe => {
                &mut self.interactive_outcomes
            }
        }
    }

    /// Refuses a new command whose outcome could not be kept: applying it would make its
    /// retry apply it again.
    fn ensure_outcome_room(
        &mut self,
        class: WorkerOperationClass,
        now_ms: u64,
    ) -> Result<(), WorkerServiceError> {
        let pending = self.applying.len() + self.launching.len();
        if self.outcomes(class).has_room(pending, now_ms) {
            Ok(())
        } else {
            Err(WorkerServiceError::Unavailable {
                reason: "too many recent commands to answer their retries; try again".to_string(),
            })
        }
    }
}

struct WorkerRegistryEntry {
    execution: WorkerExecution,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RegistryOutcome {
    Execution(Box<WorkerExecution>),
    Mutation(bmux_cluster_plugin_api::cluster_types::WorkerMutationAck),
    /// The local runtime failed, or did not answer, and may have applied it.
    Failed(WorkerServiceError),
}

impl<R, V> WorkerRegistry<R, V>
where
    R: WorkerPaneRuntime,
    V: WorkerLeaseVerifier,
{
    #[must_use]
    pub fn new(local_node_id: impl Into<String>, runtime: R, verifier: V) -> Self {
        Self {
            local_node_id: local_node_id.into(),
            runtime,
            verifier,
            inner: Mutex::new(WorkerRegistryInner {
                executions: BTreeMap::new(),
                fence: WorkerFenceState::default(),
                interactive_outcomes: WorkerCommandDedup::new(
                    INTERACTIVE_OUTCOME_RETENTION_MS,
                    INTERACTIVE_OUTCOME_CAPACITY,
                ),
                lifecycle_outcomes: WorkerCommandDedup::new(
                    LIFECYCLE_OUTCOME_RETENTION_MS,
                    LIFECYCLE_OUTCOME_CAPACITY,
                ),
                applying: BTreeSet::new(),
                launching: BTreeSet::new(),
            }),
        }
    }

    /// Idempotently launches one committed execution and binds it to local
    /// pane-runtime identities.
    ///
    /// # Errors
    ///
    /// Returns fencing, conflict, local runtime, or registry lock failures.
    pub async fn launch(
        &self,
        command_id: &CommandId,
        authority: WorkerAuthority,
        spec: &bmux_cluster_plugin_api::cluster_types::WorkerLaunchSpec,
        monotonic_now_ms: u64,
    ) -> Result<WorkerExecution, WorkerServiceError> {
        let fingerprint = fingerprint(&(authority.clone(), spec))?;
        // The lease is verified (its issuer read from consensus) without the
        // registry held; what the registry decides is checked again after.
        {
            let inner = self.lock()?;
            if let Some(outcome) = inner.existing_outcome(command_id, &fingerprint)? {
                return outcome_execution(outcome);
            }
            if let Some(existing) = inner.executions.get(&authority.execution_id.value) {
                if existing.execution.authority == authority {
                    return Ok(existing.execution.clone());
                }
                return Err(WorkerServiceError::CommandConflict);
            }
            ensure_new_execution(&inner.executions, &authority)?;
        }
        let verified = verify_lease(&authority, &self.verifier).await?;
        // Declared before the registry is locked again below, so it is dropped
        // after that lock is released.
        let _claim = {
            let mut inner = self.lock()?;
            if let Some(outcome) = inner.existing_outcome(command_id, &fingerprint)? {
                return outcome_execution(outcome);
            }
            if let Some(existing) = inner.executions.get(&authority.execution_id.value) {
                if existing.execution.authority == authority {
                    return Ok(existing.execution.clone());
                }
                return Err(WorkerServiceError::CommandConflict);
            }
            ensure_new_execution(&inner.executions, &authority)?;
            let expected = expected_authority(&self.local_node_id, &authority);
            inner.fence.validate_mutation(
                &expected,
                &authority,
                WorkerOperationClass::Lifecycle,
                monotonic_now_ms,
                &verified,
            )?;
            inner.ensure_outcome_room(WorkerOperationClass::Lifecycle, monotonic_now_ms)?;
            // A second launch (a retry, or the next leader's) that arrives
            // while the first is being started must not start it again.
            let execution_id = authority.execution_id.value;
            if !inner.launching.insert(execution_id) {
                return Err(WorkerServiceError::Unavailable {
                    reason: "the execution is still being started".to_string(),
                });
            }
            drop(inner);
            LaunchClaim {
                inner: &self.inner,
                execution_id,
            }
        };
        let (session_id, pane_id) = self.runtime.launch(&authority, spec).await?;
        let execution = worker_execution(authority, session_id, pane_id);
        let mut inner = self.lock()?;
        let execution_id = execution.authority.execution_id.value;
        if let Some(existing) = inner.executions.get(&execution_id) {
            if existing.execution != execution {
                return Err(WorkerServiceError::CommandConflict);
            }
        } else {
            inner.executions.insert(
                execution_id,
                WorkerRegistryEntry {
                    execution: execution.clone(),
                },
            );
        }
        inner
            .lifecycle_outcomes
            .resolve(command_id, fingerprint, monotonic_now_ms, || {
                RegistryOutcome::Execution(Box::new(execution.clone()))
            })?;
        drop(inner);
        Ok(execution)
    }

    /// Idempotently adopts an existing local pane without restarting it.
    ///
    /// # Errors
    ///
    /// Returns fencing, conflict, missing-runtime, or registry lock failures.
    pub async fn adopt(
        &self,
        command_id: &CommandId,
        authority: WorkerAuthority,
        spec: &bmux_cluster_plugin_api::cluster_types::WorkerAdoptionSpec,
        monotonic_now_ms: u64,
    ) -> Result<WorkerExecution, WorkerServiceError> {
        let fingerprint = fingerprint(&(authority.clone(), spec))?;
        // The lease is verified (its issuer read from consensus) without the
        // registry held; what the registry decides is checked again after.
        {
            let inner = self.lock()?;
            if let Some(outcome) = inner.existing_outcome(command_id, &fingerprint)? {
                return outcome_execution(outcome);
            }
            ensure_new_execution(&inner.executions, &authority)?;
        }
        let verified = verify_lease(&authority, &self.verifier).await?;
        {
            let mut inner = self.lock()?;
            if let Some(outcome) = inner.existing_outcome(command_id, &fingerprint)? {
                return outcome_execution(outcome);
            }
            ensure_new_execution(&inner.executions, &authority)?;
            let expected = expected_authority(&self.local_node_id, &authority);
            inner.fence.validate_mutation(
                &expected,
                &authority,
                WorkerOperationClass::Lifecycle,
                monotonic_now_ms,
                &verified,
            )?;
            inner.ensure_outcome_room(WorkerOperationClass::Lifecycle, monotonic_now_ms)?;
        }
        let (session_id, pane_id) = self.runtime.adopt(&authority, spec).await?;
        let execution = worker_execution(authority, session_id, pane_id);
        let execution_id = execution.authority.execution_id.value;
        let mut inner = self.lock()?;
        inner.executions.insert(
            execution_id,
            WorkerRegistryEntry {
                execution: execution.clone(),
            },
        );
        inner
            .lifecycle_outcomes
            .resolve(command_id, fingerprint, monotonic_now_ms, || {
                RegistryOutcome::Execution(Box::new(execution.clone()))
            })?;
        drop(inner);
        Ok(execution)
    }

    /// Applies one generation-fenced input mutation.
    ///
    /// # Errors
    ///
    /// Returns fencing, conflict, local runtime, or registry lock failures.
    pub async fn input(
        &self,
        command_id: &CommandId,
        authority: &WorkerAuthority,
        data: &[u8],
        monotonic_now_ms: u64,
    ) -> Result<bmux_cluster_plugin_api::cluster_types::WorkerMutationAck, WorkerServiceError> {
        // The lease is left out of the fingerprint: a retry of the same input comes with a fresh
        // lease from the ingress, and must be answered with the first outcome, not applied again.
        self.mutate(
            command_id,
            authority,
            WorkerOperationClass::Interactive,
            &(
                &authority.execution_id,
                authority.generation,
                &authority.principal_id,
                data,
            ),
            monotonic_now_ms,
            |execution| {
                self.runtime
                    .input(execution.local_session_id, execution.local_pane_id, data)
            },
        )
        .await
    }

    /// Applies one generation-fenced resize mutation.
    ///
    /// # Errors
    ///
    /// Returns fencing, conflict, local runtime, or registry lock failures.
    pub async fn resize(
        &self,
        command_id: &CommandId,
        authority: &WorkerAuthority,
        cols: u16,
        rows: u16,
        monotonic_now_ms: u64,
    ) -> Result<bmux_cluster_plugin_api::cluster_types::WorkerMutationAck, WorkerServiceError> {
        self.mutate(
            command_id,
            authority,
            WorkerOperationClass::Interactive,
            // The lease is left out, as for input.
            &(
                &authority.execution_id,
                authority.generation,
                &authority.principal_id,
                cols,
                rows,
            ),
            monotonic_now_ms,
            |execution| {
                self.runtime.resize(
                    execution.local_session_id,
                    execution.local_pane_id,
                    cols,
                    rows,
                )
            },
        )
        .await
    }

    /// Applies one generation-fenced signal mutation.
    ///
    /// # Errors
    ///
    /// Returns fencing, conflict, local runtime, or registry lock failures.
    pub async fn signal(
        &self,
        command_id: &CommandId,
        authority: &WorkerAuthority,
        signal: bmux_cluster_plugin_api::cluster_types::WorkerSignal,
        monotonic_now_ms: u64,
    ) -> Result<bmux_cluster_plugin_api::cluster_types::WorkerMutationAck, WorkerServiceError> {
        self.mutate(
            command_id,
            authority,
            WorkerOperationClass::Lifecycle,
            &(authority, signal),
            monotonic_now_ms,
            |execution| {
                self.runtime
                    .signal(execution.local_session_id, execution.local_pane_id, signal)
            },
        )
        .await
    }

    /// Launches a committed replacement as a distinct execution identity and
    /// generation. The previous local binding is not re-used as global identity.
    ///
    /// # Errors
    ///
    /// Returns fencing, conflict, local runtime, or registry lock failures.
    pub async fn restart(
        &self,
        command_id: &CommandId,
        authority: WorkerAuthority,
        spec: &bmux_cluster_plugin_api::cluster_types::WorkerLaunchSpec,
        monotonic_now_ms: u64,
    ) -> Result<WorkerExecution, WorkerServiceError> {
        self.launch(command_id, authority, spec, monotonic_now_ms)
            .await
    }

    /// Applies one generation-fenced close and keeps a closed execution record
    /// for idempotency and reconciliation.
    ///
    /// # Errors
    ///
    /// Returns fencing, conflict, local runtime, or registry lock failures.
    pub async fn close(
        &self,
        command_id: &CommandId,
        authority: &WorkerAuthority,
        monotonic_now_ms: u64,
    ) -> Result<bmux_cluster_plugin_api::cluster_types::WorkerMutationAck, WorkerServiceError> {
        let ack = self
            .mutate(
                command_id,
                authority,
                WorkerOperationClass::Lifecycle,
                authority,
                monotonic_now_ms,
                |execution| {
                    self.runtime
                        .close(execution.local_session_id, execution.local_pane_id)
                },
            )
            .await?;
        let mut inner = self.lock()?;
        if let Some(entry) = inner.executions.get_mut(&authority.execution_id.value) {
            entry.execution.state = WorkerExecutionState::Closed;
        }
        drop(inner);
        Ok(ack)
    }

    /// Returns one execution binding without exposing local IDs as global
    /// identity.
    ///
    /// # Errors
    ///
    /// Returns a registry lock failure.
    pub fn get(&self, execution_id: &ExecutionId) -> Result<WorkerQueryResult, WorkerServiceError> {
        let inner = self.lock()?;
        Ok(inner
            .executions
            .get(&execution_id.value)
            .map_or(WorkerQueryResult::Missing, |entry| {
                WorkerQueryResult::Found {
                    execution: entry.execution.clone(),
                }
            }))
    }

    /// Returns a canonical inventory ordered by execution UUID.
    ///
    /// # Errors
    ///
    /// Returns a registry lock failure.
    pub fn inventory(&self) -> Result<WorkerExecutionList, WorkerServiceError> {
        let inner = self.lock()?;
        Ok(WorkerExecutionList {
            executions: inner
                .executions
                .values()
                .map(|entry| entry.execution.clone())
                .collect(),
        })
    }

    /// Has the local pane runtime push frames of the executions `authorities` authorize to the
    /// connection `client_id` (replacing what it observed; none stops it), and returns where each
    /// is, so the observer can tell their frames apart.
    ///
    /// # Errors
    ///
    /// Returns missing execution, stale generation, invalid lease, local runtime, or lock
    /// failures, or that an execution's pane went down with an earlier run of this bmux; nothing
    /// is observed then.
    pub async fn observe(
        &self,
        client_id: switchy_uuid::Uuid,
        authorities: &[WorkerAuthority],
        max_history_lines: u32,
        now_unix_ms: u64,
    ) -> Result<Vec<bmux_cluster_plugin_api::cluster_types::ObservedExecution>, WorkerServiceError>
    {
        let mut observed = Vec::with_capacity(authorities.len());
        let mut leases = Vec::with_capacity(authorities.len());
        for authority in authorities {
            leases.push(verify_lease(authority, &self.verifier).await?);
        }
        {
            let inner = self.lock()?;
            for (authority, verified) in authorities.iter().zip(&leases) {
                let entry = execution_entry(
                    &inner.executions,
                    &authority.execution_id,
                    authority.generation,
                )?;
                let expected = expected_authority(&self.local_node_id, &entry.execution.authority);
                inner
                    .fence
                    .validate_observation(&expected, authority, now_unix_ms, verified)?;
                // Its pane would never send a frame, and the viewer would wait for one.
                if entry.execution.state == WorkerExecutionState::Unavailable {
                    return Err(WorkerServiceError::Unavailable {
                        reason: "its program ended when bmux stopped there".to_string(),
                    });
                }
                observed.push(bmux_cluster_plugin_api::cluster_types::ObservedExecution {
                    execution_id: authority.execution_id.clone(),
                    generation: authority.generation,
                    session_id: entry.execution.local_session_id,
                    pane_id: entry.execution.local_pane_id,
                });
            }
            drop(inner);
        }
        // The local runtime is called without the registry held.
        let targets: Vec<(switchy_uuid::Uuid, switchy_uuid::Uuid)> = observed
            .iter()
            .map(|execution| (execution.session_id, execution.pane_id))
            .collect();
        self.runtime
            .observe(client_id, &targets, max_history_lines)
            .await?;
        Ok(observed)
    }

    /// Reconciles durable execution records against local pane-runtime state,
    /// quarantining stale/conflicting bindings and marking missing bindings
    /// unavailable without deleting them.
    ///
    /// # Errors
    ///
    /// Returns invalid authoritative inventory or registry lock failures.
    pub async fn reconcile(
        &self,
        authoritative: Vec<WorkerExecution>,
    ) -> Result<WorkerRegistryStats, WorkerServiceError> {
        let mut seen = BTreeSet::new();
        let mut checked = Vec::with_capacity(authoritative.len());
        // The local runtime is asked without the registry held.
        for execution in authoritative {
            if execution.authority.audience_node_id != self.local_node_id
                || !seen.insert(execution.authority.execution_id.value)
            {
                return Err(WorkerServiceError::AuthorityMismatch);
            }
            let exists = self
                .runtime
                .contains(execution.local_session_id, execution.local_pane_id)
                .await;
            checked.push((execution, exists));
        }
        let mut inner = self.lock()?;
        for (execution, exists) in checked {
            let mut execution = execution;
            execution.state = if exists {
                WorkerExecutionState::Ready
            } else {
                WorkerExecutionState::Unavailable
            };
            let entry = inner
                .executions
                .entry(execution.authority.execution_id.value)
                .or_insert_with(|| WorkerRegistryEntry {
                    execution: execution.clone(),
                });
            if entry.execution.authority == execution.authority {
                entry.execution = execution;
            } else {
                entry.execution.state = WorkerExecutionState::Quarantined;
            }
        }
        for (id, entry) in &mut inner.executions {
            if !seen.contains(id) {
                entry.execution.state = WorkerExecutionState::Quarantined;
            }
        }
        Ok(registry_stats(&inner.executions))
    }

    async fn mutate<T, F>(
        &self,
        command_id: &CommandId,
        authority: &WorkerAuthority,
        class: WorkerOperationClass,
        request: &T,
        monotonic_now_ms: u64,
        effect: impl FnOnce(WorkerExecution) -> F + Send,
    ) -> Result<bmux_cluster_plugin_api::cluster_types::WorkerMutationAck, WorkerServiceError>
    where
        T: serde::Serialize + Sync,
        F: std::future::Future<Output = Result<(), WorkerServiceError>> + Send,
    {
        let fingerprint = fingerprint(request)?;
        // The lease is verified without the registry held; what the registry decides is
        // checked again after.
        let accepted = {
            let inner = self.lock()?;
            if let Some(outcome) = inner.existing_outcome(command_id, &fingerprint)? {
                return outcome_mutation(outcome);
            }
            // A retry that arrives while the first attempt is still being applied waits for its
            // outcome rather than applying the command a second time.
            if inner.applying.contains(&command_id.value) {
                return Err(WorkerServiceError::Unavailable {
                    reason: "the command is still being applied".to_string(),
                });
            }
            execution_entry(
                &inner.executions,
                &authority.execution_id,
                authority.generation,
            )?;
            inner.fence.accepted_revision(authority, monotonic_now_ms)?
        };
        let verified = self.verified_lease(authority, accepted).await?;
        let execution = {
            let mut inner = self.lock()?;
            if let Some(outcome) = inner.existing_outcome(command_id, &fingerprint)? {
                return outcome_mutation(outcome);
            }
            // A retry that arrives while the first attempt is still being applied waits for its
            // outcome rather than applying the command a second time.
            if inner.applying.contains(&command_id.value) {
                return Err(WorkerServiceError::Unavailable {
                    reason: "the command is still being applied".to_string(),
                });
            }
            let expected = {
                let entry = execution_entry(
                    &inner.executions,
                    &authority.execution_id,
                    authority.generation,
                )?;
                expected_authority(&self.local_node_id, &entry.execution.authority)
            };
            inner.fence.validate_mutation(
                &expected,
                authority,
                class,
                monotonic_now_ms,
                &verified,
            )?;
            inner.ensure_outcome_room(class, monotonic_now_ms)?;
            let execution = execution_entry(
                &inner.executions,
                &authority.execution_id,
                authority.generation,
            )?
            .execution
            .clone();
            inner.applying.insert(command_id.value);
            execution
        };
        let applied = effect(execution).await;
        let mut inner = self.lock()?;
        inner.applying.remove(&command_id.value);
        // A failure is an outcome as well: the ingress may have missed it and
        // send the command again, which must not type an input twice.
        let outcome = match applied {
            Ok(()) => RegistryOutcome::Mutation(
                bmux_cluster_plugin_api::cluster_types::WorkerMutationAck {
                    execution_id: authority.execution_id.clone(),
                    generation: authority.generation,
                    applied: true,
                },
            ),
            Err(error) => RegistryOutcome::Failed(error),
        };
        inner
            .outcomes(class)
            .resolve(command_id, fingerprint, monotonic_now_ms, || {
                outcome.clone()
            })?;
        drop(inner);
        outcome_mutation(outcome)
    }

    /// Verifies an interactive lease and accepts it ahead of the commands it authorizes.
    /// Returns how many milliseconds it stays accepted.
    ///
    /// # Errors
    ///
    /// Returns fencing, verification, or registry lock failures.
    pub async fn accept_lease(
        &self,
        authority: &WorkerAuthority,
        monotonic_now_ms: u64,
    ) -> Result<u64, WorkerServiceError> {
        let accepted = {
            let inner = self.lock()?;
            execution_entry(
                &inner.executions,
                &authority.execution_id,
                authority.generation,
            )?;
            inner.fence.accepted_revision(authority, monotonic_now_ms)?
        };
        let verified = self.verified_lease(authority, accepted).await?;
        let mut inner = self.lock()?;
        let expected = {
            let entry = execution_entry(
                &inner.executions,
                &authority.execution_id,
                authority.generation,
            )?;
            expected_authority(&self.local_node_id, &entry.execution.authority)
        };
        let remaining = inner.fence.validate_mutation(
            &expected,
            authority,
            WorkerOperationClass::Interactive,
            monotonic_now_ms,
            &verified,
        )?;
        drop(inner);
        Ok(remaining)
    }

    /// Proof that `authority` holds: verified against consensus, or, for a lease already
    /// accepted (at control revision `accepted`), still consistent with what this node has
    /// applied since. A lease that no longer is stops being accepted.
    async fn verified_lease(
        &self,
        authority: &WorkerAuthority,
        accepted: Option<u64>,
    ) -> Result<VerifiedLease, WorkerServiceError> {
        let Some(revision) = accepted else {
            check_signature(authority, &self.verifier)?;
            // Newer authority may have fenced the lease off meanwhile, which needs no quorum to
            // tell. Only a lease of an issuer this node knows as a voter learns the term.
            if self.verifier.recheck(authority, 0).is_ok() {
                self.lock()?.fence.refuse_replaced(authority)?;
            }
            // Confirming waits for a quorum and counts against the lease, so past the lease's
            // duration it can no longer succeed.
            let lasts = Duration::from_millis(authority.lease_duration_ms);
            let confirmed = confirm_lease(authority, &self.verifier);
            return bmux_plugin_sdk::rt::time::timeout(lasts, confirmed)
                .await
                .unwrap_or_else(|_| {
                    Err(WorkerServiceError::Unavailable {
                        reason: "the lease ran out while the worker verified it: the cluster has \
                                 no quorum or is slow to answer"
                            .to_string(),
                    })
                });
        };
        match self.verifier.recheck(authority, revision) {
            Ok(revision) => Ok(VerifiedLease {
                revision,
                elapsed_ms: 0,
            }),
            Err(error) => {
                self.lock()?.fence.revoke(authority);
                Err(error)
            }
        }
    }

    fn lock(
        &self,
    ) -> Result<switchy_thread::sync::MutexGuard<'_, WorkerRegistryInner>, WorkerServiceError> {
        self.inner
            .lock()
            .map_err(|_| WorkerServiceError::Unavailable {
                reason: "worker registry lock is poisoned".to_string(),
            })
    }
}

fn expected_authority(
    local_node_id: &str,
    authority: &WorkerAuthority,
) -> WorkerExecutionAuthority {
    WorkerExecutionAuthority {
        cluster_id: authority.cluster_id.clone(),
        workspace_id: authority.workspace_id.value,
        pane_id: authority.pane_id.value,
        execution_id: authority.execution_id.clone(),
        generation: authority.generation,
        local_node_id: local_node_id.to_string(),
    }
}

fn ensure_new_execution(
    executions: &BTreeMap<switchy_uuid::Uuid, WorkerRegistryEntry>,
    authority: &WorkerAuthority,
) -> Result<(), WorkerServiceError> {
    if executions.contains_key(&authority.execution_id.value) {
        Err(WorkerServiceError::CommandConflict)
    } else {
        Ok(())
    }
}

const fn worker_execution(
    authority: WorkerAuthority,
    local_session_id: switchy_uuid::Uuid,
    local_pane_id: switchy_uuid::Uuid,
) -> WorkerExecution {
    WorkerExecution {
        authority,
        local_session_id,
        local_pane_id,
        state: WorkerExecutionState::Ready,
        exit_code: None,
    }
}

fn execution_entry<'a>(
    executions: &'a BTreeMap<switchy_uuid::Uuid, WorkerRegistryEntry>,
    execution_id: &ExecutionId,
    generation: u64,
) -> Result<&'a WorkerRegistryEntry, WorkerServiceError> {
    let entry =
        executions
            .get(&execution_id.value)
            .ok_or_else(|| WorkerServiceError::NotFound {
                execution_id: execution_id.clone(),
            })?;
    require_entry_generation(entry, generation)?;
    Ok(entry)
}

const fn require_entry_generation(
    entry: &WorkerRegistryEntry,
    generation: u64,
) -> Result<(), WorkerServiceError> {
    if entry.execution.authority.generation == generation {
        Ok(())
    } else {
        Err(WorkerServiceError::StaleGeneration {
            expected: entry.execution.authority.generation,
            received: generation,
        })
    }
}

fn fingerprint(value: &impl serde::Serialize) -> Result<Vec<u8>, WorkerServiceError> {
    let encoded = bmux_plugin_sdk::encode_service_message(value).map_err(|error| {
        WorkerServiceError::InvalidRequest {
            reason: format!("worker request encoding failed: {error}"),
        }
    })?;
    Ok(switchy_digest::sha256(encoded).to_vec())
}

fn outcome_execution(outcome: RegistryOutcome) -> Result<WorkerExecution, WorkerServiceError> {
    match outcome {
        RegistryOutcome::Execution(execution) => Ok(*execution),
        RegistryOutcome::Mutation(_) | RegistryOutcome::Failed(_) => {
            Err(WorkerServiceError::CommandConflict)
        }
    }
}

fn outcome_mutation(
    outcome: RegistryOutcome,
) -> Result<bmux_cluster_plugin_api::cluster_types::WorkerMutationAck, WorkerServiceError> {
    match outcome {
        RegistryOutcome::Mutation(ack) => Ok(ack),
        RegistryOutcome::Failed(error) => Err(error),
        RegistryOutcome::Execution(_) => Err(WorkerServiceError::CommandConflict),
    }
}

fn registry_stats(
    executions: &BTreeMap<switchy_uuid::Uuid, WorkerRegistryEntry>,
) -> WorkerRegistryStats {
    WorkerRegistryStats {
        execution_count: executions.len().try_into().unwrap_or(u32::MAX),
    }
}

pub struct NodeSignatureLeaseVerifier<C> {
    caller: switchy_thread::sync::Arc<C>,
    local_node_id: crate::membership::NodeId,
    nodes: crate::consensus_network::ConsensusNodeRegistry,
}

impl<C> NodeSignatureLeaseVerifier<C> {
    #[must_use]
    pub const fn new(
        caller: switchy_thread::sync::Arc<C>,
        local_node_id: crate::membership::NodeId,
        nodes: crate::consensus_network::ConsensusNodeRegistry,
    ) -> Self {
        Self {
            caller,
            local_node_id,
            nodes,
        }
    }
}

impl<C> WorkerLeaseVerifier for NodeSignatureLeaseVerifier<C>
where
    C: crate::ClusterRuntimeOps + bmux_plugin::ServiceCaller + Send + Sync + 'static,
{
    fn check_signature(
        &self,
        authority: &WorkerAuthority,
        signed_payload: &[u8],
    ) -> Result<(), WorkerServiceError> {
        // A node id is its public key, so a forged lease costs no consensus read.
        crate::membership::verify_node_signature(
            &authority.issuer_node_id,
            signed_payload,
            &authority.lease_signature,
        )
        .map_err(|reason| WorkerServiceError::InvalidRequest {
            reason: format!("lease signature is invalid: {reason}"),
        })
    }

    async fn confirm(&self, authority: &WorkerAuthority) -> Result<u64, WorkerServiceError> {
        let control = crate::consensus_network::ControlServiceHandle::new(
            self.caller.clone(),
            self.local_node_id,
            self.nodes.clone(),
        );
        let view = control
            .read_linearizable_or_forward()
            .await
            .map_err(|error| WorkerServiceError::Unavailable {
                reason: format!("authoritative worker lease membership read failed: {error:?}"),
            })?;
        require_active_voter(
            view.members
                .iter()
                .find(|member| member.node_id == authority.issuer_node_id),
        )?;
        if authority.operation_class == WorkerOperationClass::Interactive {
            require_assigned(
                view.panes
                    .iter()
                    .find(|pane| pane.pane_id == authority.pane_id),
                authority,
            )?;
            self.require_leader_of_term(authority).await?;
        }
        Ok(view.revision)
    }

    fn recheck(
        &self,
        authority: &WorkerAuthority,
        revision: u64,
    ) -> Result<u64, WorkerServiceError> {
        let node = self.nodes.get(self.local_node_id).map_err(|reason| {
            WorkerServiceError::Unavailable {
                reason: format!("worker lease check failed: {reason}"),
            }
        })?;
        // This node may not have applied yet what the lease was verified against.
        if node.control_revision() <= revision {
            return Ok(revision);
        }
        node.with_applied(|state| {
            if state.revision <= revision {
                return Ok(revision);
            }
            require_active_voter(state.members.get(&authority.issuer_node_id))?;
            require_assigned(state.panes.get(&authority.pane_id.value), authority)?;
            Ok(state.revision)
        })
    }
}

impl<C: Send + Sync> NodeSignatureLeaseVerifier<C> {
    /// Interactive leases come from the leader of their term only (ADR-0002): one issuer a
    /// term is what gives them one order.
    async fn require_leader_of_term(
        &self,
        authority: &WorkerAuthority,
    ) -> Result<(), WorkerServiceError> {
        let unavailable = |reason: &str| WorkerServiceError::Unavailable {
            reason: format!("worker lease check failed: {reason}"),
        };
        let node = self
            .nodes
            .get(self.local_node_id)
            .map_err(|reason| unavailable(&reason))?;
        let mut status = node.status_watch();
        // A new leader's first message can still be on its way here.
        let known = status.wait_for(|now| {
            now.term.0 > authority.control_term
                || (now.term.0 == authority.control_term && now.leader.is_some())
        });
        let now = bmux_plugin_sdk::rt::time::timeout(LEADER_OF_TERM_WAIT, known)
            .await
            .map_err(|_| unavailable("this worker does not know the lease's term yet"))?
            .map_err(|_| unavailable("the consensus node stopped"))?
            .clone();
        if now.term.0 > authority.control_term {
            return Err(WorkerServiceError::StaleTerm {
                expected_minimum: now.term.0,
                received: authority.control_term,
            });
        }
        if now.leader.map(|leader| leader.to_string()).as_ref() != Some(&authority.issuer_node_id) {
            return Err(WorkerServiceError::AuthorityMismatch);
        }
        Ok(())
    }
}

/// Checks that a lease's `issuer` is an active voter.
///
/// One that is not says nothing about the command, which is to be sent again: a voter promoted
/// moments ago can lead before its record commits, and after one that no longer is a voter its
/// successor issues the next lease.
///
/// # Errors
///
/// Returns `unavailable` when it is not.
pub fn require_active_voter(
    issuer: Option<&bmux_cluster_plugin_api::cluster_types::ClusterMember>,
) -> Result<(), WorkerServiceError> {
    let active = issuer.is_some_and(|issuer| {
        issuer.state == bmux_cluster_plugin_api::cluster_types::ClusterMemberState::Active
            && issuer.capabilities.consensus_role
                == bmux_cluster_plugin_api::cluster_types::ClusterConsensusRole::Voter
    });
    if active {
        Ok(())
    } else {
        Err(WorkerServiceError::Unavailable {
            reason: "the issuer of the worker lease is not an active voter now".to_string(),
        })
    }
}

/// The committed assignment of the lease's pane is still the lease's execution generation.
fn require_assigned(
    pane: Option<&bmux_cluster_plugin_api::cluster_types::LogicalPaneRecord>,
    authority: &WorkerAuthority,
) -> Result<(), WorkerServiceError> {
    let assignment = pane
        .filter(|pane| pane.workspace_id == authority.workspace_id)
        .and_then(|pane| pane.execution.as_ref())
        .ok_or_else(|| WorkerServiceError::NotFound {
            execution_id: authority.execution_id.clone(),
        })?;
    if assignment.generation != authority.generation {
        return Err(WorkerServiceError::StaleGeneration {
            expected: assignment.generation,
            received: authority.generation,
        });
    }
    let (execution_id, worker) = (&authority.execution_id, &authority.audience_node_id);
    if assignment.execution_id != *execution_id || assignment.node_id != *worker {
        return Err(WorkerServiceError::AuthorityMismatch);
    }
    Ok(())
}

/// Generated worker-service provider around one private execution registry.
///
/// The registry owns all mutable worker execution state. This handle provides
/// process-monotonic lease timing and async trait adaptation.
const WORKER_REGISTRY_STORAGE_KEY: &str = "cluster.worker.registry.v1";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct StoredWorkerRegistry {
    version: u16,
    executions: Vec<WorkerExecution>,
}

#[derive(Clone)]
pub struct DurableWorkerRegistry<R, V, C> {
    registry: switchy_thread::sync::Arc<WorkerRegistry<R, V>>,
    caller: switchy_thread::sync::Arc<C>,
}

impl<R, V, C> DurableWorkerRegistry<R, V, C>
where
    R: WorkerPaneRuntime,
    V: WorkerLeaseVerifier,
    C: crate::ClusterRuntimeOps,
{
    #[must_use]
    pub const fn new(
        registry: switchy_thread::sync::Arc<WorkerRegistry<R, V>>,
        caller: switchy_thread::sync::Arc<C>,
    ) -> Self {
        Self { registry, caller }
    }

    /// Restores the durable authoritative inventory and reconciles it against
    /// the local pane runtime without launching, adopting, or deleting a pane.
    ///
    /// # Errors
    ///
    /// Returns corrupt-state, storage, authority, or registry failures.
    pub async fn restore_and_reconcile(&self) -> Result<WorkerRegistryStats, String> {
        let executions = self.load()?;
        self.registry
            .reconcile(executions)
            .await
            .map_err(|error| format!("worker registry reconciliation failed: {error:?}"))
    }

    /// Persists the canonical registry inventory after a successful mutation.
    ///
    /// # Errors
    ///
    /// Returns inventory, encoding, storage-key, or storage-write failures.
    pub fn persist(&self) -> Result<(), String> {
        let record = StoredWorkerRegistry {
            version: 1,
            executions: self
                .registry
                .inventory()
                .map_err(|error| format!("worker inventory failed: {error:?}"))?
                .executions,
        };
        let value = bmux_plugin_sdk::encode_service_message(&record)
            .map_err(|error| format!("worker registry encoding failed: {error}"))?;
        self.caller
            .storage_set(&bmux_plugin_sdk::StorageSetRequest::new(
                bmux_plugin_sdk::StorageKey::new(WORKER_REGISTRY_STORAGE_KEY)
                    .map_err(|error| format!("worker registry storage key failed: {error}"))?,
                value,
            ))
    }

    fn load(&self) -> Result<Vec<WorkerExecution>, String> {
        let response = self
            .caller
            .storage_get(&bmux_plugin_sdk::StorageGetRequest::new(
                bmux_plugin_sdk::StorageKey::new(WORKER_REGISTRY_STORAGE_KEY)
                    .map_err(|error| format!("worker registry storage key failed: {error}"))?,
            ))?;
        let Some(value) = response.value else {
            return Ok(Vec::new());
        };
        let record = bmux_plugin_sdk::decode_service_message::<StoredWorkerRegistry>(&value)
            .map_err(|error| format!("worker registry state is corrupt: {error}"))?;
        if record.version != 1 {
            return Err(format!(
                "unsupported worker registry version {}",
                record.version
            ));
        }
        Ok(record.executions)
    }
}

pub struct WorkerServiceHandle<R, V, C> {
    registry: switchy_thread::sync::Arc<WorkerRegistry<R, V>>,
    durable: Option<DurableWorkerRegistry<R, V, C>>,
    started_at: Instant,
}

impl<R, V, C> WorkerServiceHandle<R, V, C>
where
    R: WorkerPaneRuntime,
    V: WorkerLeaseVerifier,
{
    #[must_use]
    pub fn new(registry: WorkerRegistry<R, V>) -> Self {
        Self {
            registry: switchy_thread::sync::Arc::new(registry),
            durable: None,
            started_at: Instant::now(),
        }
    }

    #[must_use]
    pub fn from_durable(durable: DurableWorkerRegistry<R, V, C>) -> Self {
        Self {
            registry: durable.registry.clone(),
            durable: Some(durable),
            started_at: Instant::now(),
        }
    }

    #[must_use]
    pub const fn registry(&self) -> &switchy_thread::sync::Arc<WorkerRegistry<R, V>> {
        &self.registry
    }

    fn persist_after<T>(
        &self,
        result: Result<T, WorkerServiceError>,
    ) -> Result<T, WorkerServiceError>
    where
        C: crate::ClusterRuntimeOps,
    {
        let value = result?;
        if let Some(durable) = &self.durable {
            durable
                .persist()
                .map_err(|reason| WorkerServiceError::LocalRuntime { reason })?;
        }
        Ok(value)
    }

    fn monotonic_now_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

const fn launch_result(execution: WorkerExecution) -> WorkerLaunchResult {
    match execution.state {
        WorkerExecutionState::Launching => WorkerLaunchResult::Pending { execution },
        WorkerExecutionState::Ready
        | WorkerExecutionState::Exited
        | WorkerExecutionState::Unavailable
        | WorkerExecutionState::Quarantined
        | WorkerExecutionState::Closed => WorkerLaunchResult::Ready { execution },
    }
}

impl<R, V, C> bmux_cluster_plugin_api::cluster_worker_command::ClusterWorkerCommandService
    for WorkerServiceHandle<R, V, C>
where
    R: WorkerPaneRuntime + 'static,
    V: WorkerLeaseVerifier + 'static,
    C: crate::ClusterRuntimeOps + Send + Sync + 'static,
{
    fn accept_lease<'a>(
        &'a self,
        authority: WorkerAuthority,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<u64, WorkerServiceError>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.registry
                .accept_lease(&authority, self.monotonic_now_ms())
                .await
        })
    }

    fn launch<'a>(
        &'a self,
        command_id: CommandId,
        authority: WorkerAuthority,
        spec: bmux_cluster_plugin_api::cluster_types::WorkerLaunchSpec,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<WorkerLaunchResult, WorkerServiceError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.persist_after(
                self.registry
                    .launch(&command_id, authority, &spec, self.monotonic_now_ms())
                    .await
                    .map(launch_result),
            )
        })
    }

    fn adopt<'a>(
        &'a self,
        command_id: CommandId,
        authority: WorkerAuthority,
        spec: bmux_cluster_plugin_api::cluster_types::WorkerAdoptionSpec,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<WorkerLaunchResult, WorkerServiceError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.persist_after(
                self.registry
                    .adopt(&command_id, authority, &spec, self.monotonic_now_ms())
                    .await
                    .map(launch_result),
            )
        })
    }

    fn input<'a>(
        &'a self,
        command_id: CommandId,
        authority: WorkerAuthority,
        data: Vec<u8>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        bmux_cluster_plugin_api::cluster_types::WorkerMutationAck,
                        WorkerServiceError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.registry
                .input(&command_id, &authority, &data, self.monotonic_now_ms())
                .await
        })
    }

    fn resize<'a>(
        &'a self,
        command_id: CommandId,
        authority: WorkerAuthority,
        cols: u16,
        rows: u16,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        bmux_cluster_plugin_api::cluster_types::WorkerMutationAck,
                        WorkerServiceError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.registry
                .resize(&command_id, &authority, cols, rows, self.monotonic_now_ms())
                .await
        })
    }

    fn signal<'a>(
        &'a self,
        command_id: CommandId,
        authority: WorkerAuthority,
        signal: bmux_cluster_plugin_api::cluster_types::WorkerSignal,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        bmux_cluster_plugin_api::cluster_types::WorkerMutationAck,
                        WorkerServiceError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.registry
                .signal(&command_id, &authority, signal, self.monotonic_now_ms())
                .await
        })
    }

    fn restart<'a>(
        &'a self,
        command_id: CommandId,
        authority: WorkerAuthority,
        spec: bmux_cluster_plugin_api::cluster_types::WorkerLaunchSpec,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<WorkerLaunchResult, WorkerServiceError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.registry
                .restart(&command_id, authority, &spec, self.monotonic_now_ms())
                .await
                .map(launch_result)
        })
    }

    fn close<'a>(
        &'a self,
        command_id: CommandId,
        authority: WorkerAuthority,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        bmux_cluster_plugin_api::cluster_types::WorkerMutationAck,
                        WorkerServiceError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.registry
                .close(&command_id, &authority, self.monotonic_now_ms())
                .await
        })
    }

    fn reconcile<'a>(
        &'a self,
        executions: Vec<WorkerExecution>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<WorkerRegistryStats, WorkerServiceError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move { self.persist_after(self.registry.reconcile(executions).await) })
    }
}

impl<R, V, C> bmux_cluster_plugin_api::cluster_worker_state::ClusterWorkerStateService
    for WorkerServiceHandle<R, V, C>
where
    R: WorkerPaneRuntime + 'static,
    V: WorkerLeaseVerifier + 'static,
    C: crate::ClusterRuntimeOps + Send + Sync + 'static,
{
    fn get<'a>(
        &'a self,
        execution_id: ExecutionId,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<WorkerQueryResult, WorkerServiceError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move { self.registry.get(&execution_id) })
    }

    fn inventory<'a>(
        &'a self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = WorkerExecutionList> + Send + 'a>> {
        Box::pin(async move {
            self.registry.inventory().unwrap_or(WorkerExecutionList {
                executions: Vec::new(),
            })
        })
    }
}

pub trait WorkerLeaseVerifier: Send + Sync {
    /// Checks a lease's signature over the canonical authority fields excluding
    /// `lease_signature`, without a consensus read.
    ///
    /// # Errors
    ///
    /// Returns that the issuer the lease names did not sign it.
    fn check_signature(
        &self,
        authority: &WorkerAuthority,
        signed_payload: &[u8],
    ) -> Result<(), WorkerServiceError>;

    /// Confirms with a quorum a signed lease this worker has not accepted yet: its signer's
    /// authority, and for an interactive lease the assignment it names. Returns the control
    /// revision it holds at.
    ///
    /// # Errors
    ///
    /// Returns why the lease is refused, or that it could not be confirmed now.
    fn confirm(
        &self,
        authority: &WorkerAuthority,
    ) -> impl std::future::Future<Output = Result<u64, WorkerServiceError>> + Send;

    /// Checks a lease verified at control `revision` against the control state this node has
    /// applied since, without a consensus read, and returns the revision it holds at now.
    ///
    /// # Errors
    ///
    /// Returns why the lease no longer holds.
    fn recheck(
        &self,
        authority: &WorkerAuthority,
        revision: u64,
    ) -> Result<u64, WorkerServiceError>;
}

/// Proof that a lease's duration is admissible and its signature verified
/// ([`verify_lease`]): checked before the registry is locked, since the
/// issuer's membership is read from consensus.
pub struct VerifiedLease {
    /// The control revision the lease was found to hold at.
    revision: u64,
    /// How long verifying took: it counts against the lease.
    elapsed_ms: u64,
}

impl VerifiedLease {
    /// A lease whose signature the test accepts.
    #[cfg(test)]
    pub(crate) const fn assumed() -> Self {
        Self {
            revision: 0,
            elapsed_ms: 0,
        }
    }
}

/// Check a lease's duration and its issuer's signature.
///
/// # Errors
///
/// Returns a generated worker service error for an inadmissible duration, an
/// invalid signature or signer, or a failed consensus read.
pub async fn verify_lease(
    authority: &WorkerAuthority,
    verifier: &impl WorkerLeaseVerifier,
) -> Result<VerifiedLease, WorkerServiceError> {
    check_signature(authority, verifier)?;
    confirm_lease(authority, verifier).await
}

/// The part of [`verify_lease`] that needs no consensus read.
fn check_signature(
    authority: &WorkerAuthority,
    verifier: &impl WorkerLeaseVerifier,
) -> Result<(), WorkerServiceError> {
    validate_lease_duration(authority)?;
    let signed = canonical_unsigned_authority(authority)?;
    verifier.check_signature(authority, &signed)
}

/// The rest of [`verify_lease`], for a lease whose signature was checked.
async fn confirm_lease(
    authority: &WorkerAuthority,
    verifier: &impl WorkerLeaseVerifier,
) -> Result<VerifiedLease, WorkerServiceError> {
    let started = Instant::now();
    let revision = verifier.confirm(authority).await?;
    Ok(VerifiedLease {
        revision,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

fn validate_lease_duration(authority: &WorkerAuthority) -> Result<(), WorkerServiceError> {
    if authority.lease_duration_ms == 0
        || authority.lease_duration_ms > MAX_CONTROL_LEASE_DURATION_MS
    {
        return Err(WorkerServiceError::InvalidRequest {
            reason: format!("lease duration must be within 1..={MAX_CONTROL_LEASE_DURATION_MS} ms"),
        });
    }
    Ok(())
}

/// What was accepted for one execution at its highest term and sequence.
///
/// The leader gives leases of several holders (members typing into one pane) the same sequence
/// while nothing has to be fenced off, so none of them is older authority than another; it
/// advances the sequence when something has to be (see `worker_leases::LeaseLedger`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct AcceptedAuthority {
    term: u64,
    sequence: u64,
    leases: BTreeMap<switchy_uuid::Uuid, AcceptedLease>,
    /// The latest issue time among leases of this sequence no longer kept. The leader's issue
    /// times only grow within a term, so a lease not kept and no newer than this may be a
    /// replay of an expired one.
    forgotten_issued_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AcceptedLease {
    authority: WorkerAuthority,
    expires_monotonic_ms: u64,
    /// The control revision the lease last held at.
    revision: u64,
}

impl AcceptedAuthority {
    /// Refuses a lease of an earlier term or sequence than the accepted ones.
    fn refuse_older(&self, authority: &WorkerAuthority) -> Result<(), WorkerServiceError> {
        if (authority.control_term, authority.lease_sequence) < (self.term, self.sequence) {
            return Err(WorkerServiceError::StaleTerm {
                expected_minimum: self.term,
                received: authority.control_term,
            });
        }
        Ok(())
    }

    const fn new((term, sequence): (u64, u64)) -> Self {
        Self {
            term,
            sequence,
            leases: BTreeMap::new(),
            forgotten_issued_at_ms: None,
        }
    }

    fn forget(&mut self, forget: impl Fn(&AcceptedLease) -> bool) {
        let forgotten = &mut self.forgotten_issued_at_ms;
        self.leases.retain(|_, lease| {
            let drop = forget(lease);
            if drop {
                *forgotten = (*forgotten).max(Some(lease.authority.lease_issued_at_unix_ms));
            }
            !drop
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerExecutionAuthority {
    pub cluster_id: String,
    pub workspace_id: switchy_uuid::Uuid,
    pub pane_id: switchy_uuid::Uuid,
    pub execution_id: ExecutionId,
    pub generation: u64,
    pub local_node_id: String,
}

#[derive(Debug, Clone, Default)]
pub struct WorkerFenceState {
    accepted: BTreeMap<switchy_uuid::Uuid, AcceptedAuthority>,
}

impl WorkerFenceState {
    /// Validates one worker mutation and advances the per-execution fencing
    /// watermark only after signature and scope checks succeed.
    ///
    /// `monotonic_now_ms` must come from a process-local monotonic clock. A new
    /// process starts with an empty `WorkerFenceState`, invalidating old cached
    /// lease acceptance as required by the lease model. A lease expires its duration after
    /// it is first received here, however long verifying it took. Returns how many
    /// milliseconds it has left.
    ///
    /// # Errors
    ///
    /// Returns a generated worker service error for wrong scope, generation,
    /// audience, operation class, signature, stale term/sequence, or expiry.
    pub fn validate_mutation(
        &mut self,
        expected: &WorkerExecutionAuthority,
        authority: &WorkerAuthority,
        required_class: WorkerOperationClass,
        monotonic_now_ms: u64,
        verified: &VerifiedLease,
    ) -> Result<u64, WorkerServiceError> {
        validate_scope(expected, authority, required_class)?;
        validate_lease_duration(authority)?;
        let now_ms = monotonic_now_ms.saturating_add(verified.elapsed_ms);
        let rank = (authority.control_term, authority.lease_sequence);
        if let Some(accepted) = self.accepted.get_mut(&authority.execution_id.value) {
            accepted.refuse_older(authority)?;
            if rank == (accepted.term, accepted.sequence) {
                if let Some(lease) = accepted.leases.get_mut(&authority.lease_id) {
                    let remaining = accepted_remaining(lease, authority, now_ms)?;
                    lease.revision = lease.revision.max(verified.revision);
                    return Ok(remaining);
                }
                // Only interactive leases share a sequence.
                let interactive = WorkerOperationClass::Interactive;
                if authority.operation_class != interactive
                    || accepted
                        .leases
                        .values()
                        .any(|lease| lease.authority.operation_class != interactive)
                {
                    return Err(WorkerServiceError::AuthorityMismatch);
                }
                accepted.forget(|lease| lease.expires_monotonic_ms <= now_ms);
                if accepted.forgotten_issued_at_ms >= Some(authority.lease_issued_at_unix_ms) {
                    return Err(WorkerServiceError::LeaseExpired);
                }
            }
        }
        let expires_monotonic_ms = monotonic_now_ms.saturating_add(authority.lease_duration_ms);
        let remaining = expires_monotonic_ms.saturating_sub(now_ms);
        if remaining == 0 {
            return Err(WorkerServiceError::LeaseExpired);
        }
        let accepted = self
            .accepted
            .entry(authority.execution_id.value)
            .or_insert_with(|| AcceptedAuthority::new(rank));
        if rank != (accepted.term, accepted.sequence) {
            // Newer authority fences off every lease before it.
            *accepted = AcceptedAuthority::new(rank);
        }
        accepted.leases.insert(
            authority.lease_id,
            AcceptedLease {
                authority: authority.clone(),
                expires_monotonic_ms,
                revision: verified.revision,
            },
        );
        Ok(remaining)
    }

    /// The control revision an accepted lease last held at, or `None` for one not accepted
    /// here (or no longer), which has to be verified.
    ///
    /// # Errors
    ///
    /// Returns expiry, or a mismatch with what was accepted under the lease's id.
    pub fn accepted_revision(
        &self,
        authority: &WorkerAuthority,
        monotonic_now_ms: u64,
    ) -> Result<Option<u64>, WorkerServiceError> {
        self.accepted
            .get(&authority.execution_id.value)
            .and_then(|accepted| accepted.leases.get(&authority.lease_id))
            .map(|lease| {
                accepted_remaining(lease, authority, monotonic_now_ms).map(|_| lease.revision)
            })
            .transpose()
    }

    /// Refuses a lease that newer accepted authority fenced off.
    ///
    /// # Errors
    ///
    /// Returns that it is stale, with the accepted term.
    pub fn refuse_replaced(&self, authority: &WorkerAuthority) -> Result<(), WorkerServiceError> {
        self.accepted
            .get(&authority.execution_id.value)
            .map_or(Ok(()), |accepted| accepted.refuse_older(authority))
    }

    /// Stops accepting a lease, for good.
    pub fn revoke(&mut self, authority: &WorkerAuthority) {
        if let Some(accepted) = self.accepted.get_mut(&authority.execution_id.value) {
            accepted.forget(|lease| lease.authority.lease_id == authority.lease_id);
        }
    }
}

/// How long the accepted `lease` has left at `now_ms`, when `authority` is that very lease.
fn accepted_remaining(
    lease: &AcceptedLease,
    authority: &WorkerAuthority,
    now_ms: u64,
) -> Result<u64, WorkerServiceError> {
    // Its signature was verified for these exact fields only.
    if lease.authority != *authority {
        return Err(WorkerServiceError::AuthorityMismatch);
    }
    match lease.expires_monotonic_ms.saturating_sub(now_ms) {
        0 => Err(WorkerServiceError::LeaseExpired),
        remaining => Ok(remaining),
    }
}

impl WorkerFenceState {
    /// Checks an observe lease: in scope, of an allowed duration, issued recently enough (with
    /// slack for clock differences between nodes), signed by an active voter, and of no older a
    /// term than the last mutation accepted. It records nothing: observing is not ordered with
    /// mutations, so it never stales a mutation lease.
    ///
    /// # Errors
    ///
    /// Returns scope, duration, expiry, signature, or term failures.
    pub fn validate_observation(
        &self,
        expected: &WorkerExecutionAuthority,
        authority: &WorkerAuthority,
        now_unix_ms: u64,
        _verified: &VerifiedLease,
    ) -> Result<(), WorkerServiceError> {
        validate_scope(expected, authority, WorkerOperationClass::Observe)?;
        validate_lease_duration(authority)?;
        let expires = authority
            .lease_issued_at_unix_ms
            .saturating_add(authority.lease_duration_ms)
            .saturating_add(OBSERVE_CLOCK_SKEW_MS);
        if now_unix_ms >= expires {
            return Err(WorkerServiceError::LeaseExpired);
        }
        if let Some(previous) = self.accepted.get(&authority.execution_id.value)
            && authority.control_term < previous.term
        {
            return Err(WorkerServiceError::StaleTerm {
                expected_minimum: previous.term,
                received: authority.control_term,
            });
        }
        Ok(())
    }
}

/// Observes executions for a connection (`cluster-worker-stream`): the worker side of frame
/// replication, kept by the plugin for the service that names the caller's connection.
pub trait ExecutionObserver: Send + Sync {
    /// See [`WorkerRegistry::observe`].
    ///
    /// # Errors
    ///
    /// Returns lease, execution, or local runtime failures.
    fn observe<'a>(
        &'a self,
        client_id: switchy_uuid::Uuid,
        authorities: &'a [WorkerAuthority],
        max_history_lines: u32,
    ) -> ObservedFuture<'a>;
}

/// What [`ExecutionObserver::observe`] resolves to.
pub type ObservedFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<
                    Vec<bmux_cluster_plugin_api::cluster_types::ObservedExecution>,
                    WorkerServiceError,
                >,
            > + Send
            + 'a,
    >,
>;

impl<R, V, C> ExecutionObserver for WorkerServiceHandle<R, V, C>
where
    R: WorkerPaneRuntime,
    V: WorkerLeaseVerifier,
    C: Send + Sync,
{
    fn observe<'a>(
        &'a self,
        client_id: switchy_uuid::Uuid,
        authorities: &'a [WorkerAuthority],
        max_history_lines: u32,
    ) -> ObservedFuture<'a> {
        Box::pin(self.registry.observe(
            client_id,
            authorities,
            max_history_lines,
            crate::now_unix_ms(),
        ))
    }
}

fn validate_scope(
    expected: &WorkerExecutionAuthority,
    authority: &WorkerAuthority,
    required_class: WorkerOperationClass,
) -> Result<(), WorkerServiceError> {
    if authority.generation != expected.generation {
        return Err(WorkerServiceError::StaleGeneration {
            expected: expected.generation,
            received: authority.generation,
        });
    }
    if authority.cluster_id != expected.cluster_id
        || authority.workspace_id.value != expected.workspace_id
        || authority.pane_id.value != expected.pane_id
        || authority.execution_id != expected.execution_id
        || authority.audience_node_id != expected.local_node_id
        || authority.operation_class != required_class
        || authority.principal_id.trim().is_empty()
        || authority.issuer_node_id.trim().is_empty()
    {
        return Err(WorkerServiceError::AuthorityMismatch);
    }
    Ok(())
}

pub(crate) fn canonical_unsigned_authority(
    authority: &WorkerAuthority,
) -> Result<Vec<u8>, WorkerServiceError> {
    let mut unsigned = authority.clone();
    unsigned.lease_signature.clear();
    bmux_plugin_sdk::encode_service_message(&unsigned).map_err(|error| {
        WorkerServiceError::InvalidRequest {
            reason: format!("authority encoding failed: {error}"),
        }
    })
}

/// Recent command outcomes, for answering retries.
///
/// Each is kept for `retention_ms`, and at most `capacity` of them. One within its retention is never dropped to make room for another; the
/// new command is refused instead ([`Self::has_room`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerCommandDedup<T> {
    outcomes: BTreeMap<switchy_uuid::Uuid, (Vec<u8>, T)>,
    /// When each outcome was recorded, oldest first.
    recorded: VecDeque<(u64, switchy_uuid::Uuid)>,
    retention_ms: u64,
    capacity: usize,
}

impl<T: Clone> WorkerCommandDedup<T> {
    #[must_use]
    pub const fn new(retention_ms: u64, capacity: usize) -> Self {
        Self {
            outcomes: BTreeMap::new(),
            recorded: VecDeque::new(),
            retention_ms,
            capacity,
        }
    }

    /// The outcome recorded for `command_id`.
    ///
    /// # Errors
    ///
    /// Returns `command-conflict` when the id was used for another request.
    pub fn get(
        &self,
        command_id: &CommandId,
        fingerprint: &[u8],
    ) -> Result<Option<T>, WorkerServiceError> {
        match self.outcomes.get(&command_id.value) {
            None => Ok(None),
            Some((known, outcome)) if known == fingerprint => Ok(Some(outcome.clone())),
            Some(_) => Err(WorkerServiceError::CommandConflict),
        }
    }

    /// Drops outcomes past their retention, and returns whether `pending` more commands and
    /// one new one fit.
    pub fn has_room(&mut self, pending: usize, now_ms: u64) -> bool {
        while let Some((recorded_ms, id)) = self.recorded.front()
            && recorded_ms.saturating_add(self.retention_ms) <= now_ms
        {
            self.outcomes.remove(id);
            self.recorded.pop_front();
        }
        self.outcomes.len().saturating_add(pending) < self.capacity
    }

    /// Returns an existing idempotent outcome or records the newly computed
    /// one. Reusing a command ID with another fingerprint fails closed.
    ///
    /// # Errors
    ///
    /// Returns `command-conflict` when an ID is reused with another request.
    pub fn resolve(
        &mut self,
        command_id: &CommandId,
        fingerprint: Vec<u8>,
        now_ms: u64,
        compute: impl FnOnce() -> T,
    ) -> Result<T, WorkerServiceError> {
        if let Some(outcome) = self.get(command_id, &fingerprint)? {
            return Ok(outcome);
        }
        let outcome = compute();
        self.outcomes
            .insert(command_id.value, (fingerprint, outcome.clone()));
        // Commands finish out of order: keep the order `has_room` relies on.
        let now_ms = self
            .recorded
            .back()
            .map_or(now_ms, |(latest, _)| now_ms.max(*latest));
        self.recorded.push_back((now_ms, command_id.value));
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_cluster_plugin_api::cluster_types::{
        LogicalPaneId, WorkerAdoptionSpec, WorkerAuthority, WorkerLaunchSpec, WorkerOperationClass,
        WorkerSignal, WorkspaceId,
    };
    use switchy_thread::sync::Mutex as StdMutex;

    #[derive(Clone, Default)]
    struct FakePaneRuntime {
        calls: switchy_thread::sync::Arc<StdMutex<Vec<String>>>,
        existing:
            switchy_thread::sync::Arc<StdMutex<BTreeSet<(switchy_uuid::Uuid, switchy_uuid::Uuid)>>>,
        next: switchy_thread::sync::Arc<StdMutex<u128>>,
        /// Holds each launch until notified, when set.
        launch_gate: Option<switchy_thread::sync::Arc<switchy_async::sync::Notify>>,
    }

    impl FakePaneRuntime {
        fn binding(&self) -> (switchy_uuid::Uuid, switchy_uuid::Uuid) {
            let mut next = self.next.lock().unwrap();
            *next += 1;
            let binding = (
                switchy_uuid::Uuid::from_u128(100 + *next),
                switchy_uuid::Uuid::from_u128(200 + *next),
            );
            drop(next);
            self.existing.lock().unwrap().insert(binding);
            binding
        }
    }

    // A fake answers at once; the trait is async by signature.
    #[allow(clippy::unused_async_trait_impl)]
    impl WorkerPaneRuntime for FakePaneRuntime {
        async fn launch(
            &self,
            _authority: &WorkerAuthority,
            _spec: &WorkerLaunchSpec,
        ) -> Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError> {
            self.calls.lock().unwrap().push("launch".to_string());
            if let Some(gate) = &self.launch_gate {
                gate.notified().await;
            }
            Ok(self.binding())
        }

        async fn adopt(
            &self,
            _authority: &WorkerAuthority,
            spec: &WorkerAdoptionSpec,
        ) -> Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError> {
            self.calls.lock().unwrap().push("adopt".to_string());
            let binding = (spec.local_session_id, spec.local_pane_id);
            if self.existing.lock().unwrap().contains(&binding) {
                Ok(binding)
            } else {
                Err(WorkerServiceError::LocalRuntime {
                    reason: "local pane is missing".to_string(),
                })
            }
        }

        async fn input(
            &self,
            _session_id: switchy_uuid::Uuid,
            _pane_id: switchy_uuid::Uuid,
            _data: &[u8],
        ) -> Result<(), WorkerServiceError> {
            self.calls.lock().unwrap().push("input".to_string());
            Ok(())
        }

        async fn observe(
            &self,
            _client_id: switchy_uuid::Uuid,
            _targets: &[(switchy_uuid::Uuid, switchy_uuid::Uuid)],
            _max_history_lines: u32,
        ) -> Result<(), WorkerServiceError> {
            Ok(())
        }

        async fn resize(
            &self,
            _session_id: switchy_uuid::Uuid,
            _pane_id: switchy_uuid::Uuid,
            _cols: u16,
            _rows: u16,
        ) -> Result<(), WorkerServiceError> {
            self.calls.lock().unwrap().push("resize".to_string());
            Ok(())
        }

        async fn signal(
            &self,
            _session_id: switchy_uuid::Uuid,
            _pane_id: switchy_uuid::Uuid,
            _signal: WorkerSignal,
        ) -> Result<(), WorkerServiceError> {
            self.calls.lock().unwrap().push("signal".to_string());
            Ok(())
        }

        async fn restart(
            &self,
            _session_id: switchy_uuid::Uuid,
            _pane_id: switchy_uuid::Uuid,
            _spec: &WorkerLaunchSpec,
        ) -> Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError> {
            self.calls.lock().unwrap().push("restart".to_string());
            Ok(self.binding())
        }

        async fn close(
            &self,
            session_id: switchy_uuid::Uuid,
            pane_id: switchy_uuid::Uuid,
        ) -> Result<(), WorkerServiceError> {
            self.calls.lock().unwrap().push("close".to_string());
            self.existing.lock().unwrap().remove(&(session_id, pane_id));
            Ok(())
        }

        async fn contains(
            &self,
            session_id: switchy_uuid::Uuid,
            pane_id: switchy_uuid::Uuid,
        ) -> bool {
            self.existing
                .lock()
                .unwrap()
                .contains(&(session_id, pane_id))
        }
    }

    struct AcceptSignature;

    // A fake answers at once; the trait is async by signature.

    #[allow(clippy::unused_async_trait_impl)]
    impl WorkerLeaseVerifier for AcceptSignature {
        fn check_signature(
            &self,
            _: &WorkerAuthority,
            signed: &[u8],
        ) -> Result<(), WorkerServiceError> {
            assert!(!signed.is_empty(), "the signed payload is never empty");
            Ok(())
        }

        async fn confirm(&self, _: &WorkerAuthority) -> Result<u64, WorkerServiceError> {
            Ok(0)
        }

        fn recheck(&self, _: &WorkerAuthority, revision: u64) -> Result<u64, WorkerServiceError> {
            Ok(revision)
        }
    }

    fn expected() -> WorkerExecutionAuthority {
        WorkerExecutionAuthority {
            cluster_id: "cluster:test".to_string(),
            workspace_id: switchy_uuid::Uuid::from_u128(1),
            pane_id: switchy_uuid::Uuid::from_u128(2),
            execution_id: ExecutionId {
                value: switchy_uuid::Uuid::from_u128(3),
            },
            generation: 4,
            local_node_id: "node:local".to_string(),
        }
    }

    fn authority(term: u64, sequence: u64) -> WorkerAuthority {
        let expected = expected();
        WorkerAuthority {
            cluster_id: expected.cluster_id,
            workspace_id: WorkspaceId {
                value: expected.workspace_id,
            },
            pane_id: LogicalPaneId {
                value: expected.pane_id,
            },
            execution_id: expected.execution_id,
            generation: expected.generation,
            control_term: term,
            lease_sequence: sequence,
            operation_class: WorkerOperationClass::Interactive,
            principal_id: "principal:test".to_string(),
            issuer_node_id: "node:issuer".to_string(),
            audience_node_id: expected.local_node_id,
            lease_id: switchy_uuid::Uuid::from_u128(u128::from(term) << 64 | u128::from(sequence)),
            lease_issued_at_unix_ms: 1,
            lease_duration_ms: 5_000,
            lease_signature: vec![1],
        }
    }

    #[test]
    fn fencing_rejects_wrong_generation_scope_audience_and_class() {
        let expected = expected();
        for mutation in 0..4 {
            let mut candidate = authority(1, 1);
            match mutation {
                0 => candidate.generation = 3,
                1 => candidate.pane_id.value = switchy_uuid::Uuid::from_u128(99),
                2 => candidate.audience_node_id = "node:other".to_string(),
                3 => candidate.operation_class = WorkerOperationClass::Lifecycle,
                _ => unreachable!(),
            }
            let error = WorkerFenceState::default()
                .validate_mutation(
                    &expected,
                    &candidate,
                    WorkerOperationClass::Interactive,
                    10,
                    &VerifiedLease::assumed(),
                )
                .unwrap_err();
            assert!(matches!(
                error,
                WorkerServiceError::StaleGeneration { .. } | WorkerServiceError::AuthorityMismatch
            ));
        }
    }

    #[test]
    fn fencing_rejects_stale_terms_sequences_conflicts_and_expiry() {
        let expected = expected();
        let mut state = WorkerFenceState::default();
        state
            .validate_mutation(
                &expected,
                &authority(2, 3),
                WorkerOperationClass::Interactive,
                100,
                &VerifiedLease::assumed(),
            )
            .unwrap();
        assert!(matches!(
            state.validate_mutation(
                &expected,
                &authority(1, 4),
                WorkerOperationClass::Interactive,
                101,
                &VerifiedLease::assumed(),
            ),
            Err(WorkerServiceError::StaleTerm { .. })
        ));
        assert!(matches!(
            state.validate_mutation(
                &expected,
                &authority(2, 2),
                WorkerOperationClass::Interactive,
                101,
                &VerifiedLease::assumed(),
            ),
            Err(WorkerServiceError::StaleTerm { .. })
        ));
        // The same lease with other content was not what the signature was verified for.
        let mut conflicting = authority(2, 3);
        conflicting.principal_id = "principal:other".to_string();
        assert_eq!(
            state.validate_mutation(
                &expected,
                &conflicting,
                WorkerOperationClass::Interactive,
                101,
                &VerifiedLease::assumed(),
            ),
            Err(WorkerServiceError::AuthorityMismatch)
        );
        assert_eq!(
            state.validate_mutation(
                &expected,
                &authority(2, 3),
                WorkerOperationClass::Interactive,
                5_100,
                &VerifiedLease::assumed(),
            ),
            Err(WorkerServiceError::LeaseExpired)
        );
    }

    /// Holders of one sequence are accepted side by side, a replayed or lifecycle lease at it is
    /// not, and the next sequence ends them all.
    #[test]
    fn leases_of_one_sequence_are_shared_until_the_sequence_advances() {
        let expected = expected();
        let interactive = WorkerOperationClass::Interactive;
        let mut state = WorkerFenceState::default();
        let mut accept = |lease: &WorkerAuthority, class, now| {
            state.validate_mutation(&expected, lease, class, now, &VerifiedLease::assumed())
        };
        let lease = |id: u128, sequence, issued_at| {
            let mut lease = authority(2, sequence);
            lease.lease_id = switchy_uuid::Uuid::from_u128(id);
            lease.lease_issued_at_unix_ms = issued_at;
            lease
        };
        let (one, other) = (lease(1, 3, 10), lease(2, 3, 11));
        assert_eq!(accept(&one, interactive, 0), Ok(5_000));
        assert_eq!(accept(&other, interactive, 1_000), Ok(5_000));
        assert_eq!(accept(&one, interactive, 1_001), Ok(3_999));
        assert_eq!(accept(&other, interactive, 1_002), Ok(4_998));
        let mut lifecycle = lease(3, 3, 12);
        lifecycle.operation_class = WorkerOperationClass::Lifecycle;
        assert_eq!(
            accept(&lifecycle, WorkerOperationClass::Lifecycle, 1_003),
            Err(WorkerServiceError::AuthorityMismatch)
        );
        // Accepting a renewal forgets the expired lease; its replay is refused.
        assert_eq!(accept(&lease(4, 3, 13), interactive, 5_500), Ok(5_000));
        assert_eq!(
            accept(&one, interactive, 5_501),
            Err(WorkerServiceError::LeaseExpired)
        );
        assert_eq!(accept(&lease(5, 4, 14), interactive, 5_502), Ok(5_000));
        for fenced in [&other, &lease(4, 3, 13)] {
            assert!(matches!(
                accept(fenced, interactive, 5_503),
                Err(WorkerServiceError::StaleTerm { .. })
            ));
        }
    }

    #[test]
    fn higher_term_or_sequence_advances_fence_and_restart_forgets_leases() {
        let expected = expected();
        let mut state = WorkerFenceState::default();
        for lease in [authority(1, 1), authority(1, 2), authority(2, 1)] {
            state
                .validate_mutation(
                    &expected,
                    &lease,
                    WorkerOperationClass::Interactive,
                    10,
                    &VerifiedLease::assumed(),
                )
                .unwrap();
        }
        let mut restarted = WorkerFenceState::default();
        restarted
            .validate_mutation(
                &expected,
                &authority(1, 1),
                WorkerOperationClass::Interactive,
                20,
                &VerifiedLease::assumed(),
            )
            .unwrap();
    }

    #[switchy_async::test]
    async fn registry_launch_is_idempotent_across_command_and_recovery_retries() {
        let registry =
            WorkerRegistry::new("node:local", FakePaneRuntime::default(), AcceptSignature);
        let mut authority = authority(1, 1);
        authority.operation_class = WorkerOperationClass::Lifecycle;
        let command_id = CommandId {
            value: switchy_uuid::Uuid::from_u128(50),
        };
        let spec = WorkerLaunchSpec {
            program: Some("sh".to_string()),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
        };
        let first = registry
            .launch(&command_id, authority.clone(), &spec, 10)
            .await
            .unwrap();
        let replay = registry
            .launch(&command_id, authority.clone(), &spec, 11)
            .await
            .unwrap();
        assert_eq!(first, replay);
        let recovered = registry
            .launch(
                &CommandId {
                    value: switchy_uuid::Uuid::from_u128(51),
                },
                authority,
                &spec,
                12,
            )
            .await
            .unwrap();
        assert_eq!(first, recovered);
        assert_eq!(
            registry.runtime.calls.lock().unwrap().as_slice(),
            ["launch"]
        );
        assert_ne!(first.local_pane_id, first.authority.execution_id.value);
        assert!(matches!(
            registry.get(&first.authority.execution_id).unwrap(),
            WorkerQueryResult::Found { .. }
        ));
    }

    /// A launch retried under a fresh lease while the first is still being
    /// started waits; one whose caller gave up can be started again.
    #[switchy_async::test]
    async fn registry_starts_an_execution_once_when_launches_overlap() {
        let gate = switchy_thread::sync::Arc::new(switchy_async::sync::Notify::new());
        let registry = WorkerRegistry::new(
            "node:local",
            FakePaneRuntime {
                launch_gate: Some(gate.clone()),
                ..FakePaneRuntime::default()
            },
            AcceptSignature,
        );
        let lease = |sequence| {
            let mut authority = authority(1, sequence);
            authority.operation_class = WorkerOperationClass::Lifecycle;
            authority
        };
        let command_id = CommandId {
            value: switchy_uuid::Uuid::from_u128(50),
        };
        let spec = WorkerLaunchSpec {
            program: None,
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
        };
        let mut first = Box::pin(registry.launch(&command_id, lease(1), &spec, 10));
        std::future::poll_fn(|context| {
            assert!(first.as_mut().poll(context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(matches!(
            registry.launch(&command_id, lease(2), &spec, 11).await,
            Err(WorkerServiceError::Unavailable { .. })
        ));
        assert_eq!(registry.runtime.calls.lock().unwrap().len(), 1);

        drop(first);
        gate.notify_one();
        registry
            .launch(&command_id, lease(3), &spec, 12)
            .await
            .unwrap();
        assert_eq!(registry.runtime.calls.lock().unwrap().len(), 2);
    }

    /// Callers send a command again whose lease only cannot be confirmed now.
    #[test]
    fn an_issuer_that_is_no_voter_now_refuses_no_command_for_good() {
        assert!(matches!(
            require_active_voter(None),
            Err(WorkerServiceError::Unavailable { .. })
        ));
    }

    /// The attach client retries an input whose reply it lost with the same command id; the
    /// ingress issues each attempt a fresh lease. The worker applies it once and answers the
    /// retry with the first outcome; the same id with other input is still a conflict.
    #[switchy_async::test]
    async fn registry_input_retried_under_a_fresh_lease_is_applied_once() {
        let registry =
            WorkerRegistry::new("node:local", FakePaneRuntime::default(), AcceptSignature);
        let mut lifecycle = authority(1, 1);
        lifecycle.operation_class = WorkerOperationClass::Lifecycle;
        let execution = registry
            .launch(
                &CommandId {
                    value: switchy_uuid::Uuid::from_u128(51),
                },
                lifecycle,
                &WorkerLaunchSpec {
                    program: Some("sh".to_string()),
                    args: Vec::new(),
                    cwd: None,
                    env: Vec::new(),
                    cols: 80,
                    rows: 24,
                },
                10,
            )
            .await
            .unwrap();
        let mut first = execution.authority;
        first.operation_class = WorkerOperationClass::Interactive;
        first.lease_sequence = 2;
        first.lease_id = switchy_uuid::Uuid::from_u128(52);
        first.lease_issued_at_unix_ms = 20;
        let command = CommandId {
            value: switchy_uuid::Uuid::from_u128(53),
        };
        let applied = registry
            .input(&command, &first, b"typed\r", 11)
            .await
            .unwrap();
        let mut retry = first;
        retry.lease_sequence = 3;
        retry.lease_id = switchy_uuid::Uuid::from_u128(54);
        retry.lease_issued_at_unix_ms = 21;
        assert_eq!(
            registry
                .input(&command, &retry, b"typed\r", 12)
                .await
                .unwrap(),
            applied
        );
        assert!(matches!(
            registry.input(&command, &retry, b"other", 13).await,
            Err(WorkerServiceError::CommandConflict)
        ));
        let mut other_principal = retry;
        other_principal.principal_id = "principal:other".to_string();
        assert!(matches!(
            registry
                .input(&command, &other_principal, b"typed\r", 14)
                .await,
            Err(WorkerServiceError::CommandConflict)
        ));
        assert_eq!(
            registry.runtime.calls.lock().unwrap().as_slice(),
            ["launch", "input"]
        );
    }

    #[switchy_async::test]
    async fn registry_fences_mutations_before_calling_local_runtime() {
        let registry =
            WorkerRegistry::new("node:local", FakePaneRuntime::default(), AcceptSignature);
        let mut lifecycle = authority(1, 1);
        lifecycle.operation_class = WorkerOperationClass::Lifecycle;
        let execution = registry
            .launch(
                &CommandId {
                    value: switchy_uuid::Uuid::from_u128(51),
                },
                lifecycle,
                &WorkerLaunchSpec {
                    program: Some("sh".to_string()),
                    args: Vec::new(),
                    cwd: None,
                    env: Vec::new(),
                    cols: 80,
                    rows: 24,
                },
                10,
            )
            .await
            .unwrap();
        let mut interactive = execution.authority;
        interactive.operation_class = WorkerOperationClass::Interactive;
        interactive.lease_sequence = 2;
        interactive.lease_id = switchy_uuid::Uuid::from_u128(52);
        registry
            .input(
                &CommandId {
                    value: switchy_uuid::Uuid::from_u128(53),
                },
                &interactive,
                b"hello",
                11,
            )
            .await
            .unwrap();
        let mut stale = interactive;
        stale.generation -= 1;
        assert!(matches!(
            registry
                .input(
                    &CommandId {
                        value: switchy_uuid::Uuid::from_u128(54),
                    },
                    &stale,
                    b"bad",
                    12,
                )
                .await,
            Err(WorkerServiceError::StaleGeneration { .. })
        ));
        assert_eq!(
            registry.runtime.calls.lock().unwrap().as_slice(),
            ["launch", "input"]
        );
    }

    #[switchy_async::test]
    async fn registry_observation_and_reconciliation_classify_current_missing_and_orphaned() {
        fn lifecycle_like(authority: &WorkerAuthority) -> WorkerAuthority {
            let mut other = authority.clone();
            other.operation_class = WorkerOperationClass::Lifecycle;
            other
        }
        let registry =
            WorkerRegistry::new("node:local", FakePaneRuntime::default(), AcceptSignature);
        let mut lifecycle = authority(1, 1);
        lifecycle.operation_class = WorkerOperationClass::Lifecycle;
        let execution = registry
            .launch(
                &CommandId {
                    value: switchy_uuid::Uuid::from_u128(55),
                },
                lifecycle,
                &WorkerLaunchSpec {
                    program: Some("sh".to_string()),
                    args: Vec::new(),
                    cwd: None,
                    env: Vec::new(),
                    cols: 80,
                    rows: 24,
                },
                10,
            )
            .await
            .unwrap();
        // An observe lease names the execution's local pane; another class, or a lease issued too
        // long ago, observes nothing.
        let mut observe = authority(1, 2);
        observe.operation_class = WorkerOperationClass::Observe;
        let client = switchy_uuid::Uuid::from_u128(77);
        let observed = registry
            .observe(client, std::slice::from_ref(&observe), 0, 100)
            .await
            .unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].session_id, execution.local_session_id);
        assert_eq!(observed[0].pane_id, execution.local_pane_id);
        assert!(matches!(
            registry
                .observe(
                    client,
                    std::slice::from_ref(&lifecycle_like(&observe)),
                    0,
                    100
                )
                .await,
            Err(WorkerServiceError::AuthorityMismatch)
        ));
        assert!(matches!(
            registry
                .observe(client, std::slice::from_ref(&observe), 0, 1_000_000)
                .await,
            Err(WorkerServiceError::LeaseExpired)
        ));

        registry.reconcile(vec![execution.clone()]).await.unwrap();
        let WorkerQueryResult::Found { execution: current } =
            registry.get(&execution.authority.execution_id).unwrap()
        else {
            panic!("current execution should remain in registry");
        };
        assert_eq!(current.state, WorkerExecutionState::Ready);
        assert_eq!(current.authority, execution.authority);

        registry
            .runtime
            .existing
            .lock()
            .unwrap()
            .remove(&(execution.local_session_id, execution.local_pane_id));
        registry.reconcile(vec![execution.clone()]).await.unwrap();
        let WorkerQueryResult::Found { execution: missing } =
            registry.get(&execution.authority.execution_id).unwrap()
        else {
            panic!("execution should remain in registry");
        };
        assert_eq!(missing.state, WorkerExecutionState::Unavailable);
        assert_eq!(missing.authority, execution.authority);
        // Whoever would watch it is told, instead of waiting for a screen that never comes.
        assert!(matches!(
            registry.observe(client, &[observe], 0, 100).await,
            Err(WorkerServiceError::Unavailable { .. })
        ));
        assert_eq!(
            registry
                .reconcile(Vec::new())
                .await
                .unwrap()
                .execution_count,
            1
        );
        let WorkerQueryResult::Found { execution: orphan } =
            registry.get(&execution.authority.execution_id).unwrap()
        else {
            panic!("orphan should remain inspectable");
        };
        assert_eq!(orphan.state, WorkerExecutionState::Quarantined);
    }

    #[switchy_async::test]
    #[allow(clippy::too_many_lines)]
    async fn durable_worker_registry_restores_and_reconciles_after_restart() {
        #[derive(Default)]
        struct MemoryStorage {
            value: Mutex<Option<Vec<u8>>>,
        }

        // A fake answers at once; the trait is async by signature.
        #[allow(clippy::unused_async_trait_impl)]
        impl crate::ClusterRuntimeOps for MemoryStorage {
            async fn saved_hosts(&self) -> Result<std::collections::BTreeSet<String>, String> {
                Err("unused".to_string())
            }
            async fn probe_member(&self, _: crate::HealthProbe, _: &str) -> Result<(), String> {
                Err("unused".to_string())
            }
            fn storage_get(
                &self,
                _: &bmux_plugin_sdk::StorageGetRequest,
            ) -> Result<bmux_plugin_sdk::StorageGetResponse, String> {
                Ok(bmux_plugin_sdk::StorageGetResponse {
                    value: self.value.lock().unwrap().clone(),
                })
            }
            fn storage_set(
                &self,
                request: &bmux_plugin_sdk::StorageSetRequest,
            ) -> Result<(), String> {
                *self.value.lock().unwrap() = Some(request.value.clone());
                Ok(())
            }
        }

        let storage = switchy_thread::sync::Arc::new(MemoryStorage::default());
        let runtime = FakePaneRuntime::default();
        let registry = switchy_thread::sync::Arc::new(WorkerRegistry::new(
            "node:local",
            runtime.clone(),
            AcceptSignature,
        ));
        let mut lifecycle = authority(1, 1);
        lifecycle.operation_class = WorkerOperationClass::Lifecycle;
        let execution = registry
            .launch(
                &CommandId {
                    value: switchy_uuid::Uuid::from_u128(90),
                },
                lifecycle,
                &WorkerLaunchSpec {
                    program: Some("sh".to_string()),
                    args: Vec::new(),
                    cwd: None,
                    env: Vec::new(),
                    cols: 80,
                    rows: 24,
                },
                1,
            )
            .await
            .unwrap();
        let durable = DurableWorkerRegistry::new(registry, storage.clone());
        durable.persist().unwrap();

        let restored = switchy_thread::sync::Arc::new(WorkerRegistry::new(
            "node:local",
            runtime,
            AcceptSignature,
        ));
        let durable = DurableWorkerRegistry::new(restored.clone(), storage);
        let stats = durable.restore_and_reconcile().await.unwrap();
        assert_eq!(stats.execution_count, 1);
        let WorkerQueryResult::Found {
            execution: recovered,
        } = restored.get(&execution.authority.execution_id).unwrap()
        else {
            panic!("execution should restore");
        };
        assert_eq!(recovered.state, WorkerExecutionState::Ready);
        assert_eq!(recovered.authority, execution.authority);
    }

    #[test]
    fn worker_command_dedup_replays_identical_outcomes_and_rejects_conflicts() {
        let id = CommandId {
            value: switchy_uuid::Uuid::from_u128(1),
        };
        let mut dedup = WorkerCommandDedup::new(100, 2);
        assert_eq!(dedup.resolve(&id, vec![1], 0, || 7).unwrap(), 7);
        assert_eq!(dedup.resolve(&id, vec![1], 1, || 8).unwrap(), 7);
        assert_eq!(
            dedup.resolve(&id, vec![2], 1, || 9),
            Err(WorkerServiceError::CommandConflict)
        );
    }

    /// Room is made only by outcomes past their retention, and commands under way count.
    #[test]
    fn worker_command_dedup_is_bounded_and_keeps_what_is_within_retention() {
        let id = |value| CommandId {
            value: switchy_uuid::Uuid::from_u128(value),
        };
        let mut dedup = WorkerCommandDedup::new(100, 2);
        assert!(!dedup.has_room(2, 0));
        dedup.resolve(&id(1), vec![1], 0, || 1).unwrap();
        dedup.resolve(&id(2), vec![1], 50, || 2).unwrap();
        assert!(!dedup.has_room(0, 99));
        assert_eq!(dedup.get(&id(1), &[1]).unwrap(), Some(1));
        assert!(dedup.has_room(0, 100));
        assert_eq!(dedup.get(&id(1), &[1]).unwrap(), None);
        assert_eq!(dedup.get(&id(2), &[1]).unwrap(), Some(2));
    }

    /// Hours of typing: memory follows the retention window, not how much was typed, and a
    /// retry within the window is still applied once.
    #[switchy_async::test]
    async fn registry_memory_stays_bounded_over_a_long_input_run() {
        const KEYS: u64 = 200_000;
        const KEY_INTERVAL_MS: u64 = 50;
        let registry =
            WorkerRegistry::new("node:local", FakePaneRuntime::default(), AcceptSignature);
        launch_for_input(&registry).await;
        let mut lease = authority(1, 2);
        let mut now = 0;
        for key in 0..KEYS {
            now = 10 + key * KEY_INTERVAL_MS;
            if key % 30 == 0 {
                lease.lease_id = switchy_uuid::Uuid::from_u128(u128::from(key) + 1);
                lease.lease_issued_at_unix_ms = key + 1;
                registry.accept_lease(&lease, now).await.unwrap();
            }
            let command = CommandId {
                value: switchy_uuid::Uuid::from_u128(1_000 + u128::from(key)),
            };
            registry.input(&command, &lease, b"k", now).await.unwrap();
        }
        let applied = registry.runtime.calls.lock().unwrap().len();
        for key in [KEYS - 1, KEYS - 5_000] {
            let command = CommandId {
                value: switchy_uuid::Uuid::from_u128(1_000 + u128::from(key)),
            };
            registry.input(&command, &lease, b"k", now).await.unwrap();
        }
        assert_eq!(registry.runtime.calls.lock().unwrap().len(), applied);
        let inner = registry.lock().unwrap();
        let window = usize::try_from(INTERACTIVE_OUTCOME_RETENTION_MS / KEY_INTERVAL_MS).unwrap();
        assert!(inner.interactive_outcomes.outcomes.len() <= window + 1);
        assert_eq!(
            inner.interactive_outcomes.recorded.len(),
            inner.interactive_outcomes.outcomes.len()
        );
        assert!(inner.applying.is_empty());
        let leases: usize = inner
            .fence
            .accepted
            .values()
            .map(|accepted| accepted.leases.len())
            .sum();
        assert!(leases <= 5, "{leases} leases kept");
        drop(inner);
    }

    /// Confirms leases while the cluster has a quorum, and waits for one without. Signatures are
    /// `[1]`, and it knows one voter.
    #[derive(Default)]
    struct NeedsQuorum {
        lost: std::sync::atomic::AtomicBool,
    }

    impl WorkerLeaseVerifier for NeedsQuorum {
        fn check_signature(
            &self,
            authority: &WorkerAuthority,
            _: &[u8],
        ) -> Result<(), WorkerServiceError> {
            if authority.lease_signature == [1] {
                Ok(())
            } else {
                Err(WorkerServiceError::InvalidRequest {
                    reason: "forged".to_string(),
                })
            }
        }

        async fn confirm(&self, _: &WorkerAuthority) -> Result<u64, WorkerServiceError> {
            if self.lost.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            Ok(0)
        }

        fn recheck(
            &self,
            authority: &WorkerAuthority,
            revision: u64,
        ) -> Result<u64, WorkerServiceError> {
            if authority.issuer_node_id == "node:issuer" {
                Ok(revision)
            } else {
                Err(WorkerServiceError::Unavailable {
                    reason: "no voter".to_string(),
                })
            }
        }
    }

    /// A key can come with a lease that a newer one has just replaced, or that this worker does
    /// not know. Without a quorum it is refused in time, not held until there is one again.
    #[tokio::test]
    async fn without_a_quorum_input_under_no_accepted_lease_is_refused_in_time() {
        let registry = WorkerRegistry::new(
            "node:local",
            FakePaneRuntime::default(),
            NeedsQuorum::default(),
        );
        launch_for_input(&registry).await;
        let (replaced, newer) = (authority(3, 1), authority(5, 1));
        registry.accept_lease(&replaced, 10).await.unwrap();
        registry.accept_lease(&newer, 11).await.unwrap();
        registry
            .verifier
            .lost
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let command = CommandId {
            value: switchy_uuid::Uuid::from_u128(61),
        };
        let guard = Duration::from_secs(10);

        let refused = tokio::time::timeout(guard, registry.input(&command, &replaced, b"k", 12))
            .await
            .expect("a replaced lease needs no quorum to be refused");
        assert_eq!(
            refused.unwrap_err(),
            WorkerServiceError::StaleTerm {
                expected_minimum: 5,
                received: 3
            }
        );

        // Who did not sign as a voter does not learn the term.
        let mut forged = replaced.clone();
        forged.lease_signature = vec![2];
        let refused = registry.input(&command, &forged, b"k", 12).await;
        assert!(
            matches!(refused, Err(WorkerServiceError::InvalidRequest { .. })),
            "{refused:?}"
        );
        let mut stranger = replaced.clone();
        stranger.issuer_node_id = "node:stranger".to_string();
        stranger.lease_duration_ms = 50;
        let refused = tokio::time::timeout(guard, registry.input(&command, &stranger, b"k", 12))
            .await
            .expect("confirming ends with the lease");
        assert!(
            matches!(refused, Err(WorkerServiceError::Unavailable { .. })),
            "{refused:?}"
        );

        let mut unknown = authority(5, 2);
        unknown.lease_duration_ms = 50;
        let refused = tokio::time::timeout(guard, registry.input(&command, &unknown, b"k", 13))
            .await
            .expect("confirming ends with the lease");
        assert!(
            matches!(refused, Err(WorkerServiceError::Unavailable { .. })),
            "{refused:?}"
        );

        // The accepted one goes on, and neither refusal counts as the command's outcome.
        registry.input(&command, &newer, b"k", 14).await.unwrap();
    }

    /// Launches the execution of [`expected`] with a lifecycle lease at (1, 1).
    async fn launch_for_input<V: WorkerLeaseVerifier>(
        registry: &WorkerRegistry<FakePaneRuntime, V>,
    ) {
        let mut lifecycle = authority(1, 1);
        lifecycle.operation_class = WorkerOperationClass::Lifecycle;
        registry
            .launch(
                &CommandId {
                    value: switchy_uuid::Uuid::from_u128(51),
                },
                lifecycle,
                &WorkerLaunchSpec {
                    program: Some("sh".to_string()),
                    args: Vec::new(),
                    cwd: None,
                    env: Vec::new(),
                    cols: 80,
                    rows: 24,
                },
                0,
            )
            .await
            .unwrap();
    }
}
