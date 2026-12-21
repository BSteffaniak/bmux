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
