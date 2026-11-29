#!/usr/bin/env bash
# build.sh DIR: release-build the palette benchmarks from the current tree into DIR.
# Run from the repository root in the Nix shell.
set -euo pipefail
cargo build --release --locked --offline -p bmux_terminal_grid \
  --example style_palette_benchmark --example style_palette_allocations
mkdir -p "$1"
cp "$CARGO_TARGET_DIR"/release/examples/style_palette_{benchmark,allocations} "$1"/
