# bmux_mermaid

A pure-Rust Mermaid implementation written from the
[Mermaid syntax documentation](https://mermaid.js.org/syntax/). It parses diagram
source, lays it out with owned algorithms, and renders SVG text or a terminal cell
grid. There is no JavaScript, no WASM guest, and no third-party runtime dependency
(`proptest` is a dev-dependency for tests only).

It replaces `bmux_mermaid_render`, the embedded WASM guest. The `compat` module mirrors
that crate's API, so call sites can switch by changing the import. See
[Migrating from `bmux_mermaid_render`](#migrating-from-bmux_mermaid_render).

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
  - Flowchart, class, state and ER diagrams use `layout::graph` on top of a layered
    (Sugiyama) layout in `layout::sugiyama`:
    - DFS cycle breaking.
    - Network-simplex layer assignment, seeded by longest path and run per connected
      component.
    - Dagre-style edge-length doubling, which gives every edge a label rank.
    - Barycenter sweeps with adjacent transposition. Cluster members stay
      contiguous, and sibling clusters keep one order across all layers.
    - Brandes–Köpf coordinate assignment: four alignments, type-1 conflicts,
      block-graph compaction, and median balancing.
    - Cluster border dummies, aligned so cluster boxes never overlap other nodes.
    - Edge routing through dummies, and self loops.
    - All four directions: TB / TD, BT, LR, RL.
    - Subgraphs with their own `direction` are laid out recursively when no edge
      crosses their boundary, as Mermaid specifies.
  - Sequence, timeline and journey diagrams use linear layouts. Gantt uses a time
    axis. Pie, quadrant and XY are chart layouts. Mindmap uses a balanced two-sided
    tree, and gitGraph uses lanes.
  - All text is measured through `text::TextMeasurer`. `CellMeasurer` counts terminal
    columns, wide-character aware. `HeuristicFontMeasurer` approximates a 16 px
    sans-serif. Callers can supply real font metrics.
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
| Gantt | `gantt` | 16 |
| Pie | `pie` | 5 |
| Mindmap | `mindmap` | 14 |
| Timeline | `timeline` | 7 |
| Git graph | `gitGraph` | 16 |
| User journey | `journey` | 3 |
| Quadrant chart | `quadrantChart` | 5 |
| XY chart | `xychart-beta`, `xychart` | 6 |

There are also 40 invalid-input fixtures. Every valid fixture parses, lays out and
renders, and has committed cell and SVG snapshots. No fixture is marked
expected-pass while failing.

Recognised but not supported yet: requirement, C4, sankey, block, packet, kanban,
architecture, radar, treemap and ZenUML. They return a clear "not supported yet"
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
    `activate` / `deactivate`), and notes.
  - `loop` / `alt` / `else` / `opt` / `par` / `and` / `critical` / `option` / `break`
    / `rect`, nested.
  - `autonumber` and `title`. `link` / `links` are parsed but render no menu.
- **Class:**
  - Members in both forms, generics (`~T~`), visibility, `$` / `*` classifiers,
    annotations, and every relation and lollipop kind with labels and
    cardinalities.
  - Namespaces, notes, `direction`, labels, styling, `click`, `link` and `callback`.
- **State:** descriptions, `[*]` scoped per composite, nested composites,
  `<<choice>>` / `<<fork>>` / `<<join>>`, notes (single- and multi-line), concurrency
  (`--`), per-composite `direction`, and styling.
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
  - All dates are UTC and computed with owned civil-date math.
- **Pie:** `title`, `showData`, ordering and decimals.
- **Quadrant:** axes, quadrant labels, and points with radius / colour / stroke
  styling and `classDef`.
- **XY chart:** vertical and horizontal orientation, category or numeric x axes, y
  ranges, and several bar and line series.
- **Mindmap:** indentation trees with every node shape, `::icon(...)`, `:::classes`,
  and multi-line markdown labels.
- **Timeline:** sections and periods with several events.
- **Journey:** sections, and tasks with scores and actors.
- **gitGraph:**
  - `commit` with `id` / `tag` / `type`, `branch` with `order`, `checkout` /
    `switch`, `merge` with attributes, and `cherry-pick`.
  - LR / TB / BT orientation.
  - The `showBranches`, `showCommitLabel`, `mainBranchName`, `mainBranchOrder` and
    `parallelCommits` options.

### Known gaps

- Sequence: activation bars render as a heavy `┃` lifeline in cells. `wrap` is a
  fixed-width word wrap, and reverse half arrows are not supported.
- Class: static members render bold rather than underlined. Concurrent state regions
  are drawn as side-by-side dashed boxes rather than separator lines.
- State: notes sit on the next rank, with a dotted connector, instead of beside their
  state. Composite-state descriptions and floating notes are not drawn.
- Gantt: `todayMarker` is never drawn (the renderer reads no clock), and a first
  task with no start date is an error (Mermaid uses today's date).
- Timeline: `timeline TD` is laid out left to right.
- XY chart: the y-axis title is drawn as stacked words (there is no rotated text).
  Chart width and height config is ignored.
- Graph layout: in SVG, an edge can clip the corner of a wide neighbouring node. In
  cells, nodes narrower than their port count share ports.
- `themeCSS`, `securityLevel: loose` callbacks and other script- or CSS-injecting
  options are intentionally ignored.

## Public API

```rust
// One call.
let svg: String = bmux_mermaid::render_svg(source, &SvgOptions::default())?;
let grid: CellGrid = bmux_mermaid::render_cells(source, &CellOptions::default())?;
let text: String = bmux_mermaid::render_text(source)?; // box-drawing text

// Step by step.
let parsed: ParsedDiagram = bmux_mermaid::parse(source)?; // AST + Config + Accessibility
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
  - Methods: `layout`, `theme`, `to_svg`, `to_cells`, and
    `diagram.element_count()` for resource limits.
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

## Migrating from `bmux_mermaid_render`

`bmux_mermaid::compat` (re-exported at the crate root) has the same names and shapes:

| `bmux_mermaid_render` | `bmux_mermaid` | Notes |
| --- | --- | --- |
| `render_mermaid(&request, &token)` | `render_mermaid(&request, &token)` | Synchronous, deterministic, owned renderer |
| `MermaidRenderRequest::svg(src, w, h)` | same | |
| `MermaidRenderRequest::cache_key()` | same | Key prefix is `mermaid-v3`: the contract version was bumped because the output differs |
| `MermaidRenderLimits` | same, plus `max_elements` | `timeout` and `max_concurrent_renders` are validated (must be non-zero) but not enforced |
| `MermaidRendered { output, cache_key, diagnostics }` | same | An `Info` diagnostic reports down-scaling |
| `MermaidRenderedOutput::Svg(Vec<u8>)` | same | |
| `MermaidRenderCache` (LRU, 64 entries / 32 MiB) | same | |
| `MermaidCancellationToken` | same | Checked before and after layout |
| `MermaidRenderError::*` | same variants | `InvalidDiagram.message` now includes line, column and a snippet. `TimedOut` means `max_elements` was exceeded. `DirectiveNotAllowed`, `RendererUnavailable` and `InvalidGuestResponse` are never returned |
| `MermaidSource`, `MermaidOutputPreference`, `MAX_CACHE_*`, `RENDER_CONTRACT_VERSION` | same | |
| `WasmMermaidRenderer` | none | Use `parse` + `layout`, or `render_mermaid` |

`bmux_markdown` imports `MermaidCancellationToken`, `MermaidRenderRequest`,
`MermaidRenderedOutput` and `render_mermaid`. To migrate it, change
`use bmux_mermaid_render::{…}` to `use bmux_mermaid::{…}`; nothing else changes.
Terminal consumers can additionally use `render_cells` for native box-drawing output
instead of rasterized SVG.

## Tests

- `cargo test -p bmux_mermaid`:
  - Unit tests in every module.
  - `tests/snapshots.rs`: every `tests/fixtures/<type>/*.mmd` must parse as that
    type, and its cell rendering (`.txt`) and SVG (`.svg`) must match
    `tests/snapshots/<type>/`. Every `tests/fixtures/invalid/*.mmd` must fail, with
    the error text matching `tests/snapshots/invalid/`.
  - `tests/properties.rs` (proptest, fixed seed): the layered layout never panics,
    coordinates stay finite and in bounds, and nodes never overlap (in particular
    within a layer). Real nodes sit on even layers. Cluster boxes contain exactly
    their members, and no other node overlaps them. Generated flowcharts render
    without overlap in both pixels and cells.
  - `tests/fuzz.rs` (proptest, fixed seed): random text, token soup and mutated
    fixtures never panic. Anything that parses renders, with no control characters
    in cells and no `<script` in SVG.
- Update snapshots after an intended change with
  `BMUX_UPDATE_MERMAID_SNAPSHOTS=1 cargo test -p bmux_mermaid --test snapshots`, then
  review the diff.
- **Refreshing fixtures:** the fixtures are the syntax examples from
  <https://mermaid.js.org/syntax/>, reproduced by hand, one file per example. To add
  one, save the example as `tests/fixtures/<type>/<nn>-<name>.mmd` and regenerate the
  snapshots. Visual comparison against mermaid.js is an offline reference only.
- `cargo run -p bmux_mermaid --example render -- FILE [--svg|--ascii]` renders a file.
