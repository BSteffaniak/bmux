//! Panes that change places in their session.

use super::super::pane_moves::{Destination, JoinPlace};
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

/// Two sessions: A, and B above C on the right; and D alone.
fn two_sessions() -> (SessionRuntimeManager, [SessionId; 2], [Uuid; 4]) {
    let (mut manager, source, [a, b, c]) = left_and_stacked_right();
    let target = SessionId(crate::ids::new_uuid());
    let d = crate::ids::new_uuid();
    manager.runtimes.insert(target, runtime_with_panes(&[d]));
    (manager, [source, target], [a, b, c, d])
}

const fn beside(pane: Option<Uuid>, direction: PaneSplitDirection, before: bool) -> Destination {
    Destination::Existing(JoinPlace {
        beside: pane,
        direction,
        before,
    })
}

const RIGHT: Destination = beside(None, PaneSplitDirection::Vertical, false);

/// Where each pane is that some session runs. Each is in one session only.
fn sessions_of(manager: &SessionRuntimeManager) -> BTreeMap<Uuid, SessionId> {
    let mut found = BTreeMap::new();
    for (session, runtime) in &manager.runtimes {
        let in_layout = ordered_tiled_pane_ids(runtime);
        let floating = floating_pane_ids(runtime);
        for (id, pane) in &runtime.panes {
            assert_eq!(found.insert(*id, *session), None);
            assert_ne!(in_layout.contains(id), floating.contains(id));
            assert_eq!(pane.meta.id, *id);
        }
        assert_eq!(in_layout.len() + floating.len(), runtime.panes.len());
        assert!(runtime.panes.contains_key(&runtime.focused_pane_id));
    }
    found
}

#[test]
fn a_joined_pane_goes_to_its_side_and_takes_the_focus_if_wanted() {
    use PaneSplitDirection::{Horizontal, Vertical};
    for (direction, before, focus) in [
        (Vertical, false, true),
        (Vertical, true, false),
        (Horizontal, false, false),
        (Horizontal, true, true),
    ] {
        let (mut manager, [source, target], [a, b, c, d]) = two_sessions();
        let to = beside(None, direction, before);
        let (moved, ended) = manager.move_pane(source, None, target, to, focus).unwrap();
        assert_eq!(moved, a);
        assert!(ended.is_none());
        assert_eq!(order(&manager, source), [b, c]);
        assert_eq!(
            order(&manager, target),
            if before { [a, d] } else { [d, a] }
        );
        assert_eq!(manager.runtimes[&target].panes[&a].home.session(), target);
        // B is next to where A was; the place A left is given to B and C.
        assert_input_reaches(&manager, source, b);
        assert_input_reaches(&manager, target, if focus { a } else { d });
        assert_eq!(place(&manager, source, b)[2], 120);
        let expected = match (direction, before) {
            (Vertical, _) => [if before { 0 } else { 60 }, 0, 60, 40],
            (Horizontal, _) => [0, if before { 0 } else { 20 }, 120, 20],
        };
        assert_eq!(place(&manager, target, a), expected);
        // Its program knows the size.
        assert_eq!(told(&manager, target, a), told(&manager, target, d));
        sessions_of(&manager);
        assert_eq!(manager.host.panes_moved(), 1);
    }
}

#[test]
fn the_session_the_last_pane_leaves_ends() {
    let (mut manager, [source, target], [a, .., d]) = two_sessions();
    let moved = manager.move_pane(target, None, source, RIGHT, true).unwrap();
    assert_eq!(moved.0, d);
    let ended = moved.1.expect("it had one pane");
    assert_eq!(ended.session_id, target);
    assert!(ended.handle.panes.is_empty());
    assert!(!manager.runtimes.contains_key(&target));
    // Beside the pane that had the focus.
    assert_eq!(order(&manager, source)[..2], [a, d]);
    let index = manager.pane_input_index.read().unwrap();
    assert_eq!(index[&d].session_id, source);
}

/// Closing a tab whose last pane just moved to another one succeeds, and the pane runs on.
#[switchy_async::test]
async fn ending_the_session_a_pane_has_left_leaves_the_pane() {
    let (mut manager, [source, target], [.., d]) = two_sessions();
    manager.host.attach_tokens = Some(bmux_attach_token_state::AttachTokenPort::local(Arc::new(
        AnyToken,
    )));
    let host = manager.host.clone();
    manager.move_pane(target, None, source, RIGHT, true).unwrap();
    let manager = Arc::new(Mutex::new(manager));
    host.install_runtime(|handles| {
        handles.session = Some(bmux_pane_runtime_state::SessionRuntimeManagerHandle::new(
            ServerSessionRuntimeAdapter::new(Arc::clone(&manager)),
        ));
    });
    let ended = crate::handlers::pane_commands::stop_session_runtime(&host, target).await;
    assert_eq!(ended.unwrap().session_id, target.0);
    assert_eq!(sessions_of(&manager.lock().unwrap())[&d], source);
}

#[test]
fn a_pane_broken_out_is_alone_in_a_session_of_that_size() {
    let (mut manager, [source, _], [a, b, c, _]) = two_sessions();
    let new = SessionId(crate::ids::new_uuid());
    manager.toggle_zoom(source).unwrap();
    manager
        .move_pane(source, Some(b), new, Destination::New, true)
        .unwrap();
    assert_eq!(order(&manager, new), [b]);
    assert_eq!(place(&manager, new, b), [0, 0, 120, 40]);
    assert_input_reaches(&manager, new, b);
    // The others show their new places, and the focus stays.
    assert_eq!(manager.runtimes[&source].zoomed_pane_id, None);
    assert_eq!(order(&manager, source), [a, c]);
    assert_input_reaches(&manager, source, a);
}

#[test]
fn a_move_that_is_refused_changes_nothing() {
    let (mut manager, [source, target], [a, b, c, d]) = two_sessions();
    let floating = crate::ids::new_uuid();
    let runtime = manager.runtimes.get_mut(&target).unwrap();
    runtime.panes.insert(floating, dummy_pane(floating));
    runtime.floating_surfaces = vec![floating_surface(floating, FloatingPaneScope::PerSession)];
    manager.runtimes[&source].panes[&c]
        .execution
        .managed_program
        .store(true, Ordering::SeqCst);
    let before = sessions_of(&manager);
    let unknown = crate::ids::new_uuid();
    let new = SessionId(crate::ids::new_uuid());
    let on_unknown = beside(Some(unknown), PaneSplitDirection::Vertical, false);
    let on_floating = beside(Some(floating), PaneSplitDirection::Vertical, false);
    for (from, pane, to, destination) in [
        (source, Some(b), source, RIGHT),
        (source, Some(unknown), target, RIGHT),
        (source, Some(d), target, RIGHT),
        (source, Some(c), target, RIGHT),
        (source, Some(b), target, on_unknown),
        (source, Some(b), target, on_floating),
        (source, Some(b), new, RIGHT),
        (new, None, target, RIGHT),
        (source, Some(b), target, Destination::New),
    ] {
        assert!(manager.move_pane(from, pane, to, destination, true).is_err());
        assert_eq!(sessions_of(&manager), before);
    }
    assert_input_reaches(&manager, source, a);
    assert_eq!(manager.host.panes_moved(), 0);

    // Alone, it has nothing to be broken out of.
    let (mut manager, session_id) = manager_with_layout(&[a], leaf(a));
    manager
        .move_pane(session_id, None, new, Destination::New, true)
        .err()
        .expect("the only pane");
}

#[test]
fn floating_panes_go_with_the_pane_they_belong_to_or_get_a_place() {
    let (mut manager, [source, target], [a, b, _, d]) = two_sessions();
    let [belongs, other] = [(); 2].map(|()| crate::ids::new_uuid());
    let runtime = manager.runtimes.get_mut(&source).unwrap();
    for (id, anchor) in [(belongs, a), (other, b)] {
        runtime.panes.insert(id, dummy_pane(id));
        runtime.floating_surfaces.push(FloatingSurfaceRuntime {
            anchor_pane_id: Some(anchor),
            ..floating_surface(id, FloatingPaneScope::PerPane)
        });
    }
    manager.move_pane(source, Some(a), target, RIGHT, true).unwrap();
    let found = sessions_of(&manager);
    assert_eq!([a, belongs, other].map(|id| found[&id]), [target, target, source]);
    assert_eq!(
        floating_pane_ids(&manager.runtimes[&target]),
        BTreeSet::from([belongs])
    );

    manager
        .move_pane(source, Some(other), target, RIGHT, false)
        .unwrap();
    assert_eq!(sessions_of(&manager)[&other], target);
    // Beside A, which has the focus.
    assert_eq!(order(&manager, target), [d, a, other]);
}

fn empty_pin(id: u64) -> ScrollbackPin {
    ScrollbackPin {
        capture_id: crate::ids::new_uuid(),
        id,
        grid: Arc::new(CapturedPinGrid {
            grid: bmux_terminal_grid::TerminalGrid::new(1, 1, GridLimits::default()).unwrap(),
            #[cfg(feature = "image-registry")]
            images: None,
            reservation: PinReservation::acquire(&Arc::new(AtomicUsize::new(0)), 0).unwrap(),
        }),
        total_scrolled_rows: 0,
        stream_end: 0,
        retained_bytes: 0,
    }
}

/// What a client captured of a pane is there when it goes on to the pane's session, and is given
/// up when it goes elsewhere.
#[test]
fn a_captured_scrollback_goes_along_and_waits_for_its_client() {
    let [follows, stays] = [(); 2].map(|()| ClientId(crate::ids::new_uuid()));
    let (mut manager, [source, target], [a, _, _, d]) = two_sessions();
    for client in [follows, stays] {
        manager.begin_attach(source, client).unwrap();
        for pane in [a, d] {
            let session = if pane == a { source } else { target };
            manager
                .runtimes
                .get_mut(&session)
                .unwrap()
                .scrollback_pins
                .insert((client, pane), empty_pin(5));
        }
    }
    manager.move_pane(source, Some(a), target, RIGHT, false).unwrap();
    let pinned = |manager: &SessionRuntimeManager, client| {
        manager.runtimes[&target]
            .scrollback_pins
            .contains_key(&(client, a))
    };
    assert!(pinned(&manager, follows) && pinned(&manager, stays));
    assert_eq!(manager.runtimes[&target].next_scrollback_pin_id, 6);

    manager.begin_attach(target, follows).unwrap();
    manager.end_attach(source, follows);
    assert!(pinned(&manager, follows));
    manager.end_attach(source, stays);
    assert!(!pinned(&manager, stays));
}

/// Output is read on from where each client is: a client of the other session, which shows the
/// pane from its snapshot on, starts at the end.
#[test]
fn a_moved_pane_is_read_by_the_clients_of_its_new_session() {
    let [old, new, both] = [(); 3].map(|()| ClientId(crate::ids::new_uuid()));
    let (mut manager, [source, target], [a, ..]) = two_sessions();
    for client in [old, both] {
        manager.begin_attach(source, client).unwrap();
    }
    for client in [new, both] {
        manager.begin_attach(target, client).unwrap();
    }
    manager.runtimes[&source].panes[&a]
        .output_buffer
        .lock()
        .unwrap()
        .push_chunk(b"before");
    manager.move_pane(source, Some(a), target, RIGHT, true).unwrap();
    let output = manager.runtimes[&target].panes[&a]
        .output_buffer
        .lock()
        .unwrap();
    assert_eq!(output.cursors.get(&old), None);
    assert_eq!(output.cursors.get(&new), Some(&6));
    assert_eq!(output.cursors.get(&both), Some(&0));
}

/// With floating panes: the tab left behind shows one, hidden or not, and one that goes along
/// fits the screen it comes to. Nobody has the pane as one of every session any more.
#[test]
fn a_move_leaves_the_focus_on_a_pane_that_is_shown() {
    let (mut manager, [source, target], [.., d]) = two_sessions();
    let [hidden, belongs] = [(); 2].map(|()| crate::ids::new_uuid());
    let runtime = manager.runtimes.get_mut(&target).unwrap();
    for (id, anchor, visible) in [(hidden, None, false), (belongs, Some(d), true)] {
        runtime.panes.insert(id, dummy_pane(id));
        runtime.floating_surfaces.push(FloatingSurfaceRuntime {
            anchor_pane_id: anchor,
            visible,
            geometry: FloatingGeometry::at(
                LayoutRect { x: 100, y: 30, w: 80, h: 30 },
                LayoutRect { x: 0, y: 0, w: 200, h: 80 },
            ),
            ..floating_surface(
                id,
                if anchor.is_some() {
                    FloatingPaneScope::PerPane
                } else {
                    FloatingPaneScope::PerSession
                },
            )
        });
    }
    let client = ClientId(crate::ids::new_uuid());
    runtime.shared_focus.insert(client, belongs);
    let (_, ended) = manager.move_pane(target, Some(d), source, RIGHT, true).unwrap();
    assert!(ended.is_none());
    let left = &manager.runtimes[&target];
    assert_eq!(left.focused_pane_id, hidden);
    assert!(left.floating_surfaces[0].visible);
    assert!(left.shared_focus.is_empty());
    let along = manager.runtimes[&source].floating_surfaces[0].rect;
    assert!(along.x + along.w <= 120 && along.y + along.h <= 40, "{along:?}");
}

/// Tiled, floated and moved again: a pane is in one place only.
#[test]
fn a_floated_pane_moves_and_a_moved_pane_floats() {
    let (mut manager, [source, target], [a, .., d]) = two_sessions();
    let pane = Some(PaneSelector::ById(a));
    assert_eq!(manager.toggle_pane_floating(source, pane).unwrap(), (a, true));
    manager.move_pane(source, None, target, RIGHT, true).unwrap();
    assert_eq!(order(&manager, target), [d, a]);
    assert_eq!(manager.runtimes[&target].floating_surfaces.len(), 0);
    assert_eq!(manager.toggle_pane_floating(target, None).unwrap(), (a, true));
    sessions_of(&manager);
    manager.close_pane(target, None).unwrap();
    assert_eq!(manager.runtimes[&target].focused_pane_id, d);
}
