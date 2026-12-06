//! Generic headless PTY conformance runner for `bmux_terminal_grid`.
//!
//! Spawns any external terminal conformance suite (such as an out-of-tree
//! checkout of `esctest2`) inside a real `bmux_pty` pseudo-terminal backed by
//! `TerminalGridStream`, answering standard VT queries (`CPR`, `DSR`, `DA1`,
//! `DA2`, `XTWINOPS`, `DECRQM`) directly from the live grid state.

use bmux_pty::{PtyCommand, PtyEvent, PtySize, PtyWriter};
use bmux_terminal_grid::{
    GridLimits, GridMode, SequenceHeader, SequenceObserver, TerminalGrid, TerminalGridStream,
};
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

struct QueryResponder {
    writer: PtyWriter,
    pending_resize: Option<(u16, u16)>,
}

impl QueryResponder {
    fn send(&self, bytes: &[u8]) {
        let _ = self.writer.write(bytes.to_vec());
    }
}

impl SequenceObserver for QueryResponder {
    fn csi(&mut self, grid: &TerminalGrid, sequence: &SequenceHeader<'_>) {
        let intermediates = sequence.intermediates();
        let action = sequence.action();
        let params: Vec<u16> = sequence
            .values()
            .map(|v| v.iter().copied().collect())
            .unwrap_or_default();
        let first = params.first().copied().unwrap_or(0);

        match (intermediates, action) {
            // DSR / CPR (`CSI 5 n`, `CSI 6 n`)
            (b"", 'n') => match first {
                5 => self.send(b"\x1b[0n"),
                6 => {
                    let cursor = grid.cursor();
                    let reply = format!("\x1b[{};{}R", cursor.row + 1, cursor.col + 1);
                    self.send(reply.as_bytes());
                }
                _ => {}
            },
            // DA1 (`CSI c` / `CSI 0 c`)
            (b"", 'c') if first == 0 => {
                // VT220 + ANSI color
                self.send(b"\x1b[?62;22c");
            }
            // DA2 (`CSI > c` / `CSI > 0 c`)
            (b">", 'c') if first == 0 => {
                self.send(b"\x1b[>1;276;0c");
            }
            // XTWINOPS (`CSI 18 t`, `CSI 14 t`, `CSI 8 ; rows ; cols t`)
            (b"", 't') => match first {
                18 => {
                    let reply = format!("\x1b[8;{};{}t", grid.height(), grid.width());
                    self.send(reply.as_bytes());
                }
                14 => {
                    let reply = format!("\x1b[4;{};{}t", grid.height() * 16, grid.width() * 8);
                    self.send(reply.as_bytes());
                }
                8 => {
                    let rows = params.get(1).copied().unwrap_or(0);
                    let cols = params.get(2).copied().unwrap_or(0);
                    if rows > 0 && cols > 0 {
                        self.pending_resize = Some((cols, rows));
                    }
                }
                _ => {}
            },
            // DECRQM (`CSI ? Ps $ p`)
            (b"?$", 'p') => {
                let p = grid.protocol_state();
                let status = match first {
                    1 => {
                        if p.application_cursor {
                            1
                        } else {
                            2
                        }
                    }
                    7 => 1, // DECAWM (autowrap)
                    25 => {
                        if grid.cursor().visible {
                            1
                        } else {
                            2
                        }
                    }
                    47 | 1047 | 1049 => {
                        if grid.mode() == GridMode::Alternate {
                            1
                        } else {
                            2
                        }
                    }
                    1000 => {
                        if p.mouse_press_release {
                            1
                        } else {
                            2
                        }
                    }
                    1002 => {
                        if p.mouse_button_motion {
                            1
                        } else {
                            2
                        }
                    }
                    1003 => {
                        if p.mouse_any_motion {
                            1
                        } else {
                            2
                        }
                    }
                    1006 => {
                        if p.mouse_sgr {
                            1
                        } else {
                            2
                        }
                    }
                    2004 => {
                        if p.bracketed_paste {
                            1
                        } else {
                            2
                        }
                    }
                    2026 => {
                        if grid.synchronized_update() {
                            1
                        } else {
                            2
                        }
                    }
                    _ => 0, // unrecognized
                };
                let reply = format!("\x1b[?{first};{status}$y");
                self.send(reply.as_bytes());
            }
            _ => {}
        }
    }
}

struct Cli {
    cols: u16,
    rows: u16,
    timeout_secs: u64,
    esctest_log: Option<PathBuf>,
    min_pass: Option<usize>,
    command: Vec<String>,
}

fn parse_cli() -> Result<Cli, String> {
    let mut args = env::args().skip(1);
    let mut cols = 80u16;
    let mut rows = 24u16;
    let mut timeout_secs = 60u64;
    let mut esctest_log = None;
    let mut min_pass = None;
    let mut command = Vec::new();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--cols" => {
                cols = args
                    .next()
                    .ok_or("--cols requires a value")?
                    .parse()
                    .map_err(|_| "invalid --cols")?;
            }
            "--rows" => {
                rows = args
                    .next()
                    .ok_or("--rows requires a value")?
                    .parse()
                    .map_err(|_| "invalid --rows")?;
            }
            "--timeout-secs" => {
                timeout_secs = args
                    .next()
                    .ok_or("--timeout-secs requires a value")?
                    .parse()
                    .map_err(|_| "invalid --timeout-secs")?;
            }
            "--esctest-log" => {
                esctest_log = Some(PathBuf::from(
                    args.next().ok_or("--esctest-log requires a path")?,
                ));
            }
            "--min-pass" => {
                min_pass = Some(
                    args.next()
                        .ok_or("--min-pass requires a number")?
                        .parse()
                        .map_err(|_| "invalid --min-pass")?,
                );
            }
            "--" => {
                command.extend(args);
                break;
            }
            other => {
                command.push(other.to_owned());
                command.extend(args);
                break;
            }
        }
    }

    if command.is_empty() {
        return Err(
            "usage: bmux-pty-conformance [--cols N] [--rows N] [--timeout-secs N] [--esctest-log PATH] [--min-pass N] -- <cmd> [args...]".to_owned(),
        );
    }

    Ok(Cli {
        cols,
        rows,
        timeout_secs,
        esctest_log,
        min_pass,
        command,
    })
}

fn summarize_esctest_log(path: &PathBuf) -> Result<(usize, usize, Vec<String>), String> {
    let content = fs::read_to_string(path)
        .map_err(|e| format!("failed to read esctest log {}: {e}", path.display()))?;
    let mut passed = 0usize;
    let mut failed_names = BTreeSet::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.ends_with("... PASSED")
            || trimmed.contains(" PASSED") && trimmed.starts_with("test_")
        {
            passed += 1;
        } else if let Some(prefix) = trimmed.strip_suffix("... FAILED") {
            failed_names.insert(prefix.trim().to_owned());
        } else if trimmed.starts_with("*** TEST ") && trimmed.contains(" FAILED") {
            failed_names.insert(trimmed.to_owned());
        } else if trimmed.starts_with("Test ") && trimmed.ends_with(" passed") {
            passed += 1;
        }
    }

    // Parse esctest2's final summary line (`*** N tests passed, K known bugs, M TESTS FAILED ***`)
    // as well as individual `Passed.` / `*** TEST ... FAILED:` lines.
    let mut summary_passed = None;
    let mut summary_failed = None;
    for line in content.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(idx) = lower.find(" tests passed")
            && let Some(num) = lower[..idx].split_whitespace().last()
            && let Ok(n) = num.parse::<usize>()
        {
            summary_passed = Some(n);
        }
        if let Some(idx) = lower.find(" tests failed")
            && let Some(num) = lower[..idx].split_whitespace().last()
            && let Ok(n) = num.parse::<usize>()
        {
            summary_failed = Some(n);
        }
    }

    let final_passed = summary_passed.unwrap_or(passed);
    let final_failed = summary_failed.unwrap_or(failed_names.len());
    Ok((
        final_passed,
        final_failed,
        failed_names.into_iter().collect(),
    ))
}

fn main() -> ExitCode {
    let cli = match parse_cli() {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("bmux-pty-conformance: {msg}");
            return ExitCode::from(2);
        }
    };

    let mut cmd = PtyCommand::new(&cli.command[0]);
    cmd = cmd.args(&cli.command[1..]);
    cmd = cmd.env("TERM", "xterm-256color");

    let mut proc = match cmd.spawn(PtySize {
        cols: cli.cols,
        rows: cli.rows,
    }) {
        Ok(p) => p,
        Err(err) => {
            eprintln!(
                "bmux-pty-conformance: failed to spawn {:?}: {err}",
                cli.command
            );
            return ExitCode::FAILURE;
        }
    };

    let writer = match proc.writer() {
        Ok(w) => w,
        Err(err) => {
            eprintln!("bmux-pty-conformance: failed to open PTY writer: {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut stream = TerminalGridStream::new(
        cli.cols,
        cli.rows,
        GridLimits {
            scrollback_rows: 1_000,
        },
    )
    .expect("valid PTY dimensions");
    let mut responder = QueryResponder {
        writer,
        pending_resize: None,
    };

    let deadline = Instant::now() + Duration::from_secs(cli.timeout_secs);
    let mut exit_code = None;

    while Instant::now() < deadline {
        match proc.next_event_timeout(Duration::from_millis(50)) {
            Some(PtyEvent::Output(bytes)) => {
                stream.process_observed(&bytes, &mut responder);
                if let Some((new_cols, new_rows)) = responder.pending_resize.take() {
                    let _ = stream.resize(new_cols, new_rows);
                    let _ = proc.resize(PtySize {
                        cols: new_cols,
                        rows: new_rows,
                    });
                }
            }
            Some(PtyEvent::Stdout(_)) => {}
            Some(PtyEvent::Exited(status)) => {
                exit_code = status.code();
                break;
            }
            None => {}
        }
    }

    if exit_code.is_none() {
        let _ = proc.kill();
        eprintln!(
            "bmux-pty-conformance: command timed out after {}s",
            cli.timeout_secs
        );
        return ExitCode::FAILURE;
    }

    if let Some(log_path) = &cli.esctest_log {
        match summarize_esctest_log(log_path) {
            Ok((passed, failed, failed_names)) => {
                println!(
                    "bmux-pty-conformance: esctest_passed={passed} esctest_failed={failed} exit_code={exit_code:?}"
                );
                if !failed_names.is_empty() {
                    eprintln!(
                        "bmux-pty-conformance: sample failures ({}): {}",
                        failed_names.len(),
                        failed_names
                            .iter()
                            .take(15)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
                if let Some(min_pass) = cli.min_pass
                    && passed < min_pass
                {
                    eprintln!(
                        "bmux-pty-conformance: regression! passed={passed} < min_pass={min_pass}"
                    );
                    return ExitCode::FAILURE;
                }
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                eprintln!("bmux-pty-conformance: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    if exit_code == Some(0) {
        ExitCode::SUCCESS
    } else {
        eprintln!("bmux-pty-conformance: child exited with {exit_code:?}");
        ExitCode::FAILURE
    }
}
