# bmux fuzz targets

Standalone `cargo-fuzz` workspace for coverage-guided fuzzing of untrusted
wire, protocol, keyboard, image, and terminal-stream decoders.

## Targets

- `ipc_frame_decoder` — `bmux_ipc::frame` exact/streaming & compressed frame decoders
- `codec_decoder` — `bmux_codec` stable, typed, and bounded positional decoders
- `recording_protocol_decoder` — `bmux_recording_protocol::read_frames`
- `snapshot_protocol_decoder` — `bmux_snapshot_protocol` codec decoders
- `attach_protocol_decoder` — `bmux_attach_layout_protocol` + `bmux_attach_image_protocol` decoders
- `image_protocol_interceptor` — `bmux_image::ImageInterceptor` + `ImageRegistry`
- `keyboard_protocol_decoder` — `bmux_keyboard` CSI-u and legacy VT decoders
- `terminal_grid_stream` — `bmux_terminal_grid::TerminalGridStream` + `TerminalProtocolTracker`

Seed corpora live under `fuzz/corpus/<target>/`.

## Running locally

Requires a nightly Rust toolchain and `cargo-fuzz`:

```bash
cargo install cargo-fuzz
cargo +nightly fuzz run --fuzz-dir fuzz ipc_frame_decoder fuzz/corpus/ipc_frame_decoder -- -max_total_time=30
```
