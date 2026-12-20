# bmux_mermaid

A pure-Rust Mermaid implementation written from the
[Mermaid syntax documentation](https://mermaid.js.org/syntax/). It parses diagram
source, lays it out with owned algorithms, and renders SVG text or a terminal cell
grid. There is no JavaScript, no WASM guest, and no third-party runtime dependency
(`proptest` is a dev-dependency for tests only). The optional `arrange` and `plane`
features use the workspace's own `bmux_arrange` and `bmux_tui_components`.

It replaced `bmux_mermaid_render`, an embedded WASM guest running mermaid.js, which has
been removed.

## Layers and features

The crate does not dictate how a diagram is displayed. Parsing and the data it produces
are the core; layout and rendering backends are opt-in Cargo features (no feature is on by
default).

```text
                        ┌─▶ typed AST (diagrams::*)  ── every diagram type
source ─▶ parse ─▶ ParsedDiagram
                        └─▶ graph::Graph  ── graph-shaped types, diagram-neutral
                                 │
        ┌────────────────────────┼──────────────────────────────┐
  layout: Scene            arrange: bmux_arrange          plane: bmux_tui_components
  ├─ svg: SVG text          (zones, folds, stable          plane items, connectors
  └─ cells: cell grids       relayout)                     and zones
```

- **Core** (no features): `parse` / `parse_with` → `ParsedDiagram` with the typed,
  documented AST of every type (`diagrams::*`), `Config`, `Accessibility`, `Theme`
  (colours for semantic `model::Role`s), `style`, `text` (labels and measurers) and
  `ParsedDiagram::graph()`. The core has no layout, scene, SVG or cell code.
- **`graph::Graph`** is a diagram-neutral model of every graph-shaped type (flowchart,
  class, state, ER, mindmap, gitGraph, requirement, C4, architecture, block, kanban and
  sankey), built by `ParsedDiagram::graph()` or `Graph::from(&ast)`:
  - nodes with stable ids, rich-text labels, a semantic `Shape`, a `NodeKind`, classes,
    the resolved style, `click` links and typed `NodeData` (class members, ER attributes,
    commit details, ordered fields);
  - edges with ids, endpoints on nodes or groups (optionally through a `Port`),
    arrowheads on both ends, a `LineKind`, labels, a weight (sankey) and a length hint;
  - nested groups of any depth (subgraphs, namespaces, composite states and regions, C4
    boundaries, architecture groups, block groups, kanban columns, git branches) with
    their own direction, plus the graph's direction, title and accessibility.
  Sequence, gantt, timeline, journey, pie, quadrant, XY, packet, radar and treemap
  diagrams are not graphs; their typed ASTs are the display-neutral model.

| Feature | Adds | Implies |
| --- | --- | --- |
| *(none)* | parsing, typed ASTs, `graph::Graph`, `Theme`, `Config`, text measurers | |
| `layout` | `ParsedDiagram::layout` → `scene::Scene`, `layout::{graph, sugiyama}`, `Metrics` | |
| `svg` | `render::svg`, `render_svg`, `ParsedDiagram::to_svg` | `layout` |
| `cells` | `render::cells`, `render_cells`, `render_text`, `ParsedDiagram::to_cells` | `layout` |
| `arrange` | `arrange::arrange_graph` / `arrange_graph_with`: a `Graph` laid out by `bmux_arrange` | |
| `plane` | `plane::MermaidPlane`: any graph as `bmux_tui_components` plane input | `arrange` |

`arrange` maps groups to arrange zones (foldable by group id), the graph direction to
arrange's flow (mirrored afterwards for `BT` / `RL`), and sizes nodes with a caller-supplied
`TextMeasurer`; `GraphArrangement` maps placements and connectors back to graph ids.
`plane` turns that into an `ArrangedPlane`, plane items labelled and toned from Mermaid
styles, classes and the theme (with card interiors showing labels, members and fields),
connectors inked from `linkStyle` or the theme, and zones for groups;
`MermaidPlane::set_folded` folds groups and re-arranges close to the previous arrangement.

### The two layered layouts

`layout::sugiyama` (this crate) and `bmux_arrange` both lay out layered graphs. They are
not merged yet; a follow-up should unify them into one layered layout in `bmux_arrange`.

| | `layout::sugiyama` | `bmux_arrange` |
| --- | --- | --- |
| Layering | network simplex per component, seeded by longest path | longest path, sources pulled next to their first dependent |
| Edge length | per-edge `min_len`, Dagre-style length doubling for label ranks | one layer per link |
| Ordering | barycenter sweeps with adjacent transposition | median sweeps, keeping the ordering with the fewest crossings |
| Coordinates | Brandes–Köpf (four alignments, type-1 conflicts, compaction, balancing) | pull-to-neighbours sweeps plus weighted isotonic regression |
| Directions | TB, BT, LR, RL | left to right, top to bottom |
| Groups | clusters with border dummies; recursive layout of subgraphs with their own direction | nested zones kept contiguous per layer, reported as per-layer region spans |
| Folding | none | folded zones drawn as one item, links merged |
| Changing input | none (from scratch each time) | `Hints`: previous layers, order and component positions stay; pinned items |
| Components | laid out side by side | shelf-packed toward a target aspect ratio; unlinked items share a grid |
| Edges | routed through dummies, edge labels, self loops, node ports in cells | connectors alternating gap and layer segments; no labels or self loops |
| Extras | | `Input::key` digests, reachability and lineage queries, unique suffix labels |

## Pipeline

```text
source ─▶ source::preprocess ─▶ diagrams::<type>::parse ─▶ AST (Diagram)
       ─▶ ParsedDiagram::layout(&Metrics) ─▶ Scene ─▶ render::svg / render::cells
```

- **Preprocessing** (`source`) handles everything shared by all diagram types:
  YAML front matter (`title`, `config`), `%%{init: …}%%` / `%%{initialize: …}%%` /
  `%%{wrap}%%` directives, `%%` comments, `accTitle` / `accDescr` (including the
  `accDescr { … }` block form), and diagram-type detection. Removed regions are
  blanked rather than deleted, so every span in every AST points into the original
  source.
- **Parsing** (`diagrams::*`): a hand-written parser per type builds a typed AST with
  spans. `ParseError` carries the line, the column, a source snippet with a caret,
  and usually a hint. Labels support quoted and markdown strings (`"`…`"`),
  `<br>`, `<b>` / `<i>`, and entity codes (`#quot;`, `#9829;`, `&amp;`).
  `classDef` / `class` / `:::` / `style` / `linkStyle` / `click` live in
  `diagrams::common`.
- **Layout** (`layout`) turns an AST into a backend-neutral `Scene`, with float
  coordinates in either pixels or terminal cells:
  - Flowchart, class, state, ER, requirement and C4 diagrams use `layout::graph` on
    top of a layered (Sugiyama) layout in `layout::sugiyama`:
    - DFS cycle breaking.
    - Network-simplex layer assignment, seeded by longest path and run per connected
      component.
    - Dagre-style edge-length doubling, which gives every edge a label rank.
    - Barycenter sweeps with adjacent transposition. Cluster members stay
      contiguous, and sibling clusters keep one order across all layers.
    - Brandes–Köpf coordinate assignment: four alignments, type-1 conflicts,
      block-graph compaction, and median balancing.
    - Cluster border dummies, aligned so cluster boxes never overlap other nodes.
    - Edge routing through dummies, and self loops. In pixels, an edge whose last
      segment would cross a node's side enters through the face toward the
      neighbouring rank instead, so it cannot cut a wide neighbour's corner.
    - All four directions: TB / TD, BT, LR, RL.
    - Subgraphs with their own `direction` are laid out recursively when no edge
      crosses their boundary, as Mermaid specifies.
  - Sequence, timeline and journey diagrams use linear layouts. Gantt uses a time
    axis. Pie, quadrant, XY, radar and sankey are chart layouts. Mindmap uses a
    balanced two-sided tree, gitGraph uses lanes, block, packet, kanban and
    architecture use grids, and treemap is squarified.
  - All text is measured through `text::TextMeasurer`. `CellMeasurer` counts terminal
    columns, wide-character aware. `HeuristicFontMeasurer` approximates a 16 px
    sans-serif, and `MonospaceMeasurer` measures a monospace font by its advance.
    Callers can supply real font metrics.
- **Rendering** (`render`):
  - `render::svg::render_svg` writes self-contained SVG: inline colours, explicit
    arrowhead shapes instead of `<marker>`s, `<text>` / `<tspan>` with no
    `foreignObject`, and every value XML-escaped. It suits `bmux_svg` and
    rasterizers that lack CSS.
  - `render::cells::render_cells` produces a `CellGrid`, a 2D grid of characters with
    a style table. It uses box drawing with merged junctions (`┌┐└┘├┤┬┴┼`; rounded
    `╭╮╰╯`; heavy `━┃` for thick edges; `┄┆` for dotted ones), arrowheads
    `▶◀▲▼`, crow's feet, shape approximations for every node shape, and edge
    labels.
- **Themes** (`render::theme`): `default`, `dark`, `neutral`, `forest` and `base`,
  plus `themeVariables` overrides such as `primaryColor`, `lineColor` and
  `pie1`…`pie12`.

## Supported diagrams

| Type | Keyword(s) | Fixtures |
| --- | --- | --- |
| Flowchart | `flowchart`, `graph` | 67 |
| Sequence | `sequenceDiagram` | 34 |
| Class | `classDiagram`, `classDiagram-v2` | 27 |
| State | `stateDiagram`, `stateDiagram-v2` | 21 |
| Entity relationship | `erDiagram` | 13 |
| Gantt | `gantt` | 18 |
| Pie | `pie` | 5 |
| Mindmap | `mindmap` | 14 |
| Timeline | `timeline` | 9 |
| Git graph | `gitGraph` | 16 |
| User journey | `journey` | 3 |
| Quadrant chart | `quadrantChart` | 5 |
| XY chart | `xychart-beta`, `xychart` | 6 |
| Requirement | `requirementDiagram` | 7 |
| C4 | `C4Context`, `C4Container`, `C4Component`, `C4Dynamic`, `C4Deployment` | 6 |
| Sankey | `sankey-beta`, `sankey` | 6 |
| Block | `block-beta`, `block` | 16 |
| Packet | `packet-beta`, `packet` | 5 |
| Kanban | `kanban` | 5 |
| Architecture | `architecture-beta`, `architecture` | 7 |
| Radar | `radar-beta`, `radar` | 5 |
| Treemap | `treemap-beta`, `treemap` | 7 |

There are also 58 invalid-input fixtures. Every valid fixture parses, lays out and
renders, and has committed cell and SVG snapshots. No fixture is marked
expected-pass while failing.

ZenUML is recognised but not supported: it returns a clear "not supported yet"
`ParseError`.

### Coverage

- **Flowchart:**
  - Every classic node shape, and all v11 `@{ shape: … }` names and aliases,
    including `img` / `icon` nodes (rendered as labelled boxes).
  - Every edge kind: `-->`, `---`, `-.->`, `==>`, `~~~`, `--o`, `--x`, `<-->`,
    `o--o`, `x--x`.
  - Edge lengths, labels in both forms (`-->|text|` and `-- text -->`), chaining
    (`a --> b & c`), and edge ids with metadata (`e1@-->`, `e1@{ animate: true }`,
    `e1@{ curve: … }`).
  - Subgraphs: explicit ids, titles, nesting, edges to subgraphs, and per-subgraph
    `direction`.
  - `classDef` (including `default`), `class`, `:::`, `style`, `linkStyle` (indexes,
    `default`, `interpolate`), and `click` (links and tooltips; callbacks are parsed
    but never run).
  - Markdown strings.
- **Sequence:**
  - Participants and actors, aliases, v11 participant types, create / destroy, and
    `box` groups.
  - Every arrow, including half arrows, activations (`+` / `-`,
    `activate` / `deactivate`, drawn as bars in SVG and cells), and notes.
  - `loop` / `alt` / `else` / `opt` / `par` / `and` / `critical` / `option` / `break`
    / `rect`, nested.
  - `autonumber` and `title`. `link` / `links` are parsed but render no menu.
- **Class:**
  - Members in both forms, generics (`~T~`), visibility, `$` / `*` classifiers,
    annotations, and every relation and lollipop kind with labels and
    cardinalities.
  - Namespaces, notes, `direction`, labels, styling, `click`, `link` and `callback`.
- **State:** descriptions, `[*]` scoped per composite, nested composites,
  `<<choice>>` / `<<fork>>` / `<<join>>`, notes (single- and multi-line, placed
  beside their state), concurrency (`--`), per-composite `direction`, and styling.
- **ER:** every cardinality marker and its word aliases, identifying and
  non-identifying relationships, attributes with types, keys (PK / FK / UK lists) and
  comments, aliases, `direction`, and styling.
- **Gantt:**
  - Date formats, including unix `X` / `x`, `axisFormat` (common strftime codes),
    and `tickInterval`.
  - `excludes` (weekends, weekdays, dates), `weekend friday`, and sections.
  - Tasks with ids, `after` (several ids), `until`, durations (ms to years), end
    dates, milestones, and `crit` / `active` / `done`.
  - Vertical markers, compact mode, and `inclusiveEndDates`.
  - The `todayMarker` line (styled, or `off`) and undated first tasks, with "today"
    taken from `ParseOptions::today` or the `gantt.today` config value; nothing
    reads a clock.
  - All dates are UTC and computed with owned civil-date math.
- **Pie:** `title`, `showData`, ordering and decimals.
- **Quadrant:** axes, quadrant labels, and points with radius / colour / stroke
  styling and `classDef`.
- **XY chart:** vertical and horizontal orientation, category or numeric x axes, y
  ranges, several bar and line series, and a rotated y-axis title in SVG.
- **Mindmap:** indentation trees with every node shape, `::icon(...)`, `:::classes`,
  and multi-line markdown labels.
- **Timeline:** sections and periods with several events, left to right (`LR`) or top
  to bottom (`TD`).
- **Journey:** sections, and tasks with scores and actors.
- **gitGraph:**
  - `commit` with `id` / `tag` / `type`, `branch` with `order`, `checkout` /
    `switch`, `merge` with attributes, and `cherry-pick`.
  - LR / TB / BT orientation.
  - The `showBranches`, `showCommitLabel`, `mainBranchName`, `mainBranchOrder` and
    `parallelCommits` options.
- **Requirement:**
  - All six requirement kinds with `id`, `text`, `risk` and `verifymethod`;
    `element` with `type` and `docRef`.
  - The seven relationships (`contains`, `copies`, `derives`, `satisfies`,
    `verifies`, `refines`, `traces`) in both arrow forms.
  - Quoted and markdown names, `direction`, `classDef` / `class` / `style` / `:::`.
  - Boxes show `<<Kind>>`, the name and the fields; edges are labelled
    `<<relation>>`.
- **C4:**
  - Context, Container, Component, Dynamic and Deployment diagrams with `title`.
  - Person, System, SystemDb, SystemQueue, Container\*, Component\* (and `_Ext`).
  - Every boundary and deployment-node form, nested, drawn as clusters.
  - `Rel`, `BiRel`, the directional and `Rel_Back` / `*_Neighbor` forms, and
    `RelIndex`; numbered labels in C4Dynamic.
  - Positional and named (`$descr`, `$techn`, `$sprite`, `$tags`, `$link`)
    arguments; `UpdateElementStyle` / `UpdateRelStyle` colours.
- **Sankey:** RFC 4180 CSV rows (quotes, doubled quotes, commas in quotes, blank
  lines); `showValues`, `prefix` / `suffix`, `linkColor`, `nodeAlignment` (d3-sankey's
  justify / center / left / right), width and height. Links are bands in SVG and
  value-labelled edges in cells.
- **Block:**
  - `columns N` / `auto`, several blocks per line, every flowchart shape, widths
    (`id:3`), `space` / `space:N`, nested `block:id:N … end` with their own columns.
  - Block arrows `id<["label"]>(right|left|up|down|x|y)`.
  - Edges with labels and every flowchart line and arrowhead; `classDef` / `class`
    / `style`.
- **Packet:** `start-end`, single-bit and relative `+count` fields, `title`;
  `bitsPerRow`, `rowHeight`, `bitWidth`, `showBits`. Gaps and overlaps are errors
  worded like Mermaid's; fields wrap across rows.
- **Kanban:** columns and indented cards with `@{ ticket, assigned, priority }`
  metadata (single- or multi-line), and `ticketBaseUrl` links.
- **Architecture:** `group` / `service` / `junction` (nested with `in`), icons as
  labels, edges between named ports with arrowheads, `{group}` endpoints and
  labels. Nodes are placed on a grid from the edges' port sides.
- **Radar:** `axis` and `curve` (list and keyed forms), `max`, `min`, `ticks`,
  `graticule circle|polygon`, `showLegend`, and the radar config and theme values.
  Cells draw a legend and a bar row per axis and curve.
- **Treemap:** indentation hierarchies of sections and valued leaves, `:::class` with
  `classDef`, `valueFormat` (a d3-format subset), `showValues`, `padding`. A
  squarified layout, tiled without gaps in cells.

### Known gaps

- Sequence: `wrap` is a fixed-width word wrap, and reverse half arrows are not
  supported. In cells, nested activation bars overlap their parent's wall.
- Class: static members render bold rather than underlined. Concurrent state regions
  are drawn as side-by-side dashed boxes rather than separator lines.
- State: composite-state descriptions and floating notes are not drawn. A second note
  on the same side of a state, or a note on a composite, is ranked below it with a
  dotted connector.
- Gantt: without a caller-supplied today (`ParseOptions::today`) or a `gantt.today`
  config value there is no today line, and a first task with no start date is an
  error.
- XY chart: chart width and height config is ignored. In cells the y-axis title is
  stacked words.
- Graph layout: in cells, nodes narrower than their port count share ports.
- Requirement: markdown inside field values is shown as plain text.
- C4: `Rel_L` / `Rel_R` do not force left / right placement, `$offsetX` /
  `$offsetY` are ignored, and the layout is layered rather than Mermaid's row grid
  (`UpdateLayoutConfig` is recorded only).
- Sankey: `linkColor: gradient` is a blend of the two node colours (the SVG has no
  gradient definitions).
- Block: edges are not routed around blocks in between, and group titles sit on the
  border in cells.
- Architecture: a node pushed past an occupied grid cell can leave its edge
  crossing the node in between.
- Radar: curves are straight polygons (`curveTension` is ignored).
- Treemap: no interaction, and the cell height is a heuristic from the leaf count.
- `themeCSS`, `securityLevel: loose` callbacks and other script- or CSS-injecting
  options are intentionally ignored.

## Public API

```rust
// Core (no features): the data.
let parsed: ParsedDiagram = bmux_mermaid::parse(source)?;   // or parse_with(source, &ParseOptions { today })
let graph: Option<graph::Graph> = parsed.graph();          // graph-shaped types only

// `svg` / `cells`: one call.
let svg: String = bmux_mermaid::render_svg(source, &SvgOptions::default())?;
let grid: CellGrid = bmux_mermaid::render_cells(source, &CellOptions::default())?;
let text: String = bmux_mermaid::render_text(source)?; // box-drawing text

// `layout` + `svg` / `cells`: step by step.
let scene: Scene = parsed.layout(&Metrics::cells());      // or Metrics::pixels()
let theme: Theme = parsed.theme();                        // from config / themeVariables
let svg = render::svg::render_svg(&scene, &theme, &SvgOptions::default());
let grid = render::cells::render_cells(&scene, &theme, &CellOptions { ascii: false });
```

Key types:

- `parse(&str) -> Result<ParsedDiagram, ParseError>` returns a `ParsedDiagram`:
  - `diagram: Diagram`: one variant per type holding its AST, for example
    `Diagram::Flowchart(diagrams::flowchart::Flowchart)`.
  - `config: Config`.
  - `accessibility: Accessibility`.
  - Methods: `graph`, `theme`, `layout` (feature `layout`), `to_svg` / `to_cells`
    (features `svg` / `cells`), and `diagram.element_count()` for resource limits.
- `ParseError { message, span, line, column, help, snippet }` implements `Display`
  with a caret snippet.
- `Metrics`: a text measurer plus spacing. Use `Metrics::pixels()`,
  `Metrics::cells()`, `Metrics::pixels_with(&measurer, font_size)` or
  `Metrics::cells_with(&measurer)`.
- `text::TextMeasurer`: implement `width(text, FontStyle)` and
  `line_height(FontStyle)` to supply real font metrics.
- `Scene { width, height, units, items, title, description }` holds `Item`s:
  - `Cluster`, `Node`, `Edge`, `Text`, `Rect`, `Line`, `Polyline`, `Polygon`,
    `Circle`, `Wedge`.
  - Each item carries a semantic `Role` for theming and an optional `Style`.
  - `Scene::nodes()`, `Scene::edges()` and `Scene::clusters()` iterate the matching
    items.
- `layout::sugiyama::{layout, LayoutGraph, LayoutOptions, Direction}`: the layered
  layout, usable on its own.
- `layout::graph::{layout_graph, GraphSpec, GraphNode, GraphEdge, GraphCluster}`:
  node–edge diagrams with shapes, clusters and labels.
- `CellGrid`:
  - `{ width, height, cells: Vec<Cell { ch, style }>, styles: Vec<CellStyle> }`.
  - `CellStyle` carries `role`, `fg`, `bg`, `bold` and `italic`.
  - Wide characters are followed by a `WIDE_CONTINUATION` cell.
  - `to_text()` and `lines()` give plain text.
- `SvgOptions { background, max_width, max_height, id_prefix }`; output is scaled
  down, never up, to the maxima.
- `CellOptions { ascii }`: ASCII-only fallback (`+ - | > < ^ v`).

Safety for untrusted input:

- Label text is stripped of control characters and terminal escape sequences, so
  cell output never contains them.
- SVG text and attributes are escaped.
- `click` links are limited to `http`, `https`, `mailto` and relative URLs.
- CSS values containing `url(`, `expression`, quotes, braces or semicolons are
  dropped.
- Layout is deterministic: no clocks, threads, hash maps, or platform math library
  (trigonometry is owned, in `geometry::{sine, cosine}`).

## Tests

- `cargo test -p bmux_mermaid --all-features` (and `--no-default-features` for the core):
  - Unit tests in every module.
  - `tests/snapshots.rs`: every `tests/fixtures/<type>/*.mmd` must parse as that
    type, and its cell rendering (`.txt`) and SVG (`.svg`) must match
    `tests/snapshots/<type>/`. Every `tests/fixtures/invalid/*.mmd` must fail, with
    the error text matching `tests/snapshots/invalid/`.
  - `tests/graph.rs` (no features): every graph-shaped fixture converts to a consistent
    `graph::Graph`, and the other types have none.
  - `tests/edge_clearance.rs`: in every flowchart, class, state and ER fixture laid out
    in pixels, no edge route crosses a node other than its two ends.
  - `tests/properties.rs` (proptest, fixed seed): the layered layout never panics,
    coordinates stay finite and in bounds, and nodes never overlap (in particular
    within a layer). Real nodes sit on even layers. Cluster boxes contain exactly
    their members, and no other node overlaps them. Generated flowcharts render
    without overlap in both pixels and cells.
  - `tests/fuzz.rs` (proptest, fixed seed): random text, token soup and mutated
    fixtures never panic. Anything that parses renders, with no control characters
    in cells and no `<script` in SVG.
- Update snapshots after an intended change with
  `BMUX_UPDATE_MERMAID_SNAPSHOTS=1 cargo test -p bmux_mermaid --features svg,cells --test snapshots`, then
  review the diff.
- **Refreshing fixtures:** the fixtures are the syntax examples from
  <https://mermaid.js.org/syntax/>, reproduced by hand, one file per example. To add
  one, save the example as `tests/fixtures/<type>/<nn>-<name>.mmd` and regenerate the
  snapshots. Visual comparison against mermaid.js is an offline reference only.
- `cargo run -p bmux_mermaid --features svg,cells --example render -- FILE [--svg|--ascii]` renders a file.
