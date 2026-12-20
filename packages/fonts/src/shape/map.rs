//! The feature map: shapers and the common pipeline add features in stages separated by
//! pauses; compiling against a face allocates mask bits and collects each stage's lookups
//! (`HarfBuzz`'s `hb_ot_map_builder_t`).

use crate::reader::Tag;
use crate::tables::layout::LayoutTable;

/// Feature flags.
pub mod flags {
    /// Applies to every glyph by default.
    pub const GLOBAL: u16 = 1;
    /// Has a fallback implementation (kerning from `kern`) when the font lacks it.
    pub const HAS_FALLBACK: u16 = 2;
    /// ZWNJ is not skipped while matching.
    pub const MANUAL_ZWNJ: u16 = 4;
    /// ZWJ is not skipped while matching.
    pub const MANUAL_ZWJ: u16 = 8;
    /// Both joiners are significant.
    pub const MANUAL_JOINERS: u16 = MANUAL_ZWNJ | MANUAL_ZWJ;
    /// Look the feature up in any script when the selected one lacks it.
    pub const GLOBAL_SEARCH: u16 = 16;
    /// Alternates are picked at random (`rand`).
    pub const RANDOM: u16 = 32;
    /// Matching stays within a syllable.
    pub const PER_SYLLABLE: u16 = 64;
}

/// The value meaning "pick a random alternate".
pub const MAX_VALUE: u32 = (1 << 8) - 1;
const MAX_BITS: u32 = 8;
const GLOBAL_BIT_SHIFT: u32 = 31;
const GLOBAL_BIT: u32 = 1 << GLOBAL_BIT_SHIFT;

/// Callbacks run between `GSUB` stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pause {
    /// Nothing.
    None,
    /// Clear the `SUBSTITUTED` flag on every glyph.
    ClearSubstitutionFlags,
    /// Syllables are no longer needed (keeps them; nothing reads them afterwards).
    ClearSyllables,
    /// Indic: find syllables.
    IndicSetupSyllables,
    /// Indic: initial reordering.
    IndicInitialReordering,
    /// Indic: final reordering.
    IndicFinalReordering,
    /// Khmer: find syllables.
    KhmerSetupSyllables,
    /// Khmer: reordering.
    KhmerReorder,
    /// Myanmar: find syllables.
    MyanmarSetupSyllables,
    /// Myanmar: reordering.
    MyanmarReorder,
    /// USE: find syllables and set `rphf` / topographical masks.
    UseSetupSyllables,
    /// USE: record which glyphs `rphf` formed.
    UseRecordRphf,
    /// USE: record which glyphs `pref` formed.
    UseRecordPref,
    /// USE: reordering.
    UseReorder,
}

#[derive(Debug, Clone, Copy)]
struct FeatureInfo {
    tag: Tag,
    seq: usize,
    max_value: u32,
    flags: u16,
    default_value: u32,
    stage: [usize; 2],
}

/// Builds a [`Map`].
#[derive(Debug, Default)]
pub struct MapBuilder {
    features: Vec<FeatureInfo>,
    current_stage: [usize; 2],
    pauses: [Vec<(usize, Pause)>; 2],
}

impl MapBuilder {
    /// Add `tag` with `flags` and `value` (0 disables).
    pub fn add_feature(&mut self, tag: Tag, flags: u16, value: u32) {
        if tag.0 == [0; 4] {
            return;
        }
        self.features.push(FeatureInfo {
            tag,
            seq: self.features.len() + 1,
            max_value: value,
            flags,
            default_value: if flags & flags::GLOBAL != 0 { value } else { 0 },
            stage: self.current_stage,
        });
    }

    /// Enable `tag` globally.
    pub fn enable_feature(&mut self, tag: Tag, extra: u16) {
        self.add_feature(tag, flags::GLOBAL | extra, 1);
    }

    /// Disable `tag` globally.
    pub fn disable_feature(&mut self, tag: Tag) {
        self.add_feature(tag, flags::GLOBAL, 0);
    }

    /// End the current `GSUB` stage with `pause`.
    pub fn add_gsub_pause(&mut self, pause: Pause) {
        self.pauses[0].push((self.current_stage[0], pause));
        self.current_stage[0] += 1;
    }

    fn add_gpos_pause(&mut self) {
        self.pauses[1].push((self.current_stage[1], Pause::None));
        self.current_stage[1] += 1;
    }

    /// Compile against the selected language systems of `tables` (`GSUB`, `GPOS`).
    #[allow(clippy::too_many_lines)] // One pass per HarfBuzz compile step.
    pub fn compile(mut self, tables: [Option<&Selected<'_>>; 2], coords: &[f32]) -> Map {
        let mut map = Map {
            global_mask: GLOBAL_BIT,
            ..Map::default()
        };
        // Sort by tag (stable by insertion) and merge duplicates.
        self.features
            .sort_by(|a, b| a.tag.0.cmp(&b.tag.0).then(a.seq.cmp(&b.seq)));
        let mut merged: Vec<FeatureInfo> = Vec::with_capacity(self.features.len());
        for f in std::mem::take(&mut self.features) {
            match merged.last_mut() {
                Some(m) if m.tag == f.tag => {
                    if f.flags & flags::GLOBAL != 0 {
                        m.flags |= flags::GLOBAL;
                        m.max_value = f.max_value;
                        m.default_value = f.default_value;
                    } else {
                        m.flags &= !flags::GLOBAL;
                        m.max_value = m.max_value.max(f.max_value);
                    }
                    m.flags |= f.flags & flags::HAS_FALLBACK;
                    m.stage[0] = m.stage[0].min(f.stage[0]);
                    m.stage[1] = m.stage[1].min(f.stage[1]);
                }
                _ => merged.push(f),
            }
        }
        let mut required_stage = [0usize; 2];
        let required: [Option<u16>; 2] = [
            tables[0].and_then(|t| t.required),
            tables[1].and_then(|t| t.required),
        ];
        let required_tag: [Option<Tag>; 2] = [
            required[0].and_then(|r| tables[0].and_then(|t| t.table.feature_tag(r))),
            required[1].and_then(|r| tables[1].and_then(|t| t.table.feature_tag(r))),
        ];
        // The glyph-flag bits come first in HarfBuzz; keep the same budget.
        let mut next_bit = 4u32;
        for info in &merged {
            let bits_needed = if info.flags & flags::GLOBAL != 0 && info.max_value == 1 {
                0
            } else {
                MAX_BITS.min(32 - info.max_value.leading_zeros())
            };
            if info.max_value == 0 || next_bit + bits_needed >= GLOBAL_BIT_SHIFT {
                continue;
            }
            let mut found = false;
            let mut index = [None; 2];
            for t in 0..2 {
                if required_tag[t] == Some(info.tag) {
                    required_stage[t] = info.stage[t];
                }
                if let Some(sel) = tables[t] {
                    index[t] = sel.feature_index(info.tag);
                    found |= index[t].is_some();
                }
            }
            if !found && info.flags & flags::GLOBAL_SEARCH != 0 {
                for t in 0..2 {
                    if let Some(sel) = tables[t] {
                        index[t] = sel.table.find_feature(info.tag);
                        found |= index[t].is_some();
                    }
                }
            }
            if !found && info.flags & flags::HAS_FALLBACK == 0 {
                continue;
            }
            let (shift, mask) = if info.flags & flags::GLOBAL != 0 && info.max_value == 1 {
                (GLOBAL_BIT_SHIFT, GLOBAL_BIT)
            } else {
                let shift = next_bit;
                let mask = (1u32 << (next_bit + bits_needed)) - (1u32 << next_bit);
                next_bit += bits_needed;
                map.global_mask |= (info.default_value << shift) & mask;
                (shift, mask)
            };
            map.features.push(FeatureMap {
                tag: info.tag,
                index,
                stage: info.stage,
                shift,
                mask,
                one_mask: (1 << shift) & mask,
                needs_fallback: !found,
                auto_zwnj: info.flags & flags::MANUAL_ZWNJ == 0,
                auto_zwj: info.flags & flags::MANUAL_ZWJ == 0,
                random: info.flags & flags::RANDOM != 0,
                per_syllable: info.flags & flags::PER_SYLLABLE != 0,
            });
        }
        self.add_gsub_pause(Pause::None);
        self.add_gpos_pause();
        for t in 0..2 {
            let Some(sel) = tables[t] else {
                continue;
            };
            let lookup_count = sel.table.lookup_count();
            let mut stage_index = 0;
            let mut last = 0;
            for stage in 0..self.current_stage[t] {
                let add = |feature: u16, m: &FeatureMap, lookups: &mut Vec<LookupMap>| {
                    for l in sel.table.feature_lookups(feature, coords) {
                        if l < lookup_count {
                            lookups.push(LookupMap {
                                index: l,
                                mask: m.mask,
                                auto_zwnj: m.auto_zwnj,
                                auto_zwj: m.auto_zwj,
                                random: m.random,
                                per_syllable: m.per_syllable,
                            });
                        }
                    }
                };
                if let Some(r) = required[t]
                    && required_stage[t] == stage
                {
                    let global = FeatureMap {
                        mask: GLOBAL_BIT,
                        ..FeatureMap::default()
                    };
                    add(r, &global, &mut map.lookups[t]);
                }
                for f in &map.features {
                    if f.stage[t] == stage
                        && let Some(fi) = f.index[t]
                    {
                        add(fi, f, &mut map.lookups[t]);
                    }
                }
                let lookups = &mut map.lookups[t];
                lookups[last..].sort_by_key(|l| l.index);
                let mut j = last;
                for i in last..lookups.len() {
                    if i == last {
                        continue;
                    }
                    if lookups[i].index == lookups[j].index {
                        let other = lookups[i];
                        lookups[j].mask |= other.mask;
                        lookups[j].auto_zwnj &= other.auto_zwnj;
                        lookups[j].auto_zwj &= other.auto_zwj;
                    } else {
                        j += 1;
                        lookups[j] = lookups[i];
                    }
                }
                if lookups.len() > last {
                    lookups.truncate(j + 1);
                }
                last = lookups.len();
                if let Some(&(index, pause)) = self.pauses[t].get(stage_index)
                    && index == stage
                {
                    map.stages[t].push(StageMap {
                        last_lookup: last,
                        pause,
                    });
                    stage_index += 1;
                }
            }
        }
        map
    }
}

/// A selected script and language system of a layout table.
#[derive(Debug, Clone)]
pub struct Selected<'a> {
    /// The table.
    pub table: LayoutTable<'a>,
    /// The chosen script tag.
    pub chosen_script: Option<Tag>,
    /// Whether a requested script was found (not a fallback).
    pub found_script: bool,
    /// The required feature index.
    pub required: Option<u16>,
    /// Feature indices of the language system.
    pub features: Vec<u16>,
}

impl<'a> Selected<'a> {
    /// Select `scripts` / `language` in `table`.
    #[must_use]
    pub fn new(table: LayoutTable<'a>, scripts: &[Tag], language: Option<Tag>) -> Self {
        let (script, chosen_script, found_script) = table.select_script(scripts);
        let (required, features) = script
            .and_then(|s| LayoutTable::select_lang_sys(s, language))
            .map(LayoutTable::lang_sys_features)
            .unwrap_or_default();
        Self {
            table,
            chosen_script,
            found_script,
            required,
            features,
        }
    }

    /// The language system's feature index for `tag`.
    #[must_use]
    pub fn feature_index(&self, tag: Tag) -> Option<u16> {
        self.features
            .iter()
            .copied()
            .find(|&f| self.table.feature_tag(f) == Some(tag))
    }
}

/// One compiled feature.
#[derive(Debug, Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)] // Independent feature switches.
pub struct FeatureMap {
    pub tag: Tag,
    pub index: [Option<u16>; 2],
    pub stage: [usize; 2],
    pub shift: u32,
    pub mask: u32,
    pub one_mask: u32,
    pub needs_fallback: bool,
    pub auto_zwnj: bool,
    pub auto_zwj: bool,
    pub random: bool,
    pub per_syllable: bool,
}

/// One lookup to apply.
#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)] // Independent lookup switches.
pub struct LookupMap {
    pub index: u16,
    pub mask: u32,
    pub auto_zwnj: bool,
    pub auto_zwj: bool,
    pub random: bool,
    pub per_syllable: bool,
}

/// The end of a stage and its pause.
#[derive(Debug, Clone, Copy)]
pub struct StageMap {
    pub last_lookup: usize,
    pub pause: Pause,
}

/// A compiled feature map.
#[derive(Debug, Clone, Default)]
pub struct Map {
    pub global_mask: u32,
    pub features: Vec<FeatureMap>,
    pub lookups: [Vec<LookupMap>; 2],
    pub stages: [Vec<StageMap>; 2],
}

impl Map {
    fn feature(&self, tag: Tag) -> Option<&FeatureMap> {
        self.features.iter().find(|f| f.tag == tag)
    }

    /// The mask and shift of `tag` (0 when absent).
    #[must_use]
    pub fn mask(&self, tag: Tag) -> (u32, u32) {
        self.feature(tag).map_or((0, 0), |f| (f.mask, f.shift))
    }

    /// The mask for value 1 of `tag`.
    #[must_use]
    pub fn one_mask(&self, tag: Tag) -> u32 {
        self.feature(tag).map_or(0, |f| f.one_mask)
    }

    /// Whether `tag` needs its fallback (the font lacks it).
    #[must_use]
    pub fn needs_fallback(&self, tag: Tag) -> bool {
        self.feature(tag).is_some_and(|f| f.needs_fallback)
    }

    /// The feature index of `tag` in table `t` (0 `GSUB`, 1 `GPOS`).
    #[must_use]
    pub fn feature_index(&self, t: usize, tag: Tag) -> Option<u16> {
        self.feature(tag).and_then(|f| f.index[t])
    }

    /// The lookups of the stage `tag` was added in (`GSUB`).
    #[must_use]
    pub fn stage_lookups_for(&self, tag: Tag) -> &[LookupMap] {
        let Some(stage) = self.feature(tag).map(|f| f.stage[0]) else {
            return &[];
        };
        let stages = &self.stages[0];
        if stage >= stages.len() {
            return &[];
        }
        let start = if stage == 0 {
            0
        } else {
            stages[stage - 1].last_lookup
        };
        let end = stages[stage].last_lookup;
        &self.lookups[0][start.min(end)..end]
    }
}
