//! The Myanmar shaping model (`mym2`): syllables, Kinzi, medial Ra and pre-base vowel
//! reordering, the basic features one stage at a time and the presentation features.

use super::buffer::{Info, sort_merging, syllables};
use super::indic::{cat, pos};
use super::map::{MapBuilder, Pause, flags};
use super::syllable::{self, Re, alt, any, opt, plus, seq, set, star};
use super::unicode;
use crate::face::Face;
use crate::reader::Tag;
use std::sync::OnceLock;

const CONSONANT_SYLLABLE: u8 = 0;
const BROKEN_CLUSTER: u8 = 1;
const NON_MYANMAR_CLUSTER: u8 = 2;

// Myanmar names for shared categories.
const IV: u8 = cat::V;
const DB: u8 = cat::N;
const GB: u8 = cat::PLACEHOLDER;

fn machine() -> &'static [(Re, u8)] {
    static MACHINE: OnceLock<Vec<(Re, u8)>> = OnceLock::new();
    MACHINE.get_or_init(|| {
        use cat::{
            A, AS, C, CS, DOTTEDCIRCLE, H, MH, ML, MR, MW, MY, PT, RA, SM, SMPST, VABV, VBLW, VPRE,
            VPST, VS, ZWJ, ZWNJ,
        };
        let j = || set(&[ZWJ, ZWNJ]);
        let k = || seq(vec![set(&[RA]), set(&[AS]), set(&[H])]);
        let sm = || set(&[SM, SMPST]);
        let c = || set(&[C, RA]);
        let medial_group = || {
            seq(vec![
                opt(set(&[MY])),
                opt(set(&[AS])),
                opt(set(&[MR])),
                opt(seq(vec![
                    alt(vec![
                        seq(vec![set(&[MW]), opt(set(&[MH])), opt(set(&[ML]))]),
                        seq(vec![set(&[MH]), opt(set(&[ML]))]),
                        set(&[ML]),
                    ]),
                    opt(set(&[AS])),
                ])),
            ])
        };
        let main_vowel_group = || {
            seq(vec![
                star(seq(vec![set(&[VPRE]), opt(set(&[VS]))])),
                star(set(&[VABV])),
                star(set(&[VBLW])),
                star(set(&[A])),
                opt(seq(vec![set(&[DB]), opt(set(&[AS]))])),
            ])
        };
        let post_vowel_group = || {
            seq(vec![
                set(&[VPST]),
                opt(set(&[MH])),
                opt(set(&[ML])),
                star(set(&[AS])),
                star(set(&[VABV])),
                star(set(&[A])),
                opt(seq(vec![set(&[DB]), opt(set(&[AS]))])),
            ])
        };
        let tone_group = || {
            alt(vec![
                sm(),
                seq(vec![
                    set(&[PT]),
                    star(set(&[A])),
                    opt(set(&[DB])),
                    opt(set(&[AS])),
                ]),
            ])
        };
        let complex_syllable_tail = || {
            seq(vec![
                star(set(&[AS])),
                medial_group(),
                main_vowel_group(),
                star(post_vowel_group()),
                star(tone_group()),
                opt(j()),
            ])
        };
        let syllable_tail = || {
            seq(vec![
                star(seq(vec![set(&[H]), set(&[C, RA, IV]), opt(set(&[VS]))])),
                alt(vec![set(&[H]), complex_syllable_tail()]),
            ])
        };
        let consonant_syllable = seq(vec![
            opt(alt(vec![k(), set(&[CS])])),
            alt(vec![c(), set(&[IV, GB, DOTTEDCIRCLE])]),
            opt(set(&[VS])),
            syllable_tail(),
        ]);
        let broken_cluster = seq(vec![opt(k()), opt(set(&[VS])), syllable_tail()]);
        let _ = plus;
        vec![
            (consonant_syllable, CONSONANT_SYLLABLE),
            (alt(vec![j(), set(&[SMPST])]), NON_MYANMAR_CLUSTER),
            (broken_cluster, BROKEN_CLUSTER),
            (any(), NON_MYANMAR_CLUSTER),
        ]
    })
}

/// The Myanmar shaper's features and pauses.
pub fn collect_features(map: &mut MapBuilder) {
    map.add_gsub_pause(Pause::MyanmarSetupSyllables);
    map.enable_feature(Tag::new(b"locl"), flags::PER_SYLLABLE);
    map.enable_feature(Tag::new(b"ccmp"), flags::PER_SYLLABLE);
    map.add_gsub_pause(Pause::MyanmarReorder);
    for tag in [b"rphf", b"pref", b"blwf", b"pstf"] {
        map.enable_feature(Tag::new(tag), flags::MANUAL_ZWJ | flags::PER_SYLLABLE);
        map.add_gsub_pause(Pause::None);
    }
    map.add_gsub_pause(Pause::ClearSyllables);
    for tag in [b"pres", b"abvs", b"blws", b"psts"] {
        map.enable_feature(Tag::new(tag), flags::MANUAL_ZWJ);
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

const fn is_consonant(info: &Info) -> bool {
    !info.ligated()
        && matches!(
            info.cat,
            cat::C | cat::CS | cat::RA | IV | GB | cat::DOTTEDCIRCLE
        )
}

/// Insert dotted circles and reorder each syllable.
pub fn reorder(face: &Face<'_>, infos: &mut Vec<Info>) {
    syllable::insert_dotted_circles(face, infos, BROKEN_CLUSTER, cat::DOTTEDCIRCLE, None, None);
    for (start, end) in syllables(infos) {
        if matches!(
            infos[start].syllable & 0x0F,
            CONSONANT_SYLLABLE | BROKEN_CLUSTER
        ) {
            reorder_consonant_syllable(infos, start, end);
        }
    }
}

fn reorder_consonant_syllable(info: &mut [Info], start: usize, end: usize) {
    let mut base = end;
    let mut has_reph = false;
    let mut limit = start;
    if start + 3 <= end
        && info[start].cat == cat::RA
        && info[start + 1].cat == cat::AS
        && info[start + 2].cat == cat::H
    {
        limit += 3;
        base = start;
        has_reph = true;
    }
    if !has_reph {
        base = limit;
    }
    if let Some(i) = (limit..end).find(|&i| is_consonant(&info[i])) {
        base = i;
    }

    let mut i = start;
    while i < start + if has_reph { 3 } else { 0 } {
        info[i].aux = pos::AFTER_MAIN;
        i += 1;
    }
    while i < base {
        info[i].aux = pos::PRE_C;
        i += 1;
    }
    if i < end {
        info[i].aux = pos::BASE_C;
        i += 1;
    }
    let mut p = pos::AFTER_MAIN;
    while i < end {
        let c = info[i].cat;
        if c == cat::MR {
            info[i].aux = pos::PRE_C;
        } else if c == cat::VPRE {
            info[i].aux = pos::PRE_M;
        } else if c == cat::VS {
            info[i].aux = info[i - 1].aux;
        } else if p == pos::AFTER_MAIN && c == cat::VBLW {
            p = pos::BELOW_C;
            info[i].aux = p;
        } else if p == pos::BELOW_C && c == cat::A {
            info[i].aux = pos::BEFORE_SUB;
        } else if p == pos::BELOW_C && c == cat::VBLW {
            info[i].aux = p;
        } else if p == pos::BELOW_C && c != cat::A {
            p = pos::AFTER_SUB;
            info[i].aux = p;
        } else {
            info[i].aux = p;
        }
        i += 1;
    }
    sort_merging(info, start, end, |x| x.aux);

    // Flip a left-matra sequence back to logical order.
    let mut first_left_matra = end;
    let mut last_left_matra = end;
    for (i, x) in info.iter().enumerate().take(end).skip(start) {
        if x.aux == pos::PRE_M {
            if first_left_matra == end {
                first_left_matra = i;
            }
            last_left_matra = i;
        }
    }
    if first_left_matra < last_left_matra {
        info[first_left_matra..=last_left_matra].reverse();
        let mut from = first_left_matra;
        for j in first_left_matra..=last_left_matra {
            if info[j].cat == cat::VPRE {
                info[from..=j].reverse();
                from = j + 1;
            }
        }
    }
}
