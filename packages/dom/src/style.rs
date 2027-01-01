//! The bridge to `bmux_css`.
//!
//! [`ElementRef`] implements `selectors::Element` and
//! `stylist::StyledElement`, element state flags are computed from attributes, form state and
//! host-set user-action flags, and mutations queue [`Invalidation`]s that
//! [`Dom::flush_invalidations`] turns into dirty bits and restyle hints with the stylist's
//! invalidation maps.

use std::cell::{Cell, OnceCell};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bmux_css::properties::PropertyDeclarationBlock;
use bmux_css::selectors::{Element, ElementState, QuirksMode as CssQuirks};
use bmux_css::stylist::{
    Change, Former, RestyleHint, SiblingReach, StyleMap, StyledElement, Stylist, Subjects,
};

use crate::dom::Dom;
use crate::names;
use crate::node::{Atom, NodeData, NodeFlags, NodeId, Ns, QuirksMode};

/// A pending style invalidation recorded by a mutation of a connected node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invalidation {
    /// A subtree was inserted (it needs styling, and its parent's child list changed).
    Inserted(NodeId),
    /// This node's child list (or a child text node's data) changed.
    ChildrenChanged(NodeId),
    /// A connected child was removed from `parent`; `prev` and `next` were its siblings.
    Removed {
        /// The removed node.
        node: NodeId,
        /// The parent it was removed from.
        parent: NodeId,
        /// Its previous sibling then.
        prev: Option<NodeId>,
        /// Its next sibling then.
        next: Option<NodeId>,
    },
    /// An attribute (by local name) changed.
    Attribute(NodeId, Atom),
    /// The id changed.
    Id {
        /// The element.
        node: NodeId,
        /// The old id.
        old: Option<String>,
        /// The new id.
        new: Option<String>,
    },
    /// The class attribute changed.
    Class {
        /// The element.
        node: NodeId,
        /// The old value.
        old: String,
        /// The new value.
        new: String,
    },
    /// State flags flipped.
    State {
        /// The element.
        node: NodeId,
        /// The flags that changed.
        changed: ElementState,
    },
}

/// Removed nodes [`Dom::take_removed`] lists before giving up.
const REMOVED_LIMIT: usize = 4096;

/// One change to a parent's child list, for precise sibling invalidation.
#[derive(Debug, Clone, Copy)]
enum ChildChange {
    /// A child was inserted.
    Inserted(NodeId),
    /// A child was removed from between these siblings.
    Removed {
        node: NodeId,
        prev: Option<NodeId>,
        next: Option<NodeId>,
    },
}

/// The restyle hints a style engine derives from its selectors. `bmux_css::Stylist`
/// implements it; [`ConservativeHints`] restyles everything a change could touch.
pub trait InvalidationHints {
    /// The hint for a class change.
    fn hint_for_class_change(&self, old: &[&str], new: &[&str]) -> RestyleHint;
    /// The hint for an id change.
    fn hint_for_id(&self, id: &str) -> RestyleHint;
    /// The hint for an attribute change.
    fn hint_for_attribute(&self, local_name: &str) -> RestyleHint;
    /// The hint for a state change.
    fn hint_for_state(&self, changed: ElementState) -> RestyleHint;
    /// The hint for the parent of a child list change.
    fn hint_for_children_changed(&self) -> RestyleHint;
    /// The hint for the parent of a child list change whose element children (after the
    /// change) have these ASCII-lowercase local names. The default ignores them.
    fn hint_for_children_changed_among(&self, children: &[&str]) -> RestyleHint {
        let _ = children;
        self.hint_for_children_changed()
    }
    /// The precise invalidation for a child list change (see
    /// `bmux_css::Stylist::children_changed_reach`): the parent's own hint, which siblings
    /// of the inserted and removed children to restyle, and with what hint. `None` (the
    /// default) restyles every child with [`Self::hint_for_children_changed_among`].
    fn children_changed_reach(
        &self,
        children: &[&str],
    ) -> Option<(RestyleHint, SiblingReach, RestyleHint)> {
        let _ = children;
        None
    }

    /// The hint for an element that got its first child or lost its last, which
    /// [`Self::children_changed_reach`] leaves out.
    fn hint_for_emptied(&self) -> RestyleHint {
        RestyleHint::NONE
    }

    /// The rules that a change can make match other elements differently, which are added to
    /// `rules`. Whether these are all (the default says that they are not known).
    fn rules_beyond(&self, change: Change<'_>, rules: &mut Vec<u32>) -> bool {
        let _ = (change, rules);
        false
    }

    /// What elements have to be like for these rules to be about them. `None` when any
    /// element can be.
    fn subjects(&self, rules: &[u32]) -> Option<Subjects> {
        let _ = rules;
        None
    }

    /// Notes for `subjects` what the element that changed had before `change`.
    fn note_lost(&self, subjects: &mut Subjects, change: Change<'_>) {
        let _ = (subjects, change);
    }

    /// Keeps those of `rules` that `element`, which changed, can be about, with what the elements
    /// that changed had before (see `bmux_css::Stylist::keep_rules_about`). The default keeps
    /// all.
    fn keep_rules_about<'a>(
        &self,
        rules: &mut Vec<u32>,
        element: &ElementRef<'_>,
        former: &dyn Fn(NodeId) -> Option<&'a Former>,
        is_beside: bool,
    ) {
        let _ = (rules, element, former, is_beside);
    }

    /// Whether `element` is like that, when `changed` is the element that changed.
    fn is_subject(&self, element: &ElementRef<'_>, subjects: &Subjects, changed: NodeId) -> bool {
        let _ = (element, subjects, changed);
        true
    }

    /// Whether [`Self::children_changed_reach`] and
    /// [`Self::hint_for_children_changed_among`] read the children's names (`false` lets
    /// a child list change of a wide parent skip listing them). The default, `true`.
    fn children_changed_reads_names(&self) -> bool {
        true
    }
}

impl InvalidationHints for Stylist {
    fn rules_beyond(&self, change: Change<'_>, rules: &mut Vec<u32>) -> bool {
        Self::rules_beyond(self, change, rules)
    }

    fn subjects(&self, rules: &[u32]) -> Option<Subjects> {
        Self::subjects(self, rules)
    }

    fn keep_rules_about<'a>(
        &self,
        rules: &mut Vec<u32>,
        element: &ElementRef<'_>,
        former: &dyn Fn(NodeId) -> Option<&'a Former>,
        is_beside: bool,
    ) {
        let former = |element: &ElementRef<'_>| former(element.id());
        Self::keep_rules_about(self, rules, element, &former, is_beside);
    }

    fn note_lost(&self, subjects: &mut Subjects, change: Change<'_>) {
        Self::note_lost(self, subjects, change);
    }

    fn is_subject(&self, element: &ElementRef<'_>, subjects: &Subjects, changed: NodeId) -> bool {
        Self::is_subject(self, element, subjects, &|element| element.id() == changed)
    }

    fn hint_for_emptied(&self) -> RestyleHint {
        Self::hint_for_emptied(self)
    }

    fn children_changed_reads_names(&self) -> bool {
        Self::children_changed_reads_names(self)
    }

    fn children_changed_reach(
        &self,
        children: &[&str],
    ) -> Option<(RestyleHint, SiblingReach, RestyleHint)> {
        Self::children_changed_reach(self, children)
    }

    fn hint_for_class_change(&self, old: &[&str], new: &[&str]) -> RestyleHint {
        Self::hint_for_class_change(self, old, new)
    }

    fn hint_for_id(&self, id: &str) -> RestyleHint {
        Self::hint_for_id(self, id)
    }

    fn hint_for_attribute(&self, local_name: &str) -> RestyleHint {
        Self::hint_for_attribute(self, local_name)
    }

    fn hint_for_state(&self, changed: ElementState) -> RestyleHint {
        Self::hint_for_state(self, changed)
    }

    fn hint_for_children_changed(&self) -> RestyleHint {
        Self::hint_for_children_changed(self)
    }

    fn hint_for_children_changed_among(&self, children: &[&str]) -> RestyleHint {
        Self::hint_for_children_changed_among(self, children)
    }
}

/// Hints that assume every selector could depend on every change.
#[derive(Debug, Clone, Copy, Default)]
pub struct ConservativeHints;

const ALL: RestyleHint =
    RestyleHint(RestyleHint::SELF.0 | RestyleHint::DESCENDANTS.0 | RestyleHint::LATER_SIBLINGS.0);

impl InvalidationHints for ConservativeHints {
    fn hint_for_class_change(&self, _: &[&str], _: &[&str]) -> RestyleHint {
        ALL
    }

    fn hint_for_id(&self, _: &str) -> RestyleHint {
        ALL
    }

    fn hint_for_attribute(&self, _: &str) -> RestyleHint {
        ALL
    }

    fn hint_for_state(&self, _: ElementState) -> RestyleHint {
        ALL
    }

    fn hint_for_children_changed(&self) -> RestyleHint {
        ALL
    }
}

/// An element as `bmux_css` sees it.
#[derive(Debug, Clone, Copy)]
pub struct ElementRef<'a> {
    dom: &'a Dom,
    id: NodeId,
}

impl PartialEq for ElementRef<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl<'a> ElementRef<'a> {
    /// The element `id` of `dom` (`None` when it is not a live element).
    #[must_use]
    pub fn new(dom: &'a Dom, id: NodeId) -> Option<Self> {
        dom.get(id)?.is_element().then_some(Self { dom, id })
    }

    /// The node id.
    #[must_use]
    pub const fn id(&self) -> NodeId {
        self.id
    }

    /// The DOM.
    #[must_use]
    pub const fn dom(&self) -> &'a Dom {
        self.dom
    }

    fn wrap(&self, id: Option<NodeId>) -> Option<Self> {
        let dom = self.dom;
        id.map(|id| Self { dom, id })
    }
}

impl Element for ElementRef<'_> {
    fn memo_key(&self) -> Option<u64> {
        Some(self.id.to_bits())
    }

    fn parent_element(&self) -> Option<Self> {
        self.wrap(self.dom.parent_element(self.id))
    }

    fn prev_sibling_element(&self) -> Option<Self> {
        self.wrap(self.dom.previous_element_sibling(self.id))
    }

    fn next_sibling_element(&self) -> Option<Self> {
        self.wrap(self.dom.next_element_sibling(self.id))
    }

    fn first_child_element(&self) -> Option<Self> {
        self.wrap(self.dom.first_element_child(self.id))
    }

    fn local_name(&self) -> &str {
        self.dom.local_name(self.id).unwrap_or("")
    }

    fn namespace(&self) -> &str {
        self.dom
            .element_data(self.id)
            .map_or("", |d| d.name.ns.url(&self.dom.atoms))
    }

    fn id(&self) -> Option<&str> {
        self.dom
            .element_data(self.id)
            .and_then(|d| d.id)
            .map(|a| self.dom.atom(a))
    }

    fn has_class(&self, class: &str, case_sensitive: bool) -> bool {
        let Some(data) = self.dom.element_data(self.id) else {
            return false;
        };
        if case_sensitive {
            // (An element has few classes, and most are of another length: that is less to
            // compare than the search for the atom would.)
            return data.classes.iter().any(|&c| self.dom.atom(c) == class);
        }
        data.classes
            .iter()
            .any(|&c| self.dom.atom(c).eq_ignore_ascii_case(class))
    }

    fn for_each_class(&self, f: &mut dyn FnMut(&str)) {
        if let Some(data) = self.dom.element_data(self.id) {
            for &c in &data.classes {
                f(self.dom.atom(c));
            }
        }
    }

    fn for_each_attribute_name(&self, f: &mut dyn FnMut(&str)) {
        if let Some(data) = self.dom.element_data(self.id) {
            for attribute in &data.attrs {
                f(self.dom.atom(attribute.name.local));
            }
        }
    }

    fn attribute(&self, namespace: Option<&str>, local_name: &str) -> Option<&str> {
        let data = self.dom.element_data(self.id)?;
        // (As in `has_class`: without a search for the atom.)
        let local = (data.attrs.iter())
            .map(|a| a.name.local)
            .find(|&local| self.dom.atom(local) == local_name)?;
        let ns = match namespace {
            None => None,
            Some(url) => Some(Ns::lookup_url(url, &self.dom.atoms)?),
        };
        data.attrs
            .iter()
            .find(|a| a.name.local == local && ns.is_none_or(|ns| a.name.ns == ns))
            .map(|a| a.value.as_str())
    }

    fn state(&self) -> ElementState {
        self.dom.element_state(self.id)
    }

    fn is_in_state(&self, flags: ElementState) -> bool {
        self.dom.state_among(self.id, flags).contains(flags)
    }

    fn is_html_element_in_html_document(&self) -> bool {
        self.dom.is_html_namespace(self.id) && self.dom.in_html_document(self.id)
    }

    fn is_empty(&self) -> bool {
        self.dom
            .children(self.id)
            .all(|c| match &self.dom.node(c).data {
                NodeData::Element(_) => false,
                NodeData::Text(t) | NodeData::CData(t) => t.is_empty(),
                _ => true,
            })
    }

    fn is_root(&self) -> bool {
        self.dom
            .parent(self.id)
            .is_some_and(|p| self.dom.node(p).is_document())
    }
}

impl StyledElement for ElementRef<'_> {
    fn opaque_id(&self) -> u64 {
        self.id.to_bits()
    }

    fn subtree_needs_restyle(&self) -> bool {
        self.dom.subtree_needs_restyle(self.id)
    }

    fn style_attribute(&self) -> Option<Arc<PropertyDeclarationBlock>> {
        self.dom.element_data(self.id).and_then(|d| d.style.clone())
    }
}

/// States that take a look at the values of controls.
const VALIDITY: ElementState = ElementState(
    ElementState::VALID.0
        | ElementState::INVALID.0
        | ElementState::USER_VALID.0
        | ElementState::USER_INVALID.0,
);

/// States that are noted at the element. (What hovers is asked of most.)
const NOTED: ElementState = ElementState(
    ElementState::HOVER.0
        | ElementState::ACTIVE.0
        | ElementState::FOCUS.0
        | ElementState::FOCUS_WITHIN.0
        | ElementState::FOCUS_VISIBLE.0
        | ElementState::DEFINED.0,
);

impl Dom {
    /// The element `id` as a `bmux_css` element.
    #[must_use]
    pub fn element_ref(&self, id: NodeId) -> Option<ElementRef<'_>> {
        ElementRef::new(self, id)
    }

    /// The `bmux_css` quirks mode of `node`'s document.
    #[must_use]
    pub fn css_quirks_mode(&self, node: NodeId) -> CssQuirks {
        match self
            .document_data(self.node(node).owner)
            .map_or(QuirksMode::NoQuirks, |d| d.quirks_mode)
        {
            QuirksMode::NoQuirks => CssQuirks::NoQuirks,
            QuirksMode::LimitedQuirks => CssQuirks::LimitedQuirks,
            QuirksMode::Quirks => CssQuirks::Quirks,
        }
    }

    /// The selector-visible state of an element: host-set user-action flags plus the form,
    /// link and definition states computed from the DOM.
    #[must_use]
    pub fn element_state(&self, element: NodeId) -> ElementState {
        self.state_among(element, ElementState(u32::MAX))
    }

    /// Those of the `wanted` states that an element has (and maybe others): what takes a walk
    /// over the document is found only if it is wanted.
    fn state_among(&self, element: NodeId, wanted: ElementState) -> ElementState {
        let wants = |flags: ElementState| wanted.0 & flags.0 != 0;
        let Some(data) = self.element_data(element) else {
            return ElementState::EMPTY;
        };
        let mut state = data.user_state.0;
        let mut add = |flag: ElementState| state |= flag.0;
        if data.defined {
            add(ElementState::DEFINED);
        }
        if NOTED.contains(wanted) {
            return ElementState(state);
        }
        if data.name.ns != Ns::Html {
            add(ElementState::READ_ONLY);
            return ElementState(state);
        }
        let local = self.atom(data.name.local);
        let form_control = matches!(
            local,
            "button" | "input" | "select" | "textarea" | "fieldset" | "optgroup" | "option"
        );
        if form_control {
            if self.is_actually_disabled(element) {
                add(ElementState::DISABLED);
            } else {
                add(ElementState::ENABLED);
            }
        }
        // (It may depend on all that the element is in.)
        if wants(ElementState::READ_WRITE.union(ElementState::READ_ONLY)) {
            add(if self.is_read_write(element) {
                ElementState::READ_WRITE
            } else {
                ElementState::READ_ONLY
            });
        }
        match local {
            "input" => {
                self.add_input_states(element, &wants, &mut state);
                self.add_requirement(element, &mut state);
                if wants(VALIDITY) {
                    self.add_validity_states(element, &mut state);
                }
            }
            "textarea" => {
                self.add_requirement(element, &mut state);
                if wants(VALIDITY) {
                    self.add_validity_states(element, &mut state);
                }
                if self.placeholder_shown(element) {
                    state |= ElementState::PLACEHOLDER_SHOWN.0;
                }
            }
            "select" => {
                self.add_requirement(element, &mut state);
                if wants(VALIDITY) {
                    self.add_validity_states(element, &mut state);
                }
            }
            "option" => {
                if self.selectedness(element) {
                    add(ElementState::CHECKED);
                }
                if self.has_attr(element, "selected") {
                    add(ElementState::DEFAULT);
                }
            }
            "button" => {
                if wants(ElementState::DEFAULT) && self.is_default_button(element) {
                    add(ElementState::DEFAULT);
                }
            }
            "progress" => {
                if !self.has_attr(element, "value") {
                    add(ElementState::INDETERMINATE);
                }
            }
            "details" | "dialog" => {
                if self.has_attr(element, "open") {
                    add(ElementState::OPEN);
                }
            }
            "form" | "fieldset" if wants(VALIDITY) => {
                let invalid = self.descendants(element).any(|d| {
                    self.element_data(d).is_some_and(|e| e.form.is_some())
                        && !self.is_html_element(d, "option")
                        && self.is_invalid(d)
                });
                state |= if invalid {
                    ElementState::INVALID.0
                } else {
                    ElementState::VALID.0
                };
            }
            _ => {}
        }
        ElementState(state)
    }

    fn add_input_states(
        &self,
        element: NodeId,
        wants: &dyn Fn(ElementState) -> bool,
        state: &mut u32,
    ) {
        let mut add = |flag: ElementState| *state |= flag.0;
        let kind = self.input_type(element);
        let checkable = matches!(kind.as_str(), "checkbox" | "radio");
        if checkable && self.checkedness(element) {
            add(ElementState::CHECKED);
        }
        if checkable && self.has_attr(element, "checked") {
            add(ElementState::DEFAULT);
        }
        if kind == "checkbox" && self.indeterminate(element) {
            add(ElementState::INDETERMINATE);
        }
        if kind == "radio"
            && wants(ElementState::INDETERMINATE)
            && !self
                .radio_group(element)
                .iter()
                .any(|&r| self.checkedness(r))
        {
            add(ElementState::INDETERMINATE);
        }
        if matches!(kind.as_str(), "submit" | "image")
            && wants(ElementState::DEFAULT)
            && self.is_default_button(element)
        {
            add(ElementState::DEFAULT);
        }
        if self.placeholder_shown(element) {
            add(ElementState::PLACEHOLDER_SHOWN);
        }
        if self.has_range_limitations(element) {
            add(if self.is_out_of_range(element) {
                ElementState::OUT_OF_RANGE
            } else {
                ElementState::IN_RANGE
            });
        }
    }

    fn add_validity_states(&self, element: NodeId, state: &mut u32) {
        let invalid = self.is_invalid(element);
        *state |= if invalid {
            ElementState::INVALID.0
        } else {
            ElementState::VALID.0
        };
        if self
            .element_data(element)
            .and_then(|d| d.form.as_deref())
            .is_some_and(|f| f.user_interacted)
        {
            *state |= if invalid {
                ElementState::USER_INVALID.0
            } else {
                ElementState::USER_VALID.0
            };
        }
    }

    fn add_requirement(&self, element: NodeId, state: &mut u32) {
        let required = self.has_attr(element, "required");
        *state |= if required {
            ElementState::REQUIRED.0
        } else {
            ElementState::OPTIONAL.0
        };
    }

    fn is_default_button(&self, element: NodeId) -> bool {
        // (Asked first: finding the form's first one can take a walk over the document.)
        if !self.is_submit_button(element) {
            return false;
        }
        let Some(form) = self.form_owner(element) else {
            return false;
        };
        let root = self.root(form);
        self.descendants(root)
            .find(|&d| self.is_submit_button(d) && self.form_owner(d) == Some(form))
            == Some(element)
    }

    fn is_submit_button(&self, element: NodeId) -> bool {
        (self.is_html_element(element, "button")
            && self.attr(element, "type").is_none_or(|t| {
                names::trim_ascii_whitespace(t).eq_ignore_ascii_case("submit")
                    || !matches!(t.to_ascii_lowercase().as_str(), "reset" | "button")
            }))
            || (self.is_html_element(element, "input")
                && matches!(self.input_type(element).as_str(), "submit" | "image"))
    }

    // ----- Dirty bits -------------------------------------------------------------------

    /// Mark `node` as needing layout and its shadow-including ancestors as having dirty
    /// descendants.
    pub(crate) fn mark_layout_dirty(&mut self, node: NodeId) {
        // A node already marked since the last clear is listed already.
        if !self.node(node).flags.contains(NodeFlags::LAYOUT_DIRTY) {
            note_marked(&mut self.layout_marked, node);
        }
        self.node_mut(node).flags.set(NodeFlags::LAYOUT_DIRTY, true);
        let mut current = self.shadow_including_parent(node);
        while let Some(n) = current {
            let flags = &mut self.node_mut(n).flags;
            if flags.contains(NodeFlags::DESCENDANT_LAYOUT_DIRTY) {
                break;
            }
            flags.set(NodeFlags::DESCENDANT_LAYOUT_DIRTY, true);
            current = self.shadow_including_parent(n);
        }
    }

    /// Mark a node whose (flat tree) children changed as needing layout.
    pub(crate) fn mark_children_dirty(&mut self, node: NodeId) {
        self.node_mut(node)
            .flags
            .set(NodeFlags::CHILDREN_DIRTY, true);
        self.mark_layout_dirty(node);
    }

    /// Mark an element whose attributes changed as needing layout.
    pub(crate) fn mark_attributes_dirty(&mut self, element: NodeId) {
        self.node_mut(element)
            .flags
            .set(NodeFlags::ATTRIBUTES_DIRTY, true);
        self.mark_layout_dirty(element);
    }

    /// Mark `node` (and with `subtree` its descendants) for restyling. Layout learns of
    /// style changes from the restyle itself, so this leaves the layout bits alone.
    pub(crate) fn mark_style_dirty(&mut self, node: NodeId, subtree: bool) {
        if !self.node(node).flags.contains(NodeFlags::STYLE_DIRTY) {
            note_marked(&mut self.style_marked, node);
        }
        let flags = &mut self.node_mut(node).flags;
        flags.set(NodeFlags::STYLE_DIRTY, true);
        if subtree {
            flags.set(NodeFlags::SUBTREE_STYLE_DIRTY, true);
        }
        let mut current = self.shadow_including_parent(node);
        self.mark_way_to_slot(node);
        while let Some(n) = current {
            let flags = &mut self.node_mut(n).flags;
            if flags.contains(NodeFlags::DESCENDANT_STYLE_DIRTY) {
                break;
            }
            flags.set(NodeFlags::DESCENDANT_STYLE_DIRTY, true);
            self.mark_way_to_slot(n);
            current = self.shadow_including_parent(n);
        }
    }

    /// Marks what is around the slot of `node`, if it has one: a restyle comes to `node` by it.
    fn mark_way_to_slot(&mut self, node: NodeId) {
        if !self.flat_tree_used {
            return;
        }
        let mut slots: Vec<NodeId> = self.assigned_slot_of(node).into_iter().collect();
        while let Some(slot) = slots.pop() {
            note_marked(&mut self.style_marked, slot);
            let mut at = Some(slot);
            while let Some(n) = at {
                let flags = &mut self.node_mut(n).flags;
                if flags.contains(NodeFlags::DESCENDANT_STYLE_DIRTY) {
                    break;
                }
                flags.set(NodeFlags::DESCENDANT_STYLE_DIRTY, true);
                // (What is around it can be slotted as well.)
                slots.extend(self.assigned_slot_of(n));
                at = self.shadow_including_parent(n);
            }
        }
    }

    /// Have the element `node` restyled next time, for something else than a change of the
    /// tree (rules that came or went). The [`StyleMap`] has to be told too.
    ///
    /// With `subtree`, everything in it is restyled.
    pub fn mark_for_restyle(&mut self, node: NodeId, subtree: bool) {
        if self.is_alive(node) {
            self.mark_style_dirty(node, subtree);
        }
    }

    /// Whether `node` or a shadow-including descendant is marked for restyling (its own
    /// dirty bits; a slot always counts, as its assigned nodes are marked through their
    /// host).
    #[must_use]
    pub fn subtree_needs_restyle(&self, node: NodeId) -> bool {
        let flags = self.node(node).flags;
        flags.0
            & (NodeFlags::STYLE_DIRTY.0
                | NodeFlags::SUBTREE_STYLE_DIRTY.0
                | NodeFlags::DESCENDANT_STYLE_DIRTY.0
                | NodeFlags::LATER_SIBLINGS_DIRTY.0)
            != 0
            || self.is_slot(node)
    }

    /// A node's dirty flags.
    #[must_use]
    pub fn dirty_flags(&self, node: NodeId) -> NodeFlags {
        self.node(node).flags
    }

    /// Whether `node` (or, with `SUBTREE_STYLE_DIRTY`, an ancestor) needs restyle.
    #[must_use]
    pub fn needs_restyle(&self, node: NodeId) -> bool {
        if self.node(node).flags.contains(NodeFlags::STYLE_DIRTY) {
            return true;
        }
        let mut current = self.shadow_including_parent(node);
        while let Some(n) = current {
            if self.node(n).flags.contains(NodeFlags::SUBTREE_STYLE_DIRTY) {
                return true;
            }
            current = self.shadow_including_parent(n);
        }
        false
    }

    /// Whether anything under `root` (inclusive) needs restyle.
    #[must_use]
    pub fn has_style_dirt(&self, root: NodeId) -> bool {
        self.node(root).flags.intersects(NodeFlags(
            NodeFlags::STYLE_DIRTY.0
                | NodeFlags::SUBTREE_STYLE_DIRTY.0
                | NodeFlags::DESCENDANT_STYLE_DIRTY.0,
        ))
    }

    /// Whether anything under `root` (inclusive) needs layout.
    #[must_use]
    pub fn has_layout_dirt(&self, root: NodeId) -> bool {
        self.node(root).flags.intersects(NodeFlags(
            NodeFlags::LAYOUT_DIRTY.0 | NodeFlags::DESCENDANT_LAYOUT_DIRTY.0,
        ))
    }

    /// Clear `mask` in `root`'s shadow-including subtree, visiting only nodes whose `path`
    /// bits say something below them carries a flag of `mask`.
    fn clear_flags(&mut self, root: NodeId, mask: u16, path: u16) {
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            let Some(n) = self.get(node) else {
                continue;
            };
            let descend = n.flags.0 & path != 0;
            self.node_mut(node).flags.0 &= !mask;
            if !descend {
                continue;
            }
            stack.extend(self.children(node));
            if let Some(shadow) = self.shadow_root(node) {
                stack.push(shadow);
            }
        }
    }

    /// Clear the style dirty bits of `root`'s shadow-including subtree (after a restyle).
    pub fn clear_style_dirty(&mut self, root: NodeId) {
        let mask = NodeFlags::STYLE_DIRTY.0
            | NodeFlags::SUBTREE_STYLE_DIRTY.0
            | NodeFlags::DESCENDANT_STYLE_DIRTY.0
            | NodeFlags::LATER_SIBLINGS_DIRTY.0;
        if root == self.document()
            && let Some(marked) = self.style_marked.replace(Vec::new())
        {
            self.clear_marked(&marked, mask);
            return;
        }
        self.clear_flags(
            root,
            mask,
            NodeFlags::SUBTREE_STYLE_DIRTY.0 | NodeFlags::DESCENDANT_STYLE_DIRTY.0,
        );
        if root == self.document() {
            self.style_marked = Some(Vec::new());
        }
    }

    /// Clear the layout dirty bits of `root`'s shadow-including subtree (after a layout).
    pub fn clear_layout_dirty(&mut self, root: NodeId) {
        let mask = NodeFlags::LAYOUT_DIRTY.0
            | NodeFlags::DESCENDANT_LAYOUT_DIRTY.0
            | NodeFlags::ATTRIBUTES_DIRTY.0
            | NodeFlags::CHILDREN_DIRTY.0;
        if root == self.document()
            && let Some(marked) = self.layout_marked.replace(Vec::new())
        {
            self.clear_marked(&marked, mask);
            return;
        }
        self.clear_flags(root, mask, NodeFlags::DESCENDANT_LAYOUT_DIRTY.0);
        if root == self.document() {
            self.layout_marked = Some(Vec::new());
        }
    }

    /// Clear `mask` on the marked nodes and their shadow-including ancestors: every node
    /// carrying a bit of `mask` is one of them or an ancestor of one (marking sets the
    /// descendant bits up the ancestors, and parents of removed nodes are marked too).
    /// An ancestor already clear was cleared with its own ancestors by an earlier walk.
    fn clear_marked(&mut self, marked: &[NodeId], mask: u16) {
        for &node in marked {
            let mut at = Some(node);
            while let Some(current) = at {
                let Some(n) = self.get(current) else {
                    break;
                };
                if n.flags.0 & mask == 0 && current != node {
                    break;
                }
                self.node_mut(current).flags.0 &= !mask;
                at = self.shadow_including_parent(current);
            }
        }
    }

    /// The element children of `parent` whose subtrees hold a node marked for restyling
    /// (a restyle that does not force `parent`'s children visits only these), or `None`
    /// when that is not known without visiting every child: many marks, or a flat tree
    /// that differs from the node tree (shadow trees, slots).
    #[must_use]
    pub fn style_dirty_children(&self, parent: NodeId) -> Option<Vec<NodeId>> {
        if self.flat_tree_used {
            return None;
        }
        let marked = self.style_marked.as_ref()?;
        if marked.len() > DIRTY_CHILDREN_MARKS {
            return None;
        }
        let mut out: Vec<NodeId> = Vec::new();
        for &node in marked {
            let mut at = node;
            while let Some(up) = self.get(at).and_then(|n| n.parent) {
                if up == parent {
                    if self.node(at).is_element() && !out.contains(&at) {
                        out.push(at);
                    }
                    break;
                }
                at = up;
            }
        }
        Some(out)
    }

    /// The nodes of `root`'s shadow-including subtree marked as needing layout, found from
    /// the marks since the last clear for the document (in mark order), else by following
    /// the descendant bits (only dirty paths are visited, in tree order).
    #[must_use]
    pub fn layout_dirty_nodes(&self, root: NodeId) -> Vec<NodeId> {
        if root == self.document()
            && let Some(marked) = &self.layout_marked
        {
            // The marked nodes still dirty and in the document (in mark order).
            let mut seen = std::collections::BTreeSet::new();
            return marked
                .iter()
                .copied()
                .filter(|&node| {
                    self.get(node).is_some_and(|n| {
                        n.flags.contains(NodeFlags::LAYOUT_DIRTY)
                            && n.flags.contains(NodeFlags::CONNECTED)
                            && n.owner == root
                    }) && seen.insert(node)
                })
                .collect();
        }
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            let Some(n) = self.get(node) else {
                continue;
            };
            if n.flags.contains(NodeFlags::LAYOUT_DIRTY) {
                out.push(node);
            }
            if !n.flags.contains(NodeFlags::DESCENDANT_LAYOUT_DIRTY) {
                continue;
            }
            let mut children: Vec<NodeId> = self.children(node).collect();
            if let Some(shadow) = self.shadow_root(node) {
                children.insert(0, shadow);
            }
            stack.extend(children.into_iter().rev());
        }
        out
    }

    /// Whether invalidations are pending.
    #[must_use]
    pub const fn has_pending_invalidations(&self) -> bool {
        !self.invalidations.is_empty()
    }

    /// Turn pending invalidations into dirty bits using `hints`, returning `(opaque id,
    /// hint)` pairs for a [`StyleMap`].
    pub fn flush_invalidations(
        &mut self,
        hints: &dyn InvalidationHints,
    ) -> Vec<(u64, RestyleHint)> {
        let pending = std::mem::take(&mut self.invalidations);
        self.invalidation_bytes = 0;
        let mut out: BTreeMap<NodeId, Reached> = BTreeMap::new();
        let mut reach = |node: NodeId, hint: RestyleHint, change: Option<Change<'_>>| {
            out.entry(node).or_default().add(hints, hint, change);
        };
        let mut result = Vec::new();
        let child_lists = self.child_changes(&pending);
        for invalidation in pending {
            match invalidation {
                Invalidation::Removed { .. } => {}
                Invalidation::Inserted(node) => {
                    // The dirty bits were set at insertion; report the subtree.
                    if self.is_alive(node)
                        && self.is_connected(node)
                        && self.node(node).is_element()
                    {
                        result.push((
                            node.to_bits(),
                            RestyleHint(RestyleHint::SELF.0 | RestyleHint::DESCENDANTS.0),
                        ));
                    }
                }
                Invalidation::ChildrenChanged(node) => {
                    if self.is_alive(node) {
                        self.node_mut(node)
                            .flags
                            .set(NodeFlags::CHILDREN_CHANGED_PENDING, false);
                        if hints.children_changed_reads_names() {
                            self.list_child_names(node);
                        }
                        let names: Vec<&str> = self
                            .child_names
                            .get(&node)
                            .map_or_default(|names| names.keys().map(AsRef::as_ref).collect());
                        let precise = hints.children_changed_reach(&names).and_then(
                            |(parent, reach, sibling)| {
                                let list = child_lists.get(&node).map_or(&[][..], Vec::as_slice);
                                self.siblings_reached(node, list, reach)
                                    .map(|siblings| (parent, siblings, sibling))
                            },
                        );
                        match precise {
                            Some((parent, siblings, sibling)) => {
                                reach(node, parent, None);
                                let list = child_lists.get(&node).map_or(&[][..], Vec::as_slice);
                                if !self.had_children_throughout(node, list) {
                                    reach(node, hints.hint_for_emptied(), Some(Change::Emptied));
                                }
                                for near in siblings {
                                    reach(near, sibling, Some(Change::Siblings));
                                }
                            }
                            None => {
                                reach(node, hints.hint_for_children_changed_among(&names), None);
                            }
                        }
                    }
                }
                Invalidation::Attribute(node, local) => {
                    let name = self.atom(local);
                    let hint = hints.hint_for_attribute(name);
                    reach(node, hint, Some(Change::Attribute(name)));
                }
                Invalidation::Id { node, old, new } => {
                    let hint = hints.hint_for_attribute("id");
                    reach(node, hint, Some(Change::Attribute("id")));
                    for id in [old, new].into_iter().flatten() {
                        reach(node, hints.hint_for_id(&id), Some(Change::Id(&id)));
                    }
                }
                Invalidation::Class { node, old, new } => {
                    let old: Vec<&str> = names::split_ascii_whitespace(&old).collect();
                    let new: Vec<&str> = names::split_ascii_whitespace(&new).collect();
                    let hint = hints.hint_for_class_change(&old, &new);
                    reach(node, hint, Some(Change::Class(&old, &new)));
                }
                Invalidation::State { node, changed } => {
                    let hint = hints.hint_for_state(changed);
                    reach(node, hint, Some(Change::State(changed)));
                }
            }
        }
        self.apply_reached(hints, &out, &mut result);
        result
    }

    /// Marks what changes are about for restyling, and adds it to `result`.
    fn apply_reached(
        &mut self,
        hints: &dyn InvalidationHints,
        out: &BTreeMap<NodeId, Reached>,
        result: &mut Vec<(u64, RestyleHint)>,
    ) {
        let beside = Beside::default();
        let mut budget = SUBJECTS_LOOKED_FOR;
        for (&node, reached) in out {
            if reached.hint.is_empty() || !self.is_alive(node) || !self.is_connected(node) {
                continue;
            }
            let mut hint = reached.hint;
            if let Some(subjects) = self.subjects_of(hints, node, out, &beside, &mut budget) {
                hint = RestyleHint(hint.0 & !BEYOND);
                for subject in subjects {
                    self.apply_hint(subject, RestyleHint::SELF);
                    result.push((subject.to_bits(), RestyleHint::SELF));
                }
            }
            if !hint.is_empty() {
                self.apply_hint(node, hint);
                result.push((node.to_bits(), hint));
            }
        }
    }

    /// The elements below `node` and after it that what changed of it can be about, or `None`
    /// when that is not known, or not worth to look for: then it is about all of them.
    fn subjects_of(
        &self,
        hints: &dyn InvalidationHints,
        node: NodeId,
        changes: &BTreeMap<NodeId, Reached>,
        beside: &Beside,
        budget: &mut usize,
    ) -> Option<Vec<NodeId>> {
        let reached = changes.get(&node)?;
        let former = |node: NodeId| changes.get(&node).map(|reached| &reached.was);
        let is_beyond = |hint: RestyleHint| reached.hint.intersects(hint);
        if reached.is_unknown
            || !is_beyond(RestyleHint(BEYOND))
            || is_beyond(RestyleHint::DOCUMENT.union(RestyleHint::CHILDREN))
        {
            return None;
        }
        let element = self.element_ref(node);
        let mut wanted = Vec::new();
        let mut own;
        let mut rules = reached.rules.clone();
        if let Some(element) = &element {
            hints.keep_rules_about(&mut rules, element, &former, false);
        }
        if !rules.is_empty() {
            own = hints.subjects(&rules)?;
            let was = &reached.was;
            let classes: Vec<&str> = was.classes.iter().map(String::as_str).collect();
            hints.note_lost(&mut own, Change::Class(&classes, &[]));
            for id in &was.ids {
                hints.note_lost(&mut own, Change::Id(id));
            }
            for name in &was.attributes {
                hints.note_lost(&mut own, Change::Attribute(name));
            }
            wanted.push(&own);
        }
        let near;
        if reached.is_beside {
            let rules = beside.rules.get_or_init(|| {
                let mut rules = Vec::new();
                (hints.rules_beyond(Change::Siblings, &mut rules)).then_some(rules)
            });
            let rules = rules.as_ref()?;
            let asked = beside.asked.get() + rules.len();
            if let Some(element) = element.as_ref().filter(|_| asked < RULES_ASKED) {
                beside.asked.set(asked);
                let mut rules = rules.clone();
                hints.keep_rules_about(&mut rules, element, &former, true);
                if !rules.is_empty() {
                    near = hints.subjects(&rules)?;
                    wanted.push(&near);
                }
            } else {
                let known = beside.subjects.get_or_init(|| hints.subjects(rules));
                wanted.push(known.as_ref()?);
            }
        }
        if wanted.is_empty() {
            return Some(Vec::new());
        }
        let (this, mut found) = (node, Vec::new());
        let mut look = |top: NodeId, is_deep: bool| {
            let mut at = Some(top);
            while let Some(node) = at {
                *budget = budget.checked_sub(1)?;
                if node != this
                    && let Some(element) = self.element_ref(node)
                    && wanted
                        .iter()
                        .any(|wanted| hints.is_subject(&element, wanted, this))
                {
                    found.push(node);
                }
                at = is_deep.then(|| self.next_in_tree(node, top)).flatten();
            }
            Some(())
        };
        if is_beyond(RestyleHint::DESCENDANTS) {
            look(node, true)?;
        }
        if is_beyond(RestyleHint::LATER_SIBLINGS) {
            let mut next = self.next_element_sibling(node);
            while let Some(sibling) = next {
                look(sibling, is_beyond(RestyleHint::DESCENDANTS))?;
                next = self.next_element_sibling(sibling);
            }
        }
        Some(found)
    }

    /// Keep `parent`'s children's names (see `Dom::child_names`), listing them the first
    /// time.
    fn list_child_names(&mut self, parent: NodeId) {
        if self.child_names.contains_key(&parent) {
            return;
        }
        let mut names: BTreeMap<Box<str>, u32> = BTreeMap::new();
        for child in self.children(parent) {
            if let Some(name) = self.local_name(child) {
                *names.entry(name.to_ascii_lowercase().into()).or_default() += 1;
            }
        }
        self.child_names.insert(parent, names);
    }

    /// Where each parent's child list changed among `pending` invalidations: inserted
    /// children and the siblings around removed ones (also noting removed nodes for
    /// [`Dom::take_removed`]).
    fn child_changes(&mut self, pending: &[Invalidation]) -> BTreeMap<NodeId, Vec<ChildChange>> {
        let mut changes: BTreeMap<NodeId, Vec<ChildChange>> = BTreeMap::new();
        for invalidation in pending {
            match *invalidation {
                Invalidation::Inserted(node) => {
                    if let Some(parent) = self.get(node).and_then(|n| n.parent) {
                        changes
                            .entry(parent)
                            .or_default()
                            .push(ChildChange::Inserted(node));
                    }
                }
                Invalidation::Removed {
                    node,
                    parent,
                    prev,
                    next,
                } => {
                    if let Some(removed) = &mut self.removed {
                        if removed.len() >= REMOVED_LIMIT {
                            self.removed = None;
                        } else {
                            removed.push((node, parent));
                        }
                    }
                    changes
                        .entry(parent)
                        .or_default()
                        .push(ChildChange::Removed { node, prev, next });
                }
                _ => {}
            }
        }
        changes
    }

    /// Whether `parent` has a child element that it had before `changed`: it was not empty then,
    /// and is not now.
    fn had_children_throughout(&self, parent: NodeId, changed: &[ChildChange]) -> bool {
        let inserted = came(changed);
        self.children(parent)
            .any(|child| self.node(child).is_element() && !inserted.contains(&child))
    }

    /// The element children of `parent` that `changed` (its inserted children and the
    /// siblings around removed ones) may make match differently under `reach`, or `None`
    /// when the changes cannot be placed (a sibling they name moved away).
    fn siblings_reached(
        &self,
        parent: NodeId,
        changed: &[ChildChange],
        reach: SiblingReach,
    ) -> Option<Vec<NodeId>> {
        let came = came(changed);
        let mut out = self.former_ends(parent, &came, reach);
        let element = |node: NodeId| self.node(node).is_element();
        // The nearest element at or before / after a node (within `parent`).
        let back = |from: Option<NodeId>| {
            let mut at = from;
            while let Some(node) = at {
                if element(node) {
                    return Some(node);
                }
                at = self.node(node).prev_sibling;
            }
            None
        };
        let ahead = |from: Option<NodeId>| {
            let mut at = from;
            while let Some(node) = at {
                if element(node) {
                    return Some(node);
                }
                at = self.node(node).next_sibling;
            }
            None
        };
        let went = went(changed);
        for (at, change) in changed.iter().enumerate() {
            let (before, after) = match *change {
                ChildChange::Inserted(node) => {
                    if !self.is_alive(node) || self.node(node).parent != Some(parent) {
                        continue;
                    }
                    (
                        back(self.node(node).prev_sibling),
                        ahead(self.node(node).next_sibling),
                    )
                }
                ChildChange::Removed { prev, next, .. } => {
                    // (What is around the later one is what is around both, as far as it stayed.)
                    let goes_later = |node: Option<NodeId>| {
                        node.and_then(|node| went.get(&node))
                            .is_some_and(|&last| last > at)
                    };
                    if goes_later(prev) || goes_later(next) {
                        continue;
                    }
                    let inside = |node: Option<NodeId>| {
                        node.is_none_or(|n| self.is_alive(n) && self.node(n).parent == Some(parent))
                    };
                    if !inside(prev) || !inside(next) {
                        return None;
                    }
                    let after = ahead(next);
                    let before = back(prev);
                    // The removed node's siblings are each other's now: both are reached as a
                    // removed child's next and previous ones.
                    if reach.adjacent > 0
                        && let Some(after) = after
                    {
                        out.push(after);
                    }
                    (before, after)
                }
            };
            if reach.first
                && before.is_none()
                && let Some(after) = after
            {
                out.push(after);
            }
            if reach.last
                && after.is_none()
                && let Some(before) = before
            {
                out.push(before);
            }
            if reach.adjacent > 0 || reach.forward {
                let mut at = after;
                let mut left = if reach.forward {
                    usize::MAX
                } else {
                    usize::from(reach.adjacent)
                };
                while let Some(node) = at {
                    if left == 0 {
                        break;
                    }
                    out.push(node);
                    left -= 1;
                    at = self.next_element_sibling(node);
                }
            }
            if reach.backward {
                let mut at = before;
                while let Some(node) = at {
                    out.push(node);
                    at = self.previous_element_sibling(node);
                }
            }
        }
        out.sort_unstable_by_key(|node| node.to_bits());
        out.dedup();
        // (Those that came are styled with all in them.)
        out.retain(|node| !came.contains(node));
        Some(out)
    }

    /// The children of `parent` that may have been its first or last, or of their type, before
    /// those that `came`, and before others went.
    fn former_ends(
        &self,
        parent: NodeId,
        came: &BTreeSet<NodeId>,
        reach: SiblingReach,
    ) -> Vec<NodeId> {
        let (first, last) = (self.node(parent).first_child, self.node(parent).last_child);
        let mut out = Vec::new();
        for (is_asked, of_type, forward) in [
            (reach.first, reach.first_of_type, true),
            (reach.last, reach.last_of_type, false),
        ] {
            if !is_asked && !of_type {
                continue;
            }
            let from = if forward { first } else { last };
            let mut children = std::iter::successors(from, |&node| {
                let node = self.node(node);
                if forward {
                    node.next_sibling
                } else {
                    node.prev_sibling
                }
            })
            .filter(|&node| self.node(node).is_element())
            .peekable();
            if of_type {
                let mut types = BTreeSet::new();
                out.extend(
                    children.filter(|node| {
                        !came.contains(node) && types.insert(self.local_name(*node))
                    }),
                );
            } else if children.peek().is_some_and(|node| came.contains(node)) {
                // (One that is still the first was it before, or what was before it went.)
                out.extend(children.find(|node| !came.contains(node)));
            }
        }
        out
    }

    /// The connected nodes removed from the tree since the last call, with the parents they
    /// were removed from (reported by style flushes, in removal order; a node may have been
    /// inserted again since), or `None` when too many piled up untaken to list (treat every
    /// node as possibly removed).
    pub const fn take_removed(&mut self) -> Option<Vec<(NodeId, NodeId)>> {
        self.removed.replace(Vec::new())
    }

    fn apply_hint(&mut self, node: NodeId, hint: RestyleHint) {
        if hint == RestyleHint::HAS {
            // For other elements than this.
            return;
        }
        if hint.intersects(RestyleHint::DOCUMENT) {
            let document = self.node(node).owner;
            if let Some(root) = self.document_element(document) {
                self.mark_style_dirty(root, true);
            }
            return;
        }
        let descendants = hint.intersects(RestyleHint::DESCENDANTS);
        if self.node(node).is_element() {
            self.mark_style_dirty(node, descendants);
        }
        if descendants && !self.node(node).is_element()
            || hint.intersects(RestyleHint::CHILDREN) && !descendants
        {
            let mut child = self.first_element_child(node);
            while let Some(c) = child {
                self.mark_style_dirty(c, descendants);
                child = self.next_element_sibling(c);
            }
        }
        if hint.intersects(RestyleHint::LATER_SIBLINGS)
            && let Some(first) = self.next_element_sibling(node)
        {
            let mut next = Some(first);
            while let Some(sibling) = next {
                if self
                    .node(sibling)
                    .flags
                    .contains(NodeFlags::LATER_SIBLINGS_DIRTY)
                {
                    break;
                }
                self.mark_style_dirty(sibling, true);
                // Everything from here on is (or will be) marked.
                self.node_mut(sibling)
                    .flags
                    .set(NodeFlags::LATER_SIBLINGS_DIRTY, true);
                next = self.next_element_sibling(sibling);
            }
        }
    }

    /// [`Dom::flush_invalidations`] straight into a stylist's [`StyleMap`].
    pub fn flush_invalidations_into(&mut self, stylist: &Stylist, map: &mut StyleMap) {
        for (id, hint) in self.flush_invalidations(stylist) {
            map.invalidate(id, hint);
        }
    }
}

/// The nodes that were inserted among `changed`.
fn came(changed: &[ChildChange]) -> BTreeSet<NodeId> {
    (changed.iter())
        .filter_map(|change| match *change {
            ChildChange::Inserted(node) => Some(node),
            ChildChange::Removed { .. } => None,
        })
        .collect()
}

/// The last of `changed` in which each node was removed.
fn went(changed: &[ChildChange]) -> BTreeMap<NodeId, usize> {
    (changed.iter().enumerate())
        .filter_map(|(at, change)| match *change {
            ChildChange::Removed { node, .. } => Some((node, at)),
            ChildChange::Inserted(_) => None,
        })
        .collect()
}

/// The bits of hints for other elements, below or after the one that has them.
const BEYOND: u8 = RestyleHint::DESCENDANTS.0 | RestyleHint::LATER_SIBLINGS.0;

/// How many nodes a flush looks at to find those that changes are about. (Many changes in each
/// other could look at the same ones over and over.)
const SUBJECTS_LOOKED_FOR: usize = 1 << 15;

/// How many rules a flush looks at for the elements beside which something changed, to find
/// those that can be about each. (There can be many of both.) For others all rules count.
const RULES_ASKED: usize = 1 << 17;

/// The rules that what is beside an element matters to.
#[derive(Default)]
struct Beside {
    /// All, if they are known.
    rules: OnceCell<Option<Vec<u32>>>,
    /// What they are about.
    subjects: OnceCell<Option<Subjects>>,
    /// How many were looked at for single elements.
    asked: Cell<usize>,
}

/// What the changes of an element are about.
#[derive(Default)]
struct Reached {
    hint: RestyleHint,
    /// The rules that can match other elements differently now.
    rules: Vec<u32>,
    /// What it had before.
    was: Former,
    /// Those for what changed beside it are among them.
    is_beside: bool,
    /// There are others, which are not known.
    is_unknown: bool,
}

impl Reached {
    fn add(
        &mut self,
        hints: &dyn InvalidationHints,
        hint: RestyleHint,
        change: Option<Change<'_>>,
    ) {
        self.hint = self.hint.union(hint);
        if !hint.intersects(RestyleHint(BEYOND)) {
            return;
        }
        match change {
            Some(Change::Siblings) => self.is_beside = true,
            Some(change) => {
                self.is_unknown |= !hints.rules_beyond(change, &mut self.rules);
                self.was.add(change);
            }
            None => self.is_unknown = true,
        }
    }
}

/// Marks a dirty-bit list keeps before giving up (see `Dom::style_marked`).
const MARKED_LIMIT: usize = 4096;

/// Marks above which [`Dom::style_dirty_children`] does not answer.
const DIRTY_CHILDREN_MARKS: usize = 64;

/// Note a node marked dirty in a list of marks.
pub(crate) fn note_marked(list: &mut Option<Vec<NodeId>>, node: NodeId) {
    if let Some(marked) = list {
        if marked.last() == Some(&node) {
            return;
        }
        if marked.len() >= MARKED_LIMIT {
            *list = None;
        } else {
            marked.push(node);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_css::Device;
    use bmux_css::stylesheet::{Origin, ParseOptions, Stylesheet};
    use bmux_css::stylist::NoContainers;

    fn styled() -> (Dom, NodeId, NodeId) {
        let mut dom = Dom::new();
        let doc = dom.document();
        let html = dom.create_element(doc, "html").unwrap();
        dom.append_child(doc, html).unwrap();
        let div = dom.create_element(doc, "div").unwrap();
        dom.append_child(html, div).unwrap();
        (dom, html, div)
    }

    #[test]
    fn element_trait_basics() {
        let (mut dom, html, div) = styled();
        dom.set_attribute(div, "class", "a B").unwrap();
        dom.set_attribute(div, "id", "x").unwrap();
        let e = dom.element_ref(div).unwrap();
        assert_eq!(e.local_name(), "div");
        assert_eq!(e.namespace(), crate::node::HTML_NS);
        assert_eq!(Element::id(&e), Some("x"));
        assert!(e.has_class("B", true));
        assert!(!e.has_class("b", true));
        assert!(e.has_class("b", false));
        assert_eq!(e.attribute(Some(""), "class"), Some("a B"));
        assert_eq!(e.attribute(None, "id"), Some("x"));
        assert!(Element::is_empty(&e));
        assert!(!e.is_root());
        assert!(dom.element_ref(html).unwrap().is_root());
        assert!(e.is_html_element_in_html_document());
        assert_eq!(e.parent_element().map(|p| p.id()), Some(html));
    }

    #[test]
    fn element_states() {
        let (mut dom, html, _) = styled();
        let doc = dom.document();
        let input = dom.create_element(doc, "input").unwrap();
        dom.set_attribute(input, "type", "checkbox").unwrap();
        dom.append_child(html, input).unwrap();
        assert!(dom.element_state(input).contains(ElementState::ENABLED));
        dom.set_checked(input, true);
        assert!(dom.element_state(input).contains(ElementState::CHECKED));
        dom.set_attribute(input, "disabled", "").unwrap();
        assert!(dom.element_state(input).contains(ElementState::DISABLED));
        let details = dom.create_element(doc, "details").unwrap();
        dom.set_attribute(details, "open", "").unwrap();
        assert!(dom.element_state(details).contains(ElementState::OPEN));
        let custom = dom.create_element(doc, "my-el").unwrap();
        assert!(!dom.element_state(custom).contains(ElementState::DEFINED));
        dom.set_defined(custom, true);
        assert!(dom.element_state(custom).contains(ElementState::DEFINED));
    }

    /// Asking for one state gives what asking for all gives.
    #[test]
    fn single_states_are_those_of_all_states() {
        let (mut dom, html, _) = styled();
        let doc = dom.document();
        let form = dom.create_element(doc, "form").unwrap();
        dom.append_child(html, form).unwrap();
        for (tag, attributes) in [
            ("input", &[("type", "radio"), ("name", "a")][..]),
            (
                "input",
                &[("type", "radio"), ("name", "a"), ("checked", "")],
            ),
            ("input", &[("type", "radio"), ("name", "b")]),
            ("input", &[("type", "checkbox"), ("required", "")]),
            ("input", &[("type", "number"), ("max", "3"), ("value", "4")]),
            ("input", &[("placeholder", "x"), ("disabled", "")]),
            ("input", &[("type", "submit")]),
            ("button", &[]),
            ("textarea", &[("required", "")]),
            ("select", &[]),
            ("fieldset", &[]),
            ("details", &[("open", "")]),
            ("p", &[]),
        ] {
            let element = dom.create_element(doc, tag).unwrap();
            for (name, value) in attributes {
                dom.set_attribute(element, name, value).unwrap();
            }
            dom.append_child(form, element).unwrap();
        }
        let mut found = 0;
        for element in dom.descendants(doc) {
            let all = dom.element_state(element);
            for bit in 0..u32::BITS {
                let flag = ElementState(1 << bit);
                let has = dom.state_among(element, flag).contains(flag);
                assert_eq!(has, all.contains(flag), "{element:?} {bit}");
                found |= u32::from(has) << bit;
            }
        }
        let some = [
            ElementState::INDETERMINATE,
            ElementState::DEFAULT,
            ElementState::INVALID,
            ElementState::VALID,
            ElementState::REQUIRED,
            ElementState::OPTIONAL,
            ElementState::OUT_OF_RANGE,
        ];
        assert!(some.iter().all(|flag| found & flag.0 != 0), "{found:b}");
    }

    /// A child list change under `:first-child` rules restyles the parent's children, not
    /// their subtrees, and a restyle skips subtrees nothing marked.
    #[test]
    fn child_list_changes_restyle_children_only() {
        let (mut dom, html, div) = styled();
        let doc = dom.document();
        let sheet = Stylesheet::parse(
            "p:first-child { color: red } p { color: blue }",
            Origin::Author,
            &mut ParseOptions::default(),
        );
        let mut stylist = Stylist::without_user_agent_sheet(Device::default());
        stylist.add_stylesheet(Arc::new(sheet));
        assert_eq!(stylist.hint_for_children_changed(), RestyleHint::CHILDREN);
        let mut paragraphs = Vec::new();
        for _ in 0..3 {
            let p = dom.create_element(doc, "p").unwrap();
            for _ in 0..5 {
                let span = dom.create_element(doc, "span").unwrap();
                dom.append_child(p, span).unwrap();
            }
            dom.append_child(div, p).unwrap();
            paragraphs.push(p);
        }
        let other = dom.create_element(doc, "section").unwrap();
        for _ in 0..20 {
            let span = dom.create_element(doc, "span").unwrap();
            dom.append_child(other, span).unwrap();
        }
        dom.append_child(html, other).unwrap();
        let mut map = StyleMap::new();
        let root = dom.element_ref(html).unwrap();
        let full = stylist.restyle(&root, &mut map, &NoContainers);
        let _ = dom.flush_invalidations(&stylist);
        dom.clear_style_dirty(doc);
        let red = |map: &StyleMap, p: NodeId| map.primary(p.to_bits()).unwrap().inherited.color;
        let first_color = red(&map, paragraphs[0]);
        assert_ne!(first_color, red(&map, paragraphs[1]));

        // Insert a new first paragraph: the old first one loses `:first-child`.
        let p = dom.create_element(doc, "p").unwrap();
        dom.insert_before(div, p, Some(paragraphs[0])).unwrap();
        dom.flush_invalidations_into(&stylist, &mut map);
        let root = dom.element_ref(html).unwrap();
        let stats = stylist.restyle(&root, &mut map, &NoContainers);
        assert_eq!(red(&map, p), first_color);
        assert_ne!(red(&map, paragraphs[0]), first_color);
        // The paragraphs restyle and the old first one's spans inherit a new colour; the
        // section's subtree is skipped.
        assert!(
            stats.cascaded + stats.shared < full.cascaded + full.shared - 20,
            "{stats:?} of {full:?}"
        );
    }

    #[test]
    fn stylist_hints_drive_dirty_bits() {
        let (mut dom, html, div) = styled();
        let sheet = Stylesheet::parse(
            ".on { color: red } #x { color: blue }",
            Origin::Author,
            &mut ParseOptions::default(),
        );
        let mut stylist = Stylist::without_user_agent_sheet(Device::default());
        stylist.add_stylesheet(Arc::new(sheet));
        let mut map = StyleMap::new();
        let root = dom.element_ref(html).unwrap();
        stylist.restyle(&root, &mut map, &NoContainers);
        let _ = dom.flush_invalidations(&stylist);
        dom.clear_style_dirty(dom.document());
        dom.set_attribute(div, "class", "off").unwrap();
        let hints = dom.flush_invalidations(&stylist);
        assert!(
            hints.iter().all(|(_, h)| !h.intersects(RestyleHint::SELF))
                || hints.is_empty()
                || !dom.needs_restyle(div)
        );
        dom.set_attribute(div, "class", "on").unwrap();
        let hints = dom.flush_invalidations(&stylist);
        assert!(
            hints
                .iter()
                .any(|&(id, h)| id == div.to_bits() && h.intersects(RestyleHint::SELF))
        );
        assert!(dom.needs_restyle(div));
        assert!(dom.has_style_dirt(html));
        dom.clear_style_dirty(dom.document());
        assert!(!dom.needs_restyle(div));
        dom.set_attribute(div, "id", "x").unwrap();
        dom.flush_invalidations_into(&stylist, &mut map);
        assert!(map.has_pending());
        assert!(dom.needs_restyle(div));
    }

    /// The siblings (by index among `div`'s children) a child list change restyles.
    fn restyled_siblings(dom: &mut Dom, stylist: &Stylist, div: NodeId) -> Vec<usize> {
        let hints = dom.flush_invalidations(stylist);
        dom.clear_style_dirty(dom.document());
        let children: Vec<u64> = dom.children(div).map(NodeId::to_bits).collect();
        let mut out: Vec<usize> = hints
            .iter()
            .filter(|(_, hint)| hint.intersects(RestyleHint::SELF))
            .filter_map(|(id, _)| children.iter().position(|c| c == id))
            .collect();
        out.sort_unstable();
        out
    }

    #[test]
    fn child_list_changes_restyle_only_the_siblings_selectors_reach() {
        for (css, expected_append, expected_prepend, expected_removal) in [
            // Only the inserted child (and, at the front, the old first child).
            ("p:first-child { color: red }", vec![10], vec![0, 1], vec![]),
            ("p:last-child { color: red }", vec![9, 10], vec![0], vec![]),
            ("p + p { color: red }", vec![10], vec![0, 1], vec![5]),
            (
                "p ~ p { color: red }",
                vec![10],
                (0..11).collect(),
                (5..10).collect(),
            ),
            (
                "p:nth-last-child(2) { color: red }",
                (0..11).collect(),
                vec![0],
                (0..5).collect(),
            ),
        ] {
            let (mut dom, _, div) = styled();
            let doc = dom.document();
            for _ in 0..10 {
                let p = dom.create_element(doc, "p").unwrap();
                dom.append_child(div, p).unwrap();
            }
            let sheet = Stylesheet::parse(css, Origin::Author, &mut ParseOptions::default());
            let mut stylist = Stylist::without_user_agent_sheet(Device::default());
            stylist.add_stylesheet(Arc::new(sheet));
            let _ = dom.flush_invalidations(&stylist);
            dom.clear_style_dirty(doc);
            let p = dom.create_element(doc, "p").unwrap();
            dom.append_child(div, p).unwrap();
            assert_eq!(
                restyled_siblings(&mut dom, &stylist, div),
                expected_append,
                "{css}"
            );
            dom.remove_child(div, p).unwrap();
            let _ = restyled_siblings(&mut dom, &stylist, div);
            let first = dom.first_child(div);
            let p = dom.create_element(doc, "p").unwrap();
            dom.insert_before(div, p, first).unwrap();
            assert_eq!(
                restyled_siblings(&mut dom, &stylist, div),
                expected_prepend,
                "{css}"
            );
            let middle = dom.children(div).nth(5).unwrap();
            dom.remove_child(div, middle).unwrap();
            assert_eq!(
                restyled_siblings(&mut dom, &stylist, div),
                expected_removal,
                "{css}"
            );
        }
    }

    #[test]
    fn removed_neighbours_restyle_only_what_was_around_all_of_them() {
        for order in [[4, 5, 6], [6, 5, 4], [5, 4, 6], [4, 6, 5]] {
            let (mut dom, _, div) = styled();
            let doc = dom.document();
            for _ in 0..10 {
                let p = dom.create_element(doc, "p").unwrap();
                dom.append_child(div, p).unwrap();
            }
            let sheet = Stylesheet::parse(
                "p + p { color: red } div :first-child p { color: blue }",
                Origin::Author,
                &mut ParseOptions::default(),
            );
            let mut stylist = Stylist::without_user_agent_sheet(Device::default());
            stylist.add_stylesheet(Arc::new(sheet));
            let _ = dom.flush_invalidations(&stylist);
            dom.clear_style_dirty(doc);
            let children: Vec<NodeId> = dom.children(div).collect();
            for at in order {
                dom.remove(children[at]);
            }
            let hints = dom.flush_invalidations(&stylist);
            let after = children[7].to_bits();
            assert!(hints.iter().all(|&(id, _)| id == after), "{hints:?}");
            assert!(!hints.is_empty(), "{order:?}");
        }
    }

    #[test]
    fn layout_dirt_tells_text_attributes_and_structure_apart() {
        let (mut dom, html, div) = styled();
        let doc = dom.document();
        let text = dom.create_text(doc, "a");
        dom.append_child(div, text).unwrap();
        dom.clear_layout_dirty(doc);
        let structure = dom.structure_version();
        dom.set_attribute(div, "title", "t").unwrap();
        dom.replace_data(text, 0, 1, "b").unwrap();
        assert_eq!(dom.structure_version(), structure);
        let dirty = dom.layout_dirty_nodes(doc);
        assert!(dirty.contains(&text));
        assert!(dirty.contains(&div));
        assert!(dom.dirty_flags(div).contains(NodeFlags::ATTRIBUTES_DIRTY));
        assert!(!dirty.contains(&html));
        dom.clear_layout_dirty(doc);
        assert_eq!(dom.layout_dirty_nodes(doc), Vec::<NodeId>::new());
        assert!(!dom.dirty_flags(div).contains(NodeFlags::ATTRIBUTES_DIRTY));
        let p = dom.create_element(doc, "p").unwrap();
        dom.append_child(html, p).unwrap();
        assert_ne!(dom.structure_version(), structure);
    }

    #[test]
    fn insertion_marks_layout_dirty() {
        let (mut dom, html, div) = styled();
        let doc = dom.document();
        // Inside a subtree that is already pending a restyle, insertions are covered.
        let covered = dom.create_element(doc, "i").unwrap();
        dom.append_child(div, covered).unwrap();
        assert!(dom.needs_restyle(covered));
        assert!(
            !dom.flush_invalidations(&ConservativeHints)
                .iter()
                .any(|&(id, _)| id == covered.to_bits())
        );
        dom.clear_layout_dirty(doc);
        dom.clear_style_dirty(doc);
        let p = dom.create_element(doc, "p").unwrap();
        dom.append_child(div, p).unwrap();
        assert!(dom.has_layout_dirt(doc));
        assert!(dom.dirty_flags(div).contains(NodeFlags::LAYOUT_DIRTY));
        let hints = dom.flush_invalidations(&ConservativeHints);
        assert!(hints.iter().any(|&(id, _)| id == p.to_bits()));
        assert!(dom.needs_restyle(p));
        let _ = html;
    }

    /// A seeded generator, so that failures replay.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 % bound as u64).unwrap()
        }

        fn one_of<'a>(&mut self, all: &[&'a str]) -> &'a str {
            all[self.below(all.len())]
        }
    }

    const PARTS: &[&str] = &[
        "*",
        "p",
        "div",
        ".a",
        ".b",
        ".c",
        "#i",
        "#j",
        "p.a",
        "div.b",
        ".a.b",
        "[class]",
        "[class*=a]",
        "[class^='a b']",
        "[class~=c]",
        "[id^=i]",
        "[title]",
        "[title=x]",
        ".a[title=y]",
        ":first-child",
        ":last-child",
        ".b:nth-child(2n)",
        "p:only-child",
        ":empty",
        ":not(.a)",
        ":not(.a .b)",
        ":is(.a .b, p + .c)",
        ".c:is(.a, #j)",
        ":nth-last-child(2 of .b)",
        ":nth-last-child(2)",
        ":first-of-type",
        "p:last-of-type",
        ":only-of-type",
        ":is(.a + .b, p > .c)",
        ":where(p:first-child, .b)",
        ":nth-child(2 of .a)",
        ":where([title] > *)",
    ];

    fn random_selector(rng: &mut Rng) -> String {
        let mut selector = rng.one_of(PARTS).to_owned();
        for _ in 0..rng.below(4) {
            selector.push_str(rng.one_of(&[" ", " ", " > ", " + ", " ~ "]));
            selector.push_str(rng.one_of(PARTS));
        }
        selector
    }

    fn random_change(rng: &mut Rng, dom: &mut Dom, html: NodeId, nodes: &mut Vec<NodeId>) {
        let node = nodes[rng.below(nodes.len())];
        match rng.below(9) {
            0..=2 => {
                let classes = rng.one_of(&["", "a", "b", "c", "a b", "b a", " a  c", "a b c"]);
                dom.set_attribute(node, "class", classes).unwrap();
            }
            3 => dom
                .set_attribute(node, "id", rng.one_of(&["i", "j", "k"]))
                .unwrap(),
            4 => dom
                .set_attribute(node, "title", rng.one_of(&["x", "y"]))
                .unwrap(),
            5 => {
                dom.remove_attribute(node, rng.one_of(&["class", "id", "title"]));
            }
            6 => {
                let name = rng.one_of(&["p", "div"]);
                let new = dom.create_element(dom.document(), name).unwrap();
                dom.set_attribute(new, "class", rng.one_of(&["a", "b", "c"]))
                    .unwrap();
                let before = dom.first_child(node).filter(|_| rng.below(2) == 0);
                dom.insert_before(node, new, before).unwrap();
                nodes.push(new);
            }
            7 => {
                // Some that are next to each other, in any order.
                let mut all: Vec<NodeId> = dom.children(node).collect();
                let from = rng.below(all.len() + 1);
                all.drain(..from);
                all.truncate(rng.below(4) + 1);
                while !all.is_empty() {
                    dom.remove(all.swap_remove(rng.below(all.len())));
                }
            }
            _ => {
                // (Somewhere else, or nowhere.)
                dom.remove(node);
                let at = nodes[rng.below(nodes.len())];
                let at = if rng.below(4) == 0 { html } else { at };
                let _ = dom.append_child(at, node);
            }
        }
    }

    /// Whatever changes, only what is told restyles, and that is all that has to.
    #[test]
    fn random_changes_restyle_all_that_they_are_about() {
        const PROPERTIES: [&str; 8] = [
            "margin-top",
            "margin-left",
            "margin-right",
            "margin-bottom",
            "padding-top",
            "padding-left",
            "padding-right",
            "padding-bottom",
        ];
        for seed in 1..=2_000_u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let rules: Vec<String> = (PROPERTIES.iter())
                .map(|property| format!("{} {{ {property}: 1px }}", random_selector(&mut rng)))
                .collect();
            let sheet = Stylesheet::parse(
                &rules.join("\n"),
                Origin::Author,
                &mut ParseOptions::default(),
            );
            let mut stylist = Stylist::without_user_agent_sheet(Device::default());
            stylist.add_stylesheet(Arc::new(sheet));
            let (mut dom, html, div) = styled();
            let mut nodes = vec![div];
            for _ in 0..25 {
                random_change(&mut rng, &mut dom, html, &mut nodes);
            }
            let mut map = StyleMap::new();
            stylist.restyle(&dom.element_ref(html).unwrap(), &mut map, &NoContainers);
            let _ = dom.flush_invalidations(&stylist);
            dom.clear_style_dirty(dom.document());
            for step in 0..12 {
                for _ in 0..=rng.below(3) {
                    random_change(&mut rng, &mut dom, html, &mut nodes);
                }
                dom.flush_invalidations_into(&stylist, &mut map);
                let root = dom.element_ref(html).unwrap();
                stylist.restyle(&root, &mut map, &NoContainers);
                let mut afresh = StyleMap::new();
                stylist.restyle(&root, &mut afresh, &NoContainers);
                for node in dom.descendants(html).filter(|&n| dom.node(n).is_element()) {
                    let bits = node.to_bits();
                    assert!(
                        map.primary(bits) == afresh.primary(bits),
                        "seed {seed}, step {step}, {:?}: {rules:#?}",
                        dom.get_attribute(node, "class")
                    );
                }
                dom.clear_style_dirty(dom.document());
            }
        }
    }
}
