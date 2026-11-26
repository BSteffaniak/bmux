# Compile just the palette package against the already-built Nix release dependencies.
set -eu
d=$1
lib=$CARGO_TARGET_DIR/release/deps
flags=(--edition 2024 -C opt-level=3 -C codegen-units=1 -L "dependency=$lib")
deps=()
for artifact in bmux_cell_geometry-51ebfe719298b20c bmux_codec-318e0db4ec239cff bmux_terminal_protocol-fd8e346451a36538 bmux_unicode_segmentation-42e817605470ba4f foldhash-316dc38157da2ec2 memchr-cc014170da477e5c serde-0ff6460099ced5e9 thiserror-3d9b6820503f99e0 serde_json-a3f1ae5e84903107 bmux_tui-658a0795d79de659; do
 file="$lib/lib$artifact.rlib"; test -f "$file"; deps+=(--extern "${artifact%-*}=$file")
done
mkdir -p "$d"
export CARGO_MANIFEST_DIR="$PWD/packages/terminal-grid"
rustc "${flags[@]}" "${deps[@]}" --crate-name bmux_terminal_grid --crate-type rlib packages/terminal-grid/src/lib.rs -o "$d/libbmux_terminal_grid.rlib"
for name in style_palette_allocations style_palette_benchmark; do
 rustc "${flags[@]}" "${deps[@]}" --extern "bmux_terminal_grid=$d/libbmux_terminal_grid.rlib" "packages/terminal-grid/examples/$name.rs" -o "$d/$name"
done
rustc "${flags[@]}" "${deps[@]}" --test packages/terminal-grid/src/lib.rs -o "$d/grid-unit"
"$d/grid-unit" --quiet
