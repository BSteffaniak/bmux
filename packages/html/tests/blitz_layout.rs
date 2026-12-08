//! Blitz layout policy: cell snapping, table grids, and host colors.

#![cfg(feature = "blitz")]

use bmux_html::HtmlEngine;
use bmux_html::models::{
    ColorScheme, LayoutSnapshot, PagePolicy, Rgba, RuleAxis, TextRunKind, Viewport,
};

fn layout(source: &str, viewport: Viewport) -> std::sync::Arc<LayoutSnapshot> {
    HtmlEngine::blitz()
        .load(source, None, PagePolicy::default())
        .unwrap()
        .layout(viewport)
}

/// Each run's column relative to the box drawn around it.
fn inset_of(snapshot: &LayoutSnapshot, text: &str) -> (u32, u32) {
    let run = snapshot
        .runs
        .iter()
        .find(|run| run.text.contains(text))
        .unwrap();
    let item = snapshot
        .boxes
        .iter()
        .filter(|item| item.rect.contains(run.origin))
        .min_by_key(|item| item.rect.width)
        .unwrap();
    (
        run.origin.col - item.rect.col,
        run.origin.row - item.rect.row,
    )
}

#[test]
fn identical_boxes_snap_identically_wherever_they_sit() {
    for padding in ["4px", "3px", "12px", "0.4em", "1px 5px"] {
        let source = format!(
            "<div style=\"display:flex;gap:3px\">\
             <div style=\"border:1px solid;padding:{padding};flex:1\">alpha</div>\
             <div style=\"border:1px solid;padding:{padding};flex:1\">bravo</div>\
             <div style=\"border:1px solid;padding:{padding};width:77px\">charlie</div></div>\
             <div style=\"margin-left:13px;border:1px solid;padding:{padding};width:77px\">delta</div>"
        );
        for cols in [60u16, 41, 37] {
            let snapshot = layout(&source, Viewport::new(cols, 24));
            let insets: Vec<_> = ["alpha", "bravo", "charlie", "delta"]
                .into_iter()
                .map(|text| inset_of(&snapshot, text))
                .collect();
            assert!(
                insets.windows(2).all(|pair| pair[0] == pair[1]),
                "{padding} at {cols}: {insets:?}"
            );
            // Padding is symmetric: content is as far from the bottom border
            // as from the top one.
            let alpha = snapshot
                .runs
                .iter()
                .find(|run| run.text == "alpha")
                .unwrap();
            let frame = snapshot
                .boxes
                .iter()
                .find(|item| item.rect.contains(alpha.origin))
                .unwrap()
                .rect;
            assert_eq!(
                alpha.origin.row - frame.row,
                frame.bottom() - 1 - alpha.origin.row,
                "{padding} at {cols}"
            );
        }
    }
}

#[test]
fn bordered_tables_draw_a_joined_grid_with_their_frame() {
    for source in [
        "<table border=1><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>",
        "<style>table, td, th { border: 1px solid }</style><table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>",
    ] {
        let snapshot = layout(source, Viewport::new(40, 10));
        let horizontal = snapshot
            .rules
            .iter()
            .filter(|rule| rule.axis == RuleAxis::Horizontal)
            .map(|rule| rule.start.row)
            .collect::<std::collections::BTreeSet<_>>();
        // Top frame, the line between the rows, and the bottom frame.
        assert_eq!(horizontal.len(), 3, "{source}: {:?}", snapshot.rules);
        let rows: Vec<u32> = snapshot.runs.iter().map(|run| run.origin.row).collect();
        assert!(rows.iter().all(|row| !horizontal.contains(row)), "{source}");
    }
    let plain = layout(
        "<table><tr><td>A</td><td>B</td></tr></table>",
        Viewport::new(40, 10),
    );
    assert!(plain.rules.is_empty());
}

#[test]
fn unstyled_text_keeps_the_host_colors_and_author_colors_stay() {
    let source = "<p>plain <a href=\"#x\">link</a></p><p style=\"color:#ff0000\">red</p>\
        <div style=\"border:1px solid #888\">boxed</div>";
    let snapshot = layout(source, Viewport::new(40, 10));
    let color = |text: &str| {
        snapshot
            .runs
            .iter()
            .find(|run| run.text.contains(text))
            .unwrap()
            .style
            .color
    };
    assert_eq!(color("plain"), None);
    assert_eq!(color("boxed"), None);
    assert_eq!(color("red"), Some(Rgba::rgb(255, 0, 0)));
    let frame = &snapshot.boxes[0];
    assert_eq!(
        frame.style.borders.top.color,
        Some(Rgba::rgb(0x88, 0x88, 0x88))
    );
    assert!(
        snapshot
            .boxes
            .iter()
            .all(|item| item.style.background.is_none())
    );
    assert!(
        snapshot
            .runs
            .iter()
            .filter(|run| run.kind == TextRunKind::Content)
            .all(|run| run.background.is_none())
    );
}

#[test]
fn the_page_sees_the_host_color_scheme() {
    let source = "<style>p { color: #111111 } @media (prefers-color-scheme: dark) { p { color: #eeeeee } }</style><p>scheme</p>";
    let light = layout(source, Viewport::new(40, 10));
    let dark = layout(
        source,
        Viewport::new(40, 10).with_color_scheme(ColorScheme::Dark),
    );
    assert_eq!(light.runs[0].style.color, Some(Rgba::rgb(0x11, 0x11, 0x11)));
    assert_eq!(dark.runs[0].style.color, Some(Rgba::rgb(0xee, 0xee, 0xee)));
}

#[test]
fn unstyled_controls_keep_the_host_colors_and_page_backgrounds_stay() {
    let controls = "<input value=\"typed\"> <input type=\"range\"> <button>Go</button> \
        <textarea>notes</textarea> <select><option>one</option></select>";
    let snapshot = layout(controls, Viewport::new(80, 10));
    assert!(
        snapshot
            .boxes
            .iter()
            .all(|item| item.style.background.is_none()),
        "{:?}",
        snapshot.boxes
    );
    for text in ["typed", "Go", "notes"] {
        let run = snapshot
            .runs
            .iter()
            .find(|run| run.text.contains(text))
            .unwrap();
        assert_eq!(run.style.color, None, "{text}");
    }
    let painted = format!("<body style=\"background:#f7f2e5\">{controls}</body>");
    let snapshot = layout(&painted, Viewport::new(80, 10));
    assert_eq!(
        snapshot.boxes[0].style.background,
        Some(Rgba::rgb(0xf7, 0xf2, 0xe5))
    );
}

#[test]
fn auto_margins_center_a_bounded_column_at_every_width() {
    let source = "<style>*{box-sizing:border-box} main{max-width:58rem;margin:auto;padding:2em 5%}\
        h1{font:normal clamp(2.8rem,8vw,5.8rem)/1 Georgia}</style>\
        <main><h1 id=\"t\">Title</h1><p>Body text.</p></main>";
    for cols in [60u16, 120, 200, 277, 400] {
        let snapshot = layout(source, Viewport::new(cols, 24));
        let run = snapshot
            .runs
            .iter()
            .find(|run| run.text.contains("Title"))
            .unwrap();
        let left = run.origin.col;
        // The column is 58rem (116 cells) wide with 5% padding on each side.
        let main = (u32::from(cols)).min(116);
        let padding = (f64::from(cols) * 0.05).round() as u32;
        let right = u32::from(cols) - (left + main - 2 * padding);
        assert!(
            left.abs_diff(right) <= 1,
            "{cols} cols: content starts at {left}, leaves {right} on the right"
        );
    }
}
