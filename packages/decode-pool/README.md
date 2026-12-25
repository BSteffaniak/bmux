# bmux_decode_pool

Decodes images (or anything else that takes a while) on a few background
threads, for a loop that draws frames and must not wait. The loop says which
decodes its current frame lacks, draws something else in their place, and is
woken when a result is ready.

- The newest content per image wins: it replaces a queued older one. A decode
  of older content that already runs is finished and delivered first, so an
  image replaced faster than it decodes still shows some of its contents.
- Decodes of images the frame no longer has are dropped or cancelled.
- The queue and the bytes of running and waiting results are bounded.

The caller supplies the decode function, the wake callback and what identifies
an image; formats, caches and textures stay with it. Threads and locks come
from `switchy_thread`, so with the `simulator` feature a run replays exactly
from its seed:

```sh
cargo test -p bmux_decode_pool
cargo test -p bmux_decode_pool --features simulator
```

`tests/bench_decode.rs` measures how long a frame loop is held up by decoding
on its own thread and through the pool.
