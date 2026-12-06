# bmux fuzz targets

Standalone `cargo-fuzz` workspace for coverage-guided fuzzing of untrusted
wire, protocol, and terminal-stream decoders.

## Targets

- `ipc_frame_decoder` — `bmux_ipc::frame` exact/streaming & compressed frame decoders
- `codec_decoder` — `bmux_codec` stable, typed, and bounded positional decoders
- `recording_protocol_decoder` — `bmux_recording_protocol::read_frames`
- `image_protocol_interceptor` — `bmux_image::ImageInterceptor` + `ImageRegistry`
- `terminal_grid_stream` — `bmux_terminal_grid::TerminalGridStream` + `TerminalProtocolTracker`

## Running locally

Requires a nightly Rust toolchain and `cargo-fuzz`:

```bash
cargo install cargo-fuzz
cargo +nightly fuzz run --fuzz-dir fuzz ipc_frame_decoder -- -max_total_time=30
```
