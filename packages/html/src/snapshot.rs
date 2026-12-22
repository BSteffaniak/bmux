//! Backend-independent queries over a [`LayoutSnapshot`].
//!
//! Row bands, hit testing, text search and fragment lookup all read the same
//! geometry, so painting, clipping, hit regions and scrolling agree.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::models::{Band, CellPoint, CellRect, LayoutSnapshot, NodeId};

/// Rows per band when a backend does not choose otherwise.
pub const DEFAULT_BAND_ROWS: u32 = 32;

/// Rebuild `snapshot.bands` so they cover `0..snapshot.rows` in slices of
/// `band_rows` rows, listing every item that touches each slice.
pub fn index_bands(snapshot: &mut LayoutSnapshot, band_rows: u32) {
    let band_rows = band_rows.max(1);
    let count = snapshot.rows.div_ceil(band_rows).max(1);
    let mut bands: Vec<Band> = (0..count)
        .map(|index| Band {
            rows: index * band_rows..((index + 1) * band_rows).min(snapshot.rows.max(1)),
            ..Band::default()
        })
        .collect();
    let mut place = |rows: Range<u32>, push: &mut dyn FnMut(&mut Band)| {
        if rows.is_empty() {
            return;
        }
        let first = (rows.start / band_rows).min(count - 1);
        let last = ((rows.end - 1) / band_rows).min(count - 1);
        for band in &mut bands[first as usize..=last as usize] {
            push(band);
        }
    };
    for (index, item) in snapshot.boxes.iter().enumerate() {
        let index = index_u32(index);
        place(item.rect.rows(), &mut |band| band.boxes.push(index));
    }
    for (index, rule) in snapshot.rules.iter().enumerate() {
        let index = index_u32(index);
        let rows = match rule.axis {
            crate::models::RuleAxis::Horizontal => rule.start.row..rule.start.row + 1,
            crate::models::RuleAxis::Vertical => {
                rule.start.row..rule.start.row.saturating_add(rule.length)
            }
        };
        place(rows, &mut |band| band.rules.push(index));
    }
    for (index, run) in snapshot.runs.iter().enumerate() {
        let index = index_u32(index);
        place(run.origin.row..run.origin.row + 1, &mut |band| {
            band.runs.push(index);
        });
    }
    for (index, island) in snapshot.islands.iter().enumerate() {
        let index = index_u32(index);
        place(island.rect.rows(), &mut |band| band.islands.push(index));
    }
    for band in &mut bands {
        band.signature = band_signature(snapshot, band);
    }
    snapshot.bands = bands;
}

/// Hash of what `band` paints (see [`Band::signature`]).
fn band_signature(snapshot: &LayoutSnapshot, band: &Band) -> u64 {
    use std::hash::{Hash, Hasher};
    if band.boxes.is_empty()
        && band.rules.is_empty()
        && band.runs.is_empty()
        && band.islands.is_empty()
    {
        // Most bands of a long page list nothing (metadata is listed where it shows): a
        // cheap mix of the rows alone.
        return empty_signature(&band.rows);
    }
    let mut hasher = Mix::default();
    band.rows.hash(&mut hasher);
    for &index in &band.boxes {
        snapshot.boxes[index as usize].hash(&mut hasher);
    }
    for &index in &band.rules {
        snapshot.rules[index as usize].hash(&mut hasher);
    }
    for &index in &band.runs {
        snapshot.runs[index as usize].hash(&mut hasher);
    }
    for &index in &band.islands {
        snapshot.islands[index as usize].hash(&mut hasher);
    }
    hasher.finish()
}

/// A fast 64-bit hasher for band signatures (word-at-a-time multiply-rotate mixing with a
/// final avalanche): signatures are compared, never kept across builds of the engine.
#[derive(Default)]
struct Mix(u64);

impl std::hash::Hasher for Mix {
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for word in words {
            self.mix(u64::from_le_bytes(*word));
        }
        if !rest.is_empty() {
            let mut word = [0; 8];
            word[..rest.len()].copy_from_slice(rest);
            self.mix(u64::from_le_bytes(word) ^ (rest.len() as u64) << 59);
        }
    }

    fn write_u8(&mut self, value: u8) {
        self.mix(u64::from(value));
    }

    fn write_u32(&mut self, value: u32) {
        self.mix(u64::from(value));
    }

    fn write_u64(&mut self, value: u64) {
        self.mix(value);
    }

    fn write_usize(&mut self, value: usize) {
        self.mix(value as u64);
    }

    fn finish(&self) -> u64 {
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

impl Mix {
    const fn mix(&mut self, word: u64) {
        self.0 = (self.0 ^ word)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(29);
    }
}

/// The signature of a band that lists nothing (`SplitMix64` over its rows).
const fn empty_signature(rows: &Range<u32>) -> u64 {
    let mut z = ((rows.start as u64) << 32 | rows.end as u64) ^ 0x6a09_e667_f3bc_c908;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn index_u32(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

/// What lies under a document cell.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HitTarget {
    /// The deepest element painted there.
    pub node: Option<NodeId>,
    /// The link (index into [`LayoutSnapshot::links`]) covering the cell.
    pub link: Option<u32>,
    /// The island (index into [`LayoutSnapshot::islands`]) covering the cell.
    pub island: Option<u32>,
}

/// Hit test `point` against the snapshot's painted geometry: text and islands
/// first (they paint above boxes), then boxes from the top of the paint order.
#[must_use]
pub fn hit_test(snapshot: &LayoutSnapshot, point: CellPoint) -> HitTarget {
    let visible = |clip: Option<CellRect>| clip.is_none_or(|clip| clip.contains(point));
    let link = snapshot
        .links
        .iter()
        .position(|link| link.rects.iter().any(|rect| rect.contains(point)))
        .map(index_u32);
    if let Some(run) = snapshot
        .runs
        .iter()
        .rev()
        .find(|run| run.rect().contains(point) && visible(run.clip))
    {
        return HitTarget {
            node: Some(run.node),
            link: link.or(run.link),
            island: None,
        };
    }
    if let Some((index, island)) = snapshot
        .islands
        .iter()
        .enumerate()
        .rev()
        .find(|(_, island)| island.rect.contains(point) && visible(island.clip))
    {
        return HitTarget {
            node: Some(island.node),
            link: link.or(island.link),
            island: Some(index_u32(index)),
        };
    }
    let node = snapshot
        .boxes
        .iter()
        .rev()
        .find(|item| item.rect.contains(point) && visible(item.clip))
        .map(|item| item.node);
    HitTarget {
        node,
        link,
        island: None,
    }
}

/// One occurrence of a search query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindMatch {
    /// The block whose text matched.
    pub context: NodeId,
    /// Byte range of the match within the block's text.
    pub source: Range<u32>,
    /// The cells the match covers, one rectangle per row.
    pub rects: Vec<CellRect>,
}

/// Find `query` in the laid-out text, ignoring ASCII case. Matches may span
/// runs and wrapped lines within one block. Generated text (list markers) is
/// not searched.
///
/// Only the text in `snapshot` is searched. A layout snapshot leaves out what clips hide
/// entirely (text a scroll container has scrolled away), so on one this finds what can be
/// shown without scrolling a container; [`crate::Document::find_all`] searches the whole
/// document and says how to reveal each match.
#[must_use]
pub fn find(snapshot: &LayoutSnapshot, query: &str) -> Vec<FindMatch> {
    if query.is_empty() {
        return Vec::new();
    }
    let needle = query.to_ascii_lowercase();
    let mut contexts: BTreeMap<NodeId, Vec<usize>> = BTreeMap::new();
    for (index, run) in snapshot.runs.iter().enumerate() {
        if run.kind == crate::models::TextRunKind::Content {
            contexts.entry(run.context).or_default().push(index);
        }
    }
    let mut matches = Vec::new();
    for (context, mut runs) in contexts {
        runs.sort_by_key(|&index| snapshot.runs[index].source.start);
        // Reconstruct the block's text from its runs, with one space standing in
        // for any collapsed gap, and map each byte back to its run and offset.
        let mut text: Vec<u8> = Vec::new();
        let mut map: Vec<(usize, u32, u32)> = Vec::new(); // (run, run byte, source byte)
        let mut cursor: Option<u32> = None;
        for &index in &runs {
            let run = &snapshot.runs[index];
            if cursor.is_some_and(|end| end < run.source.start) {
                text.push(b' ');
                map.push((usize::MAX, 0, run.source.start.saturating_sub(1)));
            }
            for (offset, byte) in run.text.bytes().enumerate() {
                let offset = index_u32(offset);
                text.push(byte.to_ascii_lowercase());
                map.push((index, offset, run.source.start + offset));
            }
            cursor = Some(run.source.end);
        }
        let hay = text.as_slice();
        let needle = needle.as_bytes();
        let mut start = 0;
        while start + needle.len() <= hay.len() {
            if &hay[start..start + needle.len()] == needle {
                let range = start..start + needle.len();
                let rects = match_rects(snapshot, &map[range.clone()]);
                matches.push(FindMatch {
                    context,
                    source: map[range.start].2..map[range.end - 1].2 + 1,
                    rects,
                });
                start += needle.len();
            } else {
                start += 1;
            }
        }
    }
    matches
}

fn match_rects(snapshot: &LayoutSnapshot, bytes: &[(usize, u32, u32)]) -> Vec<CellRect> {
    let mut per_run: BTreeMap<usize, (u32, u32)> = BTreeMap::new();
    for &(run, offset, _) in bytes {
        if run == usize::MAX {
            continue;
        }
        let entry = per_run.entry(run).or_insert((offset, offset));
        entry.0 = entry.0.min(offset);
        entry.1 = entry.1.max(offset);
    }
    let mut rects = Vec::new();
    for (run, (first, last)) in per_run {
        let run = &snapshot.runs[run];
        let covered: Vec<_> = run
            .clusters
            .iter()
            .filter(|cluster| cluster.text.start <= last && cluster.text.end > first)
            .collect();
        let (Some(head), Some(tail)) = (covered.first(), covered.last()) else {
            continue;
        };
        let col = run.origin.col + head.offset;
        let right = run.origin.col + tail.offset + u32::from(tail.width);
        rects.push(CellRect::new(
            col,
            run.origin.row,
            right.saturating_sub(col),
            1,
        ));
    }
    rects
}

/// A scroll container offset to apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollTarget {
    /// The scroll container.
    pub node: NodeId,
    /// Its new offset in cells (columns, rows).
    pub offset: CellPoint,
}

/// A match anywhere in the document, with how to bring it into view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentMatch {
    /// The match, its rectangles where they are once `scrolls` are applied (document
    /// cells; the host scrolls the root to them).
    pub found: FindMatch,
    /// The scroll containers to move, innermost first, so the match shows in all of them
    /// (empty when it shows already).
    pub scrolls: Vec<ScrollTarget>,
}

impl DocumentMatch {
    /// Whether the match shows without scrolling a container.
    #[must_use]
    pub const fn shown(&self) -> bool {
        self.scrolls.is_empty()
    }
}

/// A link, anchor or focus target anywhere in the document, with how to bring it into
/// view ([`crate::Document::reveal_target`] applies it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentTarget {
    /// Its node.
    pub node: NodeId,
    /// Its bounds once `scrolls` are applied (document cells; the host scrolls the root
    /// to them).
    pub rect: CellRect,
    /// The scroll containers to move, innermost first, so it shows in all of them (empty
    /// when it shows already).
    pub scrolls: Vec<ScrollTarget>,
}

/// The focus target sequential focus navigation moves to, with how to bring it into view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusStep {
    /// The target, its rectangle where it is once `target.scrolls` are applied.
    pub focusable: crate::models::Focusable,
    /// Where it is and the scrolls that show it.
    pub target: DocumentTarget,
}

/// How to reveal `rect` of `node`, found in the unscrolled document (see [`reveal_match`]).
#[must_use]
pub fn reveal_rect(
    current: &LayoutSnapshot,
    chain: &[NodeId],
    node: NodeId,
    rect: CellRect,
) -> DocumentTarget {
    let found = reveal_match(
        current,
        chain,
        FindMatch {
            context: node,
            source: 0..0,
            rects: vec![rect],
        },
    );
    DocumentTarget {
        node,
        rect: found.found.rects.first().copied().unwrap_or(rect),
        scrolls: found.scrolls,
    }
}

/// How to reveal a match found in the unscrolled document.
///
/// `found.rects` are the match's rectangles with every scroll container at offset zero;
/// `chain` lists the scroll containers around it, innermost first, as `current` reports
/// them (scrollports and offsets as shown now). Each container scrolls the least that
/// brings the match's bounds inside its scrollport (its start when it does not fit).
#[must_use]
pub fn reveal_match(
    current: &LayoutSnapshot,
    chain: &[NodeId],
    mut found: FindMatch,
) -> DocumentMatch {
    let containers: Vec<&crate::models::ScrollContainer> = chain
        .iter()
        .filter_map(|node| current.scroll_containers.iter().find(|c| c.node == *node))
        .collect();
    let Some(bounds) = found.rects.iter().copied().reduce(|a, b| {
        let (col, row) = (a.col.min(b.col), a.row.min(b.row));
        CellRect::new(
            col,
            row,
            a.right().max(b.right()) - col,
            a.bottom().max(b.bottom()) - row,
        )
    }) else {
        return DocumentMatch {
            found,
            scrolls: Vec::new(),
        };
    };
    // Offsets per container, as shown now; the bounds sit at their unscrolled position
    // less every container's offset.
    let mut offsets: Vec<(i64, i64)> = containers
        .iter()
        .map(|c| (i64::from(c.offset.col), i64::from(c.offset.row)))
        .collect();
    let place = |offsets: &[(i64, i64)]| {
        let (dx, dy) = offsets
            .iter()
            .fold((0, 0), |(x, y), (ox, oy)| (x + ox, y + oy));
        (i64::from(bounds.col) - dx, i64::from(bounds.row) - dy)
    };
    let mut scrolls = Vec::new();
    for (index, container) in containers.iter().enumerate() {
        let (col, row) = place(&offsets);
        let port = container.rect;
        let fit = |start: i64, len: i64, port_start: i64, port_len: i64| -> i64 {
            if start < port_start || len > port_len {
                start - port_start
            } else if start + len > port_start + port_len {
                start + len - (port_start + port_len)
            } else {
                0
            }
        };
        let max = container.max_offset();
        let (ox, oy) = offsets[index];
        let nx = (ox
            + fit(
                col,
                i64::from(bounds.width),
                i64::from(port.col),
                i64::from(port.width),
            ))
        .clamp(0, i64::from(max.col));
        let ny = (oy
            + fit(
                row,
                i64::from(bounds.height),
                i64::from(port.row),
                i64::from(port.height),
            ))
        .clamp(0, i64::from(max.row));
        if (nx, ny) != (ox, oy) {
            offsets[index] = (nx, ny);
            scrolls.push(ScrollTarget {
                node: container.node,
                offset: CellPoint::new(
                    u32::try_from(nx).unwrap_or(0),
                    u32::try_from(ny).unwrap_or(0),
                ),
            });
        }
    }
    let (dx, dy) = offsets
        .iter()
        .fold((0, 0), |(x, y), (ox, oy)| (x + ox, y + oy));
    for rect in &mut found.rects {
        rect.col = u32::try_from((i64::from(rect.col) - dx).max(0)).unwrap_or(0);
        rect.row = u32::try_from((i64::from(rect.row) - dy).max(0)).unwrap_or(0);
    }
    DocumentMatch { found, scrolls }
}

/// The border box of the element a fragment (`#name`) names.
#[must_use]
pub fn anchor_rect(snapshot: &LayoutSnapshot, fragment: &str) -> Option<CellRect> {
    let name = fragment.strip_prefix('#').unwrap_or(fragment);
    snapshot
        .anchors
        .iter()
        .find(|anchor| &*anchor.name == name)
        .map(|anchor| anchor.rect)
}
