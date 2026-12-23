//! The text measurement boundary.
//!
//! Line breaking, shaping and font metrics belong to a text engine (`bmux_text`). The layout
//! engine only needs break opportunities with advance widths, cluster widths for emergency
//! breaking, and font metrics. [`MonospaceMeasurer`] is a simple built-in implementation
//! (fixed advance per character, breaks after spaces and zero-width spaces) used by tests and
//! terminal cell layout.

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::{
    LineBreak, TextOrientation, TextWrapMode, WhiteSpaceCollapse, WordBreak, WritingMode,
};

/// Whether spaces ending a line drop out of its measured width.
///
/// CSS Text 3 4.1.3 step 4: collapsible spaces are removed and `pre-wrap` spaces hang, but `pre` spaces (preserved,
/// no wrapping) stay content and `break-spaces` spaces wrap.
#[must_use]
pub fn trailing_spaces_hang(style: &ComputedValues) -> bool {
    match style.inherited.white_space_collapse {
        WhiteSpaceCollapse::BreakSpaces => false,
        WhiteSpaceCollapse::Preserve => style.inherited.text_wrap_mode == TextWrapMode::Wrap,
        _ => true,
    }
}

/// How text of `style` is set in its lines when some of it stands upright.
///
/// CSS Writing Modes 4 §5.1: `Some(Mixed)` or `Some(Upright)` in a `vertical-rl` /
/// `vertical-lr` line whose `text-orientation` is not `sideways`, `None` in horizontal and
/// sideways lines (every glyph laid out as horizontal text, turned with the line).
#[must_use]
pub fn upright_orientation(style: &ComputedValues) -> Option<TextOrientation> {
    match style.inherited.writing_mode {
        WritingMode::VerticalRl | WritingMode::VerticalLr => {
            match style.inherited.text_orientation {
                TextOrientation::Sideways => None,
                orientation => Some(orientation),
            }
        }
        _ => None,
    }
}

/// Font metrics in px.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FontMetrics {
    /// Distance from the baseline to the top of the em box / content area.
    pub ascent: f32,
    /// Distance from the baseline to the bottom of the content area (positive).
    pub descent: f32,
    /// Extra line gap for `line-height: normal`.
    pub line_gap: f32,
    /// The x-height (for `vertical-align: middle`).
    pub x_height: f32,
}

impl FontMetrics {
    /// These metrics about the central baseline (CSS Writing Modes 4 §4.2: lines with
    /// upright text align on it): half the content area above, half below.
    #[must_use]
    pub const fn central(self) -> Self {
        let half = f32::midpoint(self.ascent, self.descent);
        Self {
            ascent: half,
            descent: half,
            ..self
        }
    }

    /// The content-area height.
    #[must_use]
    pub fn content_height(&self) -> f32 {
        self.ascent + self.descent
    }

    /// The used line height for `line-height: normal`.
    #[must_use]
    pub fn normal_line_height(&self) -> f32 {
        self.ascent + self.descent + self.line_gap
    }
}

/// Whether a line may break after a segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BreakAfter {
    /// No opportunity (the segment ends the text).
    None,
    /// A soft wrap opportunity.
    Allowed,
}

/// A run of text between two break opportunities.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextSegment {
    /// Byte offset (in the measured text) where the segment ends.
    pub end: usize,
    /// Advance width including any trailing white space.
    pub width: f32,
    /// Width of trailing white space that hangs (is not counted) when a line ends here.
    pub hanging_width: f32,
    /// Whether a line may break after this segment.
    pub break_after: BreakAfter,
    /// Number of justification opportunities (word separators) in the segment.
    pub expansion_opportunities: u32,
}

/// Measures text for layout.
pub trait TextMeasurer {
    /// Metrics for the first available font of `style`.
    fn metrics(&self, style: &ComputedValues) -> FontMetrics;

    /// Splits white-space-processed `text` (no newlines) into segments between soft wrap
    /// opportunities, appending to `out`. The last segment ends at `text.len()`.
    fn segments(&self, text: &str, style: &ComputedValues, out: &mut Vec<TextSegment>);

    /// Appends `(byte_end, width)` for each grapheme cluster of `text`, for emergency breaks
    /// (`overflow-wrap: anywhere / break-word`).
    fn clusters(&self, text: &str, style: &ComputedValues, out: &mut Vec<(usize, f32)>);

    /// Bidi embedding levels for every byte of an inline formatting context's text (UAX #9),
    /// with a right-to-left base direction when `rtl`. `None` (the default) means all text
    /// is at the base level and lines are not reordered.
    fn bidi_levels(&self, _text: &str, _rtl: bool) -> Option<Vec<u8>> {
        None
    }

    /// The advance width of `text`.
    fn width(&self, text: &str, style: &ComputedValues) -> f32 {
        let mut clusters = Vec::new();
        self.clusters(text, style, &mut clusters);
        clusters.iter().map(|(_, width)| width).sum()
    }

    /// A measurer for another thread that measures exactly as this one does, when this one
    /// can make one: parallel layout ([`crate::Parallel`]) needs one per thread. `None` (the
    /// default) keeps layout on the calling thread.
    fn fork(&self) -> Option<Box<dyn TextMeasurer + Send + '_>> {
        None
    }

    /// What a fork ([`Self::fork`]) learned that the measurer it was forked from may keep
    /// (shaped words, say), once its work is done: hand it to that measurer's
    /// [`Self::adopt`]. `None` (the default) when there is nothing to keep.
    #[must_use]
    fn learned(self: Box<Self>) -> Option<Box<dyn std::any::Any + Send>> {
        None
    }

    /// Keep what a fork of this measurer learned ([`Self::learned`]); anything this
    /// measurer does not recognize is ignored.
    fn adopt(&self, learned: Box<dyn std::any::Any + Send>) {
        let _ = learned;
    }
}

impl<T: TextMeasurer + ?Sized> TextMeasurer for Box<T> {
    fn metrics(&self, style: &ComputedValues) -> FontMetrics {
        (**self).metrics(style)
    }

    fn segments(&self, text: &str, style: &ComputedValues, out: &mut Vec<TextSegment>) {
        (**self).segments(text, style, out);
    }

    fn clusters(&self, text: &str, style: &ComputedValues, out: &mut Vec<(usize, f32)>) {
        (**self).clusters(text, style, out);
    }

    fn bidi_levels(&self, text: &str, rtl: bool) -> Option<Vec<u8>> {
        (**self).bidi_levels(text, rtl)
    }

    fn width(&self, text: &str, style: &ComputedValues) -> f32 {
        (**self).width(text, style)
    }

    fn fork(&self) -> Option<Box<dyn TextMeasurer + Send + '_>> {
        (**self).fork()
    }

    fn learned(self: Box<Self>) -> Option<Box<dyn std::any::Any + Send>> {
        (*self).learned()
    }

    fn adopt(&self, learned: Box<dyn std::any::Any + Send>) {
        (**self).adopt(learned);
    }
}

/// A fixed-advance measurer: every character is `advance_em` font-sizes wide (wide East Asian
/// characters twice that, combining marks and zero-width characters zero).
///
/// In vertical lines with upright text ([`upright_orientation`]) it measures about the
/// central baseline, and characters set upright (all of them for `upright`, wide ones for
/// `mixed`) advance by the em box's height.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonospaceMeasurer {
    /// Advance per character, in ems.
    pub advance_em: f32,
    /// Ascent in ems.
    pub ascent_em: f32,
    /// Descent in ems.
    pub descent_em: f32,
    /// Line gap in ems.
    pub line_gap_em: f32,
}

impl Default for MonospaceMeasurer {
    /// Terminal cell metrics: half-em advance and a one-em line, so a 16px font fills 8x16
    /// cells.
    fn default() -> Self {
        Self {
            advance_em: 0.5,
            ascent_em: 0.8,
            descent_em: 0.2,
            line_gap_em: 0.0,
        }
    }
}

impl MonospaceMeasurer {
    /// Metrics of the Ahem test font: one-em square glyphs, ascent 0.8em, descent 0.2em.
    #[must_use]
    pub const fn ahem() -> Self {
        Self {
            advance_em: 1.0,
            ascent_em: 0.8,
            descent_em: 0.2,
            line_gap_em: 0.0,
        }
    }

    fn char_advance(&self, ch: char, style: &ComputedValues) -> f32 {
        let font_size = style.inherited.font_size;
        let cells = char_cells(ch);
        if cells == 0 {
            return 0.0;
        }
        // Upright in a vertical line: an em box's height (a row of cells). Wide characters
        // stand for the ones UAX #50 sets upright in `mixed` lines.
        let upright = match upright_orientation(style) {
            Some(TextOrientation::Upright) => true,
            Some(_) => cells == 2,
            None => false,
        };
        let mut width = if upright {
            (self.ascent_em + self.descent_em) * font_size
        } else {
            f32::from(cells) * self.advance_em * font_size
        };
        width += style.inherited.letter_spacing;
        if ch == ' ' || ch == '\u{a0}' {
            width += style.inherited.word_spacing;
        }
        width
    }
}

/// Terminal cell width of a character: 0, 1 or 2.
fn char_cells(ch: char) -> u8 {
    let c = u32::from(ch);
    if matches!(c, 0x200B..=0x200F | 0x2060 | 0xFEFF | 0x0300..=0x036F | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
    {
        return 0;
    }
    if matches!(c,
        0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0x33FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6 | 0x1F300..=0x1F64F | 0x1F900..=0x1F9FF | 0x20000..=0x3FFFD)
    {
        return 2;
    }
    1
}

const fn is_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t')
}

impl TextMeasurer for MonospaceMeasurer {
    fn fork(&self) -> Option<Box<dyn TextMeasurer + Send + '_>> {
        Some(Box::new(*self))
    }

    fn metrics(&self, style: &ComputedValues) -> FontMetrics {
        let size = style.inherited.font_size;
        let metrics = FontMetrics {
            ascent: self.ascent_em * size,
            descent: self.descent_em * size,
            line_gap: self.line_gap_em * size,
            x_height: 0.5 * size,
        };
        if upright_orientation(style).is_some() {
            metrics.central()
        } else {
            metrics
        }
    }

    fn segments(&self, text: &str, style: &ComputedValues, out: &mut Vec<TextSegment>) {
        let inherited = &style.inherited;
        let spaces_hang = trailing_spaces_hang(style);
        let break_all = matches!(inherited.word_break, WordBreak::BreakAll)
            || inherited.line_break == LineBreak::Anywhere;
        let mut width = 0.0;
        let mut hanging = 0.0;
        let mut opportunities = 0;
        let mut in_trailing_space = false;
        let mut chars = text.char_indices().peekable();
        while let Some((index, ch)) = chars.next() {
            let advance = self.char_advance(ch, style);
            let next = chars.peek().map(|&(_, next)| next);
            if is_space(ch) {
                width += advance;
                opportunities += 1;
                if spaces_hang {
                    hanging += advance;
                    in_trailing_space = true;
                    // Break after the whole run of spaces.
                    if next.is_some_and(is_space) {
                        continue;
                    }
                } else {
                    hanging = 0.0;
                }
                let end = index + ch.len_utf8();
                out.push(TextSegment {
                    end,
                    width,
                    hanging_width: hanging,
                    break_after: if next.is_some() {
                        BreakAfter::Allowed
                    } else {
                        BreakAfter::None
                    },
                    expansion_opportunities: opportunities,
                });
                width = 0.0;
                hanging = 0.0;
                opportunities = 0;
                in_trailing_space = false;
                continue;
            }
            debug_assert!(!in_trailing_space);
            width += advance;
            let end = index + ch.len_utf8();
            let Some(next) = next else {
                break;
            };
            let opportunity = ch == '\u{200B}'
                || (break_all && !is_space(next) && char_cells(next) > 0)
                || (char_cells(ch) == 2 && !is_space(next))
                || (ch == '-' && next.is_alphanumeric() && index > 0);
            if opportunity {
                out.push(TextSegment {
                    end,
                    width,
                    hanging_width: 0.0,
                    break_after: BreakAfter::Allowed,
                    expansion_opportunities: opportunities,
                });
                width = 0.0;
                opportunities = 0;
            }
        }
        if out.last().is_none_or(|segment| segment.end < text.len()) && !text.is_empty() {
            out.push(TextSegment {
                end: text.len(),
                width,
                hanging_width: hanging,
                break_after: BreakAfter::None,
                expansion_opportunities: opportunities,
            });
        } else if let Some(last) = out.last_mut() {
            last.break_after = BreakAfter::None;
        }
    }

    fn clusters(&self, text: &str, style: &ComputedValues, out: &mut Vec<(usize, f32)>) {
        for (index, ch) in text.char_indices() {
            let advance = self.char_advance(ch, style);
            if advance == 0.0
                && let Some(last) = out.last_mut()
                && index > 0
            {
                last.0 = index + ch.len_utf8();
                continue;
            }
            out.push((index + ch.len_utf8(), advance));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style() -> ComputedValues {
        ComputedValues::initial(10.0)
    }

    #[test]
    fn breaks_after_space_runs() {
        let measurer = MonospaceMeasurer::ahem();
        let mut out = Vec::new();
        measurer.segments("ab  cd e", &style(), &mut out);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].end, 4);
        assert!((out[0].width - 40.0).abs() < 0.01);
        assert!((out[0].hanging_width - 20.0).abs() < 0.01);
        assert_eq!(out[1].end, 7);
        assert_eq!(out[2].end, 8);
        assert_eq!(out[2].break_after, BreakAfter::None);
    }

    #[test]
    fn zero_width_space_is_an_opportunity() {
        let measurer = MonospaceMeasurer::ahem();
        let mut out = Vec::new();
        measurer.segments("HH\u{200B}HH", &style(), &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0].width - 20.0).abs() < 0.01);
        assert!((out[1].width - 20.0).abs() < 0.01);
    }

    #[test]
    fn wide_characters_take_two_advances() {
        let measurer = MonospaceMeasurer::default();
        let width = measurer.width("a\u{4E00}", &style());
        assert!((width - 15.0).abs() < 0.01);
    }
}
