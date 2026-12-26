//! Finding text in a grid's history and main screen.
//!
//! A search goes from the newest line to the oldest, in steps. A step first copies a bounded
//! number of lines ([`TerminalGrid::search_chunk`]), so that whoever holds the grid's lock lets go
//! of it before anything is compared, and then looks through them ([`SearchChunk::find`]).
//!
//! Text is matched in logical lines: rows that soft-wrapped are one text. A match starts at the
//! start of a cell and ends at the end of one, so it never takes half of a wide character.

use super::{Cell, LineCells, PhysicalRow, TerminalGrid, projected_pending_row_count};
use crate::reflow::{projection_cells, visit_logical_rows};
use switchy_unicode_normalization::{canonical_combining_class, nfd, simple_case_fold};

/// What a line costs on top of its text, so that empty lines are bounded too.
const LINE_WORK: usize = 64;

/// Text to look for.
///
/// Composed and decomposed spellings of a character are the same (`é`, `e` + acute accent).
/// Marks the text does not have are passed over: `cafe` finds `café`, `café` does not find `cafe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchText {
    /// Decomposed, and folded if case is ignored.
    chars: Vec<char>,
    ignore_case: bool,
    /// `chars` as bytes, when all of them are ASCII.
    ascii: Option<Vec<u8>>,
}

impl SearchText {
    /// The longest text to look for: where characters have marks, each cell may be compared with
    /// all of it.
    pub const MAX_BYTES: usize = 256;

    /// `None` for an empty text, which is nowhere, and for one longer than [`Self::MAX_BYTES`].
    #[must_use]
    pub fn new(text: &str, ignore_case: bool) -> Option<Self> {
        if text.len() > Self::MAX_BYTES {
            return None;
        }
        let chars: Vec<char> = nfd(text).chars().map(|ch| fold(ch, ignore_case)).collect();
        let ascii = chars
            .iter()
            .map(|ch| u8::try_from(*ch).ok().filter(u8::is_ascii))
            .collect();
        (!chars.is_empty()).then_some(Self {
            chars,
            ignore_case,
            ascii,
        })
    }

    /// Whether to ignore case for `text`: only as long as it has no upper case letter itself.
    #[must_use]
    pub fn smart_case(text: &str) -> bool {
        !text.chars().any(char::is_uppercase)
    }

    /// Whether ASCII `text` holds this, without looking at cells.
    fn is_in_ascii(&self, text: &[u8]) -> bool {
        let Some(wanted) = &self.ascii else {
            return false;
        };
        if !self.ignore_case {
            return memchr::memmem::find(text, wanted).is_some();
        }
        let first = wanted[0];
        memchr::memchr2_iter(first, first.to_ascii_uppercase(), text).any(|start| {
            text.get(start..start + wanted.len())
                .is_some_and(|found| found.eq_ignore_ascii_case(wanted))
        })
    }

    /// Every place in the `cells` of one line, in rows of `width` columns: the first cell and the
    /// one after the last. They do not overlap.
    fn places(&self, cells: &[Cell], width: usize) -> Vec<(usize, usize)> {
        if let Some(plain) = self.plain_chars(cells, width) {
            return self.places_in_plain(&plain);
        }
        let mut places = Vec::new();
        let (mut index, mut column) = (0, 0);
        while index < cells.len() {
            let taken = self.match_at(&cells[index..], column, width);
            if let Some(taken) = taken {
                places.push((index, index + taken));
            }
            for cell in &cells[index..index + taken.unwrap_or(1)] {
                column += columns(cell);
                index += 1;
            }
        }
        places
    }

    /// The character of each cell and the cell's index, folded and without fillers, if that is
    /// all there is to compare: no cell has a mark or is more than one character.
    fn plain_chars(&self, cells: &[Cell], width: usize) -> Option<Vec<(char, usize)>> {
        let mut plain = Vec::with_capacity(cells.len());
        let mut column = 0;
        for (index, cell) in cells.iter().enumerate() {
            let filler = is_filler(cells, index, column, width);
            column += columns(cell);
            if filler {
                if self.chars.contains(&' ') {
                    return None;
                }
                continue;
            }
            let mut chars = cell_text(cell).chars();
            let (ch, None) = (chars.next()?, chars.next()) else {
                return None;
            };
            if !ch.is_ascii() {
                let mut buffer = [0; 4];
                let text: &str = ch.encode_utf8(&mut buffer);
                if is_mark(ch) || nfd(text).chars().ne([ch]) {
                    return None;
                }
            }
            plain.push((fold(ch, self.ignore_case), index));
        }
        Some(plain)
    }

    /// [`Self::places`], in time that grows with the line alone (Knuth, Morris and Pratt).
    fn places_in_plain(&self, plain: &[(char, usize)]) -> Vec<(usize, usize)> {
        let wanted = &self.chars;
        // How much of the text's start each of its starts ends with, itself aside.
        let mut borders = vec![0; wanted.len()];
        let mut matched = 0;
        for index in 1..wanted.len() {
            while matched > 0 && wanted[index] != wanted[matched] {
                matched = borders[matched - 1];
            }
            matched += usize::from(wanted[index] == wanted[matched]);
            borders[index] = matched;
        }
        let mut places = Vec::new();
        matched = 0;
        for (at, (ch, cell)) in plain.iter().enumerate() {
            while matched > 0 && *ch != wanted[matched] {
                matched = borders[matched - 1];
            }
            matched += usize::from(*ch == wanted[matched]);
            if matched == wanted.len() {
                places.push((plain[at + 1 - matched].1, cell + 1));
                matched = 0;
            }
        }
        places
    }

    /// Whether this is at the start of `cells`, and how many of them it takes.
    ///
    /// `column` is the first cell's logical column, in rows of `width` columns.
    fn match_at(&self, cells: &[Cell], mut column: usize, width: usize) -> Option<usize> {
        let mut wanted = self.chars.iter().copied().peekable();
        let mut begun = false;
        for (index, cell) in cells.iter().enumerate() {
            let filler = is_filler(cells, index, column, width);
            column += columns(cell);
            // Left out, unless a space is asked for: it may as well be one that was written.
            if filler && begun && wanted.peek() != Some(&' ') {
                continue;
            }
            let mut matches = |ch: char| {
                let ch = fold(ch, self.ignore_case);
                let same = wanted.next_if_eq(&ch).is_some();
                begun |= same;
                same || (begun && is_mark(ch))
            };
            let text = cell_text(cell);
            let same = if text.is_ascii() {
                text.chars().all(&mut matches)
            } else {
                nfd(text).chars().all(&mut matches)
            };
            if !same {
                return None;
            }
            if wanted.peek().is_none() {
                return Some(index + 1);
            }
        }
        None
    }
}

fn fold(ch: char, ignore_case: bool) -> char {
    if !ignore_case {
        ch
    } else if ch.is_ascii() {
        ch.to_ascii_lowercase()
    } else {
        simple_case_fold(ch)
    }
}

/// Whether `ch` only changes the character before it: a combining mark or a variation selector.
fn is_mark(ch: char) -> bool {
    !ch.is_ascii() && (canonical_combining_class(ch) != 0 || matches!(ch, '\u{fe00}'..='\u{fe0f}'))
}

fn cell_text(cell: &Cell) -> &str {
    match cell.text() {
        "" => " ",
        text => text,
    }
}

fn columns(cell: &Cell) -> usize {
    usize::from(cell.width()).max(1)
}

/// Whether cell `index` is what a wide character left blank at the end of a row, because it did
/// not fit there and went to the next one.
fn is_filler(cells: &[Cell], index: usize, column: usize, width: usize) -> bool {
    width > 1
        && (column + 1).is_multiple_of(width)
        && cells[index].is_discardable_blank()
        && cells.get(index + 1).is_some_and(|next| next.width() == 2)
}

/// A place in the history: a logical line, and a column in all of it, however it wraps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SearchPlace {
    pub line: u64,
    pub column: usize,
}

/// What a search counts lines from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchNumbering {
    /// The first line that ever was, so that neither output nor eviction renumbers a line. For a
    /// grid that goes on changing.
    Lifetime,
    /// The oldest line held, as history slices count them. For a capture.
    Held,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    pub start: SearchPlace,
    /// The column after the last cell.
    pub end: SearchPlace,
    /// The row the match starts in, to scroll to: [`TerminalGrid::total_scrolled_rows`] is the
    /// first row of the screen. Below zero where a narrower grid wraps its history into more rows
    /// than ever scrolled. No name: a wrapped line that ends in blanks takes fewer rows once it is
    /// history, which renumbers the rows before it.
    pub row: i64,
}

/// What one step of a search found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchStep {
    /// Newest first.
    pub matches: Vec<SearchMatch>,
    /// Where the next step goes on: everything from there on has been searched.
    pub next: Option<SearchPlace>,
}

/// Lines copied from a grid to be searched.
#[derive(Debug, Clone)]
pub struct SearchChunk {
    width: usize,
    before: Option<SearchPlace>,
    /// Newest first.
    lines: Vec<ChunkLine>,
    next: Option<SearchPlace>,
}

#[derive(Debug, Clone)]
struct ChunkLine {
    cells: LineCells,
    number: u64,
    /// Its first screen row.
    row: i64,
    /// The logical columns its rows start at, when its cells alone do not say.
    starts: Option<Vec<usize>>,
}

impl TerminalGrid {
    /// The first line that can still change, counted from the first there ever was.
    #[must_use]
    pub fn search_settled_line(&self) -> u64 {
        self.evicted_lines
            .saturating_add(self.main_history.len() as u64)
    }

    /// The oldest line held, counted from the first there ever was.
    #[must_use]
    pub const fn search_oldest_line(&self) -> u64 {
        self.evicted_lines
    }

    /// The first row after the finished lines of history.
    fn settled_row(&self) -> i64 {
        let open = self
            .main_row_count()
            .saturating_sub(self.history_projected_row_count());
        self.total_scrolled_rows
            .saturating_add(self.height as u64)
            .cast_signed()
            .saturating_sub_unsigned(open as u64)
    }

    /// Where in the main screen and its history each of the `rows` rows begins that end `offset`
    /// rows above the last one, in [`SearchNumbering::Lifetime`].
    #[must_use]
    pub fn row_places(&self, offset: usize, rows: usize) -> Vec<SearchPlace> {
        let mut row = self.main_row_count();
        let end = row.saturating_sub(offset);
        let shown = end.saturating_sub(rows)..end;
        let mut places = Vec::with_capacity(shown.len());
        let screen = screen_starts(
            &self.pending_history_cells,
            self.main_rows.iter(),
            self.width,
        );
        for (index, starts) in screen.iter().enumerate().rev() {
            let line = self.search_settled_line() + index as u64;
            for &column in starts.iter().rev() {
                row = row.saturating_sub(1);
                if shown.contains(&row) {
                    places.push(SearchPlace { line, column });
                }
            }
        }
        for (index, line) in self.main_history.iter().enumerate().rev() {
            if row <= shown.start {
                break;
            }
            let count = line.projected_row_count(self.width);
            let first = row.saturating_sub(count);
            if first < shown.end {
                let cells = line.cells.get();
                let starts = row_starts(projection_cells(&cells, false), self.width);
                for index_in_line in (0..count).rev() {
                    if shown.contains(&(first + index_in_line)) {
                        places.push(SearchPlace {
                            line: self.evicted_lines + index as u64,
                            column: starts.get(index_in_line).copied().unwrap_or_default(),
                        });
                    }
                }
            }
            row = first;
        }
        places.reverse();
        places
    }

    /// Copy the lines of the main screen and its history that start before `before` (all, if
    /// `None`), newest first, until they hold `work` bytes of text or so.
    #[must_use]
    pub fn search_chunk(
        &self,
        numbering: SearchNumbering,
        before: Option<SearchPlace>,
        work: usize,
    ) -> SearchChunk {
        let oldest = match numbering {
            SearchNumbering::Lifetime => self.evicted_lines,
            SearchNumbering::Held => 0,
        };
        let wanted = |line| before.is_none_or(|before| SearchPlace { line, column: 0 } < before);
        let settled = oldest + self.main_history.len() as u64;
        let mut lines = Vec::new();
        let mut left = work;
        let mut row = self.settled_row();
        if wanted(settled) {
            // A screen is small: all of it is one step's.
            lines = screen_lines(
                &self.pending_history_cells,
                self.main_rows.iter(),
                self.width,
                (settled, row),
            );
            lines.retain(|line| wanted(line.number));
            for line in &lines {
                left = left.saturating_sub(LINE_WORK + line.cells.len());
            }
            lines.reverse();
        }
        let mut more = false;
        for (index, line) in self.main_history.iter().enumerate().rev() {
            row = row.saturating_sub_unsigned(line.projected_row_count(self.width) as u64);
            let number = oldest + index as u64;
            if !wanted(number) {
                continue;
            }
            if left == 0 {
                more = true;
                break;
            }
            left = left.saturating_sub(LINE_WORK + line.cells.allocated_bytes());
            lines.push(ChunkLine {
                cells: line.cells.clone(),
                number,
                row,
                starts: None,
            });
        }
        SearchChunk {
            width: self.width,
            before,
            next: lines.last().filter(|_| more).map(|line| SearchPlace {
                line: line.number,
                column: 0,
            }),
            lines,
        }
    }
}

/// Where each row of a copied screen begins, as [`SearchChunk::from_rows`] names it.
#[must_use]
pub fn screen_row_places(rows: &[PhysicalRow], width: usize) -> Vec<SearchPlace> {
    (0..)
        .zip(screen_starts(&[], rows.iter(), width))
        .flat_map(|(line, starts)| {
            starts
                .into_iter()
                .map(move |column| SearchPlace { line, column })
        })
        .collect()
}

/// The logical columns the rows of each line of screen `rows` start at, oldest line first. The
/// first line goes on from `pending`, whose last rows are not shown while they are blank.
fn screen_starts<'a>(
    pending: &[Cell],
    rows: impl Iterator<Item = &'a PhysicalRow>,
    width: usize,
) -> Vec<Vec<usize>> {
    let mut lines = Vec::new();
    let mut starts = if pending.is_empty() {
        Vec::new()
    } else {
        row_starts(pending, width)
    };
    starts.truncate(projected_pending_row_count(pending, width));
    let mut column: usize = pending.iter().map(columns).sum();
    for row in rows {
        starts.push(column);
        column += width;
        if !row.wrapped() {
            lines.push(std::mem::take(&mut starts));
            column = 0;
        }
    }
    if !starts.is_empty() {
        lines.push(starts);
    }
    lines
}

/// The logical lines of screen `rows`, which go on from `pending`, oldest first. `first` is the
/// number of the first line and of its first row.
fn screen_lines<'a>(
    pending: &[Cell],
    rows: impl Iterator<Item = &'a PhysicalRow> + Clone,
    width: usize,
    first: (u64, i64),
) -> Vec<ChunkLine> {
    let (number, mut row) = first;
    let starts = screen_starts(pending, rows.clone(), width);
    let mut rows = rows;
    let mut cells = pending.to_vec();
    (number..)
        .zip(starts)
        .map(|(number, starts)| {
            for physical in rows.by_ref() {
                let wrapped = physical.wrapped();
                let padded = if wrapped {
                    width
                } else {
                    physical.cells().len()
                };
                cells.extend(super::row_logical_cells(physical, padded));
                if !wrapped {
                    break;
                }
            }
            let first = row;
            row = row.saturating_add_unsigned(starts.len() as u64);
            ChunkLine {
                cells: LineCells::Cells(std::mem::take(&mut cells)),
                number,
                row: first,
                starts: Some(starts),
            }
        })
        .collect()
}

/// The logical columns the rows of a line start at, in rows of `width` columns.
fn row_starts(cells: &[Cell], width: usize) -> Vec<usize> {
    let mut starts = Vec::new();
    let _ = visit_logical_rows(cells, width, |_, column, _| {
        starts.push(column);
        Ok::<_, std::convert::Infallible>(())
    });
    starts
}

impl SearchChunk {
    /// The rows of one screen. Its lines and rows are counted from its first.
    #[must_use]
    pub fn from_rows(rows: &[PhysicalRow], width: usize) -> Self {
        let mut lines = screen_lines(&[], rows.iter(), width, (0, 0));
        lines.reverse();
        Self {
            width,
            before: None,
            lines,
            next: None,
        }
    }

    /// Where `text` is in the lines, at most `max` places (at least one).
    #[must_use]
    pub fn find(&self, text: &SearchText, max: usize) -> SearchStep {
        let mut matches: Vec<SearchMatch> = Vec::new();
        for line in &self.lines {
            let mut found = self.find_in_line(line, text);
            if let Some(before) = self.before {
                found.retain(|found| found.start < before);
            }
            for found in found.into_iter().rev() {
                if matches.len() >= max.max(1) {
                    // The line is read again for the rest of its matches.
                    let next = matches.last().map(|last| last.start);
                    return SearchStep { matches, next };
                }
                matches.push(found);
            }
        }
        SearchStep {
            matches,
            next: self.next,
        }
    }

    /// The matches in one line, oldest first. They do not overlap.
    fn find_in_line(&self, line: &ChunkLine, text: &SearchText) -> Vec<SearchMatch> {
        // Most lines do not hold the text: say so without decoding them.
        if let LineCells::Compact(compact) = &line.cells
            && !compact.ends
            && compact.text().is_ascii()
            && !text.is_in_ascii(compact.text().as_bytes())
        {
            return Vec::new();
        }
        let cells = line.cells.get();
        let cells: Vec<Cell> = projection_cells(&cells, false)
            .iter()
            .filter(|cell| !cell.is_wide_continuation())
            .cloned()
            .collect();
        let places = text.places(&cells, self.width);
        if places.is_empty() {
            return Vec::new();
        }
        let starts = line
            .starts
            .clone()
            .unwrap_or_else(|| row_starts(&cells, self.width));
        let (mut index, mut column) = (0, 0);
        let mut column_of = |cell: usize| {
            column += cells[index..cell].iter().map(columns).sum::<usize>();
            index = cell;
            column
        };
        places
            .into_iter()
            .map(|(first, end)| {
                let (start, end) = (column_of(first), column_of(end));
                let row = starts.partition_point(|column| *column <= start).max(1) - 1;
                let place = |column| SearchPlace {
                    line: line.number,
                    column,
                };
                SearchMatch {
                    start: place(start),
                    end: place(end),
                    row: line.row.saturating_add_unsigned(row as u64),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
