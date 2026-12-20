//! CSS white space processing (CSS Text 3 §4.1.1, phase I): collapsing, segment break
//! transformation and tab handling across the text of one inline formatting context.

use crate::mapped::MappedText;
use crate::props::{Script, is_east_asian, script};

/// The CSS `white-space` shorthand.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WhiteSpace {
    /// `normal`: collapse, wrap.
    #[default]
    Normal,
    /// `pre`: preserve, no wrap.
    Pre,
    /// `nowrap`: collapse, no wrap.
    Nowrap,
    /// `pre-wrap`: preserve, wrap; trailing spaces hang.
    PreWrap,
    /// `pre-line`: collapse spaces but preserve segment breaks, wrap.
    PreLine,
    /// `break-spaces`: preserve, wrap; spaces never hang and offer break opportunities.
    BreakSpaces,
}

/// CSS Text 4 `white-space-collapse`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WhiteSpaceCollapse {
    /// `collapse`.
    #[default]
    Collapse,
    /// `preserve`.
    Preserve,
    /// `preserve-breaks`.
    PreserveBreaks,
    /// `break-spaces`.
    BreakSpaces,
}

impl WhiteSpace {
    /// The `white-space-collapse` longhand.
    #[must_use]
    pub const fn collapse(self) -> WhiteSpaceCollapse {
        match self {
            Self::Normal | Self::Nowrap => WhiteSpaceCollapse::Collapse,
            Self::Pre | Self::PreWrap => WhiteSpaceCollapse::Preserve,
            Self::PreLine => WhiteSpaceCollapse::PreserveBreaks,
            Self::BreakSpaces => WhiteSpaceCollapse::BreakSpaces,
        }
    }

    /// The `text-wrap-mode` longhand: whether soft wrapping is allowed.
    #[must_use]
    pub const fn wraps(self) -> bool {
        !matches!(self, Self::Pre | Self::Nowrap)
    }

    /// Whether preserved spaces at the end of a line hang (`pre-wrap`).
    #[must_use]
    pub const fn spaces_hang(self) -> bool {
        matches!(self, Self::PreWrap)
    }
}

impl WhiteSpaceCollapse {
    /// Whether spaces and tabs collapse.
    #[must_use]
    pub const fn collapses_spaces(self) -> bool {
        matches!(self, Self::Collapse | Self::PreserveBreaks)
    }

    /// Whether segment breaks are preserved as forced line breaks.
    #[must_use]
    pub const fn preserves_breaks(self) -> bool {
        !matches!(self, Self::Collapse)
    }
}

const fn is_space_or_tab(ch: char) -> bool {
    matches!(ch, ' ' | '\t')
}

const fn is_segment_break(ch: char) -> bool {
    matches!(ch, '\n' | '\r')
}

/// Whether a segment break between `before` and `after` is removed rather than turned into a
/// space (CSS Text 3 §4.1.3).
fn segment_break_removed(before: Option<char>, after: Option<char>) -> bool {
    if before == Some('\u{200B}') || after == Some('\u{200B}') {
        return true;
    }
    let east_asian_non_hangul =
        |ch: char| is_east_asian(ch) && script(ch) != Script::Hangul && !is_space_or_tab(ch);
    matches!((before, after), (Some(b), Some(a)) if east_asian_non_hangul(b) && east_asian_non_hangul(a))
}

/// What one input character becomes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Out {
    Keep(char),
    Space,
    Drop,
}

/// Apply phase I white space processing to consecutive pieces of text.
///
/// The pieces share one inline formatting context. Each piece has its own `white-space-collapse`; collapsing continues
/// across piece boundaries. Atomic inlines should be passed as a piece containing U+FFFC so
/// spaces on either side of them do not collapse together.
///
/// Returns one [`MappedText`] per piece. Preserved segment breaks become `\n`; tabs are kept
/// for preserved pieces and become spaces for collapsed ones.
#[must_use]
pub fn collapse_white_space(pieces: &[(&str, WhiteSpaceCollapse)]) -> Vec<MappedText> {
    // Flatten to characters with their piece and source offset.
    let mut chars: Vec<(usize, usize, char)> = Vec::new();
    for (p, (text, _)) in pieces.iter().enumerate() {
        chars.extend(text.char_indices().map(|(i, c)| (p, i, c)));
    }
    let mode = |k: usize| pieces[chars[k].0].1;
    let n = chars.len();
    // Step 1: decide, per character, what it becomes.
    let mut out = vec![Out::Drop; n];
    for k in 0..n {
        let ch = chars[k].2;
        let m = mode(k);
        out[k] = if !m.collapses_spaces() {
            // Preserved: CR LF and lone CR become one LF.
            if ch == '\r' {
                if k + 1 < n && chars[k + 1].2 == '\n' {
                    Out::Drop
                } else {
                    Out::Keep('\n')
                }
            } else {
                Out::Keep(ch)
            }
        } else if is_segment_break(ch) {
            if ch == '\r' && k + 1 < n && chars[k + 1].2 == '\n' {
                Out::Drop
            } else if m.preserves_breaks() {
                Out::Keep('\n')
            } else {
                Out::Space // Resolved below once neighbours are known.
            }
        } else if is_space_or_tab(ch) {
            // Spaces and tabs around a segment break are removed.
            let touches_break = |range: &mut dyn Iterator<Item = usize>| {
                for j in range {
                    let c = chars[j].2;
                    if is_segment_break(c) && mode(j).collapses_spaces() {
                        return true;
                    }
                    if !(is_space_or_tab(c) && mode(j).collapses_spaces()) {
                        return false;
                    }
                }
                false
            };
            if touches_break(&mut (0..k).rev()) || touches_break(&mut (k + 1..n)) {
                Out::Drop
            } else {
                Out::Space
            }
        } else {
            Out::Keep(ch)
        };
    }
    // Segment break transformation for collapsing pieces.
    for k in 0..n {
        let ch = chars[k].2;
        if out[k] == Out::Space && is_segment_break(ch) {
            let before = (0..k)
                .rev()
                .find(|&j| out[j] != Out::Drop)
                .map(|j| chars[j].2);
            let after = (k + 1..n)
                .find(|&j| out[j] != Out::Drop)
                .map(|j| chars[j].2);
            if segment_break_removed(before, after) {
                out[k] = Out::Drop;
            }
        }
    }
    // Collapse runs: a collapsible space following another collapsible space (or a
    // preserved space) is removed.
    let mut previous_space = false;
    for slot in &mut out {
        match *slot {
            Out::Space => {
                if previous_space {
                    *slot = Out::Drop;
                }
                previous_space = true;
            }
            Out::Keep(_) => previous_space = false,
            Out::Drop => {}
        }
    }
    let mut result: Vec<MappedText> = pieces
        .iter()
        .map(|(text, _)| MappedText::with_source_len(text.len()))
        .collect();
    for k in 0..n {
        let (p, offset, _) = chars[k];
        match out[k] {
            Out::Keep(c) => result[p].push(c, offset),
            Out::Space => result[p].push(' ', offset),
            Out::Drop => {}
        }
    }
    result
}
