# ADR-0002: Mobile terminals run the attach client and bterm's renderer

## Status

Accepted. Supersedes the terminal renderer the Android app adopted without a
decision record (connectbot's termlib fed by an ANSI stream).

## Context

The Android app first drew terminals by having the Rust core composite pane
grids
into ANSI bytes, which Kotlin polled and fed to `org.connectbot:termlib`, a
second
terminal emulator. That stack showed panes only: the sidebar, tab bar, command
palette, prompts and agent alerts are plugin UI that runs inside each attach
client,
and the phone ran none. It also lost hit regions, selection and scrollback
history
to the re-encoding, and busy-polled for output.

Since then bmux gained what a native client needs:

- `bmux_cli::attach::run_native_with_client`: the complete attach client (reducer,
  plugin companions, retained `PreparedPresentation` frames with cells, cursor,
  hit map, selection, images and semantics) over any `BmuxClient`, remote ones
  included. bterm embeds it.
- `bterm_native_renderer`: wgpu (Vulkan or GLES) and swash drawing of those frames,
  with bundled fonts and no window-system dependency once its surface is any raw
  window handle.
- The paired-host connector mobile already uses to reach hosts.

## Decision

The mobile core embeds the attach client exactly as bterm does and draws its
frames with bterm's renderer into a surface the app owns
(`bmux_mobile_core::NativeTerminalView`):

- `run_native_with_client` runs on its own thread over the paired host's client;
  its frames are drawn synchronously into the current surface, or kept until one
  exists.
- The renderer takes any `raw-window-handle` target. Android hands over an
  `ANativeWindow` from its `SurfaceView` through one JNI call; UniFFI carries
  everything else.
- The platform owns what must be native: the soft keyboard and IME
  (`InputConnection`), gestures, the extra-keys row, insets and the surface
  lifecycle. Touches map to cells with the committed frame's geometry, as bterm
  maps its pointer.
- The client's plugins are linked in (`bundled-plugin-*` features): a phone cannot
  load plugin libraries from a user directory.

## Alternatives

- **Keep ANSI + termlib.** Two emulators in series, panes only, lossy input
  mapping. Rejected.
- **Expose pane grids over FFI and build all chrome natively.** Smaller and fully
  idiomatic, but every plugin UI (palette, finder, prompts, described UIs) would be
  re-implemented and kept in step by hand. Kept as the fallback had the attach
  client not built for Android.
- **The web renderer in a WebView.** Read-only today, needs an attach process
  elsewhere, and unproven for mobile IME and accessibility.
- **bterm's winit platform on Android.** winit's Android IME support is weak; a
  Kotlin `InputConnection` is the reliable path.

## Consequences

- Desktop parity by construction: every plugin surface, prompt and keybinding the
  attach client has, the phone has, and renderer improvements land in bterm and
  Android together.
- The native library is large: about 117 MB stripped for arm64 (56 MB compressed in
  the APK) with every bundled plugin linked. Trimming the plugin set to what an
  attach client needs is the main lever.
- The presenter plugin is left out until its Mermaid engine (wasmtime) builds with
  the NDK; the feedback plugin's embedded agent is left out on purpose.
- Phone-shaped layouts are the TUI's own; native chrome (a session drawer, agent
  notifications) layers on top through the plugins' typed state rather than
  replacing the attach client's UI.
