# Compile just the palette package against the already-built Nix release dependencies.
set -eu
d=$1
lib=$CARGO_TARGET_DIR/release/deps
flags=(--edition 2024 -C opt-level=3 -C codegen-units=1 -L "dependency=$lib")
deps=()
for k in bmux_cell_geometry bmux_codec bmux_terminal_protocol bmux_unicode_segmentation foldhash memchr serde thiserror serde_json bmux_tui; do
 files=("$lib"/lib"$k"-*.rlib); test "${#files[@]}" = 1; test -f "${files[0]}"; deps+=(--extern "$k=${files[0]}")
done
mkdir -p "$d"
export CARGO_MANIFEST_DIR="$PWD/packages/terminal-grid"
rustc "${flags[@]}" "${deps[@]}" --crate-name bmux_terminal_grid --crate-type rlib packages/terminal-grid/src/lib.rs -o "$d/libbmux_terminal_grid.rlib"
for name in style_palette_allocations style_palette_benchmark; do
 rustc "${flags[@]}" "${deps[@]}" --extern "bmux_terminal_grid=$d/libbmux_terminal_grid.rlib" "packages/terminal-grid/examples/$name.rs" -o "$d/$name"
done
rustc "${flags[@]}" "${deps[@]}" --test packages/terminal-grid/src/lib.rs -o "$d/grid-unit"
"$d/grid-unit" --quiet
