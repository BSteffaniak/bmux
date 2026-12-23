//! The `city_racer` example of `bmux_tui_components`, with the GPU to draw on.
//!
//! Run with `cargo run --release -p bmux_raster3d_gpu --example city_racer_gpu -- --backend gpu`.
//! It takes all of `city_racer`'s flags. `--backend auto` uses the GPU where it is faster,
//! and `gpu` for all it can draw; the CPU draws until it is ready. `--stats` prints, on leaving,
//! what drew the view. Without a flag that says how to draw, the game draws as `city_racer` does.

#[path = "../../tui-components/examples/city_racer/cli.rs"]
mod cli;
// The front end uses part of the core's API; the tests use the rest.
#[allow(dead_code)]
#[path = "../../tui-components/examples/city_racer/game/mod.rs"]
mod game;
#[path = "../../tui-components/examples/city_racer/headless.rs"]
mod headless;
#[allow(dead_code)] // Accessors the frame tests use.
#[path = "../../tui-components/examples/city_racer/racer/mod.rs"]
mod racer;
#[path = "../../tui-components/examples/city_racer/run.rs"]
mod run;
#[path = "../../tui-components/examples/city_racer/show.rs"]
mod show;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    cli::main(bmux_raster3d_gpu::GpuProvider::default(), None)
}
