//! `GSUB` and `GPOS` lookup application.

use super::buffer::{ATTACH_CURSIVE, ATTACH_MARK, Info, Pos, merge_clusters, props};
use super::map::{LookupMap, MAX_VALUE};
use crate::face::{Face, tags};
use crate::reader::{Reader, u16_at};
use crate::tables::layout::{
    Gdef, LayoutTable, Lookup, class_def, coverage, glyph_class, lookup_flag, offset16,
};

const MAX_NESTING: u8 = 6;
const MAX_LEN: usize = 1 << 16;
/// Cap on lookup applications per lookup, so hostile fonts cannot loop forever.
const MAX_OPS: usize = 1 << 20;

pub struct Buffer {
    pub info: Vec<Info>,
    pub pos: Vec<Pos>,
    pub next_lig_id: u8,
    /// State of the `rand` feature's generator (`HarfBuzz`'s minimal standard LCG).
    pub random_state: u32,
}

impl Buffer {
    pub const fn new(info: Vec<Info>) -> Self {
        Self {
            info,
            pos: Vec::new(),
            next_lig_id: 1,
            random_state: 1,
        }
    }

    const fn alloc_lig_id(&mut self) -> u8 {
        let id = self.next_lig_id;
        self.next_lig_id = if id == 7 { 1 } else { id + 1 };
        id
    }

    fn random_number(&mut self) -> u32 {
        let next = u64::from(self.random_state) * 48271 % 2_147_483_647;
        self.random_state = u32::try_from(next).unwrap_or(1);
        self.random_state
    }
}

#[allow(clippy::struct_excessive_bools)] // Independent lookup matching switches.
pub struct Ctx<'a, 'f, 'b> {
    face: &'b Face<'f>,
    table: LayoutTable<'a>,
    gdef: Gdef<'a>,
    buf: &'b mut Buffer,
    gpos: bool,
    auto_zwj: bool,
    auto_zwnj: bool,
    per_syllable: bool,
    random: bool,
    /// Syllable matching is limited to (0: any).
    syllable: u8,
    mask: u32,
    flags: u16,
    mark_set: Option<u16>,
    nesting: u8,
    ops: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Skip {
    No,
    Yes,
    Maybe,
}

impl<'a, 'f, 'b> Ctx<'a, 'f, 'b> {
    pub const fn new(
        face: &'b Face<'f>,
        table: LayoutTable<'a>,
        gdef: Gdef<'a>,
        buf: &'b mut Buffer,
        gpos: bool,
    ) -> Self {
        Self {
            face,
            table,
            gdef,
            buf,
            gpos,
            auto_zwj: true,
            auto_zwnj: true,
            per_syllable: false,
            random: false,
            syllable: 0,
            mask: u32::MAX,
            flags: 0,
            mark_set: None,
            nesting: 0,
            ops: 0,
        }
    }

    const fn len(&self) -> usize {
        self.buf.info.len()
    }

    /// Whether the glyph at `i` is skipped by the current lookup flags.
    fn skip(&self, i: usize, context: bool) -> Skip {
        let info = self.buf.info[i];
        let class = info.class;
        let f = self.flags;
        if (f & lookup_flag::IGNORE_BASE_GLYPHS != 0 && class == glyph_class::BASE)
            || (f & lookup_flag::IGNORE_LIGATURES != 0 && class == glyph_class::LIGATURE)
            || (f & lookup_flag::IGNORE_MARKS != 0 && class == glyph_class::MARK)
        {
            return Skip::Yes;
        }
        if class == glyph_class::MARK {
            if f & lookup_flag::USE_MARK_FILTERING_SET != 0 {
                if let Some(set) = self.mark_set
                    && !self.gdef.in_mark_set(set, info.glyph)
                {
                    return Skip::Yes;
                }
            } else if f & lookup_flag::MARK_ATTACHMENT_TYPE != 0
                && self.gdef.mark_attach_class(info.glyph) != f >> 8
            {
                return Skip::Yes;
            }
        }
        if info.ignorable != 0 {
            let ignore_zwnj = self.gpos || (context && self.auto_zwnj);
            let zwj_ignored = context || self.auto_zwj;
            let ignore_hidden = self.gpos;
            if (ignore_zwnj || !info.is_zwnj())
                && (zwj_ignored || !info.is_zwj())
                && (ignore_hidden || !info.hidden)
            {
                return Skip::Maybe;
            }
        }
        Skip::No
    }

    /// Whether the glyph at `i` is outside the syllable matching is limited to.
    fn other_syllable(&self, i: usize) -> bool {
        !self.gpos
            && self.per_syllable
            && self.syllable != 0
            && self.buf.info[i].syllable != self.syllable
    }

    /// Next matchable index after `i`, testing `matches` for "maybe" skips.
    fn next(&self, mut i: usize, context: bool, matches: &dyn Fn(u16) -> bool) -> Option<usize> {
        loop {
            i += 1;
            if i >= self.len() {
                return None;
            }
            let skip = self.skip(i, context);
            if skip == Skip::Yes {
                continue;
            }
            let excluded =
                (!context && self.buf.info[i].mask & self.mask == 0) || self.other_syllable(i);
            if excluded || (skip == Skip::Maybe && !matches(self.buf.info[i].glyph)) {
                if skip == Skip::Maybe {
                    continue;
                }
                return if excluded { None } else { Some(i) };
            }
            return Some(i);
        }
    }

    fn prev(&self, mut i: usize, context: bool, matches: &dyn Fn(u16) -> bool) -> Option<usize> {
        loop {
            if i == 0 {
                return None;
            }
            i -= 1;
            let skip = self.skip(i, context);
            if skip == Skip::Yes {
                continue;
            }
            let excluded =
                (!context && self.buf.info[i].mask & self.mask == 0) || self.other_syllable(i);
            if excluded || (skip == Skip::Maybe && !matches(self.buf.info[i].glyph)) {
                if skip == Skip::Maybe {
                    continue;
                }
                return if excluded { None } else { Some(i) };
            }
            return Some(i);
        }
    }

    const fn set_lookup(&mut self, lookup: &Lookup<'_>) {
        self.flags = lookup.flags;
        self.mark_set = lookup.mark_filtering_set;
    }

    /// Apply a lookup over the buffer for glyphs with its mask.
    pub fn apply_lookup(&mut self, map: &LookupMap) {
        let Some(lookup) = self.table.lookup(map.index) else {
            return;
        };
        let mask = map.mask;
        self.mask = mask;
        self.auto_zwj = map.auto_zwj;
        self.auto_zwnj = map.auto_zwnj;
        self.per_syllable = map.per_syllable;
        self.random = map.random;
        self.set_lookup(&lookup);
        if !self.gpos && lookup.kind == 8 {
            let mut i = self.len();
            while i > 0 {
                i -= 1;
                if self.buf.info[i].mask & mask != 0 && self.skip(i, false) == Skip::No {
                    self.syllable = self.buf.info[i].syllable;
                    for sub in &lookup.subtables {
                        if self.reverse_chain(sub, i) {
                            break;
                        }
                    }
                }
            }
            return;
        }
        let mut i = 0;
        while i < self.len() {
            self.ops += 1;
            if self.ops > MAX_OPS {
                return;
            }
            if self.buf.info[i].mask & mask == 0 || self.skip(i, false) == Skip::Yes {
                i += 1;
                continue;
            }
            self.syllable = self.buf.info[i].syllable;
            match self.apply_subtables(&lookup, i) {
                Some(next) => i = next.max(i + 1),
                None => i += 1,
            }
        }
    }

    /// Apply the first matching subtable at `i`; returns the next index on success.
    fn apply_subtables(&mut self, lookup: &Lookup<'a>, i: usize) -> Option<usize> {
        for sub in &lookup.subtables {
            let result = if self.gpos {
                self.apply_gpos(lookup.kind, sub, i)
            } else {
                self.apply_gsub(lookup.kind, sub, i)
            };
            if result.is_some() {
                return result;
            }
        }
        None
    }

    /// Apply a nested lookup at one position (from a context rule).
    fn apply_nested(&mut self, index: u16, i: usize) {
        if self.nesting >= MAX_NESTING || i >= self.len() {
            return;
        }
        let Some(lookup) = self.table.lookup(index) else {
            return;
        };
        let (flags, set, syllable) = (self.flags, self.mark_set, self.syllable);
        self.set_lookup(&lookup);
        self.syllable = self.buf.info[i].syllable;
        self.nesting += 1;
        if self.skip(i, false) != Skip::Yes {
            if !self.gpos && lookup.kind == 8 {
                for sub in &lookup.subtables {
                    if self.reverse_chain(sub, i) {
                        break;
                    }
                }
            } else {
                let _ = self.apply_subtables(&lookup, i);
            }
        }
        self.nesting -= 1;
        self.flags = flags;
        self.mark_set = set;
        self.syllable = syllable;
    }

    // ---------------------------------------------------------------- GSUB

    fn replace(&mut self, i: usize, glyph: u16) {
        let info = &mut self.buf.info[i];
        info.glyph = glyph;
        info.props |= props::SUBSTITUTED;
        if self.gdef.has_glyph_classes() {
            info.class = self.gdef.glyph_class(glyph);
        }
    }

    fn apply_gsub(&mut self, kind: u16, sub: &'a [u8], i: usize) -> Option<usize> {
        let glyph = self.buf.info[i].glyph;
        match kind {
            1 => {
                let cov = coverage(offset16(sub, 2)?, glyph)?;
                let new = match u16_at(sub, 0)? {
                    1 => glyph.wrapping_add(u16_at(sub, 4)?),
                    2 => u16_at(sub, 6 + usize::from(cov) * 2)?,
                    _ => return None,
                };
                self.replace(i, new);
                Some(i + 1)
            }
            2 => {
                let cov = coverage(offset16(sub, 2)?, glyph)?;
                let seq = offset16(sub, 6 + usize::from(cov) * 2)?;
                let count = usize::from(u16_at(seq, 0)?);
                let glyphs: Option<Vec<u16>> = (0..count).map(|k| u16_at(seq, 2 + k * 2)).collect();
                let glyphs = glyphs?;
                if self.len() + count > MAX_LEN {
                    return None;
                }
                if glyphs.len() == 1 {
                    self.replace(i, glyphs[0]);
                    return Some(i + 1);
                }
                if glyphs.is_empty() {
                    // Uniscribe allows deleting; the cluster moves to a neighbour.
                    let removed = self.buf.info.remove(i);
                    if let Some(next) = self.buf.info.get_mut(i)
                        && next.cluster > removed.cluster
                    {
                        next.cluster = removed.cluster;
                    }
                    return Some(i);
                }
                let template = self.buf.info[i];
                let guess = if template.class == glyph_class::LIGATURE {
                    glyph_class::BASE
                } else {
                    template.class
                };
                let new: Vec<Info> = glyphs
                    .iter()
                    .enumerate()
                    .map(|(k, &g)| Info {
                        glyph: g,
                        class: if self.gdef.has_glyph_classes() {
                            self.gdef.glyph_class(g)
                        } else {
                            guess
                        },
                        props: template.props | props::SUBSTITUTED | props::MULTIPLIED,
                        lig_comp: if template.lig_id == 0 {
                            u8::try_from(k).unwrap_or(0)
                        } else {
                            template.lig_comp
                        },
                        ..template
                    })
                    .collect();
                self.buf.info.splice(i..=i, new);
                Some(i + count)
            }
            3 => {
                let cov = coverage(offset16(sub, 2)?, glyph)?;
                let set = offset16(sub, 6 + usize::from(cov) * 2)?;
                let count = u32::from(u16_at(set, 0)?);
                let shift = self.mask.trailing_zeros();
                let mut alt = (self.buf.info[i].mask & self.mask) >> shift.min(31);
                if alt == MAX_VALUE && self.random {
                    alt = self.buf.random_number() % count.max(1) + 1;
                }
                if alt == 0 || alt > count {
                    return None;
                }
                let new = u16_at(set, 2 + (alt as usize - 1) * 2)?;
                self.replace(i, new);
                Some(i + 1)
            }
            4 => self.ligature(sub, i),
            5 => self.context(sub, i, false),
            6 => self.context(sub, i, true),
            _ => None,
        }
    }

    fn ligature(&mut self, sub: &'a [u8], i: usize) -> Option<usize> {
        let glyph = self.buf.info[i].glyph;
        let cov = coverage(offset16(sub, 2)?, glyph)?;
        let set = offset16(sub, 6 + usize::from(cov) * 2)?;
        let count = u16_at(set, 0)?;
        'lig: for l in 0..usize::from(count) {
            let Some(lig) = offset16(set, 2 + l * 2) else {
                continue;
            };
            let (Some(lig_glyph), Some(comps)) = (u16_at(lig, 0), u16_at(lig, 2)) else {
                continue;
            };
            if comps == 0 {
                continue;
            }
            if comps == 1 {
                self.replace(i, lig_glyph);
                return Some(i + 1);
            }
            let mut positions = vec![i];
            let mut at = i;
            for c in 1..usize::from(comps) {
                let Some(want) = u16_at(lig, 4 + (c - 1) * 2) else {
                    continue 'lig;
                };
                match self.next(at, false, &|g| g == want) {
                    Some(n) if self.buf.info[n].glyph == want => {
                        positions.push(n);
                        at = n;
                    }
                    _ => continue 'lig,
                }
            }
            // Form the ligature.
            let first = positions[0];
            let last = *positions.last().unwrap_or(&first);
            merge_clusters(&mut self.buf.info, first, last + 1);
            let is_mark_lig = positions
                .iter()
                .all(|&p| self.buf.info[p].class == glyph_class::MARK);
            let lig_id = if is_mark_lig {
                0
            } else {
                self.buf.alloc_lig_id()
            };
            let mut comp = 1u8;
            let infos = self.buf.info.iter_mut().enumerate();
            for (k, info) in infos.take(last + 1).skip(first) {
                if positions.contains(&k) {
                    if k != first {
                        comp = comp.saturating_add(1);
                    }
                } else if lig_id != 0 {
                    info.lig_id = lig_id;
                    info.lig_comp = comp;
                }
            }
            self.replace(first, lig_glyph);
            {
                let info = &mut self.buf.info[first];
                info.props = (info.props | props::LIGATED) & !props::MULTIPLIED;
                info.lig_id = lig_id;
                info.lig_comp = 0;
                info.lig_num_comps = u8::try_from(comps).unwrap_or(u8::MAX);
            }
            if !self.gdef.has_glyph_classes() && !is_mark_lig {
                self.buf.info[first].class = glyph_class::LIGATURE;
            }
            // Trailing marks attached to the last component.
            if lig_id != 0 {
                let mut k = last + 1;
                while k < self.len()
                    && self.buf.info[k].class == glyph_class::MARK
                    && self.buf.info[k].lig_id == 0
                {
                    self.buf.info[k].lig_id = lig_id;
                    self.buf.info[k].lig_comp = u8::try_from(comps).unwrap_or(u8::MAX);
                    k += 1;
                }
            }
            for &p in positions[1..].iter().rev() {
                self.buf.info.remove(p);
            }
            return Some(first + 1);
        }
        None
    }

    fn reverse_chain(&mut self, sub: &'a [u8], i: usize) -> bool {
        self.try_reverse_chain(sub, i).is_some()
    }

    fn try_reverse_chain(&mut self, sub: &'a [u8], i: usize) -> Option<()> {
        let glyph = self.buf.info[i].glyph;
        let cov = coverage(offset16(sub, 2)?, glyph)?;
        let mut r = Reader::new(sub);
        r.seek(4);
        let back = usize::from(r.u16()?);
        let back_at = r.pos();
        r.skip(back * 2);
        let ahead = usize::from(r.u16()?);
        let ahead_at = r.pos();
        r.skip(ahead * 2);
        let count = r.u16()?;
        let subst_at = r.pos();
        if cov >= count {
            return None;
        }
        let mut at = i;
        for k in 0..back {
            let c = offset16(sub, back_at + k * 2)?;
            at = self.prev(at, true, &|g| coverage(c, g).is_some())?;
            coverage(c, self.buf.info[at].glyph)?;
        }
        let mut at = i;
        for k in 0..ahead {
            let c = offset16(sub, ahead_at + k * 2)?;
            at = self.next(at, true, &|g| coverage(c, g).is_some())?;
            coverage(c, self.buf.info[at].glyph)?;
        }
        let new = u16_at(sub, subst_at + usize::from(cov) * 2)?;
        self.replace(i, new);
        Some(())
    }

    // ---------------------------------------------------------------- Context

    /// Match `input` (glyph tests after the first) from `i`; returns matched positions.
    fn match_input(&self, i: usize, tests: &[&dyn Fn(u16) -> bool]) -> Option<Vec<usize>> {
        let mut positions = vec![i];
        let mut at = i;
        for test in tests {
            at = self.next(at, false, *test)?;
            if !test(self.buf.info[at].glyph) {
                return None;
            }
            positions.push(at);
        }
        Some(positions)
    }

    fn match_backtrack(&self, i: usize, tests: &[&dyn Fn(u16) -> bool]) -> bool {
        let mut at = i;
        for test in tests {
            match self.prev(at, true, *test) {
                Some(p) if test(self.buf.info[p].glyph) => at = p,
                _ => return false,
            }
        }
        true
    }

    fn match_lookahead(&self, last: usize, tests: &[&dyn Fn(u16) -> bool]) -> bool {
        let mut at = last;
        for test in tests {
            match self.next(at, true, *test) {
                Some(n) if test(self.buf.info[n].glyph) => at = n,
                _ => return false,
            }
        }
        true
    }

    /// Run the sequence lookup records of a matched rule.
    fn run_records(&mut self, mut positions: Vec<usize>, records: &[(u16, u16)]) -> usize {
        let mut end = positions.last().map_or(0, |&l| l + 1);
        for &(seq, lookup) in records {
            let Some(&p) = positions.get(usize::from(seq)) else {
                continue;
            };
            let before = self.len();
            self.apply_nested(lookup, p);
            let after = self.len();
            if after != before {
                let delta = after.cast_signed() - before.cast_signed();
                for q in positions.iter_mut().skip(usize::from(seq) + 1) {
                    *q = q.saturating_add_signed(delta);
                }
                // The match end moves with glyphs inserted or removed inside it.
                if p < end {
                    end = end.saturating_add_signed(delta).max(p);
                }
            }
        }
        end.min(self.len())
    }

    fn read_records(data: &[u8], at: usize, count: u16) -> Vec<(u16, u16)> {
        (0..usize::from(count))
            .filter_map(|k| Some((u16_at(data, at + k * 4)?, u16_at(data, at + k * 4 + 2)?)))
            .collect()
    }

    #[allow(clippy::too_many_lines)] // Formats 1-3 of context and chained context.
    fn context(&mut self, sub: &'a [u8], i: usize, chained: bool) -> Option<usize> {
        let glyph = self.buf.info[i].glyph;
        let format = u16_at(sub, 0)?;
        match format {
            1 => {
                let cov = coverage(offset16(sub, 2)?, glyph)?;
                let set = offset16(sub, 6 + usize::from(cov) * 2)?;
                let rules = u16_at(set, 0)?;
                for k in 0..usize::from(rules) {
                    let Some(rule) = offset16(set, 2 + k * 2) else {
                        continue;
                    };
                    let mut r = Reader::new(rule);
                    let backtrack: Vec<u16> = if chained {
                        let n = r.u16()?;
                        (0..n).filter_map(|_| r.u16()).collect()
                    } else {
                        Vec::new()
                    };
                    let input_count = r.u16()?;
                    let record_count_inline = if chained { None } else { Some(r.u16()?) };
                    let input: Vec<u16> = (1..input_count).filter_map(|_| r.u16()).collect();
                    let lookahead: Vec<u16> = if chained {
                        let n = r.u16()?;
                        (0..n).filter_map(|_| r.u16()).collect()
                    } else {
                        Vec::new()
                    };
                    let record_count = match record_count_inline {
                        Some(c) => c,
                        None => r.u16()?,
                    };
                    let records = Self::read_records(rule, r.pos(), record_count);
                    let input_tests: Vec<Box<dyn Fn(u16) -> bool>> = input
                        .iter()
                        .map(|&g| Box::new(move |x| x == g) as Box<dyn Fn(u16) -> bool>)
                        .collect();
                    let refs: Vec<&dyn Fn(u16) -> bool> =
                        input_tests.iter().map(AsRef::as_ref).collect();
                    let Some(positions) = self.match_input(i, &refs) else {
                        continue;
                    };
                    let back_tests: Vec<Box<dyn Fn(u16) -> bool>> = backtrack
                        .iter()
                        .map(|&g| Box::new(move |x| x == g) as Box<dyn Fn(u16) -> bool>)
                        .collect();
                    let back_refs: Vec<&dyn Fn(u16) -> bool> =
                        back_tests.iter().map(AsRef::as_ref).collect();
                    let ahead_tests: Vec<Box<dyn Fn(u16) -> bool>> = lookahead
                        .iter()
                        .map(|&g| Box::new(move |x| x == g) as Box<dyn Fn(u16) -> bool>)
                        .collect();
                    let ahead_refs: Vec<&dyn Fn(u16) -> bool> =
                        ahead_tests.iter().map(AsRef::as_ref).collect();
                    let last = *positions.last()?;
                    if self.match_backtrack(i, &back_refs)
                        && self.match_lookahead(last, &ahead_refs)
                    {
                        return Some(self.run_records(positions, &records));
                    }
                }
                None
            }
            2 => {
                coverage(offset16(sub, 2)?, glyph)?;
                let (back_cd, input_cd, ahead_cd, sets_at) = if chained {
                    (offset16(sub, 4), offset16(sub, 6)?, offset16(sub, 8), 10)
                } else {
                    (None, offset16(sub, 4)?, None, 6)
                };
                let class = class_def(input_cd, glyph);
                let set_count = u16_at(sub, sets_at)?;
                if class >= set_count {
                    return None;
                }
                let set = offset16(sub, sets_at + 2 + usize::from(class) * 2)?;
                let rules = u16_at(set, 0)?;
                for k in 0..usize::from(rules) {
                    let Some(rule) = offset16(set, 2 + k * 2) else {
                        continue;
                    };
                    let mut r = Reader::new(rule);
                    let backtrack: Vec<u16> = if chained {
                        let n = r.u16()?;
                        (0..n).filter_map(|_| r.u16()).collect()
                    } else {
                        Vec::new()
                    };
                    let input_count = r.u16()?;
                    let record_count_inline = if chained { None } else { Some(r.u16()?) };
                    let input: Vec<u16> = (1..input_count).filter_map(|_| r.u16()).collect();
                    let lookahead: Vec<u16> = if chained {
                        let n = r.u16()?;
                        (0..n).filter_map(|_| r.u16()).collect()
                    } else {
                        Vec::new()
                    };
                    let record_count = match record_count_inline {
                        Some(c) => c,
                        None => r.u16()?,
                    };
                    let records = Self::read_records(rule, r.pos(), record_count);
                    let mk = |cd: Option<&'a [u8]>, c: u16| -> Box<dyn Fn(u16) -> bool + 'a> {
                        Box::new(move |g| cd.map_or(0, |d| class_def(d, g)) == c)
                    };
                    let input_tests: Vec<Box<dyn Fn(u16) -> bool>> =
                        input.iter().map(|&c| mk(Some(input_cd), c)).collect();
                    let refs: Vec<&dyn Fn(u16) -> bool> =
                        input_tests.iter().map(AsRef::as_ref).collect();
                    let Some(positions) = self.match_input(i, &refs) else {
                        continue;
                    };
                    let back_tests: Vec<Box<dyn Fn(u16) -> bool>> =
                        backtrack.iter().map(|&c| mk(back_cd, c)).collect();
                    let back_refs: Vec<&dyn Fn(u16) -> bool> =
                        back_tests.iter().map(AsRef::as_ref).collect();
                    let ahead_tests: Vec<Box<dyn Fn(u16) -> bool>> =
                        lookahead.iter().map(|&c| mk(ahead_cd, c)).collect();
                    let ahead_refs: Vec<&dyn Fn(u16) -> bool> =
                        ahead_tests.iter().map(AsRef::as_ref).collect();
                    let last = *positions.last()?;
                    if self.match_backtrack(i, &back_refs)
                        && self.match_lookahead(last, &ahead_refs)
                    {
                        return Some(self.run_records(positions, &records));
                    }
                }
                None
            }
            3 => {
                let mut r = Reader::new(sub);
                r.seek(2);
                let read_covs = |r: &mut Reader<'a>| -> Option<Vec<&'a [u8]>> {
                    let n = r.u16()?;
                    (0..n)
                        .map(|_| {
                            let off = r.u16()?;
                            sub.get(usize::from(off)..)
                        })
                        .collect()
                };
                let (back, input, ahead, record_count) = if chained {
                    let back = read_covs(&mut r)?;
                    let input = read_covs(&mut r)?;
                    let ahead = read_covs(&mut r)?;
                    (back, input, ahead, r.u16()?)
                } else {
                    let n = r.u16()?;
                    let records = r.u16()?;
                    let input: Option<Vec<&[u8]>> = (0..n)
                        .map(|_| {
                            let off = r.u16()?;
                            sub.get(usize::from(off)..)
                        })
                        .collect();
                    (Vec::new(), input?, Vec::new(), records)
                };
                let records = Self::read_records(sub, r.pos(), record_count);
                let first = input.first()?;
                coverage(first, glyph)?;
                let mk = |c: &'a [u8]| -> Box<dyn Fn(u16) -> bool + 'a> {
                    Box::new(move |g| coverage(c, g).is_some())
                };
                let input_tests: Vec<Box<dyn Fn(u16) -> bool>> =
                    input[1..].iter().map(|&c| mk(c)).collect();
                let refs: Vec<&dyn Fn(u16) -> bool> =
                    input_tests.iter().map(AsRef::as_ref).collect();
                let positions = self.match_input(i, &refs)?;
                let back_tests: Vec<Box<dyn Fn(u16) -> bool>> =
                    back.iter().map(|&c| mk(c)).collect();
                let back_refs: Vec<&dyn Fn(u16) -> bool> =
                    back_tests.iter().map(AsRef::as_ref).collect();
                let ahead_tests: Vec<Box<dyn Fn(u16) -> bool>> =
                    ahead.iter().map(|&c| mk(c)).collect();
                let ahead_refs: Vec<&dyn Fn(u16) -> bool> =
                    ahead_tests.iter().map(AsRef::as_ref).collect();
                let last = *positions.last()?;
                if self.match_backtrack(i, &back_refs) && self.match_lookahead(last, &ahead_refs) {
                    Some(self.run_records(positions, &records))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    // ---------------------------------------------------------------- GPOS

    #[allow(clippy::cast_possible_truncation)] // Variation deltas are font-unit sized.
    fn device_delta(&self, base: &[u8], offset: u16) -> i32 {
        if offset == 0 {
            return 0;
        }
        let Some(device) = base.get(usize::from(offset)..) else {
            return 0;
        };
        if u16_at(device, 4) != Some(0x8000) {
            return 0; // Hinting device tables do not apply to unhinted layout.
        }
        let (Some(outer), Some(inner)) = (u16_at(device, 0), u16_at(device, 2)) else {
            return 0;
        };
        self.gdef.var_store().map_or(0, |s| {
            s.delta(outer, inner, self.face.coords()).round() as i32
        })
    }

    /// Read a value record of `format` at `r` (device offsets relative to `base`) and add it
    /// to the glyph at `i`.
    fn apply_value(
        &mut self,
        base: &[u8],
        r: &mut Reader<'_>,
        format: u16,
        i: usize,
    ) -> Option<()> {
        let mut v = [0i32; 4];
        for (bit, slot) in v.iter_mut().enumerate() {
            if format & (1 << bit) != 0 {
                *slot = i32::from(r.i16()?);
            }
        }
        for (bit, slot) in v.iter_mut().enumerate() {
            if format & (0x10 << bit) != 0 {
                let off = r.u16()?;
                *slot += self.device_delta(base, off);
            }
        }
        let p = &mut self.buf.pos[i];
        p.x_offset += v[0];
        p.y_offset += v[1];
        p.x_advance += v[2];
        p.y_advance += v[3];
        Some(())
    }

    #[allow(clippy::cast_possible_truncation)] // Anchor coordinates are font-unit sized.
    fn anchor(&self, data: &[u8]) -> Option<(i32, i32)> {
        let format = u16_at(data, 0)?;
        let mut x = i32::from(crate::reader::i16_at(data, 2)?);
        let mut y = i32::from(crate::reader::i16_at(data, 4)?);
        if format == 3 {
            x += self.device_delta(data, u16_at(data, 6)?);
            y += self.device_delta(data, u16_at(data, 8)?);
        }
        Some((x, y))
    }

    fn apply_gpos(&mut self, kind: u16, sub: &'a [u8], i: usize) -> Option<usize> {
        let glyph = self.buf.info[i].glyph;
        match kind {
            1 => {
                let cov = coverage(offset16(sub, 2)?, glyph)?;
                let format = u16_at(sub, 4)?;
                let size = value_size(format);
                let at = match u16_at(sub, 0)? {
                    1 => 6,
                    2 => 8 + usize::from(cov) * size,
                    _ => return None,
                };
                let mut r = Reader::at(sub, at);
                self.apply_value(sub, &mut r, format, i)?;
                Some(i + 1)
            }
            2 => self.pair(sub, i),
            3 => self.cursive(sub, i),
            4 | 6 => self.mark_attach(sub, i, kind == 6),
            5 => self.mark_lig(sub, i),
            7 => self.context(sub, i, false),
            8 => self.context(sub, i, true),
            _ => None,
        }
    }

    fn pair(&mut self, sub: &'a [u8], i: usize) -> Option<usize> {
        let glyph = self.buf.info[i].glyph;
        let cov = coverage(offset16(sub, 2)?, glyph)?;
        let f1 = u16_at(sub, 4)?;
        let f2 = u16_at(sub, 6)?;
        let j = self.next(i, false, &|_| false)?;
        let second = self.buf.info[j].glyph;
        let (s1, s2) = (value_size(f1), value_size(f2));
        match u16_at(sub, 0)? {
            1 => {
                let set = offset16(sub, 10 + usize::from(cov) * 2)?;
                let count = u16_at(set, 0)?;
                let rec = 2 + s1 + s2;
                let (mut lo, mut hi) = (0usize, usize::from(count));
                while lo < hi {
                    let mid = usize::midpoint(lo, hi);
                    let at = 2 + mid * rec;
                    let g = u16_at(set, at)?;
                    match g.cmp(&second) {
                        std::cmp::Ordering::Less => lo = mid + 1,
                        std::cmp::Ordering::Greater => hi = mid,
                        std::cmp::Ordering::Equal => {
                            let mut r = Reader::at(set, at + 2);
                            self.apply_value(sub, &mut r, f1, i)?;
                            self.apply_value(sub, &mut r, f2, j)?;
                            return Some(if f2 != 0 { j + 1 } else { j });
                        }
                    }
                }
                None
            }
            2 => {
                let c1 = class_def(offset16(sub, 8)?, glyph);
                let c2 = class_def(offset16(sub, 10)?, second);
                let n1 = u16_at(sub, 12)?;
                let n2 = u16_at(sub, 14)?;
                if c1 >= n1 || c2 >= n2 {
                    return None;
                }
                let at = 16 + (usize::from(c1) * usize::from(n2) + usize::from(c2)) * (s1 + s2);
                let mut r = Reader::at(sub, at);
                self.apply_value(sub, &mut r, f1, i)?;
                self.apply_value(sub, &mut r, f2, j)?;
                Some(if f2 != 0 { j + 1 } else { j })
            }
            _ => None,
        }
    }

    fn cursive(&mut self, sub: &'a [u8], i: usize) -> Option<usize> {
        let glyph = self.buf.info[i].glyph;
        let cov_table = offset16(sub, 2)?;
        let cov = coverage(cov_table, glyph)?;
        let exit = offset16(sub, 6 + usize::from(cov) * 4 + 2).and_then(|a| self.anchor(a))?;
        let j = self.next(i, false, &|_| false)?;
        let cov_j = coverage(cov_table, self.buf.info[j].glyph)?;
        let entry = offset16(sub, 6 + usize::from(cov_j) * 4).and_then(|a| self.anchor(a))?;
        let (pi, pj) = (self.buf.pos[i], self.buf.pos[j]);
        // Horizontal, left to right in buffer order.
        self.buf.pos[i].x_advance = exit.0 + pi.x_offset;
        let d = entry.0 + pj.x_offset;
        self.buf.pos[j].x_advance -= d;
        self.buf.pos[j].x_offset -= d;
        let (mut child, mut parent) = (i, j);
        let mut y = entry.1 - exit.1;
        if self.flags & lookup_flag::RIGHT_TO_LEFT == 0 {
            std::mem::swap(&mut child, &mut parent);
            y = -y;
        }
        let chain = parent.cast_signed() - child.cast_signed();
        self.buf.pos[child].attach_type = ATTACH_CURSIVE;
        self.buf.pos[child].attach_chain = i16::try_from(chain).unwrap_or(0);
        self.buf.pos[child].y_offset = y;
        // Break a cycle if the parent pointed back at the child.
        if self.buf.pos[parent].attach_chain != 0
            && parent.cast_signed() + isize::from(self.buf.pos[parent].attach_chain)
                == child.cast_signed()
        {
            self.buf.pos[parent].attach_chain = 0;
        }
        Some(j)
    }

    fn mark_record(
        &self,
        sub: &'a [u8],
        mark_cov: u16,
        array_at: usize,
    ) -> Option<(u16, (i32, i32))> {
        let array = offset16(sub, array_at)?;
        let at = 2 + usize::from(mark_cov) * 4;
        let class = u16_at(array, at)?;
        let anchor = offset16(array, at + 2).and_then(|a| self.anchor(a))?;
        Some((class, anchor))
    }

    fn attach(
        &mut self,
        mark: usize,
        base: usize,
        base_anchor: (i32, i32),
        mark_anchor: (i32, i32),
    ) {
        let p = &mut self.buf.pos[mark];
        p.x_offset = base_anchor.0 - mark_anchor.0;
        p.y_offset = base_anchor.1 - mark_anchor.1;
        p.attach_type = ATTACH_MARK;
        p.attach_chain = i16::try_from(base.cast_signed() - mark.cast_signed()).unwrap_or(0);
    }

    fn mark_attach(&mut self, sub: &'a [u8], i: usize, mark_to_mark: bool) -> Option<usize> {
        let glyph = self.buf.info[i].glyph;
        let mark_cov = coverage(offset16(sub, 2)?, glyph)?;
        let class_count = u16_at(sub, 6)?;
        // Find the base: the previous glyph (mark-to-mark) or previous non-mark.
        let saved = self.flags;
        if !mark_to_mark {
            self.flags =
                (self.flags & !lookup_flag::MARK_ATTACHMENT_TYPE) | lookup_flag::IGNORE_MARKS;
        }
        let mut base = self.prev(i, false, &|_| false);
        // Attach to the first glyph of a multiple substitution only.
        while !mark_to_mark
            && let Some(b) = base
            && !self.accept_base(b)
        {
            base = self.prev(b, false, &|_| false);
        }
        self.flags = saved;
        let base = base?;
        let binfo = self.buf.info[base];
        if mark_to_mark {
            if binfo.class != glyph_class::MARK {
                return None;
            }
            let (a, b) = (self.buf.info[i], binfo);
            let good = if a.lig_id == b.lig_id {
                a.lig_id == 0 || a.lig_comp == b.lig_comp
            } else {
                (a.lig_id > 0 && a.lig_comp == 0) || (b.lig_id > 0 && b.lig_comp == 0)
            };
            if !good {
                return None;
            }
        }
        let base_cov = coverage(offset16(sub, 4)?, binfo.glyph)?;
        let (class, mark_anchor) = self.mark_record(sub, mark_cov, 8)?;
        if class >= class_count {
            return None;
        }
        let base_array = offset16(sub, 10)?;
        let at = 2 + (usize::from(base_cov) * usize::from(class_count) + usize::from(class)) * 2;
        let base_anchor = offset16(base_array, at).and_then(|a| self.anchor(a))?;
        self.attach(i, base, base_anchor, mark_anchor);
        Some(i + 1)
    }

    /// `MarkBasePos`'s base filter: skip later components of a multiple substitution,
    /// unless a mark separates them.
    fn accept_base(&self, idx: usize) -> bool {
        let info = &self.buf.info;
        let cur = info[idx];
        if !cur.multiplied() || cur.lig_comp == 0 || idx == 0 {
            return true;
        }
        let prev = info[idx - 1];
        prev.is_mark()
            || !prev.multiplied()
            || cur.lig_id != prev.lig_id
            || cur.lig_comp != prev.lig_comp.wrapping_add(1)
    }

    fn mark_lig(&mut self, sub: &'a [u8], i: usize) -> Option<usize> {
        let glyph = self.buf.info[i].glyph;
        let mark_cov = coverage(offset16(sub, 2)?, glyph)?;
        let class_count = u16_at(sub, 6)?;
        let saved = self.flags;
        self.flags = (self.flags & !lookup_flag::MARK_ATTACHMENT_TYPE) | lookup_flag::IGNORE_MARKS;
        let base = self.prev(i, false, &|_| false);
        self.flags = saved;
        let base = base?;
        let lig_cov = coverage(offset16(sub, 4)?, self.buf.info[base].glyph)?;
        let (class, mark_anchor) = self.mark_record(sub, mark_cov, 8)?;
        if class >= class_count {
            return None;
        }
        let lig_array = offset16(sub, 10)?;
        let attach = offset16(lig_array, 2 + usize::from(lig_cov) * 2)?;
        let comps = u16_at(attach, 0)?;
        if comps == 0 {
            return None;
        }
        let (m, b) = (self.buf.info[i], self.buf.info[base]);
        let comp = if b.lig_id != 0 && m.lig_id == b.lig_id && m.lig_comp > 0 {
            u16::from(m.lig_comp).min(comps) - 1
        } else {
            comps - 1
        };
        let at = 2 + (usize::from(comp) * usize::from(class_count) + usize::from(class)) * 2;
        let base_anchor = offset16(attach, at).and_then(|a| self.anchor(a))?;
        self.attach(i, base, base_anchor, mark_anchor);
        Some(i + 1)
    }
}

const fn value_size(format: u16) -> usize {
    (format & 0xff).count_ones() as usize * 2
}

/// Resolve mark and cursive attachment chains into absolute offsets.
pub fn propagate_attachments(pos: &mut [Pos], forward: bool) {
    fn resolve(pos: &mut [Pos], i: usize, forward: bool, depth: u8) {
        let chain = pos[i].attach_chain;
        if chain == 0 || depth > 32 {
            return;
        }
        let kind = pos[i].attach_type;
        pos[i].attach_chain = 0;
        let Some(j) = i
            .checked_add_signed(isize::from(chain))
            .filter(|&j| j < pos.len())
        else {
            return;
        };
        resolve(pos, j, forward, depth + 1);
        if kind == ATTACH_CURSIVE {
            pos[i].y_offset += pos[j].y_offset;
            return;
        }
        pos[i].x_offset += pos[j].x_offset;
        pos[i].y_offset += pos[j].y_offset;
        if j < i {
            if forward {
                for k in j..i {
                    pos[i].x_offset -= pos[k].x_advance;
                    pos[i].y_offset -= pos[k].y_advance;
                }
            } else {
                for k in j + 1..=i {
                    pos[i].x_offset += pos[k].x_advance;
                    pos[i].y_offset += pos[k].y_advance;
                }
            }
        } else if forward {
            for k in i..j {
                pos[i].x_offset += pos[k].x_advance;
                pos[i].y_offset += pos[k].y_advance;
            }
        } else {
            for k in i + 1..=j {
                pos[i].x_offset -= pos[k].x_advance;
                pos[i].y_offset -= pos[k].y_advance;
            }
        }
    }
    for i in 0..pos.len() {
        resolve(pos, i, forward, 0);
    }
}

/// Apply horizontal kerning pairs from a `kern` table (format 0 subtables, both the
/// Microsoft and Apple headers).
pub fn kern_table(face: &Face<'_>, buf: &mut Buffer) {
    let Some(kern) = face.table(tags::KERN) else {
        return;
    };
    let pairs = kern_pairs(kern);
    if pairs.is_empty() {
        return;
    }
    for k in 0..buf.info.len().saturating_sub(1) {
        if buf.info[k].class == glyph_class::MARK {
            continue;
        }
        let Some(next) = (k + 1..buf.info.len()).find(|&n| buf.info[n].class != glyph_class::MARK)
        else {
            break;
        };
        let key = (u32::from(buf.info[k].glyph) << 16) | u32::from(buf.info[next].glyph);
        if let Ok(idx) = pairs.binary_search_by_key(&key, |p| p.0) {
            buf.pos[k].x_advance += i32::from(pairs[idx].1);
        }
    }
}

fn kern_pairs(kern: &[u8]) -> Vec<(u32, i16)> {
    let mut out = Vec::new();
    let version = u16_at(kern, 0).unwrap_or(0);
    let (count, mut at) = if version == 0 {
        (u32::from(u16_at(kern, 2).unwrap_or(0)), 4usize)
    } else {
        (crate::reader::u32_at(kern, 4).unwrap_or(0), 8usize)
    };
    for _ in 0..count.min(64) {
        let (length, format, horizontal, cross) = if version == 0 {
            let len = usize::from(u16_at(kern, at + 2).unwrap_or(0));
            let cov = u16_at(kern, at + 4).unwrap_or(0);
            (len, cov >> 8, cov & 1 != 0, cov & 4 != 0)
        } else {
            let len = crate::reader::u32_at(kern, at).unwrap_or(0) as usize;
            let cov = u16_at(kern, at + 4).unwrap_or(0);
            (len, cov & 0xff, cov & 0x8000 == 0, cov & 0x4000 != 0)
        };
        let header = if version == 0 { 6 } else { 8 };
        if format == 0 && horizontal && !cross {
            let n = usize::from(u16_at(kern, at + header).unwrap_or(0));
            for p in 0..n {
                let r = at + header + 8 + p * 6;
                if let (Some(l), Some(rg), Some(v)) = (
                    u16_at(kern, r),
                    u16_at(kern, r + 2),
                    crate::reader::i16_at(kern, r + 4),
                ) {
                    out.push(((u32::from(l) << 16) | u32::from(rg), v));
                }
            }
        }
        if length == 0 {
            break;
        }
        at += length;
    }
    out.sort_unstable_by_key(|p| p.0);
    out.dedup_by_key(|p| p.0);
    out
}

/// Whether `GSUB` lookup `index` would substitute the glyph sequence `glyphs` on its own
/// (`hb_ot_layout_lookup_would_substitute`). With `zero_context`, chained rules that need
/// backtrack or lookahead glyphs do not count.
pub fn would_substitute(
    table: &LayoutTable<'_>,
    index: u16,
    glyphs: &[u16],
    zero_context: bool,
) -> bool {
    let Some(lookup) = table.lookup(index) else {
        return false;
    };
    let Some(&first) = glyphs.first() else {
        return false;
    };
    lookup.subtables.iter().any(|sub| {
        would_apply_subtable(lookup.kind, sub, first, glyphs, zero_context).unwrap_or(false)
    })
}

#[allow(clippy::too_many_lines)] // One arm per lookup type and context format.
fn would_apply_subtable(
    kind: u16,
    sub: &[u8],
    first: u16,
    glyphs: &[u16],
    zero_context: bool,
) -> Option<bool> {
    let read_u16s = |data: &[u8], at: usize, n: usize| -> Option<Vec<u16>> {
        (0..n).map(|k| u16_at(data, at + k * 2)).collect()
    };
    match kind {
        1..=3 => Some(glyphs.len() == 1 && coverage(offset16(sub, 2)?, first).is_some()),
        4 => {
            let cov = coverage(offset16(sub, 2)?, first)?;
            let set = offset16(sub, 6 + usize::from(cov) * 2)?;
            let count = u16_at(set, 0)?;
            for l in 0..usize::from(count) {
                let Some(lig) = offset16(set, 2 + l * 2) else {
                    continue;
                };
                let comps = usize::from(u16_at(lig, 2)?);
                if comps != glyphs.len() {
                    continue;
                }
                if (1..comps).all(|c| u16_at(lig, 4 + (c - 1) * 2) == Some(glyphs[c])) {
                    return Some(true);
                }
            }
            Some(false)
        }
        5 | 6 => {
            let chained = kind == 6;
            match u16_at(sub, 0)? {
                1 | 2 => {
                    let format = u16_at(sub, 0)?;
                    let (input_cd, sets_at) = if format == 1 {
                        (None, 4)
                    } else if chained {
                        (Some(offset16(sub, 6)?), 10)
                    } else {
                        (Some(offset16(sub, 4)?), 6)
                    };
                    let set_index = match input_cd {
                        None => coverage(offset16(sub, 2)?, first)?,
                        Some(cd) => {
                            coverage(offset16(sub, 2)?, first)?;
                            class_def(cd, first)
                        }
                    };
                    if set_index >= u16_at(sub, sets_at)? {
                        return Some(false);
                    }
                    let set = offset16(sub, sets_at + 2 + usize::from(set_index) * 2)?;
                    let matches = |g: u16, want: u16| {
                        input_cd.map_or(g == want, |cd| class_def(cd, g) == want)
                    };
                    for k in 0..usize::from(u16_at(set, 0)?) {
                        let Some(rule) = offset16(set, 2 + k * 2) else {
                            continue;
                        };
                        let mut r = Reader::new(rule);
                        let back = if chained { r.u16()? } else { 0 };
                        r.skip(usize::from(back) * 2);
                        let input_count = usize::from(r.u16()?);
                        if !chained {
                            r.skip(2);
                        }
                        let input = read_u16s(rule, r.pos(), input_count.saturating_sub(1))?;
                        r.skip(input_count.saturating_sub(1) * 2);
                        let ahead = if chained { r.u16()? } else { 0 };
                        if zero_context && chained && (back != 0 || ahead != 0) {
                            continue;
                        }
                        if input_count == glyphs.len()
                            && input.iter().zip(&glyphs[1..]).all(|(&w, &g)| matches(g, w))
                        {
                            return Some(true);
                        }
                    }
                    Some(false)
                }
                3 => {
                    let mut r = Reader::new(sub);
                    r.seek(2);
                    let read_covs = |r: &mut Reader<'_>| -> Option<Vec<u16>> {
                        let n = usize::from(r.u16()?);
                        (0..n).map(|_| r.u16()).collect()
                    };
                    let (back, input, ahead) = if chained {
                        let back = read_covs(&mut r)?;
                        let input = read_covs(&mut r)?;
                        let ahead = read_covs(&mut r)?;
                        (back.len(), input, ahead.len())
                    } else {
                        let n = usize::from(r.u16()?);
                        r.skip(2);
                        let input: Option<Vec<u16>> = (0..n).map(|_| r.u16()).collect();
                        (0, input?, 0)
                    };
                    if zero_context && chained && (back != 0 || ahead != 0) {
                        return Some(false);
                    }
                    Some(
                        input.len() == glyphs.len()
                            && input.iter().zip(glyphs).all(|(&off, &g)| {
                                sub.get(usize::from(off)..)
                                    .is_some_and(|c| coverage(c, g).is_some())
                            }),
                    )
                }
                _ => Some(false),
            }
        }
        8 => {
            let cov = offset16(sub, 2)?;
            let back = u16_at(sub, 4)?;
            let ahead = u16_at(sub, 6 + usize::from(back) * 2)?;
            Some(
                glyphs.len() == 1
                    && coverage(cov, first).is_some()
                    && (!zero_context || (back == 0 && ahead == 0)),
            )
        }
        _ => Some(false),
    }
}
