//! Case mapping, `text-transform` and white space processing.

use bmux_text::case::{
    CaseLanguage, CaseTransform, TextTransform, apply_text_transform, full_width, to_lowercase,
    to_titlecase_char, to_uppercase,
};
use bmux_text::whitespace::{WhiteSpace, WhiteSpaceCollapse, collapse_white_space};

fn collapse(pieces: &[(&str, WhiteSpace)]) -> Vec<String> {
    let input: Vec<(&str, WhiteSpaceCollapse)> =
        pieces.iter().map(|&(t, w)| (t, w.collapse())).collect();
    collapse_white_space(&input)
        .into_iter()
        .map(|m| m.as_str().to_owned())
        .collect()
}

#[test]
fn full_case_mapping() {
    let lang = CaseLanguage::Default;
    assert_eq!(to_uppercase("straße", lang), "STRASSE");
    assert_eq!(to_uppercase("ﬁne", lang), "FINE");
    assert_eq!(to_uppercase("ŉ", lang), "ʼN");
    assert_eq!(to_lowercase("ΟΔΟΣ ΣΑ", lang), "οδος σα");
    assert_eq!(to_lowercase("Σ", lang), "σ");
    assert_eq!(to_lowercase("İ", lang), "i\u{307}");
    assert_eq!(to_titlecase_char('ǆ', lang), "ǅ");
    assert_eq!(to_titlecase_char('ß', lang), "Ss");
}

#[test]
fn language_tailored_case_mapping() {
    let tr = CaseLanguage::from_tag("tr-TR");
    assert_eq!(tr, CaseLanguage::Turkic);
    assert_eq!(to_uppercase("istanbul", tr), "İSTANBUL");
    assert_eq!(to_lowercase("ISPARTA", tr), "ısparta");
    assert_eq!(to_lowercase("I\u{307}", tr), "i");
    let lt = CaseLanguage::from_tag("lt");
    assert_eq!(to_lowercase("I\u{300}", lt), "i\u{307}\u{300}");
    assert_eq!(to_lowercase("Ì", lt), "i\u{307}\u{300}");
    assert_eq!(to_uppercase("i\u{307}", lt), "I");
}

#[test]
fn text_transform_with_source_map() {
    let upper = TextTransform {
        case: CaseTransform::Uppercase,
        ..TextTransform::NONE
    };
    let mapped = apply_text_transform("aßb", upper, CaseLanguage::Default);
    assert_eq!(mapped.as_str(), "ASSB");
    // Both S come from the two-byte ß at source offset 1.
    assert_eq!(mapped.source_offset(1), 1);
    assert_eq!(mapped.source_offset(2), 1);
    assert_eq!(mapped.source_offset(3), 3);
    assert_eq!(mapped.source_range(1..3), 1..3);
    assert_eq!(mapped.source_range(0..4), 0..4);

    let capitalize = TextTransform {
        case: CaseTransform::Capitalize,
        ..TextTransform::NONE
    };
    let mapped = apply_text_transform(
        "hello wORLD (don't) 3d ǆungla",
        capitalize,
        CaseLanguage::Default,
    );
    assert_eq!(mapped.as_str(), "Hello WORLD (Don't) 3d ǅungla");

    let wide = TextTransform {
        full_width: true,
        ..TextTransform::NONE
    };
    assert_eq!(
        apply_text_transform("Ab 1!ｶ", wide, CaseLanguage::Default).as_str(),
        "Ａｂ\u{3000}１！カ"
    );
    assert_eq!(full_width('a'), 'ａ');
    let kana = TextTransform {
        full_size_kana: true,
        ..TextTransform::NONE
    };
    assert_eq!(
        apply_text_transform("ァィっ", kana, CaseLanguage::Default).as_str(),
        "アイつ"
    );
}

#[test]
fn collapsing_spaces_across_pieces() {
    assert_eq!(
        collapse(&[("  a  b ", WhiteSpace::Normal), ("  c", WhiteSpace::Normal)]),
        [" a b ", "c"]
    );
    assert_eq!(collapse(&[("a\tb", WhiteSpace::Normal)]), ["a b"]);
    // Spaces around a segment break are removed and the break becomes a space.
    assert_eq!(collapse(&[("a  \n  b", WhiteSpace::Normal)]), ["a b"]);
    // Between two East Asian wide characters the segment break disappears.
    assert_eq!(collapse(&[("日本\n語", WhiteSpace::Normal)]), ["日本語"]);
    // Next to a zero width space too.
    assert_eq!(
        collapse(&[("a\u{200B}\nb", WhiteSpace::Normal)]),
        ["a\u{200B}b"]
    );
    // Hangul keeps the space.
    assert_eq!(collapse(&[("한\n국", WhiteSpace::Normal)]), ["한 국"]);
}

#[test]
fn preserved_and_pre_line() {
    assert_eq!(
        collapse(&[("  a\r\n\tb  ", WhiteSpace::Pre)]),
        ["  a\n\tb  "]
    );
    assert_eq!(
        collapse(&[("  a  \n  b ", WhiteSpace::PreLine)]),
        [" a\nb "]
    );
    assert_eq!(
        collapse(&[("a ", WhiteSpace::Pre), (" b", WhiteSpace::Normal)]),
        ["a ", " b"]
    );
    // An atomic inline (U+FFFC) separates collapsible spaces.
    assert_eq!(
        collapse(&[
            ("a ", WhiteSpace::Normal),
            ("\u{FFFC}", WhiteSpace::Pre),
            (" b", WhiteSpace::Normal)
        ]),
        ["a ", "\u{FFFC}", " b"]
    );
}

#[test]
fn collapse_keeps_source_offsets() {
    let out = collapse_white_space(&[("a   b", WhiteSpaceCollapse::Collapse)]);
    assert_eq!(out[0].as_str(), "a b");
    assert_eq!(out[0].source_offset(2), 4);
}
