//! Whole-document text queries over the fragment tree.
//!
//! Which text fragments a search or a list of markers needs is found from the laid-out
//! text alone, so only those are built and projected, not the whole document.

use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_layout::fragment::FragmentKind;
use bmux_layout::input::NodeKey;
use bmux_layout::tree::FragmentTree;

use crate::source::{PaintSource, Pseudo};

/// The laid-out texts of a fragment tree, with the blocks they belong to.
///
/// There is one text per inline formatting context. Whole-document text queries read the
/// index, which holds for as long as the tree (a search per keystroke reads it again).
#[derive(Debug, Clone, Default)]
pub struct TextIndex {
    texts: Vec<IndexedText>,
    /// For each block, how many of its texts are not list markers alone, and whether
    /// one of those runs right to left.
    blocks: Vec<(u32, bool)>,
    /// Every text fragment with its text (index into `texts`), in fragment order.
    fragments: Vec<(usize, u32)>,
}

/// One text of a [`TextIndex`].
#[derive(Debug, Clone)]
struct IndexedText {
    text: Arc<str>,
    /// Its block (index into [`TextIndex::blocks`]); `None` when it paints nothing.
    block: Option<u32>,
    /// Whether every fragment of it is list marker text (a marker's own text).
    marker: bool,
}

impl TextIndex {
    /// Index the laid-out texts of `tree`.
    #[must_use]
    pub fn new(tree: &FragmentTree, source: &dyn PaintSource) -> Self {
        let mut texts: Vec<IndexedText> = Vec::new();
        let mut rtl: Vec<bool> = Vec::new();
        let mut by_address: BTreeMap<usize, u32> = BTreeMap::new();
        let mut blocks_by_key: BTreeMap<NodeKey, u32> = BTreeMap::new();
        let mut fragments: Vec<(usize, u32)> = Vec::new();
        let mut last: Option<(usize, u32)> = None;
        for (index, flat) in tree.fragments() {
            let FragmentKind::Text(fragment) = &flat.fragment.kind else {
                continue;
            };
            // The fragments of one text mostly come in a row.
            let address = fragment.text.as_ptr() as usize;
            let at = match last {
                Some((seen, at)) if seen == address => at,
                _ => {
                    let at = *by_address.entry(address).or_insert_with(|| {
                        let block = owners(tree, source, index).map(|(_, block)| {
                            let next = u32::try_from(blocks_by_key.len()).unwrap_or(u32::MAX);
                            *blocks_by_key.entry(block).or_insert(next)
                        });
                        texts.push(IndexedText {
                            text: Arc::clone(&fragment.text),
                            block,
                            marker: is_marker(tree, source, index),
                        });
                        rtl.push(false);
                        u32::try_from(texts.len() - 1).unwrap_or(u32::MAX)
                    });
                    last = Some((address, at));
                    at
                }
            };
            let slot = at as usize;
            rtl[slot] |= fragment.rtl;
            // List markers inside content start their content's text.
            if texts[slot].marker && !is_marker(tree, source, index) {
                texts[slot].marker = false;
            }
            fragments.push((index, at));
        }
        let mut blocks = vec![(0_u32, false); blocks_by_key.len()];
        for (text, &rtl) in texts.iter().zip(&rtl) {
            if let Some(block) = text.block.filter(|_| !text.marker) {
                let entry = &mut blocks[block as usize];
                entry.0 += 1;
                entry.1 |= rtl;
            }
        }
        Self {
            texts,
            blocks,
            fragments,
        }
    }

    /// The text fragments a search for `query` (ASCII case-insensitive) over the painted
    /// text reads: every content text fragment of each block whose projected text may
    /// contain it, by fragment index.
    ///
    /// A block is picked unless its text cannot hold a match: a block's projected text
    /// (its runs in source order, a space standing in for every gap) holds the query's
    /// space-separated pieces only where its laid-out text holds them, because projection
    /// only drops clusters (each drop leaves a gap) and keeps their order. Blocks laid out
    /// from several texts (a search may join them), right-to-left text (clusters in visual
    /// order) and queries with an ellipsis (which projection adds) are always picked. List
    /// marker text is left out (searches read content).
    #[must_use]
    pub fn containing(
        &self,
        tree: &FragmentTree,
        source: &dyn PaintSource,
        query: &str,
    ) -> Vec<usize> {
        let needle = query.to_ascii_lowercase();
        let pieces: Vec<&[u8]> = needle
            .split(' ')
            .filter(|piece| !piece.is_empty())
            .map(str::as_bytes)
            .collect();
        let everything = pieces.is_empty() || query.contains('\u{2026}');
        let mut picked: Vec<bool> = self
            .blocks
            .iter()
            .map(|&(count, rtl)| everything || rtl || count > 1)
            .collect();
        for text in &self.texts {
            if let Some(block) = text.block.filter(|_| !text.marker)
                && !picked[block as usize]
                && holds(&text.text, &pieces)
            {
                picked[block as usize] = true;
            }
        }
        self.fragments
            .iter()
            .filter(|&&(index, at)| {
                let text = &self.texts[at as usize];
                !text.marker
                    && text.block.is_some_and(|block| picked[block as usize])
                    && !is_marker(tree, source, index)
            })
            .map(|&(index, _)| index)
            .collect()
    }

    /// The text fragments that paint list marker text, by fragment index.
    #[must_use]
    pub fn markers(&self, tree: &FragmentTree, source: &dyn PaintSource) -> Vec<usize> {
        self.fragments
            .iter()
            .map(|&(index, _)| index)
            .filter(|&index| is_marker(tree, source, index))
            .collect()
    }
}

/// Whether a text fragment paints list marker text (see the builder's runs).
fn is_marker(tree: &FragmentTree, source: &dyn PaintSource, index: usize) -> bool {
    let Some(flat) = tree.get(index) else {
        return false;
    };
    let marker = |key: NodeKey| {
        source
            .resolve(key)
            .is_some_and(|r| r.pseudo == Some(Pseudo::Marker))
    };
    if flat.node().is_some_and(marker) {
        return true;
    }
    owners(tree, source, index).is_some_and(|(style_key, _)| marker(style_key))
}

/// The key whose style a text fragment uses and the element of the block whose inline
/// formatting context holds it (as the builder finds them).
fn owners(
    tree: &FragmentTree,
    source: &dyn PaintSource,
    index: usize,
) -> Option<(NodeKey, NodeKey)> {
    let mut style_key = None;
    let mut at = tree.get(index)?.parent;
    while let Some(parent) = at {
        let flat = tree.get(parent)?;
        match (&flat.fragment.kind, flat.node()) {
            (FragmentKind::InlineBox { .. }, Some(key)) if style_key.is_none() => {
                style_key = Some(key);
            }
            (FragmentKind::Box, Some(key)) => {
                let context = source.resolve(key)?.element;
                return Some((style_key.unwrap_or(key), context));
            }
            _ => {}
        }
        at = flat.parent;
    }
    None
}

/// Whether `text` holds every piece (lowercase ASCII), ignoring ASCII case.
fn holds(text: &Arc<str>, pieces: &[&[u8]]) -> bool {
    let hay = text.as_bytes();
    pieces.iter().all(|piece| {
        let Some((&first, rest)) = piece.split_first() else {
            return true;
        };
        hay.len() >= piece.len()
            && (0..=hay.len() - piece.len()).any(|at| {
                hay[at].to_ascii_lowercase() == first
                    && hay[at + 1..at + piece.len()].eq_ignore_ascii_case(rest)
            })
    })
}
