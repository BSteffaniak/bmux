//! The CSS cascade over the internal document, through `bmux_css`'s syntax layer and
//! selector engine.
//!
//! Precedence, lowest first: presentation attributes, normal declarations of `<style>`
//! sheets (and the caller's sheet, after the document's) in specificity then source order,
//! the `style` attribute, `!important` sheet declarations, and `!important` declarations
//! of the `style` attribute. Only SVG properties are taken from CSS (see
//! [`crate::doc::is_css_property`]); the `marker` and `font` shorthands are expanded.

use bmux_css::selectors::parser::{Namespaces, SelectorList, Specificity};
use bmux_css::selectors::{Element, ElementState, MatchMemo, MatchingContext, QuirksMode};
use bmux_css::syntax::parser::{
    AtRule, BlockItem, ComponentValue, Declaration, QualifiedRule, Rule, RuleListItem,
    parse_block_contents, parse_rule_list, parse_style_attribute, parse_stylesheet,
};
use bmux_css::syntax::preprocess;

use crate::doc::{Doc, Kind, NodeId, SVG_NS, XLINK_NS, is_css_property};

#[derive(Clone)]
struct El<'a> {
    doc: &'a Doc,
    id: NodeId,
}

impl PartialEq for El<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl<'a> El<'a> {
    const fn at(&self, id: NodeId) -> Self {
        Self { doc: self.doc, id }
    }

    /// The children of the element's parent, and its own index among them.
    fn siblings(&self) -> (&'a [NodeId], usize) {
        let siblings = self
            .doc
            .parent(self.id)
            .map_or(&[][..], |p| self.doc.children(p));
        (siblings, self.doc.nodes[self.id].position)
    }

    /// The first element of `nodes`.
    fn first_element<'n>(&self, nodes: impl Iterator<Item = &'n NodeId>) -> Option<Self> {
        for &node in nodes {
            #[cfg(test)]
            tests::VISITED.set(tests::VISITED.get() + 1);
            if self.doc.tag(node).is_some() {
                return Some(self.at(node));
            }
        }
        None
    }

    fn attr(&self, name: &str) -> Option<&'a str> {
        self.doc.attr(self.id, name)
    }
}

impl Element for El<'_> {
    fn memo_key(&self) -> Option<u64> {
        Some(self.id as u64)
    }

    fn parent_element(&self) -> Option<Self> {
        self.doc.parent(self.id).map(|p| self.at(p))
    }

    fn prev_sibling_element(&self) -> Option<Self> {
        let (siblings, position) = self.siblings();
        self.first_element(siblings.get(..position)?.iter().rev())
    }

    fn next_sibling_element(&self) -> Option<Self> {
        let (siblings, position) = self.siblings();
        self.first_element(siblings.get(position + 1..)?.iter())
    }

    fn first_child_element(&self) -> Option<Self> {
        self.doc
            .element_children(self.id)
            .next()
            .map(|n| self.at(n))
    }

    fn local_name(&self) -> &str {
        self.doc.tag(self.id).unwrap_or("")
    }

    fn namespace(&self) -> &str {
        SVG_NS
    }

    fn id(&self) -> Option<&str> {
        self.attr("id")
    }

    fn has_class(&self, class: &str, case_sensitive: bool) -> bool {
        self.attr("class").is_some_and(|c| {
            c.split_ascii_whitespace().any(|n| {
                if case_sensitive {
                    n == class
                } else {
                    n.eq_ignore_ascii_case(class)
                }
            })
        })
    }

    fn for_each_class(&self, f: &mut dyn FnMut(&str)) {
        if let Some(c) = self.attr("class") {
            for n in c.split_ascii_whitespace() {
                f(n);
            }
        }
    }

    fn for_each_attribute_name(&self, f: &mut dyn FnMut(&str)) {
        for name in self.doc.attrs(self.id).into_iter().flat_map(|a| a.keys()) {
            // (`xml:lang` is also asked for as `lang`, in its namespace.)
            f(name.strip_prefix("xml:").unwrap_or(name));
        }
    }

    fn attribute(&self, namespace: Option<&str>, local_name: &str) -> Option<&str> {
        match namespace {
            None | Some("") => self.attr(local_name),
            Some(XLINK_NS) if local_name == "href" => self.attr("href"),
            Some(crate::xml::XML_NAMESPACE) => self.attr(&format!("xml:{local_name}")),
            Some(_) => None,
        }
    }

    fn state(&self) -> ElementState {
        ElementState::EMPTY
    }

    fn is_empty(&self) -> bool {
        self.doc
            .children(self.id)
            .iter()
            .all(|&c| match &self.doc.nodes[c].kind {
                Kind::Text(t) => t.is_empty(),
                Kind::Element { .. } => false,
            })
    }
}

struct StyleRule {
    selectors: SelectorList,
    declarations: Vec<(String, String, bool)>,
}

fn slice(source: &str, values: &[ComponentValue]) -> String {
    let first = values.iter().find(|v| !v.is_whitespace());
    let last = values.iter().rev().find(|v| !v.is_whitespace());
    match (first, last) {
        (Some(a), Some(b)) => {
            let span = a.span().join(b.span());
            source
                .get(span.start as usize..span.end as usize)
                .unwrap_or("")
                .to_owned()
        }
        _ => String::new(),
    }
}

fn declaration(source: &str, d: &Declaration) -> (String, String, bool) {
    let value = d.value_span().map_or_else(String::new, |span| {
        source
            .get(span.start as usize..span.end as usize)
            .unwrap_or("")
            .to_owned()
    });
    (d.name.to_ascii_lowercase(), value, d.important)
}

fn collect_rules(source: &str, items: Vec<RuleListItem>, out: &mut Vec<StyleRule>, depth: usize) {
    if depth > 16 {
        return;
    }
    for item in items {
        match item {
            RuleListItem::Rule(Rule::Qualified(QualifiedRule { prelude, block, .. })) => {
                let text = slice(source, &prelude);
                let Ok(selectors) =
                    bmux_css::selectors::parser::parse_selectors(&text, &Namespaces::default())
                else {
                    continue;
                };
                let declarations = parse_block_contents(&block.contents)
                    .into_iter()
                    .filter_map(|b| match b {
                        BlockItem::Declaration(d) => Some(declaration(source, &d)),
                        _ => None,
                    })
                    .collect();
                out.push(StyleRule {
                    selectors,
                    declarations,
                });
            }
            RuleListItem::Rule(Rule::At(AtRule {
                name,
                prelude,
                block: Some(block),
                ..
            })) => {
                if !name.eq_ignore_ascii_case("media") {
                    continue;
                }
                let media = slice(source, &prelude).to_ascii_lowercase();
                if media.contains("print") && !media.contains("screen") && !media.contains("all") {
                    continue;
                }
                collect_rules(source, parse_rule_list(&block.contents), out, depth + 1);
            }
            _ => {}
        }
    }
}

fn is_css_stylesheet(doc: &Doc, id: NodeId) -> bool {
    doc.attr(id, "type")
        .is_none_or(|t| t.trim().is_empty() || t.trim().eq_ignore_ascii_case("text/css"))
}

/// Where the CSS-only `mask-mode` property is stored.
pub const CSS_MASK_MODE: &str = "-css-mask-mode";
/// Where the CSS-only `mix-blend-mode` property is stored.
pub const CSS_MIX_BLEND_MODE: &str = "-css-mix-blend-mode";
/// Where the CSS-only `isolation` property is stored.
pub const CSS_ISOLATION: &str = "-css-isolation";
/// Where the CSS-only `background-color` property (honoured on the root) is stored.
pub const CSS_BACKGROUND_COLOR: &str = "-css-background-color";

/// Expand shorthands into longhands, keeping only SVG properties.
fn expand(name: &str, value: &str, out: &mut Vec<(String, String)>) {
    match name {
        "marker" => {
            for n in ["marker-start", "marker-mid", "marker-end"] {
                out.push((n.to_owned(), value.to_owned()));
            }
        }
        "font" => expand_font(value, out),
        // CSS only: these have no presentation attribute.
        "mask-mode" => out.push((CSS_MASK_MODE.to_owned(), value.to_owned())),
        "mix-blend-mode" => out.push((CSS_MIX_BLEND_MODE.to_owned(), value.to_owned())),
        "isolation" => out.push((CSS_ISOLATION.to_owned(), value.to_owned())),
        "background-color" => out.push((CSS_BACKGROUND_COLOR.to_owned(), value.to_owned())),
        _ if is_css_property(name) => out.push((name.to_owned(), value.to_owned())),
        _ => {}
    }
}

/// The `font` shorthand: `[style] [variant] [weight] [stretch] size[/line-height] family`.
fn expand_font(value: &str, out: &mut Vec<(String, String)>) {
    let value = value.trim();
    let mut style = "normal";
    let mut weight = "normal";
    let mut variant = "normal";
    let mut stretch = "normal";
    let mut rest = value;
    loop {
        let (word, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let lower = word.to_ascii_lowercase();
        match lower.as_str() {
            "normal" => {}
            "italic" | "oblique" => style = word,
            "small-caps" => variant = word,
            "bold" | "bolder" | "lighter" => weight = word,
            "condensed" | "expanded" | "semi-condensed" | "semi-expanded" | "extra-condensed"
            | "extra-expanded" | "ultra-condensed" | "ultra-expanded" => stretch = word,
            _ if word.len() == 3 && word.ends_with("00") && word.as_bytes()[0].is_ascii_digit() => {
                weight = word;
            }
            _ => break,
        }
        rest = tail.trim_start();
        if rest.is_empty() {
            return;
        }
    }
    let (size, family) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let size = size.split('/').next().unwrap_or(size);
    if family.trim().is_empty() {
        return;
    }
    for (n, v) in [
        ("font-style", style),
        ("font-variant", variant),
        ("font-weight", weight),
        ("font-stretch", stretch),
        ("font-size", size),
        ("font-family", family.trim()),
    ] {
        out.push((n.to_owned(), v.to_owned()));
    }
}

/// Apply every style sheet and `style` attribute to `doc`'s elements.
pub fn cascade(doc: &mut Doc, user_css: Option<&str>) {
    let mut rules = Vec::new();
    let mut sheets: Vec<String> = Vec::new();
    for id in 0..doc.nodes.len() {
        if doc.is(id, "style") && is_css_stylesheet(doc, id) {
            sheets.push(doc.text_content(id));
        }
    }
    if let Some(user) = user_css {
        sheets.push(user.to_owned());
    }
    for sheet in &sheets {
        let source = preprocess(sheet).into_owned();
        let items = parse_stylesheet(&source);
        collect_rules(&source, items, &mut rules, 0);
    }
    let mut updates: Vec<(NodeId, Vec<(String, String)>)> = Vec::new();
    let memo = MatchMemo::default();
    for id in 0..doc.nodes.len() {
        if doc.tag(id).is_none() {
            continue;
        }
        let el = El { doc, id };
        let context = MatchingContext::new(QuirksMode::NoQuirks).remembering(&memo);
        // (important, specificity, order) -> declaration
        let mut matched: Vec<(bool, u8, Specificity, usize, String, String)> = Vec::new();
        let mut order = 0usize;
        for rule in &rules {
            let best = rule
                .selectors
                .selectors()
                .iter()
                .filter(|s| s.pseudo_element.is_none())
                .filter(|s| bmux_css::selectors::matches_selector(s, &el, &context))
                .map(|s| s.specificity)
                .max();
            if let Some(spec) = best {
                for (name, value, important) in &rule.declarations {
                    let mut expanded = Vec::new();
                    expand(name, value, &mut expanded);
                    for (n, v) in expanded {
                        matched.push((*important, 0, spec, order, n, v));
                        order += 1;
                    }
                }
            }
        }
        if let Some(style) = doc.attr(id, "style") {
            let (source, declarations) = parse_style_attribute(style);
            for d in &declarations {
                let (name, value, important) = declaration(&source, d);
                let mut expanded = Vec::new();
                expand(&name, &value, &mut expanded);
                for (n, v) in expanded {
                    matched.push((important, 1, Specificity::default(), order, n, v));
                    order += 1;
                }
            }
        }
        if matched.is_empty() {
            continue;
        }
        matched.sort_by_key(|a| (a.0, a.1, a.2, a.3));
        let values = matched
            .into_iter()
            .filter(|m| !m.5.is_empty())
            .map(|m| (m.4, m.5))
            .collect();
        updates.push((id, values));
    }
    for (id, values) in updates {
        if let Some(attrs) = doc.attrs_mut(id) {
            for (name, value) in values {
                attrs.insert(name, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::Limits;

    thread_local! {
        /// Siblings looked at while matching selectors.
        pub static VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn a_sibling_step_does_not_list_the_siblings() {
        const RECTS: usize = 200;
        let limits = Limits::default();
        let mut doc = Doc::new(&limits);
        let root = doc.push_element(None, "svg", BTreeMap::new()).unwrap();
        let style = doc
            .push_element(Some(root), "style", BTreeMap::new())
            .unwrap();
        doc.push_text(style, "rect + rect { fill: red } .none ~ rect { x: 1 }")
            .unwrap();
        let rects: Vec<NodeId> = (0..RECTS)
            .map(|_| {
                doc.push_text(root, " ").unwrap();
                doc.push_element(Some(root), "rect", BTreeMap::new())
                    .unwrap()
            })
            .collect();
        VISITED.set(0);
        cascade(&mut doc, None);
        assert_eq!(doc.attr(rects[0], "fill"), None);
        assert!(
            rects[1..]
                .iter()
                .all(|&r| doc.attr(r, "fill") == Some("red"))
        );
        // Each step passes one text.
        let steps = RECTS + RECTS * (RECTS + 1) / 2;
        assert!(VISITED.get() <= 2 * steps, "{} looked at", VISITED.get());
    }

    #[test]
    fn cascade_orders_attributes_rules_and_style() {
        let limits = Limits::default();
        let mut doc = Doc::new(&limits);
        let root = doc.push_element(None, "svg", BTreeMap::new()).unwrap();
        let style = doc
            .push_element(Some(root), "style", BTreeMap::new())
            .unwrap();
        doc.push_text(
            style,
            "rect { fill: blue } #r { stroke: red !important } .c { marker: url(#m) }",
        )
        .unwrap();
        let mut attrs = BTreeMap::new();
        attrs.insert("id".to_owned(), "r".to_owned());
        attrs.insert("class".to_owned(), "c".to_owned());
        attrs.insert("fill".to_owned(), "green".to_owned());
        attrs.insert("stroke".to_owned(), "black".to_owned());
        attrs.insert("style".to_owned(), "stroke: lime; opacity: 0.5".to_owned());
        let rect = doc.push_element(Some(root), "rect", attrs).unwrap();
        cascade(&mut doc, None);
        assert_eq!(doc.attr(rect, "fill"), Some("blue"));
        assert_eq!(doc.attr(rect, "stroke"), Some("red"));
        assert_eq!(doc.attr(rect, "opacity"), Some("0.5"));
        assert_eq!(doc.attr(rect, "marker-end"), Some("url(#m)"));
    }
}
