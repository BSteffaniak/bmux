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
//! drawn and shown, see `show.rs`), and
//! `--headless [steps]` (no terminal: run the core with a scripted driver in the world
//! `--seed`, `--free`/`--race`, `--rivals` and `--laps` choose, and print a summary). The
//! headless mode is part of the same example, so it builds with the same features.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

// The front end uses part of the core's API; the tests use the rest.
#[allow(dead_code)]
mod game;
mod headless;
#[allow(dead_code)] // Accessors the frame tests use.
mod racer;
mod run;
mod show;

use bmux_tui_components::raster3d::{Palette, Raster3d};

use racer::{Options, Racer};

fn parse<T: std::str::FromStr>(flag: &str, value: Option<&str>) -> Result<T, String> {
    value
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| format!("{flag} needs a number"))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut options = Options::default();
    let mut show = show::Show::default();
    let mut headless = None;
    let mut args = std::env::args().skip(1).peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--headless" => {
                headless = Some(
                    args.next_if(|value| value.parse::<u32>().is_ok())
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(3600),
                );
            }
            "--fps" => options.fps = parse::<u32>("--fps", args.next().as_deref())?.clamp(1, 240),
            "--seed" => options.seed = parse("--seed", args.next().as_deref())?,
            "--rivals" => options.rivals = parse::<u32>("--rivals", args.next().as_deref())?.min(7),
            "--laps" => options.laps = parse::<u32>("--laps", args.next().as_deref())?.clamp(1, 9),
            "--free" => options.race = false,
            "--race" => options.race = true,
            "--xterm256" => options.palette = Palette::Xterm256 { dither: false },
            "--dither" => options.palette = Palette::Xterm256 { dither: true },
            "--quantize" => options.quantize = parse("--quantize", args.next().as_deref())?,
            "--hold" => options.hold = parse("--hold", args.next().as_deref())?,
            "--dither-always" => {
                options.palette = Palette::Xterm256 { dither: true };
                options.dither_in_motion = true;
            }
            "--cells" => options.pixel_density = None,
            "--stats" => options.stats = true,
            "--time" => {
                let name = args.next().unwrap_or_default();
                options.time = racer::look::TimeOfDay::parse(&name).ok_or_else(|| {
                    format!("--time takes day, dusk, night, rain or cycle, not {name:?}")
                })?;
            }
            "--high-contrast" => options.access.high_contrast = true,
            "--reduced-motion" => options.access.reduced_motion = true,
            other if show.flag(other, &mut args)? => {}
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    if let Some(steps) = headless {
        headless::run(steps, options.world_config());
        return Ok(());
    }
    let host = show.host();
    let raster = show.raster(&mut options, &host)?;
    if show.report {
        let raster = raster.map_or_else(|| Raster3d::builder().build(&show.target(&host)), Ok)?;
        println!("{}", raster.report());
        return Ok(());
    }
    let mut racer = Racer::new(options);
    let images = raster
        .as_ref()
        .and_then(|raster| show::image_host(raster, &host));
    if let Some(raster) = raster {
        racer.show_with(raster);
    }
    run::run(racer, images)?;
    Ok(())
}
