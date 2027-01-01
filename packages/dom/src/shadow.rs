//! Shadow trees (DOM §4.2.2, §4.8 `attachShadow`): shadow roots, slots and slottables with
//! named and manual assignment, `assignedNodes` / `assignedElements`, and flat-tree traversal.

use crate::dom::Dom;
use crate::error::{DomError, DomResult};
use crate::names;
use crate::node::{
    NodeData, NodeFlags, NodeId, Ns, ShadowRootData, ShadowRootMode, SlotAssignmentMode,
};

/// `ShadowRootInit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AttachShadowInit {
    /// `mode`.
    pub mode: ShadowRootMode,
    /// `clonable`.
    pub clonable: bool,
    /// `serializable`.
    pub serializable: bool,
    /// `delegatesFocus`.
    pub delegates_focus: bool,
    /// `slotAssignment`.
    pub slot_assignment: SlotAssignmentMode,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SlottableState {
    pub(crate) assigned_slot: Option<NodeId>,
    pub(crate) manual_slot: Option<NodeId>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SlotState {
    pub(crate) assigned_nodes: Vec<NodeId>,
    pub(crate) manually_assigned: Vec<NodeId>,
}

const SHADOW_HOST_NAMES: &[&str] = &[
    "article",
    "aside",
    "blockquote",
    "body",
    "div",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "main",
    "nav",
    "p",
    "section",
    "span",
];

impl Dom {
    /// `attachShadow(init)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::NotSupported`] when the element cannot host a shadow root or already
    ///   hosts one (other than a matching declarative one, which is emptied and returned).
    pub fn attach_shadow(&mut self, host: NodeId, init: AttachShadowInit) -> DomResult<NodeId> {
        let data = self.check(host)?.element().ok_or(DomError::NotSupported)?;
        if data.name.ns != Ns::Html {
            return Err(DomError::NotSupported);
        }
        let local = self.atom(data.name.local);
        let valid_custom = names::is_valid_custom_element_name(local);
        if !valid_custom && !SHADOW_HOST_NAMES.contains(&local) {
            return Err(DomError::NotSupported);
        }
        if let Some(existing) = data.shadow_root {
            if let NodeData::ShadowRoot(shadow) = &self.node(existing).data
                && shadow.declarative
                && shadow.mode == init.mode
            {
                self.replace_all(None, existing);
                return Ok(existing);
            }
            return Err(DomError::NotSupported);
        }
        self.attach_shadow_unchecked(host, init)
    }

    /// Attach a shadow root without the host name checks (cloning, declarative roots for
    /// custom elements before upgrade).
    pub(crate) fn attach_shadow_unchecked(
        &mut self,
        host: NodeId,
        init: AttachShadowInit,
    ) -> DomResult<NodeId> {
        if self
            .element_data(host)
            .ok_or(DomError::NotSupported)?
            .shadow_root
            .is_some()
        {
            return Err(DomError::NotSupported);
        }
        self.flat_tree_used = true;
        let document = self.node(host).owner;
        let shadow = self.alloc(
            Some(document),
            NodeData::ShadowRoot(Box::new(ShadowRootData {
                host,
                mode: init.mode,
                delegates_focus: init.delegates_focus,
                slot_assignment: init.slot_assignment,
                clonable: init.clonable,
                serializable: init.serializable,
                declarative: false,
                available_to_element_internals: false,
            })),
        );
        let connected = self.is_connected(host);
        self.node_mut(shadow)
            .flags
            .set(crate::node::NodeFlags::CONNECTED, connected);
        if let Some(data) = self.element_data_mut(host) {
            data.shadow_root = Some(shadow);
        }
        // The host's children lose their slot (they have none yet) and the host's style
        // changes (it now renders its shadow tree).
        if connected {
            self.invalidations
                .push(crate::style::Invalidation::Inserted(host));
            self.mark_children_dirty(host);
        }
        self.bump_version();
        self.bump_structure();
        self.order_version = self.order_version.wrapping_add(1);
        Ok(shadow)
    }

    /// The shadow root an element hosts (open or closed).
    #[must_use]
    pub fn shadow_root(&self, host: NodeId) -> Option<NodeId> {
        self.element_data(host).and_then(|d| d.shadow_root)
    }

    /// `element.shadowRoot`: the shadow root when it is open.
    #[must_use]
    pub fn open_shadow_root(&self, host: NodeId) -> Option<NodeId> {
        self.shadow_root(host).filter(|&s| {
            self.shadow_data(s)
                .is_some_and(|d| d.mode == ShadowRootMode::Open)
        })
    }

    /// A shadow root's data.
    #[must_use]
    pub fn shadow_data(&self, shadow: NodeId) -> Option<&ShadowRootData> {
        match &self.get(shadow)?.data {
            NodeData::ShadowRoot(data) => Some(data),
            _ => None,
        }
    }

    /// A shadow root's host.
    #[must_use]
    pub fn shadow_host(&self, shadow: NodeId) -> Option<NodeId> {
        self.shadow_data(shadow).map(|d| d.host)
    }

    /// Whether `node` is in a shadow tree (its root is a shadow root).
    #[must_use]
    pub fn in_shadow_tree(&self, node: NodeId) -> bool {
        let node = self.node(node);
        node.flags.contains(NodeFlags::IN_SHADOW_TREE) || node.is_shadow_root()
    }

    // ----- Slots and slottables ---------------------------------------------------------

    /// Whether `node` is a slottable (an element or text node).
    #[must_use]
    pub fn is_slottable(&self, node: NodeId) -> bool {
        let n = self.node(node);
        n.is_element() || n.is_text()
    }

    /// Whether `node` is a `slot` element.
    #[must_use]
    pub fn is_slot(&self, node: NodeId) -> bool {
        self.is_html_atom(node, self.known.slot)
    }

    pub(crate) fn is_slot_in_shadow_tree(&self, node: NodeId) -> bool {
        self.is_slot(node) && self.in_shadow_tree(node)
    }

    pub(crate) fn assigned_nodes_empty(&self, slot: NodeId) -> bool {
        self.slot_states
            .get(&slot)
            .is_none_or(|s| s.assigned_nodes.is_empty())
    }

    pub(crate) fn subtree_has_slot(&self, node: NodeId) -> bool {
        self.inclusive_descendants(node).any(|d| self.is_slot(d))
    }

    /// A slot's name (its `name` attribute, or `""`).
    #[must_use]
    pub fn slot_name(&self, slot: NodeId) -> &str {
        self.attr(slot, "name").unwrap_or("")
    }

    /// A slottable's name (an element's `slot` attribute, or `""`).
    #[must_use]
    pub fn slottable_name(&self, node: NodeId) -> &str {
        if self.node(node).is_element() {
            self.attr(node, "slot").unwrap_or("")
        } else {
            ""
        }
    }

    /// The slot `node` is assigned to.
    #[must_use]
    pub fn assigned_slot_of(&self, node: NodeId) -> Option<NodeId> {
        self.slottables.get(&node).and_then(|s| s.assigned_slot)
    }

    /// `assignedSlot`: *find a slot* with the open flag (closed shadow roots hide it).
    #[must_use]
    pub fn assigned_slot(&self, node: NodeId) -> Option<NodeId> {
        self.find_a_slot(node, true)
    }

    /// *Find a slot* for `slottable`.
    #[must_use]
    pub fn find_a_slot(&self, slottable: NodeId, open: bool) -> Option<NodeId> {
        let parent = self.node(slottable).parent?;
        let shadow = self.shadow_root(parent)?;
        let data = self.shadow_data(shadow)?;
        if open && data.mode != ShadowRootMode::Open {
            return None;
        }
        if data.slot_assignment == SlotAssignmentMode::Manual {
            return self.descendants(shadow).find(|&d| {
                self.is_slot(d)
                    && self
                        .slot_states
                        .get(&d)
                        .is_some_and(|s| s.manually_assigned.contains(&slottable))
            });
        }
        let name = self.slottable_name(slottable);
        self.descendants(shadow)
            .find(|&d| self.is_slot(d) && self.slot_name(d) == name)
    }

    /// *Find slottables* for `slot`.
    #[must_use]
    pub fn find_slottables(&self, slot: NodeId) -> Vec<NodeId> {
        let root = self.root(slot);
        let Some(data) = self.shadow_data(root) else {
            return Vec::new();
        };
        let host = data.host;
        if data.slot_assignment == SlotAssignmentMode::Manual {
            return self.slot_states.get(&slot).map_or_default(|s| {
                s.manually_assigned
                    .iter()
                    .copied()
                    .filter(|&n| self.get(n).is_some_and(|x| x.parent == Some(host)))
                    .collect()
            });
        }
        self.children(host)
            .filter(|&c| self.is_slottable(c) && self.find_a_slot(c, false) == Some(slot))
            .collect()
    }

    /// *Find flattened slottables* for `slot`.
    #[must_use]
    pub fn find_flattened_slottables(&self, slot: NodeId) -> Vec<NodeId> {
        let mut result = Vec::new();
        if !self.in_shadow_tree(slot) {
            return result;
        }
        // Slots stand for what they hold: they wait here with what follows them.
        let mut waiting = vec![slot];
        while let Some(node) = waiting.pop() {
            if node != slot && !self.is_slot_in_shadow_tree(node) {
                result.push(node);
                continue;
            }
            let start = waiting.len();
            waiting.extend(self.find_slottables(node));
            if waiting.len() == start {
                waiting.extend(self.children(node).filter(|&c| self.is_slottable(c)));
            }
            waiting[start..].reverse();
        }
        result
    }

    /// *Assign slottables* for `slot`.
    pub(crate) fn assign_slottables(&mut self, slot: NodeId) {
        let slottables = self.find_slottables(slot);
        let old = self
            .slot_states
            .get(&slot)
            .map_or_default(|s| s.assigned_nodes.clone());
        if slottables != old {
            self.bump_structure();
            self.order_version = self.order_version.wrapping_add(1);
            self.signal_slot_change(slot);
            for &n in &old {
                if !slottables.contains(&n)
                    && let Some(state) = self.slottables.get_mut(&n)
                    && state.assigned_slot == Some(slot)
                {
                    state.assigned_slot = None;
                }
            }
            if self.is_connected(slot) {
                self.mark_children_dirty(slot);
                self.invalidations
                    .push(crate::style::Invalidation::Inserted(slot));
            }
        }
        for &n in &slottables {
            self.slottables.entry(n).or_default().assigned_slot = Some(slot);
        }
        self.slot_states.entry(slot).or_default().assigned_nodes = slottables;
    }

    /// *Assign slottables for a tree* rooted at `root`.
    pub(crate) fn assign_slottables_for_tree(&mut self, root: NodeId) {
        let slots: Vec<NodeId> = self
            .inclusive_descendants(root)
            .filter(|&d| self.is_slot(d))
            .collect();
        for slot in slots {
            self.assign_slottables(slot);
        }
    }

    /// *Assign a slot* for `slottable`.
    pub(crate) fn assign_a_slot(&mut self, slottable: NodeId) {
        if let Some(slot) = self.find_a_slot(slottable, false) {
            self.assign_slottables(slot);
        }
    }

    /// *Signal a slot change*.
    pub(crate) fn signal_slot_change(&mut self, slot: NodeId) {
        if !self.signal_slots.contains(&slot) {
            self.signal_slots.push(slot);
        }
        self.queue_mutation_microtask();
    }

    /// The slots to fire `slotchange` at since the last time, for hosts that tell scripts of
    /// changes themselves ([`Dom::notify_mutation_observers`] gives them too).
    pub fn take_slot_changes(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.signal_slots)
    }

    /// `slot.assignedNodes({ flatten })`.
    #[must_use]
    pub fn assigned_nodes(&self, slot: NodeId, flatten: bool) -> Vec<NodeId> {
        if flatten {
            return self.find_flattened_slottables(slot);
        }
        self.slot_states
            .get(&slot)
            .map_or_default(|s| s.assigned_nodes.clone())
    }

    /// `slot.assignedElements({ flatten })`.
    #[must_use]
    pub fn assigned_elements(&self, slot: NodeId, flatten: bool) -> Vec<NodeId> {
        self.assigned_nodes(slot, flatten)
            .into_iter()
            .filter(|&n| self.node(n).is_element())
            .collect()
    }

    /// `slot.assign(...nodes)` (manual slot assignment).
    pub fn slot_assign(&mut self, slot: NodeId, nodes: &[NodeId]) {
        let previous = self
            .slot_states
            .get(&slot)
            .map_or_default(|s| s.manually_assigned.clone());
        for n in previous {
            if let Some(state) = self.slottables.get_mut(&n) {
                state.manual_slot = None;
            }
        }
        let mut set: Vec<NodeId> = Vec::new();
        for &n in nodes {
            if !self.is_alive(n) || !self.is_slottable(n) {
                continue;
            }
            let old_slot = self.slottables.get(&n).and_then(|s| s.manual_slot);
            if let Some(old_slot) = old_slot
                && let Some(state) = self.slot_states.get_mut(&old_slot)
            {
                state.manually_assigned.retain(|&m| m != n);
            }
            self.slottables.entry(n).or_default().manual_slot = Some(slot);
            if !set.contains(&n) {
                set.push(n);
            }
        }
        self.slot_states.entry(slot).or_default().manually_assigned = set;
        let root = self.root(slot);
        self.assign_slottables_for_tree(root);
    }

    // ----- Flat tree ----------------------------------------------------------------------

    /// The flat-tree children of `node`: a shadow host's shadow root children; a slot's
    /// assigned nodes (or its children when none are assigned); otherwise the children.
    #[must_use]
    pub fn flat_tree_children(&self, node: NodeId) -> Vec<NodeId> {
        if let Some(shadow) = self.shadow_root(node) {
            return self.children(shadow).collect();
        }
        if self.is_slot_in_shadow_tree(node) {
            let assigned = self.assigned_nodes(node, false);
            if !assigned.is_empty() {
                return assigned;
            }
        }
        self.children(node).collect()
    }

    /// Whether [`Self::flat_tree_children`] of `parent` holds `child`, without listing them.
    #[must_use]
    pub fn is_flat_tree_child(&self, parent: NodeId, child: NodeId) -> bool {
        if self.is_slot_in_shadow_tree(parent) && !self.assigned_nodes_empty(parent) {
            return self.assigned_slot_of(child) == Some(parent);
        }
        self.parent(child) == Some(self.shadow_root(parent).unwrap_or(parent))
    }

    /// The flat-tree parent of `node`: its assigned slot, a shadow root's host, or the parent
    /// (`None` for an unassigned child of a shadow host, which is not rendered).
    #[must_use]
    pub fn flat_tree_parent(&self, node: NodeId) -> Option<NodeId> {
        if let Some(slot) = self.assigned_slot_of(node) {
            return Some(slot);
        }
        let parent = self.shadow_including_parent(node)?;
        if let Some(data) = self.shadow_data(parent) {
            return Some(data.host);
        }
        if self.shadow_root(parent).is_some() {
            return None;
        }
        Some(parent)
    }

    /// The flat-tree inclusive descendants of `root` in flat-tree order.
    #[must_use]
    pub fn flat_tree_descendants(&self, root: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            out.push(node);
            let children = self.flat_tree_children(node);
            stack.extend(children.into_iter().rev());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> (Dom, NodeId, NodeId) {
        let mut dom = Dom::new();
        let doc = dom.document();
        let host = dom.create_element(doc, "div").unwrap();
        dom.append_child(doc, host).unwrap();
        let shadow = dom
            .attach_shadow(host, AttachShadowInit::default())
            .unwrap();
        (dom, host, shadow)
    }

    #[test]
    fn attach_rules() {
        let (mut dom, host, shadow) = host();
        let doc = dom.document();
        assert!(dom.is_connected(shadow));
        assert_eq!(dom.open_shadow_root(host), Some(shadow));
        assert_eq!(
            dom.attach_shadow(host, AttachShadowInit::default()),
            Err(DomError::NotSupported)
        );
        let img = dom.create_element(doc, "img").unwrap();
        assert_eq!(
            dom.attach_shadow(img, AttachShadowInit::default()),
            Err(DomError::NotSupported)
        );
        let custom = dom.create_element(doc, "my-el").unwrap();
        let closed = dom
            .attach_shadow(
                custom,
                AttachShadowInit {
                    mode: ShadowRootMode::Closed,
                    ..AttachShadowInit::default()
                },
            )
            .unwrap();
        assert_eq!(dom.open_shadow_root(custom), None);
        assert_eq!(dom.shadow_root(custom), Some(closed));
        assert_eq!(dom.shadow_host(closed), Some(custom));
    }

    #[test]
    fn named_slot_assignment() {
        let (mut dom, host, shadow) = host();
        let doc = dom.document();
        let default_slot = dom.create_element(doc, "slot").unwrap();
        let named = dom.create_element(doc, "slot").unwrap();
        dom.set_attribute(named, "name", "n").unwrap();
        dom.append_child(shadow, named).unwrap();
        dom.append_child(shadow, default_slot).unwrap();
        let a = dom.create_element(doc, "span").unwrap();
        let b = dom.create_element(doc, "span").unwrap();
        dom.set_attribute(b, "slot", "n").unwrap();
        let t = dom.create_text(doc, "t");
        dom.append_child(host, a).unwrap();
        dom.append_child(host, b).unwrap();
        dom.append_child(host, t).unwrap();
        assert_eq!(dom.assigned_nodes(default_slot, false), vec![a, t]);
        assert_eq!(dom.assigned_nodes(named, false), vec![b]);
        assert_eq!(dom.assigned_elements(default_slot, false), vec![a]);
        assert_eq!(dom.assigned_slot(b), Some(named));
        dom.set_attribute(b, "slot", "other").unwrap();
        assert_eq!(dom.assigned_nodes(named, false).len(), 0);
        assert_eq!(dom.assigned_slot(b), None);
        dom.set_attribute(named, "name", "other").unwrap();
        assert_eq!(dom.assigned_nodes(named, false), vec![b]);
        assert_eq!(dom.flat_tree_children(host), vec![named, default_slot]);
        assert_eq!(dom.flat_tree_children(default_slot), vec![a, t]);
        assert_eq!(dom.flat_tree_parent(a), Some(default_slot));
        assert_eq!(dom.flat_tree_parent(named), Some(host));
        let notification = dom.notify_mutation_observers();
        assert!(notification.slot_changes.contains(&default_slot));
        dom.remove(a);
        assert_eq!(dom.assigned_nodes(default_slot, false), vec![t]);
    }

    #[test]
    fn manual_slot_assignment() {
        let mut dom = Dom::new();
        let doc = dom.document();
        let host = dom.create_element(doc, "div").unwrap();
        dom.append_child(doc, host).unwrap();
        let shadow = dom
            .attach_shadow(
                host,
                AttachShadowInit {
                    slot_assignment: SlotAssignmentMode::Manual,
                    ..AttachShadowInit::default()
                },
            )
            .unwrap();
        let s1 = dom.create_element(doc, "slot").unwrap();
        let s2 = dom.create_element(doc, "slot").unwrap();
        dom.append_child(shadow, s1).unwrap();
        dom.append_child(shadow, s2).unwrap();
        let a = dom.create_element(doc, "b").unwrap();
        dom.append_child(host, a).unwrap();
        assert_eq!(dom.assigned_nodes(s1, false).len(), 0);
        dom.slot_assign(s1, &[a]);
        assert_eq!(dom.assigned_nodes(s1, false), vec![a]);
        dom.slot_assign(s2, &[a]);
        assert_eq!(dom.assigned_nodes(s1, false).len(), 0);
        assert_eq!(dom.assigned_nodes(s2, false), vec![a]);
    }

    #[test]
    fn flattened_slottables_and_fallback() {
        let (mut dom, host, shadow) = host();
        let doc = dom.document();
        let slot = dom.create_element(doc, "slot").unwrap();
        let fallback = dom.create_text(doc, "fallback");
        dom.append_child(slot, fallback).unwrap();
        dom.append_child(shadow, slot).unwrap();
        assert_eq!(dom.assigned_nodes(slot, true), vec![fallback]);
        assert_eq!(dom.flat_tree_children(slot), vec![fallback]);
        let child = dom.create_element(doc, "i").unwrap();
        dom.append_child(host, child).unwrap();
        assert_eq!(dom.assigned_nodes(slot, true), vec![child]);
        let all = dom.flat_tree_descendants(host);
        assert_eq!(all, vec![host, slot, child]);
    }
}
