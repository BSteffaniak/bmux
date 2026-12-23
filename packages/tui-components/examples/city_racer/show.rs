//! How the view is drawn and shown: the flags for everything `Raster3d::builder` offers, to try
//! each on the terminal at hand.
//!
//! Any of these but `--sixel-colors` makes the game draw through a `Raster3d` instead of its own two drawings:
//!
//! - `--output LIST`: comma separated, the first this terminal shows: `auto`, `pixels` (its
//!   best image protocol), `cells` (the finest blocks it draws itself), `half-blocks`,
//!   `quadrants`, `sextants`, `octants`, `braille`, `kitty`, `sixel`, `iterm2`;
//! - `--supersample 1|2|4|8|16`: samples averaged for each pixel;
//! - `--density WxH`: an image's pixels per cell;
//! - `--palette true-color|xterm256|ansi16` and `--dithering none|ordered|diffusion` (in motion
//!   too);
//! - `--sixel-colors N`: the most registers of a sixel frame that has more colours, 2 to 256:
//!   more look better and take more bytes;
//! - `--backend auto|cpu|gpu`, `--threads N`, `--simd auto|off|avx2|...`.
//!
//! `--assume-all` takes the terminal to show every glyph and image protocol, for one that is not
//! recognized. `--report` prints what would be chosen here and why, and exits.

use bmux_image::SixelOptions;
use bmux_image::host_caps::{HostImageCapabilities, detect_from_env};
use bmux_image::model::ImageProtocol;
use bmux_tui::capabilities::TerminalGlyphs;
use bmux_tui_components::raster3d::{
    Backend, BackendProvider, BuildError, Dither, Output, Palette, Raster3d, TargetCapabilities,
};

use crate::cli::parse;
use crate::racer::Options;

/// The flags given.
#[derive(Debug, Default)]
pub struct Show {
    outputs: Vec<Output>,
    supersample: Option<u8>,
    density: Option<[u16; 2]>,
    palette: Option<Palette>,
    dither: Option<Dither>,
    /// How sixel frames get their colours.
    pub sixel: SixelOptions,
    pub backend: Option<Backend>,
    threads: Option<std::num::NonZeroUsize>,
    simd: Option<bmux_cpu_dispatch::Limit>,
    assume_all: bool,
    /// Print the choices instead of playing.
    pub report: bool,
}

impl Show {
    /// Take the flag `name` and its value from `args`, if it is one of these.
    pub fn flag(
        &mut self,
        name: &str,
        args: &mut impl Iterator<Item = String>,
    ) -> Result<bool, String> {
        let mut value = || args.next().unwrap_or_default();
        match name {
            "--output" => {
                for name in value().split(',') {
                    let output = Output::parse(name).ok_or_else(|| {
                        format!("--output takes auto, pixels, cells, half-blocks, quadrants, sextants, octants, braille, kitty, sixel or iterm2, not {name:?}")
                    })?;
                    self.outputs.push(output);
                }
            }
            "--supersample" => self.supersample = Some(parse(name, Some(&value()))?),
            "--density" => {
                let text = value();
                let (columns, rows) = text
                    .split_once('x')
                    .ok_or("--density takes columns and rows, as 8x16")?;
                self.density = Some([parse(name, Some(columns))?, parse(name, Some(rows))?]);
            }
            "--palette" => {
                self.palette = Some(match value().as_str() {
                    "true-color" => Palette::TrueColor,
                    "xterm256" => Palette::Xterm256 { dither: false },
                    "ansi16" => Palette::Ansi16,
                    other => {
                        return Err(format!(
                            "--palette takes true-color, xterm256 or ansi16, not {other:?}"
                        ));
                    }
                });
            }
            "--dithering" => {
                self.dither = Some(match value().as_str() {
                    "none" => Dither::None,
                    "ordered" => Dither::Ordered,
                    "diffusion" => Dither::ErrorDiffusion,
                    other => {
                        return Err(format!(
                            "--dithering takes none, ordered or diffusion, not {other:?}"
                        ));
                    }
                });
            }
            "--sixel-colors" => {
                let registers: u16 = parse(name, Some(&value()))?;
                self.sixel = self.sixel.approximated(registers.clamp(2, 256));
            }
            "--backend" => {
                self.backend = Some(match value().as_str() {
                    "auto" => Backend::Auto,
                    "cpu" => Backend::CPU,
                    "gpu" => Backend::Gpu(None),
                    other => {
                        return Err(format!("--backend takes auto, cpu or gpu, not {other:?}"));
                    }
                });
            }
            "--threads" => self.threads = Some(parse(name, Some(&value()))?),
            "--simd" => {
                let text = value();
                let limit = text.parse().map_err(|error| format!("--simd: {error}"))?;
                self.simd = Some(limit);
            }
            "--assume-all" => self.assume_all = true,
            "--report" => self.report = true,
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The image protocols of this terminal.
    pub fn host(&self) -> HostImageCapabilities {
        let mut host = detect_from_env();
        if self.assume_all {
            host.kitty_graphics = true;
            host.sixel = true;
            host.iterm2_inline = true;
        }
        host
    }

    /// What this terminal shows.
    pub fn target(&self, host: &HostImageCapabilities) -> TargetCapabilities {
        let target = TargetCapabilities::detect().graphics(host.graphics());
        if self.assume_all {
            target.glyphs(TerminalGlyphs::ALL)
        } else {
            target
        }
    }

    /// Whether any of these flags was given.
    pub const fn asked(&self) -> bool {
        !self.outputs.is_empty()
            || self.supersample.is_some()
            || self.density.is_some()
            || self.palette.is_some()
            || self.dither.is_some()
            || self.backend.is_some()
            || self.threads.is_some()
            || self.simd.is_some()
    }

    /// The view as these flags have it, on `host`, drawn by a backend of `provider`, and
    /// `options` as it needs them.
    pub fn raster(
        &self,
        options: &mut Options,
        host: &HostImageCapabilities,
        provider: impl BackendProvider + 'static,
    ) -> Result<Raster3d, BuildError> {
        let backend = if self.threads.is_some() || self.simd.is_some() {
            Some(Backend::Cpu {
                threads: self.threads,
                simd: self.simd,
            })
        } else {
            self.backend.clone()
        };
        let mut builder = Raster3d::builder()
            .provider(provider)
            .backend(backend.unwrap_or_default())
            .supersample(self.supersample.unwrap_or(1))
            .dither(self.dither.unwrap_or_default())
            .quantize(options.quantize)
            .hold(options.hold);
        for &output in &self.outputs {
            builder = builder.or_output(output);
        }
        if let Some(density) = self.density {
            builder = builder.density(density);
        }
        let asked = (options.palette != Palette::TrueColor).then_some(options.palette);
        if let Some(palette) = self.palette.or(asked) {
            builder = builder.palette(palette);
        }
        let raster = builder.build(&self.target(host))?;
        if self.asked() {
            options.palette = raster.cell_options().paint.palette;
        }
        Ok(raster)
    }
}

/// `host` with the one image protocol `raster` shows its view with, if it is one.
pub fn image_host(
    raster: &Raster3d,
    host: &HostImageCapabilities,
) -> Option<HostImageCapabilities> {
    let protocol = match raster.output() {
        Output::Kitty => ImageProtocol::KittyGraphics,
        Output::Sixel => ImageProtocol::Sixel,
        Output::Iterm2 => ImageProtocol::ITerm2,
        _ => return None,
    };
    Some(host.clone().only(protocol))
}
