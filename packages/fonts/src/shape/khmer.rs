//! The Khmer shaping model: syllables, Coeng Ro and pre-base vowel reordering, the
//! `pref` / `blwf` / `abvf` / `pstf` / `cfar` stage and the presentation features.

use super::buffer::{Info, merge_clusters, syllables};
use super::indic::cat;
use super::map::{MapBuilder, Pause, flags};
use super::plan::{Plan, ShaperData};
use super::syllable::{self, Re, alt, any, opt, seq, set, star};
use super::unicode;
use crate::face::Face;
use crate::reader::Tag;
use std::sync::OnceLock;

const CONSONANT_SYLLABLE: u8 = 0;
const BROKEN_CLUSTER: u8 = 1;
const NON_KHMER_CLUSTER: u8 = 2;

fn machine() -> &'static [(Re, u8)] {
    static MACHINE: OnceLock<Vec<(Re, u8)>> = OnceLock::new();
    MACHINE.get_or_init(|| {
        use cat::{
            C, DOTTEDCIRCLE, H, PLACEHOLDER, RA, ROBATIC, V, VABV, VBLW, VPRE, VPST, XGROUP,
            YGROUP, ZWJ, ZWNJ,
        };
        let c = || set(&[C, RA, V]);
        let cn = || {
            seq(vec![
                c(),
                opt(seq(vec![opt(set(&[ZWJ, ZWNJ])), set(&[ROBATIC])])),
            ])
        };
        let joiner = || set(&[ZWJ, ZWNJ]);
        let xgroup = || star(seq(vec![star(joiner()), set(&[XGROUP])]));
        let ygroup = || star(set(&[YGROUP]));
        let matra_group = || {
            seq(vec![
                opt(set(&[VPRE])),
                xgroup(),
                opt(set(&[VBLW])),
                xgroup(),
                opt(seq(vec![opt(joiner()), set(&[VABV])])),
                xgroup(),
                opt(set(&[VPST])),
            ])
        };
        let syllable_tail = || {
            seq(vec![
                xgroup(),
                matra_group(),
                xgroup(),
                opt(seq(vec![set(&[H]), c()])),
                ygroup(),
            ])
        };
        let broken_cluster = || {
            seq(vec![
                opt(set(&[ROBATIC])),
                star(seq(vec![set(&[H]), cn()])),
                alt(vec![set(&[H]), syllable_tail()]),
            ])
        };
        let consonant_syllable = seq(vec![
            alt(vec![cn(), set(&[PLACEHOLDER, DOTTEDCIRCLE])]),
            broken_cluster(),
        ]);
        vec![
            (consonant_syllable, CONSONANT_SYLLABLE),
            (broken_cluster(), BROKEN_CLUSTER),
            (any(), NON_KHMER_CLUSTER),
        ]
    })
}

const FEATURES: [([u8; 4], u16); 9] = [
    (*b"pref", flags::MANUAL_JOINERS | flags::PER_SYLLABLE),
    (*b"blwf", flags::MANUAL_JOINERS | flags::PER_SYLLABLE),
    (*b"abvf", flags::MANUAL_JOINERS | flags::PER_SYLLABLE),
    (*b"pstf", flags::MANUAL_JOINERS | flags::PER_SYLLABLE),
    (*b"cfar", flags::MANUAL_JOINERS | flags::PER_SYLLABLE),
    (*b"pres", flags::GLOBAL | flags::MANUAL_JOINERS),
    (*b"abvs", flags::GLOBAL | flags::MANUAL_JOINERS),
    (*b"blws", flags::GLOBAL | flags::MANUAL_JOINERS),
    (*b"psts", flags::GLOBAL | flags::MANUAL_JOINERS),
];
const PREF: usize = 0;
const BLWF: usize = 1;
const ABVF: usize = 2;
const PSTF: usize = 3;
const CFAR: usize = 4;
const BASIC_FEATURES: usize = 5;

/// The Khmer shaper's features and pauses.
pub fn collect_features(map: &mut MapBuilder) {
    map.add_gsub_pause(Pause::KhmerSetupSyllables);
    map.add_gsub_pause(Pause::KhmerReorder);
    map.enable_feature(Tag::new(b"locl"), flags::PER_SYLLABLE);
    map.enable_feature(Tag::new(b"ccmp"), flags::PER_SYLLABLE);
    for &(tag, f) in &FEATURES[..BASIC_FEATURES] {
        map.add_feature(Tag(tag), f, 1);
    }
    map.add_gsub_pause(Pause::ClearSyllables);
    for &(tag, f) in &FEATURES[BASIC_FEATURES..] {
        map.add_feature(Tag(tag), f, 1);
    }
}

/// Khmer enables `clig` and disables `liga`.
pub fn override_features(map: &mut MapBuilder) {
    map.enable_feature(Tag::new(b"clig"), 0);
    map.disable_feature(Tag::new(b"liga"));
}

/// The basic-feature masks.
#[derive(Debug, Clone, Copy, Default)]
pub struct KhmerPlan {
    masks: [u32; 9],
}

impl KhmerPlan {
    /// Masks from the compiled map.
    #[must_use]
    pub fn new(plan: &Plan<'_>) -> Self {
        let mut masks = [0; 9];
        for (m, (tag, f)) in masks.iter_mut().zip(FEATURES) {
            *m = if f & flags::GLOBAL != 0 {
                0
            } else {
                plan.map.one_mask(Tag(tag))
            };
        }
        Self { masks }
    }
}

/// Set each character's category.
pub fn setup_masks(infos: &mut [Info]) {
    for info in infos {
        info.cat = unicode::indic_properties(info.codepoint).0;
    }
}

/// Find syllables.
pub fn setup_syllables(infos: &mut [Info]) {
    let cats: Vec<u8> = infos.iter().map(|i| i.cat).collect();
    let runs = syllable::scan(machine(), &cats);
    syllable::assign(infos, &runs);
}

/// Insert dotted circles and reorder each syllable.
pub fn reorder(plan: &Plan<'_>, face: &Face<'_>, infos: &mut Vec<Info>) {
    let ShaperData::Khmer(kp) = &plan.data else {
        return;
    };
    syllable::insert_dotted_circles(face, infos, BROKEN_CLUSTER, cat::DOTTEDCIRCLE, None, None);
    for (start, end) in syllables(infos) {
        if matches!(
            infos[start].syllable & 0x0F,
            CONSONANT_SYLLABLE | BROKEN_CLUSTER
        ) {
            reorder_consonant_syllable(kp, infos, start, end);
        }
    }
}

fn reorder_consonant_syllable(kp: &KhmerPlan, info: &mut [Info], start: usize, end: usize) {
    let mask = kp.masks[BLWF] | kp.masks[ABVF] | kp.masks[PSTF];
    for i in &mut info[start + 1..end] {
        i.mask |= mask;
    }
    let mut num_coengs = 0;
    for i in start + 1..end {
        if info[i].cat == cat::H && num_coengs <= 2 && i + 1 < end {
            num_coengs += 1;
            if info[i + 1].cat == cat::RA {
                // Coeng Ro moves to the front and takes `pref`.
                info[i].mask |= kp.masks[PREF];
                info[i + 1].mask |= kp.masks[PREF];
                merge_clusters(info, start, i + 2);
                let (t0, t1) = (info[i], info[i + 1]);
                info.copy_within(start..i, start + 2);
                info[start] = t0;
                info[start + 1] = t1;
                if kp.masks[CFAR] != 0 {
                    for j in &mut info[i + 2..end] {
                        j.mask |= kp.masks[CFAR];
                    }
                }
                num_coengs = 2;
            }
        } else if info[i].cat == cat::VPRE {
            // Pre-base vowels move to the front.
            merge_clusters(info, start, i + 1);
            let t = info[i];
            info.copy_within(start..i, start + 1);
            info[start] = t;
        }
    }
}
