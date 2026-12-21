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

use std::collections::{BTreeMap, BTreeSet};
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
const IGNORED: &[&str] = &["fit-tolerance", "grid-lanes-direction", "scrollbar-width"];

/// One of Taffy's four fixture variants. Inputs are derived from the vendored
/// `border_box_ltr` XML; the other variants' expected geometry lives in
/// `tests/taffy/variants/<variant>/<suite>.txt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Variant {
    BorderBoxLtr,
    BorderBoxRtl,
    ContentBoxLtr,
    ContentBoxRtl,
}

impl Variant {
    const ALL: [Self; 4] = [
        Self::BorderBoxLtr,
        Self::BorderBoxRtl,
        Self::ContentBoxLtr,
        Self::ContentBoxRtl,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::BorderBoxLtr => "border_box_ltr",
            Self::BorderBoxRtl => "border_box_rtl",
            Self::ContentBoxLtr => "content_box_ltr",
            Self::ContentBoxRtl => "content_box_rtl",
        }
    }

    const fn rtl(self) -> bool {
        matches!(self, Self::BorderBoxRtl | Self::ContentBoxRtl)
    }

    const fn content_box(self) -> bool {
        matches!(self, Self::ContentBoxLtr | Self::ContentBoxRtl)
    }

    const fn failures(self) -> &'static str {
        match self {
            Self::BorderBoxLtr => include_str!("taffy/expected-failures.txt"),
            Self::BorderBoxRtl => {
                include_str!("taffy/variants/border_box_rtl/expected-failures.txt")
            }
            Self::ContentBoxLtr => {
                include_str!("taffy/variants/content_box_ltr/expected-failures.txt")
            }
            Self::ContentBoxRtl => {
                include_str!("taffy/variants/content_box_rtl/expected-failures.txt")
            }
        }
    }

    fn failures_path(self) -> String {
        let dir = env!("CARGO_MANIFEST_DIR");
        if self == Self::BorderBoxLtr {
            format!("{dir}/tests/taffy/expected-failures.txt")
        } else {
            format!(
                "{dir}/tests/taffy/variants/{}/expected-failures.txt",
                self.name()
            )
        }
    }
}

fn css_for(node: &XmlNode, root: bool, variant: Variant, dir: Option<u8>) -> String {
    let mut css = String::from(BASE);
    if variant.content_box() {
        css.push_str("box-sizing:content-box;");
    }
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
        let value = match (property.as_str(), value.as_str(), variant.rtl(), dir) {
            ("direction", _, _, Some(b'r')) => "rtl",
            ("direction", _, _, Some(b'l')) => "ltr",
            ("direction", "ltr", true, None) => "rtl",
            ("direction", "rtl", true, None) => "ltr",
            _ => value.as_str(),
        };
        let _ = write!(css, "{property}:{value};");
    }
    css.push_str(root_css);
    css
}

/// How fixture inputs are built for a variant.
#[derive(Debug, Clone, Copy)]
struct Build<'a> {
    variant: Variant,
    /// Per-node `direction` values (`l` / `r`, `-` for none) in pre-order.
    dirs: Option<&'a [u8]>,
}

fn build(
    node: &XmlNode,
    parent: Option<(NodeKey, &ComputedValues)>,
    how: Build<'_>,
    tree: &mut SimpleTree,
    keys: &mut Vec<NodeKey>,
) {
    let dir = how
        .dirs
        .and_then(|d| d.get(keys.len()).copied())
        .filter(|&c| c != b'-');
    let css = css_for(node, parent.is_none(), how.variant, dir);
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
        build(child, Some((key, &style)), how, tree, keys);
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

/// The `direction` attribute of every input node in pre-order.
fn input_directions(node: &XmlNode, out: &mut Vec<u8>) {
    out.push(match node.attr("direction") {
        Some("rtl") => b'r',
        Some("ltr") => b'l',
        _ => b'-',
    });
    for child in &node.children {
        input_directions(child, out);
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

type Expected = (f32, f32, f32, f32);

/// Expected border boxes in pre-order, plus each node's child count (for parent offsets).
#[derive(Debug, Default, Clone)]
struct Expectations {
    rects: Vec<Expected>,
    children: Vec<usize>,
    /// Input `direction` values per node for variants that do not simply swap them.
    dirs: Option<Vec<u8>>,
}

fn expectations_from_xml(node: &XmlNode, out: &mut Expectations) {
    let num = |name: &str| node.attr(name).and_then(|v| v.parse().ok()).unwrap_or(0.0);
    out.rects
        .push((num("x"), num("y"), num("width"), num("height")));
    out.children.push(node.children.len());
    for child in &node.children {
        expectations_from_xml(child, out);
    }
}

/// Parses one compact line: `name x,y,w,h/children ...`.
fn expectations_from_line(fields: &str) -> Expectations {
    let mut out = Expectations::default();
    for item in fields.split_whitespace() {
        if let Some(dirs) = item.strip_prefix("dirs=") {
            out.dirs = Some(dirs.as_bytes().to_vec());
            continue;
        }
        let (rect, children) = item.split_once('/').unwrap_or((item, "0"));
        let mut nums = rect.split(',').map(|v| v.parse().unwrap_or(0.0));
        let mut next = || nums.next().unwrap_or(0.0);
        out.rects.push((next(), next(), next(), next()));
        out.children.push(children.parse().unwrap_or(0));
    }
    out
}

fn compact_line(exp: &Expectations) -> String {
    let mut line = String::new();
    if let Some(dirs) = &exp.dirs {
        let _ = write!(line, " dirs={}", String::from_utf8_lossy(dirs));
    }
    for (rect, children) in exp.rects.iter().zip(&exp.children) {
        let _ = write!(
            line,
            " {},{},{},{}/{children}",
            rect.0, rect.1, rect.2, rect.3
        );
    }
    line
}

/// How geometry is compared.
#[derive(Debug, Clone, Copy)]
struct Check {
    tolerance: f32,
    /// Whether edges are rounded (Taffy's `use-rounding`).
    rounding: bool,
}

fn compare(
    exp: &Expectations,
    keys: &[NodeKey],
    next: &mut usize,
    tree: &bmux_layout::tree::FragmentTree,
    parent_abs: (f32, f32),
    check: Check,
    errors: &mut Vec<String>,
) {
    let Check {
        tolerance,
        rounding,
    } = check;
    let index = *next;
    *next += 1;
    let Some(&key) = keys.get(index) else {
        errors.push(format!("node {index}: missing input node"));
        return;
    };
    let rect = tree
        .fragments_of(key)
        .first()
        .map_or(Rect::new(parent_abs.0, parent_abs.1, 0.0, 0.0), |&i| {
            tree.rect(i)
        });
    let actual = if rounding {
        round_rect(rect, parent_abs)
    } else {
        (
            rect.x - parent_abs.0,
            rect.y - parent_abs.1,
            rect.width,
            rect.height,
        )
    };
    let expected = exp.rects[index];
    let close = |a: f32, b: f32| (a - b).abs() <= tolerance + 0.001;
    if !(close(actual.0, expected.0)
        && close(actual.1, expected.1)
        && close(actual.2, expected.2)
        && close(actual.3, expected.3))
    {
        errors.push(format!(
            "node {index}: expected {expected:?}, got {actual:?}"
        ));
    }
    for _ in 0..exp.children[index] {
        compare(exp, keys, next, tree, (rect.x, rect.y), check, errors);
    }
}

/// Runs one fixture; returns the mismatches.
fn run(test: &XmlNode, variant: Variant, exp: &Expectations) -> Vec<String> {
    let Some(input) = test.child("input").and_then(|i| i.children.first()) else {
        return vec!["no input".into()];
    };
    let scrollbar = test_scrollbar(input);
    let mut tree = SimpleTree::new();
    let mut keys = Vec::new();
    let how = Build {
        variant,
        dirs: exp.dirs.as_deref(),
    };
    build(input, None, how, &mut tree, &mut keys);
    let viewport = test.child("viewport");
    let viewport = Size::new(
        space(viewport.and_then(|v| v.attr("width"))),
        space(viewport.and_then(|v| v.attr("height"))),
    );
    let mut layout = LayoutTree::with_config(
        &tree,
        LayoutConfig {
            scrollbar_width: scrollbar,
            ..LayoutConfig::default()
        },
    );
    let fragments = layout.layout(viewport, &MonospaceMeasurer::ahem());
    let mut errors = Vec::new();
    let rounding = test.attr("use-rounding") != Some("false");
    let tolerance = input
        .attr("fit-tolerance")
        .and_then(|v| v.parse().ok())
        .unwrap_or(if rounding { 0.0 } else { 0.1 });
    if !exp.rects.is_empty() {
        let mut next = 0;
        compare(
            exp,
            &keys,
            &mut next,
            &fragments,
            (0.0, 0.0),
            Check {
                tolerance,
                rounding,
            },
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

/// Compact expectations for the non-vendored variants, keyed by suite.
fn variant_expectations(variant: Variant, suite: &str) -> &'static str {
    macro_rules! table {
        ($($v:literal),*) => {
            match (variant.name(), suite) {
                $(
                    ($v, "block") => include_str!(concat!("taffy/variants/", $v, "/block.txt")),
                    ($v, "blockflex") => include_str!(concat!("taffy/variants/", $v, "/blockflex.txt")),
                    ($v, "blockgrid") => include_str!(concat!("taffy/variants/", $v, "/blockgrid.txt")),
                    ($v, "contain") => include_str!(concat!("taffy/variants/", $v, "/contain.txt")),
                    ($v, "flex") => include_str!(concat!("taffy/variants/", $v, "/flex.txt")),
                    ($v, "float") => include_str!(concat!("taffy/variants/", $v, "/float.txt")),
                    ($v, "grid") => include_str!(concat!("taffy/variants/", $v, "/grid.txt")),
                    ($v, "gridflex") => include_str!(concat!("taffy/variants/", $v, "/gridflex.txt")),
                    ($v, "leaf") => include_str!(concat!("taffy/variants/", $v, "/leaf.txt")),
                )*
                _ => "",
            }
        };
    }
    table!("border_box_rtl", "content_box_ltr", "content_box_rtl")
}

/// The base fixture name (without the `__border_box_ltr` suffix).
fn base_name(name: &str) -> &str {
    name.strip_suffix("__border_box_ltr").unwrap_or(name)
}

fn run_variant(variant: Variant) {
    let expected_failures: BTreeSet<&str> = variant
        .failures()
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
        let compact: BTreeMap<&str, &str> = variant_expectations(variant, suite)
            .lines()
            .filter_map(|l| l.split_once(' '))
            .collect();
        let mut pass = 0;
        let mut count = 0;
        for suite_node in parse_xml(source) {
            for test in suite_node.children.iter().filter(|t| t.name == "test") {
                let name = test.attr("name").unwrap_or("?");
                let base = base_name(name);
                let id = if variant == Variant::BorderBoxLtr {
                    format!("{suite}/{name}")
                } else {
                    format!("{suite}/{base}")
                };
                if filter.as_ref().is_some_and(|f| !id.contains(f.as_str())) {
                    continue;
                }
                let exp = if variant == Variant::BorderBoxLtr {
                    let mut exp = Expectations::default();
                    if let Some(node) = test.child("expectations").and_then(|e| e.children.first())
                    {
                        expectations_from_xml(node, &mut exp);
                    }
                    exp
                } else {
                    let Some(line) = compact.get(base) else {
                        continue;
                    };
                    expectations_from_line(line)
                };
                count += 1;
                if std::env::var("TAFFY_TRACE").is_ok() {
                    eprintln!("running {id}");
                }
                let errors = std::panic::catch_unwind(|| run(test, variant, &exp))
                    .unwrap_or_else(|_| vec!["panicked".into()]);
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
        let _ = writeln!(report, "{} {suite}: {pass}/{count}", variant.name());
        total_pass += pass;
        total += count;
    }
    let _ = writeln!(report, "{} total: {total_pass}/{total}", variant.name());
    println!("{report}");
    if std::env::var("TAFFY_WRITE_FAILURES").is_ok() && filter.is_none() {
        let mut list = format!(
            "# Taffy fixtures ({}) bmux_layout does not pass yet (suite/test). Regenerate with\n# TAFFY_WRITE_FAILURES=1 cargo test -p bmux_layout --test taffy_fixtures.\n",
            variant.name()
        );
        for name in &failing_names {
            list.push_str(name);
            list.push('\n');
        }
        std::fs::write(variant.failures_path(), list).expect("write expected failures");
        return;
    }
    if !fixed.is_empty() {
        println!("now passing (remove from expected-failures): {fixed:?}");
    }
    assert!(
        filter.is_some() || unexpected.is_empty(),
        "{} unexpected failures:\n{}",
        unexpected.len(),
        unexpected.join("\n")
    );
}

#[test]
fn taffy_fixtures() {
    run_variant(Variant::BorderBoxLtr);
}

#[test]
fn taffy_fixtures_border_box_rtl() {
    run_variant(Variant::BorderBoxRtl);
}

#[test]
fn taffy_fixtures_content_box_ltr() {
    run_variant(Variant::ContentBoxLtr);
}

#[test]
fn taffy_fixtures_content_box_rtl() {
    run_variant(Variant::ContentBoxRtl);
}

/// Regenerates `tests/taffy/variants/*/<suite>.txt` from a Taffy checkout:
/// `TAFFY_SRC=/path/to/taffy cargo test -p bmux_layout --test taffy_fixtures -- --ignored`.
#[test]
#[ignore = "needs TAFFY_SRC pointing at a Taffy checkout"]
fn generate_variant_expectations() {
    let Ok(src) = std::env::var("TAFFY_SRC") else {
        return;
    };
    for variant in Variant::ALL {
        if variant == Variant::BorderBoxLtr {
            continue;
        }
        let dir = format!(
            "{}/tests/taffy/variants/{}",
            env!("CARGO_MANIFEST_DIR"),
            variant.name()
        );
        std::fs::create_dir_all(&dir).expect("create variant dir");
        for (suite, source) in SUITES {
            let mut out = String::new();
            for suite_node in parse_xml(source) {
                for test in suite_node.children.iter().filter(|t| t.name == "test") {
                    let base = base_name(test.attr("name").unwrap_or("?"));
                    let path = format!("{src}/tests/xml/{suite}/{base}__{}.xml", variant.name());
                    let Ok(xml) = std::fs::read_to_string(&path) else {
                        continue;
                    };
                    let parsed = parse_xml(&xml);
                    let Some(node) = parsed
                        .first()
                        .and_then(|t| t.child("expectations"))
                        .and_then(|e| e.children.first())
                    else {
                        continue;
                    };
                    let mut exp = Expectations::default();
                    expectations_from_xml(node, &mut exp);
                    if let Some(input) = parsed
                        .first()
                        .and_then(|t| t.child("input"))
                        .and_then(|i| i.children.first())
                    {
                        let mut dirs = Vec::new();
                        input_directions(input, &mut dirs);
                        exp.dirs = Some(dirs);
                    }
                    let _ = writeln!(out, "{base}{}", compact_line(&exp));
                }
            }
            std::fs::write(format!("{dir}/{suite}.txt"), out).expect("write variant");
        }
        let failures = format!("{dir}/expected-failures.txt");
        if std::fs::metadata(&failures).is_err() {
            std::fs::write(failures, "").expect("write failures");
        }
    }
}
