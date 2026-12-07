use crate::{GridLimits, GridSnapshot, TerminalGrid, TerminalGridStream};

fn stream(width: u16, height: u16) -> TerminalGridStream {
    TerminalGridStream::new(width, height, GridLimits::default()).unwrap()
}

fn hydrate(snapshot: &GridSnapshot) -> TerminalGridStream {
    TerminalGridStream::from_snapshot(snapshot, GridLimits::default()).unwrap()
}

fn row(grid: &TerminalGridStream, index: usize) -> String {
    crate::row_text(&grid.grid().viewport_rows()[index], grid.grid().width())
}

fn assert_wide_integrity(grid: &TerminalGrid) {
    for row in grid.viewport_rows() {
        for (col, cell) in row.cells().iter().enumerate() {
            if cell.is_wide_continuation() {
                assert!(col > 0);
                assert_eq!(row.cells()[col - 1].width(), 2);
                assert!(!row.cells()[col - 1].is_wide_continuation());
            } else if cell.width() == 2 {
                assert!(col + 1 < grid.width());
                assert!(row.cells()[col + 1].is_wide_continuation());
            }
        }
    }
}

#[test]
fn dec_saved_state_restores_style_origin_autowrap_after_hydration() {
    let mut grid = stream(12, 6);
    grid.process(b"\x1b[2;5r\x1b[?6h\x1b[?7l\x1b[31m\x1b[2;4H\x1b7");
    let saved = grid.snapshot(0, 6);
    let mut grid = hydrate(&saved);
    grid.process(b"\x1b[?6l\x1b[?7h\x1b[32m\x1b[6;1H\x1b8X");
    let after = grid.snapshot(0, 6);
    assert!(after.terminal_state.origin_mode);
    assert!(!after.autowrap);
    assert_eq!(after.current_style, saved.current_style);
    assert_eq!((after.cursor.row, after.cursor.col), (2, 4));
    assert_eq!(row(&grid, 2).trim_end(), "   X");
}

#[test]
fn origin_cup_relative_moves_and_axis_moves_apply_margin_once() {
    let mut grid = stream(12, 7);
    grid.process(b"\x1b[3;6r\x1b[?6h");
    assert_eq!(grid.grid().cursor().row, 2);
    grid.process(b"\x1b[2;4H\x1b[B\x1b[7G");
    assert_eq!((grid.grid().cursor().row, grid.grid().cursor().col), (4, 6));
    grid.process(b"\x1b[99B");
    assert_eq!(grid.grid().cursor().row, 5);
    grid.process(b"\x1b[99A");
    assert_eq!(grid.grid().cursor().row, 2);
    grid.process(b"\x1b[2d");
    assert_eq!(grid.grid().cursor().row, 3);
    grid.process(b"\x1b[?6l");
    assert_eq!(grid.grid().cursor().row, 0);
}

#[test]
fn vertical_relative_moves_stop_at_the_margin_ahead_of_them() {
    let mut grid = stream(12, 7);
    // Margins at zero-based rows 2 and 4, origin mode off.
    for (start, moves, row) in [
        (b"3;1H", b"99B", 4),
        (b"3;1H", b"99A", 2),
        (b"3;1H", b"99E", 4),
        (b"3;1H", b"99F", 2),
        // From beyond the other margin, the move still stops at the one ahead.
        (b"1;1H", b"99B", 4),
        (b"7;1H", b"99A", 2),
        // From beyond the margin ahead, nothing stops it before the screen's edge.
        (b"6;1H", b"99B", 6),
        (b"2;1H", b"99A", 0),
    ] {
        grid.process(b"\x1b[3;5r\x1b[");
        grid.process(start);
        grid.process(b"\x1b[");
        grid.process(moves);
        assert_eq!(
            grid.grid().cursor().row,
            row,
            "CSI {start:?} then CSI {moves:?}"
        );
    }
}

#[test]
fn ed3_clears_only_history_and_preserves_viewport_cursor_and_style() {
    let mut grid = stream(12, 2);
    grid.process(b"old\r\nvisible\r\n\x1b[31mbottom");
    let before = grid.snapshot(0, 2);
    let display_revision = grid.grid().display_erase_revision();
    grid.process(b"\x1b[3J");
    let after = grid.snapshot(0, 2);
    assert_eq!(after.rows, before.rows);
    assert_eq!(after.cursor, before.cursor);
    assert_eq!(after.current_style, before.current_style);
    assert_eq!(after.scrollback_rows, 0);
    assert_eq!(grid.grid().display_erase_revision(), display_revision);
    assert!(grid.grid().history_erase_revision() > 0);
}

#[test]
fn overlapping_wide_writes_erases_inserts_deletes_and_clipping_are_valid() {
    for operation in ["X", "界", "\x1b[X", "\x1b[K", "\x1b[1K", "\x1b[@", "\x1b[P"] {
        for col in 1..=6 {
            let mut grid = stream(6, 2);
            grid.process("a界界b".as_bytes());
            grid.process(format!("\x1b[1;{col}H{operation}").as_bytes());
            assert_wide_integrity(grid.grid());
            let resumed = hydrate(&grid.snapshot(0, 2));
            assert_wide_integrity(resumed.grid());
        }
    }
    let mut grid = stream(4, 2);
    grid.process("\x1b[?7l\x1b[1;4H界".as_bytes());
    assert_wide_integrity(grid.grid());
    grid.process("\x1b[1;2H界".as_bytes());
    grid.resize(2, 2).unwrap();
    assert_wide_integrity(grid.grid());
}

#[test]
fn state_resize_clips_tabs_and_wide_cells_without_recreating_cleared_stops() {
    let mut grid = stream(12, 3);
    grid.process("界界界\x1b[3g\x1b[1;11H\x1bH".as_bytes());
    grid.resize(1, 3).unwrap();
    assert_wide_integrity(grid.grid());
    let snapshot = grid.snapshot(0, 3);
    assert_eq!(snapshot.terminal_state.tab_stops, Some(Vec::new()));
    let mut resumed = hydrate(&snapshot);
    resumed.resize(20, 4).unwrap();
    resumed.process(b"\r\t");
    assert_eq!(resumed.grid().cursor().col, 19);
}

#[test]
fn mode_1049_restores_saved_wrap_style_and_cursor_after_hydration() {
    let mut grid = stream(4, 3);
    grid.process(b"\x1b[31mabcd\x1b[?1049h\x1b[32mALT");
    let mut grid = hydrate(&grid.snapshot(0, 3));
    grid.process(b"\x1b[?1049lX");
    assert_eq!(row(&grid, 0), "abcd");
    assert_eq!(row(&grid, 1).trim_end(), "X");
    assert_eq!((grid.grid().cursor().row, grid.grid().cursor().col), (1, 1));
    assert_eq!(
        grid.snapshot(0, 3).current_style.fg,
        Some(crate::Color::Indexed(1))
    );
}

#[test]
fn state_sequences_are_chunk_boundary_invariant_including_hydrated_pending_bytes() {
    let bytes = "\x1b[2;4r\x1b[?6h\x1b[31m\x1b7\x1b[?7l\x1b[4h\x1b[3g\x1b[4G\x1bH界\x1b8\tZ\x1b[?47h\x1b[Halt\x1b[?47l".as_bytes();
    let mut expected = stream(12, 5);
    expected.process(bytes);
    let expected = expected.snapshot(0, 5);
    for split in 0..=bytes.len() {
        let mut grid = stream(12, 5);
        grid.process(&bytes[..split]);
        let mut resumed = hydrate(&grid.snapshot(0, 5));
        resumed.process(&bytes[split..]);
        let mut actual = resumed.snapshot(0, 5);
        // Pending decoder transitions carry their own revision when a chunk ends
        // mid-sequence; compare terminal semantics, not chunk-count metadata.
        actual.revision = expected.revision;
        assert_eq!(actual, expected, "split {split}");
    }
}

#[test]
fn decaln_fills_the_screen_with_e_resets_margins_and_homes_the_cursor() {
    let mut grid = stream(4, 3);
    grid.process(b"\x1b[31mab\x1b[2;3r\x1b[3;4H\x1b#8");
    for index in 0..3 {
        assert_eq!(row(&grid, index), "EEEE");
    }
    let snapshot = grid.snapshot(0, 3);
    assert_eq!(snapshot.cursor.row, 0);
    assert_eq!(snapshot.cursor.col, 0);
    assert_eq!(snapshot.scroll_region, None);
    let fill = grid.grid().viewport_rows()[0].cells()[0].style();
    assert_eq!(grid.grid().palette().get(fill), crate::Style::default());
}

#[test]
fn mode_1048_saves_and_restores_the_cursor_like_decsc() {
    let mut grid = stream(12, 6);
    grid.process(b"\x1b[2;3H\x1b[1m\x1b[?1048h\x1b[5;5H\x1b[22;4m\x1b[?1048l");
    let restored = grid.snapshot(0, 6);
    assert_eq!((restored.cursor.row, restored.cursor.col), (1, 2));
    assert!(restored.current_style.bold);
    assert!(!restored.current_style.underline);
}

#[test]
fn erasing_to_the_end_of_a_wrapped_row_ends_its_wrap() {
    for (erase, wrapped) in [
        (&b"\x1b[K"[..], false),
        (b"\x1b[2K", false),
        (b"\x1b[1K", true),
    ] {
        let mut grid = stream(4, 3);
        grid.process(b"abcdef\x1b[1;2H");
        grid.process(erase);
        assert_eq!(
            grid.grid().viewport_rows()[0].wrapped(),
            wrapped,
            "{erase:?}"
        );
    }
}

#[test]
fn widening_with_a_pending_wrap_prints_after_the_last_character() {
    for setup in [&b""[..], b"\x1b[?1049h"] {
        let mut grid = stream(4, 2);
        grid.process(setup);
        grid.process(b"abcd");
        grid.resize(6, 2).unwrap();
        grid.process(b"e");
        assert_eq!(row(&grid, 0), "abcde ", "{setup:?}");
    }
}

#[test]
fn a_combining_mark_after_a_space_joins_the_space() {
    let mut grid = stream(8, 1);
    grid.process("( \u{361}\u{b0} \u{35c}\u{296})".as_bytes());
    let rows = grid.grid().viewport_rows();
    let texts: Vec<&str> = rows[0].cells().iter().map(crate::Cell::text).collect();
    assert_eq!(
        texts,
        ["(", " \u{361}", "\u{b0}", " \u{35c}", "\u{296}", ")"]
    );
}

#[test]
fn cursor_restore_keeps_the_current_cursor_visibility() {
    for (name, bytes, visible) in [
        ("DECRC with nothing saved", b"\x1b8".as_slice(), true),
        ("DECRC after hiding", b"\x1b7\x1b[?25l\x1b8", false),
        ("DECRC after showing", b"\x1b[?25l\x1b7\x1b[?25h\x1b8", true),
        (
            "1049 exit after hiding",
            b"\x1b[?1049h\x1b[?25l\x1b[?1049l",
            false,
        ),
    ] {
        let mut grid = stream(12, 4);
        grid.process(bytes);
        assert_eq!(grid.grid().cursor().visible, visible, "{name}");
    }
}
