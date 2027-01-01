//! Focus (HTML §6.6).
//!
//! The focused element, focusable-area determination with host hooks, sequential navigation
//! order, the focusing and unfocusing steps with their events, and focus fixup on removal.
//! Also the hover and active designations.

use bmux_css::selectors::ElementState;

use crate::dom::Dom;
use crate::events::{Event, EventHost, EventInit, EventTarget, UiEventData, dispatch};
use crate::node::{NodeData, NodeId};
use crate::style::Invalidation;

/// The host-owned states that make an element relevant to the user wherever it is
/// (CSS Contain 2 §4.1: top layer; fragment targets are scrolled to).
const TOP_LAYER_OR_TARGET: ElementState = ElementState(
    ElementState::MODAL.0
        | ElementState::FULLSCREEN.0
        | ElementState::POPOVER_OPEN.0
        | ElementState::TARGET.0,
);

/// Host knowledge focus determination needs (rendering, inertness from layout).
pub trait FocusHooks {
    /// Whether the element is *being rendered* (has a box). Defaults to true.
    fn is_rendered(&self, dom: &Dom, element: NodeId) -> bool {
        let _ = (dom, element);
        true
    }
}

/// Focus hooks that treat every element as rendered.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllRendered;

impl FocusHooks for AllRendered {}

impl Dom {
    /// The document's focused element.
    #[must_use]
    pub fn focused_element(&self, document: NodeId) -> Option<NodeId> {
        self.document_data(document).and_then(|d| d.focused)
    }

    /// `document.activeElement`: the focused element retargeted to `document`'s tree, else
    /// the body or document element.
    #[must_use]
    pub fn active_element(&self, document: NodeId) -> Option<NodeId> {
        self.focused_element(document).map_or_else(
            || {
                self.body(document)
                    .or_else(|| self.document_element(document))
            },
            |focused| {
                self.retarget(
                    Some(EventTarget::Node(focused)),
                    EventTarget::Node(document),
                )
                .and_then(EventTarget::node)
            },
        )
    }

    /// The parsed `tabindex` value (the HTML rules for parsing integers).
    #[must_use]
    pub fn tab_index_attr(&self, element: NodeId) -> Option<i32> {
        parse_integer(self.attr(element, "tabindex")?)
    }

    /// The `tabIndex` IDL value: the attribute, or 0 for elements that are focusable by
    /// default, else -1.
    #[must_use]
    pub fn tab_index(&self, element: NodeId) -> i32 {
        self.tab_index_attr(element).unwrap_or_else(|| {
            if self.is_focusable_by_default(element) {
                0
            } else {
                -1
            }
        })
    }

    fn is_focusable_by_default(&self, element: NodeId) -> bool {
        if !self.is_html_namespace(element) {
            return self.local_name(element) == Some("a") && self.has_attr(element, "href");
        }
        match self.local_name(element).unwrap_or("") {
            "a" | "area" => self.has_attr(element, "href"),
            "button" | "select" | "textarea" | "iframe" => true,
            "input" => self.input_type(element) != "hidden",
            "summary" => self.summary_details(element).is_some(),
            _ => self.is_editing_host(element),
        }
    }

    /// Whether `element` is an editing host (`contenteditable` true / plaintext-only with a
    /// non-editable parent).
    #[must_use]
    pub fn is_editing_host(&self, element: NodeId) -> bool {
        self.attr(element, "contenteditable").is_some_and(|v| {
            matches!(
                v.to_ascii_lowercase().as_str(),
                "" | "true" | "plaintext-only"
            )
        }) && self
            .parent_element(element)
            .is_none_or(|p| !self.is_editing_host_or_editable(p))
    }

    /// Whether `element` is inert: it has an `inert` inclusive ancestor in the flat tree (up to
    /// the modal dialog it is in), or is not in the modal dialog that is open.
    #[must_use]
    pub fn is_inert(&self, element: NodeId) -> bool {
        let blocking = self.blocking_dialog();
        let mut current = Some(element);
        while let Some(n) = current {
            if self.node(n).is_element() && self.has_attr(n, "inert") {
                return true;
            }
            if blocking == Some(n) {
                return false;
            }
            current = self.flat_tree_parent(n);
        }
        // (A popover opened over the dialog can be used too.)
        blocking.is_some_and(|dialog| !self.is_over(element, dialog))
    }

    /// Whether `element` is in something shown over `dialog`.
    fn is_over(&self, element: NodeId, dialog: NodeId) -> bool {
        (self.top_layer.iter().rev())
            .take_while(|entry| entry.element != dialog)
            .any(|entry| self.is_shadow_including_inclusive_ancestor(entry.element, element))
    }

    /// Whether `element` is a *focusable area*: focusable by default or with a `tabindex`,
    /// connected, rendered, not inert and not disabled.
    pub fn is_focusable(&self, element: NodeId, hooks: &dyn FocusHooks) -> bool {
        let Some(n) = self.get(element) else {
            return false;
        };
        if !n.is_element() || !self.is_connected(element) {
            return false;
        }
        if !(self.tab_index_attr(element).is_some() || self.is_focusable_by_default(element)) {
            return false;
        }
        if self.is_actually_disabled(element) || self.is_inert(element) {
            return false;
        }
        hooks.is_rendered(self, element)
    }

    /// The *focus delegate* of a shadow host with `delegatesFocus` (its first focusable
    /// flat-tree descendant).
    pub fn focus_delegate(&self, host: NodeId, hooks: &dyn FocusHooks) -> Option<NodeId> {
        let shadow = self.shadow_root(host)?;
        if !self.shadow_data(shadow).is_some_and(|d| d.delegates_focus) {
            return None;
        }
        self.flat_tree_descendants(shadow)
            .into_iter()
            .skip(1)
            .find(|&d| self.is_focusable(d, hooks))
    }

    /// The sequential focus navigation order of a document: positive `tabindex` values
    /// ascending, then the rest in tree order (flat tree, entering shadow trees).
    pub fn sequential_focus_order(&self, document: NodeId, hooks: &dyn FocusHooks) -> Vec<NodeId> {
        let candidates: Vec<NodeId> = self
            .flat_tree_descendants(document)
            .into_iter()
            .filter(|&n| self.is_focusable(n, hooks) && self.tab_index(n) >= 0)
            .collect();
        let mut positive: Vec<(i32, usize, NodeId)> = candidates
            .iter()
            .enumerate()
            .filter_map(|(i, &n)| {
                let t = self.tab_index(n);
                (t > 0).then_some((t, i, n))
            })
            .collect();
        positive.sort_unstable();
        let mut out: Vec<NodeId> = positive.into_iter().map(|(_, _, n)| n).collect();
        out.extend(candidates.into_iter().filter(|&n| self.tab_index(n) == 0));
        out
    }

    fn set_state_chain(
        &mut self,
        start: Option<NodeId>,
        flag: ElementState,
        on: bool,
        chain: bool,
    ) {
        let mut current = start;
        while let Some(n) = current {
            if let Some(data) = self.element_data_mut(n) {
                let before = data.user_state;
                if on {
                    data.user_state.0 |= flag.0;
                } else {
                    data.user_state.0 &= !flag.0;
                }
                let changed = data.user_state != before;
                if on && flag.intersects(TOP_LAYER_OR_TARGET) {
                    self.flagged.insert(n);
                }
                if changed && self.is_connected(n) {
                    self.invalidations.push(Invalidation::State {
                        node: n,
                        changed: flag,
                    });
                }
            }
            if !chain {
                break;
            }
            current = self.flat_tree_parent(n);
        }
    }

    /// Set the focused element without events (host-driven focus or fixup), updating
    /// `:focus` / `:focus-within` / `:focus-visible` state.
    pub fn set_focused_element(
        &mut self,
        document: NodeId,
        element: Option<NodeId>,
        visible: bool,
    ) {
        let old = self.focused_element(document);
        if old == element {
            return;
        }
        if old.is_some_and(|o| self.is_alive(o)) {
            self.set_state_chain(old, ElementState::FOCUS, false, false);
            self.set_state_chain(old, ElementState::FOCUS_VISIBLE, false, false);
            self.set_state_chain(old, ElementState::FOCUS_WITHIN, false, true);
            let host_chain = old.and_then(|o| self.shadow_host(self.root(o)));
            self.set_state_chain(host_chain, ElementState::FOCUS, false, true);
        }
        if let Some(data) = self.document_data_mut(document) {
            data.focused = element;
        }
        if let Some(element) = element {
            self.set_state_chain(Some(element), ElementState::FOCUS, true, false);
            if visible {
                self.set_state_chain(Some(element), ElementState::FOCUS_VISIBLE, true, false);
            }
            self.set_state_chain(Some(element), ElementState::FOCUS_WITHIN, true, true);
            // Shadow hosts of the focused element match :focus too.
            let host_chain = self.shadow_host(self.root(element));
            let mut host = host_chain;
            while let Some(h) = host {
                self.set_state_chain(Some(h), ElementState::FOCUS, true, false);
                host = self.shadow_host(self.root(h));
            }
        }
    }

    /// The *focusing steps* for `element`: resolve focus delegates, then blur / focusout the
    /// old element and focus / focusin the new one. Returns whether focus moved.
    pub fn run_focusing_steps<H: EventHost + ?Sized>(
        &mut self,
        host: &mut H,
        hooks: &dyn FocusHooks,
        element: NodeId,
        visible: bool,
    ) -> bool {
        let target = if self.is_focusable(element, hooks) {
            Some(element)
        } else {
            self.focus_delegate(element, hooks)
        };
        let Some(target) = target else {
            return false;
        };
        let document = self.node(target).owner;
        let old = self.focused_element(document);
        if old == Some(target) {
            return false;
        }
        if let Some(old) = old.filter(|&o| self.is_alive(o)) {
            fire_focus_event(self, host, old, "blur", Some(target), false);
            fire_focus_event(self, host, old, "focusout", Some(target), true);
        }
        self.set_focused_element(document, Some(target), visible);
        fire_focus_event(self, host, target, "focus", old, false);
        fire_focus_event(self, host, target, "focusin", old, true);
        true
    }

    /// The *unfocusing steps* (`blur()`).
    pub fn run_unfocusing_steps<H: EventHost + ?Sized>(&mut self, host: &mut H, element: NodeId) {
        let document = self.node(element).owner;
        if self.focused_element(document) != Some(element) {
            return;
        }
        fire_focus_event(self, host, element, "blur", None, false);
        fire_focus_event(self, host, element, "focusout", None, true);
        self.set_focused_element(document, None, false);
    }

    /// Focus fixup: when a removed subtree contains the focused, hovered or active element,
    /// those designations are cleared (no events fire).
    pub(crate) fn focus_fixup_on_remove(&mut self, removed: NodeId, old_parent: NodeId) {
        let document = self.node(removed).owner;
        let Some(data) = self.document_data(document) else {
            return;
        };
        let (focused, hovered, active) = (data.focused, data.hovered, data.active);
        let inside = |dom: &Self, n: Option<NodeId>| {
            n.is_some_and(|n| {
                dom.is_alive(n) && dom.is_shadow_including_inclusive_ancestor(removed, n)
            })
        };
        if inside(self, focused) {
            for n in self.shadow_including_inclusive_descendants(removed) {
                if let Some(d) = self.element_data_mut(n) {
                    d.user_state.0 &= !(ElementState::FOCUS.0
                        | ElementState::FOCUS_WITHIN.0
                        | ElementState::FOCUS_VISIBLE.0);
                }
            }
            self.set_state_chain(Some(old_parent), ElementState::FOCUS_WITHIN, false, true);
            let host_chain = self.shadow_host(self.root(old_parent));
            self.set_state_chain(host_chain, ElementState::FOCUS, false, true);
            if let Some(d) = self.document_data_mut(document) {
                d.focused = None;
            }
        }
        if inside(self, hovered) {
            self.set_hovered(document, None);
        }
        if inside(self, active) {
            self.set_active(document, None);
        }
    }

    /// Designate the hovered element (`:hover` applies to it and its flat-tree ancestors).
    pub fn set_hovered(&mut self, document: NodeId, element: Option<NodeId>) {
        let old = self.document_data(document).and_then(|d| d.hovered);
        if old == element {
            return;
        }
        if old.is_some_and(|o| self.is_alive(o)) {
            self.set_state_chain(old, ElementState::HOVER, false, true);
        }
        if let Some(d) = self.document_data_mut(document) {
            d.hovered = element;
        }
        self.set_state_chain(element, ElementState::HOVER, true, true);
    }

    /// Designate the element being activated (`:active` applies to it and its flat-tree
    /// ancestors).
    pub fn set_active(&mut self, document: NodeId, element: Option<NodeId>) {
        let old = self.document_data(document).and_then(|d| d.active);
        if old == element {
            return;
        }
        if old.is_some_and(|o| self.is_alive(o)) {
            self.set_state_chain(old, ElementState::ACTIVE, false, true);
        }
        if let Some(d) = self.document_data_mut(document) {
            d.active = element;
        }
        self.set_state_chain(element, ElementState::ACTIVE, true, true);
    }

    /// The connected elements in the top layer (`:modal`, `:fullscreen`,
    /// `:popover-open`) or targeted (`:target`), in tree order of their ids.
    pub fn top_layer_and_targets(&mut self) -> Vec<NodeId> {
        let mut out = Vec::new();
        let flagged = std::mem::take(&mut self.flagged);
        for n in flagged {
            if self.is_alive(n)
                && self
                    .element_data(n)
                    .is_some_and(|d| d.user_state.intersects(TOP_LAYER_OR_TARGET))
            {
                self.flagged.insert(n);
                if self.is_connected(n) {
                    out.push(n);
                }
            }
        }
        out
    }

    /// Set or clear host-owned state flags on one element (`:visited`, `:target`, `:modal`,
    /// `:popover-open`, `:fullscreen`, `:autofill`, media states, ...).
    pub fn set_element_state(&mut self, element: NodeId, flags: ElementState, on: bool) {
        self.set_state_chain(Some(element), flags, on, false);
    }

    /// Mark a custom element defined (`:defined`).
    pub fn set_defined(&mut self, element: NodeId, defined: bool) {
        let before = self.element_state(element);
        if let Some(d) = self.element_data_mut(element) {
            d.defined = defined;
        }
        let after = self.element_state(element);
        if before != after && self.is_connected(element) {
            self.invalidations.push(Invalidation::State {
                node: element,
                changed: ElementState(before.0 ^ after.0),
            });
        }
    }

    /// Whether `node` is a document (used by hosts for `focus()` on documents).
    #[must_use]
    pub fn is_document_node(&self, node: NodeId) -> bool {
        matches!(self.get(node).map(|n| &n.data), Some(NodeData::Document(_)))
    }
}

fn fire_focus_event<H: EventHost + ?Sized>(
    dom: &mut Dom,
    host: &mut H,
    target: NodeId,
    event_type: &str,
    related: Option<NodeId>,
    bubbles: bool,
) {
    let mut event = Event::focus(
        event_type,
        EventInit {
            bubbles,
            cancelable: false,
            composed: true,
        },
        UiEventData {
            view: true,
            detail: 0,
        },
        related.map(EventTarget::Node),
    );
    event.is_trusted = true;
    dispatch(dom, host, EventTarget::Node(target), &mut event);
}

/// The HTML *rules for parsing integers*.
fn parse_integer(text: &str) -> Option<i32> {
    let t = crate::names::trim_ascii_whitespace(text);
    let (negative, digits) = match t.as_bytes().first()? {
        b'-' => (true, &t[1..]),
        b'+' => (false, &t[1..]),
        _ => (false, t),
    };
    let end = digits.bytes().take_while(u8::is_ascii_digit).count();
    if end == 0 {
        return None;
    }
    let value: i64 = digits[..end].parse().ok()?;
    let value = if negative { -value } else { value };
    i32::try_from(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::ListenerCallback;

    struct Log(Vec<String>);

    impl EventHost for Log {
        fn call_listener(&mut self, dom: &mut Dom, _: ListenerCallback, event: &mut Event) {
            let target = event.target().and_then(EventTarget::node).unwrap();
            self.0.push(format!(
                "{}:{}",
                event.event_type,
                dom.local_name(target).unwrap_or("?")
            ));
        }
    }

    fn page() -> (Dom, NodeId, NodeId, NodeId) {
        let mut dom = Dom::new();
        let doc = dom.document();
        let body = dom.create_element(doc, "body").unwrap();
        dom.append_child(doc, body).unwrap();
        let a = dom.create_element(doc, "input").unwrap();
        let b = dom.create_element(doc, "button").unwrap();
        dom.append_child(body, a).unwrap();
        dom.append_child(body, b).unwrap();
        (dom, doc, a, b)
    }

    #[test]
    fn focusability() {
        let (mut dom, doc, a, b) = page();
        let div = dom.create_element(doc, "div").unwrap();
        let body = dom.parent(a).unwrap();
        dom.append_child(body, div).unwrap();
        assert!(dom.is_focusable(a, &AllRendered));
        assert!(!dom.is_focusable(div, &AllRendered));
        dom.set_attribute(div, "tabindex", "2").unwrap();
        assert!(dom.is_focusable(div, &AllRendered));
        assert_eq!(dom.tab_index(div), 2);
        assert_eq!(dom.tab_index(a), 0);
        dom.set_attribute(b, "disabled", "").unwrap();
        assert!(!dom.is_focusable(b, &AllRendered));
        assert_eq!(dom.sequential_focus_order(doc, &AllRendered), vec![div, a]);
        dom.set_attribute(body, "inert", "").unwrap();
        assert!(!dom.is_focusable(a, &AllRendered));
        assert_eq!(parse_integer(" -3x"), Some(-3));
        assert_eq!(parse_integer("x"), None);
    }

    #[test]
    fn focusing_steps_fire_events_and_set_state() {
        let (mut dom, doc, a, b) = page();
        for t in ["focus", "blur", "focusin", "focusout"] {
            dom.add_event_listener(
                EventTarget::Node(doc),
                t,
                ListenerCallback(1),
                crate::events::ListenerOptions {
                    capture: true,
                    ..Default::default()
                },
            );
        }
        let mut log = Log(Vec::new());
        assert!(dom.run_focusing_steps(&mut log, &AllRendered, a, true));
        assert!(dom.element_state(a).contains(ElementState::FOCUS));
        let body = dom.parent(a).unwrap();
        assert!(dom.element_state(body).contains(ElementState::FOCUS_WITHIN));
        dom.run_focusing_steps(&mut log, &AllRendered, b, false);
        assert_eq!(
            log.0,
            vec![
                "focus:input",
                "focusin:input",
                "blur:input",
                "focusout:input",
                "focus:button",
                "focusin:button"
            ]
        );
        assert!(!dom.element_state(a).contains(ElementState::FOCUS));
        assert_eq!(dom.active_element(doc), Some(b));
        dom.remove(b);
        assert_eq!(dom.focused_element(doc), None);
        assert!(!dom.element_state(body).contains(ElementState::FOCUS_WITHIN));
    }

    #[test]
    fn hover_chain() {
        let (mut dom, doc, a, _) = page();
        dom.set_hovered(doc, Some(a));
        let body = dom.parent(a).unwrap();
        assert!(dom.element_state(body).contains(ElementState::HOVER));
        dom.set_hovered(doc, None);
        assert!(!dom.element_state(body).contains(ElementState::HOVER));
    }
}
