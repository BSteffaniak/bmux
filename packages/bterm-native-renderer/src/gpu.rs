//! Private bounded texture upload and a single alpha-blended quad batch.
use crate::SurfaceTarget;
use crate::renderer::{FrameTelemetry, PresentPolicy, RenderError, telemetry::elapsed_ns};
use bmux_frontend_runtime::geometry::PhysicalSize;
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    sync::{Arc, Mutex},
};

const ATLAS: u32 = 4096;
const MAX_VERTICES: usize = 4_000_000;
const MAX_RETAINED_BYTES: u64 = 256 * 1024 * 1024;

fn retained_size_allowed(size: PhysicalSize) -> bool {
    u64::from(size.width) * u64::from(size.height) * 4 <= MAX_RETAINED_BYTES
}
const MAX_CACHE_ENTRIES: usize = 16_384;
const MAX_CACHE_BYTES: usize = ATLAS as usize * ATLAS as usize * 4;

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct ContentKey {
    width: u32,
    height: u32,
    hash: u64,
}
impl ContentKey {
    fn new(width: u32, height: u32, bytes: &[u8]) -> Self {
        let mut hasher = DefaultHasher::new();
        (width, height, bytes).hash(&mut hasher);
        Self {
            width,
            height,
            hash: hasher.finish(),
        }
    }
}
struct CachedBitmap {
    pixels: Box<[u8]>,
    origin: [u32; 2],
}

/// No eviction within a frame: every returned UV remains valid until next begin.
/// Pixel storage and collision-chain metadata have independent hard bounds.
struct AtlasCache {
    entries: HashMap<ContentKey, Vec<CachedBitmap>>,
    shelf: [u32; 3],
    pixel_bytes: usize,
    count: usize,
    reset_pending: bool,
    fresh_frame: bool,
    frame_error: Option<&'static str>,
}
impl Default for AtlasCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            // Reserve white even when the first bitmap wraps onto a new row.
            shelf: [1, 0, 1],
            pixel_bytes: 0,
            count: 0,
            reset_pending: false,
            fresh_frame: true,
            frame_error: None,
        }
    }
}
impl AtlasCache {
    fn begin(&mut self) {
        if self.reset_pending {
            // Drop allocations as well as logical entries; metadata stays bounded.
            *self = Self::default();
        }
        self.fresh_frame = self.count == 0;
        self.frame_error = None;
    }
    fn fail<T>(&mut self, message: &'static str) -> Result<T, RenderError> {
        self.frame_error = Some(message);
        Err(RenderError::Capacity(message))
    }
    fn check_frame(&self) -> Result<(), RenderError> {
        self.frame_error
            .map_or(Ok(()), |message| Err(RenderError::Capacity(message)))
    }
    /// Whether `admit` would accept this bitmap now (already held, or room for it).
    fn fits(&self, width: u32, height: u32, bytes: &[u8]) -> bool {
        if self.frame_error.is_some()
            || width == 0
            || height == 0
            || width > ATLAS
            || height > ATLAS
        {
            return false;
        }
        let mut shelf = self.shelf;
        if shelf[0] + width > ATLAS {
            shelf = [0, shelf[1] + shelf[2], 0];
        }
        let room = shelf[1] + height <= ATLAS
            && self.count < MAX_CACHE_ENTRIES
            && bytes.len() <= MAX_CACHE_BYTES - self.pixel_bytes;
        room || self
            .entries
            .get(&ContentKey::new(width, height, bytes))
            .is_some_and(|entries| entries.iter().any(|entry| entry.pixels.as_ref() == bytes))
    }
    fn admit(&mut self, key: ContentKey, bytes: &[u8]) -> Result<([u32; 2], bool), RenderError> {
        self.check_frame()?;
        let ContentKey { width, height, .. } = key;
        if width == 0
            || height == 0
            || width > ATLAS
            || height > ATLAS
            || bytes.len() != width as usize * height as usize * 4
        {
            return self.fail("invalid atlas bitmap: expected bounded nonzero RGBA dimensions");
        }
        if let Some(entries) = self.entries.get(&key)
            && let Some(entry) = entries.iter().find(|entry| entry.pixels.as_ref() == bytes)
        {
            return Ok((entry.origin, false));
        }
        // Plan on a copy: a failed reservation must never move or reuse old texels.
        let mut shelf = self.shelf;
        if shelf[0] + width > ATLAS {
            shelf = [0, shelf[1] + shelf[2], 0];
        }
        if shelf[1] + height > ATLAS
            || self.count >= MAX_CACHE_ENTRIES
            || bytes.len() > MAX_CACHE_BYTES - self.pixel_bytes
        {
            self.reset_pending = true;
            return self.fail(if self.fresh_frame {
                "frame bitmap set exceeds bounded atlas capacity (including reserved white texel)"
            } else {
                "persistent atlas full; reset scheduled for next frame begin"
            });
        }
        let origin = [shelf[0], shelf[1]];
        self.entries.entry(key).or_default().push(CachedBitmap {
            pixels: bytes.into(),
            origin,
        });
        self.shelf = [shelf[0] + width, shelf[1], shelf[2].max(height)];
        self.pixel_bytes += bytes.len();
        self.count += 1;
        Ok((origin, true))
    }
}

fn vertex_capacity(required: usize, current: usize) -> Result<usize, RenderError> {
    if required > MAX_VERTICES {
        return Err(RenderError::Capacity("quad batch exceeds vertex limit"));
    }
    if required <= current {
        return Ok(current);
    }
    Ok(required.max(6).next_power_of_two().min(MAX_VERTICES))
}

/// A timed-out/failed submission may still be reading either reusable resource.
/// Keep the failure sticky instead of assuming a later frame can overwrite it.
fn require_completion(
    result: Result<(), String>,
    sticky: &mut Option<String>,
) -> Result<(), RenderError> {
    if let Err(error) = result {
        sticky.get_or_insert_with(|| {
            format!("GPU completion uncertain; renderer must be recreated: {error}")
        });
    }
    sticky
        .as_ref()
        .map_or(Ok(()), |error| Err(RenderError::Device(error.clone())))
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Vertex {
    position: [f32; 2],
    uv: [f32; 2],
    color: [f32; 4],
}

/// Frames whose GPU work may overlap. Each has its own vertex buffer, so a frame waits
/// only for the frame that used its buffer before (two frames back, normally long done),
/// never for the one just submitted.
const FRAMES_IN_FLIGHT: usize = 2;

/// One frame's vertex buffer and the submission that last drew from it.
#[derive(Default)]
struct VertexSlot {
    buffer: Option<wgpu::Buffer>,
    capacity: usize,
    /// Until a later use of this slot (or a readback) has seen it complete.
    submission: Option<wgpu::SubmissionIndex>,
}

/// The window a renderer presents to.
struct WindowSurface {
    surface: wgpu::Surface<'static>,
    target: SurfaceTarget,
}

pub(crate) struct Gpu {
    /// `None` for an offscreen renderer (tests): frames render into the retained
    /// composition only.
    window: Option<WindowSurface>,
    instance: wgpu::Instance,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    texture: wgpu::Texture,
    retained: wgpu::Texture,
    retained_bind: wgpu::BindGroup,
    layout: wgpu::BindGroupLayout,
    retained_valid: bool,
    damage_clip: Option<[f32; 4]>,
    bind: wgpu::BindGroup,
    vertices: Vec<Vertex>,
    /// One vertex buffer per frame that may be in flight, used in turn.
    vertex_slots: [VertexSlot; FRAMES_IN_FLIGHT],
    /// The slot the next frame draws from.
    vertex_slot: usize,
    atlas: AtlasCache,
    white_initialized: bool,
    completion_failure: Option<String>,
    /// Frames submitted for output, for tests.
    #[cfg(test)]
    pub(crate) presented: u64,
    size: PhysicalSize,
    failure: Arc<Mutex<Option<String>>>,
    telemetry: Option<FrameTelemetry>,
    pictures: PictureResources,
    /// Where each run of `vertices` is drawn; empty when the whole scene is atlas quads drawn
    /// into the retained composition (a cells-only frame), which keeps that path unchanged.
    segments: Vec<Segment>,
    /// The picture texture quads are being rendered into, with the damage clip it suspends.
    offscreen: Option<Offscreen>,
    /// Large images, each in a texture of its own.
    images: ImageTextures,
}

/// Where one run of the frame's vertices is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    /// Atlas quads into the retained composition.
    Scene,
    /// A native picture quad into the retained composition, through the picture bind group
    /// at this index of the frame's draws.
    Picture(usize),
    /// Atlas quads into the picture texture with this identity, before the scene.
    Offscreen(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Segment {
    start: u32,
    target: Target,
}

#[derive(Clone, Copy, Debug)]
struct Offscreen {
    size: [u32; 2],
    damage_clip: Option<[f32; 4]>,
}

/// One picture texture: the picture's cells rendered at (a power of two times) the window's
/// cell metrics, with its mip chain.
struct PictureTexture {
    /// Every mip level, sampled by the picture pipeline (a view holds its texture alive too).
    view: wgpu::TextureView,
    /// One view per mip level: level 0 is rendered into, each later level filtered from the
    /// one before.
    levels: Vec<wgpu::TextureView>,
    size: [u32; 2],
}

/// The native picture pipeline and textures. Built on first use, so a window that never
/// draws a native picture creates none of it.
#[derive(Default)]
struct PictureResources {
    pipeline: Option<PicturePipeline>,
    textures: crate::native::TextureLru<PictureTexture>,
    /// This frame's draw bind groups (texture, sampler, homography).
    binds: Vec<wgpu::BindGroup>,
}

/// A large image drawn from a texture of its own rather than the atlas (see
/// [`Gpu::image_bind`]): the payload it holds, kept to compare with the next frame's.
struct ImageTexture {
    payload: bmux_tui::image::ImagePayload,
    size: [u32; 2],
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    /// The frame that last drew it.
    used: u64,
}

/// The textures of large images: a few, reused while their payload is unchanged and
/// rewritten in place when a same-sized image replaces it (a view redrawn every frame).
#[derive(Default)]
struct ImageTextures {
    entries: Vec<ImageTexture>,
    frame: u64,
}

/// Large images held at once; a frame drawing more shows the rest through the atlas.
const MAX_IMAGE_TEXTURES: usize = 4;
/// Frames a large image's texture is kept after it was last drawn.
pub(crate) const IMAGE_TEXTURE_IDLE_FRAMES: u64 = 60;

/// Where a large image that no texture holds yet goes.
enum ImageSlot {
    /// Rewrite this same-sized texture in place.
    Reuse(usize),
    /// A new texture, added.
    Push,
    /// A new texture, replacing this least recently drawn one.
    Replace(usize),
}

/// Whether an image of `width` x `height` pixels is drawn from a texture of its own: one too
/// big to share the 4096-pixel atlas with glyphs and smaller images (a frame of a view
/// redrawn every frame would fill it in a few frames).
pub(crate) const fn streams_image(width: u32, height: u32) -> bool {
    width as u64 * height as u64 > 512 * 512
}

struct PicturePipeline {
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    /// Filters one mip level of a picture texture into the next (a 2x2 box).
    mip_layout: wgpu::BindGroupLayout,
    mip_pipeline: wgpu::RenderPipeline,
}

fn retained_target(
    device: &wgpu::Device,
    config: &wgpu::SurfaceConfiguration,
    layout: &wgpu::BindGroupLayout,
) -> (wgpu::Texture, wgpu::BindGroup) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("retained native composition"),
        size: wgpu::Extent3d {
            width: config.width,
            height: config.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: config.format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("retained composition output"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(
                    &texture.create_view(&Default::default()),
                ),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(
                    &device.create_sampler(&wgpu::SamplerDescriptor::default()),
                ),
            },
        ],
    });
    (texture, bind)
}

/// wgpu's defaults, then what its environment variables ask for (`WGPU_BACKEND`,
/// `WGPU_DEBUG`, `WGPU_VALIDATION`, ...), on every platform. A `WGPU_BACKEND` naming no known
/// backend is ignored.
///
/// Android never labels GPU objects by default: the Android emulator's Vulkan driver crashes
/// in `vkSetDebugUtilsObjectNameEXT`, which wgpu calls for every label in debug builds.
/// `WGPU_DEBUG=1` still turns labels on.
fn instance_descriptor() -> wgpu::InstanceDescriptor {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    if cfg!(target_os = "android") {
        descriptor.flags.remove(wgpu::InstanceFlags::DEBUG);
    }
    let backends = descriptor.backends;
    let mut descriptor = descriptor.with_env();
    if descriptor.backends.is_empty() {
        descriptor.backends = backends;
    }
    descriptor
}

/// The adapter named by `WGPU_ADAPTER_NAME` (any part of its name, in any case), able to
/// present to `surface` when there is one; an error naming the adapters there are when none
/// matches. Without that variable, the adapter wgpu prefers, by `WGPU_POWER_PREF` (`low`,
/// `high` or `none`) when it is set.
async fn choose_adapter(
    instance: &wgpu::Instance,
    surface: Option<&wgpu::Surface<'static>>,
) -> Result<wgpu::Adapter, RenderError> {
    let wanted = std::env::var("WGPU_ADAPTER_NAME").unwrap_or_default();
    if wanted.trim().is_empty() {
        return instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::from_env().unwrap_or_default(),
                compatible_surface: surface,
                ..Default::default()
            })
            .await
            .map_err(|error| RenderError::Device(error.to_string()));
    }
    let adapters: Vec<_> = instance
        .enumerate_adapters(wgpu::Backends::all())
        .await
        .into_iter()
        .filter(|adapter| surface.is_none_or(|surface| adapter.is_surface_supported(surface)))
        .collect();
    let names: Vec<_> = adapters
        .iter()
        .map(|adapter| adapter.get_info().name)
        .collect();
    match named_adapter(&names, &wanted) {
        Some(index) => Ok(adapters[index].clone()),
        None => Err(RenderError::Device(format!(
            "WGPU_ADAPTER_NAME={wanted}: no such usable adapter (found: {})",
            if names.is_empty() {
                "none".to_owned()
            } else {
                names.join(", ")
            }
        ))),
    }
}

/// The first of `names` containing `wanted`, in any case.
fn named_adapter(names: &[String], wanted: &str) -> Option<usize> {
    let wanted = wanted.trim().to_lowercase();
    names
        .iter()
        .position(|name| name.to_lowercase().contains(&wanted))
}

/// The present mode a window surface supporting `supported` uses under `policy`: Immediate
/// when asked for and supported, else Mailbox (newest frame shown at the next vblank, no
/// tearing, never blocks), else Fifo (always supported; queued to one frame, see
/// [`SURFACE_FRAME_LATENCY`]). `get_default_config` would pick the driver's first mode, which
/// is often Fifo with two frames queued: up to two refresh intervals between a keystroke's
/// frame and the display.
pub(crate) fn choose_present_mode(
    supported: &[wgpu::PresentMode],
    policy: PresentPolicy,
) -> wgpu::PresentMode {
    if policy == PresentPolicy::Immediate && supported.contains(&wgpu::PresentMode::Immediate) {
        wgpu::PresentMode::Immediate
    } else if supported.contains(&wgpu::PresentMode::Mailbox) {
        wgpu::PresentMode::Mailbox
    } else {
        wgpu::PresentMode::Fifo
    }
}

/// Frames a window surface queues ahead of the display. One: the renderer draws on demand, so
/// a deeper queue only adds latency.
const SURFACE_FRAME_LATENCY: u32 = 1;

/// How long the next frame waits at most for the previous frame's GPU work before treating
/// completion as uncertain (see [`require_completion`]).
const COMPLETION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

impl Gpu {
    pub async fn new(
        target: SurfaceTarget,
        size: PhysicalSize,
        policy: PresentPolicy,
    ) -> Result<Self, RenderError> {
        let instance = wgpu::Instance::new(instance_descriptor());
        let surface = instance
            .create_surface(target.clone())
            .map_err(|e| RenderError::Device(e.to_string()))?;
        let adapter = choose_adapter(&instance, Some(&surface)).await?;
        Self::with_adapter(
            instance,
            &adapter,
            Some(WindowSurface { surface, target }),
            size,
            policy,
        )
        .await
    }

    /// A renderer without a window, rendering into its retained composition only (read it
    /// with [`Self::readback`]). For tests and benchmarks: the adapter [`choose_adapter`]
    /// picks, or else a software one (lavapipe, WARP) where one is installed.
    pub async fn offscreen(size: PhysicalSize) -> Result<Self, RenderError> {
        let instance = wgpu::Instance::new(instance_descriptor());
        let adapter = match choose_adapter(&instance, None).await {
            Ok(adapter) => adapter,
            Err(error) => instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    force_fallback_adapter: true,
                    ..Default::default()
                })
                .await
                .map_err(|fallback| {
                    RenderError::Device(format!("{error}; software fallback: {fallback}"))
                })?,
        };
        Self::with_adapter(instance, &adapter, None, size, PresentPolicy::default()).await
    }

    async fn with_adapter(
        instance: wgpu::Instance,
        adapter: &wgpu::Adapter,
        window: Option<WindowSurface>,
        size: PhysicalSize,
        policy: PresentPolicy,
    ) -> Result<Self, RenderError> {
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("bterm renderer"),
                ..Default::default()
            })
            .await
            .map_err(|e| RenderError::Device(e.to_string()))?;
        if !retained_size_allowed(size)
            || size.width > device.limits().max_texture_dimension_2d
            || size.height > device.limits().max_texture_dimension_2d
            || ATLAS > device.limits().max_texture_dimension_2d
        {
            return Err(RenderError::Capacity(
                "surface or atlas exceeds device limits",
            ));
        }
        let failure = Arc::new(Mutex::new(None));
        let lost = Arc::clone(&failure);
        device.set_device_lost_callback(move |reason, message| {
            if let Ok(mut error) = lost.lock() {
                *error = Some(format!("device lost ({reason:?}): {message}"));
            }
        });
        let uncaptured = Arc::clone(&failure);
        device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
            if let Ok(mut failure) = uncaptured.lock() {
                *failure = Some(format!("{error}"));
            }
        }));
        let config = if let Some(window) = &window {
            let mut config = window
                .surface
                .get_default_config(adapter, size.width.max(1), size.height.max(1))
                .ok_or_else(|| RenderError::Device("no compatible surface format".into()))?;
            let capabilities = window.surface.get_capabilities(adapter);
            config.format = capabilities
                .formats
                .iter()
                .copied()
                .find(wgpu::TextureFormat::is_srgb)
                .ok_or_else(|| RenderError::Device("surface has no sRGB output format".into()))?;
            // Every later configure (resize, outdated, lost, suboptimal) reuses this config.
            config.present_mode = choose_present_mode(&capabilities.present_modes, policy);
            config.desired_maximum_frame_latency = SURFACE_FRAME_LATENCY;
            window.surface.configure(&device, &config);
            config
        } else {
            wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                width: size.width.max(1),
                height: size.height.max(1),
                present_mode: wgpu::PresentMode::Fifo,
                desired_maximum_frame_latency: 2,
                alpha_mode: wgpu::CompositeAlphaMode::Auto,
                view_formats: Vec::new(),
                color_space: wgpu::SurfaceColorSpace::Auto,
            }
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("bounded frame atlas"),
            size: wgpu::Extent3d {
                width: ATLAS,
                height: ATLAS,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(
                        &texture.create_view(&Default::default()),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(
                        &device.create_sampler(&wgpu::SamplerDescriptor::default()),
                    ),
                },
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("terminal quads"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("terminal cells and images"), layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState { module: &shader, entry_point: Some("vs"), compilation_options: Default::default(), buffers: &[
                Some(wgpu::VertexBufferLayout { array_stride: std::mem::size_of::<Vertex>() as u64, step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32x4] })
            ]},
            fragment: Some(wgpu::FragmentState { module: &shader, entry_point: Some("fs"), compilation_options: Default::default(), targets: &[Some(wgpu::ColorTargetState { format: config.format, blend: Some(wgpu::BlendState::ALPHA_BLENDING), write_mask: wgpu::ColorWrites::ALL })] }),
            primitive: Default::default(), depth_stencil: None, multisample: Default::default(), multiview_mask: None, cache: None,
        });
        let (retained, retained_bind) = retained_target(&device, &config, &layout);
        Ok(Self {
            retained,
            retained_bind,
            layout,
            retained_valid: false,
            damage_clip: None,
            window,
            instance,
            device,
            queue,
            config,
            pipeline,
            texture,
            bind,
            vertices: Vec::new(),
            vertex_slots: Default::default(),
            vertex_slot: 0,
            atlas: AtlasCache::default(),
            white_initialized: false,
            completion_failure: None,
            #[cfg(test)]
            presented: 0,
            size,
            failure,
            telemetry: None,
            pictures: PictureResources::default(),
            images: ImageTextures::default(),
            segments: Vec::new(),
            offscreen: None,
        })
    }
    fn check_failure(&self) -> Result<(), RenderError> {
        if let Some(error) = &self.completion_failure {
            return Err(RenderError::Device(error.clone()));
        }
        let failure = self
            .failure
            .lock()
            .map_err(|_| RenderError::Device("device error lock poisoned".into()))?;
        if let Some(error) = failure.as_ref() {
            return Err(RenderError::Device(error.clone()));
        }
        Ok(())
    }
    /// Wait (bounded) for the GPU work that last used this frame's vertex buffer: the frame
    /// before last, so the previous frame's work goes on overlapping this one's encoding. A
    /// timeout or failure leaves completion uncertain, which is sticky (see
    /// [`require_completion`]).
    fn await_slot(&mut self) -> Result<(), RenderError> {
        let Some(submission) = self.vertex_slots[self.vertex_slot].submission.take() else {
            return self.check_failure();
        };
        let waited = self.device.poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(COMPLETION_TIMEOUT),
        });
        require_completion(
            waited.map(|_| ()).map_err(|error| error.to_string()),
            &mut self.completion_failure,
        )?;
        self.check_failure()
    }

    /// The vertex slot each frame drew from and whether its submission is still tracked,
    /// for tests.
    #[cfg(test)]
    pub(crate) fn vertex_slots_in_use(&self) -> (usize, [bool; FRAMES_IN_FLIGHT]) {
        (
            self.vertex_slot,
            std::array::from_fn(|slot| self.vertex_slots[slot].submission.is_some()),
        )
    }

    pub fn resize(&mut self, size: PhysicalSize) {
        self.size = size;
        if self.check_failure().is_err() {
            return;
        }
        if !size.is_empty()
            && retained_size_allowed(size)
            && size.width <= self.device.limits().max_texture_dimension_2d
            && size.height <= self.device.limits().max_texture_dimension_2d
        {
            self.retained_valid = false;
            self.config.width = size.width;
            self.config.height = size.height;
            (self.retained, self.retained_bind) =
                retained_target(&self.device, &self.config, &self.layout);
            if let Some(window) = &self.window {
                window.surface.configure(&self.device, &self.config);
            }
        }
    }
    pub fn presentation_config(&self) -> (u32, u32) {
        (
            self.config.present_mode as u32,
            self.config.desired_maximum_frame_latency,
        )
    }
    /// The surface's present mode, by name.
    pub fn present_mode_name(&self) -> &'static str {
        match self.config.present_mode {
            wgpu::PresentMode::Mailbox => "mailbox",
            wgpu::PresentMode::Fifo => "fifo",
            wgpu::PresentMode::FifoRelaxed => "fifo-relaxed",
            wgpu::PresentMode::Immediate => "immediate",
            wgpu::PresentMode::AutoVsync => "auto-vsync",
            wgpu::PresentMode::AutoNoVsync => "auto-no-vsync",
        }
    }
    /// Whether the retained composition holds the last presented frame.
    pub const fn retained_valid(&self) -> bool {
        self.retained_valid
    }
    /// Whether this frame failed on an atlas full of earlier frames' bitmaps, which the next
    /// [`Self::begin`] evicts: drawing the frame again then can succeed.
    pub const fn atlas_evictable(&self) -> bool {
        self.atlas.reset_pending && !self.atlas.fresh_frame
    }
    /// Whether an RGBA bitmap of `width` x `height` (`bytes` long) can never be admitted this
    /// frame: the atlas holds only this frame's bitmaps and has no room left for it. (In an
    /// atlas holding earlier frames' bitmaps, admission failing evicts them instead; see
    /// [`Self::atlas_evictable`].)
    pub(crate) fn atlas_cannot_fit(&self, width: u32, height: u32, bytes: &[u8]) -> bool {
        self.atlas.fresh_frame && !self.atlas.fits(width, height, bytes)
    }
    pub fn begin_telemetry(&mut self, enabled: bool) {
        self.telemetry = enabled.then(FrameTelemetry::default);
    }
    pub fn frame_telemetry(&self) -> FrameTelemetry {
        self.telemetry.unwrap_or_default()
    }
    pub fn set_damage_clip(&mut self, clip: [f32; 4]) {
        self.damage_clip = Some(clip);
    }
    pub fn begin(&mut self) {
        self.damage_clip = None;
        self.vertices.clear();
        self.segments.clear();
        self.offscreen = None;
        self.pictures.binds.clear();
        self.pictures.textures.begin_frame();
        self.images.frame += 1;
        // Completion uncertainty forbids *all* resource reuse, including atlas reset.
        if self.check_failure().is_err() {
            return;
        }
        // Large images not drawn for a while give their textures back.
        let frame = self.images.frame;
        self.images
            .entries
            .retain(|entry| frame.saturating_sub(entry.used) <= IMAGE_TEXTURE_IDLE_FRAMES);
        self.atlas.begin();
        if !self.white_initialized {
            self.write([0, 0], [1, 1], &[255; 4]);
            self.white_initialized = true;
        }
    }
    fn write(&mut self, origin: [u32; 2], size: [u32; 2], pixels: &[u8]) {
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.atlas_upload_count += 1;
            telemetry.atlas_upload_bytes += pixels.len() as u64;
        }
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: origin[0],
                    y: origin[1],
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(size[0] * 4),
                rows_per_image: Some(size[1]),
            },
            wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
        );
    }
    pub(crate) fn upload_cached(
        &mut self,
        width: u32,
        height: u32,
        bytes: &[u8],
    ) -> Result<[f32; 4], RenderError> {
        self.check_failure()?;
        if width == 0
            || height == 0
            || width > ATLAS
            || height > ATLAS
            || bytes.len() != width as usize * height as usize * 4
        {
            return self
                .atlas
                .fail("invalid atlas bitmap: expected bounded nonzero RGBA dimensions");
        }
        let (origin, upload) = self
            .atlas
            .admit(ContentKey::new(width, height, bytes), bytes)?;
        let [x, y] = origin;
        if upload {
            self.write(origin, [width, height], bytes);
        }
        Ok([
            x as f32 / ATLAS as f32,
            y as f32 / ATLAS as f32,
            width as f32 / ATLAS as f32,
            height as f32 / ATLAS as f32,
        ])
    }
    pub fn quad(
        &mut self,
        rect: [f32; 4],
        uv: Option<[f32; 4]>,
        color: [f32; 4],
        clip: [f32; 4],
    ) -> Result<(), RenderError> {
        self.check_failure()?;
        self.atlas.check_frame()?;
        let clip = if let Some(damage) = self.damage_clip {
            let left = clip[0].max(damage[0]);
            let top = clip[1].max(damage[1]);
            [
                left,
                top,
                (clip[0] + clip[2]).min(damage[0] + damage[2]) - left,
                (clip[1] + clip[3]).min(damage[1] + damage[3]) - top,
            ]
        } else {
            clip
        };
        let [x, y, w, h] = rect;
        if w <= 0.0 || h <= 0.0 {
            return Ok(());
        }
        let (target_width, target_height) = match self.offscreen {
            Some(offscreen) => (offscreen.size[0] as f32, offscreen.size[1] as f32),
            None => (self.size.width as f32, self.size.height as f32),
        };
        let left = x.max(clip[0]).max(0.0);
        let top = y.max(clip[1]).max(0.0);
        let right = (x + w).min(clip[0] + clip[2]).min(target_width);
        let bottom = (y + h).min(clip[1] + clip[3]).min(target_height);
        if right <= left || bottom <= top {
            return Ok(());
        }
        if self.vertices.len() + 6 > MAX_VERTICES {
            return self.atlas.fail("quad batch exhausted");
        }
        let capacity = vertex_capacity(self.vertices.len() + 6, self.vertices.capacity())?;
        if capacity > self.vertices.capacity() {
            self.vertices.reserve_exact(capacity - self.vertices.len());
            if let Some(telemetry) = &mut self.telemetry {
                telemetry.cpu_vertex_allocations += 1;
                telemetry.cpu_vertex_allocation_bytes +=
                    (capacity * std::mem::size_of::<Vertex>()) as u64;
            }
        }
        let uv = uv.unwrap_or([0.5 / ATLAS as f32, 0.5 / ATLAS as f32, 0.0, 0.0]);
        for [px, py] in [
            [left, top],
            [left, bottom],
            [right, top],
            [right, top],
            [left, bottom],
            [right, bottom],
        ] {
            self.vertices.push(Vertex {
                position: [
                    px / target_width * 2.0 - 1.0,
                    1.0 - py / target_height * 2.0,
                ],
                uv: [uv[0] + (px - x) / w * uv[2], uv[1] + (py - y) / h * uv[3]],
                color,
            });
        }
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.vertex_count += 6;
            telemetry.vertex_bytes += (6 * std::mem::size_of::<Vertex>()) as u64;
        }
        Ok(())
    }
    /// Start drawing the following vertices into `target`.
    fn switch_target(&mut self, target: Target) -> Result<(), RenderError> {
        let start = u32::try_from(self.vertices.len())
            .map_err(|_| RenderError::Capacity("quad batch exhausted"))?;
        if self.segments.is_empty() {
            self.segments.push(Segment {
                start: 0,
                target: Target::Scene,
            });
        }
        if self
            .segments
            .last()
            .is_some_and(|last| last.target == target)
        {
            return Ok(());
        }
        if self.segments.len() >= MAX_SEGMENTS {
            return self.atlas.fail("native picture segment budget exhausted");
        }
        self.segments.push(Segment { start, target });
        Ok(())
    }

    fn ensure_picture_pipeline(&mut self) {
        if self.pictures.pipeline.is_none() {
            self.pictures.pipeline = Some(picture_pipeline(&self.device, self.config.format));
        }
    }

    /// The texture holding `draw`'s picture at `cell` pixels per cell, `size` pixels: a kept
    /// one, or a new one the caller renders into now (`fresh`) between
    /// [`Self::begin_offscreen`] and [`Self::end_offscreen`]. `None` when the texture budget
    /// cannot hold it this frame (the draw keeps its fallback cells).
    pub(crate) fn picture_texture(
        &mut self,
        draw: &bmux_tui::native_picture::NativePicture,
        cell: [f32; 2],
        size: [u32; 2],
    ) -> Option<crate::native::TextureUse> {
        if size[0] > self.device.limits().max_texture_dimension_2d
            || size[1] > self.device.limits().max_texture_dimension_2d
        {
            return None;
        }
        let device = &self.device;
        let format = self.config.format;
        let used = self.pictures.textures.texture(draw, cell, size, || {
            let mip_level_count = crate::native::mip_levels(size);
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("native picture"),
                size: wgpu::Extent3d {
                    width: size[0],
                    height: size[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            PictureTexture {
                view: texture.create_view(&Default::default()),
                levels: (0..mip_level_count)
                    .map(|level| {
                        texture.create_view(&wgpu::TextureViewDescriptor {
                            label: Some("native picture mip level"),
                            base_mip_level: level,
                            mip_level_count: Some(1),
                            ..Default::default()
                        })
                    })
                    .collect(),
                size,
            }
        })?;
        if let Some(telemetry) = &mut self.telemetry {
            if used.fresh {
                telemetry.native_texture_renders += 1;
            } else {
                telemetry.native_texture_reuses += 1;
            }
        }
        Some(used)
    }

    /// Render the following quads (atlas quads, in texture pixels) into picture texture `id`,
    /// cleared to transparent first.
    pub(crate) fn begin_offscreen(&mut self, id: u64) -> Result<(), RenderError> {
        let size = self
            .pictures
            .textures
            .get(id)
            .map(|texture| texture.size)
            .ok_or_else(|| RenderError::Device("native picture texture missing".into()))?;
        self.switch_target(Target::Offscreen(id))?;
        self.offscreen = Some(Offscreen {
            size,
            damage_clip: self.damage_clip.take(),
        });
        Ok(())
    }

    /// Back to drawing into the scene.
    pub(crate) fn end_offscreen(&mut self) -> Result<(), RenderError> {
        if let Some(offscreen) = self.offscreen.take() {
            self.damage_clip = offscreen.damage_clip;
        }
        self.switch_target(Target::Scene)
    }

    /// A bind group drawing picture texture `id` through `uv_map` (frame pixel to texture
    /// coordinate, see `native::uv_map`); quads drawn after [`Self::use_picture`] with it
    /// sample the picture there.
    pub(crate) fn picture_bind(
        &mut self,
        id: u64,
        uv_map: [[f32; 4]; 3],
    ) -> Result<usize, RenderError> {
        self.check_failure()?;
        self.ensure_picture_pipeline();
        let uniform = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("native picture homography"),
            size: std::mem::size_of::<[[f32; 4]; 3]>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue
            .write_buffer(&uniform, 0, bytemuck::cast_slice(&uv_map));
        let pictures = &self.pictures;
        let (Some(pipeline), Some(texture)) =
            (pictures.pipeline.as_ref(), pictures.textures.get(id))
        else {
            return Err(RenderError::Device("native picture texture missing".into()));
        };
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("native picture draw"),
            layout: &pipeline.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&texture.view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&pipeline.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: uniform.as_entire_binding(),
                },
            ],
        });
        self.pictures.binds.push(bind);
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.native_picture_draws += 1;
        }
        Ok(self.pictures.binds.len() - 1)
    }

    /// A bind group drawing the large image `payload` (decoded to premultiplied RGBA by
    /// `decode` when its texture does not hold it already) over `rect` (frame pixels) through
    /// the picture pipeline: sampled per pixel with linear filtering from a texture of its
    /// own, at the image's own resolution. `None` when the frame already draws as many large
    /// images as are kept (the caller draws this one through the atlas).
    pub(crate) fn image_bind(
        &mut self,
        payload: &bmux_tui::image::ImagePayload,
        size: [u32; 2],
        rect: [f32; 4],
        decode: impl FnOnce() -> Result<Vec<u8>, RenderError>,
    ) -> Result<Option<usize>, RenderError> {
        self.check_failure()?;
        if size[0] > self.device.limits().max_texture_dimension_2d
            || size[1] > self.device.limits().max_texture_dimension_2d
            || rect[2] <= 0.0
            || rect[3] <= 0.0
        {
            return Ok(None);
        }
        self.ensure_picture_pipeline();
        let frame = self.images.frame;
        let entries = &mut self.images.entries;
        let index = if let Some(index) = entries.iter().position(|entry| entry.payload == *payload)
        {
            index
        } else {
            // A same-sized texture this frame has not drawn is rewritten in place; else a new one,
            // or the least recently drawn replaced.
            let slot = if let Some(index) = entries
                .iter()
                .position(|entry| entry.size == size && entry.used != frame)
            {
                ImageSlot::Reuse(index)
            } else if entries.len() < MAX_IMAGE_TEXTURES {
                ImageSlot::Push
            } else if let Some(oldest) = entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.used != frame)
                .min_by_key(|(_, entry)| entry.used)
                .map(|(index, _)| index)
            {
                ImageSlot::Replace(oldest)
            } else {
                return Ok(None);
            };
            // Decoded before any texture claims the payload: a failed decode leaves no entry
            // that would match it next frame with nothing uploaded.
            let rgba = decode()?;
            if rgba.len() != size[0] as usize * size[1] as usize * 4 {
                return Err(RenderError::Image("decoded image size mismatch".into()));
            }
            let index = match slot {
                ImageSlot::Reuse(index) => index,
                ImageSlot::Push | ImageSlot::Replace(_) => {
                    let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("large image"),
                        size: wgpu::Extent3d {
                            width: size[0],
                            height: size[1],
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::Rgba8UnormSrgb,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                        view_formats: &[],
                    });
                    let entry = ImageTexture {
                        payload: payload.clone(),
                        size,
                        view: texture.create_view(&Default::default()),
                        texture,
                        used: frame,
                    };
                    if let ImageSlot::Replace(oldest) = slot {
                        entries[oldest] = entry;
                        oldest
                    } else {
                        entries.push(entry);
                        entries.len() - 1
                    }
                }
            };
            let entry = &mut entries[index];
            entry.payload = payload.clone();
            if let Some(telemetry) = &mut self.telemetry {
                telemetry.atlas_upload_count += 1;
                telemetry.atlas_upload_bytes += rgba.len() as u64;
            }
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &entry.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(size[0] * 4),
                    rows_per_image: Some(size[1]),
                },
                wgpu::Extent3d {
                    width: size[0],
                    height: size[1],
                    depth_or_array_layers: 1,
                },
            );
            index
        };
        let entry = &mut self.images.entries[index];
        entry.used = frame;
        // Frame pixel to texture coordinate: the image's rectangle onto the unit square.
        let [x, y, width, height] = rect;
        let uv_map = [
            [1.0 / width, 0.0, 0.0, 1.0],
            [0.0, 1.0 / height, 0.0, 1.0],
            [-x / width, -y / height, 1.0, 0.0],
        ];
        let uniform = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("large image placement"),
            size: std::mem::size_of::<[[f32; 4]; 3]>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue
            .write_buffer(&uniform, 0, bytemuck::cast_slice(&uv_map));
        let Some(pipeline) = self.pictures.pipeline.as_ref() else {
            return Err(RenderError::Device("picture pipeline missing".into()));
        };
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("large image draw"),
            layout: &pipeline.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&entry.view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&pipeline.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: uniform.as_entire_binding(),
                },
            ],
        });
        self.pictures.binds.push(bind);
        Ok(Some(self.pictures.binds.len() - 1))
    }

    /// How many large images hold a texture of their own.
    #[cfg(test)]
    pub(crate) fn image_texture_count(&self) -> usize {
        self.images.entries.len()
    }

    /// Draw the following quads as the picture of bind group `bind`.
    pub(crate) fn use_picture(&mut self, bind: usize) -> Result<(), RenderError> {
        self.switch_target(Target::Picture(bind))
    }

    /// Draw the following quads from the atlas again.
    pub(crate) fn use_scene(&mut self) -> Result<(), RenderError> {
        if self.segments.is_empty() {
            return Ok(());
        }
        self.switch_target(Target::Scene)
    }

    /// How many vertex runs the last frame split into (none: the single atlas draw).
    #[cfg(test)]
    pub(crate) fn segment_count(&self) -> usize {
        self.segments.len()
    }

    /// Drop every picture texture (cell metrics changed).
    pub(crate) fn clear_pictures(&mut self) {
        self.pictures.textures.clear();
    }

    /// Readback is explicit diagnostic work, never part of normal presentation.
    pub fn readback(&self) -> Result<Vec<u8>, RenderError> {
        self.check_failure()?;
        let stride = (self.config.width * 4).div_ceil(256) * 256;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("diagnostic retained readback"),
            size: u64::from(stride) * u64::from(self.config.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.retained,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(self.config.height),
                },
            },
            wgpu::Extent3d {
                width: self.config.width,
                height: self.config.height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([encoder.finish()]);
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(std::time::Duration::from_secs(2)),
            })
            .map_err(|e| RenderError::Device(e.to_string()))?;
        receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .map_err(|e| RenderError::Device(e.to_string()))?
            .map_err(|e| RenderError::Device(e.to_string()))?;
        let result = buffer
            .slice(..)
            .get_mapped_range()
            .map_err(|e| RenderError::Device(e.to_string()))?
            .chunks_exact(stride as usize)
            .flat_map(|row| row[..self.config.width as usize * 4].iter().copied())
            .collect();
        buffer.unmap();
        Ok(result)
    }

    pub fn present(&mut self) -> Result<(), RenderError> {
        self.check_failure()?;
        self.atlas.check_frame()?;
        if !retained_size_allowed(self.size)
            || self.size.width > self.device.limits().max_texture_dimension_2d
            || self.size.height > self.device.limits().max_texture_dimension_2d
        {
            return Err(RenderError::Capacity("surface exceeds device limits"));
        }
        if self.size.is_empty() {
            return Err(RenderError::Suspended);
        }
        let acquire_start = self.telemetry.as_ref().map(|_| std::time::Instant::now());
        let acquired = self
            .window
            .as_ref()
            .map(|window| window.surface.get_current_texture());
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.surface_acquire_ns = elapsed_ns(acquire_start);
        }
        if acquired.is_some() {
            bmux_perf_telemetry::trace::mark("bterm.surface_acquired", |_| {});
        }
        let output = match acquired {
            None => None,
            Some(wgpu::CurrentSurfaceTexture::Success(frame)) => Some((frame, false)),
            Some(wgpu::CurrentSurfaceTexture::Suboptimal(frame)) => Some((frame, true)),
            Some(wgpu::CurrentSurfaceTexture::Outdated) => {
                if let Some(window) = &self.window {
                    window.surface.configure(&self.device, &self.config);
                }
                return Err(RenderError::Surface(
                    "surface outdated; reconfigured".into(),
                ));
            }
            Some(wgpu::CurrentSurfaceTexture::Lost) => {
                if let Some(window) = &mut self.window {
                    window.surface = self
                        .instance
                        .create_surface(window.target.clone())
                        .map_err(|error| RenderError::Surface(error.to_string()))?;
                    window.surface.configure(&self.device, &self.config);
                }
                return Err(RenderError::Surface("surface lost; recreated".into()));
            }
            Some(status) => {
                return Err(RenderError::Surface(format!(
                    "surface acquisition: {status:?}"
                )));
            }
        };
        // The GPU work that last used this frame's vertex buffer (two frames back), waited
        // for here rather than before presenting it: by now it has normally finished, and the
        // previous frame's work still overlaps this one.
        let wait_start = self.telemetry.as_ref().map(|_| std::time::Instant::now());
        let previous = self.await_slot();
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.gpu_wait_ns = elapsed_ns(wait_start);
        }
        previous?;
        let encode_start = self.telemetry.as_ref().map(|_| std::time::Instant::now());
        let validation_scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let scene_vertices = self.vertices.len() as u32;
        self.damage_clip = None;
        let screen = [0.0, 0.0, self.size.width as f32, self.size.height as f32];
        self.quad(screen, Some([0.0, 0.0, 1.0, 1.0]), [1.0; 4], screen)?;
        let slot = &mut self.vertex_slots[self.vertex_slot];
        let capacity = vertex_capacity(self.vertices.len().max(1), slot.capacity)?;
        let buffer_bytes = (capacity * std::mem::size_of::<Vertex>()) as u64;
        if buffer_bytes > self.device.limits().max_buffer_size {
            return self.atlas.fail("vertex buffer exceeds device size limit");
        }
        if capacity > slot.capacity {
            slot.buffer = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("reusable bounded frame vertices"),
                size: buffer_bytes,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            slot.capacity = capacity;
            if let Some(telemetry) = &mut self.telemetry {
                telemetry.gpu_vertex_allocations += 1;
                telemetry.gpu_vertex_bytes += buffer_bytes;
            }
        }
        let buffer = slot
            .buffer
            .as_ref()
            .ok_or_else(|| RenderError::Device("vertex buffer missing after allocation".into()))?;
        if !self.vertices.is_empty() {
            self.queue
                .write_buffer(buffer, 0, bytemuck::cast_slice(&self.vertices));
        }
        let view = self.retained.create_view(&Default::default());
        let mut encoder = self.device.create_command_encoder(&Default::default());
        for (range, target) in segment_ranges(&self.segments, scene_vertices) {
            let Target::Offscreen(id) = target else {
                continue;
            };
            let Some(texture) = self.pictures.textures.get(id) else {
                continue;
            };
            let Some(level) = texture.levels.first() else {
                continue;
            };
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("native picture cells"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: level,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind, &[]);
            pass.set_vertex_buffer(0, buffer.slice(..));
            pass.draw(range, 0..1);
            drop(pass);
            if let Some(pipeline) = self.pictures.pipeline.as_ref() {
                generate_mips(&self.device, &mut encoder, pipeline, &texture.levels);
            }
        }
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: if self.retained_valid {
                            wgpu::LoadOp::Load
                        } else {
                            wgpu::LoadOp::Clear(wgpu::Color::BLACK)
                        },
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind, &[]);
            pass.set_vertex_buffer(0, buffer.slice(..));
            if self.segments.is_empty() {
                pass.draw(0..scene_vertices, 0..1);
            } else {
                // Atlas and picture runs in order; picture textures were rendered above.
                let mut current = Target::Scene;
                for (range, target) in segment_ranges(&self.segments, scene_vertices) {
                    match target {
                        Target::Offscreen(_) => continue,
                        Target::Scene if current != Target::Scene => {
                            pass.set_pipeline(&self.pipeline);
                            pass.set_bind_group(0, &self.bind, &[]);
                        }
                        Target::Picture(bind) => {
                            let (Some(pipeline), Some(bind)) = (
                                self.pictures.pipeline.as_ref(),
                                self.pictures.binds.get(bind),
                            ) else {
                                continue;
                            };
                            pass.set_pipeline(&pipeline.pipeline);
                            pass.set_bind_group(0, bind, &[]);
                        }
                        Target::Scene => {}
                    }
                    current = target;
                    pass.draw(range, 0..1);
                }
            }
        }
        if let Some((frame, _)) = &output {
            let output_view = frame.texture.create_view(&Default::default());
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("present retained composition"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &output_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.retained_bind, &[]);
            pass.set_vertex_buffer(0, buffer.slice(..));
            pass.draw(scene_vertices..self.vertices.len() as u32, 0..1);
        }
        let submission = self.queue.submit([encoder.finish()]);
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.gpu_encode_submit_ns = elapsed_ns(encode_start);
        }
        let validation = validation_scope.pop();
        self.vertex_slots[self.vertex_slot].submission = Some(submission);
        self.vertex_slot = (self.vertex_slot + 1) % FRAMES_IN_FLIGHT;
        // wgpu validates on the CPU as commands are recorded and submitted, so the scope's
        // result is ready now: no GPU wait stands between this frame and its present.
        let validation_start = self.telemetry.as_ref().map(|_| std::time::Instant::now());
        let validation_error = switchy_async::owned::block_on(validation);
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.gpu_validation_ns = elapsed_ns(validation_start);
        }
        if let Some(error) = validation_error {
            self.completion_failure = Some(format!(
                "GPU validation failed; renderer must be recreated: {error}"
            ));
            self.check_failure()?;
        }
        self.check_failure()?;
        let present_start = self.telemetry.as_ref().map(|_| std::time::Instant::now());
        let suboptimal = output.as_ref().is_some_and(|(_, suboptimal)| *suboptimal);
        if let Some((frame, _)) = output {
            self.queue.present(frame);
        }
        // Run completion callbacks (device loss among them) without blocking; the frame after
        // next waits for this one's work before reusing its vertex buffer (see `await_slot`).
        let _ = self.device.poll(wgpu::PollType::Poll);
        #[cfg(test)]
        {
            self.presented += 1;
        }
        self.retained_valid = true;
        self.pictures.textures.commit();
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.present_call_ns = elapsed_ns(present_start);
        }
        if suboptimal && let Some(window) = &self.window {
            window.surface.configure(&self.device, &self.config);
        }
        Ok(())
    }
}
/// The most vertex runs (scene, picture and offscreen) one frame draws.
const MAX_SEGMENTS: usize = 4096;

/// Each segment's vertex range up to `end` (the scene's last vertex), with its target.
fn segment_ranges(
    segments: &[Segment],
    end: u32,
) -> impl Iterator<Item = (std::ops::Range<u32>, Target)> + '_ {
    segments
        .iter()
        .enumerate()
        .filter_map(move |(index, segment)| {
            let stop = segments
                .get(index + 1)
                .map_or(end, |next| next.start)
                .min(end);
            (stop > segment.start).then_some((segment.start..stop, segment.target))
        })
}

fn picture_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat) -> PicturePipeline {
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("native picture"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ],
    });
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("native pictures"),
        source: wgpu::ShaderSource::Wgsl(PICTURE_SHADER.into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("native pictures"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: std::mem::size_of::<Vertex>() as u64,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32x4],
            })],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                // Picture textures are premultiplied: their cells are rendered over transparent
                // with alpha blending, and their mip levels average premultiplied texels.
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    });
    // Trilinear and anisotropic: a picture minified in perspective stays unaliased toward
    // its far side.
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("native picture"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        mipmap_filter: wgpu::MipmapFilterMode::Linear,
        anisotropy_clamp: 16,
        ..Default::default()
    });
    let mip_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("native picture mip"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        }],
    });
    let mip_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("native picture mips"),
        source: wgpu::ShaderSource::Wgsl(MIP_SHADER.into()),
    });
    let mip_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[Some(&mip_layout)],
        immediate_size: 0,
    });
    let mip_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("native picture mips"),
        layout: Some(&mip_pipeline_layout),
        vertex: wgpu::VertexState {
            module: &mip_shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &mip_shader,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    });
    PicturePipeline {
        layout,
        pipeline,
        sampler,
        mip_layout,
        mip_pipeline,
    }
}

/// Fill mip levels `1..` of a picture texture, each from the level before it.
fn generate_mips(
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    pipeline: &PicturePipeline,
    levels: &[wgpu::TextureView],
) {
    for pair in levels.windows(2) {
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("native picture mip"),
            layout: &pipeline.mip_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&pair[0]),
            }],
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("native picture mip"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &pair[1],
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&pipeline.mip_pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.draw(0..3, 0..1);
    }
}

/// One mip level from the level above: a triangle covering the target, each pixel the mean
/// of the 2x2 source texels it covers (loaded, not sampled, so odd source sizes never turn
/// the box into a point sample; an odd source's last row or column is folded into the one
/// before it).
const MIP_SHADER: &str = r#"
struct Out { @builtin(position) position: vec4<f32> };
@vertex fn vs(@builtin(vertex_index) index: u32) -> Out {
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    var o: Out; o.position = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0); return o;
}
@group(0) @binding(0) var source: texture_2d<f32>;
@fragment fn fs(i: Out) -> @location(0) vec4<f32> {
    let last = vec2<i32>(textureDimensions(source, 0)) - vec2<i32>(1);
    let base = vec2<i32>(floor(i.position.xy)) * 2;
    let a = textureLoad(source, min(base, last), 0);
    let b = textureLoad(source, min(base + vec2<i32>(1, 0), last), 0);
    let c = textureLoad(source, min(base + vec2<i32>(0, 1), last), 0);
    let d = textureLoad(source, min(base + vec2<i32>(1, 1), last), 0);
    return (a + b + c + d) * 0.25;
}
"#;

/// A native picture quad: each fragment maps its frame pixel back into the picture's texture
/// through the draw's inverse homography (perspective correct per pixel), sampled through its
/// mip chain with the derivatives of that map. It draws nothing behind the horizon or outside
/// the picture, where the cell under it shows, and covers the pixels its edge crosses by how
/// far inside they lie (the distance to the edge in pixels, from the same derivatives), so
/// the picture's edges are antialiased over what lies under it.
const PICTURE_SHADER: &str = r#"
struct Out { @builtin(position) position: vec4<f32>, @location(0) uv: vec2<f32>, @location(1) color: vec4<f32> };
@vertex fn vs(@location(0) p: vec2<f32>, @location(1) uv: vec2<f32>, @location(2) color: vec4<f32>) -> Out {
    var o: Out; o.position=vec4<f32>(p,0.0,1.0); o.uv=uv; o.color=color; return o;
}
struct PictureMap { c0: vec4<f32>, c1: vec4<f32>, c2: vec4<f32> };
@group(0) @binding(0) var picture: texture_2d<f32>;
@group(0) @binding(1) var picture_sampler: sampler;
@group(0) @binding(2) var<uniform> map: PictureMap;
@fragment fn fs(i: Out) -> @location(0) vec4<f32> {
    let q = map.c0.xyz * i.position.x + map.c1.xyz * i.position.y + map.c2.xyz;
    let w = max(q.z, 1e-20);
    let uv = q.xy / w;
    let dx = dpdx(uv);
    let dy = dpdy(uv);
    let extent = vec2<f32>(map.c0.w, map.c1.w);
    let texel = textureSampleGrad(picture, picture_sampler, min(uv, extent), dx, dy);
    let per_pixel = max(vec2<f32>(length(vec2<f32>(dx.x, dy.x)), length(vec2<f32>(dx.y, dy.y))), vec2<f32>(1e-12));
    let inside = min(uv, extent - uv) / per_pixel;
    let coverage = clamp(min(inside.x, inside.y) + 0.5, 0.0, 1.0);
    if (q.z <= 0.0 || coverage <= 0.0) { discard; }
    return texel * i.color * coverage;
}
"#;

const SHADER: &str = r#"
struct Out { @builtin(position) position: vec4<f32>, @location(0) uv: vec2<f32>, @location(1) color: vec4<f32> };
@vertex fn vs(@location(0) p: vec2<f32>, @location(1) uv: vec2<f32>, @location(2) color: vec4<f32>) -> Out {
    var o: Out; o.position=vec4<f32>(p,0.0,1.0); o.uv=uv; o.color=color; return o;
}
@group(0) @binding(0) var atlas: texture_2d<f32>;
@group(0) @binding(1) var atlas_sampler: sampler;
@fragment fn fs(i: Out) -> @location(0) vec4<f32> { return textureSample(atlas,atlas_sampler,i.uv)*i.color; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn put(cache: &mut AtlasCache, width: u32, height: u32, bytes: &[u8]) -> ([u32; 2], bool) {
        cache
            .admit(ContentKey::new(width, height, bytes), bytes)
            .unwrap()
    }

    #[test]
    fn content_and_dimensions_are_part_of_cache_identity() {
        let mut cache = AtlasCache::default();
        let bytes = [7; 16];
        let first = put(&mut cache, 2, 2, &bytes);
        assert!(first.1);
        cache.begin();
        assert_eq!(put(&mut cache, 2, 2, &bytes), (first.0, false));
        assert_ne!(put(&mut cache, 1, 4, &bytes).0, first.0);
        assert_ne!(put(&mut cache, 2, 2, &[8; 16]).0, first.0);
        assert_eq!(cache.count, 3);
        assert_eq!(cache.pixel_bytes, 48);
    }

    #[test]
    fn forced_hash_collisions_compare_exact_pixels() {
        let mut cache = AtlasCache::default();
        let key = ContentKey {
            width: 1,
            height: 1,
            hash: 0,
        };
        let first = cache.admit(key, &[1; 4]).unwrap();
        let second = cache.admit(key, &[2; 4]).unwrap();
        assert_ne!(first.0, second.0);
        assert_eq!(cache.admit(key, &[1; 4]).unwrap(), (first.0, false));
        assert_eq!(cache.admit(key, &[2; 4]).unwrap(), (second.0, false));
        assert_eq!(cache.count, 2);
    }

    #[test]
    fn row_wrap_never_overwrites_reserved_white_texel() {
        let mut cache = AtlasCache::default();
        let row = vec![1; ATLAS as usize * 4];
        assert_eq!(put(&mut cache, ATLAS, 1, &row).0, [0, 1]);
        assert_eq!(put(&mut cache, 1, 1, &[2; 4]).0, [0, 2]);
        cache.reset_pending = true;
        cache.begin();
        assert_eq!(put(&mut cache, 1, 1, &[3; 4]).0, [1, 0]);
    }

    #[test]
    fn pressure_fails_without_reuse_and_resets_only_at_begin() {
        let mut cache = AtlasCache::default();
        let original = put(&mut cache, 1, 1, &[1; 4]).0;
        cache.begin();
        cache.shelf = [ATLAS, ATLAS - 1, 1];
        let shelf = cache.shelf;
        assert!(
            cache
                .admit(ContentKey::new(1, 1, &[2; 4]), &[2; 4])
                .is_err()
        );
        assert!(cache.reset_pending);
        assert!(cache.check_frame().is_err());
        assert_eq!(cache.shelf, shelf);
        assert_eq!(cache.count, 1);
        assert_eq!(cache.entries.values().next().unwrap()[0].origin, original);
        // Even a hit cannot turn a failed partial frame into a successful one.
        assert!(
            cache
                .admit(ContentKey::new(1, 1, &[1; 4]), &[1; 4])
                .is_err()
        );
        cache.begin();
        assert!(cache.check_frame().is_ok());
        assert_eq!(cache.pixel_bytes, 0);
        assert_eq!(cache.count, 0);
        assert!(cache.entries.is_empty());
        assert_eq!(put(&mut cache, 1, 1, &[2; 4]).0, [1, 0]);
    }

    #[test]
    fn fits_matches_admission_and_only_a_fresh_frame_cannot_fit() {
        let mut cache = AtlasCache::default();
        cache.begin();
        assert!(cache.fresh_frame);
        assert!(cache.fits(1, 1, &[1; 4]));
        put(&mut cache, 1, 1, &[1; 4]);
        // The shelf is full: a new bitmap does not fit, one already held does.
        cache.shelf = [ATLAS, ATLAS - 1, 1];
        assert!(!cache.fits(1, 1, &[2; 4]));
        assert!(cache.fits(1, 1, &[1; 4]));
        assert!(!cache.fits(0, 1, &[]));
        // A later frame over the same full atlas: admission evicts instead.
        cache.begin();
        assert!(!cache.fresh_frame);
        assert!(!cache.fits(1, 1, &[2; 4]));
        assert!(
            cache
                .admit(ContentKey::new(1, 1, &[2; 4]), &[2; 4])
                .is_err()
        );
        assert!(cache.reset_pending && !cache.fresh_frame);
        // Once a frame failed, nothing fits until the next begin.
        assert!(!cache.fits(1, 1, &[1; 4]));
    }

    #[test]
    fn present_mode_prefers_mailbox_then_fifo_and_immediate_only_on_request() {
        use wgpu::PresentMode::{Fifo, FifoRelaxed, Immediate, Mailbox};
        let all = [Fifo, FifoRelaxed, Immediate, Mailbox];
        assert_eq!(
            choose_present_mode(&all, PresentPolicy::LowLatency),
            Mailbox
        );
        assert_eq!(
            choose_present_mode(&all, PresentPolicy::Immediate),
            Immediate
        );
        assert_eq!(
            choose_present_mode(&[Fifo, Immediate], PresentPolicy::LowLatency),
            Fifo
        );
        assert_eq!(
            choose_present_mode(&[Fifo, Mailbox], PresentPolicy::Immediate),
            Mailbox
        );
        assert_eq!(choose_present_mode(&[Fifo], PresentPolicy::Immediate), Fifo);
        assert_eq!(choose_present_mode(&[], PresentPolicy::LowLatency), Fifo);
    }

    /// The variable telling [`wgpu_environment_is_honoured`] it is the child it started.
    const ENVIRONMENT_CHILD: &str = "BTERM_TEST_WGPU_ENVIRONMENT_CHILD";

    /// wgpu's variables choose the backend, flags and adapter on every platform. They are read
    /// from the process's environment, so the test runs itself again under each.
    #[test]
    fn wgpu_environment_is_honoured() {
        if std::env::var_os(ENVIRONMENT_CHILD).is_some() {
            let descriptor = instance_descriptor();
            println!(
                "backends={:?} validation={}",
                descriptor.backends,
                descriptor.flags.contains(wgpu::InstanceFlags::VALIDATION)
            );
            // No backend reaches a GPU here, so the choice fails and says for what.
            if descriptor.backends == wgpu::Backends::NOOP {
                let instance = wgpu::Instance::new(descriptor);
                let error =
                    switchy_async::owned::block_on(choose_adapter(&instance, None)).unwrap_err();
                println!("adapter={error}");
            }
            return;
        }
        let child = |variables: &[(&str, &str)]| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "gpu::tests::wgpu_environment_is_honoured"])
                .args(["--nocapture", "--test-threads=1"])
                .env(ENVIRONMENT_CHILD, "1");
            for name in ["WGPU_BACKEND", "WGPU_ADAPTER_NAME", "WGPU_VALIDATION"] {
                command.env_remove(name);
            }
            let output = command.envs(variables.iter().copied()).output().unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let every = format!("backends={:?} ", wgpu::Backends::all());
        assert!(child(&[]).contains(&every), "{}", child(&[]));
        let vulkan = child(&[("WGPU_BACKEND", "vulkan"), ("WGPU_VALIDATION", "0")]);
        assert!(
            vulkan.contains("backends=Backends(VULKAN) validation=false"),
            "{vulkan}"
        );
        assert!(child(&[("WGPU_VALIDATION", "1")]).contains("validation=true"));
        // A value naming no backend would leave no adapter at all: ignored.
        assert!(child(&[("WGPU_BACKEND", "")]).contains(&every));
        let named = child(&[("WGPU_BACKEND", "noop"), ("WGPU_ADAPTER_NAME", "lavapipe")]);
        assert!(named.contains("WGPU_ADAPTER_NAME=lavapipe"), "{named}");
    }

    #[test]
    fn adapters_are_named_by_any_part_in_any_case() {
        let names = [
            "AMD Radeon 610M".to_owned(),
            "llvmpipe (LLVM 21)".to_owned(),
        ];
        assert_eq!(named_adapter(&names, "LLVMpipe"), Some(1));
        assert_eq!(named_adapter(&names, " radeon "), Some(0));
        assert_eq!(named_adapter(&names, "nvidia"), None);
    }

    #[test]
    fn frame_own_set_reports_explicit_capacity_failure() {
        let mut cache = AtlasCache::default();
        let pixels = vec![0; MAX_CACHE_BYTES];
        let result = cache.admit(ContentKey::new(ATLAS, ATLAS, &pixels), &pixels);
        assert!(matches!(result, Err(RenderError::Capacity(message))
            if message.contains("frame bitmap set")));
        assert_eq!(cache.shelf, [1, 0, 1]);
        assert_eq!(cache.count, 0);
    }

    #[test]
    fn metadata_and_pixel_budgets_are_independently_bounded() {
        let mut cache = AtlasCache::default();
        for value in 0..MAX_CACHE_ENTRIES {
            let bytes = (value as u32).to_le_bytes();
            put(&mut cache, 1, 1, &bytes);
        }
        assert_eq!(cache.count, MAX_CACHE_ENTRIES);
        assert!(
            cache
                .admit(ContentKey::new(1, 1, &[255; 4]), &[255; 4])
                .is_err()
        );
        assert_eq!(cache.count, MAX_CACHE_ENTRIES);
        assert_eq!(cache.pixel_bytes, MAX_CACHE_ENTRIES * 4);
        cache.begin();
        // Model a full pixel budget independently of shelf and metadata capacity.
        cache.pixel_bytes = MAX_CACHE_BYTES;
        assert!(
            cache
                .admit(ContentKey::new(1, 1, &[1; 4]), &[1; 4])
                .is_err()
        );
        assert_eq!(cache.count, 0);
        assert_eq!(cache.pixel_bytes, MAX_CACHE_BYTES);
    }

    #[test]
    fn malformed_bitmap_poisoning_lasts_only_for_current_frame() {
        let mut cache = AtlasCache::default();
        for (width, height, bytes) in [(0, 1, 0), (ATLAS + 1, 1, 4), (1, 1, 3)] {
            let pixels = vec![0; bytes];
            assert!(
                cache
                    .admit(ContentKey::new(width, height, &pixels), &pixels)
                    .is_err()
            );
            assert!(cache.check_frame().is_err());
            assert_eq!(cache.count, 0);
            assert!(!cache.reset_pending);
            cache.begin();
        }
        assert!(cache.check_frame().is_ok());
    }

    #[test]
    fn vertex_growth_reuses_and_stays_within_hard_bound() {
        let first = vertex_capacity(6, 0).unwrap();
        assert_eq!(vertex_capacity(6, first).unwrap(), first);
        assert_eq!(vertex_capacity(0, first).unwrap(), first);
        assert!(vertex_capacity(first + 1, first).unwrap() > first);
        assert_eq!(vertex_capacity(MAX_VERTICES, first).unwrap(), MAX_VERTICES);
        assert!(vertex_capacity(MAX_VERTICES + 1, first).is_err());
    }

    /// Both shaders parse and validate (uniformity included) exactly as the device would.
    #[test]
    fn shaders_validate() {
        use wgpu::naga::{
            front::wgsl,
            valid::{Capabilities, ValidationFlags, Validator},
        };
        for source in [SHADER, PICTURE_SHADER, MIP_SHADER] {
            let module = wgsl::parse_str(source).unwrap();
            Validator::new(ValidationFlags::all(), Capabilities::empty())
                .validate(&module)
                .unwrap();
        }
    }

    #[test]
    fn segment_ranges_split_the_scene_and_skip_empty_runs() {
        let segments = [
            Segment {
                start: 0,
                target: Target::Scene,
            },
            Segment {
                start: 12,
                target: Target::Offscreen(3),
            },
            Segment {
                start: 30,
                target: Target::Scene,
            },
            Segment {
                start: 30,
                target: Target::Picture(0),
            },
            Segment {
                start: 36,
                target: Target::Scene,
            },
        ];
        let ranges: Vec<_> = segment_ranges(&segments, 42).collect();
        assert_eq!(
            ranges,
            vec![
                (0..12, Target::Scene),
                (12..30, Target::Offscreen(3)),
                (30..36, Target::Picture(0)),
                (36..42, Target::Scene),
            ]
        );
        // The present quad after the scene is never part of a segment.
        assert_eq!(
            segment_ranges(&segments, 36).last(),
            Some((30..36, Target::Picture(0)))
        );
    }

    /// The picture pipeline on a real adapter, without a window: a four-colour texture drawn
    /// through a perspective homography lands where `native::uv_map` says, per pixel, and
    /// draws nothing behind the horizon or outside the picture. Skipped (with a note) where
    /// no adapter exists, such as a headless CI machine.
    #[test]
    fn picture_pipeline_draws_through_the_homography() {
        use crate::native::{apply_uv_map, uv_map};
        let instance = wgpu::Instance::new(instance_descriptor());
        let adapter = match switchy_async::owned::block_on(choose_adapter(&instance, None)) {
            Ok(adapter) => adapter,
            Err(error) => {
                crate::renderer::native_render_tests::no_adapter::<()>(&error);
                return;
            }
        };
        let (device, queue) =
            switchy_async::owned::block_on(adapter.request_device(&Default::default())).unwrap();
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let (tw, th) = (16_u32, 8_u32);
        let colours = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
        ];
        let quadrant = |x: u32, y: u32| usize::from(x >= tw / 2) + 2 * usize::from(y >= th / 2);
        let texels: Vec<u8> = (0..th)
            .flat_map(|y| (0..tw).flat_map(move |x| colours[quadrant(x, y)]))
            .collect();
        let size = |width, height| wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let picture = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: size(tw, th),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            picture.as_image_copy(),
            &texels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(tw * 4),
                rows_per_image: Some(th),
            },
            size(tw, th),
        );
        let (fw, fh) = (64_u32, 64_u32);
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: size(fw, fh),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        // A 2x1-cell picture (8x8 pixel cells) in perspective with a horizon crossing the
        // frame: frame cells right of x = 6 have no preimage in front of it.
        let cell = [8.0, 8.0];
        let bounds = bmux_tui::geometry::Rect::new(0, 0, 2, 1);
        let matrix = [2.0, 0.5, 0.5, 0.25, 3.0, 0.5, 0.0, 0.0, 1.0];
        let perspective = [
            matrix[0], matrix[1], matrix[2], matrix[3], matrix[4], matrix[5], 0.1, 0.0, 1.0,
        ];
        let map = uv_map(perspective, bounds, cell, [tw, th]).unwrap();
        let pipeline = picture_pipeline(&device, format);
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: std::mem::size_of::<[[f32; 4]; 3]>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&uniform, 0, bytemuck::cast_slice(&map));
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(
                        &picture.create_view(&Default::default()),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&pipeline.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: uniform.as_entire_binding(),
                },
            ],
        });
        // One quad over the whole frame: the shader decides where the picture shows.
        let vertices: Vec<Vertex> = [
            [-1.0, 1.0],
            [-1.0, -1.0],
            [1.0, 1.0],
            [1.0, 1.0],
            [-1.0, -1.0],
            [1.0, -1.0],
        ]
        .into_iter()
        .map(|position| Vertex {
            position,
            uv: [0.0; 2],
            color: [1.0; 4],
        })
        .collect();
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: std::mem::size_of_val(vertices.as_slice()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&buffer, 0, bytemuck::cast_slice(&vertices));
        let stride = (fw * 4).div_ceil(256) * 256;
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(stride * fh),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let view = target.create_view(&Default::default());
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&pipeline.pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.set_vertex_buffer(0, buffer.slice(..));
            pass.draw(0..6, 0..1);
        }
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(fh),
                },
            },
            size(fw, fh),
        );
        queue.submit([encoder.finish()]);
        readback.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(std::time::Duration::from_secs(10)),
            })
            .unwrap();
        let pixels = readback.slice(..).get_mapped_range().unwrap().to_vec();
        let (mut inside, mut outside) = (0, 0);
        let in_picture = |point: [f32; 2]| {
            apply_uv_map(&map, point)
                .is_some_and(|[u, v]| (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v))
        };
        for y in 0..fh {
            for x in 0..fw {
                let at = (y * stride + x * 4) as usize;
                let pixel = &pixels[at..at + 4];
                let centre = [x as f32 + 0.5, y as f32 + 0.5];
                // The picture's edge is antialiased: pixels within one of it are blended.
                let near_edge = [
                    [-1.0, 0.0],
                    [1.0, 0.0],
                    [0.0, -1.0],
                    [0.0, 1.0],
                    [-1.0, -1.0],
                    [1.0, -1.0],
                    [-1.0, 1.0],
                    [1.0, 1.0],
                ]
                .into_iter()
                .any(|[dx, dy]| in_picture([centre[0] + dx, centre[1] + dy]) != in_picture(centre));
                if near_edge {
                    continue;
                }
                match apply_uv_map(&map, centre) {
                    Some([u, v]) if (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v) => {
                        let (tx, ty) = (u * tw as f32, v * th as f32);
                        // Away from quadrant seams and edges, linear filtering is exact.
                        let seam = |t: f32, half: f32, end: f32| {
                            (t - half).abs() < 1.0 || t < 1.0 || t > end - 1.0
                        };
                        if seam(tx, tw as f32 / 2.0, tw as f32)
                            || seam(ty, th as f32 / 2.0, th as f32)
                        {
                            continue;
                        }
                        assert_eq!(
                            pixel,
                            colours[quadrant(tx as u32, ty as u32)],
                            "pixel {x},{y} (uv {u},{v})"
                        );
                        inside += 1;
                    }
                    _ => {
                        assert_eq!(pixel, [0; 4], "pixel {x},{y} outside the picture");
                        outside += 1;
                    }
                }
            }
        }
        assert!(
            inside > 50 && outside > 50,
            "{inside} inside, {outside} outside"
        );
    }

    #[test]
    fn uncertain_completion_is_sticky_even_after_later_success() {
        let mut sticky = None;
        assert!(require_completion(Ok(()), &mut sticky).is_ok());
        assert!(require_completion(Err("timeout".into()), &mut sticky).is_err());
        let failure = sticky.clone();
        assert!(require_completion(Ok(()), &mut sticky).is_err());
        assert_eq!(sticky, failure);
    }
}
