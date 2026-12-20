//! The shaping buffer: glyph records, positions and cluster bookkeeping.

use super::unicode;
use crate::tables::layout::glyph_class;

/// Substitution history bits (`Info::props`).
pub mod props {
    /// Touched by any `GSUB` substitution.
    pub const SUBSTITUTED: u8 = 1;
    /// Produced by a ligature substitution.
    pub const LIGATED: u8 = 2;
    /// A component of a multiple substitution.
    pub const MULTIPLIED: u8 = 4;
}

/// A glyph being shaped.
#[derive(Debug, Clone, Copy, Default)]
pub struct Info {
    /// Glyph id (valid once characters are mapped).
    pub glyph: u16,
    /// UTF-8 byte offset of the cluster.
    pub cluster: u32,
    /// The character (after shaper rewrites such as mirroring or decomposition).
    pub codepoint: u32,
    /// Feature mask bits.
    pub mask: u32,
    /// Glyph class (`GDEF` or synthesized).
    pub class: u8,
    /// [`props`] bits.
    pub props: u8,
    /// Ligature id (0 when not part of a ligature).
    pub lig_id: u8,
    /// Ligature component this glyph or mark belongs to (1-based; 0 on the ligature).
    pub lig_comp: u8,
    /// Number of components of a ligature glyph.
    pub lig_num_comps: u8,
    /// 0 none, 1 ZWJ, 2 ZWNJ, 3 other default ignorable.
    pub ignorable: u8,
    /// A default ignorable that `GSUB` does not skip (see [`unicode::is_hidden`]).
    pub hidden: bool,
    /// Grapheme continuation (merged into the previous cluster).
    pub continuation: bool,
    /// Unicode general category.
    pub gc: u8,
    /// Modified combining class (marks only).
    pub ccc: u8,
    /// Syllable: serial in the high nibble, shaper-defined type in the low nibble.
    pub syllable: u8,
    /// Shaper category (Indic, Khmer, Myanmar, USE).
    pub cat: u8,
    /// Shaper auxiliary value (Indic position, joining action, Hangul jamo feature).
    pub aux: u8,
}

impl Info {
    /// A record for `codepoint` at `cluster` with its Unicode properties set.
    #[must_use]
    pub fn new(codepoint: u32, cluster: u32) -> Self {
        let mut info = Self {
            cluster,
            codepoint,
            ..Self::default()
        };
        info.set_unicode_props();
        info
    }

    /// Recompute the Unicode-derived fields from `codepoint`.
    pub fn set_unicode_props(&mut self) {
        let cp = self.codepoint;
        self.gc = unicode::general_category(cp);
        self.ignorable = 0;
        self.hidden = false;
        self.ccc = 0;
        if cp >= 0x80 && unicode::is_default_ignorable(cp) {
            self.ignorable = match cp {
                0x200D => 1,
                0x200C => 2,
                _ => 3,
            };
            self.hidden = unicode::is_hidden(cp);
        }
        if cp >= 0x80 && unicode::is_mark_category(self.gc) {
            self.continuation = true;
            self.ccc = unicode::modified_combining_class(cp);
        }
    }

    /// Whether the character is a Unicode mark.
    #[must_use]
    pub const fn is_unicode_mark(&self) -> bool {
        unicode::is_mark_category(self.gc)
    }

    /// Whether the glyph class is mark.
    #[must_use]
    pub const fn is_mark(&self) -> bool {
        self.class == glyph_class::MARK
    }

    /// Whether the glyph came from a ligature substitution.
    #[must_use]
    pub const fn ligated(&self) -> bool {
        self.props & props::LIGATED != 0
    }

    /// Whether the glyph is a multiple-substitution component.
    #[must_use]
    pub const fn multiplied(&self) -> bool {
        self.props & props::MULTIPLIED != 0
    }

    /// Whether any substitution touched the glyph.
    #[must_use]
    pub const fn substituted(&self) -> bool {
        self.props & props::SUBSTITUTED != 0
    }

    /// Ligated, and not expanded again afterwards.
    #[must_use]
    pub const fn ligated_and_didnt_multiply(&self) -> bool {
        self.ligated() && !self.multiplied()
    }

    /// ZWJ.
    #[must_use]
    pub const fn is_zwj(&self) -> bool {
        self.ignorable == 1
    }

    /// ZWNJ.
    #[must_use]
    pub const fn is_zwnj(&self) -> bool {
        self.ignorable == 2
    }
}

/// A glyph's position.
#[derive(Debug, Clone, Copy, Default)]
pub struct Pos {
    pub x_advance: i32,
    pub y_advance: i32,
    pub x_offset: i32,
    pub y_offset: i32,
    pub attach_type: u8,
    pub attach_chain: i16,
}

pub const ATTACH_MARK: u8 = 1;
pub const ATTACH_CURSIVE: u8 = 2;

/// Merge the clusters of `info[start..end]` into their minimum, extending over neighbours
/// that shared a merged cluster (`hb_buffer_t::merge_clusters`).
pub fn merge_clusters(info: &mut [Info], start: usize, end: usize) {
    if end.saturating_sub(start) < 2 || end > info.len() {
        return;
    }
    let (mut start, mut end) = (start, end);
    let cluster = info[start..end]
        .iter()
        .map(|i| i.cluster)
        .min()
        .unwrap_or(0);
    if cluster != info[end - 1].cluster {
        while end < info.len() && info[end - 1].cluster == info[end].cluster {
            end += 1;
        }
    }
    if cluster != info[start].cluster {
        while start > 0 && info[start - 1].cluster == info[start].cluster {
            start -= 1;
        }
    }
    for i in &mut info[start..end] {
        i.cluster = cluster;
    }
}

/// Merge clusters in an output prefix `out[start..end]`, extending in both directions
/// (`hb_buffer_t::merge_out_clusters`). `rest` is the unprocessed input after `out`.
pub fn merge_out_clusters(out: &mut [Info], rest: &mut [Info], start: usize, end: usize) {
    if end.saturating_sub(start) < 2 || end > out.len() {
        return;
    }
    let (mut start, mut end) = (start, end);
    let cluster = out[start..end].iter().map(|i| i.cluster).min().unwrap_or(0);
    while start > 0 && out[start - 1].cluster == out[start].cluster {
        start -= 1;
    }
    while end < out.len() && out[end - 1].cluster == out[end].cluster {
        end += 1;
    }
    if end == out.len() {
        let last = out[end - 1].cluster;
        for i in rest.iter_mut().take_while(|i| i.cluster == last) {
            i.cluster = cluster;
        }
    }
    for i in &mut out[start..end] {
        i.cluster = cluster;
    }
}

/// Stable insertion sort of `info[start..end]` by `key`, merging the clusters of every
/// moved run (`hb_buffer_t::sort`).
pub fn sort_merging(info: &mut [Info], start: usize, end: usize, key: impl Fn(&Info) -> u8) {
    for i in start + 1..end {
        let mut j = i;
        while j > start && key(&info[j - 1]) > key(&info[i]) {
            j -= 1;
        }
        if i == j {
            continue;
        }
        merge_clusters(info, j, i + 1);
        let t = info[i];
        info.copy_within(j..i, j + 1);
        info[j] = t;
    }
}

/// Move `info[from]` to `to` (shifting what is between).
pub fn move_info(info: &mut [Info], from: usize, to: usize) {
    if from == to {
        return;
    }
    let t = info[from];
    if from < to {
        info.copy_within(from + 1..=to, from);
    } else {
        info.copy_within(to..from, to + 1);
    }
    info[to] = t;
}

/// The syllable ranges of the buffer (runs of equal `syllable`).
pub fn syllables(info: &[Info]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < info.len() {
        let s = info[start].syllable;
        let mut end = start + 1;
        while end < info.len() && info[end].syllable == s {
            end += 1;
        }
        out.push((start, end));
        start = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn infos(clusters: &[u32]) -> Vec<Info> {
        clusters
            .iter()
            .map(|&c| Info {
                cluster: c,
                ..Info::default()
            })
            .collect()
    }

    #[test]
    fn merge_extends_over_equal_neighbours() {
        let mut v = infos(&[0, 1, 2, 2, 3]);
        merge_clusters(&mut v, 1, 3);
        let got: Vec<u32> = v.iter().map(|i| i.cluster).collect();
        assert_eq!(got, vec![0, 1, 1, 1, 3]);
    }

    #[test]
    fn sort_merges_moved_runs() {
        let mut v = infos(&[0, 1, 2]);
        v[0].aux = 2;
        v[1].aux = 1;
        v[2].aux = 3;
        sort_merging(&mut v, 0, 3, |i| i.aux);
        let got: Vec<(u8, u32)> = v.iter().map(|i| (i.aux, i.cluster)).collect();
        assert_eq!(got, vec![(1, 0), (2, 0), (3, 2)]);
    }
}
