//! The Unicode data `switchy_regex`'s ECMAScript front end asks for, from [`crate::unicode`].

use std::collections::BTreeMap;
use std::sync::OnceLock;

use switchy_regex::ecma::{StringProperty, UnicodeData};

use crate::unicode;

/// This crate's Unicode tables, as `switchy_regex` sees them.
#[derive(Debug, Clone, Copy, Default)]
pub struct JsUnicode;

/// Inverse case maps and case-varying code points, for one mode.
struct CaseTables {
    inverse: BTreeMap<u32, Vec<u32>>,
    varying: Vec<u32>,
}

impl CaseTables {
    fn build(inverse: BTreeMap<u32, Vec<u32>>) -> Self {
        let mut varying: Vec<u32> = inverse
            .iter()
            .flat_map(|(&k, members)| std::iter::once(k).chain(members.iter().copied()))
            .collect();
        varying.sort_unstable();
        varying.dedup();
        Self { inverse, varying }
    }
}

fn case_tables(unicode_mode: bool) -> &'static CaseTables {
    static FOLD: OnceLock<CaseTables> = OnceLock::new();
    static UPPER: OnceLock<CaseTables> = OnceLock::new();
    if unicode_mode {
        FOLD.get_or_init(|| {
            let mut m: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
            for &(a, b) in unicode::tables::SIMPLE_FOLD {
                m.entry(b).or_default().push(a);
            }
            for c in 0..0x80u32 {
                let f = unicode::simple_fold(c);
                if f != c {
                    m.entry(f).or_default().push(c);
                }
            }
            CaseTables::build(m)
        })
    } else {
        UPPER.get_or_init(|| {
            // Only characters with an uppercase mapping can have another canonical form.
            let mut mapped: Vec<u32> = unicode::tables::SIMPLE_UPPER
                .iter()
                .map(|p| p.0)
                .chain(unicode::tables::SPECIAL_UPPER.iter().map(|p| p.0))
                .filter(|&c| c <= 0xFFFF)
                .collect();
            mapped.sort_unstable();
            mapped.dedup();
            let mut m: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
            for c in mapped {
                let u = canon_legacy(c);
                if u != c {
                    m.entry(u).or_default().push(c);
                }
            }
            CaseTables::build(m)
        })
    }
}

/// The non-Unicode `Canonicalize`: the full uppercase mapping when it is one character, unless
/// it maps a non-ASCII character to ASCII.
fn canon_legacy(c: u32) -> u32 {
    if c < 0x80 {
        return u32::from(u8::try_from(c).unwrap_or(0).to_ascii_uppercase());
    }
    let u = match unicode::tables::SPECIAL_UPPER.binary_search_by_key(&c, |p| p.0) {
        Ok(i) => match unicode::tables::SPECIAL_UPPER[i].1 {
            [one] => *one,
            _ => return c,
        },
        Err(_) => unicode::simple_upper(c),
    };
    if u < 128 { c } else { u }
}

impl UnicodeData for JsUnicode {
    fn is_id_start(&self, c: u32) -> bool {
        unicode::is_id_start(c)
    }

    fn is_id_continue(&self, c: u32) -> bool {
        unicode::is_id_continue(c)
    }

    fn property(&self, text: &str) -> Option<Vec<(u32, u32)>> {
        property_set(text)
    }

    fn string_property(&self, name: &str) -> Option<StringProperty> {
        let (singles, seqs) = unicode::string_property(name)?;
        Some((singles, seqs.into_iter().map(<[u32]>::to_vec).collect()))
    }

    fn canonicalize(&self, c: u32, unicode_mode: bool) -> u32 {
        if unicode_mode {
            unicode::simple_fold(c)
        } else {
            canon_legacy(c)
        }
    }

    fn canonical_inverse(&self, k: u32, unicode_mode: bool) -> &[u32] {
        case_tables(unicode_mode)
            .inverse
            .get(&k)
            .map_or(&[], Vec::as_slice)
    }

    fn case_varying(&self, unicode_mode: bool) -> &[u32] {
        &case_tables(unicode_mode).varying
    }
}

/// A set of code point ranges being built.
#[derive(Default)]
struct Set(Vec<(u32, u32)>);

impl Set {
    fn add(&mut self, a: u32, b: u32) {
        self.0.push((a, b));
    }

    fn normalize(mut self) -> Self {
        self.0.sort_unstable();
        let mut out: Vec<(u32, u32)> = Vec::with_capacity(self.0.len());
        for (a, b) in self.0 {
            if let Some(l) = out.last_mut()
                && a <= l.1.saturating_add(1)
            {
                l.1 = l.1.max(b);
                continue;
            }
            out.push((a, b));
        }
        Self(out)
    }

    fn complement(self) -> Self {
        let s = self.normalize();
        let mut out = Vec::new();
        let mut next = 0u32;
        for &(a, b) in &s.0 {
            if a > next {
                out.push((next, a - 1));
            }
            next = b.saturating_add(1);
        }
        if next <= 0x10_FFFF {
            out.push((next, 0x10_FFFF));
        }
        Self(out)
    }
}

/// Resolves `\p{...}` contents.
fn property_set(text: &str) -> Option<Vec<(u32, u32)>> {
    let (name, value) = match text.split_once('=') {
        Some((n, v)) => (n, Some(v)),
        None => (text, None),
    };
    let mut set = Set::default();
    match value {
        Some(v) => match name {
            "General_Category" | "gc" => {
                let cats = unicode::general_category_by_name(v)?;
                gc_set(&cats, &mut set);
            }
            "Script" | "sc" | "Script_Extensions" | "scx" => {
                let sc = unicode::script_by_name(v)?;
                let mut base = Set::default();
                for &(a, b, s) in unicode::tables::SCRIPT_RANGES {
                    if s == sc {
                        base.add(a, b);
                    }
                }
                if unicode::script_name(sc) == "Unknown" {
                    let mut all = Set::default();
                    for &(a, b, _) in unicode::tables::SCRIPT_RANGES {
                        all.add(a, b);
                    }
                    base = all.complement();
                }
                let base = base.normalize();
                if name.starts_with("Script_E") || name == "scx" {
                    let mut overridden = Set::default();
                    for (i, &(a, b, _)) in unicode::tables::SCX_RANGES.iter().enumerate() {
                        overridden.add(a, b);
                        if unicode::scx_list(i).contains(&sc) {
                            set.add(a, b);
                        }
                    }
                    // The script's own ranges, minus those whose extensions are listed.
                    let kept = overridden.complement();
                    for &(a, b) in &base.0 {
                        for &(c, d) in &kept.0 {
                            let (lo, hi) = (a.max(c), b.min(d));
                            if lo <= hi {
                                set.add(lo, hi);
                            }
                        }
                    }
                } else {
                    set = base;
                }
            }
            _ => return None,
        },
        None => {
            if let Some(cats) = unicode::general_category_by_name(name) {
                gc_set(&cats, &mut set);
            } else if name == "Any" {
                set.add(0, 0x10_FFFF);
            } else if name == "ASCII" {
                set.add(0, 0x7F);
            } else if name == "Assigned" {
                let mut cn = Set::default();
                gc_set(&["Cn"], &mut cn);
                set = cn.complement();
            } else if name == "Changes_When_NFKC_Casefolded" || name == "CWKCF" {
                for &(a, b) in changes_when_nfkc_casefolded() {
                    set.add(a, b);
                }
            } else {
                for &(a, b) in unicode::binary_property(name)? {
                    set.add(a, b);
                }
            }
        }
    }
    Some(set.normalize().0)
}

/// The ranges of `Changes_When_NFKC_Casefolded`, derived once from the normalization data.
fn changes_when_nfkc_casefolded() -> &'static [(u32, u32)] {
    static RANGES: OnceLock<Vec<(u32, u32)>> = OnceLock::new();
    RANGES.get_or_init(|| {
        let mut out: Vec<(u32, u32)> = Vec::new();
        for c in (0..=0x10_FFFF).filter_map(char::from_u32) {
            if switchy_unicode_normalization::changes_when_nfkc_casefolded(c) {
                let cp = c as u32;
                match out.last_mut() {
                    Some(last) if last.1 + 1 == cp => last.1 = cp,
                    _ => out.push((cp, cp)),
                }
            }
        }
        out
    })
}

fn gc_set(cats: &[&str], set: &mut Set) {
    if cats.contains(&"Cn") {
        // Unassigned code points are the complement of every listed range.
        let mut assigned = Set::default();
        for &(a, b, _) in unicode::tables::GC_RANGES {
            assigned.add(a, b);
        }
        for (a, b) in assigned.complement().0 {
            set.add(a, b);
        }
    }
    for &(a, b, i) in unicode::tables::GC_RANGES {
        if cats.contains(&unicode::tables::GC_SHORT[usize::from(i)]) {
            set.add(a, b);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upper_case_table_lists_every_character_that_varies() {
        let table = case_tables(false);
        let mut varying = std::collections::BTreeSet::new();
        for c in 0..=0xFFFF {
            let upper = canon_legacy(c);
            let listed = table.inverse.get(&upper).is_some_and(|m| m.contains(&c));
            assert_eq!(listed, upper != c, "{c:x}");
            if upper != c {
                varying.extend([c, upper]);
            }
        }
        assert!(varying.iter().eq(&table.varying));
    }
}
