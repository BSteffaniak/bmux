//! A small arena tree implementing [`Element`] for unit tests.

use std::collections::BTreeMap;

use crate::selectors::{Element, ElementState, HTML_NAMESPACE};

#[derive(Debug, Clone, Default)]
pub struct NodeData {
    pub name: String,
    pub namespace: String,
    pub attributes: BTreeMap<String, String>,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub state: ElementState,
    pub has_text: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Tree {
    pub nodes: Vec<NodeData>,
}

impl Tree {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an HTML element. `attributes` are `name=value` pairs.
    pub fn add(&mut self, parent: Option<usize>, name: &str, attributes: &[(&str, &str)]) -> usize {
        let index = self.nodes.len();
        self.nodes.push(NodeData {
            name: name.to_string(),
            namespace: HTML_NAMESPACE.to_string(),
            attributes: attributes
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            parent,
            children: Vec::new(),
            state: ElementState::DEFINED,
            has_text: false,
        });
        if let Some(parent) = parent {
            self.nodes[parent].children.push(index);
        }
        index
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn node(&self, index: usize) -> Node<'_> {
        Node { tree: self, index }
    }

    /// Parses a tiny nested syntax: `name#id.class[attr=value]` items, children in `{ }`,
    /// siblings separated by spaces.
    pub fn parse(markup: &str) -> Self {
        let mut tree = Self::new();
        let mut stack: Vec<usize> = Vec::new();
        let mut last: Option<usize> = None;
        let mut chars = markup.chars().peekable();
        while let Some(&c) = chars.peek() {
            match c {
                ' ' | '\n' | '\t' => {
                    chars.next();
                }
                '{' => {
                    chars.next();
                    if let Some(last) = last {
                        stack.push(last);
                    }
                }
                '}' => {
                    chars.next();
                    last = stack.pop();
                }
                _ => {
                    let mut token = String::new();
                    let mut depth = 0;
                    while let Some(&c) = chars.peek() {
                        if depth == 0 && matches!(c, ' ' | '\n' | '\t' | '{' | '}') {
                            break;
                        }
                        if c == '[' {
                            depth += 1;
                        }
                        if c == ']' {
                            depth -= 1;
                        }
                        token.push(c);
                        chars.next();
                    }
                    last = Some(tree.add_token(stack.last().copied(), &token));
                }
            }
        }
        tree
    }

    fn add_token(&mut self, parent: Option<usize>, token: &str) -> usize {
        let mut name = String::new();
        let mut attributes: Vec<(String, String)> = Vec::new();
        let mut classes: Vec<String> = Vec::new();
        let mut chars = token.chars().peekable();
        while let Some(&c) = chars.peek() {
            if matches!(c, '#' | '.' | '[') {
                break;
            }
            name.push(c);
            chars.next();
        }
        while let Some(c) = chars.next() {
            match c {
                '#' | '.' => {
                    let mut value = String::new();
                    while let Some(&c) = chars.peek() {
                        if matches!(c, '#' | '.' | '[') {
                            break;
                        }
                        value.push(c);
                        chars.next();
                    }
                    if c == '#' {
                        attributes.push(("id".into(), value));
                    } else {
                        classes.push(value);
                    }
                }
                '[' => {
                    let mut inner = String::new();
                    for c in chars.by_ref() {
                        if c == ']' {
                            break;
                        }
                        inner.push(c);
                    }
                    let (key, value) = inner.split_once('=').unwrap_or((&inner, ""));
                    attributes.push((key.to_string(), value.to_string()));
                }
                _ => {}
            }
        }
        if !classes.is_empty() {
            attributes.push(("class".into(), classes.join(" ")));
        }
        let pairs: Vec<(&str, &str)> = attributes
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let has_text = name.ends_with('!');
        let index = self.add(parent, name.trim_end_matches('!'), &pairs);
        self.nodes[index].has_text = has_text;
        index
    }

    /// The first element with this id.
    pub fn by_id(&self, id: &str) -> Node<'_> {
        let index = self
            .nodes
            .iter()
            .position(|n| n.attributes.get("id").map(String::as_str) == Some(id))
            .unwrap_or_else(|| panic!("no #{id}"));
        self.node(index)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Node<'a> {
    pub tree: &'a Tree,
    pub index: usize,
}

impl PartialEq for Node<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index
    }
}

impl Node<'_> {
    fn data(&self) -> &NodeData {
        &self.tree.nodes[self.index]
    }

    fn sibling(&self, offset: isize) -> Option<Self> {
        let parent = self.data().parent?;
        let siblings = &self.tree.nodes[parent].children;
        let position = siblings.iter().position(|&i| i == self.index)?;
        let target = position.checked_add_signed(offset)?;
        siblings.get(target).map(|&index| Node {
            tree: self.tree,
            index,
        })
    }
}

thread_local! {
    /// Steps to a parent or a sibling taken.
    pub static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Element for Node<'_> {
    fn memo_key(&self) -> Option<u64> {
        Some(self.index as u64)
    }

    fn parent_element(&self) -> Option<Self> {
        STEPS.set(STEPS.get() + 1);
        self.data().parent.map(|index| Node {
            tree: self.tree,
            index,
        })
    }

    fn prev_sibling_element(&self) -> Option<Self> {
        STEPS.set(STEPS.get() + 1);
        self.sibling(-1)
    }

    fn next_sibling_element(&self) -> Option<Self> {
        STEPS.set(STEPS.get() + 1);
        self.sibling(1)
    }

    fn first_child_element(&self) -> Option<Self> {
        self.data().children.first().map(|&index| Node {
            tree: self.tree,
            index,
        })
    }

    fn local_name(&self) -> &str {
        &self.data().name
    }

    fn namespace(&self) -> &str {
        &self.data().namespace
    }

    fn id(&self) -> Option<&str> {
        self.data().attributes.get("id").map(String::as_str)
    }

    fn has_class(&self, class: &str, case_sensitive: bool) -> bool {
        self.data().attributes.get("class").is_some_and(|classes| {
            classes.split_whitespace().any(|c| {
                if case_sensitive {
                    c == class
                } else {
                    c.eq_ignore_ascii_case(class)
                }
            })
        })
    }

    fn for_each_class(&self, f: &mut dyn FnMut(&str)) {
        if let Some(classes) = self.data().attributes.get("class") {
            for class in classes.split_whitespace() {
                f(class);
            }
        }
    }

    fn for_each_attribute_name(&self, f: &mut dyn FnMut(&str)) {
        for name in self.data().attributes.keys() {
            f(name);
        }
    }

    fn attribute(&self, namespace: Option<&str>, local_name: &str) -> Option<&str> {
        if namespace.is_some_and(|ns| !ns.is_empty()) {
            return None;
        }
        self.data().attributes.get(local_name).map(String::as_str)
    }

    fn state(&self) -> ElementState {
        self.data().state
    }

    fn is_empty(&self) -> bool {
        self.data().children.is_empty() && !self.data().has_text
    }
}

impl crate::stylist::StyledElement for Node<'_> {
    fn opaque_id(&self) -> u64 {
        self.index as u64
    }

    fn style_attribute(
        &self,
    ) -> Option<std::sync::Arc<crate::properties::PropertyDeclarationBlock>> {
        self.data().attributes.get("style").map(|text| {
            std::sync::Arc::new(
                crate::properties::PropertyDeclarationBlock::parse_style_attribute(text),
            )
        })
    }
}
