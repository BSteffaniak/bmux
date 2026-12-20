//! Malformed and hostile input never panics and stays within the limits.

use bmux_svg::{Error, Options, Pixmap, Transform, Tree, render};

fn draw(svg: &str) -> Option<Pixmap> {
    let tree = Tree::from_str(svg, &Options::default()).ok()?;
    let mut pixmap = Pixmap::new(32, 32);
    render(&tree, Transform::IDENTITY, &mut pixmap);
    Some(pixmap)
}

#[test]
fn deep_nesting_is_bounded() {
    let deep = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">{}<rect width="9" height="9"/>{}</svg>"#,
        "<g opacity='0.99'>".repeat(120),
        "</g>".repeat(120)
    );
    assert!(draw(&deep).is_some());
    let too_deep = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg">{}{}</svg>"#,
        "<g>".repeat(5000),
        "</g>".repeat(5000)
    );
    assert!(Tree::from_str(&too_deep, &Options::default()).is_err());
}

#[test]
fn use_cycles_and_bombs_terminate() {
    let cycle = r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
        <g id="a"><use href="#b"/></g><g id="b"><use href="#a"/><rect width="5" height="5"/></g>
        <use id="self" href="#self"/></svg>"##;
    assert!(draw(cycle).is_some());
    let mut bomb = String::from(
        r#"<svg xmlns="http://www.w3.org/2000/svg"><defs><rect id="l0" width="1" height="1"/>"#,
    );
    for i in 1..30 {
        bomb.push_str(&format!(
            r##"<g id="l{i}"><use href="#l{p}"/><use href="#l{p}"/></g>"##,
            p = i - 1
        ));
    }
    bomb.push_str(r##"</defs><use href="#l29"/></svg>"##);
    assert_eq!(
        Tree::from_str(&bomb, &Options::default()).unwrap_err(),
        Error::ElementsLimitReached
    );
}

#[test]
fn malformed_values_do_not_panic() {
    let svgs = [
        r#"<svg xmlns="http://www.w3.org/2000/svg"><path d="M 10 10 L nan 5 A 1e39 1e39 0 1 1 5 5 Z"/></svg>"#,
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 0 0"><rect width="-1" height="1e38"/></svg>"#,
        r#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="10" height="10" transform="scale(0)" stroke-dasharray="0 0" stroke="red"/></svg>"#,
        r#"<svg xmlns="http://www.w3.org/2000/svg"><circle r="1e30" stroke-width="1e30" stroke="red"/></svg>"#,
        r##"<svg xmlns="http://www.w3.org/2000/svg"><filter id="f"><feGaussianBlur stdDeviation="1e9"/></filter><rect width="10" height="10" filter="url(#f)"/></svg>"##,
        r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="data:image/png;base64,iVBORw0KGgo=" width="10" height="10"/></svg>"#,
        r#"<svg xmlns="http://www.w3.org/2000/svg"><polyline points="1 2 3"/><text>no fonts</text></svg>"#,
        r##"<svg xmlns="http://www.w3.org/2000/svg"><linearGradient id="g" href="#g"/><rect width="9" height="9" fill="url(#g) red"/></svg>"##,
        r##"<svg xmlns="http://www.w3.org/2000/svg"><clipPath id="c" clip-path="url(#c)"><rect width="1" height="1"/></clipPath><rect clip-path="url(#c)" width="9" height="9"/></svg>"##,
        r##"<svg xmlns="http://www.w3.org/2000/svg"><mask id="m"><rect mask="url(#m)" width="9" height="9"/></mask><rect mask="url(#m)" width="9" height="9"/></svg>"##,
        r##"<svg xmlns="http://www.w3.org/2000/svg"><pattern id="p" width="1" height="1"><rect width="9" height="9" fill="url(#p)"/></pattern><rect fill="url(#p)" width="9" height="9"/></svg>"##,
    ];
    for svg in svgs {
        let _ = draw(svg);
    }
    for bad in [
        "",
        "<svg",
        "<html/>",
        "<svg xmlns='http://www.w3.org/2000/svg' width='0'/>",
    ] {
        assert!(Tree::from_str(bad, &Options::default()).is_err(), "{bad}");
    }
}

#[test]
fn rendering_is_deterministic() {
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
        <defs><radialGradient id="g"><stop offset="0" stop-color="red"/><stop offset="1" stop-color="blue"/></radialGradient>
        <filter id="f"><feGaussianBlur stdDeviation="2"/></filter></defs>
        <circle cx="16" cy="16" r="12" fill="url(#g)" filter="url(#f)" stroke="black" stroke-dasharray="3 1"/></svg>"##;
    let a = draw(svg).unwrap();
    let b = draw(svg).unwrap();
    assert_eq!(a, b);
}
