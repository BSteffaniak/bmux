//! The generated async provider of `pane-runtime-moves-v1`: moving a running
//! pane to another session, and `pane-runtime-moves-state-v1`. The rights are checked in both sessions before
//! anything changes; then the pane goes over in one step
//! (`crate::runtime::pane_moves`).

use bmux_attach_layout_protocol::PaneSplitDirection;
use bmux_pane_runtime_plugin_api::pane_runtime_commands::PaneCommandError;
use bmux_pane_runtime_plugin_api::pane_runtime_events::PaneEvent;
use bmux_pane_runtime_plugin_api::pane_runtime_moves_state_v1::{
    PanePlace, v1::PaneRuntimeMovesStateV1,
};
use bmux_pane_runtime_plugin_api::pane_runtime_moves_v1::{
    JoinSide, PaneMoved, v1::PaneRuntimeMovesV1,
};
use bmux_plugin_sdk::NativeServiceContext;
use bmux_plugin_sdk::author::Call;
use bmux_session_models::SessionId;
use switchy_thread::sync::Arc;
use switchy_uuid::Uuid;

use super::attach_commands::settled_admitted;
use super::owners;
use super::pane_commands::{
    Answer, addressed_by, emit_attach_view_changed_scene, emit_attach_view_changed_scene_all,
    ensure_session_mutation_allowed, failed_command, forget_ended_session,
};
use crate::runtime::PaneRuntimeHost;
use crate::runtime::pane_moves::{self, Destination, JoinPlace, MovedPane};

const fn place(side: JoinSide, beside: Option<Uuid>) -> JoinPlace {
    let (direction, before) = match side {
        JoinSide::Left => (PaneSplitDirection::Vertical, true),
        JoinSide::Right => (PaneSplitDirection::Vertical, false),
        JoinSide::Up => (PaneSplitDirection::Horizontal, true),
        JoinSide::Down => (PaneSplitDirection::Horizontal, false),
    };
    JoinPlace {
        beside,
        direction,
        before,
    }
}

/// The session and pane that a move of `pane_id` out of `session_id` for `client` takes. The
/// rights and the input that count are those of that session and pane.
fn pane_to_move(
    host: &PaneRuntimeHost,
    client: Option<Uuid>,
    session_id: Uuid,
    pane_id: Option<Uuid>,
) -> Result<(SessionId, Uuid), PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let (session, pane) = addressed_by(&handle, client, SessionId(session_id), pane_id);
    let pane = match pane {
        Some(pane) => pane,
        None => pane_moves::focused_pane(host, session)
            .map_err(|error| failed_command(error.to_string()))?,
    };
    Ok((session, pane))
}

/// Move the pane, show it to the clients of both sessions, and end the session
/// it left if that has none now.
async fn move_pane(
    host: PaneRuntimeHost,
    ctx: Arc<NativeServiceContext>,
    source: SessionId,
    pane: Uuid,
    target: SessionId,
    destination: Destination,
    follow: bool,
) -> Answer<PaneMoved> {
    if let Err(error) = pane_moves::settle_queued_input(&host, source, Some(pane)).await {
        return Ok(Err(failed_command(error.to_string())));
    }
    let caller = Arc::clone(&ctx);
    let moved = settled_admitted(host.clone(), ctx, move |host, _| {
        let moved = pane_moves::move_pane(host, source, Some(pane), target, destination, follow)
            .map_err(|error| failed_command(error.to_string()))?;
        if moved.shared {
            emit_attach_view_changed_scene_all(host);
            return Ok(moved);
        }
        if moved.ended.is_none() {
            emit_attach_view_changed_scene(host, source);
        }
        emit_attach_view_changed_scene(host, target);
        Ok(moved)
    })
    .await?;
    let MovedPane { pane_id, ended, .. } = match moved {
        Ok(moved) => moved,
        Err(error) => return Ok(Err(error)),
    };
    // Before the session it left ends, which would send the caller to some other one.
    if follow && matches!(destination, Destination::Existing(_)) {
        show_to_caller(&host, &caller, target).await;
    }
    if let Some(had_clients) = ended {
        if let Some(tokens) = host.attach_tokens() {
            tokens.remove_for_session(source);
        }
        if had_clients {
            host.publish_pane_event(PaneEvent::ClientDetached {
                session_id: source.0,
            });
        }
        forget_ended_session(&host, source).await;
    }
    Ok(Ok(PaneMoved {
        pane_id,
        source_session_id: source.0,
        session_id: target.0,
        source_ended: ended.is_some(),
    }))
}

/// Select `session`'s context for the calling client. The pane has moved by then, so a caller
/// that cannot go along (one that shows no session at all, say) stays where it is.
async fn show_to_caller(host: &PaneRuntimeHost, ctx: &NativeServiceContext, session: SessionId) {
    if ctx.caller_client_id.is_none() {
        return;
    }
    let shown = async {
        let context = owners::context_for_session(&owners::owners(host)?, session).await?;
        let Some(context) = context else {
            return Ok(());
        };
        bmux_contexts_plugin_api::contexts_activation_v1::v1::Client::remote(
            owners::invocation_port(ctx)?.clone(),
        )
        .activate(context)
        .await
        .map_err(|error| owners::failed(error.to_string()))?
        .map(|_| ())
        .map_err(|error| owners::failed(format!("{error:?}")))
    };
    if let Err(error) = shown.await {
        switchy_log::warn!(?error, session_id = %session.0, "client did not follow the pane it moved");
    }
}

impl PaneRuntimeMovesV1 for crate::PaneRuntimePlugin {
    async fn break_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Option<Uuid>,
        name: Option<String>,
        follow: bool,
    ) -> Answer<PaneMoved> {
        let (host, ctx) = self.admitted(cx).await?;
        let (source, pane) = match pane_to_move(&host, ctx.caller_client_id, session_id, pane_id) {
            Ok(found) => found,
            Err(error) => return Ok(Err(error)),
        };
        let target = SessionId(crate::ids::new_uuid());
        if let Err(denied) = ensure_session_mutation_allowed(&ctx, source, "pane.close").await {
            return Ok(Err(denied));
        }
        if let Err(denied) =
            super::spawn::authorize_creation(&ctx, target.0, "session.create").await
        {
            return Ok(Err(PaneCommandError::Denied {
                reason: format!("creating a session: {denied:?}"),
            }));
        }
        // Recorded first, as every session is: a snapshot taken between the two finds a
        // session that has no panes yet, never panes whose session it does not know.
        let starting = match host.record_session(target, name).await {
            Ok(starting) => starting,
            Err(error) => {
                return Ok(Err(failed_command(format!(
                    "failed creating session: {error:#}"
                ))));
            }
        };
        let moved = move_pane(
            host.clone(),
            ctx,
            source,
            pane,
            target,
            Destination::New,
            follow,
        )
        .await;
        if !matches!(moved, Ok(Ok(_)))
            && let Err(error) = host.session_records().forget(target).await
        {
            switchy_log::warn!(session_id = %target.0, %error, "record of a session never made not forgotten");
        }
        drop(starting);
        moved
    }

    async fn join_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Option<Uuid>,
        target_session_id: Uuid,
        target_pane_id: Option<Uuid>,
        side: JoinSide,
        follow: bool,
    ) -> Answer<PaneMoved> {
        let (host, ctx) = self.admitted(cx).await?;
        let (source, pane) = match pane_to_move(&host, ctx.caller_client_id, session_id, pane_id) {
            Ok(found) => found,
            Err(error) => return Ok(Err(error)),
        };
        let target = SessionId(target_session_id);
        for (session, action) in [(source, "pane.close"), (target, "pane.split")] {
            if let Err(denied) = ensure_session_mutation_allowed(&ctx, session, action).await {
                return Ok(Err(denied));
            }
        }
        let destination = Destination::Existing(place(side, target_pane_id));
        move_pane(host, ctx, source, pane, target, destination, follow).await
    }
}

impl PaneRuntimeMovesStateV1 for crate::PaneRuntimePlugin {
    async fn pane_to_move(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Option<Uuid>,
        client_id: Option<Uuid>,
    ) -> Answer<PanePlace> {
        let (host, ctx) = self.admitted(cx).await?;
        let client = client_id.or(ctx.caller_client_id);
        Ok(
            pane_to_move(&host, client, session_id, pane_id).map(|(session, pane_id)| PanePlace {
                session_id: session.0,
                pane_id,
            }),
        )
    }
}
