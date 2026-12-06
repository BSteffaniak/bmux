//! Differential recovery oracle comparing `bmux_terminal_grid` keyframes,
//! scrollback + soft-wrap + DEC mode reconstruction, and `GridSnapshot`
//! hydration against `@xterm/headless`.
//!
//! Opt-in locally via `BMUX_XTERM_ORACLE=1` (always enabled in CI).

use bmux_terminal_grid::{
    Color, GridLimits, GridMode, MouseProtocolEncoding, MouseProtocolMode, PhysicalRow, Style,
    TerminalGrid, TerminalGridStream, full_screen_repaint_bytes,
};
use serde_json::json;
use std::env;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Vector {
    name: &'static str,
    cols: u16,
    rows: u16,
    initial: &'static [u8],
    tail: &'static [u8],
    viewport_only: bool,
    check_modes: bool,
    chunk_size: Option<usize>,
}

const VECTORS: &[Vector] = &[
    Vector {
        name: "plain_text_and_cursor_tail",
        cols: 20,
        rows: 4,
        initial: b"hello\r\nworld",
        tail: b"! next",
        viewport_only: true,
        check_modes: true,
        chunk_size: None,
    },
    Vector {
        name: "sgr_colors_and_attrs",
        cols: 30,
        rows: 3,
        initial: b"\x1b[1;31mRED\x1b[0m \x1b[38;5;208mORANGE\x1b[0m \x1b[38;2;10;20;30;48;2;200;210;220mRGB\x1b[0m",
        tail: b"\r\n\x1b[4;7mTAIL\x1b[0m",
        viewport_only: true,
        check_modes: true,
        chunk_size: None,
    },
    Vector {
        name: "wide_cjk_and_overwrite",
        cols: 12,
        rows: 3,
        initial: "日本語abc\r\n表X".as_bytes(),
        tail: b"\x1b[1;1HZ",
        viewport_only: true,
        check_modes: true,
        chunk_size: None,
    },
    Vector {
        name: "cursor_position_and_erase",
        cols: 16,
        rows: 4,
        initial: b"0123456789\r\nabcdefghij\x1b[2;5H",
        tail: b"XYZ\x1b[K",
        viewport_only: true,
        check_modes: true,
        chunk_size: None,
    },
    Vector {
        name: "scroll_and_repaint",
        cols: 10,
        rows: 3,
        initial: b"L1\r\nL2\r\nL3\r\nL4\r\nL5",
        tail: b"-end",
        viewport_only: true,
        check_modes: true,
        chunk_size: None,
    },
    Vector {
        name: "alternate_screen_active",
        cols: 12,
        rows: 3,
        initial: b"main-line\x1b[?1049h\x1b[HALT-1\r\nALT-2",
        tail: b"!",
        viewport_only: true,
        check_modes: true,
        chunk_size: None,
    },
    Vector {
        name: "fragmented_1byte_sgr_and_utf8",
        cols: 16,
        rows: 3,
        initial: "\x1b[32mgreen \u{65e5}\u{672c}\x1b[0m".as_bytes(),
        tail: b" done",
        viewport_only: true,
        check_modes: true,
        chunk_size: Some(1),
    },
    Vector {
        name: "dec_interactive_modes_mouse_paste_app_keys",
        cols: 16,
        rows: 3,
        initial: b"\x1b[?1002;1006;2004;1h\x1b=ready",
        tail: b"!",
        viewport_only: true,
        check_modes: true,
        chunk_size: None,
    },
    Vector {
        name: "dec_modes_mouse_any_motion_and_reset",
        cols: 16,
        rows: 3,
        initial: b"\x1b[?1003;2004hhi\x1b[?2004l",
        tail: b" ok",
        viewport_only: true,
        check_modes: true,
        chunk_size: None,
    },
    Vector {
        name: "full_scrollback_and_soft_wrap_preservation",
        cols: 6,
        rows: 3,
        initial: b"line1\r\nabcdefghij\r\nline3\r\nline4\r\nlast",
        tail: b"!",
        viewport_only: false,
        check_modes: true,
        chunk_size: Some(3),
    },
    Vector {
        name: "full_scrollback_styled_history_and_viewport",
        cols: 10,
        rows: 2,
        initial: b"\x1b[31mHIST1\x1b[0m\r\n\x1b[1;34mHIST2\x1b[0m\r\nVIS1\r\nVIS2",
        tail: b"+",
        viewport_only: false,
        check_modes: true,
        chunk_size: None,
    },
];

fn append_sgr(out: &mut Vec<u8>, style: Style) {
    let mut seq = String::from("\x1b[0");
    if style.bold {
        seq.push_str(";1");
    }
    if style.dim {
        seq.push_str(";2");
    }
    if style.italic {
        seq.push_str(";3");
    }
    if style.underline {
        seq.push_str(";4");
    }
    if style.inverse {
        seq.push_str(";7");
    }
    if style.hidden {
        seq.push_str(";8");
    }
    if style.strike {
        seq.push_str(";9");
    }
    if let Some(fg) = style.fg {
        match fg {
            Color::Indexed(index) => {
                let _ = write!(seq, ";38;5;{index}");
            }
            Color::Rgb { r, g, b } => {
                let _ = write!(seq, ";38;2;{r};{g};{b}");
            }
        }
    }
    if let Some(bg) = style.bg {
        match bg {
            Color::Indexed(index) => {
                let _ = write!(seq, ";48;5;{index}");
            }
            Color::Rgb { r, g, b } => {
                let _ = write!(seq, ";48;2;{r};{g};{b}");
            }
        }
    }
    seq.push('m');
    out.extend_from_slice(seq.as_bytes());
}

fn append_dec_modes(out: &mut Vec<u8>, grid: &TerminalGrid) {
    let p = grid.protocol_state();
    if p.application_cursor {
        out.extend_from_slice(b"\x1b[?1h");
    }
    if p.application_keypad {
        out.extend_from_slice(b"\x1b=");
    }
    if p.bracketed_paste {
        out.extend_from_slice(b"\x1b[?2004h");
    }
    match p.mouse_mode() {
        MouseProtocolMode::None => {}
        MouseProtocolMode::Press => out.extend_from_slice(b"\x1b[?9h"),
        MouseProtocolMode::PressRelease => out.extend_from_slice(b"\x1b[?1000h"),
        MouseProtocolMode::ButtonMotion => out.extend_from_slice(b"\x1b[?1002h"),
        MouseProtocolMode::AnyMotion => out.extend_from_slice(b"\x1b[?1003h"),
    }
    match p.mouse_encoding() {
        MouseProtocolEncoding::Default => {}
        MouseProtocolEncoding::Utf8 => out.extend_from_slice(b"\x1b[?1005h"),
        MouseProtocolEncoding::Sgr => out.extend_from_slice(b"\x1b[?1006h"),
    }
    if p.mouse_urxvt {
        out.extend_from_slice(b"\x1b[?1015h");
    }
}

fn emit_row_cells(out: &mut Vec<u8>, row: &PhysicalRow, grid: &TerminalGrid, pad_to_width: bool) {
    let palette = grid.palette();
    let width = grid.width();
    let cells = row.cells();
    let last_non_blank = cells
        .iter()
        .rposition(|c| !c.is_discardable_blank())
        .map_or(0, |idx| idx + 1);
    let limit = if pad_to_width { width } else { last_non_blank };
    let mut current_style = Style::default();
    for col in 0..limit {
        let cell = cells.get(col);
        if cell.is_some_and(bmux_terminal_grid::Cell::is_wide_continuation) {
            continue;
        }
        let style = cell.map_or_else(Style::default, |c| palette.get(c.style()));
        if style != current_style {
            append_sgr(out, style);
            current_style = style;
        }
        match cell {
            Some(c) if !c.text().is_empty() => out.extend_from_slice(c.text().as_bytes()),
            _ => out.push(b' '),
        }
    }
    if current_style != Style::default() {
        out.extend_from_slice(b"\x1b[0m");
    }
}

fn build_viewport_keyframe(grid: &TerminalGrid) -> Vec<u8> {
    let mut out = Vec::new();
    if grid.mode() == GridMode::Alternate {
        out.extend_from_slice(b"\x1b[?1049h");
    }
    out.extend_from_slice(&full_screen_repaint_bytes(grid));
    append_dec_modes(&mut out, grid);
    let cursor = grid.cursor();
    let row = cursor.row.saturating_add(1);
    let col = cursor.col.saturating_add(1);
    out.extend_from_slice(format!("\x1b[{row};{col}H").as_bytes());
    if !cursor.visible {
        out.extend_from_slice(b"\x1b[?25l");
    }
    out
}

fn build_full_scrollback_keyframe(grid: &TerminalGrid) -> Vec<u8> {
    let mut out = Vec::new();
    let all_main = grid.all_main_rows_slow();
    let height = grid.height();
    let history_count = all_main.len().saturating_sub(height);

    // Emit scrollback + visible rows preserving soft-wrap continuity.
    let mut last_emitted_row = all_main.len();
    while last_emitted_row > history_count {
        let row = &all_main[last_emitted_row - 1];
        if row.cells().iter().any(|c| !c.is_discardable_blank()) || row.wrapped() {
            break;
        }
        last_emitted_row -= 1;
    }

    for (idx, row) in all_main[..last_emitted_row].iter().enumerate() {
        let is_wrapped = row.wrapped();
        emit_row_cells(&mut out, row, grid, is_wrapped);
        if idx + 1 < last_emitted_row && !is_wrapped {
            out.extend_from_slice(b"\r\n");
        }
    }

    append_dec_modes(&mut out, grid);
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
fn xterm_headless_recovery_oracle_matches_repaint_scrollback_and_snapshot_hydration() {
    if !env::var("BMUX_XTERM_ORACLE").is_ok_and(|v| v == "1") {
        return;
    }

    let script = oracle_script_path();
    assert!(
        script.exists(),
        "missing xterm oracle script at {}",
        script.display()
    );

    let limits = GridLimits {
        scrollback_rows: 100,
    };
    let mut json_vectors = Vec::with_capacity(VECTORS.len() * 2);

    for vector in VECTORS {
        let mut stream =
            TerminalGridStream::new(vector.cols, vector.rows, limits).expect("valid dimensions");
        if let Some(chunk) = vector.chunk_size {
            for part in vector.initial.chunks(chunk) {
                stream.process(part);
            }
        } else {
            stream.process(vector.initial);
        }

        let keyframe = if vector.viewport_only {
            build_viewport_keyframe(stream.grid_mut())
        } else {
            build_full_scrollback_keyframe(stream.grid_mut())
        };

        json_vectors.push(json!({
            "name": vector.name,
            "cols": vector.cols,
            "rows": vector.rows,
            "scrollback": 100,
            "viewportOnly": vector.viewport_only,
            "checkModes": vector.check_modes,
            "initial": vector.initial,
            "keyframe": keyframe,
            "tail": vector.tail,
        }));

        // Also verify `GridSnapshot -> TerminalGridStream::from_snapshot` hydration
        // produces the exact same keyframe for viewport vectors.
        if vector.viewport_only {
            let snap = stream.snapshot(0, usize::from(vector.rows));
            let mut hydrated =
                TerminalGridStream::from_snapshot(&snap, limits).expect("hydrate from snapshot");
            let hydrated_keyframe = build_viewport_keyframe(hydrated.grid_mut());
            json_vectors.push(json!({
                "name": format!("{}_snapshot_hydrated", vector.name),
                "cols": vector.cols,
                "rows": vector.rows,
                "scrollback": 100,
                "viewportOnly": true,
                "checkModes": vector.check_modes,
                "initial": vector.initial,
                "keyframe": hydrated_keyframe,
                "tail": vector.tail,
            }));
        }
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
