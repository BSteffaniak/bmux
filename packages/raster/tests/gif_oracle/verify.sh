#!/usr/bin/env bash
# Re-verifies the animation encoder's oracle cases with independent decoders,
# then records the verified bytes in oracle.tsv. Run from the repository root
# inside `nix develop` (for cargo); the reference tools come from nixpkgs:
#   nix develop --command packages/raster/tests/gif_oracle/verify.sh
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cargo run --quiet --release -p bmux_raster --features gif --example gif_oracle -- "$work/cases" \
  >"$work/cases.tsv"
nix shell nixpkgs#imagemagick nixpkgs#giflib nixpkgs#python3 --command \
  python3 -I "$here/verify.py" "$work/cases" "$work/cases.tsv" >"$work/oracle.tsv"
mv "$work/oracle.tsv" "$here/oracle.tsv"
echo "oracle.tsv updated: every case verified by ImageMagick and giflib" >&2
