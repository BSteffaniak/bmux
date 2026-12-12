//! Keeping a view steady across a new layout: the selection's lineage as item roles, and an
//! anchor that keeps one item at the same screen point when every item moves.

use std::collections::{BTreeMap, BTreeSet};

use super::camera::PlaneState;
use super::geometry::ItemId;
use super::index::PlaneIndex;
use super::items::ItemRole;

/// What is upstream and downstream of an item (the selection), following links.
///
/// Build it once per selection and layout ([`Lineage::from_links`], or an arranged plane's
/// [`lineage`](super::ArrangedPlane::lineage)) and read each item's [`ItemRole`] from it while
/// drawing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lineage {
    /// The item it is the lineage of.
    pub of: Option<ItemId>,
    /// Items reachable against the links from it (excluding it).
    pub upstream: BTreeSet<ItemId>,
    /// Items reachable along the links from it (excluding it).
    pub downstream: BTreeSet<ItemId>,
}

impl Lineage {
    /// The lineage of `of` over `links` (`(upstream, downstream)` pairs); empty for `None`.
    #[must_use]
    pub fn from_links(
        of: Option<ItemId>,
        links: impl IntoIterator<Item = (ItemId, ItemId)>,
    ) -> Self {
        let Some(of) = of else {
            return Self::default();
        };
        let mut parents: BTreeMap<ItemId, Vec<ItemId>> = BTreeMap::new();
        let mut children: BTreeMap<ItemId, Vec<ItemId>> = BTreeMap::new();
        for (from, to) in links {
            children.entry(from).or_default().push(to);
            parents.entry(to).or_default().push(from);
        }
        let reach = |next: &BTreeMap<ItemId, Vec<ItemId>>| {
            let mut seen = BTreeSet::new();
            let mut stack = vec![of];
            while let Some(v) = stack.pop() {
                for w in next.get(&v).into_iter().flatten() {
                    if *w != of && seen.insert(*w) {
                        stack.push(*w);
                    }
                }
            }
            seen
        };
        Self {
            of: Some(of),
            upstream: reach(&parents),
            downstream: reach(&children),
        }
    }

    /// `id`'s role: [`ItemRole::Selected`] for the item itself, [`ItemRole::Upstream`] or
    /// [`ItemRole::Downstream`] in its lineage (upstream wins for an item in a cycle with it),
    /// else [`ItemRole::Other`].
    #[must_use]
    pub fn role(&self, id: ItemId) -> ItemRole {
        if self.of == Some(id) {
            ItemRole::Selected
        } else if self.upstream.contains(&id) {
            ItemRole::Upstream
        } else if self.downstream.contains(&id) {
            ItemRole::Downstream
        } else {
            ItemRole::Other
        }
    }

    /// Whether `id` is the item or in its lineage (for fading everything else).
    #[must_use]
    pub fn contains(&self, id: ItemId) -> bool {
        self.of == Some(id) || self.upstream.contains(&id) || self.downstream.contains(&id)
    }

    /// The item and its whole lineage (for framing them).
    pub fn items(&self) -> impl Iterator<Item = ItemId> + '_ {
        self.of
            .into_iter()
            .chain(self.upstream.iter().copied())
            .chain(self.downstream.iter().copied())
    }
}

/// An item and the screen point its center was drawn at: put the item back there after a
/// relayout with [`PlaneState::restore_anchor`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaneAnchor {
    /// The item (by its stable id, so it is found again in the new layout).
    pub item: ItemId,
    /// Where its center was drawn, in screen cells.
    pub screen: (f64, f64),
}

impl PlaneState {
    /// Where `item`'s center is drawn (with the drawn camera) in `index`, to keep it there
    /// across a relayout; `None` when `index` does not hold it.
    #[must_use]
    pub fn anchor(&self, index: &PlaneIndex, item: ItemId) -> Option<PlaneAnchor> {
        let (x, y) = index.rect(item)?.center();
        Some(PlaneAnchor {
            item,
            screen: self.to_screen(x, y),
        })
    }

    /// Move the camera (at its zoom, without animating) so `anchor`'s item, as placed in
    /// `index`, is drawn where it was; returns whether `index` holds it (nothing moves when it
    /// does not, so the caller can frame the new layout instead).
    pub fn restore_anchor(&mut self, index: &PlaneIndex, anchor: PlaneAnchor) -> bool {
        let Some(rect) = index.rect(anchor.item) else {
            return false;
        };
        self.place(rect.center(), anchor.screen);
        true
    }
}

#[cfg(test)]
mod tests {
    use bmux_tui::geometry::Rect;

    use super::Lineage;
    use crate::plane::{ItemId, ItemRole, PlaneCamera, PlaneIndex, PlaneState, WorldRect};

    #[test]
    fn lineage_follows_links_both_ways() {
        let links = [(1, 2), (2, 3), (4, 2), (3, 5), (6, 7)].map(|(a, b)| (ItemId(a), ItemId(b)));
        let lineage = Lineage::from_links(Some(ItemId(2)), links);
        assert_eq!(lineage.upstream, [ItemId(1), ItemId(4)].into());
        assert_eq!(lineage.downstream, [ItemId(3), ItemId(5)].into());
        assert_eq!(lineage.role(ItemId(2)), ItemRole::Selected);
        assert_eq!(lineage.role(ItemId(4)), ItemRole::Upstream);
        assert_eq!(lineage.role(ItemId(5)), ItemRole::Downstream);
        assert_eq!(lineage.role(ItemId(6)), ItemRole::Other);
        assert!(lineage.contains(ItemId(1)) && !lineage.contains(ItemId(7)));
        assert_eq!(lineage.items().count(), 5);
        assert_eq!(Lineage::from_links(None, links), Lineage::default());
        // A cycle through the item: upstream wins.
        let cycle = Lineage::from_links(
            Some(ItemId(1)),
            [(ItemId(1), ItemId(2)), (ItemId(2), ItemId(1))],
        );
        assert_eq!(cycle.role(ItemId(2)), ItemRole::Upstream);
        assert!(!cycle.upstream.contains(&ItemId(1)));
    }

    #[test]
    fn anchors_keep_an_item_on_screen_across_a_relayout() {
        let mut state = PlaneState::default();
        state.set_viewport(Rect::new(0, 0, 80, 24));
        state.set_camera(PlaneCamera::new(10.0, 5.0, 1.5));
        let before = PlaneIndex::from_items([(ItemId(1), WorldRect::new(20.0, 4.0, 10.0, 2.0))]);
        let anchor = state.anchor(&before, ItemId(1)).unwrap();
        let after = PlaneIndex::from_items([(ItemId(1), WorldRect::new(-50.0, 90.0, 10.0, 2.0))]);
        assert!(state.restore_anchor(&after, anchor));
        let (x, y) = state.to_screen(-45.0, 91.0);
        assert!((x - anchor.screen.0).abs() < 1e-9 && (y - anchor.screen.1).abs() < 1e-9);
        assert!((state.camera().zoom - 1.5).abs() < 1e-12);
        let gone = PlaneIndex::from_items([(ItemId(2), WorldRect::new(0.0, 0.0, 1.0, 1.0))]);
        let camera = state.camera();
        assert!(!state.restore_anchor(&gone, anchor));
        assert_eq!(state.camera(), camera);
    }
}
