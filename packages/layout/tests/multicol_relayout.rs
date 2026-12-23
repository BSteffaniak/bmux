//! Multi-column content is flowed with its children's records (and groups) and its break
//! points are reused per top-level box (`fragmentation::analyze`): relaying a multi-column
//! container out after random changes (text, styles, inserted and removed children of every
//! kind, content above it, the width) must give exactly the box tree and the layout a build
//! from scratch gives. Seeds are
//! fixed, so failures reproduce; `BMUX_LAYOUT_RANDOM_DOCUMENTS` raises the document count.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};

use bmux_layout::fragment::FragmentKind;
use bmux_layout::geom::{AvailableSpace, Size};
use bmux_layout::input::{LayoutSource, NodeKey};
use bmux_layout::markup;
use bmux_layout::simple::{SimpleTree, style_from_css};
use bmux_layout::text::MonospaceMeasurer;
use bmux_layout::tree::{FragmentTree, ScrollState};
use bmux_layout::{FlowGroups, LayoutConfig, LayoutTree, StyleChange};

/// The heap this test may hold at once: a layout that grows without bound (a relayout
/// loop, a cache never freed) fails the allocation that crosses it, and the test aborts at
/// once instead of taking the machine's memory.
const HEAP_LIMIT: usize = 1 << 30;

/// The system allocator, refusing allocations past [`HEAP_LIMIT`] live bytes.
struct Bounded;

static LIVE: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator, only counting the sizes it hands out and
// takes back.
unsafe impl GlobalAlloc for Bounded {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size() > HEAP_LIMIT {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            return std::ptr::null_mut();
        }
        // SAFETY: the caller's layout, as `GlobalAlloc::alloc` requires.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: `ptr` came from `alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Bounded = Bounded;

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % (n.max(1) as u64)).unwrap_or(0)
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

/// How many random documents a randomized test checks: `default`, or
/// `BMUX_LAYOUT_RANDOM_DOCUMENTS` to stress it.
fn documents(default: usize) -> usize {
    std::env::var("BMUX_LAYOUT_RANDOM_DOCUMENTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn words(rng: &mut Rng, most: usize) -> String {
    const WORDS: [&str; 8] = ["a", "bb", "ccc", "dddd", "eeeee", "ffffffffffff", "g", "hh"];
    let count = rng.below(most) + 1;
    (0..count)
        .map(|_| WORDS[rng.below(WORDS.len())])
        .collect::<Vec<_>>()
        .join(" ")
}

fn paragraph(rng: &mut Rng, out: &mut String) {
    let style = [
        "margin:4px 0",
        "margin:0",
        "padding-top:3px",
        "text-indent:7px",
        "break-inside:avoid",
        "margin-top:-3px",
    ][rng.below(6)];
    let _ = write!(out, r#"<p style="{style}">{}</p>"#, words(rng, 14));
}

/// One child of the column content (at `depth`, nested spanners allowed or not).
fn child(rng: &mut Rng, depth: u32, spanners: bool, out: &mut String) {
    match rng.below(if depth > 1 { 4 } else { 12 }) {
        0 | 1 => paragraph(rng, out),
        2 => {
            let _ = write!(out, r#"<div style="height:{}px"></div>"#, rng.below(30));
        }
        3 => {
            let _ = write!(
                out,
                r#"<img width="{}" height="{}">"#,
                rng.below(30) + 5,
                rng.below(40) + 5
            );
        }
        4 => {
            let side = if rng.chance(50) { "left" } else { "right" };
            let _ = write!(
                out,
                r#"<div style="float:{side};width:{}px;height:{}px"></div>"#,
                rng.below(30) + 5,
                rng.below(40) + 5
            );
        }
        5 => {
            let _ = write!(
                out,
                r#"<div style="position:absolute;top:{}px;width:9px;height:9px"></div>"#,
                rng.below(20)
            );
        }
        6 => {
            let control = [
                "break-before:column",
                "break-after:column",
                "break-inside:avoid",
                "break-before:avoid",
            ][rng.below(4)];
            let _ = write!(out, r#"<div style="{control};padding:2px 0">"#);
            for _ in 0..=rng.below(2) {
                paragraph(rng, out);
            }
            out.push_str("</div>");
        }
        7 if spanners => {
            // A spanner deeper in the content.
            out.push_str(r#"<div style="margin:3px 0">"#);
            paragraph(rng, out);
            let _ = write!(
                out,
                r#"<div style="column-span:all;height:{}px"></div>"#,
                rng.below(20) + 1
            );
            paragraph(rng, out);
            out.push_str("</div>");
        }
        8 => {
            // A nested multi-column container.
            out.push_str(r#"<div style="columns:2;column-gap:4px">"#);
            for _ in 0..=rng.below(3) {
                paragraph(rng, out);
            }
            out.push_str("</div>");
        }
        _ => {
            let _ = write!(
                out,
                r#"<div style="margin:{}px 0;border-top:{}px solid;padding-left:3px">"#,
                rng.below(8),
                rng.below(3)
            );
            for _ in 0..=rng.below(3) {
                child(rng, depth + 1, spanners, out);
            }
            out.push_str("</div>");
        }
    }
}

/// A document: a spacer, a multi-column container of random content, a paragraph after.
fn document(rng: &mut Rng) -> String {
    let mut container = format!(
        "columns:{};column-gap:{}px",
        rng.below(3) + 2,
        rng.below(12)
    );
    if rng.chance(20) {
        let _ = write!(
            container,
            ";column-fill:auto;height:{}px",
            rng.below(200) + 40
        );
    } else if rng.chance(15) {
        let _ = write!(container, ";max-height:{}px", rng.below(200) + 40);
    }
    if rng.chance(20) {
        container.push_str(";column-rule:2px solid");
    }
    if rng.chance(10) {
        container.push_str(";position:relative");
    }
    let mut out = format!(
        r#"<div style="font-size:10px;line-height:10px"><div style="height:{}px"></div><div style="{container}">"#,
        rng.below(20)
    );
    // Sometimes many children (groups); sometimes direct spanners (column sets).
    let count = if rng.chance(15) {
        rng.below(40) + 20
    } else {
        rng.below(14) + 1
    };
    let direct = rng.chance(20);
    let nested = rng.chance(50);
    for _ in 0..count {
        if rng.chance(8) {
            // Inline-level content beside the blocks (anonymous blocks wrap it).
            let _ = write!(out, "{} ", words(rng, 4));
        }
        if direct && rng.chance(10) {
            let _ = write!(
                out,
                r#"<div style="column-span:all;height:{}px">{}</div>"#,
                rng.below(15) + 1,
                words(rng, 3)
            );
        } else {
            child(rng, 0, nested, &mut out);
        }
    }
    out.push_str("</div><p>after</p></div>");
    out
}

/// Every fragment but groups, in paint order: kind, node and rectangle.
fn dump(tree: &FragmentTree) -> Vec<(String, [f32; 4])> {
    tree.paint_order()
        .into_iter()
        .filter_map(|index| {
            let flat = tree.get(index)?;
            if matches!(flat.fragment.kind, FragmentKind::Group) {
                return None;
            }
            let rect = tree.rect(index);
            let kind = match &flat.fragment.kind {
                FragmentKind::Text(text) => format!("text {:?}", text.as_str()),
                FragmentKind::Line { .. } => "line".to_string(),
                FragmentKind::InlineBox { .. } => "inline".to_string(),
                _ => "box".to_string(),
            };
            Some((
                format!("{kind} {:?}", flat.fragment.node),
                [rect.x, rect.y, rect.width, rect.height],
            ))
        })
        .collect()
}

/// Whether two dumps match: the same fragments, at the same places to a thousandth of a
/// pixel (content cached and moved to where it starts now, by records or the line cache,
/// may sit a rounding error away from where a layout from scratch puts it after a
/// balanced column height of a fraction of a pixel; true before column content kept
/// records too).
fn same(a: &[(String, [f32; 4])], b: &[(String, [f32; 4])]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| close(a, b))
}

fn close(a: &(String, [f32; 4]), b: &(String, [f32; 4])) -> bool {
    a.0 == b.0 && a.1.iter().zip(&b.1).all(|(x, y)| (x - y).abs() < 1e-3)
}

/// Groups form among a few children, so small multi-column containers use them too.
const SMALL: FlowGroups = FlowGroups {
    min_children: 6,
    size: 3,
};

fn config(groups: FlowGroups) -> LayoutConfig {
    LayoutConfig {
        flow_groups: groups,
        ..LayoutConfig::default()
    }
}

fn viewport(width: f32) -> Size<AvailableSpace> {
    Size::new(
        AvailableSpace::Definite(width),
        AvailableSpace::Definite(300.0),
    )
}

/// The element children of `node`.
fn elements(source: &SimpleTree, node: NodeKey) -> Vec<NodeKey> {
    source
        .child_keys(node)
        .iter()
        .copied()
        .filter(|&child| source.style(child).is_some())
        .collect()
}

/// The text nodes below `node`.
fn texts(source: &SimpleTree, node: NodeKey, out: &mut Vec<NodeKey>) {
    for &child in source.child_keys(node) {
        if source.style(child).is_some() {
            texts(source, child, out);
        } else {
            out.push(child);
        }
    }
}

/// One change: the parent whose children changed, with the inserted and removed nodes,
/// and the restyled nodes.
#[derive(Default)]
struct Change {
    parent: Option<NodeKey>,
    inserted: Vec<NodeKey>,
    removed: Vec<NodeKey>,
    restyled: Vec<NodeKey>,
    text: Option<(NodeKey, String)>,
}

/// One random change to the content of multi-column container `multicol` (or to
/// `spacer`, the content above it); the width may change instead. Children of every kind
/// come and go (blocks, floats, absolutely positioned boxes, inline boxes, text and white
/// space), so the container may end up with inline-level or out-of-flow children only.
fn mutate(
    source: &mut SimpleTree,
    rng: &mut Rng,
    (spacer, multicol): (NodeKey, NodeKey),
    width: &mut f32,
) -> Change {
    let children = elements(source, multicol);
    let multicol_style = source.style(multicol).cloned();
    match rng.below(9) {
        0 => {
            let wrapper = source.style(source.parent(spacer).unwrap()).cloned();
            let css = format!("display:block;height:{}px", rng.below(30));
            source.set_style(spacer, style_from_css(wrapper.as_ref(), &css));
            Change {
                restyled: vec![spacer],
                ..Change::default()
            }
        }
        1 | 2 => {
            let mut all = Vec::new();
            texts(source, multicol, &mut all);
            if all.is_empty() {
                return Change::default();
            }
            let text = all[rng.below(all.len())];
            // Now and then white space (or text where white space was).
            let replacement = if rng.chance(15) {
                " ".to_string()
            } else {
                words(rng, 16)
            };
            source.set_text(text, &replacement);
            Change {
                text: Some((text, replacement)),
                ..Change::default()
            }
        }
        3 | 4 if rng.chance(40) => {
            let position = rng.below(source.child_keys(multicol).len() + 1);
            let node = match rng.below(4) {
                0 => source.text(multicol, " "),
                1 => source.text(multicol, &format!(" {} ", words(rng, 5))),
                kind => {
                    let css = if kind == 2 {
                        "display:inline"
                    } else {
                        "display:block;position:absolute;top:3px;width:7px;height:7px"
                    };
                    let element =
                        source.element(None, style_from_css(multicol_style.as_ref(), css));
                    source.text(element, &words(rng, 3));
                    element
                }
            };
            source.insert(multicol, position, node);
            Change {
                parent: Some(multicol),
                inserted: vec![node],
                ..Change::default()
            }
        }
        3 | 4 => {
            let css = [
                "margin:6px 0",
                "height:17px",
                "break-before:column",
                "break-inside:avoid",
                "float:left;width:20px;height:15px",
                "column-span:all;margin:3px 0",
                "",
            ][rng.below(7)];
            let p = source.element(
                None,
                style_from_css(multicol_style.as_ref(), &format!("display:block;{css}")),
            );
            source.text(p, &words(rng, 12));
            let position = rng.below(source.child_keys(multicol).len() + 1);
            source.insert(multicol, position, p);
            Change {
                parent: Some(multicol),
                inserted: vec![p],
                ..Change::default()
            }
        }
        5 if !source.child_keys(multicol).is_empty() => {
            let all = source.child_keys(multicol);
            let target = all[rng.below(all.len())];
            source.detach(target);
            Change {
                parent: Some(multicol),
                removed: vec![target],
                ..Change::default()
            }
        }
        6 | 7 if !children.is_empty() => {
            let target = children[rng.below(children.len())];
            let css = [
                "display:block;margin:12px 0 2px",
                "display:block;height:23px",
                "display:block;padding:5px",
                "display:block;break-before:column",
                "display:block;break-after:column;margin-bottom:4px",
                "display:block;break-inside:avoid",
                "display:block;width:60%",
                "display:block;column-span:all",
            ][rng.below(8)];
            source.set_style(target, style_from_css(multicol_style.as_ref(), css));
            Change {
                restyled: vec![target],
                ..Change::default()
            }
        }
        _ => {
            *width = [240.0, 300.0, 187.0][rng.below(3)];
            Change::default()
        }
    }
}

struct Engine {
    layout: LayoutTree,
    tree: FragmentTree,
}

impl Engine {
    fn new(source: &SimpleTree, groups: FlowGroups, width: f32) -> Self {
        let mut layout = LayoutTree::with_config(source, config(groups));
        let tree = layout.layout(viewport(width), &MonospaceMeasurer::ahem());
        Self { layout, tree }
    }

    fn apply(&mut self, source: &SimpleTree, change: &Change, width: f32) {
        let mut rebuild = false;
        if let Some(parent) = change.parent {
            let spliced =
                self.layout
                    .splice_children(source, parent, &change.inserted, &change.removed);
            rebuild = !spliced && !self.layout.rebuild_subtrees(source, &[parent]);
        }
        for &node in &change.restyled {
            if let Some(style) = source.style(node) {
                rebuild |= self.layout.update_style(node, style) == StyleChange::Rebuild;
            }
        }
        if let Some((node, text)) = &change.text {
            self.layout.update_text(*node, text);
        }
        if rebuild || self.layout.needs_rebuild() {
            self.layout.rebuild(source);
        }
        self.layout.layout_into(
            viewport(width),
            &MonospaceMeasurer::ahem(),
            &ScrollState::default(),
            &mut self.tree,
        );
    }
}

/// Relayouts after random changes give what layouts from scratch give: `documents`
/// documents of `steps` changes each, from `seed`.
fn random_relayouts(seed: u64, documents: usize, steps: usize) -> usize {
    let mut rng = Rng(seed);
    let mut reused = 0;
    for document_index in 0..documents {
        let markup_text = document(&mut rng);
        let (mut source, nodes) = markup::parse(&markup_text);
        // The wrapper, the spacer and the multi-column container are the first elements.
        let (spacer, multicol) = (nodes[1], nodes[2]);
        let mut width = 300.0;
        let mut engine = Engine::new(&source, SMALL, width);
        for step in 0..steps {
            let change = mutate(&mut source, &mut rng, (spacer, multicol), &mut width);
            engine.layout.reset_stats();
            engine.apply(&source, &change, width);
            reused += engine.layout.stats().cache_hits;
            // Relayouts free what they replace: the heap stays small.
            let live = LIVE.load(Ordering::Relaxed);
            assert!(
                live < HEAP_LIMIT / 8,
                "seed {seed:#x}, document {document_index}, step {step}: {live} bytes live"
            );
            let got = dump(&engine.tree);
            let fresh = Engine::new(&source, SMALL, width);
            // Spliced and rebuilt box trees are the trees built from scratch.
            assert_eq!(
                engine.layout.box_tree().dump(),
                fresh.layout.box_tree().dump(),
                "seed {seed:#x}, document {document_index}, step {step}: box trees differ\n{markup_text}"
            );
            let want = dump(&fresh.tree);
            let first = got
                .iter()
                .zip(&want)
                .position(|(a, b)| !close(a, b))
                .unwrap_or(got.len().min(want.len()));
            assert!(
                same(&got, &want),
                "seed {seed:#x}, document {document_index}, step {step} at width {width}: \
                 first difference at {first}: {:?} vs {:?}\n{markup_text}",
                got.get(first),
                want.get(first)
            );
            // Groups never change where anything is.
            let plain = dump(&Engine::new(&source, FlowGroups::NEVER, width).tree);
            assert!(
                same(&plain, &want),
                "seed {seed:#x}, document {document_index}, step {step}: groups differ\n{markup_text}"
            );
        }
    }
    reused
}

#[test]
fn multicol_relayout_matches_a_fresh_layout_after_random_changes() {
    let reused = random_relayouts(0x3c01_5eed, documents(120), 10);
    assert!(reused > 1000, "records were replayed: {reused}");
}
