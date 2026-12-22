//! Rendering is the same with every SIMD level: paints, images, blending, masks and filters.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use bmux_cpu_dispatch::testing::for_each_tier;
use bmux_svg::{Options, Pixmap, Transform, Tree, render};

const PAINTS: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="120" height="120">
  <defs>
    <linearGradient id="l" x2="0.7" y2="1" spreadMethod="reflect"><stop offset=".1" stop-color="#f50"/><stop offset=".6" stop-color="#08c" stop-opacity=".4"/></linearGradient>
    <radialGradient id="r" fx=".3" fy=".4" color-interpolation="linearRGB"><stop offset="0" stop-color="#fff"/><stop offset="1" stop-color="#306"/></radialGradient>
    <pattern id="p" width="13" height="9" patternUnits="userSpaceOnUse" patternTransform="rotate(20)"><path d="M0 0L9 5L2 8z" fill="#291"/></pattern>
    <mask id="m"><rect width="120" height="120" fill="url(#l)"/></mask>
    <clipPath id="c"><circle cx="60" cy="60" r="52"/></clipPath>
  </defs>
  <rect width="120" height="70" fill="url(#l)"/>
  <circle cx="70" cy="70" r="44.5" fill="url(#r)" opacity=".8"/>
  <path d="M4 100C40 -40 90 160 118 9" fill="none" stroke="url(#p)" stroke-width="17"/>
  <g mask="url(#m)" clip-path="url(#c)"><rect x="9" y="30.5" width="100" height="60" fill="url(#p)"/></g>
</svg>"##;

const BLEND_MODES: [&str; 16] = [
    "normal",
    "multiply",
    "screen",
    "overlay",
    "darken",
    "lighten",
    "color-dodge",
    "color-burn",
    "hard-light",
    "soft-light",
    "difference",
    "exclusion",
    "hue",
    "saturation",
    "color",
    "luminosity",
];

const FILTERS: [&str; 14] = [
    r#"<feGaussianBlur stdDeviation="0.8 1.6"/>"#,
    r#"<feGaussianBlur stdDeviation="2.4 7"/>"#,
    r##"<feDropShadow dx="4" dy="-3" stdDeviation="2" flood-color="#a05"/>"##,
    r#"<feColorMatrix type="saturate" values=".3"/>"#,
    r#"<feColorMatrix type="hueRotate" values="140"/>"#,
    r#"<feColorMatrix type="luminanceToAlpha"/>"#,
    r#"<feComponentTransfer><feFuncR type="gamma" amplitude="1.2" exponent="2.1"/><feFuncG type="table" tableValues="0 .9 .3 1"/><feFuncB type="discrete" tableValues="0 .5 1"/><feFuncA type="linear" slope=".7"/></feComponentTransfer>"#,
    r#"<feOffset dx="9" dy="6" result="o"/><feComposite in="SourceGraphic" in2="o" operator="over"/>"#,
    r#"<feOffset dx="9" dy="6" result="o"/><feComposite in="SourceGraphic" in2="o" operator="in"/>"#,
    r#"<feOffset dx="9" dy="6" result="o"/><feComposite in="SourceGraphic" in2="o" operator="out"/>"#,
    r#"<feOffset dx="9" dy="6" result="o"/><feComposite in="SourceGraphic" in2="o" operator="atop"/>"#,
    r#"<feOffset dx="9" dy="6" result="o"/><feComposite in="SourceGraphic" in2="o" operator="xor"/>"#,
    r#"<feOffset dx="9" dy="6" result="o"/><feComposite in="SourceGraphic" in2="o" operator="arithmetic" k1=".4" k2=".6" k3=".5" k4="-.05"/>"#,
    r#"<feOffset dx="9" dy="6" result="o"/><feMerge><feMergeNode in="o"/><feMergeNode in="SourceGraphic"/></feMerge>"#,
];

fn shapes(attributes: &str, defs: &str) -> String {
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><defs>{defs}<linearGradient id="g"><stop stop-color="#e30"/><stop offset="1" stop-color="#3cf" stop-opacity=".5"/></linearGradient></defs>
        <rect width="80" height="90" fill="url(#g)"/><g {attributes}><circle cx="55" cy="50" r="38" fill="url(#g)"/><path d="M10 80L50 10L90 95z" fill="#4a2" fill-opacity=".7"/></g></svg>"##
    )
}

fn documents() -> Vec<String> {
    let mut out = vec![PAINTS.to_owned()];
    out.extend(BLEND_MODES.map(|mode| {
        shapes(
            &format!(r#"style="mix-blend-mode:{mode}" opacity=".9""#),
            "",
        )
    }));
    out.extend(FILTERS.map(|filter| {
        shapes(
            r#"filter="url(#f)""#,
            &format!(r#"<filter id="f">{filter}</filter>"#),
        )
    }));
    out
}

#[test]
fn every_tier_renders_alike() {
    let trees: Vec<_> = documents()
        .into_iter()
        .map(|svg| {
            (
                Tree::from_data(svg.as_bytes(), &Options::default()).unwrap(),
                svg,
            )
        })
        .collect();
    let mut first: Option<Vec<Vec<u8>>> = None;
    for_each_tier(|tier| {
        let images: Vec<Vec<u8>> = trees
            .iter()
            .map(|(tree, _)| {
                let mut pixmap = Pixmap::new(143, 131);
                render(tree, Transform::scale(1.37, 1.21), &mut pixmap);
                pixmap.data
            })
            .collect();
        let first = first.get_or_insert_with(|| images.clone());
        for (((_, svg), expected), actual) in trees.iter().zip(&*first).zip(&images) {
            assert!(expected.iter().any(|&v| v != 0), "nothing drawn: {svg}");
            assert!(expected == actual, "{tier}: {svg}");
        }
    });
}
