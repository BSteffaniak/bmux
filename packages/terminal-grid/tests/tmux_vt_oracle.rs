//! Head-to-head VT/screen differential oracle comparing `bmux_terminal_grid`
//! against a real isolated `tmux` server.
//!
//! Opt-in locally via `BMUX_TMUX_ORACLE=1` (always enabled in CI on Linux).

#![cfg(unix)]

use bmux_terminal_grid::{GridLimits, GridMode, TerminalGridStream, visible_text};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::Duration;

struct TmuxScenario {
    name: &'static str,
    cols: u16,
    rows: u16,
    /// Shell `printf` format payload fed to the tmux pane PTY, paired with the
    /// exact raw bytes fed to `TerminalGridStream`.
    bytes: &'static [u8],
    resize_after: Option<(u16, u16)>,
    check_cursor: bool,
}

const SCENARIOS: &[TmuxScenario] = &[
    TmuxScenario {
        name: "ascii_wrap",
        cols: 6,
        rows: 3,
        bytes: b"abcdefghij",
        resize_after: None,
        check_cursor: true,
    },
    TmuxScenario {
        name: "cursor_motion_cup_and_save_restore",
        cols: 12,
        rows: 4,
        bytes: b"abc\x1b[3;5HXY\x1b7\x1b[1;1HQ\x1b8Z",
        resize_after: None,
        check_cursor: true,
    },
    TmuxScenario {
        name: "scroll_region_decstbm",
        cols: 8,
        rows: 5,
        bytes: b"\x1b[2;4r\x1b[2;1HA\r\nB\r\nC\r\nD\r\nE",
        resize_after: None,
        check_cursor: true,
    },
    TmuxScenario {
        name: "erase_in_line_and_display",
        cols: 10,
        rows: 3,
        bytes: b"0123456789\r\nABCDEF\x1b[2;4HX\x1b[K",
        resize_after: None,
        check_cursor: true,
    },
    TmuxScenario {
        name: "wide_cjk_and_narrow_overwrite",
        cols: 10,
        rows: 2,
        bytes: "日本語!\x1b[1;1HX".as_bytes(),
        resize_after: None,
        check_cursor: true,
    },
    TmuxScenario {
        name: "alternate_screen_roundtrip",
        cols: 12,
        rows: 3,
        bytes: b"main-1\r\nmain-2\x1b[?1049h\x1b[HALT-ONLY\x1b[?1049l",
        resize_after: None,
        check_cursor: true,
    },
    TmuxScenario {
        name: "alternate_screen_active",
        cols: 12,
        rows: 3,
        bytes: b"hidden\x1b[?1049h\x1b[HALT-A\r\nALT-B",
        resize_after: None,
        check_cursor: true,
    },
    TmuxScenario {
        name: "resize_reflow_widen",
        cols: 5,
        rows: 4,
        bytes: b"PANE1-ABCDE",
        resize_after: Some((12, 4)),
        check_cursor: false,
    },
];

struct TmuxServerGuard {
    socket: String,
}

impl Drop for TmuxServerGuard {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .output();
    }
}

fn octal_escape(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 4);
    for &b in bytes {
        out.push('\\');
        out.push_str(&format!("{b:03o}"));
    }
    out
}

fn normalize_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text.lines().map(|l| l.trim_end().to_owned()).collect();
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

fn run_tmux_scenario(socket: &str, scenario: &TmuxScenario) -> (Vec<String>, usize, usize, bool) {
    let session = format!("s-{}", scenario.name);
    let escaped = octal_escape(scenario.bytes);
    let shell_cmd = format!("printf '{escaped}'; sleep 10");

    let status = Command::new("tmux")
        .args([
            "-f",
            "/dev/null",
            "-L",
            socket,
            "new-session",
            "-d",
            "-s",
            &session,
            "-x",
            &scenario.cols.to_string(),
            "-y",
            &scenario.rows.to_string(),
            "sh",
            "-c",
            &shell_cmd,
        ])
        .status()
        .expect("spawn tmux new-session");
    assert!(
        status.success(),
        "tmux new-session failed for {}",
        scenario.name
    );

    // Wait briefly for printf to flush into tmux's pane screen.
    thread::sleep(Duration::from_millis(80));

    if let Some((new_w, new_h)) = scenario.resize_after {
        let resize_status = Command::new("tmux")
            .args([
                "-L",
                socket,
                "resize-window",
                "-t",
                &session,
                "-x",
                &new_w.to_string(),
                "-y",
                &new_h.to_string(),
            ])
            .status()
            .expect("spawn tmux resize-window");
        assert!(
            resize_status.success(),
            "tmux resize-window failed for {}",
            scenario.name
        );
        thread::sleep(Duration::from_millis(50));
    }

    let capture = Command::new("tmux")
        .args(["-L", socket, "capture-pane", "-p", "-t", &session])
        .output()
        .expect("spawn tmux capture-pane");
    assert!(capture.status.success(), "tmux capture-pane failed");
    let captured_text = String::from_utf8_lossy(&capture.stdout);

    let meta = Command::new("tmux")
        .args([
            "-L",
            socket,
            "display-message",
            "-p",
            "-t",
            &session,
            "#{cursor_x} #{cursor_y} #{alternate_on}",
        ])
        .output()
        .expect("spawn tmux display-message");
    assert!(meta.status.success(), "tmux display-message failed");
    let meta_str = String::from_utf8_lossy(&meta.stdout);
    let parts: Vec<&str> = meta_str.split_whitespace().collect();
    assert_eq!(parts.len(), 3, "unexpected tmux meta output: {meta_str:?}");
    let cx: usize = parts[0].parse().expect("parse cursor_x");
    let cy: usize = parts[1].parse().expect("parse cursor_y");
    let alt = parts[2] == "1";

    let _ = Command::new("tmux")
        .args(["-L", socket, "kill-session", "-t", &session])
        .status();

    (normalize_lines(&captured_text), cx, cy, alt)
}

#[test]
fn tmux_divergence_ledger_is_valid_json() {
    let ledger_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tools")
        .join("tmux-oracle")
        .join("divergences.json");
    let raw = fs::read_to_string(&ledger_path).expect("read tmux divergences.json");
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).expect("parse tmux divergences.json");
    assert_eq!(parsed["version"], 1);
    assert!(
        parsed["divergences"]
            .as_array()
            .is_some_and(|arr| !arr.is_empty()),
        "divergence ledger must list documented divergences"
    );
}

#[test]
fn tmux_vt_differential_oracle_matches_bmux_terminal_grid() {
    if !env::var("BMUX_TMUX_ORACLE").is_ok_and(|v| v == "1") {
        return;
    }

    let socket = format!("bmux-vt-oracle-{}", std::process::id());
    let _guard = TmuxServerGuard {
        socket: socket.clone(),
    };

    for scenario in SCENARIOS {
        let (tmux_lines, tmux_cx, tmux_cy, tmux_alt) = run_tmux_scenario(&socket, scenario);

        let mut stream = TerminalGridStream::new(
            scenario.cols,
            scenario.rows,
            GridLimits {
                scrollback_rows: 100,
            },
        )
        .expect("valid scenario dimensions");
        stream.process(scenario.bytes);
        if let Some((new_w, new_h)) = scenario.resize_after {
            stream.resize(new_w, new_h).expect("valid resize");
        }

        let grid = stream.grid_mut();
        let bmux_lines = normalize_lines(&visible_text(grid, 0, grid.height()));
        let bmux_cursor = grid.cursor();
        let bmux_alt = grid.mode() == GridMode::Alternate;

        assert_eq!(
            bmux_lines, tmux_lines,
            "scenario '{}': visible lines diverged from tmux",
            scenario.name
        );
        assert_eq!(
            bmux_alt, tmux_alt,
            "scenario '{}': alternate_on diverged from tmux",
            scenario.name
        );
        if scenario.check_cursor {
            assert_eq!(
                (bmux_cursor.col, bmux_cursor.row),
                (tmux_cx, tmux_cy),
                "scenario '{}': cursor diverged from tmux",
                scenario.name
            );
        }
    }
}
