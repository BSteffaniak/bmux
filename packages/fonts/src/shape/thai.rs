//! Thai and Lao: Sara Am decomposition with Nikhahit reordering, and the PUA fallback
//! shaping for Thai fonts without OpenType Thai tables.

use super::buffer::{Info, merge_out_clusters};
use super::plan::Plan;
use super::unicode::gc;
use crate::face::Face;

const fn is_sara_am(cp: u32) -> bool {
    cp & !0x0080 == 0x0E33
}

const fn is_above_base_mark(cp: u32) -> bool {
    matches!(cp & !0x0080, 0x0E34..=0x0E37 | 0x0E47..=0x0E4E | 0x0E31 | 0x0E3B)
}

/// Decompose Sara Am into Nikhahit + Sara Aa, moving the Nikhahit back over above-base
/// marks; then, for Thai fonts without a Thai `GSUB` script, apply PUA fallback forms.
pub fn preprocess_text(plan: &Plan<'_>, face: &Face<'_>, infos: &mut Vec<Info>) {
    let mut input = std::mem::take(infos);
    let mut out: Vec<Info> = Vec::with_capacity(input.len() + 4);
    for k in 0..input.len() {
        let cur = input[k];
        let u = cur.codepoint;
        if !is_sara_am(u) {
            out.push(cur);
            continue;
        }
        let mut nikhahit = cur;
        nikhahit.codepoint = u - 0x0E33 + 0x0E4D;
        nikhahit.set_unicode_props();
        nikhahit.continuation = true;
        nikhahit.gc = gc::NON_SPACING_MARK;
        let mut aa = cur;
        aa.codepoint = u - 1;
        aa.set_unicode_props();
        out.push(nikhahit);
        out.push(aa);
        let end = out.len();
        let mut start = end - 2;
        while start > 0 && is_above_base_mark(out[start - 1].codepoint) {
            start -= 1;
        }
        if start + 2 < end {
            merge_out_clusters(&mut out, &mut input[k + 1..], start, end);
            let t = out[end - 2];
            out.copy_within(start..end - 2, start + 1);
            out[start] = t;
        } else if start > 0 {
            merge_out_clusters(&mut out, &mut input[k + 1..], start - 1, end);
        }
    }
    *infos = out;
    if plan.script.0 == *b"Thai" && !plan.gsub_found() {
        pua_shape(face, infos);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Nop,
    /// Shift the mark down.
    Sd,
    /// Shift the mark left.
    Sl,
    /// Shift the mark down-left.
    Sdl,
    /// Remove the base's descender.
    Rd,
}

const fn consonant_type(u: u32) -> usize {
    match u {
        0x0E1B | 0x0E1D | 0x0E1F => 1, // AC
        0x0E0D | 0x0E10 => 2,          // RC
        0x0E0E | 0x0E0F => 3,          // DC
        0x0E01..=0x0E2E => 0,          // NC
        _ => 4,                        // not a consonant
    }
}

const fn mark_type(u: u32) -> Option<usize> {
    match u {
        0x0E31 | 0x0E34..=0x0E37 | 0x0E47 | 0x0E4D..=0x0E4E => Some(0), // AV
        0x0E38..=0x0E3A => Some(1),                                     // BV
        0x0E48..=0x0E4C => Some(2),                                     // T
        _ => None,
    }
}

fn pua(u: u32, action: Action, face: &Face<'_>) -> u32 {
    const SD: [(u32, u32, u32); 8] = [
        (0x0E48, 0xF70A, 0xF88B),
        (0x0E49, 0xF70B, 0xF88E),
        (0x0E4A, 0xF70C, 0xF891),
        (0x0E4B, 0xF70D, 0xF894),
        (0x0E4C, 0xF70E, 0xF897),
        (0x0E38, 0xF718, 0xF89B),
        (0x0E39, 0xF719, 0xF89C),
        (0x0E3A, 0xF71A, 0xF89D),
    ];
    const SDL: [(u32, u32, u32); 5] = [
        (0x0E48, 0xF705, 0xF88C),
        (0x0E49, 0xF706, 0xF88F),
        (0x0E4A, 0xF707, 0xF892),
        (0x0E4B, 0xF708, 0xF895),
        (0x0E4C, 0xF709, 0xF898),
    ];
    const SL: [(u32, u32, u32); 12] = [
        (0x0E48, 0xF713, 0xF88A),
        (0x0E49, 0xF714, 0xF88D),
        (0x0E4A, 0xF715, 0xF890),
        (0x0E4B, 0xF716, 0xF893),
        (0x0E4C, 0xF717, 0xF896),
        (0x0E31, 0xF710, 0xF884),
        (0x0E34, 0xF701, 0xF885),
        (0x0E35, 0xF702, 0xF886),
        (0x0E36, 0xF703, 0xF887),
        (0x0E37, 0xF704, 0xF888),
        (0x0E47, 0xF712, 0xF889),
        (0x0E4D, 0xF711, 0xF899),
    ];
    const RD: [(u32, u32, u32); 2] = [(0x0E0D, 0xF70F, 0xF89A), (0x0E10, 0xF700, 0xF89E)];
    let table: &[(u32, u32, u32)] = match action {
        Action::Nop => return u,
        Action::Sd => &SD,
        Action::Sdl => &SDL,
        Action::Sl => &SL,
        Action::Rd => &RD,
    };
    let has = |cp: u32| char::from_u32(cp).is_some_and(|c| face.glyph_index(c) != 0);
    for &(base, win, mac) in table {
        if base == u {
            if has(win) {
                return win;
            }
            if has(mac) {
                return mac;
            }
            break;
        }
    }
    u
}

fn pua_shape(face: &Face<'_>, infos: &mut [Info]) {
    use Action::{Nop, Rd, Sd, Sdl, Sl};
    const ABOVE_START: [usize; 5] = [0, 1, 0, 0, 3];
    const ABOVE: [[(Action, usize); 3]; 4] = [
        [(Nop, 3), (Nop, 0), (Sd, 3)],
        [(Sl, 2), (Nop, 1), (Sdl, 2)],
        [(Nop, 3), (Nop, 2), (Sl, 3)],
        [(Nop, 3), (Nop, 3), (Nop, 3)],
    ];
    const BELOW_START: [usize; 5] = [0, 0, 1, 2, 2];
    const BELOW: [[(Action, usize); 3]; 3] = [
        [(Nop, 0), (Nop, 2), (Nop, 0)],
        [(Nop, 1), (Rd, 2), (Nop, 1)],
        [(Nop, 2), (Sd, 2), (Nop, 2)],
    ];
    let mut above = ABOVE_START[4];
    let mut below = BELOW_START[4];
    let mut base = 0;
    for i in 0..infos.len() {
        let Some(mt) = mark_type(infos[i].codepoint) else {
            let ct = consonant_type(infos[i].codepoint);
            above = ABOVE_START[ct];
            below = BELOW_START[ct];
            base = i;
            continue;
        };
        let (a_action, a_next) = ABOVE[above][mt];
        let (b_action, b_next) = BELOW[below][mt];
        above = a_next;
        below = b_next;
        let action = if a_action == Nop { b_action } else { a_action };
        if action == Rd {
            infos[base].codepoint = pua(infos[base].codepoint, action, face);
        } else {
            infos[i].codepoint = pua(infos[i].codepoint, action, face);
        }
    }
}
