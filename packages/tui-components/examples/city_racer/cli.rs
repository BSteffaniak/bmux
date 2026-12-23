//! The arguments, and what they start: all of `city_racer` but where its backends come from.

use bmux_tui_components::raster3d::{Backend, BackendProvider, Palette};

use crate::racer::{Options, Racer};
use crate::{headless, racer, run, show};

pub fn parse<T: std::str::FromStr>(flag: &str, value: Option<&str>) -> Result<T, String> {
    value
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| format!("{flag} needs a number"))
}

/// Do what the arguments say, with backends of `provider`. `no_gpu` is why it has none that draw
/// on a GPU, for whoever asks for one.
///
/// # Errors
///
/// Returns what is wrong with the arguments, and terminal and input errors.
pub fn main(
    provider: impl BackendProvider + 'static,
    no_gpu: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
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
    if let (Some(Backend::Gpu(_)), Some(why)) = (&show.backend, no_gpu) {
        return Err(why.into());
    }
    let stats = options.stats;
    let raster = show.raster(&mut options, &host, provider)?;
    if show.report {
        println!("{}", raster.report());
        return Ok(());
    }
    let raster = show.asked().then_some(raster);
    let mut racer = Racer::new(options);
    let images = raster
        .as_ref()
        .and_then(|raster| show::image_host(raster, &host))
        .map(|host| (host, show.sixel));
    if let Some(raster) = raster {
        racer.show_with(raster);
    }
    let report = run::run(racer, images)?;
    if stats && let Some(report) = report {
        println!("{report}");
    }
    Ok(())
}
