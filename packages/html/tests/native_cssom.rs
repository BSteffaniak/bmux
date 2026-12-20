//! What scripts and hosts read back from the native backend matches browsers: computed values
//! are the page's (not the terminal's), used sizes are resolved, style attributes serialize
//! as CSSOM does, and geometry is unsnapped CSS px.

#![cfg(feature = "native")]

use bmux_html::HtmlEngine;
use bmux_html::models::{PagePolicy, Viewport};

fn computed(source: &str, id: &str, property: &str) -> Option<String> {
    let document = HtmlEngine::native()
        .load(source, None, PagePolicy::default())
        .unwrap();
    let _ = document.layout(Viewport::new(80, 24));
    let id = id.to_string();
    let property = property.to_string();
    document
        .with_page(move |hosted| {
            let mut page = hosted.page.borrow_mut();
            let node = page.element_by_id(&id)?;
            page.computed_property(node, &property)
        })
        .unwrap()
}

#[test]
fn width_and_height_compute_to_used_pixels() {
    let page =
        "<div id=a style=\"width:50%\">x</div><p id=b style=\"height:3em;width:123px\">y</p>";
    // 80 cells of 8px: 640px wide; body has its 8px margins.
    assert_eq!(computed(page, "a", "width").as_deref(), Some("312px"));
    assert_eq!(computed(page, "b", "width").as_deref(), Some("123px"));
    assert_eq!(computed(page, "b", "height").as_deref(), Some("48px"));
    // Non-replaced inline elements resolve to `auto` (CSSOM resolved values).
    let page = "<p>a <span id=s>bb</span></p><img id=i width=20 height=10>";
    assert_eq!(computed(page, "s", "width").as_deref(), Some("auto"));
    assert_eq!(computed(page, "s", "height").as_deref(), Some("auto"));
    assert_eq!(computed(page, "i", "width").as_deref(), Some("20px"));
}

#[test]
fn every_longhand_serializes() {
    let page = "<div id=d style=\"display:flex;left:5px;font-family:monospace;list-style-type:square;\
                justify-content:space-between;align-items:center;flex:2 1 30%;white-space:pre;\
                grid-template-columns:repeat(2, 1fr) 40px;clip:auto;z-index:3;line-height:normal;\
                transform:rotate(45deg);box-shadow:1px 2px 3px red;text-decoration:underline\">x</div>";
    for (property, expected) in [
        ("display", "flex"),
        ("left", "5px"),
        ("top", "auto"),
        ("font-family", "monospace"),
        ("list-style-type", "square"),
        ("justify-content", "space-between"),
        ("align-items", "center"),
        ("flex-grow", "2"),
        ("flex-shrink", "1"),
        ("flex-basis", "30%"),
        ("flex-direction", "row"),
        ("white-space-collapse", "preserve"),
        ("text-wrap-mode", "nowrap"),
        ("grid-template-columns", "repeat(2, 1fr) 40px"),
        ("z-index", "3"),
        ("line-height", "normal"),
        ("transform", "rotate(45deg)"),
        ("box-shadow", "rgb(255, 0, 0) 1px 2px 3px"),
        ("text-decoration-line", "underline"),
        ("text-decoration-color", "rgb(0, 0, 0)"),
        ("position", "static"),
        ("opacity", "1"),
        ("max-width", "none"),
        ("min-width", "auto"),
    ] {
        assert_eq!(
            computed(page, "d", property).as_deref(),
            Some(expected),
            "{property}"
        );
    }
}

#[test]
fn margins_resolve_to_used_pixels() {
    // 640px viewport, 8px body margins: 624px for the body's content; the div is 220px.
    let page = "<div id=c style=\"width:220px;margin:0 auto\">x</div><p id=p>y</p>";
    assert_eq!(computed(page, "c", "margin-left").as_deref(), Some("202px"));
    assert_eq!(
        computed(page, "c", "margin-right").as_deref(),
        Some("202px")
    );
    assert_eq!(computed(page, "c", "margin-top").as_deref(), Some("0px"));
    assert_eq!(computed(page, "p", "margin-top").as_deref(), Some("16px"));
}

#[test]
fn unstyled_text_computes_to_the_initial_color() {
    assert_eq!(
        computed("<p id=p>plain</p>", "p", "color").as_deref(),
        Some("rgb(0, 0, 0)")
    );
    assert_eq!(
        computed("<p id=p style=\"color:#ff0000\">red</p>", "p", "color").as_deref(),
        Some("rgb(255, 0, 0)")
    );
}

#[test]
fn inline_font_sizes_beat_the_user_agent_sheet() {
    assert_eq!(
        computed(
            "<h1 id=h style=\"font-size: 20px\">T</h1>",
            "h",
            "font-size"
        )
        .as_deref(),
        Some("20px")
    );
    assert_eq!(
        computed("<h1 id=h>T</h1>", "h", "font-size").as_deref(),
        Some("32px")
    );
}

#[cfg(feature = "quickjs")]
mod scripted {
    use super::*;

    fn load(source: &str) -> bmux_html::Document {
        let document = HtmlEngine::native()
            .load(source, None, PagePolicy::default())
            .unwrap();
        let _ = document.layout(Viewport::new(80, 24));
        document
    }

    #[test]
    fn style_attributes_serialize_like_cssom() {
        let document = load("<div id=d></div>");
        let text = document
            .evaluate(
                "const d = document.getElementById('d'); d.style.color = 'red'; \
                 d.style.setProperty('margin-left', '3px'); d.getAttribute('style')",
            )
            .unwrap();
        assert_eq!(text, "color: red; margin-left: 3px;");
        assert_eq!(
            document.evaluate("d.style.cssText").unwrap(),
            "color: red; margin-left: 3px;"
        );
    }

    #[test]
    fn script_geometry_is_unsnapped_css_pixels() {
        let document = load(
            "<div id=a style=\"margin-left:3px;width:13px;height:7px;border:1px solid\"></div>",
        );
        let rect = document
            .evaluate(
                "const r = document.getElementById('a').getBoundingClientRect(); \
                 [r.x, r.y, r.width, r.height].join(',')",
            )
            .unwrap();
        // Body margin 8px, then 3px; 13 + 2 borders wide, 7 + 2 tall.
        assert_eq!(rect, "11,8,15,9");
        assert_eq!(
            document
                .evaluate("getComputedStyle(document.getElementById('a')).width")
                .unwrap(),
            "13px"
        );
    }

    #[test]
    fn document_write_inserts_at_the_parser_position() {
        let document = load(
            "<body><p id=a>one</p><script>document.write('<p id=b>two</p>')</script>\
             <p id=c>three</p><script>window.seen = !!document.getElementById('c')</script></body>",
        );
        assert_eq!(
            document
                .evaluate(
                    "[...document.querySelectorAll('p')].map((p) => p.id).join(',') + ':' + seen"
                )
                .unwrap(),
            "a,b,c:true"
        );
        let text = document.layout(Viewport::new(40, 10));
        let rows: Vec<&str> = text.runs.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(rows, ["one", "two", "three"]);
    }

    #[test]
    fn parser_blocking_scripts_see_the_document_so_far() {
        let document = load(
            "<body><p id=a>a</p><script>window.early = !!document.getElementById('z')</script>\
             <p id=z>z</p></body>",
        );
        assert_eq!(document.evaluate("early").unwrap(), "false");
    }
}
