//! Hangul: compose jamo sequences into precomposed syllables when the font has them,
//! otherwise decompose and apply the `ljmo` / `vjmo` / `tjmo` jamo features; move tone
//! marks before their syllable.

use super::buffer::{Info, merge_out_clusters};
use super::map::MapBuilder;
use super::plan::Plan;
use crate::face::Face;
use crate::reader::Tag;

const FEATURES: [[u8; 4]; 3] = [*b"ljmo", *b"vjmo", *b"tjmo"];
const LJMO: u8 = 1;
const VJMO: u8 = 2;
const TJMO: u8 = 3;

const L_BASE: u32 = 0x1100;
const V_BASE: u32 = 0x1161;
const T_BASE: u32 = 0x11A7;
const L_COUNT: u32 = 19;
const V_COUNT: u32 = 21;
const T_COUNT: u32 = 28;
const S_BASE: u32 = 0xAC00;
const N_COUNT: u32 = V_COUNT * T_COUNT;
const S_COUNT: u32 = L_COUNT * N_COUNT;

const fn is_combining_l(u: u32) -> bool {
    u >= L_BASE && u < L_BASE + L_COUNT
}
const fn is_combining_v(u: u32) -> bool {
    u >= V_BASE && u < V_BASE + V_COUNT
}
const fn is_combining_t(u: u32) -> bool {
    u > T_BASE && u < T_BASE + T_COUNT
}
const fn is_combined_s(u: u32) -> bool {
    u >= S_BASE && u < S_BASE + S_COUNT
}
const fn is_l(u: u32) -> bool {
    matches!(u, 0x1100..=0x115F | 0xA960..=0xA97C)
}
const fn is_v(u: u32) -> bool {
    matches!(u, 0x1160..=0x11A7 | 0xD7B0..=0xD7C6)
}
const fn is_t(u: u32) -> bool {
    matches!(u, 0x11A8..=0x11FF | 0xD7CB..=0xD7FB)
}
const fn is_tone(u: u32) -> bool {
    matches!(u, 0x302E..=0x302F)
}

/// The Hangul shaper's features.
pub fn collect_features(map: &mut MapBuilder) {
    for f in FEATURES {
        map.add_feature(Tag(f), 0, 1);
    }
}

/// Hangul does not apply `calt` (some fonts put all jamo lookups there).
pub fn override_features(map: &mut MapBuilder) {
    map.disable_feature(Tag::new(b"calt"));
}

/// The jamo feature masks.
#[derive(Debug, Clone, Copy, Default)]
pub struct HangulPlan {
    masks: [u32; 4],
}

impl HangulPlan {
    /// Masks from the compiled map.
    #[must_use]
    pub fn new(plan: &Plan<'_>) -> Self {
        let mut masks = [0; 4];
        for (m, f) in masks[1..].iter_mut().zip(FEATURES) {
            *m = plan.map.one_mask(Tag(f));
        }
        Self { masks }
    }

    /// Set the jamo feature masks recorded by [`preprocess_text`].
    pub fn setup_masks(&self, infos: &mut [Info]) {
        for info in infos {
            info.mask |= self.masks[usize::from(info.aux.min(3))];
            info.aux = 0;
        }
    }
}

fn has_glyph(face: &Face<'_>, u: u32) -> bool {
    char::from_u32(u).is_some_and(|c| face.glyph_index(c) != 0)
}

fn is_zero_width(face: &Face<'_>, u: u32) -> bool {
    char::from_u32(u)
        .map(|c| face.glyph_index(c))
        .is_some_and(|g| g != 0 && face.advance(g) == 0.0)
}

/// Replace `n` input records starting at `k` with `cps` (cluster and mask of the first).
fn replace(out: &mut Vec<Info>, input: &[Info], k: usize, n: usize, cps: &[u32]) {
    let cluster = input[k..k + n].iter().map(|i| i.cluster).min().unwrap_or(0);
    for &cp in cps {
        let mut info = input[k];
        info.cluster = cluster;
        info.codepoint = cp;
        info.set_unicode_props();
        out.push(info);
    }
}

/// Compose or decompose syllables and record jamo features.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)] // HarfBuzz's preprocess_text_hangul with Unicode's L / V / T / S names.
pub fn preprocess_text(face: &Face<'_>, infos: &mut Vec<Info>) {
    let mut input = std::mem::take(infos);
    let count = input.len();
    let mut out: Vec<Info> = Vec::with_capacity(count);
    // Extent of the most recent syllable in `out` (valid when start < end).
    let (mut start, mut end) = (0usize, 0usize);
    let mut k = 0;
    while k < count {
        let u = input[k].codepoint;
        if is_tone(u) {
            if start < end && end == out.len() {
                out.push(input[k]);
                k += 1;
                if !is_zero_width(face, u) {
                    let (head, rest) = input.split_at_mut(k);
                    let _ = head;
                    merge_out_clusters(&mut out, rest, start, end + 1);
                    let tone = out[end];
                    out.copy_within(start..end, start + 1);
                    out[start] = tone;
                }
            } else {
                if has_glyph(face, 0x25CC) {
                    let chars = if is_zero_width(face, u) {
                        [0x25CC, u]
                    } else {
                        [u, 0x25CC]
                    };
                    replace(&mut out, &input, k, 1, &chars);
                } else {
                    out.push(input[k]);
                }
                k += 1;
            }
            start = out.len();
            end = out.len();
            continue;
        }
        start = out.len();
        if is_l(u) && k + 1 < count {
            let l = u;
            let v = input[k + 1].codepoint;
            if is_v(v) {
                let mut t = 0;
                let mut tindex = 0;
                if k + 2 < count {
                    t = input[k + 2].codepoint;
                    if is_t(t) {
                        tindex = t.wrapping_sub(T_BASE);
                    } else {
                        t = 0;
                    }
                }
                if is_combining_l(l) && is_combining_v(v) && (t == 0 || is_combining_t(t)) {
                    let s = S_BASE + (l - L_BASE) * N_COUNT + (v - V_BASE) * T_COUNT + tindex;
                    if has_glyph(face, s) {
                        let n = if t == 0 { 2 } else { 3 };
                        replace(&mut out, &input, k, n, &[s]);
                        k += n;
                        end = start + 1;
                        continue;
                    }
                }
                let mut a = input[k];
                a.aux = LJMO;
                out.push(a);
                let mut b = input[k + 1];
                b.aux = VJMO;
                out.push(b);
                k += 2;
                if t != 0 {
                    let mut c = input[k];
                    c.aux = TJMO;
                    out.push(c);
                    k += 1;
                    end = start + 3;
                } else {
                    end = start + 2;
                }
                let (_, rest) = input.split_at_mut(k);
                merge_out_clusters(&mut out, rest, start, end);
                continue;
            }
        } else if is_combined_s(u) {
            let s = u;
            let has = has_glyph(face, s);
            let lindex = (s - S_BASE) / N_COUNT;
            let nindex = (s - S_BASE) % N_COUNT;
            let vindex = nindex / T_COUNT;
            let tindex = nindex % T_COUNT;
            if tindex == 0 && k + 1 < count && is_combining_t(input[k + 1].codepoint) {
                let new_s = s + input[k + 1].codepoint - T_BASE;
                if has_glyph(face, new_s) {
                    replace(&mut out, &input, k, 2, &[new_s]);
                    k += 2;
                    end = start + 1;
                    continue;
                }
            }
            if !has || (tindex == 0 && k + 1 < count && is_t(input[k + 1].codepoint)) {
                let decomposed = [L_BASE + lindex, V_BASE + vindex, T_BASE + tindex];
                if has_glyph(face, decomposed[0])
                    && has_glyph(face, decomposed[1])
                    && (tindex == 0 || has_glyph(face, decomposed[2]))
                {
                    let mut s_len = if tindex == 0 { 2 } else { 3 };
                    replace(&mut out, &input, k, 1, &decomposed[..s_len]);
                    k += 1;
                    if has && tindex == 0 {
                        out.push(input[k]);
                        k += 1;
                        s_len += 1;
                    }
                    end = start + s_len;
                    out[start].aux = LJMO;
                    out[start + 1].aux = VJMO;
                    if start + 2 < end {
                        out[start + 2].aux = TJMO;
                    }
                    let (_, rest) = input.split_at_mut(k);
                    merge_out_clusters(&mut out, rest, start, end);
                    continue;
                }
            }
            if has {
                end = start + 1;
            }
        }
        out.push(input[k]);
        k += 1;
    }
    *infos = out;
}
