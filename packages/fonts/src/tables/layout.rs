//! OpenType layout common structures (shared by `GSUB` and `GPOS`): script, language
//! system, feature and lookup lists, feature variations, coverage and class definitions,
//! and `GDEF`.

use crate::reader::{Reader, Tag, u16_at, u32_at};
use crate::tables::var::ItemVariationStore;

/// The glyph index in coverage table `data`, if covered.
#[must_use]
pub fn coverage(data: &[u8], glyph: u16) -> Option<u16> {
    match u16_at(data, 0)? {
        1 => {
            let count = u16_at(data, 2)?;
            let (mut lo, mut hi) = (0u16, count);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let g = u16_at(data, 4 + usize::from(mid) * 2)?;
                match g.cmp(&glyph) {
                    std::cmp::Ordering::Less => lo = mid + 1,
                    std::cmp::Ordering::Greater => hi = mid,
                    std::cmp::Ordering::Equal => return Some(mid),
                }
            }
            None
        }
        2 => {
            let count = u16_at(data, 2)?;
            let (mut lo, mut hi) = (0u16, count);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let at = 4 + usize::from(mid) * 6;
                let start = u16_at(data, at)?;
                let end = u16_at(data, at + 2)?;
                if glyph < start {
                    hi = mid;
                } else if glyph > end {
                    lo = mid + 1;
                } else {
                    let index = u16_at(data, at + 4)?;
                    return index.checked_add(glyph - start);
                }
            }
            None
        }
        _ => None,
    }
}

/// The class of `glyph` in class definition `data` (0 when absent).
#[must_use]
pub fn class_def(data: &[u8], glyph: u16) -> u16 {
    class_def_opt(data, glyph).unwrap_or(0)
}

fn class_def_opt(data: &[u8], glyph: u16) -> Option<u16> {
    match u16_at(data, 0)? {
        1 => {
            let start = u16_at(data, 2)?;
            let count = u16_at(data, 4)?;
            let i = glyph.checked_sub(start)?;
            if i < count {
                u16_at(data, 6 + usize::from(i) * 2)
            } else {
                None
            }
        }
        2 => {
            let count = u16_at(data, 2)?;
            let (mut lo, mut hi) = (0u16, count);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let at = 4 + usize::from(mid) * 6;
                let start = u16_at(data, at)?;
                let end = u16_at(data, at + 2)?;
                if glyph < start {
                    hi = mid;
                } else if glyph > end {
                    lo = mid + 1;
                } else {
                    return u16_at(data, at + 4);
                }
            }
            None
        }
        _ => None,
    }
}

/// A sub-slice at a 16-bit offset stored at `at` in `data` (0 = absent).
#[must_use]
pub fn offset16(data: &[u8], at: usize) -> Option<&[u8]> {
    let off = u16_at(data, at)?;
    if off == 0 {
        return None;
    }
    data.get(usize::from(off)..)
}

/// A sub-slice at a 32-bit offset stored at `at` in `data` (0 = absent).
#[must_use]
pub fn offset32(data: &[u8], at: usize) -> Option<&[u8]> {
    let off = u32_at(data, at)?;
    if off == 0 {
        return None;
    }
    data.get(off as usize..)
}

/// One lookup.
#[derive(Debug, Clone)]
pub struct Lookup<'a> {
    /// Lookup type (extension subtables are resolved, so 7 / 9 never appear).
    pub kind: u16,
    /// Lookup flags.
    pub flags: u16,
    /// Mark filtering set index, when `USE_MARK_FILTERING_SET` is set.
    pub mark_filtering_set: Option<u16>,
    /// Subtables.
    pub subtables: Vec<&'a [u8]>,
}

/// Lookup flag bits.
pub mod lookup_flag {
    /// Cursive attachment: the last glyph is the one positioned on the baseline.
    pub const RIGHT_TO_LEFT: u16 = 0x0001;
    /// Skip base glyphs.
    pub const IGNORE_BASE_GLYPHS: u16 = 0x0002;
    /// Skip ligatures.
    pub const IGNORE_LIGATURES: u16 = 0x0004;
    /// Skip marks.
    pub const IGNORE_MARKS: u16 = 0x0008;
    /// Use a mark filtering set.
    pub const USE_MARK_FILTERING_SET: u16 = 0x0010;
    /// Mark attachment class filter.
    pub const MARK_ATTACHMENT_TYPE: u16 = 0xFF00;
}

/// A `GSUB` or `GPOS` table.
#[derive(Debug, Clone, Copy)]
pub struct LayoutTable<'a> {
    data: &'a [u8],
    scripts: &'a [u8],
    features: &'a [u8],
    lookups: &'a [u8],
    variations: Option<&'a [u8]>,
    /// Extension lookup type (7 for `GSUB`, 9 for `GPOS`).
    extension: u16,
}

impl<'a> LayoutTable<'a> {
    /// Parse a layout table; `extension` is the extension lookup type.
    #[must_use]
    pub fn parse(data: &'a [u8], extension: u16) -> Option<Self> {
        let minor = u16_at(data, 2)?;
        Some(Self {
            data,
            scripts: offset16(data, 4)?,
            features: offset16(data, 6)?,
            lookups: offset16(data, 8)?,
            variations: if minor >= 1 { offset32(data, 10) } else { None },
            extension,
        })
    }

    /// The raw table.
    #[must_use]
    pub const fn data(&self) -> &'a [u8] {
        self.data
    }

    /// Script tags present.
    #[must_use]
    pub fn script_tags(&self) -> Vec<Tag> {
        let count = u16_at(self.scripts, 0).unwrap_or(0);
        (0..usize::from(count))
            .filter_map(|i| Reader::at(self.scripts, 2 + i * 6).tag())
            .collect()
    }

    fn script(&self, tag: Tag) -> Option<&'a [u8]> {
        let count = u16_at(self.scripts, 0)?;
        for i in 0..usize::from(count) {
            let mut r = Reader::at(self.scripts, 2 + i * 6);
            if r.tag()? == tag {
                return self.scripts.get(usize::from(r.u16()?)..);
            }
        }
        None
    }

    /// The language system for the first script tag present (then `DFLT`, `dflt`,
    /// `latn`) and `language` (falling back to the default language system).
    /// Returns (required feature index, feature indices).
    #[must_use]
    pub fn language_features(
        &self,
        scripts: &[Tag],
        language: Option<Tag>,
    ) -> (Option<u16>, Vec<u16>) {
        let fallbacks = [Tag::new(b"DFLT"), Tag::new(b"dflt"), Tag::new(b"latn")];
        let Some(script) = scripts
            .iter()
            .chain(&fallbacks)
            .find_map(|&t| self.script(t))
        else {
            return (None, Vec::new());
        };
        let mut lang_sys = None;
        if let Some(language) = language {
            let count = u16_at(script, 2).unwrap_or(0);
            for i in 0..usize::from(count) {
                let mut r = Reader::at(script, 4 + i * 6);
                if r.tag() == Some(language) {
                    lang_sys = r.u16().and_then(|o| script.get(usize::from(o)..));
                    break;
                }
            }
        }
        let lang_sys = lang_sys.or_else(|| offset16(script, 0));
        let Some(ls) = lang_sys else {
            return (None, Vec::new());
        };
        let required = u16_at(ls, 2).filter(|&r| r != 0xFFFF);
        let count = u16_at(ls, 4).unwrap_or(0);
        let features = (0..usize::from(count))
            .filter_map(|i| u16_at(ls, 6 + i * 2))
            .collect();
        (required, features)
    }

    /// Select a script: the first of `scripts` present (found), else `DFLT`, `dflt` or
    /// `latn` (not found). Returns the script table, the chosen tag and whether one of the
    /// requested tags was found.
    #[must_use]
    pub fn select_script(&self, scripts: &[Tag]) -> (Option<&'a [u8]>, Option<Tag>, bool) {
        for &tag in scripts {
            if let Some(s) = self.script(tag) {
                return (Some(s), Some(tag), true);
            }
        }
        for tag in [Tag::new(b"DFLT"), Tag::new(b"dflt"), Tag::new(b"latn")] {
            if let Some(s) = self.script(tag) {
                return (Some(s), Some(tag), false);
            }
        }
        (None, None, false)
    }

    /// Select a language system of `script`: `language`, else a `dflt` language system,
    /// else the default one.
    #[must_use]
    pub fn select_lang_sys(script: &'a [u8], language: Option<Tag>) -> Option<&'a [u8]> {
        let count = u16_at(script, 2).unwrap_or(0);
        let find = |want: Tag| {
            (0..usize::from(count)).find_map(|i| {
                let mut r = Reader::at(script, 4 + i * 6);
                if r.tag()? == want {
                    r.u16().and_then(|o| script.get(usize::from(o)..))
                } else {
                    None
                }
            })
        };
        language
            .and_then(find)
            .or_else(|| find(Tag::new(b"dflt")))
            .or_else(|| offset16(script, 0))
    }

    /// The required feature index and feature indices of a language system.
    #[must_use]
    pub fn lang_sys_features(lang_sys: &[u8]) -> (Option<u16>, Vec<u16>) {
        let required = u16_at(lang_sys, 2).filter(|&r| r != 0xFFFF);
        let count = u16_at(lang_sys, 4).unwrap_or(0);
        let features = (0..usize::from(count))
            .filter_map(|i| u16_at(lang_sys, 6 + i * 2))
            .collect();
        (required, features)
    }

    /// The first feature index in the feature list with `tag`, in any script.
    #[must_use]
    pub fn find_feature(&self, tag: Tag) -> Option<u16> {
        let count = u16_at(self.features, 0)?;
        (0..count).find(|&i| self.feature_tag(i) == Some(tag))
    }

    /// The tag of feature `index`.
    #[must_use]
    pub fn feature_tag(&self, index: u16) -> Option<Tag> {
        Reader::at(self.features, 2 + usize::from(index) * 6).tag()
    }

    /// The lookup indices of feature `index`, applying feature variations at `coords`.
    #[must_use]
    pub fn feature_lookups(&self, index: u16, coords: &[f32]) -> Vec<u16> {
        let table = self.substituted_feature(index, coords).or_else(|| {
            let off = u16_at(self.features, 6 + usize::from(index) * 6)?;
            self.features.get(usize::from(off)..)
        });
        let Some(table) = table else {
            return Vec::new();
        };
        let count = u16_at(table, 2).unwrap_or(0);
        (0..usize::from(count))
            .filter_map(|i| u16_at(table, 4 + i * 2))
            .collect()
    }

    fn substituted_feature(&self, index: u16, coords: &[f32]) -> Option<&'a [u8]> {
        let fv = self.variations?;
        let count = u32_at(fv, 4)?;
        for i in 0..count.min(4096) as usize {
            let at = 8 + i * 8;
            let set = offset32(fv, at);
            let matches = set.is_none_or(|set| {
                let n = u16_at(set, 0).unwrap_or(0);
                (0..usize::from(n)).all(|c| {
                    let Some(cond) = offset32(set, 2 + c * 4) else {
                        return false;
                    };
                    let mut r = Reader::new(cond);
                    match (r.u16(), r.u16(), r.f2dot14(), r.f2dot14()) {
                        (Some(1), Some(axis), Some(min), Some(max)) => {
                            let v = coords.get(usize::from(axis)).copied().unwrap_or(0.0);
                            v >= min && v <= max
                        }
                        _ => false,
                    }
                })
            });
            if matches {
                let subst = offset32(fv, at + 4)?;
                let n = u16_at(subst, 4)?;
                for k in 0..usize::from(n) {
                    let mut r = Reader::at(subst, 6 + k * 6);
                    if r.u16()? == index {
                        return subst.get(r.u32()? as usize..);
                    }
                }
                return None;
            }
        }
        None
    }

    /// Number of lookups.
    #[must_use]
    pub fn lookup_count(&self) -> u16 {
        u16_at(self.lookups, 0).unwrap_or(0)
    }

    /// Lookup `index`, with extension subtables resolved.
    #[must_use]
    pub fn lookup(&self, index: u16) -> Option<Lookup<'a>> {
        if index >= self.lookup_count() {
            return None;
        }
        let table = offset16(self.lookups, 2 + usize::from(index) * 2)?;
        let mut kind = u16_at(table, 0)?;
        let flags = u16_at(table, 2)?;
        let count = u16_at(table, 4)?;
        let mut subtables = Vec::with_capacity(usize::from(count));
        for i in 0..usize::from(count) {
            let Some(sub) = offset16(table, 6 + i * 2) else {
                continue;
            };
            if kind == self.extension {
                let (Some(1), Some(actual), Some(sub)) =
                    (u16_at(sub, 0), u16_at(sub, 2), offset32(sub, 4))
                else {
                    continue;
                };
                subtables.push(sub);
                if i == 0 {
                    kind = actual;
                }
                continue;
            }
            subtables.push(sub);
        }
        if kind == self.extension {
            return None;
        }
        let mark_filtering_set = if flags & lookup_flag::USE_MARK_FILTERING_SET != 0 {
            u16_at(table, 6 + usize::from(count) * 2)
        } else {
            None
        };
        Some(Lookup {
            kind,
            flags,
            mark_filtering_set,
            subtables,
        })
    }
}

/// Glyph classes from `GDEF`.
pub mod glyph_class {
    /// Base glyph.
    pub const BASE: u8 = 1;
    /// Ligature.
    pub const LIGATURE: u8 = 2;
    /// Mark.
    pub const MARK: u8 = 3;
    /// Component.
    pub const COMPONENT: u8 = 4;
}

/// The `GDEF` table.
#[derive(Debug, Clone, Copy, Default)]
pub struct Gdef<'a> {
    glyph_classes: Option<&'a [u8]>,
    mark_attach_classes: Option<&'a [u8]>,
    mark_sets: Option<&'a [u8]>,
    var_store: Option<&'a [u8]>,
}

impl<'a> Gdef<'a> {
    /// Parse `GDEF`.
    #[must_use]
    pub fn parse(data: &'a [u8]) -> Self {
        let minor = u16_at(data, 2).unwrap_or(0);
        Self {
            glyph_classes: offset16(data, 4),
            mark_attach_classes: offset16(data, 10),
            mark_sets: if minor >= 2 { offset16(data, 12) } else { None },
            var_store: if minor >= 3 { offset32(data, 14) } else { None },
        }
    }

    /// Whether glyph classes are defined.
    #[must_use]
    pub const fn has_glyph_classes(&self) -> bool {
        self.glyph_classes.is_some()
    }

    /// The glyph class (0 when unknown).
    #[must_use]
    pub fn glyph_class(&self, glyph: u16) -> u8 {
        self.glyph_classes
            .map_or(0, |d| u8::try_from(class_def(d, glyph)).unwrap_or(0))
    }

    /// The mark attachment class.
    #[must_use]
    pub fn mark_attach_class(&self, glyph: u16) -> u16 {
        self.mark_attach_classes.map_or(0, |d| class_def(d, glyph))
    }

    /// Whether `glyph` is in mark glyph set `set`.
    #[must_use]
    pub fn in_mark_set(&self, set: u16, glyph: u16) -> bool {
        let Some(sets) = self.mark_sets else {
            return false;
        };
        let count = u16_at(sets, 2).unwrap_or(0);
        if set >= count {
            return false;
        }
        offset32(sets, 4 + usize::from(set) * 4).is_some_and(|c| coverage(c, glyph).is_some())
    }

    /// The variation store for device-table deltas.
    #[must_use]
    pub fn var_store(&self) -> Option<ItemVariationStore<'a>> {
        self.var_store.map(ItemVariationStore::new)
    }
}
