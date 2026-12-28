//! Searching a scrollback view: typing the text, finding it, and going from match to match.
//!
//! The server searches the history a bounded step at a time, from the newest line to the oldest.
//! A background task asks for one step after the other; the attach loop only takes in what each
//! found, so neither it nor the pane waits for a long history. Dropping the task ends the search.
//!
//! Places are logical lines and columns. Those of a live view are counted from the first line there
//! ever was, so output never renumbers them: once the whole history was searched, only the lines
//! that could still change are searched again. Rows only say how far to scroll.

use std::ops::Range;
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::{Duration, Instant};

use bmux_attach_pipeline::{
    AttachScrollbackCursor, PaneScrollbackWindow, ScrollbackPin, ScrollbackViewportBase, SearchMark,
};
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_pane_runtime_plugin_api::attach_history_search_v1::{
    HistoryPlace, HistorySearchStep, SearchCapture, client,
};
use bmux_terminal_grid::{SearchChunk, SearchMatch, SearchPlace, SearchText};
use bmux_text_edit::keyboard::{TextInputProfile, command_for_key};
use bmux_text_edit::{TextBoundaryPolicy, TextDelete, TextEditBuffer, TextEditCommand, TextMotion};
use switchy_uuid::Uuid;

use super::super::ATTACH_TRANSIENT_STATUS_TTL;
use super::input::{TerminalKeyCode, TerminalKeyEvent, TerminalKeyPhase};
use super::runtime::attach_pane_inner_size;
use super::scrollback_fetch::Boundary;
use super::state::{AttachDirtySource, AttachViewState};
use super::word_motion::Move;

/// The matches one search keeps. It ends there: nobody goes through this many.
const MATCH_LIMIT: usize = 100_000;
/// How often the row of one match is asked for again: output may renumber it each time.
const LOOKUPS: u8 = 4;
/// Marks where the next letter goes.
const CURSOR: char = '▏';
/// The least columns of what is typed that are shown.
const SHOWN_TEXT: usize = 10;
/// How long output is left to settle before the rows it changed are searched again.
const OUTPUT_PAUSE: Duration = Duration::from_millis(300);
/// How long what is typed, or a search under way, stays in the status line: until it changes.
const UNTIL_CHANGED: Duration = Duration::from_hours(24);

/// One answer of the search task.
pub(super) type Answer = Result<HistorySearchStep, String>;

/// What the task searches.
struct Request {
    session: Uuid,
    pane: Uuid,
    capture: Option<SearchCapture>,
    text: String,
    /// Search only what is before this place, and only one step.
    only: Option<SearchPlace>,
    /// Search only down to this line.
    floor: Option<u64>,
}

struct Scan {
    task: switchy_async::task::JoinHandle<()>,
    answers: switchy_async::sync::mpsc::BoundedReceiver<Answer>,
    /// For the lines output changed: where they begin, and what was found there so far.
    tail: Option<(u64, Vec<SearchMatch>)>,
    /// The first line that could still change when this scan began, once an answer said so.
    settled_line: Option<u64>,
}

impl Scan {
    fn new(services: bmux_plugin::AsyncServiceClient, request: Request, pause: Duration) -> Self {
        // One answer waits at most: the server is asked no faster than the loop takes them.
        let (sender, answers) = switchy_async::sync::mpsc::channel(1);
        Self {
            tail: request.floor.map(|floor| (floor, Vec::new())),
            task: switchy_async::task::spawn(scan(services, request, pause, sender)),
            answers,
            settled_line: None,
        }
    }
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What the server's places hold for: at another size lines wrap, and fill up, elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Numbering {
    /// The terminal: a restarted pane has a new one.
    history: Uuid,
    width: u32,
    screen_rows: u32,
    scrolled: u64,
}

/// What was found of a text.
#[derive(Default)]
struct Found {
    /// Newest first.
    matches: Vec<SearchMatch>,
    /// Everything from here on has been searched.
    reached: Option<SearchPlace>,
    /// All of the history has been searched, or as much as is going to be.
    complete: bool,
    /// The search ended early: there were too many matches, or the user stopped it.
    partial: bool,
    numbering: Option<Numbering>,
    /// The first line that could still change when it was last searched.
    settled_line: u64,
    /// The pane's content when it was last searched.
    revision: u64,
    failed: Option<String>,
}

/// Where the typing began: the view goes back there when the text is given up or found nowhere.
#[derive(Clone, Copy)]
struct Start {
    /// The cursor, as matches are named.
    place: SearchPlace,
    cursor: AttachScrollbackCursor,
    offset: usize,
    /// How far the pane had scrolled.
    scrolled: u64,
    /// The last row shown of a capture.
    bottom: Option<(u32, usize)>,
}

/// Where the view is going.
#[derive(Clone, Copy)]
enum Jump {
    /// To the `steps`th match from a place (the cursor's, if none), once it is found.
    Find {
        from: Option<SearchPlace>,
        newer: bool,
        steps: usize,
    },
    /// To a match, whose row was asked for `lookups` times since it was found.
    Seek { found: SearchMatch, lookups: u8 },
    /// To a match, whose rows are being read.
    To { found: SearchMatch, lookups: u8 },
    /// Back to where it was, with the cursor there.
    Back(AttachScrollbackCursor),
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts about one search, which form no states of their own"
)]
pub(super) struct HistorySearch {
    session: Uuid,
    pane: Uuid,
    pin: Option<ScrollbackPin>,
    text: TextEditBuffer,
    /// The direction `n` goes in: towards newer rows, or older ones.
    newer: bool,
    /// The text is still being typed.
    typing: bool,
    start: Option<Start>,
    found: Found,
    scan: Option<Scan>,
    /// Asks which row the match of [`Jump::Seek`] is in now.
    lookup: Option<Scan>,
    jump: Option<Jump>,
    /// The last jump went past an end of the history and on from the other.
    wrapped: bool,
    /// The last jump did not get to its match.
    missed: bool,
    /// The user waits to hear how it went.
    announce: bool,
    /// What the status line was last told.
    status: String,
}

/// The next answer of the search under way; pending while there is none. None when the task
/// ended without a last one.
pub(super) async fn next_answer(search: &mut Option<HistorySearch>) -> Option<Answer> {
    // An answer is the lookup's as long as there is one: see `HistorySearch::take`.
    match search
        .as_mut()
        .and_then(|search| search.lookup.as_mut().or(search.scan.as_mut()))
    {
        Some(scan) => scan.answers.recv().await,
        None => std::future::pending().await,
    }
}

async fn scan(
    client: bmux_plugin::AsyncServiceClient,
    request: Request,
    pause: Duration,
    answers: switchy_async::sync::mpsc::BoundedSender<Answer>,
) {
    if !pause.is_zero() {
        switchy_async::time::sleep(pause).await;
    }
    let mut client = client.with_backpressure();
    let ignore_case = SearchText::smart_case(&request.text);
    let mut before = request.only.map(|place| HistoryPlace {
        line: place.line,
        column: u32::try_from(place.column).unwrap_or(u32::MAX),
    });
    loop {
        let answer = match client::search_history(
            &mut client,
            request.session,
            request.pane,
            request.capture.clone(),
            request.text.clone(),
            ignore_case,
            before.take(),
        )
        .await
        {
            Ok(Ok(step)) => Ok(step),
            Ok(Err(error)) => Err(format!("{error:?}")),
            Err(error) => Err(error.to_string()),
        };
        if let Ok(step) = &answer {
            before.clone_from(&step.next);
        }
        let done = request.only.is_some() || reaches(before.as_ref().map(place), request.floor);
        // Nobody listens any more once the search ended or was replaced.
        if answers.send(answer).await.is_err() || done {
            return;
        }
    }
}

/// Whether a search that goes on at `next` has been through every line from `floor` on.
fn reaches(next: Option<SearchPlace>, floor: Option<u64>) -> bool {
    next.is_none_or(|next| floor.is_some_and(|line| next <= SearchPlace { line, column: 0 }))
}

fn place(place: &HistoryPlace) -> SearchPlace {
    SearchPlace {
        line: place.line,
        column: usize::try_from(place.column).unwrap_or(usize::MAX),
    }
}

impl HistorySearch {
    fn new(view: &AttachViewState, pane: Uuid, newer: bool) -> Self {
        Self {
            session: view.attached_id,
            pane,
            pin: view.scrollback_for(pane).and_then(|view| view.pin),
            text: TextEditBuffer::new(),
            newer,
            typing: false,
            start: None,
            found: Found {
                complete: true,
                ..Found::default()
            },
            scan: None,
            lookup: None,
            jump: None,
            wrapped: false,
            missed: false,
            announce: true,
            status: String::new(),
        }
    }

    /// Search all of the history again, for the text as it is now.
    fn restart(&mut self, view: &AttachViewState) {
        self.scan = None;
        self.lookup = None;
        self.pin = view.scrollback_for(self.pane).and_then(|view| view.pin);
        self.found = Found {
            revision: revision(view, self.pane),
            ..Found::default()
        };
        if self.text.is_empty() {
            self.found.complete = true;
        } else if view.captured_alternate.contains(&self.pane) {
            self.search_screen(view);
        } else if let Some(services) = view.async_services.clone() {
            self.scan = Some(Scan::new(
                services,
                self.request(None, None),
                Duration::ZERO,
            ));
        } else {
            self.fail("the history cannot be read".into());
        }
    }

    fn request(&self, only: Option<SearchPlace>, floor: Option<u64>) -> Request {
        Request {
            session: self.session,
            pane: self.pane,
            capture: self.pin.and_then(|pin| {
                Some(SearchCapture {
                    pin_id: pin.pin_id,
                    capture_id: pin.capture?.identity,
                })
            }),
            text: self.text.text().to_owned(),
            only,
            floor,
        }
    }

    /// Ask which row `found` is in now.
    fn look_up(&mut self, view: &AttachViewState, found: &SearchMatch) -> bool {
        let Some(services) = view.async_services.clone() else {
            return false;
        };
        let place = SearchPlace {
            column: found.start.column + 1,
            ..found.start
        };
        let request = self.request(Some(place), None);
        self.lookup = Some(Scan::new(services, request, Duration::ZERO));
        true
    }

    /// The copied screen of a full-screen program is all there is of it.
    fn search_screen(&mut self, view: &AttachViewState) {
        if let Some(window) = view
            .pane_buffers
            .get(&self.pane)
            .and_then(|buffer| buffer.scrollback_window.as_ref())
            && let Some(text) =
                SearchText::new(self.text.text(), SearchText::smart_case(self.text.text()))
        {
            self.found.matches = SearchChunk::from_rows(&window.rows, window.projection_width)
                .find(&text, MATCH_LIMIT)
                .matches;
        }
        self.found.complete = true;
    }

    fn fail(&mut self, error: String) {
        self.scan = None;
        self.lookup = None;
        self.jump = None;
        self.found = Found {
            complete: true,
            failed: Some(error),
            ..Found::default()
        };
    }

    /// Take in what one step found. True when the rows were renumbered, so that all must be
    /// searched again.
    fn take(&mut self, answer: Option<Answer>) -> bool {
        if self.lookup.take().is_some() {
            return self.take_lookup(answer);
        }
        let Some(scan) = self.scan.as_mut() else {
            return false;
        };
        let step = match answer {
            Some(Ok(step)) => step,
            Some(Err(error)) => {
                self.fail(error);
                return false;
            }
            None => {
                self.fail("the search ended early".into());
                return false;
            }
        };
        let live = self.pin.is_none();
        let found = &mut self.found;
        if live {
            if step.alternate_screen {
                self.fail("a full-screen program took over the pane".into());
                return false;
            }
            if found.renumbered(&step) {
                return true;
            }
        }
        let settled_line = *scan.settled_line.get_or_insert(step.settled_line);
        let next = step.next.as_ref().map(place);
        let matches = step.matches.iter().map(|found| SearchMatch {
            start: place(&found.start),
            end: place(&found.end),
            row: found.row,
        });
        let done = if let Some((floor, fresh)) = scan.tail.as_mut() {
            let floor = *floor;
            fresh.extend(matches.filter(|found| found.start.line >= floor));
            let done = reaches(next, Some(floor));
            if done {
                // All at once, so that what is shown does not come and go meanwhile.
                let stale = found
                    .matches
                    .partition_point(|found| found.start.line >= floor);
                found.matches.splice(..stale, std::mem::take(fresh));
            }
            done
        } else {
            found.matches.extend(matches);
            found.reached = next;
            next.is_none()
        };
        // What the history dropped meanwhile is nowhere to go to.
        if live {
            let held = found
                .matches
                .partition_point(|found| found.start.line >= step.oldest_line);
            found.matches.truncate(held);
        }
        let full = found.matches.len() >= MATCH_LIMIT;
        if full {
            found.matches.truncate(MATCH_LIMIT);
            found.partial = true;
        }
        if done || full {
            found.settled_line = settled_line;
            found.complete = true;
            self.scan = None;
        }
        false
    }

    /// Take in where the match is that the view goes to. True as [`Self::take`].
    fn take_lookup(&mut self, answer: Option<Answer>) -> bool {
        let step = answer.and_then(Result::ok);
        if step
            .as_ref()
            .is_some_and(|step| self.found.renumbered(step))
        {
            return true;
        }
        if let Some(Jump::Seek { found, .. }) = &mut self.jump {
            let now = step
                .as_ref()
                .and_then(|step| step.matches.first())
                .filter(|now| place(&now.start) == found.start);
            if let Some(now) = now {
                found.row = now.row;
            } else {
                // The history dropped it.
                self.jump = None;
                self.missed = true;
            }
        }
        false
    }

    /// The match a jump goes to and whether that went around, or None while it may yet be found.
    fn resolve(&self, from: SearchPlace, newer: bool, steps: usize) -> Option<(usize, bool)> {
        let found = &self.found;
        let count = found.matches.len();
        let steps = steps.max(1);
        // Matches before the first index are newer than `from`; those from the second on, older.
        let newer_ones = found.matches.partition_point(|found| found.start > from);
        let older = found.matches.partition_point(|found| found.start >= from);
        if newer {
            // Only once all from there on was searched is the nearest one known.
            if found.complete || found.reached.is_some_and(|reached| reached <= from) {
                if let Some(index) = newer_ones.checked_sub(steps) {
                    return Some((index, false));
                }
                if found.complete && count > 0 {
                    // On from the oldest.
                    return Some((count - 1 - (steps - 1 - newer_ones) % count, true));
                }
            }
        } else {
            let index = older + steps - 1;
            if index < count {
                return Some((index, false));
            }
            if found.complete && count > 0 {
                return Some(((index - count) % count, true));
            }
        }
        None
    }

    /// The match that takes the cell at `at`.
    fn match_at(&self, at: SearchPlace) -> Option<usize> {
        let matches = &self.found.matches;
        let index = matches.partition_point(|found| found.start > at);
        matches
            .get(index)
            .filter(|found| at < found.end)
            .map(|_| index)
    }

    /// What the status line says, in `room` columns: of a long text, what is around its cursor.
    fn describe(&self, current: Option<usize>, room: usize) -> String {
        let found = self.describe_found(current);
        let width = room
            .saturating_sub(found.chars().count() + 3)
            .max(SHOWN_TEXT);
        let typed = self.text.line_viewport(width).text;
        // The same, up to the cursor.
        let before = &self.text.text()[..self.text.cursor_byte_index()];
        let before = TextEditBuffer::from_text(before).line_viewport(width).text;
        let mut status = String::from(if self.newer { '/' } else { '?' });
        status.push_str(&before);
        if self.typing {
            status.push(CURSOR);
        }
        status.push_str(typed.strip_prefix(&before).unwrap_or_default());
        if !found.is_empty() {
            status.push_str("  ");
            status.push_str(&found);
        }
        status
    }

    /// How the search went so far.
    fn describe_found(&self, current: Option<usize>) -> String {
        if self.text.is_empty() {
            return String::new();
        }
        if let Some(error) = &self.found.failed {
            return error.clone();
        }
        let count = self.found.matches.len();
        let all = self.found.complete && !self.found.partial;
        let found = match current {
            _ if count == 0 && all => "no match".to_string(),
            // Counted as they are read, from the oldest: known once all are found.
            Some(index) if all => format!("{}/{count}", count - index),
            _ if count == 1 && all => "1 match".to_string(),
            _ if all => format!("{count} matches"),
            _ => format!("{count}+ matches"),
        };
        let note = if count == 0 {
            ""
        } else if self.missed {
            " (not reached)"
        } else if self.wrapped {
            " (wrapped)"
        } else {
            ""
        };
        format!("{found}{note}")
    }
}

impl Found {
    /// Whether the server's places name others than before, as of `step`.
    fn renumbered(&mut self, step: &HistorySearchStep) -> bool {
        let numbering = Numbering {
            history: step.history_id,
            width: step.width,
            screen_rows: step.screen_rows,
            scrolled: step.total_scrolled_rows,
        };
        if self.numbering.is_some_and(|known| {
            known.history != numbering.history
                || known.width != numbering.width
                || known.screen_rows != numbering.screen_rows
                || known.scrolled > numbering.scrolled
        }) {
            return true;
        }
        self.numbering = Some(numbering);
        false
    }
}

fn revision(view: &AttachViewState, pane: Uuid) -> u64 {
    view.pane_buffers
        .get(&pane)
        .map_or(0, |buffer| buffer.terminal_grid.grid().revision())
}

/// The rows a view shows, and how the search names them.
struct Shown<'a> {
    window: &'a PaneScrollbackWindow,
    base: ScrollbackViewportBase,
    /// Where each row begins, the topmost first.
    places: Vec<SearchPlace>,
}

impl<'a> Shown<'a> {
    fn new(view: &'a AttachViewState, pane: Uuid) -> Option<Self> {
        let window = view.pane_buffers.get(&pane)?.scrollback_window.as_ref()?;
        let mut places = if window.row_anchors.is_empty() {
            window.row_places.clone()
        } else {
            let anchors = window.row_anchors.iter();
            anchors
                .map(|anchor| SearchPlace {
                    line: u64::from(anchor.line_index),
                    column: anchor.column,
                })
                .collect()
        };
        places.truncate(window.rows.len());
        (!places.is_empty()).then(|| Self {
            window,
            base: ScrollbackViewportBase::from_scrolled_rows(
                window.total_scrolled_rows,
                window.scrollback_offset,
            ),
            places,
        })
    }

    /// How the search names a cell on screen.
    fn place(&self, cursor: AttachScrollbackCursor) -> Option<SearchPlace> {
        Some(match self.places.get(cursor.row) {
            Some(start) => SearchPlace {
                column: start.column + cursor.col,
                ..*start
            },
            // Below the last row of a short capture.
            None => SearchPlace {
                line: self.places.last()?.line + 1,
                column: 0,
            },
        })
    }

    /// The places row `row` shows.
    fn row_places(&self, row: usize) -> Range<SearchPlace> {
        let start = self.places[row];
        let cells = self.window.rows[row].cells().len();
        let width = self.window.projection_width.max(cells).max(1);
        let column = self
            .places
            .get(row + 1)
            .filter(|next| next.line == start.line)
            .map_or(start.column + width, |next| next.column);
        start..SearchPlace { column, ..start }
    }

    /// The row `place` would be in if it is shown: the last that does not begin after it.
    fn row_of(&self, place: SearchPlace) -> usize {
        self.places
            .partition_point(|start| *start <= place)
            .saturating_sub(1)
    }

    /// Where on screen `found` starts.
    fn start_of(&self, found: &SearchMatch) -> Option<AttachScrollbackCursor> {
        let row = self.row_of(found.start);
        let places = self.row_places(row);
        places
            .contains(&found.start)
            .then(|| AttachScrollbackCursor {
                row,
                col: found.start.column - places.start.column,
            })
    }

    /// The marks of `matches`, in the order of the rows and their columns.
    fn marks(&self, matches: &[SearchMatch], current: Option<usize>) -> Vec<SearchMark> {
        let last = self.places.len() - 1;
        let (first, end) = (self.places[0], self.row_places(last).end);
        let newer = matches.partition_point(|found| found.start >= end);
        let older = matches.partition_point(|found| found.end > first);
        let mut marks = Vec::new();
        for index in (newer..older).rev() {
            let found = &matches[index];
            for row in self.row_of(found.start)..=last {
                let places = self.row_places(row);
                if places.start >= found.end {
                    break;
                }
                let from = found.start.max(places.start);
                let to = found.end.min(places.end);
                if from < to {
                    marks.push(SearchMark {
                        line: self.base.line_for_viewport_row(row),
                        start_col: from.column - places.start.column,
                        end_col: to.column - places.start.column,
                        current: current == Some(index),
                    });
                }
            }
        }
        marks
    }
}

/// Whether the view of `pane` was sent somewhere and is not there yet.
pub(super) fn scrolling(view: &AttachViewState, pane: Uuid) -> bool {
    !view.captured_alternate.contains(&pane)
        && (view.scroll_boundary.contains_key(&pane) || view.pending_scroll.contains_key(&pane))
}

/// Whether the view of `pane` stands still, with its rows there.
pub(super) fn at_rest(view: &AttachViewState, pane: Uuid) -> bool {
    if view.captured_alternate.contains(&pane) {
        return true;
    }
    let shown = view
        .pane_buffers
        .get(&pane)
        .and_then(|buffer| buffer.scrollback_window.as_ref())
        .map(|window| window.scrollback_offset);
    shown.is_some()
        && shown == view.scrollback_for(pane).map(|view| view.offset)
        && !scrolling(view, pane)
}

/// Whether the view of `pane` or its cursor is still on its way to a match.
pub(super) fn jumping(view: &AttachViewState, pane: Uuid) -> bool {
    view.search
        .as_ref()
        .is_some_and(|search| search.pane == pane && search.jump.is_some())
}

/// Start typing what to look for in the focused pane's view.
pub(super) fn begin(view: &mut AttachViewState, newer: bool, now: Instant) {
    let Some(pane) = view.focused_pane_id() else {
        return;
    };
    // What was asked for before is done where the cursor is.
    super::word_motion::yield_cursor(view, pane, now);
    if let Some(copy) = view.deferred_copy.as_mut() {
        // Leaving the view would send what is typed to the pane.
        copy.exit = false;
    }
    let mut search = HistorySearch::new(view, pane, newer);
    search.typing = true;
    view.search = Some(search);
}

/// Go on to the next match, or with `opposite` against the direction the search was made in.
pub(super) fn repeat(view: &mut AttachViewState, opposite: bool, now: Instant) {
    let Some(pane) = view.focused_pane_id() else {
        return;
    };
    if !view.scrollback_active_for(pane) {
        return;
    }
    if super::word_motion::selecting(view, pane) {
        // First the selection begins where the cursor is going.
        super::word_motion::start(view, Move::Search { opposite }, now);
        return;
    }
    if !view.search.as_ref().is_some_and(|search| {
        search.pane == pane && search.found.failed.is_none() && !search.text.is_empty()
    }) {
        let Some((text, newer)) = view.last_search.clone() else {
            view.set_transient_status("nothing searched for yet", now, ATTACH_TRANSIENT_STATUS_TTL);
            return;
        };
        let mut search = HistorySearch::new(view, pane, newer);
        search.text = TextEditBuffer::from_text(text);
        search.restart(view);
        view.search = Some(search);
    }
    // It goes on from where the cursor is now.
    view.word_moves = None;
    if let Some(search) = view.search.as_mut() {
        let newer = search.newer != opposite;
        let (from, steps) = match search.jump {
            Some(Jump::Find {
                from,
                newer: going,
                steps,
            }) if going == newer => (from, steps + 1),
            // On from where it was going, which need not be on screen yet.
            Some(Jump::Seek { found, .. } | Jump::To { found, .. }) => (Some(found.start), 1),
            _ => (None, 1),
        };
        search.jump = Some(Jump::Find { from, newer, steps });
        search.announce = true;
        search.status.clear();
    }
}

/// Stop a search of the focused pane that is still going through the history. False if none is.
pub(super) fn stop(view: &mut AttachViewState) -> bool {
    let pane = view.focused_pane_id();
    let Some(search) = view
        .search
        .as_mut()
        .filter(|search| Some(search.pane) == pane && !search.found.complete)
    else {
        return false;
    };
    search.scan = None;
    search.lookup = None;
    search.jump = None;
    search.found.complete = true;
    search.found.partial = true;
    true
}

/// The user moves the view of `pane` or its cursor: it no longer goes where the search was
/// taking it.
pub(super) fn yield_view(view: &mut AttachViewState, pane: Uuid) {
    if let Some(search) = view.search.as_mut().filter(|search| search.pane == pane) {
        search.lookup = None;
        search.jump = None;
    }
}

/// Whether what to look for is being typed in the focused pane: its view must stay, or the rest
/// would go to the pane.
pub(super) fn typing(view: &AttachViewState) -> bool {
    view.search.as_ref().is_some_and(|search| {
        search.typing
            && Some(search.pane) == view.focused_pane_id()
            && view.scrollback_active_for(search.pane)
    })
}

/// Give the text being typed a key. False when none is typed, or for a released key.
pub(super) fn handle_key(view: &mut AttachViewState, key: &TerminalKeyEvent) -> bool {
    if key.kind == TerminalKeyPhase::Release || !typing(view) {
        return false;
    }
    match key.code {
        TerminalKeyCode::Enter => confirm(view),
        TerminalKeyCode::Esc => cancel(view),
        TerminalKeyCode::Char('c' | 'C') if key.modifiers.control => cancel(view),
        _ => match edit_command(key) {
            Some(TextEditCommand::Insert(ch)) => {
                edit(view, |text| insert(text, ch.encode_utf8(&mut [0; 4])));
            }
            Some(TextEditCommand::Delete(TextDelete::Backward))
                if view
                    .search
                    .as_ref()
                    .is_some_and(|search| search.text.is_empty()) =>
            {
                cancel(view);
            }
            Some(command) => edit(view, |text| text.apply_command(command)),
            None => {}
        },
    }
    true
}

/// What a key does to the text being typed: what it does in other lines of text here.
const fn edit_command(key: &TerminalKeyEvent) -> Option<TextEditCommand> {
    let modifiers = Modifiers {
        ctrl: key.modifiers.control,
        alt: key.modifiers.alt,
        shift: key.modifiers.shift,
        super_key: key.modifiers.super_key,
        hyper: key.modifiers.hyper,
        meta: key.modifiers.meta,
    };
    let code = match key.code {
        // What a terminal may send for backspace.
        TerminalKeyCode::Char('h' | 'H') if modifiers.ctrl => {
            return Some(TextEditCommand::Delete(TextDelete::Backward));
        }
        TerminalKeyCode::Char(ch) => KeyCode::Char(ch),
        TerminalKeyCode::Backspace => KeyCode::Backspace,
        TerminalKeyCode::Delete => KeyCode::Delete,
        TerminalKeyCode::Left => KeyCode::Left,
        TerminalKeyCode::Right => KeyCode::Right,
        TerminalKeyCode::Home => KeyCode::Home,
        TerminalKeyCode::End => KeyCode::End,
        _ => return None,
    };
    command_for_key(
        KeyStroke::with_modifiers(code, modifiers),
        TextInputProfile::Readline,
        TextBoundaryPolicy::Buffer,
    )
}

/// Insert as much of `added` as the server looks for.
fn insert(text: &mut TextEditBuffer, added: &str) {
    let room = SearchText::MAX_BYTES.saturating_sub(text.text().len());
    text.insert_str(&added[..added.floor_char_boundary(room)]);
}

/// Give the text being typed the first line of pasted or composed text. False when none is typed.
pub(super) fn handle_text(view: &mut AttachViewState, added: &str) -> bool {
    if !typing(view) {
        return false;
    }
    let line = added.trim_start_matches(['\r', '\n']);
    let line = line.split(['\r', '\n']).next().unwrap_or_default();
    let line: String = line.chars().filter(|ch| !ch.is_control()).collect();
    edit(view, |text| insert(text, &line));
    true
}

fn edit(view: &mut AttachViewState, change: impl FnOnce(&mut TextEditBuffer)) {
    let Some(mut search) = view.search.take() else {
        return;
    };
    let before = search.text.text().to_owned();
    change(&mut search.text);
    if search.text.text() != before {
        search.wrapped = false;
        search.missed = false;
        search.restart(view);
        if search.text.is_empty() {
            go_back(view, &mut search);
        } else if search.found.failed.is_none() {
            // Every letter looks again from where the typing began.
            search.jump = Some(Jump::Find {
                from: search.start.map(|start| start.place),
                newer: search.newer,
                steps: 1,
            });
        }
    }
    view.search = Some(search);
}

fn confirm(view: &mut AttachViewState) {
    let Some(mut search) = view.search.take() else {
        return;
    };
    search.typing = false;
    if search.text.is_empty() {
        // Nothing typed: what was looked for last, in this direction.
        let Some((text, _)) = view.last_search.clone() else {
            view.transient_status = None;
            clear_marks(view, search.pane);
            return;
        };
        search.text = TextEditBuffer::from_text(text);
        search.restart(view);
        search.jump = Some(Jump::Find {
            from: search.start.map(|start| start.place),
            newer: search.newer,
            steps: 1,
        });
    }
    // From now on its end is shown, as nothing is typed where the cursor was.
    search.text.move_cursor(TextMotion::End);
    view.last_search = Some((search.text.text().to_owned(), search.newer));
    // Said again, for as long as a status stays.
    search.announce = true;
    search.status.clear();
    view.search = Some(search);
}

/// Give up what is typed: the view goes back to where it was.
fn cancel(view: &mut AttachViewState) {
    let Some(mut search) = view.search.take() else {
        return;
    };
    search.typing = false;
    // There is nothing left to say about it while the view goes back.
    search.announce = false;
    search.text.clear();
    search.restart(view);
    view.transient_status = None;
    clear_marks(view, search.pane);
    go_back(view, &mut search);
    view.search = Some(search);
}

fn clear_marks(view: &mut AttachViewState, pane: Uuid) {
    set_marks(view, pane, Vec::new());
}

fn set_marks(view: &mut AttachViewState, pane: Uuid, marks: Vec<SearchMark>) {
    if let Some(buffer) = view.pane_buffers.get_mut(&pane)
        && buffer.search_marks != marks
    {
        buffer.search_marks = marks;
        view.dirty
            .mark_pane_dirty(pane, AttachDirtySource::Selection);
    }
}

/// Send the view back to where the typing began.
fn go_back(view: &mut AttachViewState, search: &mut HistorySearch) {
    let pane = search.pane;
    search.jump = search.start.map(|start| Jump::Back(start.cursor));
    let Some(start) = search.start else {
        return;
    };
    if view.captured_alternate.contains(&pane) {
        return;
    }
    let Some((scrolled, oldest)) = Shown::new(view, pane).map(|shown| {
        (
            shown.window.total_scrolled_rows,
            shown.window.max_scrollback_offset,
        )
    }) else {
        return;
    };
    // The newest rows are shown as they come; others stay where they are.
    let offset = if start.offset == 0 {
        0
    } else {
        let grown = usize::try_from(scrolled.saturating_sub(start.scrolled)).unwrap_or(usize::MAX);
        start
            .offset
            .saturating_add(grown)
            .min(oldest.max(start.offset))
    };
    if at_rest(view, pane) && view.scrollback_for(pane).map(|view| view.offset) == Some(offset) {
        return;
    }
    view.request_scroll_offset(pane, offset);
    if let Some((line, column)) = start.bottom {
        view.scroll_boundary.insert(
            pane,
            Boundary::Row {
                line,
                column,
                below: 0,
            },
        );
    }
}

/// Send the view to `found`, with it halfway down. False when its rows cannot be shown. `again`
/// says that they were not where they were expected.
fn scroll_to(
    view: &mut AttachViewState,
    search: &HistorySearch,
    found: &SearchMatch,
    again: bool,
) -> bool {
    let pane = search.pane;
    let Some((width, rows)) = attach_pane_inner_size(view, pane) else {
        return false;
    };
    let below = rows.saturating_sub(1).saturating_sub(rows / 2);
    // How far the view is scrolled when `wanted` is its last row.
    let offset_of = |last_row: i64, wanted: i64, oldest: usize| {
        usize::try_from(last_row.saturating_sub(wanted).max(0))
            .unwrap_or(usize::MAX)
            .min(oldest)
    };
    // The last row of a screen of `rows` rows below `scrolled` others.
    let last_row_of = |scrolled: u64, rows: u64| {
        let end = scrolled.saturating_add(rows);
        end.cast_signed().saturating_sub(1)
    };
    if let Some((pin, capture)) = search.pin.and_then(|pin| Some((pin, pin.capture?))) {
        // Rows of the capture's own size: at another width the view goes by the match's place.
        let last_row = last_row_of(pin.total_scrolled_rows, u64::from(capture.height));
        let offset = offset_of(
            last_row,
            found.row.saturating_add_unsigned(below as u64),
            pin.max_scrollback_offset,
        );
        let below = if width == usize::from(capture.width) {
            let bottom = last_row.saturating_sub_unsigned(offset as u64);
            usize::try_from(bottom.saturating_sub(found.row)).unwrap_or(below)
        } else {
            // Windows are kept by their offset, which now counts from somewhere else.
            view.scrollback_cache.invalidate(pane);
            view.history_prefetch.clear();
            below
        };
        let Ok(line) = u32::try_from(found.start.line) else {
            return false;
        };
        view.request_scroll_offset(pane, offset);
        view.scroll_boundary.insert(
            pane,
            Boundary::Row {
                line,
                column: found.start.column,
                below,
            },
        );
        return true;
    }
    let Some((mut offset, oldest)) = Shown::new(view, pane).map(|shown| {
        let window = shown.window;
        // The server's rows are numbered this far ahead of the view's: views count from the top of
        // their own rows, at the bottom of a taller screen.
        let ahead = window.screen_rows.saturating_sub(window.rows.len());
        let row = found.row.saturating_sub_unsigned(ahead as u64);
        let last_row = last_row_of(window.total_scrolled_rows, rows as u64);
        let oldest = window.max_scrollback_offset;
        let wanted = row.saturating_add_unsigned(below as u64);
        (offset_of(last_row, wanted, oldest), oldest)
    }) else {
        return false;
    };
    if again {
        // The rows read before are from before some were renumbered.
        view.scrollback_cache.invalidate(pane);
        if view.scrollback_for(pane).map(|view| view.offset) == Some(offset) {
            // Only another offset is read again; the match is shown there just as well.
            offset = if offset < oldest {
                offset + 1
            } else {
                offset.saturating_sub(1)
            };
        }
    }
    view.request_scroll_offset(pane, offset);
    true
}

/// Take in an answer of the search task.
pub(super) fn take_answer(view: &mut AttachViewState, answer: Option<Answer>) {
    let Some(mut search) = view.search.take() else {
        return;
    };
    if search.take(answer) {
        // The pane was resized or reset: places found before name other rows now, and so does
        // where the typing began.
        search.start = None;
        search.jump = match search.jump {
            Some(Jump::Find { newer, steps, .. }) => Some(Jump::Find {
                from: None,
                newer,
                steps,
            }),
            Some(Jump::Seek { .. } | Jump::To { .. }) => Some(Jump::Find {
                from: None,
                newer: search.newer,
                steps: 1,
            }),
            other => other,
        };
        search.restart(view);
    }
    view.search = Some(search);
}

/// Bring the view up to date with the search: go to the match that was found, search what output
/// changed, and show the matches and how many there are. True while the view has to be scrolled.
pub(super) fn settle(view: &mut AttachViewState, now: Instant) -> bool {
    let Some(mut search) = view.search.take() else {
        return false;
    };
    let pane = search.pane;
    if search.session != view.attached_id || !view.scrollback_active_for(pane) {
        clear_marks(view, pane);
        if view.transient_status.as_ref() == Some(&search.status) {
            view.transient_status = None;
        }
        return false;
    }
    if view.focused_pane_id() != Some(pane) {
        search.typing = false;
    }
    // The view was frozen since.
    if view.scrollback_for(pane).and_then(|view| view.pin) != search.pin {
        search.start = None;
        search.restart(view);
    }
    if search.typing && search.start.is_none() && at_rest(view, pane) {
        search.start = start(view, pane);
    }
    search_new_output(view, &mut search);
    go(view, &mut search);
    if search.text.is_empty() && !search.typing && search.jump.is_none() {
        // Given up, and the view is back where it was.
        clear_marks(view, pane);
        return false;
    }
    show(view, &mut search, now);
    view.search = Some(search);
    scrolling(view, pane)
}

/// Search the lines output changed since they were searched, once that search has ended.
fn search_new_output(view: &AttachViewState, search: &mut HistorySearch) {
    let found = &search.found;
    let revision = revision(view, search.pane);
    if search.pin.is_none()
        && search.scan.is_none()
        && found.complete
        && !found.partial
        && found.failed.is_none()
        && found.revision != revision
        && !search.text.is_empty()
        && !view.captured_alternate.contains(&search.pane)
        && let Some(services) = view.async_services.clone()
    {
        let request = search.request(None, Some(found.settled_line));
        search.found.revision = revision;
        search.scan = Some(Scan::new(services, request, OUTPUT_PAUSE));
    }
}

fn start(view: &AttachViewState, pane: Uuid) -> Option<Start> {
    let shown = Shown::new(view, pane)?;
    let cursor = view.scrollback_for(pane)?.cursor;
    Some(Start {
        place: shown.place(cursor)?,
        cursor,
        offset: shown.window.scrollback_offset,
        scrolled: shown.window.total_scrolled_rows,
        bottom: shown
            .window
            .row_anchors
            .last()
            .map(|anchor| (anchor.line_index, anchor.column)),
    })
}

/// Go on with the jump under way.
fn go(view: &mut AttachViewState, search: &mut HistorySearch) {
    let pane = search.pane;
    if let Some(Jump::Find { from, newer, steps }) = search.jump {
        if search.typing && search.start.is_none() {
            // Not before it is known where to come back to.
            return;
        }
        let cursor = view.scrollback_for(pane).map(|view| view.cursor);
        let Some(from) = from.or_else(|| Shown::new(view, pane)?.place(cursor?)) else {
            return;
        };
        if let Some((index, wrapped)) = search.resolve(from, newer, steps) {
            search.wrapped = wrapped;
            search.missed = false;
            search.jump = Some(Jump::Seek {
                found: search.found.matches[index],
                lookups: 0,
            });
        } else if search.found.complete {
            // Found nowhere: what is typed so far leads nowhere either.
            search.jump = None;
            if search.typing {
                go_back(view, search);
            }
        } else {
            return;
        }
    }
    if let Some(Jump::Seek { found, lookups }) = search.jump {
        if search.lookup.is_some() {
            return;
        }
        let there = at_rest(view, pane)
            && Shown::new(view, pane).is_some_and(|shown| shown.start_of(&found).is_some());
        let goes = there || scroll_to(view, search, &found, lookups > 0);
        search.jump = goes.then_some(Jump::To { found, lookups });
        search.missed = !goes;
    }
    search.lookup = None;
    if !at_rest(view, pane) {
        // A view that cannot be scrolled stays where it is.
        if !scrolling(view, pane) && Shown::new(view, pane).is_some() && !fetching(view, pane) {
            search.missed |= matches!(search.jump, Some(Jump::To { .. }));
            search.jump = None;
        }
        return;
    }
    let cursor = match search.jump.take() {
        Some(Jump::To { found, lookups }) => {
            let cursor = Shown::new(view, pane).and_then(|shown| shown.start_of(&found));
            // Rows were renumbered since it was found, by a wrapped line that ends in blanks.
            if cursor.is_none()
                && search.pin.is_none()
                && !view.captured_alternate.contains(&pane)
                && lookups < LOOKUPS
                && search.look_up(view, &found)
            {
                search.jump = Some(Jump::Seek {
                    found,
                    lookups: lookups + 1,
                });
            } else if cursor.is_none() {
                search.missed = true;
            }
            cursor
        }
        Some(Jump::Back(cursor)) => Some(cursor),
        _ => None,
    };
    if let (Some(cursor), Some((width, rows))) = (cursor, attach_pane_inner_size(view, pane))
        && let Some(scrollback) = view.scrollback_for_mut(pane)
    {
        scrollback.cursor = AttachScrollbackCursor {
            row: cursor.row.min(rows.saturating_sub(1)),
            col: cursor.col.min(width.saturating_sub(1)),
        };
        view.dirty
            .mark_pane_dirty(pane, AttachDirtySource::Selection);
    }
}

fn fetching(view: &AttachViewState, pane: Uuid) -> bool {
    view.scrollback_fetch
        .as_ref()
        .is_some_and(|fetch| fetch.request.pane == pane)
}

/// Mark the matches on screen, and say how many there are.
fn show(view: &mut AttachViewState, search: &mut HistorySearch, now: Instant) {
    let pane = search.pane;
    let cursor = view.scrollback_for(pane).map(|view| view.cursor);
    let (current, marks) = Shown::new(view, pane).map_or_else(Default::default, |shown| {
        let current = cursor
            .and_then(|cursor| shown.place(cursor))
            .and_then(|at| search.match_at(at));
        (current, shown.marks(&search.found.matches, current))
    });
    set_marks(view, pane, marks);
    if view.focused_pane_id() != Some(pane) || !(search.typing || search.announce) {
        return;
    }
    let waiting = !search.found.complete || search.jump.is_some();
    // The rest of the line shows modes and tabs, which take about half of a small terminal.
    let room = view
        .driver_geometry
        .map_or(80, |geometry| usize::from(geometry.cols))
        * 2
        / 5;
    let status = search.describe(current, room);
    // While it is typed, nothing else takes its place.
    let covered = search.typing && view.transient_status.as_ref() != Some(&status);
    if search.status != status || covered || !search.typing && !waiting {
        let ttl = if search.typing || waiting {
            UNTIL_CHANGED
        } else {
            ATTACH_TRANSIENT_STATUS_TTL
        };
        view.set_transient_status(status.clone(), now, ttl);
        search.status = status;
    }
    search.announce = search.typing || waiting;
}

/// Whether some of the history is still to be searched, or will be once output has settled.
#[cfg(test)]
pub(super) fn searching(view: &AttachViewState) -> bool {
    view.search
        .as_ref()
        .is_some_and(|search| search.scan.is_some() || search.lookup.is_some())
}
