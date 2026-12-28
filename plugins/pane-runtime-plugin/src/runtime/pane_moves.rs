//! Moving running panes: to another place of their session's layout, or to another session.
//!
//! Whatever a pane has stays with it. Within a session only the layout tree changes. Between
//! sessions the pane's whole runtime ([`super::PaneRuntimeHandle`]) goes from one session's
//! panes to the other's in one step under the manager's lock, so that at every moment the pane
//! is in exactly one session, for input as for a snapshot. Its program, its output reader and
//! its other tasks run on and learn of their new session from [`super::PaneHome`].

use super::{
    PaneRuntimeCommand, PaneRuntimeHost, RemovedRuntime, SessionRuntimeHandle,
    SessionRuntimeManager, directional_focus, floating_pane_ids, layout_has_leaf,
    next_focus_after_close, ordered_pane_ids, ordered_tiled_pane_ids, viewport_owner,
    with_viewport_manager,
};
use bmux_attach_layout_protocol::{PaneFocusDirection, PaneSplitDirection};
use bmux_error::Result;
use bmux_pane_runtime_state::{NamedPaneLayout, PaneLayoutNode};
use bmux_session_models::{ClientId, SessionId};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use switchy_thread::sync::atomic::Ordering;
use switchy_uuid::Uuid;

/// How long a move waits for input that was typed before it to reach the pane's program. A
/// pane whose program takes longer does not move, as the rest of its input would be lost.
const QUEUED_INPUT_WAIT: Duration = Duration::from_millis(500);

pub(crate) const FLOATING_HAS_NO_PLACE: &str =
    "a floating pane has no place in the layout to exchange";

/// How [`arrange_panes`] places the panes of a layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Arrangement {
    /// As they are, with equal sizes.
    Equal,
    Named(NamedPaneLayout),
    /// In the named layout after the one they are in, or before it.
    Cycle {
        forward: bool,
    },
}

/// Where a pane goes in the layout of the session it joins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct JoinPlace {
    /// The pane to go beside: the session's focused one if none is given.
    pub(crate) beside: Option<Uuid>,
    pub(crate) direction: PaneSplitDirection,
    /// To the left of that pane or above it, instead of to the right or below.
    pub(crate) before: bool,
}

/// The session a pane goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Destination {
    /// A session that does not exist yet, whose only pane it becomes.
    New,
    Existing(JoinPlace),
}

/// A pane that is in another session now.
pub(crate) struct MovedPane {
    pub(crate) pane_id: Uuid,
    /// Whether it was the last pane of the session it left, which has ended. Holds whether
    /// clients were attached to that session.
    pub(crate) ended: Option<bool>,
    /// Whether it was a floating pane of every client or session, which others show too.
    pub(crate) shared: bool,
}

/// Run `operation` while no pane input, output subscription or snapshot sees the panes.
fn with_panes<R>(
    host: &PaneRuntimeHost,
    operation: impl FnOnce(&mut SessionRuntimeManager) -> Result<R>,
) -> Result<R> {
    with_viewport_manager(host, |manager| {
        let result = operation(manager);
        // Programs that ask hear that their pane gained or lost focus.
        manager.update_pane_focus();
        Ok(result)
    })
        .map_err(|error| bmux_error::err!("pane runtime unavailable: {error:?}"))?
}

/// Exchange the places of `pane` (or the focused one) and the pane on that side. The pane, and
/// whether there was one to exchange places with.
pub(crate) fn swap_pane(
    host: &PaneRuntimeHost,
    session_id: SessionId,
    pane: Option<Uuid>,
    side: PaneFocusDirection,
) -> Result<(Uuid, bool)> {
    with_panes(host, |manager| manager.swap_pane(session_id, pane, side))
}

/// Move every pane by one place. The focused pane, and whether any pane moved.
pub(crate) fn rotate_panes(
    host: &PaneRuntimeHost,
    session_id: SessionId,
    forward: bool,
) -> Result<(Uuid, bool)> {
    with_panes(host, |manager| {
        manager.change_layout(session_id, |layout| layout.rotate_leaves(forward))
    })
}

/// Place the panes as `arrangement` has it. The focused pane, and whether any pane moved.
pub(crate) fn arrange_panes(
    host: &PaneRuntimeHost,
    session_id: SessionId,
    arrangement: Arrangement,
) -> Result<(Uuid, bool)> {
    with_panes(host, |manager| {
        manager.change_layout(session_id, |layout| match arrangement {
            Arrangement::Equal => layout.equalize(),
            Arrangement::Named(named) => {
                let mut panes = Vec::new();
                layout.pane_order(&mut panes);
                if let Some(arranged) = named.arrange(&panes) {
                    *layout = arranged;
                }
            }
            Arrangement::Cycle { forward } => *layout = layout.next_named_layout(forward),
        })
    })
}

/// Move `pane` of `source` (or its focused one) to `target`, with the floating panes that belong
/// to it, and with `focus` give it the focus there. Everything is checked first: a move that
/// fails has changed nothing.
pub(crate) fn move_pane(
    host: &PaneRuntimeHost,
    source: SessionId,
    pane: Option<Uuid>,
    target: SessionId,
    destination: Destination,
    focus: bool,
) -> Result<MovedPane> {
    let ((pane_id, ended), shared) = with_panes(host, |manager| {
        let shared = manager.runtimes.get(&source).is_some_and(|runtime| {
            runtime.is_shared_pane(pane.unwrap_or(runtime.focused_pane_id))
        });
        let moved = manager.move_pane(source, pane, target, destination, focus)?;
        Ok((moved, shared))
    })?;
    tell_new_session(host, target);
    Ok(MovedPane {
        pane_id,
        ended: ended.map(|removed| !removed.handle.attached_clients.is_empty()),
        shared,
    })
}

/// The pane of `session` that has the focus.
pub(crate) fn focused_pane(host: &PaneRuntimeHost, session_id: SessionId) -> Result<Uuid> {
    with_panes(host, |manager| {
        Ok(manager.moving_session(session_id)?.focused_pane_id)
    })
}

/// Output, and images, that arrived while the panes moved may have been told only to the session
/// they left: tell the one they are in now of all of it.
fn tell_new_session(host: &PaneRuntimeHost, target: SessionId) {
    let told = with_panes(host, |manager| {
        Ok(manager.runtimes.get(&target).map_or_default(|runtime| {
            runtime
                .panes
                .values()
                .map(|pane| {
                    (
                        pane.meta.id,
                        pane.home.clone(),
                        switchy_thread::sync::Arc::clone(&pane.output_dirty),
                        #[cfg(feature = "image-registry")]
                        pane.image_dirty.load(Ordering::SeqCst),
                    )
                })
                .collect::<Vec<_>>()
        }))
    });
    for pane in told.unwrap_or_default() {
        #[cfg(feature = "image-registry")]
        let (pane_id, home, output, images) = pane;
        #[cfg(not(feature = "image-registry"))]
        let (pane_id, home, output) = pane;
        output.announce(host, &home, pane_id);
        #[cfg(feature = "image-registry")]
        if images {
            host.publish_pane_event(super::PaneEvent::ImageAvailable {
                session_id: home.session().0,
                pane_id,
            });
        }
    }
}

/// Wait until the input queued for `pane` of `session` (or its focused one) so far is written.
/// Input is written with the right to type into the session it was typed in, which the clients
/// of a session lose when its last pane leaves it.
///
/// # Errors
/// Returns an error while the pane's program does not take its input.
pub(crate) async fn settle_queued_input(
    host: &PaneRuntimeHost,
    session_id: SessionId,
    pane: Option<Uuid>,
) -> Result<()> {
    let (written, receipt) = switchy_thread::sync::mpsc::sync_channel(1);
    let queued = with_panes(host, |manager| {
        let session = manager.moving_session(session_id)?;
        let pane = pane.unwrap_or(session.focused_pane_id);
        Ok(session.panes.get(&pane).and_then(|pane| {
            let exited = switchy_thread::sync::Arc::clone(&pane.exited);
            let fence = PaneRuntimeCommand::InputFence(written);
            (!exited.load(Ordering::SeqCst) && pane.input_tx.send(fence).is_ok()).then_some(exited)
        }))
    });
    // The move itself says what is wrong with a pane that is not there.
    let Ok(Some(exited)) = queued else {
        return Ok(());
    };
    // Behind input that has stalled, the fence is dropped at once.
    let written =
        bmux_plugin_sdk::rt::spawn_blocking(move || receipt.recv_timeout(QUEUED_INPUT_WAIT))
            .await
            .is_ok_and(|received| received.is_ok());
    bmux_error::ensure!(
        written || exited.load(Ordering::SeqCst),
        "the program in the pane has not read all of its input yet, and the rest would be lost; \
         try again once it has"
    );
    Ok(())
}

impl SessionRuntimeManager {
    /// [`move_pane`] under the manager's lock. The pane, and the session it left if that has no
    /// pane now.
    #[allow(clippy::too_many_lines)] // One transaction: every check, then every change.
    pub(super) fn move_pane(
        &mut self,
        source: SessionId,
        pane: Option<Uuid>,
        target: SessionId,
        destination: Destination,
        focus: bool,
    ) -> Result<(Uuid, Option<RemovedRuntime>)> {
        bmux_error::ensure!(source != target, "the pane is in that tab already");
        let from = self.moving_session(source)?;
        let pane_id = pane.unwrap_or(from.focused_pane_id);
        bmux_error::ensure!(from.panes.contains_key(&pane_id), "target pane not found");
        let moving = std::iter::once(pane_id)
            .chain(
                from.floating_surfaces
                    .iter()
                    .filter(|surface| surface.anchor_pane_id == Some(pane_id))
                    .map(|surface| surface.pane_id)
                    .filter(|floating| *floating != pane_id),
            )
            .filter(|id| from.panes.contains_key(id))
            .collect::<BTreeSet<_>>();
        bmux_error::ensure!(
            !moving.iter().any(|id| from.panes[id]
                .execution
                .managed_program
                .load(Ordering::SeqCst)),
            "a program that runs in a session of its own cannot leave it"
        );
        let next_focus = from.layout_root.as_ref().and_then(|layout| {
            next_focus_after_close(layout, from.focused_pane_id, pane_id, from.attach_viewport)
        });

        // The session it goes to, as it will be.
        let (layout, clients) = match destination {
            Destination::New => {
                bmux_error::ensure!(
                    from.panes.len() > moving.len(),
                    "the pane is alone in its tab already"
                );
                bmux_error::ensure!(
                    !self.runtimes.contains_key(&target),
                    "runtime already exists for session {}",
                    target.0
                );
                (PaneLayoutNode::Leaf { pane_id }, BTreeSet::new())
            }
            Destination::Existing(place) => {
                let to = self.moving_session(target)?;
                (joined_layout(to, pane_id, place)?, to.attached_clients.clone())
            }
        };
        let moving_ids = moving.iter().copied().collect::<Vec<_>>();
        for client in &clients {
            if let Err(refusal) =
                crate::private_input::register_producers(&self.host, &moving_ids, client.0)
            {
                for client in &clients {
                    self.settle_producer(*client);
                }
                return Err(super::SessionRuntimeError::from(refusal).into());
            }
        }

        let context_id = self.host.current_context_id_for_session(source);

        // From here on nothing fails.
        let from = self.runtimes.get_mut(&source).expect("checked above");
        let viewport = from.attach_viewport;
        let left_clients = from.attached_clients.clone();
        let mut panes = BTreeMap::new();
        for id in &moving {
            panes.extend(from.panes.remove(id).map(|pane| (*id, pane)));
        }
        let anchored = from
            .floating_surfaces
            .extract_if(.., |surface| moving.contains(&surface.pane_id))
            // In the session it goes to, the pane itself has a place in the layout.
            .filter(|surface| surface.pane_id != pane_id)
            .collect::<Vec<_>>();
        // Of clients that show the pane no more, too: one that goes on to the session it is in
        // now finds what it captured. The others give it up with their next step
        // (`end_attach`).
        let pins = from
            .scrollback_pins
            .extract_if(.., |(_, id), _| moving.contains(id))
            .collect::<Vec<_>>();
        if let Some(layout) = &mut from.layout_root
            && layout_has_leaf(layout, pane_id)
        {
            from.zoomed_pane_id = None;
            if matches!(layout, PaneLayoutNode::Leaf { .. }) {
                from.layout_root = None;
            } else {
                layout.remove_leaf(pane_id);
            }
        }
        from.focus_history.retain(|id| !moving.contains(id));
        if moving.contains(&from.focused_pane_id)
            && let Some(next) = next_focus
                .filter(|id| from.panes.contains_key(id))
                .or_else(|| from.focus_history.last().copied())
                .or_else(|| ordered_pane_ids(from).first().copied())
        {
            from.set_focus(next);
        }
        if from.zoomed_pane_id.is_some_and(|id| moving.contains(&id)) {
            from.zoomed_pane_id = None;
        }
        from.keep_focus_shown(context_id);
        // A pane of every session has a place in one now.
        for runtime in self.runtimes.values_mut() {
            runtime.shared_focus.retain(|_, id| !moving.contains(id));
        }

        for pane in panes.values_mut() {
            pane.home.move_to(target);
            for client in left_clients.difference(&clients) {
                if let Ok(mut output) = pane.output_buffer.lock() {
                    output.unregister_client(*client);
                }
                if let Ok(mut replicas) = pane.frame_replicas.lock() {
                    replicas.remove(client);
                }
            }
            for client in clients.difference(&left_clients) {
                if let Ok(mut output) = pane.output_buffer.lock() {
                    output.register_client_at_tail(*client);
                }
            }
        }
        if destination == Destination::New {
            let runtime = only_pane(pane_id, viewport);
            self.runtimes.insert(target, runtime);
        }
        let to = self.runtimes.get_mut(&target).expect("checked above");
        to.panes.append(&mut panes);
        to.layout_root = Some(layout);
        to.zoomed_pane_id = None;
        to.floating_surfaces.extend(anchored);
        to.fit_floating();
        for (key, pin) in pins {
            to.next_scrollback_pin_id = to
                .next_scrollback_pin_id
                .max(pin.id.saturating_add(1));
            to.scrollback_pins.insert(key, pin);
        }
        if focus || !to.panes.contains_key(&to.focused_pane_id) {
            to.set_focus(pane_id);
        }
        for id in &moving {
            self.register_pane_input(target, &self.runtimes[&target].panes[id]);
        }
        for client in left_clients.difference(&clients) {
            self.settle_producer(*client);
        }

        let ended = if self.runtimes[&source].panes.is_empty() {
            Some(self.remove_runtime(source)?)
        } else {
            self.apply_stored_attach_viewport(source);
            None
        };
        // Also what a cell of the clients there measures, for the pane's images.
        self.apply_viewport_sizing(target, true);
        self.apply_stored_attach_viewport(target);
        self.host.note_pane_moved();
        self.host.mark_snapshot_dirty();
        Ok((pane_id, ended))
    }

    /// `client` types only into the panes of the sessions it is attached to.
    fn settle_producer(&self, client: ClientId) {
        let shown = self
            .runtimes
            .values()
            .filter(|runtime| runtime.attached_clients.contains(&client))
            .flat_map(|runtime| runtime.panes.keys().copied())
            .collect();
        crate::private_input::retain_producer(&self.host, client.0, &shown);
    }

    pub(super) fn swap_pane(
        &mut self,
        session_id: SessionId,
        pane: Option<Uuid>,
        side: PaneFocusDirection,
    ) -> Result<(Uuid, bool)> {
        let session = self.moving_session(session_id)?;
        let pane = pane.unwrap_or(session.focused_pane_id);
        bmux_error::ensure!(session.panes.contains_key(&pane), "target pane not found");
        bmux_error::ensure!(
            session
                .layout_root
                .as_ref()
                .is_some_and(|layout| layout_has_leaf(layout, pane)),
            "{FLOATING_HAS_NO_PLACE}"
        );
        let order = ordered_tiled_pane_ids(session);
        let place = order.iter().position(|id| *id == pane).unwrap_or(0);
        let other = match side {
            PaneFocusDirection::Next => order.get((place + 1) % order.len()).copied(),
            PaneFocusDirection::Prev => {
                order.get((place + order.len() - 1) % order.len()).copied()
            }
            PaneFocusDirection::Left
            | PaneFocusDirection::Right
            | PaneFocusDirection::Up
            | PaneFocusDirection::Down => directional_focus::pane_beside(session, pane, side),
        };
        let Some(other) = other else {
            return Ok((pane, false));
        };
        let (_, changed) = self.change_layout(session_id, |layout| {
            layout.swap_leaves(pane, other);
        })?;
        Ok((pane, changed))
    }

    /// Change the places of a session's tiled panes, all of which `change` keeps. A zoom hides
    /// where they are, so a change ends it. The focused pane, and whether anything changed.
    pub(super) fn change_layout(
        &mut self,
        session_id: SessionId,
        change: impl FnOnce(&mut PaneLayoutNode),
    ) -> Result<(Uuid, bool)> {
        let session = self
            .runtimes
            .get_mut(&session_id)
            .ok_or_else(|| bmux_error::err!("runtime not found for session {}", session_id.0))?;
        let focused = session.focused_pane_id;
        let Some(layout) = &mut session.layout_root else {
            return Ok((focused, false));
        };
        let mut changed = layout.clone();
        change(&mut changed);
        if changed == *layout {
            return Ok((focused, false));
        }
        *layout = changed;
        session.zoomed_pane_id = None;
        self.apply_stored_attach_viewport(session_id);
        self.host.mark_snapshot_dirty();
        Ok((focused, true))
    }

    fn moving_session(&self, session_id: SessionId) -> Result<&SessionRuntimeHandle> {
        self.runtimes
            .get(&session_id)
            .ok_or_else(|| bmux_error::err!("runtime not found for session {}", session_id.0))
    }
}

/// The layout of `session` once `pane` has its place there.
fn joined_layout(
    session: &SessionRuntimeHandle,
    pane: Uuid,
    place: JoinPlace,
) -> Result<PaneLayoutNode> {
    if let Some(beside) = place.beside {
        bmux_error::ensure!(
            session.panes.contains_key(&beside) && !floating_pane_ids(session).contains(&beside),
            "the pane to join is not in the layout of that tab"
        );
    }
    let Some(mut layout) = session.layout_root.clone() else {
        return Ok(PaneLayoutNode::Leaf { pane_id: pane });
    };
    let beside = place
        .beside
        .or_else(|| session.tiled_focus())
        .ok_or_else(|| bmux_error::err!("that tab has no pane to join"))?;
    bmux_error::ensure!(
        layout.replace_leaf_with_split(beside, place.direction, 0.5, pane),
        "the pane to join is not in the layout of that tab"
    );
    if place.before {
        layout.swap_leaves(beside, pane);
    }
    Ok(layout)
}

/// A session whose only tiled pane is `pane`, as large as the one it came from until a client
/// attaches.
fn only_pane(
    pane: Uuid,
    viewport: Option<bmux_pane_runtime_state::AttachViewport>,
) -> SessionRuntimeHandle {
    SessionRuntimeHandle {
        panes: BTreeMap::new(),
        layout_root: Some(PaneLayoutNode::Leaf { pane_id: pane }),
        focused_pane_id: pane,
        focus_history: Vec::new(),
        zoomed_pane_id: None,
        floating_surfaces: Vec::new(),
        attached_clients: BTreeSet::new(),
        shared_focus: BTreeMap::new(),
        scrollback_pins: BTreeMap::new(),
        next_scrollback_pin_id: 1,
        attach_viewport: viewport,
        attach_view_revision: 0,
        viewport_sizing: viewport_owner::ViewportSizing::default(),
        observer_projections: BTreeMap::new(),
    }
}
