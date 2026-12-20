//! Multi-column layout tests (CSS Multi-column Layout 1).

mod common;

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
        .iter()
        .flat_map(|f| f.fragment.column_rules.clone())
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
