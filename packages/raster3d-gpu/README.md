# bmux_raster3d_gpu

Draws `bmux_tui_components::raster3d`'s scenes on the GPU, and picks between it
and the CPU. An application records its scene once (`Recorder`) and does not
care which draws it.

`bmux_tui_components` does not know this crate, which loads GPU drivers. A
program that wants the GPU links it and hands a `Box<dyn RenderBackend>` over;
one that must not (`bmux_cli`, servers, simulations) keeps `CpuBackend`.

- `AutoBackend` is that backend: the GPU where the `[rendering.raster3d]`
  settings allow it and it is right and faster, else the CPU. It looks for a
  GPU, checks it and times it on a thread of its own while the CPU draws, draws a
  frame again on the CPU when its device is lost, and tries the GPU again later.
  `AutoBackend::report` says what draws each view, and why.
- `GpuProvider` gives `Raster3d::builder().provider(..)` that backend, or, where
  the program asks for a GPU and lets nothing stand in (`Fallback::Fail`), a
  checked `GpuBackend` or an error.
- `GpuBackend` always draws on one context and reads frames, cells and images
  back. It refuses error diffusion, whose pixels depend on each other in turn.
- `GpuCells` makes terminal cells of drawn textures in one compute pass, and
  `CellStream` puts them together from the changes read back.
- `GpuRaster3d::render_into` records a scene into `SceneTargets`: textures a
  later pass can read, with nothing read back. `SceneTargets::with_samples`
  gives each pixel several samples.
- `check` compares a small scene of everything with the CPU's, for
  `SharedGpu::self_check`; `compare` holds the tolerances.

## What the targets hold

| Texture | Format | Contents |
| --- | --- | --- |
| `scene` | `Rgba8Unorm` | the draws with lights and fog, if `Wanted::scene` |
| `shown` | `Rgba8Unorm` | that with its finish (sky, stars, speed lines, grade), if `Wanted::shown` |
| `depth` | `Depth32Float` | greater is nearer, `0` is nothing; `depth_scale` makes `1 / z` of it |
| `tags` | `R32Uint` | the tag of the draw that shows |

All can be bound and copied from. A texture may serve as both `scene` and
`shown` when the scene has no finish. Submissions overwrite them in order,
but for a picture handed out with `SceneTargets::share`: that one is drawn into again
only when nobody holds it any more. Another renderer on the same context, such as
bterm's, samples it without a copy (`bmux_tui::gpu_layer`).

## How alike the pictures are

Not bit for bit: the GPU works in `f32` and snaps corners its own way. Pixels
have the CPU's colour within 2 steps of 255 and its depth within 2 parts in
100,000 (plus 1/32 pixel of slope), or, along edges, those of a neighbour, but
for 1 pixel in 1,000 (5 for depths). Of surfaces at one depth, the first drawn
stays, on both; surfaces in one plane that are not the same triangles need
`TextureMaterial::DECAL`'s bias.

What is made of the samples is exact: from the same colours and tags, the GPU's
cells and averaged pixels are `CellEncoder`'s and `CpuBackend`'s, bit for bit.

## Cells

- One pass averages a cell's samples, holds, dithers, fits the pattern and names
  the colours. A cell is four words: two colours, the pattern, two tags.
- With `CellOptions::diff_readback`, a frame's readback lists the cells that
  changed since the frame before, with room for a quarter more than last time;
  what did not fit is read after it. A first frame, another size, encoding or
  palette, and a frame with too many changes are read whole.
- A list builds on the frame before it, so a `CellStream` applies them in the
  order they were submitted, whatever order they are collected in. A frame given
  up is still applied if a later one needs it. After an error the next is whole.
- Tags travel in the cells, so they are always those of the same frame.

## Example

`city_racer_gpu` is `bmux_tui_components`' racer with `GpuProvider`:
`--backend gpu` or `--backend auto`, and `--stats` to print what drew the view.

## Tests

They need the adapter that `bmux_gpu::testing` names (lavapipe, WARP, or Metal on a
Mac) and fail without it. `cargo nextest run --profile no-gpu` leaves them out,
`BMUX_RASTER3D_GPU=radeon` runs them on another adapter, and
`BMUX_RASTER3D_DUMP=DIR` keeps pictures of what differs. Under
`cargo nextest` another adapter also needs its driver, which
`VK_DRIVER_FILES=/usr/share/vulkan/icd.d/radeon_icd.x86_64.json` loads alone and
`BMUX_GPU_TESTS=hardware` among all others. The benchmark is `tests/racer.rs`.
