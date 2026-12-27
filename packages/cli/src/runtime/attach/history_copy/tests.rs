use bmux_attach_pipeline::{AttachScrollbackCursor, PaneScrollbackView, ScrollbackViewportBase};
use bmux_pane_runtime_plugin_api::attach_runtime_state as state;
use bmux_terminal_grid::{GridLimits, GridSnapshot, TerminalGrid};

use super::*;
use crate::pane_runtime_client::history_tests::GridHistoryClient;

const WIDTH: usize = 20;
const HEIGHT: usize = 10;

/// What the test panes print: every fifth line soft-wraps over three rows, and every seventh is of
/// wide characters and wraps too.
fn line(index: usize) -> String {
    let fill = if index.is_multiple_of(5) {
        "abcdefghij".repeat(4)
    } else if index.is_multiple_of(7) {
        "界".repeat(12)
    } else {
        "short".to_string()
    };
    format!("{index:05}|{fill}")
}

fn lines(range: std::ops::RangeInclusive<usize>) -> String {
    range.map(line).collect::<Vec<_>>().join("\n")
}

fn printed(count: usize, scrollback_rows: usize) -> TerminalGrid {
    let mut grid = TerminalGrid::new(
        u16::try_from(WIDTH).unwrap(),
        u16::try_from(HEIGHT).unwrap(),
        GridLimits { scrollback_rows },
    )
    .unwrap();
    for index in 0..count {
        grid.process(line(index).as_bytes());
        grid.process(b"\r\n");
    }
    grid
}

/// The history line of the row where printed line `index` begins.
fn row_of(grid: &TerminalGrid, index: usize) -> u64 {
    let rows = grid.all_main_rows_slow();
    let oldest = grid.total_scrolled_rows() - grid.max_scrollback_offset() as u64;
    let prefix = format!("{index:05}|");
    let row = rows
        .iter()
        .position(|row| bmux_terminal_grid::row_text(row, WIDTH).starts_with(&prefix))
        .expect("a printed line");
    oldest + row as u64
}

/// A server with one pane, which prints more after every answer.
pub(in super::super) struct LivePane {
    pub grid: TerminalGrid,
    prints: Vec<u8>,
    /// The height it gets after the next answer.
    grows_to: Option<u16>,
    /// The rows it can send at once.
    most_rows: usize,
    asked_rows: Vec<usize>,
}

impl LivePane {
    pub fn new(grid: TerminalGrid) -> Self {
        Self {
            grid,
            prints: Vec::new(),
            grows_to: None,
            most_rows: usize::MAX,
            asked_rows: Vec::new(),
        }
    }

    /// The view of a user who scrolled `offset` rows up.
    fn request(
        &self,
        start: AttachScrollbackPosition,
        end: AttachScrollbackPosition,
        offset: usize,
    ) -> Request {
        let scrolled = self.grid.total_scrolled_rows();
        Request {
            session: Uuid::from_u128(1),
            pane: Uuid::from_u128(2),
            width: WIDTH,
            limit: usize::MAX,
            source: Source::Live {
                start,
                end,
                scrolled,
                screen_rows: self.grid.height(),
                top: ScrollbackViewportBase::from_scrolled_rows(scrolled, offset).top_line(),
                shown: self.grid.display_rows(offset, HEIGHT),
                block: false,
            },
        }
    }

    /// A selection of the whole printed lines `first..=last`.
    fn select(&self, first: usize, last: usize, offset: usize) -> Request {
        let start = AttachScrollbackPosition {
            line: row_of(&self.grid, first),
            col: 0,
        };
        let end = AttachScrollbackPosition {
            line: row_of(&self.grid, last + 1) - 1,
            col: WIDTH - 1,
        };
        self.request(start, end, offset)
    }
}

impl TypedDispatchClient for LivePane {
    fn invoke_service_raw(
        &mut self,
        capability: &str,
        kind: bmux_ipc::InvokeServiceKind,
        interface: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> impl Future<Output = bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>>> {
        #[derive(serde::Deserialize)]
        struct Windows {
            session_id: Uuid,
            windows: Vec<state::PaneGridWindowRequest>,
        }
        let refuse = |code, message: &str| {
            Err(bmux_plugin_sdk::TypedDispatchClientError::server_code(
                interface, operation, code, message,
            ))
        };
        if operation != "attach-pane-grid-window-state" {
            return std::future::ready(refuse(
                bmux_ipc::ErrorCode::NotFound,
                &format!(
                    "no provider for service capability='{capability}' kind='{kind:?}' \
                     interface='{interface}' operation='{operation}'"
                ),
            ));
        }
        let request: Windows = bmux_plugin_sdk::decode_service_message(&payload).unwrap();
        let _ = request.session_id;
        let window = &request.windows[0];
        let rows = window.rows as usize;
        self.asked_rows.push(rows);
        if rows > self.most_rows {
            return std::future::ready(refuse(bmux_ipc::ErrorCode::Internal, "too large"));
        }
        let scrolled = self.grid.total_scrolled_rows();
        let growth = scrolled - window.anchor_total_scrolled_rows.unwrap_or(scrolled);
        let wanted = window.scrollback_offset as usize + usize::try_from(growth).unwrap();
        let offset = wanted.min(self.grid.max_scrollback_offset());
        let snapshot = GridSnapshot::try_from_grid(&self.grid, offset, rows, usize::MAX)
            .unwrap()
            .with_row_places(&self.grid, offset);
        let reply = state::AttachPaneGridWindow {
            windows: vec![state::PaneGridWindow {
                pane_id: window.pane_id,
                scrollback_offset: u32::try_from(offset).unwrap(),
                max_scrollback_offset: u32::try_from(self.grid.max_scrollback_offset()).unwrap(),
                total_scrolled_rows: scrolled,
                anchor_delta_rows: 0,
                anchor_clamped: offset < wanted,
                stream_end: 0,
                encoded: serde_json::to_vec(&snapshot).unwrap(),
            }],
        };
        let prints = std::mem::take(&mut self.prints);
        self.grid.process(&prints);
        self.prints = prints;
        if let Some(height) = self.grows_to.take() {
            let width = u16::try_from(WIDTH).unwrap();
            self.grid.resize(width, height).unwrap();
        }
        std::future::ready(Ok(bmux_plugin_sdk::encode_service_message(&Ok::<
            _,
            state::AttachStateError,
        >(
            reply
        ))
        .unwrap()))
    }
}

#[switchy_async::test]
async fn a_live_view_copies_500_lines() {
    // From either end: the cursor's rows are the ones on screen.
    for offset in [0, 300] {
        let mut pane = LivePane::new(printed(700, 10_000));
        let request = pane.select(101, 600, offset);
        let copied = read(&mut pane, request).await.unwrap();
        assert_eq!(copied.text, lines(101..=600), "scrolled {offset} rows up");
        assert_eq!(copied.shortfall(), None);
        assert!(pane.asked_rows.len() > 2, "{:?}", pane.asked_rows);
        assert!(pane.asked_rows.iter().all(|rows| *rows <= PAGE_ROWS));
    }
}

#[switchy_async::test]
async fn output_that_arrives_while_a_live_view_is_copied_changes_nothing() {
    let mut pane = LivePane::new(printed(700, 10_000));
    pane.prints = b"more\r\nand more\r\n".repeat(20);
    // The end is on the pane's screen but not on the user's: those rows are read first.
    let request = pane.select(150, 698, 500);
    pane.prints.extend(b"\x1b[2J");
    let copied = read(&mut pane, request).await.unwrap();
    assert_eq!(copied.text, lines(150..=698));
    assert_eq!(copied.shortfall(), None);
}

#[switchy_async::test]
async fn what_the_history_dropped_is_said() {
    // Dropped before the first answer, or between two: the history holds 600 printed lines.
    for (before, between) in [(350, 50), (0, 700)] {
        let mut pane = LivePane::new(printed(700, 600));
        let request = pane.select(400, 690, 0);
        pane.prints = b"more\r\n".repeat(between);
        pane.grid.process(&b"more\r\n".repeat(before));
        let whole = lines(400..=690);
        let copied = read(&mut pane, request).await.unwrap();
        assert!(copied.dropped && !copied.limited);
        assert!(copied.text.len() < whole.len() && copied.rows > HEIGHT);
        if before > 0 {
            assert!(whole.ends_with(&copied.text), "{}", copied.text);
        } else {
            assert!(whole.starts_with(&copied.text), "{}", copied.text);
        }
        assert_eq!(
            copied.shortfall().unwrap(),
            format!(
                "copied only {} lines: older history was dropped",
                copied.rows
            )
        );
    }
}

#[switchy_async::test]
async fn a_selection_that_is_all_gone_copies_nothing() {
    let mut pane = LivePane::new(printed(700, 600));
    let request = pane.select(400, 500, 0);
    pane.grid.process(b"\x1b[3J");
    let copied = read(&mut pane, request).await.unwrap();
    assert_eq!((copied.text.as_str(), copied.rows), ("", 0));
    assert_eq!(
        copied.shortfall().unwrap(),
        "nothing copied: older history was dropped"
    );
}

#[switchy_async::test]
async fn copying_stops_at_its_size_limit_and_says_so() {
    let mut pane = LivePane::new(printed(700, 10_000));
    let mut request = pane.select(101, 600, 0);
    request.limit = 5_000;
    let copied = read(&mut pane, request).await.unwrap();
    assert!(copied.limited && !copied.dropped);
    assert!(copied.text.len() <= 5_000 && copied.text.len() > 4_900);
    assert!(lines(101..=600).starts_with(&copied.text));
    assert_eq!(
        copied.shortfall().unwrap(),
        format!(
            "copied only {} lines: the size limit was reached",
            copied.rows
        )
    );
}

#[switchy_async::test]
async fn an_answer_that_would_be_too_large_is_asked_for_in_parts() {
    let mut pane = LivePane::new(printed(700, 10_000));
    pane.most_rows = 40;
    let request = pane.select(101, 600, 0);
    let copied = read(&mut pane, request).await.unwrap();
    assert_eq!(copied.text, lines(101..=600));
}

#[switchy_async::test]
async fn a_pane_that_is_no_longer_the_same_is_not_copied() {
    for (change, reason) in [
        ("\x1b[?1049h", "a full-screen program took over the pane"),
        ("wider", "the pane was resized"),
        ("taller", "the pane was resized"),
        ("shorter", "the pane was resized"),
    ] {
        let mut pane = LivePane::new(printed(700, 10_000));
        let request = pane.select(101, 600, 0);
        match change {
            "wider" => pane.grid.resize(30, 10).unwrap(),
            "taller" => pane.grid.resize(20, 16).unwrap(),
            "shorter" => pane.grid.resize(20, 7).unwrap(),
            _ => pane.grid.process(change.as_bytes()),
        }
        assert_eq!(read(&mut pane, request).await.unwrap_err(), reason);
    }
}

/// A pane that grows between two answers keeps its scroll count, but not its rows' distance from
/// the bottom.
#[switchy_async::test]
async fn a_pane_that_grows_while_it_is_read_is_not_copied() {
    let mut pane = LivePane::new(printed(700, 10_000));
    let request = pane.select(101, 600, 0);
    pane.grows_to = Some(16);
    assert_eq!(
        read(&mut pane, request).await.unwrap_err(),
        "the pane was resized"
    );
    assert_eq!(pane.asked_rows.len(), 2);
}

/// A wide character counts whole, whichever half of it an end of the selection is in.
#[switchy_async::test]
async fn wide_characters_at_the_ends_are_copied_whole() {
    let mut pane = LivePane::new(printed(700, 10_000));
    // Line 7: `00007|界界...` over two rows, the second of ten columns.
    let at = |grid: &TerminalGrid, index, row, col| AttachScrollbackPosition {
        line: row_of(grid, index) + row,
        col,
    };
    let start = at(&pane.grid, 203, 0, 7);
    let end = at(&pane.grid, 602, 1, 2);
    let request = pane.request(start, end, 0);
    let copied = read(&mut pane, request).await.unwrap();
    let last = format!("00602|{}", "界".repeat(9));
    let expected = format!("{}\n{}\n{last}", "界".repeat(12), lines(204..=601));
    assert_eq!(copied.text, expected);
}

/// The frozen view of a user who scrolled `offset` rows up at `width`.
async fn frozen_window(
    client: &mut GridHistoryClient,
    pin: ScrollbackPin,
    offset: usize,
    width: usize,
    from: Option<(CapturedHistoryAnchor, isize)>,
) -> PaneScrollbackWindow {
    let (anchor, older_rows) = from.unzip();
    let outcome = captured_history_window_cached(
        client,
        (Uuid::from_u128(1), Uuid::from_u128(2), pin),
        offset,
        HEIGHT,
        (width, anchor, older_rows.unwrap_or(0)),
        &mut CapturedHistoryCache::default(),
    )
    .await
    .unwrap();
    let CapturedWindowOutcome::Window(window) = outcome else {
        panic!("no window");
    };
    *window
}

fn frozen_request(
    window: &PaneScrollbackWindow,
    view: &PaneScrollbackView,
    pin: ScrollbackPin,
) -> Request {
    Request {
        session: Uuid::from_u128(1),
        pane: Uuid::from_u128(2),
        width: window.projection_width,
        limit: usize::MAX,
        source: Source::Frozen {
            pin,
            ends: capture_ends(window, view).unwrap(),
            shape: view.selection_shape,
        },
    }
}

fn text_row(window: &PaneScrollbackWindow, index: usize) -> Option<usize> {
    let prefix = format!("{index:05}|");
    window.rows.iter().position(|row| {
        bmux_terminal_grid::row_text(row, window.projection_width).starts_with(&prefix)
    })
}

/// As a user does: begin at the bottom, scroll up in steps, and copy. The program's later output
/// is not in the capture. At another width than the capture's, rows break elsewhere.
#[switchy_async::test]
async fn a_frozen_view_copies_500_lines_at_any_width() {
    for width in [WIDTH, 40, 14] {
        for numbered_only in [false, true] {
            let mut client = GridHistoryClient::filled(20, 10, 0);
            client.grid = printed(700, 10_000);
            let pin = client.pin();
            let mut window = frozen_window(&mut client, pin, 0, width, None).await;
            let bottom = text_row(&window, 699).expect("the last line");
            let base = |window: &PaneScrollbackWindow| {
                ScrollbackViewportBase::from_scrolled_rows(
                    window.total_scrolled_rows,
                    window.scrollback_offset,
                )
            };
            let mut view = PaneScrollbackView {
                offset: 0,
                cursor: AttachScrollbackCursor { row: 0, col: 0 },
                // Just before line 699: the end of 698.
                selection_anchor: Some(AttachScrollbackPosition {
                    line: base(&window).line_for_viewport_row(bottom - 1),
                    col: width - 1,
                }),
                selection_shape: bmux_attach_pipeline::SelectionShape::Characters,
                captured_selection: None,
                pin: Some(pin),
                opened_by_mouse: false,
            };
            let anchor_line = view.selection_anchor.unwrap().line;
            // Up to a window that shows where a line begins.
            let mut offset = 0;
            let first = loop {
                offset += 95;
                let last = *window.row_anchors.last().unwrap();
                let next = frozen_window(&mut client, pin, offset, width, Some((last, 95))).await;
                next.remap_view_from(&window, &mut view);
                window = next;
                let found = (0..190).find_map(|index| Some((index, text_row(&window, index)?)));
                if let Some((index, row)) = found {
                    view.cursor.row = row;
                    break index;
                }
            };
            if numbered_only {
                if width != WIDTH {
                    continue;
                }
                // The anchor is known by its line number only.
                view.captured_selection = None;
                view.selection_anchor.as_mut().unwrap().line = anchor_line;
            }
            let request = frozen_request(&window, &view, pin);
            let copied = read(&mut client, request).await.unwrap();
            assert_eq!(copied.text, lines(first..=698), "width {width}");
            assert!(698 - first >= 500, "from {first}");
            assert_eq!(copied.shortfall(), None);
        }
    }
}

#[test]
fn a_soft_wrapped_line_is_joined_across_a_page_and_trimmed_once() {
    let mut grid = printed(0, 10);
    grid.process(b"0123456789 123456789 next   \r\n\r\nend");
    let rows = grid.display_rows(0, HEIGHT);
    let mut text = SelectionText::new(WIDTH, usize::MAX);
    for row in &rows[..4] {
        assert!(text.push(row, 0, WIDTH));
    }
    let expected = "0123456789 123456789 next\n\nend".to_string();
    assert_eq!(text.finish(), (expected, 4));
}
