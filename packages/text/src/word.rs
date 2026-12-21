//! Word boundaries (UAX #29, Unicode 18.0.0), with dictionary-based tailoring for Thai, Lao,
//! Khmer and Myanmar text.

use core::ops::Range;

use crate::dictionary;
use crate::props::{LineBreak, WordBreak, emoji_properties, line_break, word_break};

const fn is_ignorable(wb: WordBreak) -> bool {
    matches!(wb, WordBreak::Extend | WordBreak::Format | WordBreak::ZWJ)
}

const fn is_newline(wb: WordBreak) -> bool {
    matches!(wb, WordBreak::Newline | WordBreak::CR | WordBreak::LF)
}

const fn is_ahletter(wb: WordBreak) -> bool {
    matches!(wb, WordBreak::ALetter | WordBreak::HebrewLetter)
}

const fn is_mid_letter(wb: WordBreak) -> bool {
    matches!(
        wb,
        WordBreak::MidLetter | WordBreak::MidNumLet | WordBreak::SingleQuote
    )
}

const fn is_mid_num(wb: WordBreak) -> bool {
    matches!(
        wb,
        WordBreak::MidNum | WordBreak::MidNumLet | WordBreak::SingleQuote
    )
}

/// UAX #29 default word boundaries of `text` as byte offsets, including `0` and `text.len()`
/// (for non-empty text).
#[must_use]
#[allow(clippy::many_single_char_names)] // a, b, c, d follow the UAX #29 rule notation.
pub fn word_boundaries(text: &str) -> Vec<usize> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let props: Vec<WordBreak> = chars.iter().map(|&(_, c)| word_break(c)).collect();
    let mut out = Vec::with_capacity(chars.len() / 4 + 2);
    if chars.is_empty() {
        return out;
    }
    out.push(0);
    let n = chars.len();
    // WB4: an Extend/Format/ZWJ is absorbed into the preceding character unless that is a newline.
    let absorbed: Vec<bool> = (0..n)
        .map(|i| i > 0 && is_ignorable(props[i]) && !is_newline(props[i - 1]))
        .collect();
    let prev_base = |i: usize| (0..i).rev().find(|&j| !absorbed[j]);
    let next_base = |i: usize| (i + 1..n).find(|&j| !absorbed[j]);
    // Effective regional indicators ending at the previous base character.
    let mut ri_run = usize::from(props[0] == WordBreak::RegionalIndicator);
    let mut last_base: Option<usize> = Some(0);
    for i in 1..n {
        let p = props[i - 1];
        let c = props[i];
        let keep = if p == WordBreak::CR && c == WordBreak::LF {
            true
        } else if is_newline(p) || is_newline(c) {
            false
        } else if (p == WordBreak::ZWJ && emoji_properties(chars[i].1).extended_pictographic())
            || (p == WordBreak::WSegSpace && c == WordBreak::WSegSpace)
            || absorbed[i]
        {
            true
        } else {
            let a = last_base.map_or(WordBreak::Other, |j| props[j]);
            let b = last_base.and_then(prev_base).map(|j| props[j]);
            let d = next_base(i).map(|j| props[j]);
            let ahl = is_ahletter;
            (ahl(a) && ahl(c))
                || (ahl(a) && is_mid_letter(c) && d.is_some_and(ahl))
                || (b.is_some_and(ahl) && is_mid_letter(a) && ahl(c))
                || (a == WordBreak::HebrewLetter && c == WordBreak::SingleQuote)
                || (a == WordBreak::HebrewLetter
                    && c == WordBreak::DoubleQuote
                    && d == Some(WordBreak::HebrewLetter))
                || (b == Some(WordBreak::HebrewLetter)
                    && a == WordBreak::DoubleQuote
                    && c == WordBreak::HebrewLetter)
                || (a == WordBreak::Numeric && c == WordBreak::Numeric)
                || (ahl(a) && c == WordBreak::Numeric)
                || (a == WordBreak::Numeric && ahl(c))
                || (b == Some(WordBreak::Numeric) && is_mid_num(a) && c == WordBreak::Numeric)
                || (a == WordBreak::Numeric && is_mid_num(c) && d == Some(WordBreak::Numeric))
                || (a == WordBreak::Katakana && c == WordBreak::Katakana)
                || (matches!(
                    a,
                    WordBreak::ALetter
                        | WordBreak::HebrewLetter
                        | WordBreak::Numeric
                        | WordBreak::Katakana
                        | WordBreak::ExtendNumLet
                ) && c == WordBreak::ExtendNumLet)
                || (a == WordBreak::ExtendNumLet
                    && matches!(
                        c,
                        WordBreak::ALetter
                            | WordBreak::HebrewLetter
                            | WordBreak::Numeric
                            | WordBreak::Katakana
                    ))
                || (a == WordBreak::RegionalIndicator
                    && c == WordBreak::RegionalIndicator
                    && ri_run % 2 == 1)
        };
        if !absorbed[i] {
            // Track runs of effective regional indicators.
            if c == WordBreak::RegionalIndicator {
                let continues = last_base.is_some_and(|j| props[j] == WordBreak::RegionalIndicator);
                ri_run = if continues { ri_run + 1 } else { 1 };
            } else {
                ri_run = 0;
            }
            last_base = Some(i);
        }
        if !keep {
            out.push(chars[i].0);
        }
    }
    out.push(text.len());
    out
}

/// One word segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WordSegment {
    /// Byte range in the text.
    pub range: Range<usize>,
    /// Whether the segment contains a letter, number, ideograph or complex-context character
    /// (as opposed to spaces or punctuation).
    pub word_like: bool,
}

/// Word segments of `text`, splitting runs of Thai, Lao, Khmer and Myanmar with the built-in
/// dictionaries.
#[must_use]
pub fn word_segments(text: &str) -> Vec<WordSegment> {
    let mut boundaries = word_boundaries(text);
    add_dictionary_boundaries(text, &mut boundaries);
    boundaries
        .windows(2)
        .map(|w| {
            let range = w[0]..w[1];
            let word_like = text[range.clone()].chars().any(|c| {
                let wb = word_break(c);
                matches!(
                    wb,
                    WordBreak::ALetter
                        | WordBreak::HebrewLetter
                        | WordBreak::Numeric
                        | WordBreak::Katakana
                ) || matches!(line_break(c), LineBreak::SA | LineBreak::ID)
                    || crate::props::general_category(c).is_letter()
            });
            WordSegment { range, word_like }
        })
        .collect()
}

/// Insert dictionary boundaries inside runs of complex-context (`lb=SA`) text into a sorted
/// boundary list.
pub(crate) fn add_dictionary_boundaries(text: &str, boundaries: &mut Vec<usize>) {
    let runs = complex_runs(text);
    if runs.is_empty() {
        return;
    }
    // Inside a run the dictionary replaces the default (per-character) boundaries.
    boundaries.retain(|&b| !runs.iter().any(|run| run.start < b && b < run.end));
    for run in runs {
        boundaries.extend(
            dictionary::segment(&text[run.clone()])
                .into_iter()
                .map(|b| b + run.start),
        );
    }
    boundaries.sort_unstable();
    boundaries.dedup();
}

/// Maximal runs of characters with `Line_Break=SA` (plus their combining marks).
pub(crate) fn complex_runs(text: &str) -> Vec<Range<usize>> {
    let mut runs = Vec::new();
    let mut start: Option<usize> = None;
    for (i, ch) in text.char_indices() {
        let lb = line_break(ch);
        let inside = lb == LineBreak::SA
            || (start.is_some() && matches!(lb, LineBreak::CM | LineBreak::ZWJ));
        match (inside, start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                runs.push(s..i);
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        runs.push(s..text.len());
    }
    runs
}
