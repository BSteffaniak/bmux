//! `city_racer`: an original arcade racing game in a procedural city, drawn in 3D in the
//! terminal. Free roam through traffic, or race rivals around a checkpoint route.
//!
//! Run with
//! `cargo run --release -p bmux_tui_components --example city_racer --features raster3d,plane,progress-bar,dialog,menu,bar-chart,sparkline`.
//!
//! Keys: arrows or WASD drive (hold them), space is the handbrake, `r` puts the car back on the
//! road, `c` changes the camera (chase, hood, orbit; the wheel zooms the orbit camera and
//! dragging turns it), `m` shows the large map, `t` changes the time of day (day, dusk, night,
//! rain, a cycle through them), `p` or Esc pauses, `q` quits. A terminal with
//! the kitty keyboard protocol reports key releases, so the car stops accelerating the moment a
//! key comes up; elsewhere a key counts as held for a moment after each press and auto-repeat.
//!
//! Flags: `--fps N` (frame rate, default 30), `--seed N`, `--free` (free roam) or `--race`,
//! `--rivals N`, `--laps N`, `--xterm256` (the 256-colour palette), `--dither` (the same,
//! dithered while the view is still: smoother gradients; `--dither-always` dithers a moving
//! view too, at three to four times the output), `--quantize N` (round colour channels to
//! multiples of N, 4 by default; 0 or 1 exact), `--hold N` (keep a cell's colours while they
//! move less than N per channel), `--cells` (cells only, even where the presenter draws
//! pixels), `--stats` (frame timings in the HUD), `--time day|dusk|night|rain|cycle`,
//! `--high-contrast` (a stronger palette, plain panels, cars told apart by brightness),
//! `--reduced-motion` (no camera shake, widening field of view or speed lines, fewer
//! particles; the start screen sets these three too),
//! `--output LIST`, `--supersample N`, `--density WxH`, `--palette NAME`, `--dithering NAME`,
//! `--backend NAME`, `--threads N`, `--simd NAME`, `--assume-all` and `--report` (how the view is
//! drawn and shown, see `show.rs`; with `--stats` the choices are printed on leaving too), and
//! `--headless [steps]` (no terminal: run the core with a scripted driver in the world
//! `--seed`, `--free`/`--race`, `--rivals` and `--laps` choose, and print a summary). The
//! headless mode is part of the same example, so it builds with the same features.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

mod cli;
// The front end uses part of the core's API; the tests use the rest.
#[allow(dead_code)]
mod game;
mod headless;
#[allow(dead_code)] // Accessors the frame tests use.
mod racer;
mod run;
mod show;

use bmux_tui_components::raster3d::CpuProvider;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    cli::main(
        CpuProvider,
        Some("nothing here draws on a GPU: run city_racer_gpu of bmux_raster3d_gpu"),
    )
}
