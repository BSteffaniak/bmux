//! Exports to asciicast v3, the format of asciinema 3
//! (<https://docs.asciinema.org/manual/asciicast/v3/>).
//!
//! Output is drawn from the recorded screens rather than copied: a player
//! writes it to a terminal as it is, and recorded queries and modes must not
//! reach that one. It is always whole UTF-8, which recorded chunks are not.

use crate::replay::{Screen, Timeline};
use bmux_attach_pipeline::scene_pipeline::UndecoratedGridPresenter;
use bmux_error::{Context, Result};
use std::io::Write;
use std::path::Path;

/// What the header says besides the size.
pub(crate) struct Header {
    pub(crate) title: Option<String>,
    pub(crate) started_epoch_ms: Option<u64>,
}

/// The file's first line. Some tools know the format by `version` coming first.
#[derive(serde::Serialize)]
struct HeaderLine<'a> {
    version: u8,
    term: Term,
    #[serde(skip_serializing_if = "Option::is_none")]
    timestamp: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
}

#[derive(serde::Serialize)]
struct Term {
    cols: u16,
    rows: u16,
}

/// Write `timeline` to the file `output`, replacing one that exists once the
/// new one is complete.
///
/// # Errors
///
/// * The file cannot be written
/// * A recorded screen cannot be drawn
pub(crate) fn export(timeline: &Timeline, header: &Header, output: &Path) -> Result<()> {
    let parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed creating {}", parent.display()))?;
    let partial = parent.join(format!(
        ".asciicast-{}.partial",
        switchy_uuid::Uuid::new_v4()
    ));
    // Only the user may read what was on the screen.
    let written = crate::platform::create_new(&partial)
        .map_err(bmux_error::Error::from)
        .and_then(|file| {
            let mut writer = std::io::BufWriter::new(file);
            write(timeline, header, &mut writer)?;
            writer.flush()?;
            Ok(())
        })
        .and_then(|()| Ok(std::fs::rename(&partial, output)?));
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written.with_context(|| format!("failed writing {}", output.display()))
}

fn write(timeline: &Timeline, header: &Header, writer: &mut impl Write) -> Result<()> {
    let mut size = timeline.size;
    let mut screen = Screen::new(size)?;
    let mut steps = timeline.steps.iter().peekable();
    // What was there at the start belongs to the header's size, not to a resize.
    let mut first = Vec::new();
    while let Some(step) = steps.next_if(|step| step.ns == 0) {
        for change in &step.changes {
            screen.apply(change)?;
        }
        first.push(step);
    }
    if !first.is_empty() {
        size = screen.size();
    }

    let head = HeaderLine {
        version: 3,
        term: Term {
            cols: size.0,
            rows: size.1,
        },
        timestamp: header.started_epoch_ms.map(|started| started / 1000),
        title: header.title.as_deref(),
    };
    let head = serde_json::to_string(&head)?;
    writeln!(writer, "{head}")?;

    let mut events = Events {
        writer,
        written_ms: 0,
    };
    let mut presenter = UndecoratedGridPresenter::new(size.0, size.1);
    let mut draw = |events: &mut Events<_>, screen: &Screen, ns| -> Result<()> {
        let mut bytes = Vec::new();
        presenter.present(&mut bytes, &screen.picture(screen.size(), None)?)?;
        if bytes.is_empty() {
            return Ok(());
        }
        let text = String::from_utf8(bytes).context("a drawn screen is not UTF-8")?;
        events.write(ns, 'o', &text)
    };
    if !first.is_empty() {
        draw(&mut events, &screen, 0)?;
    }
    for step in steps {
        for change in &step.changes {
            screen.apply(change)?;
        }
        if screen.size() != size {
            size = screen.size();
            events.write(step.ns, 'r', &format!("{}x{}", size.0, size.1))?;
        }
        draw(&mut events, &screen, step.ns)?;
    }
    // The last screen stays until the recording's end.
    events.write(timeline.duration_ns, 'o', RESET)
}

/// Leaves the style, and the cursor's shape, color and visibility, as a terminal
/// has them: a player stops where the file does.
const RESET: &str = "\x1b[0m\x1b[0 q\x1b]112\x1b\\\x1b[?25h";

struct Events<'a, W> {
    writer: &'a mut W,
    /// The time of the last event as its interval, rounded to milliseconds,
    /// told it. The next interval counts from there, so rounding never adds up.
    written_ms: u64,
}

impl<W: Write> Events<'_, W> {
    fn write(&mut self, ns: u64, code: char, data: &str) -> Result<()> {
        let ms = ((ns + 500_000) / 1_000_000).max(self.written_ms);
        let interval = ms - self.written_ms;
        self.written_ms = ms;
        writeln!(
            self.writer,
            "[{}.{:03}, \"{code}\", {}]",
            interval / 1000,
            interval % 1000,
            serde_json::to_string(data)?
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_recording_protocol::{DisplayTrackEnvelope, DisplayTrackEvent};
    use bmux_terminal_grid::{GridLimits, TerminalGridStream, visible_text_lines};
    use serde_json::Value;

    const MS: u64 = 1_000_000;

    fn timeline() -> Timeline {
        let event = |ms: u64, event| DisplayTrackEnvelope {
            // A display track's clock starts anywhere.
            mono_ns: 77 + ms * MS,
            event,
        };
        let bytes = |data: &[u8]| DisplayTrackEvent::FrameBytes {
            data: data.to_vec(),
        };
        Timeline::from_display(
            vec![
                event(0, DisplayTrackEvent::Resize { cols: 12, rows: 3 }),
                event(0, bytes("\x1b[2J\x1b[Hh\u{e9}llo \u{754c}".as_bytes())),
                // Queries and modes, and a character cut in two.
                event(
                    1000,
                    bytes(b"\x1b[c\x1b[6n\x1b]11;?\x07\x1b[?1000h\x1b[?1049h\x1b[H\xe7\x95"),
                ),
                event(1500, bytes(b"\x8c\x1b[31mred\x1b[?25l\x1b[5 q")),
                event(2000, DisplayTrackEvent::Resize { cols: 20, rows: 4 }),
                event(2000, bytes(b"\x1b[2J\x1b[4;1Hlast row, \"quoted\"")),
                event(9001, DisplayTrackEvent::StreamClosed),
            ],
            (80, 24),
        )
    }

    fn lines(grid: &TerminalGridStream) -> Vec<String> {
        visible_text_lines(grid.grid(), 0, grid.grid().height())
            .iter()
            .map(|line| line.trim_end().to_owned())
            .collect()
    }

    /// Reads a file by the published description of the format alone, playing it
    /// on a terminal as a player does.
    #[test]
    fn the_file_is_asciicast_v3_and_plays_the_recorded_screens() {
        let mut file = Vec::new();
        let header = Header {
            title: Some("demo".into()),
            started_epoch_ms: Some(1_700_000_000_999),
        };
        write(&timeline(), &header, &mut file).unwrap();
        let text = String::from_utf8(file).unwrap();
        assert!(text.starts_with("{\"version\":3,"));
        let mut rows = text.lines();
        let head: Value = serde_json::from_str(rows.next().unwrap()).unwrap();
        assert_eq!(
            head,
            serde_json::json!({
                "version": 3, "term": { "cols": 12, "rows": 3 },
                "timestamp": 1_700_000_000, "title": "demo",
            })
        );
        let mut terminal =
            TerminalGridStream::new(12, 3, GridLimits { scrollback_rows: 0 }).unwrap();
        let mut time = 0.0;
        let mut played = Vec::new();
        for row in rows {
            let event: Value = serde_json::from_str(row).unwrap();
            let [interval, code, data] = event.as_array().unwrap().as_slice() else {
                panic!("an event has three elements: {row}");
            };
            let interval = interval.as_f64().unwrap();
            assert!(interval >= 0.0);
            time += interval;
            let data = data.as_str().unwrap();
            match code.as_str().unwrap() {
                "o" => {
                    for forbidden in ["\x1b[c", "\x1b[6n", "]11;?", "?1000h", "?1049h"] {
                        assert!(!data.contains(forbidden), "{data:?}");
                    }
                    terminal.process(data.as_bytes());
                }
                "r" => {
                    let (cols, rows) = data.split_once('x').unwrap();
                    terminal
                        .resize(cols.parse().unwrap(), rows.parse().unwrap())
                        .unwrap();
                }
                other => panic!("unexpected event code {other}"),
            }
            played.push(((time * 1000.0).round(), lines(&terminal)));
        }
        let at = |ms: f64| &played.iter().rev().find(|(time, _)| *time <= ms).unwrap().1;
        assert_eq!(at(0.0)[0], "h\u{e9}llo \u{754c}");
        assert_eq!(at(1500.0)[0], "\u{754c}red");
        assert_eq!(at(2000.0)[3], "last row, \"quoted\"");
        assert_eq!(played.last().unwrap().0, 9001.0);
        assert!(terminal.grid().cursor().visible);
        assert_eq!(terminal.grid().cursor_appearance().shape, 0);
    }

    #[test]
    fn rounded_intervals_do_not_drift() {
        let mut file = Vec::new();
        let mut events = Events {
            writer: &mut file,
            written_ms: 0,
        };
        for index in 1..=1000_u64 {
            events.write(index * 1_400_000, 'o', "x").unwrap();
        }
        let total: f64 = String::from_utf8(file)
            .unwrap()
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).unwrap()[0]
                    .as_f64()
                    .unwrap()
            })
            .sum();
        assert!((total - 1.4).abs() < 1e-6, "{total}");
    }
}
