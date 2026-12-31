//! Hand-written flex and grid scenarios (complementing the Taffy fixtures).

mod common;

use std::fmt::Write as _;

use common::{assert_xywh, layout};

#[test]
fn flex_grow_shrink_and_gap() {
    let doc = layout(
        r#"<div style="display:flex;width:100px;column-gap:10px"><div style="flex:1;height:10px"></div><div style="flex:3;height:10px"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 22.5, 10.0));
    assert_xywh(doc.xywh(2), (32.5, 0.0, 67.5, 10.0));
}

#[test]
fn flex_wrap_and_align_content() {
    let doc = layout(
        r#"<div style="display:flex;flex-wrap:wrap;width:50px;height:100px;align-content:space-between"><div style="width:30px;height:10px"></div><div style="width:30px;height:10px"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(2), (0.0, 90.0, 30.0, 10.0));
}

#[test]
fn flex_baseline_alignment() {
    let doc = layout(
        r#"<div style="display:flex;align-items:baseline;font-size:10px;line-height:10px"><div style="padding-top:20px">a</div><div>b</div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(2), (10.0, 20.0, 10.0, 10.0));
}

#[test]
fn flex_column_reverse_and_auto_margins() {
    let doc = layout(
        r#"<div style="display:flex;flex-direction:column-reverse;height:100px;width:100px"><div style="height:10px;width:10px;margin-left:auto"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(1), (90.0, 90.0, 10.0, 10.0));
}

#[test]
fn grid_template_areas_and_fr() {
    let doc = layout(
        r#"<div style="display:grid;width:100px;grid-template-columns:20px 1fr;grid-template-rows:10px 30px;grid-template-areas:'h h' 's m'"><div style="grid-area:m"></div><div style="grid-area:h"></div><div style="grid-area:s"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(1), (20.0, 10.0, 80.0, 30.0));
    assert_xywh(doc.xywh(2), (0.0, 0.0, 100.0, 10.0));
    assert_xywh(doc.xywh(3), (0.0, 10.0, 20.0, 30.0));
}

#[test]
fn grid_auto_fill_and_dense_placement() {
    let doc = layout(
        r#"<div style="display:grid;width:100px;grid-template-columns:repeat(auto-fill, 30px);grid-auto-rows:10px;grid-auto-flow:row dense"><div style="grid-column:span 2"></div><div style="grid-column:span 2"></div><div></div></div>"#,
        300.0,
    );
    // Three 30px columns fit; the single item backfills the hole on the first row.
    assert_xywh(doc.xywh(3), (60.0, 0.0, 30.0, 10.0));
    assert_xywh(doc.xywh(2), (0.0, 10.0, 60.0, 10.0));
}

#[test]
fn grid_minmax_and_alignment() {
    let doc = layout(
        r#"<div style="display:grid;width:100px;grid-template-columns:minmax(10px, 40px) auto;justify-items:center;align-items:end;grid-template-rows:50px"><div style="width:10px;height:10px"></div><div style="width:10px;height:10px"></div></div>"#,
        300.0,
    );
    assert_xywh(doc.xywh(1), (15.0, 40.0, 10.0, 10.0));
    assert_xywh(doc.xywh(2), (65.0, 40.0, 10.0, 10.0));
}

#[test]
fn subgrid_items_size_parent_tracks() {
    // The subgrid's second item (80px) sizes the parent's max-content column, which the
    // parent's own item in the next row then fills.
    let doc = layout(
        r#"<div style="display:grid;width:300px;grid-template-columns:50px max-content"><div style="display:grid;grid-column:1 / 3;grid-template-columns:subgrid"><div style="height:10px"></div><div style="width:80px;height:10px"></div></div><div style="grid-column:2;height:10px"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 130.0, 10.0));
    assert_xywh(doc.xywh(2), (0.0, 0.0, 50.0, 10.0));
    assert_xywh(doc.xywh(3), (50.0, 0.0, 80.0, 10.0));
    assert_xywh(doc.xywh(4), (50.0, 10.0, 80.0, 10.0));
}

#[test]
fn subgrid_padding_adds_to_edge_tracks() {
    let doc = layout(
        r#"<div style="display:grid;width:300px;grid-template-columns:max-content max-content"><div style="display:grid;grid-column:span 2;grid-template-columns:subgrid;padding-left:10px"><div style="width:30px;height:10px"></div><div style="width:20px;height:10px"></div></div><div style="height:10px"></div></div>"#,
        400.0,
    );
    // Column 1 holds the subgrid padding plus its first item: 40px.
    assert_xywh(doc.xywh(4), (0.0, 10.0, 40.0, 10.0));
    assert_xywh(doc.xywh(2), (10.0, 0.0, 30.0, 10.0));
    assert_xywh(doc.xywh(3), (40.0, 0.0, 20.0, 10.0));
}

#[test]
fn subgrid_rows_follow_parent_rows() {
    let doc = layout(
        r#"<div style="display:grid;width:100px;grid-template-columns:50px 50px;grid-template-rows:max-content max-content"><div style="display:grid;grid-row:1 / 3;grid-template-rows:subgrid"><div style="height:30px"></div><div style="height:20px"></div></div><div style="grid-column:2;grid-row:2"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(4), (50.0, 30.0, 50.0, 20.0));
    assert_xywh(doc.xywh(3), (0.0, 30.0, 50.0, 20.0));
}

/// The flexible item a single-line container sizes without measuring its content (the only
/// one that grows, nothing else flexing) gets the size it would get with its content
/// measured: the same item with a maximum that never applies (which turns the shortcut
/// off) lays out the same, over containers of both directions, sizes from overflowing to
/// roomy, rigid and shrinking siblings, minimums and content from empty to tall.
#[test]
fn a_sole_flexible_item_sizes_as_if_measured() {
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = |bound: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        usize::try_from(seed % 1_000_003).unwrap() % bound
    };
    let (mut skipped, mut measured_layouts) = (0, 0);
    for case in 0..400 {
        let column = next(2) == 0;
        let (main, cross) = if column {
            ("height", "width")
        } else {
            ("width", "height")
        };
        let mut siblings = Vec::new();
        for _ in 0..next(4) {
            let size = match next(3) {
                0 => format!("{main}:{}px;", 5 + next(60)),
                1 => String::new(),
                _ => format!("min-{main}:{}px;", next(40)),
            };
            let shrink = ["", "flex-shrink:0;", "flex-shrink:2;"][next(3)];
            siblings.push(format!(
                r#"<div style="{size}{shrink}margin:{}px">{}</div>"#,
                next(4),
                "ab ".repeat(next(12))
            ));
        }
        let at = next(siblings.len() + 1);
        let min = match next(3) {
            0 => format!("min-{main}:0;"),
            1 => format!("min-{main}:{}px;", next(80)),
            _ => "overflow:auto;".to_string(),
        };
        let grow = ["flex-grow:1;", "flex:1;", "flex:2 3 auto;"][next(3)];
        let content = "word ".repeat(next(60));
        let (container, gap, padding) = (20 + next(200), next(3) * 2, next(6));
        let make = |extra: &str| {
            format!(
                r#"<div style="display:flex;flex-direction:{};{main}:{container}px;{cross}:150px;gap:{gap}px;font-size:10px;line-height:10px">{}<div style="{grow}{min}padding:{padding}px{extra}">{content}</div>{}</div>"#,
                if column { "column" } else { "row" },
                siblings[..at].concat(),
                siblings[at..].concat(),
            )
        };
        let shortcut = layout(&make(""), 400.0);
        let measured = layout(&make(&format!(";max-{main}:100000px")), 400.0);
        if shortcut.layout.stats().layouts < measured.layout.stats().layouts {
            skipped += 1;
        }
        measured_layouts += measured.layout.stats().layouts;
        for n in 0..shortcut.nodes.len() {
            let (a, b) = (shortcut.xywh(n), measured.xywh(n));
            let close = |x: f32, y: f32| (x - y).abs() < 0.01;
            assert!(
                close(a.0, b.0) && close(a.1, b.1) && close(a.2, b.2) && close(a.3, b.3),
                "case {case} element {n}: {a:?} with the shortcut, {b:?} measured\n{}",
                make("")
            );
        }
    }
    assert!(
        skipped > 100,
        "{skipped} of 400 skipped a measurement ({measured_layouts} layouts measured)"
    );
}

/// Boxes nested in flex and grid containers are laid out a few times per level, though each
/// level asks for sizes of the one below several times: a request for a width lays out no
/// contents, and has one answer whatever the height.
#[test]
fn layouts_of_nested_containers_grow_with_the_depth() {
    let layouts = |kinds: &[&str], depth: usize| {
        let mut html = String::new();
        for level in 0..depth {
            let style = kinds[level % kinds.len()];
            write!(html, r#"<div style="{style}"><p>some words</p>"#).unwrap();
        }
        html.push_str(&"</div>".repeat(depth));
        layout(&html, 300.0).layout.stats().layouts
    };
    for kinds in [
        &["display:flex"][..],
        &["display:flex;flex-direction:column"],
        &["display:grid"],
        &["display:flex", "display:flex;flex-direction:column"],
        &["display:flex", "display:block", "display:grid"],
        &["display:flex;align-items:center"],
        &["display:flex;flex-direction:column;align-items:center"],
    ] {
        let counts = [6, 12, 24].map(|depth| layouts(kinds, depth));
        assert!(counts[2] < counts[1] * 5 / 2, "{kinds:?}: {counts:?}");
        assert!(counts[2] < 24 * 15, "{kinds:?}: {counts:?}");
    }
}
