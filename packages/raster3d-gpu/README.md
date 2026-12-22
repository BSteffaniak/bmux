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
- `GpuBackend` always draws on one context and reads the frames back. It gives
  frames and images; it refuses cells, which are made on the CPU.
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
`shown` when the scene has no finish. Submissions overwrite them in order: a
presenter that still shows the last frame needs a second set.

## How alike the pictures are

Not bit for bit: the GPU works in `f32` and snaps corners its own way. Pixels
have the CPU's colour within 2 steps of 255 and its depth within 2 parts in
100,000 (plus 1/32 pixel of slope), or, along edges, those of a neighbour, but
for 1 pixel in 1,000 (5 for depths). Of surfaces at one depth, the first drawn
stays, on both; surfaces in one plane that are not the same triangles need
`TextureMaterial::DECAL`'s bias.

## Tests

They need a software Vulkan driver (lavapipe) and fail without one.
`BMUX_GPU_TESTS=off` skips them, `BMUX_RASTER3D_GPU=radeon` runs them on another
adapter, and `BMUX_RASTER3D_DUMP=DIR` keeps pictures of what differs. The
benchmark is `tests/racer.rs`.
