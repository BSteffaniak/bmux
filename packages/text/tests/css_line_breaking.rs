//! CSS tailorings of line breaking, Unicode property lookups, itemization and bidi analysis.

use bmux_text::bidi::{BidiParagraphs, Direction};
use bmux_text::font::{FontId, FontList, FontStyle, MonospaceFont};
use bmux_text::itemize::{StyleSpan, itemize};
use bmux_text::linebreak::{
    Hyphens, LineBreakOptions, LineBreakStrictness, WordBreakMode, line_breaks,
};
use bmux_text::props::{
    BidiClass, EastAsianWidth, GeneralCategory, LineBreak, Script, VerticalOrientation, WordBreak,
    bidi_class, bidi_mirror, char_flags, east_asian_width, emoji_properties, general_category,
    line_break, script, script_extensions, vertical_orientation, word_break,
};

fn breaks(text: &str, options: LineBreakOptions) -> Vec<usize> {
    line_breaks(text, &options)
        .into_iter()
        .filter(|b| !b.mandatory)
        .map(|b| b.offset)
        .collect()
}

fn css() -> LineBreakOptions {
    LineBreakOptions::default()
}

#[test]
fn word_break_modes() {
    let text = "日本語 テキスト abc";
    let keep_all = LineBreakOptions {
        word_break: WordBreakMode::KeepAll,
        ..css()
    };
    // Only after the spaces.
    assert_eq!(breaks(text, keep_all), [10, 23]);
    assert!(breaks(text, css()).len() > 5);
    let break_all = LineBreakOptions {
        word_break: WordBreakMode::BreakAll,
        ..css()
    };
    assert_eq!(breaks("abcd", break_all), [1, 2, 3]);
    assert!(breaks("abcd", css()).is_empty());
    // Combining marks stay with their base under break-all.
    assert_eq!(breaks("e\u{301}x", break_all), [3]);
}

#[test]
fn line_break_strictness() {
    let text = "あぁい";
    let strict = LineBreakOptions {
        strictness: LineBreakStrictness::Strict,
        ..css()
    };
    assert_eq!(breaks(text, strict), [6]);
    assert_eq!(breaks(text, css()), [3, 6]);
    let loose_cjk = LineBreakOptions {
        strictness: LineBreakStrictness::Loose,
        cjk: true,
        ..css()
    };
    assert_eq!(breaks("人々", loose_cjk), [3]);
    assert!(breaks("人々", css()).is_empty());
    assert_eq!(breaks("a…b", loose_cjk).len(), 2);
    let anywhere = LineBreakOptions {
        strictness: LineBreakStrictness::Anywhere,
        ..css()
    };
    assert_eq!(breaks("ab-c\u{A0}d", anywhere), [1, 2, 3, 4, 6]);
}

#[test]
fn hyphens_and_soft_hyphen() {
    let text = "co\u{AD}operate";
    let manual = line_breaks(text, &css());
    assert!(manual.iter().any(|b| b.offset == 4 && b.hyphen));
    let none = LineBreakOptions {
        hyphens: Hyphens::None,
        ..css()
    };
    assert!(breaks(text, none).is_empty());
}

#[cfg(feature = "dictionary-thai")]
#[test]
fn complex_context_scripts() {
    let thai = "ภาษาไทยง่าย";
    assert!(breaks(thai, LineBreakOptions::UAX14).is_empty());
    assert_eq!(breaks(thai, css()), [12, 21]);
    let plain = LineBreakOptions {
        complex: bmux_text::linebreak::ComplexContext::Uax14,
        ..css()
    };
    assert!(breaks(thai, plain).is_empty());
}

#[test]
fn mandatory_breaks() {
    let all = line_breaks("a\nb\r\nc\u{2028}d", &css());
    let mandatory: Vec<usize> = all
        .iter()
        .filter(|b| b.mandatory)
        .map(|b| b.offset)
        .collect();
    assert_eq!(mandatory, [2, 5, 9, 10]);
}

#[test]
fn property_lookups() {
    assert_eq!(line_break('a'), LineBreak::AL);
    assert_eq!(line_break('\u{0E01}'), LineBreak::SA);
    assert_eq!(line_break('\u{2010}'), LineBreak::HH);
    assert_eq!(east_asian_width('日'), EastAsianWidth::W);
    assert_eq!(east_asian_width('a'), EastAsianWidth::Na);
    assert_eq!(bidi_class('\u{05D0}'), BidiClass::R);
    assert_eq!(bidi_class('\u{0627}'), BidiClass::AL);
    // Unassigned code points in the Hebrew block default to R.
    assert_eq!(bidi_class('\u{05FF}'), BidiClass::R);
    assert_eq!(general_category('A'), GeneralCategory::Lu);
    assert_eq!(general_category('\u{0378}'), GeneralCategory::Cn);
    assert_eq!(script('ก'), Script::Thai);
    assert_eq!(script('a'), Script::Latin);
    assert_eq!(script('\u{0301}'), Script::Inherited);
    assert_eq!(script('\u{10FFFF}'), Script::Unknown);
    assert_eq!(Script::Latin.short_name(), "Latn");
    assert!(script_extensions('\u{0964}').contains(&Script::Devanagari));
    assert_eq!(script_extensions('a'), [Script::Latin]);
    assert_eq!(word_break('a'), WordBreak::ALetter);
    assert_eq!(vertical_orientation('あ'), VerticalOrientation::U);
    assert_eq!(vertical_orientation('a'), VerticalOrientation::R);
    assert_eq!(bidi_mirror('('), Some(')'));
    assert_eq!(bidi_mirror('a'), None);
    assert!(emoji_properties('😀').emoji_presentation());
    assert!(emoji_properties('\u{1F3FD}').emoji_modifier());
    assert!(char_flags('A').cased());
    assert!(char_flags('\u{200D}').default_ignorable());
    assert!(char_flags('\u{0301}').combining_above());
    assert!(char_flags('i').soft_dotted());
    assert_eq!(LineBreak::from_short_name("ZWJ"), Some(LineBreak::ZWJ));
}

#[test]
fn bidi_paragraph_analysis() {
    let text = "abc \u{05D0}\u{05D1}\nשלום abc";
    let bidi = BidiParagraphs::new(text, None);
    assert_eq!(bidi.paragraphs.len(), 2);
    assert_eq!(bidi.paragraphs[0].level, 0);
    assert_eq!(bidi.paragraphs[1].level, 1);
    assert_eq!(bidi.levels[0], 0);
    assert_eq!(bidi.levels[4], 1);
    assert!(bidi.has_rtl());
    let forced = BidiParagraphs::new("abc", Some(Direction::Rtl));
    assert_eq!(forced.paragraphs[0].level, 1);
    assert_eq!(forced.levels[0], 2);
}

#[test]
fn itemization_by_script_level_and_font() {
    let mono = MonospaceFont::default();
    let fonts = FontList::new(vec![&mono]);
    let text = "Hello (мир) שלום!";
    let bidi = BidiParagraphs::new(text, None);
    let chain = [FontId(0)];
    let spans = [StyleSpan {
        range: 0..text.len(),
        style: 7,
        fonts: &chain,
        font_style: FontStyle::default(),
    }];
    let runs = itemize(text, &bidi.levels, &spans, &fonts);
    let scripts: Vec<Script> = runs.iter().map(|r| r.script).collect();
    // The brackets take the script of the text before the opener; the Hebrew run is RTL and
    // the final "!" resolves to the paragraph's left-to-right level.
    assert_eq!(
        scripts,
        [
            Script::Latin,
            Script::Cyrillic,
            Script::Latin,
            Script::Hebrew,
            Script::Hebrew
        ]
    );
    assert_eq!(&text[runs[1].range.clone()], "мир");
    assert!(runs.iter().all(|r| r.style == 7));
    assert_eq!(runs[3].level, 1);
    assert_eq!(runs[4].level, 0);
}
