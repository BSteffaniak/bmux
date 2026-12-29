//! The device a renderer draws with, and what the device rejects.
use crate::{SurfaceTarget, renderer::RenderError};
use bmux_gpu::{
    ContextOptions, CreateError, Created, GpuContext, SharedGpu, Unavailable, WindowSurface,
    WindowTarget,
};
use bmux_render_policy::{
    AdapterRequest, Consumer, GpuClass, Settings, environment_layers, gpu_request,
};

/// After this many failures of the GPU in a row a window draws on a software adapter: it has
/// no CPU renderer, and must show something.
const SOFTWARE_AFTER: u32 = 3;

const OPTIONS: ContextOptions = ContextOptions {
    label: Some("bterm renderer"),
    required_features: wgpu::Features::empty(),
};

/// The adapter the environment asks for (`WGPU_ADAPTER_NAME`, `BMUX_RENDER_ADAPTER`, ...).
pub(crate) fn environment_request() -> AdapterRequest {
    let settings = environment_layers(Settings::default(), Consumer::Bterm, &|name| {
        std::env::var(name).ok()
    });
    gpu_request(Consumer::Bterm, &settings).unwrap_or_default()
}

/// The process's device, able to draw to `target`, and the surface there.
pub(crate) fn for_window(
    target: &SurfaceTarget,
    request: &AdapterRequest,
) -> Result<(GpuContext, WindowSurface), RenderError> {
    let window = WindowTarget {
        surface: &|instance| instance.create_surface(std::sync::Arc::clone(target)),
        display: Some(&|| Box::new(Display(std::sync::Arc::clone(target)))),
    };
    let created = acquire(SharedGpu::process(), request, Some(&window))?;
    let surface = created
        .surface
        .ok_or_else(|| RenderError::Device("the window has no surface".into()))?;
    Ok((created.context, surface))
}

/// A device of the caller's own, without a window.
pub(crate) fn own(request: &AdapterRequest) -> Result<GpuContext, RenderError> {
    GpuContext::create(request, &OPTIONS, None)
        .map(|created| created.context)
        .map_err(|error| match error {
            CreateError::NoAdapter(_) => RenderError::Unavailable(error.to_string(), None),
            CreateError::Device(_) | CreateError::Surface(_) => {
                RenderError::Device(error.to_string())
            }
        })
}

/// The device of `shared`, or a software one of its own once that has failed
/// [`SOFTWARE_AFTER`] times in a row.
fn acquire(
    shared: &SharedGpu,
    request: &AdapterRequest,
    window: Option<&WindowTarget<'_>>,
) -> Result<Created, RenderError> {
    let unavailable = match shared.acquire_for_window("bterm", request, &OPTIONS, window) {
        Ok(created) => return Ok(created),
        Err(unavailable) => unavailable,
    };
    if shared.failures() >= SOFTWARE_AFTER {
        let software = AdapterRequest {
            class: GpuClass::Software,
            adapter: None,
            ..request.clone()
        };
        if let Ok(created) = GpuContext::create(&software, &OPTIONS, window) {
            return Ok(created);
        }
    }
    let wait = match &unavailable {
        Unavailable::RetryIn(_, wait) => Some(*wait),
        Unavailable::GivenUp(_) | Unavailable::CheckFailed(_) => None,
    };
    Err(RenderError::Unavailable(unavailable.to_string(), wait))
}

/// `context` as `key=value` fields.
pub(crate) fn summary(context: &GpuContext) -> String {
    let info = context.info();
    let quoted = |text: &str| format!("\"{}\"", text.replace('"', "'"));
    format!(
        "gpu={} gpu_kind={} gpu_api={} gpu_driver={} cpu_simd={}",
        quoted(&info.name),
        info.kind.name(),
        info.api.name(),
        quoted(&info.driver_line()),
        bmux_cpu_dispatch::tier_name(),
    )
}

/// A window's display connection, for OpenGL on Wayland.
struct Display(SurfaceTarget);

impl std::fmt::Debug for Display {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Display").finish_non_exhaustive()
    }
}

impl wgpu::rwh::HasDisplayHandle for Display {
    fn display_handle(&self) -> Result<wgpu::rwh::DisplayHandle<'_>, wgpu::rwh::HandleError> {
        self.0.display_handle()
    }
}

/// Collects what a device rejects of the work this thread gives it. Renderers may share the
/// device, so its own error handler cannot tell whose an error is.
pub(crate) struct ErrorScopes {
    // Dropped in this order, the reverse of how they began.
    validation: wgpu::ErrorScopeGuard,
    memory: wgpu::ErrorScopeGuard,
}

impl ErrorScopes {
    pub(crate) fn begin(device: &wgpu::Device) -> Self {
        let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        Self { validation, memory }
    }

    /// The first error since [`Self::begin`]. wgpu finds them on the CPU as work is given to
    /// it, so this never waits for the GPU.
    pub(crate) fn finish(self) -> Option<String> {
        let validation = switchy_async::owned::block_on(self.validation.pop());
        let memory = switchy_async::owned::block_on(self.memory.pop());
        validation.or(memory).map(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::{RendererOptions, native_render_tests::no_adapter};
    use bmux_gpu::RetryPolicy;
    use bmux_render_policy::{AdapterKind, AdapterSelector};
    use std::time::Duration;

    /// A device of the test's own, unless skipping for want of one is allowed.
    fn context() -> Option<GpuContext> {
        own(&environment_request()).map_or_else(|error| no_adapter(&error), Some)
    }

    fn lose(context: &GpuContext) {
        context.device().destroy();
        let _ = context.device().poll(wgpu::PollType::wait_indefinitely());
        assert!(context.is_lost());
    }

    /// The variable telling [`the_environment_names_the_adapter`] it is the child it started.
    const CHILD: &str = "BTERM_TEST_GPU_ENVIRONMENT_CHILD";

    /// Renderers without settings of their own (tests, examples, the mobile app) draw on the
    /// adapter the environment names. It is the process's, so the test runs itself again.
    #[test]
    fn the_environment_names_the_adapter() {
        if std::env::var_os(CHILD).is_some() {
            println!("adapter={:?}", RendererOptions::default().gpu.adapter);
            return;
        }
        let child = |name: &str| {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "device::tests::the_environment_names_the_adapter",
                ])
                .args(["--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env_remove("BMUX_GPU")
                .env_remove("BMUX_RENDER_ADAPTER")
                .env_remove("BMUX_RENDER_BTERM_ADAPTER")
                .env("WGPU_ADAPTER_NAME", name)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let expected = format!("adapter={:?}", AdapterSelector::parse("lavapipe"));
        assert!(
            child("lavapipe").contains(&expected),
            "{}",
            child("lavapipe")
        );
        assert!(child("").contains("adapter=None"));
    }

    /// Excluded adapters are not used, even when nothing else is left.
    #[test]
    fn excluding_every_adapter_leaves_no_renderer() {
        let request = AdapterRequest {
            exclude: ["vulkan", "metal", "dx12", "gl"]
                .into_iter()
                .filter_map(AdapterSelector::parse)
                .collect(),
            ..environment_request()
        };
        let shared = SharedGpu::new(RetryPolicy::default());
        for error in [
            own(&request).unwrap_err(),
            acquire(&shared, &request, None).map(|_| ()).unwrap_err(),
        ] {
            assert!(
                matches!(error, RenderError::Unavailable(_, None)),
                "{error}"
            );
        }
    }

    /// A lost device is replaced after a wait, and the third in a row by a software one at
    /// once: the window has no other way to draw.
    #[test]
    fn lost_devices_are_replaced_and_the_third_by_a_software_one() {
        if context().is_none() {
            return;
        }
        let shared = SharedGpu::new(RetryPolicy {
            first: Duration::from_millis(500),
            longest: Duration::from_secs(600),
            ..RetryPolicy::default()
        });
        let request = environment_request();
        let mut held = acquire(&shared, &request, None).unwrap().context;
        for _ in 1..SOFTWARE_AFTER {
            lose(&held);
            let Err(RenderError::Unavailable(_, Some(wait))) = acquire(&shared, &request, None)
            else {
                panic!("a lost device must be waited for");
            };
            std::thread::sleep(wait);
            let next = acquire(&shared, &request, None).unwrap().context;
            assert_ne!(next.id(), held.id());
            held = next;
        }
        lose(&held);
        // Where software adapters are excluded or missing there is nothing to fall back to.
        let software = AdapterRequest {
            class: GpuClass::Software,
            ..request.clone()
        };
        if own(&software).is_ok() {
            let fallback = acquire(&shared, &request, None).unwrap().context;
            assert_eq!(fallback.kind(), AdapterKind::Software);
        }
    }

    #[test]
    fn rejected_work_is_reported_to_the_scopes_around_it() {
        let Some(context) = context() else { return };
        let texture = |side| {
            context.device().create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: side,
                    height: side,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
        };
        let good = ErrorScopes::begin(context.device());
        let _ = texture(4);
        assert_eq!(good.finish(), None);
        let bad = ErrorScopes::begin(context.device());
        let _ = texture(0);
        assert!(bad.finish().is_some());
        assert_eq!(context.take_error(), None);
    }

    #[test]
    fn the_summary_is_fields_on_one_line() {
        let Some(context) = context() else { return };
        let summary = summary(&context);
        assert!(summary.starts_with("gpu=\""), "{summary}");
        assert!(summary.contains(&format!("gpu_kind={}", context.kind().name())));
        assert_eq!(summary.matches('"').count(), 4, "{summary}");
        assert!(!summary.contains('\n'));
    }
}
