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
- **R5** (performance and presenters): done; see
  [Full resolution on pixel presenters (R5)](#full-resolution-on-pixel-presenters-r5),
  [R5 results](#r5-results) and [R5 measurements](#r5-measurements).
- **R6** (polish: time of day, night lights, particles, billboards, the ghost,
  accessibility): done; see [R6 results](#r6-results) and
  [R6 measurements](#r6-measurements).
- **Final polish** (fast point lights, streaks, legible boards on pixel presenters,
  readable standings, rain and sparks): done; see [Final polish](#final-polish).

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
before quantizing, so gradients (fog, Gouraud shading) band less. The threshold is anchored to
the screen and depends on nothing else, so a buffer that does not change paints the same cells
every frame. `PaintOptions::quantize` rounds each channel to a multiple of a step first (`0`, the
default, leaves colours exact). Quantizing happens only at paint time; the buffer always holds
true colour.

**Holding colours.** `ColorHold` (caller-owned, opt-in) remembers the two colours each cell
showed last; `FrameBuffer::paint_held` (or `ColorHold::hold` in a caller's own paint loop) keeps
them while both new pixels stay within a threshold per channel of them, so a cell whose shading
drifts by a step or two is not rewritten. A held cell is never farther than the threshold from
the scene. It helps a slowly changing view; a moving one changes most cells by more than any
threshold that keeps the look, and holding breaks runs of equal colours that would have shared
their escape sequences (see [R5 measurements](#r5-measurements)).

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
  is drawn, as in F8). `View::with_density(.., [dx, dy])` is the same view at `dx × dy` pixels
  per cell (`View::new` is `[1, 2]`), for a presenter that shows pixels (see
  [Full resolution on pixel presenters (R5)](#full-resolution-on-pixel-presenters-r5)).
  `View::sphere_visible` and `View::box_visible` test bounds against the frustum.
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
  cell at local `(x, y)` (`paint_held` through a `ColorHold`); `FrameBuffer::cell` gives one
  cell's glyph and style. `FrameBuffer::image_payload` is the buffer as RGB pixels and
  `FrameBuffer::image` the image
  contribution showing it over an area of cells; `FrameBuffer::resize_pixels` sizes a buffer
  for a view of any density.
  `FrameBuffer::pixel`, `depth` and `digest` read it back (for tests and for picking: the depth
  under a cell is what a pointer hits). `xterm_256` is the palette's arithmetic quantizer.
- **Recorded scenes.** `Recorder` has the same draws (`draw`, `draw_dithered`,
  `draw_textured`, `draw_sprite`, `draw_streak`, `light`) without the frame, view and
  environment, which `Recorder::begin(&view, &environment)` takes once; meshes and textures are
  shared as `MeshRef` and `TextureRef`. `Recorder::finish` gives an `Arc<SceneList>` that a
  `RenderBackend` draws: `backend.render(&scene, &spec)`, or `submit` and `collect` to draw
  several at once. `RenderSpec` asks for any of `frame()` (a `FrameBuffer`),
  `cells(CellOptions)` (a `CellFrame`, painted with `CellFrame::paint`) and `image(format)`
  (an `ImagePayload` for `FrameBuffer::image`). `CpuBackend` is the reference: the bits of
  `Rasterizer`, `FrameBuffer::paint` and `image_payload`. On the way into cells or an image a
  scene may have a `Background` (a sky gradient with stars), `SpeedLines` and a `ColorGrade`
  (a table per channel). The contract is in the module's documentation (Backends) and the
  design in [Hardware acceleration](hardware-acceleration.md#hw1-the-raster3d-cpu-path).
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
  buffer as textured quads (`draw`, or `record` into a `Recorder`), paints the buffer with optional text cells (`paint`,
  `SurfaceStyle`, `TextMode`; `paint_text` paints only the text cells, over a buffer the
  caller painted its own way), and routes pointer input through the depth buffer
  (`surface_at`, `route`, over `world::WorldInput::route_with`).
- **Effects** (R6). `Sprite` is a square (or, `round`, a disc) facing the camera at a point:
  a world size, a colour, a `coverage` and a tag; `Rasterizer::draw_sprite` draws it unlit
  at its centre's depth with a depth test, at least one pixel however far (or `at_least` a
  number of pixels across), so particles and distant glows stay visible. `Streak` is a
  stroke between two world points (a width in world units and at least `min_pixels`, a
  head and a tail colour, a `coverage` and a tag); `Rasterizer::draw_streak` cuts it to the
  near and far planes, projects its ends and covers the pixels whose centres lie within half
  its width of the segment (a capsule), at the `1 / z` interpolated along it, with a depth
  test: rain and trails that read as lines at any density. `Rasterizer::draw_dithered` draws a mesh keeping only
  `coverage` of its pixels by a 4 × 4 ordered (Bayer) threshold fixed to the screen (a
  screen door: translucency without blending, independent of draw order; `draw` is
  `draw_dithered` at `1`); sprites take the same `coverage`. `PointLight` (position,
  colour, radius, intensity, an optional `Spot` cone, optional `bands`) is added to a drawn
  frame by `Rasterizer::light`, before `finish`: each covered pixel's position comes from
  its depth, every light within reach adds `k · light / 255` (a smooth `(1 − d² / r²)²`
  falloff, times the cone's smooth edge, rounded to `bands` levels when set), and the sum
  brightens the pixel as `c · (1 + sum / ambient)`, treating its colour as lit by the
  ambient term alone (true of a dark scene). Lights are binned into tiles of `LIGHT_TILE`
  (16) pixels: each is bounded on screen by what it can light (its sphere, shrunk to where a
  banded strength still rounds above zero, or the sphere around a narrow cone), a tile takes
  the lights whose bounds meet both its rectangle and the box its pixels span between their
  nearest and farthest depth, and each pixel's depth is inverted once per tile. The result
  is exactly that of every light visiting every pixel (see [Final polish](#final-polish)).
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

A presenter that draws pictures (F7: bterm's window, the web presenter) shows pixels, so a 3D
view need not be limited to two pixels per cell there. The route follows F7's split between
what every presenter gets and what a pixel presenter adds:

1. The application paints the half-block cells of the two-pixel-per-cell render as always.
   They are what a cell presenter (a terminal, a remote peer that declared nothing) shows, and
   the one authority for hit regions, focus and selection, as F7 requires of fallback cells.
2. When `PaintCx::picture_capabilities().draws_pictures()` (the frame's presenter declared
   pictures; never sniffed), it draws the same scene again through
   `View::with_density(camera, cells, aspect, [dx, dy])`, the same lens at `dx × dy` pixels per
   cell, and pushes `FrameBuffer::image(key, buffer.image_payload(), area)`: an image
   contribution (`ImageLifecycle::Frame`, `ImageFit::Stretch`) over the view's cells, RGB
   pixels at the chosen density. The presenter scales it to its own cell size.
3. Whatever is painted over the view afterwards (a HUD, a menu) occludes the image over its
   area (`PaintCx::occlude_images`), since images are shown above the cells; the image scene
   then keeps only the image's visible parts.

An image rather than a native picture: an F7 native draw carries a picture of cells drawn through
a projection, so a scene at pixel resolution would have to be a picture of one cell per pixel,
far beyond the texture bounds, where an image is exactly a grid of pixels over cells. The view
at the presenter's resolution is a second render; the half-block render stays exactly what a
terminal shows (every snapshot, digest and hit test unchanged), and a frame for a cell presenter
draws nothing more: the only added cost there is reading the frame's picture capabilities.

`draws_pictures()` says the presenter draws projected pictures, not that it shows images at
pixel resolution, nor what an image costs to deliver. A presenter in the same process (bterm's
window) takes the payload as shared memory; a remote presenter that declares pictures (a web
or remote peer) would be sent the whole image every frame, since a view redrawn every frame
changes every pixel: 4.6 MB of RGB at 8 × 16 for 200 × 60 cells, about 140 MB/s at 30 fps,
against 44 KB of half-block cells. An application whose presenter may be remote should keep
its density low or paint cells only (the racer's `--cells`) until the presenter says what it
can afford.

The density is the application's choice: the presenter's cell size where it knows it, capped by
what it can afford to draw on the CPU (the city racer window scales its density down to a pixel
budget). A cell of 8 × 16 pixels at 200 × 60 cells is 1.5 million pixels, sixty-four times the
half-block buffer.

**bterm.** Images used to go through the renderer's 4096-pixel atlas, shared with the glyphs:
a 1600 × 960 view each frame filled it within a few frames, and every few frames one failed and
was dropped while the atlas reset. An image of more than 512 × 512 pixels now has a texture of
its own (`gpu::streams_image`): reused while its payload is unchanged, rewritten in place when a
same-sized image replaces it (a view redrawn every frame), and drawn through the picture
pipeline with linear filtering at its own resolution; up to four are kept, each released once
no frame has drawn it for 60 frames, and more in one frame fall back to the atlas. A texture
takes an image only after it decoded, so a failed decode leaves nothing to match next frame.
`large_images_show_a_view_at_pixel_resolution` draws a raster3d view at the offscreen window's
cell size, stages it over its cells and checks every frame pixel against the image's texels
around the point it samples, that single cells show more than the two colours a half block
can, that the next frame's view rewrites the same texture, and that the texture is released
once the view stops showing.

**The web presenter.** Not changed: it draws image contributions with its existing image path,
but whether a browser viewer gets the view at full resolution through it was not checked in R5.

## Determinism

The same scene, camera and environment produce a bit-identical buffer on every system:

- arithmetic is IEEE basic operations and fused multiply-adds; transcendentals are `libm`
  (`sin`, `cos`, `tan` for the lens, `exp` for fog, `sqrt` is IEEE);
- coverage is integer arithmetic on snapped coordinates;
- iteration orders are fixed (submission order, ascending ids from the grid); there is no hash
  map anywhere in the path, and no clock or random number is read;
- `FrameBuffer::digest` (FNV-1a over every pixel's colour and depth bits) pins it in tests;
- sprites, streaks, screen doors and point lights are the same arithmetic: integer pixel
  ranges, a fixed threshold matrix, lights summed in the order given (tiles change which
  pixels a light visits, never the order of a pixel's sum) and `libm` for the cone's
  cosines.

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
- **Hook for R2**: the billboards are submitted (`SurfaceRaster::record`) after the opaque
  scene and before
  the fog, where billboards are drawn into the same depth buffer (since R6: see
  [R6 results](#r6-results)).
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

## R5 results

- **Pixel path** (`raster3d`, the racer, bterm): `View::with_density`,
  `FrameBuffer::resize_pixels`, `image_payload` and `image`, as described
  in [Full resolution on pixel presenters (R5)](#full-resolution-on-pixel-presenters-r5). The
  racer's `Options::pixel_density` (8 × 16 by default; `--cells` clears it) is used whenever the
  frame's presenter draws pictures: `Scene3d::draw` draws the frame again at that
  density into a second buffer, its sky the same gradient, and the HUD, minimap, banners, stats
  line, key help and menus record the rectangles they cover so the image is occluded there.
  `bterm_native_renderer`'s `city_racer_window` example plays the game in a bterm window: its
  renderer declares pictures, so the view is drawn at the window's cell size (scaled down to a
  pixel budget, 2.5 million pixels by default) and shown from its own texture; key releases are
  exact, focus loss releases every key.
- **Output** (`raster3d`, the racer): `PaintOptions::quantize` and `ColorHold` (above), and in
  the racer `Options::quantize` (4 by default), `Options::hold` (off) and, for the dithered
  256-colour palette, dithering only once the camera has stood still for 4 frames (so a
  camera settling near the stillness threshold does not switch dithering, and with it every
  cell, on and off; `--dither-always` dithers in motion too). The default changed from exact true colour to true colour quantized to 4: at
  most two levels from the scene, about 5% less output while driving. Holding colours made a
  driving frame larger, so it stays off (see [R5 measurements](#r5-measurements)).
- **Level of detail** (the racer): each building and road also has a far mesh, drawn when its
  own centre lies past 40% of the fog (142 m) and past where a storey (3.1 m at least) is
  3 pixels tall (`far_distance`, from the view's lens), so a denser view keeps the detail it can
  show: at 200 × 60 half blocks the threshold is 142 m, at 8 × 16 pixels per cell 400 m or
  more, past the fog's end, so the full-resolution view draws no far building. Buildings are
  separate items of the grid, so a building near the camera keeps its bands whatever its block.
  Each far building is one box (its shopfront band, then the
  blend of its wall and window colours, its roof and plant room), each road its asphalt without
  markings. Cars past 130 m are one box of their size and paint (past 80 m without wheels and
  lights; both distances scaled as the buildings' threshold is), and cars past the fog's end
  are not drawn (they showed as fog colour against the sky's gradient). The draw distance was
  already the fog's end (the grid's query).
- **Benchmark**: perf-render's `racer` bench (`tests/city_racer_bench.rs`; see
  [render performance](render-performance.md)), with the macOS baseline committed.

| Area | Tests |
| --- | --- |
| Density | `raster3d::tests::denser_views_show_the_same_scene` (`View::new` is a density of `[1, 2]`; a view at 4 × 8 projects every point to the half-block view's position times the density; a street covers the same share of the viewport at both; overflowing and zero densities give no view) |
| Image | `raster3d::tests::a_buffer_becomes_an_image_of_its_pixels` (three bytes a pixel in row order, the sky replaced only where nothing was drawn; the contribution stretches over its area for one frame) |
| Output | `raster3d::tests::quantizing_rounds_each_channel_to_its_step`, `a_hold_keeps_cells_that_barely_change` (held within the threshold, never farther than it from a drifting scene), `held_paints_skip_small_changes` |
| Racer | `tests/city_racer_frames.rs`: `pixel_presenters_get_the_view_at_full_resolution` (a presenter that draws pictures gets the cells a terminal gets and the view at 8 × 16 as one image, hidden under the HUD's panels, the minimap, the key help and the pause menu; `--cells` stages nothing; every half-block pixel's depth and colour are found among the full-resolution pixels around the same point, all but about 0.1% of them, where a view without the cars differs in 9%), `a_still_view_repaints_nothing` (true colour and the dithered palette: no cell rewritten while paused; dithering resumes once the camera has stood still for 4 frames) |
| bterm | `native_render_tests::large_images_show_a_view_at_pixel_resolution` (above; the texture is released once the image has not been drawn for 60 frames) |
| Snapshots | The racer's six frame snapshots changed twice, on purpose: the far meshes (colours of far cells where window bands became their blend, a few half blocks where a far edge moved a pixel; the start screen most, its orbiting camera seeing much of the city from afar), then the default quantization (the style tables' colours, and half blocks whose two pixels now round to one colour became spaces), then far meshes per building (the start screen, the pause menu and the small terminal: buildings near the camera in a far block got their bands back, and far buildings in a near block lost them). No other snapshot changed. |

## R5 measurements

All from `racer_frame_metrics` (see [R4 measurements](#r4-measurements); `RACER_METRICS=text`
runs the variants whose name contains `text`): a race with 5 rivals and 40 traffic cars, driving
at speed behind the chase camera, 144 frames after 16 warm-up frames, through a `Terminal` into
memory. Apple M5 Pro shared with other builds (load average 19 to 22); medians in ms. Measured
again after far meshes became per building and density-aware.

**Output** (bytes per frame, median, with the 90th percentile and the largest):

| Option | 200 × 60 | 120 × 40 |
| --- | ---: | ---: |
| True colour, exact | 46,091 (51,587, 57,080) | 23,145 (26,343, 30,957) |
| True colour, quantized to 4 (the default) | 43,687 (49,564, 53,936) | 21,881 (25,575, 30,491) |
| True colour, quantized to 8 | 42,155 (48,350, 53,496) | 21,076 (25,029, 30,346) |
| True colour, hold 4 | 53,637 (59,505, 64,355) | 25,979 (30,781, 35,880) |
| True colour, hold 8 | 53,523 (60,122, 64,838) | 25,509 (31,047, 36,072) |
| True colour, quantized to 4, hold 6 | 48,746 (55,525, 60,220) | 23,412 (28,825, 34,034) |
| xterm 256 | 31,506 (36,172, 40,768) | 15,126 (18,452, 22,649) |
| xterm 256, dithered in motion | 158,727 (195,729, 239,772) | 55,655 (68,753, 87,333) |
| xterm 256, dithered in motion, hold 8 | 158,561 (194,514, 240,282) | 55,383 (68,859, 87,549) |
| xterm 256, dithered in motion, quantized to 8 | 158,105 (194,479, 240,413) | 55,285 (68,694, 87,447) |
| xterm 256, dithered while still (the racer's `--dither`) | 31,518 (36,189, 40,790) | 15,125 (18,457, 22,677) |

A driving view changes nearly every cell every frame, so what decides the output is how many
neighbouring cells share their colours (a run of equal styles shares one escape sequence), not
how many cells change. Quantizing makes more neighbours equal: 5% less at a step of 4, 8% at 8
(where a smooth sky starts to band). Holding colours keeps each cell's own old colours, which
breaks those runs, so a driving frame grows by 10 to 16% even though fewer cells change; it is
for slowly changing views. Dithering costs three to five times the output because it makes
neighbouring cells differ, not because it flickers: it is anchored to the screen, and a still
view repaints nothing, dithered or not (`a_still_view_repaints_nothing`). Neither holding nor
quantizing reduces it, so the racer dithers only a still view: in motion its output is the plain
256-colour palette's, and once the camera stops the view is dithered once and then repaints
nothing. True colour quantized to 4 is the default: it looks the same as exact colour and writes
5% less; the 256-colour palette writes a third less again, at a visible cost.

**Level of detail** (two runs each; render is the 3D scene, whole draw adds the cells, the HUD
and the terminal's diff and output; full detail is far meshes and car boxes turned off):

| Size | Detail | Triangles rasterized (submitted) | Render | Whole draw |
| --- | --- | ---: | ---: | ---: |
| 200 × 60 | full | 8,720 (22,710) | 1.29–1.31 | 1.87–1.93 |
| 200 × 60 | far meshes | 4,833 (16,114) | 0.91–0.98 | 1.46–1.64 |
| 300 × 90 | full | 8,640 (22,710) | 1.72–1.79 | 2.85–2.93 |
| 300 × 90 | far meshes | 4,765 (16,114) | 1.19–1.49 | 2.06–2.68 |

56 of the 222 static items a frame draws (blocks, buildings, roads, crossings, trees and lamps)
use their far mesh, at both sizes: at speed the chase camera's field of view widens, so a storey
is under 3 pixels from 142 m at 300 × 90 too. The pixels written (25,202 at 200 × 60, 56,759 at
300 × 90) are the same, since a far box covers what the detailed building covered. Rasterizing
45% fewer triangles saves about a quarter of the render at both sizes.

**Full resolution** (200 × 60, frames prepared for a presenter that draws pictures; render is
both the half-block view and the view at the density, paint adds the image payload; full detail
as above, the default draws far meshes only where a storey is under 3 pixels):

| Density | Pixels | Far items (dense view) | Render, full detail | Render, default | Paint |
| --- | ---: | ---: | ---: | ---: | ---: |
| 8 × 16 | 1,536,000 | 0 | 21.6–24.0 | 18.5–23.9 | 1.2–1.5 |
| 4 × 8 | 384,000 | 2 | 7.4–8.0 | 6.1–7.0 | 0.49–0.60 |

The view at the density rasterizes 8,690 triangles of 22,352 submitted at 8 × 16 (1.6 million
pixels written) and 8,615 of 22,276 at 4 × 8: the detail a storey of 10 to 20 pixels shows, kept;
what the default saves is the half-block view's far meshes. Drawing on the CPU at a presenter's
pixel size is dominated by filling, clearing and fogging pixels: 8 × 16 at 200 × 60 fits a
30 fps frame but not a 60 fps one, so the window scales its density to a pixel budget (then a
million pixels; 2.5 million since the renderer uses vector instructions and threads, see
[hardware acceleration](hardware-acceleration.md)). The image is copied twice a frame (the
buffer's bytes, then the shared payload): 9.5 MB allocated a frame at 8 × 16 (then; the payload's
buffer is reused now, and a frame allocates 0.25 MB).

**perf-render's `racer` bench** (macOS baseline, `docs/perf-baselines/render/racer-macos.json`;
fixed 30 fps clock, 120 measured frames), per frame:

| Scenario | `step` instructions | `draw` instructions | `draw` allocations (bytes) | Output bytes |
| --- | ---: | ---: | ---: | ---: |
| `racer/drive` | 0.66 M | 24.8 M | 375.6 (46,438) | 39,988 |
| `racer/drive-dithered` | 0.66 M | 34.0 M | 375.6 (46,438) | 146,203 |
| `racer/drive-pixels` | 0.66 M | 397 M | 463.6 (9,464,786) | 0 |

The step allocates 2.2 times a frame (491 bytes: events and the ghost's samples); the draw's
allocations are the HUD's components (their lines, layouts and pictures), the same in every
scenario but the pixel one, which adds the image and its placement. Each scenario keeps 8 KB
more live after its frames than after warm-up (the best lap's ghost growing). The baseline
was recorded again with R6 (see [R6 measurements](#r6-measurements)).

## R6 results

R6 polishes the example and adds three generic pieces to `raster3d`
(`packages/tui-components/src/raster3d/effects.rs`, `draw_dithered` in `raster.rs`,
`SurfaceRaster::paint_text`; see [API](#api)). The example's front end gained
`racer/look.rs`, `racer/effects.rs`, `racer/boards.rs` and `racer/font.rs`:

- **Time of day** (`look.rs`): day (R4's look, unchanged), dusk, night and rain presets of the
  sky's two colours, the light's direction and colour, the ambient level, the fog, and how
  brightly windows, lamps and headlights glow and how hard it rains; and a cycle blending
  day, dusk and night (it never rains) through a day every four minutes of simulation, a
  pure function of the tick. `T`
  cycles the setting, the start screen and `--time` choose it.
- **Night**: each building bakes a second, unlit mesh of its lit windows (runs of 2.6 m
  windows on each floor's glass band, lit or dark by a fixed hash of building, wall, floor
  and window, warm or cool per building) and lit shopfront panes, drawn tinted by the
  look's window glow, and a far glow for its far mesh (see
  [R5 and R6 together](#r5-and-r6-together)); lamp heads glow; the nearest 28 lamps within 120 m and the
  headlights of the player and the two nearest cars within 70 m (spot cones) light the
  scene through point lights in five bands, which read as rings of light and keep a
  terminal's output small (smooth falloff more than doubled the bytes per frame); away from
  the camera tail lights glow as dots, larger when braking. The sky gets stars, fixed to
  the camera's heading. Rain is streaks falling through a box fixed to the world around the
  camera, in exponential fog (since the final polish, `raster3d` streaks).
- **Particles** (`effects.rs`): impacts (the game's `Impact` events within 110 m of the
  player) throw sparks along the contact's normal, scaled by the speed change, and hard ones
  a flash and debris in the car's paint that settles on the ground; sliding cars (drift
  angle, or the handbrake) leave tyre smoke (round, growing, thinning puffs) and skid marks,
  road decals that fade to the asphalt over twenty seconds. Everything steps at the fixed
  60 Hz with gravity, drag and bounces, draws its randomness from a seeded `Rng`, and is
  drawn as sprites interpolated between steps; at most 900 particles and 700 skid marks.
- **Billboards** (`boards.rs`): four gantries over the race route (past straight gates,
  away from the start line; in free roam over the roads nearest the start) carry world
  surfaces of live components, drawn at that point into the
  depth buffer: the race order (a double-size position and a table of racers with their
  cars' colours), laps (the lap, the best lap and a `bar_chart` of lap times), speed (the
  speed, a progress bar and a `sparkline` of recent speeds), or free roam's clock. Their
  headlines use a 3 × 5 block font at double size, so they read as pixels from the chase
  camera (at 35 m in a 120 × 40 terminal); the boards are `TextMode::Legible`, so seen cell
  for cell they are drawn as text. A board's content hash is its revision, so its texture
  is rebuilt only when what it shows changes.
- **The ghost** of the best lap is the sports car drawn with `draw_dithered` at 0.45 in a
  pale blue: a see-through car.
- **Accessibility**: a high-contrast palette (the scene's contrast raised around mid grey,
  the HUD and boards white and yellow on black, every rival one vivid blue, all traffic one
  grey) and reduced motion (no camera shake, no widening field of view, no speed lines,
  about a third of the particles and rain), each on the start screen and a flag. In both
  palettes the player's car has white roof stripes and rivals a glowing roof beacon, and
  traffic is painted in dull, low-saturation colours, so player, rivals and traffic differ
  in shape and brightness, not only in hue.
- **Juice**: a small camera shake on the player's hard impacts (sine waves through `libm`,
  decaying at the fixed step), speed lines streaking the view's edges above 30 m/s, the
  field of view widening with speed (R4), skid marks.

The default (day) look changed on purpose, so R4's six snapshots were updated: cars wear the
colour-blind-safe paints, stripes and beacons, the billboard gantries stand over the route
(the driving, small, pause and results frames show one), and the crash throws sparks and
debris. Evidence:

| Area | Tests |
| --- | --- |
| Sprites | `raster3d::effect_tests::sprites_are_depth_tested_and_never_vanish` (a filled square at the sprite's depth and tag in front of a wall, nothing behind it or behind the camera, one pixel far away) |
| Screen door | `dithered_draws_keep_their_share_of_pixels` (coverage 1 is `draw`'s digest, 0 draws nothing, ¼, ½ and 13/16 keep exactly that share with the full draw's depths; a sprite's coverage the same) |
| Point lights | `point_lights_brighten_what_they_reach` (on a ground plane every pixel within the radius brightens and every one beyond is unchanged, found from its depth; the sky never; a spot lights only beyond the lamp's foot; deterministic) |
| Frames | `tests/city_racer_frames.rs`: `night_lights_the_city`, `dusk_and_rain`, `a_crash_throws_sparks`, `a_drift_leaves_smoke_and_skid_marks`, `a_billboard_close_up_is_text` (more than 100 cells as text), `high_contrast_tells_cars_apart` |
| Determinism | `particles_are_deterministic` (a crash and a drift twice: the same particle, skid mark and shake digests every frame) |
| Options | `reduced_motion_calms_the_view` (no shake, under half the particles), `the_time_key_cycles_the_look` (the key and the start screen's entries) |
| Looking | `racer_images` (ignored) writes PNGs of day and night at 80 × 24, 120 × 40 and 200 × 60 and of dusk, rain, high contrast, crashes, drifts, billboards and the ghost, which is how the look above was tuned, and of the image a pixel presenter gets by day, at night, in the rain, in a crash and a drift at night, and before a board |

### R5 and R6 together

R6 was built beside R5 and rebased onto it; where the two meet:

- **The full-resolution view draws everything the cells do.** `Scene3d::draw` draws
  the same `FrameInput` at the density: the time of day, point lights, sprites (particles,
  tail lights, rain), skid marks, the ghost's screen door and the billboards (the same
  `SurfaceRaster`, whose tags follow the layout's order, so the cells' legible text still
  finds its surfaces in the half-block frame). The stars, the speed lines and the
  high-contrast palette are applied to the image as to the cells (the recorded scene's
  `Finish`), the stars the
  size and place of a half-block pixel. At two pixels per cell a rain streak is three drops
  at least a pixel each; at a pixel presenter's density that is a few dots, so there a streak
  is a line of drops two pixels wide.
- **Far meshes at night.** R5's far meshes are per building, so R6's lit windows are too (one
  glow mesh per building instead of per block). A building drawn from afar draws a far glow:
  each wall's shopfront band and floors as one quad in the average colour of its lit windows
  over the dark wall, weighted by the share they light, so a far block at night is a lit
  block, not a dark box. The far threshold follows the look's fog (where it hides 40% of the
  colour: 134 m by day, 110 m at night, 36 m in the rain's exponential fog) or the storey
  rule, whichever is farther; car detail scales with the day's threshold, and cars past the
  look's draw distance are skipped.
- **Output.** Quantization applies to the cells after everything (lighting, stars, speed
  lines, the high-contrast palette), with `--hold` after those too. The "still view" that
  turns dithering on is decided by the camera alone, so particles, rain and lights moving in
  a still view do not switch it off; the shake of a hard impact moves the camera and does.
- **Cost.** `draw_dithered`'s per-pixel screen-door test ran for every opaque draw too and
  cost a tenth of the full-resolution draw; opaque fills skip it now. The image is shaded per
  pixel only when something but the sky's gradient needs it.

| Area | Tests |
| --- | --- |
| Pixel view | `pixel_presenters_get_the_lights_particles_and_boards` (at night, in a crash at night and in the rain: the same point lights within two, at least as many sprites, the same skid marks and boards; depths match within 1%; colours within 5%, 1% and 10%, the gap being far meshes in the half-block view where the dense one keeps every window, under 1% without them) |
| Snapshots | The six R4 snapshots and R6's seven new ones were regenerated once on top of R5: quantized colours, far meshes per building (lit far glows at night and dusk), R6's look. No other snapshot changed. |

## R6 measurements

`racer_frame_metrics` as in [R5 measurements](#r5-measurements) (now with features
`raster3d,plane,progress-bar,dialog,menu,bar-chart,sparkline`), with two scenarios added:
night, pulling the handbrake for a quarter of a second every two seconds (smoke and skid
marks), and rain; measured with R5 and R6 together. Same machine (load average 16 to 27),
two runs, 200 × 60, medians in ms:

| Scenario | Render | Paint | HUD | Whole draw | Bytes per frame (median, p90, max) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Day, true colour, exact | 0.92–1.01 | 0.22–0.28 | 0.06–0.07 | 1.43–1.61 | 47,219, 52,753, 58,208 |
| Day, quantized to 4 (the default) | 1.01–1.03 | 0.30–0.31 | 0.07–0.08 | 1.62–1.65 | 44,699, 50,775, 54,634 |
| Day, xterm 256 | 1.01–1.10 | 0.38–0.39 | 0.08–0.09 | 1.67–1.96 | 32,265, 37,668, 41,119 |
| Day, xterm 256, dithered in motion | 1.01–1.02 | 0.49 | 0.08 | 2.04–2.07 | 159,883, 196,449, 240,232 |
| Night with particles, the default | 1.79–1.81 | 0.31 | 0.08 | 2.55–2.56 | 69,924, 78,706, 81,196 |
| Rain, the default | 1.99–2.24 | 0.32 | 0.09 | 2.78–3.27 | 77,917, 86,610, 92,498 |

Render includes recording the billboards' pictures and drawing their surfaces. At night a
frame draws 197 static items (50 of them far), rasterizes 5,406 of 18,716 submitted
triangles (R6 alone, without far meshes: 11,356 of 31,544), applies 22 point lights and draws
about 40 sprites (up to 96 particles alive); in the rain about 635 sprites. Night with
particles takes about 2.6 ms, well within the 8 ms budget. Banding the lights matters for
output: with a smooth falloff a night frame wrote 174 KB (every lit cell differs from its
neighbours), with five bands 70 KB; the rain's exponential fog grades every pixel by its
depth, and quantized to 4 it writes 78 KB (97 KB in exact colour).

**At full resolution** (200 × 60, frames prepared for a presenter that draws pictures, as in
[R5 measurements](#r5-measurements)): by day at 8 × 16 the render takes 26 to 49 ms (the
machine's load moved it; 8,764 of 22,542 triangles, 1.6 million pixels) and the image 1.6 ms,
at 4 × 8 8.1 to 8.3 ms and 0.6 ms. At night at 8 × 16 the render takes 62 to 74 ms and the
image 4.9 to 5.0 ms: the 22 point lights each visit every pixel their sphere covers on
screen, sixty-four times as many as at two pixels per cell, and the stars make the image
shaded per pixel. A pixel presenter at night wants a lower density than by day (the bterm
window's pixel budget).

**perf-render's `racer` bench**, recorded again for R5 and R6 together
(`docs/perf-baselines/render/racer-macos.json`), per frame, with R5's baseline in brackets:

| Scenario | `step` instructions | `draw` instructions | `draw` allocations (bytes) | Output bytes |
| --- | ---: | ---: | ---: | ---: |
| `racer/drive` | 0.70 M (0.66 M) | 25.6 M (24.8 M) | 399.7 (48,966) (375.6 (46,438)) | 40,753 (39,988) |
| `racer/drive-dithered` | 0.70 M (0.66 M) | 34.7 M (34.0 M) | 399.7 (48,966) (375.6 (46,438)) | 145,060 (146,203) |
| `racer/drive-pixels` | 0.70 M (0.66 M) | 395 M (397 M) | 492.6 (9,467,518) (463.6 (9,464,786)) | 0 |

What grew is R6's: the step updates particles, skid marks and the speed history (2.46
allocations, 641 bytes); the draw records the billboards' pictures and draws them, the cars'
stripes and beacons and the gantries (24 more allocations, 2 to 3% more instructions in the
terminal scenarios; a frame that rebuilds a board's texture allocates up to 490 times); the
board textures and the speed history keep 36 KB live after the frames instead of 8 KB. The
pixel scenario first rose to 507 M instructions: 66 M for shading the image per pixel (now
only when the stars, speed lines or the high-contrast palette need it) and 46 M for the
screen-door test in every opaque fill (now skipped). The output differs by under 2% (cars
painted differently, the gantries in view).

## Final polish

The last pass over `raster3d` and the racer fixed what R5 and R6 left open: night at a pixel
presenter's resolution was slow, rain and sparks were too faint to read, boards were texels
where they should be text, and the standings board could not be read from the chase camera.

- **Point lights in tiles** (`effects.rs`). `Rasterizer::light` used to sum every light into
  a buffer the size of the frame, each light visiting every pixel of its sphere's screen
  rectangle (the whole screen once the sphere reached the near plane, as the player's
  headlights and the nearest lamps always do), then brighten every pixel. Now each light is
  bounded by what it can light: with `bands`, a strength under half a band rounds to
  nothing, so the sphere shrinks to `radius · sqrt(1 − sqrt(0.5 / bands))` (83% for five
  bands); a cone of at most 60° lies in the sphere of radius `r / (2 cos a)` along its axis
  (16 m instead of 30 m for a headlight). The frame is visited in 16 × 16 tiles: a tile
  inverts its pixels' depths once, keeps the lights whose rectangles meet it and whose
  bounds meet the box its pixels span between their nearest and farthest depth, sums them
  per pixel in a tile-sized scratch (in the lights' order, so each pixel's sum is the same
  sum), and brightens only its own pixels. A tile's row of a light is computed in sixteen
  lanes without branches and masked afterwards; a banded strength is looked up instead of
  divided. Everything a pixel computes is the arithmetic of the per-pixel path, so the
  result is bit-identical (`binned_lights_match_every_light_on_every_pixel`).
- **Triangle rows by their edges** (`raster.rs`). Coverage tested every pixel of a
  triangle's bounding box against its three edge functions; each row now solves the edges
  for the columns inside them (exact integer division of each edge's value by its step) and
  visits only those, with the same edge values, so the same pixels are covered (the R1
  fill-rule tests and every digest unchanged). Thin and slanted triangles, which are most of
  a city seen at 8 × 16 pixels per cell, no longer pay for their empty halves.
- **The image's shading** (now the recorded scene's `Finish`). The racer's image read each
  pixel through `FrameBuffer::depth` (a division) and `pixel`; it now takes the pixels a
  row at a time, the sky's colour per row once, and passes the scene's pixels through as
  they are unless the speed lines or the high-contrast palette touch them.
- **Streaks** (`Streak`, `Rasterizer::draw_streak`): see [API](#api). Rain is one streak per
  drop from where it was an exposure (0.03 s) ago, in its motion relative to the player's
  car (falling, and rushing past as the car drives through it), so it reads as streaks
  slanting from the vanishing point at any speed: at least a half-block pixel wide in the
  cells and two pixels in the dense view. 220 streaks replace 635 sprites.
- **Sparks and flashes.** A spark is a streak from where it was a fortieth of a second ago,
  fading from its colour to a dull red, at least 1.5 half-block pixels wide; debris keeps
  at least a pixel (`Sprite::at_least`). A hard knock's flash lasts twice as long (a sixth
  of a second, so a 30 fps frame always shows it), sits higher (above a car's bonnet), is a
  white-hot core of at least 4 half-block pixels in a thinner halo of at least 7, and lights
  what is around it with a banded point light of 7.5 m. In the dense view the least sizes
  are half of the half-block view's in its finer pixels.
- **Legible boards on pixel presenters.** A board seen cell for cell is painted as text in
  the cells (R2), but the image a pixel presenter shows lies above the cells, so it showed
  the board's texels there. `SurfaceRaster::text_runs` gives the runs of cells the last paint
  drew as text, and the racer occludes the image over them after pushing it
  (`PaintCx::occlude_images`, as for the HUD): the presenter shows those cells, with its own
  font, where the text is legible, and the image everywhere else. Rasterizing glyphs into
  the image instead would need a font in the renderer and would differ from the presenter's
  text; occlusion is F7's own rule for what is painted over an image.
- **The standings board.** Its table of eight racers in ordinary glyphs (a cell of 0.4 m
  at 35 m is under a pixel in a 120 × 40 terminal) became the player's position out of the
  field in the double-size block font (`P5/6`, the size the other headlines use) and, in
  the 3 × 5 font beneath, the racer the player chases, with its car's colour beside the
  name (or `YOU LEAD`). The headline reads from the chase camera at 35 m, the line beneath
  from about 20 m, and the whole board as text close up.

**Measurements.** `racer_frame_metrics` as in [R6 measurements](#r6-measurements), the same
machine (load average 22 to 50 before, 22 to 25 after; medians in ms, 200 × 60):

| Scenario | Render before | Render after | Paint before | Paint after | Whole draw before | Whole draw after |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Night at 8 × 16 | 66.0 | 22.8 | 4.66 | 1.94 | 70.7 | 25.1 |
| Day at 8 × 16 | 24.6 | 11.6 | 1.51 | 1.45 | 26.3 | 13.1 |
| Day at 4 × 8 | 11.0 | 4.6 | 0.61 | 0.61 | 12.8 | 5.4 |
| Night, half blocks | 1.70 | 1.19 | 0.31 | 0.32 | 2.40 | 1.98 |
| Rain, half blocks | 1.86 | 1.39 | 0.31 | 0.32 | 2.58 | 2.18 |
| Day, half blocks (the default) | 1.03 | 0.84 | 0.31 | 0.31 | 1.66 | 1.46 |

Timed by phase at night at 8 × 16 (single frames, the same load), the lights went from 40
to 50 ms to 5 to 8 ms, the city's fill from 17 to 20 ms to 6 to 9 ms, and the image from
4.7 ms to 1.9 ms; begin (0.5 ms), fog (1.9 ms), the cars and the ground (about 1.5 ms) are
unchanged. A night frame at full resolution is under 25 ms with the machine shared (about
20 ms of it the dense view), against the ~20 ms aimed at; at the bterm window's then
default budget of a million pixels that is about 15 ms, inside a 30 fps frame. The rain's output grew 2% (79,690 bytes a
frame against 77,894: streaks cross more cells than dots did); the other scenarios' bytes
are unchanged.

**perf-render's `racer` bench** (`docs/perf-baselines/render/racer-macos.json`, re-recorded),
`draw` instructions per frame; `racer/night-pixels` is new (the night measured on the
previous commit with the same scenario for the comparison):

| Scenario | Before | After |
| --- | ---: | ---: |
| `racer/drive` | 25.6 M | 24.2 M |
| `racer/drive-dithered` | 34.7 M | 33.3 M |
| `racer/drive-pixels` | 395 M | 256 M |
| `racer/night-pixels` | 1,194 M | 413 M |

The terminal scenarios' allocations per frame are within 1% (the standings board formats
two strings instead of eight rows); the reused particle buffers end the run 12 KB larger,
since a flash now lives ten steps.

**The two views at distance.** Measured against the dense view, about 3.4% of the
half-block pixels differ in colour at night and 7.8% in the rain
(`pixel_presenters_get_the_lights_particles_and_boards`). They are the half-block view's
far meshes: where a building's storey is under 3 pixels tall there, its windows are one
glow per band, the average of what the dense view resolves. Compared with the average of
each half-block pixel's footprint in the dense view instead of its nearest pixels, 2.3%
and 6.8% differ, the rest being edges a far box moves by a pixel and the rain's nearer far
threshold (36 m in its fog). Using the far glow in the dense view beyond the same
distance would close the gap but replace windows 20 to 40 pixels tall at 8 × 16 with flat
bands, which is the detail the dense view is for, so the difference stays: it is the
half-block view's level of detail, not an error in either view.

| Area | Tests |
| --- | --- |
| Lights | `raster3d::effect_tests::binned_lights_match_every_light_on_every_pixel` (24 seeded streets of boxes at 1 × 2, 3 × 5 and 8 × 16 pixels per cell, 30 lights each: tiny to huge, behind the camera, cones, smooth, 3, 5 and 40 bands: the tiled path's buffer equals the per-pixel path's exactly); `point_lights_brighten_what_they_reach` and the night snapshots unchanged |
| Streaks | `streaks_are_unbroken_strokes_depth_tested_along_their_length` (a pixel in every column between the ends, depths between the ends', the tag, wider strokes, the colour from tail to head), `streaks_are_cut_at_the_planes_and_never_vanish` (hidden behind a wall, cut at the near plane, nothing behind the camera, a single pixel for a point far away, nothing for a non-finite end), `sprites_keep_their_least_size_far_away` |
| Racer | `pixel_presenters_get_the_lights_particles_and_boards` (the same streaks in both views; the rain's depths within 1.5%, its streaks being a half-block pixel wide in the cells and two pixels in the dense view), `dusk_and_rain` (rain falls as streaks) |
| Snapshots | Five racer snapshots changed on purpose, no others: `city_racer_rain` (streaks instead of dots), `city_racer_crash` and `city_racer_sparks` (spark trails, the longer flash and its light), `city_racer_billboard` (the new standings board) and `city_racer_results` (that board far down the street, a few cells). Night, dusk, driving, the drift and the rest are unchanged, the night bit for bit through the new light path. |
| Looking | `racer_images` also writes the pixel presenter's image before a board close up, with the occluded cells drawn in (`billboard_pixels_120x40.png`) |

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
- **R5: performance and presenters** (done). Profiling at 200 × 60 and larger; level of
  detail for far buildings and traffic; terminal output per option; the F7 pixel path so
  pixel presenters show the scene at full resolution (see
  [Full resolution on pixel presenters (R5)](#full-resolution-on-pixel-presenters-r5),
  [R5 results](#r5-results) and [R5 measurements](#r5-measurements)).
- **R6: polish** (done). Day and night palettes (emissive windows, headlights), weather by
  fog, particles for impacts as small billboards, sound cues left to the host, a ghost of
  the best run, accessibility (a high-contrast palette, reduced motion).
