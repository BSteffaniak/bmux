//! The Indic shaping model (Devanagari, Bengali, Gurmukhi, Gujarati, Oriya, Tamil,
//! Telugu, Kannada, Malayalam): syllable identification, initial reordering (base
//! consonant, reph, matra and pre-base positions), the basic-form features one stage at a
//! time, final reordering (pre-base matras, reph, pre-base-reordering consonants) and the
//! presentation features, for both the old (`deva`) and new (`dev2`) script tags.

use super::apply::would_substitute;
use super::buffer::{Info, merge_clusters, move_info, syllables};
use super::map::{LookupMap, MapBuilder, Pause, flags};
use super::plan::{Plan, ShaperData};
use super::syllable::{self, Re, alt, any, opt, seq, set, star};
use super::unicode;
use crate::face::Face;
use crate::reader::Tag;
use std::sync::OnceLock;

/// Indic / Khmer / Myanmar categories (`HarfBuzz`'s numbering).
#[allow(dead_code)] // The full set documents the generated table's numbering.
pub mod cat {
    pub const X: u8 = 0;
    pub const C: u8 = 1;
    pub const V: u8 = 2;
    pub const N: u8 = 3;
    pub const H: u8 = 4;
    pub const ZWNJ: u8 = 5;
    pub const ZWJ: u8 = 6;
    pub const M: u8 = 7;
    pub const SM: u8 = 8;
    pub const A: u8 = 9;
    pub const PLACEHOLDER: u8 = 10;
    pub const DOTTEDCIRCLE: u8 = 11;
    pub const RS: u8 = 12;
    pub const MPST: u8 = 13;
    pub const REPHA: u8 = 14;
    pub const RA: u8 = 15;
    pub const CM: u8 = 16;
    pub const SYMBOL: u8 = 17;
    pub const CS: u8 = 18;
    pub const VABV: u8 = 20;
    pub const VBLW: u8 = 21;
    pub const VPRE: u8 = 22;
    pub const VPST: u8 = 23;
    pub const ROBATIC: u8 = 25;
    pub const XGROUP: u8 = 26;
    pub const YGROUP: u8 = 27;
    pub const AS: u8 = 32;
    pub const MH: u8 = 35;
    pub const MR: u8 = 36;
    pub const MW: u8 = 37;
    pub const MY: u8 = 38;
    pub const PT: u8 = 39;
    pub const VS: u8 = 40;
    pub const ML: u8 = 41;
    pub const SMPST: u8 = 57;
}

/// Visual positions in a syllable, left to right.
#[allow(dead_code)] // The full set documents the generated table's numbering.
pub mod pos {
    pub const START: u8 = 0;
    pub const RA_TO_BECOME_REPH: u8 = 1;
    pub const PRE_M: u8 = 2;
    pub const PRE_C: u8 = 3;
    pub const BASE_C: u8 = 4;
    pub const AFTER_MAIN: u8 = 5;
    pub const ABOVE_C: u8 = 6;
    pub const BEFORE_SUB: u8 = 7;
    pub const BELOW_C: u8 = 8;
    pub const AFTER_SUB: u8 = 9;
    pub const BEFORE_POST: u8 = 10;
    pub const POST_C: u8 = 11;
    pub const AFTER_POST: u8 = 12;
    pub const SMVD: u8 = 13;
    pub const END: u8 = 14;
}

const CONSONANT_SYLLABLE: u8 = 0;
const VOWEL_SYLLABLE: u8 = 1;
const STANDALONE_CLUSTER: u8 = 2;
const SYMBOL_CLUSTER: u8 = 3;
const BROKEN_CLUSTER: u8 = 4;
const NON_INDIC_CLUSTER: u8 = 5;

const fn flag(c: u8) -> u64 {
    1u64 << c
}

const CONSONANT_FLAGS: u64 = flag(cat::C)
    | flag(cat::CS)
    | flag(cat::RA)
    | flag(cat::CM)
    | flag(cat::V)
    | flag(cat::PLACEHOLDER)
    | flag(cat::DOTTEDCIRCLE);
const JOINER_FLAGS: u64 = flag(cat::ZWJ) | flag(cat::ZWNJ);

const fn is_one_of(info: &Info, flags: u64) -> bool {
    // A ligature's category no longer describes it.
    !info.ligated() && info.cat < 64 && flags & flag(info.cat) != 0
}

const fn is_consonant(info: &Info) -> bool {
    is_one_of(info, CONSONANT_FLAGS)
}

const fn is_joiner(info: &Info) -> bool {
    is_one_of(info, JOINER_FLAGS)
}

const fn is_halant(info: &Info) -> bool {
    is_one_of(info, flag(cat::H))
}

fn machine() -> &'static [(Re, u8)] {
    static MACHINE: OnceLock<Vec<(Re, u8)>> = OnceLock::new();
    MACHINE.get_or_init(|| {
        use cat::{
            A, C, CM, CS, DOTTEDCIRCLE, H, M, MPST, N, PLACEHOLDER, RA, REPHA, RS, SM, SMPST,
            SYMBOL, V, ZWJ, ZWNJ,
        };
        let c = || set(&[C, RA]);
        let n = || {
            seq(vec![
                opt(seq(vec![opt(set(&[ZWNJ])), set(&[RS])])),
                opt(seq(vec![set(&[N]), opt(set(&[N]))])),
            ])
        };
        let z = || set(&[ZWJ, ZWNJ]);
        let reph = || alt(vec![seq(vec![set(&[RA]), set(&[H])]), set(&[REPHA])]);
        let sm = || set(&[SM, SMPST]);
        let cn = || seq(vec![c(), opt(set(&[ZWJ])), opt(n())]);
        let symbol = || seq(vec![set(&[SYMBOL]), opt(set(&[N]))]);
        let matra_group = || {
            seq(vec![
                star(z()),
                alt(vec![set(&[M]), seq(vec![opt(sm()), set(&[MPST])])]),
                opt(set(&[N])),
                opt(set(&[H])),
            ])
        };
        let syllable_tail = || {
            seq(vec![
                opt(seq(vec![opt(z()), sm(), opt(sm()), opt(set(&[ZWNJ]))])),
                star(set(&[A])),
            ])
        };
        let halant_group = || {
            seq(vec![
                opt(z()),
                set(&[H]),
                opt(seq(vec![set(&[ZWJ]), opt(set(&[N]))])),
            ])
        };
        let final_halant_group = || alt(vec![halant_group(), seq(vec![set(&[H]), set(&[ZWNJ])])]);
        let medial_group = || opt(set(&[CM]));
        let halant_or_matra_group = || alt(vec![final_halant_group(), star(matra_group())]);
        let complex_syllable_tail = || {
            seq(vec![
                star(seq(vec![halant_group(), cn()])),
                medial_group(),
                halant_or_matra_group(),
                syllable_tail(),
            ])
        };
        let consonant_syllable = seq(vec![opt(set(&[REPHA, CS])), cn(), complex_syllable_tail()]);
        let vowel_syllable = seq(vec![
            opt(reph()),
            set(&[V]),
            opt(n()),
            alt(vec![set(&[ZWJ]), complex_syllable_tail()]),
        ]);
        let standalone_cluster = seq(vec![
            alt(vec![
                seq(vec![opt(set(&[REPHA, CS])), set(&[PLACEHOLDER])]),
                seq(vec![opt(reph()), set(&[DOTTEDCIRCLE])]),
            ]),
            opt(n()),
            complex_syllable_tail(),
        ]);
        let symbol_cluster = seq(vec![symbol(), syllable_tail()]);
        let broken_cluster = seq(vec![opt(reph()), opt(n()), complex_syllable_tail()]);
        vec![
            (consonant_syllable, CONSONANT_SYLLABLE),
            (vowel_syllable, VOWEL_SYLLABLE),
            (standalone_cluster, STANDALONE_CLUSTER),
            (symbol_cluster, SYMBOL_CLUSTER),
            (set(&[SMPST]), NON_INDIC_CLUSTER),
            (broken_cluster, BROKEN_CLUSTER),
            (any(), NON_INDIC_CLUSTER),
        ]
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RephPos {
    AfterMain,
    BeforeSub,
    AfterSub,
    BeforePost,
    AfterPost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RephMode {
    /// Reph from an initial Ra, Halant.
    Implicit,
    /// Reph from Ra, Halant, ZWJ.
    Explicit,
    /// An encoded repha character that needs reordering.
    LogicalRepha,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlwfMode {
    PreAndPost,
    PostOnly,
}

#[derive(Debug, Clone, Copy)]
struct Config {
    has_old_spec: bool,
    virama: u32,
    reph_pos: RephPos,
    reph_mode: RephMode,
    blwf_mode: BlwfMode,
}

fn config(script: [u8; 4]) -> Config {
    use BlwfMode::{PostOnly, PreAndPost};
    use RephMode::{Explicit, Implicit, LogicalRepha};
    use RephPos::{AfterMain, AfterPost, AfterSub, BeforePost, BeforeSub};
    let c = |has_old_spec, virama, reph_pos, reph_mode, blwf_mode| Config {
        has_old_spec,
        virama,
        reph_pos,
        reph_mode,
        blwf_mode,
    };
    match &script {
        b"Deva" => c(true, 0x094D, BeforePost, Implicit, PreAndPost),
        b"Beng" => c(true, 0x09CD, AfterSub, Implicit, PreAndPost),
        b"Guru" => c(true, 0x0A4D, BeforeSub, Implicit, PreAndPost),
        b"Gujr" => c(true, 0x0ACD, BeforePost, Implicit, PreAndPost),
        b"Orya" => c(true, 0x0B4D, AfterMain, Implicit, PreAndPost),
        b"Taml" => c(true, 0x0BCD, AfterPost, Implicit, PreAndPost),
        b"Telu" => c(true, 0x0C4D, AfterPost, Explicit, PostOnly),
        b"Knda" => c(true, 0x0CCD, AfterPost, Implicit, PostOnly),
        b"Mlym" => c(true, 0x0D4D, AfterMain, LogicalRepha, PreAndPost),
        _ => c(false, 0, BeforePost, Implicit, PreAndPost),
    }
}

/// The Indic features in application order: basic forms (one stage each) then
/// presentation forms (one stage).
const FEATURES: [([u8; 4], u16); 17] = [
    (
        *b"nukt",
        flags::GLOBAL | flags::MANUAL_JOINERS | flags::PER_SYLLABLE,
    ),
    (
        *b"akhn",
        flags::GLOBAL | flags::MANUAL_JOINERS | flags::PER_SYLLABLE,
    ),
    (*b"rphf", flags::MANUAL_JOINERS | flags::PER_SYLLABLE),
    (
        *b"rkrf",
        flags::GLOBAL | flags::MANUAL_JOINERS | flags::PER_SYLLABLE,
    ),
    (*b"pref", flags::MANUAL_JOINERS | flags::PER_SYLLABLE),
    (*b"blwf", flags::MANUAL_JOINERS | flags::PER_SYLLABLE),
    (*b"abvf", flags::MANUAL_JOINERS | flags::PER_SYLLABLE),
    (*b"half", flags::MANUAL_JOINERS | flags::PER_SYLLABLE),
    (*b"pstf", flags::MANUAL_JOINERS | flags::PER_SYLLABLE),
    (
        *b"vatu",
        flags::GLOBAL | flags::MANUAL_JOINERS | flags::PER_SYLLABLE,
    ),
    (
        *b"cjct",
        flags::GLOBAL | flags::MANUAL_JOINERS | flags::PER_SYLLABLE,
    ),
    (*b"init", flags::MANUAL_JOINERS | flags::PER_SYLLABLE),
    (
        *b"pres",
        flags::GLOBAL | flags::MANUAL_JOINERS | flags::PER_SYLLABLE,
    ),
    (
        *b"abvs",
        flags::GLOBAL | flags::MANUAL_JOINERS | flags::PER_SYLLABLE,
    ),
    (
        *b"blws",
        flags::GLOBAL | flags::MANUAL_JOINERS | flags::PER_SYLLABLE,
    ),
    (
        *b"psts",
        flags::GLOBAL | flags::MANUAL_JOINERS | flags::PER_SYLLABLE,
    ),
    (
        *b"haln",
        flags::GLOBAL | flags::MANUAL_JOINERS | flags::PER_SYLLABLE,
    ),
];
const RPHF: usize = 2;
const PREF: usize = 4;
const BLWF: usize = 5;
const ABVF: usize = 6;
const HALF: usize = 7;
const PSTF: usize = 8;
const INIT: usize = 11;
const BASIC_FEATURES: usize = INIT;

/// The Indic shaper's features and pauses.
pub fn collect_features(map: &mut MapBuilder) {
    map.add_gsub_pause(Pause::IndicSetupSyllables);
    map.enable_feature(Tag::new(b"locl"), flags::PER_SYLLABLE);
    map.enable_feature(Tag::new(b"ccmp"), flags::PER_SYLLABLE);
    map.add_gsub_pause(Pause::IndicInitialReordering);
    for &(tag, f) in &FEATURES[..BASIC_FEATURES] {
        map.add_feature(Tag(tag), f, 1);
        map.add_gsub_pause(Pause::None);
    }
    map.add_gsub_pause(Pause::IndicFinalReordering);
    for &(tag, f) in &FEATURES[BASIC_FEATURES..] {
        map.add_feature(Tag(tag), f, 1);
    }
}

/// Indic disables `liga`.
pub fn override_features(map: &mut MapBuilder) {
    map.disable_feature(Tag::new(b"liga"));
    map.add_gsub_pause(Pause::ClearSyllables);
}

/// Plan data: the script configuration, masks and lookups for `would_substitute`.
#[derive(Debug, Clone)]
pub struct IndicPlan {
    config: Config,
    is_old_spec: bool,
    zero_context: bool,
    masks: [u32; 17],
    rphf: Vec<LookupMap>,
    pref: Vec<LookupMap>,
    blwf: Vec<LookupMap>,
    pstf: Vec<LookupMap>,
    vatu: Vec<LookupMap>,
}

impl IndicPlan {
    /// Plan data for `plan`.
    #[must_use]
    pub fn new(plan: &Plan<'_>) -> Self {
        let config = config(plan.script.0);
        let is_old_spec = config.has_old_spec && plan.gsub_script().is_none_or(|t| t.0[3] != b'2');
        let zero_context = !is_old_spec && plan.script.0 != *b"Mlym";
        let mut masks = [0u32; 17];
        for (m, (tag, f)) in masks.iter_mut().zip(FEATURES) {
            *m = if f & flags::GLOBAL != 0 {
                0
            } else {
                plan.map.one_mask(Tag(tag))
            };
        }
        let lookups = |tag: &[u8; 4]| plan.map.stage_lookups_for(Tag::new(tag)).to_vec();
        Self {
            config,
            is_old_spec,
            zero_context,
            masks,
            rphf: lookups(b"rphf"),
            pref: lookups(b"pref"),
            blwf: lookups(b"blwf"),
            pstf: lookups(b"pstf"),
            vatu: lookups(b"vatu"),
        }
    }
}

fn indic_plan<'p>(plan: &'p Plan<'_>) -> Option<&'p IndicPlan> {
    match &plan.data {
        ShaperData::Indic(p) => Some(p),
        _ => None,
    }
}

fn would(plan: &Plan<'_>, lookups: &[LookupMap], glyphs: &[u16], zero_context: bool) -> bool {
    let Some(gsub) = plan.gsub.as_ref() else {
        return false;
    };
    lookups
        .iter()
        .any(|l| would_substitute(&gsub.table, l.index, glyphs, zero_context))
}

/// Set each character's category and position.
pub fn setup_masks(infos: &mut [Info]) {
    for info in infos {
        let (c, p) = unicode::indic_properties(info.codepoint);
        info.cat = c;
        info.aux = p;
    }
}

/// Find syllables.
pub fn setup_syllables(infos: &mut [Info]) {
    let cats: Vec<u8> = infos.iter().map(|i| i.cat).collect();
    let runs = syllable::scan(machine(), &cats);
    syllable::assign(infos, &runs);
}

fn virama_glyph(plan: &Plan<'_>, face: &Face<'_>) -> u16 {
    indic_plan(plan)
        .and_then(|p| char::from_u32(p.config.virama))
        .filter(|&c| c != '\0')
        .map_or(0, |c| face.glyph_index(c))
}

fn consonant_position_from_face(
    plan: &Plan<'_>,
    ip: &IndicPlan,
    consonant: u16,
    virama: u16,
) -> u8 {
    let z = ip.zero_context;
    let a = [virama, consonant];
    let b = [consonant, virama];
    if would(plan, &ip.blwf, &a, z)
        || would(plan, &ip.blwf, &b, z)
        || would(plan, &ip.vatu, &a, z)
        || would(plan, &ip.vatu, &b, z)
    {
        return pos::BELOW_C;
    }
    if would(plan, &ip.pstf, &a, z) || would(plan, &ip.pstf, &b, z) {
        return pos::POST_C;
    }
    if would(plan, &ip.pref, &a, z) || would(plan, &ip.pref, &b, z) {
        return pos::POST_C;
    }
    pos::BASE_C
}

/// Initial reordering, after `locl` / `ccmp`.
pub fn initial_reordering(plan: &Plan<'_>, face: &Face<'_>, infos: &mut Vec<Info>) {
    let Some(ip) = indic_plan(plan) else {
        return;
    };
    let virama = virama_glyph(plan, face);
    if virama != 0 {
        for info in infos.iter_mut() {
            if info.aux == pos::BASE_C {
                info.aux = consonant_position_from_face(plan, ip, info.glyph, virama);
            }
        }
    }
    syllable::insert_dotted_circles(
        face,
        infos,
        BROKEN_CLUSTER,
        cat::DOTTEDCIRCLE,
        Some(cat::REPHA),
        Some(pos::END),
    );
    for (start, end) in syllables(infos) {
        match infos[start].syllable & 0x0F {
            VOWEL_SYLLABLE | CONSONANT_SYLLABLE | BROKEN_CLUSTER | STANDALONE_CLUSTER => {
                initial_reordering_consonant_syllable(plan, ip, infos, start, end);
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_lines)] // The specification's steps, in order.
fn initial_reordering_consonant_syllable(
    plan: &Plan<'_>,
    ip: &IndicPlan,
    info: &mut [Info],
    start: usize,
    end: usize,
) {
    let script = plan.script.0;
    // Kannada Ra, Halant, ZWJ behaves like Ra, ZWJ, Halant.
    if script == *b"Knda"
        && start + 3 <= end
        && is_one_of(&info[start], flag(cat::RA))
        && is_one_of(&info[start + 1], flag(cat::H))
        && is_one_of(&info[start + 2], flag(cat::ZWJ))
    {
        merge_clusters(info, start + 1, start + 3);
        info.swap(start + 1, start + 2);
    }

    // 1. Find the base consonant.
    let mut base = end;
    let mut has_reph = false;
    {
        let mut limit = start;
        if ip.masks[RPHF] != 0
            && start + 3 <= end
            && ((ip.config.reph_mode == RephMode::Implicit && !is_joiner(&info[start + 2]))
                || (ip.config.reph_mode == RephMode::Explicit && info[start + 2].cat == cat::ZWJ))
        {
            let glyphs = [
                info[start].glyph,
                info[start + 1].glyph,
                if ip.config.reph_mode == RephMode::Explicit {
                    info[start + 2].glyph
                } else {
                    0
                },
            ];
            if would(plan, &ip.rphf, &glyphs[..2], ip.zero_context)
                || (ip.config.reph_mode == RephMode::Explicit
                    && would(plan, &ip.rphf, &glyphs, ip.zero_context))
            {
                limit += 2;
                while limit < end && is_joiner(&info[limit]) {
                    limit += 1;
                }
                base = start;
                has_reph = true;
            }
        } else if ip.config.reph_mode == RephMode::LogicalRepha && info[start].cat == cat::REPHA {
            limit += 1;
            while limit < end && is_joiner(&info[limit]) {
                limit += 1;
            }
            base = start;
            has_reph = true;
        }

        let mut i = end;
        let mut seen_below = false;
        loop {
            i -= 1;
            if is_consonant(&info[i]) {
                if info[i].aux != pos::BELOW_C && (info[i].aux != pos::POST_C || seen_below) {
                    base = i;
                    break;
                }
                if info[i].aux == pos::BELOW_C {
                    seen_below = true;
                }
                base = i;
            } else if start < i && info[i].cat == cat::ZWJ && info[i - 1].cat == cat::H {
                // ZWJ after a halant stops the search and requests a half form.
                break;
            }
            if i <= limit {
                break;
            }
        }
        if has_reph && base == start && limit - base <= 2 {
            // No other consonant: no reph; Ra is the base.
            has_reph = false;
        }
    }

    // Reorder characters.
    for i in &mut info[start..base] {
        i.aux = i.aux.min(pos::PRE_C);
    }
    if base < end {
        info[base].aux = pos::BASE_C;
    }
    if has_reph {
        info[start].aux = pos::RA_TO_BECOME_REPH;
    }

    // Old-spec: move the first post-base halant after the last consonant.
    if ip.is_old_spec {
        let disallow_double_halants = script == *b"Knda";
        for i in base + 1..end {
            if info[i].cat == cat::H {
                let mut j = end - 1;
                while j > i {
                    if is_consonant(&info[j]) || (disallow_double_halants && info[j].cat == cat::H)
                    {
                        break;
                    }
                    j -= 1;
                }
                if info[j].cat != cat::H && j > i {
                    move_info(info, i, j);
                }
                break;
            }
        }
    }

    // Attach misc marks to the previous character to move with them.
    {
        let mut last_pos = pos::START;
        for i in start..end {
            let f = if info[i].cat < 64 {
                flag(info[i].cat)
            } else {
                0
            };
            if f & (JOINER_FLAGS | flag(cat::N) | flag(cat::RS) | flag(cat::CM) | flag(cat::H)) != 0
            {
                info[i].aux = last_pos;
                if info[i].cat == cat::H && info[i].aux == pos::PRE_M {
                    // Uniscribe does not move the halant with a left matra.
                    for j in (start + 1..=i).rev() {
                        if info[j - 1].aux != pos::PRE_M {
                            info[i].aux = info[j - 1].aux;
                            break;
                        }
                    }
                }
            } else if info[i].aux != pos::SMVD {
                if info[i].cat == cat::MPST && i > start && info[i - 1].cat == cat::SM {
                    info[i - 1].aux = info[i].aux;
                }
                last_pos = info[i].aux;
            }
        }
    }
    // Post-base consonants own everything before them since the last consonant or matra.
    {
        let mut last = base;
        for i in base + 1..end {
            if is_consonant(&info[i]) {
                for j in last + 1..i {
                    if info[j].aux < pos::SMVD {
                        info[j].aux = info[i].aux;
                    }
                }
                last = i;
            } else if info[i].cat == cat::M || info[i].cat == cat::MPST {
                last = i;
            }
        }
    }

    {
        // Sort by position, tracking original indices in `syllable` temporarily.
        let syllable = info[start].syllable;
        for (k, i) in info[start..end].iter_mut().enumerate() {
            i.syllable = u8::try_from(k).unwrap_or(u8::MAX);
        }
        info[start..end].sort_by_key(|i| i.aux);

        let mut first_left_matra = end;
        let mut last_left_matra = end;
        base = end;
        for (i, x) in info.iter().enumerate().take(end).skip(start) {
            if x.aux == pos::BASE_C {
                base = i;
                break;
            } else if x.aux == pos::PRE_M {
                if first_left_matra == end {
                    first_left_matra = i;
                }
                last_left_matra = i;
            }
        }
        if first_left_matra < last_left_matra {
            info[first_left_matra..=last_left_matra].reverse();
            // Reverse back nuktas etc.
            let mut from = first_left_matra;
            for j in first_left_matra..=last_left_matra {
                if info[j].cat == cat::M || info[j].cat == cat::MPST {
                    info[from..=j].reverse();
                    from = j + 1;
                }
            }
        }

        if ip.is_old_spec || end - start > 127 {
            merge_clusters(info, base, end);
        } else {
            for i in base..end {
                if info[i].syllable != 255 {
                    let mut min = i;
                    let mut max = i;
                    let mut j = start + usize::from(info[i].syllable);
                    while j != i {
                        min = min.min(j);
                        max = max.max(j);
                        let next = start + usize::from(info[j].syllable);
                        info[j].syllable = 255;
                        j = next;
                    }
                    merge_clusters(info, base.max(min), max + 1);
                }
            }
        }
        for i in &mut info[start..end] {
            i.syllable = syllable;
        }
    }

    // Masks.
    {
        let mut i = start;
        while i < end && info[i].aux == pos::RA_TO_BECOME_REPH {
            info[i].mask |= ip.masks[RPHF];
            i += 1;
        }
        let mut mask = ip.masks[HALF];
        if !ip.is_old_spec && ip.config.blwf_mode == BlwfMode::PreAndPost {
            mask |= ip.masks[BLWF];
        }
        for i in &mut info[start..base] {
            i.mask |= mask;
        }
        let mask = ip.masks[BLWF] | ip.masks[ABVF] | ip.masks[PSTF];
        for i in &mut info[(base + 1).min(end)..end] {
            i.mask |= mask;
        }
    }

    if ip.is_old_spec && script == *b"Deva" {
        // Old-spec eyelash Ra: blwf applies to Ra, Halant before the base too.
        for i in start..base.saturating_sub(1) {
            if info[i].cat == cat::RA
                && info[i + 1].cat == cat::H
                && (i + 2 == base || info[i + 2].cat != cat::ZWJ)
            {
                info[i].mask |= ip.masks[BLWF];
                info[i + 1].mask |= ip.masks[BLWF];
            }
        }
    }

    let pref_len = 2;
    if ip.masks[PREF] != 0 && base + pref_len < end {
        // Find a Halant, Ra sequence and mark it for pre-base reordering.
        for i in base + 1..end + 1 - pref_len {
            let glyphs = [info[i].glyph, info[i + 1].glyph];
            if would(plan, &ip.pref, &glyphs, ip.zero_context) {
                info[i].mask |= ip.masks[PREF];
                info[i + 1].mask |= ip.masks[PREF];
                break;
            }
        }
    }

    // ZWNJ disables half forms on the consonant(s) before it.
    for i in start + 1..end {
        if is_joiner(&info[i]) {
            let non_joiner = info[i].cat == cat::ZWNJ;
            let mut j = i;
            loop {
                j -= 1;
                if non_joiner {
                    info[j].mask &= !ip.masks[HALF];
                }
                if j <= start || is_consonant(&info[j]) {
                    break;
                }
            }
        }
    }
}

/// Final reordering, after the basic-form features.
pub fn final_reordering(plan: &Plan<'_>, face: &Face<'_>, infos: &mut [Info]) {
    let Some(ip) = indic_plan(plan) else {
        return;
    };
    let virama = virama_glyph(plan, face);
    for (start, end) in syllables(infos) {
        final_reordering_syllable(plan, ip, virama, infos, start, end);
    }
}

#[allow(clippy::too_many_lines)] // The specification's steps, in order.
fn final_reordering_syllable(
    plan: &Plan<'_>,
    ip: &IndicPlan,
    virama: u16,
    info: &mut [Info],
    start: usize,
    end: usize,
) {
    let script = plan.script.0;
    // Recover a halant lost to a ligature-then-expansion.
    if virama != 0 {
        for i in &mut info[start..end] {
            if i.glyph == virama && i.ligated() && i.multiplied() {
                i.cat = cat::H;
                i.props &= !(super::buffer::props::LIGATED | super::buffer::props::MULTIPLIED);
            }
        }
    }

    let mut try_pref = ip.masks[PREF] != 0;

    // Find the base again.
    let mut base = start;
    while base < end {
        if info[base].aux >= pos::BASE_C {
            if try_pref && base + 1 < end {
                for i in base + 1..end {
                    if info[i].mask & ip.masks[PREF] != 0 {
                        if !(info[i].substituted() && info[i].ligated_and_didnt_multiply()) {
                            // A pref candidate that formed nothing: the base is here.
                            base = i;
                            while base < end && is_halant(&info[base]) {
                                base += 1;
                            }
                            if base < end {
                                info[base].aux = pos::BASE_C;
                            }
                            try_pref = false;
                        }
                        break;
                    }
                }
                if base == end {
                    break;
                }
            }
            if script == *b"Mlym" {
                // Skip unformed below (not post) forms.
                let mut i = base + 1;
                while i < end {
                    while i < end && is_joiner(&info[i]) {
                        i += 1;
                    }
                    if i == end || !is_halant(&info[i]) {
                        break;
                    }
                    i += 1;
                    while i < end && is_joiner(&info[i]) {
                        i += 1;
                    }
                    if i < end && is_consonant(&info[i]) && info[i].aux == pos::BELOW_C {
                        base = i;
                        info[base].aux = pos::BASE_C;
                    }
                    i += 1;
                }
            }
            if start < base && info[base].aux > pos::BASE_C {
                base -= 1;
            }
            break;
        }
        base += 1;
    }
    if base == end && start < base && is_one_of(&info[base - 1], flag(cat::ZWJ)) {
        base -= 1;
    }
    if base < end {
        while start < base && is_one_of(&info[base], flag(cat::N) | flag(cat::H)) {
            base -= 1;
        }
    }

    // Reorder pre-base matras closer to the base.
    if start + 1 < end && start < base {
        let mut new_pos = if base == end { base - 2 } else { base - 1 };
        if script != *b"Mlym" && script != *b"Taml" {
            loop {
                while new_pos > start
                    && !is_one_of(
                        &info[new_pos],
                        flag(cat::M) | flag(cat::MPST) | flag(cat::H),
                    )
                {
                    new_pos -= 1;
                }
                if is_halant(&info[new_pos]) && info[new_pos].aux != pos::PRE_M {
                    if new_pos + 1 < end && info[new_pos + 1].cat == cat::ZWJ && new_pos > start {
                        // ZWJ after the halant: keep searching.
                        new_pos -= 1;
                        continue;
                    }
                } else {
                    new_pos = start;
                }
                break;
            }
        }
        if start < new_pos && info[new_pos].aux != pos::PRE_M {
            let mut i = new_pos;
            while i > start {
                if info[i - 1].aux == pos::PRE_M {
                    let old_pos = i - 1;
                    if old_pos < base && base <= new_pos {
                        base -= 1;
                    }
                    move_info(info, old_pos, new_pos);
                    merge_clusters(info, new_pos, end.min(base + 1));
                    new_pos -= 1;
                }
                i -= 1;
            }
        } else {
            for i in start..base {
                if info[i].aux == pos::PRE_M {
                    merge_clusters(info, i, end.min(base + 1));
                    break;
                }
            }
        }
    }

    // Reorder reph.
    if start + 1 < end
        && info[start].aux == pos::RA_TO_BECOME_REPH
        && ((info[start].cat == cat::REPHA) ^ info[start].ligated_and_didnt_multiply())
    {
        let reph_pos = ip.config.reph_pos;
        let find_after_halant = |info: &[Info]| -> Option<usize> {
            let mut p = start + 1;
            while p < base && !is_halant(&info[p]) {
                p += 1;
            }
            if p < base && is_halant(&info[p]) {
                if p + 1 < base && is_joiner(&info[p + 1]) {
                    p += 1;
                }
                Some(p)
            } else {
                None
            }
        };
        let new_reph_pos = 'found: {
            if reph_pos != RephPos::AfterPost {
                // 2. After the first explicit halant between the reph and the base.
                if let Some(p) = find_after_halant(info) {
                    break 'found p;
                }
                // 3. After the main consonant.
                if reph_pos == RephPos::AfterMain {
                    let mut p = base;
                    while p + 1 < end && info[p + 1].aux <= pos::AFTER_MAIN {
                        p += 1;
                    }
                    if p < end {
                        break 'found p;
                    }
                }
                // 4. Before post-base consonants.
                if reph_pos == RephPos::AfterSub {
                    let mut p = base;
                    while p + 1 < end
                        && !matches!(info[p + 1].aux, pos::POST_C | pos::AFTER_POST | pos::SMVD)
                    {
                        p += 1;
                    }
                    if p < end {
                        break 'found p;
                    }
                }
            }
            // 5. After the first explicit halant again.
            if let Some(p) = find_after_halant(info) {
                break 'found p;
            }
            // 6. At the end of the syllable, before vedic signs.
            let mut p = end - 1;
            while p > start && info[p].aux == pos::SMVD {
                p -= 1;
            }
            if is_halant(&info[p]) {
                // After a matra, halant: before the halant so it can interact with the matra.
                let mut i = base + 1;
                while i < p {
                    if info[i].cat == cat::M || info[i].cat == cat::MPST {
                        p -= 1;
                    }
                    i += 1;
                }
            }
            p
        };
        merge_clusters(info, start, new_reph_pos + 1);
        move_info(info, start, new_reph_pos);
        if start < base && base <= new_reph_pos {
            base -= 1;
        }
    }

    // Reorder pre-base-reordering consonants.
    if try_pref && base + 1 < end {
        for i in base + 1..end {
            if info[i].mask & ip.masks[PREF] != 0 {
                // Only reorder what `pref` actually ligated.
                if info[i].ligated_and_didnt_multiply() {
                    let mut new_pos = base;
                    if script != *b"Mlym" && script != *b"Taml" {
                        while new_pos > start
                            && !is_one_of(
                                &info[new_pos - 1],
                                flag(cat::M) | flag(cat::MPST) | flag(cat::H),
                            )
                        {
                            new_pos -= 1;
                        }
                    }
                    if new_pos > start
                        && is_halant(&info[new_pos - 1])
                        && new_pos < end
                        && is_joiner(&info[new_pos])
                    {
                        new_pos += 1;
                    }
                    let old_pos = i;
                    merge_clusters(info, new_pos, old_pos + 1);
                    move_info(info, old_pos, new_pos);
                }
                break;
            }
        }
    }

    // `init` on a word-initial left matra.
    if info[start].aux == pos::PRE_M
        && (start == 0
            || !(unicode::gc::FORMAT..=unicode::gc::NON_SPACING_MARK).contains(&info[start - 1].gc))
    {
        info[start].mask |= ip.masks[INIT];
    }
}

/// Dotted circles between vowel sequences that look like another vowel (the USE
/// specification's invalid clusters), for the Indic shaper and USE.
pub fn insert_vowel_constraint_dotted_circles(script: [u8; 4], infos: &mut Vec<Info>) {
    use super::unicode_table::VOWEL_CONSTRAINTS;
    let rules: Vec<&[u32]> = VOWEL_CONSTRAINTS
        .iter()
        .filter(|(s, _)| *s == script)
        .map(|(_, seq)| &seq[..seq.iter().position(|&c| c == 0).unwrap_or(seq.len())])
        .collect();
    if rules.is_empty() || infos.len() < 2 {
        return;
    }
    let input = std::mem::take(infos);
    let count = input.len();
    let mut out: Vec<Info> = Vec::with_capacity(count + 2);
    let mut k = 0;
    while k + 1 < count {
        let matched = rules.iter().find(|seq| {
            k + seq.len() <= count && seq.iter().zip(&input[k..]).all(|(&c, i)| i.codepoint == c)
        });
        if let Some(seq) = matched {
            for i in &input[k..k + seq.len() - 1] {
                out.push(*i);
            }
            let last = input[k + seq.len() - 1];
            // The dotted circle copies the following character's properties.
            let mut dc = last;
            dc.codepoint = 0x25CC;
            dc.continuation = false;
            out.push(dc);
            out.push(last);
            k += seq.len();
        } else {
            out.push(input[k]);
            k += 1;
        }
    }
    out.extend_from_slice(&input[k..]);
    *infos = out;
}
