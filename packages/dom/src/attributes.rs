//! Attributes (DOM §4.9): get / set / remove / toggle with namespaces, the attribute change
//! steps (id index, class list, style attribute, slots, form state), `DOMTokenList`, and
//! `getElementById`.

use std::cmp::Ordering;
use std::sync::Arc;

use bmux_css::properties::PropertyDeclarationBlock;

use crate::dom::Dom;
use crate::error::{DomError, DomResult};
use crate::memory::{attribute_bytes, style_bytes};
use crate::names;
use crate::node::{Atom, Attr, NodeData, NodeFlags, NodeId, Ns, QualName};
use crate::style::Invalidation;

impl Dom {
    fn attr_qname_eq(&self, attr: &Attr, qualified: &str) -> bool {
        let local = self.atom(attr.name.local);
        attr.name.prefix.map_or_else(
            || local == qualified,
            |prefix| {
                let prefix = self.atom(prefix);
                qualified.len() == prefix.len() + 1 + local.len()
                    && qualified.starts_with(prefix)
                    && qualified.as_bytes()[prefix.len()] == b':'
                    && qualified.ends_with(local)
            },
        )
    }

    fn normalize_attr_qname<'a>(
        &self,
        element: NodeId,
        qualified: &'a str,
    ) -> std::borrow::Cow<'a, str> {
        if self.is_html_namespace(element)
            && self.in_html_document(element)
            && qualified.bytes().any(|b| b.is_ascii_uppercase())
        {
            std::borrow::Cow::Owned(qualified.to_ascii_lowercase())
        } else {
            std::borrow::Cow::Borrowed(qualified)
        }
    }

    /// The index of the first attribute whose qualified name is `qualified` (after HTML
    /// lowercasing).
    fn find_attr_by_qname(&self, element: NodeId, qualified: &str) -> Option<usize> {
        let qualified = self.normalize_attr_qname(element, qualified);
        self.element_data(element)?
            .attrs
            .iter()
            .position(|a| self.attr_qname_eq(a, &qualified))
    }

    pub(crate) fn find_attr_ns(&self, element: NodeId, ns: Ns, local: Atom) -> Option<usize> {
        self.element_data(element)?
            .attrs
            .iter()
            .position(|a| a.name.ns == ns && a.name.local == local)
    }

    /// The attributes of an element in order.
    #[must_use]
    pub fn attributes(&self, element: NodeId) -> &[Attr] {
        self.element_data(element).map_or(&[], |d| &d.attrs)
    }

    /// An attribute's qualified name.
    #[must_use]
    pub fn attr_qualified_name(&self, attr: &Attr) -> String {
        let local = self.atom(attr.name.local);
        attr.name.prefix.map_or_else(
            || local.to_string(),
            |p| format!("{}:{local}", self.atom(p)),
        )
    }

    /// An attribute's namespace, if it has one.
    #[must_use]
    pub fn attr_namespace(&self, attr: &Attr) -> Option<&str> {
        Some(attr.name.ns.url(&self.atoms)).filter(|url| !url.is_empty())
    }

    /// The value of the no-namespace attribute `local` (exact local name).
    #[must_use]
    pub fn attr(&self, element: NodeId, local: &str) -> Option<&str> {
        let local = self.lookup_atom(local)?;
        self.element_data(element)?
            .attrs
            .iter()
            .find(|a| a.name.ns == Ns::None && a.name.local == local)
            .map(|a| a.value.as_str())
    }

    /// Whether the no-namespace attribute `local` is present.
    #[must_use]
    pub fn has_attr(&self, element: NodeId, local: &str) -> bool {
        self.attr(element, local).is_some()
    }

    /// `getAttribute(qualifiedName)`.
    #[must_use]
    pub fn get_attribute(&self, element: NodeId, qualified: &str) -> Option<String> {
        let index = self.find_attr_by_qname(element, qualified)?;
        Some(self.element_data(element)?.attrs[index].value.clone())
    }

    /// `getAttributeNS(namespace, localName)`.
    #[must_use]
    pub fn get_attribute_ns(
        &self,
        element: NodeId,
        namespace: Option<&str>,
        local: &str,
    ) -> Option<String> {
        let ns = Ns::lookup_url(namespace.unwrap_or(""), &self.atoms)?;
        let local = self.lookup_atom(local)?;
        let index = self.find_attr_ns(element, ns, local)?;
        Some(self.element_data(element)?.attrs[index].value.clone())
    }

    /// `hasAttribute(qualifiedName)`.
    #[must_use]
    pub fn has_attribute(&self, element: NodeId, qualified: &str) -> bool {
        self.find_attr_by_qname(element, qualified).is_some()
    }

    /// `hasAttributeNS(namespace, localName)`.
    #[must_use]
    pub fn has_attribute_ns(&self, element: NodeId, namespace: Option<&str>, local: &str) -> bool {
        self.get_attribute_ns(element, namespace, local).is_some()
    }

    /// `hasAttributes()`.
    #[must_use]
    pub fn has_attributes(&self, element: NodeId) -> bool {
        !self.attributes(element).is_empty()
    }

    /// `getAttributeNames()`.
    #[must_use]
    pub fn attribute_names(&self, element: NodeId) -> Vec<String> {
        self.attributes(element)
            .iter()
            .map(|a| self.attr_qualified_name(a))
            .collect()
    }

    /// `setAttribute(qualifiedName, value)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidCharacter`] when the name is not a valid attribute local name.
    /// * [`DomError::InvalidNodeType`] when `element` is not an element.
    pub fn set_attribute(
        &mut self,
        element: NodeId,
        qualified: &str,
        value: &str,
    ) -> DomResult<()> {
        if !self.check(element)?.is_element() {
            return Err(DomError::InvalidNodeType);
        }
        if !names::is_valid_attribute_local_name(qualified) {
            return Err(DomError::InvalidCharacter);
        }
        let qualified = self.normalize_attr_qname(element, qualified).into_owned();
        if let Some(index) = self.find_attr_by_qname(element, &qualified) {
            self.change_attribute(element, index, value);
        } else {
            let local = self.intern(&qualified);
            self.append_attribute(
                element,
                Attr {
                    name: QualName {
                        ns: Ns::None,
                        prefix: None,
                        local,
                    },
                    value: value.to_string(),
                },
            );
        }
        Ok(())
    }

    /// `setAttributeNS(namespace, qualifiedName, value)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidCharacter`] or [`DomError::Namespace`] from *validate and
    ///   extract*.
    pub fn set_attribute_ns(
        &mut self,
        element: NodeId,
        namespace: Option<&str>,
        qualified: &str,
        value: &str,
    ) -> DomResult<()> {
        if !self.check(element)?.is_element() {
            return Err(DomError::InvalidNodeType);
        }
        let name = self.validate_and_extract(namespace, qualified, true)?;
        if let Some(index) = self.find_attr_ns(element, name.ns, name.local) {
            self.change_attribute(element, index, value);
        } else {
            self.append_attribute(
                element,
                Attr {
                    name,
                    value: value.to_string(),
                },
            );
        }
        Ok(())
    }

    /// `removeAttribute(qualifiedName)`. Returns whether an attribute was removed.
    pub fn remove_attribute(&mut self, element: NodeId, qualified: &str) -> bool {
        if !self.is_alive(element) {
            return false;
        }
        let index = self.find_attr_by_qname(element, qualified);
        if let Some(index) = index {
            self.remove_attribute_at(element, index);
        }
        index.is_some()
    }

    /// `removeAttributeNS(namespace, localName)`. Returns whether an attribute was removed.
    pub fn remove_attribute_ns(
        &mut self,
        element: NodeId,
        namespace: Option<&str>,
        local: &str,
    ) -> bool {
        let Some(ns) = Ns::lookup_url(namespace.unwrap_or(""), &self.atoms) else {
            return false;
        };
        let Some(local) = self.lookup_atom(local) else {
            return false;
        };
        let index = self.find_attr_ns(element, ns, local);
        if let Some(index) = index {
            self.remove_attribute_at(element, index);
        }
        index.is_some()
    }

    /// `toggleAttribute(qualifiedName, force)`. Returns whether the attribute is now present.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidCharacter`] when the name is not a valid attribute local name.
    pub fn toggle_attribute(
        &mut self,
        element: NodeId,
        qualified: &str,
        force: Option<bool>,
    ) -> DomResult<bool> {
        if !self.check(element)?.is_element() {
            return Err(DomError::InvalidNodeType);
        }
        if !names::is_valid_attribute_local_name(qualified) {
            return Err(DomError::InvalidCharacter);
        }
        let qualified = self.normalize_attr_qname(element, qualified).into_owned();
        match self.find_attr_by_qname(element, &qualified) {
            None => {
                if force == Some(false) {
                    return Ok(false);
                }
                let local = self.intern(&qualified);
                self.append_attribute(
                    element,
                    Attr {
                        name: QualName {
                            ns: Ns::None,
                            prefix: None,
                            local,
                        },
                        value: String::new(),
                    },
                );
                Ok(true)
            }
            Some(index) => {
                if force == Some(true) {
                    return Ok(true);
                }
                self.remove_attribute_at(element, index);
                Ok(false)
            }
        }
    }

    /// Set a no-namespace attribute by exact local name (for IDL reflection).
    pub fn set_attr(&mut self, element: NodeId, local: &str, value: &str) {
        let atom = self.intern(local);
        if let Some(index) = self.find_attr_ns(element, Ns::None, atom) {
            self.change_attribute(element, index, value);
        } else if self.get(element).is_some_and(crate::node::Node::is_element) {
            self.append_attribute(
                element,
                Attr {
                    name: QualName {
                        ns: Ns::None,
                        prefix: None,
                        local: atom,
                    },
                    value: value.to_string(),
                },
            );
        }
    }

    /// Remove a no-namespace attribute by exact local name.
    pub fn remove_attr(&mut self, element: NodeId, local: &str) {
        if let Some(atom) = self.lookup_atom(local)
            && let Some(index) = self.find_attr_ns(element, Ns::None, atom)
        {
            self.remove_attribute_at(element, index);
        }
    }

    // ----- Core change algorithms -------------------------------------------------------

    fn change_attribute(&mut self, element: NodeId, index: usize, value: &str) {
        let Some(data) = self.element_data(element) else {
            return;
        };
        let attr = &data.attrs[index];
        let name = attr.name;
        let old = attr.value.clone();
        self.handle_attribute_changes(element, name, Some(&old));
        if let Some(data) = self.element_data_mut(element) {
            data.attrs[index].value = value.to_string();
            self.note_bytes(old.len(), value.len());
        }
        self.attribute_change_steps(element, name, Some(&old), Some(value));
    }

    pub(crate) fn append_attribute(&mut self, element: NodeId, attr: Attr) {
        let name = attr.name;
        let value = attr.value.clone();
        self.handle_attribute_changes(element, name, None);
        self.push_attribute(element, attr);
        self.attribute_change_steps(element, name, None, Some(&value));
    }

    fn push_attribute(&mut self, element: NodeId, attr: Attr) {
        let bytes = attribute_bytes(&attr);
        if let Some(data) = self.element_data_mut(element) {
            data.attrs.push(attr);
            self.note_bytes(0, bytes);
        }
    }

    fn remove_attribute_at(&mut self, element: NodeId, index: usize) {
        let Some(data) = self.element_data(element) else {
            return;
        };
        let attr = data.attrs[index].clone();
        self.handle_attribute_changes(element, attr.name, Some(&attr.value));
        if let Some(data) = self.element_data_mut(element) {
            data.attrs.remove(index);
            self.note_bytes(attribute_bytes(&attr), 0);
        }
        self.attribute_change_steps(element, attr.name, Some(&attr.value), None);
    }

    /// *Handle attribute changes*: the mutation record (the attribute change steps run after
    /// the value is stored).
    fn handle_attribute_changes(&mut self, element: NodeId, name: QualName, old: Option<&str>) {
        let local = self.atom(name.local).to_string();
        let ns = name.ns.url(&self.atoms);
        let ns = (!ns.is_empty()).then(|| ns.to_string());
        self.queue_attribute_record(element, &local, ns.as_deref(), old);
    }

    /// Store an attribute at element creation (no records, no change steps beyond caches).
    pub(crate) fn init_attribute(&mut self, element: NodeId, attr: Attr) {
        let name = attr.name;
        let value = attr.value.clone();
        self.push_attribute(element, attr);
        if name.ns == Ns::None {
            self.update_attribute_caches(element, name.local, Some(&value));
        }
    }

    fn update_attribute_caches(&mut self, element: NodeId, local: Atom, value: Option<&str>) {
        match self.atom(local) {
            "id" => {
                let id = value.filter(|v| !v.is_empty()).map(|v| self.intern(v));
                if let Some(data) = self.element_data_mut(element) {
                    data.id = id;
                }
            }
            "name" => {
                let named = ["embed", "form", "iframe", "img", "object"];
                if let Some(value) = value.filter(|value| !value.is_empty())
                    && named.iter().any(|tag| self.is_html_element(element, tag))
                {
                    let name = self.intern(value);
                    self.name_index_add(element, name);
                }
            }
            "class" => {
                let mut classes: Vec<Atom> = Vec::new();
                if let Some(value) = value {
                    for token in names::split_ascii_whitespace(value) {
                        let atom = self.intern(token);
                        if !classes.contains(&atom) {
                            classes.push(atom);
                        }
                    }
                }
                if let Some(data) = self.element_data_mut(element) {
                    data.classes = classes;
                }
            }
            "style" => {
                let block =
                    value.map(|v| Arc::new(PropertyDeclarationBlock::parse_style_attribute(v)));
                let bytes = style_bytes(block.as_ref());
                if let Some(data) = self.element_data_mut(element) {
                    let old = std::mem::replace(&mut data.style, block);
                    self.note_bytes(style_bytes(old.as_ref()), bytes);
                }
            }
            _ => {}
        }
    }

    /// The strings of a queued invalidation, held until the next style flush.
    fn note_change_strings(&mut self, old: Option<&str>, new: Option<&str>) {
        self.invalidation_bytes += old.map_or(0, str::len) + new.map_or(0, str::len);
    }

    /// The attribute change steps.
    fn attribute_change_steps(
        &mut self,
        element: NodeId,
        name: QualName,
        old: Option<&str>,
        new: Option<&str>,
    ) {
        self.bump_version();
        self.note_sheet_owner(element);
        let connected = self.node(element).flags.contains(NodeFlags::CONNECTED);
        let local = self.atom(name.local).to_string();
        if name.ns != Ns::None {
            if connected {
                self.invalidations
                    .push(Invalidation::Attribute(element, name.local));
                self.mark_attributes_dirty(element);
            }
            return;
        }
        if local == "name" {
            self.update_attribute_caches(element, name.local, new);
        }
        let state_before = connected.then(|| self.element_state(element));
        match local.as_str() {
            "id" => {
                let old_id = self.element_data(element).and_then(|d| d.id);
                let root = self.tree_scope(element);
                if let Some(root) = root
                    && let Some(old_id) = old_id
                {
                    self.id_index_remove(root, old_id, element);
                }
                self.update_attribute_caches(element, name.local, new);
                let new_id = self.element_data(element).and_then(|d| d.id);
                if let Some(root) = root
                    && let Some(new_id) = new_id
                {
                    self.id_index_add(root, new_id, element);
                }
                if connected {
                    self.note_change_strings(old, new);
                    self.invalidations.push(Invalidation::Id {
                        node: element,
                        old: old.map(str::to_string),
                        new: new.map(str::to_string),
                    });
                }
            }
            "class" => {
                self.update_attribute_caches(element, name.local, new);
                if connected {
                    self.note_change_strings(old, new);
                    self.invalidations.push(Invalidation::Class {
                        node: element,
                        old: old.map_or_default(str::to_string),
                        new: new.map_or_default(str::to_string),
                    });
                }
            }
            "style" => {
                self.update_attribute_caches(element, name.local, new);
                if connected {
                    self.invalidations
                        .push(Invalidation::Attribute(element, name.local));
                }
            }
            "slot" => {
                if let Some(slot) = self.assigned_slot_of(element) {
                    self.assign_slottables(slot);
                }
                self.assign_a_slot(element);
                if connected {
                    self.invalidations
                        .push(Invalidation::Attribute(element, name.local));
                }
            }
            "name" if self.is_html_element(element, "slot") => {
                if self.in_shadow_tree(element) {
                    self.assign_slottables_for_tree(self.root(element));
                }
                if connected {
                    self.invalidations
                        .push(Invalidation::Attribute(element, name.local));
                }
            }
            _ => {
                if connected {
                    self.invalidations
                        .push(Invalidation::Attribute(element, name.local));
                }
            }
        }
        self.form_attribute_changed(element, &local, old, new);
        if let Some(before) = state_before {
            self.record_attribute_state_change(element, &local, before);
        }
        if connected {
            self.mark_attributes_dirty(element);
        }
    }

    /// Queue state invalidations after an attribute changed the element's state (and, for
    /// `disabled` on a fieldset or optgroup, its descendants' state).
    fn record_attribute_state_change(
        &mut self,
        element: NodeId,
        local: &str,
        before: bmux_css::selectors::ElementState,
    ) {
        {
            let after = self.element_state(element);
            if before != after {
                self.invalidations.push(Invalidation::State {
                    node: element,
                    changed: bmux_css::selectors::ElementState(before.0 ^ after.0),
                });
            }
            if local == "disabled"
                && (self.is_html_element(element, "fieldset")
                    || self.is_html_element(element, "optgroup"))
            {
                let descendants: Vec<NodeId> = self.descendants(element).collect();
                for d in descendants {
                    if self.node(d).is_element() {
                        self.invalidations.push(Invalidation::State {
                            node: d,
                            changed: bmux_css::selectors::ElementState(
                                bmux_css::selectors::ElementState::DISABLED.0
                                    | bmux_css::selectors::ElementState::ENABLED.0,
                            ),
                        });
                    }
                }
            }
        }
    }

    // ----- id index -------------------------------------------------------------------

    fn id_index_add(&mut self, root: NodeId, id: Atom, element: NodeId) {
        let list = self.id_index.entry((root, id)).or_default();
        if !list.contains(&element) {
            list.push(element);
        }
    }

    fn id_index_remove(&mut self, root: NodeId, id: Atom, element: NodeId) {
        if let Some(list) = self.id_index.get_mut(&(root, id)) {
            list.retain(|&e| e != element);
            if list.is_empty() {
                self.id_index.remove(&(root, id));
            }
        }
    }

    /// Add (or remove) `node`'s inclusive descendants to the tree of `root`, a document or
    /// shadow root: the flags that say so, and the ids in its index.
    pub(crate) fn index_tree(&mut self, node: NodeId, root: NodeId, add: bool) {
        let scope = if self.node(root).is_document() {
            NodeFlags::IN_DOCUMENT
        } else {
            NodeFlags::IN_SHADOW_TREE
        };
        let mut next = Some(node);
        while let Some(current) = next {
            self.node_mut(current).flags.set(scope, add);
            if let Some(id) = self.element_data(current).and_then(|e| e.id) {
                if add {
                    self.id_index_add(root, id, current);
                } else {
                    self.id_index_remove(root, id, current);
                }
            }
            next = self.next_in_tree(current, node);
        }
    }

    /// `getElementById(id)` on a document, shadow root, fragment or element subtree.
    #[must_use]
    pub fn get_element_by_id(&self, root: NodeId, id: &str) -> Option<NodeId> {
        if id.is_empty() {
            return None;
        }
        let atom = self.lookup_atom(id)?;
        let n = self.get(root)?;
        if matches!(n.data, NodeData::Document(_) | NodeData::ShadowRoot(_)) {
            let list = self.id_index.get(&(root, atom))?;
            return list.iter().copied().reduce(|best, candidate| {
                if self.precedes(candidate, best) {
                    candidate
                } else {
                    best
                }
            });
        }
        self.descendants(root)
            .find(|&d| self.element_data(d).and_then(|e| e.id) == Some(atom))
    }

    /// The elements that `name` stands for as a global of a page, in tree order: those of the
    /// document with that `id`, and the forms, images, frames and the like with that `name`.
    #[must_use]
    pub fn named_elements(&self, name: &str) -> Vec<NodeId> {
        let Some(atom) = self.lookup_atom(name).filter(|_| !name.is_empty()) else {
            return Vec::new();
        };
        let document = self.document();
        let ids = self.id_index.get(&(document, atom)).into_iter().flatten();
        let names = self.name_index.get(&atom).into_iter().flatten();
        let names = names.filter(|&&node| {
            self.get(node).is_some_and(|n| {
                n.flags.contains(NodeFlags::IN_DOCUMENT)
                    && n.owner == document
                    && self.attr(node, "name") == Some(name)
            })
        });
        let mut found: Vec<NodeId> = ids.chain(names).copied().collect();
        if found.len() > 1 {
            found.sort_unstable();
            found.dedup();
            found.sort_by(|&a, &b| {
                if a == b {
                    Ordering::Equal
                } else if self.precedes(a, b) {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            });
        }
        found
    }

    /// Lists `element`, which got `name` just now (see `Dom::name_index`).
    fn name_index_add(&mut self, element: NodeId, name: Atom) {
        let mut list = self.name_index.remove(&name).unwrap_or_default();
        if list.len() == list.capacity() {
            let text = self.atom(name);
            list.sort_unstable();
            list.dedup();
            list.retain(|&node| self.get(node).is_some() && self.attr(node, "name") == Some(text));
            // (Room for as many again, so the next look at all of them is far off.)
            list.reserve(list.len().max(4));
        }
        if list.last() != Some(&element) {
            list.push(element);
        }
        self.name_index.insert(name, list);
    }

    /// The `id` attribute (`""` when absent).
    #[must_use]
    pub fn element_id(&self, element: NodeId) -> &str {
        self.element_data(element)
            .and_then(|d| d.id)
            .map_or("", |id| self.atom(id))
    }

    /// The cached class list.
    #[must_use]
    pub fn class_list(&self, element: NodeId) -> Vec<&str> {
        self.element_data(element)
            .map_or_default(|d| d.classes.iter().map(|&c| self.atom(c)).collect())
    }

    // ----- DOMTokenList -----------------------------------------------------------------

    /// The tokens of a `DOMTokenList` over the no-namespace attribute `attribute`.
    #[must_use]
    pub fn token_list(&self, element: NodeId, attribute: &str) -> Vec<String> {
        let mut tokens: Vec<String> = Vec::new();
        if let Some(value) = self.attr(element, attribute) {
            for token in names::split_ascii_whitespace(value) {
                if !tokens.iter().any(|t| t == token) {
                    tokens.push(token.to_string());
                }
            }
        }
        tokens
    }

    fn validate_token(token: &str) -> DomResult<()> {
        if token.is_empty() {
            return Err(DomError::Syntax);
        }
        if token.chars().any(names::is_ascii_whitespace) {
            return Err(DomError::InvalidCharacter);
        }
        Ok(())
    }

    fn token_list_update(&mut self, element: NodeId, attribute: &str, tokens: &[String]) {
        if !self.has_attr(element, attribute) && tokens.is_empty() {
            return;
        }
        self.set_attr(element, attribute, &tokens.join(" "));
    }

    /// `DOMTokenList.contains(token)`.
    #[must_use]
    pub fn token_list_contains(&self, element: NodeId, attribute: &str, token: &str) -> bool {
        self.token_list(element, attribute)
            .iter()
            .any(|t| t == token)
    }

    /// `DOMTokenList.add(...tokens)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::Syntax`] for an empty token, [`DomError::InvalidCharacter`] for one
    ///   containing whitespace.
    pub fn token_list_add(
        &mut self,
        element: NodeId,
        attribute: &str,
        tokens: &[&str],
    ) -> DomResult<()> {
        for token in tokens {
            Self::validate_token(token)?;
        }
        let mut list = self.token_list(element, attribute);
        for token in tokens {
            if !list.iter().any(|t| t == token) {
                list.push((*token).to_string());
            }
        }
        self.token_list_update(element, attribute, &list);
        Ok(())
    }

    /// `DOMTokenList.remove(...tokens)`.
    ///
    /// # Errors
    ///
    /// * As for [`Dom::token_list_add`].
    pub fn token_list_remove(
        &mut self,
        element: NodeId,
        attribute: &str,
        tokens: &[&str],
    ) -> DomResult<()> {
        for token in tokens {
            Self::validate_token(token)?;
        }
        let mut list = self.token_list(element, attribute);
        list.retain(|t| !tokens.contains(&t.as_str()));
        self.token_list_update(element, attribute, &list);
        Ok(())
    }

    /// `DOMTokenList.toggle(token, force)`. Returns whether the token is now present.
    ///
    /// # Errors
    ///
    /// * As for [`Dom::token_list_add`].
    pub fn token_list_toggle(
        &mut self,
        element: NodeId,
        attribute: &str,
        token: &str,
        force: Option<bool>,
    ) -> DomResult<bool> {
        Self::validate_token(token)?;
        let mut list = self.token_list(element, attribute);
        if list.iter().any(|t| t == token) {
            if force == Some(true) {
                return Ok(true);
            }
            list.retain(|t| t != token);
            self.token_list_update(element, attribute, &list);
            return Ok(false);
        }
        if force == Some(false) {
            return Ok(false);
        }
        list.push(token.to_string());
        self.token_list_update(element, attribute, &list);
        Ok(true)
    }

    /// `DOMTokenList.replace(token, newToken)`. Returns whether `token` was present.
    ///
    /// # Errors
    ///
    /// * As for [`Dom::token_list_add`].
    pub fn token_list_replace(
        &mut self,
        element: NodeId,
        attribute: &str,
        token: &str,
        new_token: &str,
    ) -> DomResult<bool> {
        Self::validate_token(token)?;
        Self::validate_token(new_token)?;
        let mut list = self.token_list(element, attribute);
        let Some(index) = list.iter().position(|t| t == token) else {
            return Ok(false);
        };
        if list.iter().any(|t| t == new_token) {
            list.remove(index);
            // Keep the first occurrence position of the new token (spec: replace the first of
            // token / newToken, remove the rest).
            let first_new = list.iter().position(|t| t == new_token).unwrap_or(index);
            if index < first_new {
                list.retain(|t| t != new_token);
                list.insert(index, new_token.to_string());
            }
        } else {
            list[index] = new_token.to_string();
        }
        self.token_list_update(element, attribute, &list);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element() -> (Dom, NodeId) {
        let mut dom = Dom::new();
        let doc = dom.document();
        let el = dom.create_element(doc, "div").unwrap();
        dom.append_child(doc, el).unwrap();
        (dom, el)
    }

    #[test]
    fn set_get_remove() {
        let (mut dom, el) = element();
        dom.set_attribute(el, "Title", "x").unwrap();
        assert_eq!(dom.get_attribute(el, "title").as_deref(), Some("x"));
        assert_eq!(dom.get_attribute(el, "TITLE").as_deref(), Some("x"));
        assert_eq!(dom.attribute_names(el), vec!["title"]);
        dom.set_attribute(el, "title", "y").unwrap();
        assert_eq!(dom.attributes(el).len(), 1);
        assert!(dom.remove_attribute(el, "title"));
        assert!(!dom.remove_attribute(el, "title"));
        assert!(!dom.has_attributes(el));
        assert_eq!(
            dom.set_attribute(el, "a b", "x"),
            Err(DomError::InvalidCharacter)
        );
    }

    #[test]
    fn named_elements_are_in_tree_order() {
        let (mut dom, root) = element();
        let document = dom.document();
        let first = dom.create_element(document, "form").unwrap();
        let second = dom.create_element(document, "a").unwrap();
        dom.set_attribute(second, "id", "x").unwrap();
        dom.append_child(root, second).unwrap();
        assert_eq!(dom.named_elements("x"), [second]);
        dom.set_attribute(first, "name", "x").unwrap();
        assert_eq!(dom.named_elements("x"), [second]);
        dom.insert_before(root, first, Some(second)).unwrap();
        assert_eq!(dom.named_elements("x"), [first, second]);
        // A link's name does not count.
        dom.set_attribute(second, "name", "y").unwrap();
        assert_eq!(dom.named_elements("y"), []);
        assert_eq!(dom.named_elements(""), []);
        dom.remove_attribute(first, "name");
        assert_eq!(dom.named_elements("x"), [second]);
        // An element with both counts once, and what lost the name does not pile up.
        dom.set_attribute(first, "id", "x").unwrap();
        for _ in 0..1000 {
            let image = dom.create_element(document, "img").unwrap();
            dom.set_attribute(image, "name", "x").unwrap();
            dom.set_attribute(image, "name", "z").unwrap();
            dom.set_attribute(first, "name", "x").unwrap();
        }
        assert_eq!(dom.named_elements("x"), [first, second]);
        let x = dom.lookup_atom("x").unwrap();
        assert!(dom.name_index[&x].len() < 20);
    }

    #[test]
    fn namespaced_attributes() {
        let (mut dom, el) = element();
        dom.set_attribute_ns(el, Some(crate::node::XLINK_NS), "xlink:href", "#a")
            .unwrap();
        dom.set_attribute_ns(el, Some("urn:x"), "p:href", "#b")
            .unwrap();
        assert_eq!(
            dom.get_attribute_ns(el, Some(crate::node::XLINK_NS), "href")
                .as_deref(),
            Some("#a")
        );
        assert_eq!(dom.get_attribute(el, "p:href").as_deref(), Some("#b"));
        assert_eq!(dom.get_attribute(el, "href"), None);
        dom.set_attribute_ns(el, Some("urn:x"), "q:href", "#c")
            .unwrap();
        assert_eq!(dom.get_attribute(el, "p:href").as_deref(), Some("#c"));
        assert!(dom.remove_attribute_ns(el, Some("urn:x"), "href"));
        assert_eq!(
            dom.set_attribute_ns(el, None, "a:b", ""),
            Err(DomError::Namespace)
        );
    }

    #[test]
    fn toggle() {
        let (mut dom, el) = element();
        assert_eq!(dom.toggle_attribute(el, "hidden", None), Ok(true));
        assert_eq!(dom.toggle_attribute(el, "hidden", Some(true)), Ok(true));
        assert_eq!(dom.toggle_attribute(el, "hidden", None), Ok(false));
        assert_eq!(dom.toggle_attribute(el, "hidden", Some(false)), Ok(false));
        assert!(!dom.has_attribute(el, "hidden"));
    }

    #[test]
    fn id_index_tracks_changes() {
        let (mut dom, el) = element();
        let doc = dom.document();
        dom.set_attribute(el, "id", "a").unwrap();
        assert_eq!(dom.get_element_by_id(doc, "a"), Some(el));
        let child = dom.create_element(doc, "span").unwrap();
        dom.set_attribute(child, "id", "a").unwrap();
        dom.append_child(el, child).unwrap();
        assert_eq!(dom.get_element_by_id(doc, "a"), Some(el));
        dom.set_attribute(el, "id", "b").unwrap();
        assert_eq!(dom.get_element_by_id(doc, "a"), Some(child));
        assert_eq!(dom.get_element_by_id(doc, "b"), Some(el));
        dom.remove(child);
        assert_eq!(dom.get_element_by_id(doc, "a"), None);
        assert_eq!(dom.get_element_by_id(child, "a"), None);
        dom.append_child(el, child).unwrap();
        assert_eq!(dom.get_element_by_id(doc, "a"), Some(child));
        assert_eq!(dom.get_element_by_id(el, "a"), Some(child));
        assert_eq!(dom.get_element_by_id(doc, ""), None);
    }

    #[test]
    fn class_list_and_token_list() {
        let (mut dom, el) = element();
        dom.set_attribute(el, "class", " a b  a ").unwrap();
        assert_eq!(dom.class_list(el), vec!["a", "b"]);
        dom.token_list_add(el, "class", &["c"]).unwrap();
        assert_eq!(dom.get_attribute(el, "class").as_deref(), Some("a b c"));
        dom.token_list_remove(el, "class", &["a"]).unwrap();
        assert_eq!(dom.token_list_toggle(el, "class", "b", None), Ok(false));
        assert_eq!(dom.token_list_toggle(el, "class", "d", None), Ok(true));
        assert_eq!(dom.token_list_replace(el, "class", "c", "e"), Ok(true));
        assert_eq!(dom.token_list_replace(el, "class", "zz", "e"), Ok(false));
        assert_eq!(dom.get_attribute(el, "class").as_deref(), Some("e d"));
        assert_eq!(
            dom.token_list_add(el, "class", &[""]),
            Err(DomError::Syntax)
        );
        assert_eq!(
            dom.token_list_add(el, "class", &["a b"]),
            Err(DomError::InvalidCharacter)
        );
        assert!(dom.token_list_contains(el, "class", "d"));
        // Removing from an absent attribute does not create it.
        let other = dom.create_element(dom.document(), "p").unwrap();
        dom.token_list_remove(other, "class", &["x"]).unwrap();
        assert!(!dom.has_attribute(other, "class"));
        dom.token_list_replace(el, "class", "e", "d").unwrap();
        assert_eq!(dom.get_attribute(el, "class").as_deref(), Some("d"));
    }

    #[test]
    fn style_attribute_is_parsed() {
        let (mut dom, el) = element();
        dom.set_attribute(el, "style", "color: red").unwrap();
        assert!(dom.element_data(el).unwrap().style.is_some());
        dom.remove_attribute(el, "style");
        assert!(dom.element_data(el).unwrap().style.is_none());
    }
}
