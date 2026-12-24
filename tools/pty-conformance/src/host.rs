//! Runs a command on a pseudo-terminal as a bmux pane does: its output goes through a
//! `TerminalGridStream`, and its queries are answered by bmux's `TerminalProtocolEngine` from
//! the grid as of each query, as the pane runtime's reader does
//! (`plugins/pane-runtime-plugin/src/runtime.rs`).
//!
//! The one thing answered here instead is the window: bmux has no XTWINOPS implementation (a
//! pane's size belongs to its layout), but suites size and measure their window with it, so
//! this host lets `CSI 8 ; rows ; cols t` resize the terminal and answers `CSI 18 t` with its
//! size, as xterm does. Nothing else of XTWINOPS is answered.

use std::time::{Duration, Instant};

use bmux_pty::{PtyCommand, PtyEvent, PtyExit, PtySize};
use bmux_terminal_grid::{
    GridLimits, SequenceHeader, SequenceObserver, TerminalGrid, TerminalGridStream,
};
use bmux_terminal_protocol::{TerminalProtocolEngine, protocol_profile_for_term};

/// Scrollback the grid keeps: suites check the screen, not history.
const SCROLLBACK_ROWS: usize = 1_000;
/// The final byte of XTWINOPS (`CSI Ps ; Ps ; Ps t`).
const XTWINOPS: u8 = b't';
/// `CSI 8 ; rows ; cols t`: resize the text area.
const WINOP_RESIZE_CHARS: u16 = 8;
/// `CSI 18 t`: report the text area's size, as `CSI 8 ; rows ; cols t`.
const WINOP_REPORT_TEXT_AREA_CHARS: u16 = 18;

/// Run `command` with `TERM=term` on a terminal of `size` until it exits; `timeout` guards
/// against a hang.
pub fn run(
    command: &[String],
    term: &str,
    size: PtySize,
    timeout: Duration,
) -> Result<PtyExit, String> {
    let (program, args) = command.split_first().ok_or("empty command")?;
    let mut process = PtyCommand::new(program)
        .args(args)
        .env("TERM", term)
        .spawn(size)
        .map_err(|err| format!("spawn {command:?}: {err}"))?;
    let writer = process
        .writer()
        .map_err(|err| format!("open terminal input: {err}"))?;
    let mut stream = TerminalGridStream::new(
        size.cols,
        size.rows,
        GridLimits {
            scrollback_rows: SCROLLBACK_ROWS,
        },
    )
    .map_err(|err| format!("grid of {size:?}: {err:?}"))?;
    let mut pane = Pane {
        engine: TerminalProtocolEngine::new(protocol_profile_for_term(term)),
        replies: Vec::new(),
        resize: None,
    };
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match process.next_event_timeout(remaining) {
            Some(PtyEvent::Output(bytes)) => {
                // A resize applies where it appears: the output is parsed in pieces ending at
                // each byte that can end one, and the terminal resized between pieces.
                for piece in bytes.split_inclusive(|&byte| byte == XTWINOPS) {
                    stream.process_observed(piece, &mut pane);
                    if let Some(size) = pane.resize.take() {
                        stream
                            .resize(size.cols, size.rows)
                            .map_err(|err| format!("resize grid to {size:?}: {err:?}"))?;
                        process
                            .resize(size)
                            .map_err(|err| format!("resize terminal to {size:?}: {err}"))?;
                    }
                    if !pane.replies.is_empty() {
                        writer
                            .write(std::mem::take(&mut pane.replies))
                            .map_err(|err| format!("write replies: {err}"))?;
                    }
                }
            }
            Some(PtyEvent::Stdout(_)) => {}
            Some(PtyEvent::Exited(exit)) => return Ok(exit),
            None => {
                let _ = process.kill();
                return Err(format!("{command:?} did not finish within {timeout:?}"));
            }
        }
    }
}

/// What a pane's reader does with each sequence, plus the window operations.
struct Pane {
    engine: TerminalProtocolEngine,
    replies: Vec<u8>,
    resize: Option<PtySize>,
}

impl Pane {
    fn window_operation(&mut self, grid: &TerminalGrid, values: &[u16]) {
        match *values {
            [WINOP_REPORT_TEXT_AREA_CHARS] => self.replies.extend_from_slice(
                format!(
                    "\x1b[{WINOP_RESIZE_CHARS};{};{}t",
                    grid.height(),
                    grid.width()
                )
                .as_bytes(),
            ),
            // As in xterm, an omitted or zero dimension keeps the current one.
            [WINOP_RESIZE_CHARS, rows, cols] => {
                let keep = |value: u16, current: usize| {
                    if value == 0 {
                        u16::try_from(current).unwrap_or(u16::MAX)
                    } else {
                        value
                    }
                };
                self.resize = Some(PtySize {
                    rows: keep(rows, grid.height()),
                    cols: keep(cols, grid.width()),
                });
            }
            _ => {}
        }
    }
}

impl SequenceObserver for Pane {
    fn csi(&mut self, grid: &TerminalGrid, sequence: &SequenceHeader<'_>) {
        let action = sequence.action();
        let window = sequence.intermediates().is_empty() && action == char::from(XTWINOPS);
        if !window && !TerminalProtocolEngine::may_answer_csi(action) {
            return;
        }
        let Some(values) = sequence.values() else {
            return;
        };
        if window {
            self.window_operation(grid, &values);
            return;
        }
        let cursor = grid.cursor();
        self.engine.answer_csi(
            &values,
            sequence.intermediates(),
            action,
            (
                u16::try_from(cursor.row).unwrap_or(u16::MAX),
                u16::try_from(cursor.col).unwrap_or(u16::MAX),
            ),
            grid.protocol_state().bracketed_paste,
            grid.synchronized_update(),
            grid.keyboard_flags(),
            &mut self.replies,
        );
    }

    fn osc(&mut self, _grid: &TerminalGrid, params: &[&[u8]], _bell_terminated: bool) {
        self.engine.answer_osc(params, &mut self.replies);
    }

    fn wants_dcs(&mut self, introducer: &SequenceHeader<'_>) -> bool {
        introducer.values().is_some_and(|values| {
            TerminalProtocolEngine::wants_dcs(
                &values,
                introducer.intermediates(),
                introducer.action(),
            )
        })
    }

    fn dcs(&mut self, grid: &TerminalGrid, intermediates: &[u8], _action: char, data: &[u8]) {
        self.engine.answer_dcs(
            intermediates,
            data,
            grid.cursor_appearance().shape,
            &mut self.replies,
        );
    }
}
