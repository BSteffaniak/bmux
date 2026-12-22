//! What a view is shown on, and who draws it: a target's capabilities, and the choice between
//! the CPU and a GPU.

use std::fmt;
use std::num::NonZeroUsize;

use bmux_color::Rgb;
use bmux_cpu_dispatch::Limit;
use bmux_render_policy::{AdapterSelector, Settings};
use bmux_tui::capabilities::{
    TerminalCapabilities, TerminalColorDepth, TerminalGlyphs, TerminalGraphics,
};

use super::backend::{RenderBackend, RenderError};
use super::cpu::CpuBackend;

/// What the terminal, window or browser a view is shown on can show.
///
/// It says nothing about anyone else who may see the same frame (a remote viewer, a recording):
/// they always get cells ([`Raster3d`](super::Raster3d) draws them beside an image).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetCapabilities {
    /// Its colours.
    pub colors: TerminalColorDepth,
    /// Its glyphs beyond half blocks.
    pub glyphs: TerminalGlyphs,
    /// The pictures it shows.
    pub graphics: TerminalGraphics,
    /// Its 16 ANSI colours, where they are known.
    pub ansi: Option<[Rgb; 16]>,
}

impl TargetCapabilities {
    /// A terminal of which nothing is known but that it has every colour: half blocks.
    pub const TRUE_COLOR: Self = Self {
        colors: TerminalColorDepth::TrueColor,
        glyphs: TerminalGlyphs {
            quadrants: bmux_tui::capabilities::GlyphSupport::Unknown,
            sextants: bmux_tui::capabilities::GlyphSupport::Unknown,
            octants: bmux_tui::capabilities::GlyphSupport::Unknown,
            braille: bmux_tui::capabilities::GlyphSupport::Unknown,
        },
        graphics: TerminalGraphics {
            presenter: false,
            kitty: false,
            sixel: false,
            iterm2: false,
            cell: None,
        },
        ansi: None,
    };

    /// The colours and glyphs of the terminal this process runs in, by its environment. Its
    /// graphics are for whoever writes images to it to add ([`Self::graphics`]).
    #[must_use]
    pub fn detect() -> Self {
        Self {
            colors: TerminalCapabilities::detect().color_depth,
            glyphs: TerminalGlyphs::detect(),
            ..Self::TRUE_COLOR
        }
    }

    /// Return these with `colors`.
    #[must_use]
    pub const fn colors(mut self, colors: TerminalColorDepth) -> Self {
        self.colors = colors;
        self
    }

    /// Return these with `glyphs`.
    #[must_use]
    pub const fn glyphs(mut self, glyphs: TerminalGlyphs) -> Self {
        self.glyphs = glyphs;
        self
    }

    /// Return these with `graphics`.
    #[must_use]
    pub const fn graphics(mut self, graphics: TerminalGraphics) -> Self {
        self.graphics = graphics;
        self
    }

    /// Return these with the terminal's 16 colours.
    #[must_use]
    pub const fn ansi(mut self, colors: Option<[Rgb; 16]>) -> Self {
        self.ansi = colors;
        self
    }
}

impl Default for TargetCapabilities {
    fn default() -> Self {
        Self::TRUE_COLOR
    }
}

/// Who draws.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Backend {
    /// As the settings say; without any, what is there and fastest.
    #[default]
    Auto,
    /// A GPU: the one named, or whichever there is.
    Gpu(Option<AdapterSelector>),
    /// The CPU.
    Cpu {
        /// The most threads; unset, as the settings say, or up to eight.
        threads: Option<NonZeroUsize>,
        /// The most of its vector instructions; unset, as the settings say, or all.
        simd: Option<Limit>,
    },
}

impl Backend {
    /// The CPU, with as many threads and vector instructions as it has.
    pub const CPU: Self = Self::Cpu {
        threads: None,
        simd: None,
    };
}

/// What happens when the backend asked for cannot draw: there is none, it cannot do what is
/// asked, or its device is lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Fallback {
    /// The CPU draws.
    #[default]
    Cpu,
    /// The caller gets the error.
    Fail,
}

/// What a [`BackendProvider`] is asked for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BackendRequest {
    /// The program's choice. It wins over `settings`; [`Backend::Auto`] leaves it to them.
    pub backend: Backend,
    /// The user's settings for 3D scenes (`[rendering.raster3d]` and the environment).
    pub settings: Settings,
    /// Whether the CPU may stand in.
    pub fallback: Fallback,
}

/// A backend, and why it is that one.
#[derive(Debug)]
pub struct Provided {
    /// The backend.
    pub backend: Box<dyn RenderBackend>,
    /// Why. A backend that goes on deciding says so in its [`RenderBackend::info`].
    pub why: String,
    /// What was not used, and why not.
    pub rejected: Vec<Rejected>,
}

/// Something not chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    /// What.
    pub option: String,
    /// Why not.
    pub why: String,
}

impl Rejected {
    /// `option`, not chosen because of `why`.
    #[must_use]
    pub fn new(option: impl Into<String>, why: impl Into<String>) -> Self {
        Self {
            option: option.into(),
            why: why.into(),
        }
    }
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not {}: {}", self.option, self.why)
    }
}

/// Makes backends. This crate links no GPU and has only [`CpuProvider`]; one that does
/// implements this, and a program that links it gives it to
/// [`Raster3dBuilder::provider`](super::Raster3dBuilder::provider).
pub trait BackendProvider {
    /// The backend for `request`.
    ///
    /// # Errors
    ///
    /// * If there is none, and `request` lets nothing stand in ([`Fallback::Fail`])
    fn provide(&self, request: &BackendRequest) -> Result<Provided, RenderError>;
}

/// Gives [`CpuBackend`]s.
#[derive(Debug, Clone, Copy, Default)]
pub struct CpuProvider;

const NO_GPU: &str = "this program links no GPU renderer for 3D scenes";

impl BackendProvider for CpuProvider {
    fn provide(&self, request: &BackendRequest) -> Result<Provided, RenderError> {
        use bmux_render_policy::Backend as Setting;

        let setting = &request.settings.backend;
        let mut rejected = Vec::new();
        let why = match (&request.backend, setting.value) {
            (Backend::Cpu { .. }, _) => "the program asked for it".to_owned(),
            (Backend::Gpu(_), _) | (Backend::Auto, Setting::Gpu)
                if request.fallback == Fallback::Fail =>
            {
                return Err(RenderError::Unsupported(NO_GPU.to_owned()));
            }
            (Backend::Auto, Setting::Cpu) => setting.source.as_ref().map_or_else(
                || "backend = \"cpu\"".to_owned(),
                |source| format!("backend = \"cpu\" ({source})"),
            ),
            (Backend::Gpu(_) | Backend::Auto, _) => {
                rejected.push(Rejected::new("GPU", NO_GPU));
                "always there".to_owned()
            }
        };
        Ok(Provided {
            backend: Box::new(cpu_backend(&request.backend, &request.settings)),
            why,
            rejected,
        })
    }
}

/// The CPU's backend with the threads and vector instructions `backend` names, or else
/// `settings`.
#[must_use]
pub fn cpu_backend(backend: &Backend, settings: &Settings) -> CpuBackend {
    let (threads, simd) = match backend {
        Backend::Cpu { threads, simd } => (*threads, *simd),
        Backend::Auto | Backend::Gpu(_) => (None, None),
    };
    let mut cpu = CpuBackend::new();
    if let Some(threads) = threads.or_else(|| NonZeroUsize::new(settings.cpu_threads.value)) {
        cpu = cpu.threads(threads);
    }
    if let Some(simd) = simd.or_else(|| settings.simd.is_set().then_some(settings.simd.value)) {
        cpu = cpu.simd(simd);
    }
    cpu
}
