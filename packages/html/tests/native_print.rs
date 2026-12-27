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

/// What may not break and is taller than a page goes on over the next ones, and what follows
/// it starts below its end.
#[test]
fn content_taller_than_a_page_goes_on_over_the_next_ones() {
    // (A page's area is 260px tall, rows of 16px.)
    let lines = |height: u32| {
        (0..height / 16)
            .map(|n| format!("w{n}<br>"))
            .collect::<String>()
    };
    for height in [400_u32, 700] {
        let lines = lines(height);
        let tall = [
            format!("<img width=50 height={height} style='display:block'>"),
            format!("<img width=50 height={height}>"),
            format!("<video width=50 height={height} style='display:block'></video>"),
            format!(
                "<svg width=50 height={height} style='display:block'><rect width=50 height={height} /></svg>"
            ),
            format!("<canvas width=50 height={height} style='display:block'></canvas>"),
            format!("<div style='display:inline-block;border:1px solid'>{lines}</div>"),
            format!("<div style='overflow:auto;border:1px solid;height:{height}px'>{lines}</div>"),
        ];
        for tall in &tall {
            for around in [
                "<div>TALL</div>",
                "<table><tr><td>TALL</td><td>side</td></tr></table>",
                "<div style='float:left'>TALL</div>side",
                "<div style='display:flex'><div>TALL</div><div>side</div></div>",
            ] {
                let html = format!(
                    "<!DOCTYPE html><style>@page{{size:400px 300px;margin:20px}}body{{margin:0}}</style>\
                     <div>before</div>{}<div style='clear:both'>after</div>",
                    around.replace("TALL", tall)
                );
                let document = HtmlEngine::native()
                    .load(&html, None, PagePolicy::default())
                    .unwrap();
                let _ = document.layout(Viewport::new(100, 40));
                let pages = document
                    .paginate(PrintSetup::a4(CellPixels::DEFAULT))
                    .unwrap()
                    .expect("the native engine prints");
                // Every word once, inside its page's margins.
                let mut words = Vec::new();
                for page in &pages {
                    for run in &page.snapshot.runs {
                        let shows = run.clip.is_none_or(|clip| {
                            let last = clip.row + clip.height;
                            (clip.row..last).contains(&run.origin.row)
                        });
                        if shows && run.kind == TextRunKind::Content {
                            assert!((1..=17).contains(&run.origin.row), "{run:?} in {html}");
                            words.push((run.text.trim().to_string(), page.index, run.origin.row));
                        }
                    }
                    let shown = &page.snapshot;
                    assert!(
                        !(shown.runs.is_empty()
                            && shown.rules.is_empty()
                            && shown.islands.is_empty()
                            && shown.boxes.is_empty()),
                        "page {} is empty: {html}",
                        page.index
                    );
                }
                words.retain(|(word, ..)| !word.is_empty());
                let mut names: Vec<_> = words.iter().map(|(word, ..)| word.clone()).collect();
                names.sort();
                let mut want = vec!["before".to_string(), "after".to_string()];
                if around.contains("side") {
                    want.push("side".to_string());
                }
                if tall.contains("w0") {
                    want.extend((0..height / 16).map(|n| format!("w{n}")));
                }
                want.sort();
                assert_eq!(names, want, "{html}");
                // What follows it starts where it ends: neither over it nor a page later.
                let place = |name: &str| {
                    let found = words.iter().find(|(word, ..)| word == name).unwrap();
                    u32::try_from(found.1).unwrap() * 260 + found.2 * 16
                };
                let least = place("before") + height;
                let after = place("after");
                assert!(
                    (least..least + 330).contains(&after),
                    "after at {after}, not below {least}: {html}"
                );
            }
        }
    }
}

/// Pages without room for a line do not go on with what is taller than a page: it would
/// never end.
#[test]
fn content_taller_than_a_page_ends_on_pages_without_room() {
    for margin in [100, 98, 90] {
        let html = format!(
            "<!DOCTYPE html><style>@page{{size:300px 200px;margin:20px}}@page y{{margin:{margin}px 20px}}</style>\
             <p>before<div style='page:y'><div style='display:inline-block;height:3000px'>tall<br>\
             <img width=5 height=700></div><p>beside</div><p>after"
        );
        let document = HtmlEngine::native()
            .load(&html, None, PagePolicy::default())
            .unwrap();
        let pages = document
            .paginate(PrintSetup::a4(CellPixels::DEFAULT))
            .unwrap()
            .expect("the native engine prints");
        assert!(pages.len() < 200, "{margin}: {} pages", pages.len());
        let shown = pages.iter().map(|page| text(&page.snapshot));
        assert!(shown.collect::<String>().contains("after"), "{margin}");
    }
}

/// What sticks out of a box that may not break, below the page's end, goes on too, and text
/// moved into the page's margin (or on a page that is all margin) still shows.
#[test]
fn content_reaching_out_of_its_box_shows_on_the_next_pages() {
    let vertical = "<img width=10 height=300><div style='writing-mode:vertical-rl;height:50px'>\
                    <img width=10 height=500>far</div>";
    let cases = [
        ("margin:20px", vertical, "far"),
        (
            "margin:4cm 1cm",
            "<p>words<div style='display:inline-block;height:3000px'>tall</div>",
            "wordstall",
        ),
        (
            "margin:4cm 1cm",
            "words<img width=14 height=30><div style='columns:3;column-fill:auto;height:200px'>\
             amet dolor</div>",
            "wordsametdolor",
        ),
        (
            "margin:20px",
            "<img width=10 height=500><p style='position:relative;top:-40px'>words",
            "words",
        ),
        // Lines of text running down that are longer than a page.
        (
            "margin:22px",
            "<body style='margin:0'><div style='writing-mode:vertical-rl;height:900px;font-size:16px'>\
             abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz</div>",
            "abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz",
        ),
    ];
    for (page, body, words) in cases {
        let html = format!("<!DOCTYPE html><style>@page{{size:300px 300px;{page}}}</style>{body}");
        let document = HtmlEngine::native()
            .load(&html, None, PagePolicy::default())
            .unwrap();
        let pages = document
            .paginate(PrintSetup::a4(CellPixels::DEFAULT))
            .unwrap()
            .expect("the native engine prints");
        let shown: String = pages.iter().map(|page| text(&page.snapshot)).collect();
        let shown: String = shown.split_whitespace().collect();
        assert_eq!(shown, words, "{html}");
    }
}

/// The pages of `body` on paper of 300px by 300px with `margin`: the text on each.
fn sheets(margin: &str, body: &str) -> Vec<String> {
    let html =
        format!("<!DOCTYPE html><style>@page{{size:300px 300px;margin:{margin}}}</style>{body}");
    let document = HtmlEngine::native()
        .load(&html, None, PagePolicy::default())
        .unwrap();
    let pages = document
        .paginate(PrintSetup::a4(CellPixels::DEFAULT))
        .unwrap()
        .expect("the native engine prints");
    let shown = |page: &bmux_html::PrintedPage| {
        let runs = page.snapshot.runs.iter();
        let shown = runs.filter(|run| {
            run.clip
                .is_none_or(|clip| (clip.row..clip.row + clip.height).contains(&run.origin.row))
        });
        shown.map(|run| run.text.trim()).collect::<String>()
    };
    pages.iter().map(shown).collect()
}

/// What is taller than a page takes pages only as far as there is something to see in it.
#[test]
fn empty_room_in_what_is_taller_than_a_page_takes_no_pages() {
    // (A page has 260px.)
    let tall = |style: &str, inside: &str| {
        format!(
            "<p>before<div style='display:inline-block;height:3000px;{style}'>{inside}</div><p>after"
        )
    };
    // Its text is at its start: one page, and what follows it on the next.
    let text = sheets("20px", &tall("", "tall"));
    assert!(
        text.len() <= 3 && text.concat() == "beforetallafter",
        "{text:?}"
    );
    let hidden = "tall<div style='visibility:hidden;border:1px solid;height:2000px'>unseen</div>";
    assert_eq!(sheets("20px", &tall("", hidden)).len(), text.len());
    // A background like the page's is not seen either; another one, or a border, is.
    assert_eq!(
        sheets("20px", &tall("background:white", "tall")).len(),
        text.len()
    );
    assert!(sheets("20px", &tall("background:silver;width:9px", "tall")).len() > 11);
    assert!(sheets("20px", &tall("border:1px solid", "tall")).len() > 11);
    // Nor is what runs off the side of the paper.
    let aside = "tall<p style='position:absolute;left:900px;top:2000px'>aside</p>";
    assert_eq!(
        sheets("20px", &tall("position:relative", aside)).len(),
        text.len()
    );
    // (On none of the pages: here every other one is narrow.)
    let html = "<style>@page:left{size:200px 300px}</style><div style='display:inline-block;\
                position:relative;height:900px'>tall<p style='position:absolute;left:250px;\
                top:600px'>aside</p></div><p>after";
    assert_eq!(sheets("20px", html).concat(), "tallasideafter");
    // Something further down shows, without the empty pages before it.
    let far = "tall<div style='height:2000px'></div>far";
    let text = sheets("20px", &tall("", far));
    assert!(
        text.len() <= 4 && text.concat() == "beforetallfarafter",
        "{text:?}"
    );
}

/// Pages without room for a few lines take no slices.
#[test]
fn pages_with_little_room_take_no_slices() {
    let tall = "<img width=5 height=3000 style='display:block'>after";
    assert!(sheets("20px", tall).len() > 11);
    assert!(sheets("125px 20px", tall).len() <= 3);
    // One between larger ones does, and what is left goes on after it.
    let body = "<style>@page:left{margin:125px 20px}</style><img width=5 height=700>line<p>after";
    let text = sheets("20px", body);
    assert!(text.len() <= 7 && text.concat() == "lineafter", "{text:?}");
}

/// Pages end between the glyphs of text running down them, and between its lines.
#[test]
fn text_running_down_shows_every_glyph_once() {
    let letters = "abcdefghijklmnopqrstuvwxyz".repeat(2);
    let ukrainian = "абвгґдеєжзиіїйклмнопрстуфхцчшщьюя".repeat(2);
    for top in [0, 3, 8, 13] {
        for size in [900, 400] {
            for letters in [&letters, &ukrainian] {
                let body = format!(
                    "<body style='margin:{top}px 0 0'><div style='writing-mode:vertical-rl;height:{size}px'>{letters}</div>"
                );
                let mut shown: Vec<char> = sheets("22px", &body).concat().chars().collect();
                shown.sort_unstable();
                let mut want: Vec<char> = letters.chars().collect();
                want.sort_unstable();
                assert_eq!(shown, want, "{top} {size}");
            }
        }
    }
    // Columns of letters that do not end at the same heights.
    let column = |top: u32| {
        format!("<div style='position:absolute;top:{top}px;height:900px'>{letters}</div>")
    };
    let columns: String = [0, 3, 6, 9, 12, 15].map(column).concat();
    for margin in ["20px", "22px", "25px", "27px"] {
        let body = format!(
            "<body style='margin:0'><div style='writing-mode:vertical-rl;height:900px'>{columns}</div>"
        );
        let shown = sheets(margin, &body).concat();
        assert_eq!(shown.chars().filter(|c| *c == 'q').count(), 12, "{margin}");
        assert_eq!(shown.chars().count(), 6 * letters.len(), "{margin}");
    }
    // Pages that hold no whole number of glyphs, where text that is not split by its glyphs
    // (here runes) leaves no place to end above all of them.
    let upright = "\u{1401}".repeat(52);
    let every = |top: u32| {
        format!("<div style='position:absolute;top:{top}px;height:900px'>{upright}</div>")
    };
    let every: String = (0..16).map(every).collect();
    let runes = "\u{16a0}".repeat(52);
    for margin in ["24.5px 0", "26px 0", "28px 0"] {
        let body = format!(
            "<body style='margin:0'><div style='writing-mode:vertical-rl;height:900px'>{every}<div style='position:absolute;top:0;height:900px'>{runes}</div></div>"
        );
        let shown = sheets(margin, &body).concat();
        assert_eq!(shown.matches('\u{1401}').count(), 16 * 52, "{margin}");
    }
    // Beside an image, too.
    let body = "<body style='margin:0'><img width=9 height=280 style='vertical-align:-20px'>line";
    assert_eq!(sheets("20px", body).concat().matches("line").count(), 1);
}

/// Lines cut by the end of a page show their text once, also where no end of the page is above
/// all of them: on the page most of the text is on, and on its rows.
#[test]
fn lines_side_by_side_at_every_height_show_once() {
    let column = |at: usize| {
        let line = format!("<img width=9 height={}>w<br>", 7 + 5 * at);
        format!(
            "<div style='float:left;padding-top:{}px'>{}</div>",
            2 * at,
            line.repeat(60)
        )
    };
    let columns: String = (0..8).map(column).collect();
    // (Pages from 1.5 rows on, too.)
    for margin in ["20px", "24px", "27px", "30px"] {
        let body =
            format!("<body style='margin:0'><div style='display:inline-block'>{columns}</div>");
        let shown = sheets(margin, &body).concat();
        assert_eq!(shown.matches('w').count(), 8 * 60, "{margin}");
    }
}

/// A break beside the border or padding above a multi-column box's content leaves all of its
/// content to the next page.
#[test]
fn columns_go_on_after_a_break_above_their_content() {
    for (high, padding) in [(10, 12), (30, 40), (30, 12)] {
        let body = format!(
            "<table><td style='vertical-align:top'><div style='height:{high}px'></div><div style='break-before:page'>next</div><td style='vertical-align:top'><div style='columns:2;padding:{padding}px'>first<br>second</div></table>"
        );
        let shown = sheets("20px", &body);
        for word in ["next", "first", "second"] {
            let times = shown.concat().matches(word).count();
            assert_eq!(times, 1, "{word} {high} {padding}: {shown:?}");
        }
        assert_eq!(shown.len(), 2, "{shown:?}");
    }
}

/// Text in columns that goes on on a page of another width goes on from the first of it in
/// every column.
#[test]
fn columns_laid_out_again_for_another_page_keep_their_text() {
    for count in (40..=130).step_by(6) {
        let words: String = (0..count).map(|n| format!("wo{n:03}rd ")).collect();
        let html = format!(
            "<!DOCTYPE html><style>@page x{{margin:2cm}}</style><table><td style='width:50%'>h<td style='columns:2;page:x'>first<table style='break-inside:avoid' border=1><td>{words}</table></table>"
        );
        let document = HtmlEngine::native()
            .load(&html, None, PagePolicy::default())
            .unwrap();
        let shown = printed(&document).concat();
        let lost: Vec<usize> = (0..count)
            .filter(|n| shown.matches(&format!("wo{n:03}rd")).count() != 1)
            .collect();
        assert!(lost.is_empty(), "of {count}: {lost:?}");
    }
}

/// A page of another width does not go back up in the content: its text would come further
/// down than the page reaches.
#[test]
fn text_beside_a_float_stays_on_a_page_of_another_width() {
    let cell = CellPixels::DEFAULT;
    for count in 8..=16 {
        let words: String = (0..count).map(|n| format!("wo{n:02}d ")).collect();
        let html = format!(
            "<!DOCTYPE html><style>@page x{{size:300px 200px}}</style><li style='float:right;width:40%'><img width=31 height=1329> <table><td><table><tr style='position:absolute'><td>{words}</table><td style='page:x'>"
        );
        let document = HtmlEngine::native()
            .load(&html, None, PagePolicy::default())
            .unwrap();
        let pages = document.paginate(PrintSetup::a4(cell)).unwrap().unwrap();
        let shown: String = pages
            .iter()
            .flat_map(|page| {
                let rows = f64::from(page.size.1) / f64::from(cell.height);
                let runs = page.snapshot.runs.iter();
                runs.filter(move |run| f64::from(run.origin.row) < rows)
                    .map(|run| run.text.clone() + " ")
            })
            .collect();
        let lost: Vec<usize> = (0..count)
            .filter(|n| shown.matches(&format!("wo{n:02}d")).count() != 1)
            .collect();
        assert!(lost.is_empty(), "of {count}: {lost:?}");
    }
}

/// Boxes with so many parts that each page looks only at those near it show every part once,
/// in whatever order they are.
#[test]
fn long_content_taller_than_a_page_shows_every_part_once() {
    const COUNT: usize = 1500;
    let words = |shown: &str| {
        let mut shown: Vec<usize> = shown
            .split('w')
            .filter_map(|word| word.trim().parse().ok())
            .collect();
        shown.sort_unstable();
        shown
    };
    let want: Vec<usize> = (0..COUNT).collect();
    let lines: String = (0..COUNT).map(|n| format!("w{n}<br>")).collect();
    let placed = |place: fn(usize) -> usize| {
        let place = |n| {
            format!(
                "<b style='position:absolute;top:{}px'>w{n}</b>",
                place(n) * 16
            )
        };
        (0..COUNT).map(place).collect::<String>()
    };
    let height = COUNT * 16;
    for inside in [lines, placed(|n| COUNT - 1 - n), placed(|n| n * 7 % COUNT)] {
        let body = format!(
            "<body style='margin:0'><div style='overflow:hidden;position:relative;height:{height}px'>{inside}</div>"
        );
        assert_eq!(words(&sheets("20px", &body).concat()), want);
    }
    let body = format!(
        "<body style='margin:0'><div style='writing-mode:vertical-rl;height:{height}px'>{}</div>",
        "abc".repeat(COUNT / 3)
    );
    let shown = sheets("20px", &body).concat();
    assert_eq!(shown.chars().filter(|c| *c == 'b').count(), COUNT / 3);
}

/// Columns that still go on where all else on their page has ended take the whole page: they
/// moved on by a pixel per page and column.
#[test]
fn columns_going_on_alone_fill_their_pages() {
    let document = |html: &str| {
        let document = HtmlEngine::native()
            .load(html, None, PagePolicy::default())
            .unwrap();
        let pages = document.paginate(PrintSetup::a4(CellPixels::DEFAULT));
        pages.unwrap().expect("the native engine prints").len()
    };
    let positioned = "<table><td colspan=2 style='min-height:120px'><table border=1>\
        <tr style='position:absolute;columns:2'><td><b><p style='float:left'></b>\
        <section style='columns:3;height:200px'><b style='writing-mode:vertical-rl'>\
        <table style='height:3000px'>";
    let named = "<style>@page x{margin:1cm}@page y{}</style><table><tr style='display:flex;page:x'>\
        <tr><td style='break-before:left;columns:3;height:200px'><table border=1><td rowspan=1>\
        <img width=40 height=46>amet ipsum sit <thead><td></thead><td style='display:grid'>\
        <img width=28 height=1147><div style='writing-mode:vertical-rl'>lorem consectetur \
        consectetur ipsum ipsum sit dolor dolor sit<td>amet dolor sit lorem sit lorem sit amet \
        sit <td colspan=2><div style='columns:3;height:200px'>";
    for html in [positioned, named] {
        let pages = document(html);
        assert!(pages < 10, "{pages}");
    }
}

/// A table's header repeats on every page unless it takes a quarter of one or more: the rows
/// would have no room (CSS Tables 3 §6.2).
#[test]
fn only_low_table_headers_repeat() {
    // (A page has 260px: a header repeats below 65px.)
    let rows: String = (0..90).map(|row| format!("<tr><td>r{row}")).collect();
    let table = |height: u32, inside: &str| {
        format!("<table><thead><tr><td height={height}>head</thead>{inside}</table>")
    };
    let low = sheets("20px", &table(40, &rows));
    assert!(low.iter().all(|page| page.starts_with("head")), "{low:?}");
    let want: String = (0..90).map(|row| format!("r{row}")).collect();
    for height in [70, 200, 250] {
        let high = sheets("20px", &table(height, &rows));
        assert_eq!(high.concat(), format!("head{want}"), "{height}");
        assert!(high.len() < 13, "{height}: {}", high.len());
    }
    // Columns in it take the whole page too.
    let columns = table(
        200,
        "<tr><td><div style='columns:2'><table><td height=1800></table></div>",
    );
    let pages = sheets("20px", &columns);
    assert!(pages.len() < 8, "{}", pages.len());
}
