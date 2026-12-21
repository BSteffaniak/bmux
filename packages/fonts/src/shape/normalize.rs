//! Character normalization for shaping: decompose what the font cannot map, put marks in
//! canonical order, recompose what the font prefers composed (`HarfBuzz`'s three-round
//! `_hb_ot_shape_normalize`).
//!
//! The Unicode decomposition and composition data come from a [`Normalizer`]; this crate
//! does not carry it. Without one ([`NoNormalization`]), only shaper-specific
//! decompositions (Khmer split vowels) and compositions (Hebrew presentation forms) apply,
//! while canonical mark reordering always runs.

use super::buffer::{Info, merge_clusters, sort_merging};
use super::plan::{NormalizationMode, Plan, ShaperKind};
use super::{arabic, hebrew, unicode};
use crate::face::Face;

/// Unicode canonical decomposition and composition, supplied by a normalization crate.
///
/// The shaper calls [`decompose`](Self::decompose) for characters the font has no glyph
/// for (and for every character in the Indic-style shapers, which split two-part vowels),
/// and [`compose`](Self::compose) to recombine a base and mark when the font has the
/// composite.
pub trait Normalizer {
    /// The canonical decomposition of `ab`: `(a, b)`, with `b == 0` for a singleton.
    fn decompose(&self, ab: u32) -> Option<(u32, u32)>;

    /// The canonical primary composite of `a` followed by `b`.
    fn compose(&self, a: u32, b: u32) -> Option<u32>;

    /// The full canonical decomposition of `ab` (empty when it has none). Used when the
    /// one-step mapping goes through a composite [`decompose`](Self::decompose) cannot
    /// express, such as an excluded composite.
    fn decompose_all(&self, ab: u32) -> Vec<u32> {
        let _ = ab;
        Vec::new()
    }
}

/// A [`Normalizer`] with no data: nothing decomposes or composes.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoNormalization;

impl Normalizer for NoNormalization {
    fn decompose(&self, _ab: u32) -> Option<(u32, u32)> {
        None
    }

    fn compose(&self, _a: u32, _b: u32) -> Option<u32> {
        None
    }
}

/// Longest mark sequence sorted (longer ones are left as they are).
const MAX_COMBINING_MARKS: usize = 32;

struct Ctx<'p, 'a, 'f> {
    plan: &'p Plan<'a>,
    face: &'p Face<'f>,
    normalizer: &'p dyn Normalizer,
}

impl Ctx<'_, '_, '_> {
    fn glyph(&self, cp: u32) -> Option<u16> {
        char::from_u32(cp)
            .map(|c| self.face.glyph_index(c))
            .filter(|&g| g != 0)
    }

    fn decompose(&self, ab: u32) -> Option<(u32, u32)> {
        match self.plan.shaper {
            ShaperKind::Indic => {
                if matches!(ab, 0x0931 | 0x09DC | 0x09DD | 0x0B94) {
                    return None;
                }
            }
            ShaperKind::Khmer => {
                if matches!(ab, 0x17BE | 0x17BF | 0x17C0 | 0x17C4 | 0x17C5) {
                    return Some((0x17C1, ab));
                }
            }
            _ => {}
        }
        self.normalizer.decompose(ab)
    }

    fn compose(&self, a: u32, b: u32) -> Option<u32> {
        match self.plan.shaper {
            ShaperKind::Indic | ShaperKind::Khmer | ShaperKind::Use => {
                // Avoid recomposing split matras.
                if unicode::is_mark_category(unicode::general_category(a)) {
                    return None;
                }
                if self.plan.shaper == ShaperKind::Indic && a == 0x09AF && b == 0x09BC {
                    return Some(0x09DF);
                }
                self.normalizer.compose(a, b)
            }
            ShaperKind::Hebrew => self.normalizer.compose(a, b).or_else(|| {
                (!self.plan.has_gpos_mark)
                    .then(|| hebrew::compose(a, b))
                    .flatten()
            }),
            _ => self.normalizer.compose(a, b),
        }
    }

    fn output(out: &mut Vec<Info>, template: &Info, cp: u32, glyph: u16) {
        let mut info = *template;
        info.codepoint = cp;
        info.glyph = glyph;
        info.set_unicode_props();
        out.push(info);
    }

    /// Write the full decomposition of `ab` when the font has every piece.
    fn decompose_all_into(&self, out: &mut Vec<Info>, template: &Info, ab: u32) -> usize {
        if matches!(self.plan.shaper, ShaperKind::Indic)
            && matches!(ab, 0x0931 | 0x09DC | 0x09DD | 0x0B94)
        {
            return 0;
        }
        let pieces = self.normalizer.decompose_all(ab);
        if pieces.len() < 2 {
            return 0;
        }
        let glyphs: Option<Vec<u16>> = pieces.iter().map(|&p| self.glyph(p)).collect();
        let Some(glyphs) = glyphs else {
            return 0;
        };
        for (&p, g) in pieces.iter().zip(glyphs) {
            Self::output(out, template, p, g);
        }
        pieces.len()
    }

    /// Recursively decompose `ab`, writing the pieces; returns how many were written.
    fn decompose_into(
        &self,
        out: &mut Vec<Info>,
        template: &Info,
        shortest: bool,
        ab: u32,
    ) -> usize {
        let Some((a, b)) = self.decompose(ab) else {
            return self.decompose_all_into(out, template, ab);
        };
        let b_glyph = if b == 0 {
            None
        } else {
            match self.glyph(b) {
                Some(g) => Some(g),
                None => return 0,
            }
        };
        let a_glyph = self.glyph(a);
        if shortest && let Some(ag) = a_glyph {
            Self::output(out, template, a, ag);
            if let Some(bg) = b_glyph {
                Self::output(out, template, b, bg);
                return 2;
            }
            return 1;
        }
        let ret = self.decompose_into(out, template, shortest, a);
        if ret > 0 {
            if let Some(bg) = b_glyph {
                Self::output(out, template, b, bg);
                return ret + 1;
            }
            return ret;
        }
        if let Some(ag) = a_glyph {
            Self::output(out, template, a, ag);
            if let Some(bg) = b_glyph {
                Self::output(out, template, b, bg);
                return 2;
            }
            return 1;
        }
        0
    }

    fn decompose_current(&self, out: &mut Vec<Info>, info: &Info, shortest: bool) {
        let u = info.codepoint;
        let glyph = self.glyph(u);
        if shortest && let Some(g) = glyph {
            Self::output_mapped(out, info, g);
            return;
        }
        if self.decompose_into(out, info, shortest, u) > 0 {
            return;
        }
        if let Some(g) = glyph {
            Self::output_mapped(out, info, g);
            return;
        }
        if u == 0x2011
            && let Some(g) = self.glyph(0x2010)
        {
            Self::output_mapped(out, info, g);
            return;
        }
        Self::output_mapped(out, info, 0);
    }

    fn output_mapped(out: &mut Vec<Info>, info: &Info, glyph: u16) {
        let mut info = *info;
        info.glyph = glyph;
        out.push(info);
    }

    /// A cluster with a variation selector: use the variation sequence's glyph when the
    /// font has one, otherwise keep the selector as its own (ignorable) glyph.
    fn variation_cluster(&self, out: &mut Vec<Info>, infos: &[Info]) {
        let mut k = 0;
        while k < infos.len() {
            let cur = infos[k];
            if let Some(next) = infos.get(k + 1)
                && unicode::is_variation_selector(next.codepoint)
            {
                let variant = char::from_u32(cur.codepoint)
                    .zip(char::from_u32(next.codepoint))
                    .and_then(|(c, vs)| self.face.glyph_variant(c, vs));
                if let Some(g) = variant {
                    let mut merged = cur;
                    merged.glyph = g;
                    merged.cluster = cur.cluster.min(next.cluster);
                    out.push(merged);
                } else {
                    Self::output_mapped(out, &cur, self.glyph(cur.codepoint).unwrap_or(0));
                    Self::output_mapped(out, next, self.glyph(next.codepoint).unwrap_or(0));
                }
                k += 2;
                while k < infos.len() && unicode::is_variation_selector(infos[k].codepoint) {
                    Self::output_mapped(
                        out,
                        &infos[k],
                        self.glyph(infos[k].codepoint).unwrap_or(0),
                    );
                    k += 1;
                }
            } else {
                Self::output_mapped(out, &cur, self.glyph(cur.codepoint).unwrap_or(0));
                k += 1;
            }
        }
    }
}

/// Normalize `infos` for `plan` and map every character to a glyph.
#[allow(clippy::too_many_lines)] // The three rounds, in order.
pub fn normalize(
    plan: &Plan<'_>,
    face: &Face<'_>,
    normalizer: &dyn Normalizer,
    infos: &mut Vec<Info>,
) {
    if infos.is_empty() {
        return;
    }
    let ctx = Ctx {
        plan,
        face,
        normalizer,
    };
    let mode = plan.shaper.normalization_mode();
    let always_short_circuit = mode == NormalizationMode::None;
    let might_short_circuit =
        always_short_circuit || mode != NormalizationMode::ComposedDiacriticsNoShortCircuit;

    // Round 1: decompose.
    let input = std::mem::take(infos);
    let count = input.len();
    let mut out: Vec<Info> = Vec::with_capacity(count);
    let mut all_simple = true;
    let mut idx = 0;
    while idx < count {
        let mut end = idx + 1;
        while end < count && !input[end].is_unicode_mark() {
            end += 1;
        }
        if end < count {
            end -= 1; // Leave one base for the marks to cluster with.
        }
        for info in &input[idx..end] {
            ctx.decompose_current(&mut out, info, might_short_circuit);
        }
        idx = end;
        if idx == count {
            break;
        }
        all_simple = false;
        let mut end = idx + 1;
        while end < count && input[end].is_unicode_mark() {
            end += 1;
        }
        let cluster = &input[idx..end];
        if cluster
            .iter()
            .any(|i| unicode::is_variation_selector(i.codepoint))
        {
            ctx.variation_cluster(&mut out, cluster);
        } else {
            for info in cluster {
                ctx.decompose_current(&mut out, info, always_short_circuit);
            }
        }
        idx = end;
    }
    *infos = out;

    // Round 2: canonical reordering of marks.
    if !all_simple {
        let count = infos.len();
        let mut i = 0;
        while i < count {
            if infos[i].ccc == 0 {
                i += 1;
                continue;
            }
            let mut end = i + 1;
            while end < count && infos[end].ccc != 0 {
                end += 1;
            }
            if end - i <= MAX_COMBINING_MARKS {
                sort_merging(infos, i, end, |x| x.ccc);
                match plan.shaper {
                    ShaperKind::Arabic => arabic::reorder_marks(infos, i, end),
                    ShaperKind::Hebrew => hebrew::reorder_marks(infos, i, end),
                    _ => {}
                }
            }
            i = end;
        }
    }
    // A CGJ that blocked no reordering becomes skippable.
    for i in 1..infos.len().saturating_sub(1) {
        if infos[i].codepoint == 0x034F
            && (infos[i + 1].ccc == 0 || infos[i - 1].ccc <= infos[i + 1].ccc)
        {
            infos[i].hidden = false;
        }
    }

    // Round 3: recompose.
    if all_simple
        || !matches!(
            mode,
            NormalizationMode::ComposedDiacritics
                | NormalizationMode::ComposedDiacriticsNoShortCircuit
        )
    {
        return;
    }
    let input = std::mem::take(infos);
    let mut out: Vec<Info> = Vec::with_capacity(input.len());
    let mut starter = 0usize;
    out.push(input[0]);
    for cur in input.into_iter().skip(1) {
        if cur.is_unicode_mark() {
            let prev = out[out.len() - 1];
            if (starter == out.len() - 1 || prev.ccc < cur.ccc)
                && let Some(composed) = ctx.compose(out[starter].codepoint, cur.codepoint)
                && let Some(glyph) = ctx.glyph(composed)
            {
                out.push(cur);
                let len = out.len();
                merge_clusters(&mut out, starter, len);
                out.pop();
                let s = &mut out[starter];
                s.codepoint = composed;
                s.glyph = glyph;
                s.set_unicode_props();
                continue;
            }
        }
        out.push(cur);
        if cur.ccc == 0 {
            starter = out.len() - 1;
        }
    }
    *infos = out;
}

/// The Unicode normalization data from `switchy_unicode_normalization`.
///
/// Its tables follow that crate's Unicode version, which may be newer than the Unicode
/// 17 property tables the rest of the shaper uses.
#[cfg(feature = "normalization")]
#[derive(Debug, Clone, Copy, Default)]
pub struct UnicodeNormalizer;

#[cfg(feature = "normalization")]
impl Normalizer for UnicodeNormalizer {
    fn decompose(&self, ab: u32) -> Option<(u32, u32)> {
        use switchy_unicode_normalization::{canonical_decomposition, compose_pair};
        let c = char::from_u32(ab)?;
        let full: Vec<char> = canonical_decomposition(c).collect();
        if full.len() == 1 {
            return (full[0] != c).then(|| (u32::from(full[0]), 0));
        }
        // Recompose the prefix to recover the one-step mapping (a, b).
        let recompose = |chars: &[char]| -> Vec<char> {
            let mut out: Vec<char> = Vec::with_capacity(chars.len());
            for &ch in chars {
                if out.len() == 1
                    && let Some(composed) = compose_pair(out[0], ch)
                {
                    out[0] = composed;
                    continue;
                }
                out.push(ch);
            }
            out
        };
        let whole = recompose(&full);
        if whole.len() == 1 && whole[0] != c {
            // A singleton mapping (such as U+212B ANGSTROM SIGN to U+00C5).
            return Some((u32::from(whole[0]), 0));
        }
        let (last, prefix) = full.split_last()?;
        let a = recompose(prefix);
        (a.len() == 1).then(|| (u32::from(a[0]), u32::from(*last)))
    }

    fn compose(&self, a: u32, b: u32) -> Option<u32> {
        let (a, b) = (char::from_u32(a)?, char::from_u32(b)?);
        switchy_unicode_normalization::compose_pair(a, b).map(u32::from)
    }

    fn decompose_all(&self, ab: u32) -> Vec<u32> {
        char::from_u32(ab).map_or_else(Vec::new, |c| {
            let full: Vec<u32> = switchy_unicode_normalization::canonical_decomposition(c)
                .map(u32::from)
                .collect();
            if full == [ab] { Vec::new() } else { full }
        })
    }
}

/// The normalizer [`shape`](super::shape) and [`ShapeOptions::default`](super::ShapeOptions)
/// use: [`UnicodeNormalizer`] with the `normalization` feature, else [`NoNormalization`].
#[must_use]
pub fn default_normalizer() -> &'static dyn Normalizer {
    #[cfg(feature = "normalization")]
    {
        &UnicodeNormalizer
    }
    #[cfg(not(feature = "normalization"))]
    {
        &NoNormalization
    }
}

#[cfg(all(test, feature = "normalization"))]
mod tests {
    use super::{Normalizer, UnicodeNormalizer};

    #[test]
    fn decompositions_are_one_step() {
        let n = UnicodeNormalizer;
        assert_eq!(n.decompose(0x00E1), Some((0x61, 0x0301)));
        assert_eq!(n.decompose(0x1E69), Some((0x1E63, 0x0307)));
        assert_eq!(n.decompose(0x212B), Some((0x00C5, 0)));
        assert_eq!(n.decompose(0x09CB), Some((0x09C7, 0x09BE)));
        assert_eq!(n.decompose(0x0958), Some((0x0915, 0x093C)));
        assert_eq!(n.decompose(0xAC01), Some((0xAC00, 0x11A8)));
        assert_eq!(n.decompose(0x0041), None);
        assert_eq!(n.compose(0x61, 0x0301), Some(0xE1));
        assert_eq!(n.compose(0x0915, 0x093C), None); // composition exclusion
    }
}
