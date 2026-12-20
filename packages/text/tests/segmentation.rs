//! Word segmentation behaviour beyond the UAX #29 conformance file.

use bmux_text::dictionary::{Language, segment};
use bmux_text::word::word_segments;

fn split(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for cut in segment(text) {
        out.push(&text[start..cut]);
        start = cut;
    }
    out.push(&text[start..]);
    out
}

#[test]
fn thai_sentence() {
    assert_eq!(
        split("ภาษาไทยง่ายนิดเดียว"),
        ["ภาษา", "ไทย", "ง่าย", "นิด", "เดียว"]
    );
    assert_eq!(split("สวัสดีครับ"), ["สวัสดี", "ครับ"]);
}

#[test]
fn thai_repetition_mark_stays_attached() {
    let parts = split("เด็กๆ");
    assert_eq!(parts.concat(), "เด็กๆ");
    assert!(parts.iter().all(|p| !p.starts_with('ๆ')), "{parts:?}");
}

#[test]
fn lao_khmer_myanmar_segment() {
    for (lang, text) in [
        (Language::Lao, "ພາສາລາວ"),
        (Language::Khmer, "ខ្ញុំស្រលាញ់អ្នក"),
        (Language::Myanmar, "မြန်မာစာ"),
    ] {
        let dictionary = lang.dictionary().unwrap();
        assert!(dictionary.len() > 10_000);
        let parts = split(text);
        assert!(parts.len() >= 2, "{lang:?}: {parts:?}");
        assert_eq!(parts.concat(), text);
    }
}

#[test]
fn unknown_text_is_kept_together() {
    // Letters not forming dictionary words stay one segment instead of one per cluster.
    let parts = split("ฎฎฎฎ");
    assert_eq!(parts, ["ฎฎฎฎ"]);
}

#[test]
fn dictionary_lookup() {
    let thai = Language::Thai.dictionary().unwrap();
    assert!(thai.contains("ภาษา"));
    assert!(!thai.contains("ภาษาx"));
    assert!(!thai.contains(""));
}

#[test]
fn word_segments_mark_words() {
    let text = "Hello, world 42 ภาษาไทย";
    let words: Vec<&str> = word_segments(text)
        .into_iter()
        .filter(|s| s.word_like)
        .map(|s| &text[s.range])
        .collect();
    assert_eq!(words, ["Hello", "world", "42", "ภาษา", "ไทย"]);
}
