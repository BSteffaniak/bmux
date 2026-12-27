//! Typed handlers for the `pane-runtime-state` interface.

use bmux_pane_runtime_plugin_api::pane_runtime_state::{
    self as api, PanePaddingState, PanePaddingStateError,
};
use bmux_pane_runtime_plugin_api::pane_runtime_state::{
    FloatingPaneList, FloatingPaneSummary, ForegroundJob, PaneAgentReport, PaneProcessIdentity,
    PaneProcessList, PaneScreenText, PaneSignals, PaneStateError, PaneSummary, SessionPaneList,
};
use bmux_pane_runtime_state::{FloatingPaneLayer, FloatingPaneScope};
use bmux_plugin_sdk::author::{self, Call};
use bmux_session_models::SessionId;
use serde::{Deserialize, Serialize};
use switchy_uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListPanesArgs {
    /// Explicit session id to list. When absent the handler resolves
    /// the caller's currently-selected session via `FollowState`.
    #[serde(default)]
    pub session_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetPaneArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetPaneProcessArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneScreenTextArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListFloatingPanesArgs {
    pub session_id: Uuid,
}

const fn floating_scope_name(scope: FloatingPaneScope) -> &'static str {
    match scope {
        FloatingPaneScope::PerPane => "per_pane",
        FloatingPaneScope::PerWindow => "per_window",
        FloatingPaneScope::PerSession => "per_session",
        FloatingPaneScope::ClientGlobal => "client_global",
        FloatingPaneScope::ServerGlobal => "server_global",
    }
}

const fn floating_layer_name(layer: FloatingPaneLayer) -> &'static str {
    match layer {
        FloatingPaneLayer::Pane => "pane",
        FloatingPaneLayer::Overlay => "overlay",
        FloatingPaneLayer::FloatingPane => "floating_pane",
        FloatingPaneLayer::Tooltip => "tooltip",
    }
}

/// The panes of `req`'s session, or else of the session the caller selected.
pub fn list_panes(
    host: &crate::runtime::PaneRuntimeHost,
    req: &ListPanesArgs,
    selected: Option<SessionId>,
) -> Result<SessionPaneList, PaneStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or(PaneStateError::SessionNotFound)?;
    let session_id = req
        .session_id
        .map(SessionId)
        .or(selected)
        .ok_or(PaneStateError::SessionNotFound)?;
    let summaries = handle
        .0
        .list_panes(session_id)
        .map_err(|_| PaneStateError::SessionNotFound)?;
    Ok(SessionPaneList {
        session_id: session_id.0,
        panes: summaries
            .into_iter()
            .map(|p| {
                let metadata = handle.0.pane_scrollback_metadata(session_id, p.id);
                PaneSummary {
                    id: p.id,
                    name: p.name,
                    shell: metadata
                        .as_ref()
                        .map_or_else(String::new, |metadata| metadata.shell.clone()),
                    active_command: metadata
                        .as_ref()
                        .and_then(|metadata| metadata.active_command.clone()),
                    cwd: metadata.and_then(|metadata| metadata.last_known_cwd),
                    focused: p.focused,
                }
            })
            .collect(),
    })
}

pub(super) fn floating_pane_summary(
    surface: bmux_pane_runtime_state::FloatingPaneRuntimeSummary,
) -> FloatingPaneSummary {
    FloatingPaneSummary {
        id: surface.id,
        pane_id: surface.pane_id,
        anchor_pane_id: surface.anchor_pane_id,
        context_id: surface.context_id,
        client_id: surface.client_id.map(|client_id| client_id.0),
        x: surface.rect.x,
        y: surface.rect.y,
        w: surface.rect.w,
        h: surface.rect.h,
        scope: floating_scope_name(surface.scope).to_string(),
        layer: floating_layer_name(surface.layer).to_string(),
        z: surface.z,
        visible: surface.visible,
        opaque: surface.opaque,
        accepts_input: surface.accepts_input,
        cursor_owner: surface.cursor_owner,
    }
}

pub fn list_floating_panes(
    host: &crate::runtime::PaneRuntimeHost,
    req: &ListFloatingPanesArgs,
) -> Result<FloatingPaneList, PaneStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or(PaneStateError::SessionNotFound)?;
    let session_id = SessionId(req.session_id);
    let panes = handle
        .0
        .list_floating_panes(session_id)
        .map_err(|_| PaneStateError::SessionNotFound)?
        .into_iter()
        .map(floating_pane_summary)
        .collect();
    Ok(FloatingPaneList {
        session_id: req.session_id,
        panes,
    })
}

pub fn get_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: &GetPaneArgs,
) -> Result<PaneSummary, PaneStateError> {
    let list = list_panes(
        host,
        &ListPanesArgs {
            session_id: Some(req.session_id),
        },
        None,
    )?;
    list.panes
        .into_iter()
        .find(|p| p.id == req.pane_id)
        .ok_or(PaneStateError::PaneNotFound)
}

pub fn list_pane_processes(
    host: &crate::runtime::PaneRuntimeHost,
) -> Result<PaneProcessList, PaneStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or(PaneStateError::SessionNotFound)?;
    Ok(PaneProcessList {
        panes: handle
            .0
            .list_pane_processes()
            .into_iter()
            .map(|identity| to_api_process_identity(&identity))
            .collect(),
    })
}

pub fn list_foreground_jobs(
    host: &crate::runtime::PaneRuntimeHost,
) -> Result<Vec<ForegroundJob>, PaneStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or(PaneStateError::SessionNotFound)?;
    Ok(handle
        .0
        .foreground_jobs()
        .ok_or(PaneStateError::ProcessesUnavailable)?
        .into_iter()
        .map(|job| ForegroundJob {
            session_id: job.session_id.0,
            pane_id: job.pane_id,
            process_group_id: job.process_group_id,
            commands: job.commands,
            observation: match job.observation {
                bmux_pane_runtime_state::ForegroundObservation::Known => {
                    bmux_pane_runtime_plugin_api::pane_runtime_state::ForegroundObservation::Known
                }
                bmux_pane_runtime_state::ForegroundObservation::Unknown => {
                    bmux_pane_runtime_plugin_api::pane_runtime_state::ForegroundObservation::Unknown
                }
            },
        })
        .collect())
}

pub fn list_pane_signals(
    host: &crate::runtime::PaneRuntimeHost,
) -> Result<Vec<PaneSignals>, PaneStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or(PaneStateError::SessionNotFound)?;
    Ok(handle
        .0
        .pane_signals()
        .into_iter()
        .map(|signals| PaneSignals {
            session_id: signals.session_id.0,
            pane_id: signals.pane_id,
            revision: signals.revision,
            title: signals.title,
            working_directory: signals.working_directory,
            progress: signals.progress,
            exit_status: signals.exit_status,
            notifications: signals.notifications,
            last_notification: signals.last_notification,
            bells: signals.bells,
            report: signals.report.map(|report| PaneAgentReport {
                state: report.state,
                agent: report.agent,
                message: report.message,
            }),
            reports: signals.reports,
            screen_revision: signals.screen_revision,
            foreground_revision: signals.foreground_revision,
        })
        .collect())
}

pub fn pane_screen_text(
    host: &crate::runtime::PaneRuntimeHost,
    req: &PaneScreenTextArgs,
) -> Result<PaneScreenText, PaneStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or(PaneStateError::SessionNotFound)?;
    handle
        .0
        .pane_screen_text(SessionId(req.session_id), req.pane_id)
        .map(|screen| PaneScreenText {
            session_id: req.session_id,
            pane_id: req.pane_id,
            revision: screen.revision,
            text: screen.text,
        })
        .ok_or(PaneStateError::PaneNotFound)
}

pub fn get_pane_process(
    host: &crate::runtime::PaneRuntimeHost,
    req: &GetPaneProcessArgs,
) -> Result<PaneProcessIdentity, PaneStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or(PaneStateError::SessionNotFound)?;
    handle
        .0
        .pane_process_identity(SessionId(req.session_id), req.pane_id)
        .map(|identity| to_api_process_identity(&identity))
        .ok_or(PaneStateError::PaneNotFound)
}

const fn to_api_process_identity(
    value: &bmux_pane_runtime_state::PaneProcessIdentity,
) -> PaneProcessIdentity {
    PaneProcessIdentity {
        session_id: value.session_id.0,
        pane_id: value.pane_id,
        pid: value.pid,
        process_group_id: value.process_group_id,
    }
}

// ── Generated provider ───────────────────────────────────────────────────

impl api::v1::PaneRuntimeState for crate::PaneRuntimePlugin {
    async fn pane_padding(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Option<Uuid>,
    ) -> author::Result<Result<PanePaddingState, PanePaddingStateError>> {
        self.attach_sync(cx, move |host, _| {
            super::padding::get(
                host,
                &super::padding::PanePaddingArgs {
                    session_id,
                    pane_id,
                },
            )
        })
        .await
    }

    async fn padding_target_panes(
        &self,
        cx: &Call,
        session_id: Option<Uuid>,
    ) -> author::Result<Result<Vec<Uuid>, PanePaddingStateError>> {
        self.attach_sync(cx, move |host, _| {
            super::padding::target_panes(
                host,
                &super::padding::PaddingTargetPanesArgs { session_id },
            )
        })
        .await
    }

    async fn list_panes(
        &self,
        cx: &Call,
        session_id: Option<Uuid>,
    ) -> author::Result<Result<SessionPaneList, PaneStateError>> {
        // A list of no named session is of the session the caller selected.
        let selected = match (session_id, cx.caller_client_id()) {
            (None, Some(_)) => {
                let (_, ctx) = self.attach_invocation(cx)?;
                super::owners::caller_selection(&ctx)
                    .await
                    .ok()
                    .and_then(|selection| selection.session_id)
                    .map(SessionId)
            }
            _ => None,
        };
        self.attach_sync(cx, move |host, _| {
            list_panes(host, &ListPanesArgs { session_id }, selected)
        })
        .await
    }

    async fn get_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
    ) -> author::Result<Result<PaneSummary, PaneStateError>> {
        self.attach_sync(cx, move |host, _| {
            get_pane(
                host,
                &GetPaneArgs {
                    session_id,
                    pane_id,
                },
            )
        })
        .await
    }

    async fn list_floating_panes(
        &self,
        cx: &Call,
        session_id: Uuid,
    ) -> author::Result<Result<FloatingPaneList, PaneStateError>> {
        self.attach_sync(cx, move |host, _| {
            list_floating_panes(host, &ListFloatingPanesArgs { session_id })
        })
        .await
    }

    async fn list_pane_processes(
        &self,
        cx: &Call,
    ) -> author::Result<Result<PaneProcessList, PaneStateError>> {
        self.attach_sync(cx, |host, _| list_pane_processes(host))
            .await
    }

    async fn get_pane_process(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
    ) -> author::Result<Result<PaneProcessIdentity, PaneStateError>> {
        self.attach_sync(cx, move |host, _| {
            get_pane_process(
                host,
                &GetPaneProcessArgs {
                    session_id,
                    pane_id,
                },
            )
        })
        .await
    }

    async fn list_foreground_jobs(
        &self,
        cx: &Call,
    ) -> author::Result<Result<Vec<ForegroundJob>, PaneStateError>> {
        let (host, _) = self.admitted(cx).await?;
        if let Some(runtime) = host.registered_session_runtime() {
            runtime.0.refresh_foregrounds().await;
        }
        self.attach_sync(cx, |host, _| list_foreground_jobs(host))
            .await
    }

    async fn list_pane_signals(
        &self,
        cx: &Call,
    ) -> author::Result<Result<Vec<PaneSignals>, PaneStateError>> {
        self.attach_sync(cx, |host, _| list_pane_signals(host))
            .await
    }

    async fn pane_screen_text(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
    ) -> author::Result<Result<PaneScreenText, PaneStateError>> {
        self.attach_sync(cx, move |host, _| {
            pane_screen_text(
                host,
                &PaneScreenTextArgs {
                    session_id,
                    pane_id,
                },
            )
        })
        .await
    }
}
