# bmux_render_policy

Decides what a renderer runs on: which GPU adapter or the CPU, how many threads
and which SIMD level, and says why. It is pure data and pure functions: it
links no GPU API, reads no files and starts nothing, so configuration, the CLI
and tests can use it on a machine without a GPU.

- `Settings` are a consumer's merged settings, each value with the place it came
  from (`Settings::layer` applies one more place over the last).
- `AdapterInfo` describes one adapter, as `bmux_gpu` enumerates them.
- `choose` picks an adapter for an `AdapterRequest`. `bmux_gpu` picks through the
  same function when it creates a device, so a listing says what really happens.
- `gpu_request` is the `AdapterRequest` a consumer should make under its settings, or
  `None` when it should leave the GPU alone.
- `resolve` turns settings and a `Machine` into a `Resolution`: backend, adapter,
  threads and SIMD level, each with its reason, plus warnings.

What each `Consumer` can run on is `Consumer::support`: the one place to change
when a consumer gains a GPU, thread or SIMD path.
