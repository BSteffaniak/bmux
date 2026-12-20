//! Arabic-style cursive joining: joining types, the joining state machine (with Syriac
//! Alaph `fin2` / `fin3` / `med2` forms) and the Arabic shaper's features.
//!
//! Covers Arabic, Syriac, N'Ko, Mongolian, Mandaic, Manichaean, Psalter Pahlavi, Hanifi
//! Rohingya, Sogdian and other joining scripts.

use super::Script;
use super::buffer::{Info, merge_clusters};
use super::joining_table::JOINING;
use super::map::{MapBuilder, Pause, flags};
use super::plan::Plan;
use crate::reader::Tag;

/// Unicode `Joining_Type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoiningType {
    /// Non-joining.
    U,
    /// Join-causing (ZWJ, tatweel).
    C,
    /// Dual-joining.
    D,
    /// Left-joining.
    L,
    /// Right-joining.
    R,
    /// Transparent (marks and most format characters).
    T,
}

/// The joining type of `cp`.
#[must_use]
pub fn joining_type(cp: u32) -> JoiningType {
    JOINING
        .binary_search_by(|&(a, b, _)| {
            if cp < a {
                std::cmp::Ordering::Greater
            } else if cp > b {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .map_or(JoiningType::U, |i| JOINING[i].2)
}

/// The positional form chosen for a character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// No form feature applies.
    None,
    /// Isolated (`isol`).
    Isolated,
    /// Final (`fina`).
    Final,
    /// Syriac Alaph final after a non-joining character (`fin2`).
    Final2,
    /// Syriac Alaph final after Dalath / Rish (`fin3`).
    Final3,
    /// Medial (`medi`).
    Medial,
    /// Syriac Alaph medial (`med2`).
    Medial2,
    /// Initial (`init`).
    Initial,
}

impl Form {
    /// The feature tag of the form.
    #[must_use]
    pub const fn tag(self) -> Option<[u8; 4]> {
        match self {
            Self::None => None,
            Self::Isolated => Some(*b"isol"),
            Self::Final => Some(*b"fina"),
            Self::Final2 => Some(*b"fin2"),
            Self::Final3 => Some(*b"fin3"),
            Self::Medial => Some(*b"medi"),
            Self::Medial2 => Some(*b"med2"),
            Self::Initial => Some(*b"init"),
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Isolated => 0,
            Self::Final => 1,
            Self::Final2 => 2,
            Self::Final3 => 3,
            Self::Medial => 4,
            Self::Medial2 => 5,
            Self::Initial => 6,
            Self::None => 7,
        }
    }
}

/// State machine column: U, L, R, D (and C), Alaph, Dalath / Rish; `None` is transparent.
fn column(cp: u32) -> Option<usize> {
    if cp == 0x0710 {
        return Some(4);
    }
    if matches!(cp, 0x0715 | 0x0716 | 0x072A | 0x072F) {
        return Some(5);
    }
    match joining_type(cp) {
        JoiningType::T => None,
        JoiningType::U => Some(0),
        JoiningType::L => Some(1),
        JoiningType::R => Some(2),
        JoiningType::D | JoiningType::C => Some(3),
    }
}

use Form::{Final as FINA, Final2 as FIN2, Final3 as FIN3, Initial as INIT, Isolated as ISOL};
use Form::{Medial as MEDI, Medial2 as MED2, None as NONE};

/// `(prev_action, curr_action, next_state)` per state and column (`HarfBuzz`'s
/// `arabic_state_table`).
#[rustfmt::skip]
const STATE_TABLE: [[(Form, Form, u8); 6]; 7] = [
    // State 0: prev was U, not willing to join.
    [(NONE,NONE,0), (NONE,ISOL,2), (NONE,ISOL,1), (NONE,ISOL,2), (NONE,ISOL,1), (NONE,ISOL,6)],
    // State 1: prev was R or ISOL/ALAPH, not willing to join.
    [(NONE,NONE,0), (NONE,ISOL,2), (NONE,ISOL,1), (NONE,ISOL,2), (NONE,FIN2,5), (NONE,ISOL,6)],
    // State 2: prev was D/L in ISOL form, willing to join.
    [(NONE,NONE,0), (NONE,ISOL,2), (INIT,FINA,1), (INIT,FINA,3), (INIT,FINA,4), (INIT,FINA,6)],
    // State 3: prev was D in FINA form, willing to join.
    [(NONE,NONE,0), (NONE,ISOL,2), (MEDI,FINA,1), (MEDI,FINA,3), (MEDI,FINA,4), (MEDI,FINA,6)],
    // State 4: prev was FINA ALAPH, not willing to join.
    [(NONE,NONE,0), (NONE,ISOL,2), (MED2,ISOL,1), (MED2,ISOL,2), (MED2,FIN2,5), (MED2,ISOL,6)],
    // State 5: prev was FIN2/FIN3 ALAPH, not willing to join.
    [(NONE,NONE,0), (NONE,ISOL,2), (ISOL,ISOL,1), (ISOL,ISOL,2), (ISOL,FIN2,5), (ISOL,ISOL,6)],
    // State 6: prev was DALATH/RISH, not willing to join.
    [(NONE,NONE,0), (NONE,ISOL,2), (NONE,ISOL,1), (NONE,ISOL,2), (NONE,FIN3,5), (NONE,ISOL,6)],
];

/// Assign forms to code points in logical order.
#[must_use]
pub fn forms(codepoints: &[u32]) -> Vec<Form> {
    let mut out = vec![Form::None; codepoints.len()];
    let mut prev: Option<usize> = None;
    let mut state = 0usize;
    for (i, &cp) in codepoints.iter().enumerate() {
        let Some(col) = column(cp) else {
            continue;
        };
        let (prev_action, curr_action, next) = STATE_TABLE[state][col];
        if prev_action != Form::None
            && let Some(p) = prev
        {
            out[p] = prev_action;
        }
        out[i] = curr_action;
        prev = Some(i);
        state = usize::from(next);
    }
    out
}

const FEATURES: [[u8; 4]; 7] = [
    *b"isol", *b"fina", *b"fin2", *b"fin3", *b"medi", *b"med2", *b"init",
];

/// The Arabic shaper's features.
pub fn collect_features(map: &mut MapBuilder, script: Script, has_feature: &dyn Fn(Tag) -> bool) {
    map.enable_feature(Tag::new(b"stch"), 0);
    map.add_gsub_pause(Pause::None);
    map.enable_feature(Tag::new(b"ccmp"), flags::MANUAL_ZWJ);
    map.enable_feature(Tag::new(b"locl"), flags::MANUAL_ZWJ);
    map.add_gsub_pause(Pause::None);
    for f in FEATURES {
        let syriac = matches!(&f, b"fin2" | b"fin3" | b"med2");
        let fallback = if script == Script::ARABIC && !syriac {
            flags::HAS_FALLBACK
        } else {
            0
        };
        map.add_feature(Tag(f), flags::MANUAL_ZWJ | fallback, 1);
        map.add_gsub_pause(Pause::None);
    }
    map.add_gsub_pause(Pause::None);
    map.enable_feature(Tag::new(b"rlig"), flags::MANUAL_ZWJ | flags::HAS_FALLBACK);
    if script == Script::ARABIC {
        map.add_gsub_pause(Pause::None);
    }
    map.enable_feature(Tag::new(b"calt"), flags::MANUAL_ZWJ);
    if !has_feature(Tag::new(b"rclt")) {
        map.add_gsub_pause(Pause::None);
    }
    map.enable_feature(Tag::new(b"liga"), flags::MANUAL_ZWJ);
    map.enable_feature(Tag::new(b"clig"), flags::MANUAL_ZWJ);
    map.enable_feature(Tag::new(b"mset"), flags::MANUAL_ZWJ);
}

/// The positional feature masks.
#[derive(Debug, Clone, Copy, Default)]
pub struct ArabicPlan {
    masks: [u32; 8],
}

impl ArabicPlan {
    /// Masks from the compiled map.
    #[must_use]
    pub fn new(plan: &Plan<'_>) -> Self {
        let mut masks = [0; 8];
        for (m, f) in masks.iter_mut().zip(FEATURES) {
            *m = plan.map.one_mask(Tag(f));
        }
        Self { masks }
    }

    /// Run the joining state machine and set each character's form mask.
    pub fn setup_masks(&self, infos: &mut [Info], script: Script) {
        let cps: Vec<u32> = infos.iter().map(|i| i.codepoint).collect();
        let mut actions: Vec<Form> = forms(&cps);
        if script.0 == *b"Mong" {
            // Free variation selectors take their base's form.
            for i in 1..infos.len() {
                if matches!(infos[i].codepoint, 0x180B..=0x180D | 0x180F) {
                    actions[i] = actions[i - 1];
                }
            }
        }
        for (info, action) in infos.iter_mut().zip(actions) {
            info.mask |= self.masks[action.index()];
        }
    }
}

/// Modifier combining marks (UAX #53) that move before other marks of their class.
const MODIFIER_COMBINING_MARKS: [u32; 14] = [
    0x0654, 0x0655, 0x0658, 0x06DC, 0x06E3, 0x06E7, 0x06E8, 0x08CA, 0x08CB, 0x08CD, 0x08CE, 0x08CF,
    0x08D3, 0x08F3,
];

/// Move modifier combining marks of classes 220 / 230 to the start of the mark sequence.
pub fn reorder_marks(info: &mut [Info], start: usize, end: usize) {
    let mut start = start;
    let mut i = start;
    for cc in [220u8, 230] {
        while i < end && info[i].ccc < cc {
            i += 1;
        }
        if i == end {
            break;
        }
        if info[i].ccc > cc {
            continue;
        }
        let mut j = i;
        while j < end && info[j].ccc == cc && MODIFIER_COMBINING_MARKS.contains(&info[j].codepoint)
        {
            j += 1;
        }
        if i == j {
            continue;
        }
        merge_clusters(info, start, j);
        info[start..j].rotate_right(j - i);
        let new_start = start + j - i;
        let new_cc = if cc == 220 { 25 } else { 26 };
        while start < new_start {
            info[start].ccc = new_cc;
            start += 1;
        }
        i = j;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joining_types_come_from_unicode_data() {
        assert_eq!(joining_type(0x0628), JoiningType::D); // beh
        assert_eq!(joining_type(0x0627), JoiningType::R); // alef
        assert_eq!(joining_type(0x064E), JoiningType::T); // fatha
        assert_eq!(joining_type(0x0640), JoiningType::C); // tatweel
        assert_eq!(joining_type(0x200D), JoiningType::C); // ZWJ
        assert_eq!(joining_type(0x0041), JoiningType::U);
        assert_eq!(joining_type(0x0301), JoiningType::T);
    }

    #[test]
    fn forms_follow_joining_rules() {
        // beh beh beh: init medi fina.
        assert_eq!(
            forms(&[0x0628, 0x0628, 0x0628]),
            vec![Form::Initial, Form::Medial, Form::Final]
        );
        // alef beh: alef does not join forward, so beh is isolated.
        assert_eq!(
            forms(&[0x0627, 0x0628]),
            vec![Form::Isolated, Form::Isolated]
        );
        // beh + fatha + alef: transparent mark is skipped.
        assert_eq!(
            forms(&[0x0628, 0x064E, 0x0627]),
            vec![Form::Initial, Form::None, Form::Final]
        );
        // ZWNJ breaks joining.
        assert_eq!(
            forms(&[0x0628, 0x200C, 0x0628]),
            vec![Form::Isolated, Form::None, Form::Isolated]
        );
    }

    #[test]
    fn syriac_alaph_takes_fin2_fin3_and_med2() {
        // Beth Alaph: Alaph joins (final).
        assert_eq!(forms(&[0x0712, 0x0710]), vec![Form::Initial, Form::Final]);
        // Alaph after a non-joining Alaph: fin2.
        assert_eq!(forms(&[0x0710, 0x0710]), vec![Form::Isolated, Form::Final2]);
        // Alaph after Dalath: fin3.
        assert_eq!(forms(&[0x0715, 0x0710]), vec![Form::Isolated, Form::Final3]);
        // Beth Alaph Beth: the joined Alaph becomes med2.
        assert_eq!(
            forms(&[0x0712, 0x0710, 0x0712]),
            vec![Form::Initial, Form::Medial2, Form::Isolated]
        );
    }
}
