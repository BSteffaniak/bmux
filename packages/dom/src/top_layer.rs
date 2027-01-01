//! The top layer (HTML §6.7, §6.12, CSS Positioned Layout 4 §4): modal dialogs and shown
//! popovers, which paint over the rest of the page in the order they were shown.

use bmux_css::selectors::ElementState;

use crate::dom::Dom;
use crate::focus::AllRendered;
use crate::node::NodeId;

/// Why an element is in the top layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TopLayerKind {
    /// A modal dialog: the rest of the page is inert.
    Modal,
    /// An `auto` popover: it closes with a click elsewhere, and when another opens.
    Auto,
    /// A `hint` popover: as `auto`, but it leaves `auto` ones open.
    Hint,
    /// A `manual` popover: it closes only when told to.
    Manual,
}

/// An element in the top layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopLayerEntry {
    /// The dialog or popover.
    pub element: NodeId,
    /// Why it is there.
    pub kind: TopLayerKind,
    /// The control that opened it.
    pub invoker: Option<NodeId>,
    /// What had the focus before.
    pub focused_before: Option<NodeId>,
}

impl TopLayerEntry {
    const fn state(&self) -> ElementState {
        match self.kind {
            TopLayerKind::Modal => ElementState::MODAL,
            _ => ElementState::POPOVER_OPEN,
        }
    }
}

impl Dom {
    /// The elements of the top layer, the lowest first.
    #[must_use]
    pub fn top_layer(&self) -> &[TopLayerEntry] {
        &self.top_layer
    }

    /// Changes with the top layer.
    #[must_use]
    pub const fn top_layer_version(&self) -> u64 {
        self.top_layer_version
    }

    /// Whether `element` is in the top layer.
    #[must_use]
    pub fn in_top_layer(&self, element: NodeId) -> bool {
        self.top_layer.iter().any(|entry| entry.element == element)
    }

    /// Puts an element on top of everything.
    pub fn enter_top_layer(&mut self, entry: TopLayerEntry) {
        self.leave_top_layer(entry.element);
        self.top_layer.push(entry);
        self.top_layer_version += 1;
        self.set_element_state(entry.element, entry.state(), true);
    }

    /// Takes an element out of the top layer. `None` when it was not there.
    pub fn leave_top_layer(&mut self, element: NodeId) -> Option<TopLayerEntry> {
        let at = (self.top_layer.iter()).position(|entry| entry.element == element)?;
        let entry = self.top_layer.remove(at);
        self.top_layer_version += 1;
        if self.is_alive(element) {
            self.set_element_state(element, entry.state(), false);
        }
        Some(entry)
    }

    /// What is taken out of the document leaves the top layer too.
    pub(crate) fn leave_top_layer_on_remove(&mut self, removed: NodeId) {
        let gone: Vec<NodeId> = (self.top_layer.iter())
            .map(|entry| entry.element)
            .filter(|&element| {
                !self.is_alive(element)
                    || self.is_shadow_including_inclusive_ancestor(removed, element)
            })
            .collect();
        for element in gone {
            self.leave_top_layer(element);
        }
    }

    /// How `element` shows as a popover, from its `popover` attribute. `None`: it is none.
    #[must_use]
    pub fn popover_kind(&self, element: NodeId) -> Option<TopLayerKind> {
        if !self.is_html_namespace(element) {
            return None;
        }
        let value = self.attr(element, "popover")?;
        Some(if value.is_empty() || value.eq_ignore_ascii_case("auto") {
            TopLayerKind::Auto
        } else if value.eq_ignore_ascii_case("hint") {
            TopLayerKind::Hint
        } else {
            TopLayerKind::Manual
        })
    }

    /// The popovers to close, the topmost first, when `opening` opens from `from` (the control
    /// that opens it), or for a click on `from` when nothing opens: all that close by
    /// themselves but those that hold either, and those that these were opened from.
    #[must_use]
    pub fn popovers_to_close(&self, opening: Option<NodeId>, from: Option<NodeId>) -> Vec<NodeId> {
        let light = |kind| matches!(kind, TopLayerKind::Auto | TopLayerKind::Hint);
        let mut kept = std::collections::BTreeSet::new();
        let mut starts: Vec<NodeId> = opening.into_iter().chain(from).collect();
        while let Some(start) = starts.pop() {
            let mut node = Some(start).filter(|&start| self.is_alive(start));
            while let Some(at) = node {
                if let Some(entry) = self.top_layer.iter().find(|entry| entry.element == at)
                    && light(entry.kind)
                    && kept.insert(at)
                {
                    starts.extend(entry.invoker);
                }
                node = self.flat_tree_parent(at);
            }
        }
        let hint = opening.and_then(|o| self.popover_kind(o)) == Some(TopLayerKind::Hint);
        (self.top_layer.iter().rev())
            .filter(|entry| light(entry.kind) && !kept.contains(&entry.element))
            .filter(|entry| !hint || entry.kind == TopLayerKind::Hint)
            .map(|entry| entry.element)
            .collect()
    }

    /// The popovers that close when `element` closes, the topmost first: those shown after it
    /// that close by themselves, when it does too.
    #[must_use]
    pub fn popovers_over(&self, element: NodeId) -> Vec<NodeId> {
        let light = |kind| matches!(kind, TopLayerKind::Auto | TopLayerKind::Hint);
        let Some(at) =
            (self.top_layer.iter()).position(|entry| entry.element == element && light(entry.kind))
        else {
            return Vec::new();
        };
        (self.top_layer[at + 1..].iter().rev())
            .filter(|entry| light(entry.kind))
            .map(|entry| entry.element)
            .collect()
    }

    /// What gets the focus when the dialog or popover `element` opens: what says `autofocus`,
    /// or in a dialog the first that can have it. `None`: nothing in it does.
    #[must_use]
    pub fn top_layer_focus(&self, element: NodeId) -> Option<NodeId> {
        let can = |&node: &NodeId| self.is_focusable(node, &AllRendered);
        let inside = || self.flat_tree_descendants(element).into_iter();
        let wants =
            |&node: &NodeId| self.node(node).is_element() && self.has_attr(node, "autofocus");
        if let Some(found) = inside().filter(wants).find(can) {
            return Some(found);
        }
        if self.is_html_element(element, "dialog") {
            inside().find(|node| *node != element && can(node))
        } else {
            None
        }
    }

    /// The topmost modal dialog: what is not in it is inert.
    #[must_use]
    pub fn blocking_dialog(&self) -> Option<NodeId> {
        (self.top_layer.iter().rev())
            .find(|entry| entry.kind == TopLayerKind::Modal)
            .map(|entry| entry.element)
    }

    /// A dialog's `returnValue`.
    #[must_use]
    pub fn dialog_value(&self, dialog: NodeId) -> &str {
        self.dialog_values.get(&dialog).map_or("", String::as_str)
    }

    /// Sets a dialog's `returnValue`.
    pub fn set_dialog_value(&mut self, dialog: NodeId, value: &str) {
        let mut values = std::mem::take(&mut self.dialog_values);
        values.retain(|&node, _| self.is_alive(node));
        values.insert(dialog, value.to_string());
        self.dialog_values = values;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(html: &str) -> (Dom, NodeId) {
        let dom = Dom::parse_html(html.as_bytes(), bmux_html_parser::ParseOpts::default());
        let doc = dom.document();
        (dom, doc)
    }

    fn by_id((dom, doc): &(Dom, NodeId), id: &str) -> NodeId {
        let selector = format!("#{id}");
        dom.query_selector(*doc, &selector).unwrap().unwrap()
    }

    fn open(page: &mut (Dom, NodeId), id: &str, from: Option<&str>) {
        let element = by_id(page, id);
        let invoker = from.map(|from| by_id(page, from));
        let dom = &mut page.0;
        for other in dom.popovers_to_close(Some(element), invoker) {
            dom.leave_top_layer(other);
        }
        let kind = dom.popover_kind(element).unwrap_or(TopLayerKind::Modal);
        dom.enter_top_layer(TopLayerEntry {
            element,
            kind,
            invoker,
            focused_before: None,
        });
    }

    fn shown(dom: &Dom) -> Vec<&str> {
        (dom.top_layer().iter())
            .map(|entry| dom.element_id(entry.element))
            .collect()
    }

    #[test]
    fn popovers_close_others_but_those_they_came_from() {
        let mut page = page(
            "<div id=menu popover><button id=more>more</button></div><div id=sub popover></div>
             <div id=tip popover=hint></div><div id=stay popover=manual></div>
             <div id=other popover></div><p id=p></p>",
        );
        open(&mut page, "stay", None);
        open(&mut page, "menu", None);
        open(&mut page, "sub", Some("more"));
        assert_eq!(shown(&page.0), ["stay", "menu", "sub"]);
        open(&mut page, "tip", None);
        assert_eq!(shown(&page.0), ["stay", "menu", "sub", "tip"]);
        let dom = &page.0;
        // A click in the menu leaves only it, and one elsewhere nothing but what stays.
        let (more, p) = (by_id(&page, "more"), by_id(&page, "p"));
        let names = |nodes: Vec<NodeId>| -> Vec<String> {
            (nodes
                .into_iter()
                .map(|node| dom.element_id(node).to_string()))
            .collect()
        };
        assert_eq!(
            names(dom.popovers_to_close(None, Some(more))),
            ["tip", "sub"]
        );
        assert_eq!(
            names(dom.popovers_to_close(None, Some(p))),
            ["tip", "sub", "menu"]
        );
        open(&mut page, "other", None);
        assert_eq!(shown(&page.0), ["stay", "other"]);
        let (dom, doc) = (&page.0, page.1);
        assert_eq!(
            dom.query_selector_all(doc, ":popover-open").unwrap().len(),
            2
        );
    }

    #[test]
    fn what_is_removed_leaves_the_top_layer_and_a_modal_blocks_the_rest() {
        let mut page = page(
            "<button id=out>x</button><div id=holder><dialog id=d open><p>hi</p>
             <button id=in>x</button></dialog></div>",
        );
        open(&mut page, "d", None);
        let (out, inside, dialog) = (by_id(&page, "out"), by_id(&page, "in"), by_id(&page, "d"));
        let holder = by_id(&page, "holder");
        let dom = &mut page.0;
        assert!(dom.is_inert(out) && !dom.is_inert(inside));
        assert_eq!(dom.top_layer_focus(dialog), Some(inside));
        dom.remove(holder);
        assert!(dom.top_layer().is_empty() && !dom.is_inert(out));
        assert!(!dom.matches(dialog, ":modal").unwrap());
    }
}
