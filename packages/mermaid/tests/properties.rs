//! Property tests: the layered layout never panics, produces finite coordinates, never
//! overlaps nodes, and boxes clusters around exactly their members; whole-pipeline renders of
//! generated flowcharts never panic and never overlap nodes.

use bmux_arrange::Flow;
use bmux_arrange::layered::{
    Cluster as LayoutCluster, Edge as LayoutEdge, Graph as LayoutGraph, Node as LayoutNode,
    Options as LayoutOptions, layout,
};
use bmux_mermaid::scene::{Point, Rect};
use bmux_mermaid::{CellOptions, Metrics, SvgOptions};
use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed};

fn config(cases: u32) -> Config {
    Config {
        cases,
        rng_seed: RngSeed::Fixed(0x006d_6572_6d61_6964),
        failure_persistence: None,
        ..Config::default()
    }
}

#[derive(Debug, Clone)]
struct Case {
    graph: LayoutGraph,
    flow: Flow,
}

fn case() -> impl Strategy<Value = Case> {
    (1usize..20, 0usize..4)
        .prop_flat_map(|(n, clusters)| {
            (
                prop::collection::vec(
                    (
                        4.0f64..80.0,
                        4.0f64..40.0,
                        prop::option::of(0..clusters.max(1)),
                    ),
                    n,
                ),
                prop::collection::vec(
                    (
                        0..n,
                        0..n,
                        1usize..3,
                        prop::option::of((4.0f64..40.0, 4.0f64..20.0)),
                    ),
                    0..(n * 2 + 2),
                ),
                prop::collection::vec(prop::option::of(0usize..4), clusters),
                0u8..4,
            )
        })
        .prop_map(|(nodes, edges, parents, direction)| {
            let cluster_count = parents.len();
            let clusters = parents
                .iter()
                .enumerate()
                .map(|(i, parent)| LayoutCluster {
                    parent: parent.filter(|&p| p < i),
                    title_width: 0.0,
                    title_height: 0.0,
                })
                .collect();
            let nodes = nodes
                .into_iter()
                .map(|(width, height, cluster)| LayoutNode {
                    width,
                    height,
                    cluster: cluster.filter(|&c| c < cluster_count),
                })
                .collect();
            let edges = edges
                .into_iter()
                .map(|(from, to, min_len, label)| LayoutEdge {
                    from,
                    to,
                    min_len,
                    weight: 1.0,
                    label,
                })
                .collect();
            let flow = match direction {
                0 => Flow::TopToBottom,
                1 => Flow::BottomToTop,
                2 => Flow::LeftToRight,
                _ => Flow::RightToLeft,
            };
            Case {
                graph: LayoutGraph {
                    nodes,
                    edges,
                    clusters,
                },
                flow,
            }
        })
}

fn in_cluster(graph: &LayoutGraph, node: usize, cluster: usize) -> bool {
    let mut current = graph.nodes[node].cluster;
    let mut guard = 0;
    while let Some(c) = current {
        if c == cluster {
            return true;
        }
        current = graph.clusters[c].parent;
        guard += 1;
        if guard > graph.clusters.len() {
            break;
        }
    }
    false
}

proptest! {
    #![proptest_config(config(256))]

    #[test]
    fn layered_layout_invariants(case in case()) {
        let options = LayoutOptions { flow: case.flow, ..LayoutOptions::default() };
        let result = layout(&case.graph, &options);
        prop_assert_eq!(result.nodes.len(), case.graph.nodes.len());
        prop_assert_eq!(result.edges.len(), case.graph.edges.len());
        let rects: Vec<Rect> = case
            .graph
            .nodes
            .iter()
            .zip(&result.nodes)
            .map(|(node, &(x, y))| Rect::centered(Point::new(x, y), node.width, node.height))
            .collect();
        for rect in &rects {
            prop_assert!(rect.x.is_finite() && rect.y.is_finite());
            prop_assert!(rect.x >= -1e-6 && rect.y >= -1e-6);
            prop_assert!(rect.right() <= result.width + 1e-6 && rect.bottom() <= result.height + 1e-6);
        }
        // No two nodes overlap, in particular none within a layer.
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                prop_assert!(!rects[i].overlaps(&rects[j]), "nodes {} and {} overlap: {:?} {:?}", i, j, rects[i], rects[j]);
            }
        }
        // Real nodes sit on even layers; nodes in one layer are ordered without overlap.
        for (i, layer) in result.layers.iter().enumerate() {
            prop_assert!(layer % 2 == 0, "node {} on odd layer {}", i, layer);
        }
        // Clusters contain their members and exclude everything else.
        for (c, rect) in result.clusters.iter().enumerate() {
            let rect = &Rect::new(rect.min_x, rect.min_y, rect.width(), rect.height());
            let has_members = (0..rects.len()).any(|v| in_cluster(&case.graph, v, c));
            if !has_members {
                continue;
            }
            for (v, node_rect) in rects.iter().enumerate() {
                let inside = node_rect.x >= rect.x - 1e-6
                    && node_rect.right() <= rect.right() + 1e-6
                    && node_rect.y >= rect.y - 1e-6
                    && node_rect.bottom() <= rect.bottom() + 1e-6;
                if in_cluster(&case.graph, v, c) {
                    prop_assert!(inside, "member {} outside cluster {}: {:?} vs {:?}", v, c, node_rect, rect);
                } else {
                    prop_assert!(!node_rect.overlaps(rect), "non-member {} overlaps cluster {}: {:?} vs {:?}", v, c, node_rect, rect);
                }
            }
        }
        for edge in &result.edges {
            for point in &edge.points {
                prop_assert!(point.0.is_finite() && point.1.is_finite());
            }
        }
    }
}

fn flowchart_source() -> impl Strategy<Value = String> {
    let shapes = prop::sample::select(vec![
        "[@]",
        "(@)",
        "([@])",
        "[[@]]",
        "[(@)]",
        "((@))",
        ">@]",
        "{@}",
        "{{@}}",
        "[/@/]",
        "[\\@\\]",
        "@{ shape: hex, label: \"@\" }",
    ]);
    let links = prop::sample::select(vec![
        "-->",
        "---",
        "-.->",
        "==>",
        "--o",
        "--x",
        "<-->",
        "~~~",
        "--->",
        "-->|yes|",
        "-- no -->",
    ]);
    let directions = prop::sample::select(vec!["TD", "LR", "BT", "RL"]);
    (
        directions,
        prop::collection::vec(
            (0usize..12, links, 0usize..12, prop::option::of(shapes)),
            1..24,
        ),
        0usize..3,
    )
        .prop_map(|(direction, statements, subgraphs)| {
            let mut source = format!("flowchart {direction}\n");
            for (i, (from, link, to, shape)) in statements.iter().enumerate() {
                if subgraphs > 0 && i % 7 == 0 {
                    source.push_str(&format!("subgraph s{i} [Group {i}]\n"));
                }
                let decorated = shape.map_or_else(
                    || format!("n{from}"),
                    |s| {
                        let text = format!("Node {from}");
                        let body = if s.starts_with("@{") {
                            format!("@{{ shape: hex, label: \"{text}\" }}")
                        } else {
                            s.replace('@', &text)
                        };
                        format!("n{from}{body}")
                    },
                );
                source.push_str(&format!("  {decorated} {link} n{to}\n"));
                if subgraphs > 0 && i % 7 == 3 {
                    source.push_str("end\n");
                }
            }
            let opened = statements
                .iter()
                .enumerate()
                .filter(|(i, _)| subgraphs > 0 && i % 7 == 0)
                .count();
            let closed = statements
                .iter()
                .enumerate()
                .filter(|(i, _)| subgraphs > 0 && i % 7 == 3)
                .count();
            for _ in closed..opened {
                source.push_str("end\n");
            }
            source
        })
}

proptest! {
    #![proptest_config(config(96))]

    #[test]
    fn generated_flowcharts_render_without_overlap(source in flowchart_source()) {
        let parsed = bmux_mermaid::parse(&source).map_err(|e| TestCaseError::fail(format!("{e}\n{source}")))?;
        for metrics in [Metrics::pixels(), Metrics::cells()] {
            let scene = parsed.layout(&metrics);
            let nodes: Vec<Rect> = scene.nodes().map(|n| n.rect).collect();
            for i in 0..nodes.len() {
                for j in (i + 1)..nodes.len() {
                    prop_assert!(!nodes[i].overlaps(&nodes[j]), "overlap in\n{}", source);
                }
            }
        }
        let svg = parsed.to_svg(&SvgOptions::default());
        prop_assert!(svg.ends_with("</svg>"));
        let _ = parsed.to_cells(&CellOptions::default());
    }
}
