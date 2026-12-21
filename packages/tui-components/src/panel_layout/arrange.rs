//! Placing a panel tree in an area.

use std::collections::BTreeSet;

use bmux_tui::geometry::Rect;

use super::PanelLayout;
use super::spec::PanelMode;
use super::tree::{self, Member, Node, Path, SHARE_SCALE, Size};
use crate::panel_chrome::PanelShape;
use crate::panel_group::{PanelDividerMode, PanelGroupAxis};

/// A panel tree placed in an area: where every shown panel, group and divider is.
///
/// Arrangements are pure results of the layout and the area ([`PanelLayout::arrange`]), so
/// painting, hit testing and keyboard commands all agree with one another. Tree paths refer to
/// the tree as arranged: the layout's own tree with the relocation rules that apply
/// ([`PanelLayout::relocate_below`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arrangement<K> {
    /// The area arranged.
    pub area: Rect,
    /// Shown panels (the shown tab of each stack), in tree order.
    pub panels: Vec<PlacedPanel<K>>,
    /// Groups with at least one shown member, outermost first.
    pub groups: Vec<PlacedGroup>,
    /// Dividers between neighbouring shown members of a group.
    pub dividers: Vec<PlacedDivider>,
    /// Open panels the width rules pushed out, in tree order.
    pub pushed_out: Vec<K>,
    /// The pushed-out panels the application shows over the layout
    /// ([`super::Fallback::Overlay`]).
    pub overlays: Vec<K>,
    /// The panel laid out alone over the whole area, if one is maximized.
    pub maximized: Option<K>,
    /// Whether only one panel is shown because the area is narrow or short
    /// ([`super::PanelLayoutOptions::focus_only_below`]).
    pub focus_only: bool,
    /// Whether that one panel is drawn without pane chrome
    /// ([`super::PanelLayoutOptions::bare_when_alone`]).
    pub bare: bool,
    /// Panels shown where their relocation rules put them, in key order.
    pub relocated: Vec<K>,
}

/// A shown panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedPanel<K> {
    /// The panel (for a stack, its shown tab).
    pub key: K,
    /// Where it is.
    pub rect: Rect,
    /// How it is shown.
    pub shape: PanelShape,
    /// For a stack, its shown tabs in order (including `key`); empty otherwise.
    pub tabs: Vec<K>,
    /// The tree path of its panel or stack node.
    pub path: Path,
    /// The axis of the group it is in, if any.
    pub axis: Option<PanelGroupAxis>,
}

impl<K> PlacedPanel<K> {
    /// Whether the panel is a stack with tabs.
    #[must_use]
    pub const fn is_stack(&self) -> bool {
        !self.tabs.is_empty()
    }
}

/// A group with shown members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedGroup {
    /// The tree path of the group.
    pub path: Path,
    /// Where it is.
    pub rect: Rect,
    /// The axis its members are laid out along here.
    pub axis: PanelGroupAxis,
    /// Whether it is stacked because it is narrow ([`Member::stack_below`]).
    pub stacked: bool,
    /// Cells shared by its members along the axis (dividers excluded).
    pub available: u16,
    /// Its shown members, in order.
    pub members: Vec<PlacedMember>,
}

/// A shown member of a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlacedMember {
    /// Index among the group's members (shown or not).
    pub index: usize,
    /// Cells along the group's axis.
    pub length: u16,
    /// Whether it is collapsed (minimized).
    pub collapsed: bool,
    /// Fewest cells it takes along the axis.
    pub min: u16,
    /// Most cells it takes along the axis, if limited.
    pub max: Option<u16>,
}

/// A divider between two shown members of a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlacedDivider {
    /// The group, an index into [`Arrangement::groups`].
    pub group: usize,
    /// The member before it, an index into that group's [`PlacedGroup::members`] (the member
    /// after it is the next one).
    pub before: usize,
    /// Its handle.
    pub rect: Rect,
    /// The group's axis.
    pub axis: PanelGroupAxis,
    /// Whether dragging it resizes (neither neighbour is collapsed).
    pub resizable: bool,
}

impl<K: PartialEq> Arrangement<K> {
    /// The shown panel `key`, or the stack showing it as a tab.
    #[must_use]
    pub fn panel(&self, key: &K) -> Option<&PlacedPanel<K>> {
        self.panels
            .iter()
            .find(|panel| panel.key == *key)
            .or_else(|| self.panels.iter().find(|panel| panel.tabs.contains(key)))
    }

    /// Whether `key` is shown (as a panel, or as the shown tab of a stack).
    #[must_use]
    pub fn shows(&self, key: &K) -> bool {
        self.panels.iter().any(|panel| panel.key == *key)
    }
}

impl<K> Arrangement<K> {
    const fn empty(area: Rect) -> Self {
        Self {
            area,
            panels: Vec::new(),
            groups: Vec::new(),
            dividers: Vec::new(),
            pushed_out: Vec::new(),
            overlays: Vec::new(),
            maximized: None,
            focus_only: false,
            bare: false,
            relocated: Vec::new(),
        }
    }
}

/// Arrange `layout` in `area`.
// One pass per rule, in the order they apply; splitting it would scatter that order.
#[allow(clippy::too_many_lines)]
pub(super) fn arrange<K: Ord + Clone>(layout: &PanelLayout<K>, area: Rect) -> Arrangement<K> {
    let mut arrangement = Arrangement::empty(area);
    let effective = layout.effective_tree(area.width);
    if let Some((_, relocated)) = &effective {
        arrangement.relocated = relocated.iter().cloned().collect();
    }
    let root = effective.as_ref().map_or(&layout.root, |(tree, _)| tree);
    let mut order = Vec::new();
    tree::keys(root, &mut order);
    let mut shown: BTreeSet<K> = order
        .iter()
        .filter(|key| layout.is_open(key))
        .cloned()
        .collect();
    let mut pushed = BTreeSet::new();
    for key in &order {
        let spec = layout.spec(key);
        if shown.contains(key)
            && (spec.hide_below.is_some_and(|width| area.width < width)
                || spec
                    .hide_below_height
                    .is_some_and(|height| area.height < height)
                || (spec.auto_hide_below.is_some_and(|width| area.width < width)
                    && !layout.kept_shown.contains(key)))
        {
            shown.remove(key);
            pushed.insert(key.clone());
        }
    }
    let focus = layout.focus.clone().filter(|key| shown.contains(key));
    let mut minimized: BTreeSet<K> = order
        .iter()
        .filter(|key| layout.is_minimized(key))
        .cloned()
        .collect();
    if let (PanelMode::Accordion { hide }, Some(focus)) = (layout.mode, &focus)
        && let Some(location) = tree::locate(root, focus)
        && let Some((own, parent)) = location.path.split_last()
        && let Some(Node::Group(group)) = tree::node_at(root, parent)
    {
        minimized.remove(focus);
        for (index, member) in group.members.iter().enumerate() {
            if index == *own {
                continue;
            }
            let mut keys = Vec::new();
            tree::keys(&member.node, &mut keys);
            for key in keys {
                if hide {
                    shown.remove(&key);
                } else if layout.spec(&key).minimizable {
                    minimized.insert(key);
                }
            }
        }
    }
    let arranger = Arranger {
        layout,
        minimized,
        focus: focus.clone(),
    };
    let alone = layout
        .options
        .focus_only_below
        .is_some_and(|width| area.width < width)
        || layout
            .options
            .focus_only_below_height
            .is_some_and(|height| area.height < height);
    let single = (layout.mode == PanelMode::Zoom)
        .then(|| focus.clone())
        .flatten()
        .or_else(|| layout.maximized.clone().filter(|key| shown.contains(key)))
        .map(|key| (key, PanelShape::Maximized))
        .or_else(|| {
            alone
                .then(|| {
                    order
                        .iter()
                        .find(|key| shown.contains(*key) && layout.spec(key).primary)
                        .cloned()
                        .or_else(|| focus.clone())
                        .or_else(|| order.iter().find(|key| shown.contains(*key)).cloned())
                })
                .flatten()
                .map(|key| {
                    arrangement.focus_only = true;
                    arrangement.bare = layout.options.bare_when_alone;
                    (key, PanelShape::Normal)
                })
        });
    if single.is_none() {
        // Hide panels with a priority, lowest first, until the rest fit.
        loop {
            let (width, height) = arranger.min_size(root, &shown, area.width);
            if width <= area.width && height <= area.height {
                break;
            }
            let Some(victim) = order
                .iter()
                .enumerate()
                .filter(|(_, key)| shown.contains(*key))
                .filter_map(|(at, key)| layout.spec(key).priority.map(|priority| (priority, at)))
                .min_by_key(|(priority, at)| (*priority, std::cmp::Reverse(*at)))
                .map(|(_, at)| order[at].clone())
            else {
                break;
            };
            shown.remove(&victim);
            pushed.insert(victim);
        }
    }
    for key in &order {
        if pushed.contains(key) {
            arrangement.pushed_out.push(key.clone());
            if layout.spec(key).fallback == super::Fallback::Overlay {
                arrangement.overlays.push(key.clone());
            }
        }
    }
    if let Some((key, shape)) = single {
        place_alone(root, &shown, key, shape, &mut arrangement);
        return arrangement;
    }
    let mut path = Vec::new();
    arranger.place(root, &mut path, area, None, None, &shown, &mut arrangement);
    arrangement
}

/// Place `key` alone over the whole area, shown as `shape` (with its stack's tabs).
fn place_alone<K: Ord + Clone>(
    root: &Node<K>,
    shown: &BTreeSet<K>,
    key: K,
    shape: PanelShape,
    arrangement: &mut Arrangement<K>,
) {
    let location = tree::locate(root, &key);
    let (path, tabs) = match &location {
        Some(location) if location.tab.is_some() => {
            let tabs = match tree::node_at(root, &location.path) {
                Some(Node::Stack(stack)) => stack
                    .tabs
                    .iter()
                    .filter(|tab| shown.contains(*tab))
                    .cloned()
                    .collect(),
                _ => Vec::new(),
            };
            (location.path.clone(), tabs)
        }
        Some(location) => (location.path.clone(), Vec::new()),
        None => (Vec::new(), Vec::new()),
    };
    if shape == PanelShape::Maximized {
        arrangement.maximized = Some(key.clone());
    }
    arrangement.panels.push(PlacedPanel {
        key,
        rect: arrangement.area,
        shape,
        tabs,
        path,
        axis: None,
    });
}

struct Arranger<'a, K> {
    layout: &'a PanelLayout<K>,
    /// Panels collapsed now: the minimized ones, with the mode's changes.
    minimized: BTreeSet<K>,
    /// The focused panel, while it is shown.
    focus: Option<K>,
}

/// One member's sizing inputs.
#[derive(Debug, Clone, Copy)]
struct Alloc {
    size: Size,
    min: u16,
    max: Option<u16>,
    collapsed: Option<u16>,
    fill: bool,
}

impl<K: Ord + Clone> Arranger<'_, K> {
    fn visible(node: &Node<K>, shown: &BTreeSet<K>) -> bool {
        match node {
            Node::Panel(key) => shown.contains(key),
            Node::Stack(stack) => stack.tabs.iter().any(|key| shown.contains(key)),
            Node::Group(group) => group
                .members
                .iter()
                .any(|member| Self::visible(&member.node, shown)),
        }
    }

    /// The shown tab of a stack.
    fn shown_tab<'b>(stack: &'b super::tree::Stack<K>, shown: &BTreeSet<K>) -> Option<&'b K> {
        stack
            .tabs
            .get(stack.active)
            .filter(|key| shown.contains(*key))
            .or_else(|| stack.tabs.iter().find(|key| shown.contains(*key)))
    }

    /// Whether `node` collapses by its own rules: a minimized panel, a stack showing a
    /// minimized tab, a group whose shown members all collapse.
    fn collapses(&self, node: &Node<K>, shown: &BTreeSet<K>) -> bool {
        match node {
            Node::Panel(key) => self.minimized.contains(key),
            Node::Stack(stack) => {
                Self::shown_tab(stack, shown).is_some_and(|key| self.minimized.contains(key))
            }
            Node::Group(group) => {
                let flags = self.member_collapses(group, shown);
                !flags.is_empty() && flags.iter().all(|(_, collapses)| *collapses)
            }
        }
    }

    /// Shown members of `group` with whether each collapses, a kept member expanded.
    fn member_collapses(
        &self,
        group: &super::tree::Group<K>,
        shown: &BTreeSet<K>,
    ) -> Vec<(usize, bool)> {
        let mut flags: Vec<(usize, bool)> = group
            .members
            .iter()
            .enumerate()
            .filter(|(_, member)| Self::visible(&member.node, shown))
            .map(|(index, member)| (index, self.collapses(&member.node, shown)))
            .collect();
        if group.keep_one_expanded && flags.iter().all(|(_, collapses)| *collapses) {
            let kept = flags
                .iter()
                .position(|(index, _)| group.members[*index].fill)
                .unwrap_or(0);
            if let Some(flag) = flags.get_mut(kept) {
                flag.1 = false;
            }
        }
        flags
    }

    /// The axis `group` lays out along at `width` columns, and whether it is stacked.
    fn axis(group: &super::tree::Group<K>, width: u16) -> (PanelGroupAxis, bool) {
        if group.axis == PanelGroupAxis::Horizontal
            && group.stack_below.is_some_and(|below| width < below)
        {
            (PanelGroupAxis::Vertical, true)
        } else {
            (group.axis, false)
        }
    }

    fn collapsed_cells(&self, axis: PanelGroupAxis) -> u16 {
        match axis {
            PanelGroupAxis::Horizontal => self.layout.options.strip_width.max(1),
            PanelGroupAxis::Vertical => 1,
        }
    }

    fn gap(&self) -> u16 {
        u16::from(matches!(
            self.layout.options.divider_mode,
            PanelDividerMode::Gap
        ))
    }

    /// Fewest `(columns, rows)` `node` takes with `shown` panels, at about `width` columns.
    fn min_size(&self, node: &Node<K>, shown: &BTreeSet<K>, width: u16) -> (u16, u16) {
        match node {
            Node::Panel(key) => {
                let spec = self.layout.spec(key);
                (spec.min_width, spec.min_height)
            }
            Node::Stack(stack) => stack
                .tabs
                .iter()
                .filter(|key| shown.contains(*key))
                .map(|key| {
                    let spec = self.layout.spec(key);
                    (spec.min_width, spec.min_height)
                })
                .fold((0, 0), |(w, h), (a, b)| (w.max(a), h.max(b))),
            Node::Group(group) => {
                let (axis, _) = Self::axis(group, width);
                let flags = self.member_collapses(group, shown);
                let mut along: u16 = 0;
                let mut across: u16 = 0;
                for (count, (index, collapses)) in flags.iter().enumerate() {
                    let member = &group.members[*index];
                    let (w, h) = if *collapses {
                        match axis {
                            PanelGroupAxis::Horizontal => (self.collapsed_cells(axis), 1),
                            PanelGroupAxis::Vertical => (1, 1),
                        }
                    } else {
                        self.min_size(&member.node, shown, width)
                    };
                    let (own_along, own_across) = match axis {
                        PanelGroupAxis::Horizontal => (w, h),
                        PanelGroupAxis::Vertical => (h, w),
                    };
                    along = along.saturating_add(own_along);
                    if count > 0 {
                        along = along.saturating_add(self.gap());
                    }
                    across = across.max(own_across);
                }
                match axis {
                    PanelGroupAxis::Horizontal => (along, across),
                    PanelGroupAxis::Vertical => (across, along),
                }
            }
        }
    }

    /// Most cells `node` takes along `axis`, if limited.
    fn max_along(&self, node: &Node<K>, axis: PanelGroupAxis, shown: &BTreeSet<K>) -> Option<u16> {
        let of = |key: &K| {
            let spec = self.layout.spec(key);
            match axis {
                PanelGroupAxis::Horizontal => spec.max_width,
                PanelGroupAxis::Vertical => spec.max_height,
            }
        };
        match node {
            Node::Panel(key) => of(key),
            Node::Stack(stack) => Self::shown_tab(stack, shown).and_then(of),
            Node::Group(_) => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn place(
        &self,
        node: &Node<K>,
        path: &mut Path,
        rect: Rect,
        parent_axis: Option<PanelGroupAxis>,
        forced: Option<PanelShape>,
        shown: &BTreeSet<K>,
        out: &mut Arrangement<K>,
    ) {
        match node {
            Node::Panel(key) => {
                if shown.contains(key) {
                    out.panels.push(PlacedPanel {
                        key: key.clone(),
                        rect,
                        shape: forced.unwrap_or(PanelShape::Normal),
                        tabs: Vec::new(),
                        path: path.clone(),
                        axis: parent_axis,
                    });
                }
            }
            Node::Stack(stack) => {
                if let Some(active) = Self::shown_tab(stack, shown) {
                    out.panels.push(PlacedPanel {
                        key: active.clone(),
                        rect,
                        shape: forced.unwrap_or(PanelShape::Normal),
                        tabs: stack
                            .tabs
                            .iter()
                            .filter(|key| shown.contains(*key))
                            .cloned()
                            .collect(),
                        path: path.clone(),
                        axis: parent_axis,
                    });
                }
            }
            Node::Group(group) => self.place_group(group, path, rect, forced, shown, out),
        }
    }

    /// Sizing inputs of a group's shown members (`flags`: index and whether it collapses).
    #[allow(clippy::too_many_arguments)]
    fn allocs(
        &self,
        group: &super::tree::Group<K>,
        flags: &[(usize, bool)],
        axis: PanelGroupAxis,
        stacked: bool,
        width: u16,
        forced: Option<PanelShape>,
        shown: &BTreeSet<K>,
    ) -> Vec<Alloc> {
        let collapsed_cells = self.collapsed_cells(axis);
        flags
            .iter()
            .map(|(index, collapses)| {
                let member: &Member<K> = &group.members[*index];
                let grown = group
                    .grow_focused
                    .filter(|_| !group.user_sized)
                    .filter(|_| {
                        self.focus.as_ref().is_some_and(|focus| {
                            tree::locate_in(&member.node, focus, &mut Vec::new())
                        })
                    });
                let size = match grown {
                    Some(weight) => Size::Weight(weight),
                    None if stacked => member.stacked.unwrap_or(Size::Weight(1)),
                    None => member.size,
                };
                let (min_w, min_h) = self.min_size(&member.node, shown, width);
                let min = match axis {
                    PanelGroupAxis::Horizontal => min_w,
                    PanelGroupAxis::Vertical => min_h,
                };
                Alloc {
                    size,
                    min: if forced.is_some() { 0 } else { min },
                    max: self.max_along(&member.node, axis, shown),
                    collapsed: (forced.is_none() && *collapses).then_some(collapsed_cells),
                    fill: member.fill,
                }
            })
            .collect()
    }

    fn place_group(
        &self,
        group: &super::tree::Group<K>,
        path: &mut Path,
        rect: Rect,
        forced: Option<PanelShape>,
        shown: &BTreeSet<K>,
        out: &mut Arrangement<K>,
    ) {
        let (axis, stacked) = Self::axis(group, rect.width);
        let flags = self.member_collapses(group, shown);
        if flags.is_empty() {
            return;
        }
        let gap = self.gap();
        let gaps = gap.saturating_mul(u16::try_from(flags.len() - 1).unwrap_or(u16::MAX));
        let primary = match axis {
            PanelGroupAxis::Horizontal => rect.width,
            PanelGroupAxis::Vertical => rect.height,
        };
        let available = primary.saturating_sub(gaps);
        let allocs = self.allocs(group, &flags, axis, stacked, rect.width, forced, shown);
        let lengths = allocate(available, &allocs);
        let group_index = out.groups.len();
        out.groups.push(PlacedGroup {
            path: path.clone(),
            rect,
            axis,
            stacked,
            available,
            members: flags
                .iter()
                .zip(&lengths)
                .zip(&allocs)
                .map(|(((index, _), length), alloc)| PlacedMember {
                    index: *index,
                    length: *length,
                    collapsed: alloc.collapsed.is_some(),
                    min: alloc.min,
                    max: alloc.max,
                })
                .collect(),
        });
        let (start, end) = match axis {
            PanelGroupAxis::Horizontal => (rect.x, rect.right()),
            PanelGroupAxis::Vertical => (rect.y, rect.bottom()),
        };
        let mut cursor = start;
        for (slot, ((index, _), length)) in flags.iter().zip(&lengths).enumerate() {
            let member = &group.members[*index];
            let member_rect = match axis {
                PanelGroupAxis::Horizontal => Rect::new(cursor, rect.y, *length, rect.height),
                PanelGroupAxis::Vertical => Rect::new(rect.x, cursor, rect.width, *length),
            };
            let shape = forced.or_else(|| {
                allocs[slot]
                    .collapsed
                    .map(|_| PanelShape::minimized_along(axis))
            });
            path.push(*index);
            match &member.node {
                // A collapsed group shows all its panels collapsed the parent's way.
                Node::Group(_) => self.place(
                    &member.node,
                    path,
                    member_rect,
                    Some(axis),
                    shape,
                    shown,
                    out,
                ),
                node => self.place(node, path, member_rect, Some(axis), shape, shown, out),
            }
            path.pop();
            cursor = cursor.saturating_add(*length);
            if slot + 1 < flags.len() {
                let resizable = forced.is_none()
                    && allocs[slot].collapsed.is_none()
                    && allocs[slot + 1].collapsed.is_none();
                out.dividers.push(PlacedDivider {
                    group: group_index,
                    before: slot,
                    rect: self.divider_rect(axis, cursor, start, end, rect),
                    axis,
                    resizable,
                });
                cursor = cursor.saturating_add(gap);
            }
        }
    }

    /// The handle of a divider whose earlier member ends at `boundary` (exclusive), within
    /// `[start, end)` along the axis.
    fn divider_rect(
        &self,
        axis: PanelGroupAxis,
        boundary: u16,
        start: u16,
        end: u16,
        rect: Rect,
    ) -> Rect {
        let mode = match (self.layout.options.divider_mode, axis) {
            (PanelDividerMode::Overlay { .. }, PanelGroupAxis::Horizontal) => self
                .layout
                .options
                .side_by_side_overlay
                .map_or(self.layout.options.divider_mode, |(before, after)| {
                    PanelDividerMode::Overlay { before, after }
                }),
            (mode, _) => mode,
        };
        let (offset, length) = match mode {
            PanelDividerMode::Gap => (boundary, 1),
            PanelDividerMode::Overlay { before, after } => {
                let first = boundary.saturating_sub(before).max(start);
                let last = boundary
                    .saturating_add(after)
                    .min(end)
                    .max(first.saturating_add(1));
                (first, last - first)
            }
        };
        let length = length
            .min(end.saturating_sub(offset))
            .max(u16::from(end > offset));
        match axis {
            PanelGroupAxis::Horizontal => Rect::new(offset, rect.y, length, rect.height),
            PanelGroupAxis::Vertical => Rect::new(rect.x, offset, rect.width, length),
        }
    }
}

/// Cells of each member along an axis with `available` cells: collapsed members take their
/// collapsed size, cells and shares their own (within limits), weights split the rest. Too
/// little room shrinks members from the last, weights first, down to their minimums and then
/// below; room left over goes to the fill member, else the last expanded weighted member,
/// else the last expanded member.
// One pass per sizing rule, in order; splitting it would scatter the order they apply in.
#[allow(clippy::too_many_lines)]
fn allocate(available: u16, allocs: &[Alloc]) -> Vec<u16> {
    let clamp = |alloc: &Alloc, cells: u32| -> u16 {
        let cells = u16::try_from(cells).unwrap_or(u16::MAX);
        let upper = alloc.max.unwrap_or(u16::MAX).max(alloc.min);
        cells.clamp(alloc.min, upper)
    };
    let mut lengths = vec![0u16; allocs.len()];
    let mut settled = vec![false; allocs.len()];
    for (index, alloc) in allocs.iter().enumerate() {
        if let Some(cells) = alloc.collapsed {
            lengths[index] = cells;
            settled[index] = true;
            continue;
        }
        match alloc.size {
            Size::Cells(cells) => {
                lengths[index] = clamp(alloc, u32::from(cells));
                settled[index] = true;
            }
            Size::Share(parts) => {
                let cells = u32::from(available) * u32::from(parts) / u32::from(SHARE_SCALE);
                lengths[index] = clamp(alloc, cells);
                settled[index] = true;
            }
            Size::Weight(_) => {}
        }
    }
    // Split what is left among weights; members a limit holds are settled and the rest split
    // again, until none is held.
    loop {
        let used: u32 = lengths
            .iter()
            .zip(&settled)
            .filter(|(_, settled)| **settled)
            .map(|(length, _)| u32::from(*length))
            .sum();
        let remaining = u32::from(available).saturating_sub(used);
        let open: Vec<usize> = (0..allocs.len()).filter(|index| !settled[*index]).collect();
        if open.is_empty() {
            break;
        }
        let total: u64 = open
            .iter()
            .map(|index| match allocs[*index].size {
                Size::Weight(weight) => u64::from(weight.max(1)),
                Size::Cells(_) | Size::Share(_) => 0,
            })
            .sum();
        let mut given: u32 = 0;
        let mut seen: u64 = 0;
        let mut held = false;
        for index in &open {
            let Size::Weight(weight) = allocs[*index].size else {
                continue;
            };
            seen += u64::from(weight.max(1));
            let through =
                u32::try_from(u64::from(remaining) * seen / total.max(1)).unwrap_or(u32::MAX);
            let raw = through.saturating_sub(given);
            given = through;
            let clamped = clamp(&allocs[*index], raw);
            lengths[*index] = clamped;
            if u32::from(clamped) != raw {
                settled[*index] = true;
                held = true;
            }
        }
        if !held {
            break;
        }
    }
    let total: u32 = lengths.iter().map(|length| u32::from(*length)).sum();
    let available32 = u32::from(available);
    if total > available32 {
        let mut over = total - available32;
        // Shrink to minimums from the last member, weights first, then the rest.
        for pass in 0..3 {
            for index in (0..allocs.len()).rev() {
                if over == 0 {
                    break;
                }
                let alloc = &allocs[index];
                let eligible = match pass {
                    0 => matches!(alloc.size, Size::Weight(_)) && alloc.collapsed.is_none(),
                    1 => alloc.collapsed.is_none(),
                    _ => true,
                };
                if !eligible {
                    continue;
                }
                let floor = if pass < 2 { alloc.min } else { 0 };
                let room = u32::from(lengths[index].saturating_sub(floor)).min(over);
                lengths[index] -= u16::try_from(room).unwrap_or(0);
                over -= room;
            }
        }
    } else if total < available32 {
        let left = u16::try_from(available32 - total).unwrap_or(0);
        let expanded = |index: &usize| allocs[*index].collapsed.is_none();
        let target = (0..allocs.len())
            .filter(expanded)
            .find(|index| allocs[*index].fill)
            .or_else(|| {
                (0..allocs.len())
                    .filter(expanded)
                    .rfind(|index| matches!(allocs[*index].size, Size::Weight(_)))
            })
            .or_else(|| (0..allocs.len()).rfind(|index| expanded(index)))
            .or_else(|| allocs.len().checked_sub(1));
        if let Some(index) = target {
            lengths[index] = lengths[index].saturating_add(left);
        }
    }
    lengths
}

#[cfg(test)]
mod tests {
    use super::{Alloc, Size, allocate};

    fn alloc(size: Size) -> Alloc {
        Alloc {
            size,
            min: 1,
            max: None,
            collapsed: None,
            fill: false,
        }
    }

    #[test]
    fn cells_shares_and_weights_split_the_room() {
        let lengths = allocate(
            100,
            &[
                alloc(Size::Cells(20)),
                alloc(Size::percent(30)),
                alloc(Size::Weight(1)),
                alloc(Size::Weight(1)),
            ],
        );
        assert_eq!(lengths, [20, 30, 25, 25]);
    }

    #[test]
    fn limits_hold_and_the_rest_goes_to_others() {
        let mut capped = alloc(Size::Weight(1));
        capped.max = Some(10);
        let lengths = allocate(60, &[capped, alloc(Size::Weight(1))]);
        assert_eq!(lengths, [10, 50]);
    }

    #[test]
    fn collapsed_members_free_room_for_the_fill_member() {
        let mut collapsed = alloc(Size::Cells(30));
        collapsed.collapsed = Some(3);
        let mut fill = alloc(Size::Cells(30));
        fill.fill = true;
        let lengths = allocate(80, &[collapsed, fill, alloc(Size::Cells(20))]);
        assert_eq!(lengths, [3, 57, 20]);
    }

    #[test]
    fn too_little_room_shrinks_weights_first_from_the_end() {
        let mut big = alloc(Size::Cells(50));
        big.min = 10;
        let mut weighted = alloc(Size::Weight(1));
        weighted.min = 5;
        let lengths = allocate(40, &[big, weighted]);
        assert_eq!(lengths, [35, 5]);
    }
}
