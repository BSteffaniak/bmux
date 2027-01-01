//! The arena: allocation, generational ids, node creation and tree navigation.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use crate::error::{DomError, DomResult};
use crate::events::{EventTarget, Listener};
use crate::forms::FormState;
use crate::memory::{listener_bytes, node_bytes};
use crate::names;
use crate::node::{
    Atom, Attr, DoctypeData, DocumentData, ElementData, Interner, Node, NodeData, NodeFlags,
    NodeId, NodeType, Ns, QualName, QuirksMode, ScriptFlags, utf16_len,
};
use crate::observer::{ObserverData, ObserverId, Registration};
use crate::range::{RangeData, RangeId, SelectionData};
use crate::selector_cache::SelectorCache;
use crate::shadow::{SlotState, SlottableState};
use crate::style::Invalidation;
use crate::traversal::{IteratorData, IteratorId};

#[derive(Debug, Clone)]
pub struct Slot {
    generation: NonZeroU32,
    node: Option<Node>,
}

/// Something the DOM asks its host to do after an activation behaviour or a parser hook ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activation {
    /// Follow the hyperlink of an `a` or `area` element.
    FollowHyperlink(NodeId),
    /// Submit a form, with the submitter.
    SubmitForm {
        /// The form.
        form: NodeId,
        /// The submit button, if any.
        submitter: Option<NodeId>,
    },
    /// A connected `script` element became ready to prepare (*post-connection steps*).
    ScriptConnected(NodeId),
}

/// An owned DOM: an arena of nodes from any number of documents, with the side tables for
/// observers, listeners, ranges, slots and indexes.
///
/// [`Dom::new`] creates an HTML document with a browsing context, the
/// [`Dom::document`]. Nodes are created detached and live until [`Dom::free`] frees their
/// (detached) subtree, so a script engine controls lifetimes.
#[derive(Debug, Clone)]
pub struct Dom {
    slots: Vec<Slot>,
    free_slots: Vec<u32>,
    live: usize,
    pub(crate) atoms: Interner,
    /// What nodes and listeners hold (see [`Dom::memory_bytes`]).
    pub(crate) bytes: usize,
    /// What the strings of `invalidations` hold.
    pub(crate) invalidation_bytes: usize,
    pub(crate) memory_limit: usize,
    /// Stands for every node that markup past the memory limit makes.
    pub(crate) left_out: Option<NodeId>,
    document: NodeId,
    /// Incremented on every tree or attribute mutation (live collections compare it).
    version: u64,
    /// Incremented when the tree's shape changes: a node is linked or unlinked, a shadow
    /// root is attached, or slot assignments change (box trees compare it).
    structure_version: u64,
    pub(crate) ranges: BTreeMap<RangeId, RangeData>,
    pub(crate) next_range: u64,
    pub(crate) iterators: BTreeMap<IteratorId, IteratorData>,
    pub(crate) next_iterator: u64,
    pub(crate) observers: BTreeMap<ObserverId, ObserverData>,
    pub(crate) next_observer: u64,
    pub(crate) registrations: BTreeMap<NodeId, Vec<Registration>>,
    pub(crate) mutation_microtask_queued: bool,
    pub(crate) listeners: BTreeMap<EventTarget, Vec<Listener>>,
    pub(crate) next_listener: u64,
    pub(crate) slottables: BTreeMap<NodeId, SlottableState>,
    pub(crate) slot_states: BTreeMap<NodeId, SlotState>,
    pub(crate) signal_slots: Vec<NodeId>,
    /// `(tree root, id) -> elements`, for documents and shadow roots.
    pub(crate) id_index: BTreeMap<(NodeId, Atom), Vec<NodeId>>,
    /// `name -> elements` that are globals by that name. Elements stay listed when they lose
    /// it, leave the tree or are gone; a lookup checks them, and a full list drops them.
    pub(crate) name_index: BTreeMap<Atom, Vec<NodeId>>,
    pub(crate) invalidations: Vec<Invalidation>,
    /// Connected nodes removed since [`Dom::take_removed`], reported by style flushes;
    /// `None` once more than a bounded number piled up untaken.
    pub(crate) removed: Option<Vec<(NodeId, NodeId)>>,
    /// Nodes marked for restyling since the last clear (and parents of removed nodes,
    /// whose dirty paths go): clearing and finding dirty children start from these instead
    /// of walking the dirty paths down. `None` once too many piled up.
    pub(crate) style_marked: Option<Vec<NodeId>>,
    /// The same for layout dirty bits.
    pub(crate) layout_marked: Option<Vec<NodeId>>,
    /// A shadow root was attached or a slot element created: the flat tree differs from
    /// the node tree somewhere.
    pub(crate) flat_tree_used: bool,
    /// Nodes linked into or unlinked from connected parents since
    /// [`Dom::take_child_list_changes`]: (node, parent, inserted). `None` once too many
    /// piled up untaken.
    pub(crate) child_lists: Option<Vec<(NodeId, NodeId, bool)>>,
    /// The ASCII-lowercase local names of the element children of wide parents, with
    /// counts, kept up to date once listed (child list invalidations read them instead of
    /// visiting every child).
    pub(crate) child_names: BTreeMap<NodeId, BTreeMap<Box<str>, u32>>,
    /// See [`Dom::sheet_version`].
    pub(crate) sheet_version: u64,
    /// See [`Dom::order_version`].
    pub(crate) order_version: u64,
    pub(crate) activations: Vec<Activation>,
    /// The `<iframe>`s put into the document since [`Dom::take_inserted_frames`].
    pub(crate) inserted_frames: Vec<NodeId>,
    pub(crate) known: KnownAtoms,
    /// Elements that had a top-layer or target state set ([`Dom::top_layer_and_targets`]);
    /// entries whose state was cleared or that were removed are dropped when listed.
    pub(crate) flagged: std::collections::BTreeSet<NodeId>,
    /// Modal dialogs and shown popovers, the lowest first.
    pub(crate) top_layer: Vec<crate::top_layer::TopLayerEntry>,
    /// Changes with `top_layer`.
    pub(crate) top_layer_version: u64,
    /// The `returnValue` of dialogs that have one.
    pub(crate) dialog_values: BTreeMap<NodeId, String>,
    /// What the selector texts queries used lately parse to.
    pub(crate) selectors: SelectorCache,
}

/// Atoms of element names the hot paths compare against.
#[derive(Debug, Clone, Copy)]
pub struct KnownAtoms {
    pub(crate) select: Atom,
    pub(crate) optgroup: Atom,
    pub(crate) option: Atom,
    pub(crate) script: Atom,
    pub(crate) iframe: Atom,
    pub(crate) slot: Atom,
    pub(crate) template: Atom,
}

impl KnownAtoms {
    fn new(atoms: &mut Interner) -> Self {
        Self {
            select: atoms.intern("select"),
            optgroup: atoms.intern("optgroup"),
            option: atoms.intern("option"),
            script: atoms.intern("script"),
            iframe: atoms.intern("iframe"),
            slot: atoms.intern("slot"),
            template: atoms.intern("template"),
        }
    }
}

impl Default for Dom {
    fn default() -> Self {
        Self::new()
    }
}

/// Child list changes kept for `Dom::take_child_list_changes`.
const CHILD_LIST_LIMIT: usize = 4096;

impl Dom {
    /// An arena holding one empty HTML document with a browsing context.
    #[must_use]
    pub fn new() -> Self {
        let mut atoms = Interner::default();
        let known = KnownAtoms::new(&mut atoms);
        let mut dom = Self {
            slots: Vec::new(),
            free_slots: Vec::new(),
            live: 0,
            atoms,
            bytes: 0,
            invalidation_bytes: 0,
            memory_limit: usize::MAX,
            left_out: None,
            known,
            document: NodeId::new(0, NonZeroU32::MIN),
            version: 0,
            structure_version: 0,
            ranges: BTreeMap::new(),
            next_range: 1,
            iterators: BTreeMap::new(),
            next_iterator: 1,
            observers: BTreeMap::new(),
            next_observer: 1,
            registrations: BTreeMap::new(),
            mutation_microtask_queued: false,
            listeners: BTreeMap::new(),
            next_listener: 1,
            slottables: BTreeMap::new(),
            slot_states: BTreeMap::new(),
            signal_slots: Vec::new(),
            id_index: BTreeMap::new(),
            name_index: BTreeMap::new(),
            invalidations: Vec::new(),
            removed: Some(Vec::new()),
            style_marked: Some(Vec::new()),
            layout_marked: Some(Vec::new()),
            flat_tree_used: false,
            child_lists: Some(Vec::new()),
            child_names: BTreeMap::new(),
            sheet_version: 0,
            order_version: 0,
            activations: Vec::new(),
            inserted_frames: Vec::new(),
            flagged: std::collections::BTreeSet::new(),
            top_layer: Vec::new(),
            top_layer_version: 0,
            dialog_values: BTreeMap::new(),
            selectors: SelectorCache::default(),
        };
        let document = dom.create_document(true);
        if let NodeData::Document(data) = &mut dom.node_mut(document).data {
            data.has_browsing_context = true;
            data.allow_declarative_shadow_roots = true;
        }
        dom.node_mut(document).flags.set(NodeFlags::CONNECTED, true);
        dom.document = document;
        dom
    }

    /// The arena's main document (the one [`Dom::new`] created).
    #[must_use]
    pub const fn document(&self) -> NodeId {
        self.document
    }

    /// The mutation version: changes whenever a tree or attribute changes anywhere.
    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    pub(crate) const fn bump_version(&mut self) {
        self.version = self.version.wrapping_add(1);
    }

    /// The stylesheet version: changes whenever a `<style>`, `<link>`, `<base>` or
    /// `<meta>` element is inserted, removed, or has its attributes or contents changed
    /// (whatever may change the document's stylesheets, their URLs or their policy).
    #[must_use]
    pub const fn sheet_version(&self) -> u64 {
        self.sheet_version
    }

    /// Bump the stylesheet version when `node` may change the stylesheets (see
    /// [`Dom::sheet_version`]).
    pub(crate) fn note_sheet_owner(&mut self, node: NodeId) {
        if ["style", "link", "base", "meta"]
            .iter()
            .any(|name| self.is_html_element(node, name))
        {
            self.sheet_version = self.sheet_version.wrapping_add(1);
        }
    }

    /// The structure version: changes whenever a node is linked into or unlinked from a
    /// parent, a shadow root is attached, or a slot's assigned nodes change (not on
    /// attribute or character data changes).
    #[must_use]
    pub const fn structure_version(&self) -> u64 {
        self.structure_version
    }

    /// The order version: changes whenever the relative (flat) tree order of nodes that
    /// stay in the tree may change: a node linked a second time (moved), a shadow root
    /// attached or a slot's assigned nodes changed. Inserting new nodes and removing nodes
    /// keep it, so an order of nodes computed at one order version holds for those still
    /// there at the next.
    #[must_use]
    pub const fn order_version(&self) -> u64 {
        self.order_version
    }

    /// Whether the flat tree may differ from the node tree anywhere (a shadow root was
    /// attached or a slot element created).
    #[must_use]
    pub const fn flat_tree_used(&self) -> bool {
        self.flat_tree_used
    }

    /// The nodes linked into or unlinked from connected parents since the last call, as
    /// (node, parent, inserted) in order, or `None` when more piled up than are kept.
    pub const fn take_child_list_changes(&mut self) -> Option<Vec<(NodeId, NodeId, bool)>> {
        self.child_lists.replace(Vec::new())
    }

    /// Count `node`'s name among `parent`'s children's, when they are kept.
    pub(crate) fn note_child_name(&mut self, node: NodeId, parent: NodeId, inserted: bool) {
        if !self.child_names.contains_key(&parent) {
            return;
        }
        let Some(name) = self.local_name(node).map(str::to_ascii_lowercase) else {
            return;
        };
        let Some(names) = self.child_names.get_mut(&parent) else {
            return;
        };
        if inserted {
            *names.entry(name.into()).or_default() += 1;
        } else if let Some(count) = names.get_mut(name.as_str()) {
            *count -= 1;
            if *count == 0 {
                names.remove(name.as_str());
            }
        }
    }

    /// Note a child list change for [`Dom::take_child_list_changes`].
    pub(crate) fn note_child_list(&mut self, node: NodeId, parent: NodeId, inserted: bool) {
        if !self.node(parent).flags.contains(NodeFlags::CONNECTED) {
            return;
        }
        if let Some(list) = &mut self.child_lists {
            if list.len() >= CHILD_LIST_LIMIT {
                self.child_lists = None;
            } else {
                list.push((node, parent, inserted));
            }
        }
    }

    pub(crate) const fn bump_structure(&mut self) {
        self.structure_version = self.structure_version.wrapping_add(1);
    }

    /// The number of live nodes.
    #[must_use]
    pub const fn live_nodes(&self) -> usize {
        self.live
    }

    /// Resolve an interned string.
    #[must_use]
    pub fn atom(&self, atom: Atom) -> &str {
        self.atoms.resolve(atom)
    }

    /// Intern a string.
    pub fn intern(&mut self, text: &str) -> Atom {
        self.atoms.intern(text)
    }

    pub(crate) fn lookup_atom(&self, text: &str) -> Option<Atom> {
        self.atoms.get(text)
    }

    // ----- Allocation -------------------------------------------------------------------

    pub(crate) fn alloc(&mut self, owner: Option<NodeId>, data: NodeData) -> NodeId {
        self.live += 1;
        self.bytes += node_bytes(&data);
        if let Some(owner) = owner {
            self.count_nodes(owner, 1);
        }
        let id = if let Some(index) = self.free_slots.pop() {
            let slot = &mut self.slots[index as usize];
            NodeId::new(index, slot.generation)
        } else {
            let index = u32::try_from(self.slots.len()).expect("fewer than 2^32 nodes");
            self.slots.push(Slot {
                generation: NonZeroU32::MIN,
                node: None,
            });
            NodeId::new(index, NonZeroU32::MIN)
        };
        self.slots[id.index()].node = Some(Node {
            parent: None,
            first_child: None,
            last_child: None,
            prev_sibling: None,
            next_sibling: None,
            owner: owner.unwrap_or(id),
            flags: NodeFlags::default(),
            data,
        });
        id
    }

    /// Add to the nodes that belong to `document`, unless it is the main one.
    pub(crate) fn count_nodes(&mut self, document: NodeId, more: isize) {
        if document != self.document
            && self.is_alive(document)
            && let NodeData::Document(data) = &mut self.node_mut(document).data
        {
            data.nodes = data.nodes.saturating_add_signed(more);
        }
    }

    #[cfg(test)]
    pub(crate) fn live_node_data(&self) -> impl Iterator<Item = &Node> {
        self.slots.iter().filter_map(|slot| slot.node.as_ref())
    }

    /// Whether `id` names a live node.
    #[must_use]
    pub fn is_alive(&self, id: NodeId) -> bool {
        self.get(id).is_some()
    }

    /// The node `id` names, or `None` when the id is stale.
    #[must_use]
    pub fn get(&self, id: NodeId) -> Option<&Node> {
        self.slots
            .get(id.index())
            .filter(|slot| slot.generation == id_generation(id))
            .and_then(|slot| slot.node.as_ref())
    }

    /// The node `id` names.
    ///
    /// # Panics
    ///
    /// When the id is stale; use [`Dom::get`] to check.
    #[must_use]
    pub fn node(&self, id: NodeId) -> &Node {
        self.get(id).expect("stale NodeId")
    }

    pub(crate) fn node_mut(&mut self, id: NodeId) -> &mut Node {
        let slot = &mut self.slots[id.index()];
        assert!(slot.generation == id_generation(id), "stale NodeId");
        slot.node.as_mut().expect("stale NodeId")
    }

    pub(crate) fn check(&self, id: NodeId) -> DomResult<&Node> {
        self.get(id).ok_or(DomError::StaleNode)
    }

    pub(crate) fn element_data(&self, id: NodeId) -> Option<&ElementData> {
        self.get(id).and_then(Node::element)
    }

    pub(crate) fn element_data_mut(&mut self, id: NodeId) -> Option<&mut ElementData> {
        self.node_mut(id).element_mut()
    }

    /// Free `root` and its descendants (including template contents and shadow trees). The
    /// root must be detached and must not be the main document.
    ///
    /// # Errors
    ///
    /// * [`DomError::StaleNode`] for a stale id.
    /// * [`DomError::InvalidState`] when the node has a parent, or is the main document, one
    ///   that nodes elsewhere belong to, or one for the template contents of a document.
    pub fn free(&mut self, root: NodeId) -> DomResult<()> {
        let node = self.check(root)?;
        if node.parent.is_some() || root == self.document {
            return Err(DomError::InvalidState);
        }
        if let NodeData::ShadowRoot(data) = &node.data
            && self.is_alive(data.host)
        {
            return Err(DomError::InvalidState);
        }
        // (The list grows while it is walked: what a node holds comes after it.)
        let mut held = vec![root];
        let mut at = 0;
        while let Some(&id) = held.get(at) {
            at += 1;
            let mut child = self.node(id).first_child;
            while let Some(c) = child {
                held.push(c);
                child = self.node(c).next_sibling;
            }
            match &self.node(id).data {
                NodeData::Element(data) => {
                    held.extend(data.template_contents);
                    held.extend(data.shadow_root);
                }
                NodeData::Document(data) => held.extend(data.template_owner),
                _ => {}
            }
        }
        if let NodeData::Document(data) = &self.node(root).data {
            let inside = data
                .template_owner
                .and_then(|owner| self.document_data(owner))
                .map_or(0, |data| data.nodes);
            if data.template_owner_of.is_some()
                // (All that is held belongs to the two, except for the two themselves.)
                || data.nodes + inside > held.len() - 1 - usize::from(data.template_owner.is_some())
            {
                return Err(DomError::InvalidState);
            }
        }
        // (The documents last: freeing a node notes it there.)
        for id in held.into_iter().rev() {
            self.forget(id);
        }
        Ok(())
    }

    fn forget(&mut self, id: NodeId) {
        if self.get(id).is_some_and(Node::is_shadow_root) {
            self.id_index.retain(|(root, _), _| *root != id);
        }
        if let Some(list) = self.listeners.remove(&EventTarget::Node(id)) {
            self.note_bytes(list.iter().map(listener_bytes).sum(), 0);
        }
        if let Some(node) = self.get(id) {
            let owner = node.owner;
            self.note_bytes(node_bytes(&node.data), 0);
            if owner != id {
                self.count_nodes(owner, -1);
            }
        }
        self.registrations.remove(&id);
        self.slottables.remove(&id);
        self.slot_states.remove(&id);
        self.ranges
            .retain(|_, range| range.start.node != id && range.end.node != id);
        self.iterators
            .retain(|_, it| it.root != id && it.reference != id);
        let slot = &mut self.slots[id.index()];
        slot.node = None;
        // Generations stay below 2^20, so packed ids leave their top 12 bits to hosts
        // (frame namespaces); a slot reused a million times starts again at 1.
        slot.generation = slot
            .generation
            .checked_add(1)
            .filter(|next| next.get() < crate::node::GENERATION_LIMIT)
            .unwrap_or(NonZeroU32::MIN);
        self.free_slots
            .push(u32::try_from(id.index()).unwrap_or(u32::MAX));
        self.live -= 1;
    }

    // ----- Creation ---------------------------------------------------------------------

    /// Create a document (`document.implementation.createHTMLDocument` creates an HTML one
    /// with content; this creates an empty one). It has no browsing context, and what is in
    /// it does not count as connected ([`Dom::is_connected`]): nothing styles it, and its
    /// scripts do not run.
    pub fn create_document(&mut self, is_html: bool) -> NodeId {
        self.alloc(
            None,
            NodeData::Document(Box::new(DocumentData {
                is_html,
                quirks_mode: QuirksMode::NoQuirks,
                content_type: if is_html {
                    "text/html".to_string()
                } else {
                    "application/xml".to_string()
                },
                url: "about:blank".to_string(),
                has_browsing_context: false,
                allow_declarative_shadow_roots: false,
                template_owner: None,
                template_owner_of: None,
                nodes: 0,
                focused: None,
                hovered: None,
                active: None,
                selection: SelectionData::default(),
            })),
        )
    }

    /// `document.implementation.createHTMLDocument(title)`: a document with a doctype, `html`,
    /// `head`, optional `title`, and `body`.
    pub fn create_html_document(&mut self, title: Option<&str>) -> NodeId {
        let doc = self.create_document(true);
        let doctype = self.new_doctype(doc, "html", "", "");
        self.append_unchecked(doc, doctype);
        let html = self.new_html_element(doc, "html");
        self.append_unchecked(doc, html);
        let head = self.new_html_element(doc, "head");
        self.append_unchecked(html, head);
        if let Some(title) = title {
            let title_el = self.new_html_element(doc, "title");
            self.append_unchecked(head, title_el);
            let text = self.create_text(doc, title);
            self.append_unchecked(title_el, text);
        }
        let body = self.new_html_element(doc, "body");
        self.append_unchecked(html, body);
        doc
    }

    /// `createElement(localName)`: an element in the HTML namespace for HTML documents (the
    /// name lowercased) and in no namespace otherwise... except that XML documents whose
    /// content type is XHTML also use HTML.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidCharacter`] when the name is not a valid element local name.
    pub fn create_element(&mut self, document: NodeId, local_name: &str) -> DomResult<NodeId> {
        if !names::is_valid_element_local_name(local_name) {
            return Err(DomError::InvalidCharacter);
        }
        let data = self.document_data(document).ok_or(DomError::StaleNode)?;
        let html = data.is_html;
        let ns = if html || data.content_type == "application/xhtml+xml" {
            Ns::Html
        } else {
            Ns::None
        };
        let local = if html {
            local_name.to_ascii_lowercase()
        } else {
            local_name.to_string()
        };
        let local = self.atoms.intern(&local);
        Ok(self.new_element(
            document,
            QualName {
                ns,
                prefix: None,
                local,
            },
            Vec::new(),
        ))
    }

    /// `createElementNS(namespace, qualifiedName)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidCharacter`] or [`DomError::Namespace`] from *validate and
    ///   extract*.
    pub fn create_element_ns(
        &mut self,
        document: NodeId,
        namespace: Option<&str>,
        qualified_name: &str,
    ) -> DomResult<NodeId> {
        self.check(document)?;
        let name = self.validate_and_extract(namespace, qualified_name, false)?;
        Ok(self.new_element(document, name, Vec::new()))
    }

    /// *Validate and extract* a namespace and qualified name (for elements, or attributes
    /// when `attribute`).
    pub(crate) fn validate_and_extract(
        &mut self,
        namespace: Option<&str>,
        qualified_name: &str,
        attribute: bool,
    ) -> DomResult<QualName> {
        let namespace = namespace.filter(|ns| !ns.is_empty());
        let (prefix, local) = match qualified_name.split_once(':') {
            Some((prefix, local)) => (Some(prefix), local),
            None => (None, qualified_name),
        };
        if let Some(prefix) = prefix
            && !names::is_valid_namespace_prefix(prefix)
        {
            return Err(DomError::InvalidCharacter);
        }
        let valid_local = if attribute {
            names::is_valid_attribute_local_name(local)
        } else {
            names::is_valid_element_local_name(local)
        };
        if !valid_local {
            return Err(DomError::InvalidCharacter);
        }
        if prefix.is_some() && namespace.is_none() {
            return Err(DomError::Namespace);
        }
        if prefix == Some("xml") && namespace != Some(crate::node::XML_NS) {
            return Err(DomError::Namespace);
        }
        let xmlns_name = qualified_name == "xmlns" || prefix == Some("xmlns");
        if xmlns_name && namespace != Some(crate::node::XMLNS_NS) {
            return Err(DomError::Namespace);
        }
        if namespace == Some(crate::node::XMLNS_NS) && !xmlns_name {
            return Err(DomError::Namespace);
        }
        let ns = Ns::from_url(namespace.unwrap_or(""), &mut self.atoms);
        let prefix = prefix.map(|p| self.atoms.intern(p));
        let local = self.atoms.intern(local);
        Ok(QualName { ns, prefix, local })
    }

    pub(crate) fn new_html_element(&mut self, document: NodeId, local: &str) -> NodeId {
        let local = self.atoms.intern(local);
        self.new_element(
            document,
            QualName {
                ns: Ns::Html,
                prefix: None,
                local,
            },
            Vec::new(),
        )
    }

    /// Create an element with a name and attributes, no validation (the parser's path).
    pub(crate) fn new_element(
        &mut self,
        document: NodeId,
        name: QualName,
        attrs: Vec<Attr>,
    ) -> NodeId {
        let local = self.atoms.resolve(name.local);
        let html = name.ns == Ns::Html;
        if html && local == "slot" {
            self.flat_tree_used = true;
        }
        let defined = !(html && names::is_valid_custom_element_name(local));
        let form = (html && matches!(local, "input" | "textarea" | "select" | "option"))
            .then(|| Box::new(FormState::default()));
        let template = html && local == "template";
        let data = ElementData {
            name,
            attrs: Vec::new(),
            id: None,
            classes: Vec::new(),
            style: None,
            template_contents: None,
            shadow_root: None,
            user_state: bmux_css::selectors::ElementState::EMPTY,
            defined,
            form,
            script: ScriptFlags::default(),
            form_owner: None,
        };
        let id = self.alloc(Some(document), NodeData::Element(Box::new(data)));
        for attr in attrs {
            self.init_attribute(id, attr);
        }
        self.init_form_state(id);
        if template {
            let owner = self.template_contents_owner(document);
            let contents = self.alloc(Some(owner), NodeData::Fragment { host: Some(id) });
            if let Some(data) = self.element_data_mut(id) {
                data.template_contents = Some(contents);
            }
        }
        id
    }

    /// The *appropriate template contents owner document* of `document`.
    pub(crate) fn template_contents_owner(&mut self, document: NodeId) -> NodeId {
        let Some(data) = self.document_data(document) else {
            return document;
        };
        if data.template_owner_of.is_some() {
            return document;
        }
        if let Some(owner) = data.template_owner {
            return owner;
        }
        let is_html = data.is_html;
        let owner = self.create_document(is_html);
        if let NodeData::Document(data) = &mut self.node_mut(owner).data {
            data.template_owner_of = Some(document);
        }
        if let NodeData::Document(data) = &mut self.node_mut(document).data {
            data.template_owner = Some(owner);
        }
        owner
    }

    /// `createTextNode(data)`.
    pub fn create_text(&mut self, document: NodeId, data: &str) -> NodeId {
        self.alloc(Some(document), NodeData::Text(data.to_string()))
    }

    /// `createComment(data)`.
    pub fn create_comment(&mut self, document: NodeId, data: &str) -> NodeId {
        self.alloc(Some(document), NodeData::Comment(data.to_string()))
    }

    /// `createCDATASection(data)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::NotSupported`] in HTML documents.
    /// * [`DomError::InvalidCharacter`] when `data` contains `]]>`.
    pub fn create_cdata_section(&mut self, document: NodeId, data: &str) -> DomResult<NodeId> {
        if self
            .document_data(document)
            .ok_or(DomError::StaleNode)?
            .is_html
        {
            return Err(DomError::NotSupported);
        }
        if data.contains("]]>") {
            return Err(DomError::InvalidCharacter);
        }
        Ok(self.alloc(Some(document), NodeData::CData(data.to_string())))
    }

    /// `createProcessingInstruction(target, data)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidCharacter`] when the target is not an XML name or the data
    ///   contains `?>`.
    pub fn create_processing_instruction(
        &mut self,
        document: NodeId,
        target: &str,
        data: &str,
    ) -> DomResult<NodeId> {
        self.check(document)?;
        if !names::is_xml_name(target) || data.contains("?>") {
            return Err(DomError::InvalidCharacter);
        }
        Ok(self.alloc(
            Some(document),
            NodeData::ProcessingInstruction {
                target: target.to_string(),
                data: data.to_string(),
            },
        ))
    }

    /// `createDocumentFragment()`.
    pub fn create_document_fragment(&mut self, document: NodeId) -> NodeId {
        self.alloc(Some(document), NodeData::Fragment { host: None })
    }

    /// `document.implementation.createDocumentType(name, publicId, systemId)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidCharacter`] when the name is not a valid doctype name.
    pub fn create_document_type(
        &mut self,
        document: NodeId,
        name: &str,
        public_id: &str,
        system_id: &str,
    ) -> DomResult<NodeId> {
        self.check(document)?;
        if !names::is_valid_doctype_name(name) {
            return Err(DomError::InvalidCharacter);
        }
        Ok(self.new_doctype(document, name, public_id, system_id))
    }

    pub(crate) fn new_doctype(
        &mut self,
        document: NodeId,
        name: &str,
        public_id: &str,
        system_id: &str,
    ) -> NodeId {
        self.alloc(
            Some(document),
            NodeData::Doctype(Box::new(DoctypeData {
                name: name.to_string(),
                public_id: public_id.to_string(),
                system_id: system_id.to_string(),
            })),
        )
    }

    // ----- Document data ----------------------------------------------------------------

    /// A document's data.
    #[must_use]
    pub fn document_data(&self, document: NodeId) -> Option<&DocumentData> {
        match &self.get(document)?.data {
            NodeData::Document(data) => Some(data),
            _ => None,
        }
    }

    pub(crate) fn document_data_mut(&mut self, document: NodeId) -> Option<&mut DocumentData> {
        match &mut self.node_mut(document).data {
            NodeData::Document(data) => Some(data),
            _ => None,
        }
    }

    /// Set a document's mode.
    pub fn set_quirks_mode(&mut self, document: NodeId, mode: QuirksMode) {
        if let Some(data) = self.document_data_mut(document) {
            data.quirks_mode = mode;
        }
    }

    /// Set a document's URL.
    pub fn set_document_url(&mut self, document: NodeId, url: &str) {
        if let Some(data) = self.document_data_mut(document) {
            data.url = url.to_string();
        }
    }

    /// Whether `node`'s node document is an HTML document.
    #[must_use]
    pub fn in_html_document(&self, node: NodeId) -> bool {
        self.document_data(self.node(node).owner)
            .is_some_and(|data| data.is_html)
    }

    /// The node document (`ownerDocument` is this, except `None` for documents).
    #[must_use]
    pub fn node_document(&self, node: NodeId) -> NodeId {
        self.node(node).owner
    }

    /// `ownerDocument`.
    #[must_use]
    pub fn owner_document(&self, node: NodeId) -> Option<NodeId> {
        let n = self.node(node);
        (!n.is_document()).then_some(n.owner)
    }

    // ----- Names and values -------------------------------------------------------------

    /// `nodeType`.
    #[must_use]
    pub fn node_type(&self, node: NodeId) -> NodeType {
        self.node(node).node_type()
    }

    /// An element's qualified name.
    #[must_use]
    pub fn element_name(&self, node: NodeId) -> Option<QualName> {
        self.element_data(node).map(|data| data.name)
    }

    /// An element's local name.
    #[must_use]
    pub fn local_name(&self, node: NodeId) -> Option<&str> {
        self.element_data(node)
            .map(|data| self.atoms.resolve(data.name.local))
    }

    /// An element's namespace URL (`None` for the null namespace).
    #[must_use]
    pub fn namespace_uri(&self, node: NodeId) -> Option<&str> {
        self.element_data(node)
            .map(|data| data.name.ns.url(&self.atoms))
            .filter(|url| !url.is_empty())
    }

    /// An element's namespace prefix.
    #[must_use]
    pub fn prefix(&self, node: NodeId) -> Option<&str> {
        self.element_data(node)
            .and_then(|data| data.name.prefix)
            .map(|p| self.atoms.resolve(p))
    }

    /// Whether `node` is the HTML element `local`.
    #[must_use]
    pub fn is_html_element(&self, node: NodeId, local: &str) -> bool {
        self.element_data(node).is_some_and(|data| {
            data.name.ns == Ns::Html && self.atoms.resolve(data.name.local) == local
        })
    }

    /// Whether `node` is the HTML element whose local name is `local` (an interned atom).
    pub(crate) fn is_html_atom(&self, node: NodeId, local: Atom) -> bool {
        self.element_data(node)
            .is_some_and(|data| data.name.ns == Ns::Html && data.name.local == local)
    }

    /// The HTML elements at and below `root` whose name has a hyphen, as the names of all custom
    /// elements do, in tree order; what is in a shadow tree comes before its host's children.
    #[must_use]
    pub fn hyphenated_elements(&self, root: NodeId) -> Vec<NodeId> {
        let mut found = Vec::new();
        let mut next = vec![root];
        while let Some(node) = next.pop() {
            let data = self.element_data(node);
            if data.is_some_and(|data| {
                data.name.ns == Ns::Html && self.atoms.resolve(data.name.local).contains('-')
            }) {
                found.push(node);
            }
            let mut child = self.last_child(node);
            while let Some(at) = child {
                next.push(at);
                child = self.previous_sibling(at);
            }
            next.extend(data.and_then(|data| data.shadow_root));
        }
        found
    }

    /// Whether `node` is an element in the HTML namespace.
    #[must_use]
    pub fn is_html_namespace(&self, node: NodeId) -> bool {
        self.element_data(node)
            .is_some_and(|data| data.name.ns == Ns::Html)
    }

    /// An element's qualified name (`prefix:local`).
    #[must_use]
    pub fn qualified_name(&self, node: NodeId) -> Option<String> {
        let data = self.element_data(node)?;
        let local = self.atoms.resolve(data.name.local);
        Some(data.name.prefix.map_or_else(
            || local.to_string(),
            |prefix| format!("{}:{local}", self.atoms.resolve(prefix)),
        ))
    }

    /// `tagName`: the qualified name, uppercased for HTML elements in HTML documents.
    #[must_use]
    pub fn tag_name(&self, node: NodeId) -> Option<String> {
        let mut name = self.qualified_name(node)?;
        if self.is_html_namespace(node) && self.in_html_document(node) {
            name.make_ascii_uppercase();
        }
        Some(name)
    }

    /// `nodeName`.
    #[must_use]
    pub fn node_name(&self, node: NodeId) -> String {
        match &self.node(node).data {
            NodeData::Element(_) => self.tag_name(node).unwrap_or_default(),
            NodeData::Text(_) => "#text".to_string(),
            NodeData::CData(_) => "#cdata-section".to_string(),
            NodeData::Comment(_) => "#comment".to_string(),
            NodeData::ProcessingInstruction { target, .. } => target.clone(),
            NodeData::Document(_) => "#document".to_string(),
            NodeData::Doctype(data) => data.name.clone(),
            NodeData::Fragment { .. } | NodeData::ShadowRoot(_) => "#document-fragment".to_string(),
        }
    }

    /// A doctype's data.
    #[must_use]
    pub fn doctype_data(&self, node: NodeId) -> Option<&DoctypeData> {
        match &self.get(node)?.data {
            NodeData::Doctype(data) => Some(data),
            _ => None,
        }
    }

    /// A document's doctype child.
    #[must_use]
    pub fn doctype(&self, document: NodeId) -> Option<NodeId> {
        self.children(document)
            .find(|&c| matches!(self.node(c).data, NodeData::Doctype(_)))
    }

    /// A document's document element.
    #[must_use]
    pub fn document_element(&self, document: NodeId) -> Option<NodeId> {
        self.children(document).find(|&c| self.node(c).is_element())
    }

    /// The `body` element: the first `body` or `frameset` child of the `html` document
    /// element.
    #[must_use]
    pub fn body(&self, document: NodeId) -> Option<NodeId> {
        let html = self.document_element(document)?;
        if !self.is_html_element(html, "html") {
            return None;
        }
        self.children(html)
            .find(|&c| self.is_html_element(c, "body") || self.is_html_element(c, "frameset"))
    }

    /// The `head` element.
    #[must_use]
    pub fn head(&self, document: NodeId) -> Option<NodeId> {
        let html = self.document_element(document)?;
        if !self.is_html_element(html, "html") {
            return None;
        }
        self.children(html)
            .find(|&c| self.is_html_element(c, "head"))
    }

    /// A node's *length*: 0 for doctypes, the UTF-16 length of character data, else the
    /// number of children.
    #[must_use]
    pub fn length(&self, node: NodeId) -> usize {
        let n = self.node(node);
        match &n.data {
            NodeData::Doctype(_) => 0,
            _ => n
                .character_data()
                .map_or_else(|| self.children(node).count(), utf16_len),
        }
    }

    // ----- Navigation -------------------------------------------------------------------

    /// The parent.
    #[must_use]
    pub fn parent(&self, node: NodeId) -> Option<NodeId> {
        self.node(node).parent
    }

    /// The parent, when it is an element.
    #[must_use]
    pub fn parent_element(&self, node: NodeId) -> Option<NodeId> {
        self.parent(node).filter(|&p| self.node(p).is_element())
    }

    /// The first child.
    #[must_use]
    pub fn first_child(&self, node: NodeId) -> Option<NodeId> {
        self.node(node).first_child
    }

    /// The last child.
    #[must_use]
    pub fn last_child(&self, node: NodeId) -> Option<NodeId> {
        self.node(node).last_child
    }

    /// The previous sibling.
    #[must_use]
    pub fn previous_sibling(&self, node: NodeId) -> Option<NodeId> {
        self.node(node).prev_sibling
    }

    /// The next sibling.
    #[must_use]
    pub fn next_sibling(&self, node: NodeId) -> Option<NodeId> {
        self.node(node).next_sibling
    }

    /// The children in order.
    pub fn children(&self, node: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        let mut next = self.node(node).first_child;
        std::iter::from_fn(move || {
            let current = next?;
            next = self.node(current).next_sibling;
            Some(current)
        })
    }

    /// The element children in order.
    pub fn element_children(&self, node: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        self.children(node).filter(|&c| self.node(c).is_element())
    }

    /// `firstElementChild`.
    #[must_use]
    pub fn first_element_child(&self, node: NodeId) -> Option<NodeId> {
        self.element_children(node).next()
    }

    /// `lastElementChild`.
    #[must_use]
    pub fn last_element_child(&self, node: NodeId) -> Option<NodeId> {
        let mut current = self.node(node).last_child;
        while let Some(c) = current {
            if self.node(c).is_element() {
                return Some(c);
            }
            current = self.node(c).prev_sibling;
        }
        None
    }

    /// `previousElementSibling`.
    #[must_use]
    pub fn previous_element_sibling(&self, node: NodeId) -> Option<NodeId> {
        let mut current = self.node(node).prev_sibling;
        while let Some(c) = current {
            if self.node(c).is_element() {
                return Some(c);
            }
            current = self.node(c).prev_sibling;
        }
        None
    }

    /// `nextElementSibling`.
    #[must_use]
    pub fn next_element_sibling(&self, node: NodeId) -> Option<NodeId> {
        let mut current = self.node(node).next_sibling;
        while let Some(c) = current {
            if self.node(c).is_element() {
                return Some(c);
            }
            current = self.node(c).next_sibling;
        }
        None
    }

    /// `childElementCount`.
    #[must_use]
    pub fn child_element_count(&self, node: NodeId) -> usize {
        self.element_children(node).count()
    }

    /// `hasChildNodes()`.
    #[must_use]
    pub fn has_child_nodes(&self, node: NodeId) -> bool {
        self.node(node).first_child.is_some()
    }

    /// The node's *index*: the number of preceding siblings.
    #[must_use]
    pub fn index(&self, node: NodeId) -> usize {
        let mut count = 0;
        let mut current = self.node(node).prev_sibling;
        while let Some(c) = current {
            count += 1;
            current = self.node(c).prev_sibling;
        }
        count
    }

    /// The child at `index`.
    #[must_use]
    pub fn child_at(&self, node: NodeId, index: usize) -> Option<NodeId> {
        self.children(node).nth(index)
    }

    /// The ancestors, nearest first.
    pub fn ancestors(&self, node: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        let mut next = self.node(node).parent;
        std::iter::from_fn(move || {
            let current = next?;
            next = self.node(current).parent;
            Some(current)
        })
    }

    /// The node and its ancestors, nearest first.
    pub fn inclusive_ancestors(&self, node: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::once(node).chain(self.ancestors(node))
    }

    /// The *root*: the topmost inclusive ancestor.
    #[must_use]
    pub fn root(&self, node: NodeId) -> NodeId {
        let mut current = node;
        loop {
            let n = self.node(current);
            if n.flags.contains(NodeFlags::IN_DOCUMENT) {
                return n.owner;
            }
            let Some(parent) = n.parent else {
                return current;
            };
            current = parent;
        }
    }

    /// The document or shadow root whose tree holds `node`: `None` for one in a fragment or
    /// a detached element, found without a look at its ancestors.
    pub(crate) fn tree_scope(&self, node: NodeId) -> Option<NodeId> {
        let n = self.node(node);
        let scoped = NodeFlags(NodeFlags::IN_DOCUMENT.0 | NodeFlags::IN_SHADOW_TREE.0);
        let root = matches!(n.data, NodeData::Document(_) | NodeData::ShadowRoot(_));
        (root || n.flags.intersects(scoped)).then(|| self.root(node))
    }

    /// The *shadow-including root*: the root, crossing from shadow roots to hosts.
    #[must_use]
    pub fn shadow_including_root(&self, node: NodeId) -> NodeId {
        let mut root = self.root(node);
        while let NodeData::ShadowRoot(data) = &self.node(root).data {
            root = self.root(data.host);
        }
        root
    }

    /// The *shadow-including parent*: the parent, or a shadow root's host.
    #[must_use]
    pub fn shadow_including_parent(&self, node: NodeId) -> Option<NodeId> {
        let n = self.node(node);
        match &n.data {
            NodeData::ShadowRoot(data) => Some(data.host),
            _ => n.parent,
        }
    }

    /// Whether a node is in the main document (or a shadow tree there).
    #[must_use]
    pub fn is_connected(&self, node: NodeId) -> bool {
        self.node(node).flags.contains(NodeFlags::CONNECTED)
    }

    /// `isConnected`: the shadow-including root is a document, the main one or another.
    #[must_use]
    pub fn is_in_document(&self, node: NodeId) -> bool {
        self.is_connected(node) || self.node(self.shadow_including_root(node)).is_document()
    }

    /// The document whose template contents belong to `document`.
    #[must_use]
    pub fn template_owner_of(&self, document: NodeId) -> Option<NodeId> {
        self.document_data(document)?.template_owner_of
    }

    /// The document that the template contents of `document` belong to, once there is one.
    #[must_use]
    pub fn template_owner(&self, document: NodeId) -> Option<NodeId> {
        self.document_data(document)?.template_owner
    }

    /// `getRootNode({ composed })`.
    #[must_use]
    pub fn get_root_node(&self, node: NodeId, composed: bool) -> NodeId {
        if composed {
            self.shadow_including_root(node)
        } else {
            self.root(node)
        }
    }

    /// Whether `ancestor` is an inclusive ancestor of `node`.
    #[must_use]
    pub fn is_inclusive_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        self.inclusive_ancestors(node).any(|a| a == ancestor)
    }

    /// Whether `ancestor` is a (strict) ancestor of `node`.
    #[must_use]
    pub fn is_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        self.ancestors(node).any(|a| a == ancestor)
    }

    /// Whether `ancestor` is a shadow-including inclusive ancestor of `node`.
    #[must_use]
    pub fn is_shadow_including_inclusive_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        // (The common question, and the root of a node in the document needs no climb.)
        if self.root(node) == ancestor {
            return true;
        }
        let mut current = Some(node);
        while let Some(c) = current {
            if c == ancestor {
                return true;
            }
            current = self.shadow_including_parent(c);
        }
        false
    }

    /// `contains(other)`: whether `other` is an inclusive descendant.
    #[must_use]
    pub fn contains(&self, node: NodeId, other: Option<NodeId>) -> bool {
        other.is_some_and(|other| self.is_inclusive_ancestor(node, other))
    }

    /// The next node in tree order within `root`'s subtree (preorder), not entering shadow
    /// trees or template contents.
    #[must_use]
    pub fn next_in_tree(&self, node: NodeId, root: NodeId) -> Option<NodeId> {
        if let Some(child) = self.node(node).first_child {
            return Some(child);
        }
        self.next_skipping_children(node, root)
    }

    /// The next node in tree order after `node`'s subtree, within `root`.
    #[must_use]
    pub fn next_skipping_children(&self, node: NodeId, root: NodeId) -> Option<NodeId> {
        let mut current = node;
        loop {
            if current == root {
                return None;
            }
            if let Some(next) = self.node(current).next_sibling {
                return Some(next);
            }
            current = self.node(current).parent?;
        }
    }

    /// The previous node in tree order (within the whole tree).
    #[must_use]
    pub fn previous_in_tree(&self, node: NodeId) -> Option<NodeId> {
        if let Some(mut prev) = self.node(node).prev_sibling {
            while let Some(last) = self.node(prev).last_child {
                prev = last;
            }
            return Some(prev);
        }
        self.node(node).parent
    }

    /// The descendants of `root` in tree order (excluding `root`).
    pub fn descendants(&self, root: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        let mut next = self.node(root).first_child;
        std::iter::from_fn(move || {
            let current = next?;
            next = self.next_in_tree(current, root);
            Some(current)
        })
    }

    /// `root` and its descendants in tree order.
    pub fn inclusive_descendants(&self, root: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::once(root).chain(self.descendants(root))
    }

    /// The shadow-including inclusive descendants of `root` in shadow-including tree order.
    #[must_use]
    pub fn shadow_including_inclusive_descendants(&self, root: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            out.push(node);
            let mut children: Vec<NodeId> = self.children(node).collect();
            if let Some(shadow) = self.element_data(node).and_then(|d| d.shadow_root) {
                children.insert(0, shadow);
            }
            stack.extend(children.into_iter().rev());
        }
        out
    }

    /// The text of the descendant text nodes in tree order (the *descendant text content*).
    #[must_use]
    pub fn descendant_text_content(&self, node: NodeId) -> String {
        let mut out = String::new();
        for d in self.descendants(node) {
            if let NodeData::Text(text) | NodeData::CData(text) = &self.node(d).data {
                out.push_str(text);
            }
        }
        out
    }

    /// The *child text content*: the concatenated data of the text node children.
    #[must_use]
    pub fn child_text_content(&self, node: NodeId) -> String {
        let mut out = String::new();
        for c in self.children(node) {
            if let NodeData::Text(text) | NodeData::CData(text) = &self.node(c).data {
                out.push_str(text);
            }
        }
        out
    }

    /// Whether `a` precedes `b` in tree order (both in the same tree).
    #[must_use]
    pub fn precedes(&self, a: NodeId, b: NodeId) -> bool {
        if a == b {
            return false;
        }
        let path_a: Vec<NodeId> = self.inclusive_ancestors(a).collect();
        let path_b: Vec<NodeId> = self.inclusive_ancestors(b).collect();
        let (mut i, mut j) = (path_a.len(), path_b.len());
        if path_a.last() != path_b.last() {
            return false;
        }
        while i > 0 && j > 0 && path_a[i - 1] == path_b[j - 1] {
            i -= 1;
            j -= 1;
        }
        if i == 0 {
            return true; // a is an ancestor of b
        }
        if j == 0 {
            return false; // b is an ancestor of a
        }
        let (ca, cb) = (path_a[i - 1], path_b[j - 1]);
        let mut current = self.node(ca).next_sibling;
        while let Some(c) = current {
            if c == cb {
                return true;
            }
            current = self.node(c).next_sibling;
        }
        false
    }

    /// Sort nodes of one tree into tree order.
    pub fn sort_tree_order(&self, nodes: &mut [NodeId]) {
        nodes.sort_by(|&a, &b| {
            if a == b {
                std::cmp::Ordering::Equal
            } else if self.precedes(a, b) {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }
        });
    }

    // ----- Unchecked tree surgery (used by the parser and internal algorithms) ----------

    /// Unlink `node` from its parent without running any DOM steps.
    pub(crate) fn unlink(&mut self, node: NodeId) {
        let n = self.node(node);
        let (parent, prev, next) = (n.parent, n.prev_sibling, n.next_sibling);
        let Some(parent) = parent else {
            return;
        };
        self.bump_structure();
        match prev {
            Some(prev) => self.node_mut(prev).next_sibling = next,
            None => self.node_mut(parent).first_child = next,
        }
        match next {
            Some(next) => self.node_mut(next).prev_sibling = prev,
            None => self.node_mut(parent).last_child = prev,
        }
        let n = self.node_mut(node);
        n.parent = None;
        n.prev_sibling = None;
        n.next_sibling = None;
    }

    /// Link a detached `child` into `parent` before `before` without running any DOM steps.
    pub(crate) fn link(&mut self, parent: NodeId, before: Option<NodeId>, child: NodeId) {
        debug_assert!(self.node(child).parent.is_none());
        self.bump_structure();
        let flags = &mut self.node_mut(child).flags;
        if flags.contains(NodeFlags::EVER_LINKED) {
            self.order_version = self.order_version.wrapping_add(1);
        } else {
            flags.set(NodeFlags::EVER_LINKED, true);
        }
        let prev = before.map_or_else(
            || self.node(parent).last_child,
            |before| self.node(before).prev_sibling,
        );
        {
            let n = self.node_mut(child);
            n.parent = Some(parent);
            n.prev_sibling = prev;
            n.next_sibling = before;
        }
        match prev {
            Some(prev) => self.node_mut(prev).next_sibling = Some(child),
            None => self.node_mut(parent).first_child = Some(child),
        }
        match before {
            Some(before) => self.node_mut(before).prev_sibling = Some(child),
            None => self.node_mut(parent).last_child = Some(child),
        }
    }

    /// Append without validity checks but with the insertion steps (for building trees from
    /// trusted code).
    pub(crate) fn append_unchecked(&mut self, parent: NodeId, child: NodeId) {
        self.insert_node(child, parent, None, false);
    }
}

const fn id_generation(id: NodeId) -> NonZeroU32 {
    match NonZeroU32::new(id.generation()) {
        Some(generation) => generation,
        None => NonZeroU32::MIN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_ids_are_detected() {
        let mut dom = Dom::new();
        let doc = dom.document();
        let a = dom.create_element(doc, "div").unwrap();
        assert!(dom.is_alive(a));
        dom.free(a).unwrap();
        assert!(!dom.is_alive(a));
        let b = dom.create_element(doc, "span").unwrap();
        assert_eq!(a.index(), b.index());
        assert_ne!(a, b);
        assert!(dom.get(a).is_none());
        assert_eq!(dom.local_name(b), Some("span"));
    }

    #[test]
    fn free_refuses_attached_nodes() {
        let mut dom = Dom::new();
        let doc = dom.document();
        let a = dom.create_element(doc, "div").unwrap();
        dom.append_child(doc, a).unwrap();
        assert_eq!(dom.free(a), Err(DomError::InvalidState));
        assert_eq!(dom.free(doc), Err(DomError::InvalidState));
    }

    #[test]
    fn create_html_document_shape() {
        let mut dom = Dom::new();
        let doc = dom.create_html_document(Some("T"));
        let html = dom.document_element(doc).unwrap();
        assert_eq!(dom.tag_name(html).as_deref(), Some("HTML"));
        assert!(dom.head(doc).is_some());
        assert!(dom.body(doc).is_some());
        assert!(dom.doctype(doc).is_some());
        assert!(!dom.is_connected(html) || dom.document_data(doc).is_some());
        assert_eq!(dom.descendant_text_content(doc), "T");
    }

    #[test]
    fn tree_order_and_navigation() {
        let mut dom = Dom::new();
        let doc = dom.document();
        let root = dom.create_element(doc, "div").unwrap();
        let a = dom.create_element(doc, "a").unwrap();
        let b = dom.create_element(doc, "b").unwrap();
        let c = dom.create_text(doc, "c");
        dom.append_child(root, a).unwrap();
        dom.append_child(root, b).unwrap();
        dom.append_child(a, c).unwrap();
        assert_eq!(dom.descendants(root).collect::<Vec<_>>(), vec![a, c, b]);
        assert!(dom.precedes(a, b));
        assert!(dom.precedes(c, b));
        assert!(dom.precedes(root, c));
        assert!(!dom.precedes(b, c));
        assert_eq!(dom.index(b), 1);
        assert_eq!(dom.previous_in_tree(b), Some(c));
        assert_eq!(dom.root(c), root);
        assert_eq!(dom.length(root), 2);
        assert_eq!(dom.length(c), 1);
        let mut nodes = vec![b, c, root, a];
        dom.sort_tree_order(&mut nodes);
        assert_eq!(nodes, vec![root, a, c, b]);
    }

    #[test]
    fn create_element_validation() {
        let mut dom = Dom::new();
        let doc = dom.document();
        assert_eq!(dom.create_element(doc, ""), Err(DomError::InvalidCharacter));
        assert_eq!(
            dom.create_element(doc, "a b"),
            Err(DomError::InvalidCharacter)
        );
        let el = dom.create_element(doc, "DIV").unwrap();
        assert_eq!(dom.local_name(el), Some("div"));
        let svg = dom
            .create_element_ns(doc, Some(crate::node::SVG_NS), "svg:rect")
            .unwrap();
        assert_eq!(dom.prefix(svg), Some("svg"));
        assert_eq!(dom.tag_name(svg).as_deref(), Some("svg:rect"));
        assert_eq!(
            dom.create_element_ns(doc, None, "a:b"),
            Err(DomError::Namespace)
        );
        assert_eq!(
            dom.create_element_ns(doc, Some("urn:x"), "xml:b"),
            Err(DomError::Namespace)
        );
        assert_eq!(
            dom.create_element_ns(doc, Some("urn:x"), "xmlns"),
            Err(DomError::Namespace)
        );
        assert_eq!(
            dom.create_element_ns(doc, Some(crate::node::XMLNS_NS), "foo"),
            Err(DomError::Namespace)
        );
    }
}
