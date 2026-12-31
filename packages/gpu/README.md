# bmux_gpu

GPU devices for BMUX's renderers, with no product concepts: which adapter to
use, one device several renderers share, reading results back, keeping compiled
pipelines, and falling back when a device is lost or draws wrongly.

Creating anything here loads GPU drivers, so nothing happens until a renderer
asks. Never add this crate to `bmux_cli`, `bmux_tui`, `bmux_tui_components` or
anything a server or simulation links: `bmux render backends` looks at adapters
through the separate `bmux-gpu-probe` executable.

- `enumerate` lists every adapter: the primary APIs (Vulkan, Metal, Direct3D 12)
  first, then OpenGL.
- `GpuContext::create` picks an adapter with `bmux_render_policy::choose`, tries
  the next one when a device cannot be made, and returns the device, the queue,
  what was granted and one line to log (`GpuContext::summary`).
- `SharedGpu` owns the process's context: one device for every renderer, retried
  later after it is lost (`RetryPolicy`), and kept from a renderer whose self-check
  failed on it (`SharedGpu::self_check`) for the rest of the session. A renderer
  that sees the device stop answering calls `GpuContext::abandon`; one without a
  CPU path falls back to a software adapter by `SharedGpu::failures`.
- `ReadbackRing` reads buffers and textures back without waiting for the GPU each
  frame; `SharedTexture` hands a texture to another renderer on the same context;
  `PipelineCacheFile` keeps compiled Vulkan pipelines between runs.
- `drivers::leave_out` keeps a process from loading the drivers of excluded vendors
  (Linux). It changes the environment, so it comes before any thread, and
  `drivers::own_environment` gives the programs it starts the user's own.
- `testing` (a feature) opens the adapter that tests draw on.
- `PassTimes` tells how long the GPU worked on each pass of a frame, some frames later and
  without waiting for it.
- `check_device` draws and computes a known pattern and compares it with the CPU.

`WGPU_BACKEND` limits which APIs are used at all. The variables that choose an
adapter are read by `bmux_render_policy`. GPU objects are labelled only with
`WGPU_DEBUG=1`: Vulkan loaders before 1.4.345 can crash on labels while another
thread makes or drops a device.

A process that ends while a thread still starts a driver waits for that, for up to
five seconds, and then ends without unloading libraries: NVIDIA's can otherwise wait
for ever, in the start and in the exit for each other.

The tests run on whatever adapters exist and fail without the one that
`testing::ADAPTER` names, here and in the packages that draw with this one: a
software one (lavapipe, WARP), and on a Mac, where Metal has none, the system's own.
`cargo nextest run --profile no-gpu` leaves them out where there can be neither, and
reports them as skipped. Under `cargo nextest`
on Unix only lavapipe is loaded where it is installed; `BMUX_GPU_TESTS=hardware`
loads every driver, and `VK_DRIVER_FILES` those it names.
