# Benchmark image

`photo.jpg` and `photo.webp` are one synthetic 1280 x 960 picture (smooth
gradients, film grain and hard edges), so the benchmarks need no outside files.
Made with libjpeg-turbo 3.1.4 and libwebp 1.6.0:

```sh
python3 photo.py    # writes photo.ppm
cjpeg -quality 93 -sample 2x2 -optimize photo.ppm > photo.jpg
cwebp -q 93 -m 6 photo.ppm -o photo.webp
```
