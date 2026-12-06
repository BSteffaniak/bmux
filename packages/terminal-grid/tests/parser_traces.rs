//! Golden parser-trace fixtures for `bmux_terminal_grid`.
//!
//! Freezes deterministic textual traces of `TerminalGridStream` + `TerminalGrid`
//! + `TerminalProtocolTracker` under `tests/parser_traces/<name>.trace`.
//!
//! To regenerate after intentional behavior changes, run:
//! `BMUX_REGEN_PARSER_TRACES=1 cargo test -p bmux_terminal_grid --test parser_traces`

use bmux_terminal_grid::{
    Color, GridLimits, GridMode, PhysicalRow, Style, StylePalette, TerminalGridStream,
    TerminalProtocolTracker, content_text, visible_text,
};
use std::collections::BTreeSet;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

struct Fixture {
    name: &'static str,
    cols: u16,
    rows: u16,
    history: usize,
    resize_after: Option<(u16, u16)>,
    feeds: &'static [&'static [u8]],
}

const FIXTURES: &[Fixture] = &[
    Fixture {
        name: "ascii_wrap",
        cols: 3,
        rows: 2,
        history: 10,
        resize_after: None,
        feeds: &[b"abcdef"],
    },
    Fixture {
        name: "ascii_wrap_reflow_widen",
        cols: 5,
        rows: 16,
        history: 10,
        resize_after: Some((12, 16)),
        feeds: &[b"PANE1-ABCDE"],
    },
    Fixture {
        name: "ascii_wrap_reflow_narrow",
        cols: 10,
        rows: 6,
        history: 10,
        resize_after: Some((4, 6)),
        feeds: &[b"PANE1-ABCDE"],
    },
    Fixture {
        name: "ascii_break_previous_wrap_then_widen",
        cols: 3,
        rows: 4,
        history: 10,
        resize_after: Some((6, 4)),
        feeds: &[b"abcdef\x1b[2;1HXYZ"],
    },
    Fixture {
        name: "ascii_reflow_cursor_history_anchor",
        cols: 10,
        rows: 4,
        history: 10,
        resize_after: Some((5, 4)),
        feeds: &[b"abcdef\x1b[1;3H"],
    },
    Fixture {
        name: "wide_reflow_cursor_gap",
        cols: 10,
        rows: 4,
        history: 10,
        resize_after: Some((4, 4)),
        feeds: &["abc表d".as_bytes()],
    },
    Fixture {
        name: "sgr_basic_fg_bg_attrs",
        cols: 30,
        rows: 2,
        history: 10,
        resize_after: None,
        feeds: &[b"\x1b[1;31mBOLD-RED\x1b[0m \x1b[44mblue-bg\x1b[0m"],
    },
    Fixture {
        name: "sgr_256_and_rgb",
        cols: 30,
        rows: 2,
        history: 10,
        resize_after: None,
        feeds: &[b"\x1b[38;5;208morange\x1b[0m \x1b[38;2;10;20;30mrgb\x1b[0m"],
    },
    Fixture {
        name: "sgr_underline_styles",
        cols: 20,
        rows: 1,
        history: 5,
        resize_after: None,
        feeds: &[b"\x1b[4;58;2;200;30;40munder\x1b[0m \x1b[4:3mcurly\x1b[0m"],
    },
    Fixture {
        name: "unicode_wide_cjk",
        cols: 10,
        rows: 2,
        history: 10,
        resize_after: None,
        feeds: &["日本語!".as_bytes()],
    },
    Fixture {
        name: "unicode_combining_acute",
        cols: 10,
        rows: 1,
        history: 5,
        resize_after: None,
        feeds: &["e\u{0301}f".as_bytes()],
    },
    Fixture {
        name: "unicode_emoji_vs16",
        cols: 10,
        rows: 1,
        history: 5,
        resize_after: None,
        feeds: &["\u{2764}\u{FE0F}!".as_bytes()],
    },
    Fixture {
        name: "osc_title_window_path",
        cols: 12,
        rows: 1,
        history: 5,
        resize_after: None,
        feeds: &[
            b"\x1b]0;outer-title\x07hi",
            b"\x1b]2;just-window\x1b\\",
            b"\x1b]7;file:///tmp/x\x1b\\",
        ],
    },
    Fixture {
        name: "osc_hyperlink_run",
        cols: 12,
        rows: 1,
        history: 5,
        resize_after: None,
        feeds: &[b"\x1b]8;id=42;https://example.invalid/\x1b\\link\x1b]8;;\x1b\\."],
    },
    Fixture {
        name: "scrollback_overflow",
        cols: 4,
        rows: 2,
        history: 3,
        resize_after: None,
        feeds: &[b"L1\r\nL2\r\nL3\r\nL4\r\nL5\r\nL6\r\n"],
    },
    Fixture {
        name: "cursor_motion_save_restore",
        cols: 10,
        rows: 4,
        history: 5,
        resize_after: None,
        feeds: &[b"abc\x1b[3;5HXY\x1b7\x1b[1;1HQ\x1b8Z"],
    },
    Fixture {
        name: "scroll_region_linefeed",
        cols: 6,
        rows: 5,
        history: 4,
        resize_after: None,
        feeds: &[b"\x1b[2;4r\x1b[2;1HA\r\nB\r\nC\r\nD\r\nE\r\n"],
    },
    Fixture {
        name: "alternate_screen_roundtrip",
        cols: 8,
        rows: 3,
        history: 5,
        resize_after: None,
        feeds: &[
            b"primary1\r\nprimary2",
            b"\x1b[?1049h",
            b"ALT-A\r\nALT-B",
            b"\x1b[?1049l",
        ],
    },
    Fixture {
        name: "alternate_screen_active_capture",
        cols: 8,
        rows: 3,
        history: 5,
        resize_after: None,
        feeds: &[b"primary", b"\x1b[?1049h", b"alt-only"],
    },
    Fixture {
        name: "capture_with_sequences_sgr",
        cols: 12,
        rows: 1,
        history: 4,
        resize_after: None,
        feeds: &[b"\x1b[1mA\x1b[31mB\x1b[0mC"],
    },
    Fixture {
        name: "decset_origin_mode",
        cols: 10,
        rows: 4,
        history: 4,
        resize_after: None,
        feeds: &[b"\x1b[2;3r\x1b[?6h\x1b[1;1HX\x1b[2;1HY"],
    },
    Fixture {
        name: "empty_feed",
        cols: 4,
        rows: 2,
        history: 2,
        resize_after: None,
        feeds: &[b""],
    },
    Fixture {
        name: "incomplete_csi_pending",
        cols: 8,
        rows: 1,
        history: 2,
        resize_after: None,
        feeds: &[b"\x1b[1;31"],
    },
    Fixture {
        name: "incomplete_osc_pending",
        cols: 8,
        rows: 1,
        history: 2,
        resize_after: None,
        feeds: &[b"\x1b]0;hello"],
    },
    Fixture {
        name: "decaln_alignment_e",
        cols: 4,
        rows: 3,
        history: 2,
        resize_after: None,
        feeds: &[b"\x1b#8"],
    },
    Fixture {
        name: "wide_at_last_column",
        cols: 3,
        rows: 2,
        history: 2,
        resize_after: None,
        feeds: &["a日X".as_bytes()],
    },
    Fixture {
        name: "wide_overwritten_by_narrow",
        cols: 4,
        rows: 1,
        history: 2,
        resize_after: None,
        feeds: &["日\x1b[1;1HX".as_bytes()],
    },
    Fixture {
        name: "c0_controls_tab_bs_cr",
        cols: 12,
        rows: 1,
        history: 2,
        resize_after: None,
        feeds: &[b"a\tb\x08c\rZZ"],
    },
    Fixture {
        name: "cursor_visibility_dectcem",
        cols: 6,
        rows: 1,
        history: 2,
        resize_after: None,
        feeds: &[b"\x1b[?25l"],
    },
    Fixture {
        name: "erase_in_display_all",
        cols: 6,
        rows: 3,
        history: 2,
        resize_after: None,
        feeds: &[b"AAA\r\nBBB\r\nCCC\x1b[2J"],
    },
    Fixture {
        name: "erase_in_line_to_end",
        cols: 6,
        rows: 1,
        history: 2,
        resize_after: None,
        feeds: &[b"ABCDEF\x1b[1;3HX\x1b[K"],
    },
    Fixture {
        name: "protocol_modes_mouse_paste_app_keys",
        cols: 8,
        rows: 2,
        history: 2,
        resize_after: None,
        feeds: &[b"\x1b[?1002;1006;2004;1h\x1b="],
    },
    Fixture {
        name: "pointer_shape_osc22_stack",
        cols: 8,
        rows: 1,
        history: 2,
        resize_after: None,
        feeds: &[b"\x1b]22;>pointer\x1b\\\x1b]22;>text\x1b\\\x1b]22;<\x1b\\"],
    },
    Fixture {
        name: "synchronized_update_2026",
        cols: 8,
        rows: 2,
        history: 2,
        resize_after: None,
        feeds: &[b"\x1b[?2026hSYNC\x1b[?2026l"],
    },
];

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn format_hex(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "(empty)".to_owned();
    }
    let mut out = String::with_capacity(bytes.len() * 3);
    for (i, byte) in bytes.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn format_color(color: Option<Color>) -> String {
    match color {
        None => "default".to_owned(),
        Some(Color::Indexed(index)) => format!("idx({index})"),
        Some(Color::Rgb { r, g, b }) => format!("rgb({r},{g},{b})"),
    }
}

fn format_style(style: Style) -> String {
    let mut attrs = String::new();
    if style.bold {
        attrs.push('B');
    }
    if style.dim {
        attrs.push('D');
    }
    if style.italic {
        attrs.push('I');
    }
    if style.underline {
        attrs.push('U');
    }
    if style.inverse {
        attrs.push('R');
    }
    if style.strike {
        attrs.push('S');
    }
    if style.hidden {
        attrs.push('H');
    }
    if attrs.is_empty() {
        attrs.push('-');
    }
    format!(
        "attr={attrs} fg={} bg={}",
        format_color(style.fg),
        format_color(style.bg)
    )
}

fn render_row(out: &mut String, label: &str, row: &PhysicalRow, palette: &StylePalette) {
    let flags = if row.wrapped() { "WRAPPED" } else { "-" };
    let cells = row.cells();
    let _ = writeln!(out, "[{label}] flags={flags} cells={}", cells.len());
    let has_non_blank = cells.iter().any(|c| !c.is_discardable_blank());
    if !has_non_blank {
        let _ = writeln!(out, "  (blank)");
        return;
    }
    for (col, cell) in cells.iter().enumerate() {
        if cell.is_discardable_blank() && !cell.is_wide_continuation() {
            continue;
        }
        let kind = if cell.is_wide_continuation() {
            'P'
        } else {
            '.'
        };
        let style = palette.get(cell.style());
        let _ = writeln!(
            out,
            "  c {col:>2} {kind} text={:?} w={} {}",
            cell.text(),
            cell.width(),
            format_style(style)
        );
    }
}

fn render_trace(fixture: &Fixture) -> String {
    let mut stream = TerminalGridStream::new(
        fixture.cols,
        fixture.rows,
        GridLimits {
            scrollback_rows: fixture.history,
        },
    )
    .expect("fixture dimensions are non-zero");
    let mut tracker = TerminalProtocolTracker::new();

    let mut total_input = Vec::new();
    for feed in fixture.feeds {
        total_input.extend_from_slice(feed);
        stream.process(feed);
        let _ = tracker.process(feed);
    }

    if let Some((new_w, new_h)) = fixture.resize_after {
        stream
            .resize(new_w, new_h)
            .expect("fixture resize dimensions are non-zero");
    }

    let between_sequences = stream.between_sequences();
    let grid = stream.grid_mut();
    let cursor = grid.cursor();
    let protocol = grid.protocol_state();
    let palette = grid.palette().clone();
    let height = grid.height();
    let visible = grid.viewport_rows();
    let all_main = grid.all_main_rows_slow();
    let history_count = all_main.len().saturating_sub(height);

    let mut out = String::new();
    let _ = writeln!(out, "# bmux_terminal_grid parser trace");
    let _ = writeln!(
        out,
        "# regenerate with: BMUX_REGEN_PARSER_TRACES=1 cargo test -p bmux_terminal_grid --test parser_traces"
    );
    let _ = writeln!(out, "fixture: {}", fixture.name);
    let _ = writeln!(out, "feeds: {}", fixture.feeds.len());
    let _ = writeln!(
        out,
        "size: cols={} rows={} history={}",
        fixture.cols, fixture.rows, fixture.history
    );
    if let Some((rw, rh)) = fixture.resize_after {
        let _ = writeln!(out, "resize_after: cols={rw} rows={rh}");
    } else {
        let _ = writeln!(out, "resize_after: none");
    }
    let _ = writeln!(out, "input_length: {}", total_input.len());
    let _ = writeln!(out, "input_hex: {}", format_hex(&total_input));
    let _ = writeln!(out, "between_sequences: {between_sequences}");
    let _ = writeln!(
        out,
        "mode: {}",
        match grid.mode() {
            GridMode::Main => "main",
            GridMode::Alternate => "alternate",
        }
    );
    let _ = writeln!(
        out,
        "cursor: col={} row={} visible={}",
        cursor.col, cursor.row, cursor.visible
    );
    let _ = writeln!(
        out,
        "size_runtime: cols={} rows={}",
        grid.width(),
        grid.height()
    );
    let _ = writeln!(
        out,
        "protocol: mouse={:?}/{:?} app_cursor={} app_keypad={} bracketed_paste={} sync_active={} sync_ended={}",
        protocol.mouse_mode(),
        protocol.mouse_encoding(),
        protocol.application_cursor,
        protocol.application_keypad,
        protocol.bracketed_paste,
        grid.synchronized_update(),
        grid.synchronized_updates_ended()
    );
    let _ = writeln!(
        out,
        "history_rows: {history_count} total_main_rows: {}",
        all_main.len()
    );

    let _ = writeln!(out, "--- visible_lines ---");
    for (idx, row) in visible.iter().enumerate() {
        render_row(&mut out, &format!("v={idx}"), row, &palette);
    }

    let _ = writeln!(out, "--- history_lines ---");
    if history_count == 0 {
        let _ = writeln!(out, "(none)");
    } else {
        for (idx, row) in all_main[..history_count].iter().enumerate() {
            render_row(&mut out, &format!("h={idx}"), row, &palette);
        }
    }

    let _ = writeln!(out, "--- visible_text ---");
    for line in visible_text(grid, 0, height).lines() {
        let _ = writeln!(out, "| {line}");
    }

    let _ = writeln!(out, "--- content_text ---");
    for line in content_text(grid).lines() {
        let _ = writeln!(out, "| {line}");
    }

    out
}

#[test]
fn parser_traces_match_goldens() {
    let traces_dir = manifest_dir().join("tests").join("parser_traces");
    fs::create_dir_all(&traces_dir).expect("create parser_traces directory");

    let regen = env::var("BMUX_REGEN_PARSER_TRACES").is_ok_and(|value| value != "0");
    let mut mismatches = Vec::new();
    let mut seen = BTreeSet::new();

    for fixture in FIXTURES {
        assert!(
            seen.insert(fixture.name),
            "duplicate fixture slug: {}",
            fixture.name
        );
        let actual = render_trace(fixture);
        let path = traces_dir.join(format!("{}.trace", fixture.name));

        if regen {
            fs::write(&path, &actual).expect("write golden trace");
            continue;
        }

        match fs::read_to_string(&path) {
            Ok(expected) if expected == actual => {}
            Ok(expected) => {
                mismatches.push(format!(
                    "=== {} ===\n--- expected ---\n{expected}\n--- actual ---\n{actual}",
                    fixture.name
                ));
            }
            Err(err) => {
                mismatches.push(format!(
                    "=== {} ===\nmissing golden file {} ({err}); run with BMUX_REGEN_PARSER_TRACES=1",
                    fixture.name,
                    path.display()
                ));
            }
        }
    }

    assert!(
        mismatches.is_empty(),
        "parser trace mismatches ({}):\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}
