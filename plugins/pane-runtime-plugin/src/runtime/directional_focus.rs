//! Which pane a move of focus to the left, right, up or down goes to.
//!
//! The pane on that side is a tiled pane that touches the edge of the pane the move
//! starts at: it covers cells just outside that edge. When several touch it, the one
//! focused last wins, as in tmux; before any was focused, the first in layout order.
//! With none there the edge is the layout's own, and focus stays.
//!
//! A floating pane covers the layout instead of being part of it, so a move never goes
//! to one. A move from one goes to the tiled pane beside its edge.

use super::{
    PaneFocusDirection, SessionRuntimeHandle, collect_layout_rects, ordered_tiled_pane_ids,
    scene_root_from_viewport,
};
use bmux_pane_runtime_state::LayoutRect;
use std::{cmp::Reverse, collections::BTreeMap};
use switchy_uuid::Uuid;

/// The layout's size while no client gives the session one, or one with fewer cells than
/// panes: large enough that every split of a deep layout still has cells on both sides.
const UNSIZED_LAYOUT_ROOT: LayoutRect = LayoutRect {
    x: 0,
    y: 0,
    w: 10_000,
    h: 10_000,
};

/// The pane beside the focused one, or `None` at the layout's edge (and for the
/// directions that go through the panes in order, which have no side).
pub(super) fn pane_beside_focused(
    runtime: &SessionRuntimeHandle,
    direction: PaneFocusDirection,
) -> Option<Uuid> {
    let focused = runtime.focused_pane_id;
    let root = runtime
        .attach_viewport
        .map_or(UNSIZED_LAYOUT_ROOT, |viewport| {
            scene_root_from_viewport(Some(viewport))
        });
    let rects_in = |root| {
        let mut rects = BTreeMap::new();
        if let Some(layout_root) = &runtime.layout_root {
            collect_layout_rects(layout_root, root, &mut rects);
        }
        rects
    };
    let mut rects = rects_in(root);
    // Every pane gets at least one cell, so without enough of them panes overlap, and
    // together cover more than there is.
    let area = |rect: &LayoutRect| u64::from(rect.w) * u64::from(rect.h);
    if rects.contains_key(&focused) && rects.values().map(area).sum::<u64>() != area(&root) {
        rects = rects_in(UNSIZED_LAYOUT_ROOT);
    }
    let from = if let Some(rect) = rects.get(&focused) {
        // Also while the pane is zoomed: the layout below the zoom counts.
        *rect
    } else {
        // Around a floating pane, a zoomed pane is all of the layout one can see.
        if let Some(zoomed) = runtime
            .zoomed_pane_id
            .filter(|zoomed| rects.contains_key(zoomed))
        {
            rects = BTreeMap::from([(zoomed, root)]);
        }
        runtime
            .floating_surfaces
            .iter()
            .find(|surface| surface.pane_id == focused)?
            .rect
    };
    ordered_tiled_pane_ids(runtime)
        .into_iter()
        .filter(|pane_id| *pane_id != focused)
        .filter(|pane_id| {
            rects
                .get(pane_id)
                .is_some_and(|rect| touches_edge(from, *rect, direction))
        })
        // The first of the minimum: layout order decides between panes never focused.
        .min_by_key(|pane_id| {
            Reverse(
                runtime
                    .focus_history
                    .iter()
                    .position(|focused_before| focused_before == pane_id),
            )
        })
}

/// Whether `candidate` covers cells just outside the edge of `from` on that side.
fn touches_edge(from: LayoutRect, candidate: LayoutRect, direction: PaneFocusDirection) -> bool {
    let columns = |rect: LayoutRect| (u32::from(rect.x), u32::from(rect.x) + u32::from(rect.w));
    let rows = |rect: LayoutRect| (u32::from(rect.y), u32::from(rect.y) + u32::from(rect.h));
    let covers = |(start, end): (u32, u32), cell: u32| start <= cell && cell < end;
    let overlap = |a: (u32, u32), b: (u32, u32)| a.0 < b.1 && b.0 < a.1;
    let covers_before = |span, start: u32| start.checked_sub(1).is_some_and(|cell| covers(span, cell));

    let same_rows = overlap(rows(from), rows(candidate));
    let same_columns = overlap(columns(from), columns(candidate));
    match direction {
        PaneFocusDirection::Left => {
            same_rows && covers_before(columns(candidate), columns(from).0)
        }
        PaneFocusDirection::Right => same_rows && covers(columns(candidate), columns(from).1),
        PaneFocusDirection::Up => same_columns && covers_before(rows(candidate), rows(from).0),
        PaneFocusDirection::Down => same_columns && covers(rows(candidate), rows(from).1),
        PaneFocusDirection::Next | PaneFocusDirection::Prev => false,
    }
}
