# bmux_render_shaders

Reads, checks and translates the shaders that a terminal window draws over its content: the package
format, its parameters and presets, WGSL and Ghostty-style GLSL, the warps that input follows, and
when a shader needs new frames. It opens no window and no GPU, so `bmux shaders check`, a settings
panel and tests can use it on any machine. Drawing is the renderer's work.

`docs/bterm-shaders.md` is the guide for people who write shaders.

bterm is what uses this. `bmux` itself does not contain it, which `scripts/check-workspace-dependencies.sh`
checks; its `bmux shaders list` and `check` run the bterm beside it. The feature `translate` (`effects`
in bterm, on by default) is what needs naga: without it packages can be read, and none draws.

- `ShaderPackage::load` takes a directory with a `shader.toml` or a single `.glsl` or `.wgsl` file and
  gives WGSL for every pass, or every mistake with its file, line and column.
- `FrameUniforms` and `ThemeUniforms` are what every shader can read. One table makes the Rust value,
  its bytes and the declarations in both languages.
- `Parameter` and `ParameterValues` are what a user can turn; `ParameterValues::to_bytes` is the
  uniform block.
- `Warp::bind` gives the CPU's copy of a shader's warp, to find what a click on the glass hits.
- `AnimationOverride` layers what the shader, a theme and the user say; `Animation::interval_ms` says
  how long until the next frame.
- `Limits` are checked before anything reaches a GPU.

Nothing here knows about panes, tabs or sessions beyond a target's name.
