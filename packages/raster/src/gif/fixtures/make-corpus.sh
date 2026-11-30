#!/usr/bin/env bash
# Regenerates the encoder-made GIF corpus (run once; outputs are committed).
# Needs ImageMagick 7 and gifsicle:
#   nix shell nixpkgs#imagemagick nixpkgs#gifsicle --command ./make-corpus.sh
# The hand-built streams (deferred clear, odd code sizes, off-screen frames,
# unusual extensions) are written by tools/codec-reference (`gif synth`).
set -euo pipefail
cd "$(dirname "$0")"
m() { magick "$@"; }
base="-size 40x30 gradient:#ff2000-#0030ff -swirl 120"
# Code sizes 2..8: 2, 4, 8, ... 256 colours, no dithering.
for colors in 2 4 8 16 32 64 128 256; do
  m $base -dither None -colors $colors "colors-$colors.gif"
done
m $base -dither None -colors 64 -interlace GIF interlaced.gif
# Transparency: a disc punched out of the gradient.
m $base -alpha set -channel A -fx 'hypot(i-20,j-15)<9?0:1' +channel -dither None -colors 32 transparent.gif
# Enough pixels and colours to fill the 4096-entry table several times.
m -size 160x120 plasma:fractal -seed 7 -dither None -colors 256 table-full.gif 2>/dev/null \
  || m -size 160x120 gradient:red-blue -swirl 400 -dither None -colors 256 table-full.gif
# Animation: offsets, every disposal method, local palettes, delays and a loop count.
m -size 24x18 xc:#204060 \
  \( -size 10x8 xc:#e0a000 -set page +2+3 -set dispose None -set delay 7 \) \
  \( -size 12x6 xc:#00c080 -set page +9+9 -set dispose Background -set delay 13 \) \
  \( -size 8x8 xc:#c00060 -set page +14+2 -set dispose Previous -set delay 0 \) \
  \( -size 24x18 gradient:white-black -set page +0+0 -set dispose Undefined -set delay 250 \) \
  -loop 3 animated.gif
gifsicle --colors 16 --interlace animated.gif -o animated-interlaced.gif
gifsicle --no-loopcount --disposal background --delay 4 animated.gif -o animated-background.gif
# Transparent index on every frame, frames cropped to their changes.
gifsicle --transparent "#204060" -O2 animated.gif -o animated-transparent.gif
