use super::*;
use crate::{GridLimits, TerminalGridStream};

fn grid(width: u16, height: u16, output: &str) -> TerminalGrid {
    let limits = GridLimits {
        scrollback_rows: 200_000,
    };
    let mut stream = TerminalGridStream::new(width, height, limits).unwrap();
    stream.process(output.as_bytes());
    stream.grid().clone()
}

/// Search all of `grid` in steps of `work` bytes and `max` matches, newest first.
fn search_in_steps(
    grid: &TerminalGrid,
    numbering: SearchNumbering,
    text: &str,
    (work, max): (usize, usize),
) -> Vec<SearchMatch> {
    let text = SearchText::new(text, SearchText::smart_case(text)).unwrap();
    let mut matches = Vec::new();
    let mut before = None;
    loop {
        let step = grid.search_chunk(numbering, before, work).find(&text, max);
        assert!(step.matches.len() <= max);
        matches.extend(step.matches);
        let Some(next) = step.next else {
            break;
        };
        assert!(before.is_none_or(|before| next < before), "steps go on");
        before = Some(next);
    }
    assert!(matches.is_sorted_by(|newer, older| newer.start > older.start));
    matches
}

/// The row the history begins in, as matches count them.
fn first_row(grid: &TerminalGrid) -> i64 {
    let end = grid.total_scrolled_rows() + grid.height() as u64;
    end.cast_signed() - i64::try_from(grid.main_row_count()).unwrap()
}

/// The rows and columns `text` takes, oldest first: `(row, column, end row, end column)`.
fn rows(grid: &TerminalGrid, text: &str) -> Vec<(i64, usize, i64, usize)> {
    let all = (usize::MAX, usize::MAX);
    let whole = search_in_steps(grid, SearchNumbering::Lifetime, text, all);
    for limits in [(1, usize::MAX), (usize::MAX, 1), (100, 2)] {
        let steps = search_in_steps(grid, SearchNumbering::Lifetime, text, limits);
        assert_eq!(steps, whole, "{limits:?}");
    }
    let count = grid.main_row_count();
    let places = grid.row_places(0, count);
    assert_eq!(places.len(), count);
    for (offset, rows) in [(0, 1), (1, 1), (1, 3), (count / 2, 2)] {
        let end = count - offset.min(count);
        let window = &places[end.saturating_sub(rows)..end];
        assert_eq!(grid.row_places(offset, rows), window, "{offset} {rows}");
    }
    let row_of = |place: SearchPlace| {
        let row = places.partition_point(|start| *start <= place) - 1;
        assert_eq!(places[row].line, place.line);
        (
            i64::try_from(row).unwrap(),
            place.column - places[row].column,
        )
    };
    let first = first_row(grid);
    whole
        .iter()
        .rev()
        .map(|found| {
            let (row, column) = row_of(found.start);
            assert_eq!(found.row, first + row);
            let (end_row, last) = row_of(SearchPlace {
                column: found.end.column - 1,
                ..found.end
            });
            (row, column, end_row, last + 1)
        })
        .collect()
}

#[test]
fn history_and_screen_are_searched() {
    let grid = grid(20, 2, "one foo\r\ntwo\r\nfoo foo\r\nfour\r\nfoo");
    assert_eq!(
        rows(&grid, "foo"),
        [(0, 4, 0, 7), (2, 0, 2, 3), (2, 4, 2, 7), (4, 0, 4, 3)]
    );
    assert_eq!(rows(&grid, "five"), []);
    assert_eq!(SearchText::new("", true), None);
}

#[test]
fn case_matters_only_when_the_text_has_upper_case() {
    let grid = grid(20, 1, "Foo foo FOO\r\nÉté ÉTÉ\r\n");
    assert_eq!(rows(&grid, "foo").len(), 3);
    assert_eq!(rows(&grid, "Foo"), [(0, 0, 0, 3)]);
    assert_eq!(rows(&grid, "été").len(), 2);
    assert_eq!(rows(&grid, "Été"), [(1, 0, 1, 3)]);
}

#[test]
fn soft_wrapped_rows_are_one_text() {
    // On the screen, in history, and with its start in history and its end on the screen.
    for (height, after) in [(4, ""), (1, "\r\nx"), (1, "")] {
        let grid = grid(5, height, &format!("abcdefghijklm{after}"));
        assert_eq!(rows(&grid, "defghijk"), [(0, 3, 2, 1)], "{height} {after}");
        // To the edge and no further.
        assert_eq!(rows(&grid, "de"), [(0, 3, 0, 5)]);
        assert_eq!(rows(&grid, "f"), [(1, 0, 1, 1)]);
    }
    let grid = grid(5, 1, "abcde\r\nfgh\r\n");
    assert_eq!(rows(&grid, "def"), [], "a line break is not a wrap");
}

#[test]
fn wide_characters_are_found_whole() {
    for (height, after) in [(4, ""), (1, "\r\nx"), (1, "")] {
        // The third one does not fit in the first row, whose last column stays blank.
        let grid = grid(5, height, &format!("世界中国 世 界{after}"));
        assert_eq!(rows(&grid, "界中"), [(0, 2, 1, 2)], "{height} {after}");
        assert_eq!(rows(&grid, "世界中国"), [(0, 0, 1, 4)]);
        assert_eq!(rows(&grid, "国 世"), [(1, 2, 2, 2)]);
        assert_eq!(rows(&grid, "世界"), [(0, 0, 0, 4)], "a space is a space");
    }
}

#[test]
fn combining_marks_match_in_either_spelling() {
    let grid = grid(
        30,
        1,
        "cafe\u{301}s caf\u{e9}s cafes\r\n한국\r\n\u{2764}\u{fe0f}x\r\n",
    );
    for text in ["caf\u{e9}s", "cafe\u{301}s", "CAF\u{c9}"] {
        assert_eq!(
            rows(&grid, text).len(),
            usize::from(text != "CAF\u{c9}") * 2
        );
    }
    assert_eq!(rows(&grid, "cafes").len(), 3);
    assert_eq!(
        rows(&grid, "cafe"),
        [(0, 0, 0, 4), (0, 6, 0, 10), (0, 12, 0, 16)]
    );
    // A syllable is not its first letters.
    assert_eq!(rows(&grid, "하"), []);
    assert_eq!(rows(&grid, "한국"), [(1, 0, 1, 4)]);
    assert_eq!(rows(&grid, "\u{2764}x").len(), 1);
}

#[test]
fn lines_are_numbered_as_captures_number_them() {
    let grid = grid(5, 2, "abcdefg\r\n世界中国\r\nxyzxyzxyz");
    for text in ["fg", "中", "xyz", "zx"] {
        let found = search_in_steps(&grid, SearchNumbering::Held, text, (1, 1));
        assert_ne!(found, [], "{text}");
        for found in found {
            let line = usize::try_from(found.start.line).unwrap();
            let (row, _) = grid
                .captured_anchor_at_width(line, found.start.column, 5, &mut usize::MAX.clone())
                .unwrap();
            assert_eq!(i64::try_from(row).unwrap(), found.row, "{text}");
            assert_eq!(found.end.line, found.start.line);
        }
    }
}

#[test]
fn output_between_steps_does_not_move_the_search() {
    let limits = GridLimits {
        scrollback_rows: 50,
    };
    let mut stream = TerminalGridStream::new(10, 2, limits).unwrap();
    for line in 0..40 {
        stream.process(format!("hit {line}\r\n").as_bytes());
    }
    let text = SearchText::new("hit", true).unwrap();
    let mut found = Vec::new();
    let mut before = None;
    loop {
        let chunk = stream
            .grid()
            .search_chunk(SearchNumbering::Lifetime, before, 300);
        let step = chunk.find(&text, usize::MAX);
        found.extend(step.matches.iter().map(|found| found.start.line));
        before = step.next;
        if before.is_none() {
            break;
        }
        stream.process(b"more\r\n");
    }
    assert_eq!(found, (0..40).rev().collect::<Vec<_>>());
    assert_eq!(stream.grid().search_oldest_line(), 0);

    // What was evicted meanwhile is not searched, and nothing is found twice.
    stream.process("more\r\n".repeat(60).as_bytes());
    let oldest = stream.grid().search_oldest_line();
    assert!(oldest > 0);
    let step = stream
        .grid()
        .search_chunk(
            SearchNumbering::Lifetime,
            Some(SearchPlace {
                line: oldest,
                column: 0,
            }),
            300,
        )
        .find(&text, usize::MAX);
    assert_eq!((step.matches.len(), step.next), (0, None));
}

/// A wrapped line that ends in blanks takes fewer rows once it is history. The rows before it are
/// numbered otherwise then, but every line keeps its name.
#[test]
fn a_padded_line_completed_between_steps_does_not_move_the_search() {
    let limits = GridLimits {
        scrollback_rows: 10_000,
    };
    for height in [2, 6] {
        let mut stream = TerminalGridStream::new(10, height, limits).unwrap();
        for line in 0..3000 {
            stream.process(format!("hit {line}\r\n").as_bytes());
        }
        let text = SearchText::new("hit", true).unwrap();
        assert_eq!(first_row(stream.grid()), 0);
        let (mut found, mut before) = (Vec::new(), None);
        loop {
            let step = stream
                .grid()
                .search_chunk(SearchNumbering::Lifetime, before, 4096)
                .find(&text, usize::MAX);
            found.extend(step.matches.iter().map(|found| found.start.line));
            before = step.next;
            if before.is_none() {
                break;
            }
            let padded = format!("x{}\r\n", " ".repeat(35));
            stream.process(padded.repeat(usize::from(height)).as_bytes());
        }
        assert!(first_row(stream.grid()) > 0, "rows were renumbered");
        assert_eq!(found, (0..3000).rev().collect::<Vec<_>>());
        // Asked for again by its place, a match tells the row it is in now.
        let place = SearchPlace {
            line: 1234,
            column: 1,
        };
        let step = stream
            .grid()
            .search_chunk(SearchNumbering::Lifetime, Some(place), 1)
            .find(&text, 1);
        assert_eq!(step.matches[0].start.line, 1234);
        assert_eq!(step.matches[0].row, first_row(stream.grid()) + 1234);
    }
}

/// A narrower grid wraps its history into more rows than ever scrolled: the oldest are below zero.
#[test]
fn a_narrowed_history_keeps_its_rows_apart() {
    let mut stream = TerminalGridStream::new(40, 4, GridLimits::default()).unwrap();
    for line in 0..1000 {
        stream.process(format!("hit {line:031}\r\n").as_bytes());
    }
    stream.resize(10, 4).unwrap();
    let grid = stream.grid();
    assert!(grid.main_row_count() as u64 > 3 * grid.total_scrolled_rows());
    let found = rows(grid, "hit");
    assert_eq!(found.len(), 1000);
    for (line, found) in found.into_iter().enumerate() {
        let row = i64::try_from(4 * line).unwrap();
        assert_eq!(found, (row, 0, row, 3));
        // As far from the last row as the view has to be scrolled to end there.
        let last = grid.main_row_count() - 1;
        let shown = grid.display_rows(last - 4 * line, 4);
        assert_eq!(
            crate::row_text(shown.last().unwrap(), 10).trim_end(),
            "hit 000000"
        );
    }
}

/// The blank rows at the end of a line that goes on into the screen are not shown.
#[test]
fn rows_above_a_padded_line_keep_their_lines() {
    let mut stream = TerminalGridStream::new(10, 4, GridLimits::default()).unwrap();
    for line in 0..8 {
        stream.process(format!("hit {line}\r\n").as_bytes());
    }
    stream.process(format!("x{}|", " ".repeat(35)).as_bytes());
    for line in 0..=6 {
        let grid = stream.grid();
        let count = grid.main_row_count();
        let shown = grid.display_rows(0, count.max(4));
        let places = grid.row_places(0, count);
        for (row, place) in shown[shown.len() - count..].iter().zip(places) {
            let text = crate::row_text(row, 10);
            match text.trim_end().strip_prefix("hit ") {
                Some(number) => assert_eq!(place.line.to_string(), number),
                None => assert!(place.line >= 8, "{text:?} is line {}", place.line),
            }
        }
        assert_eq!(rows(grid, "hit").len(), 8);
        assert_eq!(rows(grid, "|").len(), 1);
        stream.process(format!("\r\nend {line}").as_bytes());
    }
}

/// Lines are numbered on, whatever drops them.
#[test]
fn dropped_lines_leave_their_numbers() {
    let printing =
        |scrollback_rows| TerminalGridStream::new(10, 2, GridLimits { scrollback_rows }).unwrap();
    let line_of = |stream: &TerminalGridStream, text: &str| {
        let all = (usize::MAX, usize::MAX);
        search_in_steps(stream.grid(), SearchNumbering::Lifetime, text, all)[0]
            .start
            .line
    };
    let mut stream = printing(5);
    stream.process(b"1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n8\r\n9\r\nlast");
    assert_eq!((line_of(&stream, "9"), line_of(&stream, "last")), (8, 9));
    stream.process(b"\x1b[3J");
    assert_eq!((line_of(&stream, "9"), line_of(&stream, "last")), (8, 9));
    stream.process(b"\x1bcnew");
    assert!(line_of(&stream, "new") > 9);

    let mut stream = printing(0);
    stream.process(b"1\r\n2\r\n3\r\n4");
    assert_eq!(line_of(&stream, "4"), 3);
}

#[test]
fn a_full_history_is_searched_in_bounded_steps() {
    use std::fmt::Write as _;
    let mut output = String::from("needle\r\n");
    for line in 0..150_000 {
        writeln!(output, "line {line} of the output of a long build\r").unwrap();
    }
    let grid = grid(80, 24, &output);
    let text = SearchText::new("needle", true).unwrap();
    let (mut before, mut steps) = (None, 0);
    loop {
        let chunk = grid.search_chunk(SearchNumbering::Lifetime, before, 64 * 1024);
        assert!(chunk.lines.len() <= 24 + 64 * 1024 / LINE_WORK);
        let step = chunk.find(&text, 1000);
        steps += 1;
        if step.next.is_none() {
            break;
        }
        before = step.next;
    }
    assert!(steps > 50, "{steps}");
}

#[test]
fn one_screen_is_searched_alone() {
    let screen = grid(5, 3, "abcdefgh\r\ncde");
    let chunk = SearchChunk::from_rows(&screen.viewport_rows(), 5);
    let step = chunk.find(&SearchText::new("cde", true).unwrap(), 10);
    let found: Vec<_> = step
        .matches
        .iter()
        .map(|found| (found.start.line, found.start.column, found.row))
        .collect();
    assert_eq!(found, [(1, 0, 2), (0, 2, 0)]);
    let places: Vec<_> = screen_row_places(&screen.viewport_rows(), 5)
        .iter()
        .map(|place| (place.line, place.column))
        .collect();
    assert_eq!(places, [(0, 0), (0, 5), (1, 0)]);
}

#[test]
fn both_ways_to_match_agree() {
    // Of few different characters, so that texts are found, overlap and nearly match.
    for (alphabet, width) in [("aab ", 7), ("aA世 ", 5), ("界世a", 3), ("世世世 ", 4)] {
        let alphabet: Vec<char> = alphabet.chars().collect();
        let mut seed = 7_u32;
        let mut random = |count: usize| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as usize % count
        };
        let mut some = |length: usize| -> String {
            (0..length)
                .map(|_| alphabet[random(alphabet.len())])
                .collect()
        };
        let line = some(400);
        let grid = grid(width, 200, &line);
        let lines = grid.search_chunk(SearchNumbering::Lifetime, None, 1).lines;
        let cells = lines.last().unwrap().cells.get();
        let width = usize::from(width);
        let mut compared = 0;
        for length in [1, 2, 2, 3, 3, 4, 5, 6] {
            for ignore_case in [true, false] {
                let text = SearchText::new(&some(length), ignore_case).unwrap();
                let Some(plain) = text.plain_chars(&cells, width) else {
                    continue;
                };
                compared += 1;
                let mut slow = Vec::new();
                let (mut index, mut column) = (0, 0);
                while index < cells.len() {
                    let taken = text.match_at(&cells[index..], column, width);
                    if let Some(taken) = taken {
                        slow.push((index, index + taken));
                    }
                    for cell in &cells[index..index + taken.unwrap_or(1)] {
                        column += columns(cell);
                        index += 1;
                    }
                }
                assert_eq!(text.places_in_plain(&plain), slow, "{text:?} in {line:?}");
            }
        }
        assert!(compared > 0);
    }
}

/// Nothing makes a step long, not even one endless line of what the text begins with.
#[test]
fn the_longest_text_is_looked_for_in_one_endless_line() {
    let longest = format!("{}b", "a".repeat(SearchText::MAX_BYTES - 1));
    let text = SearchText::new(&longest, true).unwrap();
    let grid = grid(100, 24, &"a".repeat(300_000));
    let chunk = grid.search_chunk(SearchNumbering::Lifetime, None, 1);
    let cells = chunk.lines[0].cells.get();
    assert_eq!(cells.len(), 300_000);
    assert!(
        text.plain_chars(&cells, 100).is_some(),
        "matched in one pass over the line"
    );
    let step = chunk.find(&text, 10);
    assert_eq!((step.matches.len(), step.next), (0, None));
    assert_eq!(SearchText::new(&format!("{longest}b"), true), None);
}
