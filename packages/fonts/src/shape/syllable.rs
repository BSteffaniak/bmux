//! Syllable segmentation for the Indic-style shapers: a small regular-expression engine
//! over shaper categories, scanning with longest-match (earliest pattern wins ties) like
//! the Ragel machines in the OpenType script specifications' reference implementations.

use super::buffer::Info;
use crate::face::Face;

/// A regular expression over category numbers (0..64).
#[derive(Debug, Clone)]
pub enum Re {
    /// One character whose category is in the set.
    Set(u64),
    /// Concatenation.
    Seq(Vec<Self>),
    /// Alternation.
    Alt(Vec<Self>),
    /// Zero or one.
    Opt(Box<Self>),
    /// Zero or more.
    Star(Box<Self>),
}

/// A category set.
#[must_use]
pub fn set(cats: &[u8]) -> Re {
    Re::Set(cats.iter().fold(0u64, |m, &c| m | (1u64 << c)))
}

/// Any category.
#[must_use]
pub const fn any() -> Re {
    Re::Set(u64::MAX)
}

/// Concatenation.
#[must_use]
pub const fn seq(items: Vec<Re>) -> Re {
    Re::Seq(items)
}

/// Alternation.
#[must_use]
pub const fn alt(items: Vec<Re>) -> Re {
    Re::Alt(items)
}

/// Zero or one.
#[must_use]
pub fn opt(re: Re) -> Re {
    Re::Opt(Box::new(re))
}

/// Zero or more.
#[must_use]
pub fn star(re: Re) -> Re {
    Re::Star(Box::new(re))
}

/// One or more.
#[must_use]
pub fn plus(re: Re) -> Re {
    seq(vec![re.clone(), star(re)])
}

fn union(into: &mut Vec<usize>, from: &[usize]) {
    into.extend_from_slice(from);
    into.sort_unstable();
    into.dedup();
}

/// The positions reachable after matching `re` from any of `starts`.
fn step(re: &Re, cats: &[u8], starts: &[usize]) -> Vec<usize> {
    if starts.is_empty() {
        return Vec::new();
    }
    match re {
        Re::Set(mask) => {
            let mut out: Vec<usize> = starts
                .iter()
                .filter(|&&s| s < cats.len() && cats[s] < 64 && mask & (1u64 << cats[s]) != 0)
                .map(|&s| s + 1)
                .collect();
            out.dedup();
            out
        }
        Re::Seq(items) => {
            let mut cur = starts.to_vec();
            for item in items {
                cur = step(item, cats, &cur);
                if cur.is_empty() {
                    break;
                }
            }
            cur
        }
        Re::Alt(items) => {
            let mut out = Vec::new();
            for item in items {
                union(&mut out, &step(item, cats, starts));
            }
            out
        }
        Re::Opt(inner) => {
            let mut out = starts.to_vec();
            union(&mut out, &step(inner, cats, starts));
            out
        }
        Re::Star(inner) => {
            let mut out = starts.to_vec();
            let mut frontier = starts.to_vec();
            loop {
                let next: Vec<usize> = step(inner, cats, &frontier)
                    .into_iter()
                    .filter(|p| out.binary_search(p).is_err())
                    .collect();
                if next.is_empty() {
                    break;
                }
                union(&mut out, &next);
                frontier = next;
            }
            out
        }
    }
}

/// Segment `cats` with `machine` (pattern, syllable type), longest match first, earliest
/// pattern on ties; returns `(start, end, type)` runs covering the input. Patterns must
/// include a catch-all so every position starts a syllable.
#[must_use]
pub fn scan(machine: &[(Re, u8)], cats: &[u8]) -> Vec<(usize, usize, u8)> {
    let mut out = Vec::new();
    let mut p = 0;
    while p < cats.len() {
        let mut best: Option<(usize, u8)> = None;
        for (re, kind) in machine {
            let end = step(re, cats, &[p]).into_iter().max().unwrap_or(p);
            if end > p && best.is_none_or(|(e, _)| end > e) {
                best = Some((end, *kind));
            }
        }
        let (end, kind) = best.unwrap_or_else(|| (p + 1, machine.last().map_or(0, |m| m.1)));
        out.push((p, end, kind));
        p = end;
    }
    out
}

/// Label `infos` with syllables from `runs` (serial in the high nibble, type in the low).
pub fn assign(infos: &mut [Info], runs: &[(usize, usize, u8)]) {
    let mut serial = 1u8;
    for &(start, end, kind) in runs {
        for info in &mut infos[start..end] {
            info.syllable = (serial << 4) | kind;
        }
        serial += 1;
        if serial == 16 {
            serial = 1;
        }
    }
}

/// Insert a dotted circle at the start of every broken syllable (after a leading repha
/// when `repha` is given), when the font has U+25CC.
pub fn insert_dotted_circles(
    face: &Face<'_>,
    infos: &mut Vec<Info>,
    broken: u8,
    dotted_circle_category: u8,
    repha: Option<u8>,
    dotted_circle_position: Option<u8>,
) {
    if !infos.iter().any(|i| i.syllable & 0x0F == broken) {
        return;
    }
    let glyph = face.glyph_index('\u{25CC}');
    if glyph == 0 {
        return;
    }
    let mut out = Vec::with_capacity(infos.len() + 2);
    let mut last_syllable = 0u8;
    let mut k = 0;
    while k < infos.len() {
        let syllable = infos[k].syllable;
        if last_syllable != syllable && syllable & 0x0F == broken {
            last_syllable = syllable;
            let mut dc = Info {
                codepoint: 0x25CC,
                glyph,
                cluster: infos[k].cluster,
                mask: infos[k].mask,
                syllable,
                cat: dotted_circle_category,
                ..Info::default()
            };
            dc.set_unicode_props();
            if let Some(p) = dotted_circle_position {
                dc.aux = p;
            }
            if let Some(r) = repha {
                while k < infos.len() && infos[k].syllable == last_syllable && infos[k].cat == r {
                    out.push(infos[k]);
                    k += 1;
                }
            }
            out.push(dc);
        } else {
            out.push(infos[k]);
            k += 1;
        }
    }
    *infos = out;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longest_match_wins_and_earliest_breaks_ties() {
        // a = 1, b = 2.
        let machine = vec![
            (seq(vec![set(&[1]), star(set(&[2]))]), 0),
            (seq(vec![set(&[1]), set(&[2])]), 1),
            (any(), 9),
        ];
        assert_eq!(
            scan(&machine, &[1, 2, 2, 0, 1, 2]),
            vec![(0, 3, 0), (3, 4, 9), (4, 6, 0)]
        );
    }
}
