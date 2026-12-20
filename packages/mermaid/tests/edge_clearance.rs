//! Edges must not cut through nodes they do not connect.
//!
//! For every graph-shaped fixture (flowchart, class, state, ER), laid out in pixels, no
//! segment of an edge's route may cross the interior of a node other than its two ends.

use std::path::Path;

use bmux_mermaid::Metrics;
use bmux_mermaid::scene::{Point, Rect};

fn segment_hits(a: Point, b: Point, r: Rect) -> bool {
    // Liang–Barsky clip of the segment against the rectangle interior.
    let (mut t0, mut t1) = (0.0_f64, 1.0_f64);
    let d = Point::new(b.x - a.x, b.y - a.y);
    for (p, q) in [
        (-d.x, a.x - r.x),
        (d.x, r.right() - a.x),
        (-d.y, a.y - r.y),
        (d.y, r.bottom() - a.y),
    ] {
        if p.abs() < 1e-12 {
            if q <= 0.0 {
                return false;
            }
        } else {
            let t = q / p;
            if p < 0.0 {
                t0 = t0.max(t);
            } else {
                t1 = t1.min(t);
            }
        }
    }
    t1 - t0 > 1e-6
}

fn contains(r: Rect, p: Point, slack: f64) -> bool {
    p.x >= r.x - slack
        && p.x <= r.right() + slack
        && p.y >= r.y - slack
        && p.y <= r.bottom() + slack
}

#[test]
fn edges_do_not_cross_unrelated_nodes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut failures = Vec::new();
    for kind in ["flowchart", "class", "state", "er"] {
        let mut files: Vec<_> = std::fs::read_dir(root.join(kind))
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "mmd"))
            .collect();
        files.sort();
        for file in files {
            let source = std::fs::read_to_string(&file).unwrap();
            let scene = bmux_mermaid::parse(&source)
                .unwrap()
                .layout(&Metrics::pixels());
            let nodes: Vec<Rect> = scene.nodes().map(|n| n.rect).collect();
            for edge in scene.edges() {
                let (Some(&first), Some(&last)) = (edge.points.first(), edge.points.last()) else {
                    continue;
                };
                for (index, rect) in nodes.iter().enumerate() {
                    if contains(*rect, first, 2.0) || contains(*rect, last, 2.0) {
                        continue;
                    }
                    let inner = Rect::new(
                        rect.x + 2.0,
                        rect.y + 2.0,
                        rect.width - 4.0,
                        rect.height - 4.0,
                    );
                    if inner.width <= 0.0 || inner.height <= 0.0 {
                        continue;
                    }
                    if edge
                        .points
                        .windows(2)
                        .any(|w| segment_hits(w[0], w[1], inner))
                    {
                        failures.push(format!(
                            "{}: edge {} crosses node #{index}",
                            file.file_name().unwrap().to_string_lossy(),
                            edge.id
                        ));
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} crossings:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
