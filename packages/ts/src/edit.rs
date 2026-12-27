//! What changes between the source and its JavaScript.

use crate::lexer::is_line_end;

/// JavaScript made from a TypeScript source.
#[derive(Debug, Clone)]
pub struct JavaScript {
    /// The JavaScript. It has the columns of the source except after generated code, and its lines
    /// unless the key of an element takes more than one: that moves behind the children.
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
    /// Whether some of the code is generated, so that offsets in it are not those of the source.
    #[must_use]
    pub const fn has_generated_code(&self) -> bool {
        !self.segments.is_empty()
    }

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

/// What is put together in one place.
#[derive(Debug)]
pub enum Part {
    Text(String),
    /// A part of the source, with its changes.
    Source(usize, usize),
    /// The value that stands for a type.
    Type(TypeSource),
}

/// A type in the source.
#[derive(Debug, Clone, Copy)]
pub struct TypeSource {
    pub start: usize,
    pub end: usize,
    /// It is that of a rest parameter, whose elements count.
    pub is_rest: bool,
    /// The type parameters of its class.
    pub parameters: Option<(usize, usize)>,
}

#[derive(Debug)]
enum Change {
    /// Blanks, with a semicolon for the first of them if asked for.
    Blank {
        semicolon: bool,
    },
    Text(String),
    /// Nothing but the line ends of it stays here.
    Cut,
    /// The part of the source from the first to the second offset, with its changes, comes here.
    Paste(usize, usize),
    /// The value that stands for a type, which is known at the end.
    Type(TypeSource),
}

#[derive(Debug)]
struct Edit {
    start: usize,
    end: usize,
    change: Change,
    /// It is for an element, not for a type.
    element: bool,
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
            element: false,
        });
    }

    /// Puts text in the place of a part of the source, whose line ends stay (after the text).
    pub fn replace(&mut self, start: usize, end: usize, text: impl Into<String>) {
        self.edits.push(Edit {
            start,
            end,
            change: Change::Text(text.into()),
            element: false,
        });
    }

    fn push_for_element(&mut self, start: usize, end: usize, change: Change) {
        self.edits.push(Edit {
            start,
            end,
            change,
            element: true,
        });
    }

    /// [`Self::replace`] for an element.
    pub fn element(&mut self, start: usize, end: usize, text: impl Into<String>) {
        self.push_for_element(start, end, Change::Text(text.into()));
    }

    /// Moves the part of the source from `start` to `end` to `to`, which is after it, and leaves out
    /// what is between `cut` and its start.
    pub fn move_for_element(&mut self, cut: usize, (start, end): (usize, usize), to: usize) {
        self.push_for_element(cut, end, Change::Cut);
        self.push_for_element(to, to, Change::Paste(start, end));
    }

    /// Text for elements that comes before everything else at `at`.
    pub fn insert_first(&mut self, at: usize, text: String) {
        let edit = Edit {
            start: at,
            end: at,
            change: Change::Text(text),
            element: true,
        };
        self.edits.insert(0, edit);
    }

    /// Leaves out a part of the source, which [`Part::Source`] puts somewhere else.
    pub fn cut(&mut self, start: usize, end: usize) {
        self.edits.push(Edit {
            start,
            end,
            change: Change::Cut,
            element: false,
        });
    }

    /// Puts parts at `at`, one after the other.
    pub fn parts(&mut self, at: usize, parts: Vec<Part>) {
        for part in parts {
            let change = match part {
                Part::Text(text) => Change::Text(text),
                Part::Source(start, end) => Change::Paste(start, end),
                Part::Type(source) => Change::Type(source),
            };
            self.edits.push(Edit {
                start: at,
                end: at,
                change,
                element: false,
            });
        }
    }

    /// Puts the values of types in.
    pub fn resolve_types(&mut self, mut value: impl FnMut(&TypeSource) -> String) {
        for edit in &mut self.edits {
            if let Change::Type(source) = &edit.change {
                edit.change = Change::Text(value(source));
            }
        }
    }

    /// Where the first change is that is not for an element.
    pub fn first_of_types(&self) -> Option<usize> {
        let edits = self.edits.iter().filter(|edit| !edit.element);
        edits.map(|edit| edit.start).min()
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
        let mut output = Output {
            source,
            edits: &self.edits,
            code: String::with_capacity(source.len() + source.len() / 16),
            segments: Vec::new(),
        };
        output.part(0, source.len(), 0);
        JavaScript {
            code: output.code,
            is_module: false,
            segments: output.segments,
        }
    }
}

struct Output<'a> {
    source: &'a str,
    edits: &'a [Edit],
    code: String,
    segments: Vec<Segment>,
}

impl Output<'_> {
    fn segment(&mut self, source: usize, generated: bool) {
        self.segments.push(Segment {
            code: self.code.len(),
            source,
            generated,
        });
    }

    /// Adds a part of the source with its changes, of which `next` is the first.
    fn part(&mut self, start: usize, end: usize, mut next: usize) {
        let (source, edits) = (self.source, self.edits);
        let mut at = start;
        while let Some(edit) = edits.get(next) {
            next += 1;
            if edit.start >= end && end < source.len() {
                break;
            }
            debug_assert!(at <= edit.start, "changes overlap at {}", edit.start);
            if at > edit.start {
                continue;
            }
            self.code.push_str(&source[at..edit.start]);
            let old = &source[edit.start..edit.end];
            let text = match &edit.change {
                Change::Blank { semicolon } => {
                    push_blank(&mut self.code, old, *semicolon);
                    at = edit.end;
                    continue;
                }
                Change::Text(text) => text.as_str(),
                Change::Type(_) => "Object",
                Change::Cut => {
                    // The changes in it come where it goes.
                    next += edits[next..].partition_point(|inner| inner.start < edit.end);
                    ""
                }
                Change::Paste(start, end) => {
                    self.segment(*start, false);
                    let first = edits.partition_point(|edit| edit.start < *start);
                    self.part(*start, *end, first);
                    self.segment(edit.end, false);
                    at = edit.end;
                    continue;
                }
            };
            self.segment(edit.start, true);
            self.code.push_str(text);
            self.code.extend(old.chars().filter(|c| is_line_end(*c)));
            self.segment(edit.end, false);
            at = edit.end;
        }
        self.code.push_str(&source[at..end]);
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
