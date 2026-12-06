//! The full textual rendering golden assertions compare: the terminal's state, what the
//! protocol tracker concluded, the OSC strings the stream reported, and every screen and
//! scrollback cell. Rows are delimited with `|` so trailing blanks survive editors.

use crate::runner::Terminal;
use bmux_terminal_grid::{Color, GridMode, PhysicalRow, ProtocolState, Style, StylePalette};
use bmux_terminal_protocol::pointer_shape::PointerShapeStack;
use std::fmt::Write as _;

pub fn render(terminal: &mut Terminal) -> String {
    let mut out = String::new();
    let between_sequences = terminal.stream.between_sequences();
    let grid = terminal.grid();
    let cursor = grid.cursor();
    let mode = match grid.mode() {
        GridMode::Main => "main",
        GridMode::Alternate => "alternate",
    };
    let palette = grid.palette().clone();
    let width = grid.width();
    let height = grid.height();
    let screen = grid.viewport_rows();
    let history = match grid.mode() {
        GridMode::Main => {
            let mut rows = grid.all_main_rows_slow();
            rows.truncate(rows.len() - height);
            rows
        }
        GridMode::Alternate => Vec::new(),
    };

    let _ = writeln!(out, "state");
    let _ = writeln!(out, "  size {width}x{height} screen={mode}");
    let _ = writeln!(
        out,
        "  cursor row={} col={} visible={}",
        cursor.row, cursor.col, cursor.visible
    );
    let _ = writeln!(out, "  inside-sequence={}", !between_sequences);
    let _ = writeln!(
        out,
        "  synchronized-update open={} ended={}",
        grid.synchronized_update(),
        grid.synchronized_updates_ended()
    );
    let _ = writeln!(out, "  {}", protocol(grid.protocol_state()));

    let tracker = &terminal.tracker;
    let _ = writeln!(out, "tracker");
    let _ = writeln!(
        out,
        "  alternate-screen={} synchronized-update open={} ended={}",
        tracker.alternate_screen(),
        tracker.synchronized_update(),
        tracker.synchronized_updates_ended()
    );
    let _ = writeln!(out, "  {}", protocol(tracker.protocol_state()));

    let _ = writeln!(out, "osc {}", terminal.osc.len());
    for osc in &terminal.osc {
        let _ = writeln!(out, "  {}", crate::escapes::encode(osc));
    }

    let _ = writeln!(out, "screen {}", screen.len());
    for (index, row) in screen.iter().enumerate() {
        render_row(&mut out, index, row, width, &palette);
    }
    let _ = writeln!(out, "history {}", history.len());
    for (index, row) in history.iter().enumerate() {
        render_row(&mut out, index, row, width, &palette);
    }
    out
}

fn protocol(state: ProtocolState) -> String {
    let stack = |stack: PointerShapeStack| match stack.current() {
        Some(shape) => format!("{}:{}", stack.len(), shape.as_str()),
        None => format!("{}:-", stack.len()),
    };
    format!(
        "mouse={:?}/{:?} app-cursor={} app-keypad={} bracketed-paste={} pointer-stack main={} alternate={}",
        state.mouse_mode(),
        state.mouse_encoding(),
        state.application_cursor,
        state.application_keypad,
        state.bracketed_paste,
        stack(state.pointer_shapes.stack(false)),
        stack(state.pointer_shapes.stack(true)),
    )
}

/// The row's text, then each cell that is not a default-styled space.
fn render_row(
    out: &mut String,
    index: usize,
    row: &PhysicalRow,
    width: usize,
    palette: &StylePalette,
) {
    let wrapped = if row.wrapped() { " wrapped" } else { "" };
    let _ = writeln!(
        out,
        "  {index} |{}|{wrapped}",
        bmux_terminal_grid::row_text(row, width)
    );
    for (col, cell) in row.cells().iter().enumerate() {
        if cell.is_discardable_blank() {
            continue;
        }
        let glyph = if cell.is_wide_continuation() {
            "spacer".to_owned()
        } else {
            format!("{:?} w{}", cell.text(), cell.width())
        };
        let _ = writeln!(
            out,
            "    {col} {glyph} {}",
            style(palette.get(cell.style()))
        );
    }
}

fn style(style: Style) -> String {
    let flags = [
        (style.bold, 'B'),
        (style.dim, 'D'),
        (style.italic, 'I'),
        (style.underline, 'U'),
        (style.inverse, 'R'),
        (style.strike, 'S'),
        (style.hidden, 'H'),
    ];
    let mut attrs: String = flags
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, flag)| flag)
        .collect();
    if attrs.is_empty() {
        attrs.push('-');
    }
    format!("attr={attrs} fg={} bg={}", color(style.fg), color(style.bg))
}

fn color(color: Option<Color>) -> String {
    match color {
        None => "default".to_owned(),
        Some(Color::Indexed(index)) => format!("idx({index})"),
        Some(Color::Rgb { r, g, b }) => format!("rgb({r},{g},{b})"),
    }
}
