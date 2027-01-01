//! Queries: `querySelector(All)`, `matches`, `closest` with `bmux_css` selectors, and
//! `getElementsByTagName(NS)` / `getElementsByClassName` with live collections.

use std::cell::OnceCell;

use bmux_css::selectors::{
    MatchMemo, MatchingContext, Names, Namespaces, QuirksMode, SelectorList, SimpleSelector,
    matches_selector, parse_selectors,
};

use crate::dom::Dom;
use crate::error::{DomError, DomResult};
use crate::names;
use crate::node::{Atom, NodeId, Ns};
use crate::style::ElementRef;

/// From how many selectors on their names are looked at first.
const MANY_SELECTORS: usize = 4;
/// How many elements are matched before that: gathering the names is as much work.
const FEW_ELEMENTS: usize = 16;

/// What an element has to have for one of a list of selectors to match it: most elements of a
/// document are told apart by that alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Id(Atom),
    Class(Atom),
    /// The local name.
    Type(Atom),
}

/// What a live collection selects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CollectionFilter {
    /// `getElementsByTagName(qualifiedName)`.
    TagName(String),
    /// `getElementsByTagNameNS(namespace, localName)` (`None` namespace means `"*"`).
    TagNameNs {
        /// The namespace URL, `Some("")` for none, `None` for any.
        namespace: Option<String>,
        /// The local name or `"*"`.
        local: String,
    },
    /// `getElementsByClassName(classNames)`.
    ClassNames(Vec<String>),
    /// Element children (`children`).
    Children,
    /// All child nodes (`childNodes`).
    ChildNodes,
}

/// A live `HTMLCollection` / `NodeList`: it re-evaluates its filter when the DOM's version
/// changed since the last read.
#[derive(Debug, Clone)]
pub struct LiveCollection {
    root: NodeId,
    filter: CollectionFilter,
    cache: Vec<NodeId>,
    version: Option<u64>,
}

impl LiveCollection {
    /// A collection over `root`.
    #[must_use]
    pub const fn new(root: NodeId, filter: CollectionFilter) -> Self {
        Self {
            root,
            filter,
            cache: Vec::new(),
            version: None,
        }
    }

    /// The root.
    #[must_use]
    pub const fn root(&self) -> NodeId {
        self.root
    }

    /// The current items.
    pub fn items(&mut self, dom: &Dom) -> &[NodeId] {
        if self.version != Some(dom.version()) {
            self.cache = dom.evaluate_collection(self.root, &self.filter);
            self.version = Some(dom.version());
        }
        &self.cache
    }

    /// `length`.
    pub fn len(&mut self, dom: &Dom) -> usize {
        self.items(dom).len()
    }

    /// Whether the collection is empty.
    pub fn is_empty(&mut self, dom: &Dom) -> bool {
        self.items(dom).is_empty()
    }

    /// `item(index)`.
    pub fn item(&mut self, dom: &Dom, index: usize) -> Option<NodeId> {
        self.items(dom).get(index).copied()
    }

    /// `namedItem(name)`: the first element whose id is `name`, or (HTML elements) whose
    /// `name` attribute is `name`.
    pub fn named_item(&mut self, dom: &Dom, name: &str) -> Option<NodeId> {
        if name.is_empty() {
            return None;
        }
        self.items(dom).iter().copied().find(|&e| {
            dom.element_id(e) == name
                || (dom.is_html_namespace(e) && dom.attr(e, "name") == Some(name))
        })
    }
}

impl Dom {
    /// Parse a selector list for `querySelector` and friends.
    ///
    /// # Errors
    ///
    /// * [`DomError::Syntax`] when the selectors do not parse.
    pub fn parse_selector_list(selectors: &str) -> DomResult<SelectorList> {
        parse_selectors(selectors, &Namespaces::default())
            .ok()
            .filter(|list| !list.selectors().is_empty())
            .ok_or(DomError::Syntax)
    }

    fn matches_list(
        &self,
        list: &SelectorList,
        element: NodeId,
        scope: Option<NodeId>,
        memo: &MatchMemo,
    ) -> bool {
        let Some(e) = self.element_ref(element) else {
            return false;
        };
        let mut context = MatchingContext::new(self.css_quirks_mode(element)).remembering(memo);
        context.scope = scope.and_then(|s| self.element_ref(s));
        list.selectors()
            .iter()
            .any(|s| s.pseudo_element.is_none() && matches_selector(s, &e, &context))
    }

    /// Keys such that an element under `root` with none of them matches none of `list`. `None`
    /// when there are no such.
    fn keys_of(&self, list: &SelectorList, root: NodeId) -> Option<Vec<Key>> {
        if self.css_quirks_mode(root) == QuirksMode::Quirks {
            // (Names match whatever their case.)
            return None;
        }
        let mut keys = Vec::new();
        for selector in list.selectors() {
            if selector.pseudo_element.is_some() {
                continue;
            }
            let subject = selector.subject();
            // The compound is for the slot or the host, not for the element.
            if (subject.iter()).any(|simple| {
                matches!(simple, SimpleSelector::Slotted(_) | SimpleSelector::Part(_))
            }) {
                return None;
            }
            let id = subject.iter().find_map(|simple| match simple {
                SimpleSelector::Id(id) => Some(id),
                _ => None,
            });
            let class = || {
                subject.iter().find_map(|simple| match simple {
                    SimpleSelector::Class(class) => Some(class),
                    _ => None,
                })
            };
            // (A name that nothing has needs no key.)
            if let Some(id) = id {
                keys.extend(self.atoms.find(id).map(Key::Id));
            } else if let Some(class) = class() {
                keys.extend(self.atoms.find(class).map(Key::Class));
            } else {
                let (name, lower_name) = subject.iter().find_map(|simple| match simple {
                    SimpleSelector::Type {
                        name, lower_name, ..
                    } => Some((name, lower_name)),
                    _ => None,
                })?;
                keys.extend(self.atoms.find(lower_name).map(Key::Type));
                if name != lower_name {
                    keys.extend(self.atoms.find(name).map(Key::Type));
                }
            }
        }
        Some(keys)
    }

    fn has_one_of(&self, element: NodeId, keys: &[Key]) -> bool {
        self.element_data(element).is_some_and(|data| {
            keys.iter().any(|key| match key {
                Key::Id(id) => data.id == Some(*id),
                Key::Class(class) => data.classes.contains(class),
                Key::Type(name) => data.name.local == *name,
            })
        })
    }

    fn scope_for(&self, root: NodeId) -> Option<NodeId> {
        self.node(root).is_element().then_some(root)
    }

    /// `querySelector(selectors)` on a document, fragment or element.
    ///
    /// # Errors
    ///
    /// * [`DomError::Syntax`] when the selectors do not parse.
    pub fn query_selector(&self, root: NodeId, selectors: &str) -> DomResult<Option<NodeId>> {
        self.check(root)?;
        let list = self.selectors.parse(selectors)?;
        let scope = self.scope_for(root);
        let memo = MatchMemo::default();
        let keys = self.keys_of(&list, root);
        if keys.as_ref().is_some_and(Vec::is_empty) {
            return Ok(None);
        }
        Ok(self.descendants(root).find(|&d| {
            keys.as_ref().is_none_or(|keys| self.has_one_of(d, keys))
                && self.matches_list(&list, d, scope, &memo)
        }))
    }

    /// `querySelectorAll(selectors)` (a static list in tree order).
    ///
    /// # Errors
    ///
    /// * [`DomError::Syntax`] when the selectors do not parse.
    pub fn query_selector_all(&self, root: NodeId, selectors: &str) -> DomResult<Vec<NodeId>> {
        self.check(root)?;
        let list = self.selectors.parse(selectors)?;
        let scope = self.scope_for(root);
        let memo = MatchMemo::default();
        if let Some(keys) = self.keys_of(&list, root) {
            if keys.is_empty() {
                return Ok(Vec::new());
            }
            return Ok(self
                .descendants(root)
                .filter(|&d| self.has_one_of(d, &keys) && self.matches_list(&list, d, scope, &memo))
                .collect());
        }
        // Elements that have nothing of what a long list names are told apart at once.
        let names = OnceCell::new();
        let is_long = list.selectors().len() >= MANY_SELECTORS;
        let may_match = |index: usize, element: NodeId| {
            if !is_long || index < FEW_ELEMENTS {
                return true;
            }
            let mode = self.css_quirks_mode(element);
            let names: &Option<Names> = names.get_or_init(|| Names::of(&list, mode));
            let Some((names, element)) = names.as_ref().zip(self.element_ref(element)) else {
                return true;
            };
            names.are_of(&element, mode)
        };
        Ok(self
            .descendants(root)
            .enumerate()
            .filter(|&(index, d)| may_match(index, d) && self.matches_list(&list, d, scope, &memo))
            .map(|(_, d)| d)
            .collect())
    }

    /// `matches(selectors)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::Syntax`] when the selectors do not parse.
    pub fn matches(&self, element: NodeId, selectors: &str) -> DomResult<bool> {
        self.check(element)?;
        let list = self.selectors.parse(selectors)?;
        Ok(self.matches_list(&list, element, Some(element), &MatchMemo::default()))
    }

    /// `closest(selectors)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::Syntax`] when the selectors do not parse.
    pub fn closest(&self, element: NodeId, selectors: &str) -> DomResult<Option<NodeId>> {
        self.check(element)?;
        let list = self.selectors.parse(selectors)?;
        let memo = MatchMemo::default();
        Ok(self
            .inclusive_ancestors(element)
            .filter(|&a| self.node(a).is_element())
            .find(|&a| self.matches_list(&list, a, Some(element), &memo)))
    }

    /// `getElementsByTagName(qualifiedName)` (a snapshot; use [`LiveCollection`] for a live
    /// one).
    #[must_use]
    pub fn get_elements_by_tag_name(&self, root: NodeId, qualified: &str) -> Vec<NodeId> {
        self.evaluate_collection(root, &CollectionFilter::TagName(qualified.to_string()))
    }

    /// `getElementsByTagNameNS(namespace, localName)`.
    #[must_use]
    pub fn get_elements_by_tag_name_ns(
        &self,
        root: NodeId,
        namespace: Option<&str>,
        local: &str,
    ) -> Vec<NodeId> {
        self.evaluate_collection(
            root,
            &CollectionFilter::TagNameNs {
                namespace: match namespace {
                    Some("*") => None,
                    Some(ns) => Some(ns.to_string()),
                    None => Some(String::new()),
                },
                local: local.to_string(),
            },
        )
    }

    /// `getElementsByClassName(classNames)`.
    #[must_use]
    pub fn get_elements_by_class_name(&self, root: NodeId, class_names: &str) -> Vec<NodeId> {
        let mut classes: Vec<String> = Vec::new();
        for token in names::split_ascii_whitespace(class_names) {
            if !classes.iter().any(|c| c == token) {
                classes.push(token.to_string());
            }
        }
        self.evaluate_collection(root, &CollectionFilter::ClassNames(classes))
    }

    /// Evaluate a collection filter over `root`'s descendants.
    #[must_use]
    pub fn evaluate_collection(&self, root: NodeId, filter: &CollectionFilter) -> Vec<NodeId> {
        if !self.is_alive(root) {
            return Vec::new();
        }
        match filter {
            CollectionFilter::Children => self.element_children(root).collect(),
            CollectionFilter::ChildNodes => self.children(root).collect(),
            CollectionFilter::TagName(qualified) => {
                if qualified == "*" {
                    return self
                        .descendants(root)
                        .filter(|&d| self.node(d).is_element())
                        .collect();
                }
                let lower = qualified.to_ascii_lowercase();
                self.descendants(root)
                    .filter(|&d| {
                        let Some(data) = self.element_data(d) else {
                            return false;
                        };
                        let html_in_html = data.name.ns == Ns::Html && self.in_html_document(d);
                        let name = self.qualified_name(d).unwrap_or_default();
                        if html_in_html {
                            name == lower
                        } else {
                            name == *qualified
                        }
                    })
                    .collect()
            }
            CollectionFilter::TagNameNs { namespace, local } => self
                .descendants(root)
                .filter(|&d| {
                    let Some(data) = self.element_data(d) else {
                        return false;
                    };
                    let ns_ok = namespace
                        .as_deref()
                        .is_none_or(|ns| data.name.ns.url(&self.atoms) == ns);
                    let local_ok = local == "*" || self.atom(data.name.local) == local;
                    ns_ok && local_ok
                })
                .collect(),
            CollectionFilter::ClassNames(classes) => {
                if classes.is_empty() {
                    return Vec::new();
                }
                let quirks = self.css_quirks_mode(root) == bmux_css::selectors::QuirksMode::Quirks;
                self.descendants(root)
                    .filter(|&d| {
                        let Some(data) = self.element_data(d) else {
                            return false;
                        };
                        classes.iter().all(|class| {
                            data.classes.iter().any(|&c| {
                                let have = self.atom(c);
                                if quirks {
                                    have.eq_ignore_ascii_case(class)
                                } else {
                                    have == class
                                }
                            })
                        })
                    })
                    .collect()
            }
        }
    }

    /// An `ElementRef` for every element in `root`'s subtree, for callers that run their own
    /// matching.
    #[must_use]
    pub fn element_refs(&self, root: NodeId) -> Vec<ElementRef<'_>> {
        self.descendants(root)
            .filter_map(|d| self.element_ref(d))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> (Dom, NodeId, Vec<NodeId>) {
        let mut dom = Dom::new();
        let doc = dom.document();
        let html = dom.create_element(doc, "html").unwrap();
        dom.append_child(doc, html).unwrap();
        let mut els = Vec::new();
        for (tag, class) in [("div", "a"), ("p", "a b"), ("div", "b"), ("span", "")] {
            let e = dom.create_element(doc, tag).unwrap();
            if !class.is_empty() {
                dom.set_attribute(e, "class", class).unwrap();
            }
            dom.append_child(html, e).unwrap();
            els.push(e);
        }
        (dom, html, els)
    }

    #[test]
    fn query_selectors() {
        let (dom, html, els) = page();
        let doc = dom.document();
        assert_eq!(dom.query_selector(doc, "div").unwrap(), Some(els[0]));
        assert_eq!(
            dom.query_selector_all(doc, ".a").unwrap(),
            vec![els[0], els[1]]
        );
        assert_eq!(
            dom.query_selector_all(doc, "div.b, span").unwrap(),
            vec![els[2], els[3]]
        );
        assert_eq!(dom.query_selector(doc, "["), Err(DomError::Syntax));
        assert!(dom.matches(els[1], "html > p.a.b").unwrap());
        assert!(!dom.matches(els[1], "div").unwrap());
        assert_eq!(dom.closest(els[1], "html").unwrap(), Some(html));
        assert_eq!(dom.closest(els[1], "p").unwrap(), Some(els[1]));
        assert_eq!(
            dom.query_selector_all(html, ":scope > div").unwrap(),
            vec![els[0], els[2]]
        );
        assert_eq!(dom.query_selector_all(doc, "p::before").unwrap().len(), 0);
        assert_eq!(dom.query_selector_all(doc, ":root").unwrap(), vec![html]);
    }

    #[test]
    fn collections() {
        let (mut dom, html, els) = page();
        let doc = dom.document();
        assert_eq!(
            dom.get_elements_by_tag_name(doc, "DIV"),
            vec![els[0], els[2]]
        );
        assert_eq!(dom.get_elements_by_tag_name(doc, "*").len(), 5);
        assert_eq!(dom.get_elements_by_class_name(doc, "b a"), vec![els[1]]);
        assert_eq!(dom.get_elements_by_class_name(doc, "  ").len(), 0);
        assert_eq!(
            dom.get_elements_by_tag_name_ns(doc, Some(crate::node::HTML_NS), "span"),
            vec![els[3]]
        );
        assert_eq!(
            dom.get_elements_by_tag_name_ns(doc, Some("*"), "*").len(),
            5
        );
        let mut live = LiveCollection::new(doc, CollectionFilter::ClassNames(vec!["b".into()]));
        assert_eq!(live.len(&dom), 2);
        dom.remove_attribute(els[2], "class");
        assert_eq!(live.len(&dom), 1);
        let extra = dom.create_element(doc, "b").unwrap();
        dom.set_attribute(extra, "class", "b").unwrap();
        dom.set_attribute(extra, "id", "named").unwrap();
        dom.append_child(html, extra).unwrap();
        assert_eq!(live.items(&dom), &[els[1], extra]);
        assert_eq!(live.named_item(&dom, "named"), Some(extra));
        let mut children = LiveCollection::new(html, CollectionFilter::Children);
        assert_eq!(children.len(&dom), 5);
    }

    /// What a query finds is what matches by itself, and its first is the first of them.
    #[test]
    fn queries_find_what_matches() {
        let body = r#"<div class="Card one" id="Top"><p data-x="1">a</p><P CLASS="Two one">b</P>
            <svg viewBox="0 0 1 1"><linearGradient id="g" class="one"/></svg><i id="top"></i></div>"#;
        for doctype in ["<!DOCTYPE html>", ""] {
            let mut dom = Dom::new();
            let doc = dom.parse_html_text(&format!("{doctype}{body}"), false);
            let html = dom.create_element_ns(doc, Some(crate::node::HTML_NS), "DIV");
            dom.append_child(
                dom.query_selector(doc, "p").unwrap().unwrap(),
                html.unwrap(),
            )
            .unwrap();
            for selectors in [
                "div",
                "DIV",
                "p",
                "linearGradient",
                "lineargradient",
                "LINEARGRADIENT",
                "#top",
                "#Top",
                "#TOP",
                ".one",
                ".ONE",
                ".two",
                "p.Two",
                "div > .one",
                "#nope, i",
                "nope",
                "#nope",
                ".nope p",
                "*",
                ":is(p, i)",
                "i, :not(p)",
                "p::before",
                "p::before, i",
                "svg|a",
                "[data-x]",
                "div:has(i)",
                "*|p",
                ".one.Two",
                "div#Top.one",
            ] {
                let Ok(found) = dom.query_selector_all(doc, selectors) else {
                    assert!(dom.query_selector(doc, selectors).is_err());
                    continue;
                };
                let expected: Vec<NodeId> = (dom.descendants(doc))
                    .filter(|&d| dom.node(d).is_element())
                    .filter(|&d| dom.matches(d, selectors).unwrap())
                    .collect();
                assert_eq!(found, expected, "{doctype} {selectors}");
                let first = dom.query_selector(doc, selectors).unwrap();
                assert_eq!(first, found.first().copied(), "{doctype} {selectors}");
            }
        }
    }

    /// A list of many selectors finds what each of them finds alone, whatever of an element
    /// they name.
    #[test]
    fn long_lists_find_what_their_selectors_find() {
        let body = r#"<div class="Card one" id="Top"><p data-x="1">a</p><P CLASS="Two">b</P>
            <svg viewBox="0 0 1 1"><linearGradient id="g"/><path d=""/></svg><i></i></div>"#
            .repeat(8);
        for doctype in ["<!DOCTYPE html>", ""] {
            let mut dom = Dom::new();
            let doc = dom.parse_html_text(&format!("{doctype}{body}"), false);
            let lists = [
                &[".card", "#top", "path", "[data-x]", ".two"][..],
                &[".Card > p", "lineargradient", "[viewbox]", "i:last-child"],
                &["nope", ".nope", "#nope", "[nope]"],
                &[":is(.one, svg) > *", "nope", ":where(p.Two, i)", "div p"],
                &["nope", ".nope", ":not(p)", "[nope]"],
                &["p::before", ":empty", "nope", "I"],
            ];
            for list in lists {
                let mut each: Vec<NodeId> = Vec::new();
                for selector in list {
                    each.extend(dom.query_selector_all(doc, selector).unwrap());
                }
                let expected: Vec<NodeId> = (dom.descendants(doc))
                    .filter(|element| each.contains(element))
                    .collect();
                let found = dom.query_selector_all(doc, &list.join(", ")).unwrap();
                assert_eq!(found, expected, "{doctype} {list:?}");
            }
        }
    }
}
