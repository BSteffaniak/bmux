//! Real charting and diagram libraries run unmodified against every enabled
//! DOM backend (the conformance corpus): Chart.js draws a responsive canvas,
//! D3 builds an SVG chart with axes, and Mermaid lays out a flowchart.
//! Bundles are the exact npm releases in `tests/libraries/`.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

use std::sync::Arc;
use std::time::{Duration, Instant};

use bmux_html::models::{IslandKind, IslandSource, PagePolicy, PixelSize, Viewport};
use bmux_html::{AssetRequest, HtmlEngine};

pub(crate) const LIBRARIES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/libraries");

pub(crate) fn libraries(request: &AssetRequest) -> Option<Vec<u8>> {
    let name = request.relative_path.as_deref()?;
    let file = match name {
        "chart.js" => "chart-4.4.1.umd.js",
        "d3.js" => "d3-7.9.0.min.js",
        "mermaid.js" => "mermaid-10.9.1.min.js",
        _ => return None,
    };
    std::fs::read(format!("{LIBRARIES}/{file}")).ok()
}

/// The page policy for the library suites: these check what the libraries draw, not how fast, so
/// a turn may run far longer than the default (a debug build evaluating mermaid on a loaded
/// machine can exceed the default 10 s budget, which would cut the render short).
pub(crate) fn library_policy() -> PagePolicy {
    let mut policy = PagePolicy::default();
    policy.limits.script_turn_ms = 300_000;
    policy
}

pub(crate) fn run_frames(document: &bmux_html::Document, frames: u64) {
    for frame in 1..=frames {
        document.tick(Duration::from_millis(frame * 16)).unwrap();
    }
}

pub(crate) fn eval(document: &bmux_html::Document, source: &str) -> String {
    document.evaluate(source).expect("evaluate")
}

pub(crate) const CHART: &str = r#"<!doctype html><html><body>
<div id="wrap"><canvas id="c"></canvas></div>
<script src="chart.js"></script>
<script>
  window.chart = new Chart(document.getElementById('c'), {
    type: 'bar',
    data: { labels: ['Red', 'Blue', 'Yellow', 'Green', 'Purple', 'Orange'],
            datasets: [{ label: 'Votes', data: [12, 19, 3, 5, 2, 3], borderWidth: 1 },
                       { type: 'line', label: 'Trend', data: [5, 9, 7, 6, 4, 8] }] },
    options: { scales: { y: { beginAtZero: true } } }
  });
</script></body></html>"#;

pub(crate) const D3: &str = r#"<!doctype html><html><body>
<div id="chart"></div>
<script src="d3.js"></script>
<script>
  const data = [4, 8, 15, 16, 23, 42];
  const svg = d3.select('#chart').append('svg').attr('width', 320).attr('height', 160);
  const x = d3.scaleBand().domain(data.map((d, i) => i)).range([30, 310]).padding(0.1);
  const y = d3.scaleLinear().domain([0, 42]).range([130, 10]);
  svg.append('g').selectAll('rect').data(data).join('rect')
    .attr('x', (d, i) => x(i)).attr('y', (d) => y(d)).attr('width', x.bandwidth())
    .attr('height', (d) => 130 - y(d)).attr('fill', 'steelblue');
  svg.append('g').attr('transform', 'translate(30,0)').call(d3.axisLeft(y).ticks(5));
  svg.append('g').attr('transform', 'translate(0,130)').call(d3.axisBottom(x));
  window.measured = 0;
  svg.selectAll('text').each(function () { measured += this.getComputedTextLength(); });
  svg.selectAll('rect').transition().duration(200).attr('fill', 'orange');
</script></body></html>"#;

pub(crate) const MERMAID: &str = r#"<!doctype html><html><body>
<div id="out"></div>
<script src="mermaid.js"></script>
<script>
  mermaid.initialize({ startOnLoad: false });
  mermaid.render('flow', 'graph TD; A[Start here]-->B{Decide}; B-->C[Done];')
    .then((r) => { document.getElementById('out').innerHTML = r.svg; window.rendered = true; })
    .catch((e) => { window.failure = String(e) + ' ' + String(e && e.stack); });
</script></body></html>"#;

macro_rules! library_suite {
    // `$margin`: the body margin scripts see on each side, in px (the native backend reports
    // browser geometry, with the default 8px margin; the others lay out the terminal's).
    ($name:ident, $engine:expr, $margin:expr) => {
        mod $name {
            use super::*;

            const MARGIN: u32 = $margin;

            fn load(source: &str) -> bmux_html::Document {
                $engine
                    .with_resolver(Arc::new(libraries))
                    .load(source, Some("https://pages.local/"), library_policy())
                    .expect("load")
            }

            #[test]
            fn chart_js_draws_a_responsive_canvas() {
                let document = load(CHART);
                let wide = Viewport::new(100, 40);
                let _ = document.layout(wide);
                assert!(document.scripts_running().unwrap(), "{:?}", document.take_console());
                run_frames(&document, 90);
                let snapshot = document.layout(wide);
                let island = snapshot
                    .islands
                    .iter()
                    .find(|island| island.kind == IslandKind::Canvas)
                    .expect("canvas island");
                assert_eq!(island.source, IslandSource::Lazy, "{:?}", document.take_console());
                let size = island.intrinsic.expect("canvas size");
                assert_eq!(size.width, 800 - 2 * MARGIN, "{size:?}");
                assert_eq!(eval(&document, "chart.width"), (800 - 2 * MARGIN).to_string());
                let pixels = document.rasterize(island.id, size).unwrap();
                let painted = pixels.rgba.chunks(4).filter(|p| p[3] > 0).count();
                assert!(painted > 2000, "only {painted} painted pixels");
                // Colored bars and dark label text are both drawn.
                assert!(pixels.rgba.chunks(4).any(|p| p[3] > 200 && p[2] > 150 && p[0] < 120), "no blue bars");
                // Narrowing the viewport resizes the chart.
                let narrow = Viewport::new(50, 40);
                let _ = document.layout(narrow);
                run_frames(&document, 30);
                let snapshot = document.layout(narrow);
                let island = snapshot
                    .islands
                    .iter()
                    .find(|island| island.kind == IslandKind::Canvas)
                    .unwrap();
                assert_eq!(island.intrinsic.map(|s| s.width), Some(400 - 2 * MARGIN));
                assert_eq!(island.rect.width, (400 - 2 * MARGIN) / 8);
                let errors: Vec<_> = document
                    .take_console()
                    .unwrap()
                    .into_iter()
                    .filter(|m| m.level == bmux_html::models::ConsoleLevel::Error)
                    .collect();
                assert!(errors.is_empty(), "{errors:?}");
            }

            #[test]
            fn d3_builds_an_svg_chart_with_axes() {
                let document = load(D3);
                run_frames(&document, 20);
                assert_eq!(eval(&document, "document.querySelectorAll('#chart rect').length"), "6");
                let ticks: u32 = eval(&document, "document.querySelectorAll('#chart g.tick').length").parse().unwrap();
                assert!(ticks >= 10, "{ticks} ticks");
                let measured: f64 = eval(&document, "measured").parse().unwrap();
                assert!(measured > 50.0, "{measured}");
                assert_eq!(eval(&document, "document.querySelector('#chart rect').getAttribute('fill')"), "rgb(255, 165, 0)");
                let snapshot = document.layout(Viewport::new(80, 30));
                let island = snapshot
                    .islands
                    .iter()
                    .find(|island| island.kind == IslandKind::Svg)
                    .expect("svg island");
                assert_eq!(island.source, IslandSource::Lazy);
                assert_eq!(island.intrinsic, Some(PixelSize::new(320, 160)));
                let pixels = document.rasterize(island.id, PixelSize::new(320, 160)).unwrap();
                assert!(pixels.rgba.chunks(4).any(|p| p[3] > 0));
            }

            #[test]
            fn mermaid_flowchart_nodes_have_measured_sizes() {
                let started = Instant::now();
                let document = load(MERMAID);
                let _ = document.layout(Viewport::new(80, 40));
                let first = started.elapsed();
                run_frames(&document, 10);
                assert_eq!(
                    eval(&document, "String(window.rendered || window.failure)"),
                    "true"
                );
                // Node shapes are sized from their measured labels, so the
                // three stacked nodes give the diagram a real extent.
                let shapes = eval(&document, "Array.from(document.querySelectorAll('#out .node rect')).map((n) => n.getAttribute('width')).filter(Boolean).join(',')");
                let widths: Vec<f64> = shapes.split(',').filter_map(|w| w.parse().ok()).collect();
                assert!(widths.len() >= 2 && widths.iter().all(|w| *w > 40.0), "{shapes}");
                let view_box = eval(&document, "document.querySelector('#out svg').getAttribute('viewBox')");
                let extent: Vec<f64> = view_box.split(' ').filter_map(|v| v.parse().ok()).collect();
                assert!(extent.len() == 4 && extent[2] > 80.0 && extent[3] > 200.0, "{view_box}");
                let snapshot = document.layout(Viewport::new(80, 40));
                let island = snapshot
                    .islands
                    .iter()
                    .find(|island| island.kind == IslandKind::Svg)
                    .expect("svg island");
                let size = island.intrinsic.expect("diagram size");
                let pixels = document.rasterize(island.id, size).unwrap();
                assert!(pixels.rgba.chunks(4).any(|p| p[3] > 0));
                // The second load evaluates cached bytecode.
                let again = Instant::now();
                let _ = load(MERMAID).layout(Viewport::new(80, 40));
                eprintln!("mermaid load: first {first:?}, cached {:?}", again.elapsed());
            }
        }
    };
}

#[cfg(feature = "simulator")]
library_suite!(simulator, HtmlEngine::simulator(), 0);

#[cfg(feature = "native")]
library_suite!(native, HtmlEngine::native(), 8);
