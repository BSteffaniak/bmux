//! Rearranging the panes a layout already has: every operation keeps all of them.

use super::PaneLayoutNode;
use bmux_attach_layout_protocol::PaneSplitDirection;
use serde::{Deserialize, Serialize};
use switchy_uuid::Uuid;

/// The ratios a split may have. A layout is drawn with others moved into this range.
const RATIOS: std::ops::RangeInclusive<f32> = 0.1..=0.9;

/// A layout known by name, which any number of panes can be arranged in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NamedPaneLayout {
    /// All panes side by side, equally wide (tmux: `even-horizontal`).
    Columns,
    /// All panes one above the other, equally high (tmux: `even-vertical`).
    Rows,
    /// The first pane on the left half, the others in rows beside it (tmux: `main-vertical`).
    MainLeft,
    /// The first pane on the top half, the others in columns below it (tmux: `main-horizontal`).
    MainTop,
    /// Rows of equally many panes, the last row filled up by what is left (tmux: `tiled`).
    Grid,
}

impl NamedPaneLayout {
    /// Every named layout, in the order [`PaneLayoutNode::next_named_layout`] goes through them.
    pub const ALL: [Self; 5] = [
        Self::Columns,
        Self::Rows,
        Self::MainLeft,
        Self::MainTop,
        Self::Grid,
    ];

    /// `panes`, in their order, arranged in this layout; `None` without any pane.
    #[must_use]
    pub fn arrange(self, panes: &[Uuid]) -> Option<PaneLayoutNode> {
        let (main, others) = panes.split_first()?;
        let beside_main = |direction, others_direction| {
            let main = PaneLayoutNode::Leaf { pane_id: *main };
            Some(match even(others, others_direction) {
                Some(others) => split(direction, 0.5, main, others),
                None => main,
            })
        };
        match self {
            Self::Columns => even(panes, PaneSplitDirection::Vertical),
            Self::Rows => even(panes, PaneSplitDirection::Horizontal),
            Self::MainLeft => {
                beside_main(PaneSplitDirection::Vertical, PaneSplitDirection::Horizontal)
            }
            Self::MainTop => {
                beside_main(PaneSplitDirection::Horizontal, PaneSplitDirection::Vertical)
            }
            Self::Grid => {
                let columns = (1..=panes.len())
                    .find(|columns| columns * (columns + 1) >= panes.len())
                    .unwrap_or(1);
                let rows = panes
                    .chunks(columns)
                    .filter_map(|row| even(row, PaneSplitDirection::Vertical))
                    .map(|row| (1, row))
                    .collect();
                balanced(rows, PaneSplitDirection::Horizontal)
            }
        }
    }
}

impl PaneLayoutNode {
    /// Exchange the places of two panes. Returns `false`, changing nothing, unless both are here.
    pub fn swap_leaves(&mut self, one: Uuid, other: Uuid) -> bool {
        if !super::contains_pane(self, one) || !super::contains_pane(self, other) {
            return false;
        }
        self.for_each_leaf(&mut |pane_id| {
            if *pane_id == one {
                *pane_id = other;
            } else if *pane_id == other {
                *pane_id = one;
            }
        });
        true
    }

    /// Move every pane to the place after its own (`forward`) or before it; the pane at the end
    /// comes to the other end. The places keep their sizes.
    pub fn rotate_leaves(&mut self, forward: bool) {
        let mut panes = Vec::new();
        self.pane_order(&mut panes);
        if forward {
            panes.rotate_right(1);
        } else {
            panes.rotate_left(1);
        }
        let mut panes = panes.into_iter();
        self.for_each_leaf(&mut |pane_id| {
            if let Some(next) = panes.next() {
                *pane_id = next;
            }
        });
    }

    /// Give the panes beside each other the same width, and those above each other the same
    /// height, keeping their arrangement.
    pub fn equalize(&mut self) {
        let Self::Split {
            direction,
            ratio,
            first,
            second,
        } = self
        else {
            return;
        };
        first.equalize();
        second.equalize();
        let direction = *direction;
        let even = share(first.span(direction), second.span(direction));
        *ratio = clamped(even);
        if !RATIOS.contains(&even) {
            // One split cannot be this uneven, but a tree that halves the same row can always
            // divide it evenly.
            let mut row = Vec::new();
            self.clone().into_row(direction, &mut row);
            if let Some(row) = balanced(row, direction) {
                *self = row;
            }
        }
    }

    /// The named layout after the one these panes are arranged in, arranged; the first when they
    /// are in none. `forward` is the direction to go through them in. Layouts that are the same
    /// for this number of panes count once.
    #[must_use]
    pub fn next_named_layout(&self, forward: bool) -> Self {
        let mut panes = Vec::new();
        self.pane_order(&mut panes);
        let mut layouts: Vec<Self> = Vec::new();
        for layout in NamedPaneLayout::ALL {
            if let Some(arranged) = layout.arrange(&panes)
                && !layouts.contains(&arranged)
            {
                layouts.push(arranged);
            }
        }
        let count = layouts.len();
        let next = match layouts.iter().position(|layout| layout == self) {
            Some(current) if forward => (current + 1) % count,
            Some(current) => (current + count - 1) % count,
            None if forward => 0,
            None => count - 1,
        };
        layouts.swap_remove(next)
    }

    fn for_each_leaf(&mut self, change: &mut impl FnMut(&mut Uuid)) {
        match self {
            Self::Leaf { pane_id } => change(pane_id),
            Self::Split { first, second, .. } => {
                first.for_each_leaf(change);
                second.for_each_leaf(change);
            }
        }
    }

    /// How many panes are beside each other in `direction` where most are.
    fn span(&self, direction: PaneSplitDirection) -> u16 {
        match self {
            Self::Leaf { .. } => 1,
            Self::Split {
                direction: own,
                first,
                second,
                ..
            } => {
                let (first, second) = (first.span(direction), second.span(direction));
                if *own == direction {
                    first.saturating_add(second)
                } else {
                    first.max(second)
                }
            }
        }
    }

    /// Append what is beside each other in `direction`, each with its span.
    fn into_row(self, direction: PaneSplitDirection, row: &mut Vec<(u16, Self)>) {
        match self {
            Self::Split {
                direction: own,
                first,
                second,
                ..
            } if own == direction => {
                first.into_row(direction, row);
                second.into_row(direction, row);
            }
            node => row.push((node.span(direction), node)),
        }
    }
}

fn split(
    direction: PaneSplitDirection,
    ratio: f32,
    first: PaneLayoutNode,
    second: PaneLayoutNode,
) -> PaneLayoutNode {
    PaneLayoutNode::Split {
        direction,
        ratio,
        first: Box::new(first),
        second: Box::new(second),
    }
}

/// The part of the whole that `first` has beside `second`.
fn share(first: u16, second: u16) -> f32 {
    f32::from(first) / (f32::from(first) + f32::from(second))
}

const fn clamped(ratio: f32) -> f32 {
    ratio.clamp(*RATIOS.start(), *RATIOS.end())
}

fn even(panes: &[Uuid], direction: PaneSplitDirection) -> Option<PaneLayoutNode> {
    let row = panes
        .iter()
        .map(|pane_id| (1, PaneLayoutNode::Leaf { pane_id: *pane_id }))
        .collect();
    balanced(row, direction)
}

/// `row` divided by `direction`, each part as large as its weight. Halving the weight at every
/// split keeps the ratios within [`RATIOS`] and the rounding errors small.
fn balanced(
    mut row: Vec<(u16, PaneLayoutNode)>,
    direction: PaneSplitDirection,
) -> Option<PaneLayoutNode> {
    if row.len() < 2 {
        return row.pop().map(|(_, node)| node);
    }
    let weight = |part: &[(u16, PaneLayoutNode)]| {
        part.iter()
            .fold(0_u16, |sum, (weight, _)| sum.saturating_add(*weight))
    };
    let middle = (1..row.len())
        .min_by_key(|middle| weight(&row[..*middle]).abs_diff(weight(&row[*middle..])))?;
    let second = row.split_off(middle);
    let ratio = clamped(share(weight(&row), weight(&second)));
    Some(split(
        direction,
        ratio,
        balanced(row, direction)?,
        balanced(second, direction)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::super::{LayoutRect, split_layout_rect};
    use super::*;
    use proptest::prelude::*;
    use std::collections::{BTreeMap, BTreeSet};

    const SCREEN: LayoutRect = LayoutRect {
        x: 0,
        y: 0,
        w: 6_000,
        h: 6_000,
    };

    fn pane(index: usize) -> Uuid {
        Uuid::from_u128(u128::try_from(index).unwrap() + 1)
    }

    fn panes(count: usize) -> Vec<Uuid> {
        (0..count).map(pane).collect()
    }

    fn order(layout: &PaneLayoutNode) -> Vec<Uuid> {
        let mut order = Vec::new();
        layout.pane_order(&mut order);
        order
    }

    fn rects(layout: &PaneLayoutNode) -> BTreeMap<Uuid, LayoutRect> {
        fn collect(node: &PaneLayoutNode, rect: LayoutRect, out: &mut BTreeMap<Uuid, LayoutRect>) {
            match node {
                PaneLayoutNode::Leaf { pane_id } => {
                    out.insert(*pane_id, rect);
                }
                PaneLayoutNode::Split {
                    direction,
                    ratio,
                    first,
                    second,
                } => {
                    let vertical = matches!(direction, PaneSplitDirection::Vertical);
                    let (one, other) = split_layout_rect(rect, *ratio, vertical);
                    collect(first, one, out);
                    collect(second, other, out);
                }
            }
        }
        let mut out = BTreeMap::new();
        collect(layout, SCREEN, &mut out);
        out
    }

    fn assert_ratios(layout: &PaneLayoutNode) {
        if let PaneLayoutNode::Split {
            ratio,
            first,
            second,
            ..
        } = layout
        {
            assert!(RATIOS.contains(ratio), "{ratio}");
            assert_ratios(first);
            assert_ratios(second);
        }
    }

    /// A layout as splitting makes one: each step splits one of the panes there are.
    fn layouts() -> impl Strategy<Value = PaneLayoutNode> {
        let splits = (any::<prop::sample::Index>(), any::<bool>(), 0.1_f32..=0.9);
        prop::collection::vec(splits, 0..24).prop_map(|splits| {
            let mut layout = PaneLayoutNode::Leaf { pane_id: pane(0) };
            for (step, (target, vertical, ratio)) in splits.into_iter().enumerate() {
                let direction = if vertical {
                    PaneSplitDirection::Vertical
                } else {
                    PaneSplitDirection::Horizontal
                };
                let target = pane(target.index(step + 1));
                assert!(layout.replace_leaf_with_split(target, direction, ratio, pane(step + 1)));
            }
            layout
        })
    }

    proptest! {
        #[test]
        fn a_swap_exchanges_two_places_and_nothing_else(
            layout in layouts(),
            one in any::<prop::sample::Index>(),
            other in any::<prop::sample::Index>(),
        ) {
            let all = order(&layout);
            let (one, other) = (*one.get(&all), *other.get(&all));
            let mut swapped = layout.clone();
            prop_assert!(swapped.swap_leaves(one, other));
            let mut expected = rects(&layout);
            let (a, b) = (expected[&one], expected[&other]);
            expected.insert(one, b);
            expected.insert(other, a);
            prop_assert_eq!(rects(&swapped), expected);
            prop_assert!(swapped.swap_leaves(one, other));
            prop_assert_eq!(&swapped, &layout, "a second swap undoes it");
            prop_assert!(!swapped.swap_leaves(one, Uuid::from_u128(u128::MAX)));
            prop_assert_eq!(swapped, layout);
        }

        #[test]
        fn a_rotation_moves_every_pane_by_one_place(layout in layouts(), forward: bool) {
            let before = order(&layout);
            let mut rotated = layout.clone();
            rotated.rotate_leaves(forward);
            let after = order(&rotated);
            let count = before.len();
            for (place, pane) in before.iter().enumerate() {
                let next = if forward { place + 1 } else { place + count - 1 } % count;
                prop_assert_eq!(after[next], *pane);
                prop_assert_eq!(rects(&rotated)[pane], rects(&layout)[&before[next]]);
            }
            rotated.rotate_leaves(!forward);
            prop_assert_eq!(&rotated, &layout, "the other way undoes it");
            for _ in 0..count {
                rotated.rotate_leaves(forward);
            }
            prop_assert_eq!(rotated, layout, "once around");
        }

        #[test]
        fn equal_layouts_keep_the_panes_and_stay_equal(layout in layouts()) {
            let mut equal = layout.clone();
            equal.equalize();
            prop_assert_eq!(order(&equal), order(&layout));
            assert_ratios(&equal);
            let mut again = equal.clone();
            again.equalize();
            prop_assert_eq!(rects(&again), rects(&equal));
        }

        #[test]
        fn panes_in_one_row_become_equally_wide(
            splits in prop::collection::vec((any::<prop::sample::Index>(), 0.1_f32..=0.9), 1..24),
        ) {
            let mut layout = PaneLayoutNode::Leaf { pane_id: pane(0) };
            for (step, (target, ratio)) in splits.iter().enumerate() {
                let target = pane(target.index(step + 1));
                layout.replace_leaf_with_split(target, PaneSplitDirection::Vertical, *ratio, pane(step + 1));
            }
            layout.equalize();
            assert_even(rects(&layout).values().map(|rect| rect.w));
        }

        #[test]
        fn named_layouts_keep_the_order_and_go_around(layout in layouts()) {
            let all = order(&layout);
            for named in NamedPaneLayout::ALL {
                let arranged = named.arrange(&all).unwrap();
                prop_assert_eq!(order(&arranged), all.clone());
                assert_ratios(&arranged);
                // The next one back is the one before.
                let next = arranged.next_named_layout(true);
                prop_assert_eq!(next.next_named_layout(false), arranged);
            }
            let mut seen = Vec::new();
            let mut current = layout.next_named_layout(true);
            while !seen.contains(&current) {
                seen.push(current.clone());
                current = current.next_named_layout(true);
            }
            prop_assert_eq!(&current, &seen[0], "the last leads to the first");
            for named in NamedPaneLayout::ALL {
                prop_assert!(seen.contains(&named.arrange(&all).unwrap()));
            }
        }
    }

    /// Rounding to whole cells may leave a few cells of difference.
    fn assert_even(sizes: impl Iterator<Item = u16>) {
        let sizes: Vec<_> = sizes.collect();
        let (least, most) = (sizes.iter().min().unwrap(), sizes.iter().max().unwrap());
        assert!(most - least <= 4, "{sizes:?}");
    }

    #[test]
    fn columns_and_rows_are_even_for_many_panes() {
        for count in 1..40 {
            let columns = rects(&NamedPaneLayout::Columns.arrange(&panes(count)).unwrap());
            assert_even(columns.values().map(|rect| rect.w));
            assert!(columns.values().all(|rect| rect.h == SCREEN.h));
            let rows = rects(&NamedPaneLayout::Rows.arrange(&panes(count)).unwrap());
            assert_even(rows.values().map(|rect| rect.h));
            assert!(rows.values().all(|rect| rect.w == SCREEN.w));
        }
    }

    #[test]
    fn a_main_pane_has_half_and_the_others_share_the_rest() {
        let rect = |x, y, w, h| LayoutRect { x, y, w, h };
        let left = rects(&NamedPaneLayout::MainLeft.arrange(&panes(3)).unwrap());
        assert_eq!(left[&pane(0)], rect(0, 0, 3_000, 6_000));
        assert_eq!(left[&pane(1)], rect(3_000, 0, 3_000, 3_000));
        assert_eq!(left[&pane(2)], rect(3_000, 3_000, 3_000, 3_000));
        let top = rects(&NamedPaneLayout::MainTop.arrange(&panes(3)).unwrap());
        assert_eq!(top[&pane(0)], rect(0, 0, 6_000, 3_000));
        assert_eq!(top[&pane(1)], rect(0, 3_000, 3_000, 3_000));
        assert_eq!(top[&pane(2)], rect(3_000, 3_000, 3_000, 3_000));
    }

    #[test]
    fn a_grid_has_as_many_rows_as_tmux_gives_it() {
        // (panes, rows, columns of a full row)
        for (count, rows, columns) in [
            (1, 1, 1),
            (2, 2, 1),
            (3, 2, 2),
            (4, 2, 2),
            (5, 3, 2),
            (6, 3, 2),
            (7, 3, 3),
            (9, 3, 3),
            (10, 4, 3),
            (12, 4, 3),
        ] {
            let grid = rects(&NamedPaneLayout::Grid.arrange(&panes(count)).unwrap());
            let tops: BTreeSet<_> = grid.values().map(|rect| rect.y).collect();
            assert_eq!(tops.len(), rows, "{count} panes");
            let first_row = grid.values().filter(|rect| rect.y == 0).count();
            assert_eq!(first_row, columns, "{count} panes");
        }
    }

    #[test]
    fn no_pane_has_no_layout() {
        for layout in NamedPaneLayout::ALL {
            assert_eq!(layout.arrange(&[]), None);
        }
    }
}
