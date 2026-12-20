//! CSS inline layout of one paragraph: white space processing, `text-transform`, bidi,
//! itemization, shaping, line breaking, alignment, justification and line box metrics.
//!
//! [`Paragraph::new`] does all the width-independent work once (shaping, break
//! opportunities); [`Paragraph::layout`] breaks it into [`LineBox`]es for a given width and can
//! be called repeatedly, and [`Paragraph::min_content_width`] /
//! [`Paragraph::max_content_width`] give its intrinsic sizes.

use core::ops::Range;

use bmux_cell_geometry::grapheme_width;

use crate::bidi::{BidiParagraphs, Direction, line_levels, reorder_visual};
use crate::case::{CaseLanguage, TextTransform, apply_text_transform};
use crate::font::{FontId, FontMetrics, FontProvider, FontStyle};
use crate::itemize::{StyleSpan, itemize};
use crate::linebreak::{
    BreakOpportunity, Hyphens, LineBreakOptions, LineBreakStrictness, OverflowWrap, WordBreakMode,
    line_breaks,
};
use crate::mapped::MappedText;
use crate::props::{BidiClass, Script};
use crate::shape::{FontFeature, Glyph, INVISIBLE_GLYPH, ShapeRequest, shape};
use crate::whitespace::{WhiteSpace, collapse_white_space};

/// The object replacement character standing in for atomic inlines in the paragraph text.
pub const OBJECT_REPLACEMENT: char = '\u{FFFC}';

/// CSS `line-height`.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum LineHeight {
    /// `normal`: the font's ascent + descent + line gap.
    #[default]
    Normal,
    /// A length in px.
    Px(f32),
    /// A number, multiplied by the font size.
    Factor(f32),
}

/// CSS `tab-size`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TabSize {
    /// A number of space advances (including letter and word spacing).
    Spaces(f32),
    /// A length in px.
    Px(f32),
}

impl Default for TabSize {
    fn default() -> Self {
        Self::Spaces(8.0)
    }
}

/// CSS `vertical-align` (the subset that does not depend on the parent's font).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum VerticalAlign {
    /// `baseline`.
    #[default]
    Baseline,
    /// A baseline shift in px, positive up (`sub`, `super` and lengths resolve to this).
    Shift(f32),
    /// `top`: align the box's top with the line box top.
    Top,
    /// `bottom`: align the box's bottom with the line box bottom.
    Bottom,
}

/// The computed text properties of one inline item.
#[derive(Clone, Debug, PartialEq)]
pub struct TextStyle {
    /// `font-family`, resolved through [`FontProvider::chain`].
    pub font_families: Vec<String>,
    /// Weight, style and stretch.
    pub font_style: FontStyle,
    /// `font-size` in px.
    pub font_size: f32,
    /// `font-feature-settings`.
    pub font_features: Vec<FontFeature>,
    /// `line-height`.
    pub line_height: LineHeight,
    /// `letter-spacing` in px.
    pub letter_spacing: f32,
    /// `word-spacing` in px.
    pub word_spacing: f32,
    /// `white-space`.
    pub white_space: WhiteSpace,
    /// `text-transform`.
    pub text_transform: TextTransform,
    /// `tab-size`.
    pub tab_size: TabSize,
    /// `line-break`.
    pub line_break: LineBreakStrictness,
    /// `word-break`.
    pub word_break: WordBreakMode,
    /// `overflow-wrap`.
    pub overflow_wrap: OverflowWrap,
    /// `hyphens`.
    pub hyphens: Hyphens,
    /// Content language (BCP 47), used for case mapping, CJK line breaking and shaping.
    pub language: Option<String>,
    /// `vertical-align`.
    pub vertical_align: VerticalAlign,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            font_families: Vec::new(),
            font_style: FontStyle::default(),
            font_size: 16.0,
            font_features: Vec::new(),
            line_height: LineHeight::Normal,
            letter_spacing: 0.0,
            word_spacing: 0.0,
            white_space: WhiteSpace::Normal,
            text_transform: TextTransform::NONE,
            tab_size: TabSize::default(),
            line_break: LineBreakStrictness::Auto,
            word_break: WordBreakMode::Normal,
            overflow_wrap: OverflowWrap::Normal,
            hyphens: Hyphens::Manual,
            language: None,
            vertical_align: VerticalAlign::Baseline,
        }
    }
}

impl TextStyle {
    fn break_options(&self) -> LineBreakOptions {
        let cjk = self.language.as_deref().is_some_and(|lang| {
            let primary = lang.split(['-', '_']).next().unwrap_or("");
            ["zh", "ja", "ko"]
                .iter()
                .any(|p| primary.eq_ignore_ascii_case(p))
        });
        LineBreakOptions {
            strictness: self.line_break,
            word_break: self.word_break,
            hyphens: self.hyphens,
            cjk,
            ..LineBreakOptions::default()
        }
    }

    fn emergency_breaks(&self) -> bool {
        self.overflow_wrap != OverflowWrap::Normal || self.word_break == WordBreakMode::BreakWord
    }

    fn emergency_affects_min_content(&self) -> bool {
        self.overflow_wrap == OverflowWrap::Anywhere || self.word_break == WordBreakMode::BreakWord
    }
}

/// One item of inline content, in logical order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InlineItem<'a> {
    /// A text run with a style index into the styles slice.
    Text {
        /// The DOM text.
        text: &'a str,
        /// Index into the styles passed to [`Paragraph::new`].
        style: usize,
    },
    /// An atomic inline (image, inline-block, ...) with its margin-box size.
    Atomic {
        /// Width in px.
        width: f32,
        /// Height in px.
        height: f32,
        /// Distance from the top of the box to its baseline; `None` uses the bottom edge.
        baseline: Option<f32>,
        /// Index into the styles (for `vertical-align` and white space context).
        style: usize,
    },
}

impl InlineItem<'_> {
    const fn style(&self) -> usize {
        match *self {
            Self::Text { style, .. } | Self::Atomic { style, .. } => style,
        }
    }
}

/// CSS `text-align`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TextAlign {
    /// `start`.
    #[default]
    Start,
    /// `end`.
    End,
    /// `left`.
    Left,
    /// `right`.
    Right,
    /// `center`.
    Center,
    /// `justify`.
    Justify,
}

/// CSS `text-align-last`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TextAlignLast {
    /// `auto`: `start` when `text-align` is `justify`, otherwise `text-align`.
    #[default]
    Auto,
    /// An explicit alignment.
    Align(TextAlign),
}

/// CSS `text-justify`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TextJustify {
    /// `auto`: inter-word, or inter-character for lines without word separators.
    #[default]
    Auto,
    /// `none`.
    None,
    /// `inter-word`.
    InterWord,
    /// `inter-character`.
    InterCharacter,
}

/// CSS `text-indent`.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct TextIndent {
    /// The indent in px.
    pub length: f32,
    /// `each-line`: also indent lines after forced breaks.
    pub each_line: bool,
    /// `hanging`: indent every line except the first.
    pub hanging: bool,
}

/// A terminal cell grid for cell-snapped layout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellGrid {
    /// Cell width in px.
    pub width: f32,
    /// Cell height in px.
    pub height: f32,
}

/// Block-level properties of the paragraph.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct ParagraphStyle {
    /// Base direction; `None` detects it from the first strong character.
    pub direction: Option<Direction>,
    /// `text-align`.
    pub text_align: TextAlign,
    /// `text-align-last`.
    pub text_align_last: TextAlignLast,
    /// `text-justify`.
    pub text_justify: TextJustify,
    /// `text-indent`.
    pub text_indent: TextIndent,
    /// The style of the block itself, which provides the strut.
    pub root_style: usize,
    /// Snap every grapheme to whole terminal cells.
    pub cells: Option<CellGrid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Normal,
    /// A collapsible space (`white-space` collapses spaces).
    CollapsibleSpace,
    /// A preserved space that hangs at the end of a line (`pre-wrap`).
    HangingSpace,
    /// A preserved space that does not hang (`pre`, `break-spaces`).
    Space,
    Tab,
    ForcedBreak,
    Atomic(usize),
}

#[derive(Clone, Debug)]
struct Cluster {
    text: Range<usize>,
    item: usize,
    run: usize,
    glyphs: Range<usize>,
    advance: f32,
    kind: Kind,
    word_separator: bool,
    level: u8,
    class: BidiClass,
    /// A soft wrap opportunity after this cluster.
    soft_break: Option<BreakOpportunity>,
    /// An emergency (overflow-wrap) break opportunity after this cluster.
    emergency: bool,
}

#[derive(Clone, Debug)]
struct ShapedRunData {
    font: FontId,
    glyphs: Vec<Glyph>,
    size: f32,
}

#[derive(Clone, Debug)]
struct ItemData {
    /// Byte range in the paragraph text.
    range: Range<usize>,
    /// Paragraph text of this item back to source offsets.
    map: MappedText,
}

/// A paragraph prepared for line layout.
pub struct Paragraph<'a> {
    text: String,
    items: Vec<ItemData>,
    inline_items: Vec<InlineItem<'a>>,
    styles: &'a [TextStyle],
    style: ParagraphStyle,
    fonts: &'a dyn FontProvider,
    runs: Vec<ShapedRunData>,
    clusters: Vec<Cluster>,
    breaks: Vec<BreakOpportunity>,
    base_level: u8,
    strut: (f32, f32),
}

/// A glyph positioned within its fragment, in visual order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PositionedGlyph {
    /// Glyph index ([`INVISIBLE_GLYPH`] paints nothing).
    pub id: u32,
    /// Pen x relative to the fragment's left edge, including the glyph offset.
    pub x: f32,
    /// Offset above the fragment baseline.
    pub y: f32,
    /// The advance.
    pub advance: f32,
}

/// A cluster positioned within its fragment, in visual order.
#[derive(Clone, Debug, PartialEq)]
pub struct PositionedCluster {
    /// Byte range in the paragraph text.
    pub text: Range<usize>,
    /// Left edge relative to the fragment.
    pub x: f32,
    /// Width (advance including spacing and justification).
    pub width: f32,
}

/// What a fragment contains.
#[derive(Clone, Debug, PartialEq)]
pub enum FragmentKind {
    /// Shaped text.
    Text {
        /// The inline item the text came from.
        item: usize,
        /// The font used.
        font: FontId,
        /// Font size in px.
        size: f32,
        /// Byte range in the paragraph text.
        text: Range<usize>,
        /// Byte range in the item's source text.
        source: Range<usize>,
        /// Glyphs in visual order.
        glyphs: Vec<PositionedGlyph>,
        /// Clusters in visual order.
        clusters: Vec<PositionedCluster>,
    },
    /// An atomic inline.
    Atomic {
        /// The inline item.
        item: usize,
    },
    /// A hyphen inserted after a soft hyphen at the end of a line.
    Hyphen {
        /// The item that contained the soft hyphen.
        item: usize,
        /// The font used.
        font: FontId,
        /// Font size in px.
        size: f32,
        /// Glyphs of the hyphen.
        glyphs: Vec<PositionedGlyph>,
    },
}

/// A positioned piece of a line, uniform in item, font and bidi level.
#[derive(Clone, Debug, PartialEq)]
pub struct Fragment {
    /// Left edge relative to the line box's left edge (the containing block's content edge).
    pub x: f32,
    /// Width.
    pub width: f32,
    /// Baseline position relative to the line box top.
    pub baseline: f32,
    /// Ascent above the baseline (font ascent, or the atomic box's height above its baseline).
    pub ascent: f32,
    /// Descent below the baseline.
    pub descent: f32,
    /// Bidi embedding level.
    pub level: u8,
    /// Content.
    pub kind: FragmentKind,
}

/// One line box.
#[derive(Clone, Debug, PartialEq)]
pub struct LineBox {
    /// Top of the line box relative to the paragraph top.
    pub top: f32,
    /// Height of the line box.
    pub height: f32,
    /// Baseline relative to the line box top.
    pub baseline: f32,
    /// Advance width of the content, excluding hanging and removed spaces.
    pub width: f32,
    /// Left edge of the content after alignment and indentation.
    pub left: f32,
    /// Byte range of the paragraph text on this line.
    pub text: Range<usize>,
    /// Fragments in visual order.
    pub fragments: Vec<Fragment>,
    /// The line ends with a forced break.
    pub forced_break: bool,
    /// The line ends at a soft hyphen and shows a hyphen.
    pub hyphenated: bool,
    /// The content is wider than the available width.
    pub overflows: bool,
}

/// Where to cut a line for `text-overflow: ellipsis`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EllipsisCut {
    /// Clusters whose visual extent lies outside `visible` are hidden (line coordinates).
    pub visible: (f32, f32),
    /// The left edge of the ellipsis (line coordinates).
    pub ellipsis_x: f32,
}

impl LineBox {
    /// The cut for `text-overflow: ellipsis` when the line is clipped to `width` (from the line
    /// box's left edge) and the ellipsis is `ellipsis_width` wide. Returns `None` when the line
    /// fits. For left-to-right lines the end is cut; for right-to-left, the start.
    #[must_use]
    pub fn ellipsis_cut(
        &self,
        width: f32,
        ellipsis_width: f32,
        direction: Direction,
    ) -> Option<EllipsisCut> {
        let right = self
            .fragments
            .iter()
            .map(|f| f.x + f.width)
            .fold(0.0, f32::max);
        let left = self
            .fragments
            .iter()
            .map(|f| f.x)
            .fold(f32::INFINITY, f32::min);
        if right <= width + 0.001 && left >= -0.001 {
            return None;
        }
        let edges = self.cluster_edges();
        match direction {
            Direction::Ltr => {
                let limit = (width - ellipsis_width).max(0.0);
                let keep = edges
                    .iter()
                    .filter(|&&(_, r)| r <= limit + 0.001)
                    .map(|&(_, r)| r)
                    .fold(0.0, f32::max);
                Some(EllipsisCut {
                    visible: (f32::NEG_INFINITY, keep),
                    ellipsis_x: keep,
                })
            }
            Direction::Rtl => {
                let limit = ellipsis_width.min(width);
                let keep = edges
                    .iter()
                    .filter(|&&(l, _)| l >= limit - 0.001)
                    .map(|&(l, _)| l)
                    .fold(width, f32::min);
                Some(EllipsisCut {
                    visible: (keep, f32::INFINITY),
                    ellipsis_x: keep - ellipsis_width,
                })
            }
        }
    }

    fn cluster_edges(&self) -> Vec<(f32, f32)> {
        let mut edges = Vec::new();
        for fragment in &self.fragments {
            match &fragment.kind {
                FragmentKind::Text { clusters, .. } => {
                    edges.extend(
                        clusters
                            .iter()
                            .map(|c| (fragment.x + c.x, fragment.x + c.x + c.width)),
                    );
                }
                _ => edges.push((fragment.x, fragment.x + fragment.width)),
            }
        }
        edges
    }
}

const fn is_word_separator(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\u{00A0}' | '\u{1361}' | '\u{10100}' | '\u{10101}' | '\u{1039F}' | '\u{1091F}'
    )
}

fn snap_up(value: f32, unit: f32) -> f32 {
    if unit > 0.0 {
        (value / unit - 1e-4).ceil() * unit
    } else {
        value
    }
}

impl<'a> Paragraph<'a> {
    /// Prepare `items` for layout: white space processing, `text-transform`, bidi resolution,
    /// itemization, shaping and break opportunities.
    ///
    /// Style indices out of range use the last style.
    ///
    /// # Panics
    ///
    /// Panics if `styles` is empty.
    #[must_use]
    #[allow(clippy::too_many_lines)] // The preparation pipeline reads best in one place.
    pub fn new(
        items: &[InlineItem<'a>],
        styles: &'a [TextStyle],
        style: ParagraphStyle,
        fonts: &'a dyn FontProvider,
    ) -> Self {
        let style_of = |item: &InlineItem<'_>| &styles[item.style().min(styles.len() - 1)];
        // Phase I white space processing over the whole inline formatting context.
        let object = OBJECT_REPLACEMENT.to_string();
        let pieces: Vec<(&str, _)> = items
            .iter()
            .map(|item| match *item {
                InlineItem::Text { text, .. } => (text, style_of(item).white_space.collapse()),
                InlineItem::Atomic { .. } => (object.as_str(), WhiteSpace::Pre.collapse()),
            })
            .collect();
        let collapsed = collapse_white_space(&pieces);
        let mut text = String::new();
        let mut item_data = Vec::with_capacity(items.len());
        for (item, collapsed) in items.iter().zip(collapsed) {
            let s = style_of(item);
            let map = match item {
                InlineItem::Text { .. } => {
                    let lang = s
                        .language
                        .as_deref()
                        .map_or(CaseLanguage::Default, CaseLanguage::from_tag);
                    apply_text_transform(collapsed.as_str(), s.text_transform, lang)
                        .compose(&collapsed)
                }
                InlineItem::Atomic { .. } => collapsed,
            };
            let start = text.len();
            text.push_str(map.as_str());
            item_data.push(ItemData {
                range: start..text.len(),
                map,
            });
        }

        // Bidi.
        let bidi = BidiParagraphs::new(&text, style.direction);
        let base_level = bidi.paragraphs.first().map_or_else(
            || style.direction.unwrap_or(Direction::Ltr).level(),
            |p| p.level,
        );

        // Itemize and shape.
        let mut chains: Vec<Option<Vec<FontId>>> = vec![None; styles.len()];
        for item in items {
            let index = item.style().min(styles.len() - 1);
            if chains[index].is_none() {
                let s = &styles[index];
                chains[index] = Some(fonts.chain(&s.font_families, s.font_style));
            }
        }
        let spans: Vec<StyleSpan<'_>> = items
            .iter()
            .enumerate()
            .filter(|(_, d)| matches!(d, InlineItem::Text { .. }))
            .map(|(i, item)| StyleSpan {
                range: item_data[i].range.clone(),
                style: i,
                fonts: chains[item.style().min(styles.len() - 1)]
                    .as_deref()
                    .unwrap_or(&[]),
                font_style: style_of(item).font_style,
            })
            .filter(|span| !span.range.is_empty())
            .collect();
        let mut runs = Vec::new();
        let mut clusters: Vec<Cluster> = Vec::new();
        let cells = style.cells;
        let mut atomic_positions: Vec<(usize, usize)> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| matches!(item, InlineItem::Atomic { .. }))
            .map(|(i, _)| (item_data[i].range.start, i))
            .collect();
        atomic_positions.reverse();
        let mut text_runs = Vec::new();
        for span in &spans {
            for mut run in itemize(
                &text[span.range.clone()],
                &bidi.levels[span.range.clone()],
                core::slice::from_ref(span),
                fonts,
            ) {
                run.range = run.range.start + span.range.start..run.range.end + span.range.start;
                text_runs.push(run);
            }
        }
        for run in text_runs {
            // Atomic inlines that precede this run.
            while atomic_positions
                .last()
                .is_some_and(|&(at, _)| at < run.range.start)
            {
                let (at, item) = atomic_positions.pop().unwrap_or_default();
                clusters.push(Self::atomic_cluster(items, item, at, &bidi, cells));
            }
            let item = run.style;
            let s = style_of(&items[item]);
            let run_text = &text[run.range.clone()];
            let shaped = shape(
                fonts.font(run.font),
                &ShapeRequest {
                    text: run_text,
                    script: run.script,
                    direction: Direction::from_level(run.level),
                    language: s.language.as_deref(),
                    size: s.font_size,
                    features: &s.font_features,
                },
            );
            let run_index = runs.len();
            for cluster in shaped.clusters(run_text) {
                let range =
                    cluster.text.start + run.range.start..cluster.text.end + run.range.start;
                let first = text[range.clone()].chars().next().unwrap_or(' ');
                let collapse = s.white_space.collapse();
                let kind = match first {
                    '\n' => Kind::ForcedBreak,
                    '\t' if !collapse.collapses_spaces() => Kind::Tab,
                    ' ' if collapse.collapses_spaces() => Kind::CollapsibleSpace,
                    ' ' if s.white_space.spaces_hang() => Kind::HangingSpace,
                    ' ' => Kind::Space,
                    _ => Kind::Normal,
                };
                let word_separator = is_word_separator(first);
                #[allow(clippy::cast_precision_loss)] // Cell counts are tiny.
                let mut advance = cells.map_or(cluster.advance, |grid| {
                    grapheme_width(&text[range.clone()]) as f32 * grid.width
                });
                if kind == Kind::ForcedBreak {
                    advance = 0.0;
                } else if kind != Kind::Tab {
                    let mut spacing = s.letter_spacing;
                    if word_separator {
                        spacing += s.word_spacing;
                    }
                    if let Some(grid) = cells {
                        spacing = (spacing / grid.width).round() * grid.width;
                    }
                    advance += spacing;
                }
                clusters.push(Cluster {
                    level: bidi.levels.get(range.start).copied().unwrap_or(base_level),
                    class: bidi
                        .classes
                        .get(range.start)
                        .copied()
                        .unwrap_or(BidiClass::L),
                    text: range,
                    item,
                    run: run_index,
                    glyphs: cluster.glyphs,
                    advance,
                    kind,
                    word_separator,
                    soft_break: None,
                    emergency: s.emergency_breaks(),
                });
            }
            runs.push(ShapedRunData {
                font: run.font,
                glyphs: shaped.glyphs,
                size: s.font_size,
            });
        }
        while let Some((at, item)) = atomic_positions.pop() {
            clusters.push(Self::atomic_cluster(items, item, at, &bidi, cells));
        }

        // Break opportunities, computed per distinct option set and taken from the item
        // before each break.
        let mut option_sets: Vec<LineBreakOptions> = Vec::new();
        for s in styles {
            let options = s.break_options();
            if !option_sets.contains(&options) {
                option_sets.push(options);
            }
        }
        let computed: Vec<Vec<BreakOpportunity>> = option_sets
            .iter()
            .map(|options| line_breaks(&text, options))
            .collect();
        let mut breaks = Vec::new();
        for cluster in &mut clusters {
            let end = cluster.text.end;
            let s = style_of(&items[cluster.item]);
            let set = option_sets
                .iter()
                .position(|o| *o == s.break_options())
                .unwrap_or(0);
            let found = computed[set]
                .binary_search_by_key(&end, |b| b.offset)
                .ok()
                .map(|i| computed[set][i]);
            let found = found.filter(|b| b.mandatory || s.white_space.wraps());
            let found = found.or_else(|| {
                (s.white_space == WhiteSpace::BreakSpaces
                    && text[cluster.text.clone()].starts_with(' '))
                .then_some(BreakOpportunity {
                    offset: end,
                    mandatory: false,
                    hyphen: false,
                })
            });
            cluster.soft_break = found;
            if found.is_some_and(|b| b.mandatory && b.offset < text.len()) {
                // U+2028, NEL, VT, FF and preserved newlines end the line.
                cluster.kind = Kind::ForcedBreak;
                cluster.advance = 0.0;
            }
            if !s.white_space.wraps() {
                cluster.emergency = false;
            }
            if let Some(b) = found {
                breaks.push(b);
            }
        }

        let root = &styles[style.root_style.min(styles.len() - 1)];
        let root_chain = fonts.chain(&root.font_families, root.font_style);
        let root_metrics = fonts
            .font(root_chain.first().copied().unwrap_or(FontId(0)))
            .metrics(root.font_size);
        let strut = half_leading(root_metrics, root.line_height, root.font_size);

        Self {
            text,
            items: item_data,
            inline_items: items.to_vec(),
            styles,
            style,
            fonts,
            runs,
            clusters,
            breaks,
            base_level,
            strut,
        }
    }

    fn atomic_cluster(
        items: &[InlineItem<'_>],
        item: usize,
        at: usize,
        bidi: &BidiParagraphs,
        cells: Option<CellGrid>,
    ) -> Cluster {
        let width = match items[item] {
            InlineItem::Atomic { width, .. } => width,
            InlineItem::Text { .. } => 0.0,
        };
        let width = cells.map_or(width, |grid| snap_up(width, grid.width));
        Cluster {
            text: at..at + OBJECT_REPLACEMENT.len_utf8(),
            item,
            run: usize::MAX,
            glyphs: 0..0,
            advance: width,
            kind: Kind::Atomic(item),
            word_separator: false,
            level: bidi.levels.get(at).copied().unwrap_or(0),
            class: BidiClass::ON,
            soft_break: None,
            emergency: false,
        }
    }

    /// The processed paragraph text (after white space processing and `text-transform`, with
    /// U+FFFC for atomic inlines). Fragment text ranges index into it.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The paragraph embedding level.
    #[must_use]
    pub const fn base_level(&self) -> u8 {
        self.base_level
    }

    /// Every soft wrap and forced break opportunity, as paragraph text offsets.
    #[must_use]
    pub fn break_opportunities(&self) -> &[BreakOpportunity] {
        &self.breaks
    }

    /// Map a paragraph text offset to `(item index, source byte offset)`.
    #[must_use]
    pub fn source_position(&self, offset: usize) -> Option<(usize, usize)> {
        let item = self.items.iter().position(|d| {
            d.range.contains(&offset) || (d.range.end == offset && !d.range.is_empty())
        })?;
        let data = &self.items[item];
        Some((item, data.map.source_offset(offset - data.range.start)))
    }

    fn item_style(&self, item: usize) -> &TextStyle {
        &self.styles[self.inline_items[item].style().min(self.styles.len() - 1)]
    }

    fn space_advance(&self, item: usize) -> f32 {
        let s = self.item_style(item);
        let chain = self.fonts.chain(&s.font_families, s.font_style);
        let font = self.fonts.font(chain.first().copied().unwrap_or(FontId(0)));
        let advance = self.style.cells.map_or_else(
            || {
                font.glyph(' ')
                    .map_or(s.font_size * 0.25, |g| font.advance(g, s.font_size))
            },
            |grid| grid.width,
        );
        advance + s.letter_spacing + s.word_spacing
    }

    fn tab_advance(&self, item: usize, x: f32) -> f32 {
        let s = self.item_style(item);
        let space = self.space_advance(item);
        let interval = match s.tab_size {
            TabSize::Spaces(n) => n * space,
            TabSize::Px(px) => px,
        };
        if interval <= 0.0 {
            return 0.0;
        }
        let mut next = ((x / interval).floor() + 1.0) * interval;
        if next - x < space * 0.5 {
            next += interval;
        }
        let advance = next - x;
        self.style
            .cells
            .map_or(advance, |grid| snap_up(advance, grid.width))
    }

    const fn indent_for(&self, first_line: bool, after_forced: bool) -> f32 {
        let indent = self.style.text_indent;
        let applies = first_line || (indent.each_line && after_forced);
        // `hanging` inverts which lines are indented.
        if applies == indent.hanging {
            0.0
        } else {
            indent.length
        }
    }

    /// The min-content inline size: the widest unbreakable segment.
    #[must_use]
    pub fn min_content_width(&self) -> f32 {
        let mut widest: f32 = 0.0;
        let mut current = self.indent_for(true, false);
        let mut trailing = 0.0;
        for cluster in &self.clusters {
            let advance = if cluster.kind == Kind::Tab {
                self.tab_advance(cluster.item, current)
            } else {
                cluster.advance
            };
            if matches!(cluster.kind, Kind::CollapsibleSpace | Kind::HangingSpace) {
                trailing += advance;
            } else {
                current += trailing + advance;
                trailing = 0.0;
            }
            widest = widest.max(current);
            let emergency = cluster.emergency
                && self
                    .item_style(cluster.item)
                    .emergency_affects_min_content();
            if cluster.soft_break.is_some() || emergency {
                current = if cluster.kind == Kind::ForcedBreak {
                    self.indent_for(false, true)
                } else {
                    0.0
                };
                trailing = 0.0;
            }
        }
        self.snap_width(widest)
    }

    /// The max-content inline size: the widest line when breaking only at forced breaks.
    #[must_use]
    pub fn max_content_width(&self) -> f32 {
        let mut widest: f32 = 0.0;
        let mut current = self.indent_for(true, false);
        let mut trailing = 0.0;
        let mut line_start = true;
        for cluster in &self.clusters {
            if cluster.kind == Kind::ForcedBreak {
                widest = widest.max(current);
                current = self.indent_for(false, true);
                trailing = 0.0;
                line_start = true;
                continue;
            }
            if line_start && cluster.kind == Kind::CollapsibleSpace {
                continue;
            }
            line_start = false;
            let advance = if cluster.kind == Kind::Tab {
                self.tab_advance(cluster.item, current)
            } else {
                cluster.advance
            };
            if matches!(cluster.kind, Kind::CollapsibleSpace | Kind::HangingSpace) {
                trailing += advance;
            } else {
                current += trailing + advance;
                trailing = 0.0;
            }
        }
        self.snap_width(widest.max(current))
    }

    fn snap_width(&self, width: f32) -> f32 {
        self.style
            .cells
            .map_or(width, |grid| snap_up(width, grid.width))
    }

    /// Break the paragraph into line boxes for `available_width`.
    #[must_use]
    pub fn layout(&self, available_width: f32) -> Vec<LineBox> {
        let mut lines = Vec::new();
        let n = self.clusters.len();
        let mut start = 0;
        let mut top = 0.0;
        let mut first_line = true;
        let mut after_forced = false;
        while start < n {
            let indent = self.indent_for(first_line, after_forced);
            let (end, overflows) = self.find_line_end(start, available_width - indent);
            let line = self.build_line(start, end, available_width, indent, top, overflows);
            top += line.height;
            after_forced = line.forced_break;
            lines.push(line);
            first_line = false;
            start = end;
        }
        lines
    }

    /// Greedy line breaking from cluster `start`: returns the end cluster (exclusive) and
    /// whether the line overflows.
    fn find_line_end(&self, start: usize, available: f32) -> (usize, bool) {
        let n = self.clusters.len();
        let mut x = 0.0;
        let mut pending_spaces = 0.0;
        let mut last_soft: Option<usize> = None;
        let mut last_emergency: Option<usize> = None;
        let mut content = false;
        let mut i = start;
        // Leading collapsible spaces take no room.
        while i < n && self.clusters[i].kind == Kind::CollapsibleSpace {
            if self.clusters[i].soft_break.is_some() {
                last_soft = Some(i + 1);
            }
            i += 1;
        }
        while i < n {
            let cluster = &self.clusters[i];
            if cluster.kind == Kind::ForcedBreak {
                return (i + 1, false);
            }
            let advance = if cluster.kind == Kind::Tab {
                self.tab_advance(cluster.item, x + pending_spaces)
            } else {
                cluster.advance
            };
            let hangs = matches!(cluster.kind, Kind::CollapsibleSpace | Kind::HangingSpace);
            if hangs {
                pending_spaces += advance;
            } else {
                if content && x + pending_spaces + advance > available + 0.01 {
                    if let Some(end) = last_soft {
                        return (end, false);
                    }
                    if let Some(end) = last_emergency {
                        return (end, false);
                    }
                    if cluster.emergency || self.clusters[i - 1].emergency {
                        return (i, false);
                    }
                    // No opportunity yet: overflow until the next one.
                    let mut j = i;
                    while j < n {
                        if self.clusters[j].kind == Kind::ForcedBreak {
                            return (j + 1, true);
                        }
                        if self.clusters[j].soft_break.is_some() {
                            return (j + 1, true);
                        }
                        j += 1;
                    }
                    return (n, true);
                }
                x += pending_spaces + advance;
                pending_spaces = 0.0;
                content = true;
            }
            if cluster.soft_break.is_some() {
                last_soft = Some(i + 1);
            }
            if cluster.emergency && !hangs {
                last_emergency = Some(i + 1);
            }
            i += 1;
        }
        (n, false)
    }

    #[allow(clippy::too_many_lines, clippy::many_single_char_names)] // Trimming, bidi
    // reordering, alignment and metrics; `a`, `d`, `ha`, `hd` follow CSS 2 §10.8 notation.
    fn build_line(
        &self,
        start: usize,
        end: usize,
        available: f32,
        indent: f32,
        top: f32,
        overflows: bool,
    ) -> LineBox {
        let clusters = &self.clusters[start..end];
        let forced_break = clusters.last().is_some_and(|c| c.kind == Kind::ForcedBreak);
        let hyphenated = !forced_break
            && end < self.clusters.len()
            && clusters
                .last()
                .and_then(|c| c.soft_break)
                .is_some_and(|b| b.hyphen);
        // Visible range: drop leading collapsible spaces and trailing collapsible spaces;
        // trailing preserved hanging spaces stay but do not count toward the width.
        let mut first = 0;
        while first < clusters.len() && clusters[first].kind == Kind::CollapsibleSpace {
            first += 1;
        }
        let mut last = clusters.len();
        if forced_break {
            last -= 1;
        }
        while last > first && clusters[last - 1].kind == Kind::CollapsibleSpace {
            last -= 1;
        }
        let mut hang_from = last;
        while hang_from > first && clusters[hang_from - 1].kind == Kind::HangingSpace {
            hang_from -= 1;
        }
        let visible = &clusters[first..last];

        // Advances, with tabs resolved by line position.
        let mut advances: Vec<f32> = Vec::with_capacity(visible.len());
        let mut x = 0.0;
        for cluster in visible {
            let advance = if cluster.kind == Kind::Tab {
                self.tab_advance(cluster.item, x)
            } else {
                cluster.advance
            };
            advances.push(advance);
            x += advance;
        }
        let hang_index = hang_from - first;
        let mut content_width: f32 = advances[..hang_index].iter().sum();
        let mut hyphen_fragment = None;
        if hyphenated && let Some(c) = clusters.last() {
            {
                let run = &self.runs[c.run];
                let s = self.item_style(c.item);
                let font = self.fonts.font(run.font);
                let shaped = shape(
                    font,
                    &ShapeRequest {
                        text: "\u{2010}",
                        script: Script::Common,
                        direction: Direction::Ltr,
                        language: s.language.as_deref(),
                        size: run.size,
                        features: &[],
                    },
                );
                let shaped = if shaped.glyphs.iter().any(|g| g.id == 0) {
                    shape(
                        font,
                        &ShapeRequest {
                            text: "-",
                            script: Script::Common,
                            direction: Direction::Ltr,
                            language: s.language.as_deref(),
                            size: run.size,
                            features: &[],
                        },
                    )
                } else {
                    shaped
                };
                let width = self
                    .style
                    .cells
                    .map_or_else(|| shaped.advance(), |grid| grid.width);
                let mut pen = 0.0;
                let glyphs = shaped
                    .glyphs
                    .iter()
                    .map(|g| {
                        let glyph = PositionedGlyph {
                            id: g.id,
                            x: pen + g.x_offset,
                            y: g.y_offset,
                            advance: g.x_advance,
                        };
                        pen += g.x_advance;
                        glyph
                    })
                    .collect();
                content_width += width;
                hyphen_fragment = Some((c.item, run.font, run.size, width, glyphs, c.level));
            }
        }

        // Justification.
        let align = self.alignment(forced_break || end >= self.clusters.len());
        let room = available - indent - content_width;
        if align == TextAlign::Justify && room > 0.0 && hang_index > 0 {
            let justify = self.style.text_justify;
            let separators: Vec<usize> = (0..hang_index.saturating_sub(1))
                .filter(|&k| visible[k].word_separator)
                .collect();
            let inter_character = match justify {
                TextJustify::None => None,
                TextJustify::InterWord => Some(false),
                TextJustify::InterCharacter => Some(true),
                TextJustify::Auto => Some(separators.is_empty()),
            };
            let targets: Vec<usize> = match inter_character {
                None => Vec::new(),
                Some(false) => separators,
                Some(true) => (0..hang_index.saturating_sub(1)).collect(),
            };
            content_width += distribute(&mut advances, &targets, room, self.style.cells);
        }

        // Bidi: L1 on the line's clusters, then reorder fragments.
        let classes: Vec<BidiClass> = visible.iter().map(|c| c.class).collect();
        let raw_levels: Vec<u8> = visible.iter().map(|c| c.level).collect();
        let mut levels = line_levels(&classes, &raw_levels, self.base_level);
        for (k, cluster) in visible.iter().enumerate() {
            if k >= hang_index || cluster.kind == Kind::Tab {
                levels[k] = self.base_level;
            }
        }
        // Group into logical fragments of one run (or atomic) and level.
        let mut groups: Vec<Range<usize>> = Vec::new();
        for k in 0..visible.len() {
            let same = groups.last().is_some_and(|g| {
                let prev = &visible[g.end - 1];
                prev.run == visible[k].run
                    && prev.run != usize::MAX
                    && levels[g.end - 1] == levels[k]
                    && prev.item == visible[k].item
            });
            if same {
                if let Some(g) = groups.last_mut() {
                    g.end = k + 1;
                }
            } else {
                groups.push(k..k + 1);
            }
        }
        let mut group_levels: Vec<u8> = groups.iter().map(|g| levels[g.start]).collect();
        if let Some((_, _, _, _, _, level)) = &hyphen_fragment {
            group_levels.push(*level);
        }
        let order = reorder_visual(&group_levels);

        // Line metrics.
        let (mut ascent, mut descent) = self.strut;
        let mut metrics: Vec<(f32, f32, f32, f32)> = Vec::new(); // (font ascent, descent, A', D')
        for g in &groups {
            let cluster = &visible[g.start];
            let s = self.item_style(cluster.item);
            let (a, d, ha, hd) = if let Kind::Atomic(item) = cluster.kind {
                let (h, b) = match self.inline_items[item] {
                    InlineItem::Atomic {
                        height, baseline, ..
                    } => (height, baseline.unwrap_or(height)),
                    InlineItem::Text { .. } => (0.0, 0.0),
                };
                (b, h - b, b, h - b)
            } else {
                let run = &self.runs[cluster.run];
                let m = self.fonts.font(run.font).metrics(run.size);
                let (ha, hd) = half_leading(m, s.line_height, s.font_size);
                (m.ascent, m.descent, ha, hd)
            };
            let shift = match s.vertical_align {
                VerticalAlign::Shift(v) => v,
                _ => 0.0,
            };
            if !matches!(s.vertical_align, VerticalAlign::Top | VerticalAlign::Bottom) {
                ascent = f32::max(ascent, ha + shift);
                descent = f32::max(descent, hd - shift);
            }
            metrics.push((a, d, ha, hd));
        }
        // Top/bottom aligned boxes may grow the line.
        for (g, &(_, _, ha, hd)) in groups.iter().zip(&metrics) {
            let s = self.item_style(visible[g.start].item);
            let total = ha + hd;
            match s.vertical_align {
                VerticalAlign::Top if total > ascent + descent => descent = total - ascent,
                VerticalAlign::Bottom if total > ascent + descent => ascent = total - descent,
                _ => {}
            }
        }
        let mut height = ascent + descent;
        let mut baseline = ascent;
        if let Some(grid) = self.style.cells {
            let snapped = snap_up(height.max(grid.height), grid.height);
            baseline = (baseline + (snapped - height) / 2.0).round();
            height = snapped;
        }

        // Alignment offset.
        let rtl = self.base_level & 1 == 1;
        let free = (available - indent - content_width).max(0.0);
        let offset = match align {
            TextAlign::Left => 0.0,
            TextAlign::Right => free,
            TextAlign::Center => free / 2.0,
            TextAlign::Start | TextAlign::Justify => {
                if rtl {
                    free
                } else {
                    0.0
                }
            }
            TextAlign::End => {
                if rtl {
                    0.0
                } else {
                    free
                }
            }
        };
        let offset = self
            .style
            .cells
            .map_or(offset, |grid| (offset / grid.width).floor() * grid.width);
        // The indent is on the start side: the left for LTR, the right (via `free`) for RTL.
        let left = if rtl { offset } else { indent + offset };

        // Position fragments.
        let mut fragments = Vec::with_capacity(order.len());
        let mut pen = left;
        for &g_index in &order {
            if g_index == groups.len() {
                if let Some((item, font, size, width, glyphs, level)) = hyphen_fragment.clone() {
                    let m = self.fonts.font(font).metrics(size);
                    fragments.push(Fragment {
                        x: pen,
                        width,
                        baseline,
                        ascent: m.ascent,
                        descent: m.descent,
                        level,
                        kind: FragmentKind::Hyphen {
                            item,
                            font,
                            size,
                            glyphs,
                        },
                    });
                    pen += width;
                }
                continue;
            }
            let g = groups[g_index].clone();
            let level = group_levels[g_index];
            let width: f32 = advances[g.clone()].iter().sum();
            let first_cluster = &visible[g.start];
            let s = self.item_style(first_cluster.item);
            let (a, d, ha, hd) = metrics[g_index];
            let fragment_baseline = match s.vertical_align {
                VerticalAlign::Baseline => baseline,
                VerticalAlign::Shift(v) => baseline - v,
                VerticalAlign::Top => ha,
                VerticalAlign::Bottom => height - hd,
            };
            let kind = if let Kind::Atomic(item) = first_cluster.kind {
                FragmentKind::Atomic { item }
            } else {
                let run = &self.runs[first_cluster.run];
                let range = first_cluster.text.start..visible[g.end - 1].text.end;
                let data = &self.items[first_cluster.item];
                let source = data
                    .map
                    .source_range(range.start - data.range.start..range.end - data.range.start);
                let rtl_run = level & 1 == 1;
                let indices: Vec<usize> = if rtl_run {
                    g.clone().rev().collect()
                } else {
                    g.clone().collect()
                };
                let mut glyphs = Vec::new();
                let mut positioned = Vec::with_capacity(indices.len());
                let mut x = 0.0;
                for k in indices {
                    let cluster = &visible[k];
                    let advance = advances[k];
                    positioned.push(PositionedCluster {
                        text: cluster.text.clone(),
                        x,
                        width: advance,
                    });
                    let glyph_slice = &run.glyphs[cluster.glyphs.clone()];
                    let natural: f32 = glyph_slice.iter().map(|g| g.x_advance).sum();
                    let scale_x = if self.style.cells.is_some() && natural > 0.0 {
                        Some(advance / natural)
                    } else {
                        None
                    };
                    let mut glyph_pen = x;
                    let ordered: Vec<&Glyph> = if rtl_run {
                        glyph_slice.iter().rev().collect()
                    } else {
                        glyph_slice.iter().collect()
                    };
                    for glyph in ordered {
                        let glyph_advance =
                            scale_x.map_or(glyph.x_advance, |s| glyph.x_advance * s);
                        if glyph.id != INVISIBLE_GLYPH && cluster.kind != Kind::Tab {
                            glyphs.push(PositionedGlyph {
                                id: glyph.id,
                                x: glyph_pen + glyph.x_offset,
                                y: glyph.y_offset,
                                advance: glyph_advance,
                            });
                        }
                        glyph_pen += glyph_advance;
                    }
                    x += advance;
                }
                FragmentKind::Text {
                    item: first_cluster.item,
                    font: run.font,
                    size: run.size,
                    text: range,
                    source,
                    glyphs,
                    clusters: positioned,
                }
            };
            fragments.push(Fragment {
                x: pen,
                width,
                baseline: fragment_baseline,
                ascent: a,
                descent: d,
                level,
                kind,
            });
            pen += width;
        }

        let text_start = clusters.first().map_or(0, |c| c.text.start);
        let text_end = clusters.last().map_or(text_start, |c| c.text.end);
        LineBox {
            top,
            height,
            baseline,
            width: self.snap_width(content_width),
            left,
            text: text_start..text_end,
            fragments,
            forced_break,
            hyphenated,
            overflows: overflows || content_width > available - indent + 0.01,
        }
    }

    fn alignment(&self, last_line: bool) -> TextAlign {
        if last_line {
            match self.style.text_align_last {
                TextAlignLast::Align(align) => align,
                TextAlignLast::Auto => {
                    if self.style.text_align == TextAlign::Justify {
                        TextAlign::Start
                    } else {
                        self.style.text_align
                    }
                }
            }
        } else {
            self.style.text_align
        }
    }
}

/// Share `room` among the clusters at `targets` (whole cells only in cell mode, distributed
/// from the start). Returns the width added.
fn distribute(advances: &mut [f32], targets: &[usize], room: f32, cells: Option<CellGrid>) -> f32 {
    if targets.is_empty() {
        return 0.0;
    }
    let mut added = 0.0;
    if let Some(grid) = cells {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Non-negative, small.
        let total = (room / grid.width).floor() as usize;
        let per = total / targets.len();
        let mut remainder = total % targets.len();
        for &k in targets {
            let add = per + usize::from(remainder > 0);
            remainder = remainder.saturating_sub(1);
            #[allow(clippy::cast_precision_loss)] // Small cell counts.
            let add = add as f32 * grid.width;
            advances[k] += add;
            added += add;
        }
    } else {
        #[allow(clippy::cast_precision_loss)] // Cluster counts fit in f32.
        let extra = room / targets.len() as f32;
        for &k in targets {
            advances[k] += extra;
            added += extra;
        }
    }
    added
}

/// Ascent and descent including half-leading (CSS 2 §10.8.1).
fn half_leading(metrics: FontMetrics, line_height: LineHeight, font_size: f32) -> (f32, f32) {
    let content = metrics.ascent + metrics.descent;
    let height = match line_height {
        LineHeight::Normal => metrics.normal_line_height(),
        LineHeight::Px(px) => px,
        LineHeight::Factor(f) => f * font_size,
    };
    let leading = height - content;
    (
        metrics.ascent + leading / 2.0,
        metrics.descent + leading / 2.0,
    )
}
