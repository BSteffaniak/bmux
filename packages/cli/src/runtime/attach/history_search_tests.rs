//! Searching scrollback views, moving through them by word, and selecting lines and blocks: an
//! attach view against a server whose pane is a real terminal grid.
use super::super::history_copy::tests::LivePane;
use super::super::history_search;
use super::super::input::{TerminalKeyCode, TerminalKeyEvent, TerminalKeyPhase, TerminalModifiers};
use super::tests::{attach_view_state_with_scrollback_fixture, disconnected_focus_test_client};
use super::*;
use crate::pane_runtime_client::history_tests::GridHistoryClient;
use bmux_pane_runtime_plugin_api::{
    attach_history_search_v1 as api, attach_runtime_state as state,
};
use bmux_plugin_sdk::TypedDispatchClient as _;
use bmux_terminal_grid::{
    GridLimits, SearchNumbering, SearchPlace, SearchText, TerminalGrid, row_text,
};

const WIDTH: u16 = 20;
const HEIGHT: u16 = 10;

/// An attached client in the scrollback view of its one pane, and the pane's server.
struct Attached {
    client: StreamingBmuxClient,
    state: AttachViewState,
    pane: Uuid,
    requests: switchy_async::sync::mpsc::BoundedReceiver<bmux_plugin::AsyncServiceRequest>,
    server: LivePane,
    /// The capture a frozen view shows.
    frozen: Option<GridHistoryClient>,
    /// What the pane prints after each search step it answers, and how large it gets.
    prints: Vec<u8>,
    resizes: Option<(u16, u16)>,
    /// How much one step goes through, and how many were answered.
    step_bytes: usize,
    steps: usize,
    /// Names the pane's terminal.
    history_id: Uuid,
}

fn printed(text: &str) -> TerminalGrid {
    let limits = GridLimits::default();
    let mut grid = TerminalGrid::new(WIDTH, HEIGHT, limits).unwrap();
    grid.process(text.as_bytes());
    grid
}

/// `count` numbered lines, each after the first ending the one before.
fn numbered(count: usize) -> String {
    (0..count)
        .map(|line| format!("line {line:05}"))
        .collect::<Vec<_>>()
        .join("\r\n")
}

impl Attached {
    /// Boxed: the view's state is large.
    fn new(text: &str, frozen: bool) -> std::pin::Pin<Box<impl Future<Output = Self>>> {
        Box::pin(Self::attach(text, frozen))
    }

    async fn attach(text: &str, frozen: bool) -> Self {
        let client = disconnected_focus_test_client().await;
        let mut state = attach_view_state_with_scrollback_fixture();
        let (sender, requests) = switchy_async::sync::mpsc::channel(4);
        state.async_services = Some(bmux_plugin::AsyncServiceClient::bind(1, sender).unwrap());
        let pane = state.focused_pane_id().unwrap();
        let grid = printed(text);
        let mut attached = Self {
            client,
            state,
            pane,
            requests,
            server: LivePane::new(printed(text)),
            frozen: None,
            prints: Vec::new(),
            resizes: None,
            step_bytes: 4096,
            steps: 0,
            history_id: Uuid::from_u128(1),
        };
        attached.size(WIDTH, HEIGHT);
        attached.local().process(text.as_bytes());
        assert!(enter_attach_scrollback(&mut attached.state));
        if frozen {
            let mut capture = GridHistoryClient::filled(WIDTH, HEIGHT, 0);
            capture.grid = grid;
            attached.state.scrollback_for_mut(pane).unwrap().pin = Some(capture.pin());
            attached.frozen = Some(capture);
        }
        attached.run().await;
        attached
    }

    fn local(&mut self) -> &mut bmux_terminal_grid::TerminalGridStream {
        &mut self
            .state
            .pane_buffers
            .get_mut(&self.pane)
            .unwrap()
            .terminal_grid
    }

    /// The pane's place on this client's screen.
    fn size(&mut self, width: u16, height: u16) {
        let layout = self.state.cached_layout_state.as_mut().unwrap();
        let surface = &mut layout.scene.surfaces[0];
        (surface.content_rect.w, surface.content_rect.h) = (width, height);
        (surface.rect.w, surface.rect.h) = (width + 2, height + 2);
        self.local().resize(width, height).unwrap();
    }

    fn print(&mut self, bytes: &[u8]) {
        self.server.grid.process(bytes);
        self.local().process(bytes);
    }

    /// The server's next step of a search. The pane prints or is resized after it.
    fn search_step(&mut self, payload: &[u8]) -> Vec<u8> {
        #[derive(serde::Deserialize)]
        struct Search {
            session_id: Uuid,
            pane_id: Uuid,
            capture: Option<api::SearchCapture>,
            text: String,
            ignore_case: bool,
            before: Option<api::HistoryPlace>,
        }
        let search: Search = bmux_plugin_sdk::decode_service_message(payload).unwrap();
        assert_eq!(
            (search.session_id, search.pane_id),
            (self.state.attached_id, self.pane)
        );
        let (grid, numbering) = match (&search.capture, &self.frozen) {
            (Some(_), Some(frozen)) => (&frozen.grid, SearchNumbering::Held),
            (None, None) => (&self.server.grid, SearchNumbering::Lifetime),
            _ => panic!("a search of the other history"),
        };
        let before = search.before.map(|before| SearchPlace {
            line: before.line,
            column: before.column as usize,
        });
        let text = SearchText::new(&search.text, search.ignore_case).unwrap();
        let step = grid
            .search_chunk(numbering, before, self.step_bytes)
            .find(&text, 4096);
        let place = |place: SearchPlace| api::HistoryPlace {
            line: place.line,
            column: u32::try_from(place.column).unwrap(),
        };
        let step = api::HistorySearchStep {
            matches: step
                .matches
                .iter()
                .map(|found| api::HistoryMatch {
                    start: place(found.start),
                    end: place(found.end),
                    row: found.row,
                })
                .collect(),
            next: step.next.map(place),
            history_id: self.history_id,
            width: u32::try_from(grid.width()).unwrap(),
            screen_rows: u32::try_from(grid.height()).unwrap(),
            total_scrolled_rows: grid.total_scrolled_rows(),
            oldest_line: grid.search_oldest_line(),
            settled_line: grid.search_settled_line(),
            alternate_screen: grid.mode() == bmux_terminal_grid::GridMode::Alternate,
        };
        self.steps += 1;
        let prints = self.prints.clone();
        self.print(&prints);
        if let Some((width, height)) = self.resizes.take() {
            self.server.grid.resize(width, height).unwrap();
            self.size(width, height);
        }
        bmux_plugin_sdk::encode_service_message(&Ok::<_, state::HistoryFetchError>(step)).unwrap()
    }

    async fn answer(&mut self, request: bmux_plugin::AsyncServiceRequest) {
        /// The older call for the same rows, which [`LivePane`] answers.
        #[derive(serde::Serialize)]
        struct Windows {
            session_id: Uuid,
            windows: Vec<state::PaneGridWindowRequest>,
        }
        #[derive(serde::Deserialize)]
        struct PointerWindows {
            format_version: u32,
            session_id: Uuid,
            windows: Vec<state::PaneGridWindowRequest>,
        }
        let payload = request.payload.clone();
        let answer = match request.operation.as_str() {
            "capabilities" => Ok(bmux_plugin_sdk::encode_service_message(
                &bmux_pane_runtime_plugin_api::pane_runtime_pointer_grid_v3::GridCapabilities {
                    format_versions: vec![1],
                },
            )
            .unwrap()),
            "windows" => {
                let asked: PointerWindows =
                    bmux_plugin_sdk::decode_service_message(&payload).unwrap();
                assert_eq!(asked.format_version, 1);
                let asked = Windows {
                    session_id: asked.session_id,
                    windows: asked.windows,
                };
                self.server
                    .invoke_service_raw(
                        &request.capability,
                        request.kind,
                        &request.interface_id,
                        "attach-pane-grid-window-state",
                        bmux_plugin_sdk::encode_service_message(&asked).unwrap(),
                    )
                    .await
                    .map_err(|error| error.to_string())
            }
            "search-history" => Ok(self.search_step(&payload)),
            "captured-images" => {
                let none =
                    bmux_pane_runtime_plugin_api::attach_captured_images_v1::CapturedImages {
                        epoch: Uuid::nil(),
                        images: Vec::new(),
                    };
                Ok(
                    bmux_plugin_sdk::encode_service_message(&Ok::<_, state::AttachStateError>(
                        none,
                    ))
                    .unwrap(),
                )
            }
            operation => {
                let (capability, interface) = (&request.capability, &request.interface_id);
                let answer = if let Some(frozen) = self.frozen.as_mut() {
                    frozen
                        .invoke_service_raw(capability, request.kind, interface, operation, payload)
                        .await
                } else {
                    self.server
                        .invoke_service_raw(capability, request.kind, interface, operation, payload)
                        .await
                };
                answer.map_err(|error| error.to_string())
            }
        };
        // A search or a read that was given up no longer listens.
        let _ = request.respond(answer);
    }

    /// One pass of the attach loop, waiting for what comes next. False when nothing does.
    async fn pass(&mut self) -> bool {
        settle_scrollback_moves(&mut self.client, &mut self.state, Instant::now()).unwrap();
        ensure_pane_scrollback_windows(&mut self.client, &mut self.state, false).unwrap();
        let idle = self.state.scrollback_fetch.is_none() && !history_search::searching(&self.state);
        let wait = Duration::from_millis(if idle { 1 } else { 20_000 });
        let (state, requests) = (&mut self.state, &mut self.requests);
        let (fetch, search) = (&mut state.scrollback_fetch, &mut state.search);
        switchy_async::select! {
            request = requests.recv() => {
                self.answer(request.unwrap()).await;
            }
            answer = history_search::next_answer(search) => {
                history_search::take_answer(&mut self.state, answer);
            }
            window = async {
                match fetch.as_mut() {
                    Some(fetch) => (&mut fetch.task).await,
                    None => std::future::pending().await,
                }
            } => {
                let request = self.state.scrollback_fetch.take().unwrap().request;
                let wanted = self.state.requested_scroll_offset(self.pane) == Some(request.offset)
                    && self.state.scroll_boundary.get(&self.pane).copied() == request.boundary;
                match window.unwrap() {
                    super::super::scrollback_fetch::Outcome::Ready(window) if wanted => {
                        publish_scrollback_window(&mut self.state, self.pane, window.window);
                    }
                    super::super::scrollback_fetch::Outcome::Failed(error) => panic!("{error}"),
                    _ => {}
                }
            }
            () = switchy_async::time::sleep(wait) => {
                assert!(idle, "nothing answers");
                return false;
            }
        }
        true
    }

    /// Until everything asked for has come.
    async fn run(&mut self) {
        while self.pass().await {}
    }

    fn act(&mut self, action: &RuntimeAction) {
        handle_attach_ui_action_at(action, &mut self.state, Instant::now());
    }

    fn key(&mut self, code: TerminalKeyCode) -> bool {
        let key = TerminalKeyEvent {
            code,
            kind: TerminalKeyPhase::Press,
            modifiers: TerminalModifiers::default(),
        };
        history_search::handle_key(&mut self.state, &key)
    }

    /// Type `text` and nothing more.
    async fn type_text(&mut self, action: &RuntimeAction, text: &str) {
        self.act(action);
        self.run().await;
        for ch in text.chars() {
            assert!(self.key(TerminalKeyCode::Char(ch)));
        }
        self.run().await;
    }

    async fn search(&mut self, action: &RuntimeAction, text: &str) {
        self.type_text(action, text).await;
        assert!(self.key(TerminalKeyCode::Enter));
        self.run().await;
    }

    async fn go(&mut self, action: &RuntimeAction) {
        self.act(action);
        self.run().await;
    }

    fn rows(&self) -> Vec<String> {
        let window = self.state.pane_buffers[&self.pane]
            .scrollback_window
            .as_ref()
            .unwrap();
        window
            .rows
            .iter()
            .map(|row| row_text(row, window.projection_width))
            .collect()
    }

    fn cursor(&self) -> AttachScrollbackCursor {
        self.state.scrollback_for(self.pane).unwrap().cursor
    }

    /// The text from the cursor to the end of its row.
    fn at_cursor(&self) -> String {
        let cursor = self.cursor();
        let window = self.state.pane_buffers[&self.pane]
            .scrollback_window
            .as_ref()
            .unwrap();
        super::super::history_copy::grid_row_text_range(
            &window.rows[cursor.row],
            window.projection_width,
            cursor.col,
            usize::MAX,
        )
        .trim_end()
        .to_string()
    }

    /// The marked columns of each row on screen, and whether they are the match under the cursor.
    fn marks(&self) -> Vec<(usize, usize, usize, bool)> {
        let view = self.state.scrollback_for(self.pane);
        let buffer = &self.state.pane_buffers[&self.pane];
        let top = buffer.scrollback_viewport_base(view.as_ref()).top_line();
        buffer
            .search_marks
            .iter()
            .map(|mark| {
                let row = usize::try_from(mark.line - top).unwrap();
                (row, mark.start_col, mark.end_col, mark.current)
            })
            .collect()
    }

    fn status(&self) -> &str {
        self.state.transient_status.as_deref().unwrap_or_default()
    }

    fn offset(&self) -> usize {
        self.state.scrollback_for(self.pane).unwrap().offset
    }

    async fn copied(&mut self) -> String {
        use super::super::history_copy::read;
        let request = match selection_source(&self.state) {
            SelectionSource::Screen => return selected_attach_text(&mut self.state).unwrap(),
            SelectionSource::History(request) => *request,
            SelectionSource::Unreadable => panic!("unreadable"),
        };
        let read = if let Some(frozen) = self.frozen.as_mut() {
            read(frozen, request).await
        } else {
            read(&mut self.server, request).await
        };
        read.unwrap().text
    }
}

#[switchy_async::test]
async fn text_is_found_anywhere_in_the_history() {
    for frozen in [false, true] {
        let mut attached = Attached::new(&numbered(700), frozen).await;
        // From the last line down: nowhere, so on from the oldest.
        attached
            .search(&RuntimeAction::SearchForward, "line 000")
            .await;
        assert_eq!(attached.at_cursor(), "line 00000");
        assert_eq!(attached.status(), "/line 000  1/100 (wrapped)");
        assert!(attached.steps > 2, "searched in steps");
        attached.go(&RuntimeAction::SearchNext).await;
        attached.go(&RuntimeAction::SearchNext).await;
        assert_eq!(attached.at_cursor(), "line 00002");
        assert_eq!(attached.status(), "/line 000  3/100");
        attached.go(&RuntimeAction::SearchPrevious).await;
        assert_eq!(attached.at_cursor(), "line 00001");
        // Several at once, across the end.
        for _ in 0..3 {
            attached.act(&RuntimeAction::SearchPrevious);
        }
        attached.run().await;
        assert_eq!(attached.at_cursor(), "line 00098", "frozen: {frozen}");

        // All matches on screen are marked, the one at the cursor apart.
        let marks = attached.marks();
        let cursor = attached.cursor();
        assert!(
            marks
                .iter()
                .all(|(_, start, end, _)| (*start, *end) == (0, 8))
        );
        assert_eq!(
            marks
                .iter()
                .filter(|mark| mark.3)
                .map(|mark| mark.0)
                .collect::<Vec<_>>(),
            [cursor.row]
        );
        let shown = attached
            .rows()
            .iter()
            .filter(|row| row.starts_with("line 000"))
            .count();
        assert_eq!(marks.len(), shown);

        // The other way, and with nothing typed: the same text again.
        attached.go(&RuntimeAction::ScrollBottom).await;
        attached.act(&RuntimeAction::SearchBackward);
        attached.run().await;
        assert!(attached.key(TerminalKeyCode::Enter));
        attached.run().await;
        assert_eq!(attached.at_cursor(), "line 00099");
        attached.go(&RuntimeAction::SearchNext).await;
        assert_eq!(attached.at_cursor(), "line 00098");
    }
}

#[switchy_async::test]
async fn matches_are_shown_while_the_text_is_typed() {
    let mut attached = Attached::new(&numbered(300), false).await;
    let before = (attached.rows(), attached.cursor());
    attached
        .type_text(&RuntimeAction::SearchBackward, "line 0012")
        .await;
    assert_eq!(attached.at_cursor(), "line 00129");
    assert_eq!(attached.status(), "?line 0012▏  10/10");
    assert_ne!(attached.marks(), []);
    // Another letter looks again from the start, not from there.
    assert!(attached.key(TerminalKeyCode::Backspace));
    attached.run().await;
    assert_eq!(attached.at_cursor(), "line 00199");
    // Text that is nowhere, and none at all, leave the view where it was.
    assert!(attached.key(TerminalKeyCode::Char('x')));
    attached.run().await;
    assert_eq!(attached.status(), "?line 001x▏  no match");
    assert_eq!((attached.rows(), attached.cursor()), before);
    assert!(attached.key(TerminalKeyCode::Backspace));
    attached.run().await;
    assert_eq!(attached.at_cursor(), "line 00199");
    // Given up: as if nothing had been looked for.
    assert!(attached.key(TerminalKeyCode::Esc));
    attached.run().await;
    assert_eq!((attached.rows(), attached.cursor()), before);
    assert_eq!(attached.marks(), []);
    assert_eq!(attached.status(), "");
    assert!(attached.state.scrollback_active());
    // Keys do what they always do again.
    assert!(!attached.key(TerminalKeyCode::Char('n')));
}

#[switchy_async::test]
async fn giving_up_goes_back_to_where_a_scrolled_view_was() {
    for frozen in [false, true] {
        let mut attached = Attached::new(&numbered(700), frozen).await;
        for _ in 0..12 {
            attached.go(&RuntimeAction::ScrollUpPage).await;
        }
        let before = (attached.rows(), attached.cursor());
        attached
            .type_text(&RuntimeAction::SearchBackward, "00012")
            .await;
        assert_eq!(attached.at_cursor(), "00012");
        if !frozen {
            attached.print(b"\r\nmore\r\nand more");
        }
        assert!(attached.key(TerminalKeyCode::Esc));
        attached.run().await;
        assert_eq!((attached.rows(), attached.cursor()), before);
    }
}

#[switchy_async::test]
async fn upper_case_letters_make_case_matter() {
    let mut attached = Attached::new("Error\r\nerror\r\nERROR\r\n", false).await;
    for (text, count) in [("error", 3), ("Error", 1), ("ERR", 1)] {
        attached.search(&RuntimeAction::SearchBackward, text).await;
        assert!(
            attached.status().contains(&format!("/{count}")),
            "{}",
            attached.status()
        );
    }
}

/// Soft-wrapped rows are one text, also of wide characters that do not fit at the end of one.
#[switchy_async::test]
async fn matches_across_wrapped_rows_and_in_wide_text() {
    for frozen in [false, true] {
        let text = format!(
            "{}needle in 漢字かな混じり文 and cafe\u{301}\r\n{}",
            "-".repeat(17),
            numbered(100)
        );
        let mut attached = Attached::new(&text, frozen).await;
        attached
            .search(&RuntimeAction::SearchBackward, "needle")
            .await;
        assert_eq!(
            (attached.cursor().col, attached.at_cursor()),
            (17, "nee".into())
        );
        let row = attached.cursor().row;
        assert_eq!(
            attached.marks(),
            [(row, 17, 20, true), (row + 1, 0, 3, true)]
        );

        attached.go(&RuntimeAction::ScrollBottom).await;
        attached
            .search(&RuntimeAction::SearchBackward, "かな混じり")
            .await;
        assert_eq!(attached.status(), "?かな混じり  1/1");
        let marked: usize = attached.marks().iter().map(|mark| mark.2 - mark.1).sum();
        // The last of them did not fit, so that its row's last column is blank.
        assert_eq!(marked, 11, "both columns of each");
        assert!(attached.at_cursor().starts_with("かな"));

        for text in ["café", "cafe\u{301}", "cafe"] {
            attached.go(&RuntimeAction::ScrollBottom).await;
            attached.search(&RuntimeAction::SearchBackward, text).await;
            assert!(attached.status().ends_with("1/1"), "{}", attached.status());
        }
    }
}

/// At another width than its capture's, a frozen view's rows break elsewhere.
#[switchy_async::test]
async fn a_frozen_view_is_searched_at_another_width() {
    for width in [33, 9] {
        let text = (0..400)
            .map(|line| format!("line {line:05} {}", "ab ".repeat(line % 13)))
            .collect::<Vec<_>>()
            .join("\r\n");
        let mut attached = Attached::new(&text, true).await;
        attached.size(width, HEIGHT);
        attached.run().await;
        attached
            .search(&RuntimeAction::SearchBackward, "line 001")
            .await;
        for line in (100..200).rev() {
            let cursor = attached.cursor();
            let start = format!("line {line:05}");
            let shown = start.len().min(usize::from(width));
            assert_eq!(attached.at_cursor()[..shown], start[..shown]);
            assert!(
                attached
                    .marks()
                    .contains(&(cursor.row, 0, shown.min(8), true))
            );
            attached.go(&RuntimeAction::SearchNext).await;
        }
        // Where the view goes on from there fits what it showed.
        let top = attached.rows()[0].clone();
        attached.go(&RuntimeAction::ScrollUpLine).await;
        assert_eq!(attached.rows()[1], top);
    }
}

#[switchy_async::test]
async fn output_that_arrives_during_a_search_is_searched_too() {
    let mut attached = Attached::new(&numbered(700), false).await;
    attached.prints = b"\r\nline 00012 again".to_vec();
    attached.type_text(&RuntimeAction::SearchBackward, "").await;
    assert!(attached.key(TerminalKeyCode::Char('x')));
    assert!(attached.key(TerminalKeyCode::Backspace));
    for ch in "line 00012".chars() {
        assert!(attached.key(TerminalKeyCode::Char(ch)));
    }
    while attached.steps < 6 {
        assert!(attached.pass().await);
    }
    attached.prints.clear();
    attached.run().await;
    let printed = attached.steps_that_printed();
    assert!(printed >= 5);
    assert!(
        attached.status().ends_with(&format!("/{}", printed + 1)),
        "{} after {printed}",
        attached.status()
    );

    // And so is what comes once it was over. The view stays where it is.
    assert!(attached.key(TerminalKeyCode::Enter));
    attached.go(&RuntimeAction::SearchNext).await;
    let shown = attached.at_cursor();
    attached.print(b"\r\nline 00012 once more\r\n");
    attached.run().await;
    assert_eq!(attached.at_cursor(), shown);
    attached.go(&RuntimeAction::ScrollBottom).await;
    ensure_pane_scrollback_windows(&mut attached.client, &mut attached.state, true).unwrap();
    attached.run().await;
    let row = attached
        .rows()
        .iter()
        .position(|row| row.contains("once more"))
        .unwrap();
    assert!(attached.marks().iter().any(|mark| mark.0 == row));
}

/// A wrapped line that ends in blanks takes fewer rows once it is history, which renumbers the rows
/// before it: between two steps, once all was searched, and while the view goes to a match.
#[switchy_async::test]
async fn a_padded_line_that_is_completed_hides_no_match() {
    let padded = format!("\r\nx{}\r\ny", " ".repeat(70))
        .repeat(6)
        .into_bytes();
    let mut attached = Attached::new(&numbered(3000), false).await;
    attached.prints.clone_from(&padded);
    attached.act(&RuntimeAction::SearchBackward);
    attached.key(TerminalKeyCode::Char('l'));
    history_search::handle_text(&mut attached.state, "ine");
    while attached.steps < 6 {
        assert!(attached.pass().await);
    }
    // It would search what was printed, and print again, for ever.
    attached.prints.clear();
    attached.run().await;
    assert!(attached.key(TerminalKeyCode::Enter));
    attached.run().await;
    let grid = &attached.server.grid;
    let rows = grid.total_scrolled_rows() + u64::from(HEIGHT);
    assert!(rows > grid.main_row_count() as u64, "rows were renumbered");
    assert_eq!(attached.status(), "?line  3000/3000");
    assert_eq!(attached.at_cursor(), "line 02999");

    // From match to match, with rows renumbered on the way to each.
    for line in (2900..2999).rev() {
        attached.print(&padded);
        attached.go(&RuntimeAction::SearchNext).await;
        assert_eq!(attached.at_cursor(), format!("line {line:05}"));
        let cursor = attached.cursor();
        assert!(attached.marks().contains(&(cursor.row, 0, 4, true)));
    }
    // And far away, where no row is known any more.
    attached.act(&RuntimeAction::ScrollTop);
    attached.run().await;
    attached.print(&padded.repeat(40));
    attached.go(&RuntimeAction::SearchNext).await;
    let first = attached.at_cursor();
    assert!(first.starts_with("line 0"), "{first}");
    for _ in 0..3 {
        attached.act(&RuntimeAction::SearchNext);
    }
    attached.run().await;
    assert!(
        attached.at_cursor().starts_with("line 029"),
        "the newest, after the oldest"
    );
}

impl Attached {
    /// How many printed lines the pane got beyond the numbered ones.
    fn steps_that_printed(&self) -> usize {
        self.server
            .grid
            .all_main_rows_slow()
            .iter()
            .filter(|row| row_text(row, usize::from(WIDTH)).contains("again"))
            .count()
    }
}

/// A resize renumbers a live pane's rows, also between two steps.
#[switchy_async::test]
async fn a_resize_during_a_search_starts_it_again() {
    let text = (0..700)
        .map(|line| format!("line {line:05} which wraps"))
        .collect::<Vec<_>>()
        .join("\r\n");
    for size in [(40, HEIGHT), (13, HEIGHT), (WIDTH, 16), (WIDTH, 6)] {
        let mut attached = Attached::new(&text, false).await;
        attached.resizes = Some(size);
        attached
            .search(&RuntimeAction::SearchBackward, "line 0012")
            .await;
        assert_eq!(attached.resizes, None);
        assert_eq!(attached.status(), "?line 0012  10/10", "{size:?}");
        assert!(attached.at_cursor().starts_with("line 00129"));
        // And when it is over.
        let size = (25, 12);
        attached.server.grid.resize(size.0, size.1).unwrap();
        attached.size(size.0, size.1);
        attached.run().await;
        attached.go(&RuntimeAction::ScrollBottom).await;
        attached.go(&RuntimeAction::SearchNext).await;
        assert!(attached.at_cursor().starts_with("line 00129"));
        attached.go(&RuntimeAction::SearchNext).await;
        assert!(attached.at_cursor().starts_with("line 00128"));
    }
}

/// Narrowing wraps the history into more rows than ever scrolled. All of it is still reached.
#[switchy_async::test]
async fn a_narrowed_pane_is_searched_to_its_oldest_line() {
    let text = (0..1000)
        .map(|line| format!("line {line:05} {}", "x".repeat(24)))
        .collect::<Vec<_>>()
        .join("\r\n");
    for frozen in [false, true] {
        let mut attached = Attached::new("", false).await;
        attached.server.grid.resize(40, 4).unwrap();
        attached.size(40, 4);
        attached.print(text.as_bytes());
        attached.server.grid.resize(10, 4).unwrap();
        attached.size(10, 4);
        if frozen {
            let mut capture = GridHistoryClient::filled(10, 4, 0);
            capture.grid = attached.server.grid.clone();
            attached.state.exit_scrollback_for(attached.pane);
            assert!(enter_attach_scrollback(&mut attached.state));
            let view = attached.state.scrollback_for_mut(attached.pane);
            view.unwrap().pin = Some(capture.pin());
            attached.frozen = Some(capture);
        }
        attached.run().await;
        let grid = &attached.server.grid;
        assert!(grid.main_row_count() as u64 > 3 * grid.total_scrolled_rows());
        attached.search(&RuntimeAction::SearchForward, "line").await;
        attached.go(&RuntimeAction::ScrollTop).await;
        attached.go(&RuntimeAction::MoveCursorLineStart).await;
        for line in 1..200 {
            attached.go(&RuntimeAction::SearchNext).await;
            assert_eq!(attached.status(), format!("/line  {}/1000", line + 1));
            let mark = (attached.cursor().row, 0, 4, true);
            assert!(attached.marks().contains(&mark), "{line}: {frozen}");
        }
        // From the newest line to old ones, across the whole history.
        attached.go(&RuntimeAction::ScrollBottom).await;
        for _ in 0..900 {
            attached.act(&RuntimeAction::SearchPrevious);
        }
        attached.run().await;
        assert_eq!(attached.status(), "/line  101/1000", "{frozen}");
        // Words go on from view to view there, too.
        for _ in 0..90 {
            attached.act(&RuntimeAction::MoveCursorPreviousWord);
        }
        attached.run().await;
        assert_eq!(attached.at_cursor(), "line 00070", "{frozen}");
        for _ in 0..30 {
            attached.act(&RuntimeAction::MoveCursorNextWord);
        }
        attached.run().await;
        assert_eq!(attached.at_cursor(), "line 00080", "{frozen}");
    }
}

/// A match the history dropped is nowhere to go to, which is said.
#[switchy_async::test]
async fn a_match_that_is_not_reached_is_told() {
    let mut attached = Attached::new(&numbered(700), false).await;
    attached
        .search(&RuntimeAction::SearchBackward, "line")
        .await;
    assert_eq!(attached.status(), "?line  700/700");
    attached.print(b"\x1b[3J\x1b[2J\x1b[Hline 1");
    for _ in 0..300 {
        attached.act(&RuntimeAction::SearchNext);
    }
    let mut told = false;
    while attached.pass().await {
        told |= attached.status().ends_with(" (not reached)");
    }
    assert!(told, "{}", attached.status());
    assert!(!history_search::jumping(&attached.state, attached.pane));
}

/// A restarted pane has another terminal: what was found in the one before is found no more, also
/// when the new program has printed more already.
#[switchy_async::test]
async fn a_restarted_pane_is_searched_again() {
    let mut attached = Attached::new(&numbered(300), false).await;
    attached
        .search(&RuntimeAction::SearchBackward, "line")
        .await;
    assert_eq!(attached.status(), "?line  300/300");
    let output = format!("{}line of the new program", "other\r\n".repeat(900));
    attached.server = LivePane::new(printed(&output));
    attached.history_id = Uuid::from_u128(2);
    *attached.local() =
        bmux_terminal_grid::TerminalGridStream::new(WIDTH, HEIGHT, GridLimits::default()).unwrap();
    attached.local().process(output.as_bytes());
    attached.state.scrollback_cache.invalidate(attached.pane);
    attached.run().await;
    attached.go(&RuntimeAction::SearchNext).await;
    let status = attached.status();
    assert!(status.starts_with("?line  1/1"), "{status}");
}

/// The wheel and a drag win against a match the view is on its way to, and against words.
#[switchy_async::test]
async fn the_mouse_wins_against_a_jump() {
    let left = MouseButton::Left;
    for action in [
        RuntimeAction::SearchNext,
        RuntimeAction::MoveCursorPreviousWord,
    ] {
        for wheel in [true, false] {
            let mut attached = Attached::new(&numbered(700), false).await;
            attached
                .search(&RuntimeAction::SearchBackward, "line 0010")
                .await;
            attached.go(&RuntimeAction::ScrollBottom).await;
            attached.go(&RuntimeAction::ScrollUpPage).await;
            for _ in 0..60 {
                attached.act(&action);
            }
            // The rows it needs are asked for.
            let Attached { client, state, .. } = &mut attached;
            settle_scrollback_moves(client, state, Instant::now()).unwrap();
            let pane = attached.pane;
            assert!(awaits_scrolled_view(&attached.state, pane));
            let content = attach_scene_pane_content_rect(&attached.state, pane).unwrap();
            let event = |kind, row| MouseEvent {
                kind,
                column: content.x + 2,
                row: content.y + row,
                modifiers: KeyModifiers::NONE,
            };
            let state = &mut attached.state;
            if wheel {
                let down = MouseEventKind::ScrollDown;
                assert!(handle_attach_mouse_scrollback_for(state, pane, down));
            } else {
                let down = event(MouseEventKind::Down(left), 2);
                let drag = event(MouseEventKind::Drag(left), 4);
                assert!(maybe_begin_attach_mouse_selection_drag(
                    state,
                    Some(pane),
                    down
                ));
                assert!(handle_attach_mouse_selection_drag_at(
                    state,
                    drag,
                    Instant::now()
                ));
            }
            let asked = attached.state.requested_scroll_offset(pane);
            assert!(attached.state.word_moves.is_none());
            assert!(!history_search::jumping(&attached.state, pane));
            attached.run().await;
            assert_eq!(attached.state.requested_scroll_offset(pane), asked);
            assert_eq!(Some(attached.offset()), asked);
            assert_eq!(attached.state.selection_active(), !wheel);
        }
    }
}

/// A selection begins at the match or the word the cursor is on its way to.
#[switchy_async::test]
async fn a_selection_waits_for_the_match_and_the_word() {
    for (shape, copied) in [
        (RuntimeAction::BeginSelection, "0100\nline 00101\nline 00"),
        (
            RuntimeAction::BeginLineSelection,
            "line 00100\nline 00101\nline 00102",
        ),
        (RuntimeAction::BeginBlockSelection, "0\n0\n0"),
    ] {
        for frozen in [false, true] {
            let mut attached = Attached::new(&numbered(700), frozen).await;
            attached
                .search(&RuntimeAction::SearchBackward, "0100")
                .await;
            attached.go(&RuntimeAction::ScrollBottom).await;
            attached.act(&RuntimeAction::SearchNext);
            attached.act(&shape);
            assert!(!attached.state.selection_active());
            attached.run().await;
            attached.go(&RuntimeAction::MoveCursorDown).await;
            attached.go(&RuntimeAction::MoveCursorDown).await;
            assert_eq!(attached.copied().await, copied, "{frozen}");
        }
    }

    // From match to match, all keys at once, and copied from there.
    let mut attached = Attached::new(&numbered(700), false).await;
    attached.search(&RuntimeAction::SearchBackward, "00").await;
    attached.go(&RuntimeAction::ScrollBottom).await;
    for action in [
        RuntimeAction::SearchNext,
        RuntimeAction::MoveCursorPreviousWord,
        RuntimeAction::BeginLineSelection,
        RuntimeAction::SearchNext,
        RuntimeAction::SearchNext,
        RuntimeAction::CopyScrollback,
    ] {
        attached.act(&action);
    }
    assert!(attached.state.deferred_copy.is_some());
    attached.run().await;
    let view = attached.state.scrollback_for(attached.pane).unwrap();
    assert_eq!(view.selection_shape, SelectionShape::Lines);
    assert!(!awaits_scrolled_view(&attached.state, attached.pane));
    let copied = attached.copied().await;
    assert_eq!(copied.lines().count(), 3, "{copied}");

    // Another motion does not lose it: it begins where the cursor is by then.
    attached.act(&RuntimeAction::ExitScrollMode);
    assert!(!attached.state.selection_active());
    attached.go(&RuntimeAction::ScrollBottom).await;
    attached.act(&RuntimeAction::SearchNext);
    attached.act(&RuntimeAction::BeginLineSelection);
    attached.act(&RuntimeAction::MoveCursorUp);
    assert!(attached.state.selection_active());
    assert!(!history_search::jumping(&attached.state, attached.pane));
}

#[switchy_async::test]
async fn a_search_under_way_is_stopped() {
    let mut attached = Attached::new(&numbered(2000), false).await;
    attached.type_text(&RuntimeAction::SearchForward, "").await;
    for ch in "line".chars() {
        attached.key(TerminalKeyCode::Char(ch));
    }
    assert!(attached.key(TerminalKeyCode::Enter));
    let before = (attached.rows(), attached.cursor());
    while attached.steps < 2 || attached.marks().is_empty() {
        assert!(attached.pass().await);
    }
    assert!(
        attached.status().ends_with("+ matches"),
        "{}",
        attached.status()
    );
    attached.act(&RuntimeAction::ExitScrollMode);
    assert_eq!(attached.status(), "search stopped");
    assert!(attached.state.scrollback_active(), "only the search ends");
    attached.run().await;
    assert!(attached.steps <= 3, "{} steps", attached.steps);
    assert_eq!((attached.rows(), attached.cursor()), before);
    // What was found stays, and the next stop leaves the view.
    assert_ne!(attached.marks(), []);
    attached.go(&RuntimeAction::ExitScrollMode).await;
    assert!(!attached.state.scrollback_active());

    // Leaving in any other way ends it too.
    let mut attached = Attached::new(&numbered(2000), true).await;
    attached.type_text(&RuntimeAction::SearchForward, "").await;
    attached.key(TerminalKeyCode::Char('l'));
    assert!(attached.pass().await);
    attached.state.exit_scrollback_for(attached.pane);
    attached.run().await;
    assert!(attached.steps <= 2);
    assert!(attached.state.search.is_none());
}

/// As much history as a pane keeps: every step is a small part of it.
#[switchy_async::test]
async fn the_longest_history_is_searched_in_small_steps() {
    let limit = GridLimits::default().scrollback_rows;
    let mut attached = Attached::new(&numbered(limit + 500), false).await;
    attached.step_bytes = 128 * 1024;
    attached.search(&RuntimeAction::SearchForward, "line").await;
    let held = attached.server.grid.main_row_count();
    assert!(held >= limit);
    assert!(
        attached.status().ends_with(&format!("1/{held} (wrapped)")),
        "{}",
        attached.status()
    );
    assert!(attached.steps > 5, "{} steps", attached.steps);
    attached.go(&RuntimeAction::SearchPrevious).await;
    assert_eq!(
        attached.at_cursor(),
        format!("line {:05}", limit + 499),
        "the newest"
    );
}

#[switchy_async::test]
async fn the_copied_screen_of_a_full_screen_program_is_searched() {
    let mut attached = Attached::new("shell needle\r\n", false).await;
    attached.state.exit_scrollback_for(attached.pane);
    attached.print(b"\x1b[?1049h\x1b[Hone needle\r\ntwo needles");
    attached.go(&RuntimeAction::EnterScrollMode).await;
    attached
        .search(&RuntimeAction::SearchBackward, "needle")
        .await;
    assert_eq!(attached.status(), "?needle  2/2");
    assert_eq!(attached.cursor(), AttachScrollbackCursor { row: 1, col: 4 });
    attached.go(&RuntimeAction::SearchNext).await;
    assert_eq!(attached.cursor(), AttachScrollbackCursor { row: 0, col: 4 });
    assert_eq!(attached.steps, 0, "nothing is asked of the server");

    // The program takes over a live view that is being searched.
    let mut attached = Attached::new(&numbered(300), false).await;
    attached.prints = b"\x1b[?1049h".to_vec();
    attached
        .search(&RuntimeAction::SearchBackward, "line")
        .await;
    assert_eq!(
        attached.status(),
        "?line  a full-screen program took over the pane"
    );
}

#[switchy_async::test]
async fn pasted_and_composed_text_is_typed() {
    let mut attached = Attached::new(&numbered(100), false).await;
    attached.type_text(&RuntimeAction::SearchBackward, "").await;
    assert!(native_capture_committed_text(&mut attached.state, "line ").await);
    assert!(history_search::handle_text(
        &mut attached.state,
        "\n00012\nnot this"
    ));
    attached.run().await;
    assert_eq!(attached.at_cursor(), "line 00012");
    let mut control = |ch| {
        let key = TerminalKeyEvent {
            code: TerminalKeyCode::Char(ch),
            kind: TerminalKeyPhase::Press,
            modifiers: TerminalModifiers {
                control: true,
                ..TerminalModifiers::default()
            },
        };
        assert!(history_search::handle_key(&mut attached.state, &key));
    };
    control('w');
    control('w');
    attached.run().await;
    assert_eq!(attached.status(), "?▏");
    // Emptied, and once more: given up.
    assert!(attached.key(TerminalKeyCode::Backspace));
    attached.run().await;
    assert!(attached.state.search.is_none());
    assert!(!history_search::handle_text(&mut attached.state, "x"));
}

/// The text is edited as in other prompts, by whole characters.
#[switchy_async::test]
async fn the_text_is_edited_anywhere() {
    let mut attached = Attached::new(&numbered(100), false).await;
    attached
        .type_text(&RuntimeAction::SearchBackward, "ine")
        .await;
    assert!(attached.key(TerminalKeyCode::Home));
    assert!(attached.key(TerminalKeyCode::Char('l')));
    attached.run().await;
    assert_eq!(attached.status(), "?l▏ine  100/100");
    assert!(attached.key(TerminalKeyCode::End));
    assert!(attached.key(TerminalKeyCode::Left));
    assert!(attached.key(TerminalKeyCode::Delete));
    attached.run().await;
    assert_eq!(attached.status(), "?lin▏  100/100");
    let control = TerminalKeyEvent {
        code: TerminalKeyCode::Char('a'),
        kind: TerminalKeyPhase::Press,
        modifiers: TerminalModifiers {
            control: true,
            ..TerminalModifiers::default()
        },
    };
    assert!(history_search::handle_key(&mut attached.state, &control));
    assert!(attached.key(TerminalKeyCode::Right));
    attached.run().await;
    assert_eq!(attached.status(), "?l▏in  100/100");
    // One character of two code points goes at once.
    assert!(history_search::handle_text(&mut attached.state, "e\u{301}"));
    attached.run().await;
    assert_eq!(attached.status(), "?le\u{301}▏in  no match");
    assert!(attached.key(TerminalKeyCode::Backspace));
    attached.run().await;
    assert_eq!(attached.status(), "?l▏in  100/100");
}

/// Of a long text, what is at the cursor is shown, and always how many matches there are.
#[switchy_async::test]
async fn a_long_text_leaves_room_for_the_count() {
    let mut attached = Attached::new(&numbered(100), false).await;
    attached.type_text(&RuntimeAction::SearchBackward, "").await;
    let text = format!("start{}end", "x".repeat(400));
    assert!(history_search::handle_text(&mut attached.state, &text));
    attached.run().await;
    let status = attached.status().to_owned();
    assert!(status.ends_with("x▏  no match"), "{status}");
    assert!(status.chars().count() <= 32, "{status}");
    assert!(attached.key(TerminalKeyCode::Home));
    attached.run().await;
    let status = attached.status().to_owned();
    assert!(
        status.starts_with("?▏startx") && status.ends_with("x  no match"),
        "{status}"
    );
    // No more is typed than is looked for.
    assert!(attached.key(TerminalKeyCode::Enter));
    let (kept, _) = attached.state.last_search.clone().unwrap();
    assert_eq!(kept.len(), SearchText::MAX_BYTES);
}

/// Words pressed while the view goes to a match are gone by from there.
#[switchy_async::test]
async fn words_wait_for_the_match() {
    let mut attached = Attached::new(&numbered(700), false).await;
    attached
        .type_text(&RuntimeAction::SearchBackward, "00100")
        .await;
    attached.key(TerminalKeyCode::Enter);
    attached.go(&RuntimeAction::ScrollBottom).await;
    attached.act(&RuntimeAction::SearchNext);
    attached.act(&RuntimeAction::MoveCursorNextWord);
    attached.act(&RuntimeAction::MoveCursorNextWord);
    attached.run().await;
    assert_eq!(attached.at_cursor(), "00101");

    // However long a key is held, only so many wait.
    attached.act(&RuntimeAction::SearchNext);
    for _ in 0..1000 {
        attached.act(&RuntimeAction::MoveCursorNextWord);
    }
    attached.run().await;
    assert_eq!(attached.at_cursor(), "00228");
}

#[switchy_async::test]
async fn words_are_moved_by_across_the_edges_of_the_screen() {
    for frozen in [false, true] {
        let mut attached = Attached::new(&numbered(300), frozen).await;
        attached.go(&RuntimeAction::MoveCursorLineStart).await;
        // Two words a line; all keys at once.
        for _ in 0..80 {
            attached.act(&RuntimeAction::MoveCursorPreviousWord);
        }
        attached.run().await;
        assert_eq!(attached.at_cursor(), "line 00259", "frozen: {frozen}");
        for _ in 0..61 {
            attached.act(&RuntimeAction::MoveCursorNextWord);
        }
        attached.run().await;
        assert_eq!(attached.at_cursor(), "00289");
        attached.go(&RuntimeAction::MoveCursorWordEnd).await;
        attached.go(&RuntimeAction::MoveCursorWordEnd).await;
        assert_eq!(
            (attached.at_cursor(), attached.cursor().col),
            ("e 00290".into(), 3)
        );
        // At the ends of the history there is nothing more.
        attached.go(&RuntimeAction::ScrollTop).await;
        for _ in 0..40 {
            attached.act(&RuntimeAction::MoveCursorPreviousWord);
        }
        attached.run().await;
        assert_eq!(attached.at_cursor(), "line 00000");
        assert!(attached.state.word_moves.is_none());
        attached.go(&RuntimeAction::ScrollBottom).await;
        for _ in 0..40 {
            attached.act(&RuntimeAction::MoveCursorWordEnd);
        }
        attached.run().await;
        assert_eq!((attached.at_cursor(), attached.offset()), ("9".into(), 0));
    }
}

/// Lines and blocks are copied as they are shown, on screen and beyond it.
#[switchy_async::test]
async fn lines_and_blocks_are_selected() {
    for frozen in [false, true] {
        let mut attached = Attached::new(&numbered(300), frozen).await;
        attached
            .search(&RuntimeAction::SearchBackward, "00250")
            .await;
        attached.go(&RuntimeAction::BeginLineSelection).await;
        attached.go(&RuntimeAction::MoveCursorDown).await;
        assert_eq!(attached.copied().await, "line 00250\nline 00251");
        // The same selection, as another shape.
        attached.go(&RuntimeAction::BeginBlockSelection).await;
        attached.go(&RuntimeAction::MoveCursorLeft).await;
        attached.go(&RuntimeAction::MoveCursorLeft).await;
        attached.go(&RuntimeAction::MoveCursorLeft).await;
        assert_eq!(attached.cursor().col, 2);
        assert_eq!(attached.copied().await, "ne 0\nne 0");
        attached.go(&RuntimeAction::BeginSelection).await;
        assert_eq!(attached.copied().await, "00250\nlin");
        attached.go(&RuntimeAction::BeginLineSelection).await;
        attached.go(&RuntimeAction::BeginLineSelection).await;
        assert!(!attached.state.selection_active(), "its own key ends it");

        // Up to rows that are not on screen with where it began.
        attached.go(&RuntimeAction::BeginBlockSelection).await;
        attached
            .search(&RuntimeAction::SearchBackward, "0200")
            .await;
        assert_eq!(attached.cursor().col, 6);
        let block = (200..=251)
            .map(|line| format!("{line:05}")[..2].to_string())
            .map(|text| format!("ne {text}"))
            .collect::<Vec<_>>()
            .join("\n");
        let from_col_2 = attached.copied().await;
        assert_eq!(from_col_2, block, "frozen: {frozen}");
        attached.go(&RuntimeAction::BeginLineSelection).await;
        let lines = (200..=251)
            .map(|line| format!("line {line:05}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(attached.copied().await, lines);
    }
}

/// Keys pressed at once: what is copied ends where the search or the motion goes.
#[switchy_async::test]
async fn a_copy_waits_for_the_match_and_the_word() {
    for action in [
        RuntimeAction::SearchNext,
        RuntimeAction::MoveCursorPreviousWord,
    ] {
        let mut attached = Attached::new(&numbered(300), false).await;
        attached.search(&RuntimeAction::SearchBackward, "1").await;
        attached.go(&RuntimeAction::ScrollBottom).await;
        attached.act(&RuntimeAction::BeginSelection);
        for _ in 0..30 {
            attached.act(&action);
        }
        assert!(awaits_scrolled_view(&attached.state, attached.pane));
        attached.act(&RuntimeAction::CopyScrollback);
        assert!(attached.state.deferred_copy.is_some());
        attached.run().await;
        assert!(!awaits_scrolled_view(&attached.state, attached.pane));
    }
}

/// A read-only attachment looks for text as any other does, and types it nowhere else.
#[switchy_async::test]
async fn read_only_attachments_search() {
    let mut attached = Attached::new(&numbered(100), false).await;
    attached.state.read_only = true;
    let mut processor = InputProcessor::new(default_attach_keymap(), true);
    processor.set_scroll_mode(true);
    let mut captures = DisplayCaptureFanout::default();
    for code in ["?", "0", "4", "2"]
        .map(|text| KeyCode::Char(text.chars().next().unwrap()))
        .into_iter()
        .chain([KeyCode::Enter])
    {
        let event = Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        let normalized = TerminalInputEvent::from_terminal_event(event.clone());
        read_only_terminal_event(
            &mut attached.client,
            normalized.as_ref(),
            &event,
            &mut processor,
            &mut attached.state,
            &mut captures,
            None,
            Instant::now(),
            TerminalGeometry { cols: 80, rows: 24 },
        )
        .await
        .unwrap();
        attached.run().await;
    }
    assert_eq!(attached.at_cursor(), "042");
    assert_eq!(attached.state.last_search, Some(("042".into(), false)));
}
