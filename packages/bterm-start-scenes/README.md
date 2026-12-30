# bterm_start_scenes

The scenes bterm's start screen (`bmux_start_screen`) is drawn in, on the window's GPU
and at every pixel of it. A scene arranges sprites before a sky of its own; `Stage`
draws them in linear light, spreads what is bright, and grades the result.

- **Living Light**: a cold night sky with one warm light in it. Warm is alive.

Look at one without a window, as pictures of chosen moments, or in a window with made-up
sessions:

```sh
cargo run --release -p bterm_start_scenes --example start_screen -- --shots DIR
cargo run --release -p bterm_start_scenes --example start_screen
```
