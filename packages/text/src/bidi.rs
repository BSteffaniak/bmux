//! The Unicode Bidirectional Algorithm (UAX #9, Unicode 17.0.0).
//!
//! [`resolve_paragraph`] implements rules P2–P3, X1–X10, W1–W7, N0–N2 and I1–I2 for one
//! paragraph given its bidi classes; [`line_levels`] applies L1 for one line and
//! [`reorder_visual`] applies L2. [`BidiParagraphs`] runs the whole algorithm (including P1
//! paragraph splitting) over a string.

use crate::props::{BidiClass, BracketType, bidi_class, bidi_paired_bracket};

/// The maximum explicit embedding depth (BD2).
pub const MAX_DEPTH: u8 = 125;

/// A level that marks characters removed by rule X9 in [`ResolvedParagraph::levels`].
pub const REMOVED: u8 = u8::MAX;

/// A text direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    /// Left to right.
    Ltr,
    /// Right to left.
    Rtl,
}

impl Direction {
    /// The direction of an embedding level: even is left to right.
    #[must_use]
    pub const fn from_level(level: u8) -> Self {
        if level & 1 == 0 { Self::Ltr } else { Self::Rtl }
    }

    /// The base level of a paragraph in this direction.
    #[must_use]
    pub const fn level(self) -> u8 {
        match self {
            Self::Ltr => 0,
            Self::Rtl => 1,
        }
    }
}

/// Bracket identity of one character for rule N0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BracketInfo {
    /// A value equal for an opening bracket and its matching closing bracket.
    pub id: u32,
    /// Whether the bracket opens or closes.
    pub kind: BracketType,
}

impl BracketInfo {
    /// Bracket information for `ch` (U+2329/U+232A match U+3008/U+3009 canonically).
    #[must_use]
    pub fn of(ch: char) -> Option<Self> {
        let (pair, kind) = bidi_paired_bracket(ch)?;
        let opener = match kind {
            BracketType::Open => ch,
            BracketType::Close => pair,
        };
        let id = match opener {
            '\u{2329}' => 0x3008,
            other => u32::from(other),
        };
        Some(Self { id, kind })
    }
}

/// The result of resolving one paragraph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedParagraph {
    /// The paragraph embedding level.
    pub level: u8,
    /// One resolved level per input character; [`REMOVED`] for characters removed by X9.
    pub levels: Vec<u8>,
}

impl ResolvedParagraph {
    /// Levels with removed characters given the level of the preceding character (or the
    /// paragraph level), which is how they should be displayed.
    #[must_use]
    pub fn display_levels(&self) -> Vec<u8> {
        let mut previous = self.level;
        self.levels
            .iter()
            .map(|&level| {
                if level != REMOVED {
                    previous = level;
                }
                previous
            })
            .collect()
    }
}

const L: u8 = BidiClass::L as u8;
const R: u8 = BidiClass::R as u8;
const AL: u8 = BidiClass::AL as u8;
const EN: u8 = BidiClass::EN as u8;
const ES: u8 = BidiClass::ES as u8;
const ET: u8 = BidiClass::ET as u8;
const AN: u8 = BidiClass::AN as u8;
const CS: u8 = BidiClass::CS as u8;
const NSM: u8 = BidiClass::NSM as u8;
const BN: u8 = BidiClass::BN as u8;
const B: u8 = BidiClass::B as u8;
const S: u8 = BidiClass::S as u8;
const WS: u8 = BidiClass::WS as u8;
const ON: u8 = BidiClass::ON as u8;
const LRE: u8 = BidiClass::LRE as u8;
const LRO: u8 = BidiClass::LRO as u8;
const RLE: u8 = BidiClass::RLE as u8;
const RLO: u8 = BidiClass::RLO as u8;
const PDF: u8 = BidiClass::PDF as u8;
const LRI: u8 = BidiClass::LRI as u8;
const RLI: u8 = BidiClass::RLI as u8;
const FSI: u8 = BidiClass::FSI as u8;
const PDI: u8 = BidiClass::PDI as u8;

const fn is_isolate_initiator(class: u8) -> bool {
    matches!(class, LRI | RLI | FSI)
}

const fn is_removed_by_x9(class: u8) -> bool {
    matches!(class, LRE | RLE | LRO | RLO | PDF | BN)
}

const fn is_neutral_or_isolate(class: u8) -> bool {
    matches!(class, B | S | WS | ON | LRI | RLI | FSI | PDI)
}

/// Matching PDI for every isolate initiator (BD9), or `usize::MAX`.
fn matching_pdis(classes: &[u8]) -> Vec<usize> {
    let mut matches = vec![usize::MAX; classes.len()];
    let mut stack: Vec<usize> = Vec::new();
    for (i, &class) in classes.iter().enumerate() {
        match class {
            LRI | RLI | FSI => stack.push(i),
            PDI => {
                if let Some(open) = stack.pop() {
                    matches[open] = i;
                }
            }
            B => stack.clear(),
            _ => {}
        }
    }
    matches
}

/// Rules P2 and P3 over `classes[start..end]`: the first strong direction, skipping isolates.
const fn first_strong(
    classes: &[u8],
    start: usize,
    end: usize,
    pdis: &[usize],
) -> Option<Direction> {
    let mut i = start;
    while i < end {
        match classes[i] {
            L => return Some(Direction::Ltr),
            R | AL => return Some(Direction::Rtl),
            LRI | RLI | FSI => {
                if pdis[i] == usize::MAX {
                    return None;
                }
                i = pdis[i];
            }
            B => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

#[derive(Clone, Copy)]
struct Status {
    level: u8,
    override_class: Option<u8>,
    isolate: bool,
}

/// Resolve the embedding levels of one paragraph (rules P2–I2).
///
/// `classes` holds the `Bidi_Class` of each character; a trailing paragraph separator is
/// allowed. `brackets` returns the bracket identity of the character at an index (rule N0);
/// pass `|_| None` when the text has no paired brackets. `direction` forces the paragraph
/// direction; `None` detects it with rules P2–P3, defaulting to left to right.
#[must_use]
pub fn resolve_paragraph(
    classes: &[BidiClass],
    brackets: impl Fn(usize) -> Option<BracketInfo>,
    direction: Option<Direction>,
) -> ResolvedParagraph {
    let original: Vec<u8> = classes.iter().map(|&c| c as u8).collect();
    let pdis = matching_pdis(&original);
    let para_level = direction
        .or_else(|| first_strong(&original, 0, original.len(), &pdis))
        .unwrap_or(Direction::Ltr)
        .level();
    let mut levels = vec![para_level; original.len()];
    let mut types = original.clone();
    explicit_levels(&original, &pdis, para_level, &mut levels, &mut types);

    // X9: removed characters are skipped from here on.
    let kept: Vec<usize> = (0..original.len())
        .filter(|&i| !is_removed_by_x9(original[i]))
        .collect();

    for sequence in isolating_run_sequences(&original, &kept, &levels, &pdis) {
        resolve_sequence(
            &sequence, &original, &kept, &levels, para_level, &mut types, &brackets,
        );
    }

    // I1, I2.
    for &i in &kept {
        let level = levels[i];
        let t = types[i];
        levels[i] = if level & 1 == 0 {
            match t {
                R => level + 1,
                AN | EN => level + 2,
                _ => level,
            }
        } else {
            match t {
                L | EN | AN => level + 1,
                _ => level,
            }
        };
    }
    for (i, &class) in original.iter().enumerate() {
        if is_removed_by_x9(class) {
            levels[i] = REMOVED;
        }
    }
    ResolvedParagraph {
        level: para_level,
        levels,
    }
}

/// Rules X1–X8.
#[allow(clippy::too_many_lines)] // One arm per explicit formatting character, as in the spec.
fn explicit_levels(
    original: &[u8],
    pdis: &[usize],
    para_level: u8,
    levels: &mut [u8],
    types: &mut [u8],
) {
    let mut stack: Vec<Status> = Vec::with_capacity(usize::from(MAX_DEPTH) + 2);
    stack.push(Status {
        level: para_level,
        override_class: None,
        isolate: false,
    });
    let mut overflow_isolates = 0usize;
    let mut overflow_embeddings = 0usize;
    let mut valid_isolates = 0usize;
    for i in 0..original.len() {
        let class = original[i];
        let top = *stack.last().expect("stack keeps its root");
        match class {
            RLE | LRE | RLO | LRO => {
                let rtl = matches!(class, RLE | RLO);
                let level = if rtl {
                    (top.level + 1) | 1
                } else {
                    (top.level + 2) & !1
                };
                levels[i] = top.level;
                if level <= MAX_DEPTH && overflow_isolates == 0 && overflow_embeddings == 0 {
                    stack.push(Status {
                        level,
                        override_class: match class {
                            RLO => Some(R),
                            LRO => Some(L),
                            _ => None,
                        },
                        isolate: false,
                    });
                } else if overflow_isolates == 0 {
                    overflow_embeddings += 1;
                }
            }
            RLI | LRI | FSI => {
                levels[i] = top.level;
                if let Some(forced) = top.override_class {
                    types[i] = forced;
                }
                let rtl = match class {
                    RLI => true,
                    LRI => false,
                    _ => {
                        let end = if pdis[i] == usize::MAX {
                            original.len()
                        } else {
                            pdis[i]
                        };
                        first_strong(original, i + 1, end, pdis) == Some(Direction::Rtl)
                    }
                };
                let level = if rtl {
                    (top.level + 1) | 1
                } else {
                    (top.level + 2) & !1
                };
                if level <= MAX_DEPTH && overflow_isolates == 0 && overflow_embeddings == 0 {
                    valid_isolates += 1;
                    stack.push(Status {
                        level,
                        override_class: None,
                        isolate: true,
                    });
                } else {
                    overflow_isolates += 1;
                }
            }
            PDI => {
                if overflow_isolates > 0 {
                    overflow_isolates -= 1;
                } else if valid_isolates > 0 {
                    overflow_embeddings = 0;
                    while stack.last().is_some_and(|s| !s.isolate) {
                        stack.pop();
                    }
                    stack.pop();
                    valid_isolates -= 1;
                }
                let top = *stack.last().expect("stack keeps its root");
                levels[i] = top.level;
                if let Some(forced) = top.override_class {
                    types[i] = forced;
                }
            }
            PDF => {
                levels[i] = top.level;
                if overflow_isolates > 0 {
                } else if overflow_embeddings > 0 {
                    overflow_embeddings -= 1;
                } else if !top.isolate && stack.len() >= 2 {
                    stack.pop();
                }
            }
            B => levels[i] = para_level,
            BN => levels[i] = top.level,
            _ => {
                levels[i] = top.level;
                if let Some(forced) = top.override_class {
                    types[i] = forced;
                }
            }
        }
    }
}

/// Rule X10 (BD13): isolating run sequences as positions into `kept`.
fn isolating_run_sequences(
    original: &[u8],
    kept: &[usize],
    levels: &[u8],
    pdis: &[usize],
) -> Vec<Vec<usize>> {
    // Level runs over kept characters, as ranges of positions in `kept`.
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut start = 0;
    for k in 1..=kept.len() {
        if k == kept.len() || levels[kept[k]] != levels[kept[start]] {
            if start < k {
                runs.push((start, k));
            }
            start = k;
        }
    }
    // Map character index -> run index for run starts.
    let mut run_of_start = vec![usize::MAX; original.len()];
    for (r, &(s, _)) in runs.iter().enumerate() {
        run_of_start[kept[s]] = r;
    }
    let mut matched_pdi = vec![false; original.len()];
    for &pdi in pdis {
        if pdi != usize::MAX {
            matched_pdi[pdi] = true;
        }
    }
    let mut sequences = Vec::new();
    let mut consumed = vec![false; runs.len()];
    for r in 0..runs.len() {
        if consumed[r] {
            continue;
        }
        let first_char = kept[runs[r].0];
        if matched_pdi[first_char] {
            // Continuation runs are reached from their isolate initiator.
            continue;
        }
        let mut sequence = Vec::new();
        let mut current = r;
        loop {
            consumed[current] = true;
            let (s, e) = runs[current];
            sequence.extend(s..e);
            let last_char = kept[e - 1];
            if !is_isolate_initiator(original[last_char]) || pdis[last_char] == usize::MAX {
                break;
            }
            let next = run_of_start[pdis[last_char]];
            if next == usize::MAX {
                break;
            }
            current = next;
        }
        sequences.push(sequence);
    }
    sequences
}

#[allow(clippy::too_many_lines, clippy::many_single_char_names)] // Rules W1–N2 in spec order and notation.
fn resolve_sequence(
    sequence: &[usize],
    original: &[u8],
    kept: &[usize],
    levels: &[u8],
    para_level: u8,
    types: &mut [u8],
    brackets: &impl Fn(usize) -> Option<BracketInfo>,
) {
    let idx: Vec<usize> = sequence.iter().map(|&k| kept[k]).collect();
    let level = levels[idx[0]];
    let first_pos = sequence[0];
    let last_pos = *sequence.last().expect("sequences are not empty");
    let before = if first_pos == 0 {
        para_level
    } else {
        levels[kept[first_pos - 1]]
    };
    let last_char = idx[idx.len() - 1];
    let after = if last_pos + 1 >= kept.len() || is_isolate_initiator(original[last_char]) {
        para_level
    } else {
        levels[kept[last_pos + 1]]
    };
    let sos = if level.max(before) & 1 == 0 { L } else { R };
    let eos = if level.max(after) & 1 == 0 { L } else { R };

    let mut t: Vec<u8> = idx.iter().map(|&i| types[i]).collect();
    let pre_w = t.clone();
    let n = t.len();

    // W1.
    let mut prev = sos;
    for x in &mut t {
        if *x == NSM {
            *x = if matches!(prev, LRI | RLI | FSI | PDI) {
                ON
            } else {
                prev
            };
        }
        prev = *x;
    }
    // W2, W3.
    let mut last_strong = sos;
    for x in &mut t {
        match *x {
            L | R => last_strong = *x,
            AL => {
                last_strong = AL;
                *x = R;
            }
            EN if last_strong == AL => *x = AN,
            _ => {}
        }
    }
    // W4.
    for i in 1..n.saturating_sub(1) {
        let (a, x, b) = (t[i - 1], t[i], t[i + 1]);
        if x == ES && a == EN && b == EN {
            t[i] = EN;
        } else if x == CS && a == b && matches!(a, EN | AN) {
            t[i] = a;
        }
    }
    // W5.
    let mut i = 0;
    while i < n {
        if t[i] == ET {
            let start = i;
            while i < n && t[i] == ET {
                i += 1;
            }
            let touches_en = (start > 0 && t[start - 1] == EN) || (i < n && t[i] == EN);
            if touches_en {
                t[start..i].fill(EN);
            }
        } else {
            i += 1;
        }
    }
    // W6.
    for x in &mut t {
        if matches!(*x, ES | ET | CS) {
            *x = ON;
        }
    }
    // W7.
    let mut last_strong = sos;
    for x in &mut t {
        match *x {
            L | R => last_strong = *x,
            EN if last_strong == L => *x = L,
            _ => {}
        }
    }

    // N0.
    let embedding = if level & 1 == 0 { L } else { R };
    let strong = |x: u8| match x {
        L => Some(L),
        R | EN | AN => Some(R),
        _ => None,
    };
    for (open, close) in bracket_pairs(&idx, &t, brackets) {
        let mut found_embedding = false;
        let mut found_opposite = false;
        for &x in &t[open + 1..close] {
            match strong(x) {
                Some(d) if d == embedding => found_embedding = true,
                Some(_) => found_opposite = true,
                None => {}
            }
        }
        let resolved = if found_embedding {
            Some(embedding)
        } else if found_opposite {
            let context = t[..open]
                .iter()
                .rev()
                .find_map(|&x| strong(x))
                .unwrap_or(sos);
            Some(if context == embedding {
                embedding
            } else {
                context
            })
        } else {
            None
        };
        if let Some(d) = resolved {
            for pos in [open, close] {
                t[pos] = d;
                let mut j = pos + 1;
                while j < n && pre_w[j] == NSM {
                    t[j] = d;
                    j += 1;
                }
            }
        }
    }

    // N1, N2.
    let mut i = 0;
    while i < n {
        if is_neutral_or_isolate(t[i]) {
            let start = i;
            while i < n && is_neutral_or_isolate(t[i]) {
                i += 1;
            }
            let lead = if start == 0 {
                sos
            } else {
                strong(t[start - 1]).unwrap_or(embedding)
            };
            let trail = if i == n {
                eos
            } else {
                strong(t[i]).unwrap_or(embedding)
            };
            let d = if lead == trail { lead } else { embedding };
            t[start..i].fill(d);
        } else {
            i += 1;
        }
    }

    for (k, &i) in idx.iter().enumerate() {
        types[i] = t[k];
    }
}

/// BD16: bracket pairs as positions within the sequence, sorted by opener.
fn bracket_pairs(
    idx: &[usize],
    t: &[u8],
    brackets: &impl Fn(usize) -> Option<BracketInfo>,
) -> Vec<(usize, usize)> {
    const STACK_LIMIT: usize = 63;
    let mut stack: Vec<(u32, usize)> = Vec::new();
    let mut pairs = Vec::new();
    for (pos, &i) in idx.iter().enumerate() {
        if t[pos] != ON {
            continue;
        }
        let Some(info) = brackets(i) else { continue };
        match info.kind {
            BracketType::Open => {
                if stack.len() == STACK_LIMIT {
                    break;
                }
                stack.push((info.id, pos));
            }
            BracketType::Close => {
                if let Some(depth) = stack.iter().rposition(|&(id, _)| id == info.id) {
                    pairs.push((stack[depth].1, pos));
                    stack.truncate(depth);
                }
            }
        }
    }
    pairs.sort_unstable();
    pairs
}

/// Rule L1 for one line.
///
/// `levels` are [`ResolvedParagraph::levels`] restricted to the line. Segment separators,
/// paragraph separators and trailing white space are reset to the paragraph level; removed
/// characters receive the level of the preceding character.
#[must_use]
pub fn line_levels(classes: &[BidiClass], levels: &[u8], para_level: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(levels.len());
    let mut previous = para_level;
    for &level in levels {
        if level != REMOVED {
            previous = level;
        }
        out.push(previous);
    }
    let resettable = |class: BidiClass| {
        let class = class as u8;
        matches!(class, WS | LRI | RLI | FSI | PDI) || is_removed_by_x9(class)
    };
    let mut i = out.len();
    while i > 0 && resettable(classes[i - 1]) {
        i -= 1;
        out[i] = para_level;
    }
    for i in 0..out.len() {
        if matches!(classes[i] as u8, S | B) {
            out[i] = para_level;
            let mut j = i;
            while j > 0 && resettable(classes[j - 1]) {
                j -= 1;
                out[j] = para_level;
            }
        }
    }
    out
}

/// Rule L2: the visual order (left to right) of logical indices for one line's levels.
#[must_use]
pub fn reorder_visual(levels: &[u8]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..levels.len()).collect();
    let Some(&max) = levels.iter().max() else {
        return order;
    };
    let min_odd = levels
        .iter()
        .copied()
        .filter(|l| l & 1 == 1)
        .min()
        .unwrap_or(max + 1);
    let mut level = max;
    while level >= min_odd && level > 0 {
        let mut i = 0;
        while i < order.len() {
            if levels[order[i]] >= level {
                let start = i;
                while i < order.len() && levels[order[i]] >= level {
                    i += 1;
                }
                order[start..i].reverse();
            } else {
                i += 1;
            }
        }
        level -= 1;
    }
    order
}

/// One paragraph of a [`BidiParagraphs`] analysis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BidiParagraph {
    /// Byte range of the paragraph, including its separator.
    pub range: core::ops::Range<usize>,
    /// Paragraph embedding level.
    pub level: u8,
}

/// The bidi analysis of a string: paragraphs (P1) and a resolved level per byte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BidiParagraphs {
    /// The paragraphs of the text.
    pub paragraphs: Vec<BidiParagraph>,
    /// Resolved level for every byte of the text; X9-removed characters take the level of
    /// the preceding character.
    pub levels: Vec<u8>,
    /// The `Bidi_Class` of every byte's character.
    pub classes: Vec<BidiClass>,
}

impl BidiParagraphs {
    /// Run the bidi algorithm over `text`. `direction` forces every paragraph's direction.
    #[must_use]
    pub fn new(text: &str, direction: Option<Direction>) -> Self {
        let mut paragraphs = Vec::new();
        let mut levels = vec![0; text.len()];
        let mut byte_classes = vec![BidiClass::L; text.len()];
        let mut start = 0;
        let mut chars: Vec<(usize, char)> = Vec::new();
        let mut classes: Vec<BidiClass> = Vec::new();
        let mut iter = text.char_indices().peekable();
        while let Some((i, ch)) = iter.next() {
            let class = bidi_class(ch);
            chars.push((i, ch));
            classes.push(class);
            let end_of_paragraph = class == BidiClass::B
                && !(ch == '\r' && iter.peek().is_some_and(|&(_, c)| c == '\n'));
            if end_of_paragraph || iter.peek().is_none() {
                let end = i + ch.len_utf8();
                let resolved =
                    resolve_paragraph(&classes, |k| BracketInfo::of(chars[k].1), direction);
                for ((k, &(offset, c)), &level) in
                    chars.iter().enumerate().zip(&resolved.display_levels())
                {
                    for b in offset..offset + c.len_utf8() {
                        levels[b] = level;
                        byte_classes[b] = classes[k];
                    }
                }
                paragraphs.push(BidiParagraph {
                    range: start..end,
                    level: resolved.level,
                });
                start = end;
                chars.clear();
                classes.clear();
            }
        }
        Self {
            paragraphs,
            levels,
            classes: byte_classes,
        }
    }

    /// Whether any byte is at a right-to-left level.
    #[must_use]
    pub fn has_rtl(&self) -> bool {
        self.levels.iter().any(|l| l & 1 == 1)
    }
}
