//! Incremental relayout on the native backend: after any DOM change, the snapshot the
//! next layout produces (restyling, rebuilding boxes, laying out and painting only what
//! the change reaches) is the one a layout from scratch produces.
//!
//! Each page is mutated at random (seeded, so failures replay): elements inserted and
//! removed anywhere, text replaced, classes, ids and inline styles changed. After every
//! step the mutated document is laid out and compared with a new document given the same
//! mutations and laid out once, from scratch.

#![cfg(feature = "native")]

use std::fmt::Write as _;

use bmux_html::models::{LayoutSnapshot, NodeId, PagePolicy, ScriptPolicy, Viewport};
use bmux_html::{Document, HtmlEngine, NodeKind};

const VIEWPORT: Viewport = Viewport::new(80, 24);

fn load(source: &str) -> Document {
    HtmlEngine::native()
        .load(
            source,
            None,
            PagePolicy {
                script: ScriptPolicy::Off,
                ..PagePolicy::default()
            },
        )
        .expect("load")
}

/// A small deterministic generator (xorshift).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.next() % (bound.max(1) as u64)).unwrap_or(0)
    }
}

/// A docs-like page with structural selectors, sibling combinators, counters, floats,
/// tables, lists, a scroll container and sticky and positioned boxes.
fn page() -> String {
    let mut body = String::new();
    for index in 0..12 {
        let _ = write!(
            body,
            "<h2 id=\"h{index}\" class=\"title\">Heading {index}</h2>\
             <p class=\"text\">Paragraph {index} with <a href=\"/p{index}\">a link</a> and \
             <code>code</code> that wraps over the line at narrow widths.</p>\
             <ul><li>One {index}</li><li>Two</li><li>Three <em>em</em></li></ul>"
        );
    }
    format!(
        r#"<!DOCTYPE html><html><head><title>Mutations</title><style>
li:first-child {{ font-weight: bold }}
li:last-child {{ text-decoration: underline }}
li:nth-child(2n) {{ background: #eef }}
h2 + p {{ margin-top: 0 }}
h2 ~ ul {{ border-left: 1px solid #888 }}
p:only-child {{ color: red }}
.title {{ counter-increment: section }}
.title::before {{ content: counter(section) ". " }}
.float {{ float: left; width: 80px; height: 32px; background: #fce }}
.big {{ height: 64px }}
.hidden {{ display: none }}
.sticky {{ position: sticky; top: 0; background: #eee }}
.abs {{ position: absolute; top: 8px; right: 0; width: 64px }}
div:empty {{ height: 16px; background: #ddd }}
</style></head><body style="margin:0">
<div class="sticky">Sticky bar</div>
<div id="pane" style="height:160px;overflow:auto">{body}</div>
<table><tr><td>a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr></table>
<div class="abs">Positioned</div>
{body}
</body></html>"#
    )
}

/// The page's elements in tree order (below `<body>`).
fn elements(document: &Document) -> Vec<NodeId> {
    document
        .with_page(|hosted| {
            let page = hosted.page.borrow();
            let mut out = Vec::new();
            let mut stack = vec![page.document()];
            while let Some(node) = stack.pop() {
                if page.kind(node) == Some(NodeKind::Element) {
                    out.push(node);
                }
                let children = page.children(node);
                stack.extend(children.into_iter().rev());
            }
            let body = out
                .iter()
                .position(|&node| page.tag_name(node).as_deref() == Some("body"))
                .unwrap_or(0);
            out.split_off(body + 1)
        })
        .unwrap()
}

/// One mutation, picked from `rng`; applied identically to every document given the same
/// draws.
fn mutate(document: &Document, rng: &mut Rng) -> String {
    let targets = elements(document);
    let target = targets[rng.below(targets.len())];
    let kind = rng.below(8);
    let choice = rng.below(1000);
    document
        .with_page(move |hosted| {
            let mut page = hosted.page.borrow_mut();
            let children = page.children(target);
            match kind {
                0 | 1 => {
                    let tags = ["p", "div", "li", "span", "h2", "ul"];
                    let tag = tags[choice % tags.len()];
                    let element = page.create_element(tag);
                    let text = page.create_text(&format!("Inserted {tag} {choice}"));
                    page.insert_before(element, text, None).unwrap();
                    if choice.is_multiple_of(3) {
                        let _ = page.set_attribute(element, "class", "title");
                    }
                    let before = (!children.is_empty())
                        .then(|| children[choice % (children.len() + 1)..].first().copied())
                        .flatten();
                    let _ = page.insert_before(target, element, before);
                    format!("insert {tag} into {target:?} before {before:?}")
                }
                2 => {
                    let _ = page.remove(target);
                    format!("remove {target:?}")
                }
                3 => {
                    let _ = page.set_text_content(target, &format!("Text {choice} here"));
                    format!("text of {target:?}")
                }
                4 => {
                    let classes = ["", "big", "hidden", "float", "title", "text", "sticky"];
                    let class = classes[choice % classes.len()];
                    let _ = page.set_attribute(target, "class", class);
                    format!("class {class} on {target:?}")
                }
                5 => {
                    let styles = ["", "height:48px", "margin:12px", "color:blue", "width:50%"];
                    let style = styles[choice % styles.len()];
                    let _ = page.set_attribute(target, "style", style);
                    format!("style {style} on {target:?}")
                }
                6 => {
                    let _ = page.set_attribute(target, "id", &format!("id{choice}"));
                    format!("id on {target:?}")
                }
                _ => {
                    // Move an element: remove and insert elsewhere.
                    if let Some(&child) = children.first() {
                        let _ = page.remove(child);
                        let _ = page.insert_before(target, child, None);
                    }
                    format!("move first child of {target:?} to its end")
                }
            }
        })
        .unwrap()
}

/// An element inserted among the children of `#wide`, when the page has it.
fn insert_into_wide(document: &Document, rng: &mut Rng) -> Option<String> {
    let choice = rng.below(1000);
    document
        .with_page(move |hosted| {
            let mut page = hosted.page.borrow_mut();
            let wide = page.element_by_id("wide")?;
            let children = page.children(wide);
            let tags = ["p", "div", "h2", "ul", "span"];
            let tag = tags[choice % tags.len()];
            let element = page.create_element(tag);
            let text = page.create_text(&format!("Wide {tag} {choice}"));
            page.insert_before(element, text, None).unwrap();
            if choice % 4 == 1 {
                let _ = page.set_attribute(element, "class", "float");
            }
            let before = children.get(choice % (children.len() + 1)).copied();
            let _ = page.insert_before(wide, element, before);
            Some(format!("insert {tag} into #wide before {before:?}"))
        })
        .unwrap()
}

/// A `<style>` that comes or goes in `#sheets`, when the page has it.
fn change_sheets(document: &Document, rng: &mut Rng) -> Option<String> {
    let choice = rng.below(1000);
    let sheets = [
        "li { color: green } .text a { background: #ff0 }",
        "h2::before { content: '# '; color: blue }",
        "p:has(code) { border-left: 1px solid red } .text { --tint: #080 }",
        "body { color: #333 } em { color: var(--tint, red) }",
        "@layer late { li { color: purple; text-decoration: underline } }",
        "ul:not(:has(em)) li { font-weight: bold }",
        "@media (min-width: 1px) { .title { color: teal } }",
    ];
    document
        .with_page(move |hosted| {
            let mut page = hosted.page.borrow_mut();
            let place = page.element_by_id("sheets")?;
            let children = page.children(place);
            if choice.is_multiple_of(3)
                && let Some(&sheet) = children.get(choice % children.len().max(1))
            {
                let _ = page.remove(sheet);
                return Some(format!("sheet {sheet:?} goes"));
            }
            let css = sheets[choice % sheets.len()];
            let element = page.create_element("style");
            let text = page.create_text(css);
            page.insert_before(element, text, None).unwrap();
            let before = children.get(choice % (children.len() + 1)).copied();
            let _ = page.insert_before(place, element, before);
            Some(format!("sheet {css} before {before:?}"))
        })
        .unwrap()
}

/// What scripts read of the style of every element.
fn computed(document: &Document) -> Vec<(NodeId, Option<String>, Option<String>)> {
    let elements = elements(document);
    document
        .with_page(move |hosted| {
            let mut page = hosted.page.borrow_mut();
            elements
                .into_iter()
                .map(|node| {
                    let mut read = |property| page.computed_property(node, property);
                    (node, read("color"), read("font-weight"))
                })
                .collect()
        })
        .unwrap()
}

/// The parts of a rectangle.
type Rect = Option<[f64; 4]>;

/// Where every element is in CSS px, and the size of what it holds.
fn measured(document: &Document) -> Vec<(NodeId, Rect, Rect)> {
    let elements = elements(document);
    document
        .with_page(move |hosted| {
            let page = hosted.page.borrow();
            elements
                .into_iter()
                .map(|node| (node, page.node_rect_px(node), page.client_metrics_px(node)))
                .collect()
        })
        .unwrap()
}

/// A layout from scratch of the page after the mutations of `steps + 1` steps of seed
/// `seed`: a new document given them, laid out once.
fn from_scratch(
    source: &str,
    seed: u64,
    step: usize,
) -> (Document, std::sync::Arc<LayoutSnapshot>) {
    let document = load(source);
    let mut rng = Rng(seed);
    for _ in 0..=step {
        mutate(&document, &mut rng);
        insert_into_wide(&document, &mut rng);
        change_sheets(&document, &mut rng);
    }
    let snapshot = document.layout(VIEWPORT);
    (document, snapshot)
}

fn first_difference(expected: &LayoutSnapshot, actual: &LayoutSnapshot) -> Option<String> {
    let expected = format!("{expected:#?}");
    let actual = format!("{actual:#?}");
    let line = expected
        .lines()
        .zip(actual.lines())
        .position(|(a, b)| a != b)
        .or_else(|| {
            (expected.lines().count() != actual.lines().count())
                .then(|| expected.lines().count().min(actual.lines().count()))
        })?;
    let context = |text: &str| {
        text.lines()
            .skip(line.saturating_sub(10))
            .take(16)
            .collect::<Vec<_>>()
            .join("\n")
    };
    Some(format!(
        "line {line}\n--- from scratch\n{}\n--- incremental\n{}",
        context(&expected),
        context(&actual)
    ))
}

/// A page with a container wide enough to lay its children out in groups (and to take
/// inserted and removed children in place).
fn wide_page() -> String {
    let mut body = String::new();
    for index in 0..300 {
        let _ = match index % 6 {
            0 => write!(body, "<h2 class=\"title\">Heading {index}</h2>"),
            1 => write!(
                body,
                "<p class=\"text\">Paragraph {index} with <a href=\"/p{index}\">a link</a> that wraps.</p>"
            ),
            2 => write!(body, "<div class=\"float\">float {index}</div>"),
            3 => write!(body, "<ul><li>One {index}</li><li>Two</li></ul>"),
            4 => write!(body, "<div style=\"margin:16px 0\">margins {index}</div>"),
            _ => write!(body, "<div></div>"),
        };
    }
    format!(
        r#"<!DOCTYPE html><html><head><title>Wide</title><style>
li:first-child {{ font-weight: bold }}
h2 + p {{ margin-top: 0 }}
.title {{ counter-increment: section }}
.title::before {{ content: counter(section) ". " }}
.float {{ float: left; width: 80px; height: 32px }}
.big {{ height: 64px }}
.hidden {{ display: none }}
.sticky {{ position: sticky; top: 0 }}
div:empty {{ height: 16px }}
</style></head><body style="margin:0"><div id="wide">{body}</div></body></html>"#
    )
}

#[test]
fn incremental_relayout_matches_a_layout_from_scratch() {
    check_random_mutations(&page(), 60);
}

#[test]
fn incremental_relayout_of_a_wide_container_matches_a_layout_from_scratch() {
    check_random_mutations(&wide_page(), 40);
}

/// Sheets that come and go, `:has()` and shadow trees.
#[test]
fn incremental_styles_match_styles_from_scratch() {
    let page = page()
        .replace(
            "</style>",
            "div:has(> .big) { background: #fee }
             ul:has(li:nth-child(4)) li { color: navy }
             h2:not(:has(+ .text)) { color: maroon }
             body:has(#pane .hidden) em { color: olive }
             .abs:has(em, .float)::before { content: 'has ' }</style>",
        )
        .replace(
            "<div class=\"abs\">Positioned</div>",
            "<div id=\"sheets\"></div><div class=\"abs\">Positioned</div>
             <section><template shadowrootmode=\"open\"><style>:host { color: blue }
             ::slotted(p) { font-weight: bold } b { color: red }</style><b>In</b><slot></slot>
             </template><p>Slotted</p></section>",
        );
    check_random_mutations(&page, 60);
}

fn check_random_mutations(source: &str, steps: usize) {
    for seed in [
        0x9e37_79b9_7f4a_7c15_u64,
        0x2545_f491_4f6c_dd1d,
        0x1234_5678_9abc_def1,
    ] {
        let document = load(source);
        let _ = document.layout(VIEWPORT);
        let mut rng = Rng(seed);
        let mut log = Vec::new();
        for step in 0..steps {
            log.push(mutate(&document, &mut rng));
            if let Some(change) = insert_into_wide(&document, &mut rng) {
                log.push(change);
            }
            log.extend(change_sheets(&document, &mut rng));
            let incremental = document.layout(VIEWPORT);
            let (scratch, expected) = from_scratch(source, seed, step);
            if let Some(difference) = first_difference(&expected, &incremental) {
                panic!(
                    "seed {seed:#x} step {step}: {difference}\nmutations:\n{}",
                    log.join("\n")
                );
            }
            // (Nor after every step, so several changes come at once.)
            if step % 4 != 1 {
                // (Floats of a sum depend on where it began.)
                let is_near = |a: Rect, b: Rect| match (a, b) {
                    (Some(a), Some(b)) => a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.01),
                    _ => a == b,
                };
                for (expected, given) in measured(&scratch).iter().zip(measured(&document)) {
                    let is_same = expected.0 == given.0
                        && is_near(expected.1, given.1)
                        && is_near(expected.2, given.2);
                    assert!(
                        is_same,
                        "seed {seed:#x} step {step}: {expected:?} is {given:?}\nmutations:\n{}",
                        log.join("\n")
                    );
                }
            }
            // (Not after every step: it is brought up to date for several at once too.)
            if step.is_multiple_of(3) {
                for (expected, given) in computed(&scratch).iter().zip(computed(&document)) {
                    assert!(
                        *expected == given,
                        "seed {seed:#x} step {step}: {expected:?} is {given:?}\nmutations:\n{}",
                        log.join("\n")
                    );
                }
            }
        }
    }
}

/// A cell size change and back drops every cached style, box and layout: after any
/// mutations, the document laid out at another cell size and back is the one a new
/// document given the same mutations lays out.
#[test]
fn switching_the_cell_size_and_back_matches_a_layout_from_scratch() {
    let other = Viewport {
        cell_px: bmux_html::models::CellPixels {
            width: 9,
            height: 18,
        },
        ..VIEWPORT
    };
    for source in [page(), wide_page()] {
        let seed = 0x9e37_79b9_7f4a_7c15_u64;
        let document = load(&source);
        let _ = document.layout(VIEWPORT);
        let mut rng = Rng(seed);
        for step in 0..30 {
            let change = mutate(&document, &mut rng);
            insert_into_wide(&document, &mut rng);
            change_sheets(&document, &mut rng);
            let _ = document.layout(other);
            let switched = document.layout(VIEWPORT);
            let (_, expected) = from_scratch(&source, seed, step);
            if let Some(difference) = first_difference(&expected, &switched) {
                panic!("step {step} ({change}): {difference}");
            }
        }
    }
}
