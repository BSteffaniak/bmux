# WebP test fixtures

`expected.tsv` records, for every still image here, its size and the first
eight bytes of the SHA-256 of the RGBA samples that libwebp 1.6.0's `dwebp
-pam` writes for it (default options: fancy upsampling, no dithering). The
tests require bmux_raster's output to match exactly.

## Sources

All files are covered by libwebp's BSD-3-Clause license (`LICENSE`) and patent
grant (`PATENTS`), copied from the libwebp repository.

61 files are copied unchanged from
[libwebp-test-data](https://chromium.googlesource.com/webm/libwebp-test-data)
(commit `06ddd96e276c2c638a72d39d3c0f340afd61978c`, "distributed under the
same terms as libwebp"): `test`, `test-nostrong`, `vp80-*`, `segment0*`,
`small_*`, `very_short`, `bug3`, `lossy_q0_f100`, `lossy_alpha4`, `alpha_*`
(except the ones below), `lossless*`, `dual_transform`,
`one_color_no_palette`, `bad_palette_index` and `color_cache_bits_11`.

The other 16 were made from libwebp-test-data images (`bryce.png` and
`alpha1.png` are `dwebp` outputs of `bryce.webp` and `lossy_alpha1.webp`) with
libwebp 1.6.0's tools:

| File | Command |
| --- | --- |
| `bryce_crop_x1` | `cwebp -q 60 -crop 5 5 77 1 bryce.png` |
| `bryce_crop_1x` | `cwebp -q 60 -crop 5 5 1 77 bryce.png` |
| `bryce_crop_17` | `cwebp -q 90 -crop 0 0 17 17 bryce.png` |
| `bryce_crop_odd` | `cwebp -q 60 -crop 101 37 333 211 bryce.png` |
| `grid_lossy` | `cwebp -q 90 grid.png` |
| `peak_nostrong` | `cwebp -q 50 -f 80 -nostrong peak.png` (simple loop filter) |
| `peak_sharp7` | `cwebp -q 40 -f 100 -sharpness 7 peak.png` |
| `peak_seg1` | `cwebp -q 70 -segments 1 peak.png` |
| `peak_partlimit` | `cwebp -q 80 -partition_limit 100 peak.png` |
| `alpha_crop` | `cwebp -q 70 -crop 3 7 101 55 alpha1.png` |
| `alpha_m1_fast` | `cwebp -q 70 -alpha_method 1 -alpha_filter fast alpha1.png` |
| `alpha_ll_crop` | `cwebp -lossless -crop 1 1 99 33 alpha1.png` |
| `alpha_raw_horizontal`, `alpha_raw_vertical`, `alpha_raw_gradient` | `alpha_no_compression.webp` with its `ALPH` header byte (offset 38) set to `0x04`, `0x08` and `0x1c` (gradient plus the ignored pre-processing flag) |
| `anim_offset` | see below |

`anim_offset` is a 64x48 animation whose first frame, 40x30 at (10, 6), is lossy
with alpha:

```sh
cwebp -q 60 -crop 0 0 40 30 alpha1.png -o f1.webp
cwebp -lossless -resize 64 48 peak.png -o f2.webp
webpmux -frame f1.webp +100+10+6+0-b -frame f2.webp +100+0+0+1+b \
  -loop 0 -bgcolor 255,255,0,255 -o anim_offset.webp
```

Its expected first frame is `webpmux -get frame 1 anim_offset.webp` decoded by
`dwebp -pam`, on a transparent canvas (`first_animation_frame_on_transparent_canvas`).

## Refreshing

```sh
nix shell nixpkgs#libwebp -c sh -c 'for f in *.webp; do
  dwebp "$f" -pam -o "/tmp/${f%.webp}.pam"; done'
```

then, for each PAM, hash the bytes after its `ENDHDR` line (`tail -c +N | sha256sum`)
and record the first 16 hex digits in `expected.tsv`.

## Wider local checks

`corpus_matches_dwebp` (ignored by default) compares every `*.webp` in
`$WEBP_CORPUS` with the `dwebp -pam` output of the same name in `$WEBP_REFS`:

```sh
WEBP_CORPUS=libwebp-test-data WEBP_REFS=refs \
  cargo test -p bmux_raster --features webp --release corpus_matches_dwebp -- --ignored --nocapture
```

`WEBP_MUTATIONS=<n>` raises the number of corruptions per fixture in
`corrupted_fixtures_never_panic`, and `bench_decode` times the files in
`$WEBP_BENCH`.
