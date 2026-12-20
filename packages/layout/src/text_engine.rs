//! A [`TextMeasurer`] backed by `bmux_text`.
//!
//! It provides UAX #14 line breaking with the CSS `line-break` / `word-break` / `hyphens`
//! tailorings, UAX #9 bidi levels (used to reorder line content visually), and advances from
//! a `bmux_text` [`ShapingFont`] through its shaper.

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::{
    Hyphens as CssHyphens, LineBreak as CssLineBreak, WhiteSpaceCollapse, WordBreak,
};
use bmux_text::bidi::{BidiParagraphs, Direction};
use bmux_text::font::ShapingFont;
use bmux_text::linebreak::{
    Hyphens, LineBreakOptions, LineBreakStrictness, WordBreakMode, line_breaks,
};
use bmux_text::props::Script;
use bmux_text::shape::{ShapeRequest, shape};

use crate::text::{BreakAfter, FontMetrics, TextMeasurer, TextSegment};

/// Measures text with `bmux_text` and one font face.
pub struct TextEngineMeasurer<'f> {
    font: &'f dyn ShapingFont,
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
        Self { font }
    }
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
    fn advances(&self, text: &str, style: &ComputedValues) -> Vec<(usize, f32)> {
        let request = ShapeRequest {
            text,
            script: Script::Common,
            direction: Direction::Ltr,
            language: None,
            size: style.inherited.font_size,
            features: &[],
        };
        let run = shape(self.font, &request);
        run.clusters(text)
            .into_iter()
            .map(|cluster| {
                let mut advance = cluster.advance;
                let slice = &text[cluster.text.clone()];
                if !slice.is_empty() {
                    advance += style.inherited.letter_spacing;
                }
                if slice == " " || slice == "\u{a0}" {
                    advance += style.inherited.word_spacing;
                }
                (cluster.text.end, advance)
            })
            .collect()
    }
}

impl TextMeasurer for TextEngineMeasurer<'_> {
    fn metrics(&self, style: &ComputedValues) -> FontMetrics {
        let size = style.inherited.font_size;
        let m = self.font.metrics(size);
        FontMetrics {
            ascent: m.ascent,
            descent: m.descent,
            line_gap: m.line_gap,
            x_height: m.x_height.unwrap_or(size * 0.5),
        }
    }

    fn segments(&self, text: &str, style: &ComputedValues, out: &mut Vec<TextSegment>) {
        if text.is_empty() {
            return;
        }
        let spaces_hang = style.inherited.white_space_collapse != WhiteSpaceCollapse::BreakSpaces;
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

    fn bidi_levels(&self, text: &str, rtl: bool) -> Option<Vec<u8>> {
        let analysis = BidiParagraphs::new(
            text,
            Some(if rtl { Direction::Rtl } else { Direction::Ltr }),
        );
        (rtl || analysis.has_rtl()).then_some(analysis.levels)
    }
}
