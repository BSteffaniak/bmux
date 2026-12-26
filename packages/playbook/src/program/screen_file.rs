//! A pane's whole screen as a file that a playbook keeps and compares with:
//! its size, cursor, text and every styled run, to be read and edited as text.
//!
//! ```text
//! size 80x24
//! cursor 2,14
//! screen alternate
//! |first row
//! |second row
//! style 0 0-79 inverse
//! ```
//!
//! Rows and columns count from 0, as in `assert-cursor`. Blank rows at the end
//! are left out, and so are lines that start with `#`.

use std::fmt::Write as _;

use bmux_terminal_grid::GridSnapshot;

use crate::drive::observe::{cells, describe_style};

/// The screen in the form of a file.
pub fn write(snapshot: &GridSnapshot) -> String {
    let cursor = if snapshot.cursor.visible {
        format!("{},{}", snapshot.cursor.row, snapshot.cursor.col)
    } else {
        "hidden".to_owned()
    };
    let screen = if snapshot.mode == "alternate" {
        "alternate"
    } else {
        "main"
    };
    let mut file = format!(
        "size {}x{}\ncursor {cursor}\nscreen {screen}\n",
        snapshot.width, snapshot.height
    );
    let rows = cells(snapshot);
    let texts = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|(text, _)| text.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    let used = texts
        .iter()
        .rposition(|text| !text.trim_end().is_empty())
        .map_or(0, |last| last + 1);
    for text in &texts[..used] {
        file.push('|');
        file.push_str(text.trim_end());
        file.push('\n');
    }
    for (index, row) in rows.iter().enumerate() {
        let mut col = 0;
        while col < row.len() {
            let id = row[col].1;
            let start = col;
            while row.get(col).is_some_and(|cell| cell.1 == id) {
                col += 1;
            }
            let style = usize::try_from(id)
                .ok()
                .and_then(|id| snapshot.styles.get(id))
                .copied()
                .unwrap_or_default();
            let style = describe_style(style);
            if style != "default" {
                // Writing to a string cannot fail.
                let _ = writeln!(file, "style {index} {start}-{} {style}", col - 1);
            }
        }
    }
    file
}

/// What a file says, without its comments and trailing blanks.
fn significant(file: &str) -> Vec<&str> {
    file.lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect()
}

/// The first line where the screen is not as the file says: what the file has
/// there and what the screen has.
pub fn first_difference<'a>(expected: &'a str, actual: &'a str) -> Option<(&'a str, &'a str)> {
    let (expected, actual) = (significant(expected), significant(actual));
    (0..expected.len().max(actual.len()))
        .map(|index| {
            (
                expected.get(index).copied().unwrap_or("nothing"),
                actual.get(index).copied().unwrap_or("nothing"),
            )
        })
        .find(|(expected, actual)| expected != actual)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(bytes: &str) -> String {
        let limits = bmux_terminal_grid::GridLimits::default();
        let mut stream = bmux_terminal_grid::TerminalGridStream::new(10, 4, limits).unwrap();
        stream.process(bytes.as_bytes());
        write(&stream.snapshot(0, 4))
    }

    #[test]
    fn a_file_holds_text_cursor_mode_and_styles() {
        assert_eq!(
            screen("\x1b[?1049h\x1b[H漢 \x1b[1;31mred\x1b[0m\r\n\r\n  x\x1b[44m \x1b[0m"),
            "\
size 10x4
cursor 2,4
screen alternate
|漢 red
|
|  x
style 0 3-5 bold fg=red
style 2 3-3 bg=blue
"
        );
        assert!(screen("\x1b[?25l").contains("cursor hidden\nscreen main"));
    }

    #[test]
    fn comments_and_line_endings_do_not_matter_but_the_rest_does() {
        let actual = screen("one\r\ntwo");
        let kept = format!("# kept\r\n{}", actual.replace('\n', "\r\n"));
        assert_eq!(first_difference(&kept, &actual), None);
        assert_eq!(
            first_difference(&kept, &screen("one\r\ntwo\x1b[2;1H\x1b[1mt")),
            Some(("cursor 1,3", "cursor 1,1"))
        );
        assert_eq!(
            first_difference(&actual, &screen("one\r\ntwo\r\n!\x1b[2;4H")),
            Some(("nothing", "|!"))
        );
    }
}
