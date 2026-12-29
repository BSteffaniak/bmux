//! Plugin-owned client adapter for native federated attach.
//!
//! A `cluster://` attach shows a workspace's logical layout, read from the ingress node, with the
//! screens of its panes' executions, which run on worker nodes. The ingress names each
//! execution's worker and signs a lease to observe it (`cluster-attach-state` `routes`); the
//! session follows each worker over a connection of its own (see [`workers`]) and has it push
//! frames of the executions it runs there (`cluster-worker-stream` `observe`). Each stream's
//! screen is a replica grid kept only by those frames, and frames written from it bring the
//! renderer's replica level with it: frames relay through the session, which neither polls
//! workers nor parses terminal output.
//! Replicas follow their source's size: a viewport change resizes the workers' panes, whose
//! frames then carry the new size.
//!
//! A pane whose worker cannot be followed shows a notice in place of its screen (see [`notice`])
//! and refuses input; the other panes go on. It keeps its stream and its focus, so nothing typed
//! into it lands in another pane, and its screen is back once the worker answers.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

mod ingress;
mod notice;
mod workers;

use crate::ingress::Ingress;
use crate::notice::{Notice, PaneNotice};
use crate::workers::{Followed, OwnedTask, SILENCE_LIMIT, WorkerEvent, Workers};
use bmux_client::{
    AttachDeltaSequence, AttachDetachOutcome, AttachEndpointConnector, AttachProvider,
    AttachProviderAck, AttachProviderAction, AttachProviderBackend, AttachProviderError,
    AttachProviderFuture, AttachProviderInput, AttachProviderSession, AttachProviderSnapshot,
    AttachProviderViewport, AttachResumeState, AttachSession, AttachSessionError,
    AttachSessionFuture, AttachStreamCursor, AttachStreamId, AttachStreamSnapshot, AttachTarget,
    AttachViewRevision, BmuxClient, ClientError, ResolvedAttachTarget,
};
use bmux_cluster_plugin_api::cluster_types::{
    AttachLayout, ExecutionRef, ObservedExecution, WorkerAuthority, WorkerRoute,
};
use bmux_cluster_plugin_api::{
    cluster_attach_command, cluster_attach_state, cluster_control_state, cluster_control_watch,
};
use bmux_tabs_plugin_api::attach_actions::{GOTO_TAB, NEXT_TAB, PREV_TAB};
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use switchy_async::sync::mpsc;
use switchy_async::time::Instant;

const CLUSTER_PROVIDER_ID: &str = "bmux.cluster";

/// How long a pane without a screen stays empty before it says that its machine is waited for. Its
/// screen mostly comes before that, and then nothing was shown in its place.
const LATE_PANE_QUIET: std::time::Duration = std::time::Duration::from_millis(500);

/// The wait before an input write that failed in a way that can pass is retried, which doubles
/// up to [`INPUT_RETRY_MAX`]. It stays short: what kept the input from arriving (a leader being
/// elected, say) can be over any moment, and the key is late by the rest of the wait.
const INPUT_RETRY_FIRST: std::time::Duration = std::time::Duration::from_millis(100);
const INPUT_RETRY_MAX: std::time::Duration = std::time::Duration::from_millis(400);

/// How long one input may take to reach its worker, retries included. One that takes longer is
/// given up, so nothing typed arrives long after.
const INPUT_LIMIT: std::time::Duration = std::time::Duration::from_secs(8);

/// [`INPUT_LIMIT`] for a pane whose last input was given up: the view waits meanwhile, and what
/// kept that one from arriving (no quorum, say) mostly keeps the next one too.
const NEXT_INPUT_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a pane shows over its screen that input did not reach it.
const MARK_TIME: std::time::Duration = std::time::Duration::from_secs(10);

/// How long the ingress may take over each answer while a workspace opens. The cluster waits half
/// a minute for a quorum (an election, say, over slow links) and then says that it has none, which
/// tells whoever opens it more than giving up before.
const OPEN_ANSWER_LIMIT: std::time::Duration = std::time::Duration::from_secs(40);

/// How long selecting a tab may take; the view waits meanwhile.
const SELECT_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long after the control state could not be read, or a worker's pane not be resized, the
/// session tries again.
const RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Debug)]
pub struct ClusterAttachProvider;

#[derive(Debug)]
struct ClusterAttachTarget {
    cluster: String,
    /// The workspace's id, or the name it has when it is first opened.
    workspace: String,
    /// The id of the workspace that was opened. Opening the target again is for that one: by
    /// then it may have another name, and another workspace its old name.
    opened: std::sync::OnceLock<switchy_uuid::Uuid>,
}

impl ClusterAttachTarget {
    /// The workspace in `workspaces` that opens for this target.
    fn find_workspace<'a>(
        &self,
        workspaces: &'a [bmux_cluster_plugin_api::cluster_types::WorkspaceRecord],
    ) -> Option<&'a bmux_cluster_plugin_api::cluster_types::WorkspaceRecord> {
        let opened = self.opened.get();
        workspaces.iter().find(|record| match opened {
            Some(opened) => record.workspace_id.value == *opened,
            None => {
                record.workspace_id.value.to_string() == self.workspace
                    || record.name.as_deref() == Some(self.workspace.as_str())
            }
        })
    }
}

impl ResolvedAttachTarget for ClusterAttachTarget {
    fn provider_id(&self) -> &str {
        CLUSTER_PROVIDER_ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl AttachProvider for ClusterAttachProvider {
    fn id(&self) -> &str {
        CLUSTER_PROVIDER_ID
    }

    fn priority(&self) -> i32 {
        100
    }

    fn supports(&self, target: &AttachTarget) -> bool {
        target.scheme() == Some("cluster")
    }

    /// The selected server (local, or a saved host chosen with `--target`) is the
    /// cluster ingress: a cluster id names no endpoint to dial.
    fn requires_fallback_client(&self) -> bool {
        true
    }

    fn resolve(
        &self,
        target: &AttachTarget,
    ) -> Result<Arc<dyn ResolvedAttachTarget>, AttachProviderError> {
        let (cluster, workspace) = target.reference().split_once('/').ok_or_else(|| {
            AttachProviderError::InvalidTarget {
                provider_id: CLUSTER_PROVIDER_ID.to_string(),
                target: target.raw().to_string(),
                reason: "expected cluster://<cluster>/<workspace>".to_string(),
            }
        })?;
        if cluster.trim().is_empty() || workspace.trim().is_empty() || workspace.contains('/') {
            return Err(AttachProviderError::InvalidTarget {
                provider_id: CLUSTER_PROVIDER_ID.to_string(),
                target: target.raw().to_string(),
                reason: "cluster and workspace must be non-empty single path segments".to_string(),
            });
        }
        Ok(Arc::new(ClusterAttachTarget {
            cluster: cluster.to_string(),
            workspace: workspace.to_string(),
            opened: std::sync::OnceLock::new(),
        }))
    }

    fn open(
        &self,
        resolved: Arc<dyn ResolvedAttachTarget>,
        resume: Option<AttachResumeState>,
        context: bmux_client::AttachProviderOpenContext,
    ) -> AttachProviderFuture<'_, AttachProviderSession> {
        Box::pin(async move {
            let target = resolved
                .as_any()
                .downcast_ref::<ClusterAttachTarget>()
                .ok_or_else(|| AttachProviderError::InvalidTarget {
                    provider_id: CLUSTER_PROVIDER_ID.to_string(),
                    target: String::new(),
                    reason: format!(
                        "resolved plan belongs to provider '{}'",
                        resolved.provider_id()
                    ),
                })?;
            // Workers are dialed directly, so the connector is needed even with a client in hand.
            let connector =
                context
                    .endpoint_connector
                    .ok_or_else(|| AttachProviderError::OpenFailed {
                        provider_id: CLUSTER_PROVIDER_ID.to_string(),
                        reason: "cluster provider requires the generic endpoint connector"
                            .to_string(),
                    })?;
            let client =
                context
                    .fallback_client
                    .ok_or_else(|| AttachProviderError::Unrecoverable {
                        provider_id: CLUSTER_PROVIDER_ID.to_string(),
                        reason: "cluster provider requires a connection to the selected server"
                            .to_string(),
                    })?;
            let principal_id = format!("principal:{}", client.principal_id());
            let viewport = initial_viewport(context.viewport);
            let session = ClusterAttachSession::open(
                client,
                connector,
                target,
                principal_id,
                viewport,
                resume,
            )
            .await
            .map_err(|failure| match failure {
                OpenFailure::Retry(error) => AttachProviderError::OpenFailed {
                    provider_id: CLUSTER_PROVIDER_ID.to_string(),
                    reason: error.to_string(),
                },
                OpenFailure::Ended(reason) => AttachProviderError::Unrecoverable {
                    provider_id: CLUSTER_PROVIDER_ID.to_string(),
                    reason,
                },
            })?;
            Ok(AttachProviderSession {
                backend: AttachProviderBackend::Session(Box::new(session)),
                target: Some(target.workspace.clone()),
            })
        })
    }
}

/// Why a session could not open.
#[derive(Debug)]
enum OpenFailure {
    /// It may open later (a connection lost, no quorum yet, a worker unreachable).
    Retry(AttachSessionError),
    /// It cannot open as things stand: the ingress is of another cluster or refuses this
    /// client, or the workspace is gone.
    Ended(String),
}

impl From<AttachSessionError> for OpenFailure {
    fn from(error: AttachSessionError) -> Self {
        Self::Retry(error)
    }
}

impl From<LayoutError> for OpenFailure {
    fn from(error: LayoutError) -> Self {
        Self::Retry(error.into())
    }
}

impl From<ClientError> for OpenFailure {
    fn from(error: ClientError) -> Self {
        use bmux_ipc::{ErrorClass, ErrorCode};
        let refused = matches!(
            error,
            ClientError::ServerError {
                code: ErrorCode::PermissionDenied
                    | ErrorCode::VersionMismatch
                    | ErrorCode::UnsupportedRepresentation
                    | ErrorCode::ServiceIncompatible,
                ..
            }
        );
        if refused || error.is_service_absent() || error.class() == ErrorClass::Protocol {
            Self::Ended(error.to_string())
        } else {
            Self::Retry(provider_error(error))
        }
    }
}

/// Fails unless the ingress is a member of `cluster` (its id, or the name it was created
/// with). Membership is read from the ingress's own records, so this needs no quorum.
fn require_cluster(
    identity: &bmux_cluster_plugin_api::cluster_types::ClusterIdentity,
    cluster: &str,
) -> Result<(), OpenFailure> {
    let Some(cluster_id) = identity.cluster_id.as_deref() else {
        return Err(OpenFailure::Ended(format!(
            "the selected server is in no cluster, so it cannot open cluster '{cluster}'"
        )));
    };
    if cluster_id == cluster || identity.cluster_name.as_deref() == Some(cluster) {
        return Ok(());
    }
    Err(OpenFailure::Ended(format!(
        "ingress belongs to cluster '{}', not '{cluster}'",
        identity.cluster_name.as_deref().unwrap_or(cluster_id)
    )))
}

/// The tab a session of `workspace` opens on: the one `resume` showed, while a pane it showed
/// is still there, otherwise the first with a pane. `None` when the workspace has no pane.
fn opened_tab(
    view: &bmux_cluster_plugin_api::cluster_types::ControlStateView,
    workspace: &bmux_cluster_plugin_api::cluster_types::WorkspaceId,
    resume: Option<&AttachResumeState>,
) -> Option<bmux_cluster_plugin_api::cluster_types::LogicalTabId> {
    let panes = || {
        view.panes
            .iter()
            .filter(|pane| pane.workspace_id == *workspace)
    };
    resume
        .into_iter()
        .flat_map(|resume| &resume.streams)
        .find_map(|stream| panes().find(|pane| pane.pane_id.value == stream.surface_id))
        .map(|pane| pane.tab_id.clone())
        .or_else(|| {
            view.tabs
                .iter()
                .filter(|tab| tab.workspace_id == *workspace)
                .find(|tab| panes().any(|pane| pane.tab_id == tab.tab_id))
                .map(|tab| tab.tab_id.clone())
        })
}

/// The size used before the renderer reports one: the viewer's terminal when the host
/// knows it, otherwise the conventional 80x24. A zero dimension is never laid out.
fn initial_viewport(viewport: Option<(u16, u16)>) -> (u16, u16) {
    match viewport {
        Some((columns, rows)) if columns > 0 && rows > 0 => (columns, rows),
        _ => (80, 24),
    }
}

/// One stream's screen as the session holds it: a grid kept only by its worker's frames, and
/// where the worker's and the renderer's replicas of it stand.
struct StreamReplica {
    generation: u64,
    grid: bmux_terminal_grid::TerminalGrid,
    /// The last worker frame applied; `None` until the first, and again once the worker is down.
    upstream: Option<bmux_terminal_grid::ReplicaCursor>,
    /// What the renderer's replica holds: frames for it are written since.
    downstream: Downstream,
    /// What the renderer's replica will hold once it takes the snapshot last built, which may
    /// never reach it (the view that built it was abandoned).
    snapshotted: Option<Downstream>,
    sync_update_active: bool,
}

/// What the renderer's replica of a stream holds.
enum Downstream {
    /// The stream's screen, up to this cursor, whose epoch is the stream cursor's offset.
    Screen(bmux_terminal_grid::ReplicaCursor),
    /// A notice in its place.
    Notice(Notice),
    /// The stream's screen with a mark over it.
    Marked(Box<notice::MarkedScreen>),
}

impl Default for Downstream {
    fn default() -> Self {
        Self::Screen(bmux_terminal_grid::ReplicaCursor::default())
    }
}

impl StreamReplica {
    fn new(generation: u64) -> Result<Self, AttachSessionError> {
        Ok(Self {
            generation,
            grid: bmux_terminal_grid::TerminalGrid::new(
                1,
                1,
                bmux_terminal_grid::GridLimits::default(),
            )
            .map_err(|error| provider_reason(format!("stream grid failed: {error}")))?,
            upstream: None,
            downstream: Downstream::default(),
            snapshotted: None,
            sync_update_active: false,
        })
    }

    const fn hydrated(&self) -> bool {
        self.upstream.is_some()
    }

    /// Apply a frame the worker pushed.
    ///
    /// # Errors
    /// The frame was not written for this replica: the worker must send a reset frame.
    fn apply_upstream(
        &mut self,
        frame: &[u8],
        sync_update_active: bool,
    ) -> Result<(), bmux_terminal_grid::FrameApplyError> {
        let mut cursor = self.upstream.unwrap_or_default();
        self.grid.apply_frame(frame, &mut cursor)?;
        self.upstream = Some(cursor);
        self.sync_update_active = sync_update_active;
        Ok(())
    }

    /// What a renderer's new replica starts with: the whole screen, or `notice` in its place.
    /// The renderer's replica holds it once the snapshot is adopted
    /// ([`adopt_snapshot_replicas`]).
    fn snapshot(
        &mut self,
        stream_id: AttachStreamId,
        surface_id: switchy_uuid::Uuid,
        notice: Option<Notice>,
    ) -> Result<AttachStreamSnapshot, AttachSessionError> {
        let (frame, offset, sync_update_active, holds) = if let Some(notice) = notice {
            let (frame, offset) = notice.frame()?;
            (frame, offset, false, Downstream::Notice(notice))
        } else {
            let mut frame = Vec::new();
            let next = self
                .grid
                .write_frame_since(bmux_terminal_grid::ReplicaCursor::default(), 0, &mut frame)
                .next;
            (
                frame,
                next.epoch,
                self.sync_update_active,
                Downstream::Screen(next),
            )
        };
        self.snapshotted = Some(holds);
        Ok(AttachStreamSnapshot {
            cursor: AttachStreamCursor {
                stream_id,
                surface_id,
                generation: self.generation,
                offset,
            },
            sync_update_active,
            frame,
        })
    }

    /// The renderer's replica is not what it was sent any more: it is sent the whole screen next.
    fn forget_downstream(&mut self) {
        self.downstream = Downstream::default();
    }

    /// The frame bringing the renderer's replica at `cursor` level with this one; `cursor`
    /// advances past it. The renderer draws it at `drawn` (columns, rows), with `mark` over it.
    fn relay(
        &mut self,
        cursor: &mut AttachStreamCursor,
        drawn: (u16, u16),
        mark: Option<&str>,
    ) -> Result<bmux_client::AttachStreamFrame, AttachSessionError> {
        if let Some(mark) = mark {
            let followed = match &mut self.downstream {
                Downstream::Marked(marked) => marked.follow(&mut self.grid, mark, drawn),
                Downstream::Screen(_) | Downstream::Notice(_) => None,
            };
            let reset = followed.is_none();
            let (frame, offset) = if let Some(followed) = followed {
                followed
            } else {
                let (marked, frame, offset) =
                    notice::MarkedScreen::new(&mut self.grid, mark, drawn)?;
                self.downstream = Downstream::Marked(Box::new(marked));
                (frame, offset)
            };
            let base = cursor.clone();
            cursor.offset = offset;
            return Ok(bmux_client::AttachStreamFrame {
                cursor: base,
                end_offset: offset,
                reset,
                sync_update_active: self.sync_update_active,
                frame,
            });
        }
        // Drawing resizes the renderer's replica to the scene, which a worker's pane follows
        // only later, or never while another viewer has it at another size. A frame that builds
        // on the screen before does not apply to such a replica.
        let as_drawn =
            (self.grid.width(), self.grid.height()) == (usize::from(drawn.0), usize::from(drawn.1));
        let since = match &self.downstream {
            Downstream::Screen(since) if as_drawn => *since,
            // In place of a notice or a mark, too, the renderer gets the whole screen.
            Downstream::Screen(_) | Downstream::Notice(_) | Downstream::Marked(_) => {
                bmux_terminal_grid::ReplicaCursor::default()
            }
        };
        let mut frame = Vec::new();
        let summary = self.grid.write_frame_since(since, 0, &mut frame);
        let base = cursor.clone();
        self.downstream = Downstream::Screen(summary.next);
        cursor.offset = summary.next.epoch;
        Ok(bmux_client::AttachStreamFrame {
            cursor: base,
            end_offset: summary.next.epoch,
            reset: summary.reset,
            sync_update_active: self.sync_update_active,
            frame,
        })
    }

    /// The frame that shows `notice` to the renderer, unless its replica at `cursor` does
    /// already.
    fn relay_notice(
        &mut self,
        cursor: &mut AttachStreamCursor,
        notice: Notice,
    ) -> Result<Option<bmux_client::AttachStreamFrame>, AttachSessionError> {
        if matches!(&self.downstream, Downstream::Notice(shown) if *shown == notice) {
            return Ok(None);
        }
        let (frame, offset) = notice.frame()?;
        let base = cursor.clone();
        self.downstream = Downstream::Notice(notice);
        cursor.offset = offset;
        Ok(Some(bmux_client::AttachStreamFrame {
            cursor: base,
            end_offset: offset,
            reset: true,
            sync_update_active: false,
            frame,
        }))
    }
}

/// The renderer takes `snapshot` (as a snapshot or in a reconciliation delta): its replicas of
/// the snapshot's streams stand where the snapshot leaves them.
fn adopt_snapshot_replicas(
    replicas: &mut BTreeMap<AttachStreamId, StreamReplica>,
    snapshot: &AttachProviderSnapshot,
) {
    for stream in &snapshot.streams {
        if let Some(replica) = replicas.get_mut(&stream.cursor.stream_id)
            && let Some(snapshotted) = replica.snapshotted.take()
        {
            replica.downstream = snapshotted;
        }
    }
}

/// Frames bringing the renderer's replicas of the `changed` streams level with the session's,
/// in stream order; their cursors advance. `drawn` tells the size a surface is drawn at, and
/// `mark` what a stream's screen is marked with.
fn relay_frames(
    streams: &mut [AttachStreamCursor],
    replicas: &mut BTreeMap<AttachStreamId, StreamReplica>,
    changed: &BTreeSet<AttachStreamId>,
    drawn: impl Fn(switchy_uuid::Uuid) -> (u16, u16),
    mark: impl Fn(&AttachStreamId) -> Option<String>,
) -> Result<Vec<bmux_client::AttachProviderChange>, AttachSessionError> {
    streams
        .iter_mut()
        .filter(|cursor| changed.contains(&cursor.stream_id))
        .filter_map(|cursor| {
            let replica = replicas
                .get_mut(&cursor.stream_id)
                .filter(|replica| replica.generation == cursor.generation && replica.hydrated())?;
            let mark = mark(&cursor.stream_id);
            let relayed = replica.relay(cursor, drawn(cursor.surface_id), mark.as_deref());
            Some(relayed.map(bmux_client::AttachProviderChange::StreamFrame))
        })
        .collect()
}

/// A stream to observe: its execution and the lease the ingress signed for it.
struct ObserveTarget {
    stream_id: AttachStreamId,
    execution: ExecutionRef,
    authority: WorkerAuthority,
}

/// A pane of the layout with a ready execution, which is followed as a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReadyPane {
    followed: Followed,
    node_id: String,
    name: Option<String>,
}

/// The panes of a layout with a ready execution.
fn ready_panes(
    layout: &bmux_cluster_plugin_api::cluster_types::AttachLayout,
) -> Result<Vec<ReadyPane>, AttachSessionError> {
    layout
        .panes
        .iter()
        .filter(|pane| {
            pane.availability == bmux_cluster_plugin_api::cluster_types::PaneAvailability::Ready
        })
        .filter_map(|pane| Some((pane, pane.execution.as_ref()?)))
        .map(|(pane, assignment)| {
            Ok(ReadyPane {
                followed: Followed {
                    stream_id: AttachStreamId::new(format!(
                        "execution:{}",
                        assignment.execution_id.value
                    ))?,
                    execution: ExecutionRef {
                        execution_id: assignment.execution_id.clone(),
                        generation: assignment.generation,
                    },
                },
                node_id: assignment.node_id.clone(),
                name: pane.name.clone(),
            })
        })
        .collect()
}

/// The endpoint of worker `node_id` and what to observe there, from the `routes` to `followed`,
/// each checked to be to that worker and for the execution generation it was asked for.
fn route_plan(
    node_id: &str,
    followed: &[Followed],
    routes: Vec<WorkerRoute>,
) -> Result<(String, Vec<ObserveTarget>), AttachSessionError> {
    if routes.len() != followed.len() {
        return Err(provider_reason(format!(
            "ingress returned {} worker routes for {} executions",
            routes.len(),
            followed.len()
        )));
    }
    let mut endpoint = None;
    let mut targets = Vec::with_capacity(routes.len());
    let mut seen = BTreeSet::new();
    for route in routes {
        let Followed {
            stream_id,
            execution,
        } = followed
            .iter()
            .find(|followed| followed.execution.execution_id == route.execution_id)
            .ok_or_else(|| {
                provider_reason(format!(
                    "ingress routed execution {} that was not asked for",
                    route.execution_id.value
                ))
            })?;
        if route.generation != execution.generation
            || route.authority.execution_id != execution.execution_id
            || route.authority.generation != execution.generation
        {
            return Err(provider_reason(format!(
                "worker route for execution {} is not for generation {}",
                execution.execution_id.value, execution.generation
            )));
        }
        if !seen.insert(execution.execution_id.value) {
            return Err(provider_reason(format!(
                "ingress routed execution {} twice",
                execution.execution_id.value
            )));
        }
        if route.node_id != node_id
            || *endpoint.get_or_insert_with(|| route.endpoint.clone()) != route.endpoint
        {
            return Err(provider_reason(format!(
                "execution {} runs on another worker now",
                execution.execution_id.value
            )));
        }
        targets.push(ObserveTarget {
            stream_id: stream_id.clone(),
            execution: execution.clone(),
            authority: route.authority,
        });
    }
    let endpoint =
        endpoint.ok_or_else(|| provider_reason("no execution to route was named".to_string()))?;
    Ok((endpoint, targets))
}

/// The worker panes whose pushed frames are `targets`' streams, checked to be exactly the
/// executions asked for.
fn observed_panes(
    targets: &[ObserveTarget],
    observed: Vec<ObservedExecution>,
) -> Result<BTreeMap<switchy_uuid::Uuid, AttachStreamId>, AttachSessionError> {
    if observed.len() != targets.len() {
        return Err(provider_reason(format!(
            "worker observes {} executions of the {} asked for",
            observed.len(),
            targets.len()
        )));
    }
    let mut panes = BTreeMap::new();
    for execution in observed {
        let target = targets
            .iter()
            .find(|target| {
                target.execution.execution_id == execution.execution_id
                    && target.execution.generation == execution.generation
            })
            .ok_or_else(|| {
                provider_reason(format!(
                    "worker observes execution {} generation {}, which was not asked for",
                    execution.execution_id.value, execution.generation
                ))
            })?;
        // As many executions as asked for, none twice and no pane twice: exactly those asked.
        if panes
            .values()
            .any(|stream_id| *stream_id == target.stream_id)
            || panes
                .insert(execution.pane_id, target.stream_id.clone())
                .is_some()
        {
            return Err(provider_reason(format!(
                "worker observes execution {} or its pane more than once",
                execution.execution_id.value
            )));
        }
    }
    Ok(panes)
}

struct ClusterAttachSession {
    ingress: Ingress,
    /// The control revisions the ingress pushes; they end with its connection.
    revisions: mpsc::UnboundedReceiver<u64>,
    workers: Workers,
    /// The panes with a stream from a worker, by stream.
    panes: BTreeMap<AttachStreamId, ShownPane>,
    /// The machines' names, by node id.
    machines: BTreeMap<String, String>,
    /// Streams whose screens changed since the renderer was told.
    changed: BTreeSet<AttachStreamId>,
    cluster: String,
    workspace_id: switchy_uuid::Uuid,
    tab_id: bmux_cluster_plugin_api::cluster_types::LogicalTabId,
    principal_id: String,
    /// Scopes this attach's command ids: a later attach restarts its command sequence, and
    /// workers remember the outcome of each command id they applied.
    attach_nonce: switchy_uuid::Uuid,
    snapshot: Option<AttachProviderSnapshot>,
    view_revision: AttachViewRevision,
    control_revision: u64,
    event_sequence: AttachDeltaSequence,
    streams: Vec<AttachStreamCursor>,
    replicas: BTreeMap<AttachStreamId, StreamReplica>,
    scene: bmux_attach_layout_protocol::AttachScene,
    pending_events: std::collections::VecDeque<bmux_client::AttachProviderEvent>,
    unzoomed_scene: Option<bmux_attach_layout_protocol::AttachScene>,
    zoomed_pane: Option<switchy_uuid::Uuid>,
    viewport: (u16, u16),
    /// When to read the layout, which may have changed.
    layout_at: Option<Instant>,
    /// The layout must be taken even if it did not change: the viewport did.
    relayout: bool,
    layout_read: Option<LayoutRead>,
    /// Inputs that were given up while the ingress still had them: until it answers, each may
    /// yet arrive, and later input to its stream would overtake it.
    open_inputs: BTreeMap<AttachStreamId, SendingInput>,
    /// How many resizes of workers' panes this attach asked for: each has an id of its own.
    resizes: u64,
    resized_tx: mpsc::UnboundedSender<Resized>,
    resized: mpsc::UnboundedReceiver<Resized>,
    detached: bool,
}

/// An input on its way to its worker, and the answer to it.
type SendingInput =
    std::pin::Pin<Box<dyn Future<Output = Result<InputAnswer, ClientError>> + Send>>;

type InputAnswer = Result<
    bmux_cluster_plugin_api::cluster_types::WorkerMutationAck,
    bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
>;

/// A layout being read, so that waiting for it holds up no pane.
struct LayoutRead {
    _reading: OwnedTask,
    layout: switchy_async::sync::oneshot::Receiver<Result<AttachLayout, LayoutError>>,
}

/// Why the layout could not be read.
#[derive(Debug)]
enum LayoutError {
    /// The cluster cannot say now (it has no quorum or leader): the view stays as it is.
    Unavailable(String),
    /// The workspace has no such layout, or the ingress is gone.
    Failed(AttachSessionError),
}

impl From<LayoutError> for AttachSessionError {
    fn from(error: LayoutError) -> Self {
        match error {
            LayoutError::Unavailable(reason) => provider_reason(reason),
            LayoutError::Failed(error) => error,
        }
    }
}

/// A pane whose screen a worker pushes, as this session shows it.
struct ShownPane {
    node_id: String,
    name: Option<String>,
    /// Until when it stays empty while its screen is waited for; `None` once it says so.
    quiet_until: Option<Instant>,
    /// How many inputs were refused since the last one that arrived.
    refused: usize,
    /// How many inputs since then may have arrived or not: nobody confirmed them.
    unconfirmed: usize,
    /// Until when the pane shows the two over its screen.
    marked_until: Option<Instant>,
    /// The size it has here, which its worker is to give it.
    wanted: Option<(u16, u16)>,
    /// The size its worker last gave it for this session.
    given: Option<(u16, u16)>,
    resizing: Option<OwnedTask>,
    resize_at: Option<Instant>,
}

/// The outcome of asking a worker for a pane's size.
struct Resized {
    stream_id: AttachStreamId,
    size: (u16, u16),
    outcome: Result<(), String>,
}

/// What became of one input.
enum Delivery {
    Sent,
    /// The pane's worker went down before it confirmed the input, which may have arrived.
    WorkerDown,
    /// Nobody confirmed the input in time, for this reason. It may have arrived.
    Unconfirmed(String),
    /// The worker or the ingress refused the input, for this reason.
    Refused(String),
}

/// How far work for a followed pane came.
enum Waited<T> {
    Done(T),
    /// The pane's worker is down.
    WorkerDown,
    /// It took too long.
    Late,
}

impl std::fmt::Debug for ClusterAttachSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClusterAttachSession")
            .field("cluster", &self.cluster)
            .field("workspace_id", &self.workspace_id)
            .field("tab_id", &self.tab_id)
            .field("principal_id", &self.principal_id)
            .field("view_revision", &self.view_revision)
            .field("control_revision", &self.control_revision)
            .field("event_sequence", &self.event_sequence)
            .field("viewport", &self.viewport)
            .field("detached", &self.detached)
            .finish_non_exhaustive()
    }
}

impl ClusterAttachSession {
    async fn open(
        client: BmuxClient,
        connector: Arc<dyn AttachEndpointConnector>,
        target: &ClusterAttachTarget,
        principal_id: String,
        viewport: (u16, u16),
        resume: Option<AttachResumeState>,
    ) -> Result<Self, OpenFailure> {
        // The ingress pushes each control revision it applies to this connection, so the layout
        // is read when it changes.
        let mut client =
            bmux_client::StreamingBmuxClient::from_client(client).map_err(provider_error)?;
        let usual_limit = client.set_request_timeout(OPEN_ANSWER_LIMIT);
        client.enable_event_push().await?;
        let identity = bmux_cluster_plugin_api::cluster_query::client::identity(&mut client)
            .await
            .map_err(|error| ClientError::from_typed_service_error("cluster identity", &error))?;
        require_cluster(&identity, &target.cluster)?;
        cluster_control_watch::client::watch(&mut client, true)
            .await
            .map_err(|error| ClientError::from_typed_service_error("control watch", &error))?
            .map_err(|error| provider_reason(format!("control watch refused: {error:?}")))?;
        let view = cluster_control_state::client::read_linearizable(&mut client)
            .await
            .map_err(|error| ClientError::from_typed_service_error("control-state read", &error))?
            .map_err(|error| provider_reason(format!("control-state read failed: {error:?}")))?;
        let workspace = &target.workspace;
        let record = target
            .find_workspace(&view.workspaces)
            .ok_or_else(|| OpenFailure::Ended(format!("workspace '{workspace}' was not found")))?;
        let workspace_id = record.workspace_id.value;
        let tab_id = opened_tab(&view, &record.workspace_id, resume.as_ref())
            .ok_or_else(|| OpenFailure::Ended(format!("workspace '{workspace}' has no panes")))?;
        let layout = cluster_attach_state::client::layout(
            &mut client,
            record.workspace_id.clone(),
            Some(tab_id),
            viewport.0,
            viewport.1,
        )
        .await
        .map_err(|error| ClientError::from_typed_service_error("logical layout", &error))?
        .map_err(|error| provider_reason(format!("logical layout failed: {error:?}")))?;
        client.set_request_timeout(usual_limit);
        let (ingress, revisions) = Ingress::share(client);
        let (resized_tx, resized) = mpsc::unbounded_channel();
        let mut session = Self {
            workers: Workers::new(
                connector,
                ingress.clone(),
                record.workspace_id.clone(),
                principal_id.clone(),
            ),
            ingress: ingress.waiting(OPEN_ANSWER_LIMIT),
            revisions,
            panes: BTreeMap::new(),
            machines: machine_names(&view),
            changed: BTreeSet::new(),
            cluster: target.cluster.clone(),
            workspace_id,
            tab_id: layout.tab_id.clone(),
            principal_id,
            attach_nonce: switchy_uuid::Uuid::new_v4(),
            snapshot: None,
            view_revision: AttachViewRevision::default(),
            control_revision: 0,
            event_sequence: AttachDeltaSequence::default(),
            streams: Vec::new(),
            replicas: BTreeMap::new(),
            scene: bmux_attach_layout_protocol::AttachScene {
                session_id: workspace_id,
                focus: bmux_attach_layout_protocol::AttachFocusTarget::None,
                surfaces: Vec::new(),
            },
            pending_events: std::collections::VecDeque::new(),
            unzoomed_scene: None,
            zoomed_pane: None,
            viewport,
            layout_at: None,
            relayout: false,
            layout_read: None,
            open_inputs: BTreeMap::new(),
            resizes: 0,
            resized_tx,
            resized,
            detached: false,
        };
        let (layout, built) = session.build_current_snapshot(layout).await?;
        session.ingress = ingress;
        let built = initial_snapshot_for_resume(built, layout.control_revision, resume);
        session.view_revision = built.view_revision;
        session.event_sequence = built.event_sequence;
        session.adopt(&layout, &built);
        session.snapshot = Some(built);
        // An earlier open set this same id.
        let _ = target.opened.set(workspace_id);
        Ok(session)
    }

    /// Take `snapshot` of `layout` as the session's view: its streams, scene, and revisions.
    fn adopt(
        &mut self,
        layout: &bmux_cluster_plugin_api::cluster_types::AttachLayout,
        snapshot: &AttachProviderSnapshot,
    ) {
        self.streams = stream_cursors(snapshot);
        let streams = &self.streams;
        self.replicas
            .retain(|id, _| streams.iter().any(|cursor| &cursor.stream_id == id));
        adopt_snapshot_replicas(&mut self.replicas, snapshot);
        self.panes
            .retain(|id, _| streams.iter().any(|cursor| &cursor.stream_id == id));
        // A snapshot is without the marks.
        let marked = self.panes.iter().filter(|(_, pane)| pane.mark().is_some());
        self.changed.extend(marked.map(|(id, _)| id.clone()));
        self.scene = snapshot.scene.clone();
        self.control_revision = layout.control_revision;
        self.tab_id = layout.tab_id.clone();
    }

    /// `payload` as the bytes the stream's program reads, encoded for the modes it set.
    fn encode_input(
        &self,
        payload: bmux_client::AttachInputPayload,
        stream_id: &AttachStreamId,
    ) -> Result<Vec<u8>, AttachSessionError> {
        // Input is encoded for the modes the program set, as the stream's screen has them.
        let grid = &self
            .replicas
            .get(stream_id)
            .filter(|replica| replica.hydrated())
            .ok_or_else(|| {
                provider_reason("stream terminal protocol state is unavailable".to_string())
            })?
            .grid;
        let protocol = grid.protocol_state();
        let keyboard_flags = grid.keyboard_flags();
        Ok(match payload {
            bmux_client::AttachInputPayload::Bytes(data) => data,
            bmux_client::AttachInputPayload::Key {
                stroke,
                enhanced,
                kind,
            } => encode_cluster_key(&stroke, kind, enhanced, protocol, keyboard_flags)?,
            bmux_client::AttachInputPayload::Paste(data) => encode_cluster_paste(data, protocol),
            bmux_client::AttachInputPayload::Mouse(mouse) => encode_cluster_mouse(mouse, protocol)?,
        })
    }

    /// Writes `batch` to its worker through the ingress. The ingress checks that the execution
    /// generation is still the pane's and fences the write with the lease it holds. A failure that
    /// can pass (a lease overtaken or expired, the reply lost) is retried with the same command,
    /// which the worker applies at most once. Input that is given up is never dropped silently:
    /// its pane shows it. Input for a worker that is down is refused, also when it goes down
    /// meanwhile: it is never kept for when the worker is back. A request that is given up
    /// unanswered stays in `open_inputs`.
    ///
    /// # Errors
    /// The ingress connection is lost: no retry on it can succeed, and the write may have been
    /// applied, so the input is not sent again on the next connection either.
    async fn deliver_input(&mut self, batch: InputBatch) -> Result<Delivery, AttachSessionError> {
        let execution_id = stream_execution_id(&batch.stream_id)?;
        let command_id = command_id(&self.attach_nonce, batch.command_sequence, &batch.stream_id);
        let given_up = |pane: &ShownPane| pane.refused > 0 || pane.unconfirmed > 0;
        let limit = if self.panes.get(&batch.stream_id).is_some_and(given_up) {
            NEXT_INPUT_LIMIT
        } else {
            INPUT_LIMIT
        };
        let deadline = Instant::now() + limit;
        let mut failed = format!("no answer for {} s", limit.as_secs());
        let mut delay = INPUT_RETRY_FIRST;
        loop {
            let mut ingress = self.ingress.clone();
            let workspace = self.workspace();
            let principal_id = self.principal_id.clone();
            let (command_id, execution_id) = (command_id.clone(), execution_id.clone());
            let (generation, data) = (batch.generation, batch.data.clone());
            let mut sending: SendingInput = Box::pin(async move {
                cluster_attach_command::client::input(
                    &mut ingress,
                    workspace,
                    command_id,
                    execution_id,
                    generation,
                    principal_id,
                    data,
                )
                .await
                .map_err(|error| ClientError::from_typed_service_error("worker input", &error))
            });
            let given_up = match self
                .while_followed(&batch.stream_id, deadline, &mut sending)
                .await
            {
                Waited::Done(sent) => Ok(sent),
                Waited::WorkerDown => Err(Delivery::WorkerDown),
                Waited::Late => Err(Delivery::Unconfirmed(failed)),
            };
            let sent = match given_up {
                Ok(sent) => sent,
                Err(delivery) => {
                    self.open_inputs.insert(batch.stream_id, sending);
                    return Ok(delivery);
                }
            };
            failed = match input_outcome(sent) {
                Ok(_) => return Ok(Delivery::Sent),
                Err(InputFailure::ConnectionLost(reason)) => return Err(provider_reason(reason)),
                Err(InputFailure::Refused(reason)) => return Ok(Delivery::Refused(reason)),
                Err(InputFailure::CanPass(reason)) => reason,
            };
            switchy_log::warn!(
                stream = batch.stream_id.as_str(),
                retry_in_ms = delay.as_millis(),
                "cluster attach retry: {failed}"
            );
            let wait = switchy_async::time::sleep(delay);
            delay = (delay * 2).min(INPUT_RETRY_MAX);
            match self.while_followed(&batch.stream_id, deadline, wait).await {
                Waited::Done(()) => {}
                Waited::WorkerDown => return Ok(Delivery::WorkerDown),
                Waited::Late => return Ok(Delivery::Unconfirmed(failed)),
            }
        }
    }

    /// Whether an input for `stream_id` that was given up may still arrive.
    fn input_is_open(&mut self, stream_id: &AttachStreamId) -> bool {
        let Some(sending) = self.open_inputs.get_mut(stream_id) else {
            return false;
        };
        let mut now = std::task::Context::from_waker(std::task::Waker::noop());
        if sending.as_mut().poll(&mut now).is_pending() {
            return true;
        }
        // However it ended, nothing of it is on its way any more.
        self.open_inputs.remove(stream_id);
        false
    }

    /// Does `work` for `stream_id` until `deadline`, or until the stream's worker is down.
    async fn while_followed<T>(
        &mut self,
        stream_id: &AttachStreamId,
        deadline: Instant,
        work: impl Future<Output = T> + Send,
    ) -> Waited<T> {
        let mut work = std::pin::pin!(work);
        loop {
            self.tick();
            if self.workers.down(stream_id).is_some() {
                return Waited::WorkerDown;
            }
            let due = self
                .workers
                .next_due()
                .map_or(deadline, |due| due.min(deadline));
            switchy_async::select! {
                biased;
                done = &mut work => return Waited::Done(done),
                event = self.workers.event() => self.apply_worker_event(event),
                () = switchy_async::time::sleep_until(due) => {
                    if Instant::now() >= deadline {
                        return Waited::Late;
                    }
                }
            }
        }
    }

    /// Wait for the screen of `stream_id` while its pane is still quiet about that, so that what is
    /// typed as the view opens is not refused.
    async fn await_quiet_pane(&mut self, stream_id: &AttachStreamId) {
        while self.refuses_input(stream_id)
            && let Some(until) = self.panes.get(stream_id).and_then(|pane| pane.quiet_until)
        {
            let screen = async {
                let event = self.workers.event().await;
                self.apply_worker_event(event);
            };
            if switchy_async::time::timeout_at(until, screen)
                .await
                .is_err()
                || self.workers.down(stream_id).is_some()
            {
                return;
            }
        }
    }

    /// Whether input for `stream_id` can only be refused: its screen is not there.
    fn refuses_input(&self, stream_id: &AttachStreamId) -> bool {
        self.replicas
            .get(stream_id)
            .is_some_and(|replica| !replica.hydrated())
    }

    /// Why input for `stream_id` was refused: `reason`, or that its machine is down. The pane shows
    /// the count.
    fn refuse_input(&mut self, stream_id: &AttachStreamId, reason: Option<&str>) -> String {
        let Some(pane) = self.panes.get_mut(stream_id) else {
            return "input was not sent: its pane is not there".to_string();
        };
        pane.refused = pane.refused.saturating_add(1);
        let message = reason.map_or_else(
            || {
                let machine = machine_name(&self.machines, &pane.node_id);
                format!("input was not sent: {machine} does not answer")
            },
            |reason| format!("input was refused: {reason}"),
        );
        self.mark(stream_id);
        message
    }

    /// Nobody confirmed input for `stream_id`: for `reason`, or as its machine went down.
    fn lose_input(&mut self, stream_id: &AttachStreamId, reason: Option<&str>) -> String {
        let Some(pane) = self.panes.get_mut(stream_id) else {
            return "input may not have arrived: its pane is gone".to_string();
        };
        pane.unconfirmed = pane.unconfirmed.saturating_add(1);
        let message = reason.map_or_else(
            || {
                let machine = machine_name(&self.machines, &pane.node_id);
                format!("input may not have arrived: {machine} stopped answering")
            },
            |reason| format!("input may not have arrived: {reason}"),
        );
        self.mark(stream_id);
        message
    }

    /// Have the pane of `stream_id` show over its screen, for a while, that input did not reach it.
    fn mark(&mut self, stream_id: &AttachStreamId) {
        if let Some(pane) = self.panes.get_mut(stream_id) {
            pane.marked_until = Some(Instant::now() + MARK_TIME);
            self.changed.insert(stream_id.clone());
        }
    }

    /// Input reached the pane of `stream_id`: what it says of earlier input is over.
    fn input_arrived(&mut self, stream_id: &AttachStreamId) {
        if let Some(pane) = self.panes.get_mut(stream_id)
            && pane.input_arrived()
        {
            self.changed.insert(stream_id.clone());
        }
    }

    fn workspace(&self) -> bmux_cluster_plugin_api::cluster_types::WorkspaceId {
        bmux_cluster_plugin_api::cluster_types::WorkspaceId {
            value: self.workspace_id,
        }
    }

    /// The layout of the tab in view, for the current viewport.
    fn read_layout(
        &self,
        tab_id: bmux_cluster_plugin_api::cluster_types::LogicalTabId,
    ) -> impl Future<Output = Result<AttachLayout, LayoutError>> + Send + 'static {
        let mut ingress = self.ingress.clone();
        let workspace = self.workspace();
        let (columns, rows) = self.viewport;
        async move {
            use bmux_cluster_plugin_api::cluster_types::ControlServiceError;
            match cluster_attach_state::client::layout(
                &mut ingress,
                workspace,
                Some(tab_id),
                columns,
                rows,
            )
            .await
            {
                Ok(Ok(layout)) => Ok(layout),
                Ok(Err(
                    error @ (ControlServiceError::NotLeader { .. }
                    | ControlServiceError::RuntimeUnavailable { .. }
                    | ControlServiceError::QuorumUnavailable { .. }),
                )) => Err(LayoutError::Unavailable(format!(
                    "logical layout read failed: {error:?}"
                ))),
                Ok(Err(error)) => Err(LayoutError::Failed(provider_reason(format!(
                    "logical layout read failed: {error:?}"
                )))),
                // Whether the connection ended is what the pushed revisions tell.
                Err(error) => Err(LayoutError::Unavailable(error.to_string())),
            }
        }
    }

    /// Start reading the layout once that is due.
    ///
    /// It is read when the ingress pushes a newer control revision (arrangement changes are
    /// committed through cluster consensus there), and when a worker knows another execution of a
    /// pane. Nothing is polled.
    fn start_layout_read(&mut self) {
        if self.layout_read.is_some() || self.layout_at.is_none_or(|at| at > Instant::now()) {
            return;
        }
        self.layout_at = None;
        let (read, layout) = switchy_async::sync::oneshot::channel();
        let reading = self.read_layout(self.tab_id.clone());
        self.layout_read = Some(LayoutRead {
            _reading: OwnedTask::spawn(async move {
                let _ = read.send(reading.await);
            }),
            layout,
        });
    }

    /// Take a layout that was read: `None` when it changes nothing. Dropping the wait loses no
    /// change: the layout is read again then.
    async fn take_layout(
        &mut self,
        read: Result<AttachLayout, LayoutError>,
    ) -> Result<Option<bmux_client::AttachProviderEvent>, AttachSessionError> {
        let retry = Some(Instant::now() + RETRY_INTERVAL);
        let unavailable = |reason: String| {
            switchy_log::warn!("cluster attach keeps its layout: {reason}");
        };
        let layout = match read {
            Ok(layout) => layout,
            Err(LayoutError::Unavailable(reason)) => {
                unavailable(reason);
                self.layout_at = retry;
                return Ok(None);
            }
            Err(LayoutError::Failed(error)) => return Err(error),
        };
        if layout.control_revision < self.control_revision {
            return Err(provider_reason(format!(
                "cluster control revision regressed from {} to {}",
                self.control_revision, layout.control_revision
            )));
        }
        if layout.control_revision == self.control_revision && !self.relayout {
            return Ok(None);
        }
        self.layout_at = retry;
        match self.reconcile_layout(layout).await {
            Ok(event) => {
                self.layout_at = None;
                self.relayout = false;
                Ok(Some(event))
            }
            Err(LayoutError::Unavailable(reason)) => {
                unavailable(reason);
                Ok(None)
            }
            Err(LayoutError::Failed(error)) => Err(error),
        }
    }

    /// Give up on workers that are silent for too long, ask those again that are due, and take
    /// away the marks that were shown for long enough.
    fn tick(&mut self) {
        let lost = self.workers.tick();
        self.worker_down(&lost);
        let now = Instant::now();
        for (stream_id, pane) in &mut self.panes {
            if pane.marked_until.is_some_and(|until| until <= now) {
                pane.marked_until = None;
                self.changed.insert(stream_id.clone());
            }
            if pane.quiet_until.is_some_and(|until| until <= now) {
                pane.quiet_until = None;
            }
        }
    }

    /// The worker of `streams` is down: their screens are what it last sent, not what they show.
    fn worker_down(&mut self, streams: &[AttachStreamId]) {
        for stream_id in streams {
            if let Some(replica) = self.replicas.get_mut(stream_id) {
                replica.upstream = None;
            }
        }
    }

    /// Apply what a worker's connection reported.
    fn apply_worker_event(&mut self, event: WorkerEvent) {
        let applied = self.workers.apply(event);
        if applied.moved {
            self.layout_at.get_or_insert_with(Instant::now);
        }
        for stream_id in &applied.following {
            if let Some(pane) = self.panes.get_mut(stream_id) {
                pane.input_arrived();
                // Its size there may have changed since.
                pane.given = None;
                pane.resize_at = None;
            }
        }
        self.worker_down(&applied.down);
        for (stream_id, frame) in applied.frames {
            let Some(replica) = self.replicas.get_mut(&stream_id) else {
                continue;
            };
            if replica
                .apply_upstream(&frame.encoded, frame.sync_update_active)
                .is_err()
            {
                self.workers.restart(&stream_id);
                return;
            }
            self.changed.insert(stream_id);
        }
    }

    /// The notice shown in place of `stream_id`'s screen, while there is none.
    fn notice(&self, stream_id: &AttachStreamId, size: (u16, u16)) -> Option<Notice> {
        if self
            .replicas
            .get(stream_id)
            .is_none_or(StreamReplica::hydrated)
        {
            return None;
        }
        let pane = self.panes.get(stream_id)?;
        let down = self.workers.down(stream_id);
        if down.is_none() && pane.quiet_until.is_some() {
            return Some(Notice::empty(size));
        }
        Some(Notice::of_pane(
            &PaneNotice {
                machine: machine_name(&self.machines, &pane.node_id),
                pane: pane.name.as_deref(),
                down,
                refused: pane.refused,
                unconfirmed: pane.unconfirmed > 0,
            },
            size,
        ))
    }

    /// Wait until one of `panes` has its screen, or the workers of all are down: a machine that is
    /// late, or asleep, holds back no pane of another one. Its own show their screens when they
    /// come.
    async fn await_screens(&mut self, panes: &[ReadyPane]) {
        let limit = Instant::now() + SILENCE_LIMIT;
        loop {
            self.tick();
            // What is there already is shown with the first.
            while let Some(event) = self.workers.ready_event() {
                self.apply_worker_event(event);
            }
            let shown = panes.iter().any(|pane| {
                self.replicas
                    .get(&pane.followed.stream_id)
                    .is_some_and(StreamReplica::hydrated)
            });
            if shown
                || panes
                    .iter()
                    .all(|pane| self.workers.down(&pane.followed.stream_id).is_some())
            {
                return;
            }
            if Instant::now() >= limit {
                return;
            }
            let due = self.workers.next_due().map_or(limit, |due| due.min(limit));
            switchy_async::select! {
                event = self.workers.event() => self.apply_worker_event(event),
                () = switchy_async::time::sleep_until(due) => {}
            }
        }
    }

    /// Read the machines' names again when a pane runs on one that is not known.
    async fn name_machines(&mut self, panes: &[ReadyPane]) {
        if panes
            .iter()
            .all(|pane| self.machines.contains_key(&pane.node_id))
        {
            return;
        }
        // Without an answer they go by their node ids.
        if let Ok(Ok(view)) =
            cluster_control_state::client::read_linearizable(&mut self.ingress).await
        {
            self.machines = machine_names(&view);
        }
    }

    /// Follow `layout`'s streams and build its snapshot from their screens.
    async fn build_snapshot(
        &mut self,
        layout: &AttachLayout,
    ) -> Result<AttachProviderSnapshot, AttachSessionError> {
        if layout.panes.is_empty() {
            return Err(provider_reason(
                "workspace has no logical panes".to_string(),
            ));
        }
        validate_unique_snapshot_streams(layout)?;
        let panes = ready_panes(layout)?;
        self.name_machines(&panes).await;
        let mut wanted: BTreeMap<String, Vec<Followed>> = BTreeMap::new();
        for pane in &panes {
            let Followed {
                stream_id,
                execution,
            } = &pane.followed;
            if self
                .replicas
                .get(stream_id)
                .is_none_or(|replica| replica.generation != execution.generation)
            {
                self.replicas
                    .insert(stream_id.clone(), StreamReplica::new(execution.generation)?);
                if let Some(shown) = self.panes.get_mut(stream_id) {
                    shown.quiet_until = Some(Instant::now() + LATE_PANE_QUIET);
                }
            }
            let shown = self
                .panes
                .entry(stream_id.clone())
                .or_insert_with(|| ShownPane::new(pane.node_id.clone()));
            shown.node_id.clone_from(&pane.node_id);
            shown.name.clone_from(&pane.name);
            wanted
                .entry(pane.node_id.clone())
                .or_default()
                .push(pane.followed.clone());
        }
        self.workers.follow(wanted);
        self.await_screens(&panes).await;
        let mut notices = BTreeMap::new();
        for pane in &panes {
            let stream_id = &pane.followed.stream_id;
            if let Some(notice) = self.notice(stream_id, layout_size(layout, stream_id)) {
                notices.insert(stream_id.clone(), notice);
            }
        }
        assemble_cluster_snapshot(layout, &mut self.replicas, notices)
    }

    /// A snapshot of `layout`, or of the layout it became if there is none of this one.
    ///
    /// It is shown without asking whether the control state changed meanwhile: the ingress pushes
    /// every revision it applies, and one newer than the layout's has the session read it again.
    async fn build_current_snapshot(
        &mut self,
        mut layout: AttachLayout,
    ) -> Result<(AttachLayout, AttachProviderSnapshot), LayoutError> {
        const MAX_ATTEMPTS: usize = 4;
        for _ in 0..MAX_ATTEMPTS {
            let failed = match self.build_snapshot(&layout).await {
                Ok(built) => return Ok((layout, built)),
                Err(failed) => failed,
            };
            let changed = self.read_layout(layout.tab_id.clone()).await?;
            if changed.control_revision < layout.control_revision {
                return Err(LayoutError::Failed(provider_reason(format!(
                    "cluster control revision regressed from {} to {} during snapshot assembly",
                    layout.control_revision, changed.control_revision
                ))));
            }
            if changed.control_revision == layout.control_revision {
                return Err(LayoutError::Failed(failed));
            }
            layout = changed;
        }
        Err(LayoutError::Failed(provider_reason(
            "cluster control state changed continuously during attach snapshot assembly"
                .to_string(),
        )))
    }

    async fn reconcile_layout(
        &mut self,
        layout: AttachLayout,
    ) -> Result<bmux_client::AttachProviderEvent, LayoutError> {
        let focused = match self.scene.focus {
            bmux_attach_layout_protocol::AttachFocusTarget::Pane { pane_id }
            | bmux_attach_layout_protocol::AttachFocusTarget::Surface {
                surface_id: pane_id,
            } => Some(pane_id),
            bmux_attach_layout_protocol::AttachFocusTarget::None => None,
        };
        let (layout, mut built) = self.build_current_snapshot(layout).await?;
        let base_scene =
            cluster_scene_from_layout(&layout, focused).map_err(LayoutError::Failed)?;
        let (scene, next_unzoomed_scene, next_zoomed_pane) =
            if let Some(zoomed_pane) = self.zoomed_pane {
                match zoom_cluster_scene(&base_scene, zoomed_pane, self.viewport) {
                    Ok(scene) => (scene, Some(base_scene), Some(zoomed_pane)),
                    Err(_) => (base_scene, None, None),
                }
            } else {
                (base_scene, None, None)
            };
        built.scene = scene;

        let base_view_revision = self.view_revision;
        self.view_revision = AttachViewRevision(self.view_revision.0.saturating_add(1));
        self.event_sequence = AttachDeltaSequence(self.event_sequence.0.saturating_add(1));
        let delta = cluster_reconciliation_delta(
            base_view_revision,
            self.view_revision,
            self.event_sequence,
            layout.control_revision,
            &self.streams,
            &built,
        );
        self.adopt(&layout, &built);
        self.unzoomed_scene = next_unzoomed_scene;
        self.zoomed_pane = next_zoomed_pane;
        // The workers' panes take the scene's sizes; their frames then carry them.
        self.size_panes();
        Ok(bmux_client::AttachProviderEvent::Delta(delta))
    }

    async fn replace_attached_tab(
        &mut self,
        tab_id: bmux_cluster_plugin_api::cluster_types::LogicalTabId,
    ) -> Result<(), AttachSessionError> {
        if tab_id == self.tab_id {
            return Ok(());
        }
        // One that is being read is of the tab in view until now.
        self.layout_read = None;
        let followed = self.workers.followed();
        let shown = self.show_tab(tab_id);
        let shown = switchy_async::time::timeout(SELECT_LIMIT, shown)
            .await
            .unwrap_or_else(|_| {
                Err(provider_reason(format!(
                    "the tab could not be shown within {} s",
                    SELECT_LIMIT.as_secs()
                )))
            });
        if shown.is_err() {
            // The tab before stays in view, and what changed in it meanwhile is read.
            self.workers.follow(followed);
            self.relayout = true;
            self.layout_at = Some(Instant::now());
        }
        shown
    }

    /// Take the view to tab `tab_id`. When that fails, the tab before is still the session's, but
    /// its panes may not be followed any more.
    async fn show_tab(
        &mut self,
        tab_id: bmux_cluster_plugin_api::cluster_types::LogicalTabId,
    ) -> Result<(), AttachSessionError> {
        let layout = self.read_layout(tab_id).await?;
        if layout.control_revision < self.control_revision {
            return Err(provider_reason(format!(
                "cluster control revision regressed from {} to {} during tab selection",
                self.control_revision, layout.control_revision
            )));
        }
        let (layout, built) = self.build_current_snapshot(layout).await?;
        let base_view_revision = self.view_revision;
        self.view_revision = AttachViewRevision(self.view_revision.0.saturating_add(1));
        self.event_sequence = AttachDeltaSequence(self.event_sequence.0.saturating_add(1));
        let delta = cluster_reconciliation_delta(
            base_view_revision,
            self.view_revision,
            self.event_sequence,
            layout.control_revision,
            &self.streams,
            &built,
        );
        self.adopt(&layout, &built);
        self.pending_events
            .push_back(bmux_client::AttachProviderEvent::Delta(delta));
        self.unzoomed_scene = None;
        self.zoomed_pane = None;
        // The workers' panes take the tab's sizes; their frames then carry them.
        self.size_panes();
        Ok(())
    }

    async fn select_tab(
        &mut self,
        action: &str,
        arguments: &[String],
    ) -> Result<bool, AttachSessionError> {
        let reading = cluster_control_state::client::read_linearizable(&mut self.ingress);
        let view = switchy_async::time::timeout(SILENCE_LIMIT, reading)
            .await
            .map_err(|_| provider_reason("control-state read took too long".to_string()))?
            .map_err(provider_error)?
            .map_err(|error| provider_reason(format!("control-state read failed: {error:?}")))?;
        if view.revision < self.control_revision {
            return Err(provider_reason(format!(
                "cluster control revision regressed from {} to {} during tab navigation",
                self.control_revision, view.revision
            )));
        }
        let mut tabs = view
            .tabs
            .iter()
            .filter(|tab| tab.workspace_id.value == self.workspace_id)
            .collect::<Vec<_>>();
        tabs.sort_by_key(|tab| tab.tab_id.value.as_u128());
        let selected = select_cluster_tab(&tabs, &self.tab_id, action, arguments)?;
        if selected.tab_id == self.tab_id {
            return Ok(false);
        }
        self.replace_attached_tab(selected.tab_id.clone()).await?;
        Ok(true)
    }

    fn toggle_zoom(&mut self, pane_id: switchy_uuid::Uuid) -> Result<(), AttachSessionError> {
        let was_zoomed = self.zoomed_pane;
        let previous_unzoomed = self.unzoomed_scene.clone();
        let scene = if was_zoomed == Some(pane_id) {
            previous_unzoomed
                .clone()
                .ok_or_else(|| provider_reason("zoom restore scene is unavailable".to_string()))?
        } else {
            let base = previous_unzoomed
                .clone()
                .unwrap_or_else(|| self.scene.clone());
            zoom_cluster_scene(&base, pane_id, self.viewport)?
        };
        if was_zoomed == Some(pane_id) {
            self.zoomed_pane = None;
            self.unzoomed_scene = None;
        } else {
            self.unzoomed_scene = Some(previous_unzoomed.unwrap_or_else(|| self.scene.clone()));
            self.zoomed_pane = Some(pane_id);
        }
        self.enqueue_scene(scene);
        // The workers' panes take the zoomed sizes; their frames then carry them.
        self.size_panes();
        Ok(())
    }

    /// Have the workers give their panes the sizes these have in the scene, also those they have
    /// already: another viewer may have asked for others since.
    fn size_panes(&mut self) {
        for cursor in &self.streams {
            let Some(pane) = self.panes.get_mut(&cursor.stream_id) else {
                continue;
            };
            pane.wanted = Some(surface_size(&self.scene, cursor.surface_id));
            pane.given = None;
            pane.resize_at = None;
        }
        self.start_resizes();
    }

    /// Ask for the sizes that are due, one at a time for each pane. A worker that is not followed
    /// is asked once it is.
    fn start_resizes(&mut self) {
        let now = Instant::now();
        let workspace = self.workspace();
        for cursor in &self.streams {
            let Some(pane) = self.panes.get_mut(&cursor.stream_id) else {
                continue;
            };
            let Some(size) = pane.wanted.filter(|wanted| pane.given != Some(*wanted)) else {
                continue;
            };
            if pane.resizing.is_some()
                || pane.resize_at.is_some_and(|at| at > now)
                || !self.workers.linked(&cursor.stream_id)
            {
                continue;
            }
            let Ok(execution_id) = stream_execution_id(&cursor.stream_id) else {
                continue;
            };
            self.resizes = self.resizes.saturating_add(1);
            let request = bmux_cluster_plugin_api::cluster_types::AttachResizeRequest {
                workspace_id: workspace.clone(),
                command_id: resize_command_id(&self.attach_nonce, self.resizes),
                execution_id,
                generation: cursor.generation,
                principal_id: self.principal_id.clone(),
                cols: size.0,
                rows: size.1,
            };
            let mut ingress = self.ingress.clone();
            let resized = self.resized_tx.clone();
            let stream_id = cursor.stream_id.clone();
            pane.resizing = Some(OwnedTask::spawn(async move {
                let outcome =
                    match cluster_attach_command::client::resize(&mut ingress, request).await {
                        Ok(Ok(_)) => Ok(()),
                        Ok(Err(error)) => Err(format!("{error:?}")),
                        Err(error) => Err(error.to_string()),
                    };
                let _ = resized.send(Resized {
                    stream_id,
                    size,
                    outcome,
                });
            }));
        }
    }

    fn take_resized(&mut self, resized: Resized) {
        let Some(pane) = self.panes.get_mut(&resized.stream_id) else {
            return;
        };
        pane.resizing = None;
        match resized.outcome {
            Ok(()) => pane.given = Some(resized.size),
            Err(reason) => {
                switchy_log::warn!(
                    stream = resized.stream_id.as_str(),
                    "cluster attach resizes a pane again: {reason}"
                );
                pane.resize_at = Some(Instant::now() + RETRY_INTERVAL);
            }
        }
    }

    fn resume_state(&self) -> AttachResumeState {
        AttachResumeState {
            view_revision: self.view_revision,
            event_sequence: self.event_sequence,
            streams: self.streams.clone(),
            provider_token: self.control_revision.to_be_bytes().to_vec(),
        }
    }

    fn enqueue_scene(&mut self, scene: bmux_attach_layout_protocol::AttachScene) {
        for cursor in &self.streams {
            if surface_size(&self.scene, cursor.surface_id)
                != surface_size(&scene, cursor.surface_id)
                && let Some(replica) = self.replicas.get_mut(&cursor.stream_id)
            {
                // Drawing the new scene resizes the renderer's replica.
                replica.forget_downstream();
                self.changed.insert(cursor.stream_id.clone());
            }
        }
        let base_view_revision = self.view_revision;
        self.view_revision = AttachViewRevision(self.view_revision.0.saturating_add(1));
        self.event_sequence = AttachDeltaSequence(self.event_sequence.0.saturating_add(1));
        self.scene = scene.clone();
        self.pending_events
            .push_back(bmux_client::AttachProviderEvent::Delta(
                bmux_client::AttachProviderDelta {
                    sequence: self.event_sequence,
                    base_view_revision,
                    view_revision: self.view_revision,
                    changes: vec![bmux_client::AttachProviderChange::Scene(scene)],
                    resume: self.resume_state(),
                },
            ));
    }

    /// One delta for the streams whose screens or notices changed, if any did.
    fn changes_delta(
        &mut self,
    ) -> Result<Option<bmux_client::AttachProviderEvent>, AttachSessionError> {
        let streams = std::mem::take(&mut self.changed);
        let mut changes = relay_frames(
            &mut self.streams,
            &mut self.replicas,
            &streams,
            |surface| surface_size(&self.scene, surface),
            |stream_id| self.panes.get(stream_id)?.mark(),
        )?;
        for index in 0..self.streams.len() {
            let cursor = &self.streams[index];
            let size = surface_size(&self.scene, cursor.surface_id);
            let Some(notice) = self.notice(&cursor.stream_id, size) else {
                continue;
            };
            let cursor = &mut self.streams[index];
            if let Some(replica) = self.replicas.get_mut(&cursor.stream_id)
                && let Some(frame) = replica.relay_notice(cursor, notice)?
            {
                changes.push(bmux_client::AttachProviderChange::StreamFrame(frame));
            }
        }
        if changes.is_empty() {
            return Ok(None);
        }
        self.event_sequence = AttachDeltaSequence(self.event_sequence.0.saturating_add(1));
        Ok(Some(bmux_client::AttachProviderEvent::Delta(
            bmux_client::AttachProviderDelta {
                sequence: self.event_sequence,
                base_view_revision: self.view_revision,
                view_revision: self.view_revision,
                changes,
                resume: self.resume_state(),
            },
        )))
    }

    /// When something is to be done without an event.
    fn next_due(&self) -> Option<Instant> {
        let layout = self.layout_at.filter(|_| self.layout_read.is_none());
        let resizes = self
            .panes
            .iter()
            .filter(|(stream_id, pane)| {
                pane.resizing.is_none()
                    && pane.wanted.is_some()
                    && pane.wanted != pane.given
                    && self.workers.linked(stream_id)
            })
            .filter_map(|(_, pane)| pane.resize_at);
        let marks = self.panes.values().filter_map(|pane| pane.marked_until);
        let quiet = self
            .panes
            .iter()
            .filter(|(stream_id, _)| self.refuses_input(stream_id))
            .filter_map(|(_, pane)| pane.quiet_until);
        resizes
            .chain(layout)
            .chain(marks)
            .chain(quiet)
            .chain(self.workers.next_due())
            .min()
    }

    /// What changed since the last call, or the wait for the next event or scheduled step.
    async fn next_change(
        &mut self,
    ) -> Result<Option<bmux_client::AttachProviderEvent>, AttachSessionError> {
        self.tick();
        self.start_layout_read();
        self.start_resizes();
        if let Some(delta) = self.changes_delta()? {
            return Ok(Some(delta));
        }
        let due = self.next_due();
        let sleep = async {
            match due {
                Some(at) => switchy_async::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let layout_read = self.layout_read.as_mut();
        let layout = async {
            match layout_read {
                Some(read) => (&mut read.layout).await,
                None => std::future::pending().await,
            }
        };
        switchy_async::select! {
            event = self.workers.event() => {
                self.apply_worker_event(event);
                // Everything already pushed goes out as one delta.
                while let Some(event) = self.workers.ready_event() {
                    self.apply_worker_event(event);
                }
                Ok(None)
            }
            // The ingress pushes each control revision it applies (see `open`).
            revision = self.revisions.recv() => {
                let revision = revision
                    .ok_or_else(|| provider_reason("ingress connection closed".to_string()))?;
                if revision > self.control_revision {
                    self.layout_at = Some(Instant::now());
                }
                Ok(None)
            }
            read = layout => {
                self.layout_read = None;
                let read = read.unwrap_or_else(|_| {
                    Err(LayoutError::Unavailable("the layout read ended".to_string()))
                });
                self.take_layout(read).await
            }
            Some(resized) = self.resized.recv() => {
                self.take_resized(resized);
                Ok(None)
            }
            () = sleep => Ok(None),
        }
    }
}

impl ShownPane {
    fn new(node_id: String) -> Self {
        Self {
            node_id,
            name: None,
            quiet_until: Some(Instant::now() + LATE_PANE_QUIET),
            refused: 0,
            unconfirmed: 0,
            marked_until: None,
            wanted: None,
            given: None,
            resizing: None,
            resize_at: None,
        }
    }

    /// What the pane shows over its screen of input that did not reach it.
    fn mark(&self) -> Option<String> {
        self.marked_until?;
        match (self.refused, self.unconfirmed) {
            (0, 0) => None,
            (0, _) => Some(" Input may not have arrived ".to_string()),
            (refused, _) => Some(format!(" Input refused: {refused} ")),
        }
    }

    /// Forgets the input that did not arrive; tells whether the pane was marked with it.
    const fn input_arrived(&mut self) -> bool {
        self.refused = 0;
        self.unconfirmed = 0;
        self.marked_until.take().is_some()
    }
}

/// What each member's machine is called: its endpoint, which is the name it joined under.
fn machine_names(
    view: &bmux_cluster_plugin_api::cluster_types::ControlStateView,
) -> BTreeMap<String, String> {
    view.members
        .iter()
        .map(|member| {
            let name = member
                .endpoint
                .as_deref()
                .filter(|endpoint| !endpoint.trim().is_empty())
                .unwrap_or(&member.node_id);
            (member.node_id.clone(), name.to_string())
        })
        .collect()
}

fn machine_name<'a>(machines: &'a BTreeMap<String, String>, node_id: &'a str) -> &'a str {
    machines.get(node_id).map_or(node_id, String::as_str)
}

/// The size of a surface's content, at least one cell.
fn surface_size(
    scene: &bmux_attach_layout_protocol::AttachScene,
    surface_id: switchy_uuid::Uuid,
) -> (u16, u16) {
    scene
        .surfaces
        .iter()
        .find(|surface| surface.id == surface_id)
        .map_or((1, 1), |surface| {
            (surface.content_rect.w.max(1), surface.content_rect.h.max(1))
        })
}

/// The size `layout` gives the pane of `stream_id`, at least one cell.
fn layout_size(layout: &AttachLayout, stream_id: &AttachStreamId) -> (u16, u16) {
    layout
        .panes
        .iter()
        .find(|pane| {
            pane.execution.as_ref().is_some_and(|assignment| {
                stream_id.as_str().strip_prefix("execution:")
                    == Some(assignment.execution_id.value.to_string().as_str())
            })
        })
        .and_then(|pane| {
            layout
                .rects
                .iter()
                .find(|rect| rect.pane_id == pane.pane_id)
        })
        .map_or((1, 1), |rect| (rect.width.max(1), rect.height.max(1)))
}

impl AttachSession for ClusterAttachSession {
    fn initial_snapshot(&mut self) -> AttachSessionFuture<'_, AttachProviderSnapshot> {
        let snapshot = self.snapshot.take();
        Box::pin(async move {
            snapshot.ok_or_else(|| provider_reason("initial snapshot already consumed".to_string()))
        })
    }

    fn next_event(&mut self) -> AttachSessionFuture<'_, bmux_client::AttachProviderEvent> {
        Box::pin(async move {
            loop {
                if self.detached {
                    return Ok(bmux_client::AttachProviderEvent::Detached);
                }
                if let Some(event) = self.pending_events.pop_front() {
                    return Ok(event);
                }
                if let Some(event) = recoverable_on_provider_failure(self.next_change().await)? {
                    return Ok(event);
                }
            }
        })
    }

    fn send_input(
        &mut self,
        input: AttachProviderInput,
    ) -> AttachSessionFuture<'_, AttachProviderAck> {
        self.send_inputs(vec![input])
    }

    /// Inputs that were ready together go to each worker as one command: every command costs
    /// a round trip through the ingress to the worker, so sending key by key falls behind
    /// typing.
    fn send_inputs(
        &mut self,
        inputs: Vec<AttachProviderInput>,
    ) -> AttachSessionFuture<'_, AttachProviderAck> {
        Box::pin(async move {
            let mut refusal = None;
            let mut encoded = Vec::with_capacity(inputs.len());
            for input in inputs {
                self.await_quiet_pane(&input.stream_id).await;
                if self.refuses_input(&input.stream_id) {
                    refusal = Some(self.refuse_input(&input.stream_id, None));
                    continue;
                }
                let data = self.encode_input(input.payload, &input.stream_id)?;
                encoded.push(EncodedInput {
                    command_sequence: input.command_sequence,
                    stream_id: input.stream_id,
                    generation: input.generation,
                    data,
                });
            }
            let mut given_up = BTreeSet::new();
            for batch in input_batches(encoded) {
                let stream_id = batch.stream_id.clone();
                // What was typed after an input that was given up does not overtake it.
                if given_up.contains(&stream_id) {
                    refusal =
                        Some(self.refuse_input(&stream_id, Some("the one before did not arrive")));
                    continue;
                }
                // Nor does what is typed while that one may still arrive.
                if self.input_is_open(&stream_id) {
                    refusal =
                        Some(self.refuse_input(
                            &stream_id,
                            Some("the one before may still be on its way"),
                        ));
                    continue;
                }
                refusal = Some(match self.deliver_input(batch).await? {
                    Delivery::Sent => {
                        self.input_arrived(&stream_id);
                        continue;
                    }
                    Delivery::WorkerDown => self.lose_input(&stream_id, None),
                    Delivery::Unconfirmed(reason) => self.lose_input(&stream_id, Some(&reason)),
                    Delivery::Refused(reason) => self.refuse_input(&stream_id, Some(&reason)),
                });
                given_up.insert(stream_id);
            }
            Ok(AttachProviderAck {
                command_id: None,
                accepted: refusal.is_none(),
                message: refusal,
            })
        })
    }

    fn update_viewport(
        &mut self,
        viewport: AttachProviderViewport,
    ) -> AttachSessionFuture<'_, AttachProviderAck> {
        Box::pin(async move {
            let next_viewport = (viewport.columns, viewport.rows);
            self.viewport = next_viewport;
            // Until the scene has this size, whoever asks next lays it out.
            self.relayout = true;
            self.layout_read = None;
            let read =
                switchy_async::time::timeout(SILENCE_LIMIT, self.read_layout(self.tab_id.clone()))
                    .await
                    .unwrap_or_else(|_| {
                        Err(LayoutError::Unavailable(
                            "logical layout read took too long".to_string(),
                        ))
                    });
            let layout = match read {
                Ok(layout) if layout.control_revision == self.control_revision => layout,
                // The view follows once the control state can be read, or was reconciled.
                Ok(_) | Err(LayoutError::Unavailable(_)) => {
                    self.layout_at = Some(Instant::now());
                    return Ok(AttachProviderAck {
                        command_id: None,
                        accepted: true,
                        message: None,
                    });
                }
                Err(LayoutError::Failed(error)) => return Err(error),
            };
            let focused = match self.scene.focus {
                bmux_attach_layout_protocol::AttachFocusTarget::Pane { pane_id }
                | bmux_attach_layout_protocol::AttachFocusTarget::Surface {
                    surface_id: pane_id,
                } => Some(pane_id),
                bmux_attach_layout_protocol::AttachFocusTarget::None => None,
            };
            let base_scene = cluster_scene_from_layout(&layout, focused)?;
            let scene = if let Some(zoomed_pane) = self.zoomed_pane {
                zoom_cluster_scene(&base_scene, zoomed_pane, next_viewport)?
            } else {
                base_scene.clone()
            };
            if self.zoomed_pane.is_some() {
                self.unzoomed_scene = Some(base_scene);
            }
            if scene != self.scene {
                self.enqueue_scene(scene);
            }
            self.relayout = false;
            // The workers' panes take the new sizes; their frames then carry them.
            self.size_panes();
            Ok(AttachProviderAck {
                command_id: None,
                accepted: true,
                message: None,
            })
        })
    }

    fn execute_action(
        &mut self,
        action: AttachProviderAction,
    ) -> AttachSessionFuture<'_, AttachProviderAck> {
        if action.action == "focus" {
            let result = apply_local_focus_action(&self.scene, &action.arguments);
            return Box::pin(async move {
                let scene = result?;
                if let Some(scene) = scene {
                    self.enqueue_scene(scene);
                    Ok(AttachProviderAck {
                        command_id: Some(action.command_id),
                        accepted: true,
                        message: None,
                    })
                } else {
                    Ok(AttachProviderAck {
                        command_id: Some(action.command_id),
                        accepted: true,
                        message: Some("logical focus did not change".to_string()),
                    })
                }
            });
        }
        if action.action == "zoom" {
            let pane_id = action
                .arguments
                .first()
                .ok_or_else(|| provider_reason("logical zoom requires a pane ID".to_string()))
                .and_then(|value| {
                    value.parse::<switchy_uuid::Uuid>().map_err(|error| {
                        provider_reason(format!("logical zoom pane ID is invalid: {error}"))
                    })
                });
            return Box::pin(async move {
                let pane_id = pane_id?;
                self.toggle_zoom(pane_id)?;
                Ok(AttachProviderAck {
                    command_id: Some(action.command_id),
                    accepted: true,
                    message: None,
                })
            });
        }
        if matches!(action.action.as_str(), NEXT_TAB | PREV_TAB | GOTO_TAB) {
            return Box::pin(async move {
                let changed = self.select_tab(&action.action, &action.arguments).await?;
                Ok(AttachProviderAck {
                    command_id: Some(action.command_id),
                    accepted: true,
                    message: (!changed).then(|| "logical tab did not change".to_string()),
                })
            });
        }
        // The caller numbers its actions from one in every attach; the control plane remembers
        // each command id it applied, so the ids it sees are scoped to this attach.
        let scoped_id = format!("{}/{}", self.attach_nonce, action.command_id);
        Box::pin(async move {
            let command_uuid = action
                .command_id
                .parse::<switchy_uuid::Uuid>()
                .unwrap_or_else(|_| command_id_from_text(&scoped_id));
            let response = cluster_attach_command::client::action(
                &mut self.ingress,
                bmux_cluster_plugin_api::cluster_types::AttachActionRequest {
                    workspace_id: bmux_cluster_plugin_api::cluster_types::WorkspaceId {
                        value: self.workspace_id,
                    },
                    command_id: bmux_cluster_plugin_api::cluster_types::CommandId {
                        value: command_uuid,
                    },
                    principal_id: self.principal_id.clone(),
                    action: action.action,
                    arguments: action.arguments,
                },
            )
            .await
            .map_err(provider_error)?
            .map_err(|error| provider_reason(format!("logical action failed: {error:?}")))?;
            Ok(AttachProviderAck {
                command_id: Some(action.command_id),
                accepted: matches!(
                    response.result,
                    bmux_cluster_plugin_api::cluster_types::ControlCommandResult::Accepted { .. }
                ),
                message: None,
            })
        })
    }

    fn detach(&mut self) -> AttachSessionFuture<'_, AttachDetachOutcome> {
        let already = std::mem::replace(&mut self.detached, true);
        // Workers stop pushing once their connections close.
        self.workers.clear();
        Box::pin(async move {
            Ok(if already {
                AttachDetachOutcome::AlreadyDetached
            } else {
                AttachDetachOutcome::Detached
            })
        })
    }
}

fn select_cluster_tab<'a>(
    tabs: &[&'a bmux_cluster_plugin_api::cluster_types::LogicalTabRecord],
    current: &bmux_cluster_plugin_api::cluster_types::LogicalTabId,
    action: &str,
    arguments: &[String],
) -> Result<&'a bmux_cluster_plugin_api::cluster_types::LogicalTabRecord, AttachSessionError> {
    if tabs.is_empty() {
        return Err(provider_reason("logical workspace has no tabs".to_string()));
    }
    let current_index = tabs
        .iter()
        .position(|tab| tab.tab_id == *current)
        .ok_or_else(|| provider_reason("current logical tab no longer exists".to_string()))?;
    match action {
        NEXT_TAB => Ok(tabs[(current_index + 1) % tabs.len()]),
        PREV_TAB => Ok(tabs[(current_index + tabs.len() - 1) % tabs.len()]),
        GOTO_TAB => {
            let target = arguments
                .iter()
                .find(|argument| !argument.starts_with('-'))
                .ok_or_else(|| provider_reason(format!("{GOTO_TAB} requires a target")))?;
            if let Ok(index) = target.parse::<usize>() {
                return index
                    .checked_sub(1)
                    .and_then(|index| tabs.get(index).copied())
                    .ok_or_else(|| {
                        provider_reason(format!(
                            "logical tab index {index} is out of range for {} tabs",
                            tabs.len()
                        ))
                    });
            }
            if let Ok(id) = target.parse::<switchy_uuid::Uuid>() {
                return tabs
                    .iter()
                    .copied()
                    .find(|tab| tab.tab_id.value == id)
                    .ok_or_else(|| provider_reason(format!("logical tab {id} was not found")));
            }
            let matches = tabs
                .iter()
                .copied()
                .filter(|tab| tab.name.as_deref() == Some(target.as_str()))
                .collect::<Vec<_>>();
            match matches.as_slice() {
                [tab] => Ok(*tab),
                [] => Err(provider_reason(format!(
                    "logical tab '{target}' was not found"
                ))),
                _ => Err(provider_reason(format!(
                    "logical tab name '{target}' is ambiguous"
                ))),
            }
        }
        _ => Err(provider_reason(format!(
            "unsupported logical tab action '{action}'"
        ))),
    }
}

fn zoom_cluster_scene(
    scene: &bmux_attach_layout_protocol::AttachScene,
    pane_id: switchy_uuid::Uuid,
    viewport: (u16, u16),
) -> Result<bmux_attach_layout_protocol::AttachScene, AttachSessionError> {
    let target = scene
        .surfaces
        .iter()
        .find(|surface| surface.id == pane_id && surface.visible && surface.accepts_input)
        .ok_or_else(|| provider_reason("logical zoom target is unavailable".to_string()))?;
    let mut zoomed = scene.clone();
    for surface in &mut zoomed.surfaces {
        let selected = surface.id == target.id;
        surface.visible = selected;
        surface.accepts_input = selected;
        surface.cursor_owner = selected;
        if selected {
            surface.rect = bmux_attach_layout_protocol::AttachRect {
                x: 0,
                y: 0,
                w: viewport.0,
                h: viewport.1,
            };
            surface.content_rect = surface.rect;
        }
    }
    zoomed.focus = bmux_attach_layout_protocol::AttachFocusTarget::Pane { pane_id };
    Ok(zoomed)
}

fn stream_cursors(snapshot: &AttachProviderSnapshot) -> Vec<AttachStreamCursor> {
    snapshot
        .streams
        .iter()
        .map(|stream| stream.cursor.clone())
        .collect()
}

fn cluster_scene_from_layout(
    layout: &bmux_cluster_plugin_api::cluster_types::AttachLayout,
    preferred_focus: Option<switchy_uuid::Uuid>,
) -> Result<bmux_attach_layout_protocol::AttachScene, AttachSessionError> {
    let focus_pane = preferred_focus
        .filter(|focused| {
            layout.panes.iter().any(|pane| {
                pane.pane_id.value == *focused
                    && pane.availability
                        == bmux_cluster_plugin_api::cluster_types::PaneAvailability::Ready
                    && pane.execution.is_some()
            })
        })
        .or_else(|| {
            layout.panes.iter().find_map(|pane| {
                (pane.availability
                    == bmux_cluster_plugin_api::cluster_types::PaneAvailability::Ready
                    && pane.execution.is_some())
                .then_some(pane.pane_id.value)
            })
        });
    let mut surfaces = Vec::with_capacity(layout.panes.len());
    for (index, pane) in layout.panes.iter().enumerate() {
        let rect = layout
            .rects
            .iter()
            .find(|rect| rect.pane_id == pane.pane_id)
            .ok_or_else(|| {
                provider_reason(format!(
                    "logical layout is missing pane {}",
                    pane.pane_id.value
                ))
            })?;
        let accepts_input = pane.execution.is_some()
            && pane.availability == bmux_cluster_plugin_api::cluster_types::PaneAvailability::Ready;
        surfaces.push(bmux_attach_layout_protocol::AttachSurface {
            id: pane.pane_id.value,
            kind: bmux_attach_layout_protocol::AttachSurfaceKind::Pane,
            layer: bmux_attach_layout_protocol::AttachLayer::Pane,
            z: i32::try_from(index).unwrap_or(i32::MAX),
            rect: bmux_attach_layout_protocol::AttachRect {
                x: rect.x,
                y: rect.y,
                w: rect.width,
                h: rect.height,
            },
            content_rect: bmux_attach_layout_protocol::AttachRect {
                x: rect.x,
                y: rect.y,
                w: rect.width,
                h: rect.height,
            },
            interactive_regions: Vec::new(),
            opaque: true,
            visible: true,
            accepts_input,
            cursor_owner: focus_pane == Some(pane.pane_id.value),
            pane_id: Some(pane.pane_id.value),
        });
    }
    Ok(bmux_attach_layout_protocol::AttachScene {
        session_id: layout.workspace_id.value,
        focus: focus_pane.map_or(
            bmux_attach_layout_protocol::AttachFocusTarget::None,
            |pane_id| bmux_attach_layout_protocol::AttachFocusTarget::Pane { pane_id },
        ),
        surfaces,
    })
}

fn validate_unique_snapshot_streams(
    layout: &bmux_cluster_plugin_api::cluster_types::AttachLayout,
) -> Result<(), AttachSessionError> {
    let mut executions = std::collections::BTreeSet::new();
    for pane in &layout.panes {
        if let Some(assignment) = &pane.execution
            && !executions.insert(assignment.execution_id.value)
        {
            return Err(provider_reason(format!(
                "logical snapshot assigns execution {} to multiple panes",
                assignment.execution_id.value
            )));
        }
    }
    Ok(())
}

/// `layout`'s snapshot: each ready pane's screen from its stream's replica (hydrated), or its
/// notice, and each other pane's status as a screen of its own.
fn assemble_cluster_snapshot(
    layout: &bmux_cluster_plugin_api::cluster_types::AttachLayout,
    replicas: &mut BTreeMap<AttachStreamId, StreamReplica>,
    mut notices: BTreeMap<AttachStreamId, Notice>,
) -> Result<AttachProviderSnapshot, AttachSessionError> {
    if layout.panes.is_empty() {
        return Err(provider_reason(
            "workspace has no logical panes".to_string(),
        ));
    }
    validate_unique_snapshot_streams(layout)?;
    let mut streams = Vec::new();
    let mut focus_pane = None;
    for pane in &layout.panes {
        let assignment = pane.execution.as_ref().filter(|_| {
            pane.availability == bmux_cluster_plugin_api::cluster_types::PaneAvailability::Ready
        });
        if let Some(assignment) = assignment {
            let stream_id =
                AttachStreamId::new(format!("execution:{}", assignment.execution_id.value))?;
            let notice = notices.remove(&stream_id);
            let replica = replicas
                .get_mut(&stream_id)
                .filter(|replica| replica.hydrated() || notice.is_some())
                .ok_or_else(|| {
                    provider_reason(format!(
                        "screen is missing for ready pane {}",
                        pane.pane_id.value
                    ))
                })?;
            if replica.generation != assignment.generation {
                return Err(provider_reason(format!(
                    "screen of pane {} is of generation {}, not {}",
                    pane.pane_id.value, replica.generation, assignment.generation
                )));
            }
            streams.push(replica.snapshot(stream_id, pane.pane_id.value, notice)?);
            focus_pane.get_or_insert(pane.pane_id.value);
        } else {
            let rect = layout
                .rects
                .iter()
                .find(|rect| rect.pane_id == pane.pane_id)
                .ok_or_else(|| {
                    provider_reason(format!(
                        "logical layout is missing pane {}",
                        pane.pane_id.value
                    ))
                })?;
            streams.push(status_stream(pane, rect)?);
        }
    }
    let scene = cluster_scene_from_layout(layout, focus_pane)?;
    let resume = AttachResumeState {
        view_revision: AttachViewRevision(layout.control_revision),
        event_sequence: AttachDeltaSequence(0),
        streams: streams.iter().map(|stream| stream.cursor.clone()).collect(),
        provider_token: layout.control_revision.to_be_bytes().to_vec(),
    };
    Ok(AttachProviderSnapshot {
        view_revision: resume.view_revision,
        event_sequence: resume.event_sequence,
        scene,
        streams,
        resume,
    })
}

/// A pane without a running execution, shown as a screen of its status at the pane's size.
fn status_stream(
    pane: &bmux_cluster_plugin_api::cluster_types::LogicalPaneRecord,
    rect: &bmux_cluster_plugin_api::cluster_types::AttachLayoutRect,
) -> Result<AttachStreamSnapshot, AttachSessionError> {
    let message = format!(
        "\r\n  pane {} is {:?}{}\r\n",
        pane.name.as_deref().unwrap_or("unnamed"),
        pane.availability,
        pane.availability_reason
            .as_deref()
            .map_or_else(String::new, |reason| format!(": {reason}"))
    );
    let (frame, offset) = Notice::new(message, (rect.width.max(1), rect.height.max(1))).frame()?;
    Ok(AttachStreamSnapshot {
        cursor: AttachStreamCursor {
            stream_id: AttachStreamId::new(format!("status:{}", pane.pane_id.value))?,
            surface_id: pane.pane_id.value,
            generation: 0,
            offset,
        },
        sync_update_active: false,
        frame,
    })
}

/// A snapshot stream as the reset frame that brings a renderer's replica to it.
fn stream_reset_change(stream: &AttachStreamSnapshot) -> bmux_client::AttachProviderChange {
    bmux_client::AttachProviderChange::StreamFrame(bmux_client::AttachStreamFrame {
        cursor: stream.cursor.clone(),
        end_offset: stream.cursor.offset,
        reset: true,
        sync_update_active: stream.sync_update_active,
        frame: stream.frame.clone(),
    })
}

fn cluster_reconciliation_delta(
    base_view_revision: AttachViewRevision,
    view_revision: AttachViewRevision,
    event_sequence: AttachDeltaSequence,
    control_revision: u64,
    previous_streams: &[AttachStreamCursor],
    snapshot: &AttachProviderSnapshot,
) -> bmux_client::AttachProviderDelta {
    let mut changes = previous_streams
        .iter()
        .map(|cursor| bmux_client::AttachProviderChange::StreamRemoved {
            stream_id: cursor.stream_id.clone(),
        })
        .collect::<Vec<_>>();
    changes.push(bmux_client::AttachProviderChange::Scene(
        snapshot.scene.clone(),
    ));
    changes.extend(snapshot.streams.iter().map(stream_reset_change));
    let streams = snapshot
        .streams
        .iter()
        .map(|stream| stream.cursor.clone())
        .collect::<Vec<_>>();
    bmux_client::AttachProviderDelta {
        sequence: event_sequence,
        base_view_revision,
        view_revision,
        changes,
        resume: AttachResumeState {
            view_revision,
            event_sequence,
            streams,
            provider_token: control_revision.to_be_bytes().to_vec(),
        },
    }
}

fn apply_local_focus_action(
    scene: &bmux_attach_layout_protocol::AttachScene,
    arguments: &[String],
) -> Result<Option<bmux_attach_layout_protocol::AttachScene>, AttachSessionError> {
    let direction = arguments.first().ok_or_else(|| {
        provider_reason("logical focus requires a direction or pane ID".to_string())
    })?;
    if let Ok(target) = direction.parse::<switchy_uuid::Uuid>() {
        if !scene
            .surfaces
            .iter()
            .any(|surface| surface.id == target && surface.visible && surface.accepts_input)
        {
            return Err(provider_reason(
                "logical focus target is unavailable".to_string(),
            ));
        }
        let mut replacement = scene.clone();
        set_scene_focus(&mut replacement, target);
        return Ok(Some(replacement));
    }
    let focused = match scene.focus {
        bmux_attach_layout_protocol::AttachFocusTarget::Pane { pane_id } => pane_id,
        bmux_attach_layout_protocol::AttachFocusTarget::Surface { surface_id } => surface_id,
        bmux_attach_layout_protocol::AttachFocusTarget::None => {
            return Ok(scene
                .surfaces
                .iter()
                .find(|surface| surface.accepts_input)
                .map(|surface| {
                    let mut replacement = scene.clone();
                    set_scene_focus(&mut replacement, surface.id);
                    replacement
                }));
        }
    };
    let target = match direction.as_str() {
        "next" | "prev" => sequential_focus_target(scene, focused, direction == "next"),
        "left" | "right" | "up" | "down" => directional_focus_target(scene, focused, direction),
        _ => {
            return Err(provider_reason(format!(
                "unsupported logical focus direction '{direction}'"
            )));
        }
    };
    Ok(target.filter(|target| *target != focused).map(|target| {
        let mut replacement = scene.clone();
        set_scene_focus(&mut replacement, target);
        replacement
    }))
}

fn set_scene_focus(
    scene: &mut bmux_attach_layout_protocol::AttachScene,
    pane_id: switchy_uuid::Uuid,
) {
    scene.focus = bmux_attach_layout_protocol::AttachFocusTarget::Pane { pane_id };
    for surface in &mut scene.surfaces {
        surface.cursor_owner = surface.id == pane_id;
    }
}

fn focusable_surfaces(
    scene: &bmux_attach_layout_protocol::AttachScene,
) -> Vec<&bmux_attach_layout_protocol::AttachSurface> {
    let mut surfaces = scene
        .surfaces
        .iter()
        .filter(|surface| surface.visible && surface.accepts_input)
        .collect::<Vec<_>>();
    surfaces.sort_by_key(|surface| (surface.rect.y, surface.rect.x, surface.id));
    surfaces
}

fn sequential_focus_target(
    scene: &bmux_attach_layout_protocol::AttachScene,
    focused: switchy_uuid::Uuid,
    next: bool,
) -> Option<switchy_uuid::Uuid> {
    let surfaces = focusable_surfaces(scene);
    let index = surfaces.iter().position(|surface| surface.id == focused)?;
    let target = if next {
        index.saturating_add(1) % surfaces.len()
    } else {
        index
            .checked_sub(1)
            .unwrap_or_else(|| surfaces.len().saturating_sub(1))
    };
    Some(surfaces[target].id)
}

fn directional_focus_target(
    scene: &bmux_attach_layout_protocol::AttachScene,
    focused: switchy_uuid::Uuid,
    direction: &str,
) -> Option<switchy_uuid::Uuid> {
    let surfaces = focusable_surfaces(scene);
    let current = surfaces.iter().find(|surface| surface.id == focused)?.rect;
    surfaces
        .into_iter()
        .filter(|candidate| candidate.id != focused)
        .filter_map(|candidate| {
            directional_distance(current, candidate.rect, direction)
                .map(|distance| (distance, candidate.rect.y, candidate.rect.x, candidate.id))
        })
        .min()
        .map(|(_, _, _, pane_id)| pane_id)
}

fn directional_distance(
    current: bmux_attach_layout_protocol::AttachRect,
    candidate: bmux_attach_layout_protocol::AttachRect,
    direction: &str,
) -> Option<(u32, u32)> {
    let center = |origin: u16, length: u16| {
        u32::from(origin)
            .saturating_mul(2)
            .saturating_add(u32::from(length))
    };
    let current_x = center(current.x, current.w);
    let current_y = center(current.y, current.h);
    let candidate_x = center(candidate.x, candidate.w);
    let candidate_y = center(candidate.y, candidate.h);
    let (primary, secondary) = match direction {
        "left" if candidate_x < current_x => {
            (current_x - candidate_x, current_y.abs_diff(candidate_y))
        }
        "right" if candidate_x > current_x => {
            (candidate_x - current_x, current_y.abs_diff(candidate_y))
        }
        "up" if candidate_y < current_y => {
            (current_y - candidate_y, current_x.abs_diff(candidate_x))
        }
        "down" if candidate_y > current_y => {
            (candidate_y - current_y, current_x.abs_diff(candidate_x))
        }
        _ => return None,
    };
    Some((primary, secondary))
}

/// The snapshot as a resumption of `resume` when that names the same view: the same control
/// revision and the same streams at the same generations on the same surfaces. Otherwise (the
/// control state moved on during the break) the snapshot as it is, which replaces the view
/// whole. Stream offsets are not compared: they are epochs of this session's replicas, and a
/// snapshot carries every stream's screen whole.
fn initial_snapshot_for_resume(
    mut built: AttachProviderSnapshot,
    control_revision: u64,
    resume: Option<AttachResumeState>,
) -> AttachProviderSnapshot {
    let Some(resume) = resume else {
        return built;
    };
    let same_streams = resume.streams.len() == built.streams.len()
        && resume
            .streams
            .iter()
            .zip(&built.streams)
            .all(|(resumed, stream)| {
                resumed.stream_id == stream.cursor.stream_id
                    && resumed.surface_id == stream.cursor.surface_id
                    && resumed.generation == stream.cursor.generation
            });
    if !same_streams || resume.provider_token != control_revision.to_be_bytes() {
        switchy_log::info!(
            control_revision,
            same_streams,
            "cluster attach resumes from a fresh snapshot"
        );
        return built;
    }
    built.view_revision = resume.view_revision;
    built.event_sequence = resume.event_sequence;
    built.resume = AttachResumeState {
        view_revision: resume.view_revision,
        event_sequence: resume.event_sequence,
        streams: built
            .streams
            .iter()
            .map(|stream| stream.cursor.clone())
            .collect(),
        provider_token: resume.provider_token,
    };
    built
}

fn encode_cluster_key(
    stroke: &bmux_keyboard::KeyStroke,
    kind: bmux_keyboard::KeyEventKind,
    enhanced: bool,
    protocol: bmux_terminal_grid::ProtocolState,
    keyboard_flags: u8,
) -> Result<Vec<u8>, AttachSessionError> {
    bmux_keyboard::encode::encode_key_event(
        stroke,
        bmux_keyboard::encode::KeyAlternates::default(),
        kind,
        enhanced,
        bmux_keyboard::encode::KeyEncodingModes {
            application_cursor: protocol.application_cursor,
            application_keypad: protocol.application_keypad,
        },
        keyboard_flags,
    )
    .ok_or_else(|| provider_reason("key cannot be encoded for worker terminal".to_string()))
}

fn encode_cluster_paste(data: Vec<u8>, protocol: bmux_terminal_grid::ProtocolState) -> Vec<u8> {
    if !protocol.bracketed_paste {
        return data;
    }
    bmux_keyboard::paste::encode_paste(&data, true)
}

fn encode_cluster_mouse(
    mouse: bmux_client::AttachMouseInput,
    protocol: bmux_terminal_grid::ProtocolState,
) -> Result<Vec<u8>, AttachSessionError> {
    use bmux_attach_pipeline::{
        AttachMouseButton as Button, AttachMouseEvent as Event, AttachMouseEventKind as EventKind,
        AttachMouseModifiers as Modifiers, AttachPaneMouseProtocol as PaneProtocol,
    };
    let button = match mouse.button {
        bmux_client::AttachMouseButton::Left
        | bmux_client::AttachMouseButton::WheelUp
        | bmux_client::AttachMouseButton::WheelDown
        | bmux_client::AttachMouseButton::None => Button::Left,
        bmux_client::AttachMouseButton::Middle => Button::Middle,
        bmux_client::AttachMouseButton::Right => Button::Right,
    };
    let kind = match (mouse.button, mouse.phase) {
        (bmux_client::AttachMouseButton::WheelUp, _) => EventKind::ScrollUp,
        (bmux_client::AttachMouseButton::WheelDown, _) => EventKind::ScrollDown,
        (_, bmux_client::AttachMousePhase::Press) => EventKind::Down(button),
        (_, bmux_client::AttachMousePhase::Release) => EventKind::Up(button),
        (_, bmux_client::AttachMousePhase::Drag) => EventKind::Drag(button),
        (_, bmux_client::AttachMousePhase::Move) => EventKind::Moved,
        (_, bmux_client::AttachMousePhase::Scroll) => {
            return Err(provider_reason(
                "mouse scroll has no wheel direction".to_string(),
            ));
        }
    };
    bmux_attach_pipeline::mouse::encode_for_protocol(
        Event {
            kind,
            column: mouse.x,
            row: mouse.y,
            modifiers: Modifiers {
                shift: mouse.modifiers & 1 != 0,
                control: mouse.modifiers & 2 != 0,
                alt: mouse.modifiers & 4 != 0,
            },
        },
        PaneProtocol {
            mode: bmux_attach_pipeline::mouse_protocol_mode_to_ipc(protocol.mouse_mode()),
            encoding: bmux_attach_pipeline::mouse_protocol_encoding_to_ipc(
                protocol.mouse_encoding(),
            ),
        },
    )
    .ok_or_else(|| provider_reason("mouse event is disabled by terminal protocol mode".to_string()))
}

/// One input, encoded for its stream.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EncodedInput {
    command_sequence: u64,
    stream_id: AttachStreamId,
    generation: u64,
    data: Vec<u8>,
}

/// Consecutive inputs to one stream generation, written as one command named by the first.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InputBatch {
    command_sequence: u64,
    stream_id: AttachStreamId,
    generation: u64,
    data: Vec<u8>,
}

/// `inputs` joined into batches in their order; a change of stream or generation starts the
/// next batch.
fn input_batches(inputs: Vec<EncodedInput>) -> Vec<InputBatch> {
    let mut batches: Vec<InputBatch> = Vec::new();
    for input in inputs {
        match batches.last_mut() {
            Some(batch)
                if batch.stream_id == input.stream_id && batch.generation == input.generation =>
            {
                batch.data.extend_from_slice(&input.data);
            }
            _ => batches.push(InputBatch {
                command_sequence: input.command_sequence,
                stream_id: input.stream_id,
                generation: input.generation,
                data: input.data,
            }),
        }
    }
    batches
}

/// Whether an input write that failed with `error` may succeed when retried with the same
/// command: the worker was unreachable or no lease could be had yet, or the ingress' lease was
/// overtaken by a newer one or expired before the worker saw it (a retry gets another).
const fn input_error_is_transient(
    error: &bmux_cluster_plugin_api::cluster_types::WorkerServiceError,
) -> bool {
    use bmux_cluster_plugin_api::cluster_types::WorkerServiceError;
    matches!(
        error,
        WorkerServiceError::Unavailable { .. }
            | WorkerServiceError::StaleTerm { .. }
            | WorkerServiceError::LeaseExpired
    )
}

/// Why the worker did not confirm an input.
#[derive(Debug, PartialEq, Eq)]
enum InputFailure {
    /// Sending it again may help.
    CanPass(String),
    /// It was refused, and will be again.
    Refused(String),
    /// No retry on a lost connection can succeed.
    ConnectionLost(String),
}

/// What became of an input sent to a worker through the ingress.
fn input_outcome<T>(
    sent: Result<
        Result<T, bmux_cluster_plugin_api::cluster_types::WorkerServiceError>,
        ClientError,
    >,
) -> Result<T, InputFailure> {
    match sent {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(error)) => {
            let reason = format!("worker input failed: {error:?}");
            Err(if input_error_is_transient(&error) {
                InputFailure::CanPass(reason)
            } else {
                InputFailure::Refused(reason)
            })
        }
        Err(error) => {
            let reason = format!("worker input failed: {error}");
            Err(if error.class() == bmux_ipc::ErrorClass::ConnectionLost {
                InputFailure::ConnectionLost(reason)
            } else {
                InputFailure::CanPass(reason)
            })
        }
    }
}

/// The id of the `count`th resize this attach asks for.
fn resize_command_id(
    attach_nonce: &switchy_uuid::Uuid,
    count: u64,
) -> bmux_cluster_plugin_api::cluster_types::CommandId {
    let mut digest = switchy_digest::Sha256::new();
    digest.update(b"bmux.cluster.attach-resize.v1\0");
    digest.update(attach_nonce.as_bytes());
    digest.update(count.to_be_bytes());
    let bytes: [u8; 16] = digest.finalize()[..16]
        .try_into()
        .expect("SHA-256 prefix length");
    bmux_cluster_plugin_api::cluster_types::CommandId {
        value: switchy_uuid::Uuid::from_bytes(bytes),
    }
}

fn command_id_from_text(value: &str) -> switchy_uuid::Uuid {
    let mut digest = switchy_digest::Sha256::new();
    digest.update(b"bmux.cluster.attach-action.v1\0");
    digest.update(value.as_bytes());
    let bytes: [u8; 16] = digest.finalize()[..16]
        .try_into()
        .expect("SHA-256 prefix length");
    switchy_uuid::Uuid::from_bytes(bytes)
}

fn command_id(
    attach_nonce: &switchy_uuid::Uuid,
    sequence: u64,
    stream_id: &AttachStreamId,
) -> bmux_cluster_plugin_api::cluster_types::CommandId {
    let mut digest = switchy_digest::Sha256::new();
    digest.update(b"bmux.cluster.attach-command.v2\0");
    digest.update(attach_nonce.as_bytes());
    digest.update(sequence.to_be_bytes());
    digest.update(stream_id.as_str().as_bytes());
    let bytes: [u8; 16] = digest.finalize()[..16]
        .try_into()
        .expect("SHA-256 prefix length");
    bmux_cluster_plugin_api::cluster_types::CommandId {
        value: switchy_uuid::Uuid::from_bytes(bytes),
    }
}

fn stream_execution_id(
    stream_id: &AttachStreamId,
) -> Result<bmux_cluster_plugin_api::cluster_types::ExecutionId, AttachSessionError> {
    let value = stream_id
        .as_str()
        .strip_prefix("execution:")
        .ok_or_else(|| provider_reason("invalid cluster stream identity".to_string()))?
        .parse::<switchy_uuid::Uuid>()
        .map_err(|error| provider_reason(format!("invalid execution stream UUID: {error}")))?;
    Ok(bmux_cluster_plugin_api::cluster_types::ExecutionId { value })
}

/// A failed connection (to the ingress or a worker) while waiting for the
/// next change is a recoverable disconnect: the host reopens the provider and
/// resumes from the view it validated. Continuity failures stay errors.
fn recoverable_on_provider_failure(
    next: Result<Option<bmux_client::AttachProviderEvent>, AttachSessionError>,
) -> Result<Option<bmux_client::AttachProviderEvent>, AttachSessionError> {
    match next {
        Err(AttachSessionError::Provider { reason }) => Ok(Some(
            bmux_client::AttachProviderEvent::Disconnected(bmux_client::AttachProviderDisconnect {
                recoverable: true,
                reason,
                // The host resumes from what it validated.
                resume: None,
                retry_after_ms: None,
            }),
        )),
        next => next,
    }
}

fn provider_error(error: impl std::fmt::Display) -> AttachSessionError {
    provider_reason(error.to_string())
}
const fn provider_reason(reason: String) -> AttachSessionError {
    AttachSessionError::Provider { reason }
}

/// The plugin-owned cluster attach adapter. The host registers it into its
/// own attach-provider registry only when the cluster plugin is enabled.
#[must_use]
pub fn attach_provider() -> Arc<dyn bmux_client::AttachProvider> {
    Arc::new(ClusterAttachProvider)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_lost_connection_is_a_recoverable_disconnect_not_an_error() {
        let lost = super::recoverable_on_provider_failure(Err(super::provider_reason(
            "ingress connection closed".to_string(),
        )))
        .unwrap();
        assert!(matches!(
            lost,
            Some(bmux_client::AttachProviderEvent::Disconnected(
                bmux_client::AttachProviderDisconnect {
                    recoverable: true,
                    resume: None,
                    ..
                }
            ))
        ));
        assert!(
            super::recoverable_on_provider_failure(Err(super::AttachSessionError::SequenceGap {
                expected: 2,
                actual: 4
            }))
            .is_err()
        );
        assert!(matches!(
            super::recoverable_on_provider_failure(Ok(None)),
            Ok(None)
        ));
    }

    use super::*;
    use bmux_plugin_sdk::encode_service_message;
    #[test]
    fn the_first_layout_uses_the_viewers_terminal_size() {
        assert_eq!(initial_viewport(Some((132, 41))), (132, 41));
        assert_eq!(initial_viewport(Some((0, 41))), (80, 24));
        assert_eq!(initial_viewport(None), (80, 24));
    }

    fn encoded(sequence: u64, stream: &str, generation: u64, data: &[u8]) -> EncodedInput {
        EncodedInput {
            command_sequence: sequence,
            stream_id: AttachStreamId::new(stream.to_string()).unwrap(),
            generation,
            data: data.to_vec(),
        }
    }

    #[test]
    fn ready_inputs_join_per_stream_generation_in_order() {
        let batches = input_batches(vec![
            encoded(2, "execution:a", 1, b"ty"),
            encoded(3, "execution:a", 1, b"ped"),
            encoded(4, "execution:a", 1, b"\r"),
            encoded(5, "execution:b", 1, b"x"),
            encoded(6, "execution:a", 1, b"y"),
            encoded(7, "execution:a", 2, b"z"),
        ]);
        let summary: Vec<(u64, &str, u64, &[u8])> = batches
            .iter()
            .map(|batch| {
                (
                    batch.command_sequence,
                    batch.stream_id.as_str(),
                    batch.generation,
                    batch.data.as_slice(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (2, "execution:a", 1, b"typed\r".as_slice()),
                (5, "execution:b", 1, b"x".as_slice()),
                (6, "execution:a", 1, b"y".as_slice()),
                (7, "execution:a", 2, b"z".as_slice()),
            ]
        );
        assert_eq!(input_batches(Vec::new()), [] as [InputBatch; 0]);
    }

    #[test]
    fn input_is_retried_only_for_failures_that_can_pass() {
        use bmux_cluster_plugin_api::cluster_types::{ExecutionId, WorkerServiceError};
        for transient in [
            WorkerServiceError::Unavailable {
                reason: "worker unreachable".to_string(),
            },
            WorkerServiceError::StaleTerm {
                expected_minimum: 2,
                received: 1,
            },
            WorkerServiceError::LeaseExpired,
        ] {
            assert!(input_error_is_transient(&transient), "{transient:?}");
        }
        for permanent in [
            WorkerServiceError::NotFound {
                execution_id: ExecutionId {
                    value: switchy_uuid::Uuid::nil(),
                },
            },
            WorkerServiceError::CommandConflict,
            WorkerServiceError::StaleGeneration {
                expected: 2,
                received: 1,
            },
            WorkerServiceError::AuthorityMismatch,
            WorkerServiceError::InvalidRequest {
                reason: "bad".to_string(),
            },
            WorkerServiceError::LocalRuntime {
                reason: "pane closed".to_string(),
            },
        ] {
            assert!(!input_error_is_transient(&permanent), "{permanent:?}");
        }
    }

    /// Every attach numbers its commands from one, and workers remember the outcome of each
    /// command id: a second attach to the same pane must not reuse the first one's ids, or its
    /// input would be answered from that memory instead of being written.
    #[test]
    fn command_ids_are_scoped_to_one_attach() {
        let stream = AttachStreamId::new("execution:a".to_string()).unwrap();
        let first = switchy_uuid::Uuid::from_u128(1);
        let second = switchy_uuid::Uuid::from_u128(2);
        assert_eq!(
            command_id(&first, 2, &stream),
            command_id(&first, 2, &stream)
        );
        assert_ne!(
            command_id(&first, 2, &stream),
            command_id(&first, 3, &stream)
        );
        assert_ne!(
            command_id(&first, 2, &stream),
            command_id(&second, 2, &stream)
        );
    }

    #[test]
    fn every_resize_of_every_attach_has_an_id_of_its_own() {
        let ids = [1, 2].map(|attach| {
            let nonce = switchy_uuid::Uuid::from_u128(attach);
            [1, 2].map(|count| resize_command_id(&nonce, count).value)
        });
        let distinct: BTreeSet<_> = ids.into_iter().flatten().collect();
        assert_eq!(distinct.len(), 4);
    }

    /// A viewer's lease that another one overtook is a failure that can pass; a lost connection and
    /// a refusal are not.
    #[test]
    fn an_input_whose_lease_was_overtaken_is_worth_sending_again() {
        use bmux_cluster_plugin_api::cluster_types::WorkerServiceError;
        let can_pass = |sent: Result<Result<(), WorkerServiceError>, ClientError>| {
            matches!(input_outcome(sent), Err(InputFailure::CanPass(_)))
        };
        assert!(can_pass(Ok(Err(WorkerServiceError::StaleTerm {
            expected_minimum: 2,
            received: 2,
        }))));
        assert!(can_pass(Err(ClientError::Timeout(
            std::time::Duration::from_secs(1)
        ))));
        assert!(!can_pass(Ok(Err(WorkerServiceError::CommandConflict))));
        let lost = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        let lost = bmux_ipc::transport::IpcTransportError::Io(lost);
        assert!(!can_pass(Err(ClientError::Transport(lost))));
    }

    /// A session that shows `layout`, whose panes are followed without screens; its ingress is
    /// answered by the receiver, and closes with the sender.
    fn session_of(
        layout: &AttachLayout,
    ) -> (
        ClusterAttachSession,
        mpsc::UnboundedReceiver<ingress::Invocation>,
        mpsc::UnboundedSender<u64>,
    ) {
        let (ingress, asked) = Ingress::by_hand();
        let mut workers = Workers::new(
            Arc::new(NoWorkers),
            ingress.clone(),
            layout.workspace_id.clone(),
            "principal:test".to_string(),
        );
        let mut panes = BTreeMap::new();
        let mut replicas = BTreeMap::new();
        let mut streams = Vec::new();
        for (pane, record) in ready_panes(layout).unwrap().into_iter().zip(&layout.panes) {
            let Followed {
                stream_id,
                execution,
            } = pane.followed.clone();
            workers.link(pane.node_id.clone(), pane.followed);
            panes.insert(stream_id.clone(), ShownPane::new(pane.node_id));
            replicas.insert(
                stream_id.clone(),
                StreamReplica::new(execution.generation).unwrap(),
            );
            streams.push(AttachStreamCursor {
                stream_id,
                surface_id: record.pane_id.value,
                generation: execution.generation,
                offset: 0,
            });
        }
        let (revisions_tx, revisions) = mpsc::unbounded_channel();
        let (resized_tx, resized) = mpsc::unbounded_channel();
        let session = ClusterAttachSession {
            ingress,
            revisions,
            workers,
            panes,
            machines: BTreeMap::new(),
            changed: BTreeSet::new(),
            cluster: "home".to_string(),
            workspace_id: layout.workspace_id.value,
            tab_id: layout.tab_id.clone(),
            principal_id: "principal:test".to_string(),
            attach_nonce: switchy_uuid::Uuid::from_u128(7),
            snapshot: None,
            view_revision: AttachViewRevision::default(),
            control_revision: layout.control_revision,
            event_sequence: AttachDeltaSequence::default(),
            streams,
            replicas,
            scene: cluster_scene_from_layout(layout, None).unwrap(),
            pending_events: std::collections::VecDeque::new(),
            unzoomed_scene: None,
            zoomed_pane: None,
            viewport: (80, 24),
            layout_at: None,
            relayout: false,
            layout_read: None,
            open_inputs: BTreeMap::new(),
            resizes: 0,
            resized_tx,
            resized,
            detached: false,
        };
        (session, asked, revisions_tx)
    }

    /// The operation an invocation of the ingress is for.
    fn operation(invocation: &ingress::Invocation) -> &str {
        let bmux_ipc::Request::InvokeService { operation, .. } = &invocation.request else {
            panic!("only services are called");
        };
        operation
    }

    /// Answers a service call with the encoded message `payload`.
    fn answer(invocation: ingress::Invocation, payload: bmux_plugin_sdk::Result<Vec<u8>>) {
        let payload = payload.unwrap();
        let answered =
            bmux_ipc::Response::Ok(bmux_ipc::ResponsePayload::ServiceInvoked { payload });
        let _ = invocation.reply.send(Ok(answered));
    }

    /// Input that nobody confirms (the cluster has no quorum, say) is given up, and its pane shows
    /// that over its screen until some arrives. The next one holds up the view for less long.
    #[switchy_async::test(start_paused = true)]
    async fn a_pane_shows_input_that_did_not_reach_it() {
        use bmux_cluster_plugin_api::cluster_types::{
            PaneAvailability, WorkerMutationAck, WorkerServiceError,
        };
        let pane = switchy_uuid::Uuid::from_u128(11);
        let layout = layout_with(
            vec![(pane, PaneAvailability::Ready, Some(assignment(1, 1)), None)],
            5,
        );
        let (mut session, mut asked, _revisions) = session_of(&layout);
        let stream_id = execution_stream(1);
        let mut worker = WorkerPane::new(40, 5);
        worker.grid.process(b"program\r\nprompt> ");
        let replica = session.replicas.get_mut(&stream_id).unwrap();
        replica.apply_upstream(&worker.push(), false).unwrap();
        let mut sequence = 0;
        let mut input = |bytes: &[u8]| {
            sequence += 1;
            AttachProviderInput {
                command_sequence: sequence,
                stream_id: execution_stream(1),
                generation: 1,
                payload: bmux_client::AttachInputPayload::Bytes(bytes.to_vec()),
            }
        };
        let shown = |session: &mut ClusterAttachSession| {
            let Some(bmux_client::AttachProviderEvent::Delta(delta)) =
                session.changes_delta().unwrap()
            else {
                return None;
            };
            let [bmux_client::AttachProviderChange::StreamFrame(frame)] = delta.changes.as_slice()
            else {
                panic!("one screen changed: {:?}", delta.changes);
            };
            assert!(frame.reset);
            let mut grid = bmux_terminal_grid::TerminalGridStream::new(
                1,
                1,
                bmux_terminal_grid::GridLimits::default(),
            )
            .unwrap();
            let mut cursor = bmux_terminal_grid::ReplicaCursor::default();
            grid.grid_mut()
                .apply_frame(&frame.frame, &mut cursor)
                .unwrap();
            let grid = grid.grid();
            Some((
                bmux_terminal_grid::visible_text(grid, 0, grid.height()),
                (grid.cursor().row, grid.cursor().col),
            ))
        };
        let cursor = {
            let cursor = worker.grid.grid().cursor();
            (cursor.row, cursor.col)
        };

        // Nothing answers.
        let began = Instant::now();
        let ack = session.send_input(input(b"a")).await.unwrap();
        assert!(!ack.accepted);
        assert!(began.elapsed() < INPUT_LIMIT + RETRY_INTERVAL);
        let (text, at) = shown(&mut session).expect("the pane is marked");
        assert!(text.contains("may not have arrived"), "{text}");
        assert!(text.contains("program"), "its screen is there: {text}");
        assert_eq!(at, cursor, "the program's cursor stays");
        assert!(shown(&mut session).is_none(), "nothing new to show");

        // It may still arrive, so nothing typed after it is sent: that would overtake it.
        let open = asked.try_recv().expect("the input was sent");
        let began = Instant::now();
        let ack = session.send_input(input(b"b")).await.unwrap();
        assert!(!ack.accepted);
        assert!(began.elapsed().is_zero(), "it is refused at once");
        assert!(asked.try_recv().is_err(), "it is not sent");
        let (text, _) = shown(&mut session).expect("the pane is marked again");
        assert!(text.contains("Input refused: 1"), "{text}");

        // Once that one is answered, input is sent again, and holds up the view for less long.
        let unavailable = Err::<WorkerMutationAck, _>(WorkerServiceError::Unavailable {
            reason: "no quorum".to_string(),
        });
        answer(open, encode_service_message(&unavailable));
        switchy_async::task::yield_now().await;
        let began = Instant::now();
        let ack = session.send_input(input(b"b")).await.unwrap();
        assert!(!ack.accepted);
        assert!(!began.elapsed().is_zero(), "it is waited for");
        assert!(began.elapsed() < INPUT_LIMIT / 2, "the next one waits less");
        let open = asked.try_recv().expect("it is sent");
        assert_eq!(operation(&open), "input");
        answer(open, encode_service_message(&unavailable));
        shown(&mut session).expect("the pane is marked again");

        // The mark goes after a while.
        switchy_async::time::sleep(MARK_TIME).await;
        session.tick();
        let (text, _) = shown(&mut session).expect("the mark goes");
        assert!(!text.contains("arrived"), "{text}");

        // A refusal is told from it, and what was typed after it does not overtake it.
        while asked.try_recv().is_ok() {}
        let refusal = Err::<WorkerMutationAck, _>(WorkerServiceError::CommandConflict);
        let other = AttachProviderInput {
            generation: 2,
            ..input(b"c")
        };
        let typed = vec![input(b"c"), other];
        let (ack, ()) = switchy_async::join!(session.send_inputs(typed), async {
            let invocation = asked.recv().await.unwrap();
            assert_eq!(operation(&invocation), "input");
            answer(invocation, encode_service_message(&refusal));
        });
        assert!(!ack.unwrap().accepted);
        assert!(asked.try_recv().is_err(), "the second is not sent");
        let (text, _) = shown(&mut session).expect("the pane is marked");
        assert!(text.contains("Input refused: 3"), "{text}");

        // Input that arrives takes the mark away at once.
        let accepted = Ok::<_, WorkerServiceError>(accepted_input());
        let (ack, ()) = switchy_async::join!(session.send_input(input(b"d")), async {
            answer(
                asked.recv().await.unwrap(),
                encode_service_message(&accepted),
            );
        });
        assert!(ack.unwrap().accepted);
        let (text, _) = shown(&mut session).expect("the mark goes");
        assert!(!text.contains("refused"), "{text}");
    }

    /// Input that nobody can let through while a leader is elected arrives soon after that,
    /// however long it took within the limit.
    #[switchy_async::test(start_paused = true)]
    async fn input_arrives_soon_after_what_kept_it() {
        use bmux_cluster_plugin_api::cluster_types::{
            PaneAvailability, WorkerMutationAck, WorkerServiceError,
        };
        for kept in [1_000, 3_300, 5_000, 7_000].map(std::time::Duration::from_millis) {
            let pane = switchy_uuid::Uuid::from_u128(11);
            let layout = layout_with(
                vec![(pane, PaneAvailability::Ready, Some(assignment(1, 1)), None)],
                5,
            );
            let (mut session, mut asked, _revisions) = session_of(&layout);
            let mut worker = WorkerPane::new(40, 5);
            let replica = session.replicas.get_mut(&execution_stream(1)).unwrap();
            replica.apply_upstream(&worker.push(), false).unwrap();
            let input = AttachProviderInput {
                command_sequence: 1,
                stream_id: execution_stream(1),
                generation: 1,
                payload: bmux_client::AttachInputPayload::Bytes(b"a".to_vec()),
            };
            let began = Instant::now();
            let (ack, ()) = switchy_async::join!(session.send_input(input), async {
                while let Some(invocation) = asked.recv().await {
                    if began.elapsed() >= kept {
                        let accepted = Ok::<_, WorkerServiceError>(accepted_input());
                        answer(invocation, encode_service_message(&accepted));
                        return;
                    }
                    let reason = "no leader".to_string();
                    let refused = WorkerServiceError::Unavailable { reason };
                    let refused = Err::<WorkerMutationAck, _>(refused);
                    answer(invocation, encode_service_message(&refused));
                }
            });
            let took = began.elapsed();
            assert!(ack.unwrap().accepted, "refused after {took:?}");
            assert!(took <= kept + INPUT_RETRY_MAX, "{kept:?} took {took:?}");
        }
    }

    /// Tabs `current` and `other`, of a pane each, and a session that shows the first.
    fn two_tabs() -> (
        AttachLayout,
        ClusterAttachSession,
        mpsc::UnboundedReceiver<ingress::Invocation>,
        mpsc::UnboundedSender<u64>,
    ) {
        use bmux_cluster_plugin_api::cluster_types::{LogicalTabId, PaneAvailability};
        let tab = |pane, execution| {
            let pane = switchy_uuid::Uuid::from_u128(pane);
            let assignment = Some(assignment(execution, 1));
            layout_with(vec![(pane, PaneAvailability::Ready, assignment, None)], 5)
        };
        let mut other = tab(12, 2);
        other.tab_id = LogicalTabId {
            value: switchy_uuid::Uuid::from_u128(3),
        };
        let (mut session, asked, revisions) = session_of(&tab(11, 1));
        session.machines = BTreeMap::from([("node-a".to_string(), "node-a".to_string())]);
        (other, session, asked, revisions)
    }

    /// The next layout read the ingress is asked for; what else it is asked goes unanswered.
    async fn next_layout_read(
        asked: &mut mpsc::UnboundedReceiver<ingress::Invocation>,
        unanswered: &mut Vec<ingress::Invocation>,
    ) -> ingress::Invocation {
        loop {
            let invocation = asked.recv().await.unwrap();
            if operation(&invocation) == "layout" {
                return invocation;
            }
            unanswered.push(invocation);
        }
    }

    /// A layout of the tab before that was being read does not take the view back to it.
    #[switchy_async::test(start_paused = true)]
    async fn a_layout_read_before_a_tab_was_selected_is_dropped() {
        use bmux_cluster_plugin_api::cluster_types::ControlServiceError;
        let (other, mut session, mut asked, _revisions) = two_tabs();
        let mut unanswered = Vec::new();
        session.layout_at = Some(Instant::now());
        session.start_layout_read();
        let before = next_layout_read(&mut asked, &mut unanswered).await;

        let read = Ok::<_, ControlServiceError>(other.clone());
        let (selected, ()) =
            switchy_async::join!(session.replace_attached_tab(other.tab_id.clone()), async {
                answer(
                    next_layout_read(&mut asked, &mut unanswered).await,
                    encode_service_message(&read),
                );
            });
        selected.unwrap();
        assert_eq!(session.tab_id, other.tab_id);

        let mut late = other.clone();
        late.tab_id.value = switchy_uuid::Uuid::from_u128(2);
        late.control_revision = 6;
        answer(
            before,
            encode_service_message(&Ok::<_, ControlServiceError>(late)),
        );
        for _ in 0..3 {
            let change = session.next_change();
            let _ = switchy_async::time::timeout(RETRY_INTERVAL, change).await;
        }
        assert_eq!(session.tab_id, other.tab_id, "the view went back");
    }

    /// A tab that cannot be shown leaves the one before in view, and its panes followed.
    #[switchy_async::test(start_paused = true)]
    async fn a_tab_that_cannot_be_shown_leaves_the_one_before_followed() {
        use bmux_cluster_plugin_api::cluster_types::ControlServiceError;
        let (mut other, mut session, mut asked, _revisions) = two_tabs();
        // Its view cannot be built, so the layout is read again.
        other.rects.clear();
        let mut unanswered = Vec::new();
        let (tab_id, followed) = (session.tab_id.clone(), session.workers.followed());
        let (selected, ()) =
            switchy_async::join!(session.replace_attached_tab(other.tab_id.clone()), async {
                answer(
                    next_layout_read(&mut asked, &mut unanswered).await,
                    encode_service_message(&Ok::<_, ControlServiceError>(other.clone())),
                );
                // The tab's panes are followed by now.
                let confirming = next_layout_read(&mut asked, &mut unanswered).await;
                answer(
                    confirming,
                    encode_service_message(&Err::<AttachLayout, _>(
                        ControlServiceError::RuntimeUnavailable {
                            reason: "no quorum".to_string(),
                        },
                    )),
                );
            });
        assert!(selected.is_err());
        assert_eq!(session.tab_id, tab_id);
        assert_eq!(session.workers.followed(), followed);
        assert!(session.relayout, "what changed meanwhile is taken");
        assert!(session.next_due().is_some_and(|at| at <= Instant::now()));
    }

    /// Tab `other` with the pane of `node-a`, which is awake, and the one of `node-b`, which sleeps.
    fn beside_a_sleeping_machine(other: &AttachLayout) -> AttachLayout {
        use bmux_cluster_plugin_api::cluster_types::PaneAvailability;
        let asleep = bmux_cluster_plugin_api::cluster_types::ExecutionAssignment {
            node_id: "node-b".to_string(),
            ..assignment(5, 1)
        };
        let mut layout = layout_with(
            vec![
                (
                    switchy_uuid::Uuid::from_u128(14),
                    PaneAvailability::Ready,
                    Some(assignment(4, 1)),
                    None,
                ),
                (
                    switchy_uuid::Uuid::from_u128(15),
                    PaneAvailability::Ready,
                    Some(asleep),
                    None,
                ),
            ],
            5,
        );
        layout.tab_id = other.tab_id.clone();
        layout
    }

    /// The screen `text` as a worker sends it whole.
    fn whole_screen(text: &[u8]) -> Vec<u8> {
        let mut worker = WorkerPane::new(30, 20);
        worker.grid.process(text);
        worker.push()
    }

    /// What the renderer shows of each pane, in the layout's order.
    fn shown(state: &mut bmux_frontend_runtime::AttachState, layout: &AttachLayout) -> Vec<String> {
        let panes = layout.panes.iter().map(|pane| pane.pane_id.value);
        panes
            .map(|pane| {
                let grid = state.buffers_mut()[&pane].terminal_grid.grid();
                bmux_terminal_grid::visible_text(grid, 0, grid.height())
                    .trim()
                    .to_string()
            })
            .collect()
    }

    /// The pane of a machine that is awake is shown as soon as its screen is there, with nothing
    /// more asked of the cluster. The one of a machine that sleeps stays empty in its place, says
    /// after a while that it is waited for, then that it is unreachable, and shows its screen when
    /// it comes. No pane moves meanwhile.
    #[switchy_async::test(start_paused = true)]
    async fn a_sleeping_machine_holds_back_no_pane_of_another() {
        let (other, mut session, mut asked, _revisions) = two_tabs();
        session.machines =
            BTreeMap::from(["node-a", "node-b"].map(|name| (name.into(), name.into())));
        let layout = beside_a_sleeping_machine(&other);
        let began = Instant::now();
        let panes = ready_panes(&layout).unwrap();
        // Both are asked for now, and following them again below changes nothing.
        let wanted = panes.iter().map(|pane| {
            let followed = vec![pane.followed.clone()];
            (pane.node_id.clone(), followed)
        });
        session.workers.follow(wanted.collect());
        let awake = switchy_uuid::Uuid::from_u128(14);
        session
            .workers
            .answer(&execution_stream(4), awake, whole_screen(b"awake"));
        let (built_of, built) = session
            .build_current_snapshot(layout.clone())
            .await
            .unwrap();
        // The clock stands still but for waits that nothing else ends.
        assert_eq!(began.elapsed(), std::time::Duration::ZERO, "nothing waited");
        while let Ok(invocation) = asked.try_recv() {
            assert_eq!(operation(&invocation), "routes", "nothing else is asked");
        }
        session.adopt(&built_of, &built);
        session.view_revision = built.view_revision;
        session.event_sequence = built.event_sequence;
        let mut state = bmux_frontend_runtime::AttachState::from_snapshot(&built).unwrap();
        let scene = session.scene.clone();
        assert_eq!(shown(&mut state, &layout), ["awake", ""]);

        let mut said = vec![String::new()];
        while said.last().is_none_or(|last| last != "back") {
            let change = session.next_change().await.unwrap();
            let Some(bmux_client::AttachProviderEvent::Delta(delta)) = change else {
                continue;
            };
            assert!(
                delta.changes.iter().all(|change| matches!(
                    change,
                    bmux_client::AttachProviderChange::StreamFrame(_)
                )),
                "no pane moves"
            );
            state.apply_delta(&delta).unwrap();
            let [first, second] = shown(&mut state, &layout).try_into().unwrap();
            assert_eq!(first, "awake");
            let second = second.lines().next().unwrap_or_default().trim().to_string();
            if said.last().is_none_or(|last| *last == second) {
                // An update that changes nothing one sees.
                continue;
            }
            said.push(second);
            if said.len() == 2 {
                // The one that is awake goes on answering.
                session
                    .workers
                    .answer(&execution_stream(4), awake, whole_screen(b"awake"));
            }
            if said.len() == 3 {
                // The machine wakes.
                let asleep = switchy_uuid::Uuid::from_u128(15);
                session
                    .workers
                    .answer(&execution_stream(5), asleep, whole_screen(b"back"));
            }
        }
        assert_eq!(
            said,
            ["", "waiting for node-b", "node-b is unreachable", "back"]
        );
        assert_eq!(session.scene, scene);
    }

    /// What is typed into a pane whose screen is about to come waits for it, and is refused only
    /// once the pane says that its machine is waited for.
    #[switchy_async::test(start_paused = true)]
    async fn input_waits_for_a_screen_that_is_about_to_come() {
        let (other, mut session, _asked, _revisions) = two_tabs();
        let layout = beside_a_sleeping_machine(&other);
        session.machines =
            BTreeMap::from(["node-a", "node-b"].map(|name| (name.into(), name.into())));
        let pane = switchy_uuid::Uuid::from_u128(14);
        let stream_id = execution_stream(4);
        let wanted = ready_panes(&layout).unwrap().into_iter();
        let wanted = wanted.map(|pane| (pane.node_id, vec![pane.followed]));
        session.workers.follow(wanted.collect());
        for (pane, node) in [(4, "node-a"), (5, "node-b")] {
            let stream_id = execution_stream(pane);
            session
                .panes
                .insert(stream_id.clone(), ShownPane::new(node.to_string()));
            session
                .replicas
                .insert(stream_id, StreamReplica::new(1).unwrap());
        }
        session
            .workers
            .answer(&stream_id, pane, whole_screen(b"soon"));
        let began = Instant::now();
        session.await_quiet_pane(&stream_id).await;
        assert!(!session.refuses_input(&stream_id));
        assert_eq!(began.elapsed(), std::time::Duration::ZERO);

        session.await_quiet_pane(&execution_stream(5)).await;
        assert!(session.refuses_input(&execution_stream(5)));
        assert_eq!(began.elapsed(), LATE_PANE_QUIET);
        session.tick();
        session.await_quiet_pane(&execution_stream(5)).await;
        assert_eq!(began.elapsed(), LATE_PANE_QUIET, "it waits once");
    }

    fn accepted_input() -> bmux_cluster_plugin_api::cluster_types::WorkerMutationAck {
        bmux_cluster_plugin_api::cluster_types::WorkerMutationAck {
            execution_id: assignment(1, 1).execution_id,
            generation: 1,
            applied: true,
        }
    }

    /// A resize that failed is asked for again, each time under a new id.
    #[switchy_async::test]
    async fn a_resize_is_sent_again_under_a_new_id_each_time() {
        use bmux_cluster_plugin_api::cluster_types::PaneAvailability;
        let pane = switchy_uuid::Uuid::from_u128(11);
        let layout = layout_with(
            vec![(pane, PaneAvailability::Ready, Some(assignment(1, 1)), None)],
            5,
        );
        let (mut session, mut asked, _revisions) = session_of(&layout);
        let nonce = session.attach_nonce;
        session.size_panes();
        for count in 1..=3 {
            let invocation = loop {
                switchy_async::select! {
                    asked = asked.recv() => break asked.unwrap(),
                    change = session.next_change() => drop(change.unwrap()),
                }
            };
            let bmux_ipc::Request::InvokeService {
                operation, payload, ..
            } = &invocation.request
            else {
                panic!("only services are called");
            };
            assert_eq!(operation, "resize");
            let id = resize_command_id(&nonce, count).value;
            assert!(
                payload.windows(16).any(|bytes| bytes == id.as_bytes()),
                "call {count} has the id of resize {count}"
            );
            let refusal = bmux_ipc::Response::Err(bmux_ipc::ErrorResponse {
                code: bmux_ipc::ErrorCode::Unavailable,
                message: "scripted".to_string(),
            });
            assert!(invocation.reply.send(Ok(refusal)).is_ok());
        }
    }

    #[derive(Debug)]
    struct NoWorkers;

    impl AttachEndpointConnector for NoWorkers {
        fn connect<'a>(
            &'a self,
            target: &'a str,
            _client_name: &'static str,
        ) -> bmux_client::AttachEndpointConnectFuture<'a> {
            Box::pin(async move { Err(format!("no worker '{target}'")) })
        }
    }

    /// A target opens the workspace that has its name, and from then on that workspace, however
    /// it is called and whoever has the name.
    #[test]
    fn a_target_opened_once_stays_with_its_workspace() {
        use bmux_cluster_plugin_api::cluster_types::{WorkspaceId, WorkspaceRecord};
        let record = |id: u128, name: &str| WorkspaceRecord {
            workspace_id: WorkspaceId {
                value: switchy_uuid::Uuid::from_u128(id),
            },
            name: Some(name.to_string()),
            revision: 1,
        };
        let target = ClusterAttachTarget {
            cluster: "home".to_string(),
            workspace: "dev".to_string(),
            opened: std::sync::OnceLock::new(),
        };
        let found = |workspaces: &[WorkspaceRecord]| {
            target
                .find_workspace(workspaces)
                .map(|record| record.workspace_id.value.as_u128())
        };
        assert_eq!(found(&[record(1, "other"), record(2, "dev")]), Some(2));
        target
            .opened
            .set(switchy_uuid::Uuid::from_u128(2))
            .expect("opened once");
        assert_eq!(found(&[record(1, "dev"), record(2, "renamed")]), Some(2));
        assert_eq!(found(&[record(1, "dev")]), None, "its workspace is gone");
    }

    #[test]
    fn action_command_ids_are_stable_and_separated() {
        assert_eq!(
            command_id_from_text("action-1"),
            command_id_from_text("action-1")
        );
        assert_ne!(
            command_id_from_text("action-1"),
            command_id_from_text("action-2")
        );
    }

    #[test]
    fn logical_resize_uses_each_surface_content_geometry() {
        use bmux_attach_layout_protocol::{
            AttachFocusTarget, AttachLayer, AttachRect, AttachScene, AttachSurface,
            AttachSurfaceKind,
        };
        let surface = |id: u128, x: u16, width: u16| AttachSurface {
            id: switchy_uuid::Uuid::from_u128(id),
            kind: AttachSurfaceKind::Pane,
            layer: AttachLayer::Pane,
            z: 0,
            rect: AttachRect {
                x,
                y: 0,
                w: width,
                h: 20,
            },
            content_rect: AttachRect {
                x,
                y: 1,
                w: width,
                h: 18,
            },
            interactive_regions: Vec::new(),
            opaque: true,
            visible: true,
            accepts_input: true,
            cursor_owner: id == 1,
            pane_id: Some(switchy_uuid::Uuid::from_u128(id)),
        };
        let scene = AttachScene {
            session_id: switchy_uuid::Uuid::nil(),
            focus: AttachFocusTarget::Pane {
                pane_id: switchy_uuid::Uuid::from_u128(1),
            },
            surfaces: vec![surface(1, 0, 30), surface(2, 30, 50)],
        };
        let size = |id| surface_size(&scene, switchy_uuid::Uuid::from_u128(id));
        assert_eq!(size(1), (30, 18));
        assert_eq!(size(2), (50, 18));
    }

    #[test]
    fn logical_focus_navigation_is_deterministic_and_preserves_scene_geometry() {
        use bmux_attach_layout_protocol::{
            AttachFocusTarget, AttachLayer, AttachRect, AttachScene, AttachSurface,
            AttachSurfaceKind,
        };
        let pane = |id: u128, x: u16, y: u16| AttachSurface {
            id: switchy_uuid::Uuid::from_u128(id),
            kind: AttachSurfaceKind::Pane,
            layer: AttachLayer::Pane,
            z: 0,
            rect: AttachRect { x, y, w: 10, h: 5 },
            content_rect: AttachRect { x, y, w: 10, h: 5 },
            interactive_regions: Vec::new(),
            opaque: true,
            visible: true,
            accepts_input: true,
            cursor_owner: id == 1,
            pane_id: Some(switchy_uuid::Uuid::from_u128(id)),
        };
        let scene = AttachScene {
            session_id: switchy_uuid::Uuid::nil(),
            focus: AttachFocusTarget::Pane {
                pane_id: switchy_uuid::Uuid::from_u128(1),
            },
            surfaces: vec![pane(1, 0, 0), pane(2, 10, 0), pane(3, 0, 5)],
        };

        let right = apply_local_focus_action(&scene, &["right".to_string()])
            .unwrap()
            .unwrap();
        assert_eq!(
            right.focus,
            AttachFocusTarget::Pane {
                pane_id: switchy_uuid::Uuid::from_u128(2)
            }
        );
        assert_eq!(right.surfaces[0].rect, scene.surfaces[0].rect);
        assert!(right.surfaces[1].cursor_owner);
        assert!(!right.surfaces[0].cursor_owner);

        let previous = apply_local_focus_action(&scene, &["prev".to_string()])
            .unwrap()
            .unwrap();
        assert_eq!(
            previous.focus,
            AttachFocusTarget::Pane {
                pane_id: switchy_uuid::Uuid::from_u128(3)
            }
        );

        let direct =
            apply_local_focus_action(&scene, &[switchy_uuid::Uuid::from_u128(3).to_string()])
                .unwrap()
                .unwrap();
        assert_eq!(direct.focus, previous.focus);
        assert!(
            apply_local_focus_action(&scene, &["up".to_string()])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn logical_tab_navigation_is_deterministic_and_rejects_ambiguity() {
        let workspace_id = bmux_cluster_plugin_api::cluster_types::WorkspaceId {
            value: switchy_uuid::Uuid::from_u128(1),
        };
        let tab = |id: u128, name: &str| bmux_cluster_plugin_api::cluster_types::LogicalTabRecord {
            tab_id: bmux_cluster_plugin_api::cluster_types::LogicalTabId {
                value: switchy_uuid::Uuid::from_u128(id),
            },
            workspace_id: workspace_id.clone(),
            name: Some(name.to_string()),
            layout_schema_version: 1,
            layout: Vec::new(),
            revision: 1,
        };
        let first = tab(1, "one");
        let second = tab(2, "duplicate");
        let third = tab(3, "duplicate");
        let tabs = vec![&first, &second, &third];
        assert_eq!(
            select_cluster_tab(&tabs, &first.tab_id, NEXT_TAB, &[])
                .unwrap()
                .tab_id,
            second.tab_id
        );
        assert_eq!(
            select_cluster_tab(&tabs, &first.tab_id, PREV_TAB, &[])
                .unwrap()
                .tab_id,
            third.tab_id
        );
        assert_eq!(
            select_cluster_tab(&tabs, &first.tab_id, GOTO_TAB, &["2".to_string()])
                .unwrap()
                .tab_id,
            second.tab_id
        );
        assert!(
            select_cluster_tab(&tabs, &first.tab_id, GOTO_TAB, &["duplicate".to_string()]).is_err()
        );
    }

    #[test]
    fn logical_zoom_projects_one_pane_without_mutating_base_scene() {
        use bmux_attach_layout_protocol::{
            AttachFocusTarget, AttachLayer, AttachRect, AttachScene, AttachSurface,
            AttachSurfaceKind,
        };
        let pane = |id: u128, x: u16| AttachSurface {
            id: switchy_uuid::Uuid::from_u128(id),
            kind: AttachSurfaceKind::Pane,
            layer: AttachLayer::Pane,
            z: 0,
            rect: AttachRect {
                x,
                y: 0,
                w: 40,
                h: 24,
            },
            content_rect: AttachRect {
                x,
                y: 0,
                w: 40,
                h: 24,
            },
            interactive_regions: Vec::new(),
            opaque: true,
            visible: true,
            accepts_input: true,
            cursor_owner: id == 1,
            pane_id: Some(switchy_uuid::Uuid::from_u128(id)),
        };
        let scene = AttachScene {
            session_id: switchy_uuid::Uuid::nil(),
            focus: AttachFocusTarget::Pane {
                pane_id: switchy_uuid::Uuid::from_u128(1),
            },
            surfaces: vec![pane(1, 0), pane(2, 40)],
        };
        let zoomed =
            zoom_cluster_scene(&scene, switchy_uuid::Uuid::from_u128(2), (80, 24)).unwrap();
        assert!(scene.surfaces.iter().all(|surface| surface.visible));
        assert!(!zoomed.surfaces[0].visible);
        assert!(zoomed.surfaces[1].visible);
        assert_eq!(
            zoomed.surfaces[1].rect,
            AttachRect {
                x: 0,
                y: 0,
                w: 80,
                h: 24
            }
        );
        assert_eq!(
            zoomed.focus,
            AttachFocusTarget::Pane {
                pane_id: switchy_uuid::Uuid::from_u128(2)
            }
        );
    }

    fn layout_with(
        panes: Vec<(
            switchy_uuid::Uuid,
            bmux_cluster_plugin_api::cluster_types::PaneAvailability,
            Option<bmux_cluster_plugin_api::cluster_types::ExecutionAssignment>,
            Option<String>,
        )>,
        control_revision: u64,
    ) -> bmux_cluster_plugin_api::cluster_types::AttachLayout {
        let workspace_id = bmux_cluster_plugin_api::cluster_types::WorkspaceId {
            value: switchy_uuid::Uuid::from_u128(1),
        };
        let tab_id = bmux_cluster_plugin_api::cluster_types::LogicalTabId {
            value: switchy_uuid::Uuid::from_u128(2),
        };
        let mut x = 0;
        let mut rects = Vec::new();
        let mut records = Vec::new();
        for (id, availability, execution, reason) in panes {
            rects.push(bmux_cluster_plugin_api::cluster_types::AttachLayoutRect {
                pane_id: bmux_cluster_plugin_api::cluster_types::LogicalPaneId { value: id },
                x,
                y: 0,
                width: 30,
                height: 20,
            });
            x += 30;
            records.push(bmux_cluster_plugin_api::cluster_types::LogicalPaneRecord {
                pane_id: bmux_cluster_plugin_api::cluster_types::LogicalPaneId { value: id },
                workspace_id: workspace_id.clone(),
                tab_id: tab_id.clone(),
                name: Some(format!("pane-{id}")),
                restart_policy: bmux_cluster_plugin_api::cluster_types::PaneRestartPolicy::Manual,
                placement: bmux_cluster_plugin_api::cluster_types::PlacementIntent {
                    explicit_node_id: None,
                    required_labels: Vec::new(),
                    preferred_labels: Vec::new(),
                },
                availability,
                availability_reason: reason,
                execution,
                revision: 9,
            });
        }
        bmux_cluster_plugin_api::cluster_types::AttachLayout {
            workspace_id,
            tab_id,
            control_revision,
            panes: records,
            rects,
        }
    }

    fn assignment(
        execution: u128,
        generation: u64,
    ) -> bmux_cluster_plugin_api::cluster_types::ExecutionAssignment {
        bmux_cluster_plugin_api::cluster_types::ExecutionAssignment {
            node_id: "node-a".to_string(),
            generation,
            execution_id: bmux_cluster_plugin_api::cluster_types::ExecutionId {
                value: switchy_uuid::Uuid::from_u128(execution),
            },
        }
    }

    fn execution_stream(execution: u128) -> AttachStreamId {
        AttachStreamId::new(format!(
            "execution:{}",
            switchy_uuid::Uuid::from_u128(execution)
        ))
        .unwrap()
    }

    /// A worker's pane: its grid, and where the session's replica of it stands as the worker
    /// sees it.
    struct WorkerPane {
        grid: bmux_terminal_grid::TerminalGridStream,
        observer: bmux_terminal_grid::ReplicaCursor,
    }

    impl WorkerPane {
        fn new(cols: u16, rows: u16) -> Self {
            Self {
                grid: bmux_terminal_grid::TerminalGridStream::new(
                    cols,
                    rows,
                    bmux_terminal_grid::GridLimits::default(),
                )
                .unwrap(),
                observer: bmux_terminal_grid::ReplicaCursor::default(),
            }
        }

        /// The frame the worker pushes now, as the pane runtime builds it.
        fn push(&mut self) -> Vec<u8> {
            let mut frame = Vec::new();
            self.observer = self
                .grid
                .grid_mut()
                .write_frame_since(self.observer, 0, &mut frame)
                .next;
            frame
        }
    }

    /// A grid's screen: its whole snapshot but history, which the session does not relay (it
    /// observes with no history lines), and the parser's unfinished input (replicas do not parse).
    fn screen(grid: &bmux_terminal_grid::TerminalGrid) -> bmux_terminal_grid::GridSnapshot {
        let mut snapshot = grid.snapshot(0, grid.height());
        snapshot.pending_bytes.clear();
        snapshot.scrollback_rows = 0;
        snapshot.history_truncated = None;
        snapshot
    }

    fn rendered(
        state: &mut bmux_frontend_runtime::AttachState,
        surface: switchy_uuid::Uuid,
    ) -> bmux_terminal_grid::GridSnapshot {
        screen(state.buffers_mut()[&surface].terminal_grid.grid())
    }

    #[test]
    fn assembles_selected_logical_layout_with_ready_and_unavailable_panes() {
        let ready_id = switchy_uuid::Uuid::from_u128(3);
        let unavailable_id = switchy_uuid::Uuid::from_u128(4);
        let layout = layout_with(
            vec![
                (
                    ready_id,
                    bmux_cluster_plugin_api::cluster_types::PaneAvailability::Ready,
                    Some(assignment(5, 7)),
                    None,
                ),
                (
                    unavailable_id,
                    bmux_cluster_plugin_api::cluster_types::PaneAvailability::Unavailable,
                    None,
                    Some("worker offline".to_string()),
                ),
            ],
            11,
        );
        let mut worker = WorkerPane::new(30, 20);
        worker.grid.process(b"ready output");
        let mut replicas = BTreeMap::from([(execution_stream(5), StreamReplica::new(7).unwrap())]);
        assert!(
            assemble_cluster_snapshot(&layout, &mut replicas, BTreeMap::new()).is_err(),
            "a ready pane needs its screen"
        );
        replicas
            .get_mut(&execution_stream(5))
            .unwrap()
            .apply_upstream(&worker.push(), false)
            .unwrap();
        let built = assemble_cluster_snapshot(&layout, &mut replicas, BTreeMap::new()).unwrap();

        assert_eq!(built.view_revision, AttachViewRevision(11));
        assert_eq!(built.scene.surfaces.len(), 2);
        assert_eq!(
            built.scene.focus,
            bmux_attach_layout_protocol::AttachFocusTarget::Pane { pane_id: ready_id }
        );
        assert_eq!(built.streams.len(), 2);
        assert_eq!(built.streams[0].cursor.stream_id, execution_stream(5));
        assert_eq!(built.streams[0].cursor.generation, 7);
        assert_eq!(
            built.streams[1].cursor.stream_id.as_str(),
            format!("status:{unavailable_id}")
        );
        assert_eq!(built.resume.streams.len(), 2);
        let mut state = bmux_frontend_runtime::AttachState::from_snapshot(&built).unwrap();
        assert_eq!(rendered(&mut state, ready_id), screen(worker.grid.grid()));
        let status = rendered(&mut state, unavailable_id);
        assert_eq!((status.width, status.height), (30, 20));
        assert!(
            bmux_terminal_grid::visible_text(
                state.buffers_mut()[&unavailable_id].terminal_grid.grid(),
                0,
                20
            )
            .contains("worker offline")
        );

        // A replica of another generation is not this pane's screen.
        let mut replicas = BTreeMap::from([(execution_stream(5), StreamReplica::new(6).unwrap())]);
        replicas
            .get_mut(&execution_stream(5))
            .unwrap()
            .apply_upstream(&WorkerPane::new(30, 20).push(), false)
            .unwrap();
        assert!(assemble_cluster_snapshot(&layout, &mut replicas, BTreeMap::new()).is_err());
    }

    /// One ready pane's stream as a session relays it to a renderer.
    struct Relayed {
        pane: switchy_uuid::Uuid,
        stream: AttachStreamId,
        worker: WorkerPane,
        replicas: BTreeMap<AttachStreamId, StreamReplica>,
        streams: Vec<AttachStreamCursor>,
        state: bmux_frontend_runtime::AttachState,
        delta: bmux_client::AttachProviderDelta,
        /// The size the renderer draws the pane at, where that is not the worker's.
        drawn: Option<(u16, u16)>,
        mark: Option<String>,
    }

    impl Relayed {
        /// A session hydrated from `worker`'s first frame, its snapshot rendered.
        fn hydrate(worker: WorkerPane, generation: u64) -> Self {
            let pane = switchy_uuid::Uuid::from_u128(3);
            let stream = execution_stream(5);
            let mut relayed = Self {
                pane,
                stream: stream.clone(),
                worker,
                replicas: BTreeMap::from([(stream, StreamReplica::new(generation).unwrap())]),
                streams: Vec::new(),
                state: bmux_frontend_runtime::AttachState::from_snapshot(&AttachProviderSnapshot {
                    view_revision: AttachViewRevision(1),
                    event_sequence: AttachDeltaSequence(0),
                    scene: bmux_attach_layout_protocol::AttachScene {
                        session_id: switchy_uuid::Uuid::nil(),
                        focus: bmux_attach_layout_protocol::AttachFocusTarget::None,
                        surfaces: Vec::new(),
                    },
                    streams: Vec::new(),
                    resume: AttachResumeState {
                        view_revision: AttachViewRevision(1),
                        ..AttachResumeState::default()
                    },
                })
                .unwrap(),
                delta: bmux_client::AttachProviderDelta {
                    sequence: AttachDeltaSequence(0),
                    base_view_revision: AttachViewRevision(1),
                    view_revision: AttachViewRevision(1),
                    changes: Vec::new(),
                    resume: AttachResumeState::default(),
                },
                drawn: None,
                mark: None,
            };
            relayed.push(false);
            let snapshot = relayed.snapshot(generation, 11);
            adopt_snapshot_replicas(&mut relayed.replicas, &snapshot);
            relayed.state = bmux_frontend_runtime::AttachState::from_snapshot(&snapshot).unwrap();
            relayed.streams = snapshot.resume.streams.clone();
            relayed.delta.view_revision = snapshot.view_revision;
            relayed.delta.resume = snapshot.resume;
            relayed
        }

        /// A snapshot of the pane's layout at `generation` and control `revision`.
        fn snapshot(&mut self, generation: u64, revision: u64) -> AttachProviderSnapshot {
            assemble_cluster_snapshot(
                &layout_with(
                    vec![(
                        self.pane,
                        bmux_cluster_plugin_api::cluster_types::PaneAvailability::Ready,
                        Some(assignment(5, generation)),
                        None,
                    )],
                    revision,
                ),
                &mut self.replicas,
                BTreeMap::new(),
            )
            .unwrap()
        }

        /// The worker pushes a frame; the session applies it.
        fn push(&mut self, sync_update_active: bool) {
            let frame = self.worker.push();
            self.replicas
                .get_mut(&self.stream)
                .unwrap()
                .apply_upstream(&frame, sync_update_active)
                .unwrap();
        }

        /// The renderer draws the pane, which gives its replica the size in the scene.
        fn draw(&mut self, columns: u16, rows: u16) {
            let buffer = self.state.buffers_mut().get_mut(&self.pane).unwrap();
            buffer.terminal_grid.resize(columns, rows).unwrap();
        }

        /// The session relays its changed stream as one delta; the renderer applies it.
        fn deliver(&mut self) -> bmux_client::AttachStreamFrame {
            let grid = &self.replicas[&self.stream].grid;
            let size = |cells: usize| u16::try_from(cells).unwrap();
            let own = (size(grid.width()), size(grid.height()));
            let drawn = self.drawn.unwrap_or(own);
            let changes = relay_frames(
                &mut self.streams,
                &mut self.replicas,
                &BTreeSet::from([self.stream.clone()]),
                |_| drawn,
                |_| self.mark.clone(),
            )
            .unwrap();
            let sequence = AttachDeltaSequence(self.delta.sequence.0 + 1);
            self.delta = bmux_client::AttachProviderDelta {
                sequence,
                base_view_revision: self.delta.view_revision,
                view_revision: self.delta.view_revision,
                changes,
                resume: AttachResumeState {
                    event_sequence: sequence,
                    streams: self.streams.clone(),
                    ..self.delta.resume.clone()
                },
            };
            self.state.apply_delta(&self.delta).unwrap();
            if let Some((columns, rows)) = self.drawn {
                self.draw(columns, rows);
            }
            let [bmux_client::AttachProviderChange::StreamFrame(frame)] =
                self.delta.changes.as_slice()
            else {
                panic!("expected one stream frame: {:?}", self.delta.changes);
            };
            frame.clone()
        }

        fn assert_level(&mut self) {
            assert_eq!(
                rendered(&mut self.state, self.pane),
                screen(self.worker.grid.grid())
            );
        }
    }

    /// Worker frames, applied to the session's replica and relayed, keep the renderer's screen
    /// equal to the worker's across output and a resize (reset frames).
    #[test]
    fn worker_frames_relay_through_the_session_to_the_renderer() {
        let mut worker = WorkerPane::new(30, 20);
        worker
            .grid
            .process(b"\x1b[?1049h\x1b[?2004hhello\r\nworld\x1b[?1049l\r\nmain");
        let mut relayed = Relayed::hydrate(worker, 7);
        relayed.assert_level();
        assert!(
            relayed.replicas[&relayed.stream]
                .grid
                .protocol_state()
                .bracketed_paste
        );

        // Output: several pushes go out as one incremental frame.
        for line in 0..30 {
            relayed
                .worker
                .grid
                .process(format!("line {line}\r\n").as_bytes());
            if line % 7 == 0 {
                relayed.push(false);
            }
        }
        relayed.push(true);
        let frame = relayed.deliver();
        assert!(!frame.reset);
        assert!(frame.sync_update_active);
        relayed.assert_level();

        // A resize: the worker's reset frame reaches the renderer as one.
        relayed.worker.grid.resize(50, 12).unwrap();
        relayed.worker.grid.process(b"resized");
        relayed.push(false);
        assert!(relayed.deliver().reset);
        let shown = rendered(&mut relayed.state, relayed.pane);
        assert_eq!((shown.width, shown.height), (50, 12));
        relayed.assert_level();

        // A snapshot built for a view the renderer never takes leaves its replica where it was.
        relayed.snapshot(7, 12);
        relayed
            .worker
            .grid
            .process(b"\r\nafter an abandoned snapshot");
        relayed.push(false);
        assert!(!relayed.deliver().reset);
        relayed.assert_level();

        // A frame the replica cannot follow is refused and changes nothing.
        let mut elsewhere = WorkerPane::new(50, 12);
        elsewhere.push();
        elsewhere.grid.process(b"other");
        let replica = relayed.replicas.get_mut(&relayed.stream).unwrap();
        assert!(replica.apply_upstream(&elsewhere.push(), false).is_err());
        assert_eq!(screen(&replica.grid), screen(relayed.worker.grid.grid()));
    }

    /// The renderer draws a new scene before the worker's pane has its size, and what the pane
    /// prints meanwhile reaches it all the same.
    #[test]
    fn frames_of_another_size_than_the_scene_are_whole_screens() {
        let mut worker = WorkerPane::new(30, 20);
        worker.grid.process(b"first");
        let mut relayed = Relayed::hydrate(worker, 7);
        relayed.drawn = Some((50, 12));
        relayed.draw(50, 12);
        for text in [" second", " third"] {
            relayed.worker.grid.process(text.as_bytes());
            relayed.push(false);
            assert!(relayed.deliver().reset);
        }
        relayed.worker.grid.resize(50, 12).unwrap();
        relayed.push(false);
        assert!(relayed.deliver().reset);
        relayed.worker.grid.process(b" fourth");
        relayed.push(false);
        assert!(!relayed.deliver().reset, "the sizes agree again");
        relayed.assert_level();
    }

    /// While a mark shows, output elsewhere on the screen goes out as what changed. The whole
    /// screen is sent when the mark comes, changes or goes, and when the program writes its row.
    #[test]
    fn a_marked_screen_is_sent_whole_only_for_its_mark() {
        const ROWS: usize = 20;
        let mut worker = WorkerPane::new(30, 20);
        worker.grid.process(b"first");
        let mut relayed = Relayed::hydrate(worker, 7);
        // What the program writes, the mark meanwhile, and whether the screen is sent whole.
        let none = None;
        let once = Some(" Input refused: 1 ");
        let twice = Some(" Input refused: 2 ");
        for (written, mark, whole) in [
            ("", once, true),
            (" second", once, false),
            ("\x1b[5;1Hfifth", once, false),
            // Colors that the renderer does not have yet, and then has.
            ("\x1b[31mred", once, true),
            (" \x1b[31mred again", once, false),
            ("\x1b[2;10r\x1b[10;1H\r\n\n\x1b[r\x1b[4;1H", once, false),
            ("", twice, true),
            ("\x1b[3;1Hthird", twice, false),
            ("\x1b[20;1Hlast row", twice, true),
            ("\x1b[6;1Hsixth", twice, false),
            // Scrolling moves the marked row.
            ("\x1b[20;1H\r\nscrolled", twice, true),
            ("\x1b[?1049h\x1b[1;1Halternate", twice, true),
            (" screen", twice, false),
            ("", none, true),
            (" unmarked", none, false),
        ] {
            relayed.worker.grid.process(written.as_bytes());
            relayed.push(false);
            relayed.mark = mark.map(str::to_string);
            let frame = relayed.deliver();
            assert_eq!(frame.reset, whole, "{written:?} with {mark:?}");
            let Some(mark) = mark else {
                relayed.assert_level();
                continue;
            };
            let shown = relayed.state.buffers_mut()[&relayed.pane]
                .terminal_grid
                .grid();
            let program = relayed.worker.grid.grid();
            let text = bmux_terminal_grid::visible_text(shown, 0, ROWS);
            let written_text = bmux_terminal_grid::visible_text(program, 0, ROWS);
            let rows = text.lines().collect::<Vec<_>>();
            let written_rows = written_text.lines().collect::<Vec<_>>();
            assert_eq!(rows.len(), ROWS);
            assert_eq!(rows[..ROWS - 1], written_rows[..ROWS - 1], "{written:?}");
            assert!(rows[ROWS - 1].starts_with(mark), "{written:?}: {text}");
            assert_eq!(shown.cursor(), program.cursor());
        }
    }

    /// A pane whose worker is down shows a notice, and its whole screen again once it is back.
    #[test]
    fn a_notice_takes_the_place_of_a_screen_and_gives_it_back() {
        let mut worker = WorkerPane::new(60, 20);
        worker.grid.process(b"\x1b[?1000hbefore");
        let mut relayed = Relayed::hydrate(worker, 7);
        let down = workers::Down::Unreachable {
            reason: "no\x1b[2Janswer".to_string(),
        };
        let notice = |refused| {
            Notice::of_pane(
                &PaneNotice {
                    machine: "node-b",
                    pane: Some("shell"),
                    down: Some(&down),
                    refused,
                    unconfirmed: false,
                },
                (60, 20),
            )
        };
        let show = |relayed: &mut Relayed, refused| {
            let replica = relayed.replicas.get_mut(&relayed.stream).unwrap();
            replica.upstream = None;
            let frame = replica
                .relay_notice(&mut relayed.streams[0], notice(refused))
                .unwrap()?;
            let sequence = AttachDeltaSequence(relayed.delta.sequence.0 + 1);
            relayed.delta.sequence = sequence;
            relayed.delta.base_view_revision = relayed.delta.view_revision;
            relayed.delta.changes = vec![bmux_client::AttachProviderChange::StreamFrame(frame)];
            relayed.delta.resume.event_sequence = sequence;
            relayed.delta.resume.streams.clone_from(&relayed.streams);
            relayed.state.apply_delta(&relayed.delta).unwrap();
            let grid = relayed.state.buffers_mut()[&relayed.pane]
                .terminal_grid
                .grid();
            assert_eq!(
                grid.protocol_state().mouse_mode(),
                bmux_terminal_grid::MouseProtocolMode::None,
                "a click selects the pane"
            );
            Some(bmux_terminal_grid::visible_text(grid, 0, grid.height()))
        };
        let text = show(&mut relayed, 0).unwrap();
        assert!(text.contains("node-b is unreachable"), "{text}");
        assert!(text.contains("may still be running"), "{text}");
        assert!(text.contains("no [2Janswer"), "{text}");
        assert!(!text.contains("before"), "{text}");
        assert!(!text.contains("refused"), "{text}");
        assert!(show(&mut relayed, 0).is_none(), "nothing new to show");
        let text = show(&mut relayed, 2).unwrap();
        assert!(text.contains("Input refused: 2"), "{text}");

        // The worker is followed again over a new connection, which starts with a whole screen.
        relayed.worker.observer = bmux_terminal_grid::ReplicaCursor::default();
        relayed.worker.grid.process(b" and after");
        relayed.push(false);
        assert!(relayed.deliver().reset);
        relayed.assert_level();
    }

    /// A new generation replaces the stream with the new execution's screen, which then relays.
    #[test]
    fn a_new_generation_replaces_the_relayed_stream() {
        let mut relayed = Relayed::hydrate(WorkerPane::new(30, 20), 7);
        relayed.worker.grid.process(b"old");
        relayed.push(false);
        relayed.deliver();

        let mut restarted = WorkerPane::new(30, 20);
        restarted.grid.process(b"restarted");
        let mut next = Relayed::hydrate(restarted, 8);
        let rebuilt = next.snapshot(8, 12);
        let delta = cluster_reconciliation_delta(
            relayed.delta.view_revision,
            AttachViewRevision(relayed.delta.view_revision.0 + 1),
            AttachDeltaSequence(relayed.delta.sequence.0 + 1),
            12,
            &relayed.streams,
            &rebuilt,
        );
        relayed.state.apply_delta(&delta).unwrap();
        adopt_snapshot_replicas(&mut next.replicas, &rebuilt);
        // The renderer now follows the new generation's replica.
        next.state = relayed.state;
        next.streams.clone_from(&delta.resume.streams);
        next.delta = delta;
        assert_eq!(next.state.resume_state().streams[0].generation, 8);
        next.assert_level();
        next.worker.grid.process(b"\r\nmore");
        next.push(false);
        assert!(!next.deliver().reset);
        next.assert_level();
    }

    #[test]
    fn a_new_replica_takes_only_a_reset_frame() {
        let mut worker = WorkerPane::new(20, 4);
        worker.push();
        worker.grid.process(b"later");
        let mut replica = StreamReplica::new(1).unwrap();
        assert!(!replica.hydrated());
        assert!(replica.apply_upstream(&worker.push(), false).is_err());
        assert!(!replica.hydrated());
        worker.observer = bmux_terminal_grid::ReplicaCursor::default();
        replica.apply_upstream(&worker.push(), false).unwrap();
        assert!(replica.hydrated());
    }

    fn authority(execution: u128, generation: u64) -> WorkerAuthority {
        WorkerAuthority {
            cluster_id: "cluster".to_string(),
            workspace_id: bmux_cluster_plugin_api::cluster_types::WorkspaceId {
                value: switchy_uuid::Uuid::from_u128(1),
            },
            pane_id: bmux_cluster_plugin_api::cluster_types::LogicalPaneId {
                value: switchy_uuid::Uuid::from_u128(execution + 100),
            },
            execution_id: bmux_cluster_plugin_api::cluster_types::ExecutionId {
                value: switchy_uuid::Uuid::from_u128(execution),
            },
            generation,
            control_term: 1,
            lease_sequence: 1,
            operation_class: bmux_cluster_plugin_api::cluster_types::WorkerOperationClass::Observe,
            principal_id: "principal:test".to_string(),
            issuer_node_id: "ingress".to_string(),
            audience_node_id: "worker".to_string(),
            lease_id: switchy_uuid::Uuid::from_u128(execution + 200),
            lease_issued_at_unix_ms: 0,
            lease_duration_ms: 5_000,
            lease_signature: Vec::new(),
        }
    }

    fn route(execution: u128, generation: u64, endpoint: &str) -> WorkerRoute {
        WorkerRoute {
            execution_id: bmux_cluster_plugin_api::cluster_types::ExecutionId {
                value: switchy_uuid::Uuid::from_u128(execution),
            },
            generation,
            node_id: "worker".to_string(),
            endpoint: endpoint.to_string(),
            authority: authority(execution, generation),
        }
    }

    fn followed(execution: u128, generation: u64) -> Followed {
        Followed {
            stream_id: execution_stream(execution),
            execution: ExecutionRef {
                execution_id: bmux_cluster_plugin_api::cluster_types::ExecutionId {
                    value: switchy_uuid::Uuid::from_u128(execution),
                },
                generation,
            },
        }
    }

    #[test]
    fn worker_routes_are_to_one_worker_and_fenced_to_requested_generations() {
        let panes = [followed(1, 4), followed(2, 9)];
        let (endpoint, targets) =
            route_plan("worker", &panes, vec![route(1, 4, "a"), route(2, 9, "a")]).unwrap();
        assert_eq!(endpoint, "a");
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[1].stream_id, execution_stream(2));
        assert_eq!(targets[1].authority, authority(2, 9));

        let fenced = |routes: Vec<WorkerRoute>| route_plan("worker", &panes, routes).is_err();
        assert!(fenced(vec![route(1, 4, "a")]), "missing");
        assert!(
            fenced(vec![route(1, 4, "a"), route(2, 8, "a")]),
            "stale generation"
        );
        let mut mismatched = route(2, 9, "a");
        mismatched.authority = authority(2, 8);
        assert!(
            fenced(vec![route(1, 4, "a"), mismatched]),
            "lease for another generation"
        );
        assert!(
            fenced(vec![route(1, 4, "a"), route(1, 4, "a")]),
            "duplicate"
        );
        assert!(
            fenced(vec![route(1, 4, "a"), route(7, 9, "a")]),
            "unrequested"
        );
        assert!(
            fenced(vec![route(1, 4, "a"), route(2, 9, "b")]),
            "another endpoint"
        );
        let mut elsewhere = route(2, 9, "a");
        elsewhere.node_id = "other".to_string();
        assert!(fenced(vec![route(1, 4, "a"), elsewhere]), "another worker");
    }

    #[test]
    fn observed_panes_must_be_exactly_the_requested_executions() {
        let panes = [followed(1, 4), followed(2, 9)];
        let (_, targets) =
            route_plan("worker", &panes, vec![route(1, 4, "a"), route(2, 9, "a")]).unwrap();
        let targets = targets.as_slice();
        let observed = |execution: u128, generation: u64, pane: u128| ObservedExecution {
            execution_id: bmux_cluster_plugin_api::cluster_types::ExecutionId {
                value: switchy_uuid::Uuid::from_u128(execution),
            },
            generation,
            session_id: switchy_uuid::Uuid::from_u128(50),
            pane_id: switchy_uuid::Uuid::from_u128(pane),
        };
        let panes = observed_panes(targets, vec![observed(2, 9, 20), observed(1, 4, 10)]).unwrap();
        assert_eq!(
            panes,
            BTreeMap::from([
                (switchy_uuid::Uuid::from_u128(10), execution_stream(1)),
                (switchy_uuid::Uuid::from_u128(20), execution_stream(2)),
            ])
        );
        assert!(observed_panes(targets, vec![observed(1, 4, 10)]).is_err());
        assert!(observed_panes(targets, vec![observed(1, 4, 10), observed(2, 8, 20)]).is_err());
        assert!(observed_panes(targets, vec![observed(1, 4, 10), observed(1, 4, 20)]).is_err());
        assert!(observed_panes(targets, vec![observed(1, 4, 10), observed(2, 9, 10)]).is_err());
    }

    #[test]
    fn cluster_resume_uses_attach_revision_while_fencing_control_revision() {
        let stream = AttachStreamSnapshot {
            cursor: AttachStreamCursor {
                stream_id: AttachStreamId::new("execution:test").unwrap(),
                surface_id: switchy_uuid::Uuid::from_u128(1),
                generation: 2,
                offset: 8,
            },
            sync_update_active: false,
            frame: b"state".to_vec(),
        };
        let scene = bmux_attach_layout_protocol::AttachScene {
            session_id: switchy_uuid::Uuid::from_u128(9),
            focus: bmux_attach_layout_protocol::AttachFocusTarget::None,
            surfaces: vec![bmux_attach_layout_protocol::AttachSurface {
                id: switchy_uuid::Uuid::from_u128(1),
                kind: bmux_attach_layout_protocol::AttachSurfaceKind::Pane,
                layer: bmux_attach_layout_protocol::AttachLayer::Pane,
                z: 0,
                rect: bmux_attach_layout_protocol::AttachRect {
                    x: 0,
                    y: 0,
                    w: 1,
                    h: 1,
                },
                content_rect: bmux_attach_layout_protocol::AttachRect {
                    x: 0,
                    y: 0,
                    w: 1,
                    h: 1,
                },
                interactive_regions: Vec::new(),
                opaque: true,
                visible: true,
                accepts_input: false,
                cursor_owner: false,
                pane_id: Some(switchy_uuid::Uuid::from_u128(1)),
            }],
        };
        let built = AttachProviderSnapshot {
            view_revision: AttachViewRevision(90),
            event_sequence: AttachDeltaSequence(0),
            scene,
            streams: vec![stream.clone()],
            resume: AttachResumeState::default(),
        };
        let resume = AttachResumeState {
            view_revision: AttachViewRevision(7),
            event_sequence: AttachDeltaSequence(12),
            streams: vec![stream.cursor],
            provider_token: 90_u64.to_be_bytes().to_vec(),
        };
        // The control revision moved on, or an execution was replaced: a fresh snapshot.
        assert_eq!(
            initial_snapshot_for_resume(built.clone(), 91, Some(resume.clone())),
            built
        );
        let mut other_generation = resume.clone();
        other_generation.streams[0].generation = 3;
        assert_eq!(
            initial_snapshot_for_resume(built.clone(), 90, Some(other_generation)),
            built
        );
        // Offsets are this session's replica epochs: a resumed view takes the snapshot's.
        let mut earlier_offset = resume.clone();
        earlier_offset.streams[0].offset = 2;
        let resumed = initial_snapshot_for_resume(built, 90, Some(earlier_offset));
        assert_eq!(resumed.view_revision, AttachViewRevision(7));
        assert_eq!(resumed.event_sequence, AttachDeltaSequence(12));
        assert_eq!(resumed.resume, resume);
    }

    #[test]
    fn an_ingress_is_accepted_by_its_clusters_id_or_name_only() {
        let mut identity = bmux_cluster_plugin_api::cluster_types::ClusterIdentity {
            cluster_id: Some("id-1".to_string()),
            cluster_name: Some("home".to_string()),
            node_id: "node".to_string(),
            public_key: "key".to_string(),
            capabilities: None,
            protocol: bmux_cluster_plugin_api::cluster_types::ClusterProtocolOffer {
                wire_epoch: 1,
                peer_revision_min: 1,
                peer_revision_max: 1,
                schema_version_min: 1,
                schema_version_max: 1,
                plugin_version: String::new(),
                features: Vec::new(),
            },
        };
        assert!(require_cluster(&identity, "id-1").is_ok());
        assert!(require_cluster(&identity, "home").is_ok());
        assert!(matches!(
            require_cluster(&identity, "other"),
            Err(OpenFailure::Ended(_))
        ));
        identity.cluster_id = None;
        assert!(matches!(
            require_cluster(&identity, "home"),
            Err(OpenFailure::Ended(_))
        ));
    }

    #[test]
    fn a_resume_opens_the_tab_it_showed_while_that_has_a_pane_of_it() {
        use bmux_cluster_plugin_api::cluster_types::{
            ControlReadConsistency, ControlStateView, LogicalTabId, LogicalTabRecord,
            PaneAvailability,
        };
        let id = switchy_uuid::Uuid::from_u128;
        let layout = layout_with(
            vec![
                (id(11), PaneAvailability::Pending, None, None),
                (id(12), PaneAvailability::Pending, None, None),
            ],
            5,
        );
        let workspace = layout.workspace_id;
        let mut panes = layout.panes;
        panes[1].tab_id = LogicalTabId { value: id(3) };
        // Tab 1 has no pane, tab 2 has pane 11, tab 3 has pane 12.
        let tabs = [1, 2, 3].map(|tab| LogicalTabRecord {
            tab_id: LogicalTabId { value: id(tab) },
            workspace_id: workspace.clone(),
            name: None,
            layout_schema_version: 1,
            layout: Vec::new(),
            revision: 1,
        });
        let mut view = ControlStateView {
            schema_version: 1,
            cluster_id: "cluster".to_string(),
            revision: 5,
            membership_epoch: None,
            members: Vec::new(),
            workspaces: Vec::new(),
            tabs: tabs.to_vec(),
            panes,
            pending_workflows: Vec::new(),
            consistency: ControlReadConsistency::Linearizable,
        };
        let resume = AttachResumeState {
            streams: vec![AttachStreamCursor {
                stream_id: AttachStreamId::new("execution:test").unwrap(),
                surface_id: id(12),
                generation: 1,
                offset: 0,
            }],
            ..AttachResumeState::default()
        };
        let opened = |view: &ControlStateView, resume| {
            opened_tab(view, &workspace, resume).map(|tab| tab.value)
        };
        assert_eq!(opened(&view, Some(&resume)), Some(id(3)));
        assert_eq!(opened(&view, None), Some(id(2)), "the first with a pane");
        view.panes.pop();
        assert_eq!(
            opened(&view, Some(&resume)),
            Some(id(2)),
            "its pane is gone"
        );
        view.panes.clear();
        assert_eq!(opened(&view, Some(&resume)), None);
    }

    #[test]
    fn only_failures_that_can_pass_leave_an_open_to_be_tried_again() {
        use bmux_ipc::ErrorCode;
        let server = |code, message: &str| {
            OpenFailure::from(ClientError::ServerError {
                code,
                message: message.to_string(),
            })
        };
        for ended in [
            server(ErrorCode::PermissionDenied, "not allowed"),
            server(ErrorCode::ServiceIncompatible, "other contract"),
            server(ErrorCode::NotFound, "no provider for service cluster-query"),
            ClientError::Protocol("undecodable".to_string()).into(),
        ] {
            assert!(matches!(ended, OpenFailure::Ended(_)), "{ended:?}");
        }
        for retried in [
            server(ErrorCode::Unavailable, "still starting"),
            server(ErrorCode::Internal, "storage busy"),
            ClientError::Timeout(std::time::Duration::from_secs(1)).into(),
            provider_reason("no quorum".to_string()).into(),
        ] {
            assert!(matches!(retried, OpenFailure::Retry(_)), "{retried:?}");
        }
    }

    #[test]
    fn reconciliation_delta_atomically_replaces_scene_and_stream_generations() {
        let old_stream = AttachStreamCursor {
            stream_id: AttachStreamId::new("execution:old").unwrap(),
            surface_id: switchy_uuid::Uuid::from_u128(1),
            generation: 4,
            offset: 20,
        };
        let new_stream = AttachStreamSnapshot {
            cursor: AttachStreamCursor {
                stream_id: AttachStreamId::new("execution:new").unwrap(),
                surface_id: switchy_uuid::Uuid::from_u128(1),
                generation: 5,
                offset: 3,
            },
            sync_update_active: false,
            frame: b"new".to_vec(),
        };
        let scene = bmux_attach_layout_protocol::AttachScene {
            session_id: switchy_uuid::Uuid::from_u128(2),
            focus: bmux_attach_layout_protocol::AttachFocusTarget::Pane {
                pane_id: switchy_uuid::Uuid::from_u128(1),
            },
            surfaces: vec![bmux_attach_layout_protocol::AttachSurface {
                id: switchy_uuid::Uuid::from_u128(1),
                kind: bmux_attach_layout_protocol::AttachSurfaceKind::Pane,
                layer: bmux_attach_layout_protocol::AttachLayer::Pane,
                z: 0,
                rect: bmux_attach_layout_protocol::AttachRect {
                    x: 0,
                    y: 0,
                    w: 80,
                    h: 24,
                },
                content_rect: bmux_attach_layout_protocol::AttachRect {
                    x: 0,
                    y: 0,
                    w: 80,
                    h: 24,
                },
                interactive_regions: Vec::new(),
                opaque: true,
                visible: true,
                accepts_input: true,
                cursor_owner: true,
                pane_id: Some(switchy_uuid::Uuid::from_u128(1)),
            }],
        };
        let snapshot = AttachProviderSnapshot {
            view_revision: AttachViewRevision(90),
            event_sequence: AttachDeltaSequence(0),
            scene: scene.clone(),
            streams: vec![new_stream.clone()],
            resume: AttachResumeState::default(),
        };
        let delta = cluster_reconciliation_delta(
            AttachViewRevision(7),
            AttachViewRevision(8),
            AttachDeltaSequence(12),
            90,
            std::slice::from_ref(&old_stream),
            &snapshot,
        );

        assert_eq!(delta.base_view_revision, AttachViewRevision(7));
        assert_eq!(delta.view_revision, AttachViewRevision(8));
        assert_eq!(delta.sequence, AttachDeltaSequence(12));
        assert_eq!(
            delta.changes,
            vec![
                bmux_client::AttachProviderChange::StreamRemoved {
                    stream_id: old_stream.stream_id.clone(),
                },
                bmux_client::AttachProviderChange::Scene(scene.clone()),
                super::stream_reset_change(&new_stream),
            ]
        );
        assert_eq!(delta.resume.streams, vec![new_stream.cursor]);
        assert_eq!(delta.resume.provider_token, 90_u64.to_be_bytes());

        let initial = AttachProviderSnapshot {
            view_revision: AttachViewRevision(7),
            event_sequence: AttachDeltaSequence(11),
            scene,
            streams: vec![AttachStreamSnapshot {
                cursor: old_stream.clone(),
                sync_update_active: false,
                frame: Vec::new(),
            }],
            resume: AttachResumeState {
                view_revision: AttachViewRevision(7),
                event_sequence: AttachDeltaSequence(11),
                streams: vec![old_stream],
                provider_token: 80_u64.to_be_bytes().to_vec(),
            },
        };
        let mut validator = bmux_client::AttachContinuityValidator::default();
        validator.apply_snapshot(&initial).unwrap();
        validator.apply_delta(&delta).unwrap();
        assert_eq!(validator.resume_state(), delta.resume);
    }

    #[test]
    fn logical_snapshot_rejects_duplicate_execution_streams() {
        let assignment = bmux_cluster_plugin_api::cluster_types::ExecutionAssignment {
            node_id: "node-a".to_string(),
            generation: 1,
            execution_id: bmux_cluster_plugin_api::cluster_types::ExecutionId {
                value: switchy_uuid::Uuid::from_u128(20),
            },
        };
        let pane = |id: u128| bmux_cluster_plugin_api::cluster_types::LogicalPaneRecord {
            pane_id: bmux_cluster_plugin_api::cluster_types::LogicalPaneId {
                value: switchy_uuid::Uuid::from_u128(id),
            },
            workspace_id: bmux_cluster_plugin_api::cluster_types::WorkspaceId {
                value: switchy_uuid::Uuid::from_u128(1),
            },
            tab_id: bmux_cluster_plugin_api::cluster_types::LogicalTabId {
                value: switchy_uuid::Uuid::from_u128(2),
            },
            name: None,
            restart_policy: bmux_cluster_plugin_api::cluster_types::PaneRestartPolicy::Manual,
            placement: bmux_cluster_plugin_api::cluster_types::PlacementIntent {
                explicit_node_id: None,
                required_labels: Vec::new(),
                preferred_labels: Vec::new(),
            },
            availability: bmux_cluster_plugin_api::cluster_types::PaneAvailability::Ready,
            availability_reason: None,
            execution: Some(assignment.clone()),
            revision: 1,
        };
        let layout = bmux_cluster_plugin_api::cluster_types::AttachLayout {
            workspace_id: bmux_cluster_plugin_api::cluster_types::WorkspaceId {
                value: switchy_uuid::Uuid::from_u128(1),
            },
            tab_id: bmux_cluster_plugin_api::cluster_types::LogicalTabId {
                value: switchy_uuid::Uuid::from_u128(2),
            },
            control_revision: 1,
            panes: vec![pane(3), pane(4)],
            rects: Vec::new(),
        };
        assert!(validate_unique_snapshot_streams(&layout).is_err());
    }

    #[test]
    fn cluster_key_encoding_tracks_application_cursor_mode() {
        let stroke = bmux_keyboard::KeyStroke {
            key: bmux_keyboard::KeyCode::Up,
            modifiers: bmux_keyboard::Modifiers::NONE,
        };
        assert_eq!(
            encode_cluster_key(
                &stroke,
                bmux_keyboard::KeyEventKind::Press,
                false,
                bmux_terminal_grid::ProtocolState::default(),
                0
            )
            .unwrap(),
            b"\x1b[A"
        );
        assert_eq!(
            encode_cluster_key(
                &stroke,
                bmux_keyboard::KeyEventKind::Press,
                false,
                bmux_terminal_grid::ProtocolState {
                    application_cursor: true,
                    ..bmux_terminal_grid::ProtocolState::default()
                },
                0
            )
            .unwrap(),
            b"\x1bOA"
        );
    }

    /// A worker's program that pushed kitty keyboard flags gets releases; one that did not
    /// never does (a release cannot be encoded for it).
    #[test]
    fn cluster_key_encoding_follows_kitty_keyboard_flags() {
        let stroke = bmux_keyboard::KeyStroke::simple(bmux_keyboard::KeyCode::Char('w'));
        let encode = |kind, flags| {
            encode_cluster_key(
                &stroke,
                kind,
                false,
                bmux_terminal_grid::ProtocolState::default(),
                flags,
            )
        };
        assert_eq!(encode(bmux_keyboard::KeyEventKind::Press, 3).unwrap(), b"w");
        assert_eq!(
            encode(bmux_keyboard::KeyEventKind::Release, 3).unwrap(),
            b"\x1b[119;1:3u"
        );
        assert!(encode(bmux_keyboard::KeyEventKind::Release, 0).is_err());
    }

    #[test]
    fn cluster_paste_encoding_tracks_bracketed_paste_mode() {
        let plain = encode_cluster_paste(
            b"input".to_vec(),
            bmux_terminal_grid::ProtocolState::default(),
        );
        assert_eq!(plain, b"input");
        let bracketed = encode_cluster_paste(
            b"input".to_vec(),
            bmux_terminal_grid::ProtocolState {
                bracketed_paste: true,
                ..bmux_terminal_grid::ProtocolState::default()
            },
        );
        assert_eq!(bracketed, b"\x1b[200~input\x1b[201~");
    }

    #[test]
    fn cluster_mouse_encoding_tracks_terminal_protocol_modes() {
        let mouse = bmux_client::AttachMouseInput {
            x: 4,
            y: 2,
            button: bmux_client::AttachMouseButton::Left,
            phase: bmux_client::AttachMousePhase::Press,
            modifiers: 0,
        };
        assert!(encode_cluster_mouse(mouse, bmux_terminal_grid::ProtocolState::default()).is_err());
        let encoded = encode_cluster_mouse(
            mouse,
            bmux_terminal_grid::ProtocolState {
                mouse_x10: true,
                mouse_sgr: true,
                ..bmux_terminal_grid::ProtocolState::default()
            },
        )
        .unwrap();
        assert_eq!(encoded, b"\x1b[<0;5;3M");
    }

    #[test]
    fn cluster_provider_registers_with_generic_registry() {
        let registry = bmux_client::AttachProviderRegistry::new();
        let provider = std::sync::Arc::new(ClusterAttachProvider);
        assert_eq!(provider.id(), CLUSTER_PROVIDER_ID);
        assert!(provider.supports(&AttachTarget::parse("cluster://prod/main")));
        assert!(!provider.supports(&AttachTarget::parse("local://main")));
        let registry = std::sync::Arc::new(registry);
        let registration = registry.register(provider).unwrap();
        assert_eq!(
            registry
                .resolve(&AttachTarget::parse("cluster://prod/main"))
                .unwrap()
                .id(),
            CLUSTER_PROVIDER_ID
        );
        drop(registration);
        assert!(matches!(
            registry.resolve(&AttachTarget::parse("cluster://prod/main")),
            Err(bmux_client::AttachProviderResolutionError::NoProvider { .. })
        ));
    }

    #[test]
    fn cluster_provider_claims_and_validates_cluster_uris() {
        let provider = ClusterAttachProvider;
        assert!(provider.requires_fallback_client());
        assert!(provider.supports(&AttachTarget::parse("cluster://prod/workspace")));
        assert!(!provider.supports(&AttachTarget::parse("local://workspace")));
        let resolved = provider
            .resolve(&AttachTarget::parse("cluster://prod/workspace"))
            .unwrap();
        let target = resolved
            .as_any()
            .downcast_ref::<ClusterAttachTarget>()
            .unwrap();
        assert_eq!(target.cluster, "prod");
        assert_eq!(target.workspace, "workspace");
        assert!(
            provider
                .resolve(&AttachTarget::parse("cluster://prod"))
                .is_err()
        );
        assert!(
            provider
                .resolve(&AttachTarget::parse("cluster:///workspace"))
                .is_err()
        );
    }

    #[test]
    fn cluster_stream_identity_round_trips_execution_uuid() {
        let id = switchy_uuid::Uuid::from_u128(42);
        let stream = AttachStreamId::new(format!("execution:{id}")).unwrap();
        assert_eq!(stream_execution_id(&stream).unwrap().value, id);
        assert!(stream_execution_id(&AttachStreamId::new("other:42").unwrap()).is_err());
    }
}
