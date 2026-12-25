//! What a view is shown on, and who draws it: a target's capabilities, and the choice between
//! the CPU and a GPU.

use std::fmt;
use std::num::NonZeroUsize;

use bmux_cpu_dispatch::Limit;
use bmux_render_policy::{AdapterSelector, Settings};
pub use bmux_tui::capabilities::DisplayCapabilities as TargetCapabilities;

use super::backend::{RenderBackend, RenderError};
use super::cpu::CpuBackend;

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
