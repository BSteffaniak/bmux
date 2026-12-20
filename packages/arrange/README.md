# BMUX arrange

Layered (Sugiyama-style) arrangement of linked items, for diagrams drawn in
a terminal or anywhere else. Pure: no I/O and no TUI types. It is the one
layered layout in the workspace: bdag, b9s, bcode's atlas and workflow UI,
the `bmux_tui_components` plane and every Mermaid graph diagram
(`bmux_mermaid`) use it.

Give `arrange` items (stable caller ids and sizes), links between them,
optional nested zones per item (any depth) and zones to fold. It returns:

- a placement per item (rectangle and layer), with id lookups;
- a routed connector per link, whose point pairs alternate between the gap
  between two layers (draw a curve) and a layer (draw straight);
- each zone's region, as one span per layer it has items in;
- folds (a folded zone placed as one item, with its members' links merged);
- the overall bounds, and parent, child and reachability queries.

Links flow left to right, right to left, top to bottom or bottom to top
(`Input::direction` and `Input::reversed`, or `Input::set_flow`). Every zone
stays contiguous in each layer, components are packed onto shelves aiming
for a wide shape, and unlinked items share a grid. A zone can have a flow of
its own (`Input::zone_flows`, as a Mermaid subgraph has its own direction):
when no link crosses its boundary it is arranged on its own in that flow and
packed like a component. `Input::key` digests an input so a caller can lay
out in the background and drop superseded results, and
`unique_suffix_labels` names each item by the fewest trailing path segments
that tell it apart.

For an input that changes over time, `arrange_with` takes `Hints` (the
previous arrangement and items pinned by hand) and keeps what was placed
before stable: layers (unless a new link needs an item further along),
order within each layer, and component positions, with new components
appended below; an unchanged component is placed exactly as before.
`Arranger` keeps the history and the pins between calls, and
`Arranger::rearrange` lays out from scratch again.

The output is deterministic: ordered collections only, and no platform math
library calls. The tests pin the default stages bit for bit against the
layout this crate was generalized from (see `tests/parity.rs`).

## Stages

Each component goes through cycle breaking, layering, dummy points for long
links, crossing reduction and placement across the flow. `Options` picks the
algorithm for three stages; the defaults are the original ones, and
`Options::refined()` turns on all three refined ones:

| Stage | Default | Refined |
| --- | --- | --- |
| `ranking` | `LongestPath`: one layer past the furthest upstream item, sources pulled next to their first dependent | `NetworkSimplex`: total link length minimised (seeded by longest path) |
| `ordering` | `Median` sweeps, keeping the ordering with the fewest crossings | `BarycenterTranspose`: barycenter sweeps, each followed by adjacent transposition within a zone |
| `coordinates` | `Pull`: sweeps toward neighbours plus weighted isotonic regression | `BrandesKopf`: four alignments with type-1 conflicts, compaction, median balancing |

With a previous arrangement, components holding items placed before keep
their previous layers (as floors) whatever the ranking, and transposition
never swaps two items whose order is kept.

## The layered engine

`layered::layout` is the cluster pipeline Mermaid's graph diagrams use (it
was `bmux_mermaid`'s `layout::sugiyama`): nodes with sizes, edges with
minimum lengths, weights and sized labels (label dummies at the middle
rank, with Dagre-style length doubling), self loops, nested clusters boxed
by border dummies, all four flows, network simplex, cluster-aware
barycenter sweeps with transposition, and Brandes–Köpf. Crossing counting,
transposition, network simplex and Brandes–Köpf exist once, in
`layered::{order, rank, coords}`, behind a `LayeredGraph` view that both the
cluster pipeline and the zone pipeline behind `arrange` implement.

## Performance

`cargo bench -p bmux_arrange --bench arrange` arranges a random DAG (2000
items, 4000 links, mostly short links with some long ones), a bdag-like
graph (1500 items in 6 locations × 10 groups, links mostly inside a group)
and 50 one-item additions through an `Arranger`. Times per call, before and
after the engines were unified, measured alternately on the same shared,
heavily loaded 32-core machine (load average 20–37), so expect ±20 % noise:

| Graph | Before | After |
| --- | --- | --- |
| Random DAG, default stages | 264–519 ms | 229–504 ms |
| Nested zones, default stages | 11.5–18.1 ms | 9.3–14.5 ms |
| 50 incremental additions | 133–189 ms | 101–208 ms |
| Random DAG, refined stages | | 365–631 ms |
| Nested zones, refined stages | | 8.1–13.2 ms |
| Nested zones, bottom to top | | 8.9–15.2 ms |

On an idle run before the change the default stages took 189 ms, 8.9 ms and
99 ms. The default stages did not regress (crossings are now counted with a
Fenwick tree); the refined stages cost about 1.5× on the large random DAG
and nothing extra on the zoned graph.
