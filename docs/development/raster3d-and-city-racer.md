# Solid 3D in the terminal: the raster3d renderer and the city racer plan

The F8 world ([plane foundation plan](plane-foundation-plan.md#f8-projective-planes-and-a-3d-world))
puts components on flat surfaces in perspective and draws them with the cell resampler. It is
the right tool for panels of text in space; it is the wrong tool for solid scenes made of
thousands of small coloured triangles that hide each other (a city, cars, a road). This document
designs a second, independent path for those scenes: a z-buffered triangle rasterizer that draws
into a caller-owned pixel buffer and paints that buffer into cells. It also lays out the phases
of the example that motivates it, an original driving game set in a generated city
(`city_racer`), so that later phases follow one plan.

## Status

- **R0** (this document): done.
- **R1** (the rasterizer, feature `raster3d` of `bmux_tui_components`): done; see
  [R1 results](#r1-results) and [R1 measurements](#r1-measurements).
- **R2** (billboards: textured quads, world surfaces in the depth buffer, input through it):
  done; see [Surfaces in the depth buffer (R2)](#surfaces-in-the-depth-buffer-r2),
  [R2 results](#r2-results) and [R2 measurements](#r2-measurements).
- **R3** (the game core, in `examples/city_racer/game/`): done; see the example's
  `README.md`.
- **R4** (the playable example): done; see [R4 results](#r4-results) and
  [R4 measurements](#r4-measurements).
- **R2, R5 and R6**: planned; see [City racer plan](#city-racer-plan).
- **R5 and R6**: planned; see [City racer plan](#city-racer-plan).

## Purpose and scope

`raster3d` draws solid meshes: triangles with colours, lit by one directional light and an
ambient term, hidden by a depth buffer, faded into a sky colour by distance. It knows nothing
about games, cities or cars; the city racer is an application of it, as the plane showcase is of
the plane.

The F8 world stays what it is: the way to show components (live tables, text, charts) on
surfaces in space, with input routed through each surface's inverse projection. The two meet in
R2, where F8 surfaces become textured quads inside the same depth buffer (see
[Surfaces in the depth buffer (R2)](#surfaces-in-the-depth-buffer-r2)).

## Pixels and cells

The renderer draws into a `FrameBuffer` of pixels: `width` pixels per row and `2 · rows`
pixel rows for a viewport of `width × rows` cells, two pixels per cell stacked vertically. Each
pixel holds a true colour (`bmux_color::Rgb`) and a depth.

A buffer is painted into a `PaintCx` region one cell per pixel pair, through the half-block
glyph `▀` (U+2580): the foreground is the upper pixel and the background the lower one. A cell
whose two pixels are equal is painted as a space with that background, so a flat region
compresses well and survives terminals whose half-block glyph does not reach the cell edges
exactly. Every cell is written with `PaintCx::replace_cell`, the normal paint path: the frame's
diffing, damage tracking, picture recording and the picture cache all see ordinary cells, and a
HUD (any component) is painted over the 3D view afterwards like any other overlay.

A pixel is half a cell tall, so with the default cell aspect of 2 (a cell twice as tall as it is
wide) pixels are square. The lens is the F8 `world::Lens` over the pixel grid (`width × 2 ·
rows`, aspect `cell_aspect / 2`): the same field-of-view and principal-point conventions as the
world, at twice the vertical resolution. Its principal point sits on pixel row `2 · floor(rows /
2)`, the world's cell row doubled (for an odd number of rows, one pixel above the buffer's
middle), so a world surface's cell lands on exactly the two pixels under it.

**Palettes.** `PaintOptions::palette` chooses true colour (default) or the xterm 256-colour cube
and grey ramp (indices 16 to 255, which terminals do not redefine), mapped arithmetically per
channel, never by searching. With `dither`, an ordered 4 × 4 Bayer threshold is added per pixel
before quantizing, so gradients (fog, Gouraud shading) band less. Quantizing happens only at
paint time; the buffer always holds true colour.

## API

The module `bmux_tui_components::raster3d` (feature `raster3d`, which enables `world` for its
camera and vectors):

- **Meshes.** `Mesh` holds vertices (position `world::Vec3`, colour, optional normal) and
  triangles (three vertex indices and an optional face colour that overrides the vertex
  colours), a `Material` (shading `Flat`, `Gouraud` or `Unlit`, `emissive` in `[0, 1]`,
  `cull_back_faces`, default true) and bounds kept up to date as it grows (a box, and the
  sphere around it). Vertices and triangles are added with `push_vertex`,
  `push_vertex_with_normal` and `push_triangle` (which refuses out-of-range indices). Builders,
  each also a `push_*` method that adds to an existing mesh: `Mesh::cuboid` (an axis-aligned
  box; `push_cuboid` takes one colour per face), `Mesh::quad` (four corners),
  `Mesh::extruded` (a footprint polygon in the `xz` plane raised between two heights, with
  wall and roof colours and an open bottom; convex or simple concave footprints in either
  orientation, the roof triangulated by ear clipping),
  `Mesh::cylinder` (around `y`, with smooth side normals for Gouraud shading) and
  `Mesh::append` (another mesh through a transform, to bake static geometry into one mesh).
  Front faces are counter-clockwise seen from outside (right-handed, `y` up).
- **Instances.** `Transform` (translation, yaw, pitch and roll in radians as in
  `world::direction`, per-axis scale) compiles once to an `Affine` (a 3 × 3 matrix and a
  translation, through `libm` sine and cosine). `Instance` is an `Affine` and an optional tint
  (multiplied into every colour), so one car mesh draws every car.
- **The view.** `View::new(&camera, cells, cell_aspect)` is the pixel lens plus the frustum's
  planes in camera space; `None` when the camera has no basis or the viewport is empty (nothing
  is drawn, as in F8). `View::sphere_visible` and `View::box_visible` test bounds against the
  frustum.
- **The environment.** `Environment`: the sky colour, a `DirectionalLight` (direction toward
  the scene, colour), an ambient level, and `Fog` (`None`, `Linear { start, end }` or
  `Exponential { density }`, in view depth).
- **Drawing.** `Rasterizer` is caller-owned scratch (transformed vertices), reused every frame.
  `Rasterizer::begin(&mut frame, &view, &environment)` resizes the buffer when the viewport
  changed and clears it to the sky; `Rasterizer::draw(&mut frame, &view, &environment, &mesh,
  &instance)` culls the instance by its bounding sphere and draws its triangles (given a view
  of another pixel size than `begin`'s, it resizes and clears the buffer first, losing what was
  drawn);
  `Rasterizer::finish(&mut frame, &environment)` applies fog once per covered pixel.
  `RasterStats` counts instances culled and drawn, triangles submitted, clipped, culled and
  rasterized, and pixels written.
- **Output.** `FrameBuffer::paint(cx, x, y, &options)` paints the buffer with its top-left
  cell at local `(x, y)`; `FrameBuffer::cell` gives one cell's glyph and style.
  `FrameBuffer::pixel`, `depth` and `digest` read it back (for tests and for picking: the depth
  under a cell is what a pointer hits). `xterm_256` is the palette's arithmetic quantizer.
- **Textures.** `Texture` is a grid of texels, each a colour or transparent:
  `Texture::from_fn` (a procedural pattern), `Texture::from_picture` /
  `rasterize_picture` (a picture's cells, two texels per cell; see
  [Surfaces in the depth buffer (R2)](#surfaces-in-the-depth-buffer-r2)). `TexturedQuad`
  holds four corners (top-left, top-right, bottom-right, bottom-left as seen from the front)
  and their texture coordinates: `TexturedQuad::new`, `placed` (a world `Placement` and size),
  `ground` (a decal lying flat) and `tiled`. `TextureMaterial` chooses `Unlit` or `Flat`
  shading with `emissive`, `two_sided`, `Wrap::Clamp` or `Wrap::Repeat`, and a `depth_bias`
  (`TextureMaterial::DECAL` sets it for road markings).
  `Rasterizer::draw_textured(&mut frame, &view, &environment, &quad, &texture, &material, tag)`
  draws one, writing `tag` into each pixel it shows (`FrameBuffer::tag`; meshes and the sky
  write `0`).
- **World surfaces.** `SurfaceRaster` (caller-owned) draws a `world::World`'s surfaces into the
  buffer as textured quads (`draw`), paints the buffer with optional text cells (`paint`,
  `SurfaceStyle`, `TextMode`), and routes pointer input through the depth buffer
  (`surface_at`, `route`, over `world::WorldInput::route_with`).
- **Bucketing.** `UniformGrid::build(cell, items)` buckets bounding spheres (`(id, centre,
  radius)`) in the `xz` plane, once, for a static city; the few moving objects (cars) are
  drawn directly and left to the per-instance cull. `UniformGrid::query(&view, max_distance, &mut
  out)` writes the ids whose buckets meet the frustum's footprint (out to `max_distance`) and
  whose spheres pass the frustum test, sorted ascending, into a caller-owned `Vec`; callers
  submit only those. Each item is reported once however many buckets it spans (a generation
  stamp per item, no set, no allocation after the first query). An item is entered in every
  bucket its footprint meets and a query visits every bucket the view's footprint meets (at
  most about a million), so pick a cell about the size of a typical item and split or draw
  directly the few huge ones (a whole-city ground plane) rather than bucket them with a fine
  cell.

## Clipping

Vertices are transformed into camera space through the instance and the lens basis (fused
multiply-adds). Each triangle is tested against six planes in camera space: near (`z ≥ near`),
far (`z ≤ far`) and the four sides of the viewport widened by a guard band of two pixels
(`fx · x + (cx + 2) · z ≥ 0` and its three siblings). A triangle wholly outside one plane is
dropped; one wholly inside every plane takes the fast path; any other is clipped
(Sutherland–Hodgman, up to nine vertices, in fixed arrays) and drawn as a fan. Clipping happens
before the divide by depth, so a vertex behind the camera never reaches a division, and every
projected coordinate lies inside the guard band: huge world coordinates stay bounded on screen.

The point where a clip plane cuts an edge is computed from the edge's endpoints in a canonical
order (lexicographic by their camera-space coordinates), so two triangles sharing a clipped
edge compute bit-identical points and stay watertight at the near plane.

A triangle with a non-finite vertex, or one whose projected area is zero (edge-on or
degenerate), is skipped. No NaN or infinity reaches the buffer.

## Rasterizing and depth

Projected vertices snap to a fixed-point grid of 1/256 pixel, and coverage is decided by
integer edge functions at pixel centres with the top-left fill rule: a pixel on an edge shared
by two triangles belongs to exactly one of them, so nothing is painted twice or left as a crack.

Depth is `1/z` (view depth), which is affine in screen space and so interpolated exactly by the
barycentric weights; the buffer stores it (`0` is the cleared sky, larger is nearer), and a
pixel is written when its `1/z` is strictly greater than the stored one (the first drawn of two
equal depths wins, deterministically by submission order). Colours are interpolated
perspective-correctly (colour / z, divided by the interpolated `1/z`).

## Shading and fog

`Flat` shading lights each triangle with its world-space normal (the cross product of its
transformed edges, so any transform, including non-uniform scale and mirroring, lights
correctly); `Gouraud` lights each vertex with its normal transformed by the inverse transpose
of the instance's matrix (falling back to the face normal for vertices without one) and
interpolates the colours; `Unlit` takes the colours as they are. The light is Lambertian:
`ambient + (1 − ambient) · max(0, n · −direction)`, multiplied by the light colour, then mixed
toward full brightness by the material's `emissive` (headlights, windows, signs). A two-sided
triangle seen from behind is lit with its normal flipped.

Fog is applied once per covered pixel after every draw (`Rasterizer::finish`), not per
fragment, so overdraw does not pay for it: the pixel's colour is mixed toward the sky by
`clamp((z − start) / (end − start), 0, 1)` (linear) or `1 − exp(−density · z)`
(exponential, `libm::exp`). Pixels nothing covered are already the sky.

## Culling and submitting large scenes

Three levels, from coarsest:

1. **Buckets** (`UniformGrid`): a city's static instances are bucketed once by their bounding
   spheres. Each frame the caller asks for the ids near the view, within a distance it chooses
   (usually the fog's end, beyond which everything is sky anyway), and draws only those.
2. **Instances**: `Rasterizer::draw` tests the instance's bounding sphere (the mesh's, moved by
   the transform and grown by `Affine::stretch`, an upper bound of how much the transform
   lengthens anything) against the frustum and skips it whole; an instance wholly inside
   skips the per-triangle plane tests too.
3. **Triangles**: per-triangle plane tests and back-face culling, then clipping.

Draw order does not change the image except for exact depth ties, but drawing near to far lets
the depth test reject hidden pixels before they are shaded; a caller that cares sorts the
queried ids by distance (the grid returns them by id, for determinism).

## Surfaces in the depth buffer (R2)

R2 composites F8 surfaces (components) into the solid scene: a billboard on a building, a
screen in a car, a menu standing in the street, and flat textured quads (road markings) on the
ground. All of it is generic.

**Textured quads.** `Rasterizer::draw_textured` draws a `Texture` on a `TexturedQuad` as two
triangles through the mesh path (sphere cull, plane tests, Sutherland–Hodgman clipping in
camera space, fixed-point coverage with the top-left rule), with the texture coordinates in
place of colours: interpolated as `u / z` and `v / z` and divided by the interpolated `1 / z`,
so they are perspective-correct, and the nearest texel sampled per pixel (no filtering: one
texel per pixel, deterministic). A transparent texel writes neither colour nor depth, so what
lies behind it shows. The quad is lit by its normal (`Flat`, with `emissive`) or shown as it is
(`Unlit`, the default for screens and signs), one- or two-sided. Every pixel it writes takes
its tag; meshes and the sky write `0`, so the buffer records which quad each pixel shows.

**Decals.** A decal lies in the plane of the ground it marks, so its `1 / z` and the ground's
agree only up to rounding and vertex snapping: two coplanar triangles whose vertices snap to
the 1/256-pixel grid differently disagree by up to `1 / z`'s change over a fraction of a pixel,
which near the horizon is far more than rounding. A quad with a `depth_bias` (`DECAL`: `1e-6`
of its `1 / z`) is also moved nearer by its `1 / z` gradient over 1/64 pixel (a slope-scaled
bias), so it wins against the ground in either draw order and still loses to anything standing
on it. `Texture::from_fn` makes the small procedural textures (dashes, a zebra crossing), and
`TexturedQuad::ground(..).tiled(1, n)` with `Wrap::Repeat` repeats one along a road.

**Pictures as textures.** `Texture::rasterize_picture` turns a picture's cells into texels, two
per cell stacked vertically, as half-block output shows a cell's two pixels. Each half takes the
cell's background mixed toward its foreground by how much of that half the glyph inks: exactly
for the block elements (`▀ ▄ █`, eighths, quadrants, shades), by dot count for Braille, and as
a constant `TEXT_INK` (0.3) for any other visible glyph, whose shape one texel cannot hold (the
F7 reference rasterizer makes the same choice with a centred block of ink). Reversed cells swap
their colours; `Color::Default` takes `TextureOptions`' defaults. Cells the picture never wrote
(or only restyled) are transparent, cells it drew over without a background of their own show
only their ink, and with `transparent_background` a cell on the default background is
see-through except where its glyph inks (letters on a gantry over the road).

**Text mode.** Two texels per cell cannot draw a glyph. Where a surface is seen nearly cell for
cell (`TextMode::Legible { tolerance }`: it faces the camera, crosses no clip plane, and at its
corners a local column and row each land within `tolerance` cells of one terminal column and
row), `SurfaceRaster::paint` draws its picture through its projection (the cell resampler, as
the world draws it) over the painted buffer, in row runs of the cells whose two pixels both
carry its tag. A cell anything hides, even half of, stays pixels, so occlusion stays exact per
pixel and the text never shows through a building. Text cells are not fogged; the mode is off
by default.

**World surfaces.** `SurfaceRaster` draws a `World` into the buffer instead of over the
terminal. With `World::layout` and a `View` from the same camera and aspect: meshes first,
then `SurfaceRaster::draw` records each placed surface's picture through the frame's picture
cache under the identity `World::paint` uses (the two share one cache entry, and a surface with
a declared revision is recorded once per content revision), rasterizes it into its texture only
when the recording is not the one the texture was made from (`Picture::same`, so the cache and
its verification decide validity; a verifying cache, or none, rebuilds every frame), and draws
it as a quad with a tag of its own; then `Rasterizer::finish` (fog) and `SurfaceRaster::paint`.
Painter's layers do not apply: the depth buffer orders everything. Tags are reserved: a
`SurfaceRaster` tags surfaces from `SurfaceRaster::FIRST_TAG` (the upper half of the tag space)
up, or from a first tag set with `with_first_tag`, and remembers the `SurfaceId` each tag
stands for; quads a caller draws into the same frame use tags below that range.

**Input.** `SurfaceRaster::surface_at(layout, frame, point)` picks the surface whose tag the
cell's upper pixel (else its lower pixel) carries, finds it in `layout` by its `SurfaceId` (not
by its position, since the painter's order changes as the camera moves), and localizes the cell
through that surface's mapping exactly as `WorldLayout::surface_at` does
(`PlacedSurface::to_local`, the mapping `EventCx::with_mapping` routes through). A cell whose
pixels show a mesh, the sky or a caller's quad routes nothing, however much of a surface lies
behind it. Because a cell's two pixels sample texels a quarter of a cell above and below its
centre, the texel a pixel shows can be one local row (at a slant, one column) away from the
cell the click is routed to; measured, that happens in 15–25% of a surface's cells and is never
more than one cell. `SurfaceRaster::route` is a
`WorldInput` routing with that pick (`WorldInput::route_with`): focus, pointer capture, the
wheel and keys going to the focused surface are the world's rules, unchanged.

## Full resolution on pixel presenters (R5)

A presenter that declared the F7 pixel path (bterm's window, the web presenter) can show the
buffer itself rather than its half-block cells: the application paints the cells as usual (they
stay the fallback and the interaction authority) and stages the buffer as an image contribution
over the same area, rendered at the presenter's pixel size. R5 adds a `FrameBuffer::render_at`
path that draws the same scene at a chosen pixel size (for example 8 × 16 pixels per cell) and
measures it; nothing about the scene or the game changes.

## Determinism

The same scene, camera and environment produce a bit-identical buffer on every system:

- arithmetic is IEEE basic operations and fused multiply-adds; transcendentals are `libm`
  (`sin`, `cos`, `tan` for the lens, `exp` for fog, `sqrt` is IEEE);
- coverage is integer arithmetic on snapped coordinates;
- iteration orders are fixed (submission order, ascending ids from the grid); there is no hash
  map anywhere in the path, and no clock or random number is read;
- `FrameBuffer::digest` (FNV-1a over every pixel's colour and depth bits) pins it in tests.

The game built on it (R3) adds a fixed simulation timestep and a seeded generator, as the
simulation rules require.

## Performance budget

A terminal frame of 200 × 60 cells is 24,000 pixels. The budget for a city-sized scene (about
5,000 triangles: buildings, a road grid and a dozen cars) is under 4 ms a frame for rendering
and painting the cells, and no allocation in a steady state: the buffer, the rasterizer's
scratch and the grid's output are all caller-owned and reused. `raster3d_bench` measures it;
see [R1 measurements](#r1-measurements).

## R1 results

R1 landed as designed above, in `packages/tui-components/src/raster3d/` (feature `raster3d`,
in `all`). Evidence:

| Area | Tests (`raster3d::tests` unless named) |
| --- | --- |
| Fill rule | `shared_edges_are_painted_exactly_once` (jittered grids of triangles and grids with every interior vertex on a pixel centre, random diagonals and windings, seeded: every pixel covered exactly once), `a_fan_around_a_pixel_centre_covers_each_pixel_once`, `degenerate_triangles_cover_nothing` |
| Interpolation | `colour_is_interpolated_with_perspective` (an unlit strip from black to white receding along the view: every pixel's grey is `255 · depth / 100` to within one step, which screen-linear interpolation misses several-fold near the camera) |
| Clipping | `near_plane_crossing_draws_only_in_front` (every depth within the planes), `points_behind_the_camera_never_draw` (a triangle reaching behind the eye is cut at the near plane, never wrapped through infinity), `clipping_covers_exactly_the_viewport_for_a_huge_plane` (a wall of 2·10^6 units crossing four planes: every pixel exactly once, at its depth), `clipped_shared_edges_stay_watertight` (300 seeded oblique walls of jittered, randomly split triangles running behind the camera beside the view, so triangles cross the near and a side plane at once: no hole, every depth within the planes), `huge_and_degenerate_input_stays_finite` (10^12 and 10^30 coordinates, collinear, point, edge-on, NaN, infinite, through the eye, scales of 10^12 and 10^-12) |
| Depth | `interpenetrating_boxes_resolve_per_pixel` (each pixel shows the nearer of the two boxes rendered alone, in both orders, both boxes winning somewhere), `nearer_draws_win_whatever_the_order` |
| Shading | `flat_lighting_follows_the_normal` (the exact Lambert value, back faces lit from behind or culled), `gouraud_interpolates_vertex_light`, `emissive_ignores_the_light` |
| Fog | `fog_fades_toward_the_sky_with_distance` (linear values exactly, exponential monotonic, degenerate settings within `[0, 1]`) |
| Culling | `instances_outside_the_frustum_are_culled`, `the_grid_returns_each_visible_item_once` (600 seeded items, five headings: sorted, each once, nothing the frustum test rejects, everything whose centre shows) |
| Meshes | `builders_face_outward` (cuboid, cylinder, concave extrusion), `transforms_turn_scale_and_mirror` (yaw and pitch carry `+z` to `world::direction`, normals under non-uniform scale; a mirrored instance and a mirrored `append` of a box give the box's own picture, pixel by pixel in colour and depth, so their front faces are the ones drawn) |
| Output | `xterm_palette_maps_cube_and_grey_exactly`, `a_resized_buffer_keeps_its_allocation` |
| Determinism | `the_same_scene_gives_the_same_digest` (pinned digest `f00fb1fbf79dc123`); `raster3d_bench::steady_state_frames_allocate_nothing` (no allocation in a steady-state render, true-colour paint or dithered paint; the same digest from a fresh city) |
| Frames | `tests/raster3d_frames.rs`: a box street in fog with two cars, interpenetrating meshes (Gouraud cylinder through a box), a checkerboard ground crossing the near plane in exponential fog, the street in the dithered xterm palette, and a HUD painted over the street; each also replayed from its picture and through the picture cache |

## R1 measurements

`raster3d_bench` (`cargo test --release -p bmux_tui_components --features all --lib
raster3d_bench::raster3d_metrics -- --ignored --nocapture`): the city of
[Performance budget](#performance-budget), 4,824 triangles (150 instanced buildings, 600
instanced ground tiles, 12 cars of 152 triangles), driven down a street at 200 x 60 cells
(200 x 120 pixels) in linear fog, 120 timed frames after eight warm-up frames. Apple M5 Pro
shared with other builds (load average 14–17); two runs, median (fastest) in ms; Frame is the
median render plus the median paint (not the median of whole frames); allocations are per
frame on the drawing thread:

| Scenario | Render | Paint | Frame | Allocations |
| --- | ---: | ---: | ---: | ---: |
| True colour, grid query | 0.43–0.49 (0.36) | 0.16–0.19 (0.15) | 0.59–0.68 | 0 |
| Dithered xterm 256, grid query | 0.43–0.48 (0.38) | 0.33–0.44 (0.30) | 0.77–0.92 | 0 |
| True colour, every instance submitted | 0.44–0.49 (0.38) | 0.16–0.21 (0.15) | 0.60–0.70 | 0 |

A frame draws about 355 of the 762 instances, rasterizes about 1,650 triangles (175 of them
clipped) and writes 33,252 pixels (1.4 per pixel), about a sixth of the 4 ms budget. The grid
saves little at this size (a sphere test per instance is cheap); it is what keeps a larger city
from costing a test per instance. Quantizing to the xterm palette with dithering roughly
doubles the paint. The last frame's digest is the same in all three scenarios.

## R2 results

R2 landed in `packages/tui-components/src/raster3d/` (`texture.rs`, `surfaces.rs`, the textured
path in `raster.rs`, tags in `frame.rs`) with `world::WorldInput::route_with`. Evidence:

| Area | Tests (`raster3d::surface_tests` unless named) |
| --- | --- |
| Occlusion | `a_building_hides_a_billboard_per_pixel` (a box crossing a sign's plane, drawn before and after it: every pixel shows the nearer of the two rendered alone, with its colour and tag, and each wins somewhere) |
| Perspective | `texture_coordinates_are_interpolated_with_perspective` (a floor of 120 texel rows receding 60 units: every pixel shows exactly the texel its ray meets, away from texel edges) |
| Transparency | `transparent_texels_show_what_lies_behind` (a checkered sign over a wall, drawn before and after it: every pixel of the sign's footprint not showing an opaque texel shows the wall, with the wall's own depth, untagged) |
| Decals | `decals_lie_on_the_ground_whatever_the_order` (a dashed line on the road: the same buffer and tags drawn before or after the road; a block standing on it hides it) |
| Pictures | `texels_follow_the_cells_of_the_picture` (selected and plain rows, text tinted by `TEXT_INK`), `block_glyphs_ink_their_halves` (`▀ ▄ █`, a space, an unwritten cell) |
| Input | `input_reaches_only_the_surface_the_depth_buffer_shows` (a projective surface partly behind a post: every cell's press selects the row the depth buffer and the mapping show, and cells the post hides route nothing although the world's own pick would take them), `the_wheel_and_a_capture_follow_the_world_rules`, `picking_goes_by_surface_identity_not_painter_order` (a layout placing another surface where the drawn one was picks nothing; a caller's quad with a small tag is never a surface) |
| Cache | `textures_are_built_once_per_recording` (12 frames of a moving camera: at most three rasterizations, the rest reused; a content change rebuilds once; no cache rebuilds every frame), `raster3d_bench::billboard_frames_rebuild_only_what_changed` (six boards, one changing: one texture rebuilt per frame, the same digest every run) |
| Text mode | `legible_surfaces_are_drawn_as_text_where_unhidden` (all 96 cells as text head-on; a post in front keeps its cells as pixels; off by default and at a slant) |
| Lens | `an_odd_viewport_puts_cells_on_their_pixels` (17 rows: each cell the world maps a surface to is exactly a cell whose two pixels carry its tag) |
| Frames | `tests/raster3d_frames.rs`: `raster3d_billboards` (the street with a hanging sign behind a lamp post, a see-through gantry sign and a zebra crossing) and `raster3d_billboard_text` (a board as text with a crate hiding a corner); the earlier five snapshots unchanged |

## R2 measurements

`raster3d_bench` gained two scenarios that paint through a `Terminal` with a picture cache (not
verifying, as in a release build), diffing and encoding each frame as a driver does: `terminal`,
the R1 city alone, and `billboards`, the city plus six live components (24 × 8 cells each, the
farthest changing every frame) standing beside the street, drawn through a `SurfaceRaster`.
Their recording, textures and quads, the fog and the terminal's draw count in the paint time.
Same machine (load average 22–27), two runs, median (fastest) in ms:

| Scenario | Render | Paint | Frame | Allocations (render, paint) |
| --- | ---: | ---: | ---: | ---: |
| Through a terminal, city alone | 0.43–0.46 (0.40) | 0.23–0.25 (0.21) | 0.66–0.71 | 0, 23 (7.4 KB) |
| Through a terminal, six live billboards | 0.41–0.44 (0.37) | 0.28–0.29 (0.24) | 0.69–0.73 | 0, 147 (20 KB) |

The six billboards add about 0.03 ms a frame (the render column moves the fog into the paint):
five textures reused and one rebuilt from its new recording, six quads (586 more pixels
written). The boards stand 40 to 110 units from the camera and together cover about 0.24% of
the 200 × 60 frame, so this measures the per-surface bookkeeping, not textured fill: a near
board filling the screen costs a textured fill of every pixel it covers (and, when its content
changes, a rebuild of its 24 × 16 texels), which this scenario does not measure. The extra allocations are the picture cache's per-surface bookkeeping (identities and
layouts); rasterizing and drawing textures allocate nothing once their textures are sized. The
R1 scenarios measured in the same runs were unchanged (true colour 0.59–0.60 ms a frame, same
digest).

## R4 results

`examples/city_racer` is a playable game (features `raster3d`, `plane`, `progress-bar`,
`dialog`, `menu`); `examples/README.md` gives the command and the controls. Its front end is
`examples/city_racer/racer/`, shared with `tests/city_racer_frames.rs`:

- **Scene** (`scene3d.rs`): built once from the game's `City`. Each block (kerb slab, sidewalk,
  plaza or park, and its buildings: a shopfront, then floors of wall and window bands as
  per-face colours, a roof, a plant room on tall ones), each road (asphalt, a double centre
  line, dashed lane lines, stop lines, zebra crossings) and each intersection is baked into one
  mesh; barriers are baked in runs; trees, lamps and signal poles are instances of shared meshes.
  The 1,276 static items (81,318 triangles as placed, seed 42) are bucketed once in a
  `UniformGrid` (24 m cells); a frame queries it out to the fog's end and submits what it
  returns nearest first, then the cars, the ghost, the next race gate and the ground. Signal
  heads are drawn with the intersections the grid returns, in their current aspect. Cars are
  instances of one body mesh per body size (white, tinted by the paint; damage darkens the
  tint and lowers and leans the body), with lights (brake lights on a second mesh) and steered
  wheels within 80 m. Linear fog from 70 to 230 m fades into the horizon colour, and pixels
  nothing covers are painted as a sky gradient from the horizon (found by projecting a far
  point straight ahead) to a zenith blue, so the fog meets the sky without a seam. The frame
  buffer, the rasterizer's scratch and the grid's output are reused every frame.
- **Hook for R2**: `Scene3d::submit_billboards` is called after the opaque scene and before
  the fog, where billboards will be drawn into the same depth buffer; it draws nothing yet.
- **Time** (`app.rs`): the runtime's frame timer hands in instants; each frame adds the time
  since the last (at most a quarter of a second) to an accumulator in sixtieths of a
  nanosecond, so 60 Hz steps are exact, runs the steps due, and draws the cars that fraction of
  the way between their last two poses. The frame rate is capped by the timer (`--fps`, 30 by
  default). Nothing reads a clock, so a fixed clock replays a game exactly.
- **Cameras** (`camera.rs`): a chase camera on a critically damped spring advanced with the
  fixed steps (interpolated between them), pulled back and widened (58° to 80°) with speed; a
  hood camera; and `world::OrbitCamera` around the car, turned and zoomed by
  `world::CameraController` (drag, wheel). `C` cycles them.
- **Input** (`run.rs`, `keymap.rs`): the runtime's raw packets (`start_raw_packets`), keys
  and the mouse through one ordered channel so a release never overtakes its press, resizes
  through the runtime. A keymap binds every key once and writes the help. `game::input` holds
  the driving keys: exact holds once any release has been seen, the legacy press-and-repeat
  window before; focus loss (`run.rs` turns on the terminal's focus reports) and pause
  release everything, and a release ends its key's hold whatever modifiers come with it.
- **HUD** (`hud.rs`, `minimap.rs`): panels of styled lines, progress bars for speed and
  damage, the lap timer, best and last laps, position and gate, banners for gates, laps,
  crashes and the countdown, and the key help. The minimap is a `plane::Plane`: blocks are
  zones, roads and the race route are connectors between points (so no arrowheads), cars and
  the next gate are items (the player selected and labelled); `M` shows a larger map with the
  plane's shaded overview of the whole city. The start and pause menus are a `menu` in a
  `modal_frame`, the results a `dialog` with actions.

| Area | Tests (`tests/city_racer_frames.rs`) |
| --- | --- |
| Frames | `start_screen` (the start menu over the orbiting city, and a seed change rebuilding it), `driving_behind_the_chase_camera`, `a_crash_darkens_the_car_and_says_so`, `pause_menu_freezes_the_game` (no frame is scheduled and no step runs while paused; a stall is not replayed after), `a_small_terminal_keeps_the_hud` (80 x 24, also replayed from its picture and through the picture cache) |
| Playthrough | `a_scripted_driver_finishes_a_race`: a driver following the racing line by pressing and releasing keys (and pressing `R` when stuck) finishes a one-lap race against two rivals through the real front end; the results dialog is snapshotted; a second run reaches the same `World::digest` |
| Input | `keys_map_to_controls` (arrows and WASD, either case, space; ctrl+c quits; a release counts with any modifiers), `a_release_ends_a_hold_exactly` (exact holds after the first release, a tap shorter than a frame, a release with ctrl held, focus loss), `a_legacy_press_holds_for_a_while` (one press holds for its window, presses as auto-repeat keep the hold), `pause_releases_held_keys` |
| Clock | `frames_between_steps_interpolate` (a half-step frame draws the car halfway between its last two poses), `a_long_stall_is_capped` (ten seconds without a frame run a quarter of a second of steps) |
| Other | `cameras_cycle` (each camera draws the city), `reset_puts_the_car_back_on_the_road`, `the_gate_count_starts_at_zero` (the HUD shows gate 0 before the start line) |

## R4 measurements

`racer_frame_metrics` (`cargo test --release -p bmux_tui_components --features
raster3d,plane,progress-bar,dialog,menu --test city_racer_frames racer_frame_metrics --
--ignored --nocapture`): a race with 5 rivals and 40 traffic cars at 200 x 60 cells, driving at
speed down the route behind the chase camera, 144 frames at 30 fps after 16 warm-up frames,
drawn by a `Terminal` into memory. Render is the 3D scene (begin, grid query, draws, fog),
paint is its cells, HUD is the HUD and the minimap; the whole draw adds the terminal's diff and
output. Apple M5 Pro shared with other builds (load average 14 to 17), two runs, medians in
ms:

| Palette | Render | Paint | HUD | Whole draw | Bytes per frame (median, p90, max) |
| --- | ---: | ---: | ---: | ---: | ---: |
| True colour | 1.18–1.22 | 0.24 | 0.08 | 1.71–1.81 | 46,480, 51,630, 57,109 |
| xterm 256 | 1.19–1.21 | 0.35 | 0.08 | 1.80–1.82 | 31,650, 36,460, 41,130 |
| xterm 256, dithered | 1.17–1.22 | 0.43–0.46 | 0.08 | 2.15–2.25 | 158,661, 195,754, 239,712 |

A frame draws 192 of the 1,276 static items and the 46 cars: 9,104 of 23,822 submitted
triangles reach the rasterizer and 26,537 pixels are written (1.1 per pixel). The whole frame is under a quarter of the 8 ms budget. The output is
what a moving 3D view costs: nearly every cell changes every frame, so a true-colour frame
writes about 4 bytes per cell (runs of equal colours share their escape sequences); the
256-colour palette writes a third less, and dithering, which makes neighbouring cells differ,
writes three to four times as much. At 30 fps a true-colour view is about 1.4 MB/s.

## City racer plan

An original arcade driving game in a generated city: the player's car, traffic, and collisions
between them, rendered by `raster3d` at terminal frame rates. Everything here is new; no name,
track, character, artwork or music comes from an existing game. The phases:

- **R0: this plan.** The design above and the phases below.
- **R1: the rasterizer.** Feature `raster3d`: meshes, instances, the view, clipping, depth,
  shading, fog, culling, the grid, half-block output, tests and the bench.
- **R2: billboards** (done). F8 surfaces as textured quads in the depth buffer (signs, a
  dashboard screen, the pause menu in the street), with input through the depth buffer and
  each surface's mapping; plus flat textured quads for road markings.
- **R3: the game core** (in the example, not in the library): a fixed-timestep simulation
  (60 Hz, accumulated from the presentation clock), a seeded city generator (a road grid,
  blocks, buildings of varied heights and colours, parks), the car model (throttle, brake,
  steering with speed-dependent grip, a simple drift), traffic following lanes with spacing,
  and collisions: oriented boxes in the ground plane, separated along the axis of least
  penetration, with an impulse response, so the player's car bumps and pushes traffic and is
  stopped by buildings. Pure, deterministic and tested headless (a recorded input sequence
  yields the same positions and digests every run).
- **R4: the example** `examples/city_racer`: chase camera with lag and speed-based field of
  view, a HUD (speed, lap or checkpoint timer, minimap) painted as components over the view,
  keys through a keymap, pause, a checkpoint race through the city; frame snapshots of key
  states and a headless playthrough test.
- **R5: performance and presenters.** Profiling at 200 × 60 and larger; near-to-far
  submission, level of detail for far buildings, the grid tuned; the F7 pixel path so pixel
  presenters show the scene at full resolution (see
  [Full resolution on pixel presenters (R5)](#full-resolution-on-pixel-presenters-r5)).
- **R6: polish.** Day and night palettes (emissive windows, headlights), weather by fog,
  particles for impacts as small billboards, sound cues left to the host, a ghost of the best
  run, accessibility (a high-contrast palette, reduced motion).
