# Component examples

## Selectable lists

For selection-oriented controls such as pickers, use
`bmux_tui_components::selectable_list::SelectableListComponent` with the
`selectable-list` feature. Supply a stable component ID, a borrowed slice of
`SelectableListItem`, and a caller-owned `Cell<SelectableListState>`. Keep item
IDs stable across updates; visible item hit and semantic IDs are namespaced by
the component ID.

Configure behavior with `policy`, visuals with `styles`, and an optional row
fill override with `fallback_style`. Place the component in the ordinary
`Component` layout tree and paint its resolved layout through `PaintCx` rather
than assigning a terminal rectangle to the legacy list renderer. The component
uses shared `ScrollView` geometry for its viewport and content.

Route input using the resolved layout and `EventCx`. Use `handle_event` when the
application needs `SelectableListOutcome::Focused` or `Selected` to perform a
product action. The generic `Component::event` entry point maps these outcomes
to `EventOutcome::Redraw`; it does not deliver the selected item to application
logic. Both routes update the supplied state cell, so retain that cell across
frames or copy its value back to the application's authoritative state after
dispatch. Do not dispatch the same event through both routes.

This control is not a replacement for large variable-height collection
virtualization. Use `VirtualList` and keyed child components for that case, as
demonstrated below. Also verify the resolved dependency revision contains
`SelectableListComponent` before migrating a downstream consumer; the API in
this workspace may be newer than its lockfile.

## Variable-height virtual list benchmark

This executable is both the structural performance baseline and the public
large-collection example for `bmux_tui_components::VirtualList`.

It builds stable-key item components with mixed exact heights and runs the
canonical lifecycle:

1. Build a keyed `VirtualList` whose children implement `Component`.
2. Call `sync` at the current width so `VirtualListState` retains authoritative
   exact layouts by key, layout revision, width, and environment.
3. Keep logical scrolling and anchor state in the caller-owned
   `VirtualListState`. Use `scroll_by` for row/page movement, `scroll_to_top`
   and `scroll_to_bottom` for Home/End behavior, and capture/sync/restore around
   keyed mutations so top or bottom anchoring reconciles against exact geometry.
4. Paint through a clipped `PaintCx`; only viewport-intersecting items may paint
   or register hits, focus, semantics, selection, images, and damage.

The benchmark exercises 100, 1,000, and 10,000 mixed-height items and reports
latency together with measured-node, painted-item, allocation, metadata,
damage, frame-byte, and layout-cache counters. Its assertions demonstrate:

- unchanged layout performs zero remeasurement;
- one-row and one-page scrolling paint only visible items;
- appending while bottom-following preserves the bottom anchor;
- insertion, removal, and reorder preserve the stable top key and intra-item
  row;
- paint-only revisions do not invalidate geometry;
- width reflow remeasures exact width-dependent layouts and restores the stable
  semantic anchor.

A composed-card scenario at the same collection sizes uses padded `Surface`
children containing a `Column` with an author and wrapped Unicode message body.
It asserts unchanged-layout reuse, viewport-bounded painting and registration,
exact offset restoration after 64 downward and 64 upward one-row steps, and
no movement beyond the top or bottom boundary. It also verifies stable-key
anchor restoration after narrowing from 40 to 24 columns. It reports paint
latency and allocations plus width-reflow latency and measurement counts
separately from the bare-text baseline. The `cards_scroll` line aggregates paint
latency, allocation requests, and requested bytes over all 128 steps, with
`max_painted` reporting the largest visible-item count across those steps.
The `cards` line separately reports initial, single-row, and resized-paint
allocations. Allocation counters include successful ordinary, zeroed, and
reallocation requests during painting; requested bytes are cumulative allocation
traffic, not retained or peak memory. Buffer setup and ANSI encoding are outside
the counted interval.

One-row scrolling uses `scroll_by` and
paints retained geometry before any new synchronization. Callers must
synchronize
after item, layout revision, width, or environment changes, not merely because
the scroll offset changed. For comparison, `row_sync_us`
measures the unchanged-collection synchronization, `row_paint_us` measures only
painting, and `row_sync_and_paint_us` sums those two operations. The sum
excludes
buffer setup, metadata inspection, and ANSI encoding in the benchmark harness;
it is not an end-to-end frame latency. Zero remeasurement does not imply that
synchronization is constant-time or sublinear. These fixed-viewport samples
provide structural evidence for the exercised scenarios, not a completed
comparison against historical baselines or proof of downstream adoption.

The additional 100,000-item lookup probe measures prefix/visible-range lookup
without presenting the collection. Estimated heights and application-owned row
caches are deliberately absent.

Run the example in release mode:

```sh
cargo run --release -p bmux_tui_components --example virtual_list_benchmark \
  --features virtual-list
```

The `component` lines measure `VirtualListComponent` over a lazy item source
at 1,000, 10,000, and 100,000 items: the first frame (which measures every
item), a steady layout-plus-paint frame (which constructs only visible items),
routing one wheel event, a frame after 16 streamed appends while following the
bottom, and the average frame of an eased motion to the top. Steady, append,
and motion frame costs stay flat as the collection grows.

The `lazy_source` lines include `prepend16_append16_us`: a history prepend and
a live append noted in the same frame, which stay separate dirty regions so the
cost tracks the 32 noted rows rather than the collection length. The
`component_large_layouts` lines lay out and paint items whose retained layouts
have 10 to 10,000 child nodes; steady layout cost stays flat because the layout
tree holds leaf item wrappers and paint borrows the retained layouts.

## Virtual list chat demo

`virtual_list_chat` is an interactive chat log built on
`VirtualListComponent` and the BMUX runtime. It demonstrates:

- streamed appends noted with `VirtualListState::note_splice`, followed while
  the position is `FollowBottom`;
- history pages prepended (after a simulated fetch delay) when
  `ResolvedPosition::edge_rows` reports fewer than one viewport of rows above
  the viewport; the keyed position keeps the view still;
- keyed scroll motion (`g` / `G`) advanced with `RuntimeHandle::now` and a
  keyed runtime timer, with a reduced-motion toggle (`m`) that uses a zero
  duration;
- `Overscroll::ViewportMinus(1)` (toggle with `o`), the gutter scrollbar,
  keyboard and wheel navigation, and click activation that selects a message.

Run it in a terminal:

```sh
cargo run -p bmux_tui_components --example virtual_list_chat --features virtual-list
```

## Plane of live components

`plane_showcase` is a plane (feature `plane`) of live tables, charts, code
viewers and text, arranged by `bmux_arrange` through `plane::ArrangedPlane`
(feature `plane-arrange`). It demonstrates:

- `PlaneItems::content`: tables and text views embedded as components, charts
  and code viewers as paint closures, and two plain cards beside them;
- the detail ladder: zoomed out, items are points, then labels (charts give a
  custom summary: their name and a sparkline), thumbnails (the charts' and code
  viewers' declare their revisions, so they are recorded once and drawn from
  the picture cache), then reflowed widgets repainted at the size they get, and
  live widgets at zoom 1;
- `LiveInput`: a click inside a live item hands it the mouse and keyboard (the
  table selects the clicked row, arrows move it), Esc hands the keys back to
  the plane, and the wheel zooms the plane unless the item under it has the
  keyboard;
- `PlaneController` for wheel zoom, drag panning, selection and opening (a click
  on the selected item zooms to it, live), with animation frames on a keyed
  runtime timer.

Run it in a terminal:

```sh
cargo run -p bmux_tui_components --example plane_showcase \
  --features plane-arrange,table,chart,source-viewer,text-view
```

`tests/plane_showcase_frames.rs` shares the example's scene
(`examples/plane_showcase/scene.rs`) and snapshots its key states: the whole
plane framed, labels, reflowed widgets, thumbnails through a stand-in renderer,
and a live table before and after a click into it and a key.

## Resampled pictures

`resample_showcase` records a live component (Tab switches between the orders
table, source code, a chart and styled text) into a picture every frame and
draws it through a projection you control with
`PaintCx::draw_picture_resampled`. It demonstrates:

- every projection class: the identity is an integer translation drawn through
  the exact cells path; `+` / `-` (or the wheel) scale uniformly, `r` / `R`
  rotate in 15 degree steps, `k` / `K` and `j` / `J` skew along x and y, `p`
  tilts the picture in perspective, and space spins it slowly; `0` resets,
  and dragging (or the arrows) pans by whole cells;
- the resampler's summaries of minified cells: `g` cycles the
  `GlyphSummary` (auto, representative glyphs, density shades, and Braille,
  quadrant, sextant and half-block dots), `c` switches `ColorSummary`
  between dominant and averaged colours;
- input through the transform: a click is inverse-mapped with the draw's
  `PictureMapping` into the picture's local cell, which is highlighted, and the
  click is forwarded to the component there (on the table it selects the
  row); the HUD shows the projection class, scale, angle, skew, the replay
  path, and the picture cell under the pointer.

Run it in a terminal:

```sh
cargo run -p bmux_tui_components --example resample_showcase \
  --features table,chart,source-viewer,text-view
```

The same scene runs in a bterm window, where the projected picture is drawn
natively by the GPU renderer (a perspective-correct textured quad at pixel
resolution, over the resampled cells a terminal shows); it starts spinning in
perspective, `n` toggles between native drawing and the cell resampler, and the
other keys are the showcase's:

```sh
cargo run --release -p bterm_native_renderer --example native_picture_showcase
```

`tests/resample_showcase_frames.rs` drives the scene
(`examples/resample_showcase/scene.rs`) and snapshots the identity, half
scale, a 30 degree rotation, the perspective tilt, and a click through the
rotation, which selects the same table row as the same click untransformed.

The rendering showcases share `examples/showcase_support/`: sample content, a
framed `Panel` component with honest revisions, the status lines, and the
runtime loop (`run.rs`, over a borrowed terminal so a scene can configure it).
The HUD and the help wrap between entries to the terminal's width, so every
entry shows at 80 columns; the HUD reserves its rows for each entry's widest
value (`support::Hud`), so changing values never resize the scene.

## A world of planes

`world_showcase` places live components on surfaces in 3D (feature `world`): a
gallery of four panels on an arc (the orders table, a chart, source code and
styled text) over a floor holding a small plane of cards (feature `plane`),
seen through a caller-owned `world::OrbitCamera`. It demonstrates:

- perspective: every panel is the picture of its component drawn through one
  projective `Projection` built from the camera and its `Placement`; Tab faces
  the next panel head-on at the distance where it is drawn cell for cell, so
  its projection becomes an integer translation and it is drawn exactly
  (crisp text), and `f` fits the whole world (`OrbitCamera::fit`);
- detail by distance: the floor is a paint closure told how it is seen
  (`SurfaceFrame::view`); it paints its plane with `Plane::detail_scale`, so
  near cards are cards, farther ones pills and the farthest points;
- input through the inverse projection: `WorldInput` routes a click to the
  front-most panel whose draw shows the cell, localized with
  `EventCx::with_mapping`, so a click through any perspective selects the table
  row it shows; the panel takes the focus (Esc leaves it), its keys and its
  wheel; a click on the floor selects the plane's card under it;
- the camera: dragging (or the arrows) orbits, a right or middle drag (or
  shift + drag, or shift + arrows) pans, the wheel or `+` / `-` dolly, `[` /
  `]` change the field of view, space spins (`world::CameraController`);
- culling and clipping: panels seen from behind are culled (the HUD shows how
  many surfaces are drawn), and the floor is cut at the near plane when the
  camera stands on it;
- the picture cache: panels declare their revisions, so each is recorded once
  and only resampled while the camera moves, and a still frame is drawn from
  one picture.

Run it in a terminal:

```sh
cargo run -p bmux_tui_components --example world_showcase \
  --features world,plane,table,chart,source-viewer,text-view
```

`tests/world_showcase_frames.rs` drives the scene
(`examples/world_showcase/scene.rs`) and snapshots the fitted gallery, a panel
faced head-on (an exact draw), an orbited view, a click through it (selecting
the same row as the same local cell clicked head-on), and a camera standing on
the floor; it also checks that the front-most surface takes every cell, the
floor's detail by distance, a click on the floor, degenerate cameras (behind,
level with the floor, very wide and very narrow fields of view), and that
frames drawn through the picture cache (verified or not) write exactly the
bytes painting writes.

## Picture cache dashboard

`cache_showcase` paints a busy dashboard of panels (tables, charts, source code,
styled text and a ticking clock) through the terminal's picture cache, with the
cache's counters (`Terminal::picture_cache_stats`: hits, misses, recordings,
confirmations, declines, revision mismatches, evictions, entries and bytes,
each with its change over the last frame) and the frame's paint and draw times
live in a HUD. It demonstrates:

- honest `ComponentRevision`s: every panel's revision covers what its paint
  reads, so after warm-up only the clock (and the first chart, which gains a
  point every two seconds) is painted each tick and the rest is drawn from
  pictures, with no revision mismatch;
- `c` turns the cache off and on (`Terminal::set_picture_cache`), so the paint
  time difference is visible; `v` verifies every reuse instead of drawing it
  (the default in debug builds; the showcase starts with it off);
- `e` makes every panel change on every tick: the cache steps aside, recording
  nothing and drawing nothing;
- a click on a table selects its row (its revision changes, so it is painted
  again, then cached again); the wheel scrolls the text panels; space pauses
  the clock.

Run it in a terminal, in release mode for meaningful times:

```sh
cargo run --release -p bmux_tui_components --example cache_showcase \
  --features table,chart,source-viewer,text-view
```

`tests/cache_showcase_frames.rs` draws the dashboard on a real `Terminal` and
checks the counters (hits after warm-up, verification finding no mismatch,
nothing recorded or drawn while everything changes, the cache turned off and on,
a click followed by the cache) and snapshots the HUD after warm-up, with
everything changing, with the cache off, and after a click.

## Picture stamps

`picture_stamp` records one component (the orders table in a frame) into a
picture once with `PaintCx::record_component` and stamps copies around the
screen with `PaintCx::draw_picture` at whole-cell offsets: some partly off the
left, top, right and bottom edges, and every third one under a clip window
that shows only the part inside it. It demonstrates:

- exact replay: a stamp is the component's cells and metadata (hits,
  semantics, damage) drawn at an offset, clipped as a paint would be; `m`
  switches between showing the replays and painting the component at each
  stamp, and the frames are identical;
- the cost: every frame also draws all the stamps both ways into an off-screen
  frame and the HUD compares the two times (replay against painting N times);
  `+` / `-` (or the wheel) add and remove four stamps at a time, up to 400;
- moving a stamp: Tab picks the next stamp and the arrows move it; a press on
  a stamp picks it (the topmost one showing that cell, inside the clip window
  only for clipped stamps) and dragging moves it.

Run it in a terminal, in release mode for meaningful times:

```sh
cargo run --release -p bmux_tui_components --example picture_stamp \
  --features table,chart,source-viewer,text-view
```

`tests/picture_stamp_frames.rs` checks that the replayed and painted frames are
identical (cells, styles and every metadata channel) and snapshots the initial
stamps, a stamp moved by keys and a drag, and 32 stamps.

## A large plane

`plane_large` is a generated plane (feature `plane-arrange`): a seeded
synthetic DAG of 2,400 items (a tiny local LCG, so every run is the same)
flowing through six zones with three sub-zones each, arranged by
`bmux_arrange` through `plane::ArrangedPlane`, with its connectors and nested
zones. It demonstrates:

- scale: sizes mix large cards (with lines inside), one-row items drawn as
  pills and tiny items drawn as points with labels, so each zoom shows a mix of
  detail levels; every 300th item is a live table or chart, painted live at zoom
  1 (a click inside hands it the mouse and keyboard, Esc hands them back);
- smooth pan and zoom through `PlaneController`: the wheel zooms around the
  pointer, dragging (or the arrows) pans, `+` / `-` zoom, `f` fits the plane,
  a click in the overview jumps there, and animation frames run on a keyed
  runtime timer; `o` toggles the overview, which is shaded
  (`Plane::overview_shading`): density in the zones' tones over their tints,
  the visible region lit and outlined at least two cells wide;
- selection: hover, click selection (ctrl + click adds and removes), a click
  on the selected item zooms to it, Tab selects the next visible item and
  Enter opens it, and ctrl + drag draws a selection box (`b` makes plain drags
  draw boxes, for terminals that keep ctrl + drag for themselves);
- a HUD of the visible item count, the `PlaneIndex` grid query's counts
  (buckets, items examined, items matched), the zoom, the frame's paint and
  draw times, and the selection.

Run it in a terminal, in release mode for smooth motion:

```sh
cargo run --release -p bmux_tui_components --example plane_large \
  --features plane-arrange,table,chart,source-viewer,text-view
```

`tests/plane_large_frames.rs` drives the scene and snapshots the fitted plane,
a zoomed-in region with cards, pills and points and the overview, a live table
at zoom 1, and a selection box being drawn, and checks click, box and keyboard
selection and live focus.

## A nested plane

`plane_nested` (feature `plane`) nests panels fourteen levels deep, each a
fifth of its parent (the deepest is 1/5^14 of the root), with live content at
every level: an activity readout and a log that tick on the caller's clock. One
plane draws it through `plane::FrameStack`, so the camera stays precise at any
depth. It demonstrates:

- frames: each panel is a frame with its own coordinates, placed in its parent
  by a `WorldTransform`; every paint flattens the stack's window (two
  ancestors, then the frames in view down to sub-cell ones) into one index;
- re-rooting: the camera moves into a child once the child is drawn large
  enough, and back out when the anchor shrinks, through `PlaneState::rebase`,
  so nothing visibly moves (the HUD counts re-roots);
- fly, morph and lock: a click on a panel flies there while the panel morphs
  to the viewport's shape, then `PlaneState::lock` keeps it filling the
  viewport exactly, across terminal resizes, without animating; `d` dives to
  the deepest panel in one flight, Esc flies to the parent, `r` to the root;
- the wheel, `+` / `-`, dragging and the arrows zoom and pan by hand, which
  releases the lock.

```sh
cargo run -p bmux_tui_components --example plane_nested \
  --features plane,table,chart,source-viewer,text-view
```

`tests/plane_nested_frames.rs` snapshots the root, a flight into a child
mid-way and on arrival, the deepest panel, a resize while locked and the
parent after Esc, and checks that a dive passes down the chain and lands
exactly, that resizes while locked and while flying land exactly, and that a
wheel zoom releases the lock.

## A plane studio

`plane_studio` (feature `plane`) edits a small plane in place and snaps panels
open, the two generic motions an application built on the plane needs:

- editing through `plane::PlaneEditor`: hovering a card lights up its resize
  handles (its border, minus its ports); dragging a corner or an edge resizes
  it with a live preview, its middle moves it and a port links it;
- snapping through `plane::ItemLift` and `PlaneState::lock`: Enter (or a click
  on the selected item) lifts the item out of its slot, which keeps its place,
  and eases it to a screen-sized rectangle while the camera flies there and
  locks; the live notes inside lay out at the drawn size and take clicks
  mid-flight; resizing the terminal re-derives the rectangle exactly; Esc, or
  any manual pan or zoom, lands it back in its slot.

```sh
cargo run -p bmux_tui_components --example plane_studio \
  --features plane,chart,source-viewer,table,text-view
```

`tests/plane_studio_frames.rs` snapshots a hovered card's handles, a resize in
progress, a panel lifted mid-flight, snapped, and snapped after a terminal
resize, and checks that handles and the lifted panel are hit, and route live
input, where they are drawn.

## City racer

`city_racer` is an original arcade racing game in a procedural city, drawn in
3D in the terminal by `raster3d`: free roam through traffic, or checkpoint
races against AI rivals, with cars that hit each other and the city. Run it in
release mode:

```sh
cargo run --release -p bmux_tui_components --example city_racer \
  --features raster3d,plane,progress-bar,dialog,menu,bar-chart,sparkline
```

The start screen chooses free roam or a race, the number of rivals and laps,
the seed (the city, the traffic and the route all follow it), the time of day,
the contrast and the motion (see below). Controls:

| Key | Action |
| --- | --- |
| ↑ / W | throttle |
| ↓ / S | brake, then reverse from a standstill |
| ← / A, → / D | steer |
| space | handbrake (slides the rear) |
| R | put the car back on the road |
| C | camera: chase, hood, orbit (the wheel zooms the orbit camera, dragging turns it) |
| M | the large map, with the shaded overview of the whole city |
| T | time of day: day, dusk, night, rain, a cycle of day, dusk and night |
| P / Esc | pause menu |
| Q | quit |

Driving needs held keys. A terminal with the kitty keyboard protocol (kitty,
WezTerm, foot, Ghostty and others) reports key releases, so the car stops
accelerating or turning the moment a key comes up: the best controls. Other
terminals report only presses and auto-repeats, so a key counts as held for a
moment after each one: it works, a little less precisely. Flags: `--fps N`
(frame rate, default 30; the simulation always steps at 60 Hz), `--seed N`,
`--free` or `--race`, `--rivals N`, `--laps N`, `--xterm256` or `--dither`
(the 256-colour palette, plain or dithered while the view stands still;
`--dither-always` dithers a moving view too, at three to four times the
output), `--quantize N` (colour channels rounded to multiples of N, 4 by
default; 0 for exact colours), `--hold N` (a cell keeps its colours while they
move less than N per channel), `--cells` (half-block cells even where the
presenter draws pixels), the flags of the next paragraph, `--stats` (frame timings in the HUD),
`--time day|dusk|night|rain|cycle` (the time of day to start in),
`--high-contrast`, `--reduced-motion`, and `--headless [steps]`, which runs the
game core with a scripted driver and prints a summary and step times instead
of opening the terminal (in the world the other flags choose; it builds with
the same features).

The view can be shown in every way `Raster3d` knows, to try each on the terminal
at hand: `--output LIST` (comma separated, the first of them this terminal
shows: `auto`; `pixels` for its best image protocol, as in `--output
pixels,auto`; `cells` for the finest blocks it is known to draw itself,
`half-blocks`, `quadrants`, `sextants`, `octants`, `braille`, or an image with
`kitty`, `sixel` or `iterm2`), `--supersample 1|2|4|8|16` (samples averaged for
each pixel), `--density WxH` (an image's pixels per cell), `--palette
true-color|xterm256|ansi16`, `--dithering none|ordered|diffusion` (in motion
too), `--sixel-colors N` (the registers of a sixel frame with more colours: 128
unless set, 16 for a slow link), `--backend auto|cpu|gpu` (`gpu` needs `city_racer_gpu` of
`bmux_raster3d_gpu`), `--threads N` and `--simd auto|off|avx2`. `--report`
prints what would be chosen here and why, and exits; `--assume-all` takes the
terminal to show everything, for one that is not recognized.

Accessibility, on the start screen or as flags:

- **High contrast** strengthens the scene's contrast, paints the HUD white and
  yellow on black, and paints every rival one vivid blue and all traffic one
  grey, so the player's orange car stands out by brightness as well as hue.
  In either palette the player's car has white roof stripes and each rival a
  glowing roof beacon, and traffic is painted in dull, low-saturation colours,
  so the three are told apart by more than colour.
- **Reduced motion** turns off the camera shake on hard knocks, the field of
  view that widens with speed and the speed lines, and spawns about a third as
  many particles (and less rain).

In a bterm window the same game is drawn at full resolution: the renderer
draws pictures, so the racer draws its view again at the window's pixel
density and shows it as an image over the half-block cells (which stay the
fallback and what the pointer hits); lights, particles and billboards are
drawn into it too:

```sh
cargo run --release -p bterm_native_renderer --example city_racer_window
```

(`--cells` shows the cells only, `--density WxH` sets the pixels per cell,
`--budget N` the most pixels the view is drawn with, a million by default;
`--time`, `--high-contrast` and `--reduced-motion` as in the terminal. Point
lights are binned into tiles of the view, so a night frame at full resolution
costs about what a day frame does plus a few milliseconds.)

It demonstrates:

- `raster3d` at scale: the city's meshes are built once (roads with lane
  markings, stop lines and crossings, kerbs, buildings with window bands as
  per-face colours, parks and trees, lamps, barriers, signals that change
  colour), static items are bucketed in a `UniformGrid` and submitted nearest
  first, cars are instances of one mesh per body tinted by their paint (a
  damaged car darkens and sags), with steered wheels and brake lights; linear
  fog into a sky gradient; one reused frame buffer; buildings far enough that
  the fog hides 40% of them and a storey is under 3 pixels are drawn as plain
  boxes (at night with a glow for their lit windows) and roads without
  markings, far cars as boxes;
- a fixed 60 Hz simulation accumulated from the presentation clock (a keyed
  runtime timer), drawn at a capped frame rate and interpolated between steps;
- a spring-damped chase camera whose field of view widens with speed, a hood
  camera, and `world::OrbitCamera` driven by `world::CameraController`;
- held keys from the runtime's raw input packets (presses, repeats and
  releases, in order), released on focus loss and pause;
- the time of day: a sky, light and fog per setting (and a cycle blending
  them); at night lit windows (a fixed pattern per building), street lamps and
  headlights lighting the scene through `raster3d` point lights in bands, and
  tail lights glowing; rain as `raster3d` streaks along each drop's motion
  past the car, in thick fog;
- particles as `raster3d` sprites and streaks: sparks trailing along their
  flight, a flash (with a burst of light) and debris from impacts, kept a few
  pixels across however far, tyre smoke from slides, all from a seeded
  generator at the fixed step; skid
  marks as road decals that fade; a screen-door (dithered) ghost of the best
  lap; a little camera shake on hard knocks and speed lines at speed;
- billboards on gantries over the race route: live bmux components (the
  position out of the field and the racer chased, the laps as a `bar_chart`,
  the speed as a progress bar and a `sparkline`) on world surfaces in the
  scene's depth buffer, headlines in a block font large enough to read from the
  chase camera, and the rest drawn as text where a board is seen cell for cell
  (a pixel presenter's image is cut away there, so the text shows);
- a HUD of bmux components over the view: progress bars for speed and damage,
  the lap timer, best and last laps, the race position and gate, transient
  messages, and a minimap that is a `plane::Plane` (blocks as zones, roads and
  the race route as connectors, cars and the next gate as items, the player
  selected); the pause and start menus are a `menu` in a `modal_frame`, the
  results a `dialog`.

`tests/city_racer_frames.rs` drives the real front end
(`examples/city_racer/racer/`) with scripted keys and a fixed clock: it
snapshots the start screen, driving behind the chase camera, the moment of a
crash, the pause menu, the race results and an 80 x 24 terminal, and the city
at night, at dusk, in the rain and in high contrast, a crash throwing sparks, a
drift leaving smoke and skid marks, and a billboard close up; checks the
full-resolution image a pixel presenter gets, that a still view repaints
nothing, that the particles replay exactly and that reduced motion calms the
view; races a
scripted driver (pressing and releasing keys) to the finish twice and checks
both runs end in the same state; and checks how presses, repeats and releases
become held controls. `city_racer/README.md` describes the game core.
