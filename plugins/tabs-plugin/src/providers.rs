//! The tabs plugin's generated providers.
//!
//! Each body runs on the invocation that admitted it, with the caller the
//! host attributed (`cx`): onward calls use the invocation's host services,
//! and caller-scoped operations (the current tab, previous-tab navigation,
//! personal views) act for `cx.caller_client_id()`. A bundled direct call
//! carries the activation's host services and no client, so it acts for no
//! client. Failures that are not part of an operation's typed result (a call
//! without host services, a failed tab listing) are provider failures
//! (`provider_failed`) with their messages.

use super::scope::Within;
use super::{
    ActiveMarking, LaunchPaneRequest, PersonalAction, Subject, TabsPlugin, active_tab_panes,
    close_pane, create_tab_with_settings, focus_direction_name, focus_pane, kill_all_tabs,
    kill_tab, launch_pane, list_catalog_with_states, list_panes, list_tabs_with_states, move_tab,
    pane_moves, parse_selector, personal_views, place_tab, rename_tab, rename_tab_by_id,
    resize_pane, restart_pane, scope, split_pane, subject, switch_tab, switch_tab_in, tab_states,
    zoom_pane, zoomed_pane_id_for_session,
};
use crate::declaration::provides::{
    tabs_catalog_v1, tabs_client_commands, tabs_commands, tabs_pane_moves_v1,
    tabs_personal_actions, tabs_personal_attachment, tabs_personal_commands, tabs_personal_labels,
    tabs_personal_views, tabs_placement_v1, tabs_session_commands, tabs_state,
    tabs_stored_changes_v1,
};
use crate::floating_panes::{self, Change, Target};
use bmux_plugin_sdk::PluginHostServices;
use bmux_plugin_sdk::author::{self, Call};
use bmux_tabs_plugin_api::tabs_commands::{
    CloseError, FloatingPaneMoveDirection, FocusError, PaneAck, PaneDirection, PaneMutationError,
    PaneResizeDirection, PaneZoomAck, Selector, TabAck, TabError, TabMovePlacement,
};
use bmux_tabs_plugin_api::tabs_pane_moves_v1::{JoinSide, PaneMoved, ShellMove};
use bmux_tabs_plugin_api::tabs_personal_attachment::{PersonalAttachmentError, PersonalBinding};
use bmux_tabs_plugin_api::tabs_personal_commands::PersonalAck;
use bmux_tabs_plugin_api::tabs_personal_views::{
    PersonalView, PersonalViewError, PersonalViewSummary,
};
use bmux_tabs_plugin_api::tabs_state::{
    ActiveTabPaneQueryError, ActiveTabPaneSet, FloatingPaneState, PaneState, TabEntry,
};
use switchy_uuid::Uuid;

/// The invocation's host services, or an `unavailable` provider failure.
fn host(cx: &Call, operation: &str) -> author::Result<PluginHostServices> {
    cx.require_host(operation).cloned()
}

#[allow(clippy::needless_pass_by_value)] // Used as a fn-pointer in `.map_err(...)`.
const fn mutation_failed(reason: String) -> PaneMutationError {
    PaneMutationError::Failed { reason }
}

#[allow(clippy::needless_pass_by_value)] // Used as a fn-pointer in `.map_err(...)`.
const fn tab_failed(reason: String) -> TabError {
    TabError::Failed { reason }
}

const fn pane_ack(pane_id: Uuid) -> PaneAck {
    PaneAck {
        ok: true,
        pane_id: Some(pane_id),
    }
}

impl tabs_placement_v1::v1::TabsPlacementV1 for TabsPlugin {
    async fn place_tab(
        &self,
        cx: &Call,
        context_id: Uuid,
        workspace_id: Uuid,
    ) -> author::Result<Result<(), String>> {
        let host = host(cx, "place-tab")?;
        let placed = place_tab(&host, &self.runtime_state, context_id, workspace_id).await;
        // Attachments may show the tab in another workspace now.
        self.attachments.schedule();
        Ok(placed)
    }
}

impl tabs_stored_changes_v1::v1::TabsStoredChangesV1 for TabsPlugin {
    fn announce(&self, _cx: &Call) -> impl Future<Output = author::Result<()>> + Send {
        tab_states(&self.runtime_state).forget_stored();
        // The catalog observer completes placements the writer left pending,
        // republishes the tab list and refreshes every attachment's view.
        self.recovery.notify_one();
        std::future::ready(Ok(()))
    }
}

impl tabs_catalog_v1::v1::TabsCatalogV1 for TabsPlugin {
    async fn list_tabs(&self, cx: &Call) -> author::Result<Result<Vec<TabEntry>, String>> {
        let host = host(cx, "list-tabs")?;
        Ok(list_catalog_with_states(&host, Some(&tab_states(&self.runtime_state))).await)
    }
}

impl tabs_state::v1::TabsState for TabsPlugin {
    // Pane-level state is not materialized by the tabs plugin: the pane
    // runtime owns it.
    #[allow(clippy::unused_async_trait_impl)]
    async fn pane_state(&self, _cx: &Call, _id: Uuid) -> author::Result<Option<PaneState>> {
        Ok(None)
    }

    #[allow(clippy::unused_async_trait_impl)]
    async fn focused_pane(&self, _cx: &Call, _session: Uuid) -> author::Result<Option<Uuid>> {
        Ok(None)
    }

    // Reads the pane runtime's retained focus state; nothing to await.
    #[allow(clippy::unused_async_trait_impl)]
    async fn zoomed_pane(&self, _cx: &Call, session: Uuid) -> author::Result<Option<Uuid>> {
        Ok(zoomed_pane_id_for_session(&self.runtime_state, session))
    }

    async fn list_panes(&self, cx: &Call, session: Uuid) -> author::Result<Vec<PaneState>> {
        let host = host(cx, "list-panes")?;
        let Ok(response) = list_panes(&host, Some(session)).await else {
            return Ok(Vec::new());
        };
        let zoomed_pane_id = zoomed_pane_id_for_session(&self.runtime_state, session);
        Ok(response
            .panes
            .into_iter()
            .map(|pane| PaneState {
                id: pane.id,
                session_id: session,
                focused: pane.focused,
                zoomed: zoomed_pane_id == Some(pane.id),
                name: pane.name,
                status: bmux_tabs_plugin_api::tabs_state::PaneStatus::default(),
            })
            .collect())
    }

    async fn list_floating_panes(
        &self,
        cx: &Call,
        session: Option<Uuid>,
    ) -> author::Result<Vec<FloatingPaneState>> {
        let host = host(cx, "list-floating-panes")?;
        let panes = floating_panes::list(&host, session)
            .await
            .map_err(author::Error::failed)?;
        Ok(panes
            .into_iter()
            .map(|(session_id, pane)| FloatingPaneState {
                id: pane.id,
                pane_id: pane.pane_id,
                session_id,
                anchor_pane_id: pane.anchor_pane_id,
                context_id: pane.context_id,
                client_id: pane.client_id,
                x: pane.x,
                y: pane.y,
                w: pane.w,
                h: pane.h,
                z: pane.z,
                layer: pane.layer,
                scope: pane.scope,
                visible: pane.visible,
            })
            .collect())
    }

    async fn list_tabs(&self, cx: &Call, session: Option<String>) -> author::Result<Vec<TabEntry>> {
        let host = host(cx, "list-tabs")?;
        let within = match session {
            Some(session) => Within::Runtime(
                scope::named(&host, &session)
                    .await
                    .map_err(author::Error::failed)?,
            ),
            None => Within::Everywhere,
        };
        list_tabs_with_states(
            &host,
            Some(&tab_states(&self.runtime_state)),
            &within,
            ActiveMarking::Caller,
        )
        .await
        .map_err(author::Error::failed)
    }

    async fn active_tab_panes(
        &self,
        cx: &Call,
    ) -> author::Result<Result<ActiveTabPaneSet, ActiveTabPaneQueryError>> {
        let host = host(cx, "active-tab-panes")?;
        Ok(active_tab_panes(&host).await)
    }
}

/// A pane-mutation outcome as its acknowledgement with the affected pane.
fn acked<T>(
    result: Result<T, String>,
    pane_id: impl FnOnce(&T) -> Uuid,
) -> Result<PaneAck, PaneMutationError> {
    result
        .map(|ack| pane_ack(pane_id(&ack)))
        .map_err(mutation_failed)
}

fn floating_acked(
    result: Result<bmux_pane_runtime_plugin_api::pane_runtime_commands::FloatingPaneAck, String>,
) -> Result<PaneAck, PaneMutationError> {
    acked(result, |ack| ack.pane_id)
}

/// Run a command that changes a floating pane.
async fn change_floating(
    cx: &Call,
    operation: &str,
    session: Option<Selector>,
    target: Target<'_>,
    change: Change,
) -> PaneResult {
    let host = host(cx, operation)?;
    let changed = floating_panes::change(&host, session.as_ref(), target, change).await;
    Ok(floating_acked(changed))
}

fn pane_acked(
    result: Result<bmux_pane_runtime_plugin_api::pane_runtime_commands::PaneAck, String>,
) -> Result<PaneAck, PaneMutationError> {
    acked(result, |ack| ack.pane_id)
}

type PaneResult = author::Result<Result<PaneAck, PaneMutationError>>;
type TabResult = author::Result<Result<TabAck, TabError>>;

impl tabs_commands::v1::TabsCommands for TabsPlugin {
    async fn focus_pane(&self, cx: &Call, id: Uuid) -> author::Result<Result<(), FocusError>> {
        let host = host(cx, "focus-pane")?;
        let target = super::selector_by_id(id);
        Ok(
            focus_pane(&host, &self.runtime_state, None, Some(&target), "")
                .await
                .map(|_| ())
                .map_err(|reason| FocusError::FocusDenied { reason }),
        )
    }

    async fn close_pane(&self, cx: &Call, id: Uuid) -> author::Result<Result<(), CloseError>> {
        let host = host(cx, "close-pane")?;
        let target = super::selector_by_id(id);
        Ok(close_pane(&host, &self.runtime_state, None, Some(&target))
            .await
            .map(|_| ())
            .map_err(|reason| CloseError::CloseDenied { reason }))
    }

    async fn focus_pane_by_selector(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Selector,
    ) -> PaneResult {
        let host = host(cx, "focus-pane-by-selector")?;
        Ok(pane_acked(
            focus_pane(
                &host,
                &self.runtime_state,
                session.as_ref(),
                Some(&target),
                "",
            )
            .await,
        ))
    }

    async fn close_pane_by_selector(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Selector,
    ) -> PaneResult {
        let host = host(cx, "close-pane-by-selector")?;
        Ok(pane_acked(
            close_pane(&host, &self.runtime_state, session.as_ref(), Some(&target)).await,
        ))
    }

    async fn close_active_pane(&self, cx: &Call, session: Option<Selector>) -> PaneResult {
        let host = host(cx, "close-active-pane")?;
        Ok(pane_acked(
            close_pane(&host, &self.runtime_state, session.as_ref(), None).await,
        ))
    }

    async fn focus_pane_in_direction(
        &self,
        cx: &Call,
        session: Option<Selector>,
        direction: PaneDirection,
    ) -> PaneResult {
        let Some(focus_dir) = focus_direction_name(direction) else {
            return Ok(Err(PaneMutationError::InvalidArgument {
                reason: "direction must be left/right/up/down".into(),
            }));
        };
        let host = host(cx, "focus-pane-in-direction")?;
        Ok(pane_acked(
            focus_pane(
                &host,
                &self.runtime_state,
                session.as_ref(),
                None,
                focus_dir,
            )
            .await,
        ))
    }

    async fn split_pane(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Option<Selector>,
        direction: PaneDirection,
        ratio_pct: Option<u32>,
    ) -> PaneResult {
        let host = host(cx, "split-pane")?;
        Ok(pane_acked(
            split_pane(
                &host,
                &self.runtime_state,
                session.as_ref(),
                target.as_ref(),
                direction,
                ratio_pct,
                self.settings().as_ref(),
            )
            .await,
        ))
    }

    async fn launch_pane(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Option<Selector>,
        direction: PaneDirection,
        name: Option<String>,
        program: String,
        args: Vec<String>,
    ) -> PaneResult {
        let host = host(cx, "launch-pane")?;
        Ok(pane_acked(
            launch_pane(
                &host,
                &self.runtime_state,
                session.as_ref(),
                target.as_ref(),
                LaunchPaneRequest {
                    direction,
                    name,
                    program,
                    args,
                    cwd: None,
                },
            )
            .await,
        ))
    }

    async fn resize_pane(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Option<Selector>,
        direction: PaneResizeDirection,
        cells: u16,
    ) -> PaneResult {
        let host = host(cx, "resize-pane")?;
        Ok(
            resize_pane(&host, session.as_ref(), target.as_ref(), direction, cells)
                .await
                .map(|_| PaneAck {
                    ok: true,
                    pane_id: None,
                })
                .map_err(mutation_failed),
        )
    }

    async fn zoom_pane(
        &self,
        cx: &Call,
        session: Option<Selector>,
    ) -> author::Result<Result<PaneZoomAck, PaneMutationError>> {
        let host = host(cx, "zoom-pane")?;
        Ok(zoom_pane(&host, &self.runtime_state, session.as_ref())
            .await
            .map_err(mutation_failed))
    }

    async fn restart_pane(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Option<Selector>,
    ) -> PaneResult {
        let host = host(cx, "restart-pane")?;
        Ok(pane_acked(
            restart_pane(
                &host,
                &self.runtime_state,
                session.as_ref(),
                target.as_ref(),
            )
            .await,
        ))
    }

    #[allow(
        clippy::many_single_char_names,
        reason = "Generated BPDL trait uses geometry field names x/y/w/h/z."
    )]
    async fn create_floating_pane(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Option<Selector>,
        x: Option<u16>,
        y: Option<u16>,
        w: Option<u16>,
        h: Option<u16>,
        z: Option<i32>,
        layer: Option<String>,
        scope: Option<String>,
        program: Option<String>,
        args: Vec<String>,
    ) -> PaneResult {
        let host = host(cx, "create-floating-pane")?;
        Ok(floating_acked(
            floating_panes::create(
                &host,
                session.as_ref(),
                target.as_ref(),
                floating_panes::Options {
                    placement: floating_panes::cells(x, y, w, h),
                    z,
                    layer,
                    scope,
                    program,
                    args,
                },
            )
            .await,
        ))
    }

    async fn move_floating_pane(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Selector,
        x: u16,
        y: u16,
    ) -> PaneResult {
        change_floating(
            cx,
            "move-floating-pane",
            session,
            Target::Pane(&target),
            Change::Place(floating_panes::cells(Some(x), Some(y), None, None)),
        )
        .await
    }

    async fn resize_floating_pane(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Selector,
        w: u16,
        h: u16,
    ) -> PaneResult {
        change_floating(
            cx,
            "resize-floating-pane",
            session,
            Target::Pane(&target),
            Change::Place(floating_panes::cells(None, None, Some(w), Some(h))),
        )
        .await
    }

    async fn move_active_floating_pane(
        &self,
        cx: &Call,
        session: Option<Selector>,
        direction: FloatingPaneMoveDirection,
        cells: u16,
    ) -> PaneResult {
        change_floating(
            cx,
            "move-active-floating-pane",
            session,
            Target::Active,
            Change::Move(direction, cells),
        )
        .await
    }

    async fn resize_active_floating_pane(
        &self,
        cx: &Call,
        session: Option<Selector>,
        direction: PaneResizeDirection,
        cells: u16,
    ) -> PaneResult {
        change_floating(
            cx,
            "resize-active-floating-pane",
            session,
            Target::Active,
            Change::Resize(direction, cells),
        )
        .await
    }

    async fn focus_floating_pane(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Selector,
    ) -> PaneResult {
        change_floating(
            cx,
            "focus-floating-pane",
            session,
            Target::Pane(&target),
            Change::Focus,
        )
        .await
    }

    async fn raise_floating_pane(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Selector,
    ) -> PaneResult {
        change_floating(
            cx,
            "raise-floating-pane",
            session,
            Target::Pane(&target),
            Change::Raise,
        )
        .await
    }

    async fn lower_floating_pane(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Selector,
    ) -> PaneResult {
        change_floating(
            cx,
            "lower-floating-pane",
            session,
            Target::Pane(&target),
            Change::Lower,
        )
        .await
    }

    async fn close_floating_pane(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Selector,
    ) -> PaneResult {
        change_floating(
            cx,
            "close-floating-pane",
            session,
            Target::Pane(&target),
            Change::Close,
        )
        .await
    }

    async fn focus_next_floating_pane(&self, cx: &Call, session: Option<Selector>) -> PaneResult {
        change_floating(
            cx,
            "focus-next-floating-pane",
            session,
            Target::Next,
            Change::Activate,
        )
        .await
    }

    async fn raise_active_floating_pane(&self, cx: &Call, session: Option<Selector>) -> PaneResult {
        change_floating(
            cx,
            "raise-active-floating-pane",
            session,
            Target::Active,
            Change::Raise,
        )
        .await
    }

    async fn lower_active_floating_pane(&self, cx: &Call, session: Option<Selector>) -> PaneResult {
        change_floating(
            cx,
            "lower-active-floating-pane",
            session,
            Target::Active,
            Change::Lower,
        )
        .await
    }

    async fn close_active_floating_pane(&self, cx: &Call, session: Option<Selector>) -> PaneResult {
        change_floating(
            cx,
            "close-active-floating-pane",
            session,
            Target::Active,
            Change::Close,
        )
        .await
    }

    async fn set_floating_pane_z(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Selector,
        z: i32,
    ) -> PaneResult {
        change_floating(
            cx,
            "set-floating-pane-z",
            session,
            Target::Pane(&target),
            Change::Z(z),
        )
        .await
    }

    async fn set_floating_pane_layer(
        &self,
        cx: &Call,
        session: Option<Selector>,
        target: Selector,
        layer: String,
    ) -> PaneResult {
        change_floating(
            cx,
            "set-floating-pane-layer",
            session,
            Target::Pane(&target),
            Change::Layer(layer),
        )
        .await
    }

    async fn new_tab(&self, cx: &Call, name: Option<String>) -> TabResult {
        let host = host(cx, "new-tab")?;
        // The tab joins the creating attachment's bound view; a caller
        // without a client joins none.
        let bound = self.attachments.bound_view(cx.caller_client_id());
        Ok(create_tab_with_settings(
            &host,
            &self.runtime_state,
            name,
            self.settings().as_ref(),
            bound,
            &Within::Everywhere,
        )
        .await
        .map_err(tab_failed))
    }

    async fn rename_tab(&self, cx: &Call, name: String) -> TabResult {
        let host = host(cx, "rename-tab")?;
        Ok(rename_tab(&host, &self.runtime_state, &name)
            .await
            .map_err(tab_failed))
    }

    async fn rename_tab_by_id(&self, cx: &Call, id: Uuid, name: String) -> TabResult {
        let host = host(cx, "rename-tab-by-id")?;
        Ok(rename_tab_by_id(&host, &self.runtime_state, id, &name)
            .await
            .map_err(tab_failed))
    }

    async fn kill_tab(&self, cx: &Call, target: String, force_local: bool) -> TabResult {
        let host = host(cx, "kill-tab")?;
        let selector = match parse_selector(&target) {
            Ok(selector) => selector,
            Err(reason) => return Ok(Err(tab_failed(reason))),
        };
        Ok(kill_tab(&host, &self.runtime_state, selector, force_local)
            .await
            .map_err(tab_failed))
    }

    async fn kill_all_tabs(&self, cx: &Call, force_local: bool) -> TabResult {
        let host = host(cx, "kill-all-tabs")?;
        Ok(
            kill_all_tabs(&host, &self.runtime_state, &Within::Everywhere, force_local)
                .await
                .map_err(tab_failed),
        )
    }

    async fn switch_tab(&self, cx: &Call, target: String) -> TabResult {
        let host = host(cx, "switch-tab")?;
        let selector = match parse_selector(&target) {
            Ok(selector) => selector,
            Err(reason) => return Ok(Err(tab_failed(reason))),
        };
        Ok(switch_tab(&host, &self.runtime_state, selector)
            .await
            .map_err(tab_failed))
    }

    async fn move_tab(
        &self,
        cx: &Call,
        source: Uuid,
        target: Uuid,
        placement: TabMovePlacement,
    ) -> TabResult {
        let host = host(cx, "move-tab")?;
        Ok(
            move_tab(&host, &self.runtime_state, source, target, placement)
                .await
                .map_err(tab_failed),
        )
    }
}

impl tabs_pane_moves_v1::v1::TabsPaneMovesV1 for TabsPlugin {
    async fn break_pane(
        &self,
        cx: &Call,
        session_id: Option<Uuid>,
        pane_id: Option<Uuid>,
        name: Option<String>,
        follow: bool,
    ) -> author::Result<Result<PaneMoved, TabError>> {
        let host = host(cx, "break-pane")?;
        let bound = self.attachments.bound_view(cx.caller_client_id());
        let broken = async {
            let session = pane_moves::source_session(&host, session_id).await?;
            let state = &self.runtime_state;
            let follow = follow.then_some(Subject::Caller);
            pane_moves::break_pane(&host, state, session, pane_id, name, follow, bound).await
        };
        Ok(broken.await.map_err(tab_failed))
    }

    async fn join_pane(
        &self,
        cx: &Call,
        session_id: Option<Uuid>,
        pane_id: Option<Uuid>,
        tab_id: Uuid,
        beside: Option<Uuid>,
        side: JoinSide,
        follow: bool,
    ) -> author::Result<Result<PaneMoved, TabError>> {
        let host = host(cx, "join-pane")?;
        let settings = self.settings();
        let joined = async {
            let session = pane_moves::source_session(&host, session_id).await?;
            let join = pane_moves::Join {
                from: pane_moves::pane_to_move(&host, session, pane_id, None).await?,
                tab: tab_id,
                beside,
                side,
                follow: follow.then_some(Subject::Caller),
            };
            pane_moves::join_pane(&host, &self.runtime_state, join, settings.as_ref()).await
        };
        Ok(joined.await.map_err(tab_failed))
    }

    async fn break_pane_from_shell(
        &self,
        cx: &Call,
        shell: ShellMove,
        name: Option<String>,
    ) -> author::Result<Result<PaneMoved, String>> {
        let host = host(cx, "break-pane-from-shell")?;
        Ok(pane_moves::break_from_shell(self, &host, shell, name).await)
    }

    async fn join_pane_from_shell(
        &self,
        cx: &Call,
        shell: ShellMove,
        target: String,
        beside: Option<Uuid>,
        side: JoinSide,
    ) -> author::Result<Result<PaneMoved, String>> {
        let host = host(cx, "join-pane-from-shell")?;
        Ok(pane_moves::join_from_shell(self, &host, shell, target, beside, side).await)
    }
}

/// The tab commands within one session. Each resolves the session first, so an
/// unknown or ambiguous one changes nothing.
impl tabs_session_commands::v1::TabsSessionCommands for TabsPlugin {
    async fn new_tab(&self, cx: &Call, session: Selector, name: Option<String>) -> TabResult {
        let host = host(cx, "new-tab")?;
        let bound = self.attachments.bound_view(cx.caller_client_id());
        let settings = self.settings();
        let created = async {
            let session = scope::resolve(&host, &session).await?;
            create_tab_with_settings(
                &host,
                &self.runtime_state,
                name,
                settings.as_ref(),
                bound,
                &Within::Runtime(session),
            )
            .await
        };
        Ok(created.await.map_err(tab_failed))
    }

    async fn kill_tab(
        &self,
        cx: &Call,
        session: Selector,
        target: String,
        force_local: bool,
    ) -> TabResult {
        let host = host(cx, "kill-tab")?;
        let killed = async {
            let session = scope::resolve(&host, &session).await?;
            let tab =
                scope::target(&host, Subject::Caller, &Within::Runtime(session), &target).await?;
            kill_tab(&host, &self.runtime_state, tab, force_local).await
        };
        Ok(killed.await.map_err(tab_failed))
    }

    async fn kill_all_tabs(&self, cx: &Call, session: Selector, force_local: bool) -> TabResult {
        let host = host(cx, "kill-all-tabs")?;
        let killed = async {
            let session = scope::resolve(&host, &session).await?;
            kill_all_tabs(
                &host,
                &self.runtime_state,
                &Within::Runtime(session),
                force_local,
            )
            .await
        };
        Ok(killed.await.map_err(tab_failed))
    }

    async fn switch_tab(&self, cx: &Call, session: Selector, target: String) -> TabResult {
        let host = host(cx, "switch-tab")?;
        let switched = async {
            let session = scope::resolve(&host, &session).await?;
            switch_tab_in(
                &host,
                Subject::Caller,
                &self.runtime_state,
                &Within::Runtime(session),
                &target,
            )
            .await
        };
        Ok(switched.await.map_err(tab_failed))
    }
}

impl tabs_client_commands::v1::TabsClientCommands for TabsPlugin {
    async fn act(
        &self,
        cx: &Call,
        client_id: Option<Uuid>,
        pane_id: Option<Uuid>,
        action: tabs_client_commands::ClientTabAction,
    ) -> author::Result<Result<tabs_client_commands::ClientTabAck, String>> {
        let host = host(cx, "act")?;
        Ok(subject::act(self, &host, client_id, pane_id, action).await)
    }
}

type ViewResult<T> = author::Result<Result<T, PersonalViewError>>;

impl tabs_personal_views::v1::TabsPersonalViews for TabsPlugin {
    async fn list_views(&self, cx: &Call) -> ViewResult<Vec<PersonalViewSummary>> {
        let host = host(cx, "list-views")?;
        Ok(personal_views::list_views_for_caller_with_states(
            &host,
            Some(tab_states(&self.runtime_state)),
        )
        .await)
    }

    async fn get_view(&self, cx: &Call, view_id: Uuid) -> ViewResult<PersonalView> {
        let host = host(cx, "get-view")?;
        Ok(personal_views::get_view_for_caller_with_states(
            &host,
            Some(tab_states(&self.runtime_state)),
            view_id,
        )
        .await)
    }

    async fn default_view(&self, cx: &Call) -> ViewResult<PersonalView> {
        let host = host(cx, "default-view")?;
        Ok(personal_views::default_view_for_caller_with_states(
            &host,
            Some(tab_states(&self.runtime_state)),
        )
        .await)
    }
}

impl TabsPlugin {
    async fn personal(
        &self,
        cx: &Call,
        operation: &str,
        mutation_id: Uuid,
        command: personal_views::Command,
    ) -> ViewResult<PersonalAck> {
        let host = host(cx, operation)?;
        Ok(self.personal_command(&host, mutation_id, command).await)
    }
}

impl tabs_personal_commands::v1::TabsPersonalCommands for TabsPlugin {
    async fn ensure_default(&self, cx: &Call, mutation_id: Uuid) -> ViewResult<PersonalAck> {
        self.personal(
            cx,
            "ensure-default",
            mutation_id,
            personal_views::Command::EnsureDefault,
        )
        .await
    }

    async fn create_view(
        &self,
        cx: &Call,
        mutation_id: Uuid,
        view_id: Uuid,
        name: String,
    ) -> ViewResult<PersonalAck> {
        self.personal(
            cx,
            "create-view",
            mutation_id,
            personal_views::Command::CreateView { view_id, name },
        )
        .await
    }

    async fn rename_view(
        &self,
        cx: &Call,
        mutation_id: Uuid,
        view_id: Uuid,
        expected_revision: u64,
        name: String,
    ) -> ViewResult<PersonalAck> {
        self.personal(
            cx,
            "rename-view",
            mutation_id,
            personal_views::Command::RenameView {
                view_id,
                expected_revision,
                name,
            },
        )
        .await
    }

    async fn delete_view(
        &self,
        cx: &Call,
        mutation_id: Uuid,
        view_id: Uuid,
        expected_revision: u64,
    ) -> ViewResult<PersonalAck> {
        self.personal(
            cx,
            "delete-view",
            mutation_id,
            personal_views::Command::DeleteView {
                view_id,
                expected_revision,
            },
        )
        .await
    }

    async fn set_default_view(
        &self,
        cx: &Call,
        mutation_id: Uuid,
        view_id: Uuid,
    ) -> ViewResult<PersonalAck> {
        self.personal(
            cx,
            "set-default-view",
            mutation_id,
            personal_views::Command::SetDefaultView { view_id },
        )
        .await
    }

    async fn initialize_workspace(
        &self,
        cx: &Call,
        mutation_id: Uuid,
        view_id: Uuid,
        expected_revision: u64,
        workspace_id: Uuid,
    ) -> ViewResult<PersonalAck> {
        self.personal(
            cx,
            "initialize-workspace",
            mutation_id,
            personal_views::Command::InitializeWorkspace {
                view_id,
                expected_revision,
                workspace_id,
            },
        )
        .await
    }

    async fn add_tab(
        &self,
        cx: &Call,
        mutation_id: Uuid,
        view_id: Uuid,
        expected_revision: u64,
        context_id: Uuid,
        before: Option<Uuid>,
    ) -> ViewResult<PersonalAck> {
        self.personal(
            cx,
            "add-tab",
            mutation_id,
            personal_views::Command::AddTab {
                view_id,
                expected_revision,
                context_id,
                before,
            },
        )
        .await
    }

    async fn remove_tab(
        &self,
        cx: &Call,
        mutation_id: Uuid,
        view_id: Uuid,
        expected_revision: u64,
        member_id: Uuid,
    ) -> ViewResult<PersonalAck> {
        self.personal(
            cx,
            "remove-tab",
            mutation_id,
            personal_views::Command::RemoveTab {
                view_id,
                expected_revision,
                member_id,
            },
        )
        .await
    }

    async fn move_tab(
        &self,
        cx: &Call,
        mutation_id: Uuid,
        view_id: Uuid,
        expected_revision: u64,
        member_id: Uuid,
        before: Option<Uuid>,
    ) -> ViewResult<PersonalAck> {
        self.personal(
            cx,
            "move-tab",
            mutation_id,
            personal_views::Command::MoveTab {
                view_id,
                expected_revision,
                member_id,
                before,
            },
        )
        .await
    }

    async fn set_label(
        &self,
        cx: &Call,
        mutation_id: Uuid,
        view_id: Uuid,
        expected_revision: u64,
        member_id: Uuid,
        label: Option<String>,
    ) -> ViewResult<PersonalAck> {
        self.personal(
            cx,
            "set-label",
            mutation_id,
            personal_views::Command::SetLabel {
                view_id,
                expected_revision,
                member_id,
                label,
            },
        )
        .await
    }
}

type AttachmentResult<T> = author::Result<Result<T, PersonalAttachmentError>>;

impl tabs_personal_attachment::v1::TabsPersonalAttachment for TabsPlugin {
    async fn current_binding(&self, cx: &Call) -> AttachmentResult<PersonalBinding> {
        let host = host(cx, "current-binding")?;
        let scope = self.attachment_scope(&host);
        Ok(self
            .attachments
            .current_binding(&scope.env(), cx.caller_client_id())
            .await)
    }

    async fn bind_view(
        &self,
        cx: &Call,
        view_id: Uuid,
        expected_binding_revision: u64,
    ) -> AttachmentResult<PersonalBinding> {
        let host = host(cx, "bind-view")?;
        let scope = self.attachment_scope(&host);
        Ok(self
            .attachments
            .bind_view(
                &scope.env(),
                cx.caller_client_id(),
                view_id,
                expected_binding_revision,
            )
            .await)
    }

    async fn select_member(
        &self,
        cx: &Call,
        member_id: Uuid,
        expected_binding_revision: u64,
    ) -> AttachmentResult<PersonalBinding> {
        let host = host(cx, "select-member")?;
        let client = cx.caller_client_id();
        let scope = self.attachment_scope(&host);
        // The ordinary tab switch: contexts selection for this client, which
        // records its visit.
        Ok(self
            .attachments
            .select_member(
                &scope.env(),
                client,
                member_id,
                expected_binding_revision,
                |context_id| self.switch_for(&host, context_id),
            )
            .await)
    }
}

impl tabs_personal_labels::v1::TabsPersonalLabels for TabsPlugin {
    async fn set_label(
        &self,
        cx: &Call,
        context_id: Uuid,
        label: Option<String>,
    ) -> AttachmentResult<PersonalAck> {
        let host = host(cx, "set-label")?;
        let scope = self.attachment_scope(&host);
        Ok(self
            .attachments
            .set_label(
                &scope.env(),
                cx.caller_client_id(),
                context_id,
                label.as_deref(),
            )
            .await)
    }
}

impl tabs_personal_actions::v1::TabsPersonalActions for TabsPlugin {
    async fn add_tab(&self, cx: &Call, context_id: Uuid) -> AttachmentResult<PersonalAck> {
        let host = host(cx, "add-tab")?;
        Ok(self
            .personal_action(
                &host,
                cx.caller_client_id(),
                context_id,
                PersonalAction::Add,
            )
            .await)
    }

    async fn open_tab(&self, cx: &Call, context_id: Uuid) -> AttachmentResult<PersonalAck> {
        let host = host(cx, "open-tab")?;
        Ok(self
            .personal_action(
                &host,
                cx.caller_client_id(),
                context_id,
                PersonalAction::Open,
            )
            .await)
    }

    async fn remove_tab(&self, cx: &Call, context_id: Uuid) -> AttachmentResult<PersonalAck> {
        let host = host(cx, "remove-tab")?;
        Ok(self
            .personal_action(
                &host,
                cx.caller_client_id(),
                context_id,
                PersonalAction::Remove,
            )
            .await)
    }

    async fn move_tab(
        &self,
        cx: &Call,
        context_id: Uuid,
        before: Option<Uuid>,
    ) -> AttachmentResult<PersonalAck> {
        let host = host(cx, "move-tab")?;
        Ok(self
            .personal_action(
                &host,
                cx.caller_client_id(),
                context_id,
                PersonalAction::Move { before },
            )
            .await)
    }
}
