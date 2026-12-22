//! CSS counters and quotes in generated content (CSS Lists 3 §4, CSS Generated Content 3
//! §3.1), with style containment scoping them to a subtree (CSS Contain 2 §3.3, which
//! `content-visibility: auto` and `hidden` imply).
//!
//! One pass over the rendered elements in flat-tree order keeps each counter's nested
//! instances and the quote depth, and gives the text of every pseudo-element whose
//! `content` reads them. The `list-item` counter keeps its HTML ordinal rules
//! (`style::list_ordinal`) and is not tracked here.

use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::ContentVisibility;
use bmux_css::properties::values::{Contain, Content, ContentItem, Counters, Quotes};
use bmux_dom::{Dom as Arena, NodeId as Id};

use super::style::{Generated, NodeStyle};

/// Whether `content` reads counters (other than `list-item`) or quotes, so its text comes
/// from [`resolve`].
pub fn reads_state(content: &Content) -> bool {
    let Content::Items(items, _) = content else {
        return false;
    };
    items.iter().any(|item| match item {
        ContentItem::Counter(name, _) | ContentItem::Counters(name, _, _) => &**name != "list-item",
        ContentItem::OpenQuote
        | ContentItem::CloseQuote
        | ContentItem::NoOpenQuote
        | ContentItem::NoCloseQuote => true,
        ContentItem::String(_) | ContentItem::Url(_) | ContentItem::Attr(_) => false,
    })
}

/// Whether an element's prepared styles have pseudo-elements whose text [`resolve`] gives.
pub fn needs_resolve(entry: &NodeStyle) -> bool {
    [&entry.before, &entry.after, &entry.marker]
        .into_iter()
        .flatten()
        .any(|style| reads_state(&style.reset.content))
}

/// One instance of a counter: its value and the element whose children (and their
/// descendants) it is in scope for.
#[derive(Debug, Clone, Copy)]
struct Instance {
    value: i32,
    scope: u64,
}

/// The counters and quote depth at a point of the pass.
#[derive(Debug, Clone, Default)]
pub struct State {
    counters: BTreeMap<Arc<str>, Vec<Instance>>,
    quote_depth: usize,
}

impl State {
    /// Apply a style's `counter-reset`, `counter-increment` and `counter-set`, in that
    /// order (CSS Lists 3 §4.5), for a box whose parent element is `scope`; `contained`
    /// boxes start new counters for what they increment or set.
    fn apply(&mut self, style: &ComputedValues, scope: u64, contained: bool) {
        let r = &style.reset;
        for (name, value) in tracked(&r.counter_reset) {
            let stack = self.counters.entry(Arc::clone(name)).or_default();
            match stack.last_mut() {
                // A sibling's counter of that name: this one replaces it.
                Some(last) if last.scope == scope => last.value = value,
                _ => stack.push(Instance { value, scope }),
            }
        }
        for (name, by) in tracked(&r.counter_increment) {
            let counter = self.instance(name, scope, contained);
            counter.value = counter.value.saturating_add(by);
        }
        for (name, value) in tracked(&r.counter_set) {
            self.instance(name, scope, contained).value = value;
        }
    }

    /// The innermost instance of `name`, made on the box (in `scope`) when there is none
    /// or the box is contained.
    fn instance(&mut self, name: &Arc<str>, scope: u64, contained: bool) -> &mut Instance {
        let stack = self.counters.entry(Arc::clone(name)).or_default();
        if contained || stack.is_empty() {
            stack.push(Instance { value: 0, scope });
        }
        let last = stack.len() - 1;
        &mut stack[last]
    }

    /// Drop the counters in scope for `element`'s children (its subtree ends).
    fn end_scope(&mut self, element: u64) {
        self.counters.retain(|_, stack| {
            while stack
                .last()
                .is_some_and(|instance| instance.scope == element)
            {
                stack.pop();
            }
            !stack.is_empty()
        });
    }

    /// The text `content` generates here (its quotes moving the depth).
    fn text(
        &mut self,
        content: &Content,
        quotes: &Quotes,
        mut other: impl FnMut(&ContentItem, &mut String),
    ) -> Option<String> {
        let Content::Items(items, _) = content else {
            return None;
        };
        let mut out = String::new();
        for item in items.iter() {
            match item {
                ContentItem::Counter(name, style) if &**name != "list-item" => {
                    let value = self
                        .counters
                        .get(name)
                        .and_then(|stack| stack.last())
                        .map_or(0, |instance| instance.value);
                    out.push_str(&format(value, style));
                }
                ContentItem::Counters(name, separator, style) if &**name != "list-item" => {
                    match self.counters.get(name).filter(|stack| !stack.is_empty()) {
                        Some(stack) => {
                            for (index, instance) in stack.iter().enumerate() {
                                if index > 0 {
                                    out.push_str(separator);
                                }
                                out.push_str(&format(instance.value, style));
                            }
                        }
                        None => out.push_str(&format(0, style)),
                    }
                }
                ContentItem::OpenQuote => {
                    out.push_str(quote(quotes, self.quote_depth).0);
                    self.quote_depth += 1;
                }
                ContentItem::CloseQuote => {
                    if self.quote_depth > 0 {
                        self.quote_depth -= 1;
                        out.push_str(quote(quotes, self.quote_depth).1);
                    }
                }
                ContentItem::NoOpenQuote => self.quote_depth += 1,
                ContentItem::NoCloseQuote => self.quote_depth = self.quote_depth.saturating_sub(1),
                other_item => other(other_item, &mut out),
            }
        }
        Some(out)
    }
}

/// A counters list without `list-item` (kept by HTML's ordinal rules).
fn tracked(counters: &Counters) -> impl Iterator<Item = (&Arc<str>, i32)> {
    counters
        .0
        .iter()
        .filter(|(name, _)| &**name != "list-item")
        .map(|(name, value)| (name, *value))
}

fn format(value: i32, style: &str) -> String {
    super::style::format_ordinal(i64::from(value), style).unwrap_or_else(|| value.to_string())
}

/// The open and close quotes at `depth` (CSS Generated Content 3 §3.1: the last pair
/// repeats; `auto` is English's).
fn quote(quotes: &Quotes, depth: usize) -> (&str, &str) {
    match quotes {
        Quotes::None => ("", ""),
        Quotes::Auto if depth == 0 => ("\u{201c}", "\u{201d}"),
        Quotes::Auto => ("\u{2018}", "\u{2019}"),
        Quotes::Pairs(pairs) => pairs
            .get(depth.min(pairs.len().saturating_sub(1)))
            .map_or(("", ""), |(open, close)| (&**open, &**close)),
    }
}

/// Whether a style gives style containment.
fn contained(style: &ComputedValues) -> bool {
    let r = &style.reset;
    r.contain.0 & Contain::STYLE != 0 || r.content_visibility != ContentVisibility::Visible
}

/// The text of every pseudo-element under `root` whose `content` reads counters or
/// quotes, by element and kind. `other` writes the items that read neither.
pub fn resolve(
    dom: &Arena,
    nodes: &BTreeMap<u64, NodeStyle>,
    root: Id,
    mut other: impl FnMut(Id, &ContentItem, &mut String),
) -> Vec<(Id, Generated, String)> {
    enum Step {
        Enter(Id, u64),
        Exit(Id, Option<State>),
    }
    let mut out = Vec::new();
    let mut state = State::default();
    let mut stack = vec![Step::Enter(root, 0)];
    let mut children = Vec::new();
    while let Some(step) = stack.pop() {
        match step {
            Step::Enter(element, scope) => {
                let bits = element.to_bits();
                let Some(entry) = nodes.get(&bits) else {
                    continue;
                };
                let style = &*entry.source;
                if style.reset.display.is_none() {
                    // No box: it neither changes nor reads counters.
                    continue;
                }
                let contain = contained(style);
                // Containment keeps the subtree's changes to counters and quotes inside.
                let saved = contain.then(|| state.clone());
                state.apply(style, scope, contain);
                for (kind, pseudo) in [
                    (Generated::MarkerText, entry.marker.as_ref()),
                    (Generated::BeforeText, entry.before.as_ref()),
                ] {
                    let Some(pseudo) = pseudo else {
                        continue;
                    };
                    state.apply(pseudo, bits, false);
                    if reads_state(&pseudo.reset.content)
                        && let Some(text) = state.text(
                            &pseudo.reset.content,
                            &pseudo.inherited.quotes,
                            |item, out| other(element, item, out),
                        )
                    {
                        out.push((element, kind, text));
                    }
                }
                stack.push(Step::Exit(element, saved));
                children.clear();
                super::style::element_children_for_style(dom, element, &mut children);
                for &child in children.iter().rev() {
                    stack.push(Step::Enter(child, bits));
                }
            }
            Step::Exit(element, saved) => {
                let bits = element.to_bits();
                if let Some(after) = nodes.get(&bits).and_then(|entry| entry.after.as_ref()) {
                    state.apply(after, bits, false);
                    if reads_state(&after.reset.content)
                        && let Some(text) = state.text(
                            &after.reset.content,
                            &after.inherited.quotes,
                            |item, out| other(element, item, out),
                        )
                    {
                        out.push((element, Generated::AfterText, text));
                    }
                }
                state.end_scope(bits);
                if let Some(saved) = saved {
                    state = saved;
                }
            }
        }
    }
    out
}
