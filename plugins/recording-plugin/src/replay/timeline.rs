//! A recording as the changes its screen went through.

use bmux_error::{Context, Result, bail};
use bmux_recording_protocol::{
    DisplayTrackEnvelope, DisplayTrackEvent, RecordingEventEnvelope, RecordingEventKind,
    RecordingPayload,
};
use bmux_terminal_grid::{
    CellRunSnapshot, CursorSnapshot, GridLimits, GridSnapshot, RowSnapshot, Style, StyleId,
    TerminalGridError, TerminalGridStream,
};
use switchy_uuid::Uuid;

type EventEnvelope = RecordingEventEnvelope<bmux_ipc::Event, bmux_ipc::ErrorCode>;

/// Changes this close to a step's first belong to it: a client writes a frame
/// and where its cursor is as separate events.
const STEP_NS: u64 = 1_000_000;

/// What a pane is replayed at when the recording does not say its size.
const DEFAULT_PANE_SIZE: (u16, u16) = (80, 24);

/// The shortest beginning of a pane id that names it: a number past the last pane
/// must not pick one whose id happens to begin with it.
const PANE_PREFIX_MIN: usize = 4;

/// A change of the recorded screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Change {
    Resize { cols: u16, rows: u16 },
    Output(Vec<u8>),
    Cursor { col: u16, row: u16, visible: bool },
}

/// Changes that are shown together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Step {
    /// Recorded time since the recording's start.
    pub(crate) ns: u64,
    pub(crate) changes: Vec<Change>,
}

/// Which pane to show, and at which size, instead of what a client displayed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PaneChoice {
    /// A number counting from one, in the order of the panes' first output, or
    /// a pane id or the beginning of one.
    pub(crate) pane: Option<String>,
    pub(crate) size: Option<(u16, u16)>,
}

/// The screens of a recording over time.
#[derive(Debug, Clone)]
pub(crate) struct Timeline {
    pub(crate) size: (u16, u16),
    pub(crate) steps: Vec<Step>,
    pub(crate) duration_ns: u64,
    /// What is shown when that is not the whole display, such as `pane 1 of 2`.
    pub(crate) source: Option<String>,
}

impl Timeline {
    /// What a client displayed. `size` is the display's before its first resize.
    pub(crate) fn from_display(events: Vec<DisplayTrackEnvelope>, size: (u16, u16)) -> Self {
        let origin = events.iter().map(|event| event.mono_ns).min().unwrap_or(0);
        let end = events.iter().map(|event| event.mono_ns).max().unwrap_or(0);
        let changes = events.into_iter().filter_map(|event| {
            let change = match event.event {
                DisplayTrackEvent::Resize { cols, rows } => Change::Resize { cols, rows },
                DisplayTrackEvent::FrameBytes { data } => Change::Output(data),
                DisplayTrackEvent::CursorSnapshot { x, y, visible, .. } => Change::Cursor {
                    col: x,
                    row: y,
                    visible,
                },
                DisplayTrackEvent::StreamOpened { .. }
                | DisplayTrackEvent::Activity { .. }
                | DisplayTrackEvent::ImageUpdate { .. }
                | DisplayTrackEvent::StreamClosed => return None,
            };
            Some((event.mono_ns - origin, change))
        });
        Self {
            size,
            steps: steps(changes),
            duration_ns: end - origin,
            source: None,
        }
    }

    /// One pane's output: the chosen pane's, or that of the pane with the most.
    pub(crate) fn from_pane(events: &[EventEnvelope], choice: &PaneChoice) -> Result<Self> {
        let panes = pane_outputs(events);
        let index = choose_pane(&panes, choice.pane.as_deref())?;
        let size = choice.size.unwrap_or(DEFAULT_PANE_SIZE);
        let origin = events.iter().map(|event| event.mono_ns).min().unwrap_or(0);
        let end = events.iter().map(|event| event.mono_ns).max().unwrap_or(0);
        let assumed = if choice.size.is_none() {
            format!(", {}x{} assumed", size.0, size.1)
        } else {
            String::new()
        };
        Ok(Self {
            size,
            steps: steps(
                panes[index]
                    .output
                    .iter()
                    .map(|(ns, data)| (ns - origin, Change::Output(data.to_vec()))),
            ),
            duration_ns: end - origin,
            source: Some(format!("pane {} of {}{assumed}", index + 1, panes.len())),
        })
    }

    /// Whether anything was drawn.
    pub(crate) fn has_output(&self) -> bool {
        self.steps.iter().any(|step| {
            step.changes
                .iter()
                .any(|change| matches!(change, Change::Output(_)))
        })
    }

    /// When step `index` happened, or the recording's end past the last.
    pub(crate) fn time_of(&self, index: usize) -> u64 {
        self.steps
            .get(index)
            .map_or(self.duration_ns, |step| step.ns)
    }
}

fn steps(changes: impl Iterator<Item = (u64, Change)>) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    for (ns, change) in changes {
        match steps.last_mut() {
            Some(step) if ns.saturating_sub(step.ns) < STEP_NS => step.changes.push(change),
            _ => steps.push(Step {
                ns,
                changes: vec![change],
            }),
        }
    }
    steps
}

/// What one pane wrote, with the times it was recorded at.
pub(super) struct PaneOutput<'a> {
    pub(super) id: Uuid,
    pub(super) output: Vec<(u64, &'a [u8])>,
}

/// Every pane's output, in the order of the panes' first.
pub(super) fn pane_outputs(events: &[EventEnvelope]) -> Vec<PaneOutput<'_>> {
    let mut panes: Vec<PaneOutput<'_>> = Vec::new();
    for event in events {
        let (RecordingEventKind::PaneOutputRaw, RecordingPayload::Bytes { data }) =
            (event.kind, &event.payload)
        else {
            continue;
        };
        if data.is_empty() {
            continue;
        }
        let id = event.pane_id.unwrap_or_default();
        let output = (event.mono_ns, data.as_slice());
        match panes.iter_mut().find(|pane| pane.id == id) {
            Some(pane) => pane.output.push(output),
            None => panes.push(PaneOutput {
                id,
                output: vec![output],
            }),
        }
    }
    panes
}

fn choose_pane(panes: &[PaneOutput<'_>], wanted: Option<&str>) -> Result<usize> {
    if panes.is_empty() {
        bail!("the recording holds neither a display track nor pane output");
    }
    let Some(wanted) = wanted else {
        let written = |pane: &PaneOutput<'_>| {
            pane.output
                .iter()
                .map(|(_, data)| data.len())
                .sum::<usize>()
        };
        // The first of equals.
        return Ok((0..panes.len())
            .rev()
            .max_by_key(|index| written(&panes[*index]))
            .unwrap_or(0));
    };
    if let Ok(number) = wanted.parse::<usize>()
        && (1..=panes.len()).contains(&number)
    {
        return Ok(number - 1);
    }
    let prefix = wanted.to_ascii_lowercase();
    let mut matches = (0..panes.len()).filter(|index| {
        prefix.len() >= PANE_PREFIX_MIN && panes[*index].id.to_string().starts_with(&prefix)
    });
    if let (Some(index), None) = (matches.next(), matches.next()) {
        return Ok(index);
    }
    let known = panes
        .iter()
        .enumerate()
        .map(|(index, pane)| format!("{} ({})", index + 1, pane.id))
        .collect::<Vec<_>>()
        .join(", ");
    bail!("no single pane matches '{wanted}'; the recording has {known}")
}

/// The recorded screen after some of a timeline's steps.
pub(crate) struct Screen {
    stream: TerminalGridStream,
    /// Where the client last said its cursor was; without that, the grid's.
    cursor: Option<CursorSnapshot>,
}

impl Screen {
    pub(crate) fn new((cols, rows): (u16, u16)) -> Result<Self> {
        Ok(Self {
            stream: TerminalGridStream::new(
                cols.max(1),
                rows.max(1),
                GridLimits { scrollback_rows: 0 },
            )
            .map_err(|error| grid_error(&error))?,
            cursor: None,
        })
    }

    pub(crate) fn apply(&mut self, change: &Change) -> Result<()> {
        match change {
            Change::Resize { cols, rows } => self
                .stream
                .resize((*cols).max(1), (*rows).max(1))
                .map_err(|error| grid_error(&error))?,
            Change::Output(data) => self.stream.process(data),
            Change::Cursor { col, row, visible } => {
                self.cursor = Some(CursorSnapshot {
                    row: *row,
                    col: *col,
                    visible: *visible,
                });
            }
        }
        Ok(())
    }

    pub(crate) fn size(&self) -> (u16, u16) {
        let grid = self.stream.grid();
        (
            u16::try_from(grid.width()).unwrap_or(u16::MAX),
            u16::try_from(grid.height()).unwrap_or(u16::MAX),
        )
    }

    /// The screen on a terminal of this size: its upper left part where it does
    /// not fit. `line` covers the last row.
    ///
    /// Holds cells and the cursor only, none of the recorded modes.
    pub(crate) fn picture(
        &self,
        (cols, rows): (u16, u16),
        line: Option<&str>,
    ) -> Result<GridSnapshot> {
        let (cols, rows) = (cols.max(1), rows.max(1));
        let grid = self.stream.grid();
        let mut status = TerminalGridStream::new(cols, rows, GridLimits { scrollback_rows: 0 })
            .map_err(|error| grid_error(&error))?;
        if let Some(line) = line {
            // Without wrapping, a line too long for the row stays in it.
            status.process(format!("\x1b[?7l\x1b[{rows};1H{line}\x1b[K\x1b[?7h").as_bytes());
        }
        let mut picture = status.snapshot(0, usize::from(rows));
        let status_row = usize::from(rows) - 1;
        let status_style = StyleId(u32::try_from(grid.palette().styles().len())?);
        picture.styles = grid.palette().styles().to_vec();
        picture.styles.push(Style {
            inverse: true,
            ..Style::default()
        });
        picture.links = grid.palette().links().cloned().collect();
        for (index, row) in picture.rows.iter_mut().enumerate() {
            if line.is_some() && index == status_row {
                for run in &mut row.runs {
                    run.style = status_style;
                }
                continue;
            }
            *row = RowSnapshot {
                wrapped: false,
                runs: grid
                    .viewport_row_ref(index)
                    .map_or_default(|row| runs(row.cells(), usize::from(cols))),
            };
        }
        let cursor = self.cursor.unwrap_or_else(|| {
            let cursor = grid.cursor();
            CursorSnapshot {
                row: u16::try_from(cursor.row).unwrap_or(u16::MAX),
                col: u16::try_from(cursor.col).unwrap_or(u16::MAX),
                visible: cursor.visible,
            }
        });
        let shown = cursor.col < cols
            && cursor.row < rows
            && !(line.is_some() && usize::from(cursor.row) == status_row);
        picture.cursor = CursorSnapshot {
            row: cursor.row.min(rows - 1),
            col: cursor.col.min(cols - 1),
            visible: cursor.visible && shown,
        };
        picture.cursor_appearance = grid.cursor_appearance();
        picture.autowrap = true;
        picture.pending_wrap = false;
        Ok(picture)
    }
}

/// The cells that lie within `cols` columns.
fn runs(cells: &[bmux_terminal_grid::Cell], cols: usize) -> Vec<CellRunSnapshot> {
    let mut runs: Vec<CellRunSnapshot> = Vec::new();
    // Where a run can go on: past ASCII, which joins with nothing.
    let mut open_until = None;
    for (col, cell) in cells.iter().enumerate().take(cols) {
        if cell.is_wide_continuation()
            || cell.is_discardable_blank()
            || cell.text().is_empty()
            || col + usize::from(cell.width()) > cols
        {
            continue;
        }
        let ascii = cell.text().is_ascii();
        match runs.last_mut() {
            Some(run) if ascii && open_until == Some(col) && run.style == cell.style() => {
                run.text.push_str(cell.text());
            }
            _ => runs.push(CellRunSnapshot {
                start_col: u16::try_from(col).unwrap_or(u16::MAX),
                text: cell.text().to_owned(),
                style: cell.style(),
            }),
        }
        open_until = ascii.then_some(col + 1);
    }
    runs
}

fn grid_error(error: &TerminalGridError) -> bmux_error::Error {
    bmux_error::err!("replay screen: {error:?}")
}

/// `COLSxROWS`.
pub(super) fn parse_size(value: &str) -> Result<(u16, u16)> {
    let (cols, rows) = value
        .split_once('x')
        .with_context(|| format!("invalid size '{value}'; use COLSxROWS"))?;
    match (cols.parse(), rows.parse()) {
        (Ok(cols @ 1..=1000), Ok(rows @ 1..=1000)) => Ok((cols, rows)),
        _ => bail!("invalid size '{value}'; use COLSxROWS, each from 1 to 1000"),
    }
}

impl PaneChoice {
    pub(crate) fn parse(pane: Option<String>, size: Option<&str>) -> Result<Self> {
        Ok(Self {
            pane,
            size: size.map(parse_size).transpose()?,
        })
    }

    /// Whether a pane was asked for, rather than what a client displayed.
    pub(crate) const fn is_explicit(&self) -> bool {
        self.pane.is_some() || self.size.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drawn(screen: &Screen, size: (u16, u16), line: Option<&str>) -> (Vec<String>, GridSnapshot) {
        let picture = screen.picture(size, line).unwrap();
        // What a terminal shows of it.
        let shown =
            TerminalGridStream::from_snapshot(&picture, GridLimits { scrollback_rows: 0 }).unwrap();
        let lines = bmux_terminal_grid::visible_text_lines(shown.grid(), 0, usize::from(size.1))
            .iter()
            .map(|line| line.trim_end().to_owned())
            .collect();
        (lines, picture)
    }

    #[test]
    fn a_smaller_terminal_shows_the_upper_left_part() {
        let mut screen = Screen::new((8, 3)).unwrap();
        let output = "ab\u{754c}\u{754c}e\u{301}f\r\n\x1b[41m12345678\x1b[m\r\nlast";
        screen
            .apply(&Change::Output(output.as_bytes().to_vec()))
            .unwrap();
        let (lines, picture) = drawn(&screen, (5, 3), None);
        // The second wide character would be cut in half.
        assert_eq!(lines, ["ab\u{754c}", "12345", "last"]);
        assert!(picture.cursor.visible);
        let (lines, picture) = drawn(&screen, (5, 2), Some("a long position line"));
        assert_eq!(lines[0], "ab\u{754c}");
        assert!(lines[1].starts_with("a lo"), "{lines:?}");
        assert!(!picture.cursor.visible);
        let (lines, _) = drawn(&screen, (12, 4), Some("line"));
        assert_eq!(
            lines,
            ["ab\u{754c}\u{754c}e\u{301}f", "12345678", "last", "line"]
        );
        for size in [(0, 0), (1, 1), (2, 1)] {
            screen.picture(size, Some("line")).unwrap();
        }
    }

    #[test]
    fn recorded_modes_are_not_in_the_picture() {
        let mut screen = Screen::new((8, 3)).unwrap();
        screen
            .apply(&Change::Output(
                b"\x1b[?1049h\x1b[?1000h\x1b[?2004h\x1b[?1h\x1b[>1u\x1b]11;#ff0000\x07x".to_vec(),
            ))
            .unwrap();
        let picture = screen.picture((8, 3), None).unwrap();
        assert_eq!(
            picture.protocol,
            bmux_terminal_grid::ProtocolState::default()
        );
        assert!(picture.keyboard_modes.is_empty());
        assert_eq!(picture.mode, "main");
        assert_eq!(
            picture.program_colors,
            bmux_terminal_grid::ProgramColors::default()
        );
    }
}
