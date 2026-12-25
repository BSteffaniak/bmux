//! Paragraph layout: line breaking, alignment, bidi, metrics, cell snapping and fallback.

use bmux_text::bidi::Direction;
use bmux_text::case::{CaseTransform, TextTransform};
use bmux_text::font::{FontId, FontList, FontMetrics, GlyphId, MonospaceFont, ShapingFont};
use bmux_text::layout::{
    CellGrid, FragmentKind, InlineItem, LineBox, LineHeight, Paragraph, ParagraphStyle, TabSize,
    TextAlign, TextIndent, TextJustify, TextStyle, VerticalAlign,
};
use bmux_text::linebreak::{OverflowWrap, WordBreakMode};
use bmux_text::shape::{ShapeRequest, basic_shape};
use bmux_text::whitespace::WhiteSpace;

const MONO: MonospaceFont = MonospaceFont {
    advance: 0.6,
    ascent: 0.8,
    descent: 0.2,
    fixed: false,
};

fn style() -> TextStyle {
    TextStyle {
        font_size: 10.0,
        ..TextStyle::default()
    }
}

fn line_texts(paragraph: &Paragraph<'_>, lines: &[LineBox]) -> Vec<String> {
    lines
        .iter()
        .map(|line| {
            // Logical text of the visible fragments, in visual order.
            line.fragments
                .iter()
                .map(|f| match &f.kind {
                    FragmentKind::Text { text, .. } => paragraph.text()[text.clone()].to_owned(),
                    FragmentKind::Atomic { .. } => "[]".to_owned(),
                    FragmentKind::Hyphen { .. } => "-".to_owned(),
                })
                .collect::<String>()
        })
        .collect()
}

fn layout_one(
    text: &str,
    s: &TextStyle,
    para: ParagraphStyle,
    width: f32,
) -> (Vec<String>, Vec<LineBox>) {
    let fonts = FontList::new(vec![&MONO]);
    let styles = std::slice::from_ref(s);
    let items = [InlineItem::Text { text, style: 0 }];
    let paragraph = Paragraph::new(&items, styles, para, &fonts);
    let lines = paragraph.layout(width);
    (line_texts(&paragraph, &lines), lines)
}

#[test]
fn greedy_wrapping_drops_trailing_spaces() {
    // 6 px per character.
    let (texts, lines) = layout_one(
        "hello world foo bar",
        &style(),
        ParagraphStyle::default(),
        66.0,
    );
    assert_eq!(texts, ["hello world", "foo bar"]);
    assert!((lines[0].width - 66.0).abs() < 0.01);
    assert!((lines[1].top - 10.0).abs() < 0.01);
    assert!((lines[0].baseline - 8.0).abs() < 0.01);
    assert!(lines.iter().all(|l| !l.overflows));
}

#[test]
fn intrinsic_sizes() {
    let fonts = FontList::new(vec![&MONO]);
    let styles = [style()];
    let items = [InlineItem::Text {
        text: "a quick  brownfox\njumps",
        style: 0,
    }];
    let paragraph = Paragraph::new(&items, &styles, ParagraphStyle::default(), &fonts);
    assert!(
        (paragraph.min_content_width() - 48.0).abs() < 0.01,
        "{}",
        paragraph.min_content_width()
    );
    // Collapsed: "a quick brownfox jumps" on one line.
    assert!(
        (paragraph.max_content_width() - 22.0 * 6.0).abs() < 0.01,
        "{}",
        paragraph.max_content_width()
    );
    let pre = TextStyle {
        white_space: WhiteSpace::Pre,
        ..style()
    };
    let styles = [pre];
    let paragraph = Paragraph::new(&items, &styles, ParagraphStyle::default(), &fonts);
    assert!((paragraph.max_content_width() - 17.0 * 6.0).abs() < 0.01);
    assert_eq!(paragraph.layout(10.0).len(), 2);
}

#[test]
fn overflow_and_overflow_wrap() {
    let (texts, lines) = layout_one("abcdefghij xyz", &style(), ParagraphStyle::default(), 30.0);
    assert_eq!(texts, ["abcdefghij", "xyz"]);
    assert!(lines[0].overflows);
    let anywhere = TextStyle {
        overflow_wrap: OverflowWrap::Anywhere,
        ..style()
    };
    let (texts, _) = layout_one("abcdefghij xyz", &anywhere, ParagraphStyle::default(), 30.0);
    assert_eq!(texts, ["abcde", "fghij", "xyz"]);
    let break_all = TextStyle {
        word_break: WordBreakMode::BreakAll,
        ..style()
    };
    let (texts, _) = layout_one(
        "abcdefghij xyz",
        &break_all,
        ParagraphStyle::default(),
        30.0,
    );
    assert_eq!(texts, ["abcde", "fghij", "xyz"]);
}

#[test]
fn min_content_with_overflow_wrap() {
    let fonts = FontList::new(vec![&MONO]);
    let items = [InlineItem::Text {
        text: "abcdef gh",
        style: 0,
    }];
    let styles = [TextStyle {
        overflow_wrap: OverflowWrap::Anywhere,
        ..style()
    }];
    let paragraph = Paragraph::new(&items, &styles, ParagraphStyle::default(), &fonts);
    assert!((paragraph.min_content_width() - 6.0).abs() < 0.01);
    let styles = [TextStyle {
        overflow_wrap: OverflowWrap::BreakWord,
        ..style()
    }];
    let paragraph = Paragraph::new(&items, &styles, ParagraphStyle::default(), &fonts);
    assert!((paragraph.min_content_width() - 36.0).abs() < 0.01);
}

#[test]
fn preformatted_text_tabs_and_newlines() {
    let pre = TextStyle {
        white_space: WhiteSpace::Pre,
        tab_size: TabSize::Spaces(4.0),
        ..style()
    };
    let (texts, lines) = layout_one("a\tb\n  c", &pre, ParagraphStyle::default(), 6.0);
    assert_eq!(texts, ["a\tb", "  c"]);
    assert!(lines[0].forced_break);
    // The tab advances to 24 px; "b" ends at 30.
    assert!((lines[0].width - 30.0).abs() < 0.01, "{}", lines[0].width);
    assert!((lines[1].width - 18.0).abs() < 0.01);
}

#[test]
fn pre_wrap_spaces_hang() {
    let pre_wrap = TextStyle {
        white_space: WhiteSpace::PreWrap,
        ..style()
    };
    let (texts, lines) = layout_one("abc    def", &pre_wrap, ParagraphStyle::default(), 30.0);
    assert_eq!(texts, ["abc    ", "def"]);
    assert!((lines[0].width - 18.0).abs() < 0.01);
    let break_spaces = TextStyle {
        white_space: WhiteSpace::BreakSpaces,
        ..style()
    };
    let (texts, _) = layout_one("abc    def", &break_spaces, ParagraphStyle::default(), 30.0);
    assert_eq!(texts, ["abc  ", "  def"]);
}

#[test]
fn alignment_and_indent() {
    let center = ParagraphStyle {
        text_align: TextAlign::Center,
        ..ParagraphStyle::default()
    };
    let (_, lines) = layout_one("abc", &style(), center, 100.0);
    assert!((lines[0].left - 41.0).abs() < 0.01);
    let right = ParagraphStyle {
        text_align: TextAlign::Right,
        ..ParagraphStyle::default()
    };
    let (_, lines) = layout_one("abc", &style(), right, 100.0);
    assert!((lines[0].left - 82.0).abs() < 0.01);
    let indent = ParagraphStyle {
        text_indent: TextIndent {
            length: 12.0,
            ..TextIndent::default()
        },
        ..ParagraphStyle::default()
    };
    let (texts, lines) = layout_one("aaa bbb ccc", &style(), indent, 36.0);
    assert_eq!(texts, ["aaa", "bbb", "ccc"]);
    assert!((lines[0].left - 12.0).abs() < 0.01);
    assert!(lines[1].left.abs() < 0.01);
    let hanging = ParagraphStyle {
        text_indent: TextIndent {
            length: 12.0,
            hanging: true,
            ..TextIndent::default()
        },
        ..ParagraphStyle::default()
    };
    let (_, lines) = layout_one("aaa bbb ccc", &style(), hanging, 36.0);
    assert!(lines[0].left.abs() < 0.01);
    assert!((lines[1].left - 12.0).abs() < 0.01);
}

#[test]
fn justification() {
    let justify = ParagraphStyle {
        text_align: TextAlign::Justify,
        ..ParagraphStyle::default()
    };
    let (_, lines) = layout_one("aa bb cc dd", &style(), justify, 60.0);
    // "aa bb cc" is 48 px; 12 px is shared by two spaces. The last line is not justified.
    assert!((lines[0].width - 60.0).abs() < 0.01, "{}", lines[0].width);
    assert!((lines[1].width - 12.0).abs() < 0.01);
    let FragmentKind::Text { clusters, .. } = &lines[0].fragments[0].kind else {
        panic!()
    };
    assert!((clusters[2].width - 12.0).abs() < 0.01);
    let inter_char = ParagraphStyle {
        text_align: TextAlign::Justify,
        text_justify: TextJustify::InterCharacter,
        ..ParagraphStyle::default()
    };
    let (_, lines) = layout_one("ab cd", &style(), inter_char, 24.0);
    assert!((lines[0].width - 24.0).abs() < 0.01, "{}", lines[0].width);
}

#[test]
fn bidi_reordering() {
    let rtl_word = "\u{05E9}\u{05DC}\u{05D5}\u{05DD}"; // Hebrew "shalom".
    let text = format!("ab {rtl_word} cd");
    let (_, lines) = layout_one(&text, &style(), ParagraphStyle::default(), 1000.0);
    let fragments = &lines[0].fragments;
    let hebrew = fragments.iter().find(|f| f.level == 1).unwrap();
    assert!(fragments[0].level == 0 && fragments.last().unwrap().level == 0);
    let FragmentKind::Text { clusters, .. } = &hebrew.kind else {
        panic!()
    };
    // Visual order of the Hebrew fragment is reversed: the last letter comes first.
    assert_eq!(clusters[0].text.start, 3 + 3 * 2);
    // An RTL paragraph starts at the right.
    let rtl = ParagraphStyle {
        direction: Some(Direction::Rtl),
        ..ParagraphStyle::default()
    };
    let (_, lines) = layout_one(rtl_word, &style(), rtl, 100.0);
    assert!((lines[0].left - 76.0).abs() < 0.01);
    // Auto direction detects RTL from the first strong character.
    let (_, lines) = layout_one(
        &format!("{rtl_word} ab"),
        &style(),
        ParagraphStyle::default(),
        100.0,
    );
    assert_eq!(lines[0].fragments.last().unwrap().level, 1);
}

#[test]
fn soft_hyphen_shows_a_hyphen() {
    let (texts, lines) = layout_one(
        "hyphen\u{AD}ation",
        &style(),
        ParagraphStyle::default(),
        48.0,
    );
    assert_eq!(texts, ["hyphen\u{AD}-", "ation"]);
    assert!(lines[0].hyphenated);
    assert!((lines[0].width - 42.0).abs() < 0.01, "{}", lines[0].width);
    let none = TextStyle {
        hyphens: bmux_text::linebreak::Hyphens::None,
        ..style()
    };
    let (texts, _) = layout_one("hyphen\u{AD}ation", &none, ParagraphStyle::default(), 48.0);
    assert_eq!(texts.len(), 1);
}

#[test]
fn spacing_and_transform() {
    let spaced = TextStyle {
        letter_spacing: 1.0,
        word_spacing: 4.0,
        ..style()
    };
    let (_, lines) = layout_one("ab c", &spaced, ParagraphStyle::default(), 1000.0);
    // 4 clusters * 7 px + 4 px word spacing.
    assert!((lines[0].width - 32.0).abs() < 0.01, "{}", lines[0].width);
    let upper = TextStyle {
        text_transform: TextTransform {
            case: CaseTransform::Uppercase,
            ..TextTransform::NONE
        },
        ..style()
    };
    let fonts = FontList::new(vec![&MONO]);
    let styles = [upper];
    let items = [InlineItem::Text {
        text: "  straße  ",
        style: 0,
    }];
    let paragraph = Paragraph::new(&items, &styles, ParagraphStyle::default(), &fonts);
    assert_eq!(paragraph.text(), " STRASSE ");
    let lines = paragraph.layout(1000.0);
    let FragmentKind::Text { source, .. } = &lines[0].fragments[0].kind else {
        panic!()
    };
    assert_eq!(*source, 2..9);
    assert_eq!(paragraph.source_position(6), Some((0, 6)));
}

#[test]
fn atomic_inlines_and_baselines() {
    let fonts = FontList::new(vec![&MONO]);
    let big = TextStyle {
        font_size: 20.0,
        ..style()
    };
    let styles = [style(), big];
    let items = [
        InlineItem::Text {
            text: "ab ",
            style: 0,
        },
        InlineItem::Atomic {
            width: 30.0,
            height: 40.0,
            baseline: None,
            style: 0,
        },
        InlineItem::Text {
            text: " CD",
            style: 1,
        },
    ];
    let paragraph = Paragraph::new(&items, &styles, ParagraphStyle::default(), &fonts);
    let lines = paragraph.layout(1000.0);
    assert_eq!(lines.len(), 1);
    let line = &lines[0];
    // The image sits on the baseline: 40 px of ascent; the big text adds 4 px of descent.
    assert!((line.baseline - 40.0).abs() < 0.01, "{}", line.baseline);
    assert!((line.height - 44.0).abs() < 0.01, "{}", line.height);
    assert!(matches!(
        line.fragments[1].kind,
        FragmentKind::Atomic { item: 1 }
    ));
    assert!((line.fragments[1].x - 18.0).abs() < 0.01);
    // Breaks are allowed around the atomic inline.
    assert_eq!(paragraph.layout(40.0).len(), 3);
    let top = TextStyle {
        vertical_align: VerticalAlign::Shift(5.0),
        ..style()
    };
    let styles = [style(), top];
    let items = [
        InlineItem::Text {
            text: "a",
            style: 0,
        },
        InlineItem::Text {
            text: "b",
            style: 1,
        },
    ];
    let paragraph = Paragraph::new(&items, &styles, ParagraphStyle::default(), &fonts);
    let line = &paragraph.layout(100.0)[0];
    assert!((line.fragments[1].baseline - (line.baseline - 5.0)).abs() < 0.01);
}

#[test]
fn line_height_and_strut() {
    let tall = TextStyle {
        line_height: LineHeight::Factor(2.0),
        ..style()
    };
    let (_, lines) = layout_one("a b", &tall, ParagraphStyle::default(), 6.0);
    assert!((lines[0].height - 20.0).abs() < 0.01);
    assert!((lines[0].baseline - 13.0).abs() < 0.01);
    assert!((lines[1].top - 20.0).abs() < 0.01);
}

#[test]
fn cell_snapped_layout() {
    let cell = MonospaceFont::cells(1.0, 1.0);
    let fonts = FontList::new(vec![&cell]);
    let styles = [style()];
    let para = ParagraphStyle {
        cells: Some(CellGrid {
            width: 1.0,
            height: 1.0,
        }),
        ..ParagraphStyle::default()
    };
    let items = [InlineItem::Text {
        text: "日本語 text 👍🏽",
        style: 0,
    }];
    let paragraph = Paragraph::new(&items, &styles, para, &fonts);
    let lines = paragraph.layout(80.0);
    // 3 wide (6) + space + 4 + space + emoji (2).
    assert!((lines[0].width - 14.0).abs() < 0.01, "{}", lines[0].width);
    assert!((lines[0].height - 1.0).abs() < 0.01);
    let lines = paragraph.layout(5.0);
    let texts = line_texts(&paragraph, &lines);
    assert_eq!(texts[0], "日本");
    for line in &lines {
        for fragment in &line.fragments {
            assert!((fragment.x - fragment.x.round()).abs() < 1e-4);
            assert!((fragment.width - fragment.width.round()).abs() < 1e-4);
        }
    }
    // A proportional font is snapped too.
    let fonts = FontList::new(vec![&MONO]);
    let paragraph = Paragraph::new(&items, &styles, para, &fonts);
    assert!((paragraph.max_content_width() - 14.0).abs() < 0.01);
}

#[test]
fn ellipsis_cut() {
    let nowrap = TextStyle {
        white_space: WhiteSpace::Nowrap,
        ..style()
    };
    let (_, lines) = layout_one("abcdefghij", &nowrap, ParagraphStyle::default(), 30.0);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].overflows);
    let cut = lines[0].ellipsis_cut(30.0, 6.0, Direction::Ltr).unwrap();
    assert!((cut.ellipsis_x - 24.0).abs() < 0.01);
    assert!(lines[0].ellipsis_cut(100.0, 6.0, Direction::Ltr).is_none());
}

/// A face covering only ASCII letters, 5 px wide, kerning "AV" by -1 px.
struct AsciiFont;

impl ShapingFont for AsciiFont {
    fn metrics(&self, size: f32) -> FontMetrics {
        FontMetrics {
            ascent: size * 0.9,
            descent: size * 0.3,
            ..FontMetrics::default()
        }
    }
    fn glyph(&self, ch: char) -> Option<GlyphId> {
        (ch.is_ascii_graphic() || ch == ' ').then_some(u32::from(ch))
    }
    fn advance(&self, _glyph: GlyphId, _size: f32) -> f32 {
        5.0
    }
    fn kerning(&self, left: GlyphId, right: GlyphId, _size: f32) -> f32 {
        if (left, right) == (u32::from('A'), u32::from('V')) {
            -1.0
        } else {
            0.0
        }
    }
}

#[test]
fn font_fallback_and_kerning() {
    let fonts = FontList::new(vec![&AsciiFont, &MONO]);
    let styles = [style()];
    let items = [InlineItem::Text {
        text: "AV é日",
        style: 0,
    }];
    let paragraph = Paragraph::new(&items, &styles, ParagraphStyle::default(), &fonts);
    let lines = paragraph.layout(1000.0);
    let fonts_used: Vec<FontId> = lines[0]
        .fragments
        .iter()
        .filter_map(|f| match &f.kind {
            FragmentKind::Text { font, .. } => Some(*font),
            _ => None,
        })
        .collect();
    // "AV " in the ASCII face; "é" and "日" fall back (é is outside ASCII), in two runs because
    // their scripts differ.
    assert_eq!(fonts_used, [FontId(0), FontId(1), FontId(1)]);
    assert!(
        (lines[0].fragments[0].width - 14.0).abs() < 0.01,
        "{}",
        lines[0].fragments[0].width
    );

    let request = ShapeRequest {
        text: "AVA\u{301}",
        script: bmux_text::props::Script::Latin,
        direction: Direction::Ltr,
        language: None,
        size: 10.0,
        features: &[],
    };
    let shaped = basic_shape(&AsciiFont, &request);
    // U+0301 is not in the face: the whole "Á" cluster becomes one .notdef.
    assert_eq!(shaped.glyphs.len(), 3);
    assert_eq!(shaped.glyphs[2].id, 0);
    assert_eq!(shaped.clusters(request.text).len(), 3);
}

#[cfg(feature = "dictionary-thai")]
#[test]
fn thai_breaks_at_dictionary_words() {
    let (texts, _) = layout_one(
        "ภาษาไทยง่ายนิดเดียว",
        &style(),
        ParagraphStyle::default(),
        30.0,
    );
    assert!(texts.len() > 1);
    assert_eq!(texts.concat(), "ภาษาไทยง่ายนิดเดียว");
    assert_eq!(texts[0], "ภาษา");
}

#[test]
fn empty_and_collapsed_paragraphs() {
    let (texts, _) = layout_one("", &style(), ParagraphStyle::default(), 100.0);
    assert!(texts.is_empty());
    let (texts, lines) = layout_one("   ", &style(), ParagraphStyle::default(), 100.0);
    assert_eq!(texts, [""]);
    assert!(lines[0].width.abs() < 0.01);
}

#[test]
fn blank_lines_and_line_separators() {
    let pre = TextStyle {
        white_space: WhiteSpace::Pre,
        ..style()
    };
    let (texts, lines) = layout_one("a\n\nb", &pre, ParagraphStyle::default(), 100.0);
    assert_eq!(texts, ["a", "", "b"]);
    assert!((lines[2].top - 20.0).abs() < 0.01);
    let (texts, _) = layout_one("a\u{2028}b", &style(), ParagraphStyle::default(), 100.0);
    assert_eq!(texts, ["a", "b"]);
}

/// Deterministic random paragraphs mixing scripts, controls, bidi formatting characters and
/// marks must lay out without panicking, and every line's text ranges must tile the text.
#[test]
fn random_paragraphs_lay_out() {
    const PALETTE: &[char] = &[
        'a',
        'b',
        'Z',
        ' ',
        ' ',
        '\t',
        '\n',
        '-',
        '\u{AD}',
        '.',
        ',',
        '(',
        ')',
        '"',
        '\u{201C}',
        '日',
        'ぁ',
        'ー',
        '\u{05D0}',
        '\u{0627}',
        '\u{0661}',
        '1',
        '\u{202B}',
        '\u{202C}',
        '\u{2067}',
        '\u{2069}',
        '\u{200F}',
        '\u{0301}',
        '\u{200D}',
        '👍',
        '\u{1F3FD}',
        '\u{1F1E6}',
        'ก',
        'า',
        '\u{0E48}',
        '\u{200B}',
        '\u{A0}',
        '\u{2028}',
        '\u{FFFC}',
        'ﬁ',
        'ß',
        '\u{0}',
    ];
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let fonts = FontList::new(vec![&AsciiFont, &MONO]);
    let modes = [
        WhiteSpace::Normal,
        WhiteSpace::Pre,
        WhiteSpace::PreWrap,
        WhiteSpace::PreLine,
        WhiteSpace::BreakSpaces,
        WhiteSpace::Nowrap,
    ];
    for case in 0..300 {
        #[allow(clippy::cast_possible_truncation)]
        let len = (next() % 40) as usize;
        let text: String = (0..len)
            .map(|_| {
                #[allow(clippy::cast_possible_truncation)]
                let i = (next() % PALETTE.len() as u64) as usize;
                PALETTE[i]
            })
            .collect();
        let s = TextStyle {
            white_space: modes[case % modes.len()],
            overflow_wrap: if case % 3 == 0 {
                OverflowWrap::Anywhere
            } else {
                OverflowWrap::Normal
            },
            word_break: if case % 5 == 0 {
                WordBreakMode::KeepAll
            } else {
                WordBreakMode::Normal
            },
            letter_spacing: if case % 7 == 0 { 1.5 } else { 0.0 },
            ..style()
        };
        let styles = [
            s.clone(),
            TextStyle {
                font_size: 14.0,
                ..s
            },
        ];
        let split = text
            .char_indices()
            .nth(len / 2)
            .map_or(text.len(), |(i, _)| i);
        let items = [
            InlineItem::Text {
                text: &text[..split],
                style: 0,
            },
            InlineItem::Atomic {
                width: 7.0,
                height: 9.0,
                baseline: Some(6.0),
                style: 0,
            },
            InlineItem::Text {
                text: &text[split..],
                style: 1,
            },
        ];
        let cells = (case % 4 == 0).then_some(CellGrid {
            width: 6.0,
            height: 10.0,
        });
        let para = ParagraphStyle {
            text_align: if case % 2 == 0 {
                TextAlign::Justify
            } else {
                TextAlign::End
            },
            direction: if case % 6 == 1 {
                Some(Direction::Rtl)
            } else {
                None
            },
            cells,
            ..ParagraphStyle::default()
        };
        let paragraph = Paragraph::new(&items, &styles, para, &fonts);
        let _ = (paragraph.min_content_width(), paragraph.max_content_width());
        for width in [0.0, 13.0, 50.0, 400.0] {
            let lines = paragraph.layout(width);
            let mut expected_start = 0;
            for line in &lines {
                assert_eq!(
                    line.text.start, expected_start,
                    "case {case} {text:?} width {width}"
                );
                expected_start = line.text.end;
                assert!(line.height > 0.0 && line.width.is_finite());
            }
            if !lines.is_empty() {
                assert_eq!(
                    expected_start,
                    paragraph.text().len(),
                    "case {case} {text:?}"
                );
            }
        }
    }
}

/// Upright runs of a vertical line advance down it: by the face's vertical advance (the em
/// box's height when it has no vertical metrics) through the basic shaper, by a row per
/// grapheme in a monospace face, centred across the line either way.
#[test]
fn upright_runs_advance_down_the_line() {
    use bmux_text::shape::shape_upright;
    let request = |text| ShapeRequest {
        text,
        script: bmux_text::props::Script::Latin,
        direction: Direction::Ltr,
        language: None,
        size: 10.0,
        features: &[],
    };
    let shaped = shape_upright(&AsciiFont, &request("AV"));
    // Ascent 9 + descent 3, and no kerning across a vertical line's glyph advances.
    let advances: Vec<f32> = shaped
        .upright_clusters("AV")
        .iter()
        .map(|c| c.advance)
        .collect();
    assert_eq!(advances, [12.0, 12.0]);
    assert!((shaped.upright_advance() - 24.0).abs() < 1e-3);
    for glyph in &shaped.glyphs {
        assert_eq!(
            (glyph.x_advance, glyph.x_offset, glyph.y_offset),
            (0.0, -2.5, -9.0)
        );
    }
    // Terminal cells: a row each, wide characters as wide as two cells.
    let cells = MonospaceFont::cells(8.0, 16.0);
    let shaped = shape_upright(&cells, &request("a日"));
    let advances: Vec<f32> = shaped
        .upright_clusters("a日")
        .iter()
        .map(|c| c.advance)
        .collect();
    assert_eq!(advances, [16.0, 16.0]);
    assert_eq!(shaped.glyphs[1].x_offset, -8.0);
}
