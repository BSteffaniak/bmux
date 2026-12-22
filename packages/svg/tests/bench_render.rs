//! SVG rendering times, for `scripts/bench-kernels.sh`. Rates count the picture's bytes.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use bmux_cpu_dispatch::testing::{report_header, report_throughput};
use bmux_svg::{Options, Pixmap, Transform, Tree, render};

const DEFS: &str = r##"<defs>
    <linearGradient id="linear" x2="0.8" y2="1"><stop stop-color="#f40"/><stop offset="1" stop-color="#04f" stop-opacity=".5"/></linearGradient>
    <pattern id="pattern" width="23" height="19" patternUnits="userSpaceOnUse"><circle cx="9" cy="9" r="8" fill="#291"/></pattern>
    <filter id="blur"><feGaussianBlur stdDeviation="6"/></filter>
    <filter id="small-blur"><feGaussianBlur stdDeviation="1.4"/></filter>
    <filter id="colors"><feColorMatrix type="hueRotate" values="90"/></filter>
</defs>"##;

#[test]
#[ignore = "benchmark"]
fn bench_kernels() {
    report_header();
    let ellipse = |attributes: &str| {
        format!(r#"<ellipse cx="500" cy="300" rx="480" ry="290" {attributes}/>"#)
    };
    for (label, content) in [
        ("linear gradient", ellipse(r#"fill="url(#linear)""#)),
        ("pattern", ellipse(r#"fill="url(#pattern)""#)),
        (
            "group opacity",
            format!(
                r#"<g opacity=".5">{}<path d="M0 0h9v9z"/></g>"#,
                ellipse(r##"fill="#246""##)
            ),
        ),
        (
            "blend multiply",
            ellipse(r##"fill="#246" style="mix-blend-mode:multiply""##),
        ),
        ("blur 6", ellipse(r##"fill="#246" filter="url(#blur)""##)),
        (
            "blur 1.4",
            ellipse(r##"fill="#246" filter="url(#small-blur)""##),
        ),
        (
            "color matrix",
            ellipse(r##"fill="#246" filter="url(#colors)""##),
        ),
    ] {
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="1000" height="600">{DEFS}{content}</svg>"#
        );
        let tree = Tree::from_data(svg.as_bytes(), &Options::default()).unwrap();
        let mut pixmap = Pixmap::new(1000, 600);
        pixmap.data.fill(255);
        report_throughput(&format!("SVG {label}, 1000x600"), pixmap.data.len(), || {
            render(&tree, Transform::IDENTITY, &mut pixmap);
        });
    }
}
