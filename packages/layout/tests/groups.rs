//! Wide block containers lay their children out in groups (`FlowGroups`): grouping must
//! never change where anything is laid out or the order it paints in, from scratch or
//! after any change, and a change inside a wide container must lay out only its group.

use std::fmt::Write as _;

use bmux_layout::fragment::FragmentKind;
use bmux_layout::geom::{AvailableSpace, Size};
use bmux_layout::input::{LayoutSource, NodeKey};
use bmux_layout::markup;
use bmux_layout::simple::{SimpleTree, style_from_css};
use bmux_layout::text::MonospaceMeasurer;
use bmux_layout::tree::{FragmentTree, ScrollState};
use bmux_layout::{FlowGroups, LayoutConfig, LayoutTree, StyleChange};

fn viewport() -> Size<AvailableSpace> {
    Size::new(
        AvailableSpace::Definite(400.0),
        AvailableSpace::Definite(300.0),
    )
}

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

/// A wide container (and a wide container nested in it) with margins that collapse,
/// empty blocks, floats and clearance, positioned and sticky boxes, inline content,
/// percentages and a nested formatting context.
fn page(column: &str) -> String {
    let mut children = String::new();
    for index in 0..44 {
        let child = match index % 11 {
            10 => format!(r#"<div style="height:3%">percent {index}</div>"#),
            0 => format!(
                r#"<div style="margin:7px 0 13px">Block {index} with text that wraps over lines</div>"#
            ),
            1 => r#"<div style="margin-top:-4px"></div>"#.to_string(),
            2 => format!(r#"<div style="float:left;width:30px;height:12px">f{index}</div>"#),
            3 => format!(r#"<div style="clear:both;padding:3px">cleared {index}</div>"#),
            4 => format!(r#"<div style="position:relative;top:5px">rel {index}</div>"#),
            5 => format!(r#"<div style="position:sticky;top:0;height:10px">sticky {index}</div>"#),
            6 => {
                format!(r#"<div style="display:flow-root;width:50%;margin:5px">root {index}</div>"#)
            }
            7 => format!(
                r#"<div style="position:absolute;top:2px;left:4px;width:9px">abs {index}</div>"#
            ),
            8 => format!(
                r#"<div style="margin-bottom:9px"><div style="margin-bottom:11px">nested {index}</div></div>"#
            ),
            _ => format!(r#"<div style="height:{}px"></div>"#, index % 7),
        };
        children.push_str(&child);
    }
    let mut inner = String::new();
    for index in 0..12 {
        let _ = write!(inner, r#"<div style="margin:3px 0">inner {index}</div>"#);
    }
    format!(
        r#"<div style="position:relative;padding:4px"><div style="{column}">{children}<div>{inner}</div></div></div>"#
    )
}

/// Every fragment but groups, in paint order: kind, node and rectangle.
fn dump(tree: &FragmentTree) -> Vec<String> {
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
            Some(format!(
                "{kind} {:?} {:?} {:?} {:?} {:?}",
                flat.fragment.node, rect.x, rect.y, rect.width, rect.height
            ))
        })
        .collect()
}

fn groups(tree: &FragmentTree) -> usize {
    tree.fragments()
        .filter(|(_, flat)| matches!(flat.fragment.kind, FragmentKind::Group))
        .count()
}

/// A small deterministic generator (xorshift).
struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % (bound.max(1) as u64)).unwrap_or(0)
    }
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

/// One change: the parent whose children changed, with the inserted and removed nodes,
/// and the restyled nodes.
#[derive(Default)]
struct Change {
    parent: Option<NodeKey>,
    inserted: Vec<NodeKey>,
    removed: Vec<NodeKey>,
    restyled: Vec<NodeKey>,
}

/// One random change to `source`.
fn mutate(source: &mut SimpleTree, rng: &mut Rng, wide: &[NodeKey]) -> Change {
    let parent = wide[rng.below(wide.len())];
    let children = elements(source, parent);
    let target = children[rng.below(children.len())];
    let parent_style = source.style(parent).cloned();
    if rng.below(8) == 0 {
        // The wide container's own height (its children's percentage basis).
        let column = wide[0];
        let outer = source.style(column).cloned();
        let height = 200 + 100 * rng.below(6);
        let css = format!("display:block;width:300px;height:{height}px");
        let grand = source
            .parent(column)
            .and_then(|p| source.style(p).cloned())
            .or(outer);
        source.set_style(column, style_from_css(grand.as_ref(), &css));
        return Change {
            restyled: vec![column],
            ..Change::default()
        };
    }
    match rng.below(5) {
        0 | 1 => {
            let css = [
                "margin:6px 0",
                "height:17px",
                "float:right;width:20px;height:5px",
                "clear:left",
                "",
            ][rng.below(5)];
            let p = source.element(None, style_from_css(parent_style.as_ref(), css));
            source.text(p, "inserted text that is long enough to wrap");
            let position = rng.below(source.child_keys(parent).len() + 1);
            source.insert(parent, position, p);
            Change {
                parent: Some(parent),
                inserted: vec![p],
                ..Change::default()
            }
        }
        2 => {
            source.detach(target);
            Change {
                parent: Some(parent),
                removed: vec![target],
                ..Change::default()
            }
        }
        _ => {
            let css = [
                "margin:12px 0 2px",
                "height:23px",
                "padding:5px",
                "margin-top:-8px",
                "width:60%",
            ][rng.below(5)];
            source.set_style(target, style_from_css(parent_style.as_ref(), css));
            Change {
                restyled: vec![target],
                ..Change::default()
            }
        }
    }
}

struct Engine {
    layout: LayoutTree,
    tree: FragmentTree,
    spliced: usize,
}

impl Engine {
    fn new(source: &SimpleTree, groups: FlowGroups) -> Self {
        let mut layout = LayoutTree::with_config(source, config(groups));
        let tree = layout.layout(viewport(), &MonospaceMeasurer::ahem());
        Self {
            layout,
            tree,
            spliced: 0,
        }
    }

    fn apply(&mut self, source: &SimpleTree, change: &Change) {
        let mut rebuild = false;
        if let Some(parent) = change.parent {
            let spliced =
                self.layout
                    .splice_children(source, parent, &change.inserted, &change.removed);
            self.spliced += usize::from(spliced);
            rebuild = !spliced && !self.layout.rebuild_subtrees(source, &[parent]);
        }
        for &node in &change.restyled {
            if let Some(style) = source.style(node) {
                rebuild |= self.layout.update_style(node, style) == StyleChange::Rebuild;
            }
        }
        if rebuild {
            self.layout.rebuild(source);
        }
        self.layout.layout_into(
            viewport(),
            &MonospaceMeasurer::ahem(),
            &ScrollState::default(),
            &mut self.tree,
        );
    }
}

#[test]
fn grouping_keeps_every_position_and_the_paint_order() {
    let (source, _) = markup::parse(&page(COLUMN));
    let grouped = Engine::new(&source, SMALL);
    let plain = Engine::new(&source, FlowGroups::NEVER);
    assert!(groups(&grouped.tree) > 10, "groups formed");
    assert_eq!(groups(&plain.tree), 0);
    assert_eq!(dump(&grouped.tree), dump(&plain.tree));
}

/// The wide column: a fixed width, or shrink-to-fit (its intrinsic widths read its
/// children's, summarized per run).
const COLUMN: &str = "width:300px";
const SHRINKING: &str = "float:left;max-width:300px";

#[test]
fn grouped_relayout_matches_layouts_from_scratch_after_random_changes() {
    random_changes(COLUMN);
}

#[test]
fn grouped_intrinsic_sizes_match_layouts_from_scratch_after_random_changes() {
    random_changes(SHRINKING);
}

fn random_changes(column: &str) {
    for seed in [
        0x9e37_79b9_7f4a_7c15_u64,
        0x2545_f491_4f6c_dd1d,
        0x1234_5678_9abc_def1,
    ] {
        let (mut source, nodes) = markup::parse(&page(column));
        // The two wide containers: the 300px column and the block after its children.
        let column = nodes[1];
        let inner = *elements(&source, column).last().unwrap();
        let wide = [column, inner];
        let mut grouped = Engine::new(&source, SMALL);
        let mut plain = Engine::new(&source, FlowGroups::NEVER);
        let mut rng = Rng(seed);
        for step in 0..80 {
            let change = mutate(&mut source, &mut rng, &wide);
            grouped.apply(&source, &change);
            plain.apply(&source, &change);
            let fresh = Engine::new(&source, SMALL);
            assert_eq!(
                grouped.layout.box_tree().dump(),
                fresh.layout.box_tree().dump(),
                "seed {seed:#x} step {step}: spliced boxes"
            );
            let expected =
                dump(&LayoutTree::new(&source).layout(viewport(), &MonospaceMeasurer::ahem()));
            assert_eq!(
                dump(&grouped.tree),
                expected,
                "seed {seed:#x} step {step}: incremental grouped"
            );
            assert_eq!(
                dump(&fresh.tree),
                expected,
                "seed {seed:#x} step {step}: fresh grouped"
            );
            assert_eq!(
                dump(&plain.tree),
                expected,
                "seed {seed:#x} step {step}: incremental plain"
            );
        }
        assert!(grouped.spliced > 5, "spliced {}", grouped.spliced);
    }
}

#[test]
fn a_change_in_a_wide_container_lays_out_its_group_only() {
    let mut body = String::new();
    for index in 0..2000 {
        let _ = write!(body, r#"<div style="margin:4px 0">paragraph {index}</div>"#);
    }
    let (mut source, nodes) = markup::parse(&format!("<div>{body}</div>"));
    let mut engine = Engine::new(&source, FlowGroups::default());
    let column = nodes[0];
    let target = elements(&source, column)[1000];
    let style = source.style(column).cloned();
    source.set_style(
        target,
        style_from_css(style.as_ref(), "display:block;margin:9px 0"),
    );
    let _ = engine.tree.take_changes();
    engine.layout.reset_stats();
    engine.apply(
        &source,
        &Change {
            restyled: vec![target],
            ..Change::default()
        },
    );
    let stats = engine.layout.stats();
    // The changed child, its ancestors and the runs and children around it, a few dozen
    // replayed; the other groups replay whole.
    assert!(stats.layouts < 10, "{stats:?}");
    assert!(stats.cache_hits < 100, "{stats:?}");
    let changes = engine.tree.take_changes();
    assert!(changes.changed.len() < 20, "{}", changes.changed.len());
}

#[test]
fn inserting_an_orthogonal_flow_rebuilds_instead_of_splicing() {
    let mut body = String::new();
    for index in 0..300 {
        let _ = write!(body, r#"<div style="margin:4px 0">paragraph {index}</div>"#);
    }
    let (mut source, nodes) = markup::parse(&format!("<div>{body}</div>"));
    let mut engine = Engine::new(&source, FlowGroups::default());
    let column = nodes[0];
    let style = source.style(column).cloned();
    let vertical = source.element(
        None,
        style_from_css(
            style.as_ref(),
            "display:block;writing-mode:vertical-rl;height:40px",
        ),
    );
    source.text(vertical, "vertical text");
    source.insert(column, 150, vertical);
    let change = Change {
        parent: Some(column),
        inserted: vec![vertical],
        ..Change::default()
    };
    engine.apply(&source, &change);
    // Spliced in (split and mapped into its own frame) or rebuilt: either way the result
    // is the same as a build from scratch.
    assert!(engine.spliced <= 1);
    let fresh = LayoutTree::new(&source).layout(viewport(), &MonospaceMeasurer::ahem());
    assert_eq!(dump(&engine.tree), dump(&fresh));
}
