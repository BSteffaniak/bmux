//! Instances and the adapters they offer.

use bmux_render_policy::{AdapterInfo, AdapterKind, GraphicsApi};
use std::sync::{Mutex, PoisonError};
use wgpu::{Backend, Backends, DeviceType};

/// The APIs tried first. OpenGL is only a fallback, and slow to start.
const PRIMARY: Backends = Backends::VULKAN
    .union(Backends::METAL)
    .union(Backends::DX12);

/// The enabled APIs in the two groups they are tried in: primary, then OpenGL.
/// `WGPU_BACKEND` limits them.
pub fn backend_groups() -> [Backends; 2] {
    let allowed = Backends::from_env().unwrap_or(PRIMARY | Backends::GL);
    [allowed & PRIMARY, allowed & Backends::GL]
}

/// wgpu's defaults with its environment overrides, except that Android never labels GPU
/// objects: the Android emulator's Vulkan driver crashes in `vkSetDebugUtilsObjectNameEXT`,
/// which wgpu calls for every label in debug builds. `WGPU_DEBUG=1` still turns labels on.
///
/// One thread at a time: the Vulkan loader crashes when two scan for drivers at once.
pub fn instance(
    backends: Backends,
    display: Option<Box<dyn wgpu::wgt::WgpuHasDisplayHandle>>,
) -> wgpu::Instance {
    static LOADING: Mutex<()> = Mutex::new(());
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = backends;
    if cfg!(target_os = "android") {
        descriptor.flags.remove(wgpu::InstanceFlags::DEBUG);
    }
    descriptor.flags = descriptor.flags.with_env();
    descriptor.backend_options = descriptor.backend_options.with_env();
    descriptor.display = display;
    let _loading = LOADING.lock().unwrap_or_else(PoisonError::into_inner);
    wgpu::Instance::new(descriptor)
}

/// What the policy needs to know of an adapter found at `index`.
pub fn describe(index: usize, info: wgpu::AdapterInfo) -> AdapterInfo {
    AdapterInfo {
        index,
        name: info.name,
        kind: match info.device_type {
            DeviceType::DiscreteGpu => AdapterKind::Discrete,
            DeviceType::IntegratedGpu => AdapterKind::Integrated,
            DeviceType::VirtualGpu => AdapterKind::Virtual,
            DeviceType::Cpu => AdapterKind::Software,
            DeviceType::Other => AdapterKind::Unknown,
        },
        api: match info.backend {
            Backend::Vulkan => GraphicsApi::Vulkan,
            Backend::Metal => GraphicsApi::Metal,
            Backend::Dx12 => GraphicsApi::Dx12,
            Backend::Gl => GraphicsApi::Gl,
            Backend::Noop | Backend::BrowserWebGpu => GraphicsApi::Other,
        },
        driver: info.driver,
        driver_info: info.driver_info,
        pci: info.device_pci_bus_id,
        vendor: info.vendor,
        device: info.device,
    }
}

/// Every adapter of `instance`, numbered from `first`.
pub fn adapters_of(
    instance: &wgpu::Instance,
    backends: Backends,
    first: usize,
) -> Vec<(AdapterInfo, wgpu::Adapter)> {
    // Native backends enumerate synchronously, so this never really waits.
    switchy_async::owned::block_on(instance.enumerate_adapters(backends))
        .into_iter()
        .enumerate()
        .map(|(offset, adapter)| (describe(first + offset, adapter.get_info()), adapter))
        .collect()
}

/// Every adapter this machine offers, numbered as adapter settings number them. Loads the
/// GPU drivers.
#[must_use]
pub fn enumerate() -> Vec<AdapterInfo> {
    let mut found: Vec<AdapterInfo> = Vec::new();
    for backends in backend_groups() {
        if backends.is_empty() {
            continue;
        }
        let instance = instance(backends, None);
        let first = found.len();
        found.extend(
            adapters_of(&instance, backends, first)
                .into_iter()
                .map(|(info, _)| info),
        );
    }
    found
}
