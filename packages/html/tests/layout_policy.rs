//! Layout policy of the backends that cascade real CSS (Blitz and native): cell
//! snapping, table grids, and host colors.

#![cfg(any(feature = "blitz", feature = "native"))]

use bmux_html::HtmlEngine;
use bmux_html::models::{
    CellPixels, ColorScheme, LayoutSnapshot, LineStyle, PagePolicy, Rgba, RuleAxis, TextRunKind,
    Viewport,
};

macro_rules! layout_policy {
    ($name:ident, $engine:expr) => {
        mod $name {
            use super::*;

            fn engine() -> HtmlEngine {
                $engine
            }

fn layout(source: &str, viewport: Viewport) -> std::sync::Arc<LayoutSnapshot> {
    engine()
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

#[test]
fn summaries_show_their_text_behind_a_disclosure_marker() {
    let source = "<style>.grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(15em,1fr));gap:.6em;align-items:start}\
        details{padding:.8em;border:1px solid}summary{font-weight:bold}</style><div class=grid>\
        <details open><summary>Georgia</summary><p>Open body.</p><a href=a>A</a> · <a href=b>B</a></details>\
        <details><summary>Arkansas</summary><p>Closed body.</p><a href=c>C</a> · <a href=d>D</a></details></div>";
    let snapshot = layout(source, Viewport::new(80, 24));
    let run = |text: &str| snapshot.runs.iter().find(|run| run.text.contains(text));
    for (summary, marker) in [("Georgia", "▾"), ("Arkansas", "▸")] {
        let text = run(summary).unwrap_or_else(|| panic!("{summary}: {:?}", snapshot.runs));
        assert!(text.style.bold, "{summary}");
        let leading = snapshot
            .runs
            .iter()
            .filter(|run| run.origin.row == text.origin.row && run.origin.col < text.origin.col)
            .max_by_key(|run| run.origin.col)
            .unwrap();
        assert_eq!(leading.kind, TextRunKind::Marker, "{summary}");
        assert_eq!(leading.text.trim(), marker, "{summary}");
        assert!(leading.origin.col + leading.width() <= text.origin.col);
    }
    assert!(run("Open body").is_some());
    // A closed card shows nothing but its summary: no body, and no bare text
    // between its (hidden) links.
    assert!(run("Closed body").is_none());
    let closed = snapshot
        .boxes
        .iter()
        .find(|item| item.rect.contains(run("Arkansas").unwrap().origin))
        .unwrap();
    assert!(
        !snapshot
            .runs
            .iter()
            .any(|other| closed.rect.contains(other.origin) && other.text.contains('·')),
        "{:?}",
        snapshot.runs
    );
    // Border, padding, summary, padding, border.
    assert_eq!(closed.rect.height, 5, "{closed:?}");
}

#[test]
fn thick_borders_draw_heavy_lines_one_cell_wide() {
    let source = "<div id=card style=\"border:1px solid;border-top:.4em solid #ae74ad\">card</div>\
        <div style=\"border:thick solid\">thick</div>\
        <div style=\"border:3px solid\">medium</div>\
        <div style=\"border:6px double\">double</div>";
    let engine = engine();
    let document = engine.load(source, None, PagePolicy::default()).unwrap();
    for cell_px in [
        CellPixels::DEFAULT,
        CellPixels {
            width: 10,
            height: 20,
        },
    ] {
        // Laid out twice: the weights survive the normalized widths.
        for _ in 0..2 {
            let viewport = Viewport {
                cell_px,
                ..Viewport::new(40, 24)
            };
            let snapshot = document.layout(viewport);
            let border = |text: &str| {
                let run = snapshot
                    .runs
                    .iter()
                    .find(|run| run.text.contains(text))
                    .unwrap();
                let item = snapshot
                    .boxes
                    .iter()
                    .find(|item| item.rect.contains(run.origin))
                    .unwrap();
                // Every edge takes exactly one cell.
                assert_eq!(run.origin.row, item.rect.row + 1, "{text}");
                assert_eq!(run.origin.col, item.rect.col + 1, "{text}");
                item.style.borders
            };
            let card = border("card");
            assert_eq!(card.top.line, LineStyle::Heavy);
            assert_eq!(card.top.color, Some(Rgba::rgb(0xae, 0x74, 0xad)));
            assert_eq!(card.left.line, LineStyle::Solid);
            assert_eq!(card.bottom.line, LineStyle::Solid);
            let thick = border("thick");
            assert!(
                [thick.top, thick.right, thick.bottom, thick.left]
                    .iter()
                    .all(|edge| edge.line == LineStyle::Heavy)
            );
            assert_eq!(border("medium").top.line, LineStyle::Solid);
            assert_eq!(border("double").top.line, LineStyle::Double);
        }
    }
}

#[test]
fn checked_selectors_follow_clicks_on_labels() {
    let source = "<style>.panel{display:none}#t:checked ~ .panel{display:block}\
        .tabs input{display:none}.tabs input:checked+label{font-weight:bold}\
        .pane{display:none}#a:checked ~ .pa,#b:checked ~ .pb{display:block}</style>\
        <input type=checkbox id=t><label for=t>Show panel</label><div class=panel>Panel body</div>\
        <div class=tabs><input type=radio name=tab id=a checked><label for=a>Tab A</label>\
        <input type=radio name=tab id=b><label for=b>Tab B</label>\
        <div class=\"pane pa\">Pane A</div><div class=\"pane pb\">Pane B</div></div>";
    let document = engine()
        .load(source, None, PagePolicy::default())
        .unwrap();
    let viewport = Viewport::new(60, 20);
    let snapshot = document.layout(viewport);
    let find = |snapshot: &LayoutSnapshot, text: &str| {
        snapshot
            .runs
            .iter()
            .find(|run| run.text.contains(text))
            .cloned()
    };
    assert!(find(&snapshot, "Pane A").is_some());
    assert!(find(&snapshot, "Pane B").is_none());
    assert!(find(&snapshot, "Panel body").is_none());
    assert!(find(&snapshot, "Tab A").unwrap().style.bold);
    // Hidden radios paint nothing (no control glyphs over the labels).
    assert!(
        !snapshot
            .runs
            .iter()
            .any(|run| run.kind == TextRunKind::Control && run.text.contains('(')),
        "{:?}",
        snapshot.runs
    );
    let click = |text: &str| {
        let snapshot = document.layout(viewport);
        let point = find(&snapshot, text).unwrap().origin;
        document
            .dispatch(bmux_html::models::InputEvent::Click { point })
            .unwrap();
        document.layout(viewport)
    };
    let snapshot = click("Tab B");
    assert!(find(&snapshot, "Pane B").is_some(), "{:?}", snapshot.runs);
    assert!(find(&snapshot, "Pane A").is_none());
    assert!(find(&snapshot, "Tab B").unwrap().style.bold);
    let snapshot = click("Show panel");
    assert!(find(&snapshot, "Panel body").is_some());
}

/// The painted text of each row, as the snapshot's runs place it.
fn rows(snapshot: &LayoutSnapshot) -> Vec<String> {
    let mut grid: Vec<Vec<char>> = vec![Vec::new(); snapshot.rows as usize];
    for run in &snapshot.runs {
        let Some(row) = grid.get_mut(run.origin.row as usize) else {
            continue;
        };
        for cluster in &run.clusters {
            let col = run.origin.col + cluster.offset;
            // Painting leaves out what the run's clip cuts.
            if run.clip.is_some_and(|clip| {
                !clip.contains(bmux_html::models::CellPoint::new(col, run.origin.row))
            }) {
                continue;
            }
            let col = col as usize;
            if row.len() <= col {
                row.resize(col + 1, ' ');
            }
            row[col] = run.cluster_text(cluster).chars().next().unwrap_or(' ');
        }
    }
    grid.into_iter()
        .map(|row| row.into_iter().collect::<String>().trim_end().to_string())
        .collect()
}

#[test]
fn clipping_boxes_clip_their_own_text_and_end_it_in_an_ellipsis() {
    let source = "<div id=s style=\"height:3em;overflow:auto;border:1px solid\">one<br>two<br>three<br>four<br>five</div>\
        <p style=\"white-space:nowrap;overflow:hidden;text-overflow:ellipsis;width:10em\">a long line cut short at the <b>edge</b> here</p>\
        <p style=\"white-space:nowrap;overflow:hidden;width:10em\">clipped without any marker</p>";
    let snapshot = layout(source, Viewport::new(40, 24));
    let text = rows(&snapshot).join("\n");
    assert!(text.contains("three"), "{text}");
    assert!(!text.contains("four") && !text.contains("five"), "{text}");
    // 10em is twenty cells: nineteen of text, then the ellipsis.
    assert!(text.contains("a long line cut sho…\n"), "{text}");
    assert!(text.contains("clipped without any\n"), "{text}");
    assert!(
        !text.contains("marker") && !text.contains("…\nclipped"),
        "{text}"
    );
}

#[test]
fn ordered_lists_number_like_browsers() {
    let source = "<ol><li>first</li><li>second<ol type=a><li>alpha</li><li>beta</li></ol></li><li value=7>seven</li><li>eight</li></ol>\
        <ol start=4 reversed><li>four</li><li>three</li></ol>\
        <ol reversed><li>two</li><li>one</li></ol>\
        <ol style=\"list-style:upper-roman\"><li>a</li><li>b</li><li>c</li><li>d</li></ol>\
        <ol style=\"list-style:lower-greek\"><li>greek</li></ol>\
        <ol type=I start=9><li>nine</li><li>ten</li></ol>";
    let snapshot = layout(source, Viewport::new(40, 40));
    let marker = |text: &str| {
        let item = snapshot.runs.iter().find(|run| run.text == text).unwrap();
        snapshot
            .runs
            .iter()
            .find(|run| run.kind == TextRunKind::Marker && run.origin.row == item.origin.row)
            .map(|run| run.text.trim().to_string())
            .unwrap()
    };
    for (item, expected) in [
        ("first", "1."),
        ("second", "2."),
        ("alpha", "a."),
        ("beta", "b."),
        ("seven", "7."),
        ("eight", "8."),
        ("four", "4."),
        ("three", "3."),
        ("two", "2."),
        ("one", "1."),
        ("d", "IV."),
        ("greek", "α."),
        ("nine", "IX."),
        ("ten", "X."),
    ] {
        assert_eq!(marker(item), expected, "{item}");
    }
}

#[test]
fn rules_dividers_and_bars_are_single_lines() {
    let source = "<p>above</p><hr><p>between</p>\
        <hr style=\"border:none;height:1px;background:#888888\"><p>after divider</p>\
        <div style=\"height:6px;width:50%;background:#61afef\"></div><p>after bar</p>";
    let snapshot = layout(source, Viewport::new(40, 24));
    let row_of = |text: &str| {
        snapshot
            .runs
            .iter()
            .find(|run| run.text.contains(text))
            .unwrap()
            .origin
            .row
    };
    let lines: Vec<_> = snapshot
        .boxes
        .iter()
        .filter(|item| item.style.borders.any_visible())
        .collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    for item in &lines {
        // One edge only: a line, not a box.
        let borders = item.style.borders;
        assert!(borders.top.is_visible() || borders.left.is_visible());
        assert!(
            !borders.bottom.is_visible() && !borders.right.is_visible(),
            "{item:?}"
        );
        assert_eq!(item.style.background, None);
    }
    let (plain, divider, bar) = (lines[0], lines[1], lines[2]);
    assert!(row_of("above") < plain.rect.row && plain.rect.row < row_of("between"));
    assert!(row_of("between") < divider.rect.row && divider.rect.row < row_of("after divider"));
    assert_eq!(
        divider.style.borders.top.color,
        Some(Rgba::rgb(0x88, 0x88, 0x88))
    );
    assert_eq!(divider.style.borders.top.line, LineStyle::Solid);
    assert!(row_of("after divider") < bar.rect.row && bar.rect.row < row_of("after bar"));
    assert_eq!(bar.style.borders.top.line, LineStyle::Heavy);
    assert_eq!(bar.rect.width, 20);
}

#[test]
fn translucent_and_gradient_backgrounds_resolve_to_one_color() {
    let source = "<div style=\"background:#203040\"><div id=t style=\"background:rgba(255,0,0,.5)\">tint</div>\
        <p style=\"color:rgba(255,255,255,.5)\">muted</p></div>\
        <div style=\"background:linear-gradient(90deg,#000000,#ffffff)\">gradient</div>";
    let snapshot = layout(source, Viewport::new(40, 24));
    let background = |text: &str| {
        let run = snapshot
            .runs
            .iter()
            .find(|run| run.text.contains(text))
            .unwrap();
        snapshot
            .boxes
            .iter()
            .filter(|item| item.rect.contains(run.origin) && item.style.background.is_some())
            .min_by_key(|item| item.rect.width * item.rect.height)
            .and_then(|item| item.style.background)
            .unwrap()
    };
    // Half red over #203040.
    assert_eq!(background("tint"), Rgba::new(0x8f, 0x17, 0x1f, 255));
    assert_eq!(background("gradient"), Rgba::new(0x7f, 0x7f, 0x7f, 255));
    let muted = snapshot
        .runs
        .iter()
        .find(|run| run.text == "muted")
        .unwrap();
    assert_eq!(muted.style.color, Some(Rgba::new(0x8f, 0x97, 0x9f, 255)));
}

#[test]
fn a_fieldset_edge_runs_through_its_legend() {
    let source =
        "<fieldset><legend>Choose</legend><label><input type=radio checked> one</label></fieldset>";
    let snapshot = layout(source, Viewport::new(40, 24));
    let legend = snapshot
        .runs
        .iter()
        .find(|run| run.text == "Choose")
        .unwrap();
    let fieldset = snapshot
        .boxes
        .iter()
        .find(|item| item.style.borders.top.is_visible())
        .unwrap();
    assert_eq!(fieldset.rect.row, legend.origin.row);
    assert!(fieldset.rect.col < legend.origin.col);
    // Blank cells either side of the legend interrupt the edge.
    let blanks = snapshot
        .runs
        .iter()
        .find(|run| run.kind == TextRunKind::Control && run.text.trim().is_empty())
        .unwrap();
    assert_eq!(blanks.origin.row, legend.origin.row);
    assert!(blanks.origin.col < legend.origin.col);
    assert!(blanks.origin.col + blanks.width() > legend.origin.col + legend.width());
    assert!(blanks.origin.col + blanks.width() < fieldset.rect.right());
}

        }
    };
}

#[cfg(feature = "blitz")]
layout_policy!(blitz, HtmlEngine::blitz());

#[cfg(feature = "native")]
layout_policy!(native, HtmlEngine::native());
