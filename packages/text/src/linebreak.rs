//! Line breaking: the Unicode Line Breaking Algorithm (UAX #14, Unicode 18.0.0) with the
//! tailorings CSS Text 3 defines for `line-break`, `word-break`, `overflow-wrap` and `hyphens`.

use bmux_unicode_segmentation::grapheme_indices;

use crate::props::{
    GeneralCategory, LineBreak, emoji_properties, general_category, is_east_asian, line_break,
};
use crate::word::complex_runs;

/// CSS `line-break`: the strictness of breaking rules for CJK punctuation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LineBreakStrictness {
    /// `auto`: the same as `normal`.
    #[default]
    Auto,
    /// `loose`: allows breaks before iteration marks, inseparables, centred punctuation and
    /// some prefixes and postfixes in CJK text.
    Loose,
    /// `normal`: allows breaks before small kana (`CJ`) and, in CJK text, some hyphens.
    Normal,
    /// `strict`: `CJ` characters are non-starters (the UAX #14 default).
    Strict,
    /// `anywhere`: a soft wrap opportunity around every grapheme cluster.
    Anywhere,
}

/// CSS `word-break`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WordBreakMode {
    /// `normal`.
    #[default]
    Normal,
    /// `break-all`: letters and numbers break like ideographs.
    BreakAll,
    /// `keep-all`: no implicit breaks between letters, numbers and ideographs.
    KeepAll,
    /// `break-word` (legacy): `normal` plus `overflow-wrap: anywhere`.
    BreakWord,
}

/// CSS `overflow-wrap` (`word-wrap`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum OverflowWrap {
    /// `normal`.
    #[default]
    Normal,
    /// `anywhere`: unbreakable runs may break anywhere if they overflow; this also lowers the
    /// min-content size.
    Anywhere,
    /// `break-word`: like `anywhere`, but not considered for min-content sizes.
    BreakWord,
}

/// CSS `hyphens`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Hyphens {
    /// `none`: soft hyphens are not break opportunities.
    None,
    /// `manual`: break after soft hyphens (U+00AD), showing a hyphen.
    #[default]
    Manual,
    /// `auto`: as `manual` (no automatic hyphenation dictionary is built in).
    Auto,
}

/// How complex-context (`lb=SA`) text such as Thai is broken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ComplexContext {
    /// Use the built-in dictionaries.
    #[default]
    Dictionary,
    /// Plain UAX #14 (LB1 resolves `SA` to `AL` or `CM`), as the conformance tests expect.
    Uax14,
}

/// Options for [`line_breaks`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct LineBreakOptions {
    /// CSS `line-break`.
    pub strictness: LineBreakStrictness,
    /// CSS `word-break`.
    pub word_break: WordBreakMode,
    /// CSS `hyphens`.
    pub hyphens: Hyphens,
    /// Whether the content language is Chinese or Japanese, enabling the CJK-only parts of
    /// the `line-break` tailorings.
    pub cjk: bool,
    /// Treatment of complex-context scripts.
    pub complex: ComplexContext,
}

impl LineBreakOptions {
    /// Plain UAX #14 with no tailoring.
    pub const UAX14: Self = Self {
        strictness: LineBreakStrictness::Strict,
        word_break: WordBreakMode::Normal,
        hyphens: Hyphens::Manual,
        cjk: false,
        complex: ComplexContext::Uax14,
    };
}

/// A break opportunity after the character ending at `offset`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BreakOpportunity {
    /// Byte offset of the break (the start of the next line).
    pub offset: usize,
    /// A forced break (after a hard line break, and at the end of the text).
    pub mandatory: bool,
    /// Breaking here shows a hyphen (after a soft hyphen).
    pub hyphen: bool,
}

/// Number context for LB25: `NU (SY | IS)*`, optionally followed by `CL` or `CP`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Num {
    None,
    Open,
    Closed,
}

/// One unit for the pair rules: a base character with its absorbed combining marks (LB9).
#[derive(Clone, Copy)]
struct Item {
    class: LineBreak,
    ch: char,
}

fn resolve_class(ch: char, options: LineBreakOptions) -> LineBreak {
    let class = line_break(ch);
    let class = match class {
        LineBreak::AI | LineBreak::SG | LineBreak::XX => LineBreak::AL,
        LineBreak::SA => {
            if matches!(
                general_category(ch),
                GeneralCategory::Mn | GeneralCategory::Mc
            ) {
                LineBreak::CM
            } else {
                LineBreak::AL
            }
        }
        LineBreak::CJ => match options.strictness {
            LineBreakStrictness::Strict => LineBreak::NS,
            _ => LineBreak::ID,
        },
        other => other,
    };
    let loose = options.strictness == LineBreakStrictness::Loose;
    let normal_or_loose = loose
        || matches!(
            options.strictness,
            LineBreakStrictness::Normal | LineBreakStrictness::Auto
        );
    if options.cjk
        && normal_or_loose
        && matches!(ch, '\u{2010}' | '\u{2013}' | '\u{301C}' | '\u{30A0}')
    {
        return LineBreak::ID;
    }
    if options.cjk && loose {
        let tailored = matches!(
            ch,
            '\u{3005}'
                | '\u{303B}'
                | '\u{309D}'
                | '\u{309E}'
                | '\u{30FD}'
                | '\u{30FE}'
                | '\u{30FB}'
                | '\u{FF1A}'
                | '\u{FF1B}'
                | '\u{FF65}'
                | '\u{203C}'
                | '\u{2047}'
                ..='\u{2049}'
                    | '\u{FF01}'
                    | '\u{FF1F}'
                    | '\u{00B0}'
                    | '\u{2030}'
                    | '\u{2032}'
                    | '\u{2033}'
                    | '\u{2103}'
                    | '\u{FF05}'
                    | '\u{FFE0}'
                    | '\u{0024}'
                    | '\u{00A3}'
                    | '\u{00A5}'
                    | '\u{20AC}'
                    | '\u{2116}'
                    | '\u{FE69}'
                    | '\u{FF04}'
                    | '\u{FFE1}'
                    | '\u{FFE5}'
        );
        if tailored || class == LineBreak::IN {
            return LineBreak::ID;
        }
    }
    if options.word_break == WordBreakMode::BreakAll
        && matches!(class, LineBreak::AL | LineBreak::HL | LineBreak::NU)
    {
        return LineBreak::ID;
    }
    class
}

const fn is_hard(class: LineBreak) -> bool {
    matches!(
        class,
        LineBreak::BK | LineBreak::CR | LineBreak::LF | LineBreak::NL
    )
}

const fn is_ahl(class: LineBreak) -> bool {
    matches!(class, LineBreak::AL | LineBreak::HL)
}

const fn is_aksara(item: Item) -> bool {
    matches!(item.class, LineBreak::AK | LineBreak::AS) || item.ch == '\u{25CC}'
}

fn is_aksara_base(item: Item) -> bool {
    item.class == LineBreak::AK || item.ch == '\u{25CC}'
}

/// The break opportunities of `text` (UAX #14 plus CSS tailorings), in order. The end of the
/// text is always reported as a mandatory break; offset `0` is never reported.
#[must_use]
pub fn line_breaks(text: &str, options: &LineBreakOptions) -> Vec<BreakOpportunity> {
    plain_line_breaks(text, *options).unwrap_or_else(|| all_line_breaks(text, *options))
}

/// A character of most English text, by what the rules say of it there.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Plain {
    Space,
    Letter,
    Digit,
    /// `IS`: no break before it, even after spaces.
    Infix,
    Quote,
    Hyphen,
    Other,
}

/// What the characters up to U+007F are.
const PLAIN: [Plain; 128] = {
    let mut of = [Plain::Other; 128];
    let mut at = 0_u8;
    while at < 128 {
        of[at as usize] = match at {
            b' ' => Plain::Space,
            b'0'..=b'9' => Plain::Digit,
            b'a'..=b'z' | b'A'..=b'Z' => Plain::Letter,
            b',' | b'.' | b':' | b';' => Plain::Infix,
            b'"' | b'\'' => Plain::Quote,
            b'-' => Plain::Hyphen,
            _ => Plain::Other,
        };
        at += 1;
    }
    of
};

/// The same as [`all_line_breaks`] for text of letters, digits, spaces and the most common
/// punctuation of ASCII, which is most text there is; `None` for other text, and for options that
/// break other than at words.
fn plain_line_breaks(text: &str, options: LineBreakOptions) -> Option<Vec<BreakOpportunity>> {
    let is_plain = |b: &u8| {
        PLAIN
            .get(usize::from(*b))
            .is_some_and(|&p| p != Plain::Other)
    };
    if options.strictness == LineBreakStrictness::Anywhere
        || !matches!(
            options.word_break,
            WordBreakMode::Normal | WordBreakMode::BreakWord
        )
        || !text.bytes().all(|b| is_plain(&b))
    {
        return None;
    }
    let bytes = text.as_bytes();
    let class = |at: usize| (bytes.get(at)).map_or(Plain::Other, |&b| PLAIN[usize::from(b)]);
    let mut out = Vec::with_capacity(bytes.len() / 5 + 1);
    for at in 1..bytes.len() {
        let allowed = match (class(at - 1), class(at)) {
            // LB7.
            (_, Plain::Space) => false,
            // LB15c, LB15d.
            (Plain::Space, Plain::Infix) => class(at + 1) == Plain::Digit,
            // LB18.
            (Plain::Space, _) => true,
            // LB20a, LB31.
            (Plain::Hyphen, Plain::Letter) => at > 1 && class(at - 2) != Plain::Space,
            // LB15d, LB19, LB21, LB23, LB25, LB28, LB29.
            _ => false,
        };
        if allowed {
            out.push(BreakOpportunity {
                offset: at,
                mandatory: false,
                hyphen: false,
            });
        }
    }
    if !bytes.is_empty() {
        out.push(BreakOpportunity {
            offset: bytes.len(),
            mandatory: true,
            hyphen: false,
        });
    }
    Some(out)
}

#[allow(clippy::too_many_lines)] // The rules are applied in spec order in one pass.
fn all_line_breaks(text: &str, options: LineBreakOptions) -> Vec<BreakOpportunity> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let n = chars.len();
    let mut out = Vec::with_capacity(n / 4 + 1);
    if n == 0 {
        return out;
    }
    let raw: Vec<LineBreak> = chars
        .iter()
        .map(|&(_, c)| resolve_class(c, options))
        .collect();

    // LB9/LB10: group combining marks with their base.
    let mut items: Vec<Item> = Vec::with_capacity(n);
    let mut item_of = vec![0usize; n];
    let mut absorbed = vec![false; n];
    for i in 0..n {
        let class = raw[i];
        let combining = matches!(class, LineBreak::CM | LineBreak::ZWJ);
        if combining
            && i > 0
            && !matches!(
                items[item_of[i - 1]].class,
                LineBreak::BK
                    | LineBreak::CR
                    | LineBreak::LF
                    | LineBreak::NL
                    | LineBreak::SP
                    | LineBreak::ZW
            )
        {
            absorbed[i] = true;
            item_of[i] = item_of[i - 1];
            continue;
        }
        item_of[i] = items.len();
        items.push(Item {
            class: if combining { LineBreak::AL } else { class },
            ch: if combining { 'A' } else { chars[i].1 },
        });
    }
    // Last non-space item at or before each item.
    let mut last_non_sp = vec![usize::MAX; items.len()];
    let mut seen = usize::MAX;
    for (k, item) in items.iter().enumerate() {
        if item.class != LineBreak::SP {
            seen = k;
        }
        last_non_sp[k] = seen;
    }
    // Number context (LB25).
    let mut num_state = vec![Num::None; items.len()];
    let mut state = Num::None;
    for (k, item) in items.iter().enumerate() {
        state = match (item.class, state) {
            (LineBreak::NU, _) | (LineBreak::SY | LineBreak::IS, Num::Open) => Num::Open,
            (LineBreak::CL | LineBreak::CP, Num::Open) => Num::Closed,
            _ => Num::None,
        };
        num_state[k] = state;
    }
    // Regional indicator run lengths ending at each item.
    let mut ri_run = vec![0usize; items.len()];
    for k in 0..items.len() {
        if items[k].class == LineBreak::RI {
            ri_run[k] = if k > 0 { ri_run[k - 1] + 1 } else { 1 };
        }
    }

    let class_at = |k: usize| items.get(k).map(|item| item.class);
    let gc_at = |k: usize| general_category(items[k].ch);

    for i in 1..n {
        let a_raw = raw[i - 1];
        let b_raw = raw[i];
        let kb = item_of[i];
        let ka = item_of[i - 1];
        let (a, b) = (items[ka].class, items[kb].class);
        let before = |k: usize| k.checked_sub(1).and_then(class_at);
        let decision: Option<bool> = 'rules: {
            // LB4, LB5.
            if a_raw == LineBreak::BK {
                break 'rules Some(true);
            }
            if a_raw == LineBreak::CR && b_raw == LineBreak::LF {
                break 'rules Some(false);
            }
            if matches!(a_raw, LineBreak::CR | LineBreak::LF | LineBreak::NL) {
                break 'rules Some(true);
            }
            // LB6, LB7.
            if is_hard(b_raw) || matches!(b_raw, LineBreak::SP | LineBreak::ZW) {
                break 'rules Some(false);
            }
            // LB8.
            let q = last_non_sp[ka];
            if q != usize::MAX && items[q].class == LineBreak::ZW {
                break 'rules Some(true);
            }
            // LB8a.
            if a_raw == LineBreak::ZWJ {
                break 'rules Some(false);
            }
            // LB9.
            if absorbed[i] {
                break 'rules Some(false);
            }
            // LB11, LB12, LB12a (Unicode 18: BA no longer allows a break before GL).
            if a == LineBreak::WJ || b == LineBreak::WJ || a == LineBreak::GL {
                break 'rules Some(false);
            }
            if b == LineBreak::GL && !matches!(a, LineBreak::SP | LineBreak::HY | LineBreak::HH) {
                break 'rules Some(false);
            }
            // LB13.
            if matches!(
                b,
                LineBreak::CL | LineBreak::CP | LineBreak::EX | LineBreak::SY
            ) {
                break 'rules Some(false);
            }
            let q_class = (q != usize::MAX).then(|| items[q].class);
            // LB14.
            if q_class == Some(LineBreak::OP) {
                break 'rules Some(false);
            }
            // LB15a.
            if q_class == Some(LineBreak::QU)
                && gc_at(q) == GeneralCategory::Pi
                && before(q).is_none_or(|c| {
                    matches!(
                        c,
                        LineBreak::BK
                            | LineBreak::CR
                            | LineBreak::LF
                            | LineBreak::NL
                            | LineBreak::OP
                            | LineBreak::QU
                            | LineBreak::GL
                            | LineBreak::SP
                            | LineBreak::ZW
                    )
                })
            {
                break 'rules Some(false);
            }
            // LB15b.
            if b == LineBreak::QU
                && gc_at(kb) == GeneralCategory::Pf
                && class_at(kb + 1).is_none_or(|c| {
                    matches!(
                        c,
                        LineBreak::SP
                            | LineBreak::GL
                            | LineBreak::WJ
                            | LineBreak::CL
                            | LineBreak::QU
                            | LineBreak::CP
                            | LineBreak::EX
                            | LineBreak::IS
                            | LineBreak::SY
                            | LineBreak::BK
                            | LineBreak::CR
                            | LineBreak::LF
                            | LineBreak::NL
                            | LineBreak::ZW
                    )
                })
            {
                break 'rules Some(false);
            }
            // LB15c, LB15d.
            if a == LineBreak::SP && b == LineBreak::IS && class_at(kb + 1) == Some(LineBreak::NU) {
                break 'rules Some(true);
            }
            if b == LineBreak::IS {
                break 'rules Some(false);
            }
            // LB16.
            if matches!(q_class, Some(LineBreak::CL | LineBreak::CP)) && b == LineBreak::NS {
                break 'rules Some(false);
            }
            // LB17.
            if q_class == Some(LineBreak::B2) && b == LineBreak::B2 {
                break 'rules Some(false);
            }
            // LB18.
            if a == LineBreak::SP {
                break 'rules Some(true);
            }
            // LB19.
            if b == LineBreak::QU && gc_at(kb) != GeneralCategory::Pi {
                break 'rules Some(false);
            }
            if a == LineBreak::QU && gc_at(ka) != GeneralCategory::Pf {
                break 'rules Some(false);
            }
            // LB19a.
            let east_asian = |k: usize| items.get(k).is_some_and(|item| is_east_asian(item.ch));
            if b == LineBreak::QU
                && (!east_asian(ka) || kb + 1 >= items.len() || !east_asian(kb + 1))
            {
                break 'rules Some(false);
            }
            if a == LineBreak::QU && (!east_asian(kb) || ka == 0 || !east_asian(ka - 1)) {
                break 'rules Some(false);
            }
            // LB20.
            if a == LineBreak::CB || b == LineBreak::CB {
                break 'rules Some(true);
            }
            // LB20a.
            if matches!(a, LineBreak::HY | LineBreak::HH)
                && is_ahl(b)
                && before(ka).is_none_or(|c| {
                    matches!(
                        c,
                        LineBreak::BK
                            | LineBreak::CR
                            | LineBreak::LF
                            | LineBreak::NL
                            | LineBreak::SP
                            | LineBreak::ZW
                            | LineBreak::CB
                            | LineBreak::GL
                    )
                })
            {
                break 'rules Some(false);
            }
            // LB21.
            if matches!(
                b,
                LineBreak::BA | LineBreak::HH | LineBreak::HY | LineBreak::NS
            ) || a == LineBreak::BB
            {
                break 'rules Some(false);
            }
            // LB21a.
            if matches!(a, LineBreak::HY | LineBreak::HH)
                && before(ka) == Some(LineBreak::HL)
                && b != LineBreak::HL
            {
                break 'rules Some(false);
            }
            // LB21b, LB22.
            if (a == LineBreak::SY && b == LineBreak::HL) || b == LineBreak::IN {
                break 'rules Some(false);
            }
            // LB23, LB23a, LB24.
            let id_like = |c: LineBreak| matches!(c, LineBreak::ID | LineBreak::EB | LineBreak::EM);
            if (is_ahl(a) && b == LineBreak::NU)
                || (a == LineBreak::NU && is_ahl(b))
                || (a == LineBreak::PR && id_like(b))
                || (id_like(a) && b == LineBreak::PO)
                || (matches!(a, LineBreak::PR | LineBreak::PO) && is_ahl(b))
                || (is_ahl(a) && matches!(b, LineBreak::PR | LineBreak::PO))
            {
                break 'rules Some(false);
            }
            // LB25.
            let op_nu = b == LineBreak::OP
                && (class_at(kb + 1) == Some(LineBreak::NU)
                    || (class_at(kb + 1) == Some(LineBreak::IS)
                        && class_at(kb + 2) == Some(LineBreak::NU)));
            if (num_state[ka] != Num::None && matches!(b, LineBreak::PO | LineBreak::PR))
                || (matches!(a, LineBreak::PO | LineBreak::PR) && (op_nu || b == LineBreak::NU))
                || (matches!(a, LineBreak::HY | LineBreak::IS) && b == LineBreak::NU)
                || (num_state[ka] == Num::Open && b == LineBreak::NU)
            {
                break 'rules Some(false);
            }
            // LB26, LB27.
            let korean = |c: LineBreak| {
                matches!(
                    c,
                    LineBreak::JL | LineBreak::JV | LineBreak::JT | LineBreak::H2 | LineBreak::H3
                )
            };
            if (a == LineBreak::JL
                && matches!(
                    b,
                    LineBreak::JL | LineBreak::JV | LineBreak::H2 | LineBreak::H3
                ))
                || (matches!(a, LineBreak::JV | LineBreak::H2)
                    && matches!(b, LineBreak::JV | LineBreak::JT))
                || (matches!(a, LineBreak::JT | LineBreak::H3) && b == LineBreak::JT)
                || (korean(a) && b == LineBreak::PO)
                || (a == LineBreak::PR && korean(b))
            {
                break 'rules Some(false);
            }
            // LB28.
            if is_ahl(a) && is_ahl(b) {
                break 'rules Some(false);
            }
            // LB28a.
            let (ia, ib) = (items[ka], items[kb]);
            if (a == LineBreak::AP && is_aksara(ib))
                || (is_aksara(ia) && matches!(b, LineBreak::VF | LineBreak::VI))
                || (a == LineBreak::VI && ka > 0 && is_aksara(items[ka - 1]) && is_aksara_base(ib))
                || (is_aksara(ia) && is_aksara(ib) && class_at(kb + 1) == Some(LineBreak::VF))
            {
                break 'rules Some(false);
            }
            // LB29.
            if a == LineBreak::IS && is_ahl(b) {
                break 'rules Some(false);
            }
            // LB30.
            if (matches!(a, LineBreak::AL | LineBreak::HL | LineBreak::NU)
                && b == LineBreak::OP
                && !is_east_asian(ib.ch))
                || (a == LineBreak::CP
                    && !is_east_asian(ia.ch)
                    && matches!(b, LineBreak::AL | LineBreak::HL | LineBreak::NU))
            {
                break 'rules Some(false);
            }
            // LB30a.
            if a == LineBreak::RI && b == LineBreak::RI && ri_run[ka] % 2 == 1 {
                break 'rules Some(false);
            }
            // LB30b.
            if b == LineBreak::EM
                && (a == LineBreak::EB
                    || (emoji_properties(ia.ch).extended_pictographic()
                        && general_category(ia.ch) == GeneralCategory::Cn))
            {
                break 'rules Some(false);
            }
            None
        };
        let allowed = decision.unwrap_or(true);
        if allowed {
            let mandatory = matches!(
                a_raw,
                LineBreak::BK | LineBreak::CR | LineBreak::LF | LineBreak::NL
            );
            out.push(BreakOpportunity {
                offset: chars[i].0,
                mandatory,
                hyphen: chars[i - 1].1 == '\u{00AD}',
            });
        }
    }
    out.push(BreakOpportunity {
        offset: text.len(),
        mandatory: true,
        hyphen: false,
    });
    tailor(text, &chars, &items, &item_of, options, &mut out);
    out
}

/// CSS tailorings applied after the pair rules.
fn tailor(
    text: &str,
    chars: &[(usize, char)],
    items: &[Item],
    item_of: &[usize],
    options: LineBreakOptions,
    out: &mut Vec<BreakOpportunity>,
) {
    if options.hyphens == Hyphens::None {
        out.retain(|b| !b.hyphen || b.mandatory);
    }
    if options.word_break == WordBreakMode::KeepAll {
        let keeps = |c: LineBreak| {
            matches!(
                c,
                LineBreak::NU
                    | LineBreak::AL
                    | LineBreak::AI
                    | LineBreak::ID
                    | LineBreak::HL
                    | LineBreak::H2
                    | LineBreak::H3
                    | LineBreak::JL
                    | LineBreak::JV
                    | LineBreak::JT
            )
        };
        let index_of = |offset: usize| chars.binary_search_by_key(&offset, |c| c.0).ok();
        out.retain(|b| {
            if b.mandatory {
                return true;
            }
            let Some(i) = index_of(b.offset) else {
                return true;
            };
            i == 0 || !(keeps(items[item_of[i - 1]].class) && keeps(items[item_of[i]].class))
        });
    }
    if options.complex == ComplexContext::Dictionary
        && options.word_break != WordBreakMode::BreakAll
    {
        let mut extra = Vec::new();
        for run in complex_runs(text) {
            for cut in crate::dictionary::segment(&text[run.clone()]) {
                extra.push(run.start + cut);
            }
        }
        merge_allowed(out, &extra);
    }
    if options.strictness == LineBreakStrictness::Anywhere {
        let all: Vec<usize> = grapheme_indices(text)
            .map(|(i, _)| i)
            .filter(|&i| i > 0)
            .collect();
        merge_allowed(out, &all);
    }
}

fn merge_allowed(out: &mut Vec<BreakOpportunity>, extra: &[usize]) {
    if extra.is_empty() {
        return;
    }
    for &offset in extra {
        if let Err(at) = out.binary_search_by_key(&offset, |b| b.offset) {
            out.insert(
                at,
                BreakOpportunity {
                    offset,
                    mandatory: false,
                    hyphen: false,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plain text breaks where the rules for all text say.
    #[test]
    fn plain_text_breaks_as_all_text_does() {
        let plain: Vec<char> = (0..128_u8)
            .filter(|&b| PLAIN[usize::from(b)] != Plain::Other)
            .map(char::from)
            .collect();
        // Every four characters of each kind, alone and in a text.
        let kinds = ["a", "7", " ", ".", "'", "-"];
        let mut texts = vec![String::new()];
        for _ in 0..4 {
            let longer = texts
                .iter()
                .flat_map(|text| kinds.iter().map(move |kind| format!("{text}{kind}")));
            texts = longer.collect();
            for text in &texts {
                let want = all_line_breaks(text, LineBreakOptions::default());
                let plain = plain_line_breaks(text, LineBreakOptions::default());
                assert_eq!(plain.as_ref(), Some(&want), "{text:?}");
            }
        }
        // All characters, in long texts, for the options that can matter.
        let mut random = 5_u32;
        for round in 0..2_000 {
            let mut text = String::new();
            for _ in 0..40 {
                random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                text.push(plain[(random >> 16) as usize % plain.len()]);
            }
            let options = LineBreakOptions {
                strictness: [
                    LineBreakStrictness::Auto,
                    LineBreakStrictness::Loose,
                    LineBreakStrictness::Strict,
                ][round % 3],
                word_break: [WordBreakMode::Normal, WordBreakMode::BreakWord][round % 2],
                hyphens: [Hyphens::None, Hyphens::Manual][round / 2 % 2],
                cjk: round % 5 == 0,
                complex: ComplexContext::default(),
            };
            let want = all_line_breaks(&text, options);
            assert_eq!(plain_line_breaks(&text, options), Some(want), "{text:?}");
        }
        let options = LineBreakOptions::default();
        for other in ["a b(c)", "caf\u{e9} x", "a\nb", "1/2"] {
            assert_eq!(plain_line_breaks(other, options), None);
        }
        let options = LineBreakOptions {
            word_break: WordBreakMode::BreakAll,
            ..options
        };
        assert_eq!(plain_line_breaks("a b", options), None);
    }
}
