//! Pane-runtime plugin snapshot participant.
//!
//! Panes, layouts, floating surfaces and per-pane resurrection fields
//! belong to this plugin. The snapshot-orchestration plugin saves and
//! restores every participant contributed to its participant point; this
//! module creates the pane-runtime participant, which the plugin serves
//! there, so that state is persisted alongside the other plugin-owned
//! slices.

use bmux_attach_layout_protocol::{PaneLaunchCommand, PaneSplitDirection};
use bmux_plugin_sdk::author;
use bmux_plugin_sdk::{
    PluginEventKind, StatefulPluginError, StatefulPluginResult, StatefulPluginSnapshot,
};
use bmux_session_models::SessionId;
use bmux_snapshot_plugin_api::extension_points::participant_v1 as participant;
use bmux_snapshot_plugin_api::snapshot_participant_types_v1::ParticipantSnapshot;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use switchy_log::warn;
use switchy_uuid::Uuid;

use crate::padding::PanePaddingSpec;
use bmux_pane_runtime_state::{
    AttachViewport, FloatingGeometry, FloatingPaneLayer, FloatingPaneScope, FloatingSurfaceRuntime,
    LayoutRect, PaneCommandSource, PaneLaunchSpec, PaneLayoutNode, PaneResurrectionSnapshot,
    PaneRuntimeMeta, RestoreRuntimeRequest,
};

/// Stable id for the pane-runtime plugin snapshot surface.
pub(crate) const PANE_RUNTIME_PLUGIN_SNAPSHOT_ID: PluginEventKind =
    PluginEventKind::from_static("bmux.pane_runtime/pane-runtime");

/// Current schema version for pane-runtime snapshots. Bump on any
/// breaking change to [`PaneRuntimeSnapshotV1`] or its descendants.
const PANE_RUNTIME_PLUGIN_SNAPSHOT_VERSION: u32 = 3;

/// Combined pane-runtime snapshot — one entry per session.
///
/// The session identity itself is owned by the sessions plugin; this
/// schema tracks only the plugin-owned runtime overlay (PTY panes,
/// layout tree, floating surfaces, focused pane).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PaneRuntimeSnapshotV1 {
    /// Restore is exact-owner only. Legacy/foreign payloads remain available for
    /// explicit recovery but never authorize managed process replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_target_identity: Option<String>,
    /// Per-session pane-runtime record.
    pub sessions: Vec<PaneRuntimeSessionSnapshotV1>,
}

/// A single session's pane-runtime overlay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneRuntimeSessionSnapshotV1 {
    /// Backing session id (owned by sessions-plugin).
    pub session_id: Uuid,
    /// Flat list of panes.
    pub panes: Vec<PaneRuntimeSnapshotV1Pane>,
    /// Currently-focused pane, if any.
    #[serde(default)]
    pub focused_pane_id: Option<Uuid>,
    /// Pane zoomed to fill the viewport, if any. Additive/optional so
    /// snapshots written before zoom persistence restore as unzoomed.
    #[serde(default)]
    pub zoomed_pane_id: Option<Uuid>,
    /// Layout tree. `None` indicates the session has been created but
    /// no layout is persisted yet.
    #[serde(default)]
    pub layout_root: Option<PaneRuntimeSnapshotV1Layout>,
    /// Last attached viewport, used to restore PTYs at their layout-derived size
    /// before resurrected full-screen commands start drawing.
    #[serde(default)]
    pub attach_viewport: Option<AttachViewport>,
    /// Floating surfaces anchored to panes in this session.
    #[serde(default)]
    pub floating_surfaces: Vec<PaneRuntimeSnapshotV1FloatingSurface>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionResumePolicy {
    #[default]
    Resumable,
    Nonresumable,
}

/// Per-pane record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneRuntimeSnapshotV1Pane {
    #[serde(default)]
    pub resume_policy: ExecutionResumePolicy,
    #[serde(default)]
    pub execution_token: Option<String>,
    pub id: Uuid,
    #[serde(default)]
    pub name: Option<String>,
    pub shell: String,
    #[serde(default)]
    pub launch_command: Option<PaneLaunchCommand>,
    #[serde(default)]
    pub process_group_id: Option<i32>,
    #[serde(default)]
    pub active_command: Option<String>,
    #[serde(default)]
    pub active_command_source: Option<PaneCommandSource>,
    #[serde(default)]
    pub last_known_cwd: Option<String>,
    #[serde(default)]
    pub padding_override: Option<PanePaddingSpec>,
}

/// Pane-layout tree node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PaneRuntimeSnapshotV1Layout {
    Leaf {
        pane_id: Uuid,
    },
    Split {
        direction: PaneRuntimeSnapshotV1SplitDirection,
        ratio: f32,
        first: Box<Self>,
        second: Box<Self>,
    },
}

/// Split direction for layout nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneRuntimeSnapshotV1SplitDirection {
    Vertical,
    Horizontal,
}

/// Floating-surface record anchored to a pane in its session.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneRuntimeSnapshotV1FloatingSurface {
    pub id: Uuid,
    pub pane_id: Uuid,
    #[serde(default)]
    pub anchor_pane_id: Option<Uuid>,
    #[serde(default)]
    pub context_id: Option<Uuid>,
    #[serde(default)]
    pub client_id: Option<Uuid>,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    /// The geometry it was asked to have; without one (older snapshots) it is
    /// asked to be where it was.
    #[serde(default)]
    pub geometry: Option<FloatingGeometry>,
    pub z: i32,
    #[serde(default)]
    pub scope: FloatingPaneScope,
    #[serde(default)]
    pub layer: FloatingPaneLayer,
    pub visible: bool,
    pub opaque: bool,
    pub accepts_input: bool,
    pub cursor_owner: bool,
}

fn layout_to_snapshot(node: &PaneLayoutNode) -> PaneRuntimeSnapshotV1Layout {
    match node {
        PaneLayoutNode::Leaf { pane_id } => PaneRuntimeSnapshotV1Layout::Leaf { pane_id: *pane_id },
        PaneLayoutNode::Split {
            direction,
            ratio,
            first,
            second,
        } => PaneRuntimeSnapshotV1Layout::Split {
            direction: match direction {
                PaneSplitDirection::Vertical => PaneRuntimeSnapshotV1SplitDirection::Vertical,
                PaneSplitDirection::Horizontal => PaneRuntimeSnapshotV1SplitDirection::Horizontal,
            },
            ratio: *ratio,
            first: Box::new(layout_to_snapshot(first)),
            second: Box::new(layout_to_snapshot(second)),
        },
    }
}

fn layout_from_snapshot(node: &PaneRuntimeSnapshotV1Layout) -> PaneLayoutNode {
    match node {
        PaneRuntimeSnapshotV1Layout::Leaf { pane_id } => PaneLayoutNode::Leaf { pane_id: *pane_id },
        PaneRuntimeSnapshotV1Layout::Split {
            direction,
            ratio,
            first,
            second,
        } => PaneLayoutNode::Split {
            direction: match direction {
                PaneRuntimeSnapshotV1SplitDirection::Vertical => PaneSplitDirection::Vertical,
                PaneRuntimeSnapshotV1SplitDirection::Horizontal => PaneSplitDirection::Horizontal,
            },
            ratio: *ratio,
            first: Box::new(layout_from_snapshot(first)),
            second: Box::new(layout_from_snapshot(second)),
        },
    }
}

/// A report of saved pane-state changes to the snapshot plugin through
/// `services`; without a snapshot plugin the report fails and nothing is
/// saved.
pub(crate) fn changes_report(
    services: bmux_plugin_sdk::PluginHostServices,
) -> bmux_plugin::coalesced_report::CoalescedReport {
    bmux_snapshot_runtime::changes_report!("pane-runtime-snapshot-changes", services)
}

/// As [`changes_report`], of panes that were closed and commands that ended: saved
/// without delay.
pub(crate) fn removals_report(
    services: bmux_plugin_sdk::PluginHostServices,
) -> bmux_plugin::coalesced_report::CoalescedReport {
    bmux_snapshot_runtime::removals_report!("pane-runtime-snapshot-removals", services)
}

/// The pane runtime's snapshot participant, served from the activation's
/// host (it exists once a backend activation built the runtime). Each call
/// reads the session records it needs from their owner, then does its
/// synchronous work on the host's blocking pool.
impl participant::Behavior for crate::PaneRuntimePlugin {
    fn restore_dependencies(
        &self,
        _cx: &author::Call,
        participant_id: String,
    ) -> impl std::future::Future<Output = author::Result<Vec<String>>> + Send {
        std::future::ready(
            self.snapshot_participant(&participant_id)
                .map(|_| vec![SESSIONS_PARTICIPANT.to_owned()]),
        )
    }

    async fn snapshot(
        &self,
        _cx: &author::Call,
        participant_id: String,
    ) -> author::Result<ParticipantSnapshot> {
        let host = self.snapshot_participant(&participant_id)?;
        let mut tries = SETTLED_TRIES;
        let payload = loop {
            let moved = host.panes_moved();
            let recorded = host.session_records().list().await.map_err(failed)?;
            let reader = host.clone();
            let payload = author::blocking("pane-runtime-snapshot", move || {
                let payload = build_pane_runtime_payload(&reader, &recorded)?;
                Ok::<_, bmux_error::Error>(serde_json::to_vec(&payload)?)
            })
            .await?
            .map_err(failed)?;
            if host.panes_moved() == moved {
                break payload;
            }
            tries -= 1;
            if tries == 0 {
                return Err(failed("panes kept moving between sessions"));
            }
        };
        Ok(ParticipantSnapshot {
            participant_id,
            schema_version: PANE_RUNTIME_PLUGIN_SNAPSHOT_VERSION,
            payload,
        })
    }

    async fn validate(
        &self,
        _cx: &author::Call,
        snapshot: ParticipantSnapshot,
    ) -> author::Result<()> {
        let host = self.snapshot_participant(&snapshot.participant_id)?;
        let recorded = host.session_records().list().await.map_err(failed)?;
        if let Ok(mut ran) = self.ran_at_validate.lock() {
            *ran = running(&host, &recorded);
        }
        author::blocking("pane-runtime-snapshot", move || {
            let (payload, mut bad) = decode_missing(&host, &snapshot)?;
            validate_payload_restore(&host, &payload).map_err(failed)?;
            bad.extend(
                restorable(&payload)
                    .0
                    .sessions
                    .iter()
                    .filter_map(|entry| Some(BadSession::of(entry, &check_session(entry).err()?))),
            );
            if bad.is_empty() {
                Ok(())
            } else {
                Err(failed(describe(&bad)))
            }
        })
        .await?
    }

    async fn restore(
        &self,
        _cx: &author::Call,
        snapshot: ParticipantSnapshot,
    ) -> author::Result<()> {
        let host = self.snapshot_participant(&snapshot.participant_id)?;
        let ran = self
            .ran_at_validate
            .lock()
            .map_or_default(|mut ran| std::mem::take(&mut *ran));
        restore_missing(&host, &snapshot, ran).await
    }

    async fn quiesce(&self, _cx: &author::Call, participant_id: String) -> author::Result<()> {
        let host = self.snapshot_participant(&participant_id)?;
        host.look_at_panes().await;
        host.freeze_for_final_snapshot().await.map_err(failed)
    }
}

/// The sessions of `recorded` that run or start now.
fn running(host: &crate::runtime::PaneRuntimeHost, recorded: &[SessionId]) -> BTreeSet<SessionId> {
    recorded
        .iter()
        .copied()
        .filter(|session| host.session_runs_or_starts(*session))
        .collect()
}

/// What became of the saved sessions that did not run.
#[derive(Default)]
struct Restored {
    /// Their programs were started.
    started: Vec<SessionId>,
    /// They ended with the server that ran them.
    ended: Vec<SessionId>,
    /// They cannot be restored.
    bad: Vec<BadSession>,
    /// One that was started has a floating pane that every session shows.
    shown_everywhere: bool,
}

/// Start what `snapshot` has of the sessions that do not run. Those of `ran`
/// ran when the restore began: one of them that is missing by now was closed.
async fn restore_missing(
    host: &crate::runtime::PaneRuntimeHost,
    snapshot: &ParticipantSnapshot,
    mut ran: BTreeSet<SessionId>,
) -> author::Result<()> {
    let recorded = host.session_records().list().await.map_err(failed)?;
    ran.extend(running(host, &recorded));
    let restored = match decode_missing(host, snapshot) {
        Ok((mut payload, unreadable)) => {
            // The sessions step may have added the record of a closed one again.
            payload
                .sessions
                .retain(|entry| !ran.contains(&SessionId(entry.session_id)));
            start_unmatched_as_shells(host, &mut payload).await;
            let (host, owned) = (
                host.clone(),
                recorded.iter().copied().collect::<BTreeSet<_>>(),
            );
            author::blocking("pane-runtime-snapshot", move || {
                start_missing(&host, &payload, unreadable, &owned)
            })
            .await?
            .map_err(failed)
        }
        Err(error) => Err(error),
    };
    settle(host, recorded, ran, restored).await
}

/// Panes whose saved state and resurrection record are of different invocations start as
/// ordinary shells: the server was killed between saving the two, so nobody knows whether the
/// saved command had ended. Running it again could do harm.
async fn start_unmatched_as_shells(
    host: &crate::runtime::PaneRuntimeHost,
    payload: &mut PaneRuntimeSnapshotV1,
) {
    let panes = payload
        .sessions
        .iter_mut()
        .flat_map(|session| &mut session.panes);
    for pane in panes {
        let launched = pane.launch_command.is_some();
        if pane.resume_policy == ExecutionResumePolicy::Nonresumable
            || !(launched || pane.active_command.is_some())
            || !crate::runtime::has_resurrection_record(launched, &pane.shell)
        {
            continue;
        }
        let expected = pane.execution_token.clone();
        match crate::application_resurrection::set_aside(host, pane.id.to_string(), expected).await
        {
            Ok(true) => {
                if let Some(command) = start_as_shell(pane) {
                    warn!(pane_id = %pane.id, "saved command not run again: its record is another invocation's");
                    host.will_not_run_again(pane.id, command);
                }
            }
            Ok(false) => {}
            // Whatever is wrong with the record, starting the pane says it.
            Err(error) => warn!(pane_id = %pane.id, %error, "resurrection record not compared"),
        }
    }
}

/// Make `pane` start as a shell that runs nothing; returns what it would have run.
fn start_as_shell(pane: &mut PaneRuntimeSnapshotV1Pane) -> Option<String> {
    pane.execution_token = None;
    pane.active_command_source = None;
    let command = pane.active_command.take();
    let Some(launch) = pane.launch_command.take() else {
        return command;
    };
    // Its shell is not the user's choice for this pane: none stands for their default.
    pane.shell = String::new();
    pane.last_known_cwd = pane.last_known_cwd.take().or(launch.cwd);
    Some(
        std::iter::once(launch.program)
            .chain(launch.args)
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn start_missing(
    host: &crate::runtime::PaneRuntimeHost,
    payload: &PaneRuntimeSnapshotV1,
    unreadable: Vec<BadSession>,
    recorded: &BTreeSet<SessionId>,
) -> bmux_error::Result<Restored> {
    // A session whose panes are all lost executions ends with them.
    let ended = sessions_not_restored(payload);
    let (_, bad) =
        apply_pane_runtime_payload(host, payload, |session| recorded.contains(&session))?;
    let started: Vec<&PaneRuntimeSessionSnapshotV1> = payload
        .sessions
        .iter()
        .filter(|entry| {
            !ended.contains(&SessionId(entry.session_id))
                && !bad.iter().any(|bad| bad.session == Some(entry.session_id))
        })
        .collect();
    Ok(Restored {
        shown_everywhere: started.iter().any(|entry| {
            entry
                .floating_surfaces
                .iter()
                .any(|surface| surface.scope == FloatingPaneScope::ServerGlobal)
        }),
        started: started
            .iter()
            .map(|entry| SessionId(entry.session_id))
            .collect(),
        ended,
        bad: [unreadable, bad].concat(),
    })
}

/// End the restore of the sessions `recorded` when it started: those with no
/// runtime now, and none on its way, were not restored. Sessions may have been
/// closed since: they are gone, and what was started of them is stopped.
async fn settle(
    host: &crate::runtime::PaneRuntimeHost,
    recorded: Vec<SessionId>,
    ran: BTreeSet<SessionId>,
    restored: author::Result<Restored>,
) -> author::Result<()> {
    let records = host.session_records();
    let now = records.list().await.unwrap_or_else(|error| {
        warn!(%error, "session records not listed after a restore; none is taken for closed");
        recorded.clone()
    });
    let (restored, bad) = match restored {
        Ok(mut restored) => {
            let bad = std::mem::take(&mut restored.bad);
            (restored, Ok(bad))
        }
        Err(error) => (Restored::default(), Err(error)),
    };
    // One closed before its programs started had no runtime to stop yet.
    for session in &restored.started {
        if !now.contains(session)
            && let Err(error) =
                crate::handlers::pane_commands::stop_session_runtime(host, *session).await
        {
            warn!(session_id = %session.0, ?error, "session closed during its restore not stopped");
        }
    }
    let bad = match bad {
        Ok(mut bad) => {
            for session in &recorded {
                if !host.session_runs_or_starts(*session)
                    && !restored.started.contains(session)
                    && !restored.ended.contains(session)
                    && !bad.iter().any(|bad| bad.session == Some(session.0))
                {
                    bad.push(BadSession {
                        session: Some(session.0),
                        name: None,
                        reason: "it was saved without its panes".into(),
                    });
                }
            }
            // A session with no runtime cannot be opened: its record, contexts
            // and selections go, and what was saved of it stays in the copy the
            // snapshot plugin keeps.
            for session in bad.iter().filter_map(|bad| bad.session.map(SessionId)) {
                if !recorded.contains(&session) {
                    records.release(session).await;
                }
            }
            // Closed by someone, not lost.
            bad.retain(|bad| {
                !bad.session.map(SessionId).is_some_and(|session| {
                    ran.contains(&session)
                        || (recorded.contains(&session) && !now.contains(&session))
                })
            });
            for bad in &mut bad {
                if let Some(session) = bad.session {
                    bad.name = records.name(SessionId(session)).await;
                }
            }
            Ok(bad)
        }
        Err(error) => Err(error),
    };
    for session in recorded {
        if !host.session_runs_or_starts(session)
            && let Err(error) = records.forget(session).await
        {
            warn!(session_id = %session.0, %error, "unrestored session's record not forgotten");
        }
    }
    // Clients attached to other sessions show it too.
    if restored.shown_everywhere {
        crate::handlers::pane_commands::emit_attach_view_changed_scene_all(host);
    }
    let bad = bad?;
    if bad.is_empty() {
        Ok(())
    } else {
        Err(failed(describe(&bad)))
    }
}

/// How often a snapshot is read again because a pane moved to another session meanwhile, which
/// it could have missed or read in both.
const SETTLED_TRIES: u32 = 100;

/// The sessions plugin's participant, restored before this one.
const SESSIONS_PARTICIPANT: &str = "bmux.sessions/session-manager";

#[allow(clippy::needless_pass_by_value)] // Used as `map_err(failed)`.
fn failed(error: impl std::fmt::Display) -> author::Error {
    author::Error::failed(format!("{error:#}"))
}

/// A saved session that cannot be restored, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BadSession {
    session: Option<Uuid>,
    name: Option<String>,
    reason: String,
}

impl BadSession {
    fn of(entry: &PaneRuntimeSessionSnapshotV1, error: &bmux_error::Error) -> Self {
        Self {
            session: Some(entry.session_id),
            name: None,
            reason: format!("{error:#}"),
        }
    }
}

impl std::fmt::Display for BadSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.name, self.session) {
            (Some(name), Some(id)) => write!(f, "session '{name}' ({id}): ")?,
            (None, Some(id)) => write!(f, "session {id}: ")?,
            (_, None) => write!(f, "a session without an id: ")?,
        }
        f.write_str(&self.reason)
    }
}

/// What the person reads about the sessions that cannot be restored.
fn describe(bad: &[BadSession]) -> String {
    bad.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

fn decode_participant(
    snapshot: &ParticipantSnapshot,
) -> author::Result<(PaneRuntimeSnapshotV1, Vec<BadSession>)> {
    decode_pane_runtime_snapshot(&StatefulPluginSnapshot::new(
        PANE_RUNTIME_PLUGIN_SNAPSHOT_ID,
        snapshot.schema_version,
        snapshot.payload.clone(),
    ))
    .map_err(failed)
}

impl crate::PaneRuntimePlugin {
    /// This activation's host, when it serves `participant_id`.
    fn snapshot_participant(
        &self,
        participant_id: &str,
    ) -> author::Result<crate::runtime::PaneRuntimeHost> {
        let host = self.host();
        if participant_id != PANE_RUNTIME_PLUGIN_SNAPSHOT_ID.as_str() || !host.serves_snapshots() {
            return Err(author::Error::unavailable(format!(
                "snapshot participant '{participant_id}' is not active"
            )));
        }
        Ok(host)
    }
}

/// Walk the registered session-runtime handle and produce a real
/// pane-runtime payload for persistence.
fn build_pane_runtime_payload(
    host: &crate::runtime::PaneRuntimeHost,
    recorded: &[SessionId],
) -> bmux_error::Result<PaneRuntimeSnapshotV1> {
    let runtime_manager = host.session_runtime_handle();
    let padding_overrides = host
        .pane_padding_handle()
        .and_then(|handle| handle.overrides_for_snapshot().ok())
        .unwrap_or_default();

    let mut out = Vec::with_capacity(recorded.len());
    for runtime in runtime_manager
        .0
        .snapshot_session_runtimes_for_persistence(recorded)?
    {
        let session_id = runtime.session_id;

        let panes = runtime
            .panes
            .into_iter()
            .map(|pane| {
                let process_group_id = runtime_manager
                    .0
                    .pane_process_identity(session_id, pane.id)
                    .and_then(|identity| identity.process_group_id);

                PaneRuntimeSnapshotV1Pane {
                    // Read with the panes, under the same lock: a program execution's pane
                    // that appeared after a separate read would be recorded resumable, and a
                    // restore would replay its argv.
                    resume_policy: if runtime.nonresumable_pane_ids.contains(&pane.id) {
                        ExecutionResumePolicy::Nonresumable
                    } else {
                        ExecutionResumePolicy::Resumable
                    },
                    execution_token: pane.resurrection.execution_token,
                    id: pane.id,
                    name: pane.name,
                    shell: pane.shell,
                    launch_command: pane.launch.as_ref().map(|command| PaneLaunchCommand {
                        program: command.program.clone(),
                        args: command.args.clone(),
                        cwd: command.cwd.clone(),
                        env: command.env.clone(),
                    }),
                    process_group_id,
                    active_command: pane.resurrection.active_command,
                    active_command_source: pane.resurrection.active_command_source,
                    last_known_cwd: pane.resurrection.last_known_cwd,
                    padding_override: padding_overrides.get(&(session_id, pane.id)).copied(),
                }
            })
            .collect();

        let floating_surfaces = runtime
            .floating_surfaces
            .into_iter()
            .map(|surface| PaneRuntimeSnapshotV1FloatingSurface {
                id: surface.id,
                pane_id: surface.pane_id,
                anchor_pane_id: surface.anchor_pane_id,
                context_id: surface.context_id,
                // A client is one connection: it does not outlive this server.
                client_id: None,
                x: surface.rect.x,
                y: surface.rect.y,
                w: surface.rect.w,
                h: surface.rect.h,
                geometry: Some(surface.geometry),
                z: surface.z,
                scope: surface.scope,
                layer: surface.layer,
                visible: surface.visible,
                opaque: surface.opaque,
                accepts_input: surface.accepts_input,
                cursor_owner: surface.pane_id == runtime.focused_pane_id,
            })
            .collect();

        out.push(PaneRuntimeSessionSnapshotV1 {
            session_id: session_id.0,
            panes,
            focused_pane_id: Some(runtime.focused_pane_id),
            zoomed_pane_id: runtime.zoomed_pane_id,
            layout_root: runtime.layout_root.as_ref().map(layout_to_snapshot),
            attach_viewport: runtime.attach_viewport,
            floating_surfaces,
        });
    }

    Ok(PaneRuntimeSnapshotV1 {
        managed_target_identity: crate::runtime::managed_target_identity(host)
            .map_err(bmux_error::Error::msg)?,
        sessions: out,
    })
}

/// Apply a pane-runtime payload: for each session present in the
/// payload (and in the session manager at this point — which is the
/// sessions-plugin participant's responsibility, restored earlier in
/// the envelope iteration), reconstruct the pane runtime via
/// `SessionRuntimeManager::restore_runtime`.
fn validate_snapshot_owner(
    recorded: Option<&str>,
    selected: Option<&str>,
) -> bmux_error::Result<()> {
    bmux_error::ensure!(
        recorded == selected,
        "pane snapshot belongs to a legacy or different managed target; retained authority requires explicit recovery, not replay"
    );
    Ok(())
}

/// `payload` without the panes that are not restored, and the ids of those: program
/// executions, whose process authority died with their server (their argv is never
/// replayed). Every other pane is kept: a session loses only those panes (its layout closes over
/// them, as closing them would, and focus, zoom and floating surfaces that named them are
/// repaired), and a session left with none is dropped.
fn restorable(payload: &PaneRuntimeSnapshotV1) -> (PaneRuntimeSnapshotV1, Vec<Uuid>) {
    let mut skipped = Vec::new();
    let mut sessions = Vec::with_capacity(payload.sessions.len());
    for entry in &payload.sessions {
        let gone: Vec<Uuid> = entry
            .panes
            .iter()
            .filter(|pane| pane.resume_policy == ExecutionResumePolicy::Nonresumable)
            .map(|pane| pane.id)
            .collect();
        if gone.is_empty() {
            sessions.push(entry.clone());
            continue;
        }
        skipped.extend(gone.iter().copied());
        let panes: Vec<PaneRuntimeSnapshotV1Pane> = entry
            .panes
            .iter()
            .filter(|pane| !gone.contains(&pane.id))
            .cloned()
            .collect();
        if panes.is_empty() {
            continue;
        }
        let layout_root = entry
            .layout_root
            .as_ref()
            .and_then(|layout| layout_without(layout, &gone));
        let first_kept = layout_root
            .as_ref()
            .and_then(first_leaf)
            .or_else(|| panes.first().map(|pane| pane.id));
        let kept = |pane: &Option<Uuid>| pane.filter(|id| !gone.contains(id));
        sessions.push(PaneRuntimeSessionSnapshotV1 {
            focused_pane_id: kept(&entry.focused_pane_id).or(first_kept),
            zoomed_pane_id: kept(&entry.zoomed_pane_id),
            layout_root,
            floating_surfaces: entry
                .floating_surfaces
                .iter()
                .filter(|surface| !gone.contains(&surface.pane_id))
                .cloned()
                .map(|mut surface| {
                    surface.anchor_pane_id = kept(&surface.anchor_pane_id);
                    if surface.scope == FloatingPaneScope::PerPane
                        && surface.anchor_pane_id.is_none()
                    {
                        surface.scope = FloatingPaneScope::PerWindow;
                    }
                    surface
                })
                .collect(),
            panes,
            ..entry.clone()
        });
    }
    (
        PaneRuntimeSnapshotV1 {
            sessions,
            ..payload.clone()
        },
        skipped,
    )
}

/// The runtime's record of the snapshot's pane `pane`.
fn runtime_meta(pane: &PaneRuntimeSnapshotV1Pane) -> PaneRuntimeMeta {
    PaneRuntimeMeta {
        id: pane.id,
        name: pane.name.clone(),
        shell: pane.shell.clone(),
        launch: pane.launch_command.as_ref().map(|command| PaneLaunchSpec {
            program: command.program.clone(),
            args: command.args.clone(),
            cwd: command.cwd.clone(),
            env: command.env.clone(),
        }),
        resurrection: PaneResurrectionSnapshot {
            execution_token: pane.execution_token.clone(),
            active_command: pane.active_command.clone(),
            active_command_source: pane.active_command_source,
            last_known_cwd: pane.last_known_cwd.clone(),
        },
    }
}

/// What was saved of the sessions that do not run, nor start, now: a restore
/// into a running server leaves the others, and their records, as they are.
fn decode_missing(
    host: &crate::runtime::PaneRuntimeHost,
    snapshot: &ParticipantSnapshot,
) -> author::Result<(PaneRuntimeSnapshotV1, Vec<BadSession>)> {
    let (mut payload, mut bad) = decode_participant(snapshot)?;
    let runs = |session| host.session_runs_or_starts(SessionId(session));
    payload.sessions.retain(|entry| !runs(entry.session_id));
    bad.retain(|bad| !bad.session.is_some_and(runs));
    Ok((payload, bad))
}

/// The sessions of `payload` that had only panes that cannot be restored (see
/// [`restorable`]): they end, so their records are forgotten.
fn sessions_not_restored(payload: &PaneRuntimeSnapshotV1) -> Vec<SessionId> {
    let (restorable, skipped) = restorable(payload);
    if skipped.is_empty() {
        return Vec::new();
    }
    warn!(
        panes = ?skipped,
        "not restoring program executions whose process authority was lost (argv is never replayed); every other pane is restored"
    );
    payload
        .sessions
        .iter()
        .map(|entry| entry.session_id)
        .filter(|session| {
            !restorable
                .sessions
                .iter()
                .any(|entry| entry.session_id == *session)
        })
        .map(SessionId)
        .collect()
}

/// `layout` without the leaves of `gone`: a split that loses one side becomes the other.
fn layout_without(
    layout: &PaneRuntimeSnapshotV1Layout,
    gone: &[Uuid],
) -> Option<PaneRuntimeSnapshotV1Layout> {
    match layout {
        PaneRuntimeSnapshotV1Layout::Leaf { pane_id } => {
            (!gone.contains(pane_id)).then(|| layout.clone())
        }
        PaneRuntimeSnapshotV1Layout::Split {
            direction,
            ratio,
            first,
            second,
        } => match (layout_without(first, gone), layout_without(second, gone)) {
            (Some(first), Some(second)) => Some(PaneRuntimeSnapshotV1Layout::Split {
                direction: *direction,
                ratio: *ratio,
                first: Box::new(first),
                second: Box::new(second),
            }),
            (Some(only), None) | (None, Some(only)) => Some(only),
            (None, None) => None,
        },
    }
}

fn first_leaf(layout: &PaneRuntimeSnapshotV1Layout) -> Option<Uuid> {
    match layout {
        PaneRuntimeSnapshotV1Layout::Leaf { pane_id } => Some(*pane_id),
        PaneRuntimeSnapshotV1Layout::Split { first, .. } => first_leaf(first),
    }
}

fn validate_payload_restore(
    host: &crate::runtime::PaneRuntimeHost,
    payload: &PaneRuntimeSnapshotV1,
) -> bmux_error::Result<()> {
    validate_snapshot_owner(
        payload.managed_target_identity.as_deref(),
        crate::runtime::managed_target_identity(host)
            .map_err(bmux_error::Error::msg)?
            .as_deref(),
    )
}

/// Whether `entry` can be restored, checked before any of its programs start.
fn check_session(entry: &PaneRuntimeSessionSnapshotV1) -> bmux_error::Result<()> {
    bmux_error::ensure!(!entry.panes.is_empty(), "it was saved without panes");
    if let Some(focused) = entry.focused_pane_id {
        bmux_error::ensure!(
            entry.panes.iter().any(|pane| pane.id == focused),
            "its focused pane was not saved"
        );
    }
    if let Some(layout) = &entry.layout_root {
        crate::runtime::validate_layout(
            Some(&layout_from_snapshot(layout)),
            entry.panes.iter().map(|pane| pane.id),
            entry
                .floating_surfaces
                .iter()
                .map(|surface| surface.pane_id),
        )?;
    }
    Ok(())
}

/// The floating pane a snapshot has as `surface`, in a session of the area `area`.
fn restored_surface(
    surface: &PaneRuntimeSnapshotV1FloatingSurface,
    area: LayoutRect,
) -> FloatingSurfaceRuntime {
    let rect = LayoutRect {
        x: surface.x,
        y: surface.y,
        w: surface.w,
        h: surface.h,
    };
    FloatingSurfaceRuntime {
        id: surface.id,
        pane_id: surface.pane_id,
        anchor_pane_id: surface.anchor_pane_id,
        context_id: surface.context_id,
        // Its client's connection ended with the server (older snapshots name it): the
        // next one that attaches here gets the pane.
        client_id: None,
        rect,
        geometry: surface
            .geometry
            .unwrap_or_else(|| FloatingGeometry::at(rect, area)),
        z: surface.z,
        scope: surface.scope,
        layer: surface.layer,
        visible: surface.visible,
        opaque: surface.opaque,
        accepts_input: surface.accepts_input,
    }
}

/// Restore `payload`'s sessions (each must be `recorded`), but for the panes
/// that cannot be resumed (see [`restorable`]), whose ids it returns: a
/// session that had only those is not restored (see [`sessions_not_restored`]).
/// A session that cannot be restored is returned with the reason, and does not
/// keep the others from being restored.
fn apply_pane_runtime_payload(
    host: &crate::runtime::PaneRuntimeHost,
    payload: &PaneRuntimeSnapshotV1,
    recorded: impl Fn(SessionId) -> bool,
) -> bmux_error::Result<(Vec<Uuid>, Vec<BadSession>)> {
    validate_payload_restore(host, payload)?;
    let (restorable, skipped) = restorable(payload);
    let bad = restorable
        .sessions
        .iter()
        .filter_map(|entry| {
            let error = restore_session(host, entry, &recorded).err()?;
            warn!(session_id = %entry.session_id, error = %format!("{error:#}"), "saved session not restored");
            Some(BadSession::of(entry, &error))
        })
        .collect();
    Ok((skipped, bad))
}

fn restore_session(
    host: &crate::runtime::PaneRuntimeHost,
    entry: &PaneRuntimeSessionSnapshotV1,
    recorded: impl Fn(SessionId) -> bool,
) -> bmux_error::Result<()> {
    check_session(entry)?;
    let session_id = SessionId(entry.session_id);
    // The sessions plugin's participant is restored before this one.
    bmux_error::ensure!(
        recorded(session_id),
        "its panes were saved without the session itself"
    );
    if let Some(handle) = &host.pane_padding_handle() {
        for pane in &entry.panes {
            if let Some(spec) = pane.padding_override
                && let Err(error) = handle.install_restored_override(session_id, pane.id, spec)
            {
                warn!(%error, pane_id = %pane.id, "failed staging restored pane padding override");
            }
        }
    }

    let runtime_panes = entry.panes.iter().map(runtime_meta).collect::<Vec<_>>();
    let focused_pane_id = entry
        .focused_pane_id
        .or_else(|| entry.panes.first().map(|p| p.id))
        .expect("a checked session has panes");
    let attach_viewport = entry.attach_viewport.map(AttachViewport::normalize);
    let area = crate::runtime::floating_area(attach_viewport);
    let floating_surfaces = entry
        .floating_surfaces
        .iter()
        .map(|surface| restored_surface(surface, area))
        .collect::<Vec<_>>();

    host.session_runtime_handle().0.restore_runtime(
        session_id,
        &runtime_panes,
        RestoreRuntimeRequest {
            layout_root: entry.layout_root.as_ref().map(layout_from_snapshot),
            focused_pane_id,
            zoomed_pane_id: entry.zoomed_pane_id,
            floating_surfaces,
            attach_viewport,
        },
    )
}

/// The saved payload, and the sessions in it that cannot be read: one of
/// those does not make the others unreadable.
fn decode_pane_runtime_snapshot(
    snapshot: &StatefulPluginSnapshot,
) -> StatefulPluginResult<(PaneRuntimeSnapshotV1, Vec<BadSession>)> {
    if ![1, 2, PANE_RUNTIME_PLUGIN_SNAPSHOT_VERSION].contains(&snapshot.version) {
        return Err(StatefulPluginError::UnsupportedVersion {
            plugin: PANE_RUNTIME_PLUGIN_SNAPSHOT_ID.as_str().to_string(),
            version: snapshot.version,
            expected: vec![1, 2, PANE_RUNTIME_PLUGIN_SNAPSHOT_VERSION],
        });
    }
    let bytes = if snapshot.version == 1 {
        crate::snapshot_v1_migration::migrate(&snapshot.bytes).map_err(|err| {
            StatefulPluginError::RestoreFailed {
                plugin: PANE_RUNTIME_PLUGIN_SNAPSHOT_ID.as_str().to_string(),
                details: err.to_string(),
            }
        })?
    } else {
        snapshot.bytes.clone()
    };
    let failed = |err: serde_json::Error| StatefulPluginError::RestoreFailed {
        plugin: PANE_RUNTIME_PLUGIN_SNAPSHOT_ID.as_str().to_string(),
        details: err.to_string(),
    };
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).map_err(failed)?;
    let mut bad = Vec::new();
    if let Some(sessions) = value
        .get_mut("sessions")
        .and_then(serde_json::Value::as_array_mut)
    {
        sessions.retain(|session| {
            let Err(error) = PaneRuntimeSessionSnapshotV1::deserialize(session) else {
                return true;
            };
            bad.push(BadSession {
                session: session
                    .get("session_id")
                    .and_then(|id| Uuid::deserialize(id).ok()),
                name: None,
                reason: format!("it cannot be read: {error}"),
            });
            false
        });
    }
    let payload = serde_json::from_value(value).map_err(failed)?;
    Ok((payload, bad))
}

/// Persist the pane runtime's snapshot payload to `path`, durably, as the snapshot
/// orchestration does (for a simulated server). Returns each session's panes the payload
/// records, and whether writing it succeeded: a write that failed may still have replaced
/// the previous snapshot (its directory's sync failed after the rename, say).
///
/// # Errors
///
/// * If the payload cannot be built (nothing was written)
#[cfg(feature = "simulator")]
pub(crate) fn persist_to(
    host: &crate::runtime::PaneRuntimeHost,
    path: &std::path::Path,
    recorded: impl Fn() -> Vec<SessionId>,
) -> bmux_error::Result<(Vec<(Uuid, Vec<Uuid>)>, std::io::Result<()>)> {
    let payload = loop {
        let moved = host.panes_moved();
        let payload = build_pane_runtime_payload(host, &recorded())?;
        if host.panes_moved() == moved {
            break payload;
        }
    };
    let written = crate::atomic_state::commit(path, &payload);
    Ok((payload_panes(&payload), written))
}

/// Restore the payload [`persist_to`] wrote to `path` (nothing when there is none), after
/// `insert_session` made each of its sessions (the sessions plugin's part); `forget_session`
/// forgets those it does not restore. Returns each session's panes it restored, and the panes
/// it did not (program executions).
///
/// # Errors
///
/// * If the payload cannot be read, decoded or restored
#[cfg(feature = "simulator")]
pub(crate) fn restore_from(
    host: &crate::runtime::PaneRuntimeHost,
    path: &std::path::Path,
    insert_session: impl Fn(Uuid),
    forget_session: impl Fn(SessionId),
) -> bmux_error::Result<(Vec<(Uuid, Vec<Uuid>)>, Vec<Uuid>)> {
    let bytes = match switchy_fs::sync::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Vec::new()));
        }
        Err(error) => return Err(error.into()),
    };
    let payload: PaneRuntimeSnapshotV1 = serde_json::from_slice(&bytes)?;
    for entry in &payload.sessions {
        insert_session(entry.session_id);
    }
    for session in sessions_not_restored(&payload) {
        forget_session(session);
    }
    let (skipped, bad) = apply_pane_runtime_payload(host, &payload, |_| true)?;
    bmux_error::ensure!(bad.is_empty(), "{}", describe(&bad));
    Ok((payload_panes(&restorable(&payload).0), skipped))
}

#[cfg(feature = "simulator")]
fn payload_panes(payload: &PaneRuntimeSnapshotV1) -> Vec<(Uuid, Vec<Uuid>)> {
    payload
        .sessions
        .iter()
        .map(|entry| {
            (
                entry.session_id,
                entry.panes.iter().map(|pane| pane.id).collect(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        PANE_RUNTIME_PLUGIN_SNAPSHOT_VERSION, PaneRuntimeSessionSnapshotV1, PaneRuntimeSnapshotV1,
        PaneRuntimeSnapshotV1FloatingSurface, PaneRuntimeSnapshotV1Layout,
        PaneRuntimeSnapshotV1Pane, PaneRuntimeSnapshotV1SplitDirection,
        decode_pane_runtime_snapshot,
    };
    use bmux_attach_layout_protocol::PaneLaunchCommand;
    use bmux_pane_runtime_state::{
        AttachViewport, FloatingPaneLayer, FloatingPaneScope, PaneCommandSource,
    };
    use bmux_plugin_sdk::StatefulPluginSnapshot;
    use bmux_session_models::SessionId;
    use std::collections::{BTreeMap, BTreeSet};

    /// Records of sessions, and whether each was known to start when it was
    /// recorded.
    #[derive(Default)]
    struct Records {
        host: std::sync::OnceLock<crate::runtime::PaneRuntimeHost>,
        recorded: std::sync::Mutex<Vec<SessionId>>,
        /// Closed right after the records are listed for the first time.
        closes: std::sync::Mutex<Vec<SessionId>>,
    }

    impl crate::owner_state::SessionRecords for Records {
        fn record(
            &self,
            session: SessionId,
            _: Option<String>,
        ) -> crate::owner_state::Pending<'_, ()> {
            assert!(self.host.get().unwrap().session_runs_or_starts(session));
            self.recorded.lock().unwrap().push(session);
            Box::pin(std::future::ready(Ok(())))
        }

        fn forget(&self, session: SessionId) -> crate::owner_state::Pending<'_, bool> {
            self.recorded.lock().unwrap().retain(|id| *id != session);
            Box::pin(std::future::ready(Ok(true)))
        }

        fn list(&self) -> crate::owner_state::Pending<'_, Vec<SessionId>> {
            let mut recorded = self.recorded.lock().unwrap();
            let listed = recorded.clone();
            let closed = std::mem::take(&mut *self.closes.lock().unwrap());
            recorded.retain(|session| !closed.contains(session));
            drop(recorded);
            Box::pin(std::future::ready(Ok(listed)))
        }
    }

    /// A saved session with one pane, which runs `/bin/sh`.
    fn saved_session(id: SessionId) -> serde_json::Value {
        serde_json::json!({
            "session_id": id.0,
            "panes": [{ "id": crate::ids::new_uuid(), "shell": "/bin/sh" }],
        })
    }

    fn saved(sessions: &[serde_json::Value]) -> super::ParticipantSnapshot {
        super::ParticipantSnapshot {
            participant_id: super::PANE_RUNTIME_PLUGIN_SNAPSHOT_ID.as_str().into(),
            schema_version: PANE_RUNTIME_PLUGIN_SNAPSHOT_VERSION,
            payload: serde_json::to_vec(&serde_json::json!({ "sessions": sessions })).unwrap(),
        }
    }

    /// One that is closed while the programs start has no runtime to stop yet:
    /// the restore stops it, and says nothing of it.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_closed_during_its_restore_does_not_run() {
        let records = switchy_thread::sync::Arc::new(Records::default());
        let host = crate::runtime::running_host_for_test().with_session_records(records.clone());
        let [closed, kept] = [1, 2].map(|id| SessionId(switchy_uuid::Uuid::from_u128(id)));
        *records.recorded.lock().unwrap() = vec![closed, kept];
        *records.closes.lock().unwrap() = vec![closed];

        let snapshot = saved(&[saved_session(closed), saved_session(kept)]);
        super::restore_missing(&host, &snapshot, BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(*records.recorded.lock().unwrap(), [kept]);
        assert_eq!(host.session_runtime_handle().0.active_session_ids(), [kept]);
        crate::handlers::pane_commands::stop_session_runtime(&host, kept)
            .await
            .unwrap();
    }

    /// What the person closes meanwhile stays closed and is no failure, whether
    /// the restore was still checking the file or already restoring from it.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_running_session_closed_during_a_restore_is_no_failure() {
        let records = switchy_thread::sync::Arc::new(Records::default());
        let host = crate::runtime::running_host_for_test().with_session_records(records.clone());
        let [early, late, lost] = [1, 2, 3].map(|id| SessionId(switchy_uuid::Uuid::from_u128(id)));
        *records.recorded.lock().unwrap() = vec![early, late, lost];
        *records.closes.lock().unwrap() = vec![late];

        let damaged = |id: SessionId| serde_json::json!({ "session_id": id.0, "panes": "?" });
        let snapshot = saved(&[saved_session(early), damaged(late), damaged(lost)]);
        let failed = super::restore_missing(&host, &snapshot, BTreeSet::from([early]))
            .await
            .unwrap_err()
            .to_string();
        assert!(failed.contains(&lost.0.to_string()), "{failed}");
        for closed in [early, late] {
            assert!(!failed.contains(&closed.0.to_string()), "{failed}");
        }
        assert_eq!(*records.recorded.lock().unwrap(), []);
        assert_eq!(host.session_runtime_handle().0.active_session_ids(), []);
    }

    /// Its record comes before its runtime: a restore that sees only the
    /// record must not take it for one that was saved without its panes.
    #[switchy_async::test]
    async fn a_session_that_starts_during_a_restore_keeps_its_record() {
        let records = switchy_thread::sync::Arc::new(Records::default());
        let host =
            crate::runtime::PaneRuntimeHost::detached().with_session_records(records.clone());
        assert!(records.host.set(host.clone()).is_ok());
        let [starts, lost] = [1, 2].map(|id| SessionId(switchy_uuid::Uuid::from_u128(id)));
        let starting = host.record_session(starts, None).await.unwrap();
        drop(host.record_session(lost, None).await.unwrap());

        let listed = host.session_records().list().await.unwrap();
        let failed = super::settle(
            &host,
            listed,
            BTreeSet::new(),
            Ok(super::Restored::default()),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(failed.contains(&lost.0.to_string()), "{failed}");
        assert!(!failed.contains(&starts.0.to_string()), "{failed}");
        assert_eq!(*records.recorded.lock().unwrap(), [starts]);

        // A start that failed leaves nothing that looks as if it went on.
        drop(starting);
        assert!(!host.session_runs_or_starts(starts));
    }

    #[test]
    fn managed_snapshot_restore_requires_exact_owner_not_legacy_or_foreign_work() {
        assert!(super::validate_snapshot_owner(None, None).is_ok());
        assert!(super::validate_snapshot_owner(Some("target-a"), Some("target-a")).is_ok());
        assert!(super::validate_snapshot_owner(None, Some("target-a")).is_err());
        assert!(super::validate_snapshot_owner(Some("target-a"), None).is_err());
        assert!(super::validate_snapshot_owner(Some("target-a"), Some("target-b")).is_err());
    }

    #[test]
    fn version_one_snapshot_migrates_to_generic_viewport_fields() {
        let session_id = crate::ids::new_uuid();
        let pane_id = crate::ids::new_uuid();
        let legacy_viewport = serde_json::json!({
            "cols": 120,
            "rows": 40,
        });
        let mut legacy_viewport = legacy_viewport.as_object().unwrap().clone();
        legacy_viewport.insert(["status", "top", "inset"].join("_"), serde_json::json!(2));
        legacy_viewport.insert(
            ["status", "bottom", "inset"].join("_"),
            serde_json::json!(1),
        );
        let legacy = serde_json::json!({
            "sessions": [{
                "session_id": session_id,
                "panes": [{
                    "id": pane_id,
                    "name": "pane-1",
                    "shell": "/bin/sh",
                }],
                "focused_pane_id": pane_id,
                "layout_root": { "kind": "leaf", "pane_id": pane_id },
                "attach_viewport": legacy_viewport,
            }]
        });
        let snapshot = StatefulPluginSnapshot::new(
            super::PANE_RUNTIME_PLUGIN_SNAPSHOT_ID,
            1,
            serde_json::to_vec(&legacy).unwrap(),
        );
        let (decoded, bad) = decode_pane_runtime_snapshot(&snapshot).unwrap();
        assert_eq!(bad, Vec::new());
        assert_eq!(
            decoded.sessions[0].attach_viewport,
            Some(AttachViewport {
                cols: 120,
                rows: 40,
                top_inset: 2,
                right_inset: 0,
                bottom_inset: 1,
                left_inset: 0,
            })
        );
    }

    #[test]
    fn current_snapshot_version_is_three() {
        assert_eq!(PANE_RUNTIME_PLUGIN_SNAPSHOT_VERSION, 3);
    }

    #[test]
    fn decoded_snapshot_viewport_normalizes_before_runtime_restore() {
        let viewport = AttachViewport {
            cols: 10,
            rows: 5,
            top_inset: 4,
            right_inset: 9,
            bottom_inset: 4,
            left_inset: 9,
        };
        assert_eq!(
            viewport.normalize(),
            AttachViewport {
                cols: 10,
                rows: 5,
                top_inset: 4,
                right_inset: 0,
                bottom_inset: 0,
                left_inset: 9,
            }
        );
    }

    #[test]
    fn default_snapshot_is_empty() {
        let snap = PaneRuntimeSnapshotV1::default();
        assert_eq!(
            snap.sessions,
            [] as [crate::snapshot::PaneRuntimeSessionSnapshotV1; 0]
        );
    }

    #[test]
    fn schema_round_trips_through_json() {
        let session_id = crate::ids::new_uuid();
        let pane_id = crate::ids::new_uuid();
        let surface_id = crate::ids::new_uuid();
        let anchor_pane_id = crate::ids::new_uuid();
        let context_id = crate::ids::new_uuid();
        let client_id = crate::ids::new_uuid();
        let snap = PaneRuntimeSnapshotV1 {
            managed_target_identity: None,
            sessions: vec![PaneRuntimeSessionSnapshotV1 {
                session_id,
                panes: vec![PaneRuntimeSnapshotV1Pane {
                    resume_policy: super::ExecutionResumePolicy::Resumable,
                    execution_token: None,
                    id: pane_id,
                    name: Some("editor".into()),
                    shell: "/bin/sh".into(),
                    launch_command: None,
                    process_group_id: None,
                    active_command: None,
                    active_command_source: None,
                    last_known_cwd: Some("/tmp".into()),
                    padding_override: Some(crate::padding::PanePaddingSpec {
                        left: 3,
                        max_content_width: Some(100),
                        horizontal_alignment: crate::padding::HorizontalAlignment::Center,
                        ..crate::padding::PanePaddingSpec::default()
                    }),
                }],
                focused_pane_id: Some(pane_id),
                zoomed_pane_id: Some(pane_id),
                layout_root: Some(PaneRuntimeSnapshotV1Layout::Split {
                    direction: PaneRuntimeSnapshotV1SplitDirection::Vertical,
                    ratio: 0.5,
                    first: Box::new(PaneRuntimeSnapshotV1Layout::Leaf { pane_id }),
                    second: Box::new(PaneRuntimeSnapshotV1Layout::Leaf { pane_id }),
                }),
                attach_viewport: Some(AttachViewport {
                    cols: 120,
                    rows: 40,
                    top_inset: 1,
                    right_inset: 0,
                    bottom_inset: 2,
                    left_inset: 0,
                }),
                floating_surfaces: vec![PaneRuntimeSnapshotV1FloatingSurface {
                    id: surface_id,
                    pane_id,
                    anchor_pane_id: Some(anchor_pane_id),
                    context_id: Some(context_id),
                    client_id: Some(client_id),
                    x: 1,
                    y: 2,
                    w: 40,
                    h: 10,
                    geometry: Some(bmux_pane_runtime_state::FloatingGeometry::default()),
                    z: 0,
                    scope: FloatingPaneScope::PerWindow,
                    layer: FloatingPaneLayer::FloatingPane,
                    visible: true,
                    opaque: false,
                    accepts_input: true,
                    cursor_owner: false,
                }],
            }],
        };
        let bytes = serde_json::to_vec(&snap).expect("encode");
        let decoded: PaneRuntimeSnapshotV1 = serde_json::from_slice(&bytes).expect("decode");
        assert_eq!(decoded, snap);
    }

    /// Launch-command fields (program + args + cwd + env) round-trip
    /// losslessly through a JSON encode/decode of the pane-runtime
    /// snapshot. Replaces the deleted
    /// `persistence::tests::snapshot_roundtrip_persists_launch_command`
    /// test — same invariant, new schema (pane-runtime only, sessions
    /// live in the sessions-plugin section).
    #[test]
    fn schema_round_trips_launch_command_fields() {
        let session_id = crate::ids::new_uuid();
        let pane_id = crate::ids::new_uuid();
        let launch = PaneLaunchCommand {
            program: "ssh".to_string(),
            args: vec!["host-a".to_string(), "-p".to_string(), "2222".to_string()],
            cwd: Some("/srv/work".to_string()),
            env: BTreeMap::from([
                ("FOO".to_string(), "bar".to_string()),
                ("NESTED_VAR".to_string(), "value with spaces".to_string()),
            ]),
        };
        let snap = PaneRuntimeSnapshotV1 {
            managed_target_identity: None,
            sessions: vec![PaneRuntimeSessionSnapshotV1 {
                session_id,
                panes: vec![PaneRuntimeSnapshotV1Pane {
                    resume_policy: super::ExecutionResumePolicy::Resumable,
                    execution_token: None,
                    id: pane_id,
                    name: Some("remote-a".into()),
                    shell: "/bin/sh".into(),
                    launch_command: Some(launch.clone()),
                    process_group_id: Some(4242),
                    active_command: None,
                    active_command_source: None,
                    last_known_cwd: None,
                    padding_override: None,
                }],
                focused_pane_id: Some(pane_id),
                zoomed_pane_id: None,
                layout_root: Some(PaneRuntimeSnapshotV1Layout::Leaf { pane_id }),
                attach_viewport: None,
                floating_surfaces: vec![],
            }],
        };
        let bytes = serde_json::to_vec(&snap).expect("encode");
        let decoded: PaneRuntimeSnapshotV1 = serde_json::from_slice(&bytes).expect("decode");
        let restored_launch = decoded.sessions[0].panes[0]
            .launch_command
            .as_ref()
            .expect("launch_command present after round-trip");
        assert_eq!(restored_launch.program, launch.program);
        assert_eq!(restored_launch.args, launch.args);
        assert_eq!(restored_launch.cwd, launch.cwd);
        assert_eq!(restored_launch.env, launch.env);
        assert_eq!(
            decoded.sessions[0].panes[0].process_group_id,
            Some(4242),
            "process_group_id survives round-trip"
        );
    }

    /// The legacy monolithic `SnapshotV4` schema had a cross-field
    /// invariant — `active_command_source` was required to be `None`
    /// when `active_command` was `None`, and vice versa — enforced at
    /// encode time by `validate_snapshot_v4`. The new
    /// `PaneRuntimeSnapshotV1` schema relaxes that invariant:
    /// encode/decode is purely structural, and downstream restore
    /// logic in `SessionRuntimeManager::restore_runtime` treats an
    /// orphaned command source as a harmless no-op (the pane spawns
    /// with the shell's default command).
    ///
    /// This test documents the relaxation: a pane with
    /// `active_command_source = Some(Verbatim)` and `active_command
    /// = None` must round-trip cleanly through JSON without rejection.
    #[test]
    fn schema_permits_command_source_without_command() {
        let session_id = crate::ids::new_uuid();
        let pane_id = crate::ids::new_uuid();
        let snap = PaneRuntimeSnapshotV1 {
            managed_target_identity: None,
            sessions: vec![PaneRuntimeSessionSnapshotV1 {
                session_id,
                panes: vec![PaneRuntimeSnapshotV1Pane {
                    resume_policy: super::ExecutionResumePolicy::Resumable,
                    execution_token: None,
                    id: pane_id,
                    name: Some("pane-1".into()),
                    shell: "/bin/sh".into(),
                    launch_command: None,
                    process_group_id: None,
                    active_command: None,
                    active_command_source: Some(PaneCommandSource::Verbatim),
                    last_known_cwd: Some("/tmp".into()),
                    padding_override: None,
                }],
                focused_pane_id: Some(pane_id),
                zoomed_pane_id: None,
                layout_root: Some(PaneRuntimeSnapshotV1Layout::Leaf { pane_id }),
                attach_viewport: None,
                floating_surfaces: vec![],
            }],
        };
        let bytes = serde_json::to_vec(&snap).expect("encode accepts orphan command source");
        let decoded: PaneRuntimeSnapshotV1 =
            serde_json::from_slice(&bytes).expect("decode accepts orphan command source");
        assert_eq!(decoded, snap, "orphan command source round-trips verbatim");
        assert_eq!(
            decoded.sessions[0].panes[0].active_command_source,
            Some(PaneCommandSource::Verbatim)
        );
        assert!(decoded.sessions[0].panes[0].active_command.is_none());
    }

    /// `zoomed_pane_id` was added after v1 shipped, so it must be
    /// optional on decode: snapshots written by older builds have no
    /// such key and must restore as unzoomed rather than failing the
    /// whole pane-runtime section.
    #[test]
    fn schema_decodes_legacy_payload_without_zoomed_pane_id() {
        let session_id = crate::ids::new_uuid();
        let pane_id = crate::ids::new_uuid();
        let legacy = serde_json::json!({
            "sessions": [{
                "session_id": session_id,
                "panes": [{
                    "id": pane_id,
                    "name": "pane-1",
                    "shell": "/bin/sh",
                }],
                "focused_pane_id": pane_id,
                "layout_root": { "kind": "leaf", "pane_id": pane_id },
            }]
        });
        let decoded: PaneRuntimeSnapshotV1 =
            serde_json::from_value(legacy).expect("legacy payload decodes without zoomed_pane_id");
        assert_eq!(
            decoded.sessions[0].zoomed_pane_id, None,
            "absent zoomed_pane_id restores as unzoomed"
        );
        assert_eq!(decoded.sessions[0].focused_pane_id, Some(pane_id));
        assert_eq!(decoded.sessions[0].panes[0].padding_override, None);
    }

    /// Neither a shell's command nor a pane's own program runs again; the directory stays.
    #[test]
    fn an_unmatched_pane_starts_as_a_shell() {
        let pane = |extra: serde_json::Value| {
            let mut pane = serde_json::json!({
                "id": crate::ids::new_uuid(), "shell": "/bin/zsh", "execution_token": "old",
            });
            pane.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<super::PaneRuntimeSnapshotV1Pane>(pane).unwrap()
        };
        let mut shell = pane(serde_json::json!({
            "active_command": "deploy", "active_command_source": "verbatim",
            "last_known_cwd": "/work",
        }));
        assert_eq!(super::start_as_shell(&mut shell).as_deref(), Some("deploy"));
        let mut program = pane(serde_json::json!({
            "launch_command": {"program": "ssh", "args": ["host"], "cwd": "/srv", "env": {}},
        }));
        assert_eq!(
            super::start_as_shell(&mut program).as_deref(),
            Some("ssh host")
        );
        for (pane, own_shell, cwd) in [(shell, "/bin/zsh", "/work"), (program, "", "/srv")] {
            assert_eq!(pane.shell, own_shell);
            assert_eq!(pane.last_known_cwd.as_deref(), Some(cwd));
            assert!(pane.active_command.is_none() && pane.active_command_source.is_none());
            assert!(pane.launch_command.is_none() && pane.execution_token.is_none());
        }
    }

    #[test]
    fn a_nonresumable_pane_is_skipped_without_launching_its_argv() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let pane_id = crate::ids::new_uuid();
        let payload: super::PaneRuntimeSnapshotV1 = serde_json::from_value(serde_json::json!({
            "sessions": [{ "session_id": crate::ids::new_uuid(), "panes": [{
                "id": pane_id, "shell": "/bin/sh", "resume_policy": "nonresumable",
                "launch_command": { "program": "/usr/bin/touch", "args": ["must-not-replay"] }
            }]}]
        }))
        .unwrap();
        // Nothing is left to restore, so no manager is needed: the pane is only skipped, and
        // its session is not restored.
        assert_eq!(
            super::sessions_not_restored(&payload),
            vec![bmux_session_models::SessionId(
                payload.sessions[0].session_id
            )]
        );
        assert_eq!(
            super::apply_pane_runtime_payload(&host, &payload, |_| false).unwrap(),
            (vec![pane_id], Vec::new())
        );
    }

    /// Nothing of a session that runs or starts is restored, nor does it
    /// count as one that cannot be.
    #[switchy_async::test]
    async fn running_sessions_are_left_as_they_are() {
        let records = switchy_thread::sync::Arc::new(Records::default());
        let host =
            crate::runtime::PaneRuntimeHost::detached().with_session_records(records.clone());
        assert!(records.host.set(host.clone()).is_ok());
        let [starts, damaged, ended] = [1, 2, 3].map(switchy_uuid::Uuid::from_u128);
        let running = [
            host.record_session(SessionId(starts), None).await.unwrap(),
            host.record_session(SessionId(damaged), None).await.unwrap(),
        ];
        let session = |id: switchy_uuid::Uuid| {
            serde_json::json!({ "session_id": id, "panes": [{
                "id": crate::ids::new_uuid(), "shell": "/bin/sh", "resume_policy": "nonresumable",
            }]})
        };
        let snapshot = super::ParticipantSnapshot {
            participant_id: super::PANE_RUNTIME_PLUGIN_SNAPSHOT_ID.as_str().into(),
            schema_version: PANE_RUNTIME_PLUGIN_SNAPSHOT_VERSION,
            payload: serde_json::to_vec(&serde_json::json!({ "sessions": [
                session(starts), session(ended), { "session_id": damaged, "panes": "?" },
            ]}))
            .unwrap(),
        };
        let (missing, bad) = super::decode_missing(&host, &snapshot).unwrap();
        assert_eq!(super::sessions_not_restored(&missing), [SessionId(ended)]);
        assert_eq!((missing.sessions.len(), bad), (1, Vec::new()));

        drop(running);
        let (missing, bad) = super::decode_missing(&host, &snapshot).unwrap();
        assert_eq!((missing.sessions.len(), bad.len()), (2, 1));
    }

    /// Only the executions' panes are dropped: a session keeps its shells, its layout closes
    /// over the dropped panes, and focus, zoom and floating surfaces naming them are repaired.
    #[test]
    fn restorable_drops_only_nonresumable_panes() {
        let (session, shell, execution, other) = (
            crate::ids::new_uuid(),
            crate::ids::new_uuid(),
            crate::ids::new_uuid(),
            crate::ids::new_uuid(),
        );
        let only_execution = crate::ids::new_uuid();
        let pane = |id: switchy_uuid::Uuid, nonresumable: bool| {
            serde_json::json!({
                "id": id, "shell": "/bin/sh",
                "resume_policy": if nonresumable { "nonresumable" } else { "resumable" },
            })
        };
        let surface = |id: switchy_uuid::Uuid, anchor: switchy_uuid::Uuid| {
            serde_json::json!({
                "id": crate::ids::new_uuid(), "pane_id": id, "anchor_pane_id": anchor,
                "x": 0, "y": 0, "w": 1, "h": 1, "z": 0,
                "visible": true, "opaque": true, "accepts_input": true, "cursor_owner": false,
            })
        };
        let payload: super::PaneRuntimeSnapshotV1 = serde_json::from_value(serde_json::json!({
            "sessions": [
                {
                    "session_id": session,
                    "panes": [pane(shell, false), pane(execution, true), pane(other, false)],
                    "focused_pane_id": execution,
                    "zoomed_pane_id": execution,
                    "layout_root": {
                        "kind": "split", "direction": "vertical", "ratio": 0.5,
                        "first": { "kind": "split", "direction": "horizontal", "ratio": 0.5,
                            "first": { "kind": "leaf", "pane_id": execution },
                            "second": { "kind": "leaf", "pane_id": shell } },
                        "second": { "kind": "leaf", "pane_id": other }
                    },
                    "floating_surfaces": [surface(execution, shell), surface(other, execution)],
                },
                {
                    "session_id": crate::ids::new_uuid(),
                    "panes": [pane(only_execution, true)],
                },
            ]
        }))
        .unwrap();
        let (restorable, skipped) = super::restorable(&payload);
        assert_eq!(skipped, vec![execution, only_execution]);
        assert_eq!(
            restorable.sessions.len(),
            1,
            "the execution-only session is dropped"
        );
        let entry = &restorable.sessions[0];
        assert_eq!(
            entry.panes.iter().map(|pane| pane.id).collect::<Vec<_>>(),
            vec![shell, other]
        );
        assert_eq!(
            entry.layout_root,
            Some(super::PaneRuntimeSnapshotV1Layout::Split {
                direction: super::PaneRuntimeSnapshotV1SplitDirection::Vertical,
                ratio: 0.5,
                first: Box::new(super::PaneRuntimeSnapshotV1Layout::Leaf { pane_id: shell }),
                second: Box::new(super::PaneRuntimeSnapshotV1Layout::Leaf { pane_id: other }),
            })
        );
        assert_eq!(entry.focused_pane_id, Some(shell));
        assert_eq!(entry.zoomed_pane_id, None);
        assert_eq!(entry.floating_surfaces.len(), 1);
        assert_eq!(entry.floating_surfaces[0].pane_id, other);
        assert_eq!(entry.floating_surfaces[0].anchor_pane_id, None);
        // A payload without executions is kept as it is.
        let plain = super::PaneRuntimeSnapshotV1 {
            sessions: restorable.sessions.clone(),
            ..restorable.clone()
        };
        assert_eq!(super::restorable(&plain), (plain.clone(), Vec::new()));
    }

    /// A client is one connection, gone with its server: its own floating pane comes back
    /// without an owner, also from a snapshot that names one.
    #[test]
    fn the_floating_panes_of_clients_come_back_without_an_owner() {
        let [session, tiled, owned, client] = std::array::from_fn(|_| crate::ids::new_uuid());
        let pane = |id: switchy_uuid::Uuid| serde_json::json!({ "id": id, "shell": "/bin/sh" });
        let payload: super::PaneRuntimeSnapshotV1 = serde_json::from_value(serde_json::json!({
            "sessions": [{
                "session_id": session,
                "panes": [pane(tiled), pane(owned)],
                "focused_pane_id": tiled,
                "layout_root": { "kind": "leaf", "pane_id": tiled },
                "floating_surfaces": [{
                    "id": crate::ids::new_uuid(), "pane_id": owned, "client_id": client,
                    "scope": super::FloatingPaneScope::ClientGlobal,
                    "x": 0, "y": 0, "w": 1, "h": 1, "z": 0,
                    "visible": true, "opaque": true, "accepts_input": true, "cursor_owner": false,
                }],
            }]
        }))
        .unwrap();
        assert_eq!(super::restorable(&payload), (payload.clone(), Vec::new()));
        let restored = super::restored_surface(
            &payload.sessions[0].floating_surfaces[0],
            crate::runtime::floating_area(None),
        );
        assert_eq!(restored.pane_id, owned);
        assert_eq!(restored.scope, FloatingPaneScope::ClientGlobal);
        assert_eq!(restored.client_id, None);
    }

    #[test]
    fn schema_omits_absent_padding_override_and_decodes_it_as_none() {
        let pane_id = crate::ids::new_uuid();
        let pane = PaneRuntimeSnapshotV1Pane {
            resume_policy: super::ExecutionResumePolicy::Resumable,
            execution_token: None,
            id: pane_id,
            name: None,
            shell: "/bin/sh".to_string(),
            launch_command: None,
            process_group_id: None,
            active_command: None,
            active_command_source: None,
            last_known_cwd: None,
            padding_override: None,
        };
        let value = serde_json::to_value(&pane).expect("encode pane snapshot");
        assert!(
            value
                .get("padding_override")
                .is_some_and(serde_json::Value::is_null),
            "an absent override must not be serialized as a live specification"
        );
        let decoded: PaneRuntimeSnapshotV1Pane =
            serde_json::from_value(value).expect("decode pane snapshot");
        assert_eq!(decoded.padding_override, None);
    }
}
