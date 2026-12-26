//! Head-to-head VT/screen differential oracle comparing `bmux_terminal_grid`
//! against a real, isolated `tmux` server.
//!
//! Every scenario in `tools/oracle-vectors/screen.toml` is printed into a
//! detached tmux pane and fed to a `TerminalGridStream`. The oracle compares
//! the visible text (`capture-pane -p`), wrapped lines joined
//! (`capture-pane -J`), the scrollback of scenarios that ask for it, every cell's text and attributes (`capture-pane -e -N`,
//! decoded by a fresh grid), and the cursor, alternate screen and modes tmux
//! reports through format variables.
//!
//! Synchronisation uses `tmux wait-for` channels the pane signals after each
//! `printf`, and polls tmux's own pane size after a resize. [`HANG_GUARD`]
//! only turns a hang into a failure; it never decides when state is ready.

#![cfg(unix)]

use bmux_terminal_grid::{
    GridLimits, GridSnapshot, MouseProtocolMode, PhysicalRow, Style, TerminalGridStream, row_text,
    visible_text,
};
use bmux_test_support::oracle::{Backend, Scenario, Size, Verdicts, load_scenarios};
use std::fmt::Write as _;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long any single tmux wait may take before the test fails as hung.
const HANG_GUARD: Duration = Duration::from_secs(30);

/// A tmux format variable compared against bmux, with bmux's value for it.
type StateField = (&'static str, fn(&GridSnapshot) -> String);

/// The pane state compared, declared once: the tmux format variable and how
/// bmux's snapshot spells the same thing.
const STATE_FIELDS: &[StateField] = &[
    // tmux puts a cursor with a wrap pending one column past the last.
    ("cursor_x", |s| {
        (s.cursor.col + u16::from(s.pending_wrap)).to_string()
    }),
    ("cursor_y", |s| s.cursor.row.to_string()),
    ("cursor_flag", |s| flag(s.cursor.visible)),
    ("alternate_on", |s| flag(s.mode == "alternate")),
    ("insert_flag", |s| flag(s.terminal_state.insert_mode)),
    ("origin_flag", |s| flag(s.terminal_state.origin_mode)),
    ("wrap_flag", |s| flag(s.autowrap)),
    ("keypad_cursor_flag", |s| {
        flag(s.protocol.application_cursor)
    }),
    ("keypad_flag", |s| flag(s.protocol.application_keypad)),
    ("mouse_standard_flag", |s| {
        flag(s.protocol.mouse_press_release)
    }),
    ("mouse_button_flag", |s| {
        flag(s.protocol.mouse_button_motion)
    }),
    ("mouse_any_flag", |s| {
        flag(s.protocol.mouse_mode() != MouseProtocolMode::None)
    }),
    ("mouse_all_flag", |s| flag(s.protocol.mouse_any_motion)),
    ("mouse_sgr_flag", |s| flag(s.protocol.mouse_sgr)),
    ("mouse_utf8_flag", |s| flag(s.protocol.mouse_utf8)),
    // The scroll margins, whole screen when bmux holds no region. Compared after every
    // scenario, resizes included (fb-22: margins outlived a resize).
    ("scroll_region_upper", |s| {
        s.scroll_region.map_or(0, |region| region.top).to_string()
    }),
    ("scroll_region_lower", |s| {
        s.scroll_region
            .map_or(s.height.saturating_sub(1), |region| region.bottom)
            .to_string()
    }),
];

fn flag(on: bool) -> String {
    if on { "1" } else { "0" }.to_owned()
}

struct TmuxServer {
    socket: String,
}

impl TmuxServer {
    fn start() -> Self {
        let socket = format!("bmux-vt-oracle-{}", std::process::id());
        // Kill a leftover server from a reused pid; failure means none ran.
        let _ = Command::new("tmux")
            .args(["-L", &socket, "kill-server"])
            .output();
        Self { socket }
    }

    fn command(&self) -> Command {
        let mut command = Command::new("tmux");
        command.args(["-f", "/dev/null", "-L", &self.socket]);
        command
    }

    /// Runs a tmux command, failing the test if it fails or hangs.
    fn run(&self, args: &[&str]) -> String {
        let mut command = self.command();
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = guarded(command, &args.join(" "));
        assert!(
            output.status.success(),
            "tmux {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("tmux prints UTF-8")
    }
}

impl Drop for TmuxServer {
    fn drop(&mut self) {
        let _ = self.command().arg("kill-server").output();
    }
}

/// Runs `command` to completion, failing after [`HANG_GUARD`].
fn guarded(mut command: Command, what: &str) -> Output {
    let child = command
        .spawn()
        .unwrap_or_else(|error| panic!("spawn tmux (is it installed?): {error}"));
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(child.wait_with_output());
    });
    receiver
        .recv_timeout(HANG_GUARD)
        .unwrap_or_else(|_| panic!("tmux {what} hung"))
        .unwrap_or_else(|error| panic!("tmux {what}: {error}"))
}

fn printf_octal(bytes: &[u8]) -> String {
    let mut out = String::from("printf '");
    for byte in bytes {
        let _ = write!(out, "\\{byte:03o}");
    }
    out.push('\'');
    out
}

fn trimmed_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut lines: Vec<String> = lines
        .into_iter()
        .map(|line| line.trim_end().to_owned())
        .collect();
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

/// What one side shows, in comparable form.
#[derive(Debug)]
struct Screen {
    text: Vec<String>,
    joined: Vec<String>,
    cells: Vec<Vec<(String, Style)>>,
    state: Vec<String>,
    /// The scrollback and the screen, wrapped lines joined, for scenarios that compare it.
    history: Option<Vec<String>>,
}

fn cells_of(stream: &TerminalGridStream) -> Vec<Vec<(String, Style)>> {
    let grid = stream.grid();
    grid.viewport_rows()
        .iter()
        .map(|row| {
            (0..grid.width())
                .map(|col| {
                    row.cells().get(col).map_or_else(
                        || (" ".to_owned(), Style::default()),
                        |cell| {
                            let text = if cell.text().is_empty() && !cell.is_wide_continuation() {
                                " "
                            } else {
                                cell.text()
                            };
                            (text.to_owned(), grid.palette().get(cell.style()))
                        },
                    )
                })
                .collect()
        })
        .collect()
}

/// The text of `rows`, soft-wrapped rows joined.
fn joined_lines(rows: &[PhysicalRow], width: usize) -> Vec<String> {
    let mut joined = Vec::new();
    let mut line = String::new();
    for row in rows {
        line.push_str(&row_text(row, width));
        if !row.wrapped() {
            joined.push(std::mem::take(&mut line));
        }
    }
    joined.push(line);
    trimmed_lines(joined.iter().map(String::as_str))
}

fn bmux_screen(scenario: &Scenario) -> Screen {
    let mut stream = TerminalGridStream::new(scenario.cols, scenario.rows, GridLimits::default())
        .expect("valid scenario dimensions");
    for chunk in scenario.input_chunks() {
        stream.process(chunk);
    }
    if let Some(size) = scenario.resize {
        stream.resize(size.cols, size.rows).expect("valid resize");
    }
    stream.process(&scenario.tail.0);

    let grid = stream.grid();
    let history = scenario
        .history
        .then(|| joined_lines(&grid.all_main_rows_slow(), grid.width()));
    let snapshot = stream.snapshot(0, grid.height());
    Screen {
        text: trimmed_lines(visible_text(grid, 0, grid.height()).lines()),
        joined: joined_lines(&grid.viewport_rows(), grid.width()),
        history,
        cells: cells_of(&stream),
        state: STATE_FIELDS
            .iter()
            .map(|(_, value)| value(&snapshot))
            .collect(),
    }
}

/// Decodes `capture-pane -e -N` output by replaying each line at its row.
fn decode_styled(size: Size, captured: &str) -> Vec<Vec<(String, Style)>> {
    let mut stream = TerminalGridStream::new(size.cols, size.rows, GridLimits::default())
        .expect("valid capture dimensions");
    for (row, line) in captured.lines().enumerate() {
        stream.process(format!("\x1b[0m\x1b[{};1H{line}", row + 1).as_bytes());
    }
    cells_of(&stream)
}

fn tmux_screen(server: &TmuxServer, scenario: &Scenario) -> Screen {
    let session = scenario.name.as_str();
    let channel = |step: &str| format!("{session}-{step}");
    let pane_script = format!(
        "{}; tmux wait-for -S {}; tmux wait-for {}; {}; tmux wait-for -S {}; exec cat",
        printf_octal(&scenario.input.0),
        channel("input"),
        channel("go"),
        printf_octal(&scenario.tail.0),
        channel("tail"),
    );
    server.run(&[
        "new-session",
        "-d",
        "-s",
        session,
        "-x",
        &scenario.cols.to_string(),
        "-y",
        &scenario.rows.to_string(),
        "sh",
        "-c",
        &pane_script,
    ]);
    server.run(&["wait-for", &channel("input")]);
    let size = scenario.final_size();
    if let Some(size) = scenario.resize {
        server.run(&[
            "resize-window",
            "-t",
            session,
            "-x",
            &size.cols.to_string(),
            "-y",
            &size.rows.to_string(),
        ]);
        let wanted = format!("{} {}", size.cols, size.rows);
        let started = Instant::now();
        while server
            .run(&[
                "display-message",
                "-p",
                "-t",
                session,
                "#{pane_width} #{pane_height}",
            ])
            .trim()
            != wanted
        {
            assert!(
                started.elapsed() < HANG_GUARD,
                "{session}: tmux never reached {wanted}"
            );
        }
    }
    server.run(&["wait-for", "-S", &channel("go")]);
    server.run(&["wait-for", &channel("tail")]);

    let capture = |flags: &[&str]| {
        let mut args = vec!["capture-pane", "-p", "-t", session];
        args.extend_from_slice(flags);
        server.run(&args)
    };
    let text = capture(&[]);
    let joined = capture(&["-J"]);
    let styled = capture(&["-e", "-N"]);
    let history = scenario
        .history
        .then(|| trimmed_lines(capture(&["-J", "-S", "-"]).lines()));
    let format = STATE_FIELDS
        .iter()
        .map(|(name, _)| format!("#{{{name}}}"))
        .collect::<Vec<_>>()
        .join(" ");
    let state = server.run(&["display-message", "-p", "-t", session, &format]);
    server.run(&["kill-session", "-t", session]);

    Screen {
        text: trimmed_lines(text.lines()),
        joined: trimmed_lines(joined.lines()),
        cells: decode_styled(size, &styled),
        history,
        state: state.split_whitespace().map(str::to_owned).collect(),
    }
}

fn describe(bmux: &Screen, tmux: &Screen) -> Option<String> {
    let mut out = String::new();
    if bmux.text != tmux.text {
        let _ = writeln!(out, "text: bmux={:?} tmux={:?}", bmux.text, tmux.text);
    }
    if bmux.joined != tmux.joined {
        let _ = writeln!(
            out,
            "joined lines: bmux={:?} tmux={:?}",
            bmux.joined, tmux.joined
        );
    }
    if bmux.history != tmux.history {
        let _ = writeln!(
            out,
            "history: bmux={:?} tmux={:?}",
            bmux.history, tmux.history
        );
    }
    for (row, (ours, theirs)) in bmux.cells.iter().zip(&tmux.cells).enumerate() {
        if let Some(col) = ours.iter().zip(theirs).position(|(a, b)| a != b) {
            let _ = writeln!(
                out,
                "row {row} col {col}: bmux={:?} tmux={:?}",
                ours[col], theirs[col]
            );
        }
    }
    for (((name, _), ours), theirs) in STATE_FIELDS.iter().zip(&bmux.state).zip(&tmux.state) {
        if ours != theirs {
            let _ = writeln!(out, "{name}: bmux={ours} tmux={theirs}");
        }
    }
    if bmux.state.len() != tmux.state.len() {
        let _ = writeln!(out, "tmux state: {:?}", tmux.state);
    }
    (!out.is_empty()).then_some(out)
}

#[test]
#[ignore = "needs tmux on PATH; run with --run-ignored only"]
fn tmux_vt_differential_oracle_matches_bmux_terminal_grid() {
    let server = TmuxServer::start();
    let mut verdicts = Verdicts::new(Backend::Tmux, &server.run(&["-V"]));
    for scenario in load_scenarios::<Scenario>("screen.toml") {
        let tmux = tmux_screen(&server, &scenario);
        let bmux = bmux_screen(&scenario);
        verdicts.record(
            &scenario.name,
            scenario.expected_divergence(Backend::Tmux),
            describe(&bmux, &tmux),
        );
    }
    verdicts.finish();
}
