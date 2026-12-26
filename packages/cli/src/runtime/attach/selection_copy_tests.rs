//! Copying selections that reach beyond the screen, and dragging them past its edges: what the
//! attach view does around the read, which `history_copy` tests itself.
use super::super::history_copy::Copied;
use super::attach_failure_tests::{Reply, scripted_client};
use super::tests::attach_view_state_with_scrollback_fixture;
use super::*;
use bmux_attach_pipeline::{CapturedHistoryAnchor, ScrollbackCapture};

const CLIPBOARD: Destination = Destination {
    clipboard: true,
    primary: false,
};

/// Run `act` where the host's clipboard is a list, and return what was copied.
fn with_clipboard(act: impl FnOnce()) -> Vec<String> {
    let copied = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&copied);
    let callback: NativeClipboardCallback = Arc::new(Mutex::new(Box::new(move |request| {
        if let NativeClipboardRequest::WriteText(text) = request {
            seen.lock().unwrap().push(text);
        }
        Ok(None)
    })));
    let scope = NativeAttachScope {
        clipboard: Some(callback),
        ..NativeAttachScope::default()
    };
    NATIVE_ATTACH.sync_scope(scope, act);
    std::mem::take(&mut *copied.lock().unwrap())
}

fn text_rows(rows: usize) -> Vec<bmux_terminal_grid::PhysicalRow> {
    let mut buffer = PaneRenderBuffer {
        terminal_grid: bmux_terminal_grid::TerminalGridStream::new(
            20,
            u16::try_from(rows).unwrap(),
            bmux_terminal_grid::GridLimits::default(),
        )
        .unwrap(),
        ..PaneRenderBuffer::default()
    };
    let text = (0..rows)
        .map(|row| format!("row {row}"))
        .collect::<Vec<_>>();
    bmux_attach_pipeline::render::append_pane_output(&mut buffer, text.join("\r\n").as_bytes());
    buffer.terminal_grid.grid().display_rows(0, rows)
}

fn window(offset: usize, capture: Option<Uuid>) -> PaneScrollbackWindow {
    PaneScrollbackWindow {
        screen_rows: 4,
        images: Vec::new(),
        projection_width: 7,
        row_anchors: capture.map_or_else(Vec::new, |capture_id| {
            (0..4)
                .map(|row| CapturedHistoryAnchor {
                    capture_id,
                    line_index: u32::try_from(1000 - offset).unwrap() + row,
                    column: 0,
                })
                .collect()
        }),
        palette: bmux_terminal_grid::StylePalette::default(),
        scrollback_offset: offset,
        max_scrollback_offset: 1000,
        total_scrolled_rows: 1000,
        rows: text_rows(4),
    }
}

/// A view that selected from the bottom of the pane up to 500 rows above, and its server.
fn selected_view(
    frozen: bool,
) -> (
    AttachViewState,
    Uuid,
    switchy_async::sync::mpsc::BoundedReceiver<bmux_plugin::AsyncServiceRequest>,
) {
    let mut state = attach_view_state_with_scrollback_fixture();
    let (sender, requests) = switchy_async::sync::mpsc::channel(1);
    state.async_services = Some(bmux_plugin::AsyncServiceClient::bind(1, sender).unwrap());
    let pane = state.focused_pane_id().unwrap();
    assert!(enter_attach_scrollback(&mut state));
    let capture = frozen.then(|| Uuid::from_u128(7));
    if let Some(identity) = capture {
        state.scrollback_for_mut(pane).unwrap().pin = Some(ScrollbackPin {
            capture: Some(ScrollbackCapture {
                identity,
                lines: 1000,
                truncated: false,
                width: 7,
                height: 4,
            }),
            pin_id: 3,
            total_scrolled_rows: 1000,
            max_scrollback_offset: 1000,
            stream_end: 0,
            created_epoch_secs: 0,
        });
    }
    publish_scrollback_window(&mut state, pane, window(0, capture));
    let view = state.scrollback_for_mut(pane).unwrap();
    view.cursor = AttachScrollbackCursor { row: 2, col: 3 };
    assert!(begin_attach_selection(&mut state));
    state.request_scroll_offset(pane, 500);
    publish_scrollback_window(&mut state, pane, window(500, capture));
    (state, pane, requests)
}

fn status(state: &AttachViewState) -> &str {
    state.transient_status.as_deref().unwrap_or_default()
}

#[switchy_async::test]
async fn copying_past_the_screen_reads_the_history_without_waiting() {
    for frozen in [false, true] {
        let (mut state, _, mut requests) = selected_view(frozen);
        let copied = with_clipboard(|| {
            copy_attach_selection_at(&mut state, false, Instant::now());
        });
        assert_eq!(
            copied, [""; 0],
            "nothing is copied before all of it is read"
        );
        assert_eq!(status(&state), ATTACH_SELECTION_COPYING_STATUS);
        assert!(requests.recv().await.is_some());
        let read = Copied {
            text: "all of it".into(),
            rows: 503,
            ..Copied::default()
        };
        let copied = with_clipboard(|| {
            finish_history_copy(&mut state, Ok(read), Instant::now());
        });
        assert_eq!(copied, ["all of it"]);
        assert_eq!(status(&state), ATTACH_SELECTION_COPIED_STATUS);
        assert!(state.selection_active());
    }
}

#[switchy_async::test]
async fn a_partial_or_failed_copy_is_not_called_copied() {
    let (mut state, _, _requests) = selected_view(false);
    let mut finish = |outcome| {
        let copied = with_clipboard(|| {
            copy_attach_selection_at(&mut state, false, Instant::now());
            finish_history_copy(&mut state, outcome, Instant::now());
        });
        (copied, status(&state).to_string())
    };
    let part = Copied {
        text: "part".into(),
        rows: 400,
        dropped: true,
        limited: false,
    };
    let (copied, said) = finish(Ok(part));
    assert_eq!(copied, ["part"]);
    assert_eq!(said, "copied only 400 lines: older history was dropped");
    let gone = Copied {
        dropped: true,
        ..Copied::default()
    };
    let (copied, said) = finish(Ok(gone));
    assert_eq!(copied, [""; 0]);
    assert_eq!(said, "nothing copied: older history was dropped");
    let (copied, said) = finish(Err("the pane was resized".into()));
    assert_eq!(copied, [""; 0]);
    assert_eq!(said, "nothing copied: the pane was resized");
}

/// Copying and leaving at once: the capture stays with the server until the copy has read it.
#[switchy_async::test]
async fn leaving_a_frozen_view_frees_its_capture_after_the_copy() {
    let refuse = || Reply::Error(bmux_ipc::ErrorCode::InvalidRequest, "refused");
    let (mut client, operations) = scripted_client(
        vec![refuse(), refuse()],
        bmux_test_support::wait::HANG_GUARD,
    )
    .await;
    let freed = || {
        let operations = operations.lock().unwrap();
        operations
            .iter()
            .filter(|operation| *operation == "attach-pane-scrollback-unpin")
            .count()
    };
    let (mut state, pane, mut requests) = selected_view(true);
    with_clipboard(|| confirm_attach_scrollback_at(&mut state, Instant::now()));
    assert!(!state.scrollback_active_for(pane), "left at once");
    free_left_scrollback(&mut client, &mut state).await;
    assert_eq!(freed(), 0);
    let read = requests.recv().await.expect("a read of the capture");
    assert!(!read.is_cancelled());

    let read = Copied {
        text: "frozen".into(),
        rows: 503,
        ..Copied::default()
    };
    let copied = with_clipboard(|| finish_history_copy(&mut state, Ok(read), Instant::now()));
    assert_eq!(copied, ["frozen"]);
    free_left_scrollback(&mut client, &mut state).await;
    assert_eq!(freed(), 1);
    assert_eq!(state.left_scrollback_pins.len(), 0);
}

#[switchy_async::test]
async fn leaving_the_session_stops_the_copy_and_says_so() {
    let (mut state, _, mut requests) = selected_view(true);
    with_clipboard(|| copy_attach_selection_at(&mut state, true, Instant::now()));
    let read = requests.recv().await.expect("a read");
    state.attached_id = Uuid::new_v4();
    stop_copy_of_left_session(&mut state, Instant::now());
    switchy_async::task::yield_now().await;
    assert!(read.is_cancelled());
    assert_eq!(status(&state), "nothing copied: the session was left");
    assert!(state.history_copy.is_none());
}

/// Copying right after scrolling: the selection ends where the view is going.
#[switchy_async::test]
async fn a_copy_waits_for_the_view_to_be_scrolled() {
    let (mut state, pane, _requests) = selected_view(false);
    state.request_scroll_offset(pane, 600);
    copy_attach_selection_at(&mut state, true, Instant::now());
    settle_deferred_copy(&mut state, Instant::now());
    assert!(state.history_copy.is_none());
    assert!(state.scrollback_active_for(pane));

    publish_scrollback_window(&mut state, pane, window(600, None));
    settle_deferred_copy(&mut state, Instant::now());
    assert!(state.history_copy.is_some());
    assert!(!state.scrollback_active_for(pane));

    let (mut state, pane, _requests) = selected_view(false);
    state.request_scroll_offset(pane, 600);
    copy_attach_selection_at(&mut state, true, Instant::now());
    state.exit_scrollback_for(pane);
    settle_deferred_copy(&mut state, Instant::now());
    assert_eq!(state.deferred_copy, None);
    assert_eq!(status(&state), "nothing copied: the selection is gone");
}

/// The cursor moves the view past the edge itself; its rows arrive later all the same.
#[switchy_async::test]
async fn a_copy_waits_for_rows_the_cursor_moved_to() {
    let moved = || {
        let (mut state, pane, requests) = selected_view(false);
        state.scrollback_for_mut(pane).unwrap().cursor.row = 0;
        move_attach_scrollback_cursor_vertical(&mut state, -6);
        assert_eq!(state.scrollback_for(pane).unwrap().offset, 506);
        state.scrollback_fetch = Some(super::super::scrollback_fetch::Fetch {
            prefetch: false,
            request: super::super::scrollback_fetch::Request {
                session: state.attached_id,
                pane,
                pin: None,
                boundary: None,
                offset: 506,
                width: 7,
                rows: 4,
                total: Some(1000),
                anchor: None,
                delta: 0,
            },
            task: switchy_async::task::spawn(std::future::pending()),
        });
        with_clipboard(|| copy_attach_selection_at(&mut state, true, Instant::now()));
        settle_deferred_copy(&mut state, Instant::now());
        assert!(state.history_copy.is_none());
        assert!(state.scrollback_active_for(pane));
        state.scrollback_fetch = None;
        (state, pane, requests)
    };
    let (mut state, pane, _requests) = moved();
    publish_scrollback_window(&mut state, pane, window(506, None));
    let bounds = attach_selection_bounds(&state).unwrap();
    assert_eq!(bounds.0.line, 494, "up to where the cursor went");
    settle_deferred_copy(&mut state, Instant::now());
    assert!(state.history_copy.is_some());
    assert!(!state.scrollback_active_for(pane));

    // The rows could not be read: what is shown is copied, and nothing waits for ever.
    let (mut state, _, _requests) = moved();
    settle_deferred_copy(&mut state, Instant::now());
    assert_eq!(state.deferred_copy, None);
    assert!(state.history_copy.is_some());
}

/// Paging where the view cannot go leaves nothing to wait for: the cursor scrolls the view as
/// ever, and a copy is made.
#[switchy_async::test]
async fn paging_past_the_end_does_not_hold_up_a_copy() {
    // At the newest row and at the oldest.
    for (offset, page, cursor_row, moves, reached) in [
        (0, RuntimeAction::ScrollDownPage, 0, -2, 2),
        (1000, RuntimeAction::ScrollUpPage, 3, 2, 998),
    ] {
        let (mut state, pane, _requests) = selected_view(false);
        clear_attach_selection_at(&mut state, false, Instant::now());
        state.request_scroll_offset(pane, offset);
        publish_scrollback_window(&mut state, pane, window(offset, None));

        handle_attach_ui_action_at(&page, &mut state, Instant::now());
        state.scrollback_for_mut(pane).unwrap().cursor.row = cursor_row;
        assert!(begin_attach_selection(&mut state));
        move_attach_scrollback_cursor_vertical(&mut state, moves);
        assert_eq!(state.requested_scroll_offset(pane), Some(reached));
        publish_scrollback_window(&mut state, pane, window(reached, None));

        // Paged again, and nothing is being read.
        state.request_scroll_offset(pane, reached);
        move_attach_scrollback_cursor_vertical(&mut state, moves.signum());
        let copied = with_clipboard(|| {
            copy_attach_selection_at(&mut state, false, Instant::now());
        });
        assert_eq!(state.deferred_copy, None);
        assert_eq!(copied.len(), 1);
        assert_eq!(status(&state), ATTACH_SELECTION_COPIED_STATUS);
    }
}

/// At another height the selection's line number names another row, so it goes, as when the
/// terminal is resized. A frozen view keeps its own.
#[switchy_async::test]
async fn a_live_selection_goes_when_a_layout_change_resizes_its_pane() {
    for frozen in [false, true] {
        let (mut state, pane, _requests) = selected_view(frozen);
        state.request_scroll_offset(pane, 600);
        copy_attach_selection_at(&mut state, false, Instant::now());
        let mut resized = window(600, frozen.then(|| Uuid::from_u128(7)));
        if !frozen {
            resized.screen_rows = 14;
        }
        publish_scrollback_window(&mut state, pane, resized);
        assert_eq!(state.selection_active_for(pane), frozen);
        settle_deferred_copy(&mut state, Instant::now());
        assert_eq!(state.history_copy.is_some(), frozen);
        if !frozen {
            assert_eq!(status(&state), "nothing copied: the selection is gone");
        }
    }
}

#[test]
fn without_a_history_route_only_the_screen_is_copied_and_that_is_said() {
    let (mut state, _, _requests) = selected_view(false);
    state.async_services = None;
    let copied = with_clipboard(|| {
        copy_attach_selection_at(&mut state, false, Instant::now());
    });
    assert_eq!(copied, [" 2\nrow 3"]);
    assert_eq!(
        status(&state),
        "copied only what is on screen: the rest of the history cannot be read"
    );
}

/// Another selection's primary text does not cancel a copy the user asked for.
#[switchy_async::test]
async fn selecting_elsewhere_keeps_a_copy_under_way() {
    let (mut state, _, _requests) = selected_view(false);
    copy_attach_selection_at(&mut state, false, Instant::now());
    let primary = Destination {
        clipboard: false,
        primary: true,
    };
    copy_attach_selection_to(&mut state, primary, false, Instant::now());
    let running = state.history_copy.as_ref().map(|copy| copy.destination);
    assert_eq!(running, Some(CLIPBOARD));
}

fn mouse(kind: MouseEventKind, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column: 3,
        row,
        modifiers: KeyModifiers::empty(),
    }
}

/// The fixture's pane has its content in the terminal rows 1 to 4.
#[switchy_async::test]
async fn dragging_past_an_edge_scrolls_at_a_bounded_speed() {
    let (mut state, pane, _requests) = selected_view(false);
    let start = Instant::now();
    assert!(maybe_begin_attach_mouse_selection_drag(
        &mut state,
        Some(pane),
        mouse(MouseEventKind::Down(MouseButton::Left), 3),
    ));
    let drag = MouseEventKind::Drag(MouseButton::Left);
    assert!(handle_attach_mouse_selection_drag_at(
        &mut state,
        mouse(drag, 2),
        start
    ));
    assert_eq!(state.mouse.selection_drag.unwrap().scroll, None);
    // The pane's third row, 500 rows up.
    let anchor = AttachScrollbackPosition { line: 502, col: 2 };
    let selected = |state: &AttachViewState| attach_selection_bounds(state).unwrap();

    // However often the pointer moves out there, only time scrolls.
    let far = mouse(MouseEventKind::Drag(MouseButton::Left), 60);
    let mut offset = 500;
    for step in 1..=5_u32 {
        for _ in 0..20 {
            assert!(handle_attach_mouse_selection_drag_at(
                &mut state, far, start
            ));
            let early =
                start + (SELECTION_SCROLL_INTERVAL * step).saturating_sub(Duration::from_millis(1));
            assert!(!scroll_attach_selection_drag(&mut state, early));
        }
        let now = start + SELECTION_SCROLL_INTERVAL * step;
        assert!(scroll_attach_selection_drag(&mut state, now));
        offset -= 8;
        assert_eq!(state.requested_scroll_offset(pane), Some(offset));
        // While its rows are on their way, it does not scroll further.
        assert!(!scroll_attach_selection_drag(
            &mut state,
            now + SELECTION_SCROLL_INTERVAL
        ));
        state
            .mouse
            .selection_drag
            .as_mut()
            .unwrap()
            .scroll
            .as_mut()
            .unwrap()
            .due = now + SELECTION_SCROLL_INTERVAL;
        publish_scrollback_window(&mut state, pane, window(offset, None));
        let end = AttachScrollbackPosition {
            line: 1000 - offset as u64 + 3,
            col: 2,
        };
        assert_eq!(selected(&state), (anchor, end));
    }

    // Past the other edge, one row out: one row a step.
    assert!(handle_attach_mouse_selection_drag_at(
        &mut state,
        mouse(drag, 0),
        start
    ));
    assert!(scroll_attach_selection_drag(
        &mut state,
        start + SELECTION_SCROLL_INTERVAL * 9
    ));
    assert_eq!(state.requested_scroll_offset(pane), Some(offset + 1));

    // Released, it stays as it is shown, and stops scrolling.
    let shown = selected(&state);
    let up = mouse(MouseEventKind::Up(MouseButton::Left), 0);
    assert!(handle_attach_mouse_selection_drag_at(&mut state, up, start));
    assert_eq!(state.requested_scroll_offset(pane), Some(offset));
    assert_eq!(selected(&state), shown);
    assert!(!scroll_attach_selection_drag(
        &mut state,
        start + SELECTION_SCROLL_INTERVAL * 20
    ));
}

/// A selection dragged past the top edge, `offset` rows up, and when its next step is due.
fn dragged_past_the_top(
    offset: usize,
) -> (
    AttachViewState,
    Uuid,
    Instant,
    switchy_async::sync::mpsc::BoundedReceiver<bmux_plugin::AsyncServiceRequest>,
) {
    let (mut state, pane, requests) = selected_view(false);
    clear_attach_selection_at(&mut state, false, Instant::now());
    state.request_scroll_offset(pane, offset);
    publish_scrollback_window(&mut state, pane, window(offset, None));
    let start = Instant::now();
    for (kind, row) in [
        (MouseEventKind::Down(MouseButton::Left), 3),
        (MouseEventKind::Drag(MouseButton::Left), 0),
    ] {
        if matches!(kind, MouseEventKind::Down(_)) {
            assert!(maybe_begin_attach_mouse_selection_drag(
                &mut state,
                Some(pane),
                mouse(kind, row)
            ));
        } else {
            assert!(handle_attach_mouse_selection_drag_at(
                &mut state,
                mouse(kind, row),
                start
            ));
        }
    }
    assert!(state.mouse.selection_drag.unwrap().scroll.is_some());
    (state, pane, start + SELECTION_SCROLL_INTERVAL, requests)
}

#[switchy_async::test]
async fn edge_scrolling_ends_with_the_selection_or_its_view() {
    for leave_view in [false, true] {
        let (mut state, pane, due, _requests) = dragged_past_the_top(500);
        if leave_view {
            state.exit_scrollback_for(pane);
        } else {
            handle_attach_ui_action_at(&RuntimeAction::ExitScrollMode, &mut state, due);
        }
        assert!(!scroll_attach_selection_drag(&mut state, due));
        assert_eq!(state.mouse.selection_drag.unwrap().scroll, None);
        let offset = state.requested_scroll_offset(pane);
        assert_eq!(offset, (!leave_view).then_some(500));
    }
}

#[test]
fn a_press_before_a_resize_starts_no_selection_after_it() {
    let (mut state, pane, _requests) = selected_view(false);
    clear_attach_selection_at(&mut state, false, Instant::now());
    let press = mouse(MouseEventKind::Down(MouseButton::Left), 3);
    assert!(maybe_begin_attach_mouse_selection_drag(
        &mut state,
        Some(pane),
        press
    ));
    let mut resized = window(500, None);
    resized.screen_rows = 14;
    publish_scrollback_window(&mut state, pane, resized);
    assert_eq!(state.mouse.selection_drag, None);
}

#[switchy_async::test]
async fn edge_scrolling_draws_nothing_at_the_oldest_row() {
    let (mut state, pane, due, _requests) = dragged_past_the_top(999);
    assert!(scroll_attach_selection_drag(&mut state, due));
    publish_scrollback_window(&mut state, pane, window(1000, None));
    state.dirty = AttachDirtyFlags::default();
    assert!(!scroll_attach_selection_drag(
        &mut state,
        due + SELECTION_SCROLL_INTERVAL
    ));
    assert!(state.dirty.pane_dirty_ids.is_empty());
}
