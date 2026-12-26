//! Lines leaving the top of a scroll region that starts at the main screen's first row enter
//! history, as they do when the whole screen scrolls.

use crate::{GridLimits, TerminalGrid, TerminalGridStream, content_text, row_text};
use std::fmt::Write as _;

fn grid(cols: u16, rows: u16, bytes: &[u8]) -> TerminalGrid {
    let mut grid = TerminalGrid::new(cols, rows, GridLimits::default()).unwrap();
    grid.process(bytes);
    grid
}

/// The text of the retained history rows, oldest first.
fn history(grid: &TerminalGrid) -> Vec<String> {
    grid.all_main_rows_slow()[..grid.max_scrollback_offset()]
        .iter()
        .map(|row| row_text(row, grid.width()).trim_end().to_owned())
        .collect()
}

fn screen(grid: &TerminalGrid) -> Vec<String> {
    grid.viewport_rows()
        .iter()
        .map(|row| row_text(row, grid.width()).trim_end().to_owned())
        .collect()
}

/// What apt writes with its progress bar on: a region above the last row, package lines in it,
/// the bar redrawn after each, and at the end the region reset and the bar erased.
#[test]
fn apt_output_above_its_progress_bar_is_kept_whole() {
    const ROWS: usize = 8;
    let mut output = format!("$ apt install\r\n\n\x1b7\x1b[0;{}r\x1b8\x1b[1A", ROWS - 1);
    let mut expected = vec!["$ apt install".to_owned()];
    for package in 0..30 {
        let line = format!("Unpacking package-{package} ...");
        write!(
            output,
            "{line}\r\n\x1b7\x1b[{ROWS};0f\x1b[42m\x1b[30mProgress: [{:3}%]\x1b[49m\x1b[39m [#..] \x1b8",
            package * 100 / 30
        )
        .unwrap();
        expected.push(line);
    }
    write!(output, "\x1b7\x1b[0;{ROWS}r\x1b8\x1b[J$ ").unwrap();
    expected.push("$".to_owned());
    // A program's output arrives split anywhere.
    for size in [1, 13, output.len()] {
        let mut stream =
            TerminalGridStream::new(40, u16::try_from(ROWS).unwrap(), GridLimits::default())
                .unwrap();
        for chunk in output.as_bytes().chunks(size) {
            stream.process(chunk);
        }
        let text = content_text(stream.grid());
        let lines: Vec<&str> = text.trim_end().lines().map(str::trim_end).collect();
        assert_eq!(lines, expected, "in pieces of {size}");
    }
}

#[test]
fn every_way_of_scrolling_the_region_saves_the_top_line() {
    for (name, scroll) in [
        ("LF", &b"\x1b[3;1H\n"[..]),
        ("IND", b"\x1b[3;1H\x1bD"),
        ("NEL", b"\x1b[3;1H\x1bE"),
        ("SU", b"\x1b[S"),
        ("wrap", b"\x1b[3;1Hccccccd"),
        ("wide wrap", "\x1b[3;1Hccccc界".as_bytes()),
    ] {
        let mut grid = grid(6, 4, b"a\r\nb\r\nc\r\nfixed\x1b[1;3r");
        grid.process(scroll);
        assert_eq!(history(&grid), ["a"], "{name}");
        assert_eq!(grid.total_scrolled_rows(), 1, "{name}");
        assert_eq!(screen(&grid)[0], "b", "{name}");
        assert_eq!(screen(&grid)[3], "fixed", "{name}");
    }
}

#[test]
fn su_saves_as_many_rows_as_leave() {
    let lines = b"a\r\nb\r\nc\r\nd";
    // Without a region, within one, and by more rows than one has.
    let mut whole = grid(6, 4, lines);
    whole.process(b"\x1b[2S");
    assert_eq!(history(&whole), ["a", "b"]);
    assert_eq!(screen(&whole), ["c", "d", "", ""]);

    let mut region = grid(6, 4, lines);
    region.process(b"\x1b[1;3r\x1b[2S");
    assert_eq!(history(&region), ["a", "b"]);
    assert_eq!(screen(&region), ["c", "", "", "d"]);

    let mut beyond = grid(6, 4, lines);
    beyond.process(b"\x1b[1;3r\x1b[99S");
    assert_eq!(history(&beyond), ["a", "b", "c"]);
    assert_eq!(beyond.total_scrolled_rows(), 3);
    assert_eq!(screen(&beyond), ["", "", "", "d"]);
}

/// DL on the first row saves the lines it deletes, as xterm does, within a region or not.
#[test]
fn lines_deleted_from_the_first_row_are_saved() {
    let lines = b"a\r\nb\r\nc\r\nd";
    let mut whole = grid(6, 4, lines);
    whole.process(b"\x1b[1;1H\x1b[2M");
    assert_eq!(history(&whole), ["a", "b"]);
    assert_eq!(screen(&whole), ["c", "d", "", ""]);

    let mut region = grid(6, 4, lines);
    region.process(b"\x1b[1;3r\x1b[1;1H\x1b[M");
    assert_eq!(history(&region), ["a"]);
    assert_eq!(region.total_scrolled_rows(), 1);
    assert_eq!(screen(&region), ["b", "c", "", "d"]);
}

#[test]
fn other_scrolls_save_nothing() {
    for (name, bytes) in [
        ("lower region, LF", &b"\x1b[2;3r\x1b[3;1H\n\n"[..]),
        ("lower region, SU", b"\x1b[2;3r\x1b[2S"),
        ("alternate screen, LF", b"\x1b[?1049h\x1b[1;3r\x1b[3;1H\n\n"),
        (
            "alternate screen, SU",
            b"\x1b[?1049h\x1b[2S\x1b[1;3r\x1b[2S",
        ),
        ("lines deleted lower down", b"\x1b[1;3r\x1b[2;1H\x1b[2M"),
        (
            "alternate screen, deleted lines",
            b"\x1b[?1049h\x1b[1;1H\x1b[2M\x1b[1;3r\x1b[1;1H\x1b[2M",
        ),
        ("reverse index", b"\x1b[1;3r\x1b[1;1H\x1bM"),
    ] {
        let mut grid = grid(6, 4, b"a\r\nb\r\nc\r\nd");
        grid.process(bytes);
        grid.process(b"\x1b[?1049l");
        assert_eq!(history(&grid), [""; 0], "{name}");
        assert_eq!(grid.total_scrolled_rows(), 0, "{name}");
    }
}

/// A line wrapped at the region's last row stays one line, whether part or all of it is in
/// history.
#[test]
fn a_wrapped_line_crossing_into_history_stays_one_line() {
    let mut grid = grid(4, 4, b"\x1b[4;1Hbar\x1b[1;3r\x1b[3;1Habcdefghijklmn");
    assert_eq!(history(&grid), ["", "", "abcd"]);
    assert_eq!(screen(&grid), ["efgh", "ijkl", "mn", "bar"]);
    assert!(content_text(&grid).contains("abcdefghijklmn\n"));
    grid.process(b"\r\nx\r\ny\r\nz");
    assert_eq!(screen(&grid), ["x", "y", "z", "bar"]);
    grid.resize(20, 4).unwrap();
    assert!(history(&grid).contains(&"abcdefghijklmn".to_owned()));
}

/// A line that ran on into the row below the region ends where the region scrolls away from it,
/// and does not join the output after it.
#[test]
fn a_line_running_on_below_the_region_is_cut_when_it_scrolls_away() {
    for (name, scroll) in [
        ("LF", &b"\x1b[3;1H\n"[..]),
        ("SU", b"\x1b[3;1H\x1b[S"),
        ("DL on the first row", b"\x1b[1;1H\x1b[M\x1b[3;1H"),
        ("DL lower down", b"\x1b[2;1H\x1b[M\x1b[3;1H"),
        ("LF in a lower region", b"\x1b[2;3r\x1b[3;1H\n"),
        ("SU in a lower region", b"\x1b[2;3r\x1b[S\x1b[3;1H"),
    ] {
        let mut grid = grid(4, 4, b"1\r\n2\r\nabcdefg\x1b[1;3r");
        grid.process(scroll);
        grid.process(b"new\x1b[r\x1b[4;1H\n\n\n\n");
        let text = content_text(&grid);
        assert!(text.contains("abcd\nnew\n"), "{name}: {text:?}");
    }
}

/// Rows of the region keep their absolute line numbers, which selections name.
#[test]
fn absolute_line_numbers_follow_the_region_rows() {
    let mut grid = grid(6, 5, b"a\r\nb\r\nc\r\nd\r\nfixed\x1b[1;4r\x1b[4;1H");
    let line = |grid: &TerminalGrid, text: &str| {
        let index = grid
            .all_main_rows_slow()
            .iter()
            .position(|row| row_text(row, 6).trim_end() == text)
            .unwrap();
        grid.total_scrolled_rows() - grid.max_scrollback_offset() as u64 + index as u64
    };
    let before = ["a", "b", "c", "d"].map(|text| line(&grid, text));
    grid.process(b"\n\n\x1b[S");
    assert_eq!(before, ["a", "b", "c", "d"].map(|text| line(&grid, text)));
}

#[test]
fn region_history_is_evicted_beyond_the_limit() {
    for scrollback_rows in [0, 2] {
        let mut grid = TerminalGrid::new(6, 4, GridLimits { scrollback_rows }).unwrap();
        grid.collect_evicted_text(true);
        grid.process(b"\x1b[4;1Hfixed\x1b[1;3r\x1b[1;1Ha\r\nb\r\nc\r\nd\r\ne\r\nf\x1b[2S");
        assert_eq!(grid.total_scrolled_rows(), 5);
        assert_eq!(history(&grid), ["d", "e"][..scrollback_rows]);
        assert!(grid.history_truncated());
        let evicted = grid.take_evicted_text();
        let expected = ["a\nb\nc\nd\ne\n", "a\nb\nc\n"][usize::from(scrollback_rows > 0)];
        assert_eq!(evicted, expected);
    }
}
