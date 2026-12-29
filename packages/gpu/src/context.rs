//! One device and queue on a chosen adapter.

use crate::WindowSurface;
use crate::adapters::{adapters_of, backend_groups, instance};
use crate::exit::starting;
use bmux_render_policy::{
    AdapterInfo, AdapterKind, AdapterRequest, GpuClass, GraphicsApi, NoAdapter, choose,
};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use switchy_error_derive::Error;
use wgpu::{Features, Limits};

/// Features asked for whenever the adapter has them.
const OPTIONAL_FEATURES: Features = Features::TIMESTAMP_QUERY
    .union(Features::TIMESTAMP_QUERY_INSIDE_ENCODERS)
    .union(Features::PIPELINE_CACHE)
    .union(Features::IMMEDIATES)
    .union(Features::DUAL_SOURCE_BLENDING);

/// The largest texture side asked for: enough for any display, and a bound on what a
/// mistake can allocate.
const MAX_TEXTURE_SIDE: u32 = 16_384;
/// The largest buffer and storage binding asked for.
const MAX_BUFFER: u64 = 1 << 30;
/// Immediate data asked for with [`Features::IMMEDIATES`]: what every Vulkan driver has.
const IMMEDIATE_BYTES: u32 = 128;
/// The blocks of GPU memory the device takes, in bytes: the first one, and the largest it goes on
/// to as more is needed. Blocks for transfers have half the size, and a resource larger than a
/// block gets memory of its own. wgpu's default (128 to 256 MiB) holds about 200 MiB before
/// anything is drawn; its smallest (8 to 64 MiB) delays a key now and then in bterm.
const MEMORY_BLOCKS: std::ops::Range<u64> = 32 << 20..64 << 20;

/// Identifies a context within the process. Resources of one context work only with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContextId(u64);

impl ContextId {
    /// The id as a number, for a capability that must not name this crate.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// What a context's creator needs beyond the policy.
#[derive(Debug, Clone, Default)]
pub struct ContextOptions {
    /// The device's debug label.
    pub label: Option<&'static str>,
    /// Features without which the device is useless to the creator. Adapters lacking them
    /// are passed over.
    pub required_features: Features,
}

/// Optional features the device has, beyond [`ContextOptions::required_features`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// Each flag is an independent capability.
#[allow(clippy::struct_excessive_bools)]
pub struct Granted {
    /// Timestamps at the start and end of passes.
    pub timestamps: bool,
    /// Timestamps between passes.
    pub encoder_timestamps: bool,
    /// A pipeline cache that can be saved ([`crate::PipelineCacheFile`]).
    pub pipeline_cache: bool,
    /// Immediate data (push constants), up to 128 bytes.
    pub immediates: bool,
    /// Dual-source blending.
    pub dual_source_blending: bool,
}

impl Granted {
    const fn of(features: Features) -> Self {
        Self {
            timestamps: features.contains(Features::TIMESTAMP_QUERY),
            encoder_timestamps: features.contains(Features::TIMESTAMP_QUERY_INSIDE_ENCODERS),
            pipeline_cache: features.contains(Features::PIPELINE_CACHE),
            immediates: features.contains(Features::IMMEDIATES),
            dual_source_blending: features.contains(Features::DUAL_SOURCE_BLENDING),
        }
    }
}

impl fmt::Display for Granted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = [
            (self.timestamps, "timestamps"),
            (self.encoder_timestamps, "encoder-timestamps"),
            (self.pipeline_cache, "pipeline-cache"),
            (self.immediates, "immediates"),
            (self.dual_source_blending, "dual-source-blending"),
        ];
        let granted: Vec<&str> = names
            .into_iter()
            .filter_map(|(granted, name)| granted.then_some(name))
            .collect();
        formatter.write_str(&if granted.is_empty() {
            "none".to_owned()
        } else {
            granted.join(",")
        })
    }
}

/// Makes the surface of a window on an instance.
type MakeSurface<'a> =
    &'a dyn Fn(&wgpu::Instance) -> Result<wgpu::Surface<'static>, wgpu::CreateSurfaceError>;

/// The window a context must be able to draw to. Surfaces belong to an instance, and OpenGL
/// adapters come from an instance of their own, so the surface is made here, once per
/// instance tried.
pub struct WindowTarget<'a> {
    /// Makes the window's surface.
    pub surface: MakeSurface<'a>,
    /// The display connection, which OpenGL needs to draw to a Wayland window.
    pub display: Option<&'a dyn Fn() -> Box<dyn wgpu::wgt::WgpuHasDisplayHandle>>,
}

/// Why no context could be made.
#[derive(Debug, Error)]
pub enum CreateError {
    /// No adapter fits the request.
    #[error("{0}")]
    NoAdapter(NoAdapter),
    /// Adapters fit, but none gave a device.
    #[error("no GPU device could be created: {0}")]
    Device(String),
    /// The window's surface could not be made on any API.
    #[error("the window cannot be drawn to: {0}")]
    Surface(String),
}

/// A new context with the window's surface, when one was asked for.
pub struct Created {
    /// The context.
    pub context: GpuContext,
    /// The surface, on the context's instance.
    pub surface: Option<WindowSurface>,
}

impl fmt::Debug for Created {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Created")
            .field("context", &self.context)
            .field("surface", &self.surface.is_some())
            .finish()
    }
}

#[derive(Default)]
struct Faults {
    lost: AtomicBool,
    lost_reason: Mutex<Option<String>>,
    error: Mutex<Option<String>>,
}

struct Inner {
    id: ContextId,
    info: AdapterInfo,
    reason: String,
    warnings: Vec<String>,
    granted: Granted,
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    faults: Arc<Faults>,
}

/// A GPU device that renderers share. Clones are the same device.
#[derive(Clone)]
pub struct GpuContext(Arc<Inner>);

impl fmt::Debug for GpuContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GpuContext")
            .field("id", &self.0.id)
            .field("info", &self.0.info)
            .field("granted", &self.0.granted)
            .field("lost", &self.is_lost())
            .finish_non_exhaustive()
    }
}

struct Candidate {
    info: AdapterInfo,
    adapter: wgpu::Adapter,
    group: usize,
    failed: bool,
}

struct Group {
    instance: wgpu::Instance,
    surface: Option<WindowSurface>,
}

impl GpuContext {
    /// Makes a device on the adapter `request` picks. An adapter that cannot draw to
    /// `window`, lacks a required feature or gives no device is passed over for the next
    /// one; OpenGL is started only when the primary APIs offer nothing better than a
    /// software adapter. Loads GPU drivers and blocks for as long as they take.
    ///
    /// # Errors
    ///
    /// * No adapter fits, none gives a device, or the window has no surface on any API.
    pub fn create(
        request: &AdapterRequest,
        options: &ContextOptions,
        window: Option<&WindowTarget<'_>>,
    ) -> Result<Created, CreateError> {
        let mut groups: Vec<Group> = Vec::new();
        let mut candidates: Vec<Candidate> = Vec::new();
        let mut failures: Vec<String> = Vec::new();
        let mut surface_error = None;
        for (at, backends) in backend_groups().into_iter().enumerate() {
            let fallback = at > 0;
            if backends.is_empty() || (fallback && satisfied(&candidates, &groups, request)) {
                continue;
            }
            let display = window
                .and_then(|window| window.display)
                .map(|display| display());
            let instance = instance(backends, display);
            let surface = window.map(|window| starting(|| (window.surface)(&instance)));
            let surface = match surface.transpose() {
                Ok(surface) => surface.map(WindowSurface::new),
                Err(error) => {
                    surface_error = Some(error.to_string());
                    continue;
                }
            };
            let group = groups.len();
            for (info, adapter) in adapters_of(&instance, backends, candidates.len()) {
                candidates.push(Candidate {
                    info,
                    adapter,
                    group,
                    failed: false,
                });
            }
            groups.push(Group { instance, surface });
        }
        if groups.is_empty()
            && let Some(error) = surface_error
        {
            return Err(CreateError::Surface(error));
        }
        let infos: Vec<AdapterInfo> = candidates.iter().map(|entry| entry.info.clone()).collect();
        loop {
            let choice = choose(&infos, request, |at| {
                usable(&candidates[at], &groups, options.required_features)
            })
            .map_err(|none| {
                if failures.is_empty() {
                    CreateError::NoAdapter(none)
                } else {
                    CreateError::Device(failures.join("; "))
                }
            })?;
            let chosen = &mut candidates[choice.position];
            match starting(|| request_device(&chosen.adapter, chosen.info.api, options)) {
                Ok((device, queue)) => {
                    let group = &mut groups[chosen.group];
                    let mut warnings = failures;
                    warnings.extend(choice.warning);
                    let context = Self::new(
                        chosen,
                        choice.reason,
                        warnings,
                        group.instance.clone(),
                        device,
                        queue,
                    );
                    return Ok(Created {
                        context,
                        surface: group.surface.take(),
                    });
                }
                Err(error) => {
                    chosen.failed = true;
                    failures.push(format!("{}: {error}", chosen.info));
                }
            }
        }
    }

    fn new(
        chosen: &Candidate,
        reason: String,
        warnings: Vec<String>,
        instance: wgpu::Instance,
        device: wgpu::Device,
        queue: wgpu::Queue,
    ) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let faults = Arc::new(Faults::default());
        let lost = Arc::clone(&faults);
        device.set_device_lost_callback(move |reason, message| {
            lost.lost_reason
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_with(|| format!("{reason:?}: {message}"));
            lost.lost.store(true, Ordering::Release);
        });
        // wgpu's own handler panics.
        let errors = Arc::clone(&faults);
        device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
            errors
                .error
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_with(|| error.to_string());
        }));
        let context = Self(Arc::new(Inner {
            id: ContextId(NEXT.fetch_add(1, Ordering::Relaxed)),
            info: chosen.info.clone(),
            reason,
            granted: Granted::of(device.features()),
            warnings,
            instance,
            adapter: chosen.adapter.clone(),
            device,
            queue,
            faults,
        }));
        switchy_log::info!("GPU context: {}", context.summary());
        for warning in &context.0.warnings {
            switchy_log::warn!("GPU context: {warning}");
        }
        context
    }

    /// This context's id.
    #[must_use]
    pub fn id(&self) -> ContextId {
        self.0.id
    }

    /// The adapter.
    #[must_use]
    pub fn info(&self) -> &AdapterInfo {
        &self.0.info
    }

    /// What kind of device it is.
    #[must_use]
    pub fn kind(&self) -> AdapterKind {
        self.0.info.kind
    }

    /// Why this adapter was picked.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.0.reason
    }

    /// Adapters that failed before this one, and software rendering nobody asked for.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.0.warnings
    }

    /// Optional features the device has.
    #[must_use]
    pub fn granted(&self) -> Granted {
        self.0.granted
    }

    /// The instance, to make more surfaces on.
    #[must_use]
    pub fn instance(&self) -> &wgpu::Instance {
        &self.0.instance
    }

    /// The adapter, to ask about surfaces and formats.
    #[must_use]
    pub fn adapter(&self) -> &wgpu::Adapter {
        &self.0.adapter
    }

    /// The device. Its error and loss callbacks belong to the context: renderers use error
    /// scopes and [`Self::take_error`].
    #[must_use]
    pub fn device(&self) -> &wgpu::Device {
        &self.0.device
    }

    /// The queue.
    #[must_use]
    pub fn queue(&self) -> &wgpu::Queue {
        &self.0.queue
    }

    /// Whether the device is gone. Costs one atomic load: check it every frame and draw on
    /// the CPU, or ask [`crate::SharedGpu`] again later. A loss shows once the device is
    /// polled or used.
    #[must_use]
    pub fn is_lost(&self) -> bool {
        self.0.faults.lost.load(Ordering::Acquire)
    }

    /// Treats the device as gone: for a renderer that saw it stop answering, which the driver
    /// may never report. Every holder of this context finds it lost.
    pub fn abandon(&self, reason: &str) {
        self.0
            .faults
            .lost_reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(|| reason.to_owned());
        self.0.faults.lost.store(true, Ordering::Release);
        self.0.device.destroy();
    }

    /// Why the device is gone.
    #[must_use]
    pub fn lost_reason(&self) -> Option<String> {
        self.0
            .faults
            .lost_reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The first error outside any error scope since the last call. With several renderers
    /// on one device it can be another's, so prefer error scopes around uncertain work.
    #[must_use]
    pub fn take_error(&self) -> Option<String> {
        self.0
            .faults
            .error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// One line for logs and telemetry: adapter, kind, API, driver, why, and what was granted.
    #[must_use]
    pub fn summary(&self) -> String {
        let info = &self.0.info;
        format!(
            "{} kind={} api={} driver=\"{}\" index={} chosen=\"{}\" granted={}",
            info.name,
            info.kind.name(),
            info.api.name(),
            info.driver_line(),
            info.index,
            self.0.reason,
            self.0.granted,
        )
    }
}

fn usable(candidate: &Candidate, groups: &[Group], required: Features) -> bool {
    !candidate.failed
        && candidate.adapter.features().contains(required)
        && groups[candidate.group]
            .surface
            .as_ref()
            .is_none_or(|surface| candidate.adapter.is_surface_supported(surface))
}

/// Whether the adapters found so far make starting OpenGL pointless.
fn satisfied(candidates: &[Candidate], groups: &[Group], request: &AdapterRequest) -> bool {
    let infos: Vec<AdapterInfo> = candidates.iter().map(|entry| entry.info.clone()).collect();
    choose(&infos, request, |at| {
        usable(&candidates[at], groups, Features::empty())
    })
    .is_ok_and(|choice| {
        request.adapter.is_some()
            || request.class == GpuClass::Software
            || infos[choice.position].kind != AdapterKind::Software
    })
}

/// WebGPU's default limits, with textures and buffers as large as the adapter allows up to
/// our bounds, and nothing above what the adapter has.
fn limits(adapter: &wgpu::Adapter, immediates: bool, base: Limits) -> Limits {
    let has = adapter.limits();
    let mut limits = base;
    limits.max_texture_dimension_2d = MAX_TEXTURE_SIDE;
    limits.max_buffer_size = MAX_BUFFER;
    limits.max_storage_buffer_binding_size = MAX_BUFFER;
    limits.max_immediate_size = if immediates { IMMEDIATE_BYTES } else { 0 };
    limits.or_worse_values_from(&has)
}

fn request_device(
    adapter: &wgpu::Adapter,
    api: GraphicsApi,
    options: &ContextOptions,
) -> Result<(wgpu::Device, wgpu::Queue), wgpu::RequestDeviceError> {
    let features = options.required_features | (OPTIONAL_FEATURES & adapter.features());
    let request = |features: Features, base: Limits| {
        let immediates = features.contains(Features::IMMEDIATES);
        switchy_async::owned::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: options.label,
            required_features: features,
            required_limits: limits(adapter, immediates, base),
            memory_hints: wgpu::MemoryHints::Manual {
                suballocated_device_memory_block_size: MEMORY_BLOCKS,
            },
            ..Default::default()
        }))
    };
    request(features, Limits::default()).or_else(|error| {
        if api == GraphicsApi::Gl {
            // Old OpenGL drivers advertise more than they give.
            request(
                options.required_features,
                Limits::downlevel_webgl2_defaults(),
            )
        } else {
            Err(error)
        }
    })
}
