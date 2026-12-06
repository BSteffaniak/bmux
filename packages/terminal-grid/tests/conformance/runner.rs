//! Runs cases against `TerminalGridStream`, checking their assertions and the invariants every
//! corpus shares:
//!
//! - Feeding each chunk whole or split at every size in [`FRAGMENT_CHUNK_SIZES`] leaves the
//!   same state (grid snapshot with scrollback, protocol tracker, observed OSC strings) at every
//!   checkpoint: each check (assertion or golden) that follows a change.
//! - At every checkpoint, a stream hydrated from the snapshot snapshots back to it.

use crate::golden;
use crate::model::{
    Assertion, Case, CellExpect, Expect, Glyph, Golden, Region, RowRef, Size, Step,
};
use bmux_terminal_grid::{
    Cell, GridLimits, GridMode, GridSnapshot, PhysicalRow, ProtocolState, SequenceObserver,
    TerminalGrid, TerminalGridStream, TerminalProtocolTracker,
};
use std::path::PathBuf;

/// Chunk sizes every case's output is also fed in.
pub const FRAGMENT_CHUNK_SIZES: &[usize] = &[1, 2, 3, 7, 64];

/// Mismatching cells a row assertion reports before eliding the rest.
const REPORTED_CELL_MISMATCHES: usize = 4;

/// The terminal a case drives: the grid stream, the protocol tracker fed the same output, and
/// the OSC strings the stream reported.
pub struct Terminal {
    pub stream: TerminalGridStream,
    pub tracker: TerminalProtocolTracker,
    /// Each OSC string's parameters, rejoined with `;`.
    pub osc: Vec<Vec<u8>>,
    limits: GridLimits,
}

struct OscLog<'a>(&'a mut Vec<Vec<u8>>);

impl SequenceObserver for OscLog<'_> {
    fn osc(&mut self, _grid: &TerminalGrid, params: &[&[u8]], _bell_terminated: bool) {
        self.0.push(params.join(&b';'));
    }
}

/// Everything the fragmentation invariant compares.
#[derive(Debug, PartialEq)]
struct State {
    snapshot: GridSnapshot,
    tracker_protocol: ProtocolState,
    tracker_alternate_screen: bool,
    tracker_synchronized_update: bool,
    osc: Vec<Vec<u8>>,
}

impl Terminal {
    fn new(size: Size, scrollback: usize) -> Result<Self, String> {
        let limits = GridLimits {
            scrollback_rows: scrollback,
        };
        Ok(Self {
            stream: TerminalGridStream::new(size.cols, size.rows, limits)
                .map_err(|err| format!("terminal {size:?}: {err}"))?,
            tracker: TerminalProtocolTracker::new(),
            osc: Vec::new(),
            limits,
        })
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.stream
            .process_observed(bytes, &mut OscLog(&mut self.osc));
        self.tracker.process(bytes);
    }

    fn resize(&mut self, size: Size) -> Result<(), String> {
        self.stream
            .resize(size.cols, size.rows)
            .map_err(|err| format!("resize to {size:?}: {err}"))
    }

    fn reset(&mut self) -> Result<(), String> {
        let grid = self.stream.grid_mut();
        let size = Size {
            cols: u16::try_from(grid.width()).map_err(|err| err.to_string())?,
            rows: u16::try_from(grid.height()).map_err(|err| err.to_string())?,
        };
        *self = Self::new(size, self.limits.scrollback_rows)?;
        Ok(())
    }

    pub fn grid(&mut self) -> &mut TerminalGrid {
        self.stream.grid_mut()
    }

    /// A snapshot of the whole terminal: screen, scrollback and parser prefix.
    fn snapshot(stream: &mut TerminalGridStream) -> GridSnapshot {
        let grid = stream.grid_mut();
        let rows = grid.main_row_count().max(grid.height());
        stream.snapshot(0, rows)
    }

    /// The fragmentation invariant's view of the terminal, given its [`Self::snapshot`].
    fn state(&self, mut snapshot: GridSnapshot) -> State {
        // Revisions count the chunks that changed something, so they depend on chunking by
        // design; they are change counters, not terminal state.
        snapshot.revision = 0;
        snapshot.content_revision = 0;
        State {
            snapshot,
            tracker_protocol: self.tracker.protocol_state(),
            tracker_alternate_screen: self.tracker.alternate_screen(),
            tracker_synchronized_update: self.tracker.synchronized_update(),
            osc: self.osc.clone(),
        }
    }

    /// Rows of the active screen with, in the main screen, its scrollback above them.
    fn rows_with_history(&mut self) -> (Vec<PhysicalRow>, usize) {
        let grid = self.grid();
        match grid.mode() {
            GridMode::Main => {
                let rows = grid.all_main_rows_slow();
                let history = rows.len() - grid.height();
                (rows, history)
            }
            GridMode::Alternate => (grid.viewport_rows(), 0),
        }
    }

    fn check(&mut self, assertion: &Assertion) -> Result<(), String> {
        match assertion {
            Assertion::Cursor { row, col } => {
                let cursor = self.grid().cursor();
                expect_eq((*row, *col), (cursor.row, cursor.col), "cursor (row, col)")
            }
            Assertion::Text { region, text } => {
                let actual = region_text(self.grid(), *region);
                expect_eq(text.as_str(), actual.as_str(), "text")
            }
            Assertion::Cell { row, col, cell } => {
                let grid = self.grid();
                let palette = grid.palette().clone();
                let rows = grid.viewport_rows();
                let row = rows
                    .get(*row)
                    .ok_or_else(|| format!("no viewport row {row}"))?;
                cell_mismatches(cell, row.cells().get(*col), &palette).map_or(Ok(()), Err)
            }
            Assertion::Pen(style) => {
                let pen = Self::snapshot(&mut self.stream).current_style;
                let mismatches = style.mismatches(pen);
                if mismatches.is_empty() {
                    Ok(())
                } else {
                    Err(mismatches.join("; "))
                }
            }
            Assertion::Continuation { row, continues } => {
                let (rows, history) = self.rows_with_history();
                let above = (history + row)
                    .checked_sub(1)
                    .and_then(|above| rows.get(above));
                let actual = above.is_some_and(PhysicalRow::wrapped);
                expect_eq(*continues, actual, "continues the row above")
            }
            Assertion::EndOfLine { row, col, blank } => {
                let rows = self.grid().viewport_rows();
                let row = rows
                    .get(*row)
                    .ok_or_else(|| format!("no viewport row {row}"))?;
                let actual = row.cells().iter().skip(*col).all(is_blank);
                expect_eq(*blank, actual, "blank to end of row")
            }
            Assertion::Row {
                row,
                cells,
                wrapped,
            } => self.check_row(*row, cells, *wrapped),
        }
    }

    fn check_row(
        &mut self,
        row: RowRef,
        cells: &[CellExpect],
        wrapped: bool,
    ) -> Result<(), String> {
        let (rows, history) = self.rows_with_history();
        let index = match row {
            RowRef::Screen(row) => Some(history + row),
            RowRef::History(up) => history.checked_sub(up),
        };
        // Scrollback the grid has not retained is blank.
        let actual = index
            .and_then(|index| rows.get(index))
            .cloned()
            .unwrap_or_default();
        let palette = self.grid().palette().clone();
        let mut mismatches: Vec<String> = cells
            .iter()
            .enumerate()
            .filter_map(|(col, cell)| {
                cell_mismatches(cell, actual.cells().get(col), &palette)
                    .map(|mismatch| format!("col {col}: {mismatch}"))
            })
            .collect();
        if actual.wrapped() != wrapped {
            mismatches.insert(
                0,
                format!("wrapped: expected {wrapped}, got {}", actual.wrapped()),
            );
        }
        if mismatches.is_empty() {
            return Ok(());
        }
        let total = mismatches.len();
        mismatches.truncate(REPORTED_CELL_MISMATCHES);
        if total > REPORTED_CELL_MISMATCHES {
            mismatches.push(format!("{} more", total - REPORTED_CELL_MISMATCHES));
        }
        Err(mismatches.join("; "))
    }
}

/// A blank cell: a space, since the grid does not tell a written space from an erased cell.
fn is_blank(cell: &Cell) -> bool {
    !cell.is_wide_continuation() && cell.text() == " "
}

fn region_text(grid: &TerminalGrid, region: Region) -> String {
    let width = grid.width();
    let right = region.right.unwrap_or(width).min(width);
    let rows = grid.viewport_rows();
    let mut lines = Vec::new();
    for row in region.top..region.bottom {
        let cells = rows.get(row).map(PhysicalRow::cells).unwrap_or_default();
        let mut line = String::new();
        let mut padding = 0;
        for col in region.left..right {
            match cells.get(col) {
                Some(cell) if cell.is_wide_continuation() => {}
                Some(cell) if !is_blank(cell) => {
                    line.extend(std::iter::repeat_n(' ', padding));
                    padding = 0;
                    line.push_str(cell.text());
                }
                _ => padding += 1,
            }
        }
        lines.push(line);
    }
    lines.join("\n")
}

fn cell_mismatches(
    expected: &CellExpect,
    actual: Option<&Cell>,
    palette: &bmux_terminal_grid::StylePalette,
) -> Option<String> {
    let blank = Cell::blank(bmux_terminal_grid::StyleId::DEFAULT);
    let actual = actual.unwrap_or(&blank);
    let glyph = if actual.is_wide_continuation() {
        Glyph::WideSpacer
    } else {
        Glyph::Text(actual.text().to_owned())
    };
    let mut mismatches = Vec::new();
    if let Some(expected) = &expected.glyph
        && *expected != glyph
    {
        mismatches.push(format!("glyph: expected {expected:?}, got {glyph:?}"));
    }
    if let Some(width) = expected.width
        && width != actual.width()
    {
        mismatches.push(format!("width: expected {width}, got {}", actual.width()));
    }
    mismatches.extend(expected.style.mismatches(palette.get(actual.style())));
    (!mismatches.is_empty()).then(|| mismatches.join(", "))
}

fn expect_eq<T: PartialEq + std::fmt::Debug>(
    expected: T,
    actual: T,
    what: &str,
) -> Result<(), String> {
    if expected == actual {
        Ok(())
    } else {
        Err(format!("{what}: expected {expected:?}, got {actual:?}"))
    }
}

/// The first line where two multi-line texts differ.
fn first_line_difference(expected: &str, actual: &str) -> String {
    let mut expected_lines = expected.lines();
    let mut actual_lines = actual.lines();
    for line in 1.. {
        match (expected_lines.next(), actual_lines.next()) {
            (Some(e), Some(a)) if e == a => {}
            (None, None) => break,
            (e, a) => {
                return format!(
                    "line {line}: expected {:?}, got {:?}",
                    e.unwrap_or("<end>"),
                    a.unwrap_or("<end>")
                );
            }
        }
    }
    "texts differ only in line endings".to_owned()
}

/// What a case's run found.
pub struct CaseRun {
    /// Each assertion's label and result, in order, then each invariant's ([`HYDRATION`],
    /// [`fragmented_label`]).
    pub results: Vec<(String, Result<(), String>)>,
    /// Each golden comparison.
    pub goldens: Vec<GoldenRun>,
}

pub struct GoldenRun {
    pub file: PathBuf,
    /// What the file should hold now.
    pub content: String,
    /// Where the rendering first differs from the file, if it does.
    pub difference: Option<String>,
}

/// Label of the snapshot-hydration invariant's result.
const HYDRATION: &str = "invariant: hydration";

/// Label of the fragmentation invariant's result for one chunk size.
fn fragmented_label(size: usize) -> String {
    format!("invariant: {size}-byte chunks")
}

/// A check step: what `drive` hands its callbacks.
enum Check<'a> {
    Expect(&'a Expect),
    Golden(&'a Golden),
}

impl Check<'_> {
    fn label(&self) -> String {
        match self {
            Self::Expect(expect) => expect.label.clone(),
            Self::Golden(golden) => golden.file.display().to_string(),
        }
    }
}

/// Steps `case` through a terminal, feeding output in `chunk`-byte pieces (whole when `None`),
/// calling `checkpoint` with the checkpoint's index and the check that made it, and `check`
/// for each check.
fn drive(
    case: &Case,
    chunk: Option<usize>,
    mut checkpoint: impl FnMut(&mut Terminal, usize, &Check<'_>),
    mut check: impl FnMut(&mut Terminal, &Check<'_>),
) -> Result<(), String> {
    let mut terminal = Terminal::new(case.size, case.scrollback)?;
    let mut changed = true;
    let mut checkpoints = 0;
    for step in &case.steps {
        let current = match step {
            Step::Feed(bytes) => {
                match chunk {
                    Some(size) => bytes.chunks(size).for_each(|piece| terminal.feed(piece)),
                    None => terminal.feed(bytes),
                }
                changed = true;
                continue;
            }
            Step::Resize(size) => {
                terminal.resize(*size)?;
                changed = true;
                continue;
            }
            Step::Reset => {
                terminal.reset()?;
                changed = true;
                continue;
            }
            Step::Expect(expect) => Check::Expect(expect),
            Step::Golden(golden) => Check::Golden(golden),
        };
        if changed {
            checkpoint(&mut terminal, checkpoints, &current);
            checkpoints += 1;
            changed = false;
        }
        check(&mut terminal, &current);
    }
    Ok(())
}

/// Runs `case`: its checks on whole chunks, then the shared invariants. An `Err` is a case the
/// runner cannot execute, never a failed check.
pub fn run(case: &Case) -> Result<CaseRun, String> {
    let mut states = Vec::new();
    let mut results = Vec::new();
    let mut goldens = Vec::new();
    let mut hydration = Ok(());
    drive(
        case,
        None,
        |terminal, _, at| {
            let snapshot = Terminal::snapshot(&mut terminal.stream);
            if hydration.is_ok() {
                hydration = check_hydration(&snapshot, terminal.limits)
                    .map_err(|failure| format!("{failure} (before {})", at.label()));
            }
            states.push(terminal.state(snapshot));
        },
        |terminal, check| match check {
            Check::Expect(expect) => {
                let result = terminal
                    .check(&expect.assertion)
                    .map_err(|failure| format!("{failure} ({})", expect.context));
                results.push((expect.label.clone(), result));
            }
            Check::Golden(golden) => {
                let rendered = golden::render(terminal);
                goldens.push(GoldenRun {
                    file: golden.file.clone(),
                    content: format!("{}{rendered}", golden.preamble),
                    difference: (golden.expected != rendered)
                        .then(|| first_line_difference(&golden.expected, &rendered)),
                });
            }
        },
    )?;
    let mut labels = std::collections::BTreeSet::new();
    if let Some((label, _)) = results.iter().find(|(label, _)| !labels.insert(label)) {
        return Err(format!("assertion label {label:?} is not unique"));
    }
    results.push((HYDRATION.to_owned(), hydration));

    for &size in FRAGMENT_CHUNK_SIZES {
        let mut diverged = Ok(());
        drive(
            case,
            Some(size),
            |terminal, index, at| {
                if diverged.is_err() {
                    return;
                }
                let snapshot = Terminal::snapshot(&mut terminal.stream);
                let state = terminal.state(snapshot);
                if state != states[index] {
                    diverged = Err(format!(
                        "state differs from whole chunks before {}: {}",
                        at.label(),
                        first_line_difference(
                            &format!("{:#?}", states[index]),
                            &format!("{state:#?}")
                        )
                    ));
                }
            },
            |_, _| {},
        )?;
        results.push((fragmented_label(size), diverged));
    }
    Ok(CaseRun { results, goldens })
}

fn check_hydration(snapshot: &GridSnapshot, limits: GridLimits) -> Result<(), String> {
    let mut hydrated = TerminalGridStream::from_snapshot(snapshot, limits)
        .map_err(|err| format!("hydrating the snapshot failed: {err}"))?;
    let again = Terminal::snapshot(&mut hydrated);
    if again == *snapshot {
        Ok(())
    } else {
        Err(format!(
            "hydrating the snapshot changed it: {}",
            first_line_difference(&format!("{snapshot:#?}"), &format!("{again:#?}"))
        ))
    }
}
