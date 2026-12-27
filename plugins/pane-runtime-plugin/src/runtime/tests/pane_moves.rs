//! Panes that change places in their session.

use super::*;
use bmux_pane_runtime_state::NamedPaneLayout;

fn order(manager: &SessionRuntimeManager, session_id: SessionId) -> Vec<Uuid> {
    ordered_tiled_pane_ids(&manager.runtimes[&session_id])
}

/// Where the pane is on the session's 120x40 screen, borders included.
fn place(manager: &SessionRuntimeManager, session_id: SessionId, pane: Uuid) -> [u16; 4] {
    let rect = manager.pane_outer_rect(session_id, pane).unwrap();
    [rect.x, rect.y, rect.w, rect.h]
}

/// What the pane's program was last told its size is.
fn told(manager: &SessionRuntimeManager, session_id: SessionId, pane: Uuid) -> (u16, u16) {
    *manager.runtimes[&session_id].panes[&pane]
        .last_requested_size
        .lock()
        .unwrap()
}

#[test]
fn a_swap_goes_where_focus_would_and_takes_focus_along() {
    use PaneFocusDirection::{Down, Left, Next, Prev, Right, Up};
    let (mut manager, session_id, [a, b, c]) = left_and_stacked_right();
    for (side, changed, expected) in [
        // At the edges nothing changes.
        (Left, false, [a, b, c]),
        (Up, false, [a, b, c]),
        (Right, true, [b, a, c]),
        (Down, true, [b, c, a]),
        (Down, false, [b, c, a]),
        (Left, true, [a, c, b]),
        // Around the end.
        (Prev, true, [b, c, a]),
        (Next, true, [a, c, b]),
        (Next, true, [c, a, b]),
    ] {
        let swapped = manager.swap_pane(session_id, None, side).unwrap();
        assert_eq!(swapped, (a, changed), "{side:?}");
        assert_eq!(order(&manager, session_id), expected, "{side:?}");
        assert_input_reaches(&manager, session_id, a);
    }
}

#[test]
fn a_swap_exchanges_sizes_and_tells_the_programs() {
    let (mut manager, session_id, [a, b, c]) = left_and_stacked_right();
    manager.apply_stored_attach_viewport(session_id);
    let places = [a, b, c].map(|pane| place(&manager, session_id, pane));
    let sizes = [a, b, c].map(|pane| told(&manager, session_id, pane));
    assert_ne!(sizes[0], sizes[1]);

    // Not the focused pane, which keeps its place and focus.
    manager
        .swap_pane(session_id, Some(b), PaneFocusDirection::Left)
        .unwrap();
    assert_eq!(
        [b, a, c].map(|pane| place(&manager, session_id, pane)),
        places
    );
    assert_eq!([b, a, c].map(|pane| told(&manager, session_id, pane)), sizes);
    assert_input_reaches(&manager, session_id, a);
}

#[test]
fn a_change_of_places_ends_a_zoom_and_none_keeps_it() {
    let (mut manager, session_id, [a, ..]) = left_and_stacked_right();
    manager.toggle_zoom(session_id).unwrap();
    let edge = manager.swap_pane(session_id, None, PaneFocusDirection::Left);
    assert_eq!(edge.unwrap(), (a, false));
    assert_eq!(manager.runtimes[&session_id].zoomed_pane_id, Some(a));
    let swapped = manager.swap_pane(session_id, None, PaneFocusDirection::Right);
    assert_eq!(swapped.unwrap(), (a, true));
    assert_eq!(manager.runtimes[&session_id].zoomed_pane_id, None);
}

#[test]
fn a_floating_or_unknown_pane_cannot_be_swapped() {
    let (mut manager, session_id, [a, b, c]) = left_and_stacked_right();
    let floating = crate::ids::new_uuid();
    let runtime = manager.runtimes.get_mut(&session_id).unwrap();
    runtime.panes.insert(floating, dummy_pane(floating));
    runtime.floating_surfaces = vec![floating_surface(floating, FloatingPaneScope::PerSession)];
    for pane in [floating, crate::ids::new_uuid()] {
        for side in [PaneFocusDirection::Next, PaneFocusDirection::Left] {
            manager
                .swap_pane(session_id, Some(pane), side)
                .unwrap_err();
        }
    }
    assert_eq!(order(&manager, session_id), [a, b, c]);
}

#[test]
fn a_rotation_and_an_arrangement_keep_focus_on_its_pane() {
    let (mut manager, session_id, [a, b, c]) = left_and_stacked_right();
    let rotated = manager.change_layout(session_id, |layout| layout.rotate_leaves(true));
    assert_eq!(rotated.unwrap(), (a, true));
    assert_eq!(order(&manager, session_id), [c, a, b]);
    assert_input_reaches(&manager, session_id, a);

    let columns = NamedPaneLayout::Columns.arrange(&[c, a, b]).unwrap();
    let arranged = manager.change_layout(session_id, |layout| *layout = columns.clone());
    assert_eq!(arranged.unwrap(), (a, true));
    assert_input_reaches(&manager, session_id, a);
    let widths = [c, a, b].map(|pane| place(&manager, session_id, pane)[2]);
    assert_eq!(widths.iter().sum::<u16>(), 120);
    assert!(widths.iter().all(|width| width.abs_diff(40) <= 1), "{widths:?}");
    let again = manager.change_layout(session_id, |layout| *layout = columns);
    assert_eq!(again.unwrap(), (a, false), "they are placed so already");
}

#[test]
fn one_pane_alone_has_no_other_place() {
    let pane = crate::ids::new_uuid();
    let (mut manager, session_id) = manager_with_layout(&[pane], leaf(pane));
    for side in [PaneFocusDirection::Next, PaneFocusDirection::Right] {
        let swapped = manager.swap_pane(session_id, None, side).unwrap();
        assert_eq!(swapped, (pane, false));
    }
    let next = manager.change_layout(session_id, |layout| *layout = layout.next_named_layout(true));
    assert_eq!(next.unwrap(), (pane, false));
}
