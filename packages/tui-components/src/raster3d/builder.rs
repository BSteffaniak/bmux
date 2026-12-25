//! [`Raster3d`]: one view of 3D scenes, from what the target shows and what the program wants to
//! cells and images, with every choice on the way open to both.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use bmux_render_policy::Settings;
use bmux_tui::capabilities::{GlyphSupport, TerminalColorDepth};
use bmux_tui::geometry::Rect;
use bmux_tui::image::{ImageKey, ImagePayload, ImagePixelFormat};
use bmux_tui::paint::PaintCx;

use super::backend::{BackendInfo, RenderBackend, RenderError, Ticket, Wait};
use super::cpu::CpuBackend;
use super::encode::CellEncoder;
use super::frame::{ColorHold, FrameBuffer, PaintOptions, Palette};
use super::output::{CellEncoding, CellFrame, CellOptions, Dither, RenderSpec, Rendered};
use super::raster::RasterStats;
use super::scene::SceneList;
use super::target::{
    Backend, BackendProvider, BackendRequest, CpuProvider, Fallback, Rejected, TargetCapabilities,
    cpu_backend,
};

/// A way to show a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Output {
    /// The best the target surely shows without cost to the connection: pixels where the
    /// presenter draws them itself ([`Self::Presenter`]), else [`Self::AutoCells`]. Terminal
    /// image protocols send every frame as a whole image, so they are only used when asked for
    /// ([`Self::Pixels`]), and the report says so where there is one.
    Auto,
    /// Pixels by the best way the target has: drawn by the presenter, else through the kitty
    /// graphics protocol, sixels or iTerm2's inline images, in this order. With
    /// `.output(Output::Pixels).or_output(Output::Auto)` cells are left for where it has none.
    Pixels,
    /// Cells of the finest blocks the target is known to draw itself, whatever its font.
    AutoCells,
    /// Cells in this encoding.
    Cells(CellEncoding),
    /// Pixels, drawn by the presenter itself: a window, a browser.
    Presenter,
    /// Pixels through the kitty graphics protocol.
    Kitty,
    /// Pixels through sixels, of as many colours as [`Raster3dBuilder::sixel_colors`] says.
    Sixel,
    /// Pixels through iTerm2's inline images.
    Iterm2,
}

impl Output {
    /// The name settings use.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Pixels => "pixels",
            Self::AutoCells => "cells",
            Self::Cells(encoding) => encoding.name(),
            Self::Presenter => "presenter",
            Self::Kitty => "kitty",
            Self::Sixel => "sixel",
            Self::Iterm2 => "iterm2",
        }
    }

    /// The output of this [`Self::name`].
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [
            Self::Auto,
            Self::Pixels,
            Self::AutoCells,
            Self::Presenter,
            Self::Kitty,
            Self::Sixel,
            Self::Iterm2,
        ]
        .into_iter()
        .chain(CellEncoding::ALL.map(Self::Cells))
        .find(|output| output.name() == name)
    }

    /// Whether it shows an image, with cells under it.
    #[must_use]
    pub const fn is_image(self) -> bool {
        matches!(
            self,
            Self::Pixels | Self::Presenter | Self::Kitty | Self::Sixel | Self::Iterm2
        )
    }
}

/// Why a [`Raster3d`] could not be made.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BuildError {
    /// So many samples per pixel cannot be averaged: 1, 2, 4, 8 and 16 can.
    Supersample(u8),
    /// An image needs at least one pixel per cell each way.
    Density([u16; 2]),
    /// There is no backend as asked for, and nothing may stand in.
    Backend(RenderError),
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Supersample(samples) => {
                write!(f, "{samples} samples per pixel: expected 1, 2, 4, 8 or 16")
            }
            Self::Density([columns, rows]) => {
                write!(f, "an image of {columns} x {rows} pixels per cell")
            }
            Self::Backend(error) => write!(f, "no backend: {error}"),
        }
    }
}

impl std::error::Error for BuildError {}

/// One thing decided for a view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// What was decided on (`output`, `palette`, ...).
    pub about: &'static str,
    /// What was chosen.
    pub chosen: String,
    /// Why.
    pub why: String,
    /// What was considered first, and why it was not chosen.
    pub rejected: Vec<Rejected>,
}

impl fmt::Display for Choice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {} ({})", self.about, self.chosen, self.why)?;
        for rejected in &self.rejected {
            write!(f, "\n    {rejected}")?;
        }
        Ok(())
    }
}

/// Everything decided for a view, and what draws it now.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Report {
    /// The decisions of [`Raster3dBuilder::build`].
    pub choices: Vec<Choice>,
    /// What the backend says of itself: one that goes on deciding (a GPU's readiness, which of
    /// two is faster) tells it here.
    pub backend: BackendInfo,
    /// The last frame the backend could not draw and the CPU did, and how many there were.
    pub fell_back: Option<(String, u64)>,
}

impl Report {
    /// The decision about `about`.
    #[must_use]
    pub fn choice(&self, about: &str) -> Option<&Choice> {
        self.choices.iter().find(|choice| choice.about == about)
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for choice in &self.choices {
            writeln!(f, "{choice}")?;
        }
        write!(f, "drawing with: {}", self.backend.name)?;
        if !self.backend.detail.is_empty() {
            write!(f, ", {}", self.backend.detail)?;
        }
        if let Some((why, frames)) = &self.fell_back {
            write!(f, "\nframes the CPU drew instead: {frames} (last: {why})")?;
        }
        Ok(())
    }
}

/// Says how a [`Raster3d`] draws: every lever there is, each with a default.
///
/// ```
/// use bmux_tui_components::raster3d::{
///     CellEncoding, Dither, Output, Palette, Raster3d, TargetCapabilities,
/// };
///
/// let raster = Raster3d::builder()
///     .output(Output::Cells(CellEncoding::Octants))
///     .or_output(Output::Cells(CellEncoding::HalfBlocks))
///     .supersample(4)
///     .palette(Palette::Xterm256 { dither: false })
///     .dither(Dither::Ordered)
///     .build(&TargetCapabilities::TRUE_COLOR)?;
/// // Nothing says that this terminal has octants.
/// assert_eq!(raster.output(), Output::Cells(CellEncoding::HalfBlocks));
/// let output = raster.report().choice("output").expect("always decided").clone();
/// assert_eq!(output.rejected[0].option, "octants");
/// # Ok::<(), bmux_tui_components::raster3d::BuildError>(())
/// ```
pub struct Raster3dBuilder {
    request: BackendRequest,
    provider: Box<dyn BackendProvider>,
    outputs: Vec<Output>,
    samples: u8,
    density: Option<[u16; 2]>,
    palette: Option<Palette>,
    dither: Dither,
    quantize: u8,
    hold: u8,
    diff_readback: bool,
    keep_pixels: bool,
    cells_from_image: bool,
    latency: u8,
    stream: u32,
    sixel_colors: Option<u16>,
}

impl fmt::Debug for Raster3dBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Raster3dBuilder")
            .field("request", &self.request)
            .field("outputs", &self.outputs)
            .field("samples", &self.samples)
            .field("palette", &self.palette)
            .field("dither", &self.dither)
            .finish_non_exhaustive()
    }
}

impl Default for Raster3dBuilder {
    fn default() -> Self {
        Self {
            request: BackendRequest::default(),
            provider: Box::new(CpuProvider),
            outputs: Vec::new(),
            samples: 1,
            density: None,
            palette: None,
            dither: Dither::None,
            quantize: 0,
            hold: 0,
            diff_readback: true,
            keep_pixels: false,
            cells_from_image: false,
            latency: 0,
            stream: 0,
            sixel_colors: None,
        }
    }
}

impl Raster3dBuilder {
    /// Who draws ([`Backend::Auto`] unless said).
    #[must_use]
    pub fn backend(mut self, backend: Backend) -> Self {
        self.request.backend = backend;
        self
    }

    /// The user's settings for 3D scenes, which decide what [`Self::backend`] leaves open.
    #[must_use]
    pub fn settings(mut self, settings: Settings) -> Self {
        self.request.settings = settings;
        self
    }

    /// Where backends come from: [`CpuProvider`] unless a program links another.
    #[must_use]
    pub fn provider(mut self, provider: impl BackendProvider + 'static) -> Self {
        self.provider = Box::new(provider);
        self
    }

    /// What happens when the backend cannot draw ([`Fallback::Cpu`] unless said).
    #[must_use]
    pub const fn fallback(mut self, fallback: Fallback) -> Self {
        self.request.fallback = fallback;
        self
    }

    /// Show the view as `output` if the target can, and forget the outputs named before.
    /// Unless said, [`Output::Auto`].
    #[must_use]
    pub fn output(mut self, output: Output) -> Self {
        self.outputs.clear();
        self.or_output(output)
    }

    /// Show the view as `output` if the target can show none of those named before. After the
    /// last, half blocks are left, which every target shows.
    ///
    /// For an image, the first cells named after it that the target shows are what goes under
    /// it.
    #[must_use]
    pub fn or_output(mut self, output: Output) -> Self {
        self.outputs.push(output);
        self
    }

    /// Average `samples` (1, 2, 4, 8 or 16) for each pixel, of cells and of an image, which
    /// smooths edges and changes nothing else ([`RenderSpec::samples`]).
    ///
    /// Across and down they are 1 × 2, 2 × 2, 2 × 4 and 4 × 4: where they are not as many each
    /// way there are more down, because the pixels of quadrants and sextants are higher than
    /// wide, and the others' and an image's square. [`Self::build`] refuses any other number.
    #[must_use]
    pub const fn supersample(mut self, samples: u8) -> Self {
        self.samples = samples;
        self
    }

    /// The pixels per cell (columns, rows) of an image. Unless said, 8 × 16, or 16 × 32 where a
    /// cell is known to be 12 pixels wide or more.
    #[must_use]
    pub const fn density(mut self, density: [u16; 2]) -> Self {
        self.density = Some(density);
        self
    }

    /// The most colours (2 to 256) of a sixel image that has more than 256. Unless said, what
    /// the presenter is set to: with `bmux_image`, its `ImageConfig::sixel`, 128 if that says
    /// nothing. More look better and take more bytes; 16 suit a slow connection.
    ///
    /// The number travels in the image's key ([`Drawn::key`]).
    #[must_use]
    pub const fn sixel_colors(mut self, colors: u16) -> Self {
        self.sixel_colors = Some(colors);
        self
    }

    /// The cells' colours. Unless said, as many as the target has.
    #[must_use]
    pub const fn palette(mut self, palette: Palette) -> Self {
        self.palette = Some(palette);
        self
    }

    /// How a palette of fixed colours shows the ones between them ([`Dither::None`] unless said).
    #[must_use]
    pub const fn dither(mut self, dither: Dither) -> Self {
        self.dither = dither;
        self
    }

    /// Round cells' colour channels to multiples of `step`
    /// ([`PaintOptions::quantize`]; `0`: off).
    #[must_use]
    pub const fn quantize(mut self, step: u8) -> Self {
        self.quantize = step;
        self
    }

    /// Keep what a cell showed while its pixels move by no more than `threshold`
    /// ([`CellOptions::hold`]; `0`: off).
    #[must_use]
    pub const fn hold(mut self, threshold: u8) -> Self {
        self.hold = threshold;
        self
    }

    /// Whether a GPU that makes cells sends back only those that changed (it does unless told
    /// not to). It never changes what they are.
    #[must_use]
    pub const fn diff_readback(mut self, on: bool) -> Self {
        self.diff_readback = on;
        self
    }

    /// Give the pixels the cells are made of too, as they show and with their depths and tags
    /// ([`Drawn::pixels`]): to make cells by hand ([`FrameBuffer::paint_with`]) or to ask what
    /// is in front of a point. From a GPU they must be read back.
    #[must_use]
    pub const fn keep_pixels(mut self, on: bool) -> Self {
        self.keep_pixels = on;
        self
    }

    /// Take the cells under an image from it, the pixel in the middle of each of their parts,
    /// instead of drawing the scene again for them. They cost next to nothing and show what the
    /// image does, but are not as smooth as cells drawn as such.
    ///
    /// Unless there is an image, and it has at least a pixel for each part, it changes nothing.
    #[must_use]
    pub const fn cells_from_image(mut self, on: bool) -> Self {
        self.cells_from_image = on;
        self
    }

    /// Show each frame `frames` frames late (at most 3), so that a GPU draws one while the
    /// program prepares the next. Unless said `0`: each is waited for. Without a GPU nothing
    /// runs meanwhile, and no frame is late.
    #[must_use]
    pub const fn frame_latency(mut self, frames: u8) -> Self {
        self.latency = if frames > MOST_LATENCY {
            MOST_LATENCY
        } else {
            frames
        };
        self
    }

    /// The first of the two streams it draws in ([`RenderSpec::stream`]); `0` unless said.
    /// Only several views on one backend need it.
    #[must_use]
    pub const fn stream(mut self, stream: u32) -> Self {
        self.stream = stream;
        self
    }

    /// Decide everything for `target`.
    ///
    /// # Errors
    ///
    /// * [`BuildError::Supersample`] and [`BuildError::Density`] for impossible numbers
    /// * [`BuildError::Backend`] if there is no backend as asked for and none may stand in. A
    ///   target that shows nothing asked for is no error: it gets half blocks
    pub fn build(self, target: &TargetCapabilities) -> Result<Raster3d, BuildError> {
        let samples = supersamples(self.samples).ok_or(BuildError::Supersample(self.samples))?;
        if let Some(density) = self.density.filter(|density| density.contains(&0)) {
            return Err(BuildError::Density(density));
        }
        let mut choices = Vec::new();
        let provided = self
            .provider
            .provide(&self.request)
            .map_err(BuildError::Backend)?;
        // One that starts on the CPU and goes on to the GPU asked for says so in `why`.
        let gpu = matches!(self.request.backend, Backend::Gpu(_)) && provided.rejected.is_empty();
        choices.push(Choice {
            about: "backend",
            chosen: if gpu {
                "gpu".into()
            } else {
                provided.backend.info().name
            },
            why: provided.why,
            rejected: provided.rejected,
        });
        let (output, encoding) = outputs(&self.outputs, target, &mut choices);
        let palette = palette(self.palette, target, &mut choices);
        let dither = self.chosen_dither(palette, &mut choices);
        let options = CellOptions::new()
            .encoding(encoding)
            .paint(PaintOptions {
                palette,
                quantize: self.quantize,
            })
            .dither(dither)
            .hold(self.hold)
            .ansi(target.ansi)
            .diff_readback(self.diff_readback);
        let mut picks = false;
        let mut views = vec![ViewPlan {
            density: encoding.density(),
            image: false,
        }];
        if output.is_image() {
            let density = self.image_density(target, &mut choices);
            let [across, down] = encoding.density();
            picks = self.cells_from_image && density[0] >= across && density[1] >= down;
            if picks {
                views.clear();
            }
            views.push(ViewPlan {
                density,
                image: true,
            });
        }
        if self.samples > 1 {
            choices.push(Choice {
                about: "samples per pixel",
                chosen: format!("{} x {}", samples[0], samples[1]),
                why: "asked for".to_owned(),
                rejected: Vec::new(),
            });
        }
        if self.latency > 0 {
            choices.push(Choice {
                about: "frame latency",
                chosen: self.latency.to_string(),
                why: "asked for; frames are only late while a GPU draws them".to_owned(),
                rejected: Vec::new(),
            });
        }
        Ok(Raster3d {
            backend: provided.backend,
            cpu: None,
            request: self.request,
            output,
            options,
            views,
            samples,
            stream: self.stream,
            sixel_colors: self.sixel_colors,
            keep_pixels: self.keep_pixels,
            picker: picks.then(Picker::default),
            latency: usize::from(self.latency),
            waiting: VecDeque::new(),
            last: None,
            choices,
            fell_back: None,
        })
    }

    fn chosen_dither(&self, palette: Palette, choices: &mut Vec<Choice>) -> Dither {
        let within = matches!(palette, Palette::Xterm256 { dither: true });
        let dither = if within && self.dither == Dither::None {
            Dither::Ordered
        } else {
            self.dither
        };
        if dither != Dither::None {
            let mut choice = Choice {
                about: "dither",
                chosen: format!("{dither:?}"),
                why: "asked for".to_owned(),
                rejected: Vec::new(),
            };
            if palette == Palette::TrueColor {
                "none".clone_into(&mut choice.chosen);
                "the palette has every colour".clone_into(&mut choice.why);
            }
            choices.push(choice);
        }
        dither
    }

    fn image_density(&self, target: &TargetCapabilities, choices: &mut Vec<Choice>) -> [u16; 2] {
        let (density, why) = match (self.density, target.graphics.cell) {
            (Some(density), _) => (density, "asked for".to_owned()),
            (None, Some([width, height])) => (
                if width >= 12 { [16, 32] } else { [8, 16] },
                format!("a cell is {width} x {height} pixels"),
            ),
            (None, None) => ([8, 16], "a cell's size is not known".to_owned()),
        };
        choices.push(Choice {
            about: "image density",
            chosen: format!("{} x {} pixels per cell", density[0], density[1]),
            why,
            rejected: Vec::new(),
        });
        density
    }
}

/// The most frames a view may be late: a backend keeps at least eight uncollected ones, and an
/// image and its cells are two.
const MOST_LATENCY: u8 = 3;

/// How many uncollected frames any backend keeps.
const MOST_ON_THEIR_WAY: usize = 8;

/// How `samples` lie in a pixel: columns and rows. A pixel is higher than wide, or square.
/// `None` for a number no backend takes.
#[must_use]
pub const fn supersamples(samples: u8) -> Option<[u16; 2]> {
    Some(match samples {
        1 => [1, 1],
        2 => [1, 2],
        4 => [2, 2],
        8 => [2, 4],
        16 => [4, 4],
        _ => return None,
    })
}

/// Whether `target` shows `encoding` when asked to, or why not.
fn shows(target: &TargetCapabilities, encoding: CellEncoding) -> Result<GlyphSupport, String> {
    let glyphs = &target.glyphs;
    let support = match encoding {
        CellEncoding::HalfBlocks => GlyphSupport::Drawn,
        CellEncoding::Quadrants => glyphs.quadrants,
        CellEncoding::Sextants => glyphs.sextants,
        CellEncoding::Octants => glyphs.octants,
        CellEncoding::Braille => glyphs.braille,
    };
    if support == GlyphSupport::Unknown {
        return Err("the target is not known to have these glyphs".to_owned());
    }
    Ok(support)
}

/// The finest blocks `target` draws itself.
fn best_cells(target: &TargetCapabilities, rejected: &mut Vec<Rejected>) -> CellEncoding {
    for encoding in [
        CellEncoding::Octants,
        CellEncoding::Sextants,
        CellEncoding::Quadrants,
    ] {
        let why = match shows(target, encoding) {
            Ok(GlyphSupport::Drawn) => return encoding,
            Ok(_) => "the target may have these glyphs, but nothing says for sure".to_owned(),
            Err(why) => why,
        };
        rejected.push(Rejected::new(encoding.name(), why));
    }
    CellEncoding::HalfBlocks
}

/// Whether `target` shows `output`, and as what (never one of the automatic ones), with why;
/// what it was not is added to `rejected`.
fn shown(
    output: Output,
    target: &TargetCapabilities,
    rejected: &mut Vec<Rejected>,
) -> Option<(Output, String)> {
    let graphics = &target.graphics;
    let (has, what) = match output {
        Output::Auto => {
            if graphics.presenter {
                let why = "the target draws images itself";
                return Some((Output::Presenter, why.to_owned()));
            }
            let why = "the target does not draw images itself";
            rejected.push(Rejected::new(Output::Presenter.name(), why));
            for (output, has) in [
                (Output::Kitty, graphics.kitty),
                (Output::Sixel, graphics.sixel),
                (Output::Iterm2, graphics.iterm2),
            ] {
                if has {
                    let why = "it sends a whole image every frame: only when asked for (`pixels`)";
                    rejected.push(Rejected::new(output.name(), why));
                }
            }
            return shown(Output::AutoCells, target, rejected);
        }
        Output::Pixels => {
            for (output, has) in [
                (Output::Presenter, graphics.presenter),
                (Output::Kitty, graphics.kitty),
                (Output::Sixel, graphics.sixel),
                (Output::Iterm2, graphics.iterm2),
            ] {
                if has {
                    let why = "the best way the target has to show pixels";
                    return Some((output, why.to_owned()));
                }
            }
            let why = "the target shows no pixels";
            rejected.push(Rejected::new(output.name(), why));
            return None;
        }
        Output::AutoCells => {
            let encoding = best_cells(target, rejected);
            let why = "the finest blocks the target is known to draw";
            return Some((Output::Cells(encoding), why.to_owned()));
        }
        Output::Cells(encoding) => {
            return match shows(target, encoding) {
                Ok(GlyphSupport::Drawn) => Some((output, "asked for".to_owned())),
                Ok(support) => {
                    let why = format!("asked for; the glyphs are {}", support.name());
                    Some((output, why))
                }
                Err(why) => {
                    rejected.push(Rejected::new(encoding.name(), why));
                    None
                }
            };
        }
        Output::Presenter => (graphics.presenter, "draw images itself"),
        Output::Kitty => (graphics.kitty, "have the kitty graphics protocol"),
        Output::Sixel => (graphics.sixel, "have sixels"),
        Output::Iterm2 => (graphics.iterm2, "have iTerm2's inline images"),
    };
    if has {
        return Some((output, "asked for".to_owned()));
    }
    let why = format!("the target does not {what}");
    rejected.push(Rejected::new(output.name(), why));
    None
}

/// The first of `asked` that `target` shows, and the encoding of its cells.
fn outputs(
    asked: &[Output],
    target: &TargetCapabilities,
    choices: &mut Vec<Choice>,
) -> (Output, CellEncoding) {
    let mut rejected = Vec::new();
    let auto = [Output::Auto];
    let mut list = if asked.is_empty() { &auto[..] } else { asked }.iter();
    let chosen = list.find_map(|&output| shown(output, target, &mut rejected));
    let (output, why) = chosen.unwrap_or_else(|| {
        let why = "every target shows them, and nothing that was asked for".to_owned();
        (Output::Cells(CellEncoding::HalfBlocks), why)
    });
    choices.push(Choice {
        about: "output",
        chosen: output.name().to_owned(),
        why,
        rejected,
    });
    if let Output::Cells(encoding) = output {
        return (output, encoding);
    }
    let mut rejected = Vec::new();
    let under = list.filter(|output| !output.is_image()).find_map(|&next| {
        let next = if next == Output::Auto {
            Output::AutoCells
        } else {
            next
        };
        match shown(next, target, &mut rejected) {
            Some((Output::Cells(encoding), _)) => Some(encoding),
            _ => None,
        }
    });
    let encoding = under.unwrap_or_default();
    choices.push(Choice {
        about: "cells under the image",
        chosen: encoding.name().to_owned(),
        why: if under.is_some() {
            "the next cells asked for".to_owned()
        } else {
            "every other viewer shows them".to_owned()
        },
        rejected,
    });
    (output, encoding)
}

fn palette(
    asked: Option<Palette>,
    target: &TargetCapabilities,
    choices: &mut Vec<Choice>,
) -> Palette {
    let (most, name) = match target.colors {
        TerminalColorDepth::TrueColor => (Palette::TrueColor, "every colour"),
        TerminalColorDepth::Ansi256 => (Palette::Xterm256 { dither: false }, "256 colours"),
        TerminalColorDepth::Ansi16 => (Palette::Ansi16, "16 colours"),
        TerminalColorDepth::Monochrome => (Palette::Ansi16, "no colours: they will not show"),
    };
    let palette = asked.unwrap_or(most);
    let rank = |palette: Palette| match palette {
        Palette::TrueColor => 2,
        Palette::Xterm256 { .. } => 1,
        Palette::Ansi16 => 0,
    };
    let why = match asked {
        Some(_) if rank(palette) > rank(most) => {
            format!("asked for, though the target has {name}")
        }
        Some(_) => "asked for".to_owned(),
        None => format!("the target has {name}"),
    };
    choices.push(Choice {
        about: "palette",
        chosen: format!("{palette:?}"),
        why,
        rejected: Vec::new(),
    });
    palette
}

/// One drawing of a scene for a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ViewPlan {
    /// Pixels per cell.
    density: [u16; 2],
    /// An image, or the cells.
    image: bool,
}

/// Takes cells from images.
#[derive(Debug, Default)]
struct Picker {
    encoder: CellEncoder,
    /// What the cells of each stream showed, where colours are held.
    holds: BTreeMap<u32, ColorHold>,
}

impl Picker {
    /// The pixels in the middle of the parts of the cells of `drawn`, and the cells they make.
    fn pick(
        &mut self,
        drawn: &Rendered,
        submitted: &Submitted,
        options: &CellOptions,
    ) -> Option<(FrameBuffer, CellFrame)> {
        let (spec, cells) = (&submitted.spec, submitted.scene.cells());
        let density = options.encoding.density();
        let pixels = drawn
            .frame()?
            .picked(drawn.image()?, spec.samples, cells, density)?;
        let mut made = CellFrame::default();
        let view = pixels.drawn(cells);
        // What a preview shows is forgotten again.
        let mut glimpse;
        let hold = if options.hold == 0 {
            None
        } else {
            let known = self.holds.entry(spec.stream).or_default();
            if known.threshold() != options.hold {
                *known = ColorHold::new(options.hold);
            }
            Some(if spec.preview {
                glimpse = known.clone();
                &mut glimpse
            } else {
                known
            })
        };
        self.encoder.encode(&view, options, hold, &mut made).ok()?;
        Some((pixels, made))
    }
}

/// A drawing on its way.
#[derive(Debug)]
struct Submitted {
    /// Its ticket, and whether it is the CPU's that stands in.
    ticket: (Ticket, bool),
    scene: Arc<SceneList>,
    spec: RenderSpec,
}

/// Draws one view of 3D scenes, as [`Self::builder`] was told.
///
/// ```
/// use bmux_color::Rgb;
/// use bmux_tui::geometry::Size;
/// use bmux_tui_components::raster3d::{
///     Environment, Instance, Mesh, MeshRef, Raster3d, Recorder, TargetCapabilities, View,
/// };
/// use bmux_tui_components::world::{Camera, Vec3};
///
/// let cube = Mesh::cuboid(Vec3::new(-1.0, -1.0, -1.0), Vec3::new(1.0, 1.0, 1.0), Rgb::WHITE);
/// let cube = MeshRef::new(cube);
/// let camera = Camera::new(Vec3::new(4.0, 3.0, 6.0), Vec3::ZERO);
/// let cells = Size::new(40, 12);
///
/// let mut recorder = Recorder::new();
/// let mut raster = Raster3d::builder().build(&TargetCapabilities::detect())?;
/// let shown = raster.draw(|density| {
///     // How finely, the raster says.
///     match View::with_density(&camera, cells, 2.0, density) {
///         Some(view) => recorder.begin(&view, &Environment::DEFAULT),
///         None => recorder.begin_blank(cells, density, &Environment::DEFAULT),
///     }
///     recorder.draw(&cube, &Instance::IDENTITY);
///     recorder.finish()
/// })?;
/// assert_eq!(shown.cells().expect("always drawn").size(), cells);
/// // Then, in a paint: shown.paint(cx, area, &ImageKey::new("cube"));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug)]
pub struct Raster3d {
    backend: Box<dyn RenderBackend>,
    /// Draws what the backend cannot; made when first needed.
    cpu: Option<CpuBackend>,
    request: BackendRequest,
    output: Output,
    options: CellOptions,
    views: Vec<ViewPlan>,
    samples: [u16; 2],
    stream: u32,
    sixel_colors: Option<u16>,
    keep_pixels: bool,
    /// Takes the cells from the image, if they are not drawn.
    picker: Option<Picker>,
    latency: usize,
    waiting: VecDeque<Vec<Submitted>>,
    /// The frame shown last, while the next ones are on their way.
    last: Option<Vec<Drawn>>,
    choices: Vec<Choice>,
    fell_back: Option<(String, u64)>,
}

impl Raster3d {
    /// Start saying how to draw.
    #[must_use]
    pub fn builder() -> Raster3dBuilder {
        Raster3dBuilder::default()
    }

    /// What was decided and why, and what draws now.
    #[must_use]
    pub fn report(&self) -> Report {
        Report {
            choices: self.choices.clone(),
            backend: self.backend.info(),
            fell_back: self.fell_back.clone(),
        }
    }

    /// What is shown: never [`Output::Auto`], [`Output::Pixels`] or
    /// [`Output::AutoCells`].
    ///
    /// For a terminal's image protocol, whoever writes the images must use that one
    /// (`HostImageCapabilities::only` in `bmux_image`).
    #[must_use]
    pub const fn output(&self) -> Output {
        self.output
    }

    /// How the cells are made.
    #[must_use]
    pub const fn cell_options(&self) -> &CellOptions {
        &self.options
    }

    /// Change the palette, quantization, dither or hold from the next frame on, as for a picture
    /// that moves or stands still. The encoding stays the one decided on.
    pub const fn set_colors(&mut self, paint: PaintOptions, dither: Dither, hold: u8) {
        self.options.paint = paint;
        self.options.dither = dither;
        self.options.hold = hold;
    }

    /// Pixels per cell (columns, rows) of each drawing a frame takes, the cells' first.
    pub fn densities(&self) -> impl Iterator<Item = [u16; 2]> + '_ {
        self.views.iter().map(|view| view.density)
    }

    /// Draw a frame: `record` is asked for the scene at a number of pixels per cell (columns,
    /// rows), once for the cells and again for an image if there is one.
    ///
    /// With a [frame latency](Raster3dBuilder::frame_latency) the frame returned is an earlier
    /// one.
    ///
    /// # Errors
    ///
    /// * If the backend fails and nothing may stand in for it, or what stands in fails too
    pub fn draw(
        &mut self,
        mut record: impl FnMut([u16; 2]) -> Arc<SceneList>,
    ) -> Result<Drawn, RenderError> {
        let mut drawn = self.draw_views(1, |_, density| record(density))?;
        drawn.pop().ok_or(RenderError::UnknownTicket)
    }

    /// [`Self::draw`] for `views` views of one moment, each with a history of its own by its
    /// number: `record` is told which one it is asked for. They are all submitted before the
    /// first is waited for, so the CPU's threads share their work.
    ///
    /// # Errors
    ///
    /// * As for [`Self::draw`]
    pub fn draw_views(
        &mut self,
        views: usize,
        mut record: impl FnMut(usize, [u16; 2]) -> Arc<SceneList>,
    ) -> Result<Vec<Drawn>, RenderError> {
        // No more on their way than any backend keeps.
        let together = (MOST_ON_THEIR_WAY / self.views.len()).max(1);
        if views > together {
            self.waiting.clear();
            self.last = None;
            let mut all = Vec::with_capacity(views);
            for from in (0..views).step_by(together) {
                let numbers = from..(from + together).min(views);
                let frame = self.submit_views(numbers, false, &mut record)?;
                all.extend(self.collect_frame(frame)?);
            }
            return Ok(all);
        }
        let late = if self.latency > 0 && self.backend.info().gpu {
            self.latency.min(together / views.max(1) - 1)
        } else {
            0
        };
        if self.last.as_ref().is_some_and(|last| last.len() != views) {
            self.waiting.clear();
            self.last = None;
        }
        // Its buffers can be drawn into again, unless it may be needed.
        let last = self.last.take();
        let mut last = if late == 0 { None } else { last };
        let frame = self.submit_views(0..views, false, &mut record)?;
        self.waiting.push_back(frame);
        while self.waiting.len() > late || (last.is_none() && !self.waiting.is_empty()) {
            last = self.collect_oldest()?;
        }
        let shown = last.ok_or(RenderError::UnknownTicket)?;
        if late > 0 {
            self.last = Some(shown.clone());
        }
        Ok(shown)
    }

    /// The newest frame drawn, once all that are on their way are done; `None` if there were
    /// none. For the last frame of an animation that stops, with a frame latency.
    ///
    /// # Errors
    ///
    /// * As for [`Self::draw`]
    pub fn settle(&mut self) -> Result<Option<Drawn>, RenderError> {
        let mut newest = None;
        while !self.waiting.is_empty() {
            newest = self.collect_oldest()?;
        }
        Ok(newest.and_then(|mut views| views.pop()))
    }

    /// Submit the views numbered `numbers`, each at every density.
    fn submit_views(
        &mut self,
        numbers: Range<usize>,
        preview: bool,
        record: &mut impl FnMut(usize, [u16; 2]) -> Arc<SceneList>,
    ) -> Result<Vec<Submitted>, RenderError> {
        let mut frame = Vec::with_capacity(numbers.len() * self.views.len());
        for number in numbers {
            for index in 0..self.views.len() {
                let mut spec = self.spec(number, index);
                spec.preview = preview;
                let scene = record(number, self.views[index].density);
                frame.push(self.submit(scene, spec)?);
            }
        }
        Ok(frame)
    }

    /// Draw a frame that leaves no trace: the frames after it are the same as without it. It is
    /// drawn at once, whatever the [frame latency](Raster3dBuilder::frame_latency).
    ///
    /// # Errors
    ///
    /// * As for [`Self::draw`]
    pub fn preview(
        &mut self,
        mut record: impl FnMut([u16; 2]) -> Arc<SceneList>,
    ) -> Result<Drawn, RenderError> {
        let mut drawn = self.preview_views(1, |_, density| record(density))?;
        drawn.pop().ok_or(RenderError::UnknownTicket)
    }

    /// [`Self::preview`] for `views` views, as [`Self::draw_views`].
    ///
    /// # Errors
    ///
    /// * As for [`Self::draw`]
    pub fn preview_views(
        &mut self,
        views: usize,
        mut record: impl FnMut(usize, [u16; 2]) -> Arc<SceneList>,
    ) -> Result<Vec<Drawn>, RenderError> {
        let mut all = Vec::with_capacity(views);
        // One at a time: frames may be on their way as well.
        for number in 0..views {
            let frame = self.submit_views(number..number + 1, true, &mut record)?;
            all.extend(self.collect_frame(frame)?);
        }
        Ok(all)
    }

    /// What is asked of the backend for view `number`'s drawing `index`.
    fn spec(&self, number: usize, index: usize) -> RenderSpec {
        let number = u32::try_from(number).unwrap_or(u32::MAX / 2);
        let stream = number.wrapping_mul(2).wrapping_add(self.stream);
        let mut spec = RenderSpec::new()
            .stream(stream.wrapping_add(u32::from(index > 0)))
            .samples(self.samples);
        if self.views[index].image {
            let spec = spec.image(ImagePixelFormat::Rgba8);
            return if self.picker.is_some() {
                spec.frame()
            } else {
                spec
            };
        }
        if self.keep_pixels {
            // The frame has the depths, but the colours before lights' and effects' last word.
            spec = spec.frame().image(ImagePixelFormat::Rgba8);
        }
        spec.cells(self.options)
    }

    fn submit(
        &mut self,
        scene: Arc<SceneList>,
        spec: RenderSpec,
    ) -> Result<Submitted, RenderError> {
        let ticket = match self.backend.submit(&scene, &spec) {
            Ok(ticket) => (ticket, false),
            Err(error) => (self.stand_in(&error)?.submit(&scene, &spec)?, true),
        };
        Ok(Submitted {
            ticket,
            scene,
            spec,
        })
    }

    /// The CPU's backend, to draw what the other could not for `error`.
    fn stand_in(&mut self, error: &RenderError) -> Result<&mut CpuBackend, RenderError> {
        if self.request.fallback == Fallback::Fail {
            return Err(error.clone());
        }
        let frames = self.fell_back.as_ref().map_or(0, |(_, frames)| *frames);
        self.fell_back = Some((error.to_string(), frames + 1));
        let request = &self.request;
        Ok(self
            .cpu
            .get_or_insert_with(|| cpu_backend(&request.backend, &request.settings)))
    }

    fn collect_oldest(&mut self) -> Result<Option<Vec<Drawn>>, RenderError> {
        let Some(frame) = self.waiting.pop_front() else {
            return Ok(None);
        };
        self.collect_frame(frame).map(Some)
    }

    /// The views of `frame`, each of which was submitted once for every density.
    fn collect_frame(&mut self, frame: Vec<Submitted>) -> Result<Vec<Drawn>, RenderError> {
        let mut views = Vec::with_capacity(frame.len() / self.views.len());
        for submitted in frame {
            let rendered = self.collect(&submitted)?;
            if let Some(picker) = &mut self.picker {
                let picked = picker.pick(&rendered, &submitted, &self.options);
                let (pixels, cells) =
                    picked.ok_or_else(|| RenderError::Unsupported("no cells in it".to_owned()))?;
                views.push(Drawn {
                    cells: Rendered::new(rendered.stats()).with_cells(Arc::new(cells)),
                    pixels: self.keep_pixels.then(|| Arc::new(pixels)),
                    image: Some(rendered),
                    sixel_colors: self.sixel_colors,
                });
                continue;
            }
            // The cells come first.
            if submitted.spec.cells.is_some() {
                let pixels = rendered.frame().zip(rendered.image());
                let pixels = pixels
                    .and_then(|(frame, image)| frame.showing(image, submitted.spec.samples))
                    .map(Arc::new);
                views.push(Drawn {
                    cells: rendered,
                    pixels,
                    image: None,
                    sixel_colors: self.sixel_colors,
                });
            } else if let Some(view) = views.last_mut() {
                view.image = Some(rendered);
            }
        }
        Ok(views)
    }

    fn collect(&mut self, submitted: &Submitted) -> Result<Rendered, RenderError> {
        let Submitted {
            ticket: (ticket, stands_in),
            scene,
            spec,
        } = submitted;
        let answer = match &mut self.cpu {
            Some(cpu) if *stands_in => return whole(cpu.collect(*ticket, Wait::Block)),
            _ => whole(self.backend.collect(*ticket, Wait::Block)),
        };
        answer.or_else(|error| self.stand_in(&error)?.render(scene, spec))
    }
}

/// A frame waited for.
fn whole(collected: Result<Option<Rendered>, RenderError>) -> Result<Rendered, RenderError> {
    collected?.ok_or(RenderError::UnknownTicket)
}

/// A frame of a [`Raster3d`]: its cells, and its image where the output is one.
#[derive(Debug, Clone, Default)]
pub struct Drawn {
    cells: Rendered,
    pixels: Option<Arc<FrameBuffer>>,
    image: Option<Rendered>,
    sixel_colors: Option<u16>,
}

impl Drawn {
    /// The cells: what is shown, or what is under the image.
    #[must_use]
    pub const fn cells(&self) -> Option<&Arc<CellFrame>> {
        self.cells.cells()
    }

    /// The pixels the cells were made of, if they were asked for
    /// ([`Raster3dBuilder::keep_pixels`]): their colours with everything the scene says of them,
    /// before a palette, and the depth and the tag in the middle of each.
    #[must_use]
    pub const fn pixels(&self) -> Option<&Arc<FrameBuffer>> {
        self.pixels.as_ref()
    }

    /// The image, if the output is one.
    #[must_use]
    pub const fn image(&self) -> Option<&ImagePayload> {
        match &self.image {
            Some(image) => image.image(),
            None => None,
        }
    }

    /// `key` with the colours the image may take ([`Raster3dBuilder::sixel_colors`]), for
    /// whoever places it other than with [`Self::paint`].
    #[must_use]
    pub const fn key(&self, key: ImageKey) -> ImageKey {
        if self.sixel_colors.is_some() {
            key.with_colors(self.sixel_colors)
        } else {
            key
        }
    }

    /// What was drawn for the cells.
    #[must_use]
    pub const fn stats(&self) -> RasterStats {
        self.cells.stats()
    }

    /// Paint the cells with their top left at the top left of `area` (local to `cx`), and show
    /// the image over all of `area` as `key`. What is painted over it later must hide it
    /// ([`PaintCx::occlude_images`]).
    pub fn paint(&self, cx: &mut PaintCx<'_, '_>, area: Rect, key: &ImageKey) {
        if let Some(cells) = self.cells() {
            cells.paint(cx, i32::from(area.x), i64::from(area.y));
        }
        self.paint_image(cx, area, key);
    }

    /// Show the image, if there is one, over all of `area` as `key`, and paint nothing.
    pub fn paint_image(&self, cx: &mut PaintCx<'_, '_>, area: Rect, key: &ImageKey) {
        if let Some(image) = self.image() {
            cx.push_image(FrameBuffer::image(
                self.key(key.clone()),
                image.clone(),
                area,
            ));
        }
    }
}
