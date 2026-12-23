//! Allocation-free Unicode 18 extended grapheme cluster segmentation (UAX #29).

#![no_std]

mod engine;
mod properties;

pub use properties::UNICODE_VERSION;

use core::iter::FusedIterator;
use engine::RiRun;

/// Iterates over extended grapheme clusters, borrowing slices of `text`.
pub fn graphemes(text: &str) -> Graphemes<'_> {
    Graphemes(grapheme_indices(text))
}

/// Iterates over clusters and their starting byte offsets in the original string.
pub fn grapheme_indices(text: &str) -> GraphemeIndices<'_> {
    GraphemeIndices {
        text,
        front: 0,
        back: text.len(),
        reverse_ri: RiRun::default(),
    }
}

/// Whether `ch` neither joins a character like it nor lets one join: whatever comes before them,
/// there is a cluster boundary between two characters for which this is true.
///
/// True for most letters, ideographs, symbols, whole Hangul syllables and single emoji; false for
/// marks, joiners, controls, regional indicators, conjoining jamo and prepended characters. A
/// character that is not alike may still join `ch`, on either side.
#[inline]
#[must_use]
pub fn stands_apart(ch: char) -> bool {
    engine::stands_apart(ch)
}

/// Double-ended iterator returned by [`grapheme_indices`].
#[derive(Clone, Debug)]
pub struct GraphemeIndices<'a> {
    text: &'a str,
    front: usize,
    back: usize,
    reverse_ri: RiRun,
}

impl<'a> Iterator for GraphemeIndices<'a> {
    type Item = (usize, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        let start = self.front;
        let length = engine::first_len(&self.text[start..self.back])?;
        self.front += length;
        Some((start, &self.text[start..self.front]))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (
            usize::from(self.front < self.back),
            Some(self.back - self.front),
        )
    }
}

impl DoubleEndedIterator for GraphemeIndices<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let end = self.back;
        self.back = engine::last_start(self.text, self.front, end, &mut self.reverse_ri)?;
        Some((self.back, &self.text[self.back..end]))
    }
}

impl FusedIterator for GraphemeIndices<'_> {}

/// Double-ended iterator returned by [`graphemes`].
#[derive(Clone, Debug)]
pub struct Graphemes<'a>(GraphemeIndices<'a>);

impl<'a> Iterator for Graphemes<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(_, cluster)| cluster)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl DoubleEndedIterator for Graphemes<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back().map(|(_, cluster)| cluster)
    }
}

impl FusedIterator for Graphemes<'_> {}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::{grapheme_indices, stands_apart};
    use std::{collections::BTreeMap, format};

    /// Characters that stand apart never join each other, whatever comes before them. The table's
    /// properties are all that segmentation knows of a character, so one character of each kind
    /// answers for every code point.
    #[test]
    fn characters_that_stand_apart_never_join_each_other() {
        let mut kinds = BTreeMap::new();
        let mut apart = 0;
        for ch in ('\0'..=char::MAX).filter(|&ch| stands_apart(ch)) {
            kinds.entry(crate::properties::lookup(ch)).or_insert(ch);
            apart += 1;
        }
        // Most of Unicode, or a caller gains nothing.
        assert!(apart > 1_000_000, "{apart}");
        for before in [
            "",
            "\u{600}",
            "क\u{94d}",
            "\u{1cf5}\u{301}",
            "😀\u{200d}",
            "\u{1f1e6}",
        ] {
            for left in kinds.values() {
                for right in kinds.values() {
                    let text = format!("{before}{left}{right}");
                    let at = text.len() - right.len_utf8();
                    assert!(
                        grapheme_indices(&text).any(|(start, _)| start == at),
                        "{before:?} {left:?} {right:?}"
                    );
                }
            }
        }
        for ch in ['a', '界', '│', 'é', '가', '각', '😀', 'क'] {
            assert!(stands_apart(ch), "{ch:?}");
        }
        for ch in [
            '\r',
            '\u{85}',
            '\u{301}',
            '\u{200d}',
            '\u{fe0f}',
            '\u{1f1e6}',
            '\u{600}',
            '\u{903}',
            '\u{1100}',
            '\u{1161}',
            '\u{11a8}',
            '\u{94d}',
            '\u{1f3fd}',
            // A letter to every other rule, a linker to GB9c.
            '\u{1cf5}',
        ] {
            assert!(!stands_apart(ch), "{ch:?}");
        }
    }

    #[test]
    fn cached_ri_run_survives_front_consumption_and_clone() {
        let mut iter = grapheme_indices("\u{600}🇦🇧🇨🇩🇪🇫🇬🇭🇮\u{301}");
        assert_eq!(iter.next_back(), Some((34, "🇮\u{301}")));
        assert_eq!(iter.next(), Some((0, "\u{600}🇦🇧")));
        let mut fork = iter.clone();
        assert_eq!(iter.next_back(), Some((26, "🇬🇭")));
        assert_eq!(iter.next(), Some((10, "🇨🇩")));
        assert_eq!(iter.next_back(), Some((18, "🇪🇫")));
        assert_eq!(iter.next(), None);
        assert_eq!(fork.next(), Some((10, "🇨🇩")));
        assert_eq!(fork.next(), Some((18, "🇪🇫")));
        assert_eq!(fork.next_back(), Some((26, "🇬🇭")));
        assert_eq!(fork.next_back(), None);
    }
}
