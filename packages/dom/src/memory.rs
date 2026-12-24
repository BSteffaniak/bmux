//! What a document's nodes hold, in bytes: counted as it changes, so that a host can bound a
//! page's memory at no cost worth measuring.
//!
//! The count is of what a page chooses the size of: nodes, attribute values, character data,
//! control values, parsed `style` attributes, interned names, listeners, and the changes no
//! style flush has read yet. It is the storage asked for, not what the allocator keeps, and
//! leaves out what is derived from the tree (styles, boxes, indexes).

use std::sync::Arc;

use bmux_css::properties::{PropertyDeclaration, PropertyDeclarationBlock};

use crate::dom::{Dom, Slot};
use crate::events::Listener;
use crate::forms::FormState;
use crate::node::{Attr, ElementData, NodeData};
use crate::style::Invalidation;

/// The bytes one listener holds.
pub const fn listener_bytes(listener: &Listener) -> usize {
    size_of::<Listener>() + listener.event_type.len()
}

/// The bytes one attribute holds.
pub const fn attribute_bytes(attr: &Attr) -> usize {
    size_of::<Attr>() + attr.value.len()
}

/// The bytes a parsed `style` attribute holds.
pub fn style_bytes(style: Option<&Arc<PropertyDeclarationBlock>>) -> usize {
    style.map_or(0, |block| block.len() * size_of::<PropertyDeclaration>())
}

/// The bytes a control's value holds.
pub fn value_bytes(form: Option<&FormState>) -> usize {
    form.and_then(|form| form.value.as_ref())
        .map_or(0, String::len)
}

fn element_bytes(data: &ElementData) -> usize {
    let form = data.form.as_deref();
    size_of::<ElementData>()
        + data.attrs.iter().map(attribute_bytes).sum::<usize>()
        + style_bytes(data.style.as_ref())
        + form.map_or(0, |_| size_of::<FormState>())
        + value_bytes(form)
}

/// The bytes a node with `data` holds.
pub fn node_bytes(data: &NodeData) -> usize {
    size_of::<Slot>()
        + match data {
            NodeData::Element(data) => element_bytes(data),
            NodeData::Text(text) | NodeData::CData(text) | NodeData::Comment(text) => text.len(),
            NodeData::ProcessingInstruction { target, data } => target.len() + data.len(),
            NodeData::Document(_)
            | NodeData::Doctype(_)
            | NodeData::Fragment { .. }
            | NodeData::ShadowRoot(_) => 0,
        }
}

impl Dom {
    /// The bytes that nodes, attributes, text and listeners hold, and changes still to be
    /// read by [`Dom::flush_invalidations`].
    #[must_use]
    pub const fn memory_bytes(&self) -> usize {
        self.bytes
            + self.atoms.bytes()
            + self.invalidation_bytes
            + self.invalidations.len() * size_of::<Invalidation>()
    }

    /// Sets how many [`Dom::memory_bytes`] parsing may fill (no limit at first): markup past
    /// it is left out. Other mutations do not look at it; a host bounds those itself.
    pub const fn set_memory_limit(&mut self, bytes: usize) {
        self.memory_limit = bytes;
    }

    /// Whether the memory limit is reached.
    #[must_use]
    pub const fn memory_full(&self) -> bool {
        self.memory_bytes() >= self.memory_limit
    }

    /// A change of what nodes hold from `old` to `new` bytes.
    pub(crate) const fn note_bytes(&mut self, old: usize, new: usize) {
        self.bytes = self.bytes + new - old;
    }

    /// What nodes and listeners hold, counted afresh (what the running count must equal).
    #[cfg(test)]
    fn counted_afresh(&self) -> usize {
        self.live_node_data()
            .map(|node| node_bytes(&node.data))
            .sum::<usize>()
            + self
                .listeners
                .values()
                .flatten()
                .map(listener_bytes)
                .sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use crate::events::{EventTarget, ListenerCallback, ListenerOptions};
    use crate::{Dom, NodeId};
    use bmux_html_parser::ParseOpts;

    #[track_caller]
    fn check(dom: &Dom) {
        assert_eq!(dom.bytes, dom.counted_afresh());
    }

    fn by_id(dom: &Dom, id: &str) -> NodeId {
        dom.get_element_by_id(dom.document(), id)
            .expect("an element")
    }

    #[test]
    fn the_running_count_is_what_the_nodes_hold() {
        let mut dom = Dom::parse_html(
            b"<!DOCTYPE html><body id=b class='x y' style='color: red; margin: 1px'>text<!--c-->\
              <p id=p title=long>one<b>two</b></p><input id=i value=v><textarea id=t>a</textarea>\
              <template id=m><i>in</i></template><select><option>1<option selected>2</select>",
            ParseOpts::default(),
        );
        check(&dom);
        let (body, p) = (by_id(&dom, "b"), by_id(&dom, "p"));
        dom.set_attribute(p, "title", &"x".repeat(1000)).unwrap();
        dom.set_attribute(p, "style", "color: blue; width: calc(1px + 2em)")
            .unwrap();
        check(&dom);
        dom.set_attribute(p, "style", "").unwrap();
        dom.remove_attribute(p, "title");
        check(&dom);
        for id in ["i", "t"] {
            let control = by_id(&dom, id);
            dom.set_control_value(control, "a longer value");
            check(&dom);
        }
        let input = by_id(&dom, "i");
        dom.set_attribute(input, "type", "checkbox").unwrap();
        dom.set_attribute(input, "type", "number").unwrap();
        check(&dom);
        let copy = dom.clone_node(body, true).unwrap();
        check(&dom);
        let text = dom.create_text(dom.document(), "abc");
        dom.append_data(text, "def");
        dom.append_child(copy, text).unwrap();
        dom.replace_data(text, 1, 2, "a longer one").unwrap();
        let _ = dom.split_text(text, 3).unwrap();
        dom.normalize(copy);
        dom.set_text_content(p, "short");
        check(&dom);
        let callback = ListenerCallback(1);
        let node = EventTarget::Node(copy);
        let click = dom.add_event_listener(node, "click", callback, ListenerOptions::default());
        dom.add_event_listener(node, "keydown", callback, ListenerOptions::default());
        dom.add_event_listener(node, "click", callback, ListenerOptions::default());
        check(&dom);
        dom.remove_listener_by_id(node, click.unwrap());
        check(&dom);
        dom.free(copy).unwrap();
        check(&dom);
    }

    #[test]
    fn freeing_what_was_added_gives_the_count_back() {
        let mut dom = Dom::new();
        let before = dom.bytes;
        let document = dom.document();
        let p = dom.create_element(document, "p").unwrap();
        dom.set_attribute(p, "title", &"x".repeat(1 << 20)).unwrap();
        assert!(dom.memory_bytes() > before + (1 << 20));
        dom.free(p).unwrap();
        assert_eq!(dom.bytes, before);
    }

    #[test]
    fn markup_past_the_limit_is_left_out() {
        let mut dom = Dom::new();
        let document = dom.document();
        let body = dom.create_element(document, "div").unwrap();
        dom.append_child(document, body).unwrap();
        let limit = dom.memory_bytes() + 100_000;
        dom.set_memory_limit(limit);
        // (Each paragraph makes the formatting elements before it anew.)
        let mut markup = String::from("<p>kept</p>");
        for i in 0..2000 {
            let _ = write!(markup, "<p><b a{i}>text");
        }
        dom.set_inner_html(body, &markup).unwrap();
        assert!(dom.memory_full());
        // (Names and attributes of one element may go past it.)
        assert!(dom.memory_bytes() < limit * 3, "{}", dom.memory_bytes());
        assert!(
            dom.text_content(body)
                .unwrap_or_default()
                .starts_with("kepttext")
        );
        check(&dom);
    }
}
