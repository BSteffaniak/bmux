use bmux_terminal_grid::{GridLimits, TerminalGrid};

use super::*;

/// Where each of `count` motions from `from` ends, in 10 columns and with no more rows.
fn walks(text: &str, motion: WordMotion, from: Position, count: usize) -> Vec<Position> {
    let height = u16::try_from(text.split("\r\n").count() + 4).unwrap();
    let mut grid = TerminalGrid::new(10, height, GridLimits::default()).unwrap();
    grid.process(text.as_bytes());
    let mut shown = grid.viewport_rows();
    // Up to the row the text ends in: blank rows after it are words of their own.
    shown.truncate(grid.cursor().row + 1);
    let rows = Rows {
        shown: &shown,
        base: ScrollbackViewportBase::from_scrolled_rows(0, 0),
        width: 10,
    };
    let mut at = from;
    let mut ends = Vec::new();
    for _ in 0..count {
        let mut walk = Walk::new(motion, at, &rows).unwrap();
        at = walk.go(&rows).unwrap_or_else(|| walk.stop());
        ends.push(at);
    }
    ends
}

#[test]
fn words_end_at_blanks_at_other_characters_and_at_rows() {
    //          0123456789
    let text = "fo_o  ba-r\r\n  x\r\n\r\ny";
    let starts = [(0, 6), (0, 8), (0, 9), (1, 2), (2, 0), (3, 0)];
    assert_eq!(walks(text, WordMotion::Next, (0, 0), 6), starts);
    // The end of the last row has no next word.
    assert_eq!(walks(text, WordMotion::Next, (3, 0), 1), [(3, 0)]);

    let mut back = starts;
    back.reverse();
    assert_eq!(
        walks(text, WordMotion::Previous, (3, 0), 6),
        [&back[1..], &[(0, 0)]].concat()
    );
    assert_eq!(
        walks(text, WordMotion::End, (0, 0), 5),
        [(0, 3), (0, 7), (0, 8), (0, 9), (1, 2)]
    );
    // From within a word to its own ends.
    assert_eq!(walks(text, WordMotion::End, (0, 1), 1), [(0, 3)]);
    assert_eq!(walks(text, WordMotion::Previous, (0, 2), 1), [(0, 0)]);
}

#[test]
fn a_word_goes_on_where_its_row_wraps() {
    let text = "a bcdefghijklmn op";
    assert_eq!(walks(text, WordMotion::Next, (0, 0), 2), [(0, 2), (1, 6)]);
    assert_eq!(walks(text, WordMotion::End, (0, 2), 1), [(1, 4)]);
    assert_eq!(walks(text, WordMotion::Previous, (1, 3), 1), [(0, 2)]);
}

#[test]
fn wide_characters_and_marks_are_part_of_their_words() {
    // The fifth wide character does not fit after `a` and goes to the next row.
    let text = "a界界界界界 cafe\u{301}s!";
    assert_eq!(walks(text, WordMotion::Next, (0, 0), 2), [(1, 3), (1, 8)]);
    assert_eq!(walks(text, WordMotion::End, (0, 0), 1), [(1, 0)]);
    // From the second half of one, too.
    assert_eq!(walks(text, WordMotion::Previous, (1, 1), 1), [(0, 0)]);
}
