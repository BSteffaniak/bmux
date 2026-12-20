//! The Universal Shaping Engine: cluster identification over USE categories, `rphf` /
//! `pref` recording, repha and pre-base reordering, topographical (joining) forms and the
//! standard feature stages, for the scripts the specification covers.

use super::arabic::ArabicPlan;
use super::buffer::{Info, merge_clusters, props, syllables};
use super::map::{MapBuilder, Pause, flags};
use super::plan::{Plan, ShaperData};
use super::syllable::{self, Re, alt, any, opt, plus, seq, set, star};
use super::{Script, unicode};
use crate::face::Face;
use crate::reader::Tag;
use std::sync::OnceLock;

/// USE categories (`HarfBuzz`'s numbering).
#[allow(dead_code)] // The full set documents the numbering the generated table uses.
mod uc {
    pub const O: u8 = 0;
    pub const B: u8 = 1;
    pub const N: u8 = 4;
    pub const GB: u8 = 5;
    pub const CGJ: u8 = 6;
    pub const SUB: u8 = 11;
    pub const H: u8 = 12;
    pub const HN: u8 = 13;
    pub const ZWNJ: u8 = 14;
    pub const WJ: u8 = 16;
    pub const R: u8 = 18;
    pub const VPRE: u8 = 22;
    pub const VMPRE: u8 = 23;
    pub const FABV: u8 = 24;
    pub const FBLW: u8 = 25;
    pub const FPST: u8 = 26;
    pub const MABV: u8 = 27;
    pub const MBLW: u8 = 28;
    pub const MPST: u8 = 29;
    pub const MPRE: u8 = 30;
    pub const CMABV: u8 = 31;
    pub const CMBLW: u8 = 32;
    pub const VABV: u8 = 33;
    pub const VBLW: u8 = 34;
    pub const VPST: u8 = 35;
    pub const VMABV: u8 = 37;
    pub const VMBLW: u8 = 38;
    pub const VMPST: u8 = 39;
    pub const SMABV: u8 = 41;
    pub const SMBLW: u8 = 42;
    pub const CS: u8 = 43;
    pub const IS: u8 = 44;
    pub const FMABV: u8 = 45;
    pub const FMBLW: u8 = 46;
    pub const FMPST: u8 = 47;
    pub const SK: u8 = 48;
    pub const G: u8 = 49;
    pub const J: u8 = 50;
    pub const SB: u8 = 51;
    pub const SE: u8 = 52;
    pub const HVM: u8 = 53;
    pub const HM: u8 = 54;
    pub const HR: u8 = 55;
    pub const RK: u8 = 56;
}

const VIRAMA_TERMINATED: u8 = 0;
const SAKOT_TERMINATED: u8 = 1;
const STANDARD: u8 = 2;
const NUMBER_JOINER_TERMINATED: u8 = 3;
const NUMERAL: u8 = 4;
const SYMBOL: u8 = 5;
const HIEROGLYPH: u8 = 6;
const BROKEN: u8 = 7;
const NON_CLUSTER: u8 = 8;

/// Whether `code` (ISO 15924) is shaped with USE (unless the font uses `DFLT` / `latn`).
#[must_use]
pub fn is_use_script(code: [u8; 4]) -> bool {
    const SCRIPTS: [&[u8; 4]; 83] = [
        b"Tibt", b"Mong", b"Sinh", b"Buhd", b"Hano", b"Tglg", b"Tagb", b"Limb", b"Tale", b"Bugi",
        b"Khar", b"Sylo", b"Tfng", b"Bali", b"Nkoo", b"Phag", b"Cham", b"Kali", b"Lepc", b"Rjng",
        b"Saur", b"Sund", b"Egyp", b"Java", b"Kthi", b"Mtei", b"Lana", b"Tavt", b"Batk", b"Brah",
        b"Mand", b"Cakm", b"Plrd", b"Shrd", b"Takr", b"Dupl", b"Gran", b"Khoj", b"Sind", b"Mahj",
        b"Mani", b"Modi", b"Hmng", b"Phlp", b"Sidd", b"Tirh", b"Ahom", b"Mult", b"Adlm", b"Bhks",
        b"Marc", b"Newa", b"Gonm", b"Soyo", b"Zanb", b"Dogr", b"Gong", b"Rohg", b"Maka", b"Medf",
        b"Sogo", b"Sogd", b"Elym", b"Nand", b"Hmnp", b"Wcho", b"Chrs", b"Diak", b"Kits", b"Yezi",
        b"Cpmn", b"Ougr", b"Tnsa", b"Toto", b"Vith", b"Kawi", b"Nagm", b"Gara", b"Gukh", b"Krai",
        b"Onao", b"Sunu", b"Todr",
    ];
    const MORE: [&[u8; 4]; 5] = [b"Tutg", b"Berf", b"Sidt", b"Tayo", b"Tols"];
    SCRIPTS.contains(&&code) || MORE.contains(&&code)
}

/// Scripts that use Arabic joining for their topographical forms.
const fn has_arabic_joining(script: Script) -> bool {
    matches!(
        &script.0,
        b"Adlm"
            | b"Arab"
            | b"Chrs"
            | b"Rohg"
            | b"Mani"
            | b"Mand"
            | b"Mong"
            | b"Nkoo"
            | b"Ougr"
            | b"Phag"
            | b"Phlp"
            | b"Sogd"
            | b"Syrc"
    )
}

#[allow(clippy::too_many_lines)] // The USE cluster grammar, rule by rule.
fn machine() -> &'static [(Re, u8)] {
    static MACHINE: OnceLock<Vec<(Re, u8)>> = OnceLock::new();
    MACHINE.get_or_init(|| {
        use uc::{
            B, CMABV, CMBLW, CS, FABV, FBLW, FMABV, FMBLW, FMPST, FPST, G, GB, H, HM, HN, HR, HVM,
            IS, J, MABV, MBLW, MPRE, MPST, N, O, R, RK, SB, SE, SK, SMABV, SMBLW, SUB, VABV, VBLW,
            VMABV, VMBLW, VMPRE, VMPST, VPRE, VPST, ZWNJ,
        };
        let h = || set(&[H, HVM, IS, SK]);
        let consonant_modifiers = || {
            seq(vec![
                star(set(&[CMABV])),
                star(set(&[CMBLW])),
                star(seq(vec![
                    alt(vec![seq(vec![h(), set(&[B])]), set(&[SUB])]),
                    star(set(&[CMABV])),
                    star(set(&[CMBLW])),
                ])),
            ])
        };
        let medial_consonants = || {
            seq(vec![
                opt(set(&[MPRE])),
                opt(set(&[MABV])),
                opt(set(&[MBLW])),
                opt(set(&[MPST])),
            ])
        };
        let dependent_vowels = || {
            alt(vec![
                seq(vec![
                    star(set(&[VPRE])),
                    star(set(&[VABV])),
                    star(set(&[VBLW])),
                    star(set(&[VPST])),
                ]),
                set(&[H]),
            ])
        };
        let vowel_modifiers = || {
            seq(vec![
                opt(set(&[HVM])),
                star(set(&[VMPRE])),
                star(set(&[VMABV])),
                star(set(&[VMBLW])),
                star(set(&[VMPST])),
            ])
        };
        let final_consonants = || {
            seq(vec![
                star(set(&[FABV])),
                star(set(&[FBLW])),
                star(set(&[FPST])),
            ])
        };
        let final_modifiers = || {
            alt(vec![
                seq(vec![star(set(&[FMABV])), star(set(&[FMBLW]))]),
                opt(set(&[FMPST])),
            ])
        };
        let complex_syllable_start = || seq(vec![opt(set(&[R, CS])), set(&[B, GB])]);
        let complex_syllable_middle = || {
            seq(vec![
                consonant_modifiers(),
                medial_consonants(),
                dependent_vowels(),
                vowel_modifiers(),
                star(seq(vec![set(&[SK]), set(&[B])])),
            ])
        };
        let complex_syllable_tail = || {
            seq(vec![
                complex_syllable_middle(),
                final_consonants(),
                final_modifiers(),
            ])
        };
        let number_joiner_terminated_cluster_tail =
            || seq(vec![star(seq(vec![set(&[HN]), set(&[N])])), set(&[HN])]);
        let numeral_cluster_tail = || plus(seq(vec![set(&[HN]), set(&[N])]));
        let symbol_cluster_tail = || {
            alt(vec![
                seq(vec![plus(set(&[SMABV])), star(set(&[SMBLW]))]),
                plus(set(&[SMBLW])),
            ])
        };
        let virama_terminated_cluster_tail = || seq(vec![consonant_modifiers(), set(&[IS, RK])]);
        let sakot_terminated_cluster_tail = || seq(vec![complex_syllable_middle(), set(&[SK])]);
        let tail = || {
            alt(vec![
                complex_syllable_tail(),
                sakot_terminated_cluster_tail(),
                symbol_cluster_tail(),
                virama_terminated_cluster_tail(),
            ])
        };
        let zwnj = || opt(set(&[ZWNJ]));
        let with_zwnj = |re: Re| seq(vec![re, zwnj()]);
        let virama_terminated_cluster = seq(vec![
            complex_syllable_start(),
            virama_terminated_cluster_tail(),
        ]);
        let sakot_terminated_cluster = seq(vec![
            complex_syllable_start(),
            sakot_terminated_cluster_tail(),
        ]);
        let standard_cluster = seq(vec![complex_syllable_start(), complex_syllable_tail()]);
        let broken_cluster = seq(vec![
            opt(set(&[R])),
            alt(vec![
                tail(),
                number_joiner_terminated_cluster_tail(),
                numeral_cluster_tail(),
            ]),
        ]);
        let number_joiner_terminated_cluster =
            seq(vec![set(&[N]), number_joiner_terminated_cluster_tail()]);
        let numeral_cluster = seq(vec![set(&[N]), opt(numeral_cluster_tail())]);
        let symbol_cluster = seq(vec![set(&[O, GB, SB]), opt(tail())]);
        let glyph = || {
            seq(vec![
                set(&[G]),
                opt(set(&[HR])),
                opt(set(&[HM])),
                star(set(&[SE])),
            ])
        };
        let hieroglyph_cluster = seq(vec![
            star(set(&[SB])),
            glyph(),
            star(seq(vec![set(&[J]), star(set(&[SB])), opt(glyph())])),
        ]);
        vec![
            (with_zwnj(virama_terminated_cluster), VIRAMA_TERMINATED),
            (with_zwnj(sakot_terminated_cluster), SAKOT_TERMINATED),
            (with_zwnj(standard_cluster), STANDARD),
            (
                with_zwnj(number_joiner_terminated_cluster),
                NUMBER_JOINER_TERMINATED,
            ),
            (with_zwnj(numeral_cluster), NUMERAL),
            (with_zwnj(symbol_cluster), SYMBOL),
            (with_zwnj(hieroglyph_cluster), HIEROGLYPH),
            (set(&[FMPST]), NON_CLUSTER),
            (with_zwnj(broken_cluster), BROKEN),
            (any(), NON_CLUSTER),
        ]
    })
}

const BASIC_FEATURES: [&[u8; 4]; 7] = [
    b"rkrf", b"abvf", b"blwf", b"half", b"pstf", b"vatu", b"cjct",
];
const TOPOGRAPHICAL_FEATURES: [&[u8; 4]; 4] = [b"isol", b"init", b"medi", b"fina"];
const OTHER_FEATURES: [&[u8; 4]; 5] = [b"abvs", b"blws", b"haln", b"pres", b"psts"];

/// The USE features and pauses.
pub fn collect_features(map: &mut MapBuilder) {
    map.add_gsub_pause(Pause::UseSetupSyllables);
    map.enable_feature(Tag::new(b"locl"), flags::PER_SYLLABLE);
    map.enable_feature(Tag::new(b"ccmp"), flags::PER_SYLLABLE);
    map.enable_feature(Tag::new(b"nukt"), flags::PER_SYLLABLE);
    map.enable_feature(Tag::new(b"akhn"), flags::MANUAL_ZWJ | flags::PER_SYLLABLE);
    map.add_gsub_pause(Pause::ClearSubstitutionFlags);
    map.add_feature(
        Tag::new(b"rphf"),
        flags::MANUAL_ZWJ | flags::PER_SYLLABLE,
        1,
    );
    map.add_gsub_pause(Pause::UseRecordRphf);
    map.add_gsub_pause(Pause::ClearSubstitutionFlags);
    map.enable_feature(Tag::new(b"pref"), flags::MANUAL_ZWJ | flags::PER_SYLLABLE);
    map.add_gsub_pause(Pause::UseRecordPref);
    for tag in BASIC_FEATURES {
        map.enable_feature(Tag::new(tag), flags::MANUAL_ZWJ | flags::PER_SYLLABLE);
    }
    map.add_gsub_pause(Pause::UseReorder);
    map.add_gsub_pause(Pause::ClearSyllables);
    for tag in TOPOGRAPHICAL_FEATURES {
        map.add_feature(Tag::new(tag), 0, 1);
    }
    map.add_gsub_pause(Pause::None);
    for tag in OTHER_FEATURES {
        map.enable_feature(Tag::new(tag), flags::MANUAL_ZWJ);
    }
}

/// USE plan data.
#[derive(Debug, Clone, Copy, Default)]
pub struct UsePlan {
    rphf_mask: u32,
    arabic: Option<ArabicPlan>,
    topographical: [u32; 4],
}

impl UsePlan {
    /// Plan data for `plan`.
    #[must_use]
    pub fn new(plan: &Plan<'_>) -> Self {
        let mut topographical = [0; 4];
        for (m, tag) in topographical.iter_mut().zip(TOPOGRAPHICAL_FEATURES) {
            *m = plan.map.one_mask(Tag::new(tag));
            if *m == plan.map.global_mask {
                *m = 0;
            }
        }
        Self {
            rphf_mask: plan.map.one_mask(Tag::new(b"rphf")),
            arabic: has_arabic_joining(plan.script).then(|| ArabicPlan::new(plan)),
            topographical,
        }
    }
}

const fn use_plan<'p>(plan: &'p Plan<'_>) -> Option<&'p UsePlan> {
    if let ShaperData::Use(p) = &plan.data {
        Some(p)
    } else {
        None
    }
}

/// Joining masks (for Arabic-joining scripts) and categories.
pub fn setup_masks(plan: &Plan<'_>, infos: &mut [Info]) {
    if let Some(arabic) = use_plan(plan).and_then(|p| p.arabic) {
        arabic.setup_masks(infos, plan.script);
    }
    for info in infos {
        info.cat = unicode::use_category(info.codepoint);
    }
}

/// Find clusters, ignoring CGJ and ZWNJ before a mark, then set `rphf` and topographical
/// masks.
pub fn setup_syllables(plan: &Plan<'_>, infos: &mut [Info]) {
    let count = infos.len();
    let kept: Vec<usize> = (0..count)
        .filter(|&i| infos[i].cat != uc::CGJ)
        .filter(|&i| {
            if infos[i].cat != uc::ZWNJ {
                return true;
            }
            infos[i + 1..]
                .iter()
                .find(|x| x.cat != uc::CGJ)
                .is_none_or(|x| !x.is_unicode_mark())
        })
        .collect();
    let cats: Vec<u8> = kept.iter().map(|&i| infos[i].cat).collect();
    let runs: Vec<(usize, usize, u8)> = syllable::scan(machine(), &cats)
        .into_iter()
        .map(|(s, e, k)| (kept[s], kept.get(e).copied().unwrap_or(count), k))
        .collect();
    // Filtered-out characters before the first kept one stay outside any syllable.
    syllable::assign(infos, &runs);
    let Some(up) = use_plan(plan) else {
        return;
    };
    // rphf: the first glyph (repha) or the first three.
    if up.rphf_mask != 0 {
        for (start, end) in syllables(infos) {
            let limit = if infos[start].cat == uc::R {
                1
            } else {
                3.min(end - start)
            };
            for i in &mut infos[start..start + limit] {
                i.mask |= up.rphf_mask;
            }
        }
    }
    // Topographical forms for scripts without Arabic joining.
    if up.arabic.is_none() {
        let masks = up.topographical;
        let all: u32 = masks.iter().fold(0, |a, m| a | m);
        if all == 0 {
            return;
        }
        let other = !all;
        let mut last_start = 0;
        let mut last_form: Option<usize> = None;
        for (start, end) in syllables(infos) {
            match infos[start].syllable & 0x0F {
                HIEROGLYPH | NON_CLUSTER => last_form = None,
                _ => {
                    // 0 isol, 1 init, 2 medi, 3 fina.
                    let join = matches!(last_form, Some(3 | 0));
                    if join {
                        let form = if last_form == Some(3) { 2 } else { 1 };
                        for i in &mut infos[last_start..start] {
                            i.mask = (i.mask & other) | masks[form];
                        }
                    }
                    let form = if join { 3 } else { 0 };
                    last_form = Some(form);
                    for i in &mut infos[start..end] {
                        i.mask = (i.mask & other) | masks[form];
                    }
                }
            }
            last_start = start;
        }
    }
}

/// Record glyphs `rphf` substituted as repha.
pub fn record_rphf(plan: &Plan<'_>, infos: &mut [Info]) {
    let Some(mask) = use_plan(plan).map(|p| p.rphf_mask).filter(|&m| m != 0) else {
        return;
    };
    for (start, end) in syllables(infos) {
        for info in &mut infos[start..end] {
            if info.mask & mask == 0 {
                break;
            }
            if info.substituted() {
                info.cat = uc::R;
                break;
            }
        }
    }
}

/// Record glyphs `pref` substituted as pre-base vowels.
pub fn record_pref(infos: &mut [Info]) {
    for (start, end) in syllables(infos) {
        if let Some(i) = infos[start..end].iter_mut().find(|i| i.substituted()) {
            i.cat = uc::VPRE;
        }
    }
}

/// Clear the substitution flags.
pub fn clear_substitution_flags(infos: &mut [Info]) {
    for i in infos {
        i.props &= !props::SUBSTITUTED;
    }
}

const fn is_halant(info: &Info) -> bool {
    matches!(info.cat, uc::H | uc::HVM | uc::IS) && !info.ligated()
}

const fn flag64(c: u8) -> u64 {
    1u64 << c
}

const POST_BASE_FLAGS: u64 = flag64(uc::FABV)
    | flag64(uc::FBLW)
    | flag64(uc::FPST)
    | flag64(uc::FMABV)
    | flag64(uc::FMBLW)
    | flag64(uc::FMPST)
    | flag64(uc::MABV)
    | flag64(uc::MBLW)
    | flag64(uc::MPST)
    | flag64(uc::MPRE)
    | flag64(uc::VABV)
    | flag64(uc::VBLW)
    | flag64(uc::VPST)
    | flag64(uc::VPRE)
    | flag64(uc::VMABV)
    | flag64(uc::VMBLW)
    | flag64(uc::VMPST)
    | flag64(uc::VMPRE);

/// Insert dotted circles, then move repha after the base and pre-base glyphs before it.
pub fn reorder(face: &Face<'_>, infos: &mut Vec<Info>) {
    syllable::insert_dotted_circles(face, infos, BROKEN, uc::B, Some(uc::R), None);
    for (start, end) in syllables(infos) {
        reorder_syllable(infos, start, end);
    }
}

fn reorder_syllable(info: &mut [Info], start: usize, end: usize) {
    if !matches!(
        info[start].syllable & 0x0F,
        VIRAMA_TERMINATED | SAKOT_TERMINATED | STANDARD | SYMBOL | BROKEN
    ) {
        return;
    }
    if info[start].cat == uc::R && end - start > 1 {
        // Move repha forward to just before the first post-base glyph.
        for i in start + 1..end {
            let post_base = (info[i].cat < 64 && POST_BASE_FLAGS & flag64(info[i].cat) != 0)
                || is_halant(&info[i]);
            if post_base || i == end - 1 {
                let target = if post_base { i - 1 } else { i };
                merge_clusters(info, start, target + 1);
                let t = info[start];
                info.copy_within(start + 1..=target, start);
                info[target] = t;
                break;
            }
        }
    }
    let mut j = start;
    for i in start..end {
        if is_halant(&info[i]) {
            j = i + 1;
        } else if matches!(info[i].cat, uc::VPRE | uc::VMPRE) && info[i].lig_comp == 0 && j < i {
            merge_clusters(info, j, i + 1);
            let t = info[i];
            info.copy_within(j..i, j + 1);
            info[j] = t;
        }
    }
}
