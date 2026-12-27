//! Copying a selection that reaches beyond the rows on screen.
//!
//! What is on screen is copied from there. The rest of a selection is read from the server's
//! history by a background task, a bounded page at a time, so the attach loop never waits for it.
//!
//! A live view names rows by their history line: new output moves them further back, but does not
//! renumber them. The rows below a scroll region that starts at the top are the exception: they stay
//! in place while the count above them grows, so a selection that ends there can end on newer rows. A
//! frozen view names rows by their place in the capture, which holds at any width.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::task::Poll;

use bmux_attach_pipeline::{
    AttachScrollbackPosition, CapturedHistoryAnchor, PaneScrollbackWindow, ScrollbackPin,
    SelectionShape,
};
use bmux_plugin_sdk::TypedDispatchClient;
use bmux_terminal_grid::PhysicalRow;
use switchy_uuid::Uuid;

use crate::pane_runtime_client::{
    CapturedHistoryCache, CapturedWindowOutcome, PaneGridWindowRequest,
    captured_history_window_cached,
};

/// The rows one request asks for.
const PAGE_ROWS: usize = 256;
/// The furthest one request looks for a row it knows only by its distance.
const SEEK_ROWS: isize = 128;

/// Text of `row` between `start_col` and `end_col`, padded with spaces for columns the row never
/// wrote. A wide character is taken whole, whichever half the range starts or ends in. Trailing
/// whitespace is kept, so that soft-wrapped rows can be joined into their logical line.
pub(super) fn grid_row_text_range(
    row: &PhysicalRow,
    width: usize,
    start_col: usize,
    end_col: usize,
) -> String {
    let mut text = String::new();
    let mut start = start_col.min(width);
    let end = end_col.min(width);
    while start > 0
        && start < end
        && row
            .cells()
            .get(start)
            .is_some_and(bmux_terminal_grid::Cell::is_wide_continuation)
    {
        start -= 1;
    }
    for col in start..end {
        let Some(cell) = row.cells().get(col) else {
            text.push(' ');
            continue;
        };
        if !cell.is_wide_continuation() {
            text.push_str(cell.text());
        }
    }
    text
}

/// The text of selected rows, given one after another.
///
/// Rows that soft-wrapped (the application wrote past the right edge) are joined back into one
/// logical line, so the text is what was written, not how the pane happened to break it.
pub(super) struct SelectionText {
    width: usize,
    limit: usize,
    text: String,
    /// The logical line being joined.
    line: String,
    /// The last row goes on in the next one.
    open: bool,
    /// Whether `text` holds a line, which may be an empty one.
    begun: bool,
    rows: usize,
}

impl SelectionText {
    pub(super) const fn new(width: usize, limit: usize) -> Self {
        Self {
            width,
            limit,
            text: String::new(),
            line: String::new(),
            open: false,
            begun: false,
            rows: 0,
        }
    }

    /// Add the columns `start_col..end_col` of `row`; false, and nothing added, when the text
    /// would grow past its limit.
    pub(super) fn push(&mut self, row: &PhysicalRow, start_col: usize, end_col: usize) -> bool {
        let text = grid_row_text_range(row, self.width, start_col, end_col);
        // One more for the line break before it.
        if self.text.len() + self.line.len() + text.len() + 1 > self.limit {
            return false;
        }
        self.line.push_str(&text);
        self.rows += 1;
        self.open = row.wrapped();
        if !self.open {
            self.end_line();
        }
        true
    }

    /// End the logical line here: what follows does not continue it.
    fn end_line(&mut self) {
        if self.begun {
            self.text.push('\n');
        }
        self.text.push_str(self.line.trim_end());
        self.line.clear();
        self.begun = true;
        self.open = false;
    }

    /// The next row does not go on in this one's line, wrapped or not.
    pub(super) fn break_line(&mut self) {
        if self.open {
            self.end_line();
        }
    }

    pub(super) fn finish(mut self) -> (String, usize) {
        self.break_line();
        (self.text, self.rows)
    }
}

/// What was read of a selection.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Copied {
    pub text: String,
    /// The screen lines `text` holds.
    pub rows: usize,
    /// Older lines of the selection were no longer in the history.
    pub dropped: bool,
    /// The text reached its size limit.
    pub limited: bool,
}

impl Copied {
    /// What to tell the user when this is not the whole selection.
    pub(super) fn shortfall(&self) -> Option<String> {
        let reason = match (self.dropped, self.limited) {
            (false, false) => return None,
            (true, false) => "older history was dropped",
            (false, true) => "the size limit was reached",
            (true, true) => "older history was dropped and the size limit was reached",
        };
        let rows = self.rows;
        Some(match rows {
            0 => format!("nothing copied: {reason}"),
            1 => format!("copied only 1 line: {reason}"),
            _ => format!("copied only {rows} lines: {reason}"),
        })
    }
}

/// An end of a selection in a frozen view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CaptureEnd {
    /// A place in the capture.
    pub anchor: CapturedHistoryAnchor,
    /// How many rows above that place the end is (below it, if negative).
    pub older_rows: isize,
    pub column: EndColumn,
}

/// Where in its row a selection ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EndColumn {
    /// The cell the anchor names.
    Anchor,
    /// A screen column, which may be past the row's text.
    Screen(usize),
}

/// The selected rows, and where to read them.
pub(super) enum Source {
    Live {
        start: AttachScrollbackPosition,
        /// The last selected cell.
        end: AttachScrollbackPosition,
        /// How often the pane had scrolled when `shown` was read.
        scrolled: u64,
        /// The height of the pane's screen then, which the line numbers count from.
        screen_rows: usize,
        /// The first line of `shown`.
        top: u64,
        /// The rows on screen, which are what the user saw selected.
        shown: Vec<PhysicalRow>,
        /// The columns from `start` to `end` of every row, not all between them.
        block: bool,
    },
    Frozen {
        pin: ScrollbackPin,
        ends: [CaptureEnd; 2],
        shape: SelectionShape,
    },
}

pub(super) struct Request {
    pub session: Uuid,
    pub pane: Uuid,
    pub width: usize,
    /// The bytes the text may have.
    pub limit: usize,
    pub source: Source,
}

/// Where the text of a selection goes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Destination {
    pub clipboard: bool,
    pub primary: bool,
}

impl Destination {
    /// What is left of it once `newer` text goes to the places in `newer`.
    pub(super) const fn without(self, newer: Self) -> Self {
        Self {
            clipboard: self.clipboard && !newer.clipboard,
            primary: self.primary && !newer.primary,
        }
    }

    pub(super) const fn and(self, other: Self) -> Self {
        Self {
            clipboard: self.clipboard || other.clipboard,
            primary: self.primary || other.primary,
        }
    }

    pub(super) const fn is_nowhere(self) -> bool {
        !self.clipboard && !self.primary
    }
}

pub(super) type Outcome = Result<Copied, String>;

/// A copy under way.
pub(super) struct HistoryCopy {
    pub session: Uuid,
    pub pane: Uuid,
    pub pin: Option<ScrollbackPin>,
    /// The view was left meanwhile: its capture is freed when this copy ends.
    pub view_left: bool,
    pub destination: Destination,
    pub task: switchy_async::task::JoinHandle<Outcome>,
}

impl Drop for HistoryCopy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl HistoryCopy {
    pub(super) fn start(
        client: bmux_plugin::AsyncServiceClient,
        request: Request,
        destination: Destination,
    ) -> Self {
        Self {
            session: request.session,
            pane: request.pane,
            pin: match request.source {
                Source::Live { .. } => None,
                Source::Frozen { pin, .. } => Some(pin),
            },
            view_left: false,
            destination,
            task: switchy_async::task::spawn(async move {
                read(&mut client.with_backpressure(), request).await
            }),
        }
    }
}

/// The next of `copies` to end, and how; pending while there is none.
pub(super) async fn next_finished(copies: &mut [HistoryCopy]) -> (usize, Outcome) {
    std::future::poll_fn(|context| {
        for (index, copy) in copies.iter_mut().enumerate() {
            if let Poll::Ready(outcome) = Pin::new(&mut copy.task).poll(context) {
                let outcome = outcome.unwrap_or_else(|error| Err(error.to_string()));
                return Poll::Ready((index, outcome));
            }
        }
        Poll::Pending
    })
    .await
}

/// Read the selected text.
pub(super) async fn read(client: &mut impl TypedDispatchClient, request: Request) -> Outcome {
    let Request {
        session,
        pane,
        width,
        limit,
        source,
    } = request;
    match source {
        Source::Live {
            start,
            end,
            scrolled,
            screen_rows,
            top,
            shown,
            block,
        } => {
            let mut reader = LiveReader {
                client,
                session,
                pane,
                width,
                viewport: shown.len(),
                screen_rows,
                scrolled,
            };
            let shown = (top..).zip(shown).collect();
            reader.read(start, end, shown, block, limit).await
        }
        Source::Frozen { pin, ends, shape } => {
            CaptureReader {
                client,
                identity: (session, pane, pin),
                width,
                cache: CapturedHistoryCache::default(),
            }
            .read(ends, shape, limit)
            .await
        }
    }
}

struct LiveReader<'a, C> {
    client: &'a mut C,
    session: Uuid,
    pane: Uuid,
    width: usize,
    /// The rows of the view's own windows, which its line numbers count from.
    viewport: usize,
    /// The height of the pane's screen, which must stay as it was.
    screen_rows: usize,
    /// How often the pane had scrolled at the last answer.
    scrolled: u64,
}

/// Consecutive rows of a pane.
struct Page {
    /// The line of the first row.
    top: u64,
    rows: Vec<PhysicalRow>,
    /// The oldest line the history still holds.
    oldest: u64,
}

impl<C: TypedDispatchClient> LiveReader<'_, C> {
    /// Oldest first, as those rows are the next to be dropped. Only rows still on the pane's
    /// screen are read before them, as those can change.
    async fn read(
        &mut self,
        start: AttachScrollbackPosition,
        end: AttachScrollbackPosition,
        mut known: BTreeMap<u64, PhysicalRow>,
        block: bool,
        limit: usize,
    ) -> Outcome {
        let mut line = start.line.max(self.scrolled);
        while line <= end.line {
            if known.contains_key(&line) {
                line += 1;
                continue;
            }
            let page = self.page(line, end.line).await?;
            let next = page.top + page.rows.len() as u64;
            if next <= line {
                break;
            }
            for (at, row) in (page.top..).zip(page.rows) {
                if at >= line && at <= end.line {
                    known.entry(at).or_insert(row);
                }
            }
            line = next;
        }

        let mut text = SelectionText::new(self.width, limit);
        let mut copied = Copied::default();
        let mut page = Vec::new().into_iter();
        let mut line = start.line;
        while line <= end.line {
            let row = if let Some(row) = known.remove(&line) {
                row
            } else if let Some(row) = page.next() {
                row
            } else {
                let next_known = known.range(line..).next().map(|(line, _)| *line);
                let last = next_known.map_or(end.line, |known| known - 1).min(end.line);
                let read = self.page(line, last).await?;
                if read.oldest > line {
                    // What was read before the gap does not go on after it.
                    text.break_line();
                    copied.dropped = true;
                    line = read.oldest.min(last + 1);
                    if line > last {
                        continue;
                    }
                }
                let skip = line
                    .checked_sub(read.top)
                    .and_then(|rows| usize::try_from(rows).ok())
                    .filter(|skip| *skip < read.rows.len())
                    .ok_or("the pane's history changed")?;
                let take = usize::try_from(last - line + 1).unwrap_or(usize::MAX);
                page = read
                    .rows
                    .into_iter()
                    .skip(skip)
                    .take(take)
                    .collect::<Vec<_>>()
                    .into_iter();
                page.next().ok_or("the pane's history changed")?
            };
            let from = if block || line == start.line {
                start.col
            } else {
                0
            };
            let to = if block || line == end.line {
                end.col.saturating_add(1)
            } else {
                self.width
            };
            if !text.push(&row, from, to) {
                copied.limited = true;
                break;
            }
            if block {
                text.break_line();
            }
            line += 1;
        }
        (copied.text, copied.rows) = text.finish();
        Ok(copied)
    }

    /// The rows `first..=last`, or the first of them that fit in one answer, among others.
    async fn page(&mut self, first: u64, last: u64) -> Result<Page, String> {
        let wanted = usize::try_from(last - first + 1).unwrap_or(usize::MAX);
        let mut rows = wanted.min(PAGE_ROWS);
        loop {
            // A window ends `offset` rows above the bottom of the screen.
            let below = first.saturating_add(rows as u64);
            let bottom = self.scrolled.saturating_add(self.viewport as u64);
            let request = PaneGridWindowRequest {
                pane_id: self.pane,
                scrollback_offset: usize::try_from(bottom.saturating_sub(below))
                    .unwrap_or(usize::MAX),
                rows,
                anchor_total_scrolled_rows: Some(self.scrolled),
                pin_id: None,
            };
            match super::scrollback_fetch::live_window(self.client, self.session, request).await {
                Ok(window) => return self.number(window),
                // Rows of much text may not fit in one answer.
                Err(_) if rows > self.viewport.max(1) => rows = rows.div_ceil(2),
                Err(error) => return Err(error.to_string()),
            }
        }
    }

    /// Number an answer's rows as the view numbers them.
    fn number(&mut self, window: super::scrollback_fetch::LiveWindow) -> Result<Page, String> {
        let super::scrollback_fetch::LiveWindow { window, alternate } = window;
        // Rows are found by their distance from the bottom of the screen.
        if (window.projection_width, window.screen_rows) != (self.width, self.screen_rows) {
            return Err("the pane was resized".into());
        }
        if alternate {
            return Err("a full-screen program took over the pane".into());
        }
        if window.total_scrolled_rows < self.scrolled {
            return Err("the pane was reset".into());
        }
        self.scrolled = window.total_scrolled_rows;
        // Views count from the top of their own window, at the bottom of a taller screen.
        let bottom = self.scrolled.saturating_add(self.viewport as u64);
        let retained = window
            .max_scrollback_offset
            .saturating_add(self.screen_rows) as u64;
        let below = bottom.saturating_sub(window.scrollback_offset as u64);
        Ok(Page {
            top: below.saturating_sub(window.rows.len() as u64),
            oldest: bottom.saturating_sub(retained),
            rows: window.rows,
        })
    }
}

struct CaptureReader<'a, C> {
    client: &'a mut C,
    identity: (Uuid, Uuid, ScrollbackPin),
    width: usize,
    /// Its own, so that reading far away does not evict what the view shows.
    cache: CapturedHistoryCache,
}

/// Where a row starts in its capture. Rows are in the order of their places.
type Place = (u32, usize);

const fn place(anchor: CapturedHistoryAnchor) -> Place {
    (anchor.line_index, anchor.column)
}

impl<C: TypedDispatchClient> CaptureReader<'_, C> {
    async fn read(
        &mut self,
        ends: [CaptureEnd; 2],
        shape: SelectionShape,
        limit: usize,
    ) -> Outcome {
        let [one, other] = [self.locate(ends[0]).await?, self.locate(ends[1]).await?];
        let ((first, start_col), (last, end_col)) =
            if (place(one.0), one.1) <= (place(other.0), other.1) {
                (one, other)
            } else {
                (other, one)
            };
        let block = shape == SelectionShape::Block;
        let (start_col, end_col) = match shape {
            SelectionShape::Characters => (start_col, end_col),
            SelectionShape::Lines => (0, self.width),
            SelectionShape::Block => (start_col.min(end_col), start_col.max(end_col)),
        };
        let mut text = SelectionText::new(self.width, limit);
        let mut copied = Copied::default();
        // The last row read, and how far the next page goes on from it.
        let (mut at, mut advance, mut read) = (first, PAGE_ROWS - 1, None);
        'pages: loop {
            let window = self.window(at, -(advance.cast_signed()), PAGE_ROWS).await?;
            let mut progress = false;
            for (anchor, row) in window.row_anchors.iter().zip(&window.rows) {
                let here = place(*anchor);
                if here < place(first) || read.is_some_and(|read| here <= read) {
                    continue;
                }
                let from = if block || here == place(first) {
                    start_col
                } else {
                    0
                };
                let to = if block || here == place(last) {
                    end_col.saturating_add(1)
                } else {
                    self.width
                };
                if !text.push(row, from, to) {
                    copied.limited = true;
                    break 'pages;
                }
                if block {
                    text.break_line();
                }
                (at, read, progress) = (*anchor, Some(here), true);
                if here >= place(last) {
                    break 'pages;
                }
            }
            if !progress {
                return Err("the end of the selection is not in the frozen history".into());
            }
            advance = PAGE_ROWS;
        }
        (copied.text, copied.rows) = text.finish();
        Ok(copied)
    }

    /// The row a selection ends in, by its start, and the column there.
    async fn locate(&mut self, end: CaptureEnd) -> Result<(CapturedHistoryAnchor, usize), String> {
        let mut left = end.older_rows;
        let mut anchor = end.anchor;
        loop {
            let step = left.clamp(-SEEK_ROWS, SEEK_ROWS);
            let window = self.window(anchor, step, 1).await?;
            anchor = *window
                .row_anchors
                .last()
                .ok_or("the selection is not in the frozen history")?;
            left -= step;
            if left == 0 {
                break;
            }
        }
        let column = match end.column {
            EndColumn::Screen(column) => column,
            EndColumn::Anchor => end.anchor.column.saturating_sub(anchor.column),
        };
        Ok((anchor, column))
    }

    /// The `rows` rows that end `older_rows` above `anchor`'s.
    async fn window(
        &mut self,
        anchor: CapturedHistoryAnchor,
        older_rows: isize,
        rows: usize,
    ) -> Result<Box<PaneScrollbackWindow>, String> {
        let outcome = captured_history_window_cached(
            self.client,
            self.identity,
            0,
            rows,
            (self.width, Some(anchor), older_rows),
            &mut self.cache,
        )
        .await;
        match outcome {
            Ok(CapturedWindowOutcome::Window(window)) => Ok(window),
            Ok(CapturedWindowOutcome::Unavailable) => {
                Err("the frozen history is unavailable".into())
            }
            Err(error) => Err(error.to_string()),
        }
    }
}

/// The ends of a selection in a frozen view: `anchor` where it began, `cursor` where it is now.
///
/// None when the view's window does not say which rows of the capture it shows.
pub(super) fn capture_ends(
    window: &PaneScrollbackWindow,
    view: &bmux_attach_pipeline::PaneScrollbackView,
) -> Option<[CaptureEnd; 2]> {
    let last_row = window.row_anchors.len().checked_sub(1)?;
    let shown = |row: usize, column| {
        // Below the last row there is nothing: the selection takes all of it.
        let column = if row > last_row && view.selection_shape != SelectionShape::Block {
            usize::MAX - 1
        } else {
            column
        };
        CaptureEnd {
            anchor: window.row_anchors[row.min(last_row)],
            older_rows: 0,
            column: EndColumn::Screen(column),
        }
    };
    let position = view.selection_anchor?;
    let base = bmux_attach_pipeline::ScrollbackViewportBase::from_scrolled_rows(
        window.total_scrolled_rows,
        window.scrollback_offset,
    );
    let captured = view
        .captured_selection
        .filter(|(_, projected)| *projected == position);
    let anchor = if let Some((anchor, _)) = captured {
        CaptureEnd {
            anchor,
            older_rows: 0,
            column: EndColumn::Anchor,
        }
    } else if let Some(row) = base.viewport_row_for_line(position.line, last_row + 1) {
        shown(row, position.col)
    } else {
        // Known only by its distance from the rows shown.
        let last_line = base.line_for_viewport_row(last_row);
        let distance = isize::try_from(last_line.abs_diff(position.line)).ok()?;
        CaptureEnd {
            anchor: window.row_anchors[last_row],
            older_rows: if position.line <= last_line {
                distance
            } else {
                -distance
            },
            column: EndColumn::Screen(position.col),
        }
    };
    Some([anchor, shown(view.cursor.row, view.cursor.col)])
}

/// Whether every end of a frozen selection is in a row `window` shows.
pub(super) fn shows_ends(window: &PaneScrollbackWindow, ends: &[CaptureEnd; 2]) -> bool {
    ends.iter().all(|end| match end.column {
        EndColumn::Screen(_) => end.older_rows == 0,
        EndColumn::Anchor => window.position_for_anchor(end.anchor).is_some(),
    })
}

#[cfg(test)]
#[path = "history_copy/tests.rs"]
pub(super) mod tests;
