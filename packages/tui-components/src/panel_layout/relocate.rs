//! Relocation rules: the tree as arranged, with panels moved where their rules put them, and
//! carrying sizes set in that tree back to the user's own.

use std::collections::{BTreeMap, BTreeSet};

use bmux_tui::geometry::Rect;

use super::PanelLayout;
use super::arrange::min_width;
use super::layout::{place_node, set_size, share_of, size_in, take};
use super::spec::Target;
use super::tree::{self, Node, Path, Size, locate, member_at, node_at, node_at_mut, normalize};

impl<K: Ord + Clone> PanelLayout<K> {
    /// The tree to arrange in `area`, when relocation rules apply there: the user's tree with
    /// each relocated panel moved to its rule's target, and the panels moved.
    pub(super) fn effective_tree(&self, area: Rect) -> Option<(Node<K>, BTreeSet<K>)> {
        let mut effective: Option<Node<K>> = None;
        let mut moved = BTreeSet::new();
        for (key, relocation) in &self.relocations {
            if self.suspended.contains(key) || !self.is_open(key) {
                continue;
            }
            let base = effective.as_ref().unwrap_or(&self.root);
            let narrow = area.width < relocation.below;
            let cramped = relocation.cramped && min_width(self, base, area) > area.width;
            if !(narrow || cramped) {
                continue;
            }
            let anchor_ok = match &relocation.target {
                Target::Edge { of, .. } | Target::Stack(of) => {
                    of != key && locate(base, of).is_some()
                }
                Target::Root(_) => true,
                Target::Swap(_) => false,
            };
            if !anchor_ok || locate(base, key).is_none() {
                continue;
            }
            let mut next = base.clone();
            take(&mut next, key);
            if normalize(&mut next) || locate(&next, key).is_some() {
                // It was the whole layout.
                continue;
            }
            let spot = self.spot_sizes.get(key).copied().or(relocation.size);
            if !place_node(
                &mut next,
                Node::Panel(key.clone()),
                None,
                &relocation.target,
                spot,
            ) {
                continue;
            }
            normalize(&mut next);
            effective = Some(next);
            moved.insert(key.clone());
        }
        effective.map(|effective| (effective, moved))
    }

    /// Whether a relocation rule puts `key` elsewhere in the last area arranged.
    pub(super) fn is_relocated(&self, key: &K) -> bool {
        self.relocations.contains_key(key)
            && self.last_area.is_some_and(|area| {
                self.effective_tree(area)
                    .is_some_and(|(_, moved)| moved.contains(key))
            })
    }

    /// Carry the sizes of the group at `path` in `effective` (just resized to `lengths`) back:
    /// a member holding only relocated panels gives them its size there (cells, else a share
    /// of the group), and any other member gives its size to the member of the user's tree
    /// holding the same panels in a group running the same way. Weights in such a group that
    /// were not carried back are scaled to keep their part of the whole.
    pub(super) fn write_back(
        &mut self,
        effective: &Node<K>,
        path: &[usize],
        stacked: bool,
        available: u16,
        lengths: &[(usize, u16, bool)],
        relocated: &BTreeSet<K>,
    ) {
        let Some(Node::Group(group)) = node_at(effective, path) else {
            return;
        };
        let mut writes: BTreeMap<Path, Vec<(usize, Size)>> = BTreeMap::new();
        for (index, length, collapsed) in lengths {
            let Some(member) = group.members.get(*index).filter(|_| !collapsed) else {
                continue;
            };
            let size = size_in(member, stacked);
            let mut keys = Vec::new();
            tree::keys(&member.node, &mut keys);
            let (moved, rest): (Vec<K>, Vec<K>) =
                keys.into_iter().partition(|key| relocated.contains(key));
            if rest.is_empty() {
                let spot = match size {
                    Size::Cells(_) => Size::Cells(*length),
                    Size::Share(_) | Size::Weight(_) => Size::Share(share_of(*length, available)),
                };
                for key in moved {
                    self.spot_sizes.insert(key, spot);
                }
                continue;
            }
            if let Some((parent, at)) = canonical_member(&self.root, &rest, relocated, group.axis) {
                writes.entry(parent).or_default().push((at, size));
            }
        }
        for (parent, sizes) in writes {
            let Some(Node::Group(target)) = node_at_mut(&mut self.root, &parent) else {
                continue;
            };
            let weight = |size: Size| match size {
                Size::Weight(weight) => Some(u64::from(weight.max(1))),
                Size::Cells(_) | Size::Share(_) => None,
            };
            let (old_total, new_total) = sizes
                .iter()
                .filter_map(|(at, new)| {
                    Some((
                        weight(size_in(target.members.get(*at)?, stacked))?,
                        weight(*new)?,
                    ))
                })
                .fold((0, 0), |(old, new), (a, b)| (old + a, new + b));
            if old_total > 0 && new_total != old_total {
                for (at, member) in target.members.iter_mut().enumerate() {
                    if sizes.iter().any(|(written, _)| *written == at) {
                        continue;
                    }
                    if let Some(own) = weight(size_in(member, stacked)) {
                        let scaled = (own * new_total / old_total).max(1);
                        set_size(
                            member,
                            stacked,
                            Size::Weight(u32::try_from(scaled).unwrap_or(u32::MAX)),
                        );
                    }
                }
            }
            for (at, size) in sizes {
                if let Some(member) = target.members.get_mut(at) {
                    set_size(member, stacked, size);
                }
            }
            target.user_sized = true;
        }
    }
}

/// The member of `root` holding exactly the panels `keys` (relocated panels aside), in a
/// group along `axis`: its group's path and its index there.
fn canonical_member<K: Ord + Clone>(
    root: &Node<K>,
    keys: &[K],
    relocated: &BTreeSet<K>,
    axis: crate::panel_group::PanelGroupAxis,
) -> Option<(Path, usize)> {
    let wanted: BTreeSet<&K> = keys.iter().collect();
    let path = locate(root, keys.first()?)?.path;
    for depth in (1..=path.len()).rev() {
        let member = member_at(root, &path[..depth])?;
        let mut held = Vec::new();
        tree::keys(&member.node, &mut held);
        let held: BTreeSet<&K> = held
            .iter()
            .filter(|key| !relocated.contains(*key))
            .collect();
        if held.len() > wanted.len() {
            return None;
        }
        if held == wanted
            && let Some(Node::Group(group)) = node_at(root, &path[..depth - 1])
            && group.axis == axis
        {
            return Some((path[..depth - 1].to_vec(), path[depth - 1]));
        }
    }
    None
}
