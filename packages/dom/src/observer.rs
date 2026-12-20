//! `MutationObserver` (DOM §4.3): registrations, transient registered observers, record
//! queues and the *notify mutation observers* step.

use crate::dom::Dom;
use crate::error::{DomError, DomResult};
use crate::node::NodeId;

/// A mutation observer handle. The host maps it to its callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObserverId(pub u64);

/// `MutationObserverInit`. `None` means the member was omitted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObserverInit {
    /// `childList`.
    pub child_list: bool,
    /// `attributes`.
    pub attributes: Option<bool>,
    /// `characterData`.
    pub character_data: Option<bool>,
    /// `subtree`.
    pub subtree: bool,
    /// `attributeOldValue`.
    pub attribute_old_value: Option<bool>,
    /// `characterDataOldValue`.
    pub character_data_old_value: Option<bool>,
    /// `attributeFilter`.
    pub attribute_filter: Option<Vec<String>>,
}

/// Validated observer options.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
// The boolean members of MutationObserverInit.
pub struct ObserverOptions {
    /// Observe child list changes.
    pub child_list: bool,
    /// Observe attributes.
    pub attributes: bool,
    /// Observe character data.
    pub character_data: bool,
    /// Observe the subtree.
    pub subtree: bool,
    /// Record attribute old values.
    pub attribute_old_value: bool,
    /// Record character data old values.
    pub character_data_old_value: bool,
    /// Only these attribute local names (no namespace).
    pub attribute_filter: Option<Vec<String>>,
}

/// The kind of a mutation record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MutationType {
    /// `"attributes"`
    Attributes,
    /// `"characterData"`
    CharacterData,
    /// `"childList"`
    ChildList,
}

impl MutationType {
    /// The record's `type` string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Attributes => "attributes",
            Self::CharacterData => "characterData",
            Self::ChildList => "childList",
        }
    }
}

/// A `MutationRecord`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationRecord {
    /// `type`.
    pub kind: MutationType,
    /// `target`.
    pub target: NodeId,
    /// `addedNodes`.
    pub added_nodes: Vec<NodeId>,
    /// `removedNodes`.
    pub removed_nodes: Vec<NodeId>,
    /// `previousSibling`.
    pub previous_sibling: Option<NodeId>,
    /// `nextSibling`.
    pub next_sibling: Option<NodeId>,
    /// `attributeName`.
    pub attribute_name: Option<String>,
    /// `attributeNamespace`.
    pub attribute_namespace: Option<String>,
    /// `oldValue`.
    pub old_value: Option<String>,
}

/// A registration on a node's registered observer list.
#[derive(Debug, Clone)]
pub(crate) struct Registration {
    pub(crate) observer: ObserverId,
    pub(crate) options: ObserverOptions,
    /// For a transient registered observer: the node of the registration it came from.
    pub(crate) source: Option<NodeId>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ObserverData {
    pub(crate) records: Vec<MutationRecord>,
    pub(crate) nodes: Vec<NodeId>,
}

/// What *notify mutation observers* hands the host: the callbacks to invoke and the slots to
/// fire `slotchange` at, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MutationNotification {
    /// Observers whose callback must run, with their records.
    pub callbacks: Vec<(ObserverId, Vec<MutationRecord>)>,
    /// Slots that need a `slotchange` event (bubbles).
    pub slot_changes: Vec<NodeId>,
}

impl Dom {
    /// `new MutationObserver(callback)`.
    pub fn create_mutation_observer(&mut self) -> ObserverId {
        let id = ObserverId(self.next_observer);
        self.next_observer += 1;
        self.observers.insert(id, ObserverData::default());
        id
    }

    /// Forget an observer (the host garbage-collected it).
    pub fn release_mutation_observer(&mut self, observer: ObserverId) {
        self.disconnect_observer(observer);
        self.observers.remove(&observer);
    }

    /// `observe(target, options)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::Type`] for invalid option combinations.
    /// * [`DomError::StaleNode`] for a stale target or unknown observer.
    pub fn observe(
        &mut self,
        observer: ObserverId,
        target: NodeId,
        init: &ObserverInit,
    ) -> DomResult<()> {
        self.check(target)?;
        if !self.observers.contains_key(&observer) {
            return Err(DomError::StaleNode);
        }
        let mut attributes = init.attributes;
        let mut character_data = init.character_data;
        if (init.attribute_old_value.is_some() || init.attribute_filter.is_some())
            && attributes.is_none()
        {
            attributes = Some(true);
        }
        if init.character_data_old_value.is_some() && character_data.is_none() {
            character_data = Some(true);
        }
        let attributes = attributes.unwrap_or(false);
        let character_data = character_data.unwrap_or(false);
        if !init.child_list && !attributes && !character_data {
            return Err(DomError::Type(
                "one of childList, attributes or characterData must be true",
            ));
        }
        if init.attribute_old_value == Some(true) && !attributes {
            return Err(DomError::Type("attributeOldValue requires attributes"));
        }
        if init.attribute_filter.is_some() && !attributes {
            return Err(DomError::Type("attributeFilter requires attributes"));
        }
        if init.character_data_old_value == Some(true) && !character_data {
            return Err(DomError::Type(
                "characterDataOldValue requires characterData",
            ));
        }
        let options = ObserverOptions {
            child_list: init.child_list,
            attributes,
            character_data,
            subtree: init.subtree,
            attribute_old_value: init.attribute_old_value == Some(true),
            character_data_old_value: init.character_data_old_value == Some(true),
            attribute_filter: init.attribute_filter.clone(),
        };
        let existing = self.registrations.get(&target).and_then(|list| {
            list.iter()
                .position(|r| r.observer == observer && r.source.is_none())
        });
        if let Some(index) = existing {
            // Remove the transient registrations this registration created.
            let nodes = self
                .observers
                .get(&observer)
                .map(|o| o.nodes.clone())
                .unwrap_or_default();
            for node in nodes {
                if let Some(list) = self.registrations.get_mut(&node) {
                    list.retain(|r| !(r.observer == observer && r.source == Some(target)));
                }
            }
            if let Some(list) = self.registrations.get_mut(&target) {
                list[index].options = options;
            }
        } else {
            self.registrations
                .entry(target)
                .or_default()
                .push(Registration {
                    observer,
                    options,
                    source: None,
                });
            if let Some(data) = self.observers.get_mut(&observer)
                && !data.nodes.contains(&target)
            {
                data.nodes.push(target);
            }
        }
        Ok(())
    }

    /// `disconnect()`.
    pub fn disconnect_observer(&mut self, observer: ObserverId) {
        let Some(data) = self.observers.get_mut(&observer) else {
            return;
        };
        let nodes = std::mem::take(&mut data.nodes);
        data.records.clear();
        for node in nodes {
            if let Some(list) = self.registrations.get_mut(&node) {
                list.retain(|r| r.observer != observer);
                if list.is_empty() {
                    self.registrations.remove(&node);
                }
            }
        }
    }

    /// `takeRecords()`.
    pub fn take_records(&mut self, observer: ObserverId) -> Vec<MutationRecord> {
        self.observers
            .get_mut(&observer)
            .map(|o| std::mem::take(&mut o.records))
            .unwrap_or_default()
    }

    /// Whether a mutation observer microtask is queued (the host should run
    /// [`Dom::notify_mutation_observers`] at the next microtask checkpoint).
    #[must_use]
    pub const fn mutation_observer_microtask_queued(&self) -> bool {
        self.mutation_microtask_queued
    }

    /// *Notify mutation observers*: empty every record queue, drop transient registrations,
    /// and return the callbacks to invoke and the slots to fire `slotchange` at.
    pub fn notify_mutation_observers(&mut self) -> MutationNotification {
        self.mutation_microtask_queued = false;
        let mut notification = MutationNotification {
            slot_changes: std::mem::take(&mut self.signal_slots),
            ..MutationNotification::default()
        };
        let ids: Vec<ObserverId> = self.observers.keys().copied().collect();
        for id in ids {
            let Some(data) = self.observers.get_mut(&id) else {
                continue;
            };
            let (records, nodes) = (std::mem::take(&mut data.records), data.nodes.clone());
            for node in nodes {
                if let Some(list) = self.registrations.get_mut(&node) {
                    list.retain(|r| !(r.observer == id && r.source.is_some()));
                }
            }
            if !records.is_empty() {
                notification.callbacks.push((id, records));
            }
        }
        notification
    }

    pub(crate) const fn queue_mutation_microtask(&mut self) {
        self.mutation_microtask_queued = true;
    }

    /// Add transient registered observers to `node` for each subtree registration on
    /// `ancestors` (the removal step).
    pub(crate) fn add_transient_observers(&mut self, ancestors: &[NodeId], node: NodeId) {
        if self.registrations.is_empty() {
            return;
        }
        let mut transient = Vec::new();
        for &ancestor in ancestors {
            if let Some(list) = self.registrations.get(&ancestor) {
                for r in list {
                    if r.options.subtree {
                        transient.push(Registration {
                            observer: r.observer,
                            options: r.options.clone(),
                            source: Some(ancestor),
                        });
                    }
                }
            }
        }
        for r in transient {
            if let Some(data) = self.observers.get_mut(&r.observer)
                && !data.nodes.contains(&node)
            {
                data.nodes.push(node);
            }
            self.registrations.entry(node).or_default().push(r);
        }
    }

    /// *Queue a tree mutation record*.
    pub(crate) fn queue_tree_mutation_record(
        &mut self,
        target: NodeId,
        added: Vec<NodeId>,
        removed: Vec<NodeId>,
        previous: Option<NodeId>,
        next: Option<NodeId>,
    ) {
        if self.registrations.is_empty() || (added.is_empty() && removed.is_empty()) {
            return;
        }
        self.queue_mutation_record(MutationRecord {
            kind: MutationType::ChildList,
            target,
            added_nodes: added,
            removed_nodes: removed,
            previous_sibling: previous,
            next_sibling: next,
            attribute_name: None,
            attribute_namespace: None,
            old_value: None,
        });
    }

    pub(crate) fn queue_attribute_record(
        &mut self,
        target: NodeId,
        local: &str,
        namespace: Option<&str>,
        old_value: Option<&str>,
    ) {
        if self.registrations.is_empty() {
            return;
        }
        self.queue_mutation_record(MutationRecord {
            kind: MutationType::Attributes,
            target,
            added_nodes: Vec::new(),
            removed_nodes: Vec::new(),
            previous_sibling: None,
            next_sibling: None,
            attribute_name: Some(local.to_string()),
            attribute_namespace: namespace.map(str::to_string),
            old_value: old_value.map(str::to_string),
        });
    }

    pub(crate) fn queue_character_data_record(&mut self, target: NodeId, old_value: &str) {
        if self.registrations.is_empty() {
            return;
        }
        self.queue_mutation_record(MutationRecord {
            kind: MutationType::CharacterData,
            target,
            added_nodes: Vec::new(),
            removed_nodes: Vec::new(),
            previous_sibling: None,
            next_sibling: None,
            attribute_name: None,
            attribute_namespace: None,
            old_value: Some(old_value.to_string()),
        });
    }

    /// *Queue a mutation record*: deliver `record` to every interested observer, with the old
    /// value only for those that asked for it.
    #[allow(clippy::needless_pass_by_value)]
    // Each interested observer receives a clone; taking the record by value reads naturally
    // at the call sites, which build it inline.
    fn queue_mutation_record(&mut self, record: MutationRecord) {
        let mut interested: Vec<(ObserverId, bool)> = Vec::new();
        let target = record.target;
        let ancestors: Vec<NodeId> = self.inclusive_ancestors(target).collect();
        for node in ancestors {
            let Some(list) = self.registrations.get(&node) else {
                continue;
            };
            for r in list {
                let o = &r.options;
                if node != target && !o.subtree {
                    continue;
                }
                match record.kind {
                    MutationType::Attributes => {
                        if !o.attributes {
                            continue;
                        }
                        if let Some(filter) = &o.attribute_filter {
                            let name = record.attribute_name.as_deref().unwrap_or("");
                            if record.attribute_namespace.is_some()
                                || !filter.iter().any(|f| f == name)
                            {
                                continue;
                            }
                        }
                    }
                    MutationType::CharacterData => {
                        if !o.character_data {
                            continue;
                        }
                    }
                    MutationType::ChildList => {
                        if !o.child_list {
                            continue;
                        }
                    }
                }
                let wants_old = match record.kind {
                    MutationType::Attributes => o.attribute_old_value,
                    MutationType::CharacterData => o.character_data_old_value,
                    MutationType::ChildList => false,
                };
                match interested.iter_mut().find(|(id, _)| *id == r.observer) {
                    Some(entry) => entry.1 |= wants_old,
                    None => interested.push((r.observer, wants_old)),
                }
            }
        }
        if interested.is_empty() {
            return;
        }
        for (observer, wants_old) in interested {
            let mut copy = record.clone();
            if !wants_old {
                copy.old_value = None;
            }
            if let Some(data) = self.observers.get_mut(&observer) {
                data.records.push(copy);
            }
        }
        self.queue_mutation_microtask();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> (Dom, NodeId, NodeId) {
        let mut dom = Dom::new();
        let doc = dom.document();
        let root = dom.create_element(doc, "div").unwrap();
        dom.append_child(doc, root).unwrap();
        let child = dom.create_element(doc, "p").unwrap();
        dom.append_child(root, child).unwrap();
        (dom, root, child)
    }

    #[test]
    fn option_validation() {
        let (mut dom, root, _) = tree();
        let mo = dom.create_mutation_observer();
        assert!(matches!(
            dom.observe(mo, root, &ObserverInit::default()),
            Err(DomError::Type(_))
        ));
        let bad = ObserverInit {
            attributes: Some(false),
            attribute_old_value: Some(true),
            ..ObserverInit::default()
        };
        assert!(matches!(
            dom.observe(mo, root, &bad),
            Err(DomError::Type(_))
        ));
        // attributeOldValue alone implies attributes.
        let implied = ObserverInit {
            attribute_old_value: Some(true),
            ..ObserverInit::default()
        };
        assert!(dom.observe(mo, root, &implied).is_ok());
    }

    #[test]
    fn child_list_attributes_and_character_data() {
        let (mut dom, root, child) = tree();
        let doc = dom.document();
        let mo = dom.create_mutation_observer();
        dom.observe(
            mo,
            root,
            &ObserverInit {
                child_list: true,
                attributes: Some(true),
                attribute_old_value: Some(true),
                character_data: Some(true),
                character_data_old_value: Some(true),
                subtree: true,
                ..ObserverInit::default()
            },
        )
        .unwrap();
        let text = dom.create_text(doc, "a");
        dom.append_child(child, text).unwrap();
        dom.set_attribute(child, "title", "x").unwrap();
        dom.set_attribute(child, "title", "y").unwrap();
        dom.set_data(text, "b");
        assert!(dom.mutation_observer_microtask_queued());
        let records = dom.take_records(mo);
        assert_eq!(records.len(), 4);
        assert_eq!(records[0].kind, MutationType::ChildList);
        assert_eq!(records[0].added_nodes, vec![text]);
        assert_eq!(records[1].old_value, None);
        assert_eq!(records[2].old_value.as_deref(), Some("x"));
        assert_eq!(records[3].kind, MutationType::CharacterData);
        assert_eq!(records[3].old_value.as_deref(), Some("a"));
        assert_eq!(dom.take_records(mo).len(), 0);
    }

    #[test]
    fn attribute_filter_and_no_subtree() {
        let (mut dom, root, child) = tree();
        let mo = dom.create_mutation_observer();
        dom.observe(
            mo,
            root,
            &ObserverInit {
                attribute_filter: Some(vec!["a".to_string()]),
                ..ObserverInit::default()
            },
        )
        .unwrap();
        dom.set_attribute(root, "b", "1").unwrap();
        dom.set_attribute(root, "a", "1").unwrap();
        dom.set_attribute(child, "a", "1").unwrap();
        let records = dom.take_records(mo);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].attribute_name.as_deref(), Some("a"));
    }

    #[test]
    fn transient_observers_see_removed_subtrees_until_notify() {
        let (mut dom, root, child) = tree();
        let doc = dom.document();
        let mo = dom.create_mutation_observer();
        dom.observe(
            mo,
            root,
            &ObserverInit {
                attributes: Some(true),
                subtree: true,
                ..ObserverInit::default()
            },
        )
        .unwrap();
        dom.remove(child);
        dom.set_attribute(child, "x", "1").unwrap();
        let notification = dom.notify_mutation_observers();
        assert_eq!(notification.callbacks.len(), 1);
        assert_eq!(notification.callbacks[0].1.len(), 1);
        dom.set_attribute(child, "x", "2").unwrap();
        assert_eq!(dom.take_records(mo).len(), 0);
        let _ = doc;
    }

    #[test]
    fn disconnect_clears() {
        let (mut dom, root, _) = tree();
        let mo = dom.create_mutation_observer();
        dom.observe(
            mo,
            root,
            &ObserverInit {
                attributes: Some(true),
                ..ObserverInit::default()
            },
        )
        .unwrap();
        dom.set_attribute(root, "x", "1").unwrap();
        dom.disconnect_observer(mo);
        assert_eq!(dom.take_records(mo).len(), 0);
        dom.set_attribute(root, "x", "2").unwrap();
        assert_eq!(dom.take_records(mo).len(), 0);
    }

    #[test]
    fn replace_child_queues_one_record() {
        let (mut dom, root, child) = tree();
        let doc = dom.document();
        let mo = dom.create_mutation_observer();
        dom.observe(
            mo,
            root,
            &ObserverInit {
                child_list: true,
                ..ObserverInit::default()
            },
        )
        .unwrap();
        let new = dom.create_element(doc, "span").unwrap();
        dom.replace_child(root, new, child).unwrap();
        let records = dom.take_records(mo);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].added_nodes, vec![new]);
        assert_eq!(records[0].removed_nodes, vec![child]);
    }
}
