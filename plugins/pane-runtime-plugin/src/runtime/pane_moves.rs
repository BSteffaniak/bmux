//! Moving running panes: to another place of their session's layout. Whatever a pane has stays
//! with it, since only the layout tree changes and the pane's own runtime is not touched.

use super::{
    PaneRuntimeHost, SessionRuntimeHandle, SessionRuntimeManager, directional_focus,
    layout_has_leaf, ordered_tiled_pane_ids, with_viewport_manager,
};
use bmux_attach_layout_protocol::PaneFocusDirection;
use bmux_error::Result;
use bmux_pane_runtime_state::{NamedPaneLayout, PaneLayoutNode};
use bmux_session_models::SessionId;
use switchy_uuid::Uuid;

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

/// Run `operation` while no pane input, output subscription or snapshot sees the panes.
fn with_panes<R>(
    host: &PaneRuntimeHost,
    operation: impl FnOnce(&mut SessionRuntimeManager) -> Result<R>,
) -> Result<R> {
    with_viewport_manager(host, |manager| Ok(operation(manager)))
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

impl SessionRuntimeManager {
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
            "a floating pane has no place in the layout to exchange"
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
