//! Interactive worker leases (ADR-0002): the leader issues them, an ingress keeps and renews
//! the ones it types under.
//!
//! One term has one leader, so its leases have one order whichever ingress asks for them and
//! however often an ingress restarts. An ingress hands the worker each lease before it uses it,
//! while the previous one still holds, so steady typing waits for no consensus read and goes on
//! through a loss of quorum shorter than what is left of the lease.

use crate::consensus_network::ControlServiceHandle;
use crate::endpoint::EndpointDispatchClient;
use bmux_cluster_plugin_api::cluster_types::{
    ClusterMember, ClusterMemberState, ControlCommandError, ControlResourceKind,
    ControlServiceError, ControlStateView, ExecutionId, WorkerAuthority, WorkerLeaseGrant,
    WorkerLeaseRequest, WorkerOperationClass, WorkerServiceError, WorkspaceId,
};
use bmux_plugin::ServiceCaller;
use bmux_plugin_sdk::rt::time::{Instant, sleep, sleep_until, timeout, timeout_at};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::Duration;
use switchy_async::sync::watch;
use switchy_thread::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// When a lease in use is renewed, or earlier over links on which acquiring one takes long. What
/// is left of it then (3.5 s) bridges a leader election.
const RENEW_AFTER: Duration = Duration::from_millis(1_500);
const RENEW_RETRY: Duration = Duration::from_millis(250);
/// How long after the last input a lease is still renewed, so a pause in typing costs nothing.
const KEEP_WARM: Duration = Duration::from_secs(30);
/// A lease this close to its end is not used: it could expire on its way to the worker.
const EXPIRY_MARGIN: Duration = Duration::from_millis(100);
/// How long input waits for a lease when none was held: the longest lease plus a second, by
/// which ADR-0008 wants a loss of quorum reported.
const ACQUIRE_WAIT: Duration = Duration::from_secs(6);
/// How long it waits when a lease it held ran out unrenewed. The acquisition goes on.
const LAPSED_WAIT: Duration = Duration::from_secs(1);
/// Ends an acquisition that hangs, so that a new one begins.
const ACQUISITION_LIMIT: Duration = Duration::from_secs(20);

/// The order of the leases a node issues while it leads.
///
/// Interactive leases of one execution share a sequence, so that several members can type in
/// turn, until something has to be fenced off: a lifecycle lease, a new generation, a member
/// that is no longer active, or a new term. The next lease then gets a higher sequence, which
/// ends every one before it at the worker.
#[derive(Debug, Default)]
pub struct LeaseLedger {
    term: u64,
    /// The last sequence issued.
    sequence: u64,
    /// The last issue time given out: strictly increasing, so a worker can tell a replay.
    issued_at_ms: u64,
    active_members: BTreeSet<String>,
    /// The generation and sequence interactive leases of an execution are issued at.
    interactive: BTreeMap<switchy_uuid::Uuid, (u64, u64)>,
}

impl LeaseLedger {
    /// A sequence above every one issued before.
    pub const fn next(&mut self) -> u64 {
        self.sequence = self.sequence.saturating_add(1);
        self.sequence
    }

    /// The sequence of a lifecycle lease: later interactive leases of `execution` rank above it.
    pub fn next_lifecycle(&mut self, execution: &ExecutionId) -> u64 {
        self.interactive.remove(&execution.value);
        self.next()
    }

    /// The sequence and issue time of an interactive lease, given the quorum-confirmed `view`.
    fn next_interactive(
        &mut self,
        term: u64,
        view: &ControlStateView,
        (execution, generation): (&ExecutionId, u64),
        now_ms: u64,
    ) -> (u64, u64) {
        let active = view
            .members
            .iter()
            .filter(|member| member.state == ClusterMemberState::Active)
            .map(|member| member.node_id.clone())
            .collect();
        if term != self.term || !self.active_members.is_subset(&active) {
            self.interactive.clear();
        }
        self.term = term;
        self.active_members = active;
        // Only executions still assigned are remembered.
        let assigned: BTreeSet<_> = view
            .panes
            .iter()
            .filter_map(|pane| pane.execution.as_ref())
            .map(|assignment| assignment.execution_id.value)
            .collect();
        self.interactive.retain(|id, _| assigned.contains(id));
        let sequence = match self.interactive.get(&execution.value) {
            Some((known, sequence)) if *known == generation => *sequence,
            _ => {
                let sequence = self.next();
                self.interactive
                    .insert(execution.value, (generation, sequence));
                sequence
            }
        };
        self.issued_at_ms = now_ms.max(self.issued_at_ms.saturating_add(1));
        (sequence, self.issued_at_ms)
    }

    /// Issues an interactive lease signed by `identity`, this node, which leads `term`, from
    /// the state `view` its quorum confirmed.
    ///
    /// # Errors
    ///
    /// Refuses a requester or worker that is not active, and an execution generation that is
    /// not the assigned one.
    pub fn issue(
        &mut self,
        identity: &crate::membership::NodeIdentity,
        term: u64,
        view: &ControlStateView,
        requester: &str,
        request: &WorkerLeaseRequest,
        now_ms: u64,
    ) -> Result<(WorkerAuthority, ClusterMember), ControlServiceError> {
        let rejected = |error| ControlServiceError::Rejected { error };
        let member = |node_id: &str| {
            view.members.iter().find(|member| {
                member.node_id == node_id && member.state == ClusterMemberState::Active
            })
        };
        if member(requester).is_none() {
            return Err(rejected(ControlCommandError::MemberInactive {
                node_id: requester.to_string(),
            }));
        }
        let (pane, assignment) = view
            .panes
            .iter()
            .filter(|pane| pane.workspace_id == request.workspace_id)
            .find_map(|pane| {
                let assignment = pane.execution.as_ref()?;
                (assignment.execution_id == request.execution_id
                    && assignment.generation == request.generation)
                    .then_some((pane, assignment))
            })
            .ok_or_else(|| {
                rejected(ControlCommandError::NotFound {
                    resource: ControlResourceKind::Execution,
                    id: request.execution_id.value.to_string(),
                })
            })?;
        let worker = member(&assignment.node_id)
            .filter(|member| member.capabilities.worker)
            .ok_or_else(|| ControlServiceError::RuntimeUnavailable {
                reason: format!(
                    "assigned node {} is not an active worker",
                    assignment.node_id
                ),
            })?;
        let (lease_sequence, issued_at_ms) = self.next_interactive(
            term,
            view,
            (&request.execution_id, request.generation),
            now_ms,
        );
        let mut authority = WorkerAuthority {
            cluster_id: view.cluster_id.clone(),
            workspace_id: request.workspace_id.clone(),
            pane_id: pane.pane_id.clone(),
            execution_id: request.execution_id.clone(),
            generation: request.generation,
            control_term: term,
            lease_sequence,
            operation_class: WorkerOperationClass::Interactive,
            principal_id: request.principal_id.clone(),
            issuer_node_id: identity.node_id().to_string(),
            audience_node_id: assignment.node_id.clone(),
            lease_id: crate::ids::new_uuid(),
            lease_issued_at_unix_ms: issued_at_ms,
            lease_duration_ms: crate::worker_runtime::MAX_CONTROL_LEASE_DURATION_MS,
            lease_signature: Vec::new(),
        };
        let payload =
            crate::worker_runtime::canonical_unsigned_authority(&authority).map_err(|error| {
                ControlServiceError::Internal {
                    reason: format!("worker lease encoding failed: {error:?}"),
                }
            })?;
        authority.lease_signature = identity.sign(&payload);
        Ok((authority, worker.clone()))
    }
}

/// One principal typing into one execution generation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LeaseKey {
    pub workspace_id: switchy_uuid::Uuid,
    pub execution_id: switchy_uuid::Uuid,
    pub generation: u64,
    pub principal_id: String,
}

/// A lease its worker accepted.
#[derive(Debug, Clone)]
pub struct HeldLease {
    pub endpoint: String,
    pub authority: WorkerAuthority,
    worker: ClusterMember,
    acquired_at: Instant,
    expires_at: Instant,
    /// How long acquiring it took, from asking the leader to the worker's answer.
    acquisition: Duration,
    /// The control revision the assignment was last seen at.
    revision: u64,
}

impl HeldLease {
    /// When to begin acquiring the next one, so that it is there before this one ends: over a
    /// slow link that is right away.
    fn renew_at(&self) -> Instant {
        let acquisition = self.acquisition + self.acquisition / 4 + RENEW_RETRY + EXPIRY_MARGIN;
        let latest = self
            .expires_at
            .checked_sub(acquisition)
            .unwrap_or(self.acquired_at);
        latest.min(self.acquired_at + RENEW_AFTER)
    }
}

/// The lease one principal types under, and the task that acquires and renews it.
///
/// Input only waits for that task. An acquisition goes on when the input that asked for it gives
/// up, so its retry finds the lease however slow the links are.
struct LeaseSlot {
    state: Mutex<SlotState>,
    /// Counts the acquisitions that ended.
    ended: watch::Sender<u64>,
    /// Wakes the task when input wants a lease before the renewal is due.
    wake: switchy_async::sync::Notify,
}

struct SlotState {
    held: Option<HeldLease>,
    last_used: Instant,
    /// Whether the last lease ran out because it could not be renewed.
    lapsed: bool,
    /// Whether the slot's task runs.
    running: bool,
    /// Whether input waits for a lease.
    wanted: bool,
    /// Why the last acquisition left the slot without a lease.
    failure: Option<WorkerServiceError>,
}

impl LeaseSlot {
    fn new() -> Self {
        Self {
            state: Mutex::new(SlotState {
                held: None,
                last_used: Instant::now(),
                lapsed: false,
                running: false,
                wanted: false,
                failure: None,
            }),
            ended: watch::channel(0).0,
            wake: switchy_async::sync::Notify::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks for a lease. Returns whether the slot's task has to be started, and how long input
    /// waits.
    fn want(&self) -> (bool, Duration) {
        let mut state = self.state();
        state.wanted = true;
        let start = !std::mem::replace(&mut state.running, true);
        // One still held but not usable is about to run out.
        let wait = if state.lapsed || state.held.is_some() {
            LAPSED_WAIT
        } else {
            ACQUIRE_WAIT
        };
        drop(state);
        self.wake.notify_one();
        (start, wait)
    }

    /// When the task acquires the next lease, or `None` when it is no longer needed and ends.
    fn next_acquisition(&self) -> Option<Instant> {
        let now = Instant::now();
        let mut state = self.state();
        if state.held.as_ref().is_some_and(|held| {
            now >= held.expires_at || (!state.wanted && state.last_used.elapsed() > KEEP_WARM)
        }) {
            state.held = None;
            // It ran out in the pause after a renewal that failed.
            state.lapsed |= state.failure.is_some();
        }
        let next = state
            .held
            .as_ref()
            .map_or_else(|| state.wanted.then_some(now), |held| Some(held.renew_at()));
        state.running = next.is_some();
        drop(state);
        next
    }

    /// Takes in how an acquisition ended. Returns whether the task goes on.
    fn finish(&self, acquired: Result<HeldLease, WorkerServiceError>) -> bool {
        let mut state = self.state();
        match acquired {
            Ok(held) => {
                state.held = Some(held);
                state.lapsed = false;
                state.failure = None;
            }
            Err(error) => {
                // Without the execution, or without this node's right to type, there is
                // nothing to bridge.
                let over = matches!(
                    error,
                    WorkerServiceError::NotFound { .. }
                        | WorkerServiceError::StaleGeneration { .. }
                        | WorkerServiceError::InvalidRequest { .. }
                );
                let expired = state
                    .held
                    .as_ref()
                    .is_some_and(|held| Instant::now() >= held.expires_at);
                if over || expired {
                    state.held = None;
                    state.lapsed |= !over;
                }
                state.failure = Some(error);
            }
        }
        state.wanted = false;
        state.running = state.held.is_some();
        let goes_on = state.running;
        drop(state);
        self.ended.send_modify(|ended| *ended += 1);
        goes_on
    }
}

/// The leases this ingress types under.
pub struct LeaseKeeper<C> {
    caller: Arc<C>,
    local_node_id: crate::membership::NodeId,
    control: Arc<ControlServiceHandle<C>>,
    slots: Mutex<BTreeMap<LeaseKey, Arc<LeaseSlot>>>,
}

impl<C> LeaseKeeper<C> {
    #[must_use]
    pub fn new(
        caller: Arc<C>,
        local_node_id: crate::membership::NodeId,
        control: Arc<ControlServiceHandle<C>>,
    ) -> Self {
        Self {
            caller,
            local_node_id,
            control,
            slots: Mutex::default(),
        }
    }

    fn slots(&self) -> MutexGuard<'_, BTreeMap<LeaseKey, Arc<LeaseSlot>>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn slot(&self, key: &LeaseKey) -> Arc<LeaseSlot> {
        let mut slots = self.slots();
        if let Some(slot) = slots.get(key) {
            return slot.clone();
        }
        // Slots nobody types under any more go when another begins.
        slots.retain(|_, slot| Arc::strong_count(slot) > 1 || slot.state().running);
        let slot = Arc::new(LeaseSlot::new());
        slots.insert(key.clone(), slot.clone());
        slot
    }

    /// Stops using a lease its worker refused.
    pub fn discard(&self, key: &LeaseKey, authority: &WorkerAuthority) {
        let slot = self.slots().get(key).cloned();
        if let Some(slot) = slot {
            let mut state = slot.state();
            if state
                .held
                .as_ref()
                .is_some_and(|held| held.authority.lease_id == authority.lease_id)
            {
                state.held = None;
            }
        }
    }
}

impl<C> LeaseKeeper<C>
where
    C: ServiceCaller + crate::ClusterRuntimeOps + Send + Sync + 'static,
{
    /// The lease to send input under now. Waits only when none is held, also through failures
    /// that can pass: the next leader issues one once it is elected.
    ///
    /// # Errors
    ///
    /// Returns why the leader or the worker refused one, or that none could be had in time; it
    /// is still being acquired then, and a retry may find it.
    pub async fn lease(self: &Arc<Self>, key: &LeaseKey) -> Result<HeldLease, WorkerServiceError> {
        let slot = self.slot(key);
        if let Some(held) = self.usable(&slot, key) {
            return Ok(held);
        }
        let mut deadline = None;
        loop {
            let mut ended = slot.ended.subscribe();
            // One acquired before the subscription is not announced again.
            if let Some(held) = self.usable(&slot, key) {
                return Ok(held);
            }
            let (start, wait) = slot.want();
            let deadline = *deadline.get_or_insert_with(|| Instant::now() + wait);
            if start {
                let task = Self::keep(Arc::downgrade(self), key.clone(), slot.clone());
                drop(bmux_plugin_sdk::rt::spawn(task));
            }
            let unavailable = |reason: &str| WorkerServiceError::Unavailable {
                reason: reason.to_string(),
            };
            match timeout_at(deadline, ended.changed()).await {
                Ok(Ok(())) => {
                    if let Some(held) = self.usable(&slot, key) {
                        return Ok(held);
                    }
                    let failure = slot.state().failure.clone();
                    let error =
                        failure.unwrap_or_else(|| unavailable("the control lease no longer holds"));
                    if !can_pass(&error) || Instant::now() + RENEW_RETRY >= deadline {
                        return Err(error);
                    }
                    sleep(RENEW_RETRY).await;
                }
                Ok(Err(_)) => return Err(unavailable("the control lease is no longer kept")),
                Err(_) => {
                    return Err(unavailable(
                        "no control lease yet: the cluster has no quorum, or its leader or the \
                         worker is slow to answer",
                    ));
                }
            }
        }
    }

    /// The held lease, unless it is about to expire or what this node has applied since shows
    /// that it no longer holds.
    fn usable(&self, slot: &LeaseSlot, key: &LeaseKey) -> Option<HeldLease> {
        let node = self.control.active().ok();
        let mut state = slot.state();
        state.last_used = Instant::now();
        let mut held = state.held.clone()?;
        if Instant::now() + EXPIRY_MARGIN >= held.expires_at {
            return None;
        }
        let node = node?;
        if node.control_revision() > held.revision {
            let current = node.with_applied(|applied| {
                if applied.revision <= held.revision {
                    return Some(held.revision);
                }
                applied
                    .members
                    .get(&self.local_node_id.to_string())
                    .filter(|member| member.state == ClusterMemberState::Active)?;
                // The worker accepts no lease of another issuer.
                let issuer = applied.members.get(&held.authority.issuer_node_id);
                crate::worker_runtime::require_active_voter(issuer).ok()?;
                applied
                    .panes
                    .get(&held.authority.pane_id.value)?
                    .execution
                    .as_ref()
                    .filter(|assignment| {
                        assignment.execution_id.value == key.execution_id
                            && assignment.generation == key.generation
                            && assignment.node_id == held.authority.audience_node_id
                    })?;
                Some(applied.revision)
            });
            let Some(revision) = current else {
                state.held = None;
                return None;
            };
            held.revision = revision;
            state.held = Some(held.clone());
        }
        drop(state);
        Some(held)
    }

    /// The slot's task: acquires the lease input asked for, and renews it while it is typed
    /// under.
    async fn keep(keeper: switchy_thread::sync::Weak<Self>, key: LeaseKey, slot: Arc<LeaseSlot>) {
        let mut not_before = Instant::now();
        while let Some(due) = slot.next_acquisition() {
            let due = due.max(not_before);
            if Instant::now() < due {
                switchy_async::select! {
                    () = sleep_until(due) => {}
                    () = slot.wake.notified() => {}
                }
                continue;
            }
            let Some(keeper) = keeper.upgrade() else {
                return;
            };
            let known = slot.state().held.as_ref().map(|held| held.worker.clone());
            let acquired = timeout(ACQUISITION_LIMIT, keeper.acquire(&key, known))
                .await
                .unwrap_or_else(|_| {
                    Err(WorkerServiceError::Unavailable {
                        reason: "acquiring a control lease took too long".to_string(),
                    })
                });
            if let Err(error) = &acquired {
                switchy_log::info!(execution = %key.execution_id, ?error, "no worker lease acquired");
                not_before = Instant::now() + RENEW_RETRY;
            }
            if !slot.finish(acquired) {
                return;
            }
        }
    }

    /// Asks the leader for a lease and has the worker verify and accept it. A worker `known`
    /// from the lease before authenticates meanwhile, which saves its round trips. A worker that
    /// sleeps is given up soon: input for when it is back must not wait for calls it lost.
    async fn acquire(
        &self,
        key: &LeaseKey,
        known: Option<ClusterMember>,
    ) -> Result<HeldLease, WorkerServiceError> {
        let began = Instant::now();
        let granted = self.control.issue_worker_lease(WorkerLeaseRequest {
            workspace_id: WorkspaceId {
                value: key.workspace_id,
            },
            execution_id: ExecutionId {
                value: key.execution_id,
            },
            generation: key.generation,
            principal_id: key.principal_id.clone(),
        });
        let authenticated = async {
            let member = known.as_ref()?;
            let endpoint =
                authenticated_worker(self.caller.as_ref(), &self.local_node_id, member).await;
            Some(endpoint)
        };
        let (grant, authenticated) =
            grant_and_authentication(granted, authenticated, known.as_ref())
                .await
                .map_err(|error| lease_error(error, key))?;
        let endpoint = match authenticated {
            Some(endpoint) => endpoint?,
            None => {
                authenticated_worker(self.caller.as_ref(), &self.local_node_id, &grant.worker)
                    .await?
            }
        };
        let sent = Instant::now();
        let mut remote = EndpointDispatchClient::for_attach(self.caller.as_ref(), endpoint.clone());
        let remaining = bmux_cluster_plugin_api::cluster_worker_command::client::accept_lease(
            &mut remote,
            grant.authority.clone(),
        )
        .await
        .map_err(|error| WorkerServiceError::Unavailable {
            reason: format!("handing the worker its lease failed: {error}"),
        })??;
        Ok(HeldLease {
            endpoint,
            // The worker counts from when it received the lease, so this ends no later. What
            // `remaining` leaves out, the round trips it verified for, is not taken off twice.
            expires_at: (sent + Duration::from_millis(grant.authority.lease_duration_ms))
                .min(Instant::now() + Duration::from_millis(remaining)),
            acquired_at: sent,
            acquisition: began.elapsed(),
            authority: grant.authority,
            worker: grant.worker,
            revision: grant.control_revision,
        })
    }
}

/// The leader's grant, with what came of it that the worker `known` from the lease before was
/// `authenticated`, if the grant names that one. Once the grant names another, or there is none,
/// what goes on at the previous address is given up: it may not answer any more.
async fn grant_and_authentication(
    granted: impl Future<Output = Result<WorkerLeaseGrant, ControlServiceError>> + Send,
    authenticated: impl Future<Output = Option<Result<String, WorkerServiceError>>> + Send,
    known: Option<&ClusterMember>,
) -> Result<(WorkerLeaseGrant, Option<Result<String, WorkerServiceError>>), ControlServiceError> {
    let mut granted = std::pin::pin!(granted);
    let mut authenticated = std::pin::pin!(authenticated);
    let (grant, early) = switchy_async::select! {
        grant = &mut granted => (grant?, None),
        endpoint = &mut authenticated => (granted.await?, Some(endpoint)),
    };
    let endpoint = if known != Some(&grant.worker) {
        None
    } else if let Some(endpoint) = early {
        endpoint
    } else {
        authenticated.await
    };
    Ok((grant, endpoint))
}

/// The endpoint of an active worker, once it proved to be that member, each call to it within
/// [`ATTACH_WORKER_TIMEOUT`](crate::endpoint::ATTACH_WORKER_TIMEOUT).
///
/// # Errors
///
/// Returns `unavailable` for a member that is no active worker or does not authenticate.
pub async fn authenticated_worker<C: ServiceCaller + Sync>(
    caller: &C,
    local_node_id: &crate::membership::NodeId,
    member: &ClusterMember,
) -> Result<String, WorkerServiceError> {
    let unavailable = |reason: String| WorkerServiceError::Unavailable { reason };
    if member.state != ClusterMemberState::Active || !member.capabilities.worker {
        return Err(unavailable(format!(
            "assigned node {} is not an active worker",
            member.node_id
        )));
    }
    crate::membership::verify_membership_credential(member, crate::now_unix_ms())
        .map_err(unavailable)?;
    let endpoint = member
        .endpoint
        .as_deref()
        .filter(|endpoint| !endpoint.trim().is_empty())
        .ok_or_else(|| {
            unavailable(format!(
                "assigned worker {} has no endpoint",
                member.node_id
            ))
        })?;
    crate::endpoint::mutually_authenticate_via(
        caller,
        || EndpointDispatchClient::for_attach(caller, endpoint),
        &local_node_id.to_string(),
        &member.node_id,
    )
    .await
    .map_err(|error| unavailable(format!("assigned worker authentication failed: {error}")))?;
    Ok(endpoint.to_string())
}

fn lease_error(error: ControlServiceError, key: &LeaseKey) -> WorkerServiceError {
    match error {
        ControlServiceError::Rejected {
            error:
                ControlCommandError::NotFound {
                    resource: ControlResourceKind::Execution,
                    ..
                },
        } => WorkerServiceError::NotFound {
            execution_id: ExecutionId {
                value: key.execution_id,
            },
        },
        ControlServiceError::Rejected { error } => WorkerServiceError::InvalidRequest {
            reason: format!("the leader refused a worker lease: {error:?}"),
        },
        error => WorkerServiceError::Unavailable {
            reason: format!("the leader issued no worker lease: {error:?}"),
        },
    }
}

/// Whether acquiring a lease may succeed after it failed with `error`: who was asked did not
/// answer, or the lease was overtaken before its worker accepted it.
const fn can_pass(error: &WorkerServiceError) -> bool {
    matches!(error, WorkerServiceError::Unavailable { .. }) || refused_for_lease(error)
}

/// Whether the worker refused a command, before applying it, only for the lease it came with:
/// another lease may be accepted.
#[must_use]
pub const fn refused_for_lease(error: &WorkerServiceError) -> bool {
    matches!(
        error,
        WorkerServiceError::StaleTerm { .. }
            | WorkerServiceError::LeaseExpired
            | WorkerServiceError::AuthorityMismatch
    )
}

// The cluster fixture stages snapshots, which is Unix only.
#[cfg(all(test, unix))]
mod cluster_tests;
#[cfg(test)]
mod tests;
