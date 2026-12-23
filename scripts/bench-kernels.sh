#!/usr/bin/env bash
# Time the CPU kernels hardware acceleration works on: image codecs and resampling, checksums,
# base64, hashing, the terminal parser and the 3D rasterizer's frames. Prints Markdown tables
# for docs/development/hardware-acceleration.md. Run it in the Nix shell.
#
#   scripts/bench-kernels.sh [raster|canvas|svg|image|fingerprint|tui|grid|racer]...
#
# BENCH_FILTER=TEXT times only the raster kernels whose name contains TEXT.
# BMUX_CPU_TIER=portable (sse41, avx2, ...) times another SIMD level of dispatched kernels.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

run() {
    local out
    # Fail on a filter that matches nothing, which cargo counts as success.
    out="$(nice -n 10 cargo test --release -q -j "${BENCH_JOBS:-8}" "$@" -- \
        --ignored --nocapture --test-threads 1)"
    grep '^|' <<<"$out" || {
        echo "no benchmark ran: cargo test $*" >&2
        exit 1
    }
    echo
}

[ $# -gt 0 ] || set -- raster canvas svg image fingerprint tui grid racer
echo "commit $(git rev-parse --short HEAD)$(git diff --quiet HEAD || echo ' (modified)'), $(rustc --version)"
echo "load average: $(uptime | sed 's/.*average[s]*: //')"
echo
for group in "$@"; do
    case "$group" in
        raster) run -p bmux_raster --features formats,vector --lib bench::bench_kernels ;;
        canvas) run -p bmux_canvas --test bench_drawing bench_kernels ;;
        svg) run -p bmux_svg --test bench_render bench_kernels ;;
        image) run -p bmux_image --test bench_base64 bench_kernels ;;
        fingerprint) run -p bmux_fingerprint --lib bench_kernels ;;
        tui) run -p bmux_tui --lib bench_kernels ;;
        grid) run -p bmux_terminal_grid --test bench_parser bench_kernels ;;
        racer) run -p bmux_tui_components \
            --features bar-chart,dialog,menu,plane,progress-bar,raster3d,sparkline \
            --test city_racer_bench racer_times ;;
        *) echo "unknown group: $group" >&2; exit 2 ;;
    esac
done
echo "load average: $(uptime | sed 's/.*average[s]*: //')"
