//! Whether what was typed was shown.
//!
//! A program that asks for a password does not show it. The recording holds it
//! all the same, so the playbook does too, and the user has to be told.

/// How much of the latest output is kept to look for a line typed ahead.
const KEPT_OUTPUT: usize = 4_096;

/// A line typed into a pane, up to its Enter.
struct Line {
    /// The number the converter knows it by.
    id: usize,
    typed: Vec<u8>,
    /// What the pane showed since the line was begun, without styles.
    output: String,
    entered: bool,
    /// Others were still to be shown when it was entered, so the first line of
    /// output after it need not be its own.
    ahead: bool,
    shown: bool,
}

/// The lines typed into a pane that were not shown yet.
#[derive(Default)]
pub(super) struct Echo {
    lines: Vec<Line>,
}

impl Echo {
    /// `data` was typed. `near_cursor` gives what the pane showed at its cursor, as
    /// far back as a text of some length may begin, and `next_id` a line's number.
    /// Returns the lines `data` is a part of.
    pub(super) fn typed(
        &mut self,
        data: &[u8],
        near_cursor: impl Fn(usize) -> String,
        mut next_id: impl FnMut() -> usize,
    ) -> Vec<usize> {
        let mut ids = Vec::new();
        let several = data.iter().filter(|byte| is_enter(**byte)).count() > 1;
        for part in data.split_inclusive(|byte| is_enter(*byte)) {
            if self.lines.last().is_none_or(|line| line.entered) {
                self.lines.push(Line {
                    id: next_id(),
                    typed: Vec::new(),
                    output: String::new(),
                    entered: false,
                    ahead: false,
                    shown: false,
                });
            }
            let ahead = several || self.lines.len() > 1;
            let line = self.lines.last_mut().expect("it was just added");
            line.typed.extend_from_slice(part);
            ids.push(line.id);
            if part.last().is_some_and(|byte| is_enter(*byte)) {
                line.entered = true;
                line.ahead = ahead;
                // An editor of lines draws them again rather than in order, so
                // look at the screen, before Enter changes it.
                line.shown = line.is_in_output()
                    || line
                        .texts()
                        .iter()
                        .max_by_key(|text| text.len())
                        .is_some_and(|text| near_cursor(text.chars().count()).contains(text));
            }
        }
        self.lines.retain(|line| !(line.entered && line.shown));
        ids
    }

    /// The pane showed `data`. Returns the lines that were entered and not shown.
    pub(super) fn output(&mut self, data: &[u8]) -> Vec<usize> {
        let text = plain(&String::from_utf8_lossy(data));
        let mut unshown = Vec::new();
        self.lines.retain_mut(|line| {
            let ends = line.entered && !line.ahead;
            let (own, ended) = match text.split_once('\n') {
                Some((own, _)) if ends => (own, true),
                _ => (text.as_str(), false),
            };
            line.output.push_str(own);
            if line.entered {
                if line.is_in_output() {
                    return false;
                }
                if ended {
                    unshown.push(line.id);
                    return false;
                }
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

    /// The recording ends. Returns the lines that were entered and not shown.
    pub(super) fn end(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.lines)
            .into_iter()
            .filter(|line| line.entered)
            .map(|line| line.id)
            .collect()
    }
}

impl Line {
    /// The texts between the keys that do something.
    fn texts(&self) -> Vec<String> {
        let typed = String::from_utf8_lossy(&self.typed);
        without_sequences(&typed)
            .split(char::is_control)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// Whether any of it was shown as typed: after a correction, not all is.
    fn is_in_output(&self) -> bool {
        let texts = self.texts();
        texts.is_empty() || texts.iter().any(|text| self.output.contains(text))
    }
}

const fn is_enter(byte: u8) -> bool {
    matches!(byte, b'\r' | b'\n')
}

/// `text` without escape sequences and control characters, except new lines.
fn plain(text: &str) -> String {
    without_sequences(text)
        .chars()
        .filter(|ch| *ch == '\n' || !ch.is_control())
        .collect()
}

/// `text` without escape sequences.
fn without_sequences(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            result.push(ch);
            continue;
        }
        match chars.next() {
            Some('[') => {
                // Up to the final byte.
                chars.by_ref().find(|ch| ('@'..='~').contains(ch));
            }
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
            }
            Some('O' | '(' | ')') => {
                chars.next();
            }
            _ => {}
        }
    }
    result
}
