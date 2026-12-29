//! Which input reaches a pane that a scrollback view covers: none in scroll mode, all of it when
//! the mouse opened the view and it still shows the live screen, which the input closes.
use super::attach_failure_tests::{Reply, eventually, history_window, scripted_client, take};
use super::tests::attach_view_state_with_scrollback_fixture;
use super::*;
use bmux_test_support::wait::HANG_GUARD;

struct Attached {
    client: StreamingBmuxClient,
    operations: Arc<Mutex<Vec<String>>>,
    processor: InputProcessor,
    state: AttachViewState,
    pane: Uuid,
}

impl Attached {
    /// Attached to a pane whose program printed `output`.
    async fn new(output: &str) -> Self {
        let refuse = || Reply::Error(bmux_ipc::ErrorCode::InvalidRequest, "refused");
        let (client, operations) =
            scripted_client((0..32).map(|_| refuse()).collect(), HANG_GUARD).await;
        let mut state = attach_view_state_with_scrollback_fixture();
        let pane = state.focused_pane_id().unwrap();
        bmux_attach_pipeline::render::append_pane_output(
            state.pane_buffers.get_mut(&pane).unwrap(),
            output.as_bytes(),
        );
        let processor =
            InputProcessor::new(attach_keymap_from_config(&BmuxConfig::default()), true);
        sync_attach_active_mode_from_processor(&mut state, processor.keymap(), None);
        Self {
            client,
            operations,
            processor,
            state,
            pane,
        }
    }

    async fn take(&mut self, event: Event) {
        take(
            &mut self.client,
            &mut self.processor,
            &mut self.state,
            event,
        )
        .await;
    }

    async fn mouse(&mut self, kind: MouseEventKind, modifiers: KeyModifiers, (x, y): (u16, u16)) {
        self.take(Event::Mouse(MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers,
        }))
        .await;
    }

    /// Drag over three cells of the pane, with Shift, as over a program that takes the mouse.
    async fn select(&mut self) {
        let left = MouseButton::Left;
        for (kind, at) in [
            (MouseEventKind::Down(left), (2, 2)),
            (MouseEventKind::Drag(left), (4, 2)),
            (MouseEventKind::Up(left), (4, 2)),
        ] {
            self.mouse(kind, KeyModifiers::SHIFT, at).await;
        }
        assert!(self.state.selection_active_for(self.pane));
    }

    /// The pane got `count` inputs in all.
    fn sent_in_all(&self, count: usize) -> impl Future<Output = ()> + use<> {
        let operations = Arc::clone(&self.operations);
        let sent = move || {
            let operations = operations.lock().unwrap();
            operations
                .iter()
                .filter(|name| *name == "pane-direct-input")
                .count()
        };
        async move {
            eventually("the input at the pane", || sent() >= count).await;
            assert_eq!(sent(), count);
        }
    }

    fn status(&self) -> &str {
        self.state.transient_status.as_deref().unwrap_or_default()
    }
}

fn key(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> Event {
    Event::Key(KeyEvent::new_with_kind(code, modifiers, kind))
}

fn typed(character: char) -> Event {
    key(
        KeyCode::Char(character),
        KeyModifiers::NONE,
        KeyEventKind::Press,
    )
}

/// `git push` after a double click on a path, a paste, a middle click and committed text: the
/// first of them closes the selection and arrives, with everything after it.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_closes_a_selection_on_the_live_screen() {
    for how in ["type", "bound in scroll mode", "paste", "middle", "ime"] {
        let mut attached = Attached::new("").await;
        attached.select().await;
        assert!(!attached.state.holds_input(), "{how}");
        let pane = attached.pane;
        let Attached { client, state, .. } = &mut attached;
        match how {
            "paste" => attached.take(Event::Paste("text".into())).await,
            "middle" => paste_primary_into(client, state, pane, "text")
                .await
                .unwrap(),
            "ime" => native_committed_text(client, state, "text", true)
                .await
                .unwrap(),
            "type" => attached.take(typed('i')).await,
            _ => attached.take(typed('y')).await,
        }
        assert!(!attached.state.scrollback_active_for(pane), "{how}");
        attached.sent_in_all(1).await;
        attached.take(typed('g')).await;
        attached.sent_in_all(2).await;
        assert!(!attached.status().starts_with("scroll mode"), "{how}");
    }
}

/// What types nothing leaves the selection: a modifier alone, releases, and bindings of bmux.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_selection_outlives_what_types_nothing() {
    // The program asks for every key, and for releases.
    let mut attached = Attached::new("\x1b[>11u").await;
    let press = |code| key(code, KeyModifiers::NONE, KeyEventKind::Press);
    let release = |code| key(code, KeyModifiers::NONE, KeyEventKind::Release);
    attached.take(typed('x')).await;
    attached.sent_in_all(1).await;
    attached.select().await;
    let control = KeyCode::Modifier(bmux_terminal::event::ModifierKeyCode::LeftControl);
    for event in [
        release(KeyCode::Char('x')),
        press(control),
        release(control),
    ] {
        attached.take(event).await;
    }
    attached.sent_in_all(4).await;
    let last_tab = key(
        KeyCode::Char('o'),
        KeyModifiers::CONTROL,
        KeyEventKind::Press,
    );
    attached.take(last_tab).await;
    assert!(attached.state.selection_active_for(attached.pane));

    attached.take(typed('x')).await;
    assert!(!attached.state.selection_active_for(attached.pane));
    attached.sent_in_all(5).await;
}

/// A drag past the edge scrolled the live screen away: typing is held until it is back.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_selection_holds_input_only_while_it_is_scrolled_back() {
    let mut attached = Attached::new("").await;
    attached.select().await;
    let pane = attached.pane;
    let (width, rows) = attach_pane_inner_size(&attached.state, pane).unwrap();
    for (offset, held) in [(3, true), (0, false)] {
        attached.state.request_scroll_offset(pane, offset);
        assert_eq!(attached.state.holds_input(), held, "asked for {offset}");
        publish_scrollback_window(
            &mut attached.state,
            pane,
            history_window(width, rows, offset),
        );
        assert_eq!(attached.state.holds_input(), held, "shown at {offset}");
        attached.take(typed('x')).await;
        assert_eq!(attached.state.scrollback_active_for(pane), held);
        assert_eq!(attached.status().contains("input not sent"), held);
        attached.state.retire_input_kept_status();
        attached.state.transient_status = None;
    }
    attached.sent_in_all(1).await;
}

/// One notch of the wheel in a fresh shell scrolls nothing, and takes no keys.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_wheel_without_history_leaves_the_keyboard_to_the_pane() {
    let mut attached = Attached::new("\x1b[3J\x1bc$ ").await;
    attached
        .mouse(MouseEventKind::ScrollUp, KeyModifiers::NONE, (3, 3))
        .await;
    assert_eq!(
        attached.state.requested_scroll_offset(attached.pane),
        Some(0)
    );
    assert!(!attached.state.holds_input());
    attached.take(typed('x')).await;
    attached.sent_in_all(1).await;
    assert!(!attached.state.scrollback_active());
}

/// Typing over a frozen selection also gives the server's capture back.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_over_a_frozen_selection_frees_its_capture() {
    let mut attached = Attached::new("").await;
    attached.select().await;
    attached.state.focused_scrollback_mut().unwrap().pin = Some(ScrollbackPin {
        capture: None,
        pin_id: 9,
        total_scrolled_rows: 0,
        max_scrollback_offset: 0,
        stream_end: 0,
        created_epoch_secs: 0,
    });
    let before = attached.operations.lock().unwrap().len();
    attached.take(typed('x')).await;
    assert_eq!(attached.state.left_scrollback_pins.len(), 0);
    assert!(attached.state.scrollback_replay_pending);
    attached.sent_in_all(1).await;
    // Its release came before the key.
    let operations = attached.operations.lock().unwrap();
    assert_eq!(operations.len(), before + 2, "{operations:?}");
    assert_eq!(operations.last().unwrap(), "pane-direct-input");
}

/// The scroll mode key turns a selection into scroll mode, where leaving takes two presses: the
/// hint says so, and is gone with scroll mode.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_scroll_mode_key_keeps_a_selection_and_holds_input() {
    let mut attached = Attached::new("").await;
    attached.select().await;
    let enter = &RuntimeAction::EnterScrollMode;
    handle_attach_ui_action_at(enter, &mut attached.state, switchy_time::instant_now());
    assert!(attached.state.selection_active_for(attached.pane));
    let leave = || {
        key(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
            KeyEventKind::Press,
        )
    };
    for hint in [" twice to leave", "Ctrl-C to leave"] {
        attached.take(typed('x')).await;
        assert!(attached.status().ends_with(hint), "{}", attached.status());
        attached.state.retire_input_kept_status();
        assert!(attached.status().ends_with(hint));
        attached.take(leave()).await;
        attached.state.transient_status = attached.state.input_kept_status.clone();
    }
    assert!(!attached.state.scrollback_active());
    attached.state.retire_input_kept_status();
    assert_eq!(attached.state.transient_status, None);

    // Another status is not the hint's to clear.
    attached.state.input_kept_status = Some("hint".into());
    attached.state.transient_status = Some("copied".into());
    attached.state.retire_input_kept_status();
    assert_eq!(attached.status(), "copied");
    attached.sent_in_all(0).await;
}

/// The release of a held key also ends the wait of a chord that enters scroll mode: the program
/// still gets it.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_follows_a_binding_that_enters_scroll_mode() {
    let mut attached = Attached::new("").await;
    for action in [
        AttachEventAction::Ui(RuntimeAction::EnterScrollMode),
        AttachEventAction::SendUntyped(b"\x1b[120;1:3u".to_vec()),
        AttachEventAction::Send(b"x".to_vec()),
    ] {
        execute_attach_event_actions(
            vec![action],
            &mut attached.client,
            &mut attached.processor,
            &mut attached.state,
            &mut DisplayCaptureFanout::default(),
            None,
            switchy_time::instant_now(),
            TerminalGeometry { cols: 80, rows: 24 },
        )
        .await
        .unwrap();
        assert!(attached.state.holds_input());
    }
    attached.sent_in_all(1).await;
}

/// Over history nothing of the mouse reaches a program that takes it. Over its live screen a
/// click does, and closes the selection there; moving the pointer leaves that.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mouse_reaches_only_a_program_that_is_in_view() {
    let events = [
        MouseEventKind::Moved,
        MouseEventKind::ScrollUp,
        MouseEventKind::Down(MouseButton::Right),
        MouseEventKind::Down(MouseButton::Middle),
    ];
    // A full-screen program that asks for every movement.
    let program = "\x1b[?1049h\x1b[?1003h\x1b[?1006h";
    let mut scrolled = Attached::new(program).await;
    assert!(enter_manual_copy_mode(&mut scrolled.state));
    for kind in events {
        scrolled.mouse(kind, KeyModifiers::NONE, (3, 3)).await;
        assert!(scrolled.state.scrollback_active(), "{kind:?}");
    }
    scrolled.state.exit_focused_scrollback();
    scrolled.mouse(events[0], KeyModifiers::NONE, (4, 3)).await;
    scrolled.sent_in_all(1).await;

    for kind in events {
        let mut selected = Attached::new(program).await;
        selected.select().await;
        selected.mouse(kind, KeyModifiers::NONE, (3, 3)).await;
        let input = kind != MouseEventKind::Moved;
        assert_eq!(selected.state.scrollback_active(), !input, "{kind:?}");
        selected.state.exit_focused_scrollback();
        selected.take(typed('x')).await;
        selected.sent_in_all(1 + usize::from(input)).await;
    }
}

/// Keys that scroll a view which the wheel opened back to its live end stay in scroll mode there:
/// one press too many does not reach the shell.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wheeled_view_that_keys_scroll_to_the_end_still_holds_input() {
    let control = |c| {
        let code = KeyCode::Char(c);
        key(code, KeyModifiers::CONTROL, KeyEventKind::Press)
    };
    let shifted_g = key(KeyCode::Char('G'), KeyModifiers::SHIFT, KeyEventKind::Press);
    for down in [control('d'), control('f'), typed('j'), shifted_g] {
        let mut attached = Attached::new("").await;
        let pane = attached.pane;
        let up = MouseEventKind::ScrollUp;
        attached.mouse(up, KeyModifiers::NONE, (3, 3)).await;
        let (width, rows) = attach_pane_inner_size(&attached.state, pane).unwrap();
        publish_scrollback_window(&mut attached.state, pane, history_window(width, rows, 3));
        attached.state.request_scroll_offset(pane, 3);
        assert!(attached.state.holds_input());
        // `j` first moves the cursor down the screen.
        for _ in 0..rows + 3 {
            attached.take(down.clone()).await;
        }
        assert_eq!(attached.state.requested_scroll_offset(pane), Some(0));
        attached.take(down.clone()).await;
        attached.take(typed('x')).await;
        assert!(attached.state.holds_input(), "{down:?}");
        attached.sent_in_all(0).await;
        attached.state.exit_focused_scrollback();
        attached.take(typed('x')).await;
        attached.sent_in_all(1).await;
    }
}

/// So does a view that an action of a plugin or of `bmux` scrolls to its end.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wheeled_view_that_a_dispatched_action_scrolls_to_the_end_still_holds_input() {
    let mut attached = Attached::new("").await;
    let pane = attached.pane;
    let up = MouseEventKind::ScrollUp;
    attached.mouse(up, KeyModifiers::NONE, (3, 3)).await;
    let (width, rows) = attach_pane_inner_size(&attached.state, pane).unwrap();
    publish_scrollback_window(&mut attached.state, pane, history_window(width, rows, 3));
    attached.state.request_scroll_offset(pane, 3);
    let request = bmux_plugin_sdk::ActionDispatchRequest::new("scroll_bottom");
    let Attached { client, state, .. } = &mut attached;
    handle_attach_action_dispatch(client, request, state, None, true)
        .await
        .unwrap();
    assert_eq!(attached.state.requested_scroll_offset(pane), Some(0));
    assert!(attached.state.holds_input());
    attached.take(typed('x')).await;
    attached.sent_in_all(0).await;
}

/// A click that a program would take but scroll mode keeps says so. A button held since before
/// is dragged over history without the program, which still hears of the release.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_click_over_history_says_it_was_kept() {
    let left = MouseButton::Left;
    let right = MouseButton::Right;
    let program = "\x1b[?1049h\x1b[?1003h\x1b[?1006h";
    for (output, hints) in [(program, true), ("", false)] {
        let mut attached = Attached::new(output).await;
        assert!(enter_manual_copy_mode(&mut attached.state));
        attached
            .mouse(MouseEventKind::Down(right), KeyModifiers::NONE, (3, 3))
            .await;
        assert_eq!(attached.status().contains("input not sent"), hints);
    }

    let mut attached = Attached::new(program).await;
    attached
        .mouse(MouseEventKind::Down(left), KeyModifiers::NONE, (3, 3))
        .await;
    attached.sent_in_all(1).await;
    assert!(enter_manual_copy_mode(&mut attached.state));
    attached
        .mouse(MouseEventKind::Drag(left), KeyModifiers::NONE, (4, 3))
        .await;
    attached
        .mouse(MouseEventKind::Up(left), KeyModifiers::NONE, (4, 3))
        .await;
    attached.sent_in_all(2).await;
    assert_eq!(attached.state.mouse.pane_presses.len(), 0);
}

/// No text typed for a search gets to the pane: the view stays, though the wheel reaches the end, a
/// copy would leave it, or it was frozen for too long.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_view_stays_while_a_search_is_typed() {
    let press = |code| key(code, KeyModifiers::NONE, KeyEventKind::Press);
    let none = KeyModifiers::NONE;
    let clipboard = Destination {
        clipboard: true,
        primary: false,
    };
    for how in ["wheel", "copy", "copy asked for before"] {
        let mut attached = Attached::new("some text").await;
        let pane = attached.pane;
        attached.state.mouse.config.scroll_scrollback = true;
        attached.state.mouse.config.exit_scrollback_on_bottom = true;
        attached.state.mouse.config.selection_release =
            bmux_config::MouseSelectionReleaseBehavior::CopyAndExit;
        assert!(enter_manual_copy_mode(&mut attached.state));
        attached.state.deferred_copy = (how == "copy asked for before").then_some(DeferredCopy {
            pane,
            destination: clipboard,
            exit: true,
        });
        attached.take(typed('/')).await;
        assert!(super::super::history_search::typing(&attached.state));
        attached.take(typed('r')).await;
        match how {
            "wheel" => {
                for _ in 0..3 {
                    let down = MouseEventKind::ScrollDown;
                    attached.mouse(down, none, (3, 3)).await;
                }
            }
            "copy" => attached.select().await,
            _ => assert!(!attached.state.deferred_copy.unwrap().exit),
        }
        assert!(attached.state.scrollback_active_for(pane), "{how}");
        attached.take(typed('m')).await;
        attached.take(press(KeyCode::Enter)).await;
        assert_eq!(
            attached.state.last_search,
            Some(("rm".to_owned(), true)),
            "{how}"
        );
        attached.sent_in_all(0).await;
        // Typed no more, the wheel leaves the view as ever.
        clear_attach_selection_at(&mut attached.state, false, Instant::now());
        attached
            .mouse(MouseEventKind::ScrollDown, none, (3, 3))
            .await;
        assert!(!attached.state.scrollback_active_for(pane), "{how}");
    }

    let mut attached = Attached::new("").await;
    assert!(enter_manual_copy_mode(&mut attached.state));
    let view = attached.state.scrollback_for_mut(attached.pane).unwrap();
    view.pin = Some(ScrollbackPin {
        capture: None,
        pin_id: 1,
        total_scrolled_rows: 0,
        max_scrollback_offset: 0,
        stream_end: 0,
        created_epoch_secs: 0,
    });
    assert_eq!(expired_scrollback_pins(&attached.state, 100, 5).len(), 1);
    attached.take(typed('/')).await;
    assert_eq!(
        expired_scrollback_pins(&attached.state, 100, 5).first(),
        None
    );
    assert_eq!(next_scrollback_unfreeze(&attached.state, 100, 5), None);
    attached.take(press(KeyCode::Esc)).await;
    assert_eq!(expired_scrollback_pins(&attached.state, 100, 5).len(), 1);
}

/// What is typed, pasted or composed while a search asks for its text goes there: neither to the
/// pane nor to the hint that it was kept from it. Also where the mouse opened the view.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_search_takes_what_scroll_mode_would_hold() {
    let press = |code| key(code, KeyModifiers::NONE, KeyEventKind::Press);
    for read_only in [false, true] {
        let mut attached = Attached::new("").await;
        attached.select().await;
        attached.state.read_only = read_only;
        let search = &RuntimeAction::SearchForward;
        handle_attach_ui_action_at(search, &mut attached.state, Instant::now());
        assert!(attached.state.holds_input());
        attached.take(typed('n')).await;
        attached.take(Event::Paste("eed".into())).await;
        let Attached { client, state, .. } = &mut attached;
        native_committed_text(client, state, "le", true)
            .await
            .unwrap();
        assert!(!attached.status().contains("input not sent"));
        attached.take(press(KeyCode::Enter)).await;
        assert_eq!(
            attached.state.last_search,
            Some(("needle".to_owned(), true))
        );
        // Typed no more: held as ever.
        attached.take(typed('x')).await;
        assert!(attached.state.holds_input());
        assert_eq!(attached.status().contains("input not sent"), !read_only);
        attached.sent_in_all(0).await;
    }
}

/// The host terminal reports repeats and releases only while something tells them apart: a
/// typed key changes nothing, in the ordinary case of a program that did not ask.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_into_a_plain_pane_never_asks_the_host_for_key_events() {
    let ctrl_a = |kind| key(KeyCode::Char('a'), KeyModifiers::CONTROL, kind);
    let (press, release) = (KeyEventKind::Press, KeyEventKind::Release);
    let wanted = |attached: &Attached| host_key_events_wanted(&attached.state, &attached.processor);

    let mut attached = Attached::new("").await;
    assert!(!wanted(&attached));
    for character in "ls -la".chars() {
        attached.take(typed(character)).await;
        assert!(!wanted(&attached), "{character:?}");
    }
    for code in [KeyCode::Enter, KeyCode::Up, KeyCode::Backspace] {
        attached.take(key(code, KeyModifiers::NONE, press)).await;
        assert!(!wanted(&attached), "{code:?}");
    }
    // The prefix is held or waited on, until a key that types ends the chord.
    attached.take(ctrl_a(press)).await;
    assert!(wanted(&attached));
    attached.take(ctrl_a(release)).await;
    assert!(wanted(&attached));
    attached.take(ctrl_a(press)).await;
    attached.take(ctrl_a(release)).await;
    assert!(!wanted(&attached));
    // What is shown over the pane takes the keys.
    attached.select().await;
    assert!(wanted(&attached));

    // A program asks for releases, and for a while not.
    let mut attached = Attached::new("\x1b[>3u").await;
    assert!(wanted(&attached));
    let pane = attached.pane;
    bmux_attach_pipeline::render::append_pane_output(
        attached.state.pane_buffers.get_mut(&pane).unwrap(),
        b"\x1b[=2;3u",
    );
    assert!(!wanted(&attached));
}
