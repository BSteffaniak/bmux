//! Dictionary-based word segmentation for scripts written without spaces (Thai, Lao, Khmer,
//! Myanmar).
//!
//! Each dictionary is a compact, front-coded, sorted word list generated from the ICU word
//! break dictionaries by `tests/generate_dictionaries.rs`. Characters are stored as one-byte
//! codes into a per-dictionary alphabet. Segmentation is a dynamic program over grapheme
//! cluster boundaries that minimises, in order, the number of clusters not covered by a
//! dictionary word and the number of segments.

use bmux_unicode_segmentation::grapheme_indices;

/// A built-in word list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    /// Thai (U+0E00–U+0E7F).
    Thai,
    /// Lao (U+0E80–U+0EFF).
    Lao,
    /// Khmer (U+1780–U+17FF, U+19E0–U+19FF).
    Khmer,
    /// Myanmar (U+1000–U+109F, U+A9E0–U+A9FF, U+AA60–U+AA7F).
    Myanmar,
}

impl Language {
    /// The dictionary language for a character, if any.
    #[must_use]
    pub const fn of(ch: char) -> Option<Self> {
        match ch as u32 {
            0x0E00..=0x0E7F => Some(Self::Thai),
            0x0E80..=0x0EFF => Some(Self::Lao),
            0x1780..=0x17FF | 0x19E0..=0x19FF => Some(Self::Khmer),
            0x1000..=0x109F | 0xA9E0..=0xA9FF | 0xAA60..=0xAA7F => Some(Self::Myanmar),
            _ => None,
        }
    }

    const fn data(self) -> Option<&'static [u8]> {
        match self {
            #[cfg(feature = "dictionary-thai")]
            Self::Thai => Some(include_bytes!("dictionary/thai.dict")),
            #[cfg(feature = "dictionary-lao")]
            Self::Lao => Some(include_bytes!("dictionary/lao.dict")),
            #[cfg(feature = "dictionary-khmer")]
            Self::Khmer => Some(include_bytes!("dictionary/khmer.dict")),
            #[cfg(feature = "dictionary-myanmar")]
            Self::Myanmar => Some(include_bytes!("dictionary/myanmar.dict")),
            #[allow(unreachable_patterns)] // Reachable when a dictionary feature is off.
            _ => None,
        }
    }

    /// The built-in dictionary, if its feature is enabled.
    #[must_use]
    pub fn dictionary(self) -> Option<Dictionary> {
        Dictionary::parse(self.data()?)
    }
}

/// A read-only view of one compact dictionary.
#[derive(Clone, Copy, Debug)]
pub struct Dictionary {
    alphabet: &'static [u8],
    offsets: &'static [u8],
    words: &'static [u8],
    word_count: usize,
    block: usize,
    max_len: usize,
}

const MAGIC: &[u8; 4] = b"BTD1";

fn u16_at(data: &[u8], at: usize) -> Option<usize> {
    Some(usize::from(u16::from_le_bytes(
        data.get(at..at + 2)?.try_into().ok()?,
    )))
}

fn u32_at(data: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?)).ok()
}

/// Result of looking a code sequence up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lookup {
    exact: bool,
    longer: bool,
}

impl Dictionary {
    /// Parse a dictionary blob (`BTD1` format).
    #[must_use]
    pub fn parse(data: &'static [u8]) -> Option<Self> {
        if data.get(..4)? != MAGIC {
            return None;
        }
        let alphabet_len = u16_at(data, 4)?;
        let alphabet = data.get(6..6 + alphabet_len * 4)?;
        let mut at = 6 + alphabet_len * 4;
        let word_count = u32_at(data, at)?;
        let block = u16_at(data, at + 4)?;
        let max_len = u16_at(data, at + 6)?;
        let blocks = u32_at(data, at + 8)?;
        at += 12;
        let offsets = data.get(at..at + blocks * 4)?;
        let words = data.get(at + blocks * 4..)?;
        Some(Self {
            alphabet,
            offsets,
            words,
            word_count,
            block,
            max_len,
        })
    }

    /// The number of words.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.word_count
    }

    /// Whether the dictionary is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.word_count == 0
    }

    fn code(&self, ch: char) -> Option<u8> {
        let cp = u32::from(ch);
        let (mut lo, mut hi) = (0, self.alphabet.len() / 4);
        while lo < hi {
            let mid = usize::midpoint(lo, hi);
            let value = u32::from_le_bytes(self.alphabet[mid * 4..mid * 4 + 4].try_into().ok()?);
            match value.cmp(&cp) {
                core::cmp::Ordering::Less => lo = mid + 1,
                core::cmp::Ordering::Greater => hi = mid,
                core::cmp::Ordering::Equal => return u8::try_from(mid + 1).ok(),
            }
        }
        None
    }

    const fn block_count(&self) -> usize {
        self.offsets.len() / 4
    }

    /// Decode block `b`, calling `visit` with each word until it returns false.
    fn scan_block(&self, b: usize, mut visit: impl FnMut(&[u8]) -> bool) {
        let Some(mut at) = u32_at(self.offsets, b * 4) else {
            return;
        };
        let mut word: Vec<u8> = Vec::with_capacity(32);
        for _ in 0..self.block {
            let (Some(&prefix), Some(&len)) = (self.words.get(at), self.words.get(at + 1)) else {
                return;
            };
            let Some(suffix) = self.words.get(at + 2..at + 2 + usize::from(len)) else {
                return;
            };
            word.truncate(usize::from(prefix));
            word.extend_from_slice(suffix);
            at += 2 + usize::from(len);
            if !visit(&word) {
                return;
            }
        }
    }

    /// The first word of block `b`, which is stored without a shared prefix.
    fn first_word_of_block(&self, b: usize) -> &'static [u8] {
        let words = self.words;
        u32_at(self.offsets, b * 4)
            .and_then(|at| {
                let len = usize::from(*words.get(at + 1)?);
                words.get(at + 2..at + 2 + len)
            })
            .unwrap_or(&[])
    }

    fn lookup(&self, key: &[u8]) -> Lookup {
        // Last block whose first word is <= key.
        let (mut lo, mut hi) = (0, self.block_count());
        while lo < hi {
            let mid = usize::midpoint(lo, hi);
            if self.first_word_of_block(mid) <= key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut result = Lookup {
            exact: false,
            longer: false,
        };
        let start = lo.saturating_sub(1);
        for b in start..(start + 2).min(self.block_count()) {
            let mut done = false;
            self.scan_block(b, |w| {
                if w < key {
                    return true;
                }
                if w == key {
                    result.exact = true;
                    return true;
                }
                result.longer = w.starts_with(key);
                done = true;
                false
            });
            if done {
                break;
            }
        }
        result
    }

    /// Whether `word` is in the dictionary.
    #[must_use]
    pub fn contains(&self, word: &str) -> bool {
        let codes: Option<Vec<u8>> = word.chars().map(|c| self.code(c)).collect();
        codes.is_some_and(|codes| self.lookup(&codes).exact)
    }

    /// Byte lengths of every dictionary word that is a prefix of `text` and ends on one of
    /// `ends` (sorted byte offsets into `text`).
    fn prefixes(&self, text: &str, ends: &[usize], out: &mut Vec<usize>) {
        out.clear();
        let mut codes = Vec::with_capacity(self.max_len);
        let mut chars = text.char_indices().peekable();
        let mut end_iter = ends.iter().peekable();
        while let Some((_, ch)) = chars.next() {
            let Some(code) = self.code(ch) else { return };
            codes.push(code);
            if codes.len() > self.max_len {
                return;
            }
            let at = chars.peek().map_or(text.len(), |&(i, _)| i);
            while end_iter.peek().is_some_and(|&&e| e < at) {
                end_iter.next();
            }
            let on_boundary = end_iter.peek().is_some_and(|&&e| e == at);
            let found = self.lookup(&codes);
            if found.exact && on_boundary {
                out.push(at);
            }
            if !found.longer {
                return;
            }
        }
    }
}

/// Characters that never start a dictionary segment (repetition and abbreviation marks).
const fn attaches_to_previous(ch: char) -> bool {
    matches!(
        ch,
        '\u{0E2F}' | '\u{0E46}' | '\u{0EC6}' | '\u{17D4}'..='\u{17D6}'
    )
}

/// Interior word boundaries (byte offsets, excluding `0` and `text.len()`) of a run of
/// complex-context text. Text in several dictionary scripts is split per script first.
#[must_use]
pub fn segment(text: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut current: Option<Language> = None;
    for (i, ch) in text.char_indices() {
        let language = Language::of(ch);
        if language.is_some() && language != current {
            if i > start {
                if let Some(lang) = current {
                    segment_language(&text[start..i], lang, start, &mut out);
                }
                out.push(i);
            }
            start = i;
            current = language;
        }
    }
    if let Some(lang) = current {
        segment_language(&text[start..], lang, start, &mut out);
    }
    out.retain(|&b| b > 0 && b < text.len());
    out.sort_unstable();
    out.dedup();
    out
}

#[derive(Clone, Copy)]
struct Cost {
    unknown: usize,
    segments: usize,
    from: usize,
    ends_unknown: bool,
}

impl Cost {
    const fn key(&self) -> (usize, usize) {
        (self.unknown, self.segments)
    }
}

fn segment_language(text: &str, language: Language, base: usize, out: &mut Vec<usize>) {
    let Some(dictionary) = language.dictionary() else {
        return;
    };
    let mut ends: Vec<usize> = grapheme_indices(text).map(|(i, _)| i).skip(1).collect();
    ends.push(text.len());
    let mut points = vec![0];
    points.extend_from_slice(&ends);
    let index_of = |offset: usize| points.binary_search(&offset).ok();
    let n = points.len();
    let mut best: Vec<Option<Cost>> = vec![None; n];
    best[0] = Some(Cost {
        unknown: 0,
        segments: 0,
        from: 0,
        ends_unknown: false,
    });
    let mut found = Vec::new();
    let relax = |best: &mut Vec<Option<Cost>>, j: usize, cost: Cost| {
        if best[j].is_none_or(|old| cost.key() < old.key()) {
            best[j] = Some(cost);
        }
    };
    for i in 0..n - 1 {
        let Some(here) = best[i] else { continue };
        let rest = &text[points[i]..];
        let local_ends: Vec<usize> = ends[i..].iter().map(|e| e - points[i]).collect();
        dictionary.prefixes(rest, &local_ends, &mut found);
        for &len in &found {
            if let Some(j) = index_of(points[i] + len) {
                relax(
                    &mut best,
                    j,
                    Cost {
                        unknown: here.unknown,
                        segments: here.segments + 1,
                        from: i,
                        ends_unknown: false,
                    },
                );
            }
        }
        relax(
            &mut best,
            i + 1,
            Cost {
                unknown: here.unknown + 1,
                segments: here.segments + usize::from(!here.ends_unknown),
                from: i,
                ends_unknown: true,
            },
        );
    }
    // Walk back, merging adjacent unknown clusters into one segment.
    let mut cuts = Vec::new();
    let mut j = n - 1;
    while j > 0 {
        let cost = best[j].expect("every cluster boundary is reachable");
        let i = cost.from;
        let merge = cost.ends_unknown && best[i].is_some_and(|c| c.ends_unknown);
        if !merge && i > 0 {
            cuts.push(points[i]);
        }
        j = i;
    }
    for cut in cuts {
        if !text[cut..].chars().next().is_some_and(attaches_to_previous) {
            out.push(base + cut);
        }
    }
}
