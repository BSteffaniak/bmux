//! Copying selections that reach beyond the screen, and dragging them past its edges: what the
//! attach view does around the read, which `history_copy` tests itself.
use super::super::history_copy::Copied;
use super::attach_failure_tests::{Reply, scripted_client};
use super::native_input_tests::left_button;
use super::tests::{attach_view_state_with_scrollback_fixture, disconnected_focus_test_client};
use super::*;
use bmux_attach_pipeline::{CapturedHistoryAnchor, ScrollbackCapture};

const CLIPBOARD: Destination = Destination {
    clipboard: true,
    primary: false,
};

/// Run `act` where the host's clipboard is a list, and return what was copied.
async fn with_clipboard(act: impl FnOnce()) -> Vec<String> {
    let copied = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&copied);
    let (clipboard, service) =
        NativeClipboard::start(Arc::new(Mutex::new(Box::new(move |request| {
            if let NativeClipboardRequest::WriteText(text) = request {
                seen.lock().unwrap().push(text);
            }
            Ok(None)
        }))));
    let scope = NativeAttachScope {
        clipboard: Some(clipboard),
        ..NativeAttachScope::default()
    };
    NATIVE_ATTACH.sync_scope(scope, act);
    service.finish().await;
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

pub(super) fn window(offset: usize, capture: Option<Uuid>) -> PaneScrollbackWindow {
    PaneScrollbackWindow {
        screen_rows: 4,
        images: Vec::new(),
        projection_width: 7,
        row_places: Vec::new(),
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
            copy_attach_selection_at(&mut state, false, switchy_time::instant_now());
        })
        .await;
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
            finish_history_copy(&mut state, 0, Ok(read), switchy_time::instant_now());
        })
        .await;
        assert_eq!(copied, ["all of it"]);
        assert_eq!(status(&state), ATTACH_SELECTION_COPIED_STATUS);
        assert!(state.selection_active());
    }
}

#[switchy_async::test]
async fn a_partial_or_failed_copy_is_not_called_copied() {
    let (mut state, _, _requests) = selected_view(false);
    let mut finish = async |outcome| {
        let copied = with_clipboard(|| {
            copy_attach_selection_at(&mut state, false, switchy_time::instant_now());
            finish_history_copy(&mut state, 0, outcome, switchy_time::instant_now());
        })
        .await;
        (copied, status(&state).to_string())
    };
    let part = Copied {
        text: "part".into(),
        rows: 400,
        dropped: true,
        limited: false,
    };
    let (copied, said) = finish(Ok(part)).await;
    assert_eq!(copied, ["part"]);
    assert_eq!(said, "copied only 400 lines: older history was dropped");
    let gone = Copied {
        dropped: true,
        ..Copied::default()
    };
    let (copied, said) = finish(Ok(gone)).await;
    assert_eq!(copied, [""; 0]);
    assert_eq!(said, "nothing copied: older history was dropped");
    let (copied, said) = finish(Err("the pane was resized".into())).await;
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
    with_clipboard(|| confirm_attach_scrollback_at(&mut state, switchy_time::instant_now())).await;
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
    let copied = with_clipboard(|| {
        finish_history_copy(&mut state, 0, Ok(read), switchy_time::instant_now());
    })
    .await;
    assert_eq!(copied, ["frozen"]);
    free_left_scrollback(&mut client, &mut state).await;
    assert_eq!(freed(), 1);
    assert_eq!(state.left_scrollback_pins.len(), 0);
}

#[switchy_async::test]
async fn leaving_the_session_stops_the_copy_and_says_so() {
    let (mut state, _, mut requests) = selected_view(true);
    with_clipboard(|| copy_attach_selection_at(&mut state, true, switchy_time::instant_now()))
        .await;
    let read = requests.recv().await.expect("a read");
    state.attached_id = Uuid::new_v4();
    stop_copy_of_left_session(&mut state, switchy_time::instant_now());
    switchy_async::task::yield_now().await;
    assert!(read.is_cancelled());
    assert_eq!(status(&state), "nothing copied: the session was left");
    assert!(state.history_copies.is_empty());
}

/// Copying right after scrolling: the selection ends where the view is going.
#[switchy_async::test]
async fn a_copy_waits_for_the_view_to_be_scrolled() {
    let (mut state, pane, _requests) = selected_view(false);
    state.request_scroll_offset(pane, 600);
    copy_attach_selection_at(&mut state, true, switchy_time::instant_now());
    settle_deferred_copy(&mut state, switchy_time::instant_now());
    assert!(state.history_copies.is_empty());
    assert!(state.scrollback_active_for(pane));

    publish_scrollback_window(&mut state, pane, window(600, None));
    settle_deferred_copy(&mut state, switchy_time::instant_now());
    assert!(!state.history_copies.is_empty());
    assert!(!state.scrollback_active_for(pane));

    let (mut state, pane, _requests) = selected_view(false);
    state.request_scroll_offset(pane, 600);
    copy_attach_selection_at(&mut state, true, switchy_time::instant_now());
    state.exit_scrollback_for(pane);
    settle_deferred_copy(&mut state, switchy_time::instant_now());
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
        copy_attach_selection_at(&mut state, true, switchy_time::instant_now());
        settle_deferred_copy(&mut state, switchy_time::instant_now());
        assert!(state.history_copies.is_empty());
        assert!(state.scrollback_active_for(pane));
        state.scrollback_fetch = None;
        (state, pane, requests)
    };
    let (mut state, pane, _requests) = moved();
    publish_scrollback_window(&mut state, pane, window(506, None));
    let bounds = attach_selection_bounds(&state).unwrap();
    assert_eq!(bounds.0.line, 494, "up to where the cursor went");
    settle_deferred_copy(&mut state, switchy_time::instant_now());
    assert!(!state.history_copies.is_empty());
    assert!(!state.scrollback_active_for(pane));

    // The rows could not be read: what is shown is copied, and nothing waits for ever.
    let (mut state, _, _requests) = moved();
    settle_deferred_copy(&mut state, switchy_time::instant_now());
    assert_eq!(state.deferred_copy, None);
    assert!(!state.history_copies.is_empty());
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
        clear_attach_selection_at(&mut state, false, switchy_time::instant_now());
        state.request_scroll_offset(pane, offset);
        publish_scrollback_window(&mut state, pane, window(offset, None));

        handle_attach_ui_action_at(&page, &mut state, switchy_time::instant_now());
        state.scrollback_for_mut(pane).unwrap().cursor.row = cursor_row;
        assert!(begin_attach_selection(&mut state));
        move_attach_scrollback_cursor_vertical(&mut state, moves);
        assert_eq!(state.requested_scroll_offset(pane), Some(reached));
        publish_scrollback_window(&mut state, pane, window(reached, None));

        // Paged again, and nothing is being read.
        state.request_scroll_offset(pane, reached);
        move_attach_scrollback_cursor_vertical(&mut state, moves.signum());
        let copied = with_clipboard(|| {
            copy_attach_selection_at(&mut state, false, switchy_time::instant_now());
        })
        .await;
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
        copy_attach_selection_at(&mut state, false, switchy_time::instant_now());
        let mut resized = window(600, frozen.then(|| Uuid::from_u128(7)));
        if !frozen {
            resized.screen_rows = 14;
        }
        publish_scrollback_window(&mut state, pane, resized);
        assert_eq!(state.selection_active_for(pane), frozen);
        settle_deferred_copy(&mut state, switchy_time::instant_now());
        assert_ne!(state.history_copies.is_empty(), frozen);
        if !frozen {
            assert_eq!(status(&state), "nothing copied: the selection is gone");
        }
    }
}

#[switchy_async::test]
async fn without_a_history_route_only_the_screen_is_copied_and_that_is_said() {
    let (mut state, _, _requests) = selected_view(false);
    state.async_services = None;
    let copied = with_clipboard(|| {
        copy_attach_selection_at(&mut state, false, switchy_time::instant_now());
    })
    .await;
    assert_eq!(copied, [" 2\nrow 3"]);
    assert_eq!(
        status(&state),
        "copied only what is on screen: the rest of the history cannot be read"
    );
}

const PRIMARY: Destination = Destination {
    clipboard: false,
    primary: true,
};

/// What the host's clipboard and primary selection hold.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Held {
    clipboard: String,
    primary: String,
}

/// Run `act` with a host that keeps what it is given; what it holds at the end.
async fn with_host(act: impl AsyncFnOnce(&Mutex<Held>)) -> Held {
    let held = Arc::new(Mutex::new(Held::default()));
    let host = Arc::clone(&held);
    let (clipboard, service) =
        NativeClipboard::start(Arc::new(Mutex::new(Box::new(move |request| {
            let mut held = host.lock().unwrap();
            match request {
                NativeClipboardRequest::WriteText(text) => held.clipboard = text,
                NativeClipboardRequest::WritePrimary(text) => held.primary = text,
                NativeClipboardRequest::ReadText => return Ok(Some(held.clipboard.clone())),
                NativeClipboardRequest::ReadPrimary => return Ok(Some(held.primary.clone())),
            }
            drop(held);
            Ok(None)
        }))));
    let scope = NativeAttachScope {
        clipboard: Some(clipboard),
        ..NativeAttachScope::default()
    };
    Box::pin(within_native_attach(scope, act(&held))).await;
    service.finish().await;
    held.lock().unwrap().clone()
}

/// The read of the first copy under way ends with `text`.
fn read_ends(state: &mut AttachViewState, text: &str) {
    let read = Copied {
        text: text.into(),
        rows: 503,
        ..Copied::default()
    };
    finish_history_copy(state, 0, Ok(read), switchy_time::instant_now());
}

/// Select "row" in the second row on screen.
fn select_on_screen(state: &mut AttachViewState, pane: Uuid) {
    clear_attach_selection_at(state, false, switchy_time::instant_now());
    state.scrollback_for_mut(pane).unwrap().cursor = AttachScrollbackCursor { row: 1, col: 0 };
    assert!(begin_attach_selection(state));
    state.scrollback_for_mut(pane).unwrap().cursor.col = 2;
}

fn destinations(state: &AttachViewState) -> Vec<Destination> {
    let copies = state.history_copies.iter();
    copies.map(|copy| copy.destination).collect()
}

/// A word copied while a long selection is still being read stays in the clipboard. The long one
/// still reaches the primary selection, which nothing newer went to.
#[switchy_async::test]
async fn a_short_copy_is_not_replaced_by_an_older_long_one() {
    for also_primary in [false, true] {
        let held = with_host(async |_| {
            let (mut state, pane, _requests) = selected_view(false);
            let long = Destination {
                primary: also_primary,
                ..CLIPBOARD
            };
            copy_attach_selection_to(&mut state, long, false, switchy_time::instant_now());
            select_on_screen(&mut state, pane);
            copy_attach_selection_at(&mut state, false, switchy_time::instant_now());
            assert_eq!(status(&state), ATTACH_SELECTION_COPIED_STATUS);
            if also_primary {
                assert_eq!(destinations(&state), [PRIMARY]);
                read_ends(&mut state, "long");
            }
            assert!(state.history_copies.is_empty());
        })
        .await;
        assert_eq!(held.clipboard, "row");
        assert_eq!(held.primary, if also_primary { "long" } else { "" });
    }
}

/// A drag over empty cells, in one row or several, copies nothing: what the user copied before
/// stays, and so does a copy still being read.
#[switchy_async::test]
async fn a_drag_over_empty_cells_replaces_nothing() {
    let everywhere = Destination {
        primary: true,
        ..CLIPBOARD
    };
    for exit in [false, true] {
        let held = with_host(async |held| {
            *held.lock().unwrap() = Held {
                clipboard: "a password".into(),
                primary: "a word".into(),
            };
            let (mut state, pane, _requests) = selected_view(false);
            copy_attach_selection_to(&mut state, everywhere, false, Instant::now());
            assert_eq!(destinations(&state), [everywhere]);
            for rows in [1, 3] {
                publish_scrollback_window(&mut state, pane, empty_window());
                clear_attach_selection_at(&mut state, false, Instant::now());
                let view = state.scrollback_for_mut(pane).unwrap();
                view.cursor = AttachScrollbackCursor { row: 0, col: 1 };
                assert!(begin_attach_selection(&mut state));
                let view = state.scrollback_for_mut(pane).unwrap();
                view.cursor = AttachScrollbackCursor {
                    row: rows - 1,
                    col: 3,
                };
                assert!(is_blank(&selected_attach_text(&mut state).unwrap()));
                let last = exit && rows == 3;
                copy_attach_selection_to(&mut state, everywhere, last, Instant::now());
                assert_eq!(status(&state), ATTACH_SELECTION_EMPTY_STATUS);
                assert_eq!(state.scrollback_active(), !last);
                assert_eq!(destinations(&state), [everywhere], "still being read");
            }
            // The history can hold nothing but empty rows too.
            read_ends(&mut state, "\n\n");
            assert_eq!(status(&state), ATTACH_SELECTION_EMPTY_STATUS);
        })
        .await;
        assert_eq!(held.clipboard, "a password");
        assert_eq!(held.primary, "a word");
    }
}

/// The rows [`selected_view`] shows, with nothing in them.
fn empty_window() -> PaneScrollbackWindow {
    PaneScrollbackWindow {
        rows: vec![bmux_terminal_grid::PhysicalRow::default(); 4],
        ..window(500, None)
    }
}

/// A word selected by a double click is newer than a long drag, for the primary selection only.
#[switchy_async::test]
async fn a_word_selected_during_a_long_copy_stays_the_primary_selection() {
    let held = with_host(async |_| {
        let (mut state, pane, _requests) = selected_view(false);
        let both = CLIPBOARD.and(PRIMARY);
        copy_attach_selection_to(&mut state, both, false, switchy_time::instant_now());
        select_on_screen(&mut state, pane);
        publish_primary_selection(&mut state);
        assert_eq!(destinations(&state), [CLIPBOARD]);
        read_ends(&mut state, "long");
    })
    .await;
    assert_eq!((&*held.clipboard, &*held.primary), ("long", "row"));
}

/// The copy key after a long drag, and a long drag after the copy key: whichever read ends
/// first, each destination gets its newest text.
#[switchy_async::test]
async fn copies_for_different_places_are_both_made() {
    for [first, second] in [[PRIMARY, CLIPBOARD], [CLIPBOARD, PRIMARY]] {
        for first_ends_last in [false, true] {
            let held = with_host(async |_| {
                let (mut state, _, _requests) = selected_view(false);
                copy_attach_selection_to(&mut state, first, false, switchy_time::instant_now());
                copy_attach_selection_to(&mut state, second, false, switchy_time::instant_now());
                assert_eq!(destinations(&state), [first, second]);
                if first_ends_last {
                    state.history_copies.swap(0, 1);
                }
                for _ in 0..2 {
                    let text = if state.history_copies[0].destination == CLIPBOARD {
                        "for the clipboard"
                    } else {
                        "for the primary"
                    };
                    read_ends(&mut state, text);
                }
            })
            .await;
            assert_eq!(held.clipboard, "for the clipboard");
            assert_eq!(held.primary, "for the primary");
        }
    }
    // The copy key while the release of the drag still waits for the view.
    let (mut state, pane, _requests) = selected_view(false);
    state.request_scroll_offset(pane, 600);
    copy_attach_selection_to(&mut state, PRIMARY, false, switchy_time::instant_now());
    copy_attach_selection_to(&mut state, CLIPBOARD, true, switchy_time::instant_now());
    let waiting = state.deferred_copy.unwrap();
    assert_eq!(waiting.destination, CLIPBOARD.and(PRIMARY));
    assert!(waiting.exit);
}

/// What a program writes (OSC 52) is newer, too, also than a copy that waits for its view.
#[switchy_async::test]
async fn a_programs_clipboard_write_is_not_replaced_by_an_older_copy() {
    for waits in [false, true] {
        let held = with_host(async |_| {
            let (mut state, pane, _requests) = selected_view(false);
            if waits {
                state.request_scroll_offset(pane, 600);
            }
            let both = CLIPBOARD.and(PRIMARY);
            copy_attach_selection_to(&mut state, both, waits, switchy_time::instant_now());
            write_pane_clipboard_text(&mut state, "from a program");
            assert_eq!(status(&state), "copy stopped: a program set the clipboard");
            if waits {
                publish_scrollback_window(&mut state, pane, window(600, None));
                settle_deferred_copy(&mut state, switchy_time::instant_now());
                assert!(!state.scrollback_active_for(pane), "it was to be left");
            }
            assert_eq!(destinations(&state), [PRIMARY]);
            read_ends(&mut state, "long");
        })
        .await;
        assert_eq!(held.clipboard, "from a program");
        assert_eq!(held.primary, "long");
    }
}

/// Two copies of one capture: it is freed once both have read it.
#[switchy_async::test]
async fn a_capture_two_copies_read_is_freed_after_both() {
    let (mut client, operations) = scripted_client(
        vec![Reply::Error(bmux_ipc::ErrorCode::InvalidRequest, "refused")],
        bmux_test_support::wait::HANG_GUARD,
    )
    .await;
    let (mut state, _, _requests) = selected_view(true);
    copy_attach_selection_to(&mut state, PRIMARY, false, switchy_time::instant_now());
    copy_attach_selection_to(&mut state, CLIPBOARD, true, switchy_time::instant_now());
    for left in (0..2).rev() {
        free_left_scrollback(&mut client, &mut state).await;
        assert_eq!(operations.lock().unwrap().len(), 0);
        end_history_copy(&mut state, 0);
        assert_eq!(state.history_copies.len(), left);
    }
    free_left_scrollback(&mut client, &mut state).await;
    assert_eq!(
        *operations.lock().unwrap(),
        ["attach-pane-scrollback-unpin"]
    );
}

/// Pasted right after copying a long selection, it is that selection, from either place.
#[switchy_async::test]
async fn a_paste_waits_for_the_copy_before_it() {
    let primary = PasteKind::Primary {
        pane: Uuid::from_u128(1),
    };
    for (kind, destination) in [
        (PasteKind::Clipboard, CLIPBOARD),
        (primary.clone(), PRIMARY),
    ] {
        for read in [true, false] {
            with_host(async |held| {
                *held.lock().unwrap() = Held {
                    clipboard: "older".into(),
                    primary: "older".into(),
                };
                let (mut state, _, _requests) = selected_view(false);
                copy_attach_selection_to(
                    &mut state,
                    destination,
                    false,
                    switchy_time::instant_now(),
                );
                assert!(ask_native_paste(&mut state, kind.clone()));
                ask_waiting_paste(&mut state);
                assert_eq!(state.clipboard_work.paste_to_ask(), Some(&kind));
                if read {
                    read_ends(&mut state, "long");
                } else {
                    let failed = Err("the pane was resized".into());
                    finish_history_copy(&mut state, 0, failed, switchy_time::instant_now());
                }
                ask_waiting_paste(&mut state);
                if read {
                    let copied = state.clipboard_work.done().await;
                    assert!(matches!(copied, ClipboardDone::Copy { result: Ok(()), .. }));
                }
                let ClipboardDone::Paste { text, .. } = state.clipboard_work.done().await else {
                    panic!("a paste was asked for");
                };
                let expected = if read { "long" } else { "older" };
                assert_eq!(text, Ok(Some(expected.to_owned())));
            })
            .await;
        }
    }
    // A copy that goes elsewhere holds nothing up.
    with_host(async |_| {
        let (mut state, _, _requests) = selected_view(false);
        copy_attach_selection_at(&mut state, false, switchy_time::instant_now());
        assert!(ask_native_paste(&mut state, primary));
        assert_eq!(state.clipboard_work.paste_to_ask(), None);
    })
    .await;
}

/// A selection of 503 rows is released while the host's clipboard is slow: the text goes to the
/// primary selection and the clipboard, nothing waits for either, and a refusal is said once it
/// is known.
#[switchy_async::test]
async fn a_long_selection_reaches_a_slow_host_clipboard_without_waiting() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&asked);
    let (answer, answers) = switchy_thread::sync::mpsc::channel::<Result<Option<String>>>();
    let (clipboard, service) =
        NativeClipboard::start(Arc::new(Mutex::new(Box::new(move |request| {
            seen.lock().unwrap().push(request);
            answers.recv().expect("an answer")
        }))));
    let scope = NativeAttachScope {
        clipboard: Some(clipboard),
        ..NativeAttachScope::default()
    };
    Box::pin(within_native_attach(scope, async {
        let (mut state, pane, _requests) = selected_view(false);
        state.mouse.config.selection_release = bmux_config::MouseSelectionReleaseBehavior::Copy;
        state.mouse.selection_drag = Some(AttachMouseSelectionDrag {
            pane_id: pane,
            anchor: AttachScrollbackPosition { line: 0, col: 0 },
            active: true,
            scroll: None,
        });
        assert!(finish_attach_mouse_selection_drag_at(
            &mut state,
            switchy_time::instant_now()
        ));
        assert_eq!(status(&state), ATTACH_SELECTION_COPYING_STATUS);
        assert_eq!(asked.lock().unwrap().len(), 0, "not a part of it");
        let read = Copied {
            text: "all of it".into(),
            rows: 503,
            ..Copied::default()
        };
        // Returns although the host has answered nothing.
        finish_history_copy(&mut state, 0, Ok(read), switchy_time::instant_now());
        assert_eq!(status(&state), ATTACH_SELECTION_COPIED_STATUS);

        answer.send(Ok(None)).unwrap();
        answer
            .send(Err(bmux_error::err!("clipboard owner is gone")))
            .unwrap();
        for of_primary in [true, false] {
            assert_eq!(status(&state), ATTACH_SELECTION_COPIED_STATUS);
            let ClipboardDone::Copy { primary, result } = state.clipboard_work.done().await else {
                panic!("a copy was asked for");
            };
            assert_eq!(primary, of_primary);
            native_copy_done(&mut state, primary, result);
        }
        assert_eq!(
            status(&state),
            "clipboard copy failed: clipboard owner is gone"
        );
    }))
    .await;
    service.finish().await;
    assert!(matches!(
        asked.lock().unwrap().as_slice(),
        [
            NativeClipboardRequest::WritePrimary(primary),
            NativeClipboardRequest::WriteText(text),
        ] if primary == "all of it" && text == "all of it"
    ));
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
    let start = switchy_time::instant_now();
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
    clear_attach_selection_at(&mut state, false, switchy_time::instant_now());
    state.request_scroll_offset(pane, offset);
    publish_scrollback_window(&mut state, pane, window(offset, None));
    let start = switchy_time::instant_now();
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
    clear_attach_selection_at(&mut state, false, switchy_time::instant_now());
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

/// A prompt opens over a drag past the edge, and the release goes to the prompt. The pane stands
/// still, and nothing is copied: not then, and not by the next click.
#[switchy_async::test]
async fn a_prompt_ends_the_drag_it_covers() {
    for passed in [true, false] {
        let held = with_host(async |_| {
            let (mut state, _, due, _requests) = dragged_past_the_top(500);
            state.mouse.config.selection_release = bmux_config::MouseSelectionReleaseBehavior::Copy;
            let mut client = disconnected_focus_test_client().await;
            assert_eq!(next_selection_scroll(&state), Some(due));
            state.prompt.enqueue_internal(
                PromptRequest::confirm("Quit?"),
                AttachInternalPromptAction::QuitSession,
            );
            // The loop's own pass, or the release comes in before it.
            if passed {
                end_covered_selection_drag(&mut state);
                assert_eq!(next_selection_scroll(&state), None);
                assert!(!scroll_attach_selection_drag(&mut state, due));
            }
            let up = MouseEventKind::Up(MouseButton::Left);
            left_button(&mut client, &mut state, up, (3, 0)).await;
            state.prompt.release_all();
            assert_eq!(state.mouse.selection_drag, None);
            let down = MouseEventKind::Down(MouseButton::Left);
            left_button(&mut client, &mut state, down, (3, 2)).await;
            left_button(&mut client, &mut state, up, (3, 2)).await;
            assert!(state.history_copies.is_empty());
            assert_eq!(state.deferred_copy, None);
        })
        .await;
        assert_eq!(held, Held::default());
    }
}

/// The button went up where the terminal did not see it: the pointer that comes back without a
/// button, or the next press, ends the drag, and copies nothing.
#[switchy_async::test]
async fn a_lost_release_ends_edge_scrolling() {
    let down = MouseEventKind::Down(MouseButton::Left);
    for back in [MouseEventKind::Moved, down] {
        let held = with_host(async |_| {
            let (mut state, pane, _, _requests) = dragged_past_the_top(500);
            state.mouse.config.selection_release = bmux_config::MouseSelectionReleaseBehavior::Copy;
            let mut client = disconnected_focus_test_client().await;
            left_button(&mut client, &mut state, back, (3, 2)).await;
            assert_eq!(next_selection_scroll(&state), None);
            if back == down {
                // A press of its own.
                let drag = state.mouse.selection_drag.unwrap();
                assert!(!drag.active);
                let to = MouseEventKind::Drag(MouseButton::Left);
                left_button(&mut client, &mut state, to, (4, 3)).await;
                assert!(state.mouse.selection_drag.unwrap().active);
            } else {
                assert_eq!(state.mouse.selection_drag, None);
                assert!(state.selection_active_for(pane), "it stays selected");
            }
            assert!(state.history_copies.is_empty());
            assert_eq!(state.deferred_copy, None);
        })
        .await;
        assert_eq!(held, Held::default());
    }
}

/// The release is held back behind a paste, so nothing scrolls until its text is there.
#[switchy_async::test]
async fn edge_scrolling_pauses_during_a_paste() {
    with_host(async |_| {
        let (mut state, _, due, _requests) = dragged_past_the_top(500);
        assert!(ask_native_paste(&mut state, PasteKind::Clipboard));
        assert_eq!(next_selection_scroll(&state), None);
        let _ = state.clipboard_work.done().await;
        assert_eq!(next_selection_scroll(&state), Some(due));
    })
    .await;
}

/// Releasing a selection copies it in a terminal, not where a key copies, and as configured.
#[switchy_async::test]
async fn the_default_release_copies_in_a_terminal() {
    use bmux_config::MouseSelectionReleaseBehavior::{Auto, Copy, CopyAndExit, Select};
    let mut state = attach_view_state_with_scrollback_fixture();
    assert_eq!(state.mouse.config.selection_release, Auto);
    assert_eq!(selection_release(&state), Copy);
    with_host(async |_| {
        let state = attach_view_state_with_scrollback_fixture();
        assert_eq!(selection_release(&state), Select);
    })
    .await;
    for configured in [Select, Copy, CopyAndExit] {
        state.mouse.config.selection_release = configured;
        assert_eq!(selection_release(&state), configured);
    }
}

/// `selection_release = "select"` turns the copy on release off; the text stays selected.
#[switchy_async::test]
async fn a_release_configured_to_select_copies_nothing() {
    use bmux_config::MouseSelectionReleaseBehavior::{Copy, Select};
    for (release, copies) in [(Select, false), (Copy, true)] {
        let held = with_host(async |_| {
            let mut state = attach_view_state_with_scrollback_fixture();
            state.mouse.config.selection_release = release;
            let pane = state.focused_pane_id().unwrap();
            let mut client = disconnected_focus_test_client().await;
            let left = MouseButton::Left;
            left_button(&mut client, &mut state, MouseEventKind::Down(left), (1, 1)).await;
            left_button(&mut client, &mut state, MouseEventKind::Drag(left), (4, 1)).await;
            left_button(&mut client, &mut state, MouseEventKind::Up(left), (4, 1)).await;
            assert!(state.selection_active_for(pane), "{release:?}");
        })
        .await;
        assert_eq!(!held.clipboard.is_empty(), copies, "{release:?}");
    }
}
