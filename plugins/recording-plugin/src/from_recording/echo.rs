//! Whether what was typed was shown.
//!
//! A program that asks for a password does not show it. The recording holds it
//! all the same, so the playbook does too, and the user has to be told.
//!
//! What was typed is looked at line by line, and a line field by field: a form
//! shows the name before its Tab and not the password after it.

use std::collections::BTreeSet;

/// How much of the latest output is kept to look for a line typed ahead.
const KEPT_OUTPUT: usize = 4_096;

/// Text without Enter is told of from this length on, that of a PIN: shorter
/// ones are mostly keys of programs such as vim.
const SHORTEST_TEXT: usize = 4;

/// How much of the end of a text that Escape ended in an editor has to be shown:
/// vim shows `hello` of `ihello`.
const SHOWN_BEFORE_ESCAPE: usize = 3;

/// What stands for a key that goes to another field, and for one that changes
/// the text it is in.
const NEXT_FIELD: char = '\t';
const EDIT: char = '\u{1}';

/// How a typed line ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    /// Not yet.
    Open,
    Enter,
    /// By Escape in a program that has the whole screen, as an editor's insertions
    /// are.
    Escape,
    /// By another key that drops or ends it, Escape elsewhere among them, or by the
    /// pane answering without one.
    Other,
}

/// A line typed into a pane.
struct Line {
    /// The number the converter knows it by.
    id: usize,
    typed: Vec<u8>,
    /// What the pane showed since the line was begun, without styles.
    output: String,
    end: End,
    /// The pane had something else to show when it ended, so the first line of
    /// output after it need not be its own.
    ahead: bool,
    /// The fields that were shown.
    shown: BTreeSet<usize>,
}

/// The lines typed into a pane that were not shown yet.
#[derive(Default)]
pub(super) struct Echo {
    lines: Vec<Line>,
}

impl Echo {
    /// `data` was typed. `near_cursor` gives what the pane showed at its cursor, as
    /// far back as a text of some length may begin, and `next_id` a line's number.
    /// Its program may have the `whole_screen`, or be `busy` with what came before: a
    /// shell that still starts shows its prompt first, which may have several lines.
    /// Returns the lines `data` is a part of.
    pub(super) fn typed(
        &mut self,
        data: &[u8],
        whole_screen: bool,
        busy: bool,
        near_cursor: impl Fn(usize) -> String,
        mut next_id: impl FnMut() -> usize,
    ) -> Vec<usize> {
        let mut ids = Vec::new();
        let parts = || data.split_inclusive(|byte| end_of(*byte).is_some());
        let several = parts()
            .filter(|part| part.iter().any(|byte| !byte.is_ascii_control()))
            .count()
            > 1;
        for part in parts() {
            if self.lines.last().is_none_or(|line| line.end != End::Open) {
                self.lines.push(Line {
                    id: next_id(),
                    typed: Vec::new(),
                    output: String::new(),
                    end: End::Open,
                    ahead: false,
                    shown: BTreeSet::new(),
                });
            }
            let ahead = busy || several || self.lines.len() > 1;
            let line = self.lines.last_mut().expect("it was just added");
            line.typed.extend_from_slice(part);
            ids.push(line.id);
            if let Some(end) = ending(part) {
                line.end = if end == End::Escape && !whole_screen {
                    End::Other
                } else {
                    end
                };
                line.ahead = ahead;
                // An editor of lines draws them again rather than in order, so
                // look at the screen, before the key changes it.
                line.look(&near_cursor);
            }
        }
        self.lines
            .retain(|line| line.end == End::Open || line.is_unshown());
        ids
    }

    /// The pane showed `data`, and has `near_cursor` at its cursor now. A program
    /// may have `switched` to a screen of its own, or back. Returns the lines that
    /// ended and were not shown.
    pub(super) fn output(
        &mut self,
        data: &[u8],
        switched: bool,
        near_cursor: impl Fn(usize) -> String,
    ) -> Vec<usize> {
        let text = plain(&String::from_utf8_lossy(data));
        let mut unshown = Vec::new();
        self.lines.retain_mut(|line| {
            let answer = text.split_once('\n');
            let own = match answer {
                Some((own, _)) if line.end != End::Open && !line.ahead => own,
                _ => text.as_str(),
            };
            line.output.push_str(own);
            line.look(&|_| String::new());
            if line.end == End::Open {
                if answer.is_some() || switched {
                    // A prompt may take its text without a key to end it, and a
                    // program its keys. What is typed next is another line then.
                    // It may still be shown later, if it was typed ahead.
                    let mut ended = line.at_its_end();
                    ended.look(&near_cursor);
                    if ended.shown.len() < ended.fields().len() {
                        let tell = ended.is_unshown();
                        *line = ended;
                        return tell;
                    }
                }
            } else if !line.is_unshown() {
                return false;
            } else if answer.is_some() && !line.ahead {
                unshown.push(line.id);
                return false;
            }
            let excess = line
                .output
                .len()
                .saturating_sub(KEPT_OUTPUT + line.typed.len());
            if excess > 0 {
                let from = (excess..line.output.len())
                    .find(|at| line.output.is_char_boundary(*at))
                    .unwrap_or(line.output.len());
                line.output.drain(..from);
            }
            true
        });
        unshown
    }

    /// The recording ends. Returns the lines that were not shown.
    pub(super) fn end(&mut self, near_cursor: impl Fn(usize) -> String) -> Vec<usize> {
        std::mem::take(&mut self.lines)
            .into_iter()
            .map(|line| {
                if line.end == End::Open {
                    let mut ended = line.at_its_end();
                    ended.look(&near_cursor);
                    ended
                } else {
                    line
                }
            })
            .filter(Line::is_unshown)
            .map(|line| line.id)
            .collect()
    }
}

impl Line {
    /// The line as if it had ended here.
    fn at_its_end(&self) -> Self {
        Self {
            id: self.id,
            typed: self.typed.clone(),
            output: self.output.clone(),
            end: End::Other,
            ahead: true,
            shown: self.shown.clone(),
        }
    }

    /// The texts of each field, between the keys that change it.
    fn fields(&self) -> Vec<Vec<String>> {
        let typed = String::from_utf8_lossy(&self.typed);
        replace_sequences(&typed, |last| {
            Some(match last {
                // Up, down, and Shift+Tab.
                'A' | 'B' | 'Z' => NEXT_FIELD,
                _ => EDIT,
            })
        })
        .split(NEXT_FIELD)
        .map(|field| {
            field
                .split(char::is_control)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
                .collect()
        })
        .collect()
    }

    /// Note the fields that the output or the screen shows. The last one of a line
    /// that goes on is not known yet.
    fn look(&mut self, near_cursor: &impl Fn(usize) -> String) {
        let mut fields = self.fields();
        if self.end == End::Open {
            fields.pop();
        }
        if self.shown.len() == fields.len() {
            return;
        }
        // Completion may change the case of what was typed.
        let output = self.output.to_lowercase();
        let wanted = |text: &String| {
            let commands = if self.end == End::Escape {
                text.chars().count().saturating_sub(SHOWN_BEFORE_ESCAPE)
            } else {
                0
            };
            text.chars()
                .skip(commands)
                .collect::<String>()
                .to_lowercase()
        };
        for (index, texts) in fields.iter().enumerate() {
            if self.shown.contains(&index) {
                continue;
            }
            // After a correction, not all of a field is shown as it was typed.
            let shown = texts.is_empty()
                || texts.iter().any(|text| output.contains(&wanted(text)))
                || texts
                    .iter()
                    .max_by_key(|text| text.len())
                    .is_some_and(|text| {
                        near_cursor(text.chars().count())
                            .to_lowercase()
                            .contains(&wanted(text))
                    });
            if shown {
                self.shown.insert(index);
            }
        }
    }

    /// Whether it has a text to tell of that was not shown.
    fn is_unshown(&self) -> bool {
        self.fields().iter().enumerate().any(|(index, texts)| {
            !self.shown.contains(&index)
                && texts
                    .iter()
                    .any(|text| self.end == End::Enter || text.chars().count() >= SHORTEST_TEXT)
        })
    }
}

/// How `part` of what was typed ends its line, if it does. Escape comes alone:
/// before anything else, it is Alt or the begin of a sequence.
fn ending(part: &[u8]) -> Option<End> {
    // The second is what programs get that ask for unambiguous keys.
    if part.ends_with(b"\x1b") || part.ends_with(b"\x1b[27u") {
        return Some(End::Escape);
    }
    part.last().and_then(|byte| end_of(*byte))
}

/// Whether `byte` may give a program something to do that takes time: it ends a
/// line, and does not just drop it as Ctrl+U does.
pub(super) const fn gives_work(byte: u8) -> bool {
    byte != 0x15 && end_of(byte).is_some()
}

/// How `byte` ends a line, if it does.
const fn end_of(byte: u8) -> Option<End> {
    match byte {
        b'\r' | b'\n' => Some(End::Enter),
        // Ctrl+C, Ctrl+D, Ctrl+U, Ctrl+Z and Ctrl+\.
        0x03 | 0x04 | 0x15 | 0x1a | 0x1c => Some(End::Other),
        _ => None,
    }
}

/// `text` without escape sequences and control characters, except new lines.
pub(super) fn plain(text: &str) -> String {
    replace_sequences(text, |_| None)
        .chars()
        .filter(|ch| *ch == '\n' || !ch.is_control())
        .collect()
}

/// `text` with each escape sequence replaced by what `with` makes of its last
/// character.
fn replace_sequences(text: &str, with: impl Fn(char) -> Option<char>) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            result.push(ch);
            continue;
        }
        let last = match chars.next() {
            // Up to the final byte.
            Some('[') => chars.by_ref().find(|ch| ('@'..='~').contains(ch)),
            Some(']' | 'P' | '_' | '^') => {
                // Up to BEL, or ESC and a backslash.
                while let Some(ch) = chars.next() {
                    if ch == '\u{7}' {
                        break;
                    }
                    if ch == '\u{1b}' {
                        chars.next_if_eq(&'\\');
                        break;
                    }
                }
                None
            }
            Some('O' | '(' | ')') => chars.next(),
            // Alt and a key, or Escape before one.
            _ => None,
        };
        result.extend(with(last.unwrap_or_default()));
    }
    result
}
