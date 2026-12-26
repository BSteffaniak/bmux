use crate::{Color, PhysicalRow, Style, TerminalGrid};

/// Extract text from a physical row, preserving cell columns and skipping wide
/// continuation cells.
#[must_use]
pub fn row_text(row: &PhysicalRow, width: usize) -> String {
    let mut text = String::new();
    for col in 0..width {
        let Some(cell) = row.cells().get(col) else {
            text.push(' ');
            continue;
        };
        if !cell.is_wide_continuation() {
            text.push_str(cell.text());
        }
    }
    text
}

/// Extract visible text lines from a grid display slice.
#[must_use]
pub fn visible_text_lines(
    grid: &TerminalGrid,
    scrollback_offset: usize,
    rows: usize,
) -> Vec<String> {
    grid.display_rows(scrollback_offset, rows)
        .into_iter()
        .map(|row| row_text(&row, grid.width()))
        .collect()
}

/// Extract visible text from a grid display slice.
#[must_use]
pub fn visible_text(grid: &TerminalGrid, scrollback_offset: usize, rows: usize) -> String {
    visible_text_lines(grid, scrollback_offset, rows).join("\n")
}

/// Extract visible text and remove trailing blank lines.
#[must_use]
pub fn visible_text_trimmed(grid: &TerminalGrid, scrollback_offset: usize, rows: usize) -> String {
    let mut lines = visible_text_lines(grid, scrollback_offset, rows);
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

/// Plain text of everything the terminal shows: retained history and the screen in the
/// main screen, only the screen in the alternate screen. Soft-wrapped rows are joined back
/// into their logical lines, trailing blanks are dropped from each line, and unused rows after
/// the content are omitted.
#[must_use]
pub fn content_text(grid: &TerminalGrid) -> String {
    match grid.mode() {
        crate::GridMode::Main => main_content_text(grid),
        crate::GridMode::Alternate => {
            rows_text(grid.display_rows(0, grid.height()).iter(), grid.width())
        }
    }
}

/// As [`content_text`] of the main screen, also while the alternate screen covers it.
#[must_use]
pub fn main_content_text(grid: &TerminalGrid) -> String {
    if let Some(rows) = grid.screen_only_main_rows() {
        return rows_text(rows, grid.width());
    }
    rows_text(grid.main_content_rows().iter(), grid.width())
}

/// Plain text of `rows`, soft-wrapped rows joined into their logical lines, trailing blanks
/// dropped from each line and blank lines from the end.
fn rows_text<'a>(rows: impl IntoIterator<Item = &'a PhysicalRow>, width: usize) -> String {
    let mut text = String::new();
    let mut line = String::new();
    for row in rows {
        // A soft-wrapped row was written up to the edge; rows do not store trailing spaces, so
        // its unstored tail is the spaces before the wrap.
        let row_width = if row.wrapped() {
            width.max(row.cells().len())
        } else {
            row.cells().len()
        };
        for col in 0..row_width {
            match row.cells().get(col) {
                Some(cell) if !cell.is_wide_continuation() => line.push_str(cell.text()),
                Some(_) => {}
                None => line.push(' '),
            }
        }
        if !row.wrapped() {
            text.push_str(line.trim_end());
            text.push('\n');
            line.clear();
        }
    }
    text.push_str(line.trim_end());
    let trimmed = text.trim_end_matches('\n').len();
    text.truncate(trimmed);
    text
}

/// Generate a full-screen ANSI repaint for the current viewport.
///
/// The repaint clears the screen, positions each viewport row explicitly, emits
/// style changes as SGR sequences, writes every cell column, and resets style at
/// the end. This is intended for replay/export baselines rather than incremental
/// terminal updates.
#[must_use]
pub fn full_screen_repaint_bytes(grid: &TerminalGrid) -> Vec<u8> {
    let rows = grid.viewport_rows();
    if rows.is_empty() {
        return Vec::new();
    }

    let mut bytes = b"\x1b[0m\x1b[2J".to_vec();
    // Cursor positioning does not reset SGR attributes between rows.
    let mut current_style = Style::default();
    for (row_index, row) in rows.iter().enumerate() {
        bytes.extend_from_slice(format!("\x1b[{};1H", row_index.saturating_add(1)).as_bytes());
        for col in 0..grid.width() {
            let cell = row.cells().get(col);
            // The leading glyph already advances across its continuation columns.
            // Emitting a space here would shift later cells and can scroll at the edge.
            if cell.is_some_and(crate::Cell::is_wide_continuation) {
                continue;
            }
            let style = cell.map_or_default(|cell| grid.palette().get(cell.style()));
            if style != current_style {
                if style.link != current_style.link {
                    match style.link.and_then(|link| grid.palette().link(link)) {
                        Some(link) => link.write_open(&mut bytes),
                        None => bytes.extend_from_slice(crate::Hyperlink::CLOSE),
                    }
                }
                bytes.extend_from_slice(style_sgr(style).as_bytes());
                current_style = style;
            }
            if let Some(cell) = cell
                && !cell.text().is_empty()
            {
                bytes.extend_from_slice(cell.text().as_bytes());
            } else {
                bytes.push(b' ');
            }
        }
    }
    if current_style.link.is_some() {
        bytes.extend_from_slice(crate::Hyperlink::CLOSE);
    }
    bytes.extend_from_slice(b"\x1b[0m");
    let cursor = grid.cursor();
    bytes.extend_from_slice(
        format!(
            "\x1b[{};{}H",
            cursor.row.saturating_add(1),
            cursor.col.saturating_add(1)
        )
        .as_bytes(),
    );
    bytes.extend_from_slice(if cursor.visible {
        b"\x1b[?25h"
    } else {
        b"\x1b[?25l"
    });
    bytes
}

fn style_sgr(style: Style) -> String {
    let mut parts = vec!["0".to_string()];
    if style.bold {
        parts.push("1".to_string());
    }
    if style.dim {
        parts.push("2".to_string());
    }
    if style.italic {
        parts.push("3".to_string());
    }
    match style.underline_kind() {
        None => {}
        Some(crate::UnderlineStyle::Single) => parts.push("4".to_string()),
        Some(kind) => parts.push(format!("4:{}", kind.sgr())),
    }
    if style.inverse {
        parts.push("7".to_string());
    }
    if style.hidden {
        parts.push("8".to_string());
    }
    if style.strike {
        parts.push("9".to_string());
    }
    push_color_sgr(&mut parts, style.fg, true);
    push_color_sgr(&mut parts, style.bg, false);
    match style.underline_color {
        None => {}
        Some(Color::Indexed(index)) => parts.push(format!("58:5:{index}")),
        Some(Color::Rgb { r, g, b }) => parts.push(format!("58:2::{r}:{g}:{b}")),
    }
    format!("\x1b[{}m", parts.join(";"))
}

fn push_color_sgr(parts: &mut Vec<String>, color: Option<Color>, foreground: bool) {
    match color {
        None => parts.push(if foreground { "39" } else { "49" }.to_string()),
        Some(Color::Indexed(index)) => {
            parts.push(if foreground { "38" } else { "48" }.to_string());
            parts.push("5".to_string());
            parts.push(index.to_string());
        }
        Some(Color::Rgb { r, g, b }) => {
            parts.push(if foreground { "38" } else { "48" }.to_string());
            parts.push("2".to_string());
            parts.push(r.to_string());
            parts.push(g.to_string());
            parts.push(b.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{GridLimits, Style, TerminalGridStream};

    use super::{full_screen_repaint_bytes, style_sgr, visible_text, visible_text_trimmed};

    fn test_grid(cols: u16, rows: u16) -> TerminalGridStream {
        TerminalGridStream::new(cols, rows, GridLimits::default())
            .expect("test grid dimensions are valid")
    }

    #[test]
    fn visible_text_preserves_columns_and_trimmed_drops_blank_trailing_rows() {
        let mut grid = test_grid(8, 3);
        grid.process(b"hi\r\nthere");

        assert_eq!(
            visible_text(grid.grid(), 0, 3),
            "hi      \nthere   \n        "
        );
        assert_eq!(
            visible_text_trimmed(grid.grid(), 0, 3),
            "hi      \nthere   "
        );
    }

    #[test]
    fn repaint_reconstructs_visible_text() {
        let mut grid = test_grid(80, 24);
        grid.process(b"hello\r\nworld");

        let repaint = full_screen_repaint_bytes(grid.grid());
        let mut replay = test_grid(80, 24);
        replay.process(&repaint);

        let contents = visible_text(replay.grid(), 0, replay.grid().height());
        assert!(contents.contains("hello"));
        assert!(contents.contains("world"));
    }

    #[test]
    fn repaint_preserves_sgr_styles() {
        let mut grid = test_grid(16, 2);
        grid.process(b"\x1b[1;3;4;9;38;2;1;2;3;48;5;4mA");

        let repaint = full_screen_repaint_bytes(grid.grid());
        let repaint_text = String::from_utf8(repaint).expect("repaint is utf8 ansi text");

        assert!(repaint_text.contains("\x1b[1;1H"));
        assert!(repaint_text.contains("1;3;4;9;38;2;1;2;3;48;5;4"));
        assert!(repaint_text.contains('A'));
    }

    #[test]
    fn repaint_preserves_underline_styles_and_colors() {
        let mut grid = test_grid(8, 2);
        grid.process(b"\x1b[4:3;58:2::255:0:0mA\x1b[0;21;58;5;3mB\x1b[0;4mC");
        let bytes = full_screen_repaint_bytes(grid.grid());
        let mut replay = test_grid(8, 2);
        replay.process(&bytes);
        for col in 0..3 {
            let style = |stream: &TerminalGridStream| {
                let rows = stream.grid().viewport_rows();
                stream.grid().palette().get(rows[0].cells()[col].style())
            };
            assert_eq!(style(&replay), style(&grid), "column {col}");
        }
        assert!(String::from_utf8_lossy(&bytes).contains("4:3;39;49;58:2::255:0:0"));
    }

    #[test]
    fn repaint_preserves_links() {
        let mut grid = test_grid(8, 2);
        grid.process(b"\x1b]8;id=1;https://a\x1b\\ab\x1b]8;;\x1b\\c");
        let mut replay = test_grid(8, 2);
        replay.process(&full_screen_repaint_bytes(grid.grid()));
        let link = |stream: &TerminalGridStream, col: usize| {
            let rows = stream.grid().viewport_rows();
            stream
                .grid()
                .palette()
                .style_link(rows[0].cells()[col].style())
                .cloned()
        };
        for col in 0..3 {
            assert_eq!(link(&replay, col), link(&grid, col), "column {col}");
        }
        assert!(link(&replay, 0).is_some());
        assert_eq!(replay.grid().open_hyperlink(), None);
    }

    #[test]
    fn repaint_preserves_hidden_style() {
        let style = Style {
            hidden: true,
            ..Style::default()
        };
        assert_eq!(style_sgr(style), "\x1b[0;8;39;49m");

        let mut grid = test_grid(8, 2);
        grid.process(b"\x1b[8msecret\x1b[0m\x1b[2;1Hvisible");
        let rows = grid.grid().viewport_rows();
        let cell = &rows[0].cells()[0];
        assert!(grid.grid().palette().get(cell.style()).hidden);
        assert_repaint_roundtrip(&grid, 8, 2);
    }

    #[test]
    fn repaint_restores_cursor_position_and_visibility() {
        let mut grid = test_grid(16, 4);
        grid.process(b"hello\x1b[3;7H\x1b[?25l");

        let repaint = full_screen_repaint_bytes(grid.grid());
        assert!(repaint.ends_with(b"\x1b[3;7H\x1b[?25l"));

        let mut replay = test_grid(16, 4);
        replay.process(&repaint);
        assert_eq!(replay.grid().cursor(), grid.grid().cursor());
    }

    fn assert_repaint_roundtrip(grid: &TerminalGridStream, cols: u16, rows: u16) {
        let repaint = full_screen_repaint_bytes(grid.grid());
        let mut replay = test_grid(cols, rows);
        // A baseline must not depend on the recipient's previous attributes.
        replay.process(b"\x1b[1;7;38;5;3;48;5;4mX");
        replay.process(&repaint);

        assert_eq!(replay.grid().cursor(), grid.grid().cursor());
        assert_eq!(replay.grid().scrollback_rows_hint(), 0);
        for (row_index, (expected, actual)) in grid
            .grid()
            .viewport_rows()
            .iter()
            .zip(replay.grid().viewport_rows().iter())
            .enumerate()
        {
            assert!(!actual.wrapped(), "unexpected wrap at row {row_index}");
            // Repainting materializes sparse trailing blanks; compare columns,
            // not the source row's retained allocation length.
            let blank = crate::Cell::blank(crate::StyleId::DEFAULT);
            for col in 0..usize::from(cols) {
                let expected_cell = expected.cells().get(col).unwrap_or(&blank);
                let actual_cell = actual.cells().get(col).unwrap_or(&blank);
                assert_eq!(
                    (
                        actual_cell.text(),
                        actual_cell.width(),
                        actual_cell.is_wide_continuation(),
                        replay.grid().palette().get(actual_cell.style()),
                    ),
                    (
                        expected_cell.text(),
                        expected_cell.width(),
                        expected_cell.is_wide_continuation(),
                        grid.grid().palette().get(expected_cell.style()),
                    ),
                    "cell mismatch at row {row_index}, column {col}",
                );
            }
        }
    }

    #[test]
    fn repaint_roundtrips_mixed_widths_colors_and_default_rows() {
        let mut grid = test_grid(8, 4);
        grid.process(
            "\x1b[1;3;4;9;38;2;1;2;3;48;5;4m好bcd好e\x1b[0m\x1b[2;1Hdefault!\x1b[3;1Ha\x1b[2;7;38;5;5;48;2;6;7;8m好bcd好\x1b[0m\x1b[4;1H\x1b[?25l"
                .as_bytes(),
        );

        assert_repaint_roundtrip(&grid, 8, 4);
    }

    #[test]
    fn repaint_wide_glyph_at_right_and_bottom_edges_does_not_wrap_or_scroll() {
        for cols in [2, 4, 5] {
            let mut grid = test_grid(cols, 2);
            let prefix = "x".repeat(usize::from(cols) - 2);
            grid.process(format!("{prefix}好\x1b[2;1H{prefix}好").as_bytes());

            assert_repaint_roundtrip(&grid, cols, 2);
        }
    }

    #[test]
    fn visible_text_skips_wide_continuation_cells() {
        let mut grid = test_grid(4, 1);
        grid.process("好b".as_bytes());

        assert_eq!(visible_text_trimmed(grid.grid(), 0, 1), "好b ");
    }
}

#[cfg(test)]
mod content_text_tests {
    use crate::{GridLimits, TerminalGridStream, content_text};

    fn text(bytes: &[u8], width: u16, height: u16) -> String {
        let mut stream = TerminalGridStream::new(
            width,
            height,
            GridLimits {
                scrollback_rows: 100,
            },
        )
        .unwrap();
        stream.process(bytes);
        content_text(stream.grid())
    }

    #[test]
    fn joins_wrapped_rows_and_applies_carriage_returns() {
        // `\r` progress rewrites leave only the final state; colors carry no text.
        let bytes = b"10%\r100%\r\n\x1b[31mabcdefghij\x1b[0m\r\nend   \r\n";
        assert_eq!(text(bytes, 6, 3), "100%\nabcdefghij\nend");
    }

    #[test]
    fn includes_history_and_omits_unused_rows() {
        let bytes: Vec<u8> = (1..=8)
            .flat_map(|n| format!("line {n}\r\n").into_bytes())
            .collect();
        let expected: Vec<String> = (1..=8).map(|n| format!("line {n}")).collect();
        assert_eq!(text(&bytes, 20, 3), expected.join("\n"));
        assert_eq!(text(b"", 20, 3), "");
    }

    #[test]
    fn alternate_screen_shows_the_screen() {
        assert_eq!(
            text(b"main\r\n\x1b[?1049h\x1b[Hfull screen", 20, 3),
            "full screen"
        );
    }
}
