# bterm_start_scenes

The scenes bterm's start screen (`bmux_start_screen`) is drawn in, on the window's GPU
and at every pixel of it. A scene arranges sprites before a sky of its own; `Stage`
draws them in linear light, spreads what is bright, and grades the result.

- **Living Light**: aurora over still water, and one warm light. Sessions stand in a row.
- **Deep Space**: every session is a world with a face of its own, and one flies between them.
- **Retro Glass**: an old amber monitor. Sessions stand in a list, and one tunes in to them.
- **Night City**: a street in the rain. Sessions are its lit signs, and one goes from one to the next.

Look at one without a window, as pictures of chosen moments, or in a window with made-up
sessions:

```sh
cargo run --release -p bterm_start_scenes --example start_screen -- --shots DIR
cargo run --release -p bterm_start_scenes --example start_screen
```

## Letters

Words are set in [Outfit](https://github.com/Outfitio/Outfit-Fonts) (SIL Open Font
License, `assets/OFL.txt`), so that they look the same on every system. `assets`
has four fixed weights cut from its variable font with `fonttools`, without the
letters outside Latin: 200 (used as 300), 400, 500 and 600.
