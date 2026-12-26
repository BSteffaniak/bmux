//! `cluster-workspace-command` / `cluster-workspace-state`: create, remove and
//! list logical workspaces for this node's owner.
//!
//! A create writes the workspace, its first tab and pane, and the pane's
//! execution assignment through the leader, then waits until the leader's
//! reconciler reports the execution ready. Command ids derive from the
//! workspace id and the revision a step expects, so a step retried after a
//! lost response applies once, and a create interrupted part way is finished
//! by the next create of the same name. Workspace names are unique in the
//! control state.
//!
//! A launch can stay queued for as long as its member is away. Its workspace
//! can be removed until something runs in it, which ends the launch; one whose
//! launch failed is replaced by the next create of its name.
use crate::consensus_network::ControlServiceHandle;
use crate::membership::NodeId;
use crate::placement::{
    PlacementCandidate, PlacementHealth, PlacementMaintenance, PlacementMembership,
    PlacementRejection, PlacementRequest, choose_worker,
};
use bmux_cluster_plugin_api::cluster_types::{
    ClusterConsensusRole, ClusterMember, ClusterMemberState, CommandId, ControlCommand,
    ControlCommandError, ControlCommandRequest, ControlCommandResult, ControlResourceKind,
    ControlServiceError, ControlStateView, ExecutionAssignment, ExecutionId, LogicalPaneId,
    LogicalPaneRecord, LogicalTabId, LogicalTabRecord, MemberLivenessState, MemberStatus,
    PaneAvailability, PaneRestartPolicy, PlacementIntent, WorkerLaunchSpec, WorkspaceId,
    WorkspaceRecord,
};
use bmux_cluster_plugin_api::cluster_workspace_types::{
    WorkspaceCreated, WorkspaceLaunch, WorkspacePlaced, WorkspaceRemoved, WorkspaceSummary,
};
use bmux_plugin::ServiceCaller;

/// The principal workspace administration writes as. Writes reach this
/// service only from the node's owner (`owner-local`).
const PRINCIPAL: &str = "principal:cluster-workspace";

/// A workspace name: 1-64 letters, digits, `-`, `_` or `.`, starting with a
/// letter or digit, so it is one `cluster://CLUSTER/NAME` path segment.
///
/// # Errors
/// Returns why the name is not usable.
pub fn validate_workspace_name(name: &str) -> Result<&str, String> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric());
    if valid {
        Ok(name)
    } else {
        Err(format!(
            "invalid workspace name '{name}': use 1-64 letters, digits, '-', '_' or '.', starting with a letter or digit"
        ))
    }
}

const fn rejected(error: ControlCommandError) -> ControlServiceError {
    ControlServiceError::Rejected { error }
}

fn invalid(reason: impl Into<String>) -> ControlServiceError {
    rejected(ControlCommandError::InvalidTransition {
        reason: reason.into(),
    })
}

/// A UUID derived from `seed` and `purpose`, so a retried step reuses it.
fn derived(seed: switchy_uuid::Uuid, purpose: &str) -> switchy_uuid::Uuid {
    let mut input = b"bmux.cluster.workspace.v1\0".to_vec();
    input.extend_from_slice(seed.as_bytes());
    input.extend_from_slice(purpose.as_bytes());
    let digest = switchy_digest::sha256(&input);
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    switchy_uuid::Uuid::from_bytes(bytes)
}

fn command(seed: switchy_uuid::Uuid, step: &str, request: ControlCommandRequest) -> ControlCommand {
    ControlCommand {
        schema_version: 1,
        principal_id: PRINCIPAL.to_string(),
        command_id: CommandId {
            value: derived(seed, step),
        },
        issued_at_unix_ms: crate::now_unix_ms(),
        request,
    }
}

/// Members that can run panes, by node id.
fn is_worker(member: &ClusterMember) -> bool {
    member.state == ClusterMemberState::Active
        && member.capabilities.worker
        // A worker verifies leases with a linearizable membership read.
        && member.capabilities.consensus_role == ClusterConsensusRole::Voter
}

/// How long a member may take to answer before a new pane is not placed on it.
pub const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn is_named(member: &ClusterMember, requested: &str) -> bool {
    member.node_id == requested || member.endpoint.as_deref() == Some(requested)
}

/// What the node `caller` belongs to finds now about each member a new pane
/// could run on: its credential, its protocol, and whether it answers and
/// authenticates.
///
/// # Errors
/// Fails when this node's own identity cannot be read.
pub async fn observe_workers<C>(
    caller: &switchy_thread::sync::Arc<C>,
    view: &ControlStateView,
    requested: Option<&str>,
) -> Result<Vec<MemberStatus>, String>
where
    C: ServiceCaller + crate::ClusterRuntimeOps + Send + Sync + 'static,
{
    let members: Vec<_> = view
        .members
        .iter()
        .filter(|member| {
            is_worker(member) && requested.is_none_or(|requested| is_named(member, requested))
        })
        .cloned()
        .collect();
    let status = crate::membership::membership_status_for_members(caller.as_ref(), &members)?;
    // All at once, so that dead members delay a create by one timeout.
    let probes: Vec<_> = status
        .members
        .into_iter()
        .map(|unprobed| {
            let caller = caller.clone();
            let local_node_id = status.identity.node_id.clone();
            let member = unprobed.clone();
            let probe = bmux_plugin_sdk::rt::spawn(async move {
                crate::endpoint::probe_member_status(
                    caller.as_ref(),
                    &local_node_id,
                    member,
                    Some(PROBE_TIMEOUT),
                )
                .await
            });
            (unprobed, probe)
        })
        .collect();
    let mut observed = Vec::with_capacity(probes.len());
    for (unprobed, probe) in probes {
        observed.push(probe.await.unwrap_or(unprobed));
    }
    Ok(observed)
}

/// The observations a new pane is placed by: the leader's (ADR-0013), which
/// starts the pane, or this node's own when the leader is of an earlier release.
///
/// # Errors
/// Fails when no leader answers, or this node's own identity cannot be read.
pub async fn observe<C>(
    control: &ControlServiceHandle<C>,
    view: &ControlStateView,
    requested: Option<&str>,
) -> Result<Vec<MemberStatus>, ControlServiceError>
where
    C: ServiceCaller + crate::ClusterRuntimeOps + Send + Sync + 'static,
{
    match control.observe_workers_or_forward(requested).await? {
        Some(observed) => Ok(observed),
        None => observe_workers(control.caller(), view, requested)
            .await
            .map_err(invalid),
    }
}

/// Whether the leader has given up waiting for this member to answer a launch,
/// which stays pending until it does.
fn awaited_by_leader(view: &ControlStateView, member: &ClusterMember) -> bool {
    view.pending_workflows.iter().any(|workflow| {
        let ControlCommandRequest::AssignExecution {
            pane_id,
            assignment,
            ..
        } = &workflow.control_command.request
        else {
            return false;
        };
        assignment.node_id == member.node_id
            && view.panes.iter().any(|pane| {
                pane.pane_id == *pane_id
                    && pane.execution.as_ref() == Some(assignment)
                    && pane.availability == PaneAvailability::Unavailable
            })
    })
}

fn candidate(
    view: &ControlStateView,
    member: &ClusterMember,
    status: Option<&MemberStatus>,
) -> Option<PlacementCandidate> {
    let usable = status.is_none_or(|status| {
        // A credential that does not verify, not one a probe disputed.
        let untrusted =
            status.liveness == MemberLivenessState::Untrusted && status.reachable == Some(false);
        status.compatible && !untrusted
    });
    let membership = if member.state != ClusterMemberState::Active {
        PlacementMembership::Inactive
    } else if !is_worker(member) {
        PlacementMembership::NotWorker
    } else if usable {
        PlacementMembership::ActiveCompatibleWorker
    } else {
        PlacementMembership::Incompatible
    };
    let health = match status.map(|status| status.liveness) {
        // It may answer a probe and still not start panes.
        Some(MemberLivenessState::Local | MemberLivenessState::Reachable)
            if !awaited_by_leader(view, member) =>
        {
            PlacementHealth::Healthy
        }
        Some(MemberLivenessState::Unreachable) => PlacementHealth::Unavailable,
        _ => PlacementHealth::Unknown,
    };
    let spread_conflicts = view
        .panes
        .iter()
        .filter(|pane| {
            pane.execution
                .as_ref()
                .is_some_and(|execution| execution.node_id == member.node_id)
        })
        .count();
    Some(PlacementCandidate {
        node_id: member.node_id.parse::<NodeId>().ok()?,
        membership,
        // Members cannot be cordoned or drained yet.
        maintenance: PlacementMaintenance::Available,
        labels: std::collections::BTreeMap::new(),
        capacity_used: None,
        capacity_total: None,
        health,
        locality_rank: 0,
        spread_conflicts: u32::try_from(spread_conflicts).unwrap_or(u32::MAX),
    })
}

/// Why placement passed over a member, for the user.
fn rejection_reason(rejection: &PlacementRejection, status: Option<&MemberStatus>) -> String {
    let what = match rejection {
        PlacementRejection::Inactive => "is not an active member",
        PlacementRejection::NotWorker => {
            "cannot run panes (it must be an active voter with the worker role)"
        }
        PlacementRejection::Incompatible => "cannot be used",
        PlacementRejection::Unavailable => "cannot be reached",
        PlacementRejection::HealthUnknown => "is not confirmed to be reachable from the leader",
        other => return format!("is not eligible ({other:?})"),
    };
    status
        .and_then(|status| status.reason.as_deref())
        .map_or_else(|| what.to_string(), |reason| format!("{what}: {reason}"))
}

/// The member a new pane runs on.
#[derive(Debug)]
pub struct Chosen<'a> {
    pub member: &'a ClusterMember,
    /// What the user should know about it (ADR-0013: a member of unknown
    /// health is used only when it is named, and never silently).
    pub warning: Option<String>,
}

/// The member to run a new pane on: `requested` (an endpoint or node id), or
/// the placement policy's choice among workers, spreading panes. `observed` is
/// what is known about the members now ([`observe_workers`]).
///
/// # Errors
/// Returns why no member can be chosen.
pub fn choose_member<'a>(
    view: &'a ControlStateView,
    observed: &[MemberStatus],
    requested: Option<&str>,
) -> Result<Chosen<'a>, String> {
    let explicit = requested
        .map(|requested| {
            view.members
                .iter()
                .filter(|member| is_named(member, requested))
                // One that left may have had the name of one that joined since.
                .max_by_key(|member| member.state == ClusterMemberState::Active)
                .ok_or_else(|| format!("no cluster member is named '{requested}'"))
        })
        .transpose()?;
    let status_of = |node_id: &str| {
        observed
            .iter()
            .find(|status| status.member.node_id == node_id)
    };
    let decision = choose_worker(
        &PlacementRequest {
            intent: PlacementIntent {
                explicit_node_id: explicit.map(|member| member.node_id.clone()),
                required_labels: Vec::new(),
                preferred_labels: Vec::new(),
            },
            current_node_id: None,
            preserve_current: false,
            spread: true,
            required_capacity: 0,
            observation_epoch: 0,
            control_revision: view.revision,
        },
        view.members
            .iter()
            .filter(|member| explicit.is_none_or(|explicit| explicit.node_id == member.node_id))
            .filter_map(|member| candidate(view, member, status_of(&member.node_id))),
    );
    let member = |node_id: &NodeId| {
        let node_id = node_id.to_string();
        view.members.iter().find(|member| member.node_id == node_id)
    };
    if let Some(selected) = &decision.selected_node_id {
        let member =
            member(selected).ok_or_else(|| "placement chose an unknown member".to_string())?;
        let status = status_of(&member.node_id);
        let unknown = candidate(view, member, status)
            .is_some_and(|candidate| candidate.health == PlacementHealth::Unknown);
        let warning = unknown.then(|| {
            let name = member.endpoint.as_deref().unwrap_or(&member.node_id);
            let reason = if awaited_by_leader(view, member) {
                Some("an earlier pane still waits to start there")
            } else {
                status.and_then(|status| status.reason.as_deref())
            };
            format!(
                "the health of member '{name}' is unknown{}",
                reason.map_or_else(String::new, |reason| format!(": {reason}"))
            )
        });
        return Ok(Chosen { member, warning });
    }
    let reasons: Vec<_> = decision
        .candidates
        .iter()
        .filter_map(|candidate| {
            let member = member(&candidate.node_id)?;
            // Former members are no news.
            if explicit.is_none() && member.state != ClusterMemberState::Active {
                return None;
            }
            let name = member.endpoint.as_deref().unwrap_or(&member.node_id);
            let reason =
                rejection_reason(candidate.rejection.as_ref()?, status_of(&member.node_id));
            Some(format!("member '{name}' {reason}"))
        })
        .collect();
    Err(if explicit.is_some() && !reasons.is_empty() {
        reasons.join("; ")
    } else if reasons.is_empty() {
        "no cluster member can run panes".to_string()
    } else {
        format!(
            "no cluster member can run panes now: {}",
            reasons.join("; ")
        )
    })
}

/// The workspaces in `view`, summarized.
#[must_use]
pub fn summarize(view: &ControlStateView) -> Vec<WorkspaceSummary> {
    view.workspaces
        .iter()
        .filter(|workspace| !is_removed(view, workspace))
        .map(|workspace| {
            let panes: Vec<_> = view
                .panes
                .iter()
                .filter(|pane| pane.workspace_id == workspace.workspace_id)
                .collect();
            let mut nodes: Vec<String> = panes
                .iter()
                .filter_map(|pane| pane.execution.as_ref())
                .map(|execution| {
                    view.members
                        .iter()
                        .find(|member| member.node_id == execution.node_id)
                        .and_then(|member| member.endpoint.clone())
                        .unwrap_or_else(|| execution.node_id.clone())
                })
                .collect();
            nodes.sort();
            nodes.dedup();
            WorkspaceSummary {
                workspace_id: workspace.workspace_id.clone(),
                name: workspace.name.clone(),
                tabs: count(
                    view.tabs
                        .iter()
                        .filter(|tab| tab.workspace_id == workspace.workspace_id),
                ),
                panes: count(panes.iter()),
                ready: count(
                    panes
                        .iter()
                        .filter(|pane| pane.availability == PaneAvailability::Ready),
                ),
                nodes,
            }
        })
        .collect()
}

fn count<T>(items: impl Iterator<Item = T>) -> u32 {
    u32::try_from(items.count()).unwrap_or(u32::MAX)
}

/// What [`remove`] leaves behind: control state keeps workspace records.
fn is_removed(view: &ControlStateView, workspace: &WorkspaceRecord) -> bool {
    workspace.name.is_none()
        && !view
            .tabs
            .iter()
            .any(|tab| tab.workspace_id == workspace.workspace_id)
}

/// Whether the pane's execution still waits to be started.
fn is_queued(view: &ControlStateView, pane: &LogicalPaneRecord) -> bool {
    matches!(
        pane.availability,
        PaneAvailability::Pending | PaneAvailability::Unavailable
    ) && view.pending_workflows.iter().any(|workflow| {
        matches!(
            &workflow.control_command.request,
            ControlCommandRequest::AssignExecution { pane_id, assignment, .. }
                if *pane_id == pane.pane_id && pane.execution.as_ref() == Some(assignment)
        )
    })
}

/// What the user is told about a launch that still waits.
fn still_queued(name: &str, pane: Option<&LogicalPaneRecord>) -> String {
    let reason = pane
        .and_then(|pane| pane.availability_reason.as_deref())
        .unwrap_or("its pane has not started yet");
    format!(
        "the launch of workspace '{name}' is still queued: {reason}. To cancel it: bmux cluster workspace remove {name}"
    )
}

/// Where an existing workspace of the requested name stands.
#[derive(Debug, PartialEq, Eq)]
pub enum Existing {
    None,
    /// A create was interrupted: finish it.
    Incomplete {
        workspace_id: WorkspaceId,
    },
    /// A launch waits for its member; the reason is for the user.
    Queued {
        reason: String,
    },
    /// Every launch failed: replace the workspace.
    Failed,
    /// A pane runs, or did.
    Complete {
        workspace_id: WorkspaceId,
    },
}

#[must_use]
pub fn existing(view: &ControlStateView, name: &str) -> Existing {
    let Some(workspace) = view
        .workspaces
        .iter()
        .find(|workspace| workspace.name.as_deref() == Some(name))
    else {
        return Existing::None;
    };
    let workspace_id = workspace.workspace_id.clone();
    let launched: Vec<_> = view
        .panes
        .iter()
        .filter(|pane| pane.workspace_id == workspace_id && pane.execution.is_some())
        .collect();
    let failed = |pane: &LogicalPaneRecord| pane.availability == PaneAvailability::Failed;
    if launched.is_empty() {
        Existing::Incomplete { workspace_id }
    } else if launched
        .iter()
        .any(|pane| !failed(pane) && !is_queued(view, pane))
    {
        Existing::Complete { workspace_id }
    } else {
        launched
            .iter()
            .find(|pane| !failed(pane))
            .map_or(Existing::Failed, |pane| Existing::Queued {
                reason: still_queued(name, Some(pane)),
            })
    }
}

async fn submit<C>(
    control: &ControlServiceHandle<C>,
    command: ControlCommand,
) -> Result<u64, ControlServiceError>
where
    C: ServiceCaller + Send + Sync + 'static,
{
    let response = control.mutate_or_forward(command).await?;
    match response.result {
        ControlCommandResult::Accepted { .. } => Ok(response.control_revision),
        ControlCommandResult::Rejected { error } => Err(rejected(error)),
    }
}

/// How often [`remove`] looks again when a pane changed under it.
const REMOVE_ATTEMPTS: usize = 5;

/// Remove workspace `name` unless something may run in it. A launch that is
/// still queued ends with its pane.
///
/// # Errors
/// Fails for an unknown name, a workspace whose pane started, or a control
/// write the leader rejects.
pub async fn remove<C>(
    control: &ControlServiceHandle<C>,
    name: &str,
) -> Result<WorkspaceRemoved, ControlServiceError>
where
    C: ServiceCaller + Send + Sync + 'static,
{
    validate_workspace_name(name).map_err(invalid)?;
    // Kept over attempts: one may have removed the pane already.
    let mut unconfirmed_node = None;
    let mut attempt = 1;
    loop {
        let view = control.read_linearizable_or_forward().await?;
        let removed = remove_once(control, &view, name, &mut unconfirmed_node).await;
        match removed {
            // Every write names the revision it was decided on, so a pane that
            // starts meanwhile is seen here instead of removed.
            Err(ControlServiceError::Rejected {
                error:
                    ControlCommandError::RevisionConflict { .. }
                    | ControlCommandError::GenerationConflict { .. },
            }) if attempt < REMOVE_ATTEMPTS => attempt += 1,
            Err(error) => return Err(error),
            Ok(workspace_id) => {
                return Ok(WorkspaceRemoved {
                    workspace_id,
                    unconfirmed_node,
                });
            }
        }
    }
}

async fn remove_once<C>(
    control: &ControlServiceHandle<C>,
    view: &ControlStateView,
    name: &str,
    unconfirmed_node: &mut Option<String>,
) -> Result<WorkspaceId, ControlServiceError>
where
    C: ServiceCaller + Send + Sync + 'static,
{
    let workspace = view
        .workspaces
        .iter()
        .find(|workspace| workspace.name.as_deref() == Some(name))
        .ok_or_else(|| {
            rejected(ControlCommandError::NotFound {
                resource: ControlResourceKind::Workspace,
                id: name.to_string(),
            })
        })?;
    let workspace_id = workspace.workspace_id.clone();
    let seed = workspace_id.value;
    let panes: Vec<_> = view
        .panes
        .iter()
        .filter(|pane| pane.workspace_id == workspace_id)
        .collect();
    if panes.iter().any(|pane| {
        let over = matches!(
            pane.availability,
            PaneAvailability::Failed | PaneAvailability::Exited
        );
        pane.execution.is_some() && !over && !is_queued(view, pane)
    }) {
        return Err(invalid(format!(
            "workspace '{name}' has a pane that started; only a workspace whose launch is queued, failed or over can be removed"
        )));
    }
    for pane in panes {
        if let Some(execution) = &pane.execution
            && pane.availability != PaneAvailability::Exited
        {
            *unconfirmed_node = Some(
                view.members
                    .iter()
                    .find(|member| member.node_id == execution.node_id)
                    .and_then(|member| member.endpoint.clone())
                    .unwrap_or_else(|| execution.node_id.clone()),
            );
        }
        submit(
            control,
            command(
                seed,
                &format!("remove-pane-{}-{}", pane.pane_id.value, pane.revision),
                ControlCommandRequest::RemovePane {
                    pane_id: pane.pane_id.clone(),
                    expected_revision: pane.revision,
                    expected_generation: pane.execution.as_ref().map(|it| it.generation),
                },
            ),
        )
        .await?;
    }
    for tab in view
        .tabs
        .iter()
        .filter(|tab| tab.workspace_id == workspace_id)
    {
        submit(
            control,
            command(
                seed,
                &format!("remove-tab-{}-{}", tab.tab_id.value, workspace.revision),
                ControlCommandRequest::RemoveTab {
                    tab_id: tab.tab_id.clone(),
                    expected_workspace_revision: workspace.revision,
                },
            ),
        )
        .await?;
    }
    // Control state has no command that removes a workspace; without its name
    // the empty record is out of everyone's way.
    submit(
        control,
        command(
            seed,
            &format!("release-name-{}", workspace.revision),
            ControlCommandRequest::RenameWorkspace {
                workspace_id: workspace_id.clone(),
                expected_revision: workspace.revision,
                name: None,
            },
        ),
    )
    .await?;
    Ok(workspace_id)
}

/// Create workspace `name` with one pane running `launch` on a worker, finish
/// an interrupted create of the same name, or replace a workspace of that name
/// whose launch failed.
///
/// # Errors
/// Fails for an invalid or taken name, no usable worker, a control write
/// the leader rejects, or a pane that does not become ready.
#[allow(clippy::too_many_lines)] // One linear create workflow.
pub async fn create<C>(
    control: &ControlServiceHandle<C>,
    name: &str,
    launch: WorkspaceLaunch,
) -> Result<WorkspacePlaced, ControlServiceError>
where
    C: ServiceCaller + crate::ClusterRuntimeOps + Send + Sync + 'static,
{
    validate_workspace_name(name).map_err(invalid)?;
    if launch.cols == 0 || launch.rows == 0 {
        return Err(invalid("pane dimensions must be positive"));
    }
    if launch.program.is_none() && !launch.args.is_empty() {
        return Err(invalid("program arguments require a program"));
    }
    let view = control.read_linearizable_or_forward().await?;
    let stands = existing(&view, name);
    let replaces = stands == Existing::Failed;
    let interrupted = match stands {
        Existing::Complete { workspace_id } => {
            return Err(rejected(ControlCommandError::AlreadyExists {
                resource: ControlResourceKind::Workspace,
                id: workspace_id.value.to_string(),
            }));
        }
        Existing::Queued { reason } => return Err(invalid(reason)),
        Existing::Incomplete { workspace_id } => Some(workspace_id),
        Existing::Failed | Existing::None => None,
    };
    // Chosen before anything is written: without a member there is no workspace.
    let requested = launch.node.as_deref().map(str::trim);
    let observed = observe(control, &view, requested).await?;
    let Chosen { member, warning } = choose_member(&view, &observed, requested).map_err(invalid)?;
    let node_id = member.node_id.clone();
    let endpoint = member.endpoint.clone();
    if replaces {
        remove(control, name).await?;
    }
    let (workspace_id, mut revision, created) = if let Some(workspace_id) = interrupted {
        let revision = view
            .workspaces
            .iter()
            .find(|workspace| workspace.workspace_id == workspace_id)
            .map_or(0, |workspace| workspace.revision);
        (workspace_id, revision, false)
    } else {
        let workspace_id = WorkspaceId {
            value: crate::ids::new_uuid(),
        };
        let revision = submit(
            control,
            command(
                workspace_id.value,
                "workspace",
                ControlCommandRequest::CreateWorkspace {
                    workspace_id: workspace_id.clone(),
                    name: Some(name.to_string()),
                },
            ),
        )
        .await?;
        (workspace_id, revision, true)
    };
    let seed = workspace_id.value;
    let tab_id = view
        .tabs
        .iter()
        .find(|tab| tab.workspace_id == workspace_id)
        .map_or_else(
            || LogicalTabId {
                value: derived(seed, &format!("tab-{revision}")),
            },
            |tab| tab.tab_id.clone(),
        );
    if !view.tabs.iter().any(|tab| tab.tab_id == tab_id) {
        revision = submit(
            control,
            command(
                seed,
                &format!("tab-{revision}"),
                ControlCommandRequest::PutTab {
                    tab: LogicalTabRecord {
                        tab_id: tab_id.clone(),
                        workspace_id: workspace_id.clone(),
                        name: Some("main".to_string()),
                        layout_schema_version: 1,
                        layout: Vec::new(),
                        revision: 0,
                    },
                    expected_workspace_revision: revision,
                },
            ),
        )
        .await?;
    }
    let pane_id = view
        .panes
        .iter()
        .find(|pane| pane.tab_id == tab_id)
        .map_or_else(
            || LogicalPaneId {
                value: derived(seed, &format!("pane-{revision}")),
            },
            |pane| pane.pane_id.clone(),
        );
    if !view.panes.iter().any(|pane| pane.pane_id == pane_id) {
        submit(
            control,
            command(
                seed,
                &format!("pane-{revision}"),
                ControlCommandRequest::PutPane {
                    pane: LogicalPaneRecord {
                        pane_id: pane_id.clone(),
                        workspace_id: workspace_id.clone(),
                        tab_id: tab_id.clone(),
                        name: None,
                        restart_policy: PaneRestartPolicy::Manual,
                        placement: PlacementIntent {
                            explicit_node_id: launch.node.as_ref().map(|_| node_id.clone()),
                            required_labels: Vec::new(),
                            preferred_labels: Vec::new(),
                        },
                        availability: PaneAvailability::Pending,
                        availability_reason: None,
                        execution: None,
                        revision: 0,
                    },
                    expected_workspace_revision: revision,
                },
            ),
        )
        .await?;
    }
    // The assignment needs the pane's current revision.
    let pane = control
        .read_linearizable_or_forward()
        .await?
        .panes
        .into_iter()
        .find(|pane| pane.pane_id == pane_id)
        .ok_or_else(|| invalid("the new pane disappeared"))?;
    if pane.execution.is_none() {
        submit(
            control,
            command(
                seed,
                &format!("assign-{}", pane.revision),
                ControlCommandRequest::AssignExecution {
                    pane_id: pane_id.clone(),
                    expected_revision: pane.revision,
                    expected_generation: 0,
                    assignment: ExecutionAssignment {
                        node_id: node_id.clone(),
                        generation: 1,
                        execution_id: ExecutionId {
                            value: derived(seed, &format!("execution-{}", pane.revision)),
                        },
                    },
                    launch_spec: Some(WorkerLaunchSpec {
                        program: launch.program.clone(),
                        args: launch.args.clone(),
                        cwd: None,
                        env: Vec::new(),
                        cols: launch.cols,
                        rows: launch.rows,
                    }),
                },
            ),
        )
        .await?;
    }
    await_ready(control, name, &pane_id)
        .await
        .map_err(|error| with_warning(error, warning.as_deref()))?;
    Ok(WorkspacePlaced {
        workspace: WorkspaceCreated {
            workspace_id,
            name: name.to_string(),
            pane_id,
            node_id,
            endpoint,
            created,
        },
        warning,
    })
}

/// `error` with the `warning` its answer has no other place for.
fn with_warning(error: ControlServiceError, warning: Option<&str>) -> ControlServiceError {
    let Some(warning) = warning else {
        return error;
    };
    let warned = |reason: String| format!("{reason} (warning: {warning})");
    match error {
        ControlServiceError::Rejected {
            error: ControlCommandError::InvalidTransition { reason },
        } => invalid(warned(reason)),
        ControlServiceError::RuntimeUnavailable { reason } => {
            ControlServiceError::RuntimeUnavailable {
                reason: warned(reason),
            }
        }
        error => error,
    }
}

/// Wait until the leader's reconciler reports the pane's execution ready,
/// watching this node's committed control state (no network polling). Each
/// committed revision is progress; only a control plane where nothing commits
/// for [`QUORUM_WAIT`] ends the wait early.
///
/// [`QUORUM_WAIT`]: crate::consensus_runtime::QUORUM_WAIT
async fn await_ready<C>(
    control: &ControlServiceHandle<C>,
    name: &str,
    pane_id: &LogicalPaneId,
) -> Result<(), ControlServiceError>
where
    C: ServiceCaller + Send + Sync + 'static,
{
    let node = control.active()?;
    let mut revisions = node.revision_watch();
    let mut seen = false;
    loop {
        let view = node.read_stale_view()?;
        let pane = view.panes.iter().find(|pane| pane.pane_id == *pane_id);
        if pane.is_none() && seen {
            return Err(invalid(format!(
                "workspace '{name}' was removed before its pane started"
            )));
        }
        seen |= pane.is_some();
        if let Some(pane) = pane {
            match pane.availability {
                PaneAvailability::Ready => return Ok(()),
                PaneAvailability::Unavailable if is_queued(&view, pane) => {
                    return Err(invalid(still_queued(name, Some(pane))));
                }
                PaneAvailability::Failed
                | PaneAvailability::Exited
                | PaneAvailability::Unavailable => {
                    return Err(invalid(format!(
                        "the pane did not start ({:?}{})",
                        pane.availability,
                        pane.availability_reason
                            .as_deref()
                            .map_or_default(|reason| format!(": {reason}"))
                    )));
                }
                _ => {}
            }
        }
        match bmux_plugin_sdk::rt::time::timeout(
            crate::consensus_runtime::QUORUM_WAIT,
            revisions.changed(),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                return Err(ControlServiceError::RuntimeUnavailable {
                    reason: "the consensus node stopped".to_string(),
                });
            }
            Err(_) => {
                return Err(ControlServiceError::RuntimeUnavailable {
                    reason: format!(
                        "the control plane committed nothing for {}s while the pane was not ready; {}",
                        crate::consensus_runtime::QUORUM_WAIT.as_secs(),
                        still_queued(name, pane)
                    ),
                });
            }
        }
    }
}

/// Every workspace, summarized, from a linearizable read.
///
/// # Errors
/// Fails when no leader answers.
pub async fn list<C>(
    control: &ControlServiceHandle<C>,
) -> Result<Vec<WorkspaceSummary>, ControlServiceError>
where
    C: ServiceCaller + Send + Sync + 'static,
{
    Ok(summarize(&control.read_linearizable_or_forward().await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> ControlStateView {
        ControlStateView {
            schema_version: 1,
            cluster_id: "c".into(),
            revision: 1,
            membership_epoch: None,
            members: Vec::new(),
            workspaces: Vec::new(),
            tabs: Vec::new(),
            panes: Vec::new(),
            pending_workflows: Vec::new(),
            consistency:
                bmux_cluster_plugin_api::cluster_types::ControlReadConsistency::Linearizable,
        }
    }

    fn member(digit: &str, endpoint: &str, worker: bool) -> ClusterMember {
        ClusterMember {
            cluster_id: "c".into(),
            node_id: format!("node:{}", digit.repeat(64)),
            public_key: "k".into(),
            endpoint: Some(endpoint.into()),
            transport: None,
            capabilities: bmux_cluster_plugin_api::cluster_types::ClusterNodeCapabilities {
                worker,
                ..crate::membership::initializer_capabilities()
            },
            credential_serial: String::new(),
            credential_issuer_node_id: String::new(),
            credential_issuer_public_key: String::new(),
            credential_issued_at_unix_ms: 0,
            credential_expires_at_unix_ms: 0,
            credential_signature: String::new(),
            negotiated_protocol: crate::membership::negotiate_protocol(
                &crate::membership::current_protocol_offer(),
                &crate::membership::current_protocol_offer(),
            )
            .unwrap(),
            joined_at_unix_ms: 0,
            updated_at_unix_ms: 0,
            state: ClusterMemberState::Active,
        }
    }

    fn status(
        member: &ClusterMember,
        liveness: MemberLivenessState,
        reachable: Option<bool>,
    ) -> MemberStatus {
        MemberStatus {
            member: member.clone(),
            liveness,
            reachable,
            compatible: true,
            trusted: true,
            authenticated_at_unix_ms: None,
            observed_at_unix_ms: 0,
            reason: None,
        }
    }

    fn reachable(member: &ClusterMember) -> MemberStatus {
        status(member, MemberLivenessState::Reachable, Some(true))
    }

    fn chosen(
        view: &ControlStateView,
        observed: &[MemberStatus],
        requested: Option<&str>,
    ) -> Result<String, String> {
        choose_member(view, observed, requested)
            .map(|chosen| chosen.member.endpoint.clone().unwrap_or_default())
    }

    /// Members do not report how much they can run.
    #[test]
    fn a_pane_goes_to_an_active_voting_worker_unless_a_member_is_named() {
        let mut view = view();
        view.members = vec![member("1", "gateway", false)];
        assert!(chosen(&view, &[], None).is_err());
        view.members.push(member("2", "worker", true));
        let observed = [reachable(&view.members[1])];
        assert_eq!(chosen(&view, &observed, None).unwrap(), "worker");
        assert_eq!(chosen(&view, &observed, Some("worker")).unwrap(), "worker");
        let error = chosen(&view, &observed, Some("gateway")).unwrap_err();
        assert!(error.contains("cannot run panes"), "{error}");
        let error = chosen(&view, &observed, Some("other")).unwrap_err();
        assert!(error.contains("no cluster member is named"), "{error}");
    }

    /// A member is chosen for what is known about it, not for its committed
    /// role alone.
    #[test]
    fn a_pane_is_not_placed_on_a_member_known_to_be_unusable() {
        let mut view = view();
        // The first wins every tie, so it is passed over for its health.
        view.members = vec![member("1", "down", true), member("2", "up", true)];
        let up = reachable(&view.members[1]);
        for (liveness, reachable, named) in [
            (MemberLivenessState::Unreachable, Some(false), false),
            // An expired credential.
            (MemberLivenessState::Untrusted, Some(false), false),
            // Not probed, or disputed by a probe: only for who names it.
            (MemberLivenessState::Unchecked, None, true),
            (MemberLivenessState::Untrusted, Some(true), true),
        ] {
            let observed = [status(&view.members[0], liveness, reachable), up.clone()];
            assert_eq!(
                chosen(&view, &observed, None).unwrap(),
                "up",
                "{liveness:?}"
            );
            assert_eq!(
                chosen(&view, &observed, Some("down")).is_ok(),
                named,
                "{liveness:?}"
            );
            if named {
                let chosen = choose_member(&view, &observed, Some("down")).unwrap();
                assert!(
                    chosen
                        .warning
                        .as_deref()
                        .is_some_and(|warning| warning.contains("'down' is unknown")),
                    "{chosen:?}"
                );
            }
        }
        let known = [reachable(&view.members[0]), up];
        for requested in [None, Some("down")] {
            let chosen = choose_member(&view, &known, requested).unwrap();
            assert_eq!(chosen.warning, None);
        }
        let down = status(
            &view.members[0],
            MemberLivenessState::Unreachable,
            Some(false),
        );
        view.members[1].state = ClusterMemberState::Revoked;
        let error = chosen(&view, &[down], None).unwrap_err();
        assert!(
            error.contains("member 'down' cannot be reached") && !error.contains("'up'"),
            "{error}"
        );
    }

    /// This node reaches the member, but the leader, which starts panes, waits
    /// for it.
    #[test]
    fn a_pane_is_not_placed_where_the_leader_still_waits_for_a_launch() {
        let mut view = view();
        view.members = vec![member("1", "waiting", true), member("2", "up", true)];
        let observed = [reachable(&view.members[0]), reachable(&view.members[1])];
        assert_eq!(chosen(&view, &observed, None).unwrap(), "waiting");
        let assign = |pane: u128, node: &ClusterMember| ExecutionAssignment {
            node_id: node.node_id.clone(),
            generation: 1,
            execution_id: ExecutionId {
                value: switchy_uuid::Uuid::from_u128(pane),
            },
        };
        let pane = |id: u128, node: &ClusterMember, availability| LogicalPaneRecord {
            pane_id: LogicalPaneId {
                value: switchy_uuid::Uuid::from_u128(id),
            },
            workspace_id: WorkspaceId {
                value: switchy_uuid::Uuid::nil(),
            },
            tab_id: LogicalTabId {
                value: switchy_uuid::Uuid::nil(),
            },
            name: None,
            restart_policy: PaneRestartPolicy::Manual,
            placement: PlacementIntent {
                explicit_node_id: None,
                required_labels: Vec::new(),
                preferred_labels: Vec::new(),
            },
            availability,
            availability_reason: None,
            execution: Some(assign(id, node)),
            revision: 1,
        };
        // The other member has more panes, so spreading alone prefers this one.
        view.panes = vec![
            pane(1, &view.members[0], PaneAvailability::Unavailable),
            pane(2, &view.members[1], PaneAvailability::Ready),
            pane(3, &view.members[1], PaneAvailability::Ready),
        ];
        // Lost after it ran: that says nothing about the member now.
        assert_eq!(chosen(&view, &observed, None).unwrap(), "waiting");
        view.pending_workflows = vec![bmux_cluster_plugin_api::cluster_types::PendingWorkflow {
            principal_id: PRINCIPAL.into(),
            control_command: command(
                switchy_uuid::Uuid::from_u128(9),
                "assign",
                ControlCommandRequest::AssignExecution {
                    pane_id: view.panes[0].pane_id.clone(),
                    expected_revision: 0,
                    expected_generation: 0,
                    assignment: assign(1, &view.members[0]),
                    launch_spec: None,
                },
            ),
        }];
        assert_eq!(chosen(&view, &observed, None).unwrap(), "up");
        assert_eq!(
            chosen(&view, &observed, Some("waiting")).unwrap(),
            "waiting"
        );
    }

    #[test]
    fn workspace_names_are_single_uri_segments() {
        assert!(validate_workspace_name("dev").is_ok());
        assert!(validate_workspace_name("dev.2_x-y").is_ok());
        for bad in ["", "-dev", "a/b", "has space", &"x".repeat(65)] {
            assert!(validate_workspace_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn derived_ids_are_stable_per_seed_and_purpose() {
        let seed = switchy_uuid::Uuid::new_v4();
        assert_eq!(derived(seed, "tab"), derived(seed, "tab"));
        assert_ne!(derived(seed, "tab"), derived(seed, "pane"));
    }

    #[test]
    fn an_existing_name_is_complete_only_with_an_execution() {
        let mut view = view();
        assert_eq!(existing(&view, "dev"), Existing::None);
        let workspace_id = WorkspaceId {
            value: switchy_uuid::Uuid::new_v4(),
        };
        view.workspaces.push(WorkspaceRecord {
            workspace_id: workspace_id.clone(),
            name: Some("dev".into()),
            revision: 1,
        });
        assert_eq!(
            existing(&view, "dev"),
            Existing::Incomplete {
                workspace_id: workspace_id.clone()
            }
        );
        let tab_id = LogicalTabId {
            value: switchy_uuid::Uuid::new_v4(),
        };
        view.panes.push(LogicalPaneRecord {
            pane_id: LogicalPaneId {
                value: switchy_uuid::Uuid::new_v4(),
            },
            workspace_id: workspace_id.clone(),
            tab_id,
            name: None,
            restart_policy: PaneRestartPolicy::Manual,
            placement: PlacementIntent {
                explicit_node_id: None,
                required_labels: Vec::new(),
                preferred_labels: Vec::new(),
            },
            availability: PaneAvailability::Ready,
            availability_reason: None,
            execution: Some(ExecutionAssignment {
                node_id: "n".into(),
                generation: 1,
                execution_id: ExecutionId {
                    value: switchy_uuid::Uuid::new_v4(),
                },
            }),
            revision: 2,
        });
        assert_eq!(existing(&view, "dev"), Existing::Complete { workspace_id });
        let summary = summarize(&view);
        assert_eq!(summary.len(), 1);
        assert_eq!((summary[0].panes, summary[0].ready), (1, 1));
        assert_eq!(summary[0].nodes, vec!["n".to_string()]);
    }
}
