//! What changes between the source and its JavaScript.

use crate::lexer::is_line_end;

/// JavaScript made from a TypeScript source.
#[derive(Debug, Clone)]
pub struct JavaScript {
    /// The JavaScript. It has the lines of the source, and its columns except after generated
    /// code.
    pub code: String,
    /// The source has imports or exports. They may have been of types only, and left none.
    pub is_module: bool,
    /// Where offsets in the code stop being those of the segment before.
    segments: Vec<Segment>,
}

#[derive(Debug, Clone, Copy)]
struct Segment {
    code: usize,
    source: usize,
    /// All of it stands for the one place in the source.
    generated: bool,
}

impl JavaScript {
    /// The byte offset in the source of what is at a byte offset in the code.
    #[must_use]
    pub fn source_offset(&self, offset: usize) -> usize {
        let after = self.segments.partition_point(|at| at.code <= offset);
        let Some(segment) = after.checked_sub(1).map(|index| self.segments[index]) else {
            return offset;
        };
        if segment.generated {
            segment.source
        } else {
            segment.source + (offset - segment.code)
        }
    }
}

#[derive(Debug)]
enum Change {
    /// Blanks, with a semicolon for the first of them if asked for.
    Blank {
        semicolon: bool,
    },
    Text(String),
}

#[derive(Debug)]
struct Edit {
    start: usize,
    end: usize,
    change: Change,
}

/// Changes to parts of the source that do not overlap, in any order.
#[derive(Debug, Default)]
pub struct Edits {
    edits: Vec<Edit>,
}

impl Edits {
    pub const fn len(&self) -> usize {
        self.edits.len()
    }

    pub fn truncate(&mut self, length: usize) {
        self.edits.truncate(length);
    }

    /// Takes back the last edits, as far as they are at `start` or after it.
    pub fn remove_from(&mut self, start: usize) {
        while self.edits.last().is_some_and(|edit| edit.start >= start) {
            self.edits.pop();
        }
    }

    pub fn blank(&mut self, start: usize, end: usize, semicolon: bool) {
        self.edits.push(Edit {
            start,
            end,
            change: Change::Blank { semicolon },
        });
    }

    /// Puts text in the place of a part of the source, whose line ends stay (after the text).
    pub fn replace(&mut self, start: usize, end: usize, text: impl Into<String>) {
        self.edits.push(Edit {
            start,
            end,
            change: Change::Text(text.into()),
        });
    }

    /// Text inserted in one place comes in the order of the calls.
    pub fn insert(&mut self, at: usize, text: impl Into<String>) {
        self.replace(at, at, text);
    }

    /// Lets the blanks that start at `start` start with a semicolon.
    pub fn end_statement_at(&mut self, start: usize) {
        let blank = self.edits.iter_mut().rev().find_map(|edit| match edit {
            Edit {
                start: at,
                change: Change::Blank { semicolon },
                ..
            } if *at == start => Some(semicolon),
            _ => None,
        });
        if let Some(semicolon) = blank {
            *semicolon = true;
        }
    }

    pub fn apply(mut self, source: &str) -> JavaScript {
        self.edits.sort_by_key(|edit| (edit.start, edit.end));
        let mut code = String::with_capacity(source.len() + source.len() / 16);
        let mut segments = Vec::new();
        let mut at = 0;
        for edit in self.edits {
            debug_assert!(at <= edit.start, "changes overlap at {}", edit.start);
            if at > edit.start {
                continue;
            }
            code.push_str(&source[at..edit.start]);
            let old = &source[edit.start..edit.end];
            match edit.change {
                Change::Blank { semicolon } => push_blank(&mut code, old, semicolon),
                Change::Text(text) => {
                    segments.push(Segment {
                        code: code.len(),
                        source: edit.start,
                        generated: true,
                    });
                    code.push_str(&text);
                    code.extend(old.chars().filter(|c| is_line_end(*c)));
                    segments.push(Segment {
                        code: code.len(),
                        source: edit.end,
                        generated: false,
                    });
                }
            }
            at = edit.end;
        }
        code.push_str(&source[at..]);
        JavaScript {
            code,
            is_module: false,
            segments,
        }
    }
}

/// Blanks that take the bytes and the UTF-16 units of `old`, and have its line ends.
fn push_blank(code: &mut String, old: &str, semicolon: bool) {
    for (index, c) in old.char_indices() {
        code.push_str(match c.len_utf8() {
            _ if is_line_end(c) => {
                code.push(c);
                continue;
            }
            1 if semicolon && index == 0 => ";",
            1 => " ",
            2 => "\u{a0}",
            3 => "\u{3000}",
            _ => "\u{a0}\u{a0}",
        });
    }
}
