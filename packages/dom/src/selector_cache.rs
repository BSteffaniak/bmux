//! Selector lists parsed lately, by their text: scripts call `matches` and `querySelector` with
//! the same few strings over and over, and parsing one costs more than matching it.

use std::sync::{Mutex, MutexGuard, PoisonError};

use bmux_css::selectors::SelectorList;

use crate::dom::Dom;
use crate::error::{DomError, DomResult};

/// How many texts are remembered: each belongs to one set of places, whose least recently used
/// text makes room for a new one.
const PLACES: usize = SETS * WAYS;
const SETS: usize = 16;
const WAYS: usize = 4;
/// Longer texts are parsed each time, so that the cache stays small.
const LONGEST: usize = 4096;

/// A text and what it parses to (`None` when it does not parse).
type Entry = Option<(Box<str>, Option<SelectorList>)>;

/// See the module documentation. Empty (and without an allocation) until its first text.
/// (Only one thread queries at a time; the lock lets others read the document meanwhile.)
#[derive(Debug, Default)]
pub struct SelectorCache(Mutex<Vec<Entry>>);

impl Clone for SelectorCache {
    fn clone(&self) -> Self {
        Self(Mutex::new(self.entries().clone()))
    }
}

impl SelectorCache {
    fn entries(&self) -> MutexGuard<'_, Vec<Entry>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What [`Dom::parse_selector_list`] returns for `text`.
    ///
    /// # Errors
    ///
    /// * [`DomError::Syntax`] when the selectors do not parse.
    pub fn parse(&self, text: &str) -> DomResult<SelectorList> {
        if text.len() > LONGEST {
            return Dom::parse_selector_list(text);
        }
        let mut entries = self.entries();
        if entries.is_empty() {
            entries.resize(PLACES, None);
        }
        let set = &mut entries[set_of(text)..][..WAYS];
        // The most recently used first.
        let known = set
            .iter()
            .position(|entry| entry.as_ref().is_some_and(|(known, _)| **known == *text));
        if let Some(at) = known {
            set[..=at].rotate_right(1);
        } else {
            set.rotate_right(1);
            set[0] = Some((text.into(), Dom::parse_selector_list(text).ok()));
        }
        let list = set[0].as_ref().and_then(|(_, list)| list.clone());
        drop(entries);
        list.ok_or(DomError::Syntax)
    }
}

/// The first place of `text`'s set (from an FNV-1a hash of its bytes).
fn set_of(text: &str) -> usize {
    let hash = text.bytes().fold(0x811C_9DC5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    (hash ^ (hash >> 16)) as usize % SETS * WAYS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_always_parses_to_its_own_list() {
        let cache = SelectorCache::default();
        // More texts than places, so that they push each other out, some of them invalid.
        let texts: Vec<String> = (0..400)
            .map(|i| match i % 4 {
                0 => format!(".c{i} > a"),
                1 => format!("#i{i}, p:not(.x{i})"),
                2 => format!("..c{i}"),
                _ => format!("div:nth-child({i}n + 1)"),
            })
            .collect();
        for round in 0..3 {
            for (i, text) in texts.iter().enumerate() {
                let want = Dom::parse_selector_list(text);
                assert_eq!(want.is_err(), i % 4 == 2, "{text}");
                // Twice: parsed, then remembered.
                assert_eq!(cache.parse(text), want, "{text} in round {round}");
                assert_eq!(cache.parse(text), want, "{text} in round {round}");
            }
        }
        assert_eq!(cache.entries().len(), PLACES);
        assert!(cache.entries().iter().all(Option::is_some));
    }

    #[test]
    fn a_set_keeps_the_texts_used_last() {
        let cache = SelectorCache::default();
        let set = set_of("p");
        let mut same = (0..).map(|i| format!(".x{i}")).filter(|t| set_of(t) == set);
        cache.parse("p").unwrap();
        for _ in 0..10 {
            cache.parse(&same.next().unwrap()).unwrap();
            cache.parse("p").unwrap();
        }
        let entries = cache.entries().clone();
        let kept: Vec<&str> = entries[set..set + WAYS]
            .iter()
            .flatten()
            .map(|(text, _)| &**text)
            .collect();
        assert_eq!(kept.len(), WAYS);
        assert_eq!(kept[0], "p");
    }

    #[test]
    fn long_texts_are_not_kept() {
        let cache = SelectorCache::default();
        let long = vec!["div"; LONGEST].join(",");
        assert_eq!(cache.parse(&long), Dom::parse_selector_list(&long));
        assert!(cache.entries().is_empty());
        assert_eq!(cache.parse(""), Err(DomError::Syntax));
    }
}
