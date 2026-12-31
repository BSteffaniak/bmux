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

/// Sizes that hang neither on the font nor on the body's margin (which is not shown) are the
/// same in the layout that is shown as in the one for scripts, and reading them there makes no other.
#[test]
fn sizes_can_be_read_as_laid_out() {
    const PAGE: &str = "<body style=margin:0><div id=a style='width:50%;margin-left:10%'></div>\
        <div id=hidden style='position:absolute;width:1px;height:1px;overflow:hidden'>text</div>\
        <a id=skip style='position:absolute;left:-999px;top:3px;width:40px;height:9px'>skip</a>\
        <div id=box style='box-sizing:border-box;width:90px;height:20px;padding:5px'></div>\
        <p>a <span id=inline>b</span></p><p id=gone style='display:none;width:7px'>c</p>";
    let document = HtmlEngine::native()
        .load(PAGE, None, PagePolicy::default())
        .unwrap();
    let _ = document.layout(Viewport::new(80, 24));
    let read = |id: &'static str, as_laid_out: bool| {
        document
            .with_page(move |hosted| {
                let mut page = hosted.page.borrow_mut();
                let node = page.element_by_id(id).unwrap();
                let properties = ["width", "height", "margin-left", "color"].map(|name| {
                    if as_laid_out {
                        page.property_as_laid_out(node, name).unwrap()
                    } else {
                        page.computed_property(node, name).unwrap()
                    }
                });
                let rect = if as_laid_out {
                    page.node_rect_px_as_laid_out(node)
                } else {
                    page.node_rect_px(node)
                };
                (properties, rect)
            })
            .unwrap()
    };
    let (properties, _) = read("a", true);
    assert_eq!(properties[..3], ["320px", "0px", "64px"]);
    assert_eq!(read("hidden", true).0[..2], ["1px", "1px"]);
    assert_eq!(read("skip", true).1, Some([-999.0, 3.0, 40.0, 9.0]));
    assert_eq!(read("box", true).0[..2], ["90px", "20px"]);
    assert_eq!(read("inline", true).0[..2], ["auto", "auto"]);
    assert_eq!(read("gone", true), (read("gone", false).0, None));
    for id in ["a", "hidden", "skip", "box"] {
        assert_eq!(read(id, true).0, read(id, false).0, "{id}");
    }
    assert_eq!(read("skip", true).1, read("skip", false).1);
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

#[cfg(any(feature = "bmux_js", feature = "quickjs"))]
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
    fn scripts_ask_what_stylesheets_do() {
        let document = load("<p>x</p>");
        // 80 cells of 8px.
        for (query, matches) in [
            ("(width > 600px)", true),
            ("(600px <= width < 640px)", false),
            ("(min-width: 40em) and (hover)", true),
            ("not all and (min-width: 600px)", false),
            ("(max-width: 100px) or (orientation: landscape)", true),
            ("print, (min-width: 1px)", true),
            ("print", false),
            ("(unheard-of: 1)", false),
            ("", true),
        ] {
            let asked = document.evaluate(&format!("matchMedia('{query}').matches"));
            assert_eq!(asked.unwrap(), matches.to_string(), "{query}");
        }
        for (arguments, supported) in [
            ("'display', 'grid'", true),
            ("'display', 'flexbox'", false),
            ("'--x', '1'", true),
            ("'', 'grid'", false),
            ("'display: grid'", true),
            ("'(display: grid) and (gap: 1px)'", true),
            ("'selector(:has(a))'", true),
            ("'selector(:unheard-of)'", false),
        ] {
            let asked = document.evaluate(&format!("CSS.supports({arguments})"));
            assert_eq!(asked.unwrap(), supported.to_string(), "{arguments}");
        }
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

#[test]
fn monospace_text_takes_the_monospace_default_size() {
    let page = "<p id=p>a <code id=c>b</code></p><pre id=pre>x<code id=pc>y</code><span id=s \
                style=\"font-family:serif\">z</span></pre><div style=\"font-size:20px\">\
                <code id=big>w</code></div>";
    assert_eq!(computed(page, "p", "font-size").as_deref(), Some("16px"));
    assert_eq!(computed(page, "c", "font-size").as_deref(), Some("13px"));
    assert_eq!(computed(page, "pre", "font-size").as_deref(), Some("13px"));
    assert_eq!(computed(page, "pc", "font-size").as_deref(), Some("13px"));
    assert_eq!(computed(page, "s", "font-size").as_deref(), Some("16px"));
    assert_eq!(computed(page, "big", "font-size").as_deref(), Some("20px"));
}

#[test]
fn user_agent_defaults_match_current_browsers() {
    let page = "<article><section><h1 id=h>Title</h1></section></article>\
                <input id=i><textarea id=t></textarea><button id=b>B</button>\
                <select id=s><option id=o>One</option></select>\
                <input id=c type=checkbox><input id=r type=radio>\
                <table id=table border=1><tr><td id=td>x</td></tr></table>";
    assert_eq!(computed(page, "h", "font-size").as_deref(), Some("32px"));
    assert_eq!(
        computed(page, "i", "background-color").as_deref(),
        Some("rgb(255, 255, 255)")
    );
    assert_eq!(
        computed(page, "t", "background-color").as_deref(),
        Some("rgb(255, 255, 255)")
    );
    assert_eq!(
        computed(page, "b", "background-color").as_deref(),
        Some("rgb(239, 239, 239)")
    );
    assert_eq!(
        computed(page, "s", "background-color").as_deref(),
        Some("rgb(239, 239, 239)")
    );
    assert_eq!(computed(page, "o", "display").as_deref(), Some("block"));
    for id in ["c", "r"] {
        assert_eq!(computed(page, id, "margin-top").as_deref(), Some("3px"));
        assert_eq!(computed(page, id, "margin-right").as_deref(), Some("3px"));
        assert_eq!(computed(page, id, "margin-bottom").as_deref(), Some("0px"));
        assert_eq!(computed(page, id, "margin-left").as_deref(), Some("5px"));
    }
    // The terminal's cell sheet (one-cell table grids, no outlines) stays out of computed
    // values.
    assert_eq!(
        computed(page, "table", "border-spacing").as_deref(),
        Some("2px 2px")
    );
    assert_eq!(
        computed(page, "table", "border-collapse").as_deref(),
        Some("separate")
    );
    assert_eq!(computed(page, "i", "outline-width").as_deref(), Some("0px"));
}

fn rect_px(source: &str, id: &str) -> [f64; 4] {
    let document = HtmlEngine::native()
        .load(source, None, PagePolicy::default())
        .unwrap();
    let _ = document.layout(Viewport::new(80, 24));
    let id = id.to_string();
    document
        .with_page(move |hosted| {
            let page = hosted.page.borrow();
            let node = page.element_by_id(&id).expect("element");
            page.node_rect_px(node).expect("rect")
        })
        .unwrap()
}

#[test]
fn script_geometry_uses_real_font_metrics() {
    // `line-height: normal` follows the font's ascent, descent and line gap (browsers give
    // 18px or so for 16px text), not the font size.
    let height = rect_px("<p id=p>x</p>", "p")[3];
    assert!(height > 16.5 && height < 24.0, "{height}");
    // Proportional advances: narrow and wide letters differ.
    let page = "<span id=i>iiiiiiii</span><br><span id=m>MMMMMMMM</span>";
    let (narrow, wide) = (rect_px(page, "i")[2], rect_px(page, "m")[2]);
    assert!(narrow * 2.0 < wide, "{narrow} {wide}");
    // Monospace text has equal advances.
    let page = "<code id=i>iiii</code><br><code id=m>MMMM</code>";
    let (narrow, wide) = (rect_px(page, "i")[2], rect_px(page, "m")[2]);
    assert!((narrow - wide).abs() < 0.5, "{narrow} {wide}");
}

#[test]
fn media_queries_see_the_viewport_on_the_first_layout() {
    // 120 columns of 8px are 960px wide: the narrow-screen rule must not apply, from the
    // first layout on.
    let source = "<style>@media (max-width: 700px) { #wide { display: none } }</style>\
        <p id=wide>wide screens</p>";
    let document = HtmlEngine::native()
        .load(source, None, PagePolicy::default())
        .unwrap();
    let first = document.layout(Viewport::new(120, 24));
    assert!(
        first
            .runs
            .iter()
            .any(|run| run.text.contains("wide screens"))
    );
    let second = document.layout(Viewport::new(120, 24));
    assert_eq!(first.runs, second.runs);
    // And a narrow viewport hides it.
    let narrow = document.layout(Viewport::new(60, 24));
    assert!(
        !narrow
            .runs
            .iter()
            .any(|run| run.text.contains("wide screens"))
    );
}
