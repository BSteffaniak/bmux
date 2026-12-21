//! The keyed panel tree: groups, stacks and panels, with their sizes.

use serde::{Deserialize, Serialize};

use crate::panel_group::PanelGroupAxis;

/// Parts of a whole in a [`Size::Share`]: 10 000 is the whole group.
pub const SHARE_SCALE: u16 = 10_000;

/// Requested size of a group member along its group's axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Size {
    /// A fixed number of cells.
    Cells(u16),
    /// A share of the group's room, in parts of [`SHARE_SCALE`].
    Share(u16),
    /// A weight sharing the room fixed and shared members leave.
    Weight(u32),
}

impl Size {
    /// A fixed number of cells.
    #[must_use]
    pub const fn cells(cells: u16) -> Self {
        Self::Cells(cells)
    }

    /// A percentage of the group's room (at most 100).
    #[must_use]
    pub const fn percent(percent: u16) -> Self {
        Self::Share(if percent > 100 {
            SHARE_SCALE
        } else {
            percent * 100
        })
    }

    /// A share of the group's room in parts of [`SHARE_SCALE`] (at most the whole).
    #[must_use]
    pub const fn share(parts: u16) -> Self {
        Self::Share(if parts > SHARE_SCALE {
            SHARE_SCALE
        } else {
            parts
        })
    }

    /// A weight (at least 1).
    #[must_use]
    pub const fn weight(weight: u32) -> Self {
        Self::Weight(if weight == 0 { 1 } else { weight })
    }
}

impl Default for Size {
    fn default() -> Self {
        Self::Weight(1)
    }
}

/// A node of a panel tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Node<K> {
    /// One panel.
    Panel(K),
    /// Panels sharing one place, one shown at a time behind tabs.
    Stack(Stack<K>),
    /// Members laid out along an axis.
    Group(Group<K>),
}

/// Panels sharing one place behind tabs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stack<K> {
    pub(super) tabs: Vec<K>,
    pub(super) active: usize,
}

impl<K> Stack<K> {
    /// The panels, in tab order.
    #[must_use]
    pub fn tabs(&self) -> &[K] {
        &self.tabs
    }

    /// The index of the shown tab.
    #[must_use]
    pub const fn active(&self) -> usize {
        self.active
    }
}

/// Members laid out along an axis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group<K> {
    pub(super) axis: PanelGroupAxis,
    pub(super) members: Vec<Member<K>>,
    /// Whether one member stays expanded while the others are minimized.
    #[serde(default)]
    pub(super) keep_one_expanded: bool,
    /// Below this width, a side-by-side group stacks its members instead.
    #[serde(default)]
    pub(super) stack_below: Option<u16>,
    /// While the members have their default sizes, the member holding focus has this weight.
    #[serde(default)]
    pub(super) grow_focused: Option<u32>,
    /// Whether the user resized a divider of this group since its sizes were last reset.
    #[serde(default)]
    pub(super) user_sized: bool,
    /// Whether the group remembers its last-focused member while focus is elsewhere.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) remember_focus: bool,
}

impl<K> Group<K> {
    /// The axis members are laid out along (before any [`Member::stack_below`] switch).
    #[must_use]
    pub const fn axis(&self) -> PanelGroupAxis {
        self.axis
    }

    /// The members, in layout order.
    #[must_use]
    pub fn members(&self) -> &[Member<K>] {
        &self.members
    }

    /// The members, to change their sizes or nodes (a loaded tree is normalized again).
    pub fn members_mut(&mut self) -> &mut [Member<K>] {
        &mut self.members
    }

    /// Set the axis members are laid out along.
    pub const fn set_axis(&mut self, axis: PanelGroupAxis) {
        self.axis = axis;
    }

    /// Whether one member stays expanded while the others are minimized
    /// ([`Member::keep_one_expanded`]).
    #[must_use]
    pub const fn keeps_one_expanded(&self) -> bool {
        self.keep_one_expanded
    }

    /// Set whether one member stays expanded ([`Member::keep_one_expanded`]).
    pub const fn set_keep_one_expanded(&mut self, keep: bool) {
        self.keep_one_expanded = keep;
    }

    /// The width below which a side-by-side group stacks ([`Member::stack_below`]).
    #[must_use]
    pub const fn stack_below(&self) -> Option<u16> {
        self.stack_below
    }

    /// Set (or clear) the width below which it stacks ([`Member::stack_below`]).
    pub const fn set_stack_below(&mut self, width: Option<u16>) {
        self.stack_below = width;
    }

    /// The weight of the member holding focus ([`Member::grow_focused`]).
    #[must_use]
    pub const fn grow_focused(&self) -> Option<u32> {
        self.grow_focused
    }

    /// Set (or clear) the weight of the member holding focus ([`Member::grow_focused`]).
    pub const fn set_grow_focused(&mut self, weight: Option<u32>) {
        self.grow_focused = match weight {
            Some(0) => Some(1),
            other => other,
        };
    }

    /// Whether the user resized a divider of this group since its sizes were last reset (which
    /// stops [`Member::grow_focused`]).
    #[must_use]
    pub const fn user_sized(&self) -> bool {
        self.user_sized
    }

    /// Set whether the user resized this group.
    pub const fn set_user_sized(&mut self, user_sized: bool) {
        self.user_sized = user_sized;
    }

    /// Whether the group remembers its last-focused member ([`Member::remember_focus`]).
    #[must_use]
    pub const fn remembers_focus(&self) -> bool {
        self.remember_focus
    }

    /// Set whether the group remembers its last-focused member ([`Member::remember_focus`]).
    pub const fn set_remember_focus(&mut self, remember: bool) {
        self.remember_focus = remember;
    }
}

impl<K> Node<K> {
    /// Call `visit` on every group under this node (this one included), outermost first.
    pub fn for_each_group_mut(&mut self, visit: &mut impl FnMut(&mut Group<K>)) {
        if let Self::Group(group) = self {
            visit(group);
            for member in &mut group.members {
                member.node.for_each_group_mut(visit);
            }
        }
    }

    /// The same tree with every panel key mapped by `map` (for example from saved indices to
    /// names).
    #[must_use]
    pub fn map_keys<L>(self, map: &mut impl FnMut(K) -> L) -> Node<L> {
        match self {
            Self::Panel(key) => Node::Panel(map(key)),
            Self::Stack(stack) => Node::Stack(Stack {
                tabs: stack.tabs.into_iter().map(&mut *map).collect(),
                active: stack.active,
            }),
            Self::Group(group) => Node::Group(Group {
                axis: group.axis,
                members: group
                    .members
                    .into_iter()
                    .map(|member| member.map_keys(map))
                    .collect(),
                keep_one_expanded: group.keep_one_expanded,
                stack_below: group.stack_below,
                grow_focused: group.grow_focused,
                user_sized: group.user_sized,
                remember_focus: group.remember_focus,
            }),
        }
    }
}

/// A node with its size in its group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member<K> {
    pub(super) node: Node<K>,
    pub(super) size: Size,
    /// Its size while its group is stacked by [`Member::stack_below`].
    #[serde(default)]
    pub(super) stacked: Option<Size>,
    /// Whether this member takes the room other members leave (minimized members, members
    /// at their maximum).
    #[serde(default)]
    pub(super) fill: bool,
}

/// A panel.
#[must_use]
pub const fn panel<K>(key: K) -> Member<K> {
    Member::new(Node::Panel(key))
}

/// Panels sharing one place behind tabs, the first shown.
#[must_use]
pub fn stack<K>(keys: impl IntoIterator<Item = K>) -> Member<K> {
    Member::new(Node::Stack(Stack {
        tabs: keys.into_iter().collect(),
        active: 0,
    }))
}

/// Members side by side, left to right.
#[must_use]
pub fn row<K>(members: impl IntoIterator<Item = Member<K>>) -> Member<K> {
    group(PanelGroupAxis::Horizontal, members)
}

/// Members stacked, top to bottom.
#[must_use]
pub fn column<K>(members: impl IntoIterator<Item = Member<K>>) -> Member<K> {
    group(PanelGroupAxis::Vertical, members)
}

/// Members laid out along `axis`.
#[must_use]
pub fn group<K>(axis: PanelGroupAxis, members: impl IntoIterator<Item = Member<K>>) -> Member<K> {
    Member::new(Node::Group(Group {
        axis,
        members: members.into_iter().collect(),
        keep_one_expanded: false,
        stack_below: None,
        grow_focused: None,
        user_sized: false,
        remember_focus: false,
    }))
}

impl<K> Member<K> {
    /// `node` with a weight of 1.
    #[must_use]
    pub const fn new(node: Node<K>) -> Self {
        Self {
            node,
            size: Size::Weight(1),
            stacked: None,
            fill: false,
        }
    }

    /// The node.
    #[must_use]
    pub const fn node(&self) -> &Node<K> {
        &self.node
    }

    /// The node, to change it (a loaded tree is normalized again).
    pub const fn node_mut(&mut self) -> &mut Node<K> {
        &mut self.node
    }

    /// The size used while its group is stacked by [`Self::stack_below`], if set.
    #[must_use]
    pub const fn requested_stacked(&self) -> Option<Size> {
        self.stacked
    }

    /// Whether this member takes the room the other members leave ([`Self::fill`]).
    #[must_use]
    pub const fn fills(&self) -> bool {
        self.fill
    }

    /// Set the requested size along the group's axis, in place.
    pub const fn set_size(&mut self, size: Size) {
        self.size = size;
    }

    /// Set (or clear) the size used while its group is stacked, in place.
    pub const fn set_stacked_size(&mut self, size: Option<Size>) {
        self.stacked = size;
    }

    /// The same member with every panel key mapped by `map`.
    #[must_use]
    pub fn map_keys<L>(self, map: &mut impl FnMut(K) -> L) -> Member<L> {
        Member {
            node: self.node.map_keys(map),
            size: self.size,
            stacked: self.stacked,
            fill: self.fill,
        }
    }

    /// The requested size along the group's axis.
    #[must_use]
    pub const fn requested(&self) -> Size {
        self.size
    }

    /// Set the requested size along the group's axis.
    #[must_use]
    pub const fn size(mut self, size: Size) -> Self {
        self.size = size;
        self
    }

    /// Set the size used while the group is stacked by [`Self::stack_below`] (a weight of 1
    /// unless set).
    #[must_use]
    pub const fn stacked_size(mut self, size: Size) -> Self {
        self.stacked = Some(size);
        self
    }

    /// Make this member take the room the other members leave.
    #[must_use]
    pub const fn fill(mut self) -> Self {
        self.fill = true;
        self
    }

    /// For a group: keep one member (the fill member, else the first) expanded while the
    /// others are minimized.
    #[must_use]
    pub const fn keep_one_expanded(mut self) -> Self {
        if let Node::Group(group) = &mut self.node {
            group.keep_one_expanded = true;
        }
        self
    }

    /// For a side-by-side group: stack the members instead while the group is narrower than
    /// `width` cells, sized by [`Self::stacked_size`].
    #[must_use]
    pub const fn stack_below(mut self, width: u16) -> Self {
        if let Node::Group(group) = &mut self.node {
            group.stack_below = Some(width);
        }
        self
    }

    /// For a group: while the user has not resized a divider of it (since the last reset),
    /// the member holding the focused panel has weight `weight`, so it grows as focus moves.
    #[must_use]
    pub const fn grow_focused(mut self, weight: u32) -> Self {
        if let Node::Group(group) = &mut self.node {
            group.grow_focused = Some(if weight == 0 { 1 } else { weight });
        }
        self
    }

    /// For a group: remember the member that last held focus while focus is elsewhere. A
    /// [`Self::grow_focused`] group keeps growing that member, and in
    /// [`super::PanelMode::Accordion`] the group keeps it expanded and its other members
    /// collapsed (when any group remembers focus, only such groups act in that mode).
    #[must_use]
    pub const fn remember_focus(mut self) -> Self {
        if let Node::Group(group) = &mut self.node {
            group.remember_focus = true;
        }
        self
    }

    /// For a stack: show tab `index` first.
    #[must_use]
    pub fn active(mut self, index: usize) -> Self {
        if let Node::Stack(stack) = &mut self.node {
            stack.active = index.min(stack.tabs.len().saturating_sub(1));
        }
        self
    }
}

/// A path from the root to a node: member indices in each group along the way.
pub(super) type Path = Vec<usize>;

/// The node at `path` under `node`.
pub(super) fn node_at<'a, K>(mut node: &'a Node<K>, path: &[usize]) -> Option<&'a Node<K>> {
    for index in path {
        match node {
            Node::Group(group) => node = &group.members.get(*index)?.node,
            Node::Panel(_) | Node::Stack(_) => return None,
        }
    }
    Some(node)
}

/// The node at `path` under `node`, mutably.
pub(super) fn node_at_mut<'a, K>(
    mut node: &'a mut Node<K>,
    path: &[usize],
) -> Option<&'a mut Node<K>> {
    for index in path {
        match node {
            Node::Group(group) => node = &mut group.members.get_mut(*index)?.node,
            Node::Panel(_) | Node::Stack(_) => return None,
        }
    }
    Some(node)
}

/// The member at `path` (not the root) under `root`, mutably.
pub(super) fn member_at_mut<'a, K>(
    root: &'a mut Node<K>,
    path: &[usize],
) -> Option<&'a mut Member<K>> {
    let (last, parent) = path.split_last()?;
    match node_at_mut(root, parent)? {
        Node::Group(group) => group.members.get_mut(*last),
        Node::Panel(_) | Node::Stack(_) => None,
    }
}

/// The member at `path` (not the root) under `root`.
pub(super) fn member_at<'a, K>(root: &'a Node<K>, path: &[usize]) -> Option<&'a Member<K>> {
    let (last, parent) = path.split_last()?;
    match node_at(root, parent)? {
        Node::Group(group) => group.members.get(*last),
        Node::Panel(_) | Node::Stack(_) => None,
    }
}

/// Where a panel is: the path of its panel or stack node, and its tab in a stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Location {
    pub(super) path: Path,
    pub(super) tab: Option<usize>,
}

/// Where `key` is under `node`.
pub(super) fn locate<K: PartialEq>(node: &Node<K>, key: &K) -> Option<Location> {
    let mut path = Vec::new();
    locate_in(node, key, &mut path).then_some(())?;
    let tab = match node_at(node, &path)? {
        Node::Stack(stack) => stack.tabs.iter().position(|tab| tab == key),
        Node::Panel(_) | Node::Group(_) => None,
    };
    Some(Location { path, tab })
}

pub(super) fn locate_in<K: PartialEq>(node: &Node<K>, key: &K, path: &mut Path) -> bool {
    match node {
        Node::Panel(panel) => panel == key,
        Node::Stack(stack) => stack.tabs.contains(key),
        Node::Group(group) => {
            for (index, member) in group.members.iter().enumerate() {
                path.push(index);
                if locate_in(&member.node, key, path) {
                    return true;
                }
                path.pop();
            }
            false
        }
    }
}

/// Every panel under `node`, in tree order.
pub(super) fn keys<K: Clone>(node: &Node<K>, out: &mut Vec<K>) {
    match node {
        Node::Panel(key) => out.push(key.clone()),
        Node::Stack(stack) => out.extend(stack.tabs.iter().cloned()),
        Node::Group(group) => {
            for member in &group.members {
                keys(&member.node, out);
            }
        }
    }
}

/// Remove every panel `keep` rejects, then [`normalize`].
pub(super) fn retain<K>(node: &mut Node<K>, keep: &mut impl FnMut(&K) -> bool) {
    match node {
        Node::Panel(_) => {}
        Node::Stack(stack) => {
            // `keep` is asked once per tab: callers may keep state (restoring drops repeated
            // keys by remembering the ones seen).
            let kept: Vec<bool> = stack.tabs.iter().map(&mut *keep).collect();
            let before = stack.active;
            let active = kept.get(before).copied();
            let removed_before = kept.iter().take(before).filter(|kept| !**kept).count();
            let mut flags = kept.iter();
            stack.tabs.retain(|_| flags.next().copied().unwrap_or(true));
            stack.active = if active == Some(true) {
                before - removed_before
            } else {
                before.saturating_sub(removed_before)
            }
            .min(stack.tabs.len().saturating_sub(1));
        }
        Node::Group(group) => {
            group.members.retain_mut(|member| match &mut member.node {
                Node::Panel(key) => keep(key),
                node => {
                    retain(node, keep);
                    true
                }
            });
        }
    }
}

/// Remove empty groups and stacks, turn one-tab stacks into panels, replace one-member groups
/// by their member, and merge a group into a parent with the same axis. Returns whether the
/// node itself is now empty (a group without members or a stack without tabs).
pub(super) fn normalize<K>(node: &mut Node<K>) -> bool {
    match node {
        Node::Panel(_) => false,
        Node::Stack(stack) => {
            if stack.tabs.len() == 1 {
                let key = stack.tabs.pop().expect("one tab");
                *node = Node::Panel(key);
                false
            } else {
                stack.tabs.is_empty()
            }
        }
        Node::Group(group) => {
            group
                .members
                .retain_mut(|member| !normalize(&mut member.node));
            // Merge same-axis children into this group.
            while let Some(index) = group.members.iter().position(|member| {
                matches!(&member.node, Node::Group(child)
                    if child.axis == group.axis
                        && child.stack_below.is_none()
                        && child.grow_focused.is_none()
                        && !child.remember_focus)
            }) {
                merge_child(&mut group.members, index);
            }
            match group.members.len() {
                0 => true,
                1 => {
                    let member = group.members.pop().expect("one member");
                    *node = member.node;
                    false
                }
                _ => false,
            }
        }
    }
}

/// Replace the group at `members[index]` by its own members, keeping every weight's
/// proportion: the other weights are scaled by the group's total weight and the group's
/// members by the group's own weight, then all are reduced by their common divisor.
fn merge_child<K>(members: &mut Vec<Member<K>>, index: usize) {
    let member = members.remove(index);
    let Node::Group(child) = member.node else {
        members.insert(index, member);
        return;
    };
    let mut inner = child.members;
    if let Size::Weight(weight) = member.size {
        let total: u64 = inner
            .iter()
            .map(|member| match member.size {
                Size::Weight(weight) => u64::from(weight.max(1)),
                Size::Cells(_) | Size::Share(_) => 0,
            })
            .sum();
        if total > 0 {
            let scale = |size: &mut Size, by: u64| {
                if let Size::Weight(own) = size {
                    *own = u32::try_from(u64::from((*own).max(1)) * by).unwrap_or(u32::MAX);
                }
            };
            for other in members.iter_mut() {
                scale(&mut other.size, total);
            }
            for own in &mut inner {
                scale(&mut own.size, u64::from(weight.max(1)));
            }
        }
    }
    let tail = members.split_off(index);
    members.extend(inner);
    members.extend(tail);
    reduce_weights(members);
}

/// Divide every weight among `members` by their greatest common divisor.
pub(super) fn reduce_weights<K>(members: &mut [Member<K>]) {
    let divisor = members
        .iter()
        .filter_map(|member| match member.size {
            Size::Weight(weight) => Some(weight.max(1)),
            Size::Cells(_) | Size::Share(_) => None,
        })
        .fold(0, gcd);
    if divisor > 1 {
        for member in members {
            if let Size::Weight(weight) = &mut member.size {
                *weight = (*weight).max(1) / divisor;
            }
        }
    }
}

const fn gcd(a: u32, b: u32) -> u32 {
    let (mut a, mut b) = (a, b);
    while b != 0 {
        let rest = a % b;
        a = b;
        b = rest;
    }
    a
}
