//! Multi-column layout tests (CSS Multi-column Layout 1).

mod common;

use bmux_layout::geom::{AvailableSpace, Size};
use bmux_layout::text::MonospaceMeasurer;
use bmux_layout::{LayoutTree, markup};
use common::{assert_xywh, layout};

#[test]
fn column_count_balances_blocks() {
    let doc = layout(
        r#"<div style="column-count:2;column-gap:10px;width:210px"><div style="height:20px"></div><div style="height:20px"></div><div style="height:20px"></div><div style="height:20px"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(0), (0.0, 0.0, 210.0, 40.0));
    assert_xywh(doc.xywh(1), (0.0, 0.0, 100.0, 20.0));
    assert_xywh(doc.xywh(2), (0.0, 20.0, 100.0, 20.0));
    assert_xywh(doc.xywh(3), (110.0, 0.0, 100.0, 20.0));
    assert_xywh(doc.xywh(4), (110.0, 20.0, 100.0, 20.0));
}

#[test]
fn column_width_picks_the_count() {
    let doc = layout(
        r#"<div style="column-width:90px;column-gap:10px;width:300px"><div style="height:10px"></div><div style="height:10px"></div><div style="height:10px"></div></div>"#,
        400.0,
    );
    // floor(310 / 100) = 3 columns of 93.33px.
    let (x, _, w, _) = doc.xywh(3);
    assert!(
        (w - 93.333).abs() < 0.01 && (x - 206.666).abs() < 0.01,
        "{x} {w}"
    );
}

#[test]
fn column_span_all_splits_the_columns() {
    let doc = layout(
        r#"<div style="column-count:2;column-gap:0;width:200px"><div style="height:20px"></div><div style="height:20px"></div><div style="column-span:all;height:10px"></div><div style="height:10px"></div><div style="height:10px"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(2), (100.0, 0.0, 100.0, 20.0));
    assert_xywh(doc.xywh(3), (0.0, 20.0, 200.0, 10.0));
    assert_xywh(doc.xywh(4), (0.0, 30.0, 100.0, 10.0));
    assert_xywh(doc.xywh(5), (100.0, 30.0, 100.0, 10.0));
    assert_xywh(doc.xywh(0), (0.0, 0.0, 200.0, 40.0));
}

/// An absolutely positioned box right before a spanner (a child of the container or
/// deeper) has its static position in the set before the spanner, after that set's
/// content.
#[test]
fn a_static_position_before_a_spanner_stays_in_the_set_before() {
    for (spanner, abs) in [
        (
            r#"<div style="position:absolute;width:5px;height:5px"></div><div style="column-span:all;height:10px"></div>"#,
            3,
        ),
        (
            r#"<div><div style="position:absolute;width:5px;height:5px"></div><div style="column-span:all;height:10px"></div></div>"#,
            4,
        ),
    ] {
        let doc = layout(
            &format!(
                r#"<div style="column-count:2;column-gap:0;width:200px;position:relative"><div style="height:20px"></div><div style="height:20px"></div>{spanner}<div style="height:10px"></div></div>"#
            ),
            400.0,
        );
        assert_xywh(doc.xywh(abs), (100.0, 20.0, 5.0, 5.0));
    }
}

/// A container's first baseline comes from what comes first: a spanner before any line.
#[test]
fn a_spanner_before_the_lines_gives_the_first_baseline() {
    let doc = layout(
        r#"<div style="display:flex;align-items:baseline;font-size:10px;line-height:10px"><div style="column-count:2;column-gap:0;width:200px"><div><div style="column-span:all;padding-top:7px">a</div></div><div>b</div></div><div>c</div></div>"#,
        400.0,
    );
    // The spanner's line sits 7px down: the item beside aligns to it.
    assert_eq!(doc.xywh(5).1, 7.0);
}

#[test]
fn column_fill_auto_fills_sequentially() {
    let doc = layout(
        r#"<div style="column-count:2;column-gap:0;column-fill:auto;width:200px;height:40px"><div style="height:20px"></div><div style="height:20px"></div><div style="height:20px"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(2), (0.0, 20.0, 100.0, 20.0));
    assert_xywh(doc.xywh(3), (100.0, 0.0, 100.0, 20.0));
}

#[test]
fn column_rules_sit_in_the_gaps() {
    let doc = layout(
        r#"<div style="column-count:2;column-gap:10px;column-rule:2px solid;width:210px"><div style="height:20px"></div><div style="height:20px"></div></div>"#,
        400.0,
    );
    let rules: Vec<_> = doc
        .tree
        .fragments()
        .flat_map(|(_, f)| f.fragment.column_rules.clone())
        .collect();
    assert_eq!(rules.len(), 1);
    assert!(
        (rules[0].x - 104.0).abs() < 0.01 && (rules[0].height - 20.0).abs() < 0.01,
        "{rules:?}"
    );
}

#[test]
fn inline_content_flows_into_columns() {
    // Ahem 10px text, one word per line at 30px columns.
    let doc = layout(
        r#"<div style="column-count:2;column-gap:10px;width:70px;font-size:10px;line-height:10px">aa bb cc dd</div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(0), (0.0, 0.0, 70.0, 20.0));
}

#[test]
fn a_block_taller_than_a_column_breaks_between_its_lines() {
    // Four 10px lines in one block, balanced over two 30px columns: the block is sliced,
    // two lines in each column.
    let doc = layout(
        r#"<div style="column-count:2;column-gap:10px;width:70px;font-size:10px;line-height:10px"><div>aa bb cc dd</div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(0), (0.0, 0.0, 70.0, 20.0));
    let rects: Vec<_> = doc
        .rects(1)
        .iter()
        .map(|r| (r.x, r.y, r.width, r.height))
        .collect();
    assert_eq!(rects.len(), 2, "{rects:?}");
    assert_xywh(rects[0], (0.0, 0.0, 30.0, 20.0));
    assert_xywh(rects[1], (40.0, 0.0, 30.0, 20.0));
}

#[test]
fn a_sliced_box_keeps_its_decorations_on_the_uncut_edges() {
    // A 5px top padding stays on the first piece; the second piece starts at its column's
    // top with no padding.
    let doc = layout(
        r#"<div style="column-count:2;column-gap:10px;width:70px;font-size:10px;line-height:10px"><div style="padding-top:5px">aa bb cc dd</div></div>"#,
        400.0,
    );
    let rects: Vec<_> = doc
        .rects(1)
        .iter()
        .map(|r| (r.x, r.y, r.width, r.height))
        .collect();
    assert_eq!(rects.len(), 2, "{rects:?}");
    assert_xywh(rects[0], (0.0, 0.0, 30.0, 25.0));
    assert_xywh(rects[1], (40.0, 0.0, 30.0, 20.0));
}

/// An absolutely positioned box's static position is in the column holding it.
#[test]
fn a_static_position_lands_in_its_column() {
    let doc = layout(
        r#"<div style="columns:2;column-fill:auto;height:100px;width:100px;column-gap:0"><div style="height:150px"></div><div style="position:absolute;width:10px;height:10px"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(2), (50.0, 50.0, 10.0, 10.0));
}

/// A spanner deeper in the container's formatting context spans too (§6).
#[test]
fn a_nested_spanner_spans() {
    let doc = layout(
        r#"<div style="columns:2;column-gap:0;width:100px"><div><div style="height:20px"></div><div style="column-span:all;height:10px"></div></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(3), (0.0, 10.0, 100.0, 10.0));
}

/// A nested spanner splits the boxes around it: the content before it balances above it,
/// the rest below (§6).
#[test]
fn a_nested_spanner_splits_its_ancestors() {
    let doc = layout(
        r#"<div style="columns:2;column-gap:0;width:100px"><div><div style="height:40px"></div><div style="column-span:all;height:10px"></div><div style="height:20px"></div></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(3), (0.0, 20.0, 100.0, 10.0));
    let before: Vec<_> = doc
        .rects(2)
        .iter()
        .map(|r| (r.x, r.y, r.width, r.height))
        .collect();
    assert_eq!(before.len(), 2, "{before:?}");
    assert_xywh(before[0], (0.0, 0.0, 50.0, 20.0));
    assert_xywh(before[1], (50.0, 0.0, 50.0, 20.0));
    let after: Vec<_> = doc
        .rects(4)
        .iter()
        .map(|r| (r.x, r.y, r.width, r.height))
        .collect();
    assert_eq!(after.len(), 2, "{after:?}");
    assert_xywh(after[0], (0.0, 30.0, 50.0, 10.0));
    assert_xywh(after[1], (50.0, 30.0, 50.0, 10.0));
    assert_xywh(doc.xywh(0), (0.0, 0.0, 100.0, 40.0));
}

/// A spanner inside a positioned box of the container's formatting context spans too.
#[test]
fn a_spanner_in_a_positioned_box_spans() {
    let doc = layout(
        r#"<div style="columns:2;column-gap:0;width:100px"><div style="position:relative"><div style="height:20px"></div><div style="column-span:all;height:10px"></div></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(3), (0.0, 10.0, 100.0, 10.0));
}

/// A spanner inside another formatting context (a flow root) stays in its column (§6.1).
#[test]
fn a_spanner_in_a_flow_root_stays_in_its_column() {
    let doc = layout(
        r#"<div style="columns:2;column-gap:0;width:100px"><div style="display:flow-root"><div style="height:20px"></div><div style="column-span:all;height:10px"></div></div></div>"#,
        400.0,
    );
    assert_eq!(doc.xywh(3).2, 50.0);
}

/// Balanced columns move a static position into the column holding it.
#[test]
fn a_static_position_follows_balanced_columns() {
    let doc = layout(
        r#"<div style="columns:2;column-gap:0;width:100px"><div style="height:40px"></div><div style="position:absolute;width:10px;height:10px"></div><div style="height:40px"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(2), (50.0, 0.0, 10.0, 10.0));
}

/// Balanced columns are no taller than the container's `max-height`; the rest overflows into
/// more columns (§7).
#[test]
fn balanced_columns_respect_max_height() {
    let doc = layout(
        r#"<div style="columns:2;column-gap:0;width:100px;max-height:50px"><div style="height:50px"></div><div style="height:50px"></div><div style="height:50px"></div><div style="height:50px"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(3), (100.0, 0.0, 50.0, 50.0));
}

/// A multi-column container in another one's columns fills rows of its own columns to each
/// outer column's end (CSS Multi-column 1 §8, nested fragmentation).
#[test]
fn a_multicol_in_columns_fills_each_outer_column() {
    let mut markup = String::from(
        r#"<div style="columns:2;column-gap:0;column-fill:auto;width:100px;height:100px"><div style="columns:2;column-gap:0">"#,
    );
    for _ in 0..12 {
        markup.push_str(r#"<div style="height:30px"></div>"#);
    }
    markup.push_str("</div></div>");
    let doc = layout(&markup, 400.0);
    // Blocks 1-3 and 4-6 in the first outer column's two inner columns, 7-9 and 10-12 in the
    // second's.
    assert_xywh(doc.xywh(2), (0.0, 0.0, 25.0, 30.0));
    assert_xywh(doc.xywh(5), (25.0, 0.0, 25.0, 30.0));
    assert_xywh(doc.xywh(8), (50.0, 0.0, 25.0, 30.0));
    assert_xywh(doc.xywh(11), (75.0, 0.0, 25.0, 30.0));
}

/// A multi-column container with a spanner in another one's columns fills each outer column
/// with rows of its column sets, the spanner between them (§8).
#[test]
fn column_sets_in_outer_columns_fill_each_outer_column() {
    let mut markup = String::from(
        r#"<div style="columns:2;column-gap:0;column-fill:auto;width:100px;height:100px"><div style="columns:2;column-gap:0">"#,
    );
    for _ in 0..6 {
        markup.push_str(r#"<div style="height:20px"></div>"#);
    }
    markup.push_str(r#"<div style="column-span:all;height:10px"></div>"#);
    for _ in 0..6 {
        markup.push_str(r#"<div style="height:20px"></div>"#);
    }
    markup.push_str("</div></div>");
    let doc = layout(&markup, 400.0);
    // The first set balances in the first outer column, the spanner spans the inner
    // container below it, and the second set fills the rest of that column with a row before
    // going on in the second.
    assert_xywh(doc.xywh(8), (0.0, 60.0, 50.0, 10.0));
    assert_xywh(doc.xywh(9), (0.0, 70.0, 25.0, 20.0));
    assert_xywh(doc.xywh(10), (25.0, 70.0, 25.0, 20.0));
    assert_xywh(doc.xywh(11), (50.0, 0.0, 25.0, 20.0));
}

/// Planning the columns of nested multi-column containers asks each one the same things
/// again and again; without the answers kept, every level made it several times the work
/// (seconds for five levels).
#[test]
fn nested_columns_are_planned_once_for_each_room() {
    let words = "word ".repeat(120);
    let plans = |depth: usize| {
        let mut markup = String::from(r#"<div style="font-size:10px;line-height:10px">"#);
        for _ in 0..depth {
            markup += &format!(r#"<div style="columns:2;column-gap:4px"><p>{words}</p>"#);
        }
        markup += &format!(r#"<p>{words}</p><img width="10" height="300"><p>{words}</p>"#);
        markup += &"</div>".repeat(depth + 1);
        let (source, _) = markup::parse(&markup);
        let mut layout = LayoutTree::new(&source);
        layout.layout(
            Size::new(
                AvailableSpace::Definite(800.0),
                AvailableSpace::Definite(600.0),
            ),
            &MonospaceMeasurer::ahem(),
        );
        layout.stats().columns.total.plans
    };
    let plans = [2, 3, 4].map(plans);
    assert!(plans[0] > 0 && plans[2] < 6000, "{plans:?}");
}

/// Multi-column containers nested `depth` deep, words and a tall image in the innermost,
/// with a forced column break and a spanner in it when `extras`. Words are numbered from
/// `first`.
fn nested_columns(depth: usize, first: usize, extras: bool) -> (String, Vec<String>) {
    let mut words = Vec::new();
    let mut paragraph = |attributes: &str| {
        let from = first + words.len();
        let new: Vec<String> = (from..from + 40).map(|w| format!("w{w}")).collect();
        let markup = format!("<p{attributes}>{}</p>", new.join(" "));
        words.extend(new);
        markup
    };
    let mut markup = String::new();
    for _ in 0..depth {
        markup += r#"<div style="columns:2;column-gap:4px">"#;
        markup += &paragraph("");
    }
    markup += &paragraph("");
    markup += r#"<img width="10" height="300">"#;
    if extras {
        markup += &paragraph(r#" style="break-before:column""#);
        markup += &paragraph(r#" style="column-span:all""#);
    }
    markup += &paragraph("");
    markup += &"</div>".repeat(depth);
    (markup, words)
}

const LINES: &str = r#"<div style="font-size:10px;line-height:10px">"#;

fn viewport(width: f32) -> Size<AvailableSpace> {
    Size::new(
        AvailableSpace::Definite(width),
        AvailableSpace::Definite(600.0),
    )
}

/// The words of the texts in `f` and the boxes in it.
fn words_in(f: &bmux_layout::fragment::Fragment, out: &mut Vec<String>) {
    if let bmux_layout::fragment::FragmentKind::Text(text) = &f.kind {
        out.extend(text.as_str().split_whitespace().map(str::to_string));
    }
    for child in &f.children {
        words_in(&child.fragment, out);
    }
}

/// Two and three levels of columns stay far inside the budget for planning them, on pages
/// too.
#[test]
fn ordinary_nesting_stays_inside_the_planning_budget() {
    for depth in [2, 3] {
        for extras in [false, true] {
            let (columns, _) = nested_columns(depth, 0, extras);
            let (source, _) = markup::parse(&format!("{LINES}{columns}</div>"));
            let mut layout = LayoutTree::new(&source);
            layout.layout(viewport(800.0), &MonospaceMeasurer::ahem());
            layout.paginate(Size::new(500.0, 400.0), &MonospaceMeasurer::ahem());
            let work = layout.stats().columns;
            assert!(work.total.plans > 0, "{work:?}");
            assert_eq!(work.total.fallbacks, 0, "{depth} levels: {work:?}");
            assert!(work.most_steps < 1_000_000, "{depth} levels: {work:?}");
        }
    }
}

/// However deep columns nest, planning them takes a bounded number of steps, and every word
/// still shows once, on screen and on pages.
#[test]
fn deep_nesting_is_planned_within_a_budget_and_loses_nothing() {
    for (depth, extras) in [(8, false), (12, true), (40, true)] {
        let (columns, mut expected) = nested_columns(depth, 0, extras);
        expected.sort();
        let (source, _) = markup::parse(&format!("{LINES}{columns}</div>"));
        let mut layout = LayoutTree::new(&source);
        let measurer = MonospaceMeasurer::ahem();
        let tree = layout.layout(viewport(8000.0), &measurer);
        let screen = layout.stats().columns;
        layout.reset_stats();
        let pages = layout.paginate(Size::new(8000.0, 400.0), &measurer);
        let print = layout.stats().columns;
        for (what, work) in [("screen", screen), ("print", print)] {
            assert!(work.total.fallbacks > 0, "{depth} levels, {what}: {work:?}");
            assert!(
                work.total.steps < 60_000_000,
                "{depth} levels, {what}: {work:?}"
            );
        }
        let mut found = Vec::new();
        for (_, f) in tree.fragments() {
            if let bmux_layout::fragment::FragmentKind::Text(text) = &f.fragment.kind {
                found.extend(text.as_str().split_whitespace().map(str::to_string));
            }
        }
        found.sort();
        assert_eq!(found, expected, "{depth} levels on screen");
        let mut found = Vec::new();
        for page in &pages {
            words_in(page, &mut found);
        }
        found.sort();
        assert_eq!(found, expected, "{depth} levels on pages");
    }
}

/// Many containers that each nest others take the page's budget together, not each their
/// own.
#[test]
fn many_deeply_nested_containers_share_one_planning_budget() {
    let page = |count: usize| {
        let mut markup = String::from(LINES);
        for n in 0..count {
            markup += &nested_columns(8, n * 1000, false).0;
        }
        markup += "</div>";
        let (source, _) = markup::parse(&markup);
        let mut layout = LayoutTree::new(&source);
        layout.layout(viewport(8000.0), &MonospaceMeasurer::ahem());
        layout.stats().columns.total.steps
    };
    let (one, eight) = (page(1), page(8));
    assert!(eight < one * 4, "{one} steps for one, {eight} for eight");
}

/// Columns laid out with the planning budget are the same whether or not other parts of the
/// page were laid out before, and when the number of containers sharing it changes.
#[test]
fn the_planning_budget_does_not_depend_on_earlier_layouts() {
    let measurer = MonospaceMeasurer::ahem();
    let flow_root = |inside: &str| format!(r#"<div style="display:flow-root">{inside}</div>"#);
    let deep = |first: usize| flow_root(&nested_columns(8, first, false).0);
    let (mut source, nodes) = markup::parse(&format!(
        "{LINES}{}{}<p>last</p></div>",
        deep(0),
        deep(1000)
    ));
    let rects = |layout: &mut LayoutTree, width: f32| {
        let tree = layout.layout(viewport(width), &measurer);
        nodes
            .iter()
            .map(|&node| format!("{:?}", tree.bounding_client_rect(node)))
            .collect::<Vec<_>>()
    };
    let mut layout = LayoutTree::new(&source);
    let first = rects(&mut layout, 8000.0);
    assert!(layout.stats().columns.total.fallbacks > 0);
    // Another width and back.
    rects(&mut layout, 6000.0);
    assert_eq!(rects(&mut layout, 8000.0), first);
    // The second container's columns go: the first gets a larger share, and is laid out as in
    // a page that never had them.
    let containers: Vec<_> = nodes
        .iter()
        .copied()
        .filter(|&node| {
            source
                .style(node)
                .is_some_and(|style| style.reset.column_count.is_some())
        })
        .collect();
    assert_eq!(containers.len(), 16);
    for &node in &containers[8..] {
        let style = bmux_layout::simple::style_from_css(
            None,
            "display:block;font-size:10px;line-height:10px",
        );
        source.set_style(node, style.clone());
        if layout.update_style(node, &style) == bmux_layout::StyleChange::Rebuild
            && !layout.rebuild_subtrees(&source, &[node])
        {
            layout.rebuild(&source);
        }
    }
    let after = rects(&mut layout, 8000.0);
    assert_eq!(after, rects(&mut LayoutTree::new(&source), 8000.0));
}

/// What starts above the first column's top (a negative margin, a relative position) shows
/// there, like in a box without columns.
#[test]
fn content_above_the_first_column_shows() {
    fn first(f: &bmux_layout::fragment::Fragment, y: f32, out: &mut Vec<(String, f32)>) {
        if let bmux_layout::fragment::FragmentKind::Text(text) = &f.kind {
            out.push((text.as_str().trim().to_string(), y));
        }
        for child in &f.children {
            first(&child.fragment, y + child.offset.y, out);
        }
    }
    for above in ["margin-top:-8px", "position:relative;top:-8px"] {
        let doc = layout(
            &format!(
                r#"<div style="font-size:10px;line-height:10px;padding-top:20px"><div style="columns:2;column-gap:0;width:60px;border-top:1px solid"><div style="{above}">aa bb cc dd ee ff</div></div></div>"#
            ),
            300.0,
        );
        let mut found = Vec::new();
        let root = doc.tree.get(0).expect("a document");
        first(&root.fragment, 0.0, &mut found);
        assert!(
            found.contains(&("aa".to_string(), 13.0)),
            "{above}: {found:?}"
        );
    }
}
