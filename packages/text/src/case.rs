//! Full Unicode case mapping (including `SpecialCasing.txt`) and CSS `text-transform`.

use crate::mapped::MappedText;
use crate::props::{char_flags, general_category};
use crate::tables::{FULL_WIDTH, SIMPLE_CASE, SPECIAL_CASE, SPECIAL_TEXT};
use crate::word::word_boundaries;

/// Languages with tailored case mappings in `SpecialCasing.txt`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CaseLanguage {
    /// No language-specific rules.
    #[default]
    Default,
    /// Turkish and Azerbaijani: dotted and dotless i.
    Turkic,
    /// Lithuanian: retained dot above i.
    Lithuanian,
}

impl CaseLanguage {
    /// The case-mapping tailoring for a BCP 47 language tag.
    #[must_use]
    pub fn from_tag(tag: &str) -> Self {
        let primary = tag.split(['-', '_']).next().unwrap_or("");
        if primary.eq_ignore_ascii_case("tr") || primary.eq_ignore_ascii_case("az") {
            Self::Turkic
        } else if primary.eq_ignore_ascii_case("lt") {
            Self::Lithuanian
        } else {
            Self::Default
        }
    }
}

fn simple(ch: char) -> Option<(char, char, char)> {
    let i = SIMPLE_CASE.binary_search_by_key(&ch, |e| e.0).ok()?;
    let (_, upper, lower, title) = SIMPLE_CASE[i];
    Some((upper, lower, title))
}

fn special(ch: char) -> Option<(&'static str, &'static str, &'static str)> {
    let i = SPECIAL_CASE.binary_search_by_key(&ch, |e| e.0).ok()?;
    let start = if i == 0 {
        0
    } else {
        usize::from(SPECIAL_CASE[i - 1].3)
    };
    let (_, lower, title, upper) = SPECIAL_CASE[i];
    let (lower, title, upper) = (usize::from(lower), usize::from(title), usize::from(upper));
    Some((
        &SPECIAL_TEXT[start..lower],
        &SPECIAL_TEXT[lower..title],
        &SPECIAL_TEXT[title..upper],
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Lower,
    Upper,
    Title,
}

/// `Final_Sigma`: preceded by a cased letter and not followed by one (skipping case-ignorables).
fn is_final_sigma(chars: &[char], i: usize) -> bool {
    let before = chars[..i]
        .iter()
        .rev()
        .find(|&&c| !char_flags(c).case_ignorable())
        .is_some_and(|&c| char_flags(c).cased());
    let after = chars[i + 1..]
        .iter()
        .find(|&&c| !char_flags(c).case_ignorable())
        .is_some_and(|&c| char_flags(c).cased());
    before && !after
}

/// `More_Above`: followed by a combining class 230 mark before any starter.
fn more_above(chars: &[char], i: usize) -> bool {
    for &c in &chars[i + 1..] {
        let flags = char_flags(c);
        if !flags.combining() {
            return false;
        }
        if flags.combining_above() {
            return true;
        }
    }
    false
}

/// `Before_Dot`: followed by U+0307 with no intervening starter or class 230 mark.
fn before_dot(chars: &[char], i: usize) -> bool {
    for &c in &chars[i + 1..] {
        if c == '\u{0307}' {
            return true;
        }
        let flags = char_flags(c);
        if !flags.combining() || flags.combining_above() {
            return false;
        }
    }
    false
}

/// `After_I` / `After_Soft_Dotted`: the nearest preceding starter or class 230 mark matches.
fn after(chars: &[char], i: usize, matches: impl Fn(char) -> bool) -> bool {
    for &c in chars[..i].iter().rev() {
        let flags = char_flags(c);
        if !flags.combining() || flags.combining_above() {
            return matches(c);
        }
    }
    false
}

fn map_char(chars: &[char], i: usize, mode: Mode, lang: CaseLanguage, out: &mut String) {
    let ch = chars[i];
    // Conditional mappings from SpecialCasing.txt.
    match (lang, mode, ch) {
        (_, Mode::Lower, '\u{03A3}') => {
            out.push(if is_final_sigma(chars, i) {
                '\u{03C2}'
            } else {
                '\u{03C3}'
            });
            return;
        }
        (CaseLanguage::Turkic, Mode::Lower, '\u{0130}') => {
            out.push('i');
            return;
        }
        (CaseLanguage::Turkic, Mode::Lower, '\u{0307}') if after(chars, i, |c| c == 'I') => return,
        (CaseLanguage::Turkic, Mode::Lower, 'I') if !before_dot(chars, i) => {
            out.push('\u{0131}');
            return;
        }
        (CaseLanguage::Turkic, Mode::Upper | Mode::Title, 'i') => {
            out.push('\u{0130}');
            return;
        }
        (CaseLanguage::Lithuanian, Mode::Upper | Mode::Title, '\u{0307}')
            if after(chars, i, |c| char_flags(c).soft_dotted()) =>
        {
            return;
        }
        (CaseLanguage::Lithuanian, Mode::Lower, 'I' | 'J' | '\u{012E}') if more_above(chars, i) => {
            out.push(match ch {
                'I' => 'i',
                'J' => 'j',
                _ => '\u{012F}',
            });
            out.push('\u{0307}');
            return;
        }
        (CaseLanguage::Lithuanian, Mode::Lower, '\u{00CC}') => {
            out.push_str("i\u{0307}\u{0300}");
            return;
        }
        (CaseLanguage::Lithuanian, Mode::Lower, '\u{00CD}') => {
            out.push_str("i\u{0307}\u{0301}");
            return;
        }
        (CaseLanguage::Lithuanian, Mode::Lower, '\u{0128}') => {
            out.push_str("i\u{0307}\u{0303}");
            return;
        }
        _ => {}
    }
    if let Some((lower, title, upper)) = special(ch) {
        out.push_str(match mode {
            Mode::Lower => lower,
            Mode::Upper => upper,
            Mode::Title => title,
        });
        return;
    }
    out.push(simple(ch).map_or(ch, |(upper, lower, title)| match mode {
        Mode::Lower => lower,
        Mode::Upper => upper,
        Mode::Title => title,
    }));
}

fn map_string(text: &str, mode: Mode, lang: CaseLanguage) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for i in 0..chars.len() {
        map_char(&chars, i, mode, lang, &mut out);
    }
    out
}

/// Full uppercase mapping of `text`.
#[must_use]
pub fn to_uppercase(text: &str, lang: CaseLanguage) -> String {
    map_string(text, Mode::Upper, lang)
}

/// Full lowercase mapping of `text`, including `Final_Sigma`.
#[must_use]
pub fn to_lowercase(text: &str, lang: CaseLanguage) -> String {
    map_string(text, Mode::Lower, lang)
}

/// Full titlecase mapping of one character.
#[must_use]
pub fn to_titlecase_char(ch: char, lang: CaseLanguage) -> String {
    let mut out = String::new();
    map_char(&[ch], 0, Mode::Title, lang, &mut out);
    out
}

/// The case component of CSS `text-transform`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CaseTransform {
    /// `none`.
    #[default]
    None,
    /// `uppercase`.
    Uppercase,
    /// `lowercase`.
    Lowercase,
    /// `capitalize`: titlecase the first letter of each word.
    Capitalize,
}

/// CSS `text-transform` (CSS Text 3 §2.1, plus `full-size-kana` from CSS Text 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct TextTransform {
    /// The case transformation.
    pub case: CaseTransform,
    /// `full-width`.
    pub full_width: bool,
    /// `full-size-kana`.
    pub full_size_kana: bool,
}

impl TextTransform {
    /// `text-transform: none`.
    pub const NONE: Self = Self {
        case: CaseTransform::None,
        full_width: false,
        full_size_kana: false,
    };

    /// Whether this transform changes nothing.
    #[must_use]
    pub fn is_none(&self) -> bool {
        *self == Self::NONE
    }
}

/// The full-width form of `ch` (`text-transform: full-width`), or `ch` itself.
#[must_use]
pub fn full_width(ch: char) -> char {
    FULL_WIDTH
        .binary_search_by_key(&ch, |e| e.0)
        .map_or(ch, |i| FULL_WIDTH[i].1)
}

/// The full-size form of a small kana (`text-transform: full-size-kana`), or `ch` itself.
#[must_use]
pub const fn full_size_kana(ch: char) -> char {
    match ch {
        'ぁ' => 'あ',
        'ぃ' => 'い',
        'ぅ' => 'う',
        'ぇ' => 'え',
        'ぉ' => 'お',
        'ゕ' => 'か',
        'ゖ' => 'け',
        'っ' => 'つ',
        'ゃ' => 'や',
        'ゅ' => 'ゆ',
        'ょ' => 'よ',
        'ゎ' => 'わ',
        'ァ' => 'ア',
        'ィ' => 'イ',
        'ゥ' => 'ウ',
        'ェ' => 'エ',
        'ォ' => 'オ',
        'ヵ' => 'カ',
        'ㇰ' => 'ク',
        'ヶ' => 'ケ',
        'ㇱ' => 'シ',
        'ㇲ' => 'ス',
        'ッ' => 'ツ',
        'ㇳ' => 'ト',
        'ㇴ' => 'ヌ',
        'ㇵ' => 'ハ',
        'ㇶ' => 'ヒ',
        'ㇷ' => 'フ',
        'ㇸ' => 'ヘ',
        'ㇹ' => 'ホ',
        'ㇺ' => 'ム',
        'ャ' => 'ヤ',
        'ュ' => 'ユ',
        'ョ' => 'ヨ',
        'ㇻ' => 'ラ',
        'ㇼ' => 'リ',
        'ㇽ' => 'ル',
        'ㇾ' => 'レ',
        'ㇿ' => 'ロ',
        'ヮ' => 'ワ',
        'ｧ' => 'ｱ',
        'ｨ' => 'ｲ',
        'ｩ' => 'ｳ',
        'ｪ' => 'ｴ',
        'ｫ' => 'ｵ',
        'ｯ' => 'ﾂ',
        'ｬ' => 'ﾔ',
        'ｭ' => 'ﾕ',
        'ｮ' => 'ﾖ',
        '\u{1B132}' => 'こ',
        '\u{1B150}' => 'ゐ',
        '\u{1B151}' => 'ゑ',
        '\u{1B152}' => 'を',
        '\u{1B155}' => 'コ',
        '\u{1B164}' => 'ヰ',
        '\u{1B165}' => 'ヱ',
        '\u{1B166}' => 'ヲ',
        '\u{1B167}' => 'ン',
        _ => ch,
    }
}

/// Apply CSS `text-transform` to `text`, keeping a map back to source offsets.
#[must_use]
pub fn apply_text_transform(
    text: &str,
    transform: TextTransform,
    lang: CaseLanguage,
) -> MappedText {
    if transform.is_none() {
        return MappedText::identity(text);
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let plain: Vec<char> = chars.iter().map(|&(_, c)| c).collect();
    let title_at: Vec<bool> = if transform.case == CaseTransform::Capitalize {
        capitalize_positions(text, &chars)
    } else {
        Vec::new()
    };
    let mut out = MappedText::with_source_len(text.len());
    let mut piece = String::new();
    for (k, &(offset, ch)) in chars.iter().enumerate() {
        piece.clear();
        match transform.case {
            CaseTransform::None => piece.push(ch),
            CaseTransform::Uppercase => map_char(&plain, k, Mode::Upper, lang, &mut piece),
            CaseTransform::Lowercase => map_char(&plain, k, Mode::Lower, lang, &mut piece),
            CaseTransform::Capitalize => {
                if title_at[k] {
                    map_char(&plain, k, Mode::Title, lang, &mut piece);
                } else {
                    piece.push(ch);
                }
            }
        }
        for c in piece.chars() {
            let mut c = c;
            if transform.full_width {
                c = full_width(c);
            }
            if transform.full_size_kana {
                c = full_size_kana(c);
            }
            out.push(c, offset);
        }
    }
    out
}

/// Characters that start a word for `capitalize`: the first letter or number of each UAX #29
/// word.
fn capitalize_positions(text: &str, chars: &[(usize, char)]) -> Vec<bool> {
    let boundaries = word_boundaries(text);
    let mut out = vec![false; chars.len()];
    let mut b = 0;
    let mut pending = false;
    for (k, &(offset, ch)) in chars.iter().enumerate() {
        while b < boundaries.len() && boundaries[b] <= offset {
            if boundaries[b] == offset {
                pending = true;
            }
            b += 1;
        }
        let gc = general_category(ch);
        if pending && (gc.is_letter() || gc.is_number()) {
            out[k] = gc.is_letter();
            pending = false;
        }
    }
    out
}
