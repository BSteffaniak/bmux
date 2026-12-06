//! Differential recovery oracle comparing `bmux_terminal_grid`'s
//! `full_screen_repaint_bytes` keyframe output against `@xterm/headless`.
//!
//! Opt-in locally via `BMUX_XTERM_ORACLE=1` (always enabled in CI once
//! `tools/xterm-oracle/node_modules` is installed via `npm ci`).

use bmux_terminal_grid::{
    GridLimits, GridMode, TerminalGrid, TerminalGridStream, full_screen_repaint_bytes,
};
use serde_json::json;
use std::env;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Vector {
    name: &'static str,
    cols: u16,
    rows: u16,
    initial: &'static [u8],
    tail: &'static [u8],
}

const VECTORS: &[Vector] = &[
    Vector {
        name: "plain_text_and_cursor_tail",
        cols: 20,
        rows: 4,
        initial: b"hello\r\nworld",
        tail: b"! next",
    },
    Vector {
        name: "sgr_colors_and_attrs",
        cols: 30,
        rows: 3,
        initial: b"\x1b[1;31mRED\x1b[0m \x1b[38;5;208mORANGE\x1b[0m \x1b[38;2;10;20;30;48;2;200;210;220mRGB\x1b[0m",
        tail: b"\r\n\x1b[4;7mTAIL\x1b[0m",
    },
    Vector {
        name: "wide_cjk_and_overwrite",
        cols: 12,
        rows: 3,
        initial: "日本語abc\r\n表X".as_bytes(),
        tail: b"\x1b[1;1HZ",
    },
    Vector {
        name: "cursor_position_and_erase",
        cols: 16,
        rows: 4,
        initial: b"0123456789\r\nabcdefghij\x1b[2;5H",
        tail: b"XYZ\x1b[K",
    },
    Vector {
        name: "scroll_and_repaint",
        cols: 10,
        rows: 3,
        initial: b"L1\r\nL2\r\nL3\r\nL4\r\nL5",
        tail: b"-end",
    },
    Vector {
        name: "alternate_screen_active",
        cols: 12,
        rows: 3,
        initial: b"main-line\x1b[?1049h\x1b[HALT-1\r\nALT-2",
        tail: b"!",
    },
    Vector {
        name: "fragmented_sgr_and_utf8",
        cols: 16,
        rows: 3,
        initial: "\x1b[32mgreen \u{65e5}\u{672c}\x1b[0m".as_bytes(),
        tail: b" done",
    },
];

fn build_keyframe(grid: &TerminalGrid) -> Vec<u8> {
    let mut out = Vec::new();
    if grid.mode() == GridMode::Alternate {
        out.extend_from_slice(b"\x1b[?1049h");
    }
    out.extend_from_slice(&full_screen_repaint_bytes(grid));
    let cursor = grid.cursor();
    let row = cursor.row.saturating_add(1);
    let col = cursor.col.saturating_add(1);
    out.extend_from_slice(format!("\x1b[{row};{col}H").as_bytes());
    if !cursor.visible {
        out.extend_from_slice(b"\x1b[?25l");
    }
    out
}

fn oracle_script_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tools")
        .join("xterm-oracle")
        .join("recovery-oracle.mjs")
}

#[test]
fn xterm_headless_recovery_oracle_matches_repaint_keyframe() {
    if !env::var("BMUX_XTERM_ORACLE").is_ok_and(|v| v == "1") {
        return;
    }

    let script = oracle_script_path();
    assert!(
        script.exists(),
        "missing xterm oracle script at {}",
        script.display()
    );

    let mut json_vectors = Vec::with_capacity(VECTORS.len());
    for vector in VECTORS {
        let mut stream = TerminalGridStream::new(
            vector.cols,
            vector.rows,
            GridLimits {
                scrollback_rows: 100,
            },
        )
        .expect("valid dimensions");
        stream.process(vector.initial);
        let keyframe = build_keyframe(stream.grid_mut());

        json_vectors.push(json!({
            "name": vector.name,
            "cols": vector.cols,
            "rows": vector.rows,
            "scrollback": 100,
            "viewportOnly": true,
            "initial": vector.initial,
            "keyframe": keyframe,
            "tail": vector.tail,
        }));
    }

    let payload =
        serde_json::to_vec(&json!({ "vectors": json_vectors })).expect("serialize oracle vectors");

    let mut child = Command::new("node")
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn node for tools/xterm-oracle/recovery-oracle.mjs");

    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(&payload)
        .expect("write oracle payload");

    let output = child.wait_with_output().expect("wait for xterm oracle");
    assert!(
        output.status.success(),
        "xterm recovery oracle failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
