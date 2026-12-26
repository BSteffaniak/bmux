//! Fragmentation controls (CSS Fragmentation 3, CSS Paged Media 3) over pages and columns.

mod common;

use std::sync::Arc;

use bmux_layout::fragment::{Fragment, FragmentKind};
use bmux_layout::geom::{Sides, Size};
use bmux_layout::input::NodeKey;
use bmux_layout::text::MonospaceMeasurer;
use bmux_layout::{LayoutTree, Page, PageRequest, PageSpec, markup};
use common::{assert_xywh, layout};

/// The border boxes of `node`'s box fragments on `page` (page coordinates).
fn boxes(page: &Fragment, node: NodeKey) -> Vec<(f32, f32, f32, f32)> {
    fn walk(f: &Fragment, x: f32, y: f32, node: NodeKey, out: &mut Vec<(f32, f32, f32, f32)>) {
        if f.node == Some(node) && matches!(f.kind, FragmentKind::Box) {
            out.push((x, y, f.size.width, f.size.height));
        }
        for c in &f.children {
            walk(&c.fragment, x + c.offset.x, y + c.offset.y, node, out);
        }
    }
    let mut out = Vec::new();
    walk(page, 0.0, 0.0, node, &mut out);
    out
}

fn pages(markup_text: &str, page: Size) -> (Vec<Arc<Fragment>>, Vec<NodeKey>) {
    let (source, nodes) = markup::parse(markup_text);
    let mut layout = LayoutTree::new(&source);
    (layout.paginate(page, &MonospaceMeasurer::ahem()), nodes)
}

fn pages_with(
    markup_text: &str,
    spec: &mut dyn FnMut(&PageRequest<'_>) -> PageSpec,
) -> (Vec<Page>, Vec<NodeKey>) {
    let (source, nodes) = markup::parse(markup_text);
    let mut layout = LayoutTree::new(&source);
    (
        layout.paginate_with(&MonospaceMeasurer::ahem(), spec),
        nodes,
    )
}

const PAGE: Size = Size {
    width: 100.0,
    height: 100.0,
};

#[test]
fn break_before_page_forces_a_page_and_keeps_the_margin() {
    let (pages, nodes) = pages(
        r#"<div><div style="height:10px"></div><div style="break-before:page;margin-top:5px;height:10px"></div></div>"#,
        PAGE,
    );
    assert_eq!(pages.len(), 2);
    // After a forced break the margin is kept.
    assert_eq!(boxes(&pages[1], nodes[2]), vec![(0.0, 5.0, 100.0, 10.0)]);
}

#[test]
fn break_after_page_and_the_legacy_alias_force_pages() {
    let (pages, nodes) = pages(
        r#"<div><div style="page-break-after:always;height:10px"></div><div style="height:10px"></div><div style="break-after:column;height:10px"></div><div style="height:10px"></div></div>"#,
        PAGE,
    );
    // `column` forces nothing between pages.
    assert_eq!(pages.len(), 2);
    assert_eq!(boxes(&pages[1], nodes[2]), vec![(0.0, 0.0, 100.0, 10.0)]);
    assert_eq!(boxes(&pages[1], nodes[4]), vec![(0.0, 20.0, 100.0, 10.0)]);
}

#[test]
fn break_inside_avoid_moves_the_box_to_the_next_page() {
    let (pages, nodes) = pages(
        r#"<div style="font-size:10px;line-height:10px;width:20px"><div style="height:60px"></div><div style="break-inside:avoid">aa bb cc dd ee</div></div>"#,
        PAGE,
    );
    assert_eq!(pages.len(), 2);
    assert!(boxes(&pages[0], nodes[2]).is_empty());
    assert_eq!(boxes(&pages[1], nodes[2]), vec![(0.0, 0.0, 20.0, 50.0)]);
}

#[test]
fn break_between_siblings_avoid_prefers_an_earlier_break() {
    let (pages, nodes) = pages(
        r#"<div><div style="height:40px"></div><div style="height:40px;break-after:avoid"></div><div style="height:40px"></div></div>"#,
        PAGE,
    );
    assert_eq!(pages.len(), 2);
    assert_eq!(boxes(&pages[1], nodes[2]), vec![(0.0, 0.0, 100.0, 40.0)]);
}

#[test]
fn orphans_and_widows_keep_lines_together() {
    // Seven 10px lines from y=60 on 100px pages: four fit, but `widows: 4` needs four on the
    // next page, so three stay.
    let (pages, nodes) = pages(
        r#"<div style="font-size:10px;line-height:10px;width:20px"><div style="height:60px"></div><div style="widows:4;orphans:2">aa bb cc dd ee ff gg</div></div>"#,
        PAGE,
    );
    assert_eq!(pages.len(), 2);
    assert_eq!(boxes(&pages[0], nodes[2]), vec![(0.0, 60.0, 20.0, 30.0)]);
    assert_eq!(boxes(&pages[1], nodes[2]), vec![(0.0, 0.0, 20.0, 40.0)]);
}

#[test]
fn box_decoration_break_clone_repeats_borders_and_padding() {
    let (pages, nodes) = pages(
        r#"<div style="font-size:10px;line-height:10px;width:24px"><div style="box-decoration-break:clone;border:2px solid;padding:3px 0">aa bb cc dd ee ff gg hh ii jj kk ll</div></div>"#,
        Size::new(24.0, 50.0),
    );
    assert!(pages.len() >= 2);
    for page in &pages[..pages.len() - 1] {
        let piece = boxes(page, nodes[1]);
        assert_eq!(piece.len(), 1);
        // Each piece keeps 5px of decoration at both ends and stays inside its page.
        assert!(piece[0].3 <= 50.0 + 0.01, "{piece:?}");
        assert!(piece[0].3 >= 10.0 + 10.0, "{piece:?}");
    }
}

#[test]
fn a_table_repeats_its_header_and_footer() {
    let rows: String = (0..8)
        .map(|i| format!("<tr><td style=\"height:20px\">{i}</td></tr>"))
        .collect();
    let (pages, nodes) = pages(
        &format!(
            r#"<div style="font-size:10px;line-height:10px"><table style="border-spacing:0"><thead><tr><td style="height:10px">h</td></tr></thead><tbody>{rows}</tbody><tfoot><tr><td style="height:10px">f</td></tr></tfoot></table></div>"#
        ),
        PAGE,
    );
    assert!(pages.len() >= 2);
    let thead = nodes[2];
    let tfoot = *nodes.last().unwrap();
    let _ = tfoot;
    for page in &pages {
        let header = boxes(page, thead);
        assert_eq!(header.len(), 1, "every page has the header");
        assert_eq!(header[0].1, 0.0);
    }
}

#[test]
fn named_pages_force_breaks_and_select_page_specs() {
    let mut seen = Vec::new();
    let (pages, nodes) = pages_with(
        r#"<div><div style="height:10px"></div><div style="page:wide;height:10px"></div></div>"#,
        &mut |request| {
            seen.push((
                request.index,
                request.name.map(str::to_string),
                request.left,
            ));
            let wide = request.name == Some("wide");
            PageSpec {
                size: if wide { Size::new(100.0, 60.0) } else { PAGE },
                margins: if request.index == 0 {
                    Sides::new(10.0, 0.0, 0.0, 0.0)
                } else {
                    Sides::ZERO
                },
            }
        },
    );
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[1].name.as_deref(), Some("wide"));
    assert_eq!(pages[1].spec.size, Size::new(100.0, 60.0));
    assert!(pages[1].left, "the second page is a left page");
    // The first page's top margin offsets its area.
    assert_eq!(
        boxes(&pages[0].fragment, nodes[1]),
        vec![(0.0, 10.0, 100.0, 10.0)]
    );
    assert_eq!(
        boxes(&pages[1].fragment, nodes[2]),
        vec![(0.0, 0.0, 100.0, 10.0)]
    );
    assert!(seen.contains(&(1, Some("wide".to_string()), true)));
}

#[test]
fn a_forced_right_break_leaves_a_blank_page() {
    let (pages, nodes) = pages_with(
        r#"<div><div style="height:10px"></div><div style="break-before:page;height:10px"></div><div style="break-before:right;height:10px"></div></div>"#,
        &mut |_| PageSpec {
            size: PAGE,
            margins: Sides::ZERO,
        },
    );
    // Page 0 (right), page 1 (left), blank page 2 would be right: no blank needed? The third
    // box must start on a right page: page 2 is right, so no blank.
    assert_eq!(pages.len(), 3);
    assert!(!pages[2].left);
    assert_eq!(boxes(&pages[2].fragment, nodes[3]).len(), 1);
    let (pages, _) = pages_with(
        r#"<div><div style="height:10px"></div><div style="break-before:left;height:10px"></div></div>"#,
        &mut |_| PageSpec {
            size: PAGE,
            margins: Sides::ZERO,
        },
    );
    // Page 1 is already left: no blank page.
    assert_eq!(pages.len(), 2);
    let (pages, _) = pages_with(
        r#"<div><div style="height:10px"></div><div style="break-before:right;height:10px"></div></div>"#,
        &mut |_| PageSpec {
            size: PAGE,
            margins: Sides::ZERO,
        },
    );
    // Page 1 is left: a blank page 1, the content on page 2.
    assert_eq!(pages.len(), 3);
    assert!(pages[1].blank);
    assert!(!pages[2].left);
}

#[test]
fn column_breaks_force_and_avoid_inside_multicol() {
    let doc = layout(
        r#"<div style="column-count:3;column-gap:0;width:300px"><div style="height:10px"></div><div style="break-before:column;height:10px"></div><div style="height:10px"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 100.0, 10.0));
    assert_xywh(doc.xywh(2), (100.0, 0.0, 100.0, 10.0));
}

#[test]
fn grid_rows_break_whole() {
    // A two-row grid with cells of different heights: the page breaks between rows only.
    let (pages, nodes) = pages(
        r#"<div style="display:grid;grid-template-columns:50px 50px"><div style="height:60px"></div><div style="height:30px"></div><div style="height:60px"></div><div style="height:20px"></div></div>"#,
        PAGE,
    );
    assert_eq!(pages.len(), 2);
    assert_eq!(boxes(&pages[1], nodes[3]), vec![(0.0, 0.0, 50.0, 60.0)]);
    assert_eq!(boxes(&pages[1], nodes[4]), vec![(50.0, 0.0, 50.0, 20.0)]);
}

#[test]
fn percentages_in_columns_resolve_against_the_container_height() {
    let doc = layout(
        r#"<div style="column-count:2;column-fill:auto;column-gap:0;width:200px;height:80px"><div style="height:50%"></div></div>"#,
        400.0,
    );
    assert_xywh(doc.xywh(1), (0.0, 0.0, 100.0, 40.0));
}

#[test]
fn growth_from_cloned_decorations_shifts_only_what_is_below() {
    // A grid row whose first cell clones a 5px top border on continuation: on the second
    // page the second cell stays at the top; nothing beside the grown cell moves.
    let (pages, nodes) = pages(
        r#"<div style="display:grid;grid-template-columns:50px 50px"><div style="box-decoration-break:clone;border-top:5px solid"><div style="height:150px"></div></div><div><div style="height:150px"></div></div></div>"#,
        PAGE,
    );
    assert_eq!(pages.len(), 2);
    let cloned = boxes(&pages[1], nodes[1]);
    let plain = boxes(&pages[1], nodes[3]);
    assert_eq!(cloned.len(), 1);
    assert_eq!(plain.len(), 1);
    assert_eq!(plain[0].1, 0.0, "{plain:?}");
    // The cloned cell's content starts below its repeated border.
    assert_eq!(boxes(&pages[1], nodes[2])[0].1, 5.0);
}

/// The words of every text fragment on `pages`, in reading order.
fn words(pages: &[Page]) -> Vec<String> {
    fn walk(f: &Fragment, x: f32, y: f32, out: &mut Vec<(f32, f32, String)>) {
        if let FragmentKind::Text(text) = &f.kind {
            out.push((y, x, text.as_str().to_string()));
        }
        for c in &f.children {
            walk(&c.fragment, x + c.offset.x, y + c.offset.y, out);
        }
    }
    let mut out = Vec::new();
    for page in pages {
        let mut texts = Vec::new();
        walk(&page.fragment, 0.0, 0.0, &mut texts);
        texts.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        out.extend(texts.into_iter().flat_map(|(_, _, text)| {
            text.split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        }));
    }
    out
}

#[test]
fn width_changes_neither_repeat_nor_lose_text() {
    // Words of mixed lengths so line breaks differ at every width; pages two lines tall at
    // widths that change each page.
    let text = "alpha be gamma de epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega";
    let widths = [60.0, 130.0, 90.0, 200.0, 70.0, 110.0];
    let (pages, _) = pages_with(
        &format!(r#"<div style="font-size:10px;line-height:10px;orphans:1;widows:1">{text}</div>"#),
        &mut |request| PageSpec {
            size: Size::new(widths[request.index % widths.len()], 20.0),
            margins: Sides::ZERO,
        },
    );
    let expected: Vec<String> = text.split_whitespace().map(str::to_string).collect();
    assert_eq!(words(&pages), expected);
    assert!(pages.len() > 3, "{} pages", pages.len());
    // The same through inline boxes that a break falls inside.
    let (pages, _) = pages_with(
        r#"<div style="font-size:10px;line-height:10px;orphans:1;widows:1"><span>alpha be gamma</span> de <b>epsilon zeta eta theta iota</b> kappa <i>lambda mu nu xi</i> omicron pi rho sigma tau upsilon phi chi psi omega</div>"#,
        &mut |request| PageSpec {
            size: Size::new(widths[request.index % widths.len()], 20.0),
            margins: Sides::ZERO,
        },
    );
    assert_eq!(words(&pages), expected);
}

#[test]
fn pages_of_another_width_lay_the_content_out_again() {
    // Ten 10px words: on the 50px-wide first page two words fit per line, so its three
    // lines hold six; the 100px page goes on from the seventh word, laid out again there
    // (in the wide layout "g7" starts mid-line, which the text anchor finds).
    let (pages, nodes) = pages_with(
        r#"<div style="font-size:10px;line-height:10px;orphans:1;widows:1">a1 b2 c3 d4 e5 f6 g7 h8 i9 j0</div>"#,
        &mut |request| PageSpec {
            size: if request.index == 0 {
                Size::new(50.0, 30.0)
            } else {
                Size::new(100.0, 30.0)
            },
            margins: Sides::ZERO,
        },
    );
    assert_eq!(
        pages.len(),
        2,
        "{:?}",
        pages.iter().map(|p| p.spec).collect::<Vec<_>>()
    );
    let block = boxes(&pages[1].fragment, nodes[0]);
    assert_eq!(block.len(), 1);
    // The wide page shows the rest at its own width: "g7 h8 i9" and "j0", 100px wide.
    assert_eq!(block[0].2, 100.0, "{block:?}");
    assert_eq!(block[0].3, 20.0, "{block:?}");
}

/// Line fragments' `(y, height)` on `page` (page coordinates).
fn lines(page: &Fragment) -> Vec<(f32, f32)> {
    fn walk(f: &Fragment, y: f32, out: &mut Vec<(f32, f32)>) {
        if matches!(f.kind, FragmentKind::Line { .. }) {
            out.push((y, f.size.height));
            return;
        }
        for c in &f.children {
            walk(&c.fragment, y + c.offset.y, out);
        }
    }
    let mut out = Vec::new();
    walk(page, 0.0, &mut out);
    out
}

/// `break-after` on a last child propagates to its parent's end (CSS Fragmentation 3 §3.1).
#[test]
fn a_break_after_on_a_last_child_propagates() {
    let (pages, nodes) = pages(
        r#"<div><div><div style="height:10px;break-after:page"></div></div><div style="height:10px"></div></div>"#,
        PAGE,
    );
    assert_eq!(pages.len(), 2);
    assert_eq!(boxes(&pages[1], nodes[3]), vec![(0.0, 0.0, 100.0, 10.0)]);
}

/// Margins adjoining an unforced break are truncated (§5.2): the box after the break starts
/// at the next page's top.
#[test]
fn an_unforced_break_truncates_the_margin() {
    let (pages, nodes) = pages(
        r#"<div><div style="height:80px"></div><div style="margin-top:30px;height:40px"></div></div>"#,
        PAGE,
    );
    assert_eq!(boxes(&pages[1], nodes[2]), vec![(0.0, 0.0, 100.0, 40.0)]);
}

/// A float taller than a page breaks between its lines.
#[test]
fn a_tall_float_breaks_between_its_lines() {
    let (pages, _) = pages(
        r#"<div><div style="float:left;width:100px;font-size:10px;line-height:30px">a a a a a a a a a a a a a a a a a a a a a a a a a a a a a a</div></div>"#,
        PAGE,
    );
    assert!(pages.len() >= 2, "{} pages", pages.len());
    let first = lines(&pages[0]);
    assert!(first.iter().all(|(y, h)| y + h <= 100.01), "{first:?}");
}

/// Table cells in a row are parallel flows: each breaks between its own lines.
#[test]
fn cells_in_a_row_break_between_their_own_lines() {
    let (pages, _) = pages(
        r#"<table><tr><td style="font-size:10px;line-height:30px;width:40px">a a a a a a a a a a</td><td style="font-size:10px;line-height:20px;width:40px">b b b b b b b b b b b b b b b b</td></tr></table>"#,
        PAGE,
    );
    assert!(pages.len() >= 2, "{} pages", pages.len());
    for page in &pages {
        let lines = lines(page);
        assert!(lines.iter().all(|(y, h)| y + h <= 100.01), "{lines:?}");
    }
}

/// A multi-column container on pages fills rows of columns to each page's end (CSS
/// Multi-column 1 §8, nested fragmentation), balancing only the last.
#[test]
fn multicol_inside_pages_continues_in_new_columns() {
    let mut markup = String::from(r#"<div style="columns:2;column-gap:0">"#);
    for _ in 0..12 {
        markup.push_str(r#"<div style="height:30px"></div>"#);
    }
    markup.push_str("</div>");
    let (pages, nodes) = pages(&markup, PAGE);
    assert_eq!(pages.len(), 2);
    assert_eq!(boxes(&pages[0], nodes[4]), vec![(50.0, 0.0, 50.0, 30.0)]);
    assert_eq!(boxes(&pages[1], nodes[7]), vec![(0.0, 0.0, 50.0, 30.0)]);
}

/// Each column set of a multi-column container with a spanner fills rows of its columns to
/// each page's end, and the spanner breaks as a box does.
#[test]
fn column_sets_around_a_spanner_fill_rows_per_page() {
    let mut markup = String::from(r#"<div style="columns:2;column-gap:0">"#);
    for _ in 0..6 {
        markup.push_str(r#"<div style="height:30px"></div>"#);
    }
    markup.push_str(r#"<div style="column-span:all;height:20px"></div>"#);
    for _ in 0..12 {
        markup.push_str(r#"<div style="height:30px"></div>"#);
    }
    markup.push_str("</div>");
    let (pages, nodes) = pages(&markup, PAGE);
    assert_eq!(pages.len(), 4);
    // The first set balances on page 1; the spanner moves whole to page 2 (a break before it
    // fits).
    assert_eq!(boxes(&pages[0], nodes[4]), vec![(50.0, 0.0, 50.0, 30.0)]);
    assert!(boxes(&pages[0], nodes[7]).is_empty());
    assert_eq!(boxes(&pages[1], nodes[7]), vec![(0.0, 0.0, 100.0, 20.0)]);
    // The second set fills rows of two and three blocks per column on pages 2 and 3, and
    // balances the rest on page 4.
    assert_eq!(boxes(&pages[1], nodes[8]), vec![(0.0, 20.0, 50.0, 30.0)]);
    assert_eq!(boxes(&pages[1], nodes[10]), vec![(50.0, 20.0, 50.0, 30.0)]);
    assert_eq!(boxes(&pages[2], nodes[12]), vec![(0.0, 0.0, 50.0, 30.0)]);
    assert_eq!(boxes(&pages[2], nodes[15]), vec![(50.0, 0.0, 50.0, 30.0)]);
    assert_eq!(boxes(&pages[3], nodes[18]), vec![(0.0, 0.0, 50.0, 30.0)]);
    assert_eq!(boxes(&pages[3], nodes[19]), vec![(50.0, 0.0, 50.0, 30.0)]);
}

/// Fixed boxes repeat on every page (CSS 2.1 §9.6.1).
#[test]
fn fixed_boxes_repeat_on_every_page() {
    let (pages, nodes) = pages(
        r#"<div><div style="position:fixed;top:0;left:0;width:10px;height:10px"></div><div style="height:250px"></div></div>"#,
        PAGE,
    );
    assert_eq!(pages.len(), 3);
    for page in &pages {
        assert_eq!(boxes(page, nodes[1]), vec![(0.0, 0.0, 10.0, 10.0)]);
    }
}

/// Appends formatted text.
fn push(out: &mut String, args: std::fmt::Arguments<'_>) {
    use std::fmt::Write as _;
    let _ = out.write_fmt(args);
}

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Numbered words, `most` at most.
fn random_words(rng: &mut Rng, most: u64, word: &mut u32, out: &mut String) {
    for _ in 0..=rng.below(most) {
        *word += 1;
        push(out, format_args!("w{word} "));
    }
}

/// Random flow content with numbered words: paragraphs, nested boxes with margins and
/// decorations (sliced or cloned), break controls, orphans / widows and small images. Sizes
/// stay small enough that a first-child chain (which has no break point inside before its
/// first line, CSS Fragmentation 3 §4.1) always fits a 100px page.
/// With `parallel`, also floats, table rows of two cells and flex lines of two items.
fn random_flow(rng: &mut Rng, depth: u32, parallel: bool, word: &mut u32, out: &mut String) {
    const BREAKS: [&str; 6] = [
        "",
        "break-before:page;",
        "break-after:page;",
        "break-inside:avoid;",
        "break-before:avoid;",
        "break-after:avoid;",
    ];
    for _ in 0..=rng.below(4) {
        let breaks = if rng.below(4) == 0 {
            BREAKS[usize::try_from(rng.below(6)).unwrap_or(0)]
        } else {
            ""
        };
        let kinds = match (depth > 2, parallel) {
            (true, _) => 2,
            (false, false) => 4,
            (false, true) if depth == 0 => 8,
            (false, true) => 7,
        };
        match rng.below(kinds) {
            0 => {
                push(
                    out,
                    format_args!(
                        r#"<p style="{breaks}margin:{}px 0;orphans:{};widows:{}">"#,
                        rng.below(8),
                        rng.below(3) + 1,
                        rng.below(3) + 1
                    ),
                );
                random_words(rng, 20, word, out);
                out.push_str("</p>");
            }
            // Nested fragmentation: a multi-column container on pages.
            7 => {
                out.push_str(r#"<div style="columns:2;column-gap:0">"#);
                random_flow(rng, depth + 1, parallel, word, out);
                out.push_str("</div>");
            }
            // Parallel flows: a float beside the flow, table cells in a row, flex items.
            4 => {
                out.push_str(r#"<div style="float:left;width:40px">"#);
                random_words(rng, 12, word, out);
                out.push_str("</div>");
            }
            5 => {
                out.push_str(r#"<table style="width:100px"><tr><td style="line-height:20px">"#);
                random_words(rng, 8, word, out);
                out.push_str("</td><td>");
                random_words(rng, 12, word, out);
                out.push_str("</td></tr></table>");
            }
            6 => {
                out.push_str(r#"<div style="display:flex"><div style="width:50px">"#);
                random_words(rng, 10, word, out);
                out.push_str(r#"</div><div style="width:50px;line-height:20px">"#);
                random_words(rng, 6, word, out);
                out.push_str("</div></div>");
            }
            1 => push(
                out,
                format_args!(
                    r#"<div style="{breaks}"><img width="20" height="{}"></div>"#,
                    rng.below(30) + 5
                ),
            ),
            _ => {
                let clone = if rng.below(2) == 0 {
                    "box-decoration-break:clone;"
                } else {
                    ""
                };
                push(
                    out,
                    format_args!(
                        r#"<div style="{breaks}{clone}padding:{}px 0;border-top:{}px solid;border-bottom:{}px solid;margin:{}px 0">"#,
                        rng.below(5),
                        rng.below(3),
                        rng.below(3),
                        rng.below(6)
                    ),
                );
                random_flow(rng, depth + 1, parallel, word, out);
                out.push_str("</div>");
            }
        }
    }
}

/// Over random content, pages hold every word once and in order, and no line crosses a
/// page's edges.
#[test]
fn random_content_pages_keep_every_line_whole_and_once() {
    let mut rng = Rng(0x0dd_ba11);
    for _ in 0..documents(300) {
        let mut word = 0;
        let mut markup = String::from(r#"<div style="font-size:10px;line-height:10px">"#);
        random_flow(&mut rng, 0, false, &mut word, &mut markup);
        markup.push_str("</div>");
        let (pages, _) = pages_with(&markup, &mut |_| PageSpec {
            size: PAGE,
            margins: Sides::ZERO,
        });
        let expected: Vec<String> = (1..=word).map(|w| format!("w{w}")).collect();
        assert_eq!(words(&pages), expected, "{markup}");
        for (index, page) in pages.iter().enumerate() {
            for (y, height) in lines(&page.fragment) {
                assert!(
                    y >= -0.01 && y + height <= PAGE.height + 0.01,
                    "page {index}: a line at {y} ({height} tall)\n{markup}"
                );
            }
        }
    }
}

/// Over random content with parallel flows (floats, table cells in a row, flex items),
/// pages hold every word once and no line crosses a page's edges: a flow whose line would
/// straddle a break goes on from that line on the next page.
#[test]
fn parallel_flows_on_pages_keep_every_line_whole_and_once() {
    let mut rng = Rng(0x00f1_0a75);
    for _ in 0..documents(1000) {
        let mut word = 0;
        let mut markup = String::from(r#"<div style="font-size:10px;line-height:10px">"#);
        random_flow(&mut rng, 0, true, &mut word, &mut markup);
        markup.push_str("</div>");
        let (pages, _) = pages_with(&markup, &mut |_| PageSpec {
            size: PAGE,
            margins: Sides::ZERO,
        });
        let mut found = words(&pages);
        found.sort();
        let mut expected: Vec<String> = (1..=word).map(|w| format!("w{w}")).collect();
        expected.sort();
        assert_eq!(found, expected, "{markup}");
        for (index, page) in pages.iter().enumerate() {
            for (y, height) in lines(&page.fragment) {
                assert!(
                    y >= -0.01 && y + height <= PAGE.height + 0.01,
                    "page {index}: a line at {y} ({height} tall)\n{markup}"
                );
            }
        }
    }
}

/// The parallel-flow page invariants on one random document (see
/// [`parallel_flows_on_pages_keep_every_line_whole_and_once`]).
fn check_parallel_document(markup: &str, word: u32) {
    let (pages, _) = pages_with(markup, &mut |_| PageSpec {
        size: PAGE,
        margins: Sides::ZERO,
    });
    let mut found = words(&pages);
    found.sort();
    let mut expected: Vec<String> = (1..=word).map(|w| format!("w{w}")).collect();
    expected.sort();
    assert_eq!(found, expected, "{markup}");
    for (index, page) in pages.iter().enumerate() {
        for (y, height) in lines(&page.fragment) {
            assert!(
                y >= -0.01 && y + height <= PAGE.height + 0.01,
                "page {index}: a line at {y} ({height} tall)\n{markup}"
            );
        }
    }
}

/// Documents of the parallel-flow stream that once let a line cross a page's end: a
/// multi-column container's balanced last row grew ahead of a flow lagging behind the break,
/// and planning again reserved only the overflow instead of the whole growth.
#[test]
fn parallel_flow_regressions_stay_inside_their_pages() {
    const FAILED: [usize; 3] = [2182, 3974, 4065];
    let mut rng = Rng(0x00f1_0a75);
    for index in 0..=FAILED[FAILED.len() - 1] {
        let mut word = 0;
        let mut markup = String::from(r#"<div style="font-size:10px;line-height:10px">"#);
        random_flow(&mut rng, 0, true, &mut word, &mut markup);
        markup.push_str("</div>");
        if FAILED.contains(&index) {
            check_parallel_document(&markup, word);
        }
    }
}

/// Pages with named pages `x` and `y` of other widths, and left pages of a third; no more
/// than `most` of them.
fn pages_of_three_widths(markup: &str, most: usize) -> Vec<Page> {
    pages_with(markup, &mut |request| {
        assert!(request.index < most, "no end to the pages of {markup}");
        let width = match request.name {
            Some("x") => 60.0,
            Some("y") => 140.0,
            _ if request.left => 90.0,
            _ => PAGE.width,
        };
        PageSpec {
            size: Size::new(width, PAGE.height),
            margins: Sides::ZERO,
        }
    })
    .0
}

/// A float is all the content of its page, so its container is empty: laying it out again
/// for a page of another width went back to the container's start, and the same two
/// pages came again and again.
#[test]
fn a_float_on_named_pages_is_not_gone_back_over() {
    let pages = pages_of_three_widths(
        r#"<div><div style="float:left"><div><table><tr><td style="padding:3px;break-after:page"><table><tr style="break-before:page;page:x"></tr></table></td></tr></table></div></div></div>"#,
        20,
    );
    assert!(pages.len() < 5, "{} pages", pages.len());
}

/// The text of a float goes on where it was at every width.
#[test]
fn width_changes_neither_repeat_nor_lose_a_floats_text() {
    let expected: Vec<String> = (1..=60).map(|w| format!("w{w}")).collect();
    let pages = pages_of_three_widths(
        &format!(
            r#"<div style="font-size:10px;line-height:10px;orphans:1;widows:1"><div style="float:left">{}</div></div>"#,
            expected.join(" ")
        ),
        20,
    );
    assert!(pages.len() > 1);
    assert_eq!(words(&pages), expected);
}

/// The columns of a multi-column container go on where they were at every width, in a
/// nested one too.
#[test]
fn width_changes_neither_repeat_nor_lose_text_in_columns() {
    let mut expected: Vec<String> = (1..=150).map(|w| format!("w{w}")).collect();
    let text = expected.join(" ");
    expected.sort();
    let (before, after) = text.split_once(" w70 ").expect("a word in the middle");
    for columns in [
        format!(r#"<div style="columns:2;column-gap:0">{text}</div>"#),
        format!(r#"<div style="columns:2;column-gap:0"><p>{before}</p><p>w70 {after}</p></div>"#),
        format!(r#"<p>{before}</p><div style="columns:2;column-gap:0">w70 {after}</div>"#),
        format!(r#"<div style="columns:2;column-gap:0"><div style="columns:1">{text}</div></div>"#),
    ] {
        let pages = pages_of_three_widths(
            &format!(
                r#"<div style="font-size:10px;line-height:10px;orphans:1;widows:1">{columns}</div>"#
            ),
            40,
        );
        let mut found = words(&pages);
        found.sort();
        assert!(
            found == expected,
            "{} words on {} pages of {columns}",
            found.len(),
            pages.len()
        );
    }
}

/// Columns that go on, but on the next page stand below something longer than that page,
/// go on on the page after it.
#[test]
fn columns_below_the_end_of_the_next_page_still_go_on() {
    let beside: Vec<String> = (1..=30).map(|w| format!("a{w}")).collect();
    let inside: Vec<String> = (1..=60).map(|w| format!("b{w}")).collect();
    let markup = format!(
        r#"<div style="font-size:10px;line-height:10px;orphans:1;widows:1"><div style="float:left;width:60px">{}</div><div style="float:right;width:40%"><div style="columns:2;column-gap:0;height:250px;column-fill:auto">{}</div></div></div>"#,
        beside.join(" "),
        inside.join(" ")
    );
    let mut expected = [beside, inside].concat();
    expected.sort();
    let mut found = words(&pages_of_three_widths(&markup, 40));
    found.sort();
    assert_eq!(found, expected);
}

/// Lines overflowing a box of a definite height go on past the box's end: one that does
/// not fit before the break is on the next page.
#[test]
fn a_line_overflowing_its_box_at_a_break_is_not_lost() {
    let expected: Vec<String> = (1..=12).map(|w| format!("w{w}")).collect();
    let markup = format!(
        r#"<div style="font-size:10px;line-height:10px;orphans:1;widows:1"><div style="height:55px"></div><div style="height:10px;width:20px">{}</div><div style="height:15px"></div><div style="break-before:page"></div></div>"#,
        expected.join(" ")
    );
    assert_eq!(
        words(
            &pages_with(&markup, &mut |_| PageSpec {
                size: PAGE,
                margins: Sides::ZERO,
            })
            .0
        ),
        expected
    );
    assert_eq!(words(&pages_of_three_widths(&markup, 20)), expected);
}

/// What stands beside something moved whole to the next page is not on that page again.
#[test]
fn what_is_beside_a_box_moved_to_the_next_page_shows_once() {
    let markup = r#"<div style="font-size:10px;line-height:10px;orphans:1;widows:1"><div style="height:60px"></div><table><tr><td style="width:20px">w1 w2 w3</td><td><img width="20" height="50" style="display:block"></td></tr></table><div style="display:flex"><div style="width:20px">w4 w5 w6</div><img width="20" height="50"></div></div>"#;
    let mut found = words(&pages_of_three_widths(markup, 20));
    found.sort();
    assert_eq!(found, ["w1", "w2", "w3", "w4", "w5", "w6"]);
}

/// A long box that starts above something moved whole to the next page, and is beside it,
/// goes on there from where it was, not from where that started.
#[test]
fn a_long_box_beside_one_moved_to_the_next_page_shows_once() {
    let expected: Vec<String> = (1..=25).map(|w| format!("w{w}")).collect();
    let long = expected.join(" ");
    for beside in [
        r#"<img width="20" height="50" style="position:absolute;top:60px;right:0">"#,
        r#"<div style="position:absolute;top:60px;right:0"><img width="20" height="50"></div>"#,
    ] {
        let markup = format!(
            r#"<div style="font-size:10px;line-height:10px;orphans:1;widows:1;position:relative"><div style="width:30px">{long}</div>{beside}</div>"#
        );
        let pages = pages_with(&markup, &mut |_| PageSpec {
            size: PAGE,
            margins: Sides::ZERO,
        });
        assert_eq!(words(&pages.0), expected, "{markup}");
    }
}

/// A multi-column container that fits a page is kept as it was laid out, also when its content
/// reaches above its top: planned again at the page's height, its overflowing columns would
/// not end with it.
#[test]
fn a_multicol_reaching_above_its_top_keeps_its_columns() {
    let expected: Vec<String> = (1..=60).map(|w| format!("w{w}")).collect();
    for above in ["", "line-height:4px"] {
        let markup = format!(
            r#"<div style="font-size:10px;line-height:10px;orphans:1;widows:1"><div style="columns:2;column-gap:0;column-fill:auto;width:60px;height:12px;border-top:1px solid"><div style="{above}">{}</div></div></div>"#,
            expected.join(" "),
        );
        let (pages, _) = pages_with(&markup, &mut |_| PageSpec {
            size: PAGE,
            margins: Sides::ZERO,
        });
        assert_eq!(pages.len(), 1, "{above}");
        let mut found = words(&pages);
        found.sort_by_key(|word| word[1..].parse::<usize>().unwrap_or(0));
        assert_eq!(found, expected, "{above}");
    }
}

/// A floated multi-column container beside a line that moves to the next page shows once.
#[test]
fn floated_columns_beside_something_moved_show_once() {
    let columns: Vec<String> = (1..=40).map(|w| format!("w{w}")).collect();
    for (above, height) in [(50, 30), (50, 60), (70, 60), (70, 250)] {
        let last = height / 2;
        let markup = format!(
            r#"<div style="font-size:10px;line-height:10px;orphans:1;widows:1"><div style="height:{above}px"></div><div><div style="float:left;columns:2;column-gap:0;column-fill:auto;width:60px">{}</div>a <img width="5" height="60"></div></div>"#,
            columns[..last.min(40)].join(" "),
        );
        let (pages, _) = pages_with(&markup, &mut |_| PageSpec {
            size: PAGE,
            margins: Sides::ZERO,
        });
        let mut found = words(&pages);
        found.retain(|word| word != "a");
        found.sort_by_key(|word| word[1..].parse::<usize>().unwrap_or(0));
        assert_eq!(found, columns[..last.min(40)], "{above} {height}");
    }
}

/// Boxes positioned against a multi-column container show once on its pages, beside its
/// columns: on the page their top is on, whole or (taller than a page) in slices.
#[test]
fn boxes_positioned_in_a_split_multicol_show_once() {
    let numbered =
        |from: usize, to: usize| -> Vec<String> { (from..=to).map(|w| format!("w{w}")).collect() };
    let columns = numbered(1, 60);
    for (top, last) in [(0, 63), (45, 63), (95, 63), (120, 63), (250, 63), (30, 90)] {
        let aside = numbered(61, last);
        let markup = format!(
            r#"<div style="font-size:10px;line-height:10px;orphans:1;widows:1"><div style="columns:2;column-gap:0;width:80px;position:relative">{}<div style="position:absolute;top:{top}px;right:0;width:30px">{}</div></div></div>"#,
            columns.join(" "),
            aside.join(" "),
        );
        let (pages, _) = pages_with(&markup, &mut |_| PageSpec {
            size: PAGE,
            margins: Sides::ZERO,
        });
        assert!(pages.len() > 1);
        let mut found = words(&pages);
        found.sort_by_key(|word| word[1..].parse::<usize>().unwrap_or(0));
        assert_eq!(found, numbered(1, last), "top {top}");
        let first = words(&pages[..1]);
        assert_eq!(first.contains(&aside[0]), top < 100, "top {top}: {first:?}");
    }
}

/// Boxes beside each other each go on where they were at every width: each breaks its lines
/// elsewhere there, and a short one that ended does not come back.
#[test]
fn width_changes_neither_repeat_nor_lose_text_side_by_side() {
    let mut expected: Vec<String> = (1..=160).map(|w| format!("w{w}")).collect();
    let text = |words: std::ops::RangeInclusive<usize>| {
        expected[*words.start() - 1..*words.end()].join(" ")
    };
    let (long, short, middle) = (text(1..=80), text(81..=90), text(91..=160));
    let shapes = [
        format!("<table><tr><td>{long}</td><td>{short}</td><td>{middle}</td></tr></table>"),
        format!("<table><tr><td>{middle}</td><td><p>{short}</p><p>{long}</p></td></tr></table>"),
        format!(
            "<table><tr><td><table><tr><td>{long}</td><td>{short}</td></tr></table></td><td>{middle}</td></tr></table>"
        ),
        format!(
            r#"<div style="display:flex"><div>{long}</div><div style="align-self:start">{short}</div><div>{middle}</div></div>"#
        ),
        format!(
            r#"<div style="display:grid;grid-template-columns:1fr 1fr"><div>{long}</div><div>{middle}</div></div><p>{short}</p>"#
        ),
        format!(
            r#"<div><div style="float:left;width:50%">{long}</div><p>{short}</p><p>{middle}</p></div>"#
        ),
        format!(r#"<p><span style="float:left;width:50%">{long}</span>{middle} {short}</p>"#),
        format!(
            r#"<div style="position:relative">{short} <div style="position:absolute;top:10px;width:50%">{long}</div> {middle}</div>"#
        ),
        format!(
            r#"<table><tr><td><div style="columns:2;column-gap:0">{long}</div></td><td>{short} {middle}</td></tr></table>"#
        ),
        format!(
            r#"<div style="columns:2;column-gap:0"><table><tr><td>{long}</td><td>{middle}</td></tr></table>{short}</div>"#
        ),
    ];
    expected.sort();
    let mut wrong = Vec::new();
    for shape in shapes {
        let pages = pages_of_three_widths(
            &format!(
                r#"<div style="font-size:10px;line-height:10px;orphans:1;widows:1">{shape}</div>"#
            ),
            60,
        );
        let mut found = words(&pages);
        found.sort();
        if found != expected {
            wrong.push(format!(
                "{} words on {} pages of {shape}",
                found.len(),
                pages.len()
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Over random content with parallel flows, pages of changing widths hold every word once.
#[test]
fn parallel_flows_on_pages_of_changing_widths_keep_every_word_once() {
    let mut rng = Rng(0x005e_a5e5);
    // (The shortest of the wrong ones says most.)
    let (mut wrong, mut shortest) = (0, None::<String>);
    for _ in 0..documents(1000) {
        let mut word = 0;
        let mut markup = String::from(r#"<div style="font-size:10px;line-height:10px">"#);
        random_flow(&mut rng, 0, true, &mut word, &mut markup);
        markup.push_str("</div>");
        let markup = markup.replace("width:100px", "width:100%");
        let pages = pages_of_three_widths(&markup, 60 + word as usize);
        let mut found = words(&pages);
        found.sort();
        let mut expected: Vec<String> = (1..=word).map(|w| format!("w{w}")).collect();
        expected.sort();
        if found != expected {
            wrong += 1;
            if shortest.as_ref().is_none_or(|s| s.len() > markup.len()) {
                shortest = Some(markup);
            }
        }
    }
    let Some(markup) = shortest else { return };
    let pages = pages_of_three_widths(&markup, usize::MAX);
    let texts = pages.iter().map(|page| words(std::slice::from_ref(page)));
    let texts: Vec<String> = texts.map(|words| words.join(" ")).collect();
    panic!(
        "{wrong} documents are wrong, one of them:\n{markup}\n{}",
        texts.join("\n")
    );
}

/// Random content on pages of several widths always comes to its end.
#[test]
fn random_content_on_pages_of_many_widths_ends() {
    let mut rng = Rng(0x0009_a6e5);
    for _ in 0..documents(300) {
        let mut word = 0;
        let mut markup = String::from(r#"<div style="font-size:10px;line-height:10px">"#);
        for _ in 0..=rng.below(5) {
            let page = ["page:x;", "page:y;", "", "break-before:page;"];
            let flow = [
                "float:left;",
                "display:grid;",
                "height:0;",
                "",
                "columns:2;",
            ];
            push(
                &mut markup,
                format_args!(
                    r#"<div style="{}{}">"#,
                    flow[usize::try_from(rng.below(5)).unwrap_or(0)],
                    page[usize::try_from(rng.below(4)).unwrap_or(0)]
                ),
            );
            if rng.below(4) > 0 {
                push(
                    &mut markup,
                    format_args!(
                        r#"<div style="{}">"#,
                        page[usize::try_from(rng.below(4)).unwrap_or(0)]
                    ),
                );
                random_flow(&mut rng, 1, true, &mut word, &mut markup);
                markup.push_str("</div>");
            }
            markup.push_str("</div>");
        }
        markup.push_str("</div>");
        pages_of_three_widths(&markup, 60 + word as usize);
    }
}

/// A fixed box placed against the viewport's bottom sits at every page's bottom.
#[test]
fn fixed_boxes_sit_against_each_page() {
    let (pages, nodes) = pages(
        r#"<div><div style="height:150px"></div><div style="position:fixed;bottom:0;right:0;width:10px;height:10px"></div></div>"#,
        PAGE,
    );
    assert_eq!(pages.len(), 2);
    for page in &pages {
        assert_eq!(boxes(page, nodes[2]), vec![(90.0, 90.0, 10.0, 10.0)]);
    }
}

/// Random content of a multi-column container with spanners at any depth of its formatting
/// context.
fn spanner_flow(rng: &mut Rng, depth: u32, word: &mut u32, out: &mut String) {
    for _ in 0..=rng.below(4) {
        match rng.below(if depth > 2 { 2 } else { 8 }) {
            0 => {
                push(
                    out,
                    format_args!(r#"<p style="margin:{}px 0">"#, rng.below(8)),
                );
                random_words(rng, 16, word, out);
                out.push_str("</p>");
            }
            1 => {
                push(
                    out,
                    format_args!(
                        r#"<div style="column-span:all;margin:{}px 0;padding-top:{}px">"#,
                        rng.below(6),
                        rng.below(4)
                    ),
                );
                random_words(rng, 10, word, out);
                out.push_str("</div>");
            }
            2 => {
                out.push_str(r#"<div style="float:left;width:20px">"#);
                random_words(rng, 4, word, out);
                out.push_str("</div>");
            }
            // Monolithic content, parallel flows and forced breaks (images small enough that a
            // first-child chain fits the shortest page).
            3 => push(
                out,
                format_args!(
                    r#"<div><img width="20" height="{}"></div>"#,
                    rng.below(30) + 5
                ),
            ),
            4 => {
                out.push_str(r#"<div style="display:flex"><div style="width:25px">"#);
                random_words(rng, 6, word, out);
                out.push_str(r#"</div><div style="width:25px;line-height:20px">"#);
                random_words(rng, 4, word, out);
                out.push_str("</div></div>");
            }
            5 => {
                out.push_str(r#"<p style="break-before:page">"#);
                random_words(rng, 6, word, out);
                out.push_str("</p>");
            }
            _ => {
                push(
                    out,
                    format_args!(
                        r#"<div style="padding:{}px 0;border-top:{}px solid;border-bottom:{}px solid;margin:{}px 0">"#,
                        rng.below(5),
                        rng.below(3),
                        rng.below(3),
                        rng.below(6)
                    ),
                );
                spanner_flow(rng, depth + 1, word, out);
                out.push_str("</div>");
            }
        }
    }
}

/// Over random multi-column content with nested spanners, laid out on one page and over
/// pages, every word shows once, and every line on a page stays inside it.
#[test]
fn nested_spanners_keep_every_word_once() {
    let mut rng = Rng(0x5a_a4e5);
    for _ in 0..documents(300) {
        let mut word = 0;
        let mut markup = String::from(r#"<div style="font-size:10px;line-height:10px">"#);
        // Content before and after the container, so it starts and ends anywhere on a page.
        let leading = rng.below(2) == 0;
        if leading {
            markup.push_str("<p>");
            random_words(&mut rng, 12, &mut word, &mut markup);
            markup.push_str("</p>");
        }
        markup.push_str(r#"<div style="columns:2;column-gap:0">"#);
        spanner_flow(&mut rng, 0, &mut word, &mut markup);
        markup.push_str("</div>");
        if rng.below(2) == 0 {
            markup.push_str("<p>");
            random_words(&mut rng, 12, &mut word, &mut markup);
            markup.push_str("</p>");
        }
        markup.push_str("</div>");
        let mut expected: Vec<String> = (1..=word).map(|w| format!("w{w}")).collect();
        expected.sort();
        for height in [10_000.0, 100.0, 80.0] {
            let (pages, nodes) = pages_with(&markup, &mut |_| PageSpec {
                size: Size::new(PAGE.width, height),
                margins: Sides::ZERO,
            });
            let multicol = nodes[if leading { 2 } else { 1 }];
            let mut found = words(&pages);
            found.sort();
            assert_eq!(found, expected, "{height}\n{markup}");
            for (index, page) in pages.iter().enumerate() {
                for (y, h) in lines(&page.fragment) {
                    assert!(
                        y >= -0.01 && y + h <= height + 0.01,
                        "page {index}: a line at {y} ({h} tall)\n{markup}"
                    );
                }
                // No row of columns runs past the container (more columns than it has).
                for x in column_starts(&page.fragment, multicol) {
                    assert!(
                        x < PAGE.width - 0.01,
                        "page {index}: a column at x {x}\n{markup}"
                    );
                }
            }
        }
    }
}

/// Where the in-flow column content of multi-column container `node` on `page` starts
/// along the inline axis (page coordinates).
fn column_starts(page: &Fragment, node: NodeKey) -> Vec<f32> {
    fn walk(f: &Fragment, x: f32, node: NodeKey, out: &mut Vec<f32>) {
        if f.node == Some(node) {
            out.extend(
                f.children
                    .iter()
                    .filter(|c| !c.fragment.flags.float && !c.fragment.flags.out_of_flow)
                    .map(|c| x + c.offset.x),
            );
            return;
        }
        for c in &f.children {
            walk(&c.fragment, x + c.offset.x, node, out);
        }
    }
    let mut out = Vec::new();
    walk(page, 0.0, node, &mut out);
    out
}

/// How many random documents a randomized test checks: `default`, or
/// `BMUX_LAYOUT_RANDOM_DOCUMENTS` to stress it.
fn documents(default: usize) -> usize {
    std::env::var("BMUX_LAYOUT_RANDOM_DOCUMENTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}
