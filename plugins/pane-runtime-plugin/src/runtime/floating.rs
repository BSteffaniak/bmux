//! Floating panes: where they are, whether they are shown, and which pane has
//! the focus with them around.
//!
//! A session has one focused pane, tiled or floating, and it is always one it
//! shows. A floating pane of every client or session (a shared one) may lie in
//! another session than the one a client sees it in, so its focus is that
//! client's own ([`SessionRuntimeHandle::shared_focus`]).

use super::{
    AttachFocusTarget, AttachScene, BTreeSet, ClientId,
    FloatingPaneRuntimeSummary, FloatingPaneScope, FloatingSurfaceRuntime, LayoutRect, Ordering,
    PaneLayoutNode, PaneResizeDirection, PaneResurrectionSnapshot, PaneRuntimeMeta, PaneSelector,
    PaneSplitDirection, Result, SessionId, SessionRuntimeHandle, SessionRuntimeManager, Uuid,
    layout_has_leaf, managed_idle, ordered_tiled_pane_ids, pane_launch_spec_from_command,
    reservations, resolve_pane_id_from_selector, scene_root_from_viewport,
};
use bmux_pane_runtime_state::{
    AttachViewport, FloatingGeometry, FloatingLength, FloatingPaneChange, FloatingPaneRequest,
    FloatingPanesToggled, FloatingPlacement,
};

/// The area of a session no client has sized yet.
const UNSIZED: LayoutRect = LayoutRect {
    x: 0,
    y: 0,
    w: 80,
    h: 24,
};

/// The area floating panes are placed in: that of the tiled panes.
pub(crate) fn area(viewport: Option<AttachViewport>) -> LayoutRect {
    viewport.map_or(UNSIZED, |viewport| scene_root_from_viewport(Some(viewport)))
}

/// Where a scene laid out in `shown_in` shows a pane whose own session has the
/// area `own`: at the place it was given, not where `own` has room for it.
pub(super) fn rect_in(
    surface: &FloatingSurfaceRuntime,
    own: LayoutRect,
    shown_in: LayoutRect,
) -> LayoutRect {
    if own == shown_in {
        return surface.rect;
    }
    let size = (surface.rect.w, surface.rect.h);
    surface.geometry.fit_sized(size, shown_in)
}

/// Whether the pane is of every client or session, not of one tab.
const fn is_shared(scope: FloatingPaneScope) -> bool {
    matches!(
        scope,
        FloatingPaneScope::ClientGlobal | FloatingPaneScope::ServerGlobal
    )
}

pub(super) fn summary(
    surface: &FloatingSurfaceRuntime,
    focused: Option<Uuid>,
) -> FloatingPaneRuntimeSummary {
    FloatingPaneRuntimeSummary {
        id: surface.id,
        pane_id: surface.pane_id,
        anchor_pane_id: surface.anchor_pane_id,
        context_id: surface.context_id,
        client_id: surface.client_id,
        rect: surface.rect,
        scope: surface.scope,
        layer: surface.layer,
        z: surface.z,
        visible: surface.visible,
        opaque: surface.opaque,
        accepts_input: surface.accepts_input,
        cursor_owner: focused == Some(surface.pane_id),
    }
}

/// Give the focus to the first of `wanted` that `scene` shows, or else to its
/// topmost pane.
pub(super) fn settle_scene_focus(
    scene: &mut AttachScene,
    wanted: impl IntoIterator<Item = Uuid>,
) {
    let takes_focus = |pane_id: Uuid| {
        scene.surfaces.iter().any(|surface| {
            surface.visible && surface.accepts_input && surface.pane_id == Some(pane_id)
        })
    };
    let topmost = || {
        scene
            .surfaces
            .iter()
            .enumerate()
            .filter(|(_, surface)| surface.visible && surface.accepts_input)
            .max_by_key(|(index, surface)| (surface.layer, surface.z, *index))
            .and_then(|(_, surface)| surface.pane_id)
    };
    let Some(pane_id) = wanted
        .into_iter()
        .find(|pane_id| takes_focus(*pane_id))
        .or_else(topmost)
    else {
        return;
    };
    for surface in &mut scene.surfaces {
        surface.cursor_owner = surface.pane_id == Some(pane_id);
    }
    scene.focus = AttachFocusTarget::Pane { pane_id };
}

/// What growing or shrinking a pane at `rect` by `cells` asks for.
fn resized(
    rect: LayoutRect,
    area: LayoutRect,
    direction: PaneResizeDirection,
    cells: u16,
) -> FloatingPlacement {
    let length = |cells| Some(FloatingLength::Cells(cells));
    let mut placement = FloatingPlacement::default();
    match direction {
        PaneResizeDirection::Increase => {
            placement.w = length(rect.w.saturating_add(cells));
            placement.h = length(rect.h.saturating_add(cells));
        }
        PaneResizeDirection::Decrease => {
            placement.w = length(rect.w.saturating_sub(cells));
            placement.h = length(rect.h.saturating_sub(cells));
        }
        PaneResizeDirection::Left => {
            let by = cells.min(rect.x.saturating_sub(area.x));
            placement.x = length(rect.x - by);
            placement.w = length(rect.w.saturating_add(by));
        }
        // The opposite edge stays, also of a pane in the middle.
        PaneResizeDirection::Right => {
            placement.x = length(rect.x);
            placement.w = length(rect.w.saturating_add(cells));
        }
        PaneResizeDirection::Up => {
            let by = cells.min(rect.y.saturating_sub(area.y));
            placement.y = length(rect.y - by);
            placement.h = length(rect.h.saturating_add(by));
        }
        PaneResizeDirection::Down => {
            placement.y = length(rect.y);
            placement.h = length(rect.h.saturating_add(cells));
        }
    }
    placement
}

impl SessionRuntimeHandle {
    fn is_tiled(&self, pane_id: Uuid) -> bool {
        self.layout_root
            .as_ref()
            .is_some_and(|layout| layout_has_leaf(layout, pane_id))
    }

    pub(super) fn is_floating(&self, pane_id: Uuid) -> bool {
        self.floating_surfaces
            .iter()
            .any(|surface| surface.pane_id == pane_id)
    }

    /// Whether the pane is a floating one of every client or session.
    pub(super) fn is_shared_pane(&self, pane_id: Uuid) -> bool {
        self.floating_surfaces
            .iter()
            .any(|surface| surface.pane_id == pane_id && is_shared(surface.scope))
    }

    /// The tiled pane that has the focus, or had it before a floating one. With
    /// one zoomed, that: it is all of the layout one can see.
    pub(super) fn tiled_focus(&self) -> Option<Uuid> {
        [Some(self.focused_pane_id), self.zoomed_pane_id]
            .into_iter()
            .flatten()
            .chain(self.focus_history.iter().rev().copied())
            .find(|pane_id| self.is_tiled(*pane_id))
            .or_else(|| ordered_tiled_pane_ids(self).first().copied())
    }

    /// Whether the floating pane belongs to this session's tab `context_id`.
    fn is_of_tab(&self, surface: &FloatingSurfaceRuntime, context_id: Option<Uuid>) -> bool {
        !is_shared(surface.scope)
            && self.panes.contains_key(&surface.pane_id)
            && match surface.scope {
                FloatingPaneScope::PerPane => surface
                    .anchor_pane_id
                    .is_some_and(|anchor| self.panes.contains_key(&anchor)),
                FloatingPaneScope::PerWindow => {
                    surface.context_id.is_none() || surface.context_id == context_id
                }
                _ => true,
            }
    }

    /// The topmost floating pane the tab shows that `accept`s the focus.
    pub(super) fn top_floating(
        &self,
        context_id: Option<Uuid>,
        accept: impl Fn(Uuid) -> bool,
    ) -> Option<Uuid> {
        self.floating_surfaces
            .iter()
            .enumerate()
            .filter(|(_, surface)| {
                surface.visible
                    && surface.accepts_input
                    && self.is_of_tab(surface, context_id)
                    && accept(surface.pane_id)
            })
            .max_by_key(|(index, surface)| (surface.layer.to_attach_layer(), surface.z, *index))
            .map(|(_, surface)| surface.pane_id)
    }

    /// The session's panes that can take the focus: tiled ones, then the
    /// floating ones it shows.
    pub(super) fn focusable_pane_ids(&self, context_id: Option<Uuid>) -> Vec<Uuid> {
        let mut pane_ids = ordered_tiled_pane_ids(self);
        pane_ids.extend(
            self.floating_surfaces
                .iter()
                .filter(|surface| {
                    surface.visible && surface.accepts_input && self.is_of_tab(surface, context_id)
                })
                .map(|surface| surface.pane_id),
        );
        pane_ids
    }

    /// Restore that the focus is on a pane the session shows, after panes were
    /// closed or hidden. A tab left with hidden panes only shows them again.
    pub(super) fn keep_focus_shown(&mut self, context_id: Option<Uuid>) {
        for attempt in 0..2 {
            if self.focusable_pane_ids(context_id).contains(&self.focused_pane_id) {
                return;
            }
            let next = self
                .top_floating(context_id, |_| true)
                .or_else(|| self.tiled_focus());
            if let Some(next) = next {
                self.set_focus(next);
                return;
            }
            if attempt == 0 {
                self.show_floating(context_id, true);
            }
        }
    }

    fn show_floating(&mut self, context_id: Option<Uuid>, visible: bool) {
        let of_tab = self
            .floating_surfaces
            .iter()
            .map(|surface| self.is_of_tab(surface, context_id))
            .collect::<Vec<_>>();
        for (surface, of_tab) in self.floating_surfaces.iter_mut().zip(of_tab) {
            if of_tab {
                surface.visible = visible;
            }
        }
    }

    /// Fit every floating pane into the session's area.
    pub(super) fn fit_floating(&mut self) {
        let area = area(self.attach_viewport);
        for surface in &mut self.floating_surfaces {
            surface.rect = surface.geometry.fit(area);
        }
    }

    /// The geometry of a new pane: in the middle, unless `placement` says
    /// otherwise, and beside the panes that are there already.
    fn new_geometry(&self, placement: FloatingPlacement) -> FloatingGeometry {
        let area = area(self.attach_viewport);
        let mut geometry = FloatingGeometry::new(placement, area);
        if placement.x.is_some() || placement.y.is_some() {
            return geometry;
        }
        for _ in 0..self.floating_surfaces.len() {
            let rect = geometry.fit(area);
            let covers = |surface: &FloatingSurfaceRuntime| {
                surface.visible && (surface.rect.x, surface.rect.y) == (rect.x, rect.y)
            };
            if !self.floating_surfaces.iter().any(covers) {
                break;
            }
            geometry.place(
                FloatingPlacement {
                    x: Some(FloatingLength::Cells(rect.x.saturating_add(2))),
                    y: Some(FloatingLength::Cells(rect.y.saturating_add(1))),
                    ..FloatingPlacement::default()
                },
                area,
            );
        }
        geometry
    }

    fn top_z(&self) -> i32 {
        self.floating_surfaces
            .iter()
            .map(|surface| surface.z.saturating_add(1))
            .max()
            .unwrap_or(0)
    }

    /// Change a pane for a caller whose session has the area `shown_in`.
    fn change(&mut self, pane_id: Uuid, change: FloatingPaneChange, shown_in: LayoutRect) {
        let own = area(self.attach_viewport);
        let others = self
            .floating_surfaces
            .iter()
            .filter(|surface| surface.pane_id != pane_id)
            .map(|surface| surface.z)
            .collect::<BTreeSet<_>>();
        let Some(surface) = self
            .floating_surfaces
            .iter_mut()
            .find(|surface| surface.pane_id == pane_id)
        else {
            return;
        };
        match change {
            FloatingPaneChange::Place(placement) => {
                let shown = rect_in(surface, own, shown_in);
                surface.geometry.place_shown(placement, shown, shown_in);
            }
            FloatingPaneChange::Raise | FloatingPaneChange::Focus { raise: true, .. } => {
                if let Some(highest) = others.last().filter(|z| **z >= surface.z) {
                    surface.z = highest.saturating_add(1);
                }
            }
            FloatingPaneChange::Focus { raise: false, .. } => {}
            FloatingPaneChange::Lower => {
                if let Some(lowest) = others.first().filter(|z| **z <= surface.z) {
                    surface.z = lowest.saturating_sub(1);
                }
            }
            FloatingPaneChange::Z(z) => surface.z = z,
            FloatingPaneChange::Layer(layer) => surface.layer = layer,
        }
        if matches!(change, FloatingPaneChange::Focus { .. }) {
            // The focus goes to a pane one can see.
            surface.visible = true;
        }
    }
}

impl SessionRuntimeManager {
    pub(super) fn create_floating_pane(
        &mut self,
        session_id: SessionId,
        request: FloatingPaneRequest,
    ) -> Result<FloatingPaneRuntimeSummary> {
        let _admission = managed_idle::admit(&self.host)?;
        reservations::check_authority(&self.host)?;
        let session = self.session(session_id)?;
        let target = resolve_pane_id_from_selector(
            session,
            &request.target.unwrap_or(PaneSelector::Active),
        )
        .unwrap_or(session.focused_pane_id);
        let shell = session
            .panes
            .get(&target)
            .map_or_else(|| self.shell.clone(), |pane| pane.meta.shell.clone());
        let name = request
            .name
            .or_else(|| Some(format!("floating-pane-{}", session.panes.len() + 1)));
        let clients = session.attached_clients.iter().copied().collect::<Vec<_>>();

        let pane_id = crate::ids::new_uuid();
        let handle = self.spawn_pane_runtime(
            session_id,
            PaneRuntimeMeta {
                id: pane_id,
                name,
                shell,
                launch: request
                    .command
                    .map(pane_launch_spec_from_command)
                    .transpose()?,
                resurrection: PaneResurrectionSnapshot::default(),
            },
            (24, 80),
        );
        for client_id in clients {
            if let Ok(mut output) = handle.output_buffer.lock() {
                output.register_client_at_tail(client_id);
            }
        }

        let scope = request.scope;
        let context_id = match scope {
            FloatingPaneScope::PerWindow => request
                .context_id
                .or_else(|| self.host.current_context_id_for_session(session_id)),
            _ => None,
        };
        let session = self.session_mut(session_id)?;
        let geometry = session.new_geometry(request.placement);
        let surface = FloatingSurfaceRuntime {
            id: crate::ids::new_uuid(),
            pane_id,
            anchor_pane_id: matches!(scope, FloatingPaneScope::PerPane)
                .then_some(request.anchor_pane_id.unwrap_or(target)),
            context_id,
            client_id: request
                .client_id
                .filter(|_| scope == FloatingPaneScope::ClientGlobal),
            rect: geometry.fit(area(session.attach_viewport)),
            geometry,
            scope,
            layer: request.layer,
            z: request.z.unwrap_or_else(|| session.top_z()),
            visible: true,
            opaque: true,
            accepts_input: true,
        };
        session.panes.insert(pane_id, handle);
        session.floating_surfaces.push(surface);
        self.register_pane_input(session_id, &self.runtimes[&session_id].panes[&pane_id]);
        self.change_floating_pane(
            session_id,
            pane_id,
            FloatingPaneChange::Focus {
                client: request.client_id,
                raise: false,
            },
        )
    }

    fn session(&self, session_id: SessionId) -> Result<&SessionRuntimeHandle> {
        self.runtimes
            .get(&session_id)
            .ok_or_else(|| bmux_error::err!("runtime not found for session {}", session_id.0))
    }

    fn session_mut(&mut self, session_id: SessionId) -> Result<&mut SessionRuntimeHandle> {
        self.runtimes
            .get_mut(&session_id)
            .ok_or_else(|| bmux_error::err!("runtime not found for session {}", session_id.0))
    }

    pub(super) fn list_floating_panes(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<FloatingPaneRuntimeSummary>> {
        let session = self.session(session_id)?;
        Ok(session
            .floating_surfaces
            .iter()
            .filter(|surface| session.panes.contains_key(&surface.pane_id))
            .map(|surface| summary(surface, Some(session.focused_pane_id)))
            .collect())
    }

    pub(super) fn shown_floating_panes(
        &self,
        session_id: SessionId,
        client: Option<ClientId>,
    ) -> Result<Vec<FloatingPaneRuntimeSummary>> {
        let session = self.session(session_id)?;
        let context_id = self.host.current_context_id_for_session(session_id);
        let shared = client.and_then(|client| self.shared_focus(session_id, client));
        let focused = shared.map_or(session.focused_pane_id, |(_, pane_id)| pane_id);
        let own = session
            .floating_surfaces
            .iter()
            .filter(|surface| surface.visible && session.is_of_tab(surface, context_id));
        let shown_in = area(session.attach_viewport);
        let shared = self.runtimes.iter().flat_map(|(owner, runtime)| {
            let own = area(runtime.attach_viewport);
            runtime
                .floating_surfaces
                .iter()
                .filter(move |surface| {
                    is_shared(surface.scope)
                        && runtime.panes.contains_key(&surface.pane_id)
                        && match surface.scope {
                            FloatingPaneScope::ClientGlobal => match surface.client_id {
                                Some(of) => client == Some(of),
                                None => *owner == session_id,
                            },
                            _ => true,
                        }
                })
                .map(move |surface| FloatingSurfaceRuntime {
                    rect: rect_in(surface, own, shown_in),
                    ..*surface
                })
        });
        Ok(own
            .copied()
            .chain(shared)
            .map(|surface| summary(&surface, Some(focused)))
            .collect())
    }

    /// The session that has the floating pane, if `session_id` may change it.
    pub(super) fn floating_owner(&self, session_id: SessionId, pane_id: Uuid) -> Result<SessionId> {
        if self.session(session_id)?.is_floating(pane_id) {
            return Ok(session_id);
        }
        self.runtimes
            .iter()
            .find(|(_, runtime)| runtime.is_shared_pane(pane_id))
            .map(|(owner, _)| *owner)
            .ok_or_else(|| bmux_error::err!("session {} has no floating pane {pane_id}", session_id.0))
    }

    pub(super) fn change_floating_pane(
        &mut self,
        session_id: SessionId,
        pane_id: Uuid,
        change: FloatingPaneChange,
    ) -> Result<FloatingPaneRuntimeSummary> {
        let owner = self.floating_owner(session_id, pane_id)?;
        let shown_in = area(self.session(session_id)?.attach_viewport);
        let runtime = self.session_mut(owner)?;
        runtime.change(pane_id, change, shown_in);
        let shared = runtime.is_shared_pane(pane_id);
        if let FloatingPaneChange::Focus { client, .. } = change {
            let session = self.session_mut(session_id)?;
            if shared {
                let caller = client.filter(|client| session.attached_clients.contains(client));
                let clients = caller.map_or_else(
                    || session.attached_clients.clone(),
                    |client| BTreeSet::from([client]),
                );
                for client in clients {
                    session.shared_focus.insert(client, pane_id);
                }
            } else {
                session.set_focus(pane_id);
            }
        }
        let runtime = self.session_mut(owner)?;
        runtime.fit_floating();
        let changed = runtime
            .floating_surfaces
            .iter()
            .find(|surface| surface.pane_id == pane_id)
            .map(|surface| summary(surface, Some(runtime.focused_pane_id)))
            .ok_or_else(|| bmux_error::err!("floating pane not found"))?;
        self.apply_stored_attach_viewport(owner);
        self.host.mark_snapshot_dirty();
        Ok(changed)
    }

    /// Resize a floating pane as `resize_pane` does a tiled one.
    pub(super) fn step_floating_size(
        &mut self,
        session_id: SessionId,
        pane_id: Uuid,
        direction: PaneResizeDirection,
        cells: u16,
    ) -> Result<()> {
        let owner = self.floating_owner(session_id, pane_id)?;
        let shown_in = area(self.session(session_id)?.attach_viewport);
        let runtime = self.session(owner)?;
        let own = area(runtime.attach_viewport);
        let placement = runtime
            .floating_surfaces
            .iter()
            .find(|surface| surface.pane_id == pane_id)
            .map_or_else(FloatingPlacement::default, |surface| {
                resized(rect_in(surface, own, shown_in), shown_in, direction, cells)
            });
        self.change_floating_pane(session_id, pane_id, FloatingPaneChange::Place(placement))
            .map(|_| ())
    }

    pub(super) fn toggle_floating_panes(
        &mut self,
        session_id: SessionId,
    ) -> Result<FloatingPanesToggled> {
        let context_id = self.host.current_context_id_for_session(session_id);
        let runtime = self.session_mut(session_id)?;
        let of_tab = runtime
            .floating_surfaces
            .iter()
            .filter(|surface| runtime.is_of_tab(surface, context_id))
            .collect::<Vec<_>>();
        if of_tab.is_empty() {
            return Ok(FloatingPanesToggled::Empty);
        }
        let toggled = if of_tab.iter().any(|surface| surface.visible) {
            let zoomed = of_tab
                .iter()
                .any(|surface| runtime.zoomed_pane_id == Some(surface.pane_id));
            let hidden_focus = of_tab
                .iter()
                .any(|surface| surface.pane_id == runtime.focused_pane_id);
            let next = runtime
                .tiled_focus()
                .ok_or_else(|| bmux_error::err!("the tab has only floating panes"))?;
            runtime.show_floating(context_id, false);
            if zoomed {
                runtime.zoomed_pane_id = None;
            }
            if hidden_focus {
                runtime.set_focus(next);
            }
            FloatingPanesToggled::Hidden
        } else {
            runtime.show_floating(context_id, true);
            if let Some(top) = runtime.top_floating(context_id, |_| true) {
                runtime.set_focus(top);
            }
            FloatingPanesToggled::Shown
        };
        self.apply_stored_attach_viewport(session_id);
        self.host.mark_snapshot_dirty();
        Ok(toggled)
    }

    pub(super) fn toggle_pane_floating(
        &mut self,
        session_id: SessionId,
        target: Option<PaneSelector>,
    ) -> Result<(Uuid, bool)> {
        let context_id = self.host.current_context_id_for_session(session_id);
        let runtime = self.session_mut(session_id)?;
        let pane_id =
            resolve_pane_id_from_selector(runtime, &target.unwrap_or(PaneSelector::Active))
                .ok_or_else(|| bmux_error::err!("target pane not found"))?;
        let floating = !runtime.is_floating(pane_id);
        if floating {
            if ordered_tiled_pane_ids(runtime).len() < 2 {
                bmux_error::bail!("the only tiled pane of a tab cannot float");
            }
            if let Some(layout) = &mut runtime.layout_root {
                let _ = layout.remove_leaf(pane_id);
            }
            let geometry = runtime.new_geometry(FloatingPlacement::default());
            runtime.floating_surfaces.push(FloatingSurfaceRuntime {
                id: crate::ids::new_uuid(),
                pane_id,
                anchor_pane_id: None,
                context_id,
                client_id: None,
                rect: geometry.fit(area(runtime.attach_viewport)),
                geometry,
                scope: FloatingPaneScope::PerWindow,
                layer: bmux_pane_runtime_state::FloatingPaneLayer::default(),
                z: runtime.top_z(),
                visible: true,
                opaque: true,
                accepts_input: true,
            });
        } else {
            let beside = runtime.tiled_focus();
            match (&mut runtime.layout_root, beside) {
                (Some(layout), Some(beside)) => {
                    if !layout.replace_leaf_with_split(
                        beside,
                        PaneSplitDirection::Vertical,
                        0.5,
                        pane_id,
                    ) {
                        bmux_error::bail!("failed to put the pane beside {beside}");
                    }
                }
                (layout, _) => *layout = Some(PaneLayoutNode::Leaf { pane_id }),
            }
            runtime
                .floating_surfaces
                .retain(|surface| surface.pane_id != pane_id);
        }
        runtime.zoomed_pane_id = None;
        runtime.set_focus(pane_id);
        self.apply_stored_attach_viewport(session_id);
        self.host.mark_snapshot_dirty();
        Ok((pane_id, floating))
    }

    pub(super) fn shared_focus(
        &self,
        session_id: SessionId,
        client: ClientId,
    ) -> Option<(SessionId, Uuid)> {
        let pane_id = *self.runtimes.get(&session_id)?.shared_focus.get(&client)?;
        let owner = self.floating_owner(session_id, pane_id).ok()?;
        let live = self.runtimes[&owner]
            .panes
            .get(&pane_id)
            .is_some_and(|pane| !pane.exited.load(Ordering::SeqCst));
        live.then_some((owner, pane_id))
    }

    pub(super) fn release_client_floating_panes(&mut self, client: ClientId) {
        for runtime in self.runtimes.values_mut() {
            runtime.shared_focus.remove(&client);
            for surface in &mut runtime.floating_surfaces {
                if surface.client_id == Some(client) {
                    surface.client_id = None;
                    self.host.mark_snapshot_dirty();
                }
            }
        }
    }
}

/// `client` attached to `runtime`: it gets the panes a client left there.
pub(super) fn claim_client_panes(runtime: &mut SessionRuntimeHandle, client: ClientId) {
    for surface in &mut runtime.floating_surfaces {
        if surface.scope == FloatingPaneScope::ClientGlobal && surface.client_id.is_none() {
            surface.client_id = Some(client);
        }
    }
}
