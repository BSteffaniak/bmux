//! The diagram-neutral `Graph` model: every graph-shaped fixture converts into a consistent
//! graph, and the other diagram types have none. Needs no features.

use std::path::Path;

use bmux_mermaid::DiagramKind;
use bmux_mermaid::graph::{Arrowhead, Graph, NodeData, Port, Target};

const GRAPH_DIRS: [&str; 12] = [
    "flowchart",
    "class",
    "state",
    "er",
    "mindmap",
    "gitgraph",
    "requirement",
    "c4",
    "architecture",
    "block",
    "kanban",
    "sankey",
];

fn graph(source: &str) -> Graph {
    bmux_mermaid::parse(source).unwrap().graph().unwrap()
}

fn check(graph: &Graph, name: &str) {
    let ids: std::collections::BTreeSet<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(ids.len(), graph.nodes.len(), "{name}: node ids are unique");
    for (index, group) in graph.groups.iter().enumerate() {
        if let Some(parent) = group.parent {
            assert!(parent < graph.groups.len(), "{name}: group parent in range");
            assert!(!graph.group_path(index).is_empty());
        }
    }
    for node in &graph.nodes {
        assert!(
            node.group.is_none_or(|g| g < graph.groups.len()),
            "{name}: node group"
        );
    }
    for edge in &graph.edges {
        for end in [edge.from, edge.to] {
            match end.target {
                Target::Node(n) => assert!(n < graph.nodes.len(), "{name}: edge node"),
                Target::Group(g) => assert!(g < graph.groups.len(), "{name}: edge group"),
            }
        }
    }
}

#[test]
fn every_graph_fixture_converts_and_others_have_none() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut graphs = 0;
    for dir in std::fs::read_dir(&root).unwrap().filter_map(Result::ok) {
        let name = dir.file_name().to_string_lossy().into_owned();
        if name == "invalid" {
            continue;
        }
        for file in std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
        {
            let source = std::fs::read_to_string(file.path()).unwrap();
            let parsed = bmux_mermaid::parse(&source).unwrap();
            let label = format!("{name}/{}", file.file_name().to_string_lossy());
            match parsed.graph() {
                Some(graph) => {
                    assert!(GRAPH_DIRS.contains(&name.as_str()), "{label} has a graph");
                    assert_eq!(graph.kind, Some(parsed.diagram.kind()));
                    check(&graph, &label);
                    graphs += 1;
                }
                None => assert!(!GRAPH_DIRS.contains(&name.as_str()), "{label} has no graph"),
            }
        }
    }
    assert!(graphs > 150, "{graphs}");
}

#[test]
fn flowchart_subgraphs_become_groups_and_edges_keep_their_heads() {
    let g = graph(
        "flowchart LR\n  subgraph outer [Outer]\n    direction TB\n    subgraph inner\n      a\n    end\n    b\n  end\n  a -->|go| b\n  b -.-o outer\n  click a \"https://example.com\" \"tip\"",
    );
    assert_eq!(g.groups.len(), 2);
    assert_eq!(g.groups[1].parent, Some(0));
    assert_eq!(g.groups[0].label.to_plain(), "Outer");
    let a = g.node_index("a").unwrap();
    assert_eq!(g.nodes[a].group, Some(1));
    assert_eq!(
        g.nodes[a].link.as_ref().unwrap().tooltip.as_deref(),
        Some("tip")
    );
    assert_eq!(g.edges[0].end, Arrowhead::Arrow);
    assert_eq!(g.edges[0].label.as_ref().unwrap().to_plain(), "go");
    assert_eq!(g.edges[1].to.target, Target::Group(0));
    assert_eq!(g.edges[1].end, Arrowhead::Circle);
}

#[test]
fn typed_data_ports_weights_and_groups() {
    let class = graph("classDiagram\n  class Duck {\n    +swim()\n    -int age$\n  }");
    let NodeData::Class { members, .. } = &class.nodes[0].data else {
        panic!("class data");
    };
    assert!(members[0].method && members[1].is_static);

    let sankey = graph("sankey-beta\nA,B,10\nB,C,4.5");
    assert_eq!(sankey.edges[1].weight, Some(4.5));
    assert_eq!(sankey.kind, Some(DiagramKind::Sankey));

    let arch = graph(
        "architecture-beta\n  group api[API]\n  service db(database)[DB] in api\n  service web[Web]\n  web:R --> L:db",
    );
    assert_eq!(arch.edges[0].from.port, Some(Port::Right));
    assert_eq!(arch.edges[0].to.port, Some(Port::Left));
    assert_eq!(arch.nodes[0].group, Some(0));

    let board =
        graph("kanban\n  todo[Todo]\n    a[Write]@{ ticket: 7, priority: 'High' }\n  done[Done]");
    assert_eq!(board.groups.len(), 2);
    assert_eq!(board.children(Some(0)).1, vec![0]);

    let state = graph("stateDiagram-v2\n  [*] --> Busy\n  state Busy {\n    [*] --> Work\n  }");
    assert!(
        state
            .edges
            .iter()
            .any(|e| matches!(e.to.target, Target::Group(_)))
    );
}
