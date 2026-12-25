//! Word segmentation behaviour beyond the UAX #29 conformance file.

#[cfg(any(
    feature = "dictionary-thai",
    feature = "dictionary-lao",
    feature = "dictionary-khmer",
    feature = "dictionary-myanmar"
))]
use bmux_text::dictionary::Language;
use bmux_text::dictionary::segment;
#[cfg(feature = "dictionary-thai")]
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

#[cfg(feature = "dictionary-thai")]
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

#[cfg(any(
    feature = "dictionary-lao",
    feature = "dictionary-khmer",
    feature = "dictionary-myanmar"
))]
fn assert_segments(lang: Language, text: &str) {
    let dictionary = lang.dictionary().unwrap();
    assert!(dictionary.len() > 10_000);
    let parts = split(text);
    assert!(parts.len() >= 2, "{lang:?}: {parts:?}");
    assert_eq!(parts.concat(), text);
}

#[cfg(feature = "dictionary-lao")]
#[test]
fn lao_segments() {
    assert_segments(Language::Lao, "ພາສາລາວ");
}

#[cfg(feature = "dictionary-khmer")]
#[test]
fn khmer_segments() {
    assert_segments(Language::Khmer, "ខ្ញុំស្រលាញ់អ្នក");
}

#[cfg(feature = "dictionary-myanmar")]
#[test]
fn myanmar_segments() {
    assert_segments(Language::Myanmar, "မြန်မာစာ");
}

#[test]
fn unknown_text_is_kept_together() {
    // Letters not forming dictionary words stay one segment instead of one per cluster.
    let parts = split("ฎฎฎฎ");
    assert_eq!(parts, ["ฎฎฎฎ"]);
}

#[cfg(feature = "dictionary-thai")]
#[test]
fn dictionary_lookup() {
    let thai = Language::Thai.dictionary().unwrap();
    assert!(thai.contains("ภาษา"));
    assert!(!thai.contains("ภาษาx"));
    assert!(!thai.contains(""));
}

#[cfg(feature = "dictionary-thai")]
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
