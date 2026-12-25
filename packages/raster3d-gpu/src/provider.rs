//! What gives [`Raster3d`](bmux_tui_components::raster3d::Raster3d) its GPU.

use bmux_gpu::{RetryPolicy, SharedGpu};
use bmux_render_policy::{
    AdapterRequest, AdapterSelector, Backend as Setting, Consumer, Layer, Settings, gpu_request,
};
use bmux_tui_components::raster3d::{
    Backend, BackendProvider, BackendRequest, CpuProvider, Fallback, Provided, RenderError,
};

use crate::auto::AutoBackend;
use crate::backend::GpuBackend;

/// Gives backends that draw on a GPU where the program and the settings want one.
///
/// - The CPU, asked for by the program or, unless the program names something, by the settings:
///   a `CpuBackend`. No GPU is looked for.
/// - A GPU that the CPU may stand in for ([`Fallback::Cpu`]), or [`Backend::Auto`]: an
///   [`AutoBackend`], at once. The CPU draws until the GPU is ready, and whatever that cannot
///   draw; without [`Backend::Gpu`] or `backend = "gpu"`, also what it draws faster.
/// - A GPU and nothing else ([`Fallback::Fail`]): a [`GpuBackend`] once its driver has started
///   and its pictures are checked, or an error.
///
/// ```no_run
/// use bmux_raster3d_gpu::GpuProvider;
/// use bmux_tui_components::raster3d::{Raster3d, TargetCapabilities};
///
/// let raster = Raster3d::builder()
///     .provider(GpuProvider::default())
///     .build(&TargetCapabilities::detect())?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, Copy)]
pub struct GpuProvider {
    shared: &'static SharedGpu,
    retry: RetryPolicy,
}

impl Default for GpuProvider {
    /// On the process's GPU.
    fn default() -> Self {
        Self::on(SharedGpu::process(), RetryPolicy::default())
    }
}

impl GpuProvider {
    /// On `shared`'s GPU, tried again after failures as `retry` says.
    #[must_use]
    pub const fn on(shared: &'static SharedGpu, retry: RetryPolicy) -> Self {
        Self { shared, retry }
    }
}

/// `settings` as a program changes them that asks for a GPU.
fn asking(settings: Settings, adapter: Option<&AdapterSelector>) -> Settings {
    settings.layer(Layer {
        source: "the program".to_owned(),
        backend: Some(Setting::Gpu),
        adapter: adapter.cloned().map(Some),
        ..Layer::default()
    })
}

/// The adapters that may draw for `backend` under `settings`; `None` for only the CPU.
pub fn allowed(backend: &Backend, settings: &Settings) -> Option<AdapterRequest> {
    match backend {
        Backend::Cpu { .. } => None,
        Backend::Auto => gpu_request(Consumer::Raster3d, settings),
        Backend::Gpu(adapter) => {
            let settings = asking(settings.clone(), adapter.as_ref());
            gpu_request(Consumer::Raster3d, &settings)
        }
    }
}

impl BackendProvider for GpuProvider {
    fn provide(&self, request: &BackendRequest) -> Result<Provided, RenderError> {
        let mut settings = request.settings.clone();
        let setting = settings.backend.value;
        let wanted = match &request.backend {
            Backend::Cpu { .. } => return CpuProvider.provide(request),
            Backend::Auto if setting == Setting::Cpu => return CpuProvider.provide(request),
            Backend::Auto => setting == Setting::Gpu,
            Backend::Gpu(adapter) => {
                settings = asking(settings, adapter.as_ref());
                true
            }
        };
        let source = settings.backend.source.as_deref();
        let asked = match &request.backend {
            Backend::Gpu(_) => "the program asked for it".to_owned(),
            _ => format!(
                "backend = \"{}\" ({})",
                settings.backend.value.name(),
                source.unwrap_or("by default")
            ),
        };
        if wanted && request.fallback == Fallback::Fail {
            let gpu = GpuBackend::checked(self.shared, &settings)
                .map_err(|unavailable| RenderError::Unsupported(unavailable.to_string()))?;
            return Ok(Provided {
                backend: Box::new(gpu),
                why: asked,
                rejected: Vec::new(),
            });
        }
        let then = if wanted {
            "the CPU draws until the GPU is ready, and what it cannot"
        } else {
            "the CPU draws until a GPU is ready and measured faster"
        };
        Ok(Provided {
            backend: Box::new(AutoBackend::on(self.shared, &settings, self.retry)),
            why: format!("{asked}; {then}"),
            rejected: Vec::new(),
        })
    }
}
