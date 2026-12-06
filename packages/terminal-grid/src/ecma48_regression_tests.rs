//! Regression tests for erase fill, IL/DL cursor homing, wide characters at
//! the right margin, and the ECMA-48 relative-motion and tab-stop sequences
//! (HPR/HPB/VPR/VPB, CHT/CBT).

use crate::{Color, GridLimits, Style, TerminalGridStream};

const WIDTH: u16 = 20;
const HEIGHT: u16 = 6;
/// The last column of a [`WIDTH`]-wide grid, zero-based.
const LAST_COL: usize = WIDTH as usize - 1;
/// The last row of a [`HEIGHT`]-tall grid, zero-based.
const LAST_ROW: usize = HEIGHT as usize - 1;
/// A count larger than any distance on the grid, to hit the margins.
const PAST_ANY_MARGIN: &str = "99";
const ERASE_BG: Color = Color::Indexed(4);
/// The spacing of the default tab stops.
const TAB_WIDTH: usize = 8;

fn stream() -> TerminalGridStream {
    TerminalGridStream::new(WIDTH, HEIGHT, GridLimits::default()).unwrap()
}

fn fed(bytes: &[u8]) -> TerminalGridStream {
    let mut stream = stream();
    stream.process(bytes);
    stream
}

fn cursor(stream: &TerminalGridStream) -> (usize, usize) {
    let cursor = stream.grid().cursor();
    (cursor.row, cursor.col)
}

fn cell_style(stream: &TerminalGridStream, row: usize, col: usize) -> Style {
    let rows = stream.grid().viewport_rows();
    rows[row]
        .cells()
        .get(col)
        .map_or_else(Style::default, |cell| {
            stream.grid().palette().get(cell.style())
        })
}

fn cell_text(stream: &TerminalGridStream, row: usize, col: usize) -> String {
    let rows = stream.grid().viewport_rows();
    rows[row]
        .cells()
        .get(col)
        .map_or_else(String::new, |cell| cell.text().to_owned())
}

/// One cursor-motion case: the bytes fed to a fresh grid and the zero-based
/// `(row, col)` the cursor must land on.
struct Motion {
    name: &'static str,
    bytes: String,
    cursor: (usize, usize),
}

fn motion(name: &'static str, bytes: impl Into<String>, cursor: (usize, usize)) -> Motion {
    Motion {
        name,
        bytes: bytes.into(),
        cursor,
    }
}

fn assert_motions(motions: &[Motion]) {
    for case in motions {
        let stream = fed(case.bytes.as_bytes());
        assert_eq!(cursor(&stream), case.cursor, "{}", case.name);
    }
}

/// The text of [`WIDTH`] characters, leaving the cursor in the last column
/// with a wrap pending.
fn full_row() -> String {
    "w".repeat(usize::from(WIDTH))
}

#[test]
fn relative_motion_sequences_move_by_their_count_and_stop_at_the_margins() {
    assert_motions(&[
        motion("HPR default", "\x1b[2;3H\x1b[a", (1, 3)),
        motion("HPR count", "\x1b[2;3H\x1b[4a", (1, 6)),
        motion(
            "HPR right margin",
            format!("\x1b[2;3H\x1b[{PAST_ANY_MARGIN}a"),
            (1, LAST_COL),
        ),
        motion("HPB default", "\x1b[2;10H\x1b[j", (1, 8)),
        motion("HPB count", "\x1b[2;10H\x1b[4j", (1, 5)),
        motion(
            "HPB left margin",
            format!("\x1b[2;10H\x1b[{PAST_ANY_MARGIN}j"),
            (1, 0),
        ),
        motion("VPR default", "\x1b[2;3H\x1b[e", (2, 2)),
        motion("VPR count", "\x1b[2;3H\x1b[2e", (3, 2)),
        motion(
            "VPR bottom margin",
            format!("\x1b[2;3H\x1b[{PAST_ANY_MARGIN}e"),
            (LAST_ROW, 2),
        ),
        motion("VPB default", "\x1b[4;3H\x1b[k", (2, 2)),
        motion("VPB count", "\x1b[4;3H\x1b[2k", (1, 2)),
        motion(
            "VPB top margin",
            format!("\x1b[4;3H\x1b[{PAST_ANY_MARGIN}k"),
            (0, 2),
        ),
    ]);
}

#[test]
fn tab_sequences_follow_default_stops() {
    assert_motions(&[
        motion("CHT default", "\x1b[1;1H\x1b[I", (0, TAB_WIDTH)),
        motion("CHT count", "\x1b[1;1H\x1b[2I", (0, 2 * TAB_WIDTH)),
        motion(
            "CHT stops at the right margin",
            format!("\x1b[1;1H\x1b[{PAST_ANY_MARGIN}I"),
            (0, LAST_COL),
        ),
        motion("CBT default", "\x1b[1;19H\x1b[Z", (0, 2 * TAB_WIDTH)),
        motion("CBT from a stop", "\x1b[1;17H\x1b[Z", (0, TAB_WIDTH)),
        motion("CBT count", "\x1b[1;19H\x1b[2Z", (0, TAB_WIDTH)),
        motion(
            "CBT stops at the left margin",
            format!("\x1b[1;19H\x1b[{PAST_ANY_MARGIN}Z"),
            (0, 0),
        ),
    ]);
}

#[test]
fn tab_sequences_follow_stops_set_by_hts_and_cleared_by_tbc() {
    // Clear every stop, then set stops in columns 6 and 13 (one-based).
    let stops = "\x1b[3g\x1b[1;6H\x1bH\x1b[1;13H\x1bH";
    assert_motions(&[
        motion("CHT custom", format!("{stops}\x1b[1;1H\x1b[I"), (0, 5)),
        motion(
            "CHT custom count",
            format!("{stops}\x1b[1;1H\x1b[2I"),
            (0, 12),
        ),
        motion(
            "CHT past the last custom stop",
            format!("{stops}\x1b[1;1H\x1b[3I"),
            (0, LAST_COL),
        ),
        motion("CBT custom", format!("{stops}\x1b[1;20H\x1b[Z"), (0, 12)),
        motion(
            "CBT custom count",
            format!("{stops}\x1b[1;20H\x1b[2Z"),
            (0, 5),
        ),
        motion(
            "CHT after TBC 0 cleared one stop",
            format!("{stops}\x1b[1;13H\x1b[g\x1b[1;1H\x1b[2I"),
            (0, LAST_COL),
        ),
        motion(
            "CBT after TBC 3 cleared every stop",
            format!("{stops}\x1b[3g\x1b[1;20H\x1b[Z"),
            (0, 0),
        ),
    ]);
}

#[test]
fn relative_motion_and_tab_sequences_clear_a_pending_wrap() {
    // The full row is on the second row, so VPB has room to move up. Were the
    // wrap still pending, `X` would land in the first column of the next row.
    for (name, sequence, x_at) in [
        ("HPR", "\x1b[a", (1, LAST_COL)),
        ("HPB", "\x1b[j", (1, LAST_COL - 1)),
        ("VPR", "\x1b[e", (2, LAST_COL)),
        ("VPB", "\x1b[k", (0, LAST_COL)),
        ("CHT", "\x1b[I", (1, LAST_COL)),
        ("CBT", "\x1b[Z", (1, 2 * TAB_WIDTH)),
    ] {
        let stream = fed(format!("\r\n{}{sequence}X", full_row()).as_bytes());
        assert_eq!(cell_text(&stream, x_at.0, x_at.1), "X", "{name}");
    }
}

#[test]
fn erase_fill_keeps_only_the_background() {
    let erase_only_bg = Style {
        bg: Some(ERASE_BG),
        ..Style::default()
    };
    // Every attribute and an fg are active, inverse among them: none of them
    // may reach the erased cells.
    let sgr = "\x1b[1;2;3;4;7;8;9;31;44m";
    for (name, erase, col) in [
        ("EL", "\x1b[1;5H\x1b[K", 4),
        ("ECH", "\x1b[1;5H\x1b[3X", 4),
        ("ED", "\x1b[1;5H\x1b[J", 4),
    ] {
        let stream = fed(format!("{}{sgr}{erase}", full_row()).as_bytes());
        assert_eq!(cell_style(&stream, 0, col), erase_only_bg, "{name}");
    }
}

#[test]
fn insert_and_delete_line_move_the_cursor_to_the_first_column() {
    for (name, sequence) in [("IL", "\x1b[L"), ("DL", "\x1b[M")] {
        let stream = fed(format!("top\x1b[2;5H{sequence}").as_bytes());
        assert_eq!(cursor(&stream), (1, 0), "{name}");
    }
}

#[test]
fn wide_character_that_does_not_fit_clears_the_last_cell_with_the_current_style() {
    // The row is full, then the cursor goes back to its last column; the
    // wide character cannot fit there, so it wraps and blanks that cell.
    let wide = "表";
    let stream = fed(format!("{}\x1b[1;{WIDTH}H\x1b[44m{wide}", full_row()).as_bytes());
    let blank = cell_text(&stream, 0, LAST_COL);
    assert!(
        blank.is_empty() || blank == " ",
        "the leftover cell still shows {blank:?}"
    );
    assert_eq!(cell_style(&stream, 0, LAST_COL).bg, Some(ERASE_BG));
    assert!(stream.grid().viewport_rows()[0].wrapped());
    assert_eq!(cell_text(&stream, 1, 0), wide);
}
