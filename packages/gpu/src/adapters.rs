//! Instances and the adapters they offer.

use crate::exit::starting;
use bmux_render_policy::{AdapterInfo, AdapterKind, GraphicsApi};
use std::sync::{Mutex, PoisonError};
use wgpu::{Backend, Backends, DeviceType};

/// The APIs tried first. OpenGL is only a fallback, and slow to start.
const PRIMARY: Backends = Backends::VULKAN
    .union(Backends::METAL)
    .union(Backends::DX12);

/// The enabled APIs in the two groups they are tried in: primary, then OpenGL.
/// `WGPU_BACKEND` limits them; a value naming no backend is ignored.
pub fn backend_groups() -> [Backends; 2] {
    let allowed = Backends::from_env()
        .filter(|backends| !backends.is_empty())
        .unwrap_or(PRIMARY | Backends::GL);
    [allowed & PRIMARY, allowed & Backends::GL]
}

/// wgpu's defaults with its environment overrides, except that GPU objects are not labelled,
/// which wgpu does in debug builds with `vkSetDebugUtilsObjectNameEXT`. That call crashes in
/// Vulkan loaders before 1.4.345 while another thread makes or drops a device (the two take
/// different locks), and in the Android emulator's driver always. `WGPU_DEBUG=1` turns labels on.
fn flags() -> wgpu::InstanceFlags {
    (wgpu::InstanceFlags::default() - wgpu::InstanceFlags::DEBUG).with_env()
}

/// An instance with [`flags`].
///
/// One thread at a time: the Vulkan loader crashes when two scan for drivers at once.
pub fn instance(
    backends: Backends,
    display: Option<Box<dyn wgpu::wgt::WgpuHasDisplayHandle>>,
) -> wgpu::Instance {
    static LOADING: Mutex<()> = Mutex::new(());
    let mut descriptor = descriptor(backends);
    descriptor.display = display;
    let _loading = LOADING.lock().unwrap_or_else(PoisonError::into_inner);
    starting(|| wgpu::Instance::new(descriptor))
}

fn descriptor(backends: Backends) -> wgpu::InstanceDescriptor {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = backends;
    descriptor.flags = flags();
    descriptor.backend_options = descriptor.backend_options.with_env();
    descriptor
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
    starting(|| switchy_async::owned::block_on(instance.enumerate_adapters(backends)))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The variable telling [`wgpu_environment_is_honoured`] it is the child it started.
    const CHILD: &str = "BMUX_GPU_TEST_ENVIRONMENT_CHILD";

    /// wgpu's variables choose the backends and flags on every platform. They are read from
    /// the process's environment, so the test runs itself again under each. No driver loads.
    #[test]
    fn wgpu_environment_is_honoured() {
        if std::env::var_os(CHILD).is_some() {
            let [primary, fallback] = backend_groups();
            let flags = descriptor(primary).flags;
            let validation = flags.contains(wgpu::InstanceFlags::VALIDATION);
            let labels = flags.contains(wgpu::InstanceFlags::DEBUG);
            println!(
                "primary={primary:?} fallback={fallback:?} validation={validation} labels={labels}"
            );
            return;
        }
        let child = |variables: &[(&str, &str)]| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "adapters::tests::wgpu_environment_is_honoured"])
                .args(["--nocapture", "--test-threads=1"])
                .env(CHILD, "1");
            for name in ["WGPU_BACKEND", "WGPU_VALIDATION", "WGPU_DEBUG"] {
                command.env_remove(name);
            }
            let output = command.envs(variables.iter().copied()).output().unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let none = Backends::empty();
        let every = format!("primary={PRIMARY:?} fallback={:?} ", Backends::GL);
        assert!(child(&[]).contains(&every), "{}", child(&[]));
        // Labels crash older Vulkan loaders, so only when asked for.
        assert!(child(&[]).contains("labels=false"));
        assert!(child(&[("WGPU_DEBUG", "1")]).contains("labels=true"));
        let vulkan = child(&[("WGPU_BACKEND", "vulkan"), ("WGPU_VALIDATION", "0")]);
        let expected = format!(
            "primary={:?} fallback={none:?} validation=false",
            Backends::VULKAN
        );
        assert!(vulkan.contains(&expected), "{vulkan}");
        assert!(child(&[("WGPU_VALIDATION", "1")]).contains("validation=true"));
        // A value naming no backend would leave no adapter at all: ignored.
        assert!(child(&[("WGPU_BACKEND", "")]).contains(&every));
        let noop = child(&[("WGPU_BACKEND", "noop")]);
        assert!(
            noop.contains(&format!("primary={none:?} fallback={none:?}")),
            "{noop}"
        );
    }
}
