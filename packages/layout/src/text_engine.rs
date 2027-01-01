//! A [`TextMeasurer`] backed by `bmux_text`.
//!
//! It provides UAX #14 line breaking with the CSS `line-break` / `word-break` / `hyphens`
//! tailorings, UAX #9 bidi levels (used to reorder line content visually), and advances from
//! a `bmux_text` [`ShapingFont`] through its shaper.
//!
//! Shaping is the expensive part of measuring text with a real font, and pages repeat the
//! same words over and over (and lay them out again on every change), so a [`ShapeCache`]
//! can keep shaped words across layouts: text is shaped word by word (each word with the
//! spaces after it), as browsers' word shape caches do.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::{Hyphens as CssHyphens, LineBreak as CssLineBreak, WordBreak};
use bmux_text::bidi::{BidiParagraphs, Direction};
use bmux_text::font::ShapingFont;
use bmux_text::linebreak::{
    Hyphens, LineBreakOptions, LineBreakStrictness, WordBreakMode, line_breaks,
};
use bmux_text::props::Script;
use bmux_text::shape::{ShapeRequest, shape, shape_upright};
use bmux_text::vertical::{GlyphOrientation, TextOrientation, orientation_runs};

use crate::text::{BreakAfter, FontMetrics, TextMeasurer, TextSegment, upright_orientation};

/// Words longer than this (in bytes) are shaped without the cache.
const CACHED_WORD_BYTES: usize = 64;

/// Words a cache keeps before it starts over.
const CACHED_WORDS: usize = 32 * 1024;

/// `(cluster end, advance)` per grapheme cluster of a shaped word.
type Clusters = Arc<[(usize, f32)]>;

/// Shaped words by key ([`word_key`]: the font size, and whether set upright) and word.
type Words = BTreeMap<u32, BTreeMap<Box<str>, Clusters>>;

/// The cache key of words shaped at font size `size`: its bits, with the sign bit (never set
/// for a font size) for words set upright in a vertical line.
const fn word_key(size: f32, upright: bool) -> u32 {
    let bits = size.to_bits();
    if upright { bits | 1 << 31 } else { bits }
}

/// Shaped words for one font face, kept across layouts.
///
/// The cache belongs to one face: hand it only to measurers of the face it was filled with.
/// Measurers forked for other threads ([`TextMeasurer::fork`]) read a snapshot of it
/// (shared, never copied while nothing changes it) and keep what they shape themselves
/// apart; the measurer they were forked from takes that in when they are done
/// ([`TextMeasurer::adopt`]), so each word is shaped once.
#[derive(Debug, Default)]
pub struct ShapeCache {
    /// `(cluster end, advance)` per grapheme cluster, by font size (bits) and word.
    words: RefCell<Arc<Words>>,
    /// Number of cached words over all sizes.
    count: std::cell::Cell<usize>,
}

impl ShapeCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of cached words.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.count.get()
    }

    /// Whether the cache is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count.get() == 0
    }

    /// Drops every cached word.
    pub fn clear(&self) {
        *self.words.borrow_mut() = Arc::default();
        self.count.set(0);
    }

    fn get(&self, key: u32, word: &str) -> Option<Clusters> {
        self.words.borrow().get(&key)?.get(word).cloned()
    }

    fn insert(&self, key: u32, word: &str, clusters: Clusters) {
        if self.count.get() >= CACHED_WORDS {
            self.clear();
        }
        let mut words = self.words.borrow_mut();
        if Arc::make_mut(&mut words)
            .entry(key)
            .or_default()
            .insert(Box::from(word), clusters)
            .is_none()
        {
            self.count.set(self.count.get() + 1);
        }
    }

    /// The words cached now, shared (forks read them).
    fn snapshot(&self) -> Arc<Words> {
        Arc::clone(&self.words.borrow())
    }

    /// Take in words shaped elsewhere (by forks).
    fn merge(&self, learned: Words) {
        for (size, words) in learned {
            for (word, clusters) in words {
                if self.count.get() >= CACHED_WORDS {
                    return;
                }
                let mut all = self.words.borrow_mut();
                if Arc::make_mut(&mut all)
                    .entry(size)
                    .or_default()
                    .insert(word, clusters)
                    .is_none()
                {
                    self.count.set(self.count.get() + 1);
                }
            }
        }
    }
}

/// Words a forked measurer shaped that its origin's cache lacked ([`TextMeasurer::learned`]).
struct Learned(Words);

/// Measures text with `bmux_text` and one font face.
pub struct TextEngineMeasurer<'f> {
    font: &'f dyn ShapingFont,
    cache: Option<&'f ShapeCache>,
    /// The font again, when other threads may use it ([`Self::shared`]).
    shared: Option<&'f (dyn ShapingFont + Sync)>,
    /// Words shaped before a fork, read before `cache` (a forked measurer's).
    base: Option<&'f Words>,
    /// Whether vertical text is set upright whatever its `text-orientation`.
    all_upright: bool,
}

impl std::fmt::Debug for TextEngineMeasurer<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextEngineMeasurer").finish_non_exhaustive()
    }
}

impl<'f> TextEngineMeasurer<'f> {
    /// A measurer using `font` for every style.
    #[must_use]
    pub const fn new(font: &'f dyn ShapingFont) -> Self {
        Self {
            font,
            cache: None,
            shared: None,
            base: None,
            all_upright: false,
        }
    }

    /// A measurer using `font` for every style that keeps shaped words in `cache` (which
    /// must only ever hold words shaped with `font`).
    #[must_use]
    pub const fn with_cache(font: &'f dyn ShapingFont, cache: &'f ShapeCache) -> Self {
        Self {
            font,
            cache: Some(cache),
            shared: None,
            base: None,
            all_upright: false,
        }
    }

    /// [`Self::with_cache`] with a font other threads may use: the measurer forks
    /// ([`TextMeasurer::fork`]) into measurers of the same font with caches of their own.
    #[must_use]
    pub const fn shared(font: &'f (dyn ShapingFont + Sync), cache: &'f ShapeCache) -> Self {
        Self {
            font,
            cache: Some(cache),
            shared: Some(font),
            base: None,
            all_upright: false,
        }
    }

    /// This measurer setting every glyph of a vertical line upright, whatever the text's
    /// `text-orientation` or sideways writing mode: for media that cannot turn glyphs, such
    /// as terminal cells, which stack one glyph per row.
    #[must_use]
    pub const fn all_upright(mut self) -> Self {
        self.all_upright = true;
        self
    }

    /// How text of `style` is set in its lines: `None` when every glyph is laid out as
    /// horizontal text (horizontal and sideways lines).
    fn orientation(&self, style: &ComputedValues) -> Option<TextOrientation> {
        use bmux_css::properties::keywords::TextOrientation as Css;
        if self.all_upright && style.inherited.writing_mode.is_vertical() {
            return Some(TextOrientation::Upright);
        }
        upright_orientation(style).map(|o| match o {
            Css::Upright => TextOrientation::Upright,
            _ => TextOrientation::Mixed,
        })
    }
}

/// A [`TextEngineMeasurer`] for another thread: the same font, the words its origin had
/// shaped when it forked (read only, shared), and its own for what it shapes.
struct Forked<'f> {
    font: &'f (dyn ShapingFont + Sync),
    base: Arc<Words>,
    cache: ShapeCache,
    all_upright: bool,
}

impl Forked<'_> {
    fn measurer(&self) -> TextEngineMeasurer<'_> {
        TextEngineMeasurer {
            font: self.font,
            cache: Some(&self.cache),
            shared: None,
            base: Some(&self.base),
            all_upright: self.all_upright,
        }
    }
}

impl TextMeasurer for Forked<'_> {
    fn metrics(&self, style: &ComputedValues) -> FontMetrics {
        self.measurer().metrics(style)
    }

    fn segments(&self, text: &str, style: &ComputedValues, out: &mut Vec<TextSegment>) {
        self.measurer().segments(text, style, out);
    }

    fn clusters(&self, text: &str, style: &ComputedValues, out: &mut Vec<(usize, f32)>) {
        self.measurer().clusters(text, style, out);
    }

    fn bidi_levels(&self, text: &str, rtl: bool) -> Option<Vec<u8>> {
        self.measurer().bidi_levels(text, rtl)
    }

    fn fork(&self) -> Option<Box<dyn TextMeasurer + Send + '_>> {
        Some(Box::new(Forked {
            font: self.font,
            base: Arc::clone(&self.base),
            cache: ShapeCache::new(),
            all_upright: self.all_upright,
        }))
    }

    fn learned(self: Box<Self>) -> Option<Box<dyn std::any::Any + Send>> {
        let words = Arc::unwrap_or_clone(self.cache.words.into_inner());
        (!words.is_empty()).then(|| Box::new(Learned(words)) as Box<dyn std::any::Any + Send>)
    }

    fn adopt(&self, learned: Box<dyn std::any::Any + Send>) {
        if let Ok(learned) = learned.downcast::<Learned>() {
            self.cache.merge(learned.0);
        }
    }
}

/// Splits `text` into words, each with the spaces after it: `(start, word)`.
fn words(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let bytes = text.as_bytes();
    let mut start = 0;
    std::iter::from_fn(move || {
        if start >= bytes.len() {
            return None;
        }
        let mut end = start;
        while end < bytes.len() && bytes[end] != b' ' {
            end += 1;
        }
        while end < bytes.len() && bytes[end] == b' ' {
            end += 1;
        }
        let word = (start, &text[start..end]);
        start = end;
        Some(word)
    })
}

fn options(style: &ComputedValues) -> LineBreakOptions {
    let inherited = &style.inherited;
    LineBreakOptions {
        strictness: match inherited.line_break {
            CssLineBreak::Auto => LineBreakStrictness::Auto,
            CssLineBreak::Loose => LineBreakStrictness::Loose,
            CssLineBreak::Normal => LineBreakStrictness::Normal,
            CssLineBreak::Strict => LineBreakStrictness::Strict,
            CssLineBreak::Anywhere => LineBreakStrictness::Anywhere,
        },
        word_break: match inherited.word_break {
            WordBreak::BreakAll => WordBreakMode::BreakAll,
            WordBreak::KeepAll => WordBreakMode::KeepAll,
            WordBreak::BreakWord => WordBreakMode::BreakWord,
            _ => WordBreakMode::Normal,
        },
        hyphens: match inherited.hyphens {
            CssHyphens::None => Hyphens::None,
            CssHyphens::Manual => Hyphens::Manual,
            CssHyphens::Auto => Hyphens::Auto,
        },
        ..LineBreakOptions::default()
    }
}

impl TextEngineMeasurer<'_> {
    /// `(cluster end, advance)` per grapheme cluster with letter / word spacing applied.
    /// In vertical lines with upright text, clusters set upright advance down the line by
    /// their vertical advances, the others by their horizontal ones (turned with the line).
    fn advances(&self, text: &str, style: &ComputedValues) -> Vec<(usize, f32)> {
        let size = style.inherited.font_size;
        let orientation = self.orientation(style);
        let mut clusters = Vec::new();
        match self.cache {
            Some(cache) => {
                for (start, word) in words(text) {
                    match orientation {
                        None => self.word_into(cache, (word, start), size, false, &mut clusters),
                        Some(orientation) => {
                            for (range, set) in orientation_runs(word, orientation) {
                                let upright = set == GlyphOrientation::Upright;
                                let piece = (&word[range.clone()], start + range.start);
                                self.word_into(cache, piece, size, upright, &mut clusters);
                            }
                        }
                    }
                }
            }
            None => match orientation {
                None => self.shape_into(text, 0, size, false, &mut clusters),
                Some(orientation) => {
                    for (range, set) in orientation_runs(text, orientation) {
                        let upright = set == GlyphOrientation::Upright;
                        self.shape_into(
                            &text[range.clone()],
                            range.start,
                            size,
                            upright,
                            &mut clusters,
                        );
                    }
                }
            },
        }
        let (letter, word) = (style.inherited.letter_spacing, style.inherited.word_spacing);
        if letter != 0.0 || word != 0.0 {
            let mut start = 0;
            for (end, advance) in &mut clusters {
                let slice = &text[start..*end];
                if !slice.is_empty() {
                    *advance += letter;
                }
                if slice == " " || slice == "\u{a0}" {
                    *advance += word;
                }
                start = *end;
            }
        }
        clusters
    }

    /// Appends the clusters of `word` (at `start` in the measured text), from the cache
    /// when it has them.
    fn word_into(
        &self,
        cache: &ShapeCache,
        (word, start): (&str, usize),
        size: f32,
        upright: bool,
        out: &mut Vec<(usize, f32)>,
    ) {
        if word.len() > CACHED_WORD_BYTES {
            self.shape_into(word, start, size, upright, out);
            return;
        }
        let key = word_key(size, upright);
        let based = self
            .base
            .and_then(|base| base.get(&key)?.get(word).cloned());
        let shaped = based.or_else(|| cache.get(key, word)).unwrap_or_else(|| {
            let mut shaped = Vec::new();
            self.shape_into(word, 0, size, upright, &mut shaped);
            let shaped: Clusters = shaped.into();
            cache.insert(key, word, Arc::clone(&shaped));
            shaped
        });
        out.extend(shaped.iter().map(|&(end, advance)| (start + end, advance)));
    }

    /// Appends `(cluster end + offset, advance)` for each grapheme cluster of `text`, set
    /// upright in a vertical line when `upright`.
    fn shape_into(
        &self,
        text: &str,
        offset: usize,
        size: f32,
        upright: bool,
        out: &mut Vec<(usize, f32)>,
    ) {
        let request = ShapeRequest {
            text,
            script: Script::Common,
            direction: Direction::Ltr,
            language: None,
            size,
            features: &[],
        };
        let clusters = if upright {
            shape_upright(self.font, &request).upright_clusters(text)
        } else {
            shape(self.font, &request).clusters(text)
        };
        out.extend(
            clusters
                .into_iter()
                .map(|cluster| (offset + cluster.text.end, cluster.advance)),
        );
    }
}

impl TextMeasurer for TextEngineMeasurer<'_> {
    fn metrics(&self, style: &ComputedValues) -> FontMetrics {
        let size = style.inherited.font_size;
        let m = self.font.metrics(size);
        let metrics = FontMetrics {
            ascent: m.ascent,
            descent: m.descent,
            line_gap: m.line_gap,
            x_height: m.x_height.unwrap_or(size * 0.5),
        };
        // Lines with upright text align on the central baseline.
        if self.orientation(style).is_some() {
            metrics.central()
        } else {
            metrics
        }
    }

    fn segments(&self, text: &str, style: &ComputedValues, out: &mut Vec<TextSegment>) {
        if text.is_empty() {
            return;
        }
        let spaces_hang = crate::text::trailing_spaces_hang(style);
        let advances = self.advances(text, style);
        let breaks = line_breaks(text, &options(style));
        let mut cluster = 0;
        let mut start = 0;
        for opportunity in breaks {
            let end = opportunity.offset.min(text.len());
            if end <= start {
                continue;
            }
            let mut width = 0.0;
            let mut hanging = 0.0;
            let mut cluster_start = start;
            while cluster < advances.len() && advances[cluster].0 <= end {
                let (cluster_end, advance) = advances[cluster];
                width += advance;
                let slice = &text[cluster_start..cluster_end];
                if spaces_hang && slice.chars().all(|c| c == ' ' || c == '\t') {
                    hanging += advance;
                } else {
                    hanging = 0.0;
                }
                cluster_start = cluster_end;
                cluster += 1;
            }
            let opportunities =
                u32::try_from(text[start..end].matches(' ').count()).unwrap_or(u32::MAX);
            out.push(TextSegment {
                end,
                width,
                hanging_width: hanging,
                break_after: if end < text.len() {
                    BreakAfter::Allowed
                } else {
                    BreakAfter::None
                },
                expansion_opportunities: opportunities,
            });
            start = end;
        }
    }

    fn clusters(&self, text: &str, style: &ComputedValues, out: &mut Vec<(usize, f32)>) {
        out.extend(self.advances(text, style));
    }

    fn fork(&self) -> Option<Box<dyn TextMeasurer + Send + '_>> {
        let font = self.shared?;
        Some(Box::new(Forked {
            font,
            base: self.cache.map_or_default(ShapeCache::snapshot),
            cache: ShapeCache::new(),
            all_upright: self.all_upright,
        }))
    }

    fn adopt(&self, learned: Box<dyn std::any::Any + Send>) {
        if let (Some(cache), Ok(learned)) = (self.cache, learned.downcast::<Learned>()) {
            cache.merge(learned.0);
        }
    }

    fn bidi_levels(&self, text: &str, rtl: bool) -> Option<Vec<u8>> {
        // (Characters before U+0580, which are those without a byte from D6 on, are of no script
        // that goes from right to left, and none of them asks for it.)
        if !rtl && text.bytes().all(|b| b < 0xD6) {
            return None;
        }
        let analysis = BidiParagraphs::new(
            text,
            Some(if rtl { Direction::Rtl } else { Direction::Ltr }),
        );
        (rtl || analysis.has_rtl()).then_some(analysis.levels)
    }
}
