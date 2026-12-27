//! Leader-side reconciliation of durable execution-assignment workflows.
//!
//! Each pending launch is attempted on its own task, with its own backoff, so
//! one that cannot succeed delays no other. An attempt ends in one of four
//! ways (ADR-0004):
//!
//! - The worker reports the execution: its state is committed and the workflow
//!   completed.
//! - The launch can never succeed (its member was revoked or left, or the
//!   worker keeps answering that the request itself is unusable): the pane is
//!   committed `failed` with the reason.
//! - The launch is obsolete (its pane was removed or given another execution):
//!   the workflow is completed.
//! - The worker cannot be used now, or answers with an error that may pass:
//!   the pane is committed `unavailable` with the reason, and the same execution
//!   is tried again. A worker that cannot be reached is not proven dead, so the
//!   launch is never moved or given up; its user can cancel it.
//!
//! Every attempt names the same execution and asks the worker for it first, so
//! a retry, or the next leader, finds what an earlier attempt started.

use crate::consensus_network::ConsensusNodeRegistry;
use crate::consensus_runtime::ConsensusNode;
use crate::endpoint::EndpointDispatchClient;
use crate::membership::NodeIdentity;
use crate::worker_runtime::canonical_unsigned_authority;
use bmux_cluster_plugin_api::cluster_types::{
    ClusterMember, ClusterMemberState, CommandId, ControlCommand, ControlCommandRequest,
    ControlServiceError, ControlStateView, ExecutionAssignment, LogicalPaneRecord,
    PaneAvailability, PendingWorkflow, WorkerAuthority, WorkerExecution, WorkerExecutionState,
    WorkerLaunchResult, WorkerLaunchSpec, WorkerOperationClass, WorkerQueryResult,
    WorkerServiceError,
};
use bmux_plugin::ServiceCaller;
use bmux_plugin_sdk::rt::{JoinHandle, time::Instant};
use std::collections::BTreeMap;
use std::time::Duration;
use switchy_thread::sync::Arc;

/// How often a pending workflow is looked at.
const RECONCILE_INTERVAL: Duration = Duration::from_millis(250);
const MAX_RECONCILE_BACKOFF: Duration = Duration::from_secs(5);
const LEASE_DURATION_MS: u64 = 5_000;

/// When launches are attempted, and when their trouble is committed.
#[derive(Debug, Clone, Copy)]
struct Policy {
    /// The first delay after a failed attempt; it doubles with each.
    backoff: Duration,
    max_backoff: Duration,
    /// Attempts under way at once, over all workers.
    max_attempts: usize,
    /// Attempts under way at once on one worker, so that a dead one leaves room.
    max_attempts_per_worker: usize,
    /// How long a worker may be out of contact, or not ready to start a pane,
    /// before the panes are committed `unavailable` (ADR-0004).
    suspicion: Duration,
    /// Refusals in a row, each of them final, after which a launch has failed.
    max_refusals: u32,
    query_timeout: Duration,
    /// Starting a process takes longer than asking for one.
    launch_timeout: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            backoff: RECONCILE_INTERVAL,
            max_backoff: MAX_RECONCILE_BACKOFF,
            max_attempts: 16,
            max_attempts_per_worker: 4,
            suspicion: Duration::from_secs(5),
            max_refusals: 8,
            query_timeout: Duration::from_secs(5),
            launch_timeout: Duration::from_secs(30),
        }
    }
}

/// Reconcile while `node`, this machine's own, runs in `nodes`: until its cluster is left.
pub async fn run<C>(
    caller: Arc<C>,
    identity: NodeIdentity,
    node: ConsensusNode,
    nodes: ConsensusNodeRegistry,
) where
    C: ServiceCaller + Send + Sync + 'static,
{
    let mut reconciler = Reconciler::new(EndpointWorkerClient(caller), identity, Policy::default());
    let mut delay = RECONCILE_INTERVAL;
    while nodes.runs(&node) {
        match reconciler.pass(&node).await {
            Ok(()) => {
                delay = RECONCILE_INTERVAL;
                // A launch under way, or one of another leader's to forget,
                // is looked at again; without one there is nothing to do.
                if reconciler.launches.is_empty() && next_workflow(&node).await {
                    continue;
                }
            }
            Err(error) => {
                switchy_log::warn!(%error, retry_ms = delay.as_millis(), "cluster pending-workflow reconciliation deferred");
                delay = delay.saturating_mul(2).min(MAX_RECONCILE_BACKOFF);
            }
        }
        bmux_plugin_sdk::rt::time::sleep(delay).await;
    }
}

/// Waits until the control state `node` applied has a pending workflow, which
/// is what there is to reconcile. Whoever becomes the leader has applied it
/// too. Returns whether it waited for one: not if there is one already, if the
/// state cannot be read, or once the node stops.
async fn next_workflow(node: &ConsensusNode) -> bool {
    let mut revisions = node.revision_watch();
    let mut status = node.status_watch();
    let mut stopped = std::pin::pin!(async { while status.changed().await.is_ok() {} });
    let mut waited = false;
    loop {
        revisions.borrow_and_update();
        if node
            .read_stale_view()
            .map_or(true, |view| !view.pending_workflows.is_empty())
        {
            return waited;
        }
        switchy_async::select! {
            () = &mut stopped => return false,
            changed = revisions.changed() => {
                if changed.is_err() {
                    return false;
                }
            }
        }
        waited = true;
    }
}

/// Why a call to a worker returned no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerCallError {
    /// No answer; the call may still have taken effect.
    Unreachable(String),
    /// The worker answered with this error.
    Answered(WorkerServiceError),
}

pub trait WorkerWorkflowClient: Send + Sync + 'static {
    fn get<'a>(
        &'a self,
        endpoint: &'a str,
        execution_id: bmux_cluster_plugin_api::cluster_types::ExecutionId,
        timeout: Duration,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<WorkerQueryResult, WorkerCallError>>
                + Send
                + 'a,
        >,
    >;

    fn launch<'a>(
        &'a self,
        endpoint: &'a str,
        command_id: CommandId,
        authority: WorkerAuthority,
        spec: WorkerLaunchSpec,
        timeout: Duration,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<WorkerLaunchResult, WorkerCallError>>
                + Send
                + 'a,
        >,
    >;
}

struct EndpointWorkerClient<C>(Arc<C>);

impl<C> EndpointWorkerClient<C>
where
    C: ServiceCaller + Send + Sync + 'static,
{
    /// One attempt within `timeout`: the reconciler retries, and a call it gave
    /// up must not go on holding the host's callback capacity.
    fn remote(&self, endpoint: &str, timeout: Duration) -> EndpointDispatchClient<'_, C> {
        EndpointDispatchClient::within(self.0.as_ref(), endpoint, timeout)
    }
}

impl<C> WorkerWorkflowClient for EndpointWorkerClient<C>
where
    C: ServiceCaller + Send + Sync + 'static,
{
    fn get<'a>(
        &'a self,
        endpoint: &'a str,
        execution_id: bmux_cluster_plugin_api::cluster_types::ExecutionId,
        timeout: Duration,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<WorkerQueryResult, WorkerCallError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let mut remote = self.remote(endpoint, timeout);
            bmux_cluster_plugin_api::cluster_worker_state::client::get(&mut remote, execution_id)
                .await
                .map_err(|error| {
                    WorkerCallError::Unreachable(format!("worker execution query failed: {error}"))
                })?
                .map_err(WorkerCallError::Answered)
        })
    }

    fn launch<'a>(
        &'a self,
        endpoint: &'a str,
        command_id: CommandId,
        authority: WorkerAuthority,
        spec: WorkerLaunchSpec,
        timeout: Duration,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<WorkerLaunchResult, WorkerCallError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let mut remote = self.remote(endpoint, timeout);
            bmux_cluster_plugin_api::cluster_worker_command::client::launch(
                &mut remote,
                command_id,
                authority,
                spec,
            )
            .await
            .map_err(|error| {
                WorkerCallError::Unreachable(format!("worker launch dispatch failed: {error}"))
            })?
            .map_err(WorkerCallError::Answered)
        })
    }
}

/// One pending launch, by principal and command id.
type LaunchKey = (String, switchy_uuid::Uuid);

struct Launch {
    worker_node_id: String,
    /// The attempt under way.
    attempt: Option<JoinHandle<Report>>,
    failures: u32,
    /// When the first of these failed attempts ended.
    failing_since: Option<Instant>,
    /// Refusals since the last attempt that ended in another way.
    refusals: u32,
    /// When to attempt it again.
    due: Instant,
}

impl Drop for Launch {
    fn drop(&mut self) {
        if let Some(attempt) = &self.attempt {
            attempt.abort();
        }
    }
}

/// How an attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    /// The workflow is complete.
    Settled,
    /// The worker is still starting the execution.
    Launching,
    /// The worker answered that it can never run this launch.
    Refused(String),
    /// Nothing is known against the launch itself; try again.
    Deferred(String),
}

/// What an attempt learned about reaching the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Contact {
    NotTried,
    Answered,
    /// Out of contact since the first unanswered attempt began.
    Lost(Instant),
}

struct Report {
    outcome: Outcome,
    contact: Contact,
}

/// Why an attempt stopped before the workflow could be completed.
enum Stop {
    /// It can never succeed.
    Failed(String),
    /// The worker refused it for good.
    Refused(String),
    /// Its member cannot be used until something changes. `reason` is what the
    /// user sees and `detail` what the log gets.
    Unavailable {
        reason: String,
        detail: String,
    },
    Deferred(String),
}

/// The pending launches of the clusters this node leads.
struct Reconciler<W> {
    worker: Arc<W>,
    identity: NodeIdentity,
    policy: Policy,
    launches: BTreeMap<LaunchKey, Launch>,
    /// Workers that do not answer, and since when.
    lost: BTreeMap<String, Instant>,
}

impl<W: WorkerWorkflowClient> Reconciler<W> {
    fn new(worker: W, identity: NodeIdentity, policy: Policy) -> Self {
        Self {
            worker: Arc::new(worker),
            identity,
            policy,
            launches: BTreeMap::new(),
            lost: BTreeMap::new(),
        }
    }

    /// Forget every launch and end the attempts under way: another node leads.
    fn stand_down(&mut self) {
        self.launches.clear();
        self.lost.clear();
    }

    /// Takes the results of finished attempts and starts those that are due.
    /// It waits for no attempt.
    async fn pass(&mut self, node: &ConsensusNode) -> Result<(), String> {
        self.collect().await;
        // Read after collecting, so a workflow just completed is not seen
        // pending again.
        match node.read_linearizable_view().await {
            Ok(view) => {
                self.start_due(node, view);
                Ok(())
            }
            Err(ControlServiceError::NotLeader { .. }) => {
                self.stand_down();
                Ok(())
            }
            Err(ControlServiceError::QuorumUnavailable { .. }) => Ok(()),
            Err(error) => Err(format!("pending-workflow read failed: {error:?}")),
        }
    }

    async fn collect(&mut self) {
        for (key, launch) in &mut self.launches {
            let Some(attempt) = launch.attempt.take_if(|attempt| attempt.is_finished()) else {
                continue;
            };
            let report = attempt.await.unwrap_or_else(|error| Report {
                outcome: Outcome::Deferred(format!("the attempt ended early: {error}")),
                contact: Contact::NotTried,
            });
            match report.contact {
                Contact::NotTried => {}
                Contact::Answered => {
                    self.lost.remove(&launch.worker_node_id);
                }
                Contact::Lost(since) => {
                    self.lost
                        .entry(launch.worker_node_id.clone())
                        .or_insert(since);
                }
            }
            let refusals = launch.refusals;
            launch.refusals = 0;
            let reason = match report.outcome {
                Outcome::Settled | Outcome::Launching => {
                    launch.failures = 0;
                    launch.failing_since = None;
                    launch.due = Instant::now() + self.policy.backoff;
                    continue;
                }
                Outcome::Refused(reason) => {
                    launch.refusals = refusals.saturating_add(1);
                    reason
                }
                Outcome::Deferred(reason) => reason,
            };
            launch.failing_since.get_or_insert_with(Instant::now);
            let delay = backoff(&self.policy, launch.failures);
            launch.failures = launch.failures.saturating_add(1);
            launch.due = Instant::now() + delay;
            // A launch may wait for its worker for days: log it ever less often.
            if launch.failures.is_power_of_two() {
                switchy_log::warn!(
                    command_id = %key.1,
                    worker = %launch.worker_node_id,
                    %reason,
                    failures = launch.failures,
                    retry_ms = delay.as_millis(),
                    "cluster pane launch deferred"
                );
            }
        }
    }

    fn start_due(&mut self, node: &ConsensusNode, view: ControlStateView) {
        let view = Arc::new(view);
        let now = Instant::now();
        let mut pending = BTreeMap::new();
        for workflow in &view.pending_workflows {
            let ControlCommandRequest::AssignExecution {
                assignment,
                launch_spec: Some(_),
                ..
            } = &workflow.control_command.request
            else {
                continue;
            };
            let key = (
                workflow.principal_id.clone(),
                workflow.control_command.command_id.value,
            );
            self.launches.entry(key.clone()).or_insert_with(|| Launch {
                worker_node_id: assignment.node_id.clone(),
                attempt: None,
                failures: 0,
                failing_since: None,
                refusals: 0,
                due: now,
            });
            pending.insert(key, workflow);
        }
        self.launches
            .retain(|key, launch| launch.attempt.is_some() || pending.contains_key(key));
        self.lost.retain(|node_id, _| {
            self.launches
                .values()
                .any(|launch| launch.worker_node_id == *node_id)
        });

        let mut under_way = 0;
        let mut per_worker = BTreeMap::<String, usize>::new();
        let mut due = Vec::new();
        for (key, launch) in &self.launches {
            if launch.attempt.is_some() {
                under_way += 1;
                *per_worker.entry(launch.worker_node_id.clone()).or_default() += 1;
            } else if launch.due <= now {
                due.push((launch.failures, launch.due, key.clone()));
            }
        }
        // New launches go before those that keep failing.
        due.sort();
        for (_, _, key) in due {
            if under_way >= self.policy.max_attempts {
                break;
            }
            let (Some(workflow), Some(launch)) = (pending.get(&key), self.launches.get_mut(&key))
            else {
                continue;
            };
            let on_worker = per_worker.entry(launch.worker_node_id.clone()).or_default();
            if *on_worker >= self.policy.max_attempts_per_worker {
                continue;
            }
            *on_worker += 1;
            under_way += 1;
            let attempt = Attempt {
                worker: self.worker.clone(),
                identity: self.identity.clone(),
                node: node.clone(),
                view: view.clone(),
                workflow: (*workflow).clone(),
                policy: self.policy,
                refusals: launch.refusals,
                failures: launch.failures,
                failing_since: launch.failing_since,
                lost_since: self.lost.get(&launch.worker_node_id).copied(),
                contact: Contact::NotTried,
            };
            launch.attempt = Some(bmux_plugin_sdk::rt::spawn(attempt.run()));
        }
    }
}

/// The delay after an attempt that `failures` failed ones preceded.
fn backoff(policy: &Policy, failures: u32) -> Duration {
    policy
        .backoff
        .saturating_mul(2_u32.saturating_pow(failures))
        .min(policy.max_backoff)
}

/// One attempt to settle one launch, against one linearizable view.
struct Attempt<W> {
    worker: Arc<W>,
    identity: NodeIdentity,
    node: ConsensusNode,
    view: Arc<ControlStateView>,
    workflow: PendingWorkflow,
    policy: Policy,
    refusals: u32,
    failures: u32,
    failing_since: Option<Instant>,
    lost_since: Option<Instant>,
    contact: Contact,
}

impl<W: WorkerWorkflowClient> Attempt<W> {
    async fn run(mut self) -> Report {
        let view = self.view.clone();
        let workflow = self.workflow.clone();
        let ControlCommandRequest::AssignExecution {
            pane_id,
            assignment,
            launch_spec: Some(spec),
            ..
        } = &workflow.control_command.request
        else {
            return self.report(Outcome::Deferred("not a launch".to_string()));
        };
        let current = view
            .panes
            .iter()
            .find(|pane| pane.pane_id == *pane_id && pane.execution.as_ref() == Some(assignment));
        let settled = match current {
            // Removed, or given another execution: nobody waits for this one.
            None => self.complete(Vec::new()).await,
            Some(pane) => self.settle(pane, assignment, spec).await,
        };
        let outcome = match settled {
            Ok(outcome) => outcome,
            Err(reason) => Outcome::Deferred(reason),
        };
        self.report(outcome)
    }

    const fn report(&self, outcome: Outcome) -> Report {
        Report {
            outcome,
            contact: self.contact,
        }
    }

    async fn settle(
        &mut self,
        pane: &LogicalPaneRecord,
        assignment: &ExecutionAssignment,
        spec: &WorkerLaunchSpec,
    ) -> Result<Outcome, String> {
        // An earlier attempt committed the outcome and ended before completing
        // the workflow. A pane reported failed must not start after all.
        if matches!(
            pane.availability,
            PaneAvailability::Ready
                | PaneAvailability::Exited
                | PaneAvailability::Failed
                | PaneAvailability::Quarantined
        ) {
            return self.complete(Vec::new()).await;
        }
        let execution = match self.execution(pane, assignment, spec).await {
            Ok(execution) => execution,
            Err(Stop::Failed(reason)) => return self.fail(pane, assignment, reason).await,
            Err(Stop::Refused(reason)) => {
                if self.refusals.saturating_add(1) >= self.policy.max_refusals {
                    return self.fail(pane, assignment, reason).await;
                }
                return Ok(Outcome::Refused(reason));
            }
            Err(Stop::Unavailable { reason, detail }) => {
                self.set_availability(
                    pane,
                    assignment,
                    PaneAvailability::Unavailable,
                    Some(reason),
                )
                .await?;
                return Ok(Outcome::Deferred(detail));
            }
            Err(Stop::Deferred(reason)) => return Ok(Outcome::Deferred(reason)),
        };
        let availability = execution_availability(execution.state);
        self.set_availability(pane, assignment, availability, None)
            .await?;
        if availability == PaneAvailability::Pending {
            return Ok(Outcome::Launching);
        }
        let payload = bmux_plugin_sdk::encode_service_message(&execution)
            .map_err(|error| format!("worker outcome encoding failed: {error}"))?;
        self.complete(payload).await
    }

    /// The execution as its worker reports it, started there if it is missing.
    async fn execution(
        &mut self,
        pane: &LogicalPaneRecord,
        assignment: &ExecutionAssignment,
        spec: &WorkerLaunchSpec,
    ) -> Result<WorkerExecution, Stop> {
        let view = self.view.clone();
        let member = usable_worker(&view, &assignment.node_id)?;
        let name = member_name(member);
        let endpoint = member.endpoint.as_deref().unwrap_or_default();
        let started = Instant::now();
        let found = self
            .worker
            .get(
                endpoint,
                assignment.execution_id.clone(),
                self.policy.query_timeout,
            )
            .await;
        let execution = match found {
            Ok(WorkerQueryResult::Found { execution }) => execution,
            Ok(WorkerQueryResult::Missing) => {
                self.contact = Contact::Answered;
                let authority = self.authority(pane, assignment)?;
                let launched = self
                    .worker
                    .launch(
                        endpoint,
                        self.workflow.control_command.command_id.clone(),
                        authority,
                        spec.clone(),
                        self.policy.launch_timeout,
                    )
                    .await;
                match launched {
                    Ok(
                        WorkerLaunchResult::Ready { execution }
                        | WorkerLaunchResult::Pending { execution },
                    ) => execution,
                    Err(error) => return Err(self.call_failed(pane, name, started, error)),
                }
            }
            Err(error) => return Err(self.call_failed(pane, name, started, error)),
        };
        self.contact = Contact::Answered;
        if execution.authority.execution_id != assignment.execution_id
            || execution.authority.generation != assignment.generation
        {
            return Err(Stop::Refused(format!(
                "{name} returned a different execution"
            )));
        }
        Ok(execution)
    }

    fn call_failed(
        &mut self,
        pane: &LogicalPaneRecord,
        name: &str,
        started: Instant,
        error: WorkerCallError,
    ) -> Stop {
        match error {
            WorkerCallError::Unreachable(detail) => {
                let since = self.lost_since.unwrap_or(started);
                self.contact = Contact::Lost(since);
                // One unanswered attempt is no evidence yet.
                if self.lost_since.is_some() && since.elapsed() >= self.policy.suspicion {
                    Stop::Unavailable {
                        reason: format!(
                            "{name} cannot be reached; the pane starts there once it can"
                        ),
                        detail,
                    }
                } else {
                    Stop::Deferred(detail)
                }
            }
            WorkerCallError::Answered(error) => {
                self.contact = Contact::Answered;
                if let Some(reason) = final_refusal(&error) {
                    return Stop::Refused(format!("{name} cannot start the pane: {reason}"));
                }
                let detail = format!("{name} is not ready: {error:?}");
                if self
                    .failing_since
                    .is_some_and(|since| since.elapsed() >= self.policy.suspicion)
                {
                    let trouble = format!("{name} answers but cannot start the pane yet: ");
                    // Every change is replicated, and a launch may wait for
                    // days: a cause that keeps changing is updated as often as
                    // it is logged.
                    let shown = pane
                        .availability_reason
                        .as_ref()
                        .filter(|shown| shown.starts_with(&trouble))
                        .filter(|_| !self.failures.saturating_add(1).is_power_of_two());
                    Stop::Unavailable {
                        reason: shown.cloned().unwrap_or_else(|| {
                            format!(
                                "{trouble}{}; the pane starts there once it can",
                                cause(&error)
                            )
                        }),
                        detail,
                    }
                } else {
                    Stop::Deferred(detail)
                }
            }
        }
    }

    fn authority(
        &self,
        pane: &LogicalPaneRecord,
        assignment: &ExecutionAssignment,
    ) -> Result<WorkerAuthority, Stop> {
        let command = &self.workflow.control_command;
        let (control_term, lease_sequence) =
            self.node.next_lifecycle_lease(&assignment.execution_id);
        let mut authority = WorkerAuthority {
            cluster_id: self.view.cluster_id.clone(),
            workspace_id: pane.workspace_id.clone(),
            pane_id: pane.pane_id.clone(),
            execution_id: assignment.execution_id.clone(),
            generation: assignment.generation,
            control_term,
            lease_sequence,
            operation_class: WorkerOperationClass::Lifecycle,
            principal_id: self.workflow.principal_id.clone(),
            issuer_node_id: self.identity.node_id().to_string(),
            audience_node_id: assignment.node_id.clone(),
            lease_id: command.command_id.value,
            lease_issued_at_unix_ms: command.issued_at_unix_ms,
            lease_duration_ms: LEASE_DURATION_MS,
            lease_signature: Vec::new(),
        };
        let payload = canonical_unsigned_authority(&authority).map_err(|error| {
            Stop::Deferred(format!("worker authority encoding failed: {error:?}"))
        })?;
        authority.lease_signature = self.identity.sign(&payload);
        Ok(authority)
    }

    /// Commit the pane as failed with `reason`, then complete the workflow.
    async fn fail(
        &self,
        pane: &LogicalPaneRecord,
        assignment: &ExecutionAssignment,
        reason: String,
    ) -> Result<Outcome, String> {
        switchy_log::warn!(
            command_id = %self.workflow.control_command.command_id.value,
            worker = %assignment.node_id,
            %reason,
            "cluster pane launch failed"
        );
        self.set_availability(pane, assignment, PaneAvailability::Failed, Some(reason))
            .await?;
        self.complete(Vec::new()).await
    }

    async fn set_availability(
        &self,
        pane: &LogicalPaneRecord,
        assignment: &ExecutionAssignment,
        availability: PaneAvailability,
        reason: Option<String>,
    ) -> Result<(), String> {
        if pane.availability == availability && pane.availability_reason == reason {
            return Ok(());
        }
        let mut purpose = b"availability".to_vec();
        purpose.extend_from_slice(&pane.revision.to_be_bytes());
        purpose.push(availability_tag(availability));
        purpose.extend_from_slice(reason.as_deref().unwrap_or_default().as_bytes());
        self.commit(
            &purpose,
            ControlCommandRequest::SetPaneAvailability {
                pane_id: pane.pane_id.clone(),
                expected_revision: pane.revision,
                assignment: assignment.clone(),
                availability,
                reason,
            },
        )
        .await
    }

    async fn complete(&self, response: Vec<u8>) -> Result<Outcome, String> {
        self.commit(
            b"complete",
            ControlCommandRequest::CompleteWorkflow {
                original_command_id: self.workflow.control_command.command_id.clone(),
                response,
            },
        )
        .await?;
        Ok(Outcome::Settled)
    }

    async fn commit(&self, purpose: &[u8], request: ControlCommandRequest) -> Result<(), String> {
        let original = &self.workflow.control_command;
        self.node
            .mutate(ControlCommand {
                schema_version: original.schema_version,
                principal_id: self.workflow.principal_id.clone(),
                command_id: derived_command_id(original.command_id.value, purpose),
                issued_at_unix_ms: original.issued_at_unix_ms,
                request,
            })
            .await
            .map(|_| ())
            .map_err(|error| format!("workflow control mutation failed: {error:?}"))
    }
}

/// How a worker answers when a lease's signature is wrong, and one of an earlier
/// release also when it merely cannot confirm the lease's issuer now.
const LEASE_REFUSED: &str = "lease signature is invalid";

/// Why the worker can never start this launch, if its answer says so. Every
/// other answer is about the moment, about the leader's authority, or about a
/// local runtime that may recover.
fn final_refusal(error: &WorkerServiceError) -> Option<String> {
    match error {
        WorkerServiceError::InvalidRequest { reason } if !reason.starts_with(LEASE_REFUSED) => {
            Some(cause(error))
        }
        // Generations only grow.
        WorkerServiceError::StaleGeneration { .. } => Some(cause(error)),
        _ => None,
    }
}

/// What a worker's error says, for the user. Bounded, as it is kept in the
/// control state.
fn cause(error: &WorkerServiceError) -> String {
    const MAX_CHARS: usize = 500;
    match error {
        WorkerServiceError::InvalidRequest { reason }
        | WorkerServiceError::LocalRuntime { reason }
        | WorkerServiceError::Unavailable { reason } => {
            let mut shown: String = reason.chars().take(MAX_CHARS).collect();
            if shown.len() < reason.len() {
                shown.push_str("...");
            }
            shown
        }
        WorkerServiceError::StaleGeneration { expected, .. } => {
            format!("it already has generation {expected} of it")
        }
        WorkerServiceError::StaleTerm { .. } => "it has heard from a newer leader".to_string(),
        WorkerServiceError::LeaseExpired => {
            "the leader's permission had expired when it arrived".to_string()
        }
        WorkerServiceError::AuthorityMismatch => {
            "it does not accept the leader's permission for this pane".to_string()
        }
        WorkerServiceError::CommandConflict => {
            "it has another launch for the same execution".to_string()
        }
        WorkerServiceError::NotFound { .. } | WorkerServiceError::CursorGap { .. } => {
            format!("unexpected answer {error:?}")
        }
    }
}

/// The member `node_id`, if it can be asked to run a pane now.
fn usable_worker<'a>(view: &'a ControlStateView, node_id: &str) -> Result<&'a ClusterMember, Stop> {
    // Each of these can still change: a record commits after its voter, and
    // credentials are rotated.
    let unusable = |why: String| Stop::Unavailable {
        reason: format!("{why}; the pane starts there once this is resolved"),
        detail: why,
    };
    let Some(member) = view.members.iter().find(|member| member.node_id == node_id) else {
        return Err(unusable(format!("{node_id} is not a cluster member")));
    };
    let name = member_name(member);
    // Neither state can become active again, so no attempt can succeed.
    let ended = match member.state {
        ClusterMemberState::Active => None,
        ClusterMemberState::Revoked => Some("was revoked from"),
        ClusterMemberState::Left => Some("left"),
    };
    if let Some(ended) = ended {
        return Err(Stop::Failed(format!(
            "{name} {ended} the cluster before it confirmed that the pane started"
        )));
    }
    if !member.capabilities.worker {
        return Err(unusable(format!("{name} does not run panes")));
    }
    crate::membership::verify_membership_credential(member, crate::now_unix_ms())
        .map_err(|error| unusable(format!("{name} cannot be trusted: {error}")))?;
    if member.endpoint.is_none() {
        return Err(unusable(format!("{name} has no endpoint")));
    }
    Ok(member)
}

fn member_name(member: &ClusterMember) -> &str {
    member.endpoint.as_deref().unwrap_or(&member.node_id)
}

const fn execution_availability(state: WorkerExecutionState) -> PaneAvailability {
    match state {
        WorkerExecutionState::Ready => PaneAvailability::Ready,
        WorkerExecutionState::Launching => PaneAvailability::Pending,
        WorkerExecutionState::Exited => PaneAvailability::Exited,
        WorkerExecutionState::Unavailable => PaneAvailability::Unavailable,
        WorkerExecutionState::Quarantined => PaneAvailability::Quarantined,
        WorkerExecutionState::Closed => PaneAvailability::Failed,
    }
}

const fn availability_tag(availability: PaneAvailability) -> u8 {
    match availability {
        PaneAvailability::Pending => 0,
        PaneAvailability::Ready => 1,
        PaneAvailability::Suspect => 2,
        PaneAvailability::Unavailable => 3,
        PaneAvailability::Reconciling => 4,
        PaneAvailability::Replacing => 5,
        PaneAvailability::Exited => 6,
        PaneAvailability::Failed => 7,
        PaneAvailability::Quarantined => 8,
    }
}

fn derived_command_id(original: switchy_uuid::Uuid, purpose: &[u8]) -> CommandId {
    let mut digest = switchy_digest::Sha256::new();
    digest.update(b"bmux.cluster.workflow-command.v1\0");
    digest.update(original.as_bytes());
    digest.update(purpose);
    let bytes: [u8; 32] = digest.finalize();
    let mut id = [0; 16];
    id.copy_from_slice(&bytes[..16]);
    CommandId {
        value: switchy_uuid::Uuid::from_bytes(id),
    }
}

// Snapshot staging verifies ownership with Unix uids and modes; Windows
// staging is refused until it has an owner-SID check.
#[cfg(all(test, unix))]
mod integration_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_cluster_plugin_api::cluster_types::{LogicalPaneId, WorkspaceId};

    #[test]
    fn authority_signature_matches_worker_verifier_payload() {
        let identity = NodeIdentity::new_for_test(9);
        let mut authority = WorkerAuthority {
            cluster_id: "cluster:test".to_string(),
            workspace_id: WorkspaceId {
                value: switchy_uuid::Uuid::from_u128(1),
            },
            pane_id: LogicalPaneId {
                value: switchy_uuid::Uuid::from_u128(2),
            },
            execution_id: bmux_cluster_plugin_api::cluster_types::ExecutionId {
                value: switchy_uuid::Uuid::from_u128(3),
            },
            generation: 4,
            control_term: 5,
            lease_sequence: 6,
            operation_class: WorkerOperationClass::Lifecycle,
            principal_id: "principal:test".to_string(),
            issuer_node_id: identity.node_id().to_string(),
            audience_node_id: "node:worker".to_string(),
            lease_id: switchy_uuid::Uuid::from_u128(7),
            lease_issued_at_unix_ms: 8,
            lease_duration_ms: LEASE_DURATION_MS,
            lease_signature: Vec::new(),
        };
        let payload = canonical_unsigned_authority(&authority).unwrap();
        authority.lease_signature = identity.sign(&payload);
        assert!(
            identity
                .verify(&payload, &authority.lease_signature)
                .is_ok()
        );
        authority.generation += 1;
        let tampered = canonical_unsigned_authority(&authority).unwrap();
        assert!(
            identity
                .verify(&tampered, &authority.lease_signature)
                .is_err()
        );
    }

    #[test]
    fn backoff_doubles_up_to_its_limit() {
        let policy = Policy::default();
        assert_eq!(backoff(&policy, 0), policy.backoff);
        assert_eq!(backoff(&policy, 1), policy.backoff * 2);
        assert_eq!(backoff(&policy, u32::MAX), policy.max_backoff);
    }

    #[test]
    fn derived_ids_are_stable_and_purpose_separated() {
        let original = switchy_uuid::Uuid::from_u128(7);
        assert_eq!(
            derived_command_id(original, b"complete"),
            derived_command_id(original, b"complete")
        );
        assert_ne!(
            derived_command_id(original, b"complete"),
            derived_command_id(original, b"availability")
        );
    }
}
