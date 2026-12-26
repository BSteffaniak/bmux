//! The native backend's print path (`Document::paginate`): `@media print` styles, `@page`
//! boxes and content fragmented onto pages painted to cells.

#![cfg(feature = "native")]

use bmux_html::models::{CellPixels, PagePolicy, TextRunKind, Viewport};
use bmux_html::{HtmlEngine, PrintSetup};

fn text(snapshot: &bmux_html::models::LayoutSnapshot) -> String {
    snapshot
        .runs
        .iter()
        .filter(|run| run.kind == TextRunKind::Content)
        .map(|run| run.text.trim())
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn print_applies_print_styles_and_page_rules() {
    let document = HtmlEngine::native()
        .load(
            r#"<!DOCTYPE html><style>
              @page { size: 160px 64px; margin: 0 }
              @page :first { margin-top: 16px }
              @media print { .screen-only { display: none } }
              @media screen { .print-only { display: none } }
              body { margin: 0 }
              div { height: 32px }
            </style>
            <div class="screen-only">Screen</div>
            <div>One</div><div>Two</div><div class="print-only">Paper</div><div>Three</div>"#,
            None,
            PagePolicy::default(),
        )
        .unwrap();
    let viewport = Viewport::new(40, 10);
    let screen = document.layout(viewport);
    assert!(text(&screen).contains("Screen"));
    assert!(!text(&screen).contains("Paper"));

    let cell = CellPixels::DEFAULT;
    let pages = document
        .paginate(PrintSetup::a4(cell))
        .unwrap()
        .expect("the native engine prints");
    // The first page's area is 48px tall (16px top margin): one 32px block. Later pages
    // hold two.
    assert_eq!(
        pages.len(),
        3,
        "{:?}",
        pages.iter().map(|p| text(&p.snapshot)).collect::<Vec<_>>()
    );
    assert_eq!(pages[0].size, (160.0, 64.0));
    assert_eq!(pages[0].margins, [16.0, 0.0, 0.0, 0.0]);
    assert_eq!(pages[1].margins, [0.0; 4]);
    assert!(pages[1].left);
    assert_eq!(text(&pages[0].snapshot), "One");
    assert_eq!(text(&pages[1].snapshot), "Two Paper");
    assert_eq!(text(&pages[2].snapshot), "Three");
    assert!(
        pages
            .iter()
            .all(|page| !text(&page.snapshot).contains("Screen"))
    );
    // The first page's content starts below its margin.
    let one = pages[0]
        .snapshot
        .runs
        .iter()
        .find(|run| run.text.contains("One"))
        .unwrap();
    assert_eq!(u32::from(cell.height), 16);
    assert!(one.origin.row >= 1, "{:?}", one.origin);

    // The screen layout comes back on the next layout.
    let again = document.layout(viewport);
    assert!(text(&again).contains("Screen"));
    assert!(!text(&again).contains("Paper"));
}

#[test]
fn named_pages_and_forced_breaks_print_on_their_own_pages() {
    let document = HtmlEngine::native()
        .load(
            r#"<!DOCTYPE html><style>
              @page { size: 160px 320px; margin: 0 }
              @page wide { size: 320px 160px }
              body { margin: 0 }
              .wide { page: wide }
            </style>
            <div>Cover</div><div style="break-before: page">Body</div><div class="wide">Chart</div>"#,
            None,
            PagePolicy::default(),
        )
        .unwrap();
    let _ = document.layout(Viewport::new(40, 10));
    let pages = document
        .paginate(PrintSetup::a4(CellPixels::DEFAULT))
        .unwrap()
        .unwrap();
    assert_eq!(pages.len(), 3);
    assert_eq!(text(&pages[0].snapshot), "Cover");
    assert_eq!(text(&pages[1].snapshot), "Body");
    assert_eq!(pages[2].name.as_deref(), Some("wide"));
    assert_eq!(pages[2].size, (320.0, 160.0));
    assert_eq!(text(&pages[2].snapshot), "Chart");
}

#[test]
fn page_margin_boxes_print_their_content_with_page_counters() {
    let document = HtmlEngine::native()
        .load(
            r#"<!DOCTYPE html><style>
              @page { size: 320px 160px; margin: 32px;
                @top-center { content: "Report" }
                @bottom-right { content: "Page " counter(page) " of " counter(pages) } }
              body { margin: 0 }
              div { height: 96px }
            </style><div>One</div><div>Two</div>"#,
            None,
            PagePolicy::default(),
        )
        .unwrap();
    let _ = document.layout(Viewport::new(40, 10));
    let cell = CellPixels::DEFAULT;
    let pages = document.paginate(PrintSetup::a4(cell)).unwrap().unwrap();
    assert_eq!(pages.len(), 2);
    let run = |page: &bmux_html::PrintedPage, text: &str| {
        page.snapshot
            .runs
            .iter()
            .find(|run| run.text == text)
            .map(|run| (run.origin.col, run.origin.row))
    };
    // The top center box, alone on its side, takes the 256px between the 32px margins
    // (CSS Paged Media 3 §5.3.2): "Report" (48px) centred in it starts at 136px, in
    // column 17 of 8px, row 1 of 16px.
    let (col, row) = run(&pages[0], "Report").expect("the header");
    assert_eq!((col, row), (17, 1));
    let (col, row) = run(&pages[1], "Page 2 of 2").expect("the footer");
    assert_eq!(row, 9);
    assert_eq!(
        col + 11,
        36,
        "right-aligned against the page area's right edge"
    );
}

#[test]
fn print_can_draw_each_page_in_pixels() {
    let document = HtmlEngine::native()
        .load(
            r#"<!DOCTYPE html><style>@page { size: 160px 64px; margin: 0 } body { margin: 0 }
              div { height: 64px; background: rgb(0, 128, 0) }</style><div></div><div></div>"#,
            None,
            PagePolicy::default(),
        )
        .unwrap();
    let _ = document.layout(Viewport::new(40, 10));
    let setup = PrintSetup {
        raster: Some(1.0),
        ..PrintSetup::a4(CellPixels::DEFAULT)
    };
    let pages = document.paginate(setup).unwrap().unwrap();
    assert_eq!(pages.len(), 2);
    for page in &pages {
        let image = page.raster.as_ref().expect("pixels");
        assert_eq!((image.size.width, image.size.height), (160, 64));
        // The green block fills the page.
        assert_eq!(&image.rgba[..4], &[0, 128, 0, 255]);
    }
}

#[test]
fn printed_pixels_draw_images_and_page_margin_boxes() {
    let red = bmux_raster::encode_png(32, 16, 4, &[255, 0, 0, 255].repeat(32 * 16)).unwrap();
    let document = HtmlEngine::native()
        .with_resolver(std::sync::Arc::new(
            move |request: &bmux_html::AssetRequest| match request.relative_path.as_deref()? {
                "red.png" => Some(red.clone()),
                _ => None,
            },
        ))
        .load(
            r#"<!DOCTYPE html><style>
              @page { size: 160px 96px; margin: 32px 0 0 0;
                @top-left { content: "Head"; background-color: rgb(0, 0, 255) } }
              body { margin: 0 } img { display: block }
            </style><img src="red.png" width="32" height="16">"#,
            None,
            PagePolicy::default(),
        )
        .unwrap();
    let _ = document.layout(Viewport::new(40, 10));
    let setup = PrintSetup {
        raster: Some(1.0),
        ..PrintSetup::a4(CellPixels::DEFAULT)
    };
    let pages = document.paginate(setup).unwrap().unwrap();
    assert_eq!(pages.len(), 1);
    let image = pages[0].raster.as_ref().expect("pixels");
    let pixel = |x: u32, y: u32| {
        let at = ((y * image.size.width + x) * 4) as usize;
        [
            image.rgba[at],
            image.rgba[at + 1],
            image.rgba[at + 2],
            image.rgba[at + 3],
        ]
    };
    // The image sits at the top of the page area (y 32..48), decoded and drawn.
    assert_eq!(pixel(8, 40), [255, 0, 0, 255]);
    assert_eq!(pixel(80, 40), [255, 255, 255, 255]);
    // The top-left box fills the top margin (it has the side to itself) in its background.
    assert_eq!(pixel(150, 2), [0, 0, 255, 255]);
    // Its text is drawn over it (some pixels in the box are not the background).
    let inked = (0..160)
        .flat_map(|x| (0..32).map(move |y| (x, y)))
        .filter(|&(x, y)| pixel(x, y) != [0, 0, 255, 255])
        .count();
    assert!(inked > 10, "the box's text is drawn");
}

#[test]
fn page_margin_boxes_take_their_styles_and_share_a_side_by_content() {
    let document = HtmlEngine::native()
        .load(
            r#"<!DOCTYPE html><style>
              @page { size: 320px 160px; margin: 32px;
                @top-left { content: "A long running title"; color: rgb(200, 0, 0); font-weight: bold }
                @top-center { content: "Mid" }
                @top-right { content: "R"; vertical-align: top; padding: 0 8px; text-align: left } }
              body { margin: 0 }
            </style><p>Body</p>"#,
            None,
            PagePolicy::default(),
        )
        .unwrap();
    let _ = document.layout(Viewport::new(40, 10));
    let pages = document
        .paginate(PrintSetup::a4(CellPixels::DEFAULT))
        .unwrap()
        .unwrap();
    let run = |text: &str| {
        pages[0]
            .snapshot
            .runs
            .iter()
            .find(|run| run.text == text)
            .unwrap_or_else(|| panic!("{text}: {:?}", text_of(&pages[0])))
            .clone()
    };
    // 256px between the margins: "Mid" (24px) against twice the larger outer box
    // (2 x 160px max-content, 2 x 56px min-content) shrinks the outer boxes to 116px each,
    // so the title wraps onto two lines (14 columns) in the 32px-high margin.
    let first = run("A long running");
    assert_eq!(
        first.style.color,
        Some(bmux_html::models::Rgba::new(200, 0, 0, 255))
    );
    assert!(first.style.bold);
    assert_eq!((first.origin.col, first.origin.row), (4, 0));
    let second = run("title");
    assert_eq!((second.origin.col, second.origin.row), (4, 1));
    // "Mid" is centred in the page width (148..172px) and in the margin's height.
    let mid = run("Mid");
    assert_eq!((mid.origin.col, mid.origin.row), (19, 1));
    // The right box spans 172..288px; "R" starts after its 8px left padding (180px, in
    // 22.5 cells, which rounds to column 23), at its top.
    let right = run("R");
    assert_eq!((right.origin.col, right.origin.row), (23, 0));
}

fn text_of(page: &bmux_html::PrintedPage) -> Vec<String> {
    page.snapshot
        .runs
        .iter()
        .map(|run| run.text.clone())
        .collect()
}

/// All the content of this page is in a float with a named page of its own width: printing
/// went back to its start at every page of another width, and never ended.
#[test]
fn a_float_on_a_page_of_another_width_prints_to_its_end() {
    let html = r#"<style>@page x{margin:2cm}span:not(.a .b) table.c div:nth-child(2n of .a *){opacity:.5} * + div p.b{fill:blue} div p.a > table.d{padding:2px} .a p > table.a:not(.a .b){padding:2px} table.d{color:red}</style><div class="a" style="float:left;position:relative;display:grid"><div><b style="columns:2;columns:2;orphans:3"><table><td style="padding:3px;border:1px solid;break-after:page"><table><tr style="break-before:page;page:x;break-after:avoid">"#;
    let document = HtmlEngine::native()
        .load(html, None, PagePolicy::default())
        .unwrap();
    let pages = document
        .paginate(PrintSetup::a4(CellPixels::DEFAULT))
        .unwrap()
        .expect("the native engine prints");
    assert_eq!(pages.len(), 3);
}

/// Repeated headers and footers leave nested tables next to no room in their columns: the
/// content was cut into thousands of slivers, and with pages of two widths the same two
/// came again and again.
#[test]
fn pages_with_next_to_no_room_come_to_their_end() {
    for html in [
        r#"<table border=1><td style="box-decoration-break:clone;columns:3;column-fill:auto;height:200px;break-inside:avoid"><table style="height:3000px"><thead><td>h</thead><tr style="height:900px;1fr"><td height=29><table><tfoot><td>h</tfoot><tr style="break-before:page;height:900px">"#,
        r#"<!doctype html><style>@page x{size:300px 200px}</style><table border=1><thead></thead><td 1fr">display:inline-block"><td style="box-decoration-break:clone;columns:3;column-fill:auto;height:200px;break-inside:avoid"><fieldset height=56>dolor ipsum amet</fieldset><table style="page:x;box-decoration-break:clone"><tfoot><td>h</tfoot><tr></tr><td><p style="orphans:3"><table style="margin:4px flex-wrap:wrap;break-before:page"><td style="break-after:page;min-height:120px;page:y"></table><table break-before:column"><thead><tr><td>h</td></tr></thead><tr><td style="page:x"><td style="position:relative;top:30px"><img width=46 height=29><table><tfoot><tr><td>h</td></tr></tfoot><tr></tr>width:40%"><td style="height:3000px;page:x"><table><tr><td><img width=33 height=54></td></tr></table> <fieldset style="break-before:avoid;margin:-6px 0">"#,
    ] {
        let document = HtmlEngine::native()
            .load(html, None, PagePolicy::default())
            .unwrap();
        let pages = document
            .paginate(PrintSetup::a4(CellPixels::DEFAULT))
            .unwrap()
            .expect("the native engine prints");
        assert!(pages.len() < 40, "{} pages", pages.len());
    }
}

/// What each page holds: its name, size, text and lines with their places.
fn printed(document: &bmux_html::Document) -> Vec<String> {
    let pages = document
        .paginate(PrintSetup::a4(CellPixels::DEFAULT))
        .unwrap()
        .expect("the native engine prints");
    let page = |page: &bmux_html::PrintedPage| {
        let shown = &page.snapshot;
        let runs: Vec<_> = shown.runs.iter().map(|r| (&r.text, r.origin)).collect();
        format!("{:?} {:?} {runs:?} {:?}", page.name, page.size, shown.rules)
    };
    pages.iter().map(page).collect()
}

/// A document prints the same pages however it was laid out before: not at all, for screens
/// of any size, or for a print.
#[test]
fn a_document_prints_the_same_pages_however_it_was_laid_out_before() {
    const OPEN: [&str; 14] = [
        "<div>",
        "<p>",
        "<section style=\"columns:2\">",
        "<div style=\"display:flex\">",
        "<div style=\"float:left;width:40%\">",
        "<div style=\"position:relative;top:20px\">",
        "<div style=\"break-before:page\">",
        "<div style=\"break-inside:avoid;border:1px solid\">",
        "<div style=\"page:wide\">",
        "<table border=1><tr><td>",
        "<ul><li>",
        "<div style=\"height:600px\">",
        "<div class=screen>",
        "<div class=paper>",
    ];
    // (xorshift)
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut pick = |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    for number in 0..300 {
        let mut html = String::from(
            "<!DOCTYPE html><style>@page wide{size:a4 landscape}@media print{.screen{display:none}\
             img{max-width:200px}}@media screen{.paper{display:none}}</style>",
        );
        for _ in 0..6 + pick(20) {
            match pick(5) {
                0 | 1 => html += OPEN[usize::try_from(pick(14)).unwrap()],
                2 => {
                    let (width, height) = (1 + pick(400), 1 + pick(700));
                    html += &format!("<img width={width} height={height}>");
                }
                3 => html += "</div></section></p>",
                _ => html += &"some words to print ".repeat(1 + usize::try_from(pick(30)).unwrap()),
            }
        }
        let load = || {
            HtmlEngine::native()
                .load(&html, None, PagePolicy::default())
                .unwrap()
        };
        let fresh = load();
        let first = printed(&fresh);
        assert!(printed(&fresh) == first, "{number}, printed twice: {html}");
        let screen = load();
        let shown = text(&screen.layout(Viewport::new(100, 40)));
        assert!(
            printed(&screen) == first,
            "{number}, after a screen: {html}"
        );
        let again = text(&screen.layout(Viewport::new(100, 40)));
        assert!(again == shown, "{number}, the screen after a print: {html}");
        let _ = screen.layout(Viewport::new(37, 12));
        assert!(
            printed(&screen) == first,
            "{number}, after a small one: {html}"
        );
    }
}
