//! Geometry conformance against Taffy's Chrome-generated fixtures.
//!
//! `tests/taffy/*.xml` vendors the `border_box_ltr` variants of Taffy's XML test fixtures
//! (MIT, see `tests/taffy/LICENSE`): each test has an input tree whose attributes are CSS
//! properties and the border-box geometry Chrome produced for it. Every input element gets
//! the fixture base style (`display: flex`, `position: relative`, `box-sizing: border-box`,
//! zero margins / padding / borders); the root uses the Ahem test font metrics (10px, line
//! height 1). Positions are compared after Taffy's pixel rounding.
//!
//! Tests listed in `tests/taffy/expected-failures.txt` are known failures: the suite fails
//! if any other test fails, and reports listed tests that now pass.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use bmux_css::properties::ComputedValues;
use bmux_layout::geom::{AvailableSpace, Rect, Size};
use bmux_layout::input::NodeKey;
use bmux_layout::simple::{SimpleTree, style_from_css};
use bmux_layout::text::MonospaceMeasurer;
use bmux_layout::{LayoutConfig, LayoutTree};

#[derive(Debug, Clone)]
struct XmlNode {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<XmlNode>,
    text: String,
}

impl XmlNode {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn child(&self, name: &str) -> Option<&Self> {
        self.children.iter().find(|c| c.name == name)
    }
}

/// A minimal XML reader for the fixture format.
fn parse_xml(input: &str) -> Vec<XmlNode> {
    let mut stack: Vec<XmlNode> = vec![XmlNode {
        name: String::new(),
        attrs: Vec::new(),
        children: Vec::new(),
        text: String::new(),
    }];
    let mut rest = input;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("</") {
            let end = after.find('>').unwrap_or(after.len());
            rest = &after[(end + 1).min(after.len())..];
            if stack.len() > 1 {
                let node = stack.pop().unwrap();
                stack.last_mut().unwrap().children.push(node);
            }
            continue;
        }
        if let Some(after) = rest.strip_prefix('<') {
            let end = after.find('>').unwrap_or(after.len());
            let mut tag = &after[..end];
            rest = &after[(end + 1).min(after.len())..];
            let self_closing = tag.ends_with('/');
            if self_closing {
                tag = &tag[..tag.len() - 1];
            }
            let name_end = tag.find(char::is_whitespace).unwrap_or(tag.len());
            let name = tag[..name_end].to_string();
            let mut attrs = Vec::new();
            let mut attr_rest = &tag[name_end..];
            while let Some(eq) = attr_rest.find('=') {
                let key = attr_rest[..eq].trim().to_string();
                let after_eq = &attr_rest[eq + 1..];
                let Some(open) = after_eq.find('"') else {
                    break;
                };
                let value_start = &after_eq[open + 1..];
                let close = value_start.find('"').unwrap_or(value_start.len());
                attrs.push((key, value_start[..close].to_string()));
                attr_rest = &value_start[(close + 1).min(value_start.len())..];
            }
            let node = XmlNode {
                name,
                attrs,
                children: Vec::new(),
                text: String::new(),
            };
            if self_closing {
                stack.last_mut().unwrap().children.push(node);
            } else {
                stack.push(node);
            }
            continue;
        }
        let end = rest.find('<').unwrap_or(rest.len());
        stack.last_mut().unwrap().text.push_str(&rest[..end]);
        rest = &rest[end..];
    }
    stack.pop().map(|root| root.children).unwrap_or_default()
}

const BASE: &str =
    "display:flex;position:relative;box-sizing:border-box;border:0 solid;margin:0;padding:0;";
const IGNORED: &[&str] = &[
    "fit-tolerance",
    "flex-line-count",
    "grid-lanes-direction",
    "scrollbar-width",
];

fn css_for(node: &XmlNode, root: bool) -> String {
    let mut css = String::from(BASE);
    if root {
        css.push_str("font-size:10px;line-height:1;");
    }
    // The fixture root is absolutely positioned by the base stylesheet (`body > *`).
    let root_css = if root { "position:absolute;" } else { "" };
    for (key, value) in &node.attrs {
        if IGNORED.contains(&key.as_str()) {
            continue;
        }
        let property = match key.as_str() {
            "border-top" | "border-right" | "border-bottom" | "border-left" => {
                format!("{key}-width")
            }
            other => other.to_string(),
        };
        if root && property == "position" {
            continue;
        }
        let _ = write!(css, "{property}:{value};");
    }
    css.push_str(root_css);
    css
}

fn build(
    node: &XmlNode,
    parent: Option<(NodeKey, &ComputedValues)>,
    tree: &mut SimpleTree,
    keys: &mut Vec<NodeKey>,
) {
    let css = css_for(node, parent.is_none());
    let style = style_from_css(parent.map(|(_, s)| s), &css);
    let key = tree.element(parent.map(|(k, _)| k), style.clone());
    keys.push(key);
    if node.name == "text" {
        let text = node.text.trim();
        if !text.is_empty() {
            tree.text(key, text);
        }
    }
    for child in &node.children {
        build(child, Some((key, &style)), tree, keys);
    }
}

fn space(value: Option<&str>) -> AvailableSpace {
    match value {
        Some(v) if v.ends_with("px") => v
            .trim_end_matches("px")
            .parse()
            .map_or(AvailableSpace::MaxContent, AvailableSpace::Definite),
        Some("min-content") => AvailableSpace::MinContent,
        _ => AvailableSpace::MaxContent,
    }
}

/// Taffy-style rounding: edges rounded in absolute coordinates.
fn round_rect(rect: Rect, parent_abs: (f32, f32)) -> (f32, f32, f32, f32) {
    let x = rect.x.round() - parent_abs.0.round();
    let y = rect.y.round() - parent_abs.1.round();
    let w = (rect.x + rect.width).round() - rect.x.round();
    let h = (rect.y + rect.height).round() - rect.y.round();
    (x, y, w, h)
}

fn compare(
    expectation: &XmlNode,
    keys: &[NodeKey],
    next: &mut usize,
    tree: &bmux_layout::tree::FragmentTree,
    parent_abs: (f32, f32),
    tolerance: f32,
    errors: &mut Vec<String>,
) {
    let key = keys[*next];
    *next += 1;
    let rect = tree
        .fragments_of(key)
        .first()
        .and_then(|&i| tree.get(i))
        .map_or(Rect::new(parent_abs.0, parent_abs.1, 0.0, 0.0), |f| f.rect);
    let actual = round_rect(rect, parent_abs);
    let expected = (
        expectation
            .attr("x")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.0),
        expectation
            .attr("y")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.0),
        expectation
            .attr("width")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.0),
        expectation
            .attr("height")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.0),
    );
    let close = |a: f32, b: f32| (a - b).abs() <= tolerance + 0.001;
    if !(close(actual.0, expected.0)
        && close(actual.1, expected.1)
        && close(actual.2, expected.2)
        && close(actual.3, expected.3))
    {
        errors.push(format!(
            "node {}: expected {expected:?}, got {actual:?}",
            *next - 1
        ));
    }
    for child in &expectation.children {
        compare(child, keys, next, tree, (rect.x, rect.y), tolerance, errors);
    }
}

/// Runs one fixture; returns the mismatches.
fn run(test: &XmlNode) -> Vec<String> {
    let Some(input) = test.child("input").and_then(|i| i.children.first()) else {
        return vec!["no input".into()];
    };
    let scrollbar = test_scrollbar(input);
    let mut tree = SimpleTree::new();
    let mut keys = Vec::new();
    build(input, None, &mut tree, &mut keys);
    let viewport = test.child("viewport");
    let viewport = Size::new(
        space(viewport.and_then(|v| v.attr("width"))),
        space(viewport.and_then(|v| v.attr("height"))),
    );
    let mut layout = LayoutTree::with_config(
        &tree,
        LayoutConfig {
            scrollbar_width: scrollbar,
        },
    );
    let fragments = layout.layout(viewport, &MonospaceMeasurer::ahem());
    let mut errors = Vec::new();
    let tolerance = input
        .attr("fit-tolerance")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);
    if let Some(expectations) = test.child("expectations").and_then(|e| e.children.first()) {
        let mut next = 0;
        compare(
            expectations,
            &keys,
            &mut next,
            &fragments,
            (0.0, 0.0),
            tolerance,
            &mut errors,
        );
    }
    errors
}

fn test_scrollbar(node: &XmlNode) -> f32 {
    if let Some(v) = node.attr("scrollbar-width").and_then(|v| v.parse().ok()) {
        return v;
    }
    node.children.iter().map(test_scrollbar).fold(0.0, f32::max)
}

const SUITES: &[(&str, &str)] = &[
    ("block", include_str!("taffy/block.xml")),
    ("blockflex", include_str!("taffy/blockflex.xml")),
    ("blockgrid", include_str!("taffy/blockgrid.xml")),
    ("contain", include_str!("taffy/contain.xml")),
    ("flex", include_str!("taffy/flex.xml")),
    ("float", include_str!("taffy/float.xml")),
    ("grid", include_str!("taffy/grid.xml")),
    ("gridflex", include_str!("taffy/gridflex.xml")),
    ("leaf", include_str!("taffy/leaf.xml")),
];

#[test]
fn taffy_fixtures() {
    let expected_failures: BTreeSet<&str> = include_str!("taffy/expected-failures.txt")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    let filter = std::env::var("TAFFY_FILTER").ok();
    let verbose = std::env::var("TAFFY_VERBOSE").is_ok();
    let mut report = String::new();
    let mut unexpected = Vec::new();
    let mut fixed = Vec::new();
    let mut failing_names = Vec::new();
    let (mut total_pass, mut total) = (0, 0);
    for (suite, source) in SUITES {
        let mut pass = 0;
        let mut count = 0;
        for suite_node in parse_xml(source) {
            for test in suite_node.children.iter().filter(|t| t.name == "test") {
                let name = test.attr("name").unwrap_or("?").to_string();
                if filter
                    .as_ref()
                    .is_some_and(|f| !format!("{suite}/{name}").contains(f.as_str()))
                {
                    continue;
                }
                count += 1;
                if std::env::var("TAFFY_TRACE").is_ok() {
                    eprintln!("running {suite}/{name}");
                }
                let errors = std::panic::catch_unwind(|| run(test))
                    .unwrap_or_else(|_| vec!["panicked".into()]);
                let id = format!("{suite}/{name}");
                if errors.is_empty() {
                    pass += 1;
                    if expected_failures.contains(id.as_str()) {
                        fixed.push(id);
                    }
                } else {
                    failing_names.push(id.clone());
                    if verbose {
                        let _ = writeln!(report, "FAIL {id}: {}", errors.join("; "));
                    }
                    if !expected_failures.contains(id.as_str()) {
                        unexpected.push(format!("{id}: {}", errors.join("; ")));
                    }
                }
            }
        }
        let _ = writeln!(report, "{suite}: {pass}/{count}");
        total_pass += pass;
        total += count;
    }
    let _ = writeln!(report, "total: {total_pass}/{total}");
    println!("{report}");
    if std::env::var("TAFFY_WRITE_FAILURES").is_ok() {
        let mut list = String::from(
            "# Taffy fixtures bmux_layout does not pass yet (suite/test). Regenerate with\n# TAFFY_WRITE_FAILURES=1 cargo test -p bmux_layout --test taffy_fixtures.\n",
        );
        for name in &failing_names {
            list.push_str(name);
            list.push('\n');
        }
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/taffy/expected-failures.txt"
        );
        std::fs::write(path, list).expect("write expected failures");
        return;
    }
    if !fixed.is_empty() {
        println!("now passing (remove from expected-failures.txt): {fixed:?}");
    }
    assert!(
        filter.is_some() || unexpected.is_empty(),
        "{} unexpected failures:\n{}",
        unexpected.len(),
        unexpected.join("\n")
    );
}
